//! 从图生成规则工作台：打开入参、识别缓存、模型交互状态机、确认回填与二级弹窗纯逻辑。
//!
//! 核心逻辑：沿用 [`ol_ocr::rulegen`] 的工作台模型与合成/确认算法，本模块只承担 UI 侧
//! 状态编排——打开时按详情页内存基准构造工作台，经后台任务复用 OCR 引擎与矩阵码扫描
//! 取得文字行/二维码（静态 LRU 缓存键为路径+文件大小+修改时间+净化策略，不写识别日志、
//! 不落库、不发识别事件）；回显存量双主规则与子表引用为段；维护行/码两轨的拖选注册、
//! 忽略通配/忽略未标、折叠重建、手改主规则反解、字段/档位/替换规则联动；聚合确认计划
//! 后把字段级覆盖结果回填详情页内存并触发引用校验告警、脏标记与首个变更行闪烁。
//! 设计意图：Slint 只渲染快照并回传坐标/输入，所有交互语义与文案对齐源
//! `RuleGenWorkbenchDialog` 及四个二级对话框；纯函数保持可单测，不依赖窗口实例。

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::slice::from_ref;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::SystemTime;

use chrono::Local;
use ol_core::error::AppError;
use ol_core::javacompat::datetime::JavaTz;
use ol_core::javacompat::regex::{JavaRegex, MatchSnapshot, replace_group_refs_snapshot};
use ol_core::javacompat::str::{
    Utf16Str, java_is_blank, java_is_whitespace, java_trim, split_java_lines,
};
use ol_core::model::{OcrLabelField, OcrLabelTpl, OcrLabelTplRule};
use ol_core::perf;
use ol_core::qrtext::{
    escape_control_for_display, is_invisible_format_char, sanitize_qr_content,
    unescape_control_from_display,
};
use ol_core::rule::block::OcrTextBlock;
use ol_core::rule::escape::{
    self as escape_rule, supported_auto_detect_patterns, supported_compact_numeric_patterns,
    supported_epoch_source_keywords,
};
use ol_core::rule::template::extract_qr_value;
use ol_core::rule::validator::{
    validate_escape, validate_ocr_expression, validate_pattern, validate_qrcode,
};
use ol_ocr::pipeline::{WorkbenchQr, WorkbenchRecognition};
use ol_ocr::rulegen::{
    ANCHOR_GAP, ConfirmCollector, ConfirmPlan, FoldedRange, MasterRulePlan, PlannedRule, RuleBase,
    SegSource, SegmentConfig, SegmentEntry, ValueTier, WorkbenchModel, master_rule_plan_from_edit,
    revert_ignored_ranges,
};
use slint::{
    ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
};

use crate::app::{
    AppWindow, ComboItem as SlintComboItem, RuleGenChar, RuleGenCharRow, RuleGenConfirmState,
    RuleGenEscapeState, RuleGenEscapeTemplate, RuleGenIgnoredRow, RuleGenLine, RuleGenMessageState,
    RuleGenOverlay, RuleGenQrCard, RuleGenQrInputState, RuleGenResultRow, RuleGenSegmentRow,
    RuleGenState, RuleGenTestInput, RuleGenTestResult, RuleGenTestState,
};
use crate::dialog::DialogLayer;
use crate::nav::PageId;
use crate::pages::StartupController;
use crate::pages::label_tpl::{
    DetailDraft, DetailMode, LabelTplPage, apply_mode, rulegen_apply_plan,
};
use crate::shell::{
    close_top_dialog, open_image_preview, open_layer, with_cached_page, with_current_page,
};
use crate::toast::ToastKind;

/// 工作台标题（与 Slint 弹窗标题一致；入口测试引用）。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "与 Slint 弹窗标题对齐，供入口测试引用")
)]
pub const RULEGEN_DIALOG_TITLE: &str = "从图生成 · 规则配置";
/// 识别文本为空时的提示。
pub const RULEGEN_EMPTY_LINES_HINT: &str = "这张图没认出文字，请换一张更清晰、光线更足的照片";
/// 无选中段/码段时的确认提示。
pub const RULEGEN_NO_MARKS_INFO: &str = "请先标记文字或二维码内容";
/// 无可试跑规则时的提示。
pub const RULEGEN_NO_TEST_RULES_INFO: &str = "还没有可试跑的规则，请先标记文字或二维码内容";
/// 手动输入二维码内容弹窗标题。
pub const QR_INPUT_TITLE_ADD: &str = "手动输入二维码内容";
/// 编辑二维码内容弹窗标题。
pub const QR_INPUT_TITLE_EDIT: &str = "编辑二维码内容";
/// 放弃确认弹窗标题。
pub const ABANDON_TITLE: &str = "放弃确认";
/// 放弃确认横幅。
pub const ABANDON_BANNER: &str = "放弃后未保存的改动将丢失";
/// 删除二维码确认标题。
pub const QR_DELETE_TITLE: &str = "删除确认";
/// 删除二维码确认正文。
pub const QR_DELETE_MESSAGE: &str = "该码已标记内容，删除后标记将丢失，确认删除?";
/// 删除二维码确认横幅。
pub const QR_DELETE_BANNER: &str = "仅删除手动添加的二维码内容";
/// 保存模板后才生效的反馈后缀。
pub const ESCAPE_SAVE_SUFFIX: &str = ",保存模板后才生效";
/// 日期源格式的自动识别项。
pub const DATE_SOURCE_AUTO: &str = "自动识别(时间戳/紧凑数字/常见分隔日期)";

/// 段配置单元在行轨 char 网格中的窄字符宽度（像素）。
pub const CHAR_CELL_NARROW: f32 = 9.0;
/// 段配置单元在行轨 char 网格中的宽字符宽度（像素）。
pub const CHAR_CELL_WIDE: f32 = 18.0;
/// 行轨每行的渲染高度（像素）。
pub const LINE_ROW_HEIGHT: f32 = 26.0;
/// 行轨行间距（像素）。
pub const LINE_ROW_GAP: f32 = 4.0;

/// 识别缓存条目上限（对齐源工作台 LRU 容量）。
const RECOGNITION_CACHE_MAX_ENTRIES: usize = 8;
/// 工作台参考图最长边上限（像素）：画布仅按容器等比显示，缩略后仍保持原图宽高比；
/// 上报给界面的仍是原图像素尺寸，叠层与点击坐标继续使用原图坐标系。
const WORKBENCH_IMAGE_MAX_EDGE: u32 = 2048;
/// 进程级识别结果缓存；键含路径/大小/修改时间/净化策略。
static RECOGNITION_CACHE: OnceLock<Mutex<VecDeque<CachedRecognitionEntry>>> = OnceLock::new();

/// 打开工作台的输入基准（全部取自详情页当前内存态）。
#[derive(Debug, Clone)]
pub struct RuleGenOpenInput {
    /// 模板编码（详情页编码输入框为准，空回退实体编码）。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "打开入参保留模板编码，供后续 DB 兜底与诊断")
    )]
    pub template_code: String,
    /// 参考图绝对路径（暂存文件优先）。
    pub image_path: PathBuf,
    /// 存量规则基准（空集为有效基准）。
    pub existing_rules: Vec<OcrLabelTplRule>,
    /// 存量识别匹配规则（空串为有效基准）。
    pub existing_ocr_master: String,
    /// 存量二维码匹配规则（空串为有效基准）。
    pub existing_qr_master: String,
    /// 码内容净化策略（详情页下拉当前值）。
    pub sanitize: bool,
    /// 是否查看模式（只读回显浏览）。
    pub view_only: bool,
}

/// 工作台内部二级弹窗类别。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubDialog {
    /// 无二级弹窗。
    None,
    /// 放弃/删除确认消息层。
    Message,
    /// 回测弹窗。
    Test,
    /// 格式转换模板弹窗（携带目标段身份）。
    Escape,
    /// 确认配置结果弹窗。
    ConfirmResult,
    /// 二维码内容输入弹窗（`index < 0` 表示新增）。
    QrInput,
}

/// 二级消息层的挂起动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingMessageAction {
    /// 放弃未保存改动并关闭工作台。
    Abandon,
    /// 删除指定手动二维码。
    DeleteQr(usize),
}

/// 行轨拖选会话。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineDrag {
    /// 锚点行索引。
    pub anchor_line: usize,
    /// 锚点 UTF-16 偏移。
    pub anchor_offset: usize,
    /// 当前行索引。
    pub current_line: usize,
    /// 当前 UTF-16 偏移。
    pub current_offset: usize,
}

/// 码轨拖选会话。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QrDrag {
    /// 锚点 UTF-16 偏移。
    pub anchor_offset: usize,
    /// 当前 UTF-16 偏移。
    pub current_offset: usize,
}

/// 回测输入（OCR 全文与各码行当前内容，均保留原始控制字符）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestInputs {
    /// 识别全文。
    pub ocr_text: String,
    /// 码行原始内容（与码行输入框一一对应）。
    pub qr_contents: Vec<String>,
}

/// 回测结果行（显示文本已做控制字符转义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestResultRow {
    /// 目标字段编码。
    pub field: String,
    /// 识别轨提取值（显示层转义后；未命中为空串显示）。
    pub ocr_value: String,
    /// 二维码轨提取值（显示层转义后；未命中为空串显示）。
    pub qr_value: String,
}

/// 回测弹窗状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestDialogState {
    /// 识别全文输入框显示文本。
    pub ocr_text: String,
    /// 码行输入框显示文本（显示层转义）。
    pub qr_displays: Vec<String>,
    /// 各码行命中标记。
    pub qr_hits: Vec<bool>,
    /// 回测结果行。
    pub results: Vec<TestResultRow>,
}

/// 确认配置结果弹窗的规则编辑行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmResultEntry {
    /// 原计划规则（不可编辑列来源）。
    pub planned: PlannedRule,
    /// 目标字段展示名（映射缺失回落编码）。
    pub field_name: String,
    /// 识别提取规则输入框文本。
    pub ocr_text: String,
    /// 替换规则输入框文本。
    pub escape_text: String,
    /// 二维码提取规则输入框文本。
    pub qr_text: String,
}

/// 确认配置结果弹窗状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmResultState {
    /// 规则编辑行（计划序）。
    pub entries: Vec<ConfirmResultEntry>,
    /// 识别匹配规则输入框文本。
    pub ocr_master_text: String,
    /// 二维码匹配规则输入框文本。
    pub qr_master_text: String,
    /// 是否渲染识别匹配规则行。
    pub ocr_visible: bool,
    /// 是否渲染二维码匹配规则行。
    pub qr_visible: bool,
    /// 识别匹配规则初始值（[恢复] 目标）。
    pub ocr_initial: String,
    /// 二维码匹配规则初始值（[恢复] 目标）。
    pub qr_initial: String,
    /// 打开弹窗时的工作台合成识别规则（无回填计划为 `None`）。
    pub planned_new_ocr: Option<String>,
    /// 打开弹窗时的工作台合成码规则（无回填计划为 `None`）。
    pub planned_new_qr: Option<String>,
    /// 存量识别匹配规则。
    pub existing_ocr: String,
    /// 存量二维码匹配规则。
    pub existing_qr: String,
    /// 工作台异常警示原句。
    pub anomalies: Vec<String>,
}

/// 格式转换模板项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EscapeTemplate {
    /// 展示名。
    pub name: &'static str,
    /// 写入替换规则的行内容。
    pub line: &'static str,
    /// 作用范围/反例说明。
    pub hint: &'static str,
}

/// 形近字纠正模板（顺序对齐源弹窗）。
pub const ESCAPE_TEMPLATES: [EscapeTemplate; 6] = [
    EscapeTemplate {
        name: "字母 O 纠正为数字 0",
        line: "O=>0",
        hint: "对提取出的内容把 O 换成 0;料号本身含字母 O 时请勿勾选",
    },
    EscapeTemplate {
        name: "字母 I 纠正为数字 1",
        line: "I=>1",
        hint: "大写字母 I 换成数字 1;料号属实含字母 I 的位置请核对",
    },
    EscapeTemplate {
        name: "小写 L 纠正为数字 1",
        line: "l=>1",
        hint: "小写字母 L 换成数字 1;含小写 l 的料号慎用",
    },
    EscapeTemplate {
        name: "字母 Z 纠正为数字 2",
        line: "Z=>2",
        hint: "字母 Z 换成数字 2;料号中含字母 Z 时请勿勾选",
    },
    EscapeTemplate {
        name: "字母 B 纠正为数字 8",
        line: "B=>8",
        hint: "字母 B 换成数字 8;含字母 B 的字符串勿勾选",
    },
    EscapeTemplate {
        name: "去除空白",
        line: "\\s=>",
        hint: "去掉提取值中的所有空白字符(含空格/制表符/换行)",
    },
];

/// 日期目标格式常用建议。
const TARGET_SUGGESTIONS: [&str; 7] = [
    "yyyy-MM-dd",
    "yyyy-MM-dd HH:mm:ss",
    "yyyy/M/d",
    "yyyy/M/d H:m:s",
    "yyyy年M月d日",
    "yyyyMMdd",
    "yyyy-w",
];

/// 格式转换模板弹窗状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscapeDialogState {
    /// 各形近字模板勾选态（与 [`ESCAPE_TEMPLATES`] 对齐）。
    pub checked: Vec<bool>,
    /// 日期源格式下拉项。
    pub source_items: Vec<String>,
    /// 日期源格式选中下标。
    pub source_index: usize,
    /// 日期目标格式文本。
    pub target_text: String,
    /// 日期目标格式下拉项。
    pub target_items: Vec<String>,
    /// 正在编辑的段身份。
    pub target_identity: u64,
    /// 正在编辑的段来源轨。
    pub target_source: SegSource,
}

/// 格式转换模板应用结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscapeApplyOutcome {
    /// 合并后的替换规则全文。
    pub text: String,
    /// 实际新增行数。
    pub added: usize,
    /// 实际移除行数。
    pub removed: usize,
}

/// 一次性识别缓存键。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecognitionCacheKey {
    /// 图片路径。
    path: PathBuf,
    /// 文件字节数。
    file_len: u64,
    /// 文件修改时间。
    modified: SystemTime,
    /// 码内容净化策略。
    sanitize: bool,
}

/// 识别缓存条目（两轨均成功才写入）。
#[derive(Debug, Clone)]
struct CachedRecognitionEntry {
    /// 缓存键。
    key: RecognitionCacheKey,
    /// OCR 文字行。
    blocks: Vec<OcrTextBlock>,
    /// 矩阵码内容与位置。
    qr: Vec<WorkbenchQr>,
}

/// 工作台会话：从打开到关闭的全部内存状态。
pub struct RuleGenSession {
    /// 会话令牌：后台识别结果按令牌投递。
    pub token: u64,
    /// 打开输入基准。
    pub input: RuleGenOpenInput,
    /// 工作台模型。
    pub model: WorkbenchModel,
    /// 文字轨是否识别中。
    pub lines_loading: bool,
    /// 码轨是否识别中。
    pub qr_loading: bool,
    /// 文字轨错误文案。
    pub lines_error: Option<String>,
    /// 码轨错误文案。
    pub qr_error: Option<String>,
    /// 缓存键（打开时算好，供回测读取缓存与写回）。
    pub cache_key: Option<RecognitionCacheKey>,
    /// 最近一次成功识别（两轨均成功时保留），供测试弹窗预填。
    pub recognition: Option<(Vec<OcrTextBlock>, Vec<WorkbenchQr>)>,
    /// 最近一次成功的二维码识别结果（不依赖文字轨成败），供画布二维码叠层绘制。
    pub qr_result: Option<Vec<WorkbenchQr>>,
    /// 当前 Tab：0 识别文本、1 二维码文本。
    pub tab: usize,
    /// 文字轨「忽略通配」拖选模式。
    pub line_ignored_mode: bool,
    /// 码轨「忽略通配」拖选模式。
    pub qr_ignored_mode: bool,
    /// 文字轨「忽略未标」本次批量标记的行。
    pub line_ignore_unmarked_lines: Vec<usize>,
    /// 码轨「忽略未标」本次批量标记的区间。
    pub qr_ignore_unmarked_ranges: Option<Vec<FoldedRange>>,
    /// 行轨拖选会话。
    pub line_drag: Option<LineDrag>,
    /// 码轨拖选会话。
    pub qr_drag: Option<QrDrag>,
    /// 当前选中的段身份（图片叠层高亮）。
    pub selected_segment: Option<u64>,
    /// 字段池（启用字段）。
    pub field_pool: Vec<OcrLabelField>,
    /// 字段编码到展示名映射。
    pub field_names: BTreeMap<String, String>,
    /// 二级弹窗类别。
    pub sub_dialog: SubDialog,
    /// 消息层挂起动作。
    pub pending_message: Option<PendingMessageAction>,
    /// 二级弹窗 Esc 触发工作台放弃确认时暂存的上一层弹窗；
    /// 取消放弃后恢复该层（源动态层叠加语义）。
    pub pending_abandon_return: Option<SubDialog>,
    /// 回测弹窗状态。
    pub test: TestDialogState,
    /// 回测规则上下文（打开测试弹窗时固定）。
    pub test_rules: Vec<PlannedRule>,
    /// 回测识别主规则。
    pub test_ocr_master: Option<String>,
    /// 回测二维码主规则。
    pub test_qr_master: Option<String>,
    /// 格式转换模板弹窗状态。
    pub escape: Option<EscapeDialogState>,
    /// 确认配置结果弹窗状态。
    pub result: Option<ConfirmResultState>,
    /// 二维码内容输入弹窗状态。
    pub qr_input: Option<QrInputState>,
    /// 文字轨主规则回车提交已警示（失焦去重）。
    pub ocr_warned_on_commit: bool,
    /// 码轨主规则回车提交已警示（失焦去重）。
    pub qr_warned_on_commit: bool,
    /// 已加载的参考图。
    pub image: Option<Image>,
    /// 参考图像素宽。
    pub image_width: f32,
    /// 参考图像素高。
    pub image_height: f32,
}

/// 二维码内容输入弹窗状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrInputState {
    /// 编辑目标（`None` = 新增）。
    pub index: Option<usize>,
    /// 输入框显示文本（控制字符已转义）。
    pub text: String,
    /// 是否显示空白错误。
    pub error_visible: bool,
}

/// 工作台关闭动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDecision {
    /// 直接关闭（无未保存工作、查看模式或识别中）。
    CloseNow,
    /// 弹放弃确认。
    ConfirmAbandon,
}

impl RuleGenSession {
    /// 按打开输入与字段池构造会话。
    ///
    /// 形参 `token`：会话令牌；
    /// 形参 `input`：打开输入基准；
    /// 形参 `field_pool`：启用目标字段池。
    pub fn new(token: u64, input: RuleGenOpenInput, field_pool: Vec<OcrLabelField>) -> Self {
        let field_names = field_pool
            .iter()
            .map(|field| (field.field_code.clone(), field.field_name.clone()))
            .collect();
        Self {
            token,
            input,
            model: WorkbenchModel::new(),
            lines_loading: false,
            qr_loading: false,
            lines_error: None,
            qr_error: None,
            cache_key: None,
            recognition: None,
            qr_result: None,
            tab: 0,
            line_ignored_mode: false,
            qr_ignored_mode: false,
            line_ignore_unmarked_lines: Vec::new(),
            qr_ignore_unmarked_ranges: None,
            line_drag: None,
            qr_drag: None,
            selected_segment: None,
            field_pool,
            field_names,
            sub_dialog: SubDialog::None,
            pending_message: None,
            pending_abandon_return: None,
            test: TestDialogState::default(),
            test_rules: Vec::new(),
            test_ocr_master: None,
            test_qr_master: None,
            escape: None,
            result: None,
            qr_input: None,
            ocr_warned_on_commit: false,
            qr_warned_on_commit: false,
            image: None,
            image_width: 0.0,
            image_height: 0.0,
        }
    }
}

/// 字段编码对应的展示名（映射缺失回落编码本身）。
///
/// 形参 `field_names`：字段编码到展示名映射；
/// 形参 `code`：字段编码。
pub fn field_name(field_names: &BTreeMap<String, String>, code: &str) -> String {
    field_names
        .get(code)
        .cloned()
        .unwrap_or_else(|| code.to_owned())
}

/// 按净化策略映射码内容列表（SANITIZE 逐条剥离；RAW 原样透传）。
///
/// 形参 `raw`：引擎原始内容列表；
/// 形参 `sanitize`：是否净化。
pub fn apply_sanitize_policy(raw: Vec<String>, sanitize: bool) -> Vec<String> {
    if !sanitize {
        return raw;
    }
    raw.into_iter()
        .map(|content| sanitize_qr_content(Some(&content)))
        .collect()
}

/// 归一化手动二维码内容：先还原显示转义，再按净化策略映射，空白返回 `None`。
///
/// 形参 `text`：输入框显示文本（可含 `\x{XX}` 显示转义）；
/// 形参 `sanitize`：是否净化。
pub fn normalize_manual_qr_content(text: &str, sanitize: bool) -> Option<String> {
    let restored = unescape_control_from_display(Some(text));
    let mapped = apply_sanitize_policy(vec![restored], sanitize)
        .into_iter()
        .next()
        .unwrap_or_default();
    (!java_is_blank(&mapped)).then_some(mapped)
}

/// 只剥首尾可见空白（Java `isWhitespace && !isISOControl`），保留控制字符。
///
/// 形参 `text`：待清理文本。
pub fn trim_visible_blank(text: &str) -> &str {
    let is_visible_blank = |ch: char| {
        java_is_whitespace(ch) && !matches!(ch, '\u{0000}'..='\u{001F}' | '\u{007F}'..='\u{009F}')
    };
    let start = text
        .char_indices()
        .find(|(_, ch)| !is_visible_blank(*ch))
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    let end = text
        .char_indices()
        .rev()
        .find(|(_, ch)| !is_visible_blank(*ch))
        .map(|(index, ch)| index + ch.len_utf8())
        .unwrap_or(start);
    text.get(start..end).unwrap_or("")
}

/// 组引用 token（`$n` 数字或 `$组名` 命名；`$$` 字面量不计）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum GroupRefToken {
    /// 数字组引用：组号与原始 token 文本。
    Number {
        /// 组号（溢出 `u64` 时为 `None`）。
        value: Option<u64>,
        /// 原始 token（含 `$`）。
        token: String,
    },
    /// 命名组引用：组名与原始 token 文本。
    Named {
        /// 组名。
        name: String,
        /// 原始 token（含 `$`）。
        token: String,
    },
}

/// 扫描提取表达式中的组引用 token（对齐 `RegexGroups.GROUP_REF_PATTERN`）。
///
/// 形参 `expression`：提取表达式原文。
fn scan_group_refs(expression: &str) -> Vec<GroupRefToken> {
    let chars: Vec<char> = expression.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        if chars[index] != '$' {
            index += 1;
            continue;
        }
        if chars.get(index + 1) == Some(&'$') {
            index += 2;
            continue;
        }
        let start = index;
        let mut cursor = index + 1;
        if cursor < chars.len() && chars[cursor].is_ascii_digit() {
            while cursor < chars.len() && chars[cursor].is_ascii_digit() {
                cursor += 1;
            }
            let digits: String = chars[start + 1..cursor].iter().collect();
            tokens.push(GroupRefToken::Number {
                value: digits.parse::<u64>().ok(),
                token: format!("${digits}"),
            });
            index = cursor;
            continue;
        }
        if cursor < chars.len() && chars[cursor].is_ascii_alphabetic() {
            while cursor < chars.len() && chars[cursor].is_ascii_alphanumeric() {
                cursor += 1;
            }
            let name: String = chars[start + 1..cursor].iter().collect();
            tokens.push(GroupRefToken::Named {
                name: name.clone(),
                token: format!("${name}"),
            });
            index = cursor;
            continue;
        }
        index += 1;
    }
    tokens
}

/// 构造「组名 -> 引用 token 原形态」映射（回显往返保真）。
///
/// 形参 `master`：该轨主规则（数字 token 的组号解析基准）；
/// 形参 `expressions`：该轨全部提取表达式。
pub fn build_group_to_ref_map(master: &str, expressions: &[String]) -> BTreeMap<String, String> {
    let mut number_to_name: BTreeMap<u64, String> = BTreeMap::new();
    if !java_is_blank(master)
        && let Ok(regex) = JavaRegex::compile(master)
    {
        for (index, name) in regex.capture_names().into_iter().enumerate() {
            if index > 0
                && let Some(name) = name
            {
                number_to_name.insert(index as u64, name);
            }
        }
    }
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for expression in expressions {
        for token in scan_group_refs(expression) {
            match token {
                GroupRefToken::Number {
                    value: Some(value),
                    token,
                } => {
                    if let Some(name) = number_to_name.get(&value) {
                        out.entry(name.clone()).or_insert(token);
                    }
                }
                GroupRefToken::Number { value: None, .. } => {}
                GroupRefToken::Named { name, token } => {
                    out.entry(name).or_insert(token);
                }
            }
        }
    }
    out
}

/// 收集单条规则单轨的提取表达式与组名映射（首见优先）。
///
/// 形参 `expression`：该轨提取表达式；
/// 形参 `field`：目标字段编码；
/// 形参 `escape`：替换规则；
/// 形参 `expressions`：表达式收集容器；
/// 形参 `group_to_field`：组名 -> 字段映射；
/// 形参 `group_to_escape`：组名 -> 替换规则映射。
fn collect_rule_refs(
    expression: Option<&str>,
    field: Option<&str>,
    escape: Option<&str>,
    expressions: &mut Vec<String>,
    group_to_field: &mut BTreeMap<String, String>,
    group_to_escape: &mut BTreeMap<String, String>,
) {
    let Some(expression) = expression else {
        return;
    };
    if java_is_blank(expression) {
        return;
    }
    let Some(field) = field else {
        return;
    };
    if java_is_blank(field) {
        return;
    }
    expressions.push(expression.to_owned());
    for token in scan_group_refs(expression) {
        if let GroupRefToken::Named { name, .. } = token {
            group_to_field
                .entry(name.clone())
                .or_insert_with(|| field.to_owned());
            group_to_escape
                .entry(name)
                .or_insert_with(|| escape.unwrap_or_default().to_owned());
        }
    }
}

/// 按命名组捕获区间回显段（识别行/码内容共用）。
///
/// 形参 `model`：工作台模型；
/// 形参 `source`：段来源轨；
/// 形参 `source_index`：行索引或码索引；
/// 形参 `regex`：主规则正则；
/// 形参 `text`：匹配文本；
/// 形参 `snapshot`：已命中快照；
/// 形参 `group_to_field`：组名 -> 字段映射；
/// 形参 `group_to_escape`：组名 -> 替换规则映射；
/// 形参 `group_to_ref`：组名 -> 引用 token 原形态映射（缺失回落 `$组名`）。
#[allow(clippy::too_many_arguments)]
fn reproduce_segments(
    model: &mut WorkbenchModel,
    source: SegSource,
    source_index: usize,
    regex: &JavaRegex,
    snapshot: &MatchSnapshot,
    group_to_field: &BTreeMap<String, String>,
    group_to_escape: &BTreeMap<String, String>,
    group_to_ref: &BTreeMap<String, String>,
) {
    let _ = snapshot;
    let text = match source {
        SegSource::Line => model
            .line_track()
            .text(source_index)
            .unwrap_or_default()
            .to_owned(),
        SegSource::Qr => model.selected_qr_content().to_owned(),
    };
    let Some(matched) = regex.find(&text) else {
        return;
    };
    for name in regex.capture_names().into_iter().flatten() {
        let Some((start, end)) = matched.group_named_span(&name) else {
            continue;
        };
        if end <= start {
            continue;
        }
        let fallback = format!("${name}");
        let reference = group_to_ref.get(&name).unwrap_or(&fallback);
        model.reproduce_segment(
            source,
            source_index,
            start,
            end,
            Some(&name),
            group_to_field.get(&name).map(String::as_str),
            Some(reference),
            group_to_escape.get(&name).map(String::as_str),
        );
    }
}

/// 反解单条行规则的忽略通配区间并回显。
///
/// 形参 `model`：工作台模型；
/// 形参 `line_index`：行索引；
/// 形参 `line_rule`：行规则正则。
fn reproduce_line_ignored_range(model: &mut WorkbenchModel, line_index: usize, line_rule: &str) {
    if java_is_blank(line_rule) {
        return;
    }
    let Some(text) = model.line_track().text(line_index) else {
        return;
    };
    let text = text.to_owned();
    for range in revert_ignored_ranges(line_rule, &text) {
        model.reproduce_ignored_range(SegSource::Line, line_index, range.start, range.end);
    }
}

/// 反解单条行规则的命名组为段并回显。
///
/// 形参 `model`：工作台模型；
/// 形参 `line_index`：行索引；
/// 形参 `line_rule`：行规则正则；
/// 形参 `group_to_field`：组名 -> 字段映射；
/// 形参 `group_to_escape`：组名 -> 替换规则映射；
/// 形参 `group_to_ref`：组名 -> 引用 token 映射。
fn reproduce_line_segments(
    model: &mut WorkbenchModel,
    line_index: usize,
    line_rule: &str,
    group_to_field: &BTreeMap<String, String>,
    group_to_escape: &BTreeMap<String, String>,
    group_to_ref: &BTreeMap<String, String>,
) {
    if java_is_blank(line_rule) {
        return;
    }
    let Ok(regex) = JavaRegex::compile(line_rule) else {
        return;
    };
    let Some(text) = model.line_track().text(line_index) else {
        return;
    };
    let text = text.to_owned();
    let Some(snapshot) = regex.find_snapshot(&text) else {
        return;
    };
    reproduce_segments(
        model,
        SegSource::Line,
        line_index,
        &regex,
        &snapshot,
        group_to_field,
        group_to_escape,
        group_to_ref,
    );
}

/// 从起始行向后寻找首个能被片段正则命中的识别行。
///
/// 形参 `model`：工作台模型；
/// 形参 `chunk`：锚点片段正则；
/// 形参 `from`：起始行（含）。
fn find_anchor_line(model: &WorkbenchModel, chunk: &str, from: usize) -> Option<usize> {
    let regex = JavaRegex::compile(chunk).ok()?;
    (from..model.line_count()).find(|&index| {
        model
            .line_track()
            .text(index)
            .is_some_and(|text| regex.is_match(text))
    })
}

/// 按存量主规则与子表引用回显工作台（打开识别结果后调用）。
///
/// 形参 `model`：工作台模型（已载入识别行/码）；
/// 形参 `rules`：存量规则基准；
/// 形参 `ocr_master`：存量识别匹配规则；
/// 形参 `qr_master`：存量二维码匹配规则。
pub fn reproduce_existing(
    model: &mut WorkbenchModel,
    rules: &[OcrLabelTplRule],
    ocr_master: &str,
    qr_master: &str,
) {
    let has_ocr_master = !java_is_blank(ocr_master);
    let has_qr_master = !java_is_blank(qr_master);
    if rules.is_empty() && !has_ocr_master && !has_qr_master {
        return;
    }
    let mut group_to_field_line = BTreeMap::new();
    let mut group_to_escape_line = BTreeMap::new();
    let mut group_to_field_qr = BTreeMap::new();
    let mut group_to_escape_qr = BTreeMap::new();
    let mut ocr_expressions = Vec::new();
    let mut qr_expressions = Vec::new();
    for rule in rules {
        collect_rule_refs(
            rule.ocr_expression.as_deref(),
            Some(rule.target_field.as_str()),
            rule.escape_expression.as_deref(),
            &mut ocr_expressions,
            &mut group_to_field_line,
            &mut group_to_escape_line,
        );
        collect_rule_refs(
            rule.qrcode_expression.as_deref(),
            Some(rule.target_field.as_str()),
            rule.escape_expression.as_deref(),
            &mut qr_expressions,
            &mut group_to_field_qr,
            &mut group_to_escape_qr,
        );
    }
    let group_to_ref_line = build_group_to_ref_map(ocr_master, &ocr_expressions);
    let group_to_ref_qr = build_group_to_ref_map(qr_master, &qr_expressions);

    if has_ocr_master {
        let anchor_mode = ocr_master.contains(ANCHOR_GAP);
        model.set_ocr_anchor_mode(anchor_mode);
        model.manual_edit_ocr_rule(Some(ocr_master));
        if model.line_count() > 0 {
            if anchor_mode {
                let mut cursor = 0usize;
                for chunk in ocr_master.split(ANCHOR_GAP) {
                    if java_is_blank(chunk) {
                        continue;
                    }
                    let Some(line_index) = find_anchor_line(model, chunk, cursor) else {
                        continue;
                    };
                    reproduce_line_segments(
                        model,
                        line_index,
                        chunk,
                        &group_to_field_line,
                        &group_to_escape_line,
                        &group_to_ref_line,
                    );
                    reproduce_line_ignored_range(model, line_index, chunk);
                    cursor = line_index + 1;
                }
                if ocr_master == model.auto_ocr_master_rule() {
                    model.reset_ocr_master_rule_to_auto();
                }
            } else {
                let parts: Vec<&str> = ocr_master.split("\\n").collect();
                for (line_index, part) in parts.iter().enumerate().take(model.line_count()) {
                    reproduce_line_segments(
                        model,
                        line_index,
                        part,
                        &group_to_field_line,
                        &group_to_escape_line,
                        &group_to_ref_line,
                    );
                    reproduce_line_ignored_range(model, line_index, part);
                }
            }
        }
    }

    if has_qr_master && model.qr_count() > 0 {
        let Ok(regex) = JavaRegex::compile(qr_master) else {
            return;
        };
        for index in 0..model.qr_count() {
            let content = model.qr_contents()[index].to_owned();
            let Some(snapshot) = regex.find_snapshot(&content) else {
                continue;
            };
            model.select_qr(index);
            model.manual_edit_qr_rule(Some(qr_master));
            reproduce_segments(
                model,
                SegSource::Qr,
                index,
                &regex,
                &snapshot,
                &group_to_field_qr,
                &group_to_escape_qr,
                &group_to_ref_qr,
            );
            for range in revert_ignored_ranges(qr_master, &content) {
                model.reproduce_ignored_range(SegSource::Qr, index, range.start, range.end);
            }
            break;
        }
    }
}

/// 已存二维码主规则无码命中时的待补录回显（空码卡 + 主规则手改锁）。
///
/// 形参 `model`：工作台模型；
/// 形参 `saved`：存量二维码匹配规则。
pub fn present_saved_qr_rule_for_manual_entry(model: &mut WorkbenchModel, saved: &str) {
    if java_is_blank(saved) {
        return;
    }
    let Ok(regex) = JavaRegex::compile(saved) else {
        return;
    };
    if model
        .qr_contents()
        .into_iter()
        .any(|content| !content.is_empty() && regex.is_match(content))
    {
        return;
    }
    let placeholder = (0..model.qr_count())
        .find(|&index| model.is_qr_manual(index) && model.qr_contents()[index].is_empty());
    match placeholder {
        Some(index) => {
            model.select_qr(index);
        }
        None => {
            model.add_qr_content("");
        }
    }
    model.manual_edit_qr_rule(Some(saved));
}

/// 手动补录/替换选中码内容后按已存主规则恢复段配置。
///
/// 形参 `model`：工作台模型；
/// 形参 `rules`：存量规则基准；
/// 形参 `saved`：存量二维码匹配规则。
pub fn reproduce_saved_qr_marks_on_selected(
    model: &mut WorkbenchModel,
    rules: &[OcrLabelTplRule],
    saved: &str,
) {
    if java_is_blank(saved) || model.selected_qr_index().is_none() {
        return;
    }
    let Ok(regex) = JavaRegex::compile(saved) else {
        return;
    };
    let content = model.selected_qr_content().to_owned();
    let Some(snapshot) = regex.find_snapshot(&content) else {
        return;
    };
    let mut group_to_field = BTreeMap::new();
    let mut group_to_escape = BTreeMap::new();
    let mut expressions = Vec::new();
    for rule in rules {
        collect_rule_refs(
            rule.qrcode_expression.as_deref(),
            Some(rule.target_field.as_str()),
            rule.escape_expression.as_deref(),
            &mut expressions,
            &mut group_to_field,
            &mut group_to_escape,
        );
    }
    let group_to_ref = build_group_to_ref_map(saved, &expressions);
    model.manual_edit_qr_rule(Some(saved));
    reproduce_segments(
        model,
        SegSource::Qr,
        model.selected_qr_index().unwrap_or(0),
        &regex,
        &snapshot,
        &group_to_field,
        &group_to_escape,
        &group_to_ref,
    );
    for range in revert_ignored_ranges(saved, &content) {
        model.reproduce_ignored_range(
            SegSource::Qr,
            model.selected_qr_index().unwrap_or(0),
            range.start,
            range.end,
        );
    }
}

/// 主规则手改反解重建的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResyncOutcome {
    /// 逐条警示文案（未命中/数字组）。
    pub warnings: Vec<String>,
}

/// 反解重建行轨标记（手改主规则回车提交后调用）。
///
/// 形参 `model`：工作台模型；
/// 形参 `master`：手改后的主规则全文。
pub fn resync_line_marks(model: &mut WorkbenchModel, master: &str) -> ResyncOutcome {
    let mut outcome = ResyncOutcome::default();
    if java_is_blank(master) {
        return outcome;
    }
    let snapshot = model.segment_config_snapshot(SegSource::Line);
    if master.contains(ANCHOR_GAP) {
        let mut cursor = 0usize;
        let mut unresolved = 0usize;
        let mut numeric_groups = 0usize;
        for chunk in master.split(ANCHOR_GAP) {
            if java_is_blank(chunk) {
                continue;
            }
            let Some(line_index) = find_anchor_line(model, chunk, cursor) else {
                unresolved += 1;
                continue;
            };
            if let Some(numeric) = rebuild_line_marks(model, line_index, chunk, &snapshot) {
                numeric_groups += numeric;
            }
            cursor = line_index + 1;
        }
        if unresolved > 0 {
            outcome.warnings.push(format!(
                "{unresolved} 个锚点片段未命中识别行,对应标记未同步"
            ));
        }
        push_numeric_warning(&mut outcome.warnings, numeric_groups);
        return outcome;
    }
    let parts: Vec<&str> = master.split("\\n").collect();
    let mut missed = Vec::new();
    let mut numeric_groups = 0usize;
    for (line_index, part) in parts.iter().enumerate().take(model.line_count()) {
        if java_is_blank(part) {
            continue;
        }
        match rebuild_line_marks(model, line_index, part, &snapshot) {
            Some(numeric) => numeric_groups += numeric,
            None => missed.push(line_index + 1),
        }
    }
    if !missed.is_empty() {
        let lines = missed
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("、");
        outcome
            .warnings
            .push(format!("第 {lines} 行未命中手改正则,该行标记未同步"));
    }
    push_numeric_warning(&mut outcome.warnings, numeric_groups);
    outcome
}

/// 追加数字组警示（数字组无组名身份，无法建段）。
///
/// 形参 `warnings`：警示列表；
/// 形参 `numeric_groups`：未同步的数字组数。
fn push_numeric_warning(warnings: &mut Vec<String>, numeric_groups: usize) {
    if numeric_groups > 0 {
        warnings.push(format!(
            "{numeric_groups} 个数字组未同步(数字组无组名身份,无法建段)"
        ));
    }
}

/// 按单行片段命中结果重建该行标记（清空后按命名组/忽略通配反解）。
///
/// 形参 `model`：工作台模型；
/// 形参 `line_index`：目标行；
/// 形参 `line_rule`：行片段正则；
/// 形参 `snapshot`：反解前的行轨段配置快照。
/// 返回片段中数字组数量；片段非法或未命中返回 `None`（调用方保留原标记）。
fn rebuild_line_marks(
    model: &mut WorkbenchModel,
    line_index: usize,
    line_rule: &str,
    snapshot: &BTreeMap<String, SegmentConfig>,
) -> Option<usize> {
    let regex = JavaRegex::compile(line_rule).ok()?;
    let text = model
        .line_track()
        .text(line_index)
        .unwrap_or_default()
        .to_owned();
    let matched = regex.find(&text)?;
    let names = regex.capture_names();
    let numeric_groups = names.iter().skip(1).filter(|name| name.is_none()).count();
    model.clear_line_marks_for_rebuild(line_index);
    for (group_index, name) in names.into_iter().enumerate() {
        let Some(name) = name else {
            continue;
        };
        let Some((start, end)) = matched.group_named_span(&name) else {
            continue;
        };
        let _ = group_index;
        if end <= start {
            continue;
        }
        let config = snapshot.get(&name);
        let segment = model.reproduce_segment(
            SegSource::Line,
            line_index,
            start,
            end,
            Some(&name),
            config.and_then(|config| config.field.as_deref()),
            None,
            config.and_then(|config| config.escape.as_deref()),
        );
        if let (Some(segment), Some(config)) = (&segment, config) {
            model.restore_segment_tier(segment, config.tier);
        }
    }
    for range in revert_ignored_ranges(line_rule, &text) {
        model.reproduce_ignored_range(SegSource::Line, line_index, range.start, range.end);
    }
    Some(numeric_groups)
}

/// 反解重建码轨标记（手改主表码规则回车提交后调用）。
///
/// 形参 `model`：工作台模型；
/// 形参 `rule`：手改后的主表码规则。
pub fn resync_qr_marks(model: &mut WorkbenchModel, rule: &str) -> ResyncOutcome {
    let mut outcome = ResyncOutcome::default();
    let Some(selected) = model.selected_qr_index() else {
        return outcome;
    };
    if java_is_blank(rule) {
        return outcome;
    }
    let content = model.selected_qr_content().to_owned();
    let Ok(regex) = JavaRegex::compile(rule) else {
        outcome
            .warnings
            .push("该码手改正则编译失败,标记未同步".to_owned());
        return outcome;
    };
    let Some(matched) = regex.find(&content) else {
        outcome
            .warnings
            .push("该码未命中手改正则,标记未同步".to_owned());
        return outcome;
    };
    let snapshot = model.segment_config_snapshot(SegSource::Qr);
    let names = regex.capture_names();
    let numeric_groups = names.iter().skip(1).filter(|name| name.is_none()).count();
    model.clear_qr_marks_for_rebuild();
    for name in names.into_iter().flatten() {
        let Some((start, end)) = matched.group_named_span(&name) else {
            continue;
        };
        if end <= start {
            continue;
        }
        let config = snapshot.get(&name);
        let segment = model.reproduce_segment(
            SegSource::Qr,
            selected,
            start,
            end,
            Some(&name),
            config.and_then(|config| config.field.as_deref()),
            None,
            config.and_then(|config| config.escape.as_deref()),
        );
        if let (Some(segment), Some(config)) = (&segment, config) {
            model.restore_segment_tier(segment, config.tier);
        }
    }
    for range in revert_ignored_ranges(rule, &content) {
        model.reproduce_ignored_range(SegSource::Qr, selected, range.start, range.end);
    }
    push_numeric_warning(&mut outcome.warnings, numeric_groups);
    outcome
}

/// 失配警示文案（引用按首次出现去重，多引用以「、」连接）。
///
/// 形参 `position_prefix`：位置前缀（如 `行 1 的`、`二维码`）；
/// 形参 `mismatches`：引用不可寻址的段。
pub fn format_ref_mismatch_warning(
    position_prefix: &str,
    mismatches: &[&SegmentEntry],
) -> Option<String> {
    if mismatches.is_empty() {
        return None;
    }
    let mut refs = Vec::new();
    for segment in mismatches {
        let reference = segment.extraction_ref();
        let reference = if java_is_blank(reference) {
            "$?"
        } else {
            reference
        };
        if !refs.iter().any(|existing: &String| existing == reference) {
            refs.push(reference.to_owned());
        }
    }
    Some(format!(
        "{position_prefix}匹配规则已手改,但提取引用 {} 在该正则中不存在(识别时将取空),请调整组名或重新选段",
        refs.join("、")
    ))
}

/// 正则输入框失焦时是否执行引用失配警示。
///
/// 形参 `field_text`：输入框当前文本；
/// 形参 `committed_rule`：模型已提交值；
/// 形参 `warned_on_commit`：回车提交链是否已警示。
pub fn should_warn_ref_mismatch_on_focus_lost(
    field_text: Option<&str>,
    committed_rule: &str,
    warned_on_commit: bool,
) -> bool {
    field_text.is_some_and(|text| text == committed_rule) && !warned_on_commit
}

/// 计算跨行拖选中第 `line` 行的选中区间。
///
/// 形参 `line_texts`：各行文本（UTF-16 偏移基准）；
/// 形参 `anchor_line`：锚点行；
/// 形参 `anchor_offset`：锚点偏移；
/// 形参 `current_line`：当前行；
/// 形参 `current_offset`：当前偏移。
/// 返回按行序排列的 `(行索引, 起始偏移, 结束偏移)`；零宽行跳过。
pub fn cross_line_ranges(
    line_texts: &[String],
    anchor_line: usize,
    anchor_offset: usize,
    current_line: usize,
    current_offset: usize,
) -> Vec<(usize, usize, usize)> {
    let Some(from) = [anchor_line, current_line].into_iter().min() else {
        return Vec::new();
    };
    let to = anchor_line
        .max(current_line)
        .min(line_texts.len().saturating_sub(1));
    let mut ranges = Vec::new();
    for (line_index, text) in line_texts.iter().enumerate().take(to + 1).skip(from) {
        let len = Utf16Str::from_str(text).len();
        let clamp = |offset: usize| offset.min(len);
        let (start, end) = if from == to {
            (
                clamp(anchor_offset.min(current_offset)),
                clamp(anchor_offset.max(current_offset)),
            )
        } else if line_index == from {
            let start = if line_index == anchor_line {
                clamp(anchor_offset)
            } else {
                clamp(current_offset)
            };
            (start, len)
        } else if line_index == to {
            let end = if line_index == anchor_line {
                clamp(anchor_offset)
            } else {
                clamp(current_offset)
            };
            (0, end)
        } else {
            (0, len)
        };
        if end > start {
            ranges.push((line_index, start, end));
        }
    }
    ranges
}

/// 字符在等宽网格中的显示宽度（CJK/emoji 双宽，其余单宽；不可见格式字符按 `\x{XX}`
/// 转义后的字符数计宽）。
///
/// 形参 `ch`：字符。
pub fn char_cell_width(ch: char) -> f32 {
    let code = ch as u32;
    let wide = matches!(
        code,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    );
    if wide {
        CHAR_CELL_WIDE
    } else {
        CHAR_CELL_NARROW
    }
}

/// 返回字符的显示文本：不可见格式字符显示为 `\x{XX}`，其余原样。
///
/// 形参 `ch`：字符。
fn display_char(ch: char) -> String {
    if is_invisible_format_char(ch as u32) {
        format!("\\x{{{:02X}}}", ch as u32)
    } else {
        ch.to_string()
    }
}

/// 返回字符在等宽网格中的显示宽度：转义文本按其字符数 × 单宽计算。
///
/// 形参 `ch`：字符。
fn display_char_width(ch: char) -> f32 {
    if is_invisible_format_char(ch as u32) {
        display_char(ch).chars().count() as f32 * CHAR_CELL_NARROW
    } else {
        char_cell_width(ch)
    }
}

/// 按 `\n` 拆分文本行；末尾换行不产生额外的空尾行（对齐源 FlowPane 构建循环）。
///
/// 形参 `text`：待拆分文本。
fn text_rows(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut rows: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        rows.pop();
    }
    rows
}

/// 文本在网格中的显示行数；空文本按一行占位高度参与拖选映射。
///
/// 形参 `text`：行文本。
fn visual_row_count(text: &str) -> usize {
    text_rows(text).len().max(1)
}

/// 文本在网格中的显示高度（像素）。
///
/// 形参 `text`：行文本。
fn line_visual_height(text: &str) -> f32 {
    visual_row_count(text) as f32 * LINE_ROW_HEIGHT
}

/// 把行内像素坐标换算为 UTF-16 偏移（按 `\n` 行与字符边界命中）。
///
/// 形参 `text`：行文本；
/// 形参 `x`：相对行左缘的像素偏移；
/// 形参 `y`：相对行顶部的像素偏移。
pub fn offset_at_xy(text: &str, x: f32, y: f32) -> usize {
    let rows = text_rows(text);
    if rows.is_empty() {
        return 0;
    }
    let row = ((y.max(0.0) / LINE_ROW_HEIGHT).floor() as usize).min(rows.len() - 1);
    let row_start: usize = rows
        .iter()
        .take(row)
        .map(|row| Utf16Str::from_str(row).len() + 1)
        .sum();
    row_start + offset_at_x(rows[row], x)
}

/// 把行内像素 x 坐标换算为 UTF-16 偏移（单行/首行调用兼容入口）。
///
/// 形参 `text`：行文本；
/// 形参 `x`：相对行左缘的像素偏移。
pub fn offset_at_x(text: &str, x: f32) -> usize {
    let mut offset = 0usize;
    let mut left = 0.0f32;
    for ch in text.chars() {
        let width = display_char_width(ch);
        let boundary = left + width / 2.0;
        if x < boundary {
            return offset;
        }
        offset += ch.len_utf16();
        left += width;
    }
    offset
}

/// 按相对起始行的纵向位移推算拖选目标行与目标行内 y。
///
/// 形参 `anchor_line`：锚点行；
/// 形参 `y`：相对锚点行顶部的像素位移（可越出）；
/// 形参 `line_texts`：各行文本（用于多行文本的可变行高）。
pub fn dragged_line_at(anchor_line: usize, y: f32, line_texts: &[String]) -> (usize, f32) {
    if line_texts.is_empty() {
        return (0, 0.0);
    }
    let mut line = anchor_line.min(line_texts.len() - 1);
    if y >= 0.0 {
        let mut offset = y;
        loop {
            let height = line_visual_height(&line_texts[line]);
            if offset < height + LINE_ROW_GAP / 2.0 || line + 1 >= line_texts.len() {
                return (line, offset.clamp(0.0, (height - 1.0).max(0.0)));
            }
            offset -= height + LINE_ROW_GAP;
            line += 1;
        }
    }

    // 向上：先跨过锚点行上方的间隙，再按前一行的高度定位行内 y。
    let mut distance = -y;
    while line > 0 {
        if distance <= LINE_ROW_GAP / 2.0 {
            return (line, 0.0);
        }
        distance -= LINE_ROW_GAP;
        line -= 1;
        let height = line_visual_height(&line_texts[line]);
        if distance < height + LINE_ROW_GAP / 2.0 {
            return (line, (height - distance).max(0.0));
        }
        distance -= height;
    }
    (line, 0.0)
}

/// 确认前的配置违规文案（段未选目标字段）。
///
/// 形参 `model`：工作台模型。
pub fn confirm_violations(model: &WorkbenchModel) -> Vec<String> {
    let mut violations = Vec::new();
    for line_index in 0..model.line_count() {
        for segment in model.segments_of(line_index).unwrap_or_default() {
            if segment.field().is_none_or(java_is_blank) {
                violations.push(format!(
                    "行 {} 选中的『{}』还没有选择目标字段",
                    line_index + 1,
                    segment.display()
                ));
            }
        }
    }
    for segment in model.qr_segments() {
        if segment.field().is_none_or(java_is_blank) {
            violations.push(format!(
                "二维码片段『{}』还没有选择目标字段",
                segment.display()
            ));
        }
    }
    violations
}

/// 违规汇总文案（工作台内错误通知）。
///
/// 形参 `violations`：违规项列表。
pub fn violation_message(violations: &[String]) -> String {
    format!(
        "还有 {} 处需要处理: {}",
        violations.len(),
        violations.join("; ")
    )
}

/// 构建确认计划（段条目模型喂入确认收集器，双主规则由合成器提供）。
///
/// 形参 `model`：工作台模型；
/// 形参 `existing_rules`：存量规则基准；
/// 形参 `existing_ocr`：存量识别匹配规则；
/// 形参 `existing_qr`：存量二维码匹配规则。
pub fn build_confirm_plan(
    model: &WorkbenchModel,
    existing_rules: &[OcrLabelTplRule],
    existing_ocr: &str,
    existing_qr: &str,
) -> ConfirmPlan {
    let ocr_master = model.compose_ocr_master_rule();
    let qr_master = model.compose_qr_master_rule();
    let mut collector = ConfirmCollector::new();
    collector.add_model_sources(model, &ocr_master, &qr_master);
    if model.has_ocr_rules() {
        collector.set_ocr_master_rule(Some(&ocr_master));
    }
    if model.has_qr_rules() {
        collector.set_qr_master_rule(Some(&qr_master), model.qr_master_rule_hit_count());
    }
    let baseline = baseline_rules(existing_rules);
    collector.build(&baseline, existing_ocr, existing_qr)
}

/// 把存量实体规则转换为确认收集基准。
///
/// 形参 `rules`：存量规则。
pub fn baseline_rules(rules: &[OcrLabelTplRule]) -> Vec<RuleBase> {
    rules
        .iter()
        .map(|rule| RuleBase {
            target_field: Some(rule.target_field.clone()),
            ocr_expression: rule.ocr_expression.clone(),
            qrcode_expression: rule.qrcode_expression.clone(),
            escape_expression: rule.escape_expression.clone(),
            remark: rule.remark.clone(),
        })
        .collect()
}

/// 应用确认计划到详情草稿后的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyPlanOutcome {
    /// 实际变更条数。
    pub changed_count: usize,
    /// 首个变更规则在草稿规则表中的下标。
    pub first_changed_index: Option<usize>,
    /// 主规则改写后的引用校验告警。
    pub warnings: Vec<String>,
}

/// 按字段级覆盖语义把确认计划写回详情草稿（不落库，仅内存）。
///
/// 形参 `draft`：详情草稿；
/// 形参 `existing_rules`：打开工作台时的存量规则基准（apply_to 基准）；
/// 形参 `plan`：确认计划。
pub fn apply_plan_to_draft(
    draft: &mut DetailDraft,
    existing_rules: &[OcrLabelTplRule],
    plan: &ConfirmPlan,
) -> ApplyPlanOutcome {
    let baseline = baseline_rules(existing_rules);
    let summary = plan.apply_to(&baseline);
    let mut next_rules: Vec<OcrLabelTplRule> = Vec::with_capacity(summary.rules.len());
    for applied in &summary.rules {
        match applied
            .existing_index
            .and_then(|index| existing_rules.get(index))
        {
            Some(source) => {
                let mut rule = source.clone();
                rule.ocr_expression = applied.ocr_expression.clone();
                rule.qrcode_expression = applied.qrcode_expression.clone();
                rule.escape_expression = applied.escape_expression.clone();
                next_rules.push(rule);
            }
            None => next_rules.push(OcrLabelTplRule {
                id: 0,
                template_id: 0,
                target_field: applied.target_field.clone().unwrap_or_default(),
                ocr_expression: applied.ocr_expression.clone(),
                escape_expression: applied.escape_expression.clone(),
                qrcode_expression: applied.qrcode_expression.clone(),
                enabled: true,
                remark: None,
                created_by: String::new(),
                created_at: String::new(),
                updated_by: String::new(),
                updated_at: String::new(),
            }),
        }
    }
    let first_changed_index = summary.changed_fields.first().and_then(|field| {
        next_rules
            .iter()
            .position(|rule| &rule.target_field == field)
    });
    draft.rules = next_rules;
    if let Some(master) = &plan.ocr_master_rule_plan {
        draft.ocr_match_rule = master.new_value.clone().unwrap_or_default();
    }
    if let Some(master) = &plan.qr_master_rule_plan {
        draft.qrcode_match_rule = master.new_value.clone().unwrap_or_default();
    }
    let warnings = warnings_after_master_rewrite(
        &draft.rules,
        &draft.ocr_match_rule,
        &draft.qrcode_match_rule,
    );
    draft.mark_dirty();
    ApplyPlanOutcome {
        changed_count: summary.changed_count(),
        first_changed_index,
        warnings,
    }
}

/// 主规则改写后重算存量规则引用校验并逐条告警（不阻断保存）。
///
/// 形参 `rules`：应用后的规则表；
/// 形参 `ocr_master`：应用后的识别匹配规则；
/// 形参 `qr_master`：应用后的二维码匹配规则。
pub fn warnings_after_master_rewrite(
    rules: &[OcrLabelTplRule],
    ocr_master: &str,
    qr_master: &str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for rule in rules {
        if let Some(output) = rule.ocr_expression.as_deref()
            && !java_is_blank(output)
            && let Some(error) = validate_ocr_expression(Some(output), Some(ocr_master))
        {
            warnings.push(ref_rewrite_warning(&rule.target_field, &error, output));
        }
        let Some(qrcode) = rule.qrcode_expression.as_deref() else {
            continue;
        };
        if java_is_blank(qrcode) {
            continue;
        }
        let expression = java_trim(qrcode);
        let first = expression.find("=>");
        if let Some(first) = first
            && first == expression.rfind("=>").unwrap_or(first)
        {
            continue;
        }
        if let Some(error) = validate_qrcode(Some(qrcode), Some(qr_master)) {
            warnings.push(ref_rewrite_warning(&rule.target_field, &error, qrcode));
        }
    }
    warnings
}

/// 引用校验告警句（字段与规则原文定位）。
///
/// 形参 `field`：目标字段编码；
/// 形参 `error`：校验错误文案；
/// 形参 `original`：规则原文。
fn ref_rewrite_warning(field: &str, error: &str, original: &str) -> String {
    format!("字段 \"{field}\": {error}(规则原文: \"{original}\"),保存前请确认或修正该引用")
}

/// 应用回填成功通知文案（N 为实际变更条数）。
///
/// 形参 `changed`：实际新增/覆盖条数。
pub fn apply_success_toast(changed: usize) -> String {
    format!("已生成/覆盖 {changed} 条规则并回填主规则,尚未保存,请点击「保存」生效")
}

/// 关闭动作判定（仅编辑模式且有工作/识别中区分）。
///
/// 形参 `view_only`：是否查看模式；
/// 形参 `loading`：是否识别中；
/// 形参 `has_work`：模型是否有任何标记或手改锁。
pub fn close_decision(view_only: bool, loading: bool, has_work: bool) -> CloseDecision {
    if view_only || loading || !has_work {
        CloseDecision::CloseNow
    } else {
        CloseDecision::ConfirmAbandon
    }
}

/// 把当前二级弹窗压入消息层：记录放弃取消后应恢复的弹窗。
///
/// 形参 `sub_dialog`：当前二级弹窗类别；
/// 形参 `resume`：放弃取消后的恢复槽。
fn stage_abandon_message(sub_dialog: &mut SubDialog, resume: &mut Option<SubDialog>) {
    let previous = sub_dialog.clone();
    *resume = (*sub_dialog != SubDialog::None).then_some(previous);
    *sub_dialog = SubDialog::Message;
}

/// 取消消息层后恢复被压入的二级弹窗；无暂存层时回到工作台。
///
/// 形参 `sub_dialog`：当前二级弹窗类别；
/// 形参 `resume`：放弃取消后的恢复槽。
fn restore_after_message_cancel(sub_dialog: &mut SubDialog, resume: &mut Option<SubDialog>) {
    *sub_dialog = resume.take().unwrap_or(SubDialog::None);
}

/// 放弃确认正文（标记数量）。
///
/// 形参 `segment_count`：工作台段总数。
pub fn abandon_message(segment_count: usize) -> String {
    format!("已标记 {segment_count} 处内容，确认放弃?")
}

/// 回测结果（原始值，供命中判定与显示转义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTestResultRow {
    /// 目标字段编码。
    pub field: String,
    /// 识别轨提取值（未转义）。
    pub ocr_value: Option<String>,
    /// 二维码轨提取值（未转义）。
    pub qr_value: Option<String>,
}

/// 识别轨提取：主规则首命中后按表达式组合捕获组并 Java trim。
///
/// 形参 `expression`：识别提取规则；
/// 形参 `snapshot`：识别主规则首命中快照。
fn extract_ocr_test_value(
    expression: Option<&str>,
    snapshot: Option<&MatchSnapshot>,
) -> Option<String> {
    let expression = expression?;
    if java_is_blank(expression) {
        return None;
    }
    let snapshot = snapshot?;
    Some(java_trim(&replace_group_refs_snapshot(expression, snapshot)).to_owned())
}

/// 构造 `(?s:.*)` 整段内容快照（单 `=>` 形态匹配范围）。
///
/// 形参 `content`：码内容。
fn full_content_snapshot(content: &str) -> Option<MatchSnapshot> {
    JavaRegex::compile("(?s:.*)").ok()?.find_snapshot(content)
}

/// 码轨提取：三形态分派对全部码内容按运行时选定语义提取。
///
/// 形参 `expression`：二维码提取规则；
/// 形参 `master`：主表二维码匹配规则；
/// 形参 `contents`：码内容列表。
fn extract_qr_test_value(
    expression: Option<&str>,
    master: Option<&str>,
    contents: &[String],
) -> Option<String> {
    let expression = expression?;
    if java_is_blank(expression) {
        return None;
    }
    let trimmed = java_trim(expression);
    let first = trimmed.find("=>");
    let single_arrow = first.is_some() && first == trimmed.rfind("=>");
    let master = master.filter(|master| !java_is_blank(master));
    if !single_arrow && master.is_none() {
        return None;
    }
    if let Some(master) = master {
        let Ok(regex) = JavaRegex::compile(master) else {
            return None;
        };
        for content in contents {
            if java_is_blank(content) {
                continue;
            }
            let Some(snapshot) = regex.find_snapshot(content) else {
                continue;
            };
            let extraction_snapshot = if single_arrow {
                full_content_snapshot(content)?
            } else {
                snapshot
            };
            return extract_qr_value(Some(expression), Some(&extraction_snapshot));
        }
        return None;
    }
    for content in contents {
        if java_is_blank(content) {
            continue;
        }
        let snapshot = full_content_snapshot(content)?;
        if let Some(value) = extract_qr_value(Some(expression), Some(&snapshot)) {
            return Some(value);
        }
    }
    None
}

/// 批量回测（对齐源测试弹窗：双轨独立取值 + trim + escape 后处理 + 整行空白过滤）。
///
/// 形参 `rules`：已配置计划规则；
/// 形参 `inputs`：识别全文与码行原始内容；
/// 形参 `ocr_master`：识别主规则（无文字轨为 `None`）；
/// 形参 `qr_master`：二维码主规则（无码轨为 `None`）；
/// 形参 `tz`：日期指令换算时区。
pub fn build_test_results(
    rules: &[PlannedRule],
    inputs: &TestInputs,
    ocr_master: Option<&str>,
    qr_master: Option<&str>,
    tz: JavaTz,
) -> Vec<RawTestResultRow> {
    let ocr_snapshot = ocr_master
        .filter(|master| !java_is_blank(master))
        .and_then(|master| JavaRegex::compile(master).ok())
        .and_then(|regex| regex.find_snapshot(&inputs.ocr_text));
    let mut results = Vec::new();
    for rule in rules {
        let ocr_value =
            extract_ocr_test_value(rule.ocr_expression.as_deref(), ocr_snapshot.as_ref()).map(
                |value| {
                    escape_rule::apply(Some(&value), rule.escape.as_deref(), &rule.target_field, tz)
                        .unwrap_or(value)
                },
            );
        let qr_value = extract_qr_test_value(
            rule.qrcode_expression.as_deref(),
            qr_master,
            &inputs.qr_contents,
        )
        .map(|value| {
            let trimmed = java_trim(&value);
            escape_rule::apply(
                Some(trimmed),
                rule.escape.as_deref(),
                &rule.target_field,
                tz,
            )
            .unwrap_or_else(|| trimmed.to_owned())
        });
        let blank = java_is_blank(&rule.target_field)
            && ocr_value.as_deref().is_none_or(java_is_blank)
            && qr_value.as_deref().is_none_or(java_is_blank);
        if blank {
            continue;
        }
        results.push(RawTestResultRow {
            field: rule.target_field.clone(),
            ocr_value,
            qr_value,
        });
    }
    results
}

/// 各码行命中标记：存在任一规则对该行码产生非空提取值。
///
/// 形参 `rules`：已配置计划规则；
/// 形参 `qr_master`：二维码主规则；
/// 形参 `contents`：码行原始内容。
pub fn qr_hit_marks(
    rules: &[PlannedRule],
    qr_master: Option<&str>,
    contents: &[String],
) -> Vec<bool> {
    contents
        .iter()
        .map(|content| {
            rules.iter().any(|rule| {
                let expression = rule.qrcode_expression.as_deref();
                if expression.is_none_or(java_is_blank) {
                    return false;
                }
                extract_qr_test_value(expression, qr_master, from_ref(content))
                    .is_some_and(|value| !java_is_blank(&value))
            })
        })
        .collect()
}

/// 把回测原始结果转换为显示行（控制字符转义，空值留空）。
///
/// 形参 `rows`：原始回测结果。
pub fn display_test_results(rows: &[RawTestResultRow]) -> Vec<TestResultRow> {
    rows.iter()
        .map(|row| TestResultRow {
            field: row.field.clone(),
            ocr_value: escape_control_for_display(row.ocr_value.as_deref()),
            qr_value: escape_control_for_display(row.qr_value.as_deref()),
        })
        .collect()
}

/// 构造格式转换模板弹窗初始状态。
///
/// 形参 `current`：目标段当前替换规则全文。
pub fn escape_dialog_state(current: Option<&str>) -> EscapeDialogState {
    let current = current.unwrap_or_default();
    let existing: HashSet<String> = split_java_lines(current)
        .into_iter()
        .map(java_trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let checked = ESCAPE_TEMPLATES
        .iter()
        .map(|template| existing.contains(template.line))
        .collect();
    let mut source_items = vec![DATE_SOURCE_AUTO.to_owned()];
    source_items.extend(
        supported_epoch_source_keywords()
            .iter()
            .map(|item| (*item).to_owned()),
    );
    source_items.extend(
        supported_compact_numeric_patterns()
            .iter()
            .map(|item| (*item).to_owned()),
    );
    source_items.extend(
        supported_auto_detect_patterns()
            .iter()
            .map(|item| (*item).to_owned()),
    );
    let mut source_index = 0usize;
    let mut target_text = String::new();
    if let Some(body) = first_date_directive_body(Some(current)) {
        if let Some((source, target)) = body.split_once("=>") {
            let source = java_trim(source);
            if !source.is_empty() {
                if let Some(index) = source_items.iter().position(|item| item == source) {
                    source_index = index;
                } else {
                    source_items.push(source.to_owned());
                    source_index = source_items.len() - 1;
                }
            }
            target_text = java_trim(target).to_owned();
        } else {
            target_text = java_trim(&body).to_owned();
        }
    }
    let mut target_items: Vec<String> = TARGET_SUGGESTIONS
        .iter()
        .map(|item| (*item).to_owned())
        .collect();
    for item in supported_compact_numeric_patterns()
        .iter()
        .chain(supported_auto_detect_patterns().iter())
    {
        if !target_items.iter().any(|existing| existing == item) {
            target_items.push((*item).to_owned());
        }
    }
    EscapeDialogState {
        checked,
        source_items,
        source_index,
        target_text,
        target_items,
        target_identity: 0,
        target_source: SegSource::Line,
    }
}

/// 解析目标全文中的首条 `@date:` 指令体（与运行时执行口径一致）。
///
/// 形参 `current`：替换规则全文。
pub fn first_date_directive_body(current: Option<&str>) -> Option<String> {
    let current = current?;
    if java_is_blank(current) {
        return None;
    }
    split_java_lines(current)
        .into_iter()
        .map(java_trim)
        .find(|line| line.starts_with("@date:"))
        .map(|line| java_trim(&line["@date:".len()..]).to_owned())
}

/// 由日期源/目标格式合成写入意图行（目标空白返回 `None` 表示移除）。
///
/// 形参 `source`：源格式文本（自动识别或具体格式）；
/// 形参 `target`：目标格式文本。
pub fn date_directive_line(source: &str, target: &str) -> Option<String> {
    let target = java_trim(target);
    if target.is_empty() {
        return None;
    }
    let source = java_trim(source);
    if source.is_empty() || source == DATE_SOURCE_AUTO {
        Some(format!("@date:{target}"))
    } else {
        Some(format!("@date:{source}=>{target}"))
    }
}

/// 按 `\R` 切行并保留尾部空行（对齐 Java `split("\\R", -1)`）。
///
/// 形参 `text`：待切分文本。
fn split_lines_keep_trailing(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return vec![""];
    }
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        let is_break = matches!(
            ch,
            '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        lines.push(&text[start..index]);
        if ch == '\r' && chars.peek().is_some_and(|&(_, next)| next == '\n') {
            chars.next();
        }
        start = chars.peek().map_or(text.len(), |&(next, _)| next);
    }
    lines.push(&text[start..]);
    lines
}

/// 应用格式转换模板（勾选即最终态的双向同步 + 日期指令替换/移除）。
///
/// 形参 `current`：当前替换规则全文；
/// 形参 `selected`：勾选的模板项；
/// 形参 `date_line`：日期写入意图行（`None` = 移除已有指令）。
/// 返回 `None` 表示零变更（不写回）。
pub fn apply_escape_templates(
    current: &str,
    selected: &[EscapeTemplate],
    date_line: Option<&str>,
) -> Option<EscapeApplyOutcome> {
    let current_lines = split_lines_keep_trailing(current);
    let template_lines: HashSet<&str> = ESCAPE_TEMPLATES
        .iter()
        .map(|template| java_trim(template.line))
        .collect();
    let selected_lines: HashSet<&str> = selected
        .iter()
        .map(|template| java_trim(template.line))
        .collect();
    let date_lines: Vec<&str> = current_lines
        .iter()
        .map(|line| java_trim(line))
        .filter(|line| line.starts_with("@date:"))
        .collect();
    let date_line_trimmed = date_line.map(java_trim).filter(|line| !line.is_empty());
    let keep_date = date_line_trimmed
        .is_some_and(|line| !date_lines.is_empty() && java_trim(date_lines[0]) == line);
    let mut remained: Vec<&str> = Vec::new();
    let mut removed = 0usize;
    for line in &current_lines {
        let trimmed = java_trim(line);
        if template_lines.contains(trimmed) && !selected_lines.contains(trimmed) {
            removed += 1;
            continue;
        }
        if trimmed.starts_with("@date:") && !keep_date {
            removed += 1;
            continue;
        }
        remained.push(line);
    }
    let remained_lines: HashSet<&str> = remained.iter().map(|line| java_trim(line)).collect();
    let mut to_add: Vec<&str> = Vec::new();
    for template in selected {
        let line = template.line;
        if !java_is_blank(line)
            && !remained_lines.contains(java_trim(line))
            && !to_add.contains(&line)
        {
            to_add.push(line);
        }
    }
    if let Some(date_line) = date_line_trimmed
        && !keep_date
        && !remained_lines.contains(date_line)
    {
        to_add.push(date_line);
    }
    if removed == 0 && to_add.is_empty() {
        return None;
    }
    let remained_text = remained.join("\n");
    let result = if java_is_blank(&remained_text) {
        to_add.join("\n")
    } else if to_add.is_empty() {
        remained_text
    } else {
        format!("{remained_text}\n{}", to_add.join("\n"))
    };
    Some(EscapeApplyOutcome {
        text: result,
        added: to_add.len(),
        removed,
    })
}

/// 格式转换应用反馈文案。
///
/// 形参 `outcome`：应用结果（`None` 表示零变更）。
pub fn escape_feedback(outcome: Option<&EscapeApplyOutcome>) -> String {
    let Some(outcome) = outcome else {
        return "内容已与所选一致,无需改动".to_owned();
    };
    if outcome.added > 0 && outcome.removed > 0 {
        format!(
            "已添加 {} 条、移除 {} 条{}",
            outcome.added, outcome.removed, ESCAPE_SAVE_SUFFIX
        )
    } else if outcome.added > 0 {
        format!("已添加 {} 条{}", outcome.added, ESCAPE_SAVE_SUFFIX)
    } else {
        format!("已移除 {} 条{}", outcome.removed, ESCAPE_SAVE_SUFFIX)
    }
}

/// 构造确认配置结果弹窗初始状态。
///
/// 形参 `plan`：确认计划；
/// 形参 `field_names`：字段编码到展示名映射；
/// 形参 `existing_ocr`：存量识别匹配规则；
/// 形参 `existing_qr`：存量二维码匹配规则。
pub fn confirm_result_state(
    plan: &ConfirmPlan,
    field_names: &BTreeMap<String, String>,
    existing_ocr: &str,
    existing_qr: &str,
) -> ConfirmResultState {
    let has_ocr_track = plan
        .new_rules
        .iter()
        .any(|rule| rule.ocr_expression.is_some());
    let has_qr_track = plan
        .new_rules
        .iter()
        .any(|rule| rule.qrcode_expression.is_some());
    let planned_new_ocr = plan
        .ocr_master_rule_plan
        .as_ref()
        .and_then(|plan| plan.new_value.clone());
    let planned_new_qr = plan
        .qr_master_rule_plan
        .as_ref()
        .and_then(|plan| plan.new_value.clone());
    let initial = |plan: Option<&MasterRulePlan>, existing: &str| {
        plan.and_then(|plan| plan.new_value.clone())
            .unwrap_or_else(|| existing.to_owned())
    };
    let entries = plan
        .new_rules
        .iter()
        .map(|rule| ConfirmResultEntry {
            planned: rule.clone(),
            field_name: field_name(field_names, &rule.target_field),
            ocr_text: rule.ocr_expression.clone().unwrap_or_default(),
            escape_text: rule.escape.clone().unwrap_or_default(),
            qr_text: rule.qrcode_expression.clone().unwrap_or_default(),
        })
        .collect();
    ConfirmResultState {
        entries,
        ocr_master_text: initial(plan.ocr_master_rule_plan.as_ref(), existing_ocr),
        qr_master_text: initial(plan.qr_master_rule_plan.as_ref(), existing_qr),
        ocr_visible: has_ocr_track || !existing_ocr.is_empty() || planned_new_ocr.is_some(),
        qr_visible: has_qr_track || !existing_qr.is_empty() || planned_new_qr.is_some(),
        ocr_initial: initial(plan.ocr_master_rule_plan.as_ref(), existing_ocr),
        qr_initial: initial(plan.qr_master_rule_plan.as_ref(), existing_qr),
        planned_new_ocr,
        planned_new_qr,
        existing_ocr: existing_ocr.to_owned(),
        existing_qr: existing_qr.to_owned(),
        anomalies: plan.anomalies.clone(),
    }
}

/// 校验确认配置结果的可编辑列（主规则可编译、引用越界、替换规则日期指令数）。
///
/// 形参 `state`：确认配置结果弹窗状态。
pub fn validate_confirm_result(state: &ConfirmResultState) -> Vec<String> {
    let mut errors = Vec::new();
    if !java_is_blank(&state.ocr_master_text)
        && let Some(error) = validate_pattern(Some(&state.ocr_master_text))
    {
        errors.push(format!("识别匹配规则{error}"));
    }
    if !java_is_blank(&state.qr_master_text)
        && let Some(error) = validate_pattern(Some(&state.qr_master_text))
    {
        errors.push(format!("二维码匹配规则{error}"));
    }
    for entry in &state.entries {
        if !java_is_blank(&entry.ocr_text)
            && let Some(error) =
                validate_ocr_expression(Some(&entry.ocr_text), Some(&state.ocr_master_text))
        {
            errors.push(format!("字段「{}」{error}", entry.field_name));
        }
        if !java_is_blank(&entry.qr_text)
            && let Some(error) = validate_qrcode(Some(&entry.qr_text), Some(&state.qr_master_text))
        {
            errors.push(format!("字段「{}」{error}", entry.field_name));
        }
        if let Some(error) = validate_escape(Some(&entry.escape_text)) {
            errors.push(format!("字段「{}」{error}", entry.field_name));
        }
    }
    errors
}

/// 由确认配置结果弹窗状态合成最终确认计划。
///
/// 形参 `state`：确认配置结果弹窗状态；
/// 形参 `qr_ambiguous`：主表码规则歧义标志（透传）。
pub fn final_confirm_plan(state: &ConfirmResultState, qr_ambiguous: bool) -> ConfirmPlan {
    let new_rules = state
        .entries
        .iter()
        .map(|entry| {
            entry.planned.merge_editable(
                Some(&entry.ocr_text),
                Some(&entry.escape_text),
                Some(&entry.qr_text),
            )
        })
        .collect();
    let ocr_master_rule_plan = master_rule_plan_from_edit(
        state.planned_new_ocr.as_deref(),
        &state.existing_ocr,
        &state.ocr_master_text,
    );
    let qr_master_rule_plan = master_rule_plan_from_edit(
        state.planned_new_qr.as_deref(),
        &state.existing_qr,
        &state.qr_master_text,
    );
    ConfirmPlan {
        new_rules,
        conflicts: Vec::new(),
        ocr_master_rule_plan,
        qr_master_rule_plan,
        anomalies: state.anomalies.clone(),
        qr_ambiguous,
    }
}

/// 确认结果应用错误汇总文案。
///
/// 形参 `errors`：逐条校验错误。
pub fn confirm_apply_error(errors: &[String]) -> String {
    format!("规则有问题: {}", errors.join("; "))
}

/// 计算识别缓存键（路径 + 文件大小 + 修改时间 + 净化策略）。
///
/// 形参 `path`：图片路径；
/// 形参 `sanitize`：净化策略。
pub fn recognition_cache_key(path: &Path, sanitize: bool) -> Option<RecognitionCacheKey> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    Some(RecognitionCacheKey {
        path: path.to_path_buf(),
        file_len: metadata.len(),
        modified,
        sanitize,
    })
}

/// 加锁访问识别缓存；锁中毒时沿用内部状态继续服务。
fn cache_guard() -> MutexGuard<'static, VecDeque<CachedRecognitionEntry>> {
    RECOGNITION_CACHE
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 查询识别缓存并提升命中条目为最近使用。
///
/// 形参 `key`：缓存键。
pub fn cache_lookup(key: &RecognitionCacheKey) -> Option<(Vec<OcrTextBlock>, Vec<WorkbenchQr>)> {
    let mut guard = cache_guard();
    let position = guard.iter().position(|entry| &entry.key == key)?;
    let entry = guard.remove(position)?;
    let result = (entry.blocks.clone(), entry.qr.clone());
    guard.push_back(entry);
    Some(result)
}

/// 写入识别缓存（超过上限淘汰最久未使用条目）。
///
/// 形参 `key`：缓存键；
/// 形参 `blocks`：OCR 文字行；
/// 形参 `qr`：矩阵码识别结果。
pub fn cache_store(key: RecognitionCacheKey, blocks: Vec<OcrTextBlock>, qr: Vec<WorkbenchQr>) {
    let mut guard = cache_guard();
    if let Some(position) = guard.iter().position(|entry| entry.key == key) {
        guard.remove(position);
    }
    guard.push_back(CachedRecognitionEntry { key, blocks, qr });
    while guard.len() > RECOGNITION_CACHE_MAX_ENTRIES {
        guard.pop_front();
    }
}

/// 系统时区偏移（供日期指令换算）。
pub fn system_tz() -> JavaTz {
    JavaTz {
        offset_seconds: Local::now().offset().local_minus_utc(),
    }
}

/// 详情草稿按模式映射为工作台基准模板编码与图片路径。
///
/// 形参 `draft`：详情草稿；
/// 形参 `mode`：详情模式；
/// 形参 `source`：详情源模板。
pub fn open_input_from_draft(
    draft: &DetailDraft,
    mode: DetailMode,
    source: Option<&OcrLabelTpl>,
) -> Option<RuleGenOpenInput> {
    let image_path = match draft.pending_image.clone() {
        Some(path) => path,
        None => PathBuf::from(draft.image_path.clone()?),
    };
    if !image_path.is_file() {
        return None;
    }
    let fallback_code = apply_mode(mode, source).code;
    let template_code = if java_is_blank(&draft.code) {
        fallback_code
    } else {
        draft.code.clone()
    };
    Some(RuleGenOpenInput {
        template_code,
        image_path,
        existing_rules: draft.rules.clone(),
        existing_ocr_master: draft.ocr_match_rule.clone(),
        existing_qr_master: draft.qrcode_match_rule.clone(),
        sanitize: draft.qr_sanitize,
        view_only: mode == DetailMode::View,
    })
}

/// 打开工作台的去重判断：已有会话时不重复打开。
///
/// 形参 `page`：标签模板页实例。
pub fn workbench_open(page: &LabelTplPage) -> bool {
    page.rulegen.borrow().is_some()
}

/// 打开工作台：把会话写入页面并压入弹窗层。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `input`：打开输入基准。
pub fn open(controller: &Rc<StartupController>, page: &LabelTplPage, input: RuleGenOpenInput) {
    let _perf = perf::scope("rulegen.open");
    if page.rulegen.borrow().is_some() {
        return;
    }
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let token = next_token();
    let field_pool = {
        let _perf = perf::scope("rulegen.open.field_pool");
        controller
            .context
            .config_services
            .get()
            .and_then(|services| services.field.find_enabled().ok())
            .unwrap_or_default()
    };
    let mut session = RuleGenSession::new(token, input, field_pool);
    session.cache_key = recognition_cache_key(&session.input.image_path, session.input.sanitize);
    let image_path = session.input.image_path.clone();
    *page.rulegen.borrow_mut() = Some(session);
    open_layer(controller, DialogLayer::RuleGenWorkbench);
    let _ = window;
    load_image_async(controller, token, image_path);
    start_recognition(controller, page);
    request_workbench_focus(controller, 0);
}

/// 进程级会话令牌序列。
static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零会话令牌。
fn next_token() -> u64 {
    SESSION_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 后台解码工作台参考图：超过最长边上限时等比缩略，返回（缩略像素缓冲、原图宽、原图高）。
///
/// 缩略图只用于画布显示；上报界面的宽高保持原图尺寸，Slint 以原图宽高计算 `fit-scale`，
/// 因此叠层与点击坐标仍是原图像素坐标，无需额外换算。
///
/// 形参 `image_path`：参考图路径。
fn decode_workbench_image(
    image_path: &Path,
) -> Result<(SharedPixelBuffer<Rgba8Pixel>, u32, u32), AppError> {
    let image = image::open(image_path).map_err(|error| AppError::internal(error.to_string()))?;
    let (original_width, original_height) = (image.width(), image.height());
    let image = if original_width.max(original_height) > WORKBENCH_IMAGE_MAX_EDGE {
        image.thumbnail(WORKBENCH_IMAGE_MAX_EDGE, WORKBENCH_IMAGE_MAX_EDGE)
    } else {
        image
    };
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok((
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba.into_raw(), width, height),
        original_width,
        original_height,
    ))
}

/// 后台解码参考图并回填会话（失败保持空图，不阻断文字工作台）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：会话令牌，结果迟到时会话已关闭或重建则丢弃；
/// 形参 `image_path`：参考图路径。
fn load_image_async(controller: &Rc<StartupController>, token: u64, image_path: PathBuf) {
    controller.spawn_task(
        move || -> Result<(SharedPixelBuffer<Rgba8Pixel>, u32, u32), AppError> {
            let _perf = perf::scope("rulegen.load_image_job");
            decode_workbench_image(&image_path)
        },
        move |controller, result| {
            let _perf = perf::scope("rulegen.load_image_apply");
            let Ok((buffer, width, height)) = result else {
                return;
            };
            let image = Image::from_rgba8(buffer);
            let applied =
                with_cached_page(controller, PageId::OcrLabelTpl, |page: &LabelTplPage| {
                    let mut guard = page.rulegen.borrow_mut();
                    let Some(session) = guard.as_mut().filter(|session| session.token == token)
                    else {
                        return false;
                    };
                    session.image = Some(image);
                    session.image_width = width as f32;
                    session.image_height = height as f32;
                    true
                });
            if applied == Some(true) {
                let _ = with_cached_page(controller, PageId::OcrLabelTpl, |page: &LabelTplPage| {
                    render_all(controller, page);
                });
            }
        },
    );
}

/// 启动一次后台识别：缓存命中直接应用，否则显示加载态并投递任务。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn start_recognition(controller: &Rc<StartupController>, page: &LabelTplPage) {
    if controller.window.upgrade().is_none() {
        return;
    }
    let task = {
        let mut guard = page.rulegen.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        if session.lines_loading || session.qr_loading {
            return;
        }
        let key = session
            .cache_key
            .clone()
            .or_else(|| recognition_cache_key(&session.input.image_path, session.input.sanitize));
        session.cache_key = key.clone();
        if let Some(key) = &key
            && let Some((blocks, qr)) = cache_lookup(key)
        {
            apply_recognition(session, Ok(blocks), Ok(qr));
            None
        } else {
            session.lines_loading = true;
            session.qr_loading = true;
            session.lines_error = None;
            session.qr_error = None;
            let token = session.token;
            let path = session.input.image_path.clone();
            let sanitize = session.input.sanitize;
            match controller.context.ocr_services.get() {
                Some(services) => {
                    Some((token, key, path, sanitize, Arc::clone(&services.pipeline)))
                }
                None => {
                    session.lines_loading = false;
                    session.qr_loading = false;
                    session.lines_error = Some("文字识别失败:OCR 服务尚未就绪".to_owned());
                    session.qr_error = Some("二维码识别失败:OCR 服务尚未就绪".to_owned());
                    None
                }
            }
        }
    };
    render_all(controller, page);
    if let Some((token, key, path, sanitize, pipeline)) = task {
        controller.spawn_task(
            move || {
                let _perf = perf::scope("rulegen.recognize_job");
                Ok(pipeline.recognize_for_workbench(&path, sanitize))
            },
            move |controller, result| {
                let _perf = perf::scope("rulegen.result_handler");
                deliver_recognition(controller, token, key, result);
            },
        );
    }
}

/// 两轨均成功时返回可写入缓存的识别结果（任一侧失败不缓存）。
///
/// 形参 `result`：后台识别结果。
pub fn cacheable_recognition(
    result: &Result<WorkbenchRecognition, AppError>,
) -> Option<(&Vec<OcrTextBlock>, &Vec<WorkbenchQr>)> {
    match result {
        Ok(WorkbenchRecognition {
            blocks: Ok(blocks),
            qr: Ok(qr),
        }) => Some((blocks, qr)),
        _ => None,
    }
}

/// 递交识别结果：先按双轨成功写缓存（会话已关闭同样保留缓存，对齐源 worker），
/// 再按令牌匹配把结果应用到当前会话。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：会话令牌；
/// 形参 `key`：本次识别的缓存键；
/// 形参 `result`：后台识别结果。
fn deliver_recognition(
    controller: &Rc<StartupController>,
    token: u64,
    key: Option<RecognitionCacheKey>,
    result: Result<WorkbenchRecognition, AppError>,
) {
    if let Some(key) = key
        && let Some((blocks, qr)) = cacheable_recognition(&result)
    {
        cache_store(key, blocks.clone(), qr.clone());
    }
    let delivered = with_current_page(controller, |page: &LabelTplPage| {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return false;
        };
        if session.token != token {
            return false;
        }
        let WorkbenchRecognition { blocks, qr } = match result {
            Ok(recognition) => recognition,
            Err(error) => {
                session.lines_loading = false;
                session.qr_loading = false;
                session.lines_error = Some(format!("文字识别失败:{error}"));
                session.qr_error = Some(format!("二维码识别失败:{error}"));
                return true;
            }
        };
        apply_recognition(session, blocks, qr);
        true
    });
    if delivered == Some(true) {
        let _ = with_current_page(controller, |page: &LabelTplPage| {
            render_all(controller, page);
        });
    }
}

/// 把识别结果应用到模型（含存量回显与待补录码卡）。
///
/// 形参 `session`：工作台会话；
/// 形参 `blocks`：文字轨结果；
/// 形参 `qr`：码轨结果。
fn apply_recognition(
    session: &mut RuleGenSession,
    blocks: Result<Vec<OcrTextBlock>, AppError>,
    qr: Result<Vec<WorkbenchQr>, AppError>,
) {
    session.lines_loading = false;
    session.qr_loading = false;
    session.lines_error = None;
    session.qr_error = None;
    session.line_ignore_unmarked_lines.clear();
    session.qr_ignore_unmarked_ranges = None;
    let mut blocks_ok = None;
    match blocks {
        Ok(blocks) => {
            session.model.load_ocr_blocks(&blocks);
            blocks_ok = Some(blocks);
        }
        Err(error) => {
            session.lines_error = Some(format!("文字识别失败:{error}"));
        }
    }
    let mut qr_ok = None;
    match qr {
        Ok(qr) => {
            let contents: Vec<String> = qr.iter().map(|entry| entry.content.clone()).collect();
            session.model.load_qr_contents(&contents);
            session.qr_result = Some(qr.clone());
            qr_ok = Some(qr);
        }
        Err(error) => {
            session.qr_result = None;
            session.qr_error = Some(format!("二维码识别失败:{error}"));
        }
    }
    reproduce_existing(
        &mut session.model,
        &session.input.existing_rules,
        &session.input.existing_ocr_master,
        &session.input.existing_qr_master,
    );
    present_saved_qr_rule_for_manual_entry(&mut session.model, &session.input.existing_qr_master);
    session.recognition = match (blocks_ok, qr_ok) {
        (Some(blocks), Some(qr)) => Some((blocks, qr)),
        _ => None,
    };
}

/// 重试识别：清除错误后重新提交（缓存失败不写，重试会重新调引擎）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn retry_recognition(controller: &Rc<StartupController>, page: &LabelTplPage) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        session.lines_loading = false;
        session.qr_loading = false;
        session.lines_error = None;
        session.qr_error = None;
    }
    start_recognition(controller, page);
}

/// 请求关闭工作台（含放弃保护）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn request_close(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let decision = {
        let session = page.rulegen.borrow();
        let Some(session) = session.as_ref() else {
            return;
        };
        close_decision(
            session.input.view_only,
            session.lines_loading || session.qr_loading,
            session.model.has_any_work(),
        )
    };
    match decision {
        CloseDecision::CloseNow => close_now(controller, page),
        CloseDecision::ConfirmAbandon => {
            let (window_ok, count) = {
                let mut session = page.rulegen.borrow_mut();
                let Some(session) = session.as_mut() else {
                    return;
                };
                session.pending_message = Some(PendingMessageAction::Abandon);
                stage_abandon_message(&mut session.sub_dialog, &mut session.pending_abandon_return);
                (true, session.model.segment_count())
            };
            if window_ok {
                render_message(
                    controller,
                    ABANDON_TITLE,
                    &abandon_message(count),
                    "放弃",
                    ABANDON_BANNER,
                    true,
                );
                render_state(controller, page);
            }
        }
    }
}

/// 真正关闭工作台：作废后台识别令牌并弹出弹窗层。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn close_now(controller: &Rc<StartupController>, page: &LabelTplPage) {
    if page.rulegen.borrow_mut().take().is_none() {
        return;
    }
    close_top_dialog(controller);
    reset_state(controller);
}

/// 取消/放弃确认结果处理。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `accepted`：是否确认（true=执行挂起动作）。
pub fn resolve_message(controller: &Rc<StartupController>, page: &LabelTplPage, accepted: bool) {
    let action = {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let action = session.pending_message.take();
        if accepted {
            session.pending_abandon_return = None;
            session.sub_dialog = SubDialog::None;
        } else {
            // 源二级弹窗独立成层：取消放弃确认后回到触发 Esc 的那一层。
            restore_after_message_cancel(
                &mut session.sub_dialog,
                &mut session.pending_abandon_return,
            );
        }
        action
    };
    if !accepted {
        render_state(controller, page);
        return;
    }
    match action {
        Some(PendingMessageAction::Abandon) => close_now(controller, page),
        Some(PendingMessageAction::DeleteQr(index)) => {
            delete_qr(controller, page, index);
        }
        None => render_sub_dialog(controller, page),
    }
}

/// 删除手动二维码（无确认执行体）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `index`：码索引。
fn delete_qr(controller: &Rc<StartupController>, page: &LabelTplPage, index: usize) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        if !session.model.is_qr_manual(index) {
            return;
        }
        let selected_removed = session.model.selected_qr_index() == Some(index);
        if !session.model.remove_qr_content(index) {
            return;
        }
        if selected_removed {
            session.qr_ignore_unmarked_ranges = None;
        }
    }
    render_all(controller, page);
}

/// 打开二维码内容输入弹窗。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `index`：编辑目标（`None` = 新增）。
pub fn open_qr_input(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    index: Option<usize>,
) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        if session.sub_dialog != SubDialog::None || session.lines_loading || session.qr_loading {
            return;
        }
        if let Some(index) = index
            && index >= session.model.qr_count()
        {
            return;
        }
        let text = index
            .map(|index| escape_control_for_display(Some(session.model.qr_contents()[index])))
            .unwrap_or_default();
        session.qr_input = Some(QrInputState {
            index,
            text,
            error_visible: false,
        });
        session.sub_dialog = SubDialog::QrInput;
    }
    render_state(controller, page);
}

/// 提交二维码内容输入（空白拒绝并保持弹窗）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn confirm_qr_input(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let result = {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(input) = session.qr_input.clone() else {
            return;
        };
        match normalize_manual_qr_content(&input.text, session.input.sanitize) {
            Some(normalized) => {
                apply_qr_content(session, input.index, normalized);
                session.qr_input = None;
                session.sub_dialog = SubDialog::None;
                Ok(())
            }
            None => {
                if let Some(input) = session.qr_input.as_mut() {
                    input.error_visible = true;
                }
                Err(())
            }
        }
    };
    match result {
        Ok(()) => render_all(controller, page),
        Err(()) => render_state(controller, page),
    }
}

/// 应用归一化后的码内容（新增/替换 + 选中联动 + 已存主规则回显）。
///
/// 形参 `session`：工作台会话；
/// 形参 `index`：目标码（`None` = 新增）；
/// 形参 `normalized`：归一化后的码内容。
fn apply_qr_content(session: &mut RuleGenSession, index: Option<usize>, normalized: String) {
    let mut reentered = false;
    match index {
        None => {
            session.model.add_qr_content(normalized);
            session.qr_ignore_unmarked_ranges = None;
            reentered = true;
        }
        Some(index) if index >= session.model.qr_count() => return,
        Some(index) => {
            if session.model.qr_contents()[index] != normalized {
                session.model.replace_qr_content(index, &normalized);
                reentered = session.model.selected_qr_index() == Some(index);
                if reentered {
                    session.qr_ignore_unmarked_ranges = None;
                }
            }
        }
    }
    if reentered {
        reproduce_saved_qr_marks_on_selected(
            &mut session.model,
            &session.input.existing_rules,
            &session.input.existing_qr_master,
        );
    }
}

/// 生成回测弹窗状态（打开时预填缓存识别内容并立即回测）。
///
/// 形参 `session`：工作台会话；
/// 形参 `plan`：确认计划。
fn build_test_state(session: &RuleGenSession, plan: &ConfirmPlan) -> TestDialogState {
    let rules = plan.new_rules.clone();
    let has_qr_track = rules.iter().any(|rule| rule.qrcode_expression.is_some());
    let has_ocr_track = rules.iter().any(|rule| rule.ocr_expression.is_some());
    let ocr_master = has_ocr_track.then(|| session.model.compose_ocr_master_rule());
    let qr_master = has_qr_track.then(|| session.model.compose_qr_master_rule());
    let (ocr_text, qr_contents) = match &session.recognition {
        Some((blocks, qr)) => (
            blocks
                .iter()
                .map(|block| block.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            qr.iter().map(|entry| entry.content.clone()).collect(),
        ),
        None => (String::new(), Vec::new()),
    };
    let qr_displays: Vec<String> = if qr_contents.is_empty() {
        vec![String::new()]
    } else {
        qr_contents
            .iter()
            .map(|content| escape_control_for_display(Some(content)))
            .collect()
    };
    let mut state = TestDialogState {
        ocr_text,
        qr_displays,
        qr_hits: Vec::new(),
        results: Vec::new(),
    };
    refresh_test_state(
        &mut state,
        &rules,
        ocr_master.as_deref(),
        qr_master.as_deref(),
    );
    state
}

/// 重新执行回测并刷新结果与命中标记。
///
/// 形参 `state`：回测状态；
/// 形参 `rules`：计划规则；
/// 形参 `ocr_master`：识别主规则；
/// 形参 `qr_master`：二维码主规则。
fn refresh_test_state(
    state: &mut TestDialogState,
    rules: &[PlannedRule],
    ocr_master: Option<&str>,
    qr_master: Option<&str>,
) {
    let qr_contents: Vec<String> = state
        .qr_displays
        .iter()
        .map(|display| unescape_control_from_display(Some(trim_visible_blank(display))))
        .collect();
    let inputs = TestInputs {
        ocr_text: state.ocr_text.clone(),
        qr_contents: qr_contents.clone(),
    };
    let raw = build_test_results(rules, &inputs, ocr_master, qr_master, system_tz());
    state.results = display_test_results(&raw);
    state.qr_hits = qr_hit_marks(rules, qr_master, &qr_contents);
}

/// 打开测试弹窗前的前置校验：返回确认计划，或在违规/无可试跑规则时给出提示类型与文案。
///
/// 形参 `session`：工作台会话。
fn prepare_test_dialog_plan(session: &RuleGenSession) -> Result<ConfirmPlan, (ToastKind, String)> {
    let violations = confirm_violations(&session.model);
    if !violations.is_empty() {
        return Err((ToastKind::Error, violation_message(&violations)));
    }
    let plan = build_confirm_plan(
        &session.model,
        &session.input.existing_rules,
        &session.input.existing_ocr_master,
        &session.input.existing_qr_master,
    );
    if plan.new_rules.is_empty() {
        return Err((ToastKind::Info, RULEGEN_NO_TEST_RULES_INFO.to_owned()));
    }
    Ok(plan)
}

/// 打开测试弹窗（配置违规/无规则时留在工作台）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn open_test_dialog(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let prepared = {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        match prepare_test_dialog_plan(session) {
            Ok(plan) => {
                let state = build_test_state(session, &plan);
                let has_ocr_track = plan
                    .new_rules
                    .iter()
                    .any(|rule| rule.ocr_expression.is_some());
                let has_qr_track = plan
                    .new_rules
                    .iter()
                    .any(|rule| rule.qrcode_expression.is_some());
                session.test_rules = plan.new_rules.clone();
                session.test_ocr_master =
                    has_ocr_track.then(|| session.model.compose_ocr_master_rule());
                session.test_qr_master =
                    has_qr_track.then(|| session.model.compose_qr_master_rule());
                session.test = state;
                session.sub_dialog = SubDialog::Test;
                Ok(())
            }
            Err(error) => Err(error),
        }
    };
    match prepared {
        Ok(()) => render_state(controller, page),
        Err((kind, message)) => controller.toast(kind, message),
    }
}

/// 查找段在模型内是否存在（按身份）。
///
/// 形参 `model`：工作台模型；
/// 形参 `identity`：段身份。
fn find_segment(model: &WorkbenchModel, identity: u64) -> Option<SegmentEntry> {
    model
        .all_line_segments()
        .into_iter()
        .chain(model.qr_segments().iter())
        .find(|segment| segment.identity() == identity)
        .cloned()
}

/// 打开格式转换模板弹窗（目标段当前替换规则预填）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `identity`：段身份。
pub fn open_escape_dialog(controller: &Rc<StartupController>, page: &LabelTplPage, identity: u64) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        if session.sub_dialog != SubDialog::None {
            return;
        }
        let Some(segment) = find_segment(&session.model, identity) else {
            return;
        };
        let mut state = escape_dialog_state(segment.escape());
        state.target_identity = identity;
        state.target_source = segment.source();
        session.escape = Some(state);
        session.sub_dialog = SubDialog::Escape;
    }
    render_state(controller, page);
}

/// 应用格式转换模板：写回目标段（字段级同步）并提示反馈。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn apply_escape_dialog(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let feedback = {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(state) = session.escape.clone() else {
            return;
        };
        let Some(segment) = find_segment(&session.model, state.target_identity) else {
            session.escape = None;
            session.sub_dialog = SubDialog::None;
            return;
        };
        let selected: Vec<EscapeTemplate> = ESCAPE_TEMPLATES
            .iter()
            .enumerate()
            .filter(|(index, _)| state.checked.get(*index).copied().unwrap_or(false))
            .map(|(index, _)| ESCAPE_TEMPLATES[index])
            .collect();
        let source = state
            .source_items
            .get(state.source_index)
            .cloned()
            .unwrap_or_else(|| DATE_SOURCE_AUTO.to_owned());
        let date_line = date_directive_line(&source, &state.target_text);
        let current = segment.escape().unwrap_or_default();
        let outcome = apply_escape_templates(current, &selected, date_line.as_deref());
        if let Some(outcome) = &outcome {
            session
                .model
                .set_segment_escape(&segment, Some(&outcome.text));
        }
        let feedback = escape_feedback(outcome.as_ref());
        session.escape = None;
        session.sub_dialog = SubDialog::None;
        feedback
    };
    render_all(controller, page);
    controller.toast(ToastKind::Success, feedback);
}

/// 打开确认配置结果弹窗前的前置校验：返回确认计划，或无标记/违规时给出提示类型与文案。
///
/// 形参 `session`：工作台会话。
fn prepare_confirm_result_plan(
    session: &RuleGenSession,
) -> Result<ConfirmPlan, (ToastKind, String)> {
    if session.model.segment_count() == 0 {
        return Err((ToastKind::Info, RULEGEN_NO_MARKS_INFO.to_owned()));
    }
    let violations = confirm_violations(&session.model);
    if !violations.is_empty() {
        return Err((ToastKind::Error, violation_message(&violations)));
    }
    Ok(build_confirm_plan(
        &session.model,
        &session.input.existing_rules,
        &session.input.existing_ocr_master,
        &session.input.existing_qr_master,
    ))
}

/// 打开确认配置结果弹窗（配置违规/无标记时留在工作台）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn open_confirm_result(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let prepared = {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        match prepare_confirm_result_plan(session) {
            Ok(plan) => {
                let state = confirm_result_state(
                    &plan,
                    &session.field_names,
                    &session.input.existing_ocr_master,
                    &session.input.existing_qr_master,
                );
                session.result = Some(state);
                session.sub_dialog = SubDialog::ConfirmResult;
                Ok(())
            }
            Err(error) => Err(error),
        }
    };
    match prepared {
        Ok(()) => render_state(controller, page),
        Err((kind, message)) => controller.toast(kind, message),
    }
}

/// 确认配置结果应用：校验失败留在弹窗，成功回填详情并关闭工作台。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn apply_confirm_result(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let prepared = {
        let session = page.rulegen.borrow();
        let Some(session) = session.as_ref() else {
            return;
        };
        let Some(state) = session.result.as_ref() else {
            return;
        };
        let errors = validate_confirm_result(state);
        if errors.is_empty() {
            let plan = final_confirm_plan(state, false);
            Ok((plan, session.input.existing_rules.clone()))
        } else {
            Err(errors)
        }
    };
    match prepared {
        Err(errors) => controller.toast(ToastKind::Error, confirm_apply_error(&errors)),
        Ok((plan, baseline)) => {
            let applied = rulegen_apply_plan(controller, &baseline, &plan);
            if applied {
                close_now(controller, page);
            }
        }
    }
}

/// 请求删除二维码（选中且已标记时先确认）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `index`：码索引。
pub fn request_delete_qr(controller: &Rc<StartupController>, page: &LabelTplPage, index: usize) {
    let needs_confirm = {
        let session = page.rulegen.borrow();
        let Some(session) = session.as_ref() else {
            return;
        };
        if !session.model.is_qr_manual(index) {
            return;
        }
        let marked = !session.model.qr_segments().is_empty()
            || !session.model.qr_ignored_ranges().is_empty();
        index == session.model.selected_qr_index().unwrap_or(usize::MAX) && marked
    };
    if needs_confirm {
        {
            let mut session = page.rulegen.borrow_mut();
            let Some(session) = session.as_mut() else {
                return;
            };
            session.pending_message = Some(PendingMessageAction::DeleteQr(index));
            session.sub_dialog = SubDialog::Message;
        }
        render_message(
            controller,
            QR_DELETE_TITLE,
            QR_DELETE_MESSAGE,
            "删除",
            QR_DELETE_BANNER,
            true,
        );
        render_state(controller, page);
        return;
    }
    delete_qr(controller, page, index);
}

/// 行轨拖选开始：记录锚点并清空旧预览。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `line`：行索引；
/// 形参 `x`：行内像素 x 偏移；
/// 形参 `y`：行内像素 y 偏移。
pub fn line_press(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    line: usize,
    x: f32,
    y: f32,
) {
    {
        let mut guard = page.rulegen.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        let Some(text) = session.model.line_track().text(line) else {
            return;
        };
        let offset = offset_at_xy(text, x, y);
        session.line_drag = Some(LineDrag {
            anchor_line: line,
            anchor_offset: offset,
            current_line: line,
            current_offset: offset,
        });
    }
    render_drag(controller, page);
}

/// 行轨拖选移动：按纵向位移跨行更新预览。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `x`：相对起始行左缘的像素偏移；
/// 形参 `y`：相对起始行顶部的像素偏移。
pub fn line_drag(controller: &Rc<StartupController>, page: &LabelTplPage, x: f32, y: f32) {
    {
        let mut guard = page.rulegen.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        let Some(drag) = session.line_drag else {
            return;
        };
        let line_count = session.model.line_count();
        let texts: Vec<String> = (0..line_count)
            .map(|index| {
                session
                    .model
                    .line_track()
                    .text(index)
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        let (current_line, line_y) = dragged_line_at(drag.anchor_line, y, &texts);
        let text = texts.get(current_line).cloned().unwrap_or_default();
        let offset = offset_at_xy(&text, x, line_y);
        session.line_drag = Some(LineDrag {
            current_line,
            current_offset: offset,
            ..drag
        });
    }
    render_drag(controller, page);
}

/// 提交行轨拖选区间：忽略模式注册忽略区间，否则注册段。返回是否至少写入一项。
///
/// 形参 `model`：工作台模型；
/// 形参 `ranges`：按行序排列的 `(行索引, 起始偏移, 结束偏移)`；
/// 形参 `ignored_mode`：是否「忽略通配」模式。
fn commit_line_release_ranges(
    model: &mut WorkbenchModel,
    ranges: &[(usize, usize, usize)],
    ignored_mode: bool,
) -> bool {
    let mut changed = false;
    for &(line, start, end) in ranges {
        let applied = if ignored_mode {
            model.register_ignored_range(line, start, end)
        } else {
            model.add_segment_range(line, start, end)
        };
        changed |= applied;
    }
    changed
}

/// 提交码轨拖选区间：忽略模式注册忽略区间，否则注册码段。返回是否写入。
///
/// 形参 `model`：工作台模型；
/// 形参 `start`：起始偏移；
/// 形参 `end`：结束偏移（需大于起始）；
/// 形参 `ignored_mode`：是否「忽略通配」模式。
fn commit_qr_release_range(
    model: &mut WorkbenchModel,
    start: usize,
    end: usize,
    ignored_mode: bool,
) -> bool {
    if end <= start {
        return false;
    }
    if ignored_mode {
        model.register_qr_ignored_range(start, end)
    } else {
        model.add_qr_segment(start, end)
    }
}

/// 行轨拖选释放：按忽略模式分派注册区间并重建。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `x`：相对起始行左缘的像素偏移；
/// 形参 `y`：相对起始行顶部的像素偏移。
pub fn line_release(controller: &Rc<StartupController>, page: &LabelTplPage, x: f32, y: f32) {
    {
        let mut guard = page.rulegen.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        let Some(drag) = session.line_drag.take() else {
            return;
        };
        let line_count = session.model.line_count();
        let texts: Vec<String> = (0..line_count)
            .map(|index| {
                session
                    .model
                    .line_track()
                    .text(index)
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        let (current_line, line_y) = dragged_line_at(drag.anchor_line, y, &texts);
        let current_text = texts.get(current_line).cloned().unwrap_or_default();
        let current_offset = offset_at_xy(&current_text, x, line_y);
        let ranges = cross_line_ranges(
            &texts,
            drag.anchor_line,
            drag.anchor_offset,
            current_line,
            current_offset,
        );
        commit_line_release_ranges(&mut session.model, &ranges, session.line_ignored_mode);
    }
    render_all(controller, page);
}

/// 码轨拖选开始：未选中卡点击先选码。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `index`：码索引；
/// 形参 `x`：码内容左缘像素偏移；
/// 形参 `y`：码内容顶部像素偏移。
pub fn qr_press(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    index: usize,
    x: f32,
    y: f32,
) {
    let selected = {
        let mut guard = page.rulegen.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        if session.model.selected_qr_index() != Some(index) {
            session.model.select_qr(index);
            session.qr_ignore_unmarked_ranges = None;
            session.qr_drag = None;
            true
        } else {
            let content = session.model.selected_qr_content().to_owned();
            let offset = offset_at_xy(&content, x, y);
            session.qr_drag = Some(QrDrag {
                anchor_offset: offset,
                current_offset: offset,
            });
            false
        }
    };
    if selected {
        render_all(controller, page);
    } else {
        render_drag(controller, page);
    }
}

/// 码轨拖选移动：更新预览区间。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `x`：码内容左缘像素偏移；
/// 形参 `y`：码内容顶部像素偏移。
pub fn qr_drag(controller: &Rc<StartupController>, page: &LabelTplPage, x: f32, y: f32) {
    {
        let mut guard = page.rulegen.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        let Some(drag) = session.qr_drag else {
            return;
        };
        let content = session.model.selected_qr_content().to_owned();
        let offset = offset_at_xy(&content, x, y);
        session.qr_drag = Some(QrDrag {
            current_offset: offset,
            ..drag
        });
    }
    render_drag(controller, page);
}

/// 码轨拖选释放：按忽略模式分派注册区间并重建。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `x`：码内容左缘像素偏移；
/// 形参 `y`：码内容顶部像素偏移。
pub fn qr_release(controller: &Rc<StartupController>, page: &LabelTplPage, x: f32, y: f32) {
    {
        let mut guard = page.rulegen.borrow_mut();
        let Some(session) = guard.as_mut() else {
            return;
        };
        let Some(drag) = session.qr_drag.take() else {
            return;
        };
        let content = session.model.selected_qr_content().to_owned();
        let current_offset = offset_at_xy(&content, x, y);
        let start = drag.anchor_offset.min(current_offset);
        let end = drag.anchor_offset.max(current_offset);
        commit_qr_release_range(&mut session.model, start, end, session.qr_ignored_mode);
    }
    render_all(controller, page);
}

/// 设置当前 Tab 与「忽略通配」模式。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `tab`：0 识别文本、1 二维码文本。
pub fn set_tab(controller: &Rc<StartupController>, page: &LabelTplPage, tab: usize) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        session.tab = usize::from(tab != 0);
    }
    render_state(controller, page);
}

/// 切换当前 Tab 的「忽略通配」模式。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `on`：是否开启。
pub fn set_ignored_mode(controller: &Rc<StartupController>, page: &LabelTplPage, on: bool) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        if session.tab == 1 {
            session.qr_ignored_mode = on;
        } else {
            session.line_ignored_mode = on;
        }
    }
    render_state(controller, page);
}

/// 清除文字轨全部段与忽略区间。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn clear_line_marks(controller: &Rc<StartupController>, page: &LabelTplPage) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        session.model.clear_all_line_segments();
        session.line_ignore_unmarked_lines.clear();
        session.selected_segment = None;
    }
    render_all(controller, page);
}

/// 切换文字轨「忽略未标」批量标记：无记录时批量标记并记录行索引，再次点击恢复记录行。
///
/// 形参 `model`：工作台模型；
/// 形参 `tracked`：本次批量标记的行索引集合（空 = 未应用）。
/// 返回是否发生变更。
fn toggle_line_unmarked_marks(model: &mut WorkbenchModel, tracked: &mut Vec<usize>) -> bool {
    if tracked.is_empty() {
        let marked = model.mark_unmarked_lines_as_ignored();
        *tracked = marked.clone();
        !marked.is_empty()
    } else {
        let lines = std::mem::take(tracked);
        model.remove_ignored_ranges_of_lines(&lines);
        true
    }
}

/// 切换文字轨「忽略未标」批量标记。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn toggle_line_ignore_unmarked(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let changed = {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        toggle_line_unmarked_marks(&mut session.model, &mut session.line_ignore_unmarked_lines)
    };
    if changed {
        render_all(controller, page);
    }
}

/// 清除选中码的段与忽略区间。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn clear_qr_marks(controller: &Rc<StartupController>, page: &LabelTplPage) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        session.model.clear_qr_segments();
        session.qr_ignore_unmarked_ranges = None;
        session.selected_segment = None;
    }
    render_all(controller, page);
}

/// 切换选中码「忽略未标」批量标记：未应用时批量标记并记录区间，再次点击移除记录区间。
///
/// 形参 `model`：工作台模型；
/// 形参 `tracked`：本次批量新增的忽略区间（`None` = 未应用）。
/// 返回是否发生变更。
fn toggle_qr_unmarked_marks(
    model: &mut WorkbenchModel,
    tracked: &mut Option<Vec<FoldedRange>>,
) -> bool {
    if let Some(ranges) = tracked.take() {
        model.remove_qr_ignored_ranges_contained_in(&ranges);
        true
    } else {
        let added = model.mark_qr_unmarked_as_ignored();
        let non_empty = !added.is_empty();
        *tracked = non_empty.then_some(added);
        non_empty
    }
}

/// 切换选中码「忽略未标」批量标记。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn toggle_qr_ignore_unmarked(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let changed = {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        toggle_qr_unmarked_marks(&mut session.model, &mut session.qr_ignore_unmarked_ranges)
    };
    if changed {
        render_all(controller, page);
    }
}

/// 选择/取消选中段（图片叠层高亮）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `identity`：段身份；`None` 清空选中。
pub fn select_segment(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    identity: Option<u64>,
) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        session.selected_segment =
            identity.filter(|identity| find_segment(&session.model, *identity).is_some());
    }
    render_selection(controller, page);
}

/// 仅刷新选中态相关的叠层/行字符/码字符高亮（不重建段行组件，保留双击取消）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
fn render_selection(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let session = page.rulegen.borrow();
    let Some(session) = session.as_ref() else {
        return;
    };
    let state = window.global::<RuleGenState>();
    state.set_selected_segment(
        session
            .selected_segment
            .map_or(-1, |identity| i32::try_from(identity).unwrap_or(i32::MAX)),
    );
    state.set_lines(ModelRc::new(VecModel::from(build_lines(session))));
    state.set_qr_cards(ModelRc::new(VecModel::from(build_qr_cards(session))));
}

/// 双击色块取消段（行/码共用）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `identity`：段身份。
pub fn cancel_segment(controller: &Rc<StartupController>, page: &LabelTplPage, identity: u64) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(segment) = find_segment(&session.model, identity) else {
            return;
        };
        session.model.remove_segment(&segment);
        if session.selected_segment == Some(identity) {
            session.selected_segment = None;
        }
    }
    render_all(controller, page);
}

/// 双击忽略通配色块取消区间（行/码共用）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `source`：0 行轨、1 码轨；
/// 形参 `line`：行索引（码轨传入 -1）；
/// 形参 `start`：起始偏移；
/// 形参 `end`：结束偏移。
pub fn cancel_ignored(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    source: usize,
    line: usize,
    start: usize,
    end: usize,
) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        if source == 1 {
            session.model.cancel_qr_ignored_range(start, end);
        } else {
            session.model.cancel_ignored_range(line, start, end);
        }
    }
    render_all(controller, page);
}

/// 选择目标字段（同区间兄弟段已用字段拒绝）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `identity`：段身份；
/// 形参 `code`：字段编码（空串=清空）。
pub fn select_field(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    identity: u64,
    code: &str,
) {
    let mut rejected = false;
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(segment) = find_segment(&session.model, identity) else {
            return;
        };
        let field = (!code.is_empty()).then_some(code);
        if code.is_empty() {
            session.model.set_segment_field(&segment, None);
        } else if !session.model.set_segment_field(&segment, field) {
            // 对齐源：同区间兄弟段已用该字段时拒绝并清空选择（回退为未选字段，而非保留原值）。
            session.model.set_segment_field(&segment, None);
            rejected = true;
        }
    }
    if rejected {
        controller.toast(
            ToastKind::Warning,
            "该字段已被相同区间的另一段使用,请改选其他字段(同字段重复将导致提取值重复)",
        );
    }
    render_all(controller, page);
}

/// 设置段字符类型档位。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `identity`：段身份；
/// 形参 `tier`：档位。
pub fn select_tier(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    identity: u64,
    tier: ValueTier,
) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(segment) = find_segment(&session.model, identity) else {
            return;
        };
        session.model.set_segment_tier(&segment, Some(tier));
    }
    render_all(controller, page);
}

/// 提交段替换规则（失焦/弹窗确认共用；空白=清空并字段级同步）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `identity`：段身份；
/// 形参 `text`：输入框全文。
pub fn commit_escape(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    identity: u64,
    text: &str,
) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(segment) = find_segment(&session.model, identity) else {
            return;
        };
        let normalized = (!java_is_blank(text)).then_some(text);
        if normalized == segment.escape() {
            return;
        }
        session.model.set_segment_escape(&segment, normalized);
    }
    render_all(controller, page);
}

/// 提交主规则手改（回车通道；与自动合成等值则释放手改锁）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `track`：0 文字轨、1 码轨；
/// 形参 `text`：输入框文本。
pub fn commit_master_rule(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    track: usize,
    text: &str,
) {
    let (warnings, mismatch_warning) = {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        if track == 1 {
            session.qr_warned_on_commit = true;
            if text == session.model.auto_qr_master_rule() {
                session.model.reset_qr_master_rule_to_auto();
            } else {
                session.model.manual_edit_qr_rule(Some(text));
            }
            let outcome = resync_qr_marks(&mut session.model, text);
            let warnings = if session.model.selected_qr_index().is_some() {
                outcome.warnings
            } else {
                Vec::new()
            };
            let committed = session.model.compose_qr_master_rule();
            let mismatch_warning = if session.model.has_qr_rules() {
                let refs: Vec<&SegmentEntry> = session.model.qr_ref_mismatch(&committed);
                format_ref_mismatch_warning("二维码", &refs)
            } else {
                None
            };
            (warnings, mismatch_warning)
        } else {
            session.ocr_warned_on_commit = true;
            if text == session.model.auto_ocr_master_rule() {
                session.model.reset_ocr_master_rule_to_auto();
            } else {
                session.model.manual_edit_ocr_rule(Some(text));
            }
            let outcome = resync_line_marks(&mut session.model, text);
            let committed = session.model.compose_ocr_master_rule();
            let mismatch_warning = if session.model.has_ocr_rules() {
                format_ocr_ref_mismatch_warning(&session.model, &committed)
            } else {
                None
            };
            (outcome.warnings, mismatch_warning)
        }
    };
    for warning in warnings {
        controller.toast(ToastKind::Warning, warning);
    }
    if let Some(message) = mismatch_warning {
        controller.toast(ToastKind::Warning, message);
    }
    render_all(controller, page);
    force_master_sync(controller, track);
}

/// 文字轨主规则手改提交后的引用失配警示（按行聚合前缀，多行换行合并）。
///
/// 形参 `model`：工作台模型；
/// 形参 `committed`：模型已提交的主规则文本。
fn format_ocr_ref_mismatch_warning(model: &WorkbenchModel, committed: &str) -> Option<String> {
    let mut by_line: BTreeMap<usize, Vec<&SegmentEntry>> = BTreeMap::new();
    for segment in model.ocr_ref_mismatch(committed) {
        by_line
            .entry(segment.source_index())
            .or_default()
            .push(segment);
    }
    if by_line.is_empty() {
        return None;
    }
    let parts: Vec<String> = by_line
        .into_iter()
        .filter_map(|(line_index, segments)| {
            format_ref_mismatch_warning(&format!("行 {} 的", line_index + 1), &segments)
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// 主规则输入框失焦：提交态且本轮回车未警示时校验引用失配。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `track`：0 文字轨、1 码轨；
/// 形参 `text`：输入框当前文本。
pub fn master_blur(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    track: usize,
    text: &str,
) {
    let mut session = page.rulegen.borrow_mut();
    let Some(session) = session.as_mut() else {
        return;
    };
    if track == 1 {
        let committed = session.model.compose_qr_master_rule();
        let warned_on_commit = std::mem::take(&mut session.qr_warned_on_commit);
        if should_warn_ref_mismatch_on_focus_lost(Some(text), &committed, warned_on_commit)
            && let Some(message) =
                format_ref_mismatch_warning("二维码", &session.model.qr_ref_mismatch(&committed))
        {
            controller.toast(ToastKind::Warning, message);
        }
    } else {
        let committed = session.model.compose_ocr_master_rule();
        let warned_on_commit = std::mem::take(&mut session.ocr_warned_on_commit);
        if should_warn_ref_mismatch_on_focus_lost(Some(text), &committed, warned_on_commit)
            && let Some(message) = format_ocr_ref_mismatch_warning(&session.model, &committed)
        {
            controller.toast(ToastKind::Warning, message);
        }
    }
}

/// 恢复主规则到自动合成（清手改锁，不清段）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `track`：0 文字轨、1 码轨。
pub fn restore_master_rule(controller: &Rc<StartupController>, page: &LabelTplPage, track: usize) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        if track == 1 {
            session.model.reset_qr_master_rule_to_auto();
        } else {
            session.model.reset_ocr_master_rule_to_auto();
        }
    }
    render_all(controller, page);
    force_master_sync(controller, track);
}

/// 切换文字轨锚点模式（切换即按当前段重合成）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `on`：是否开启。
pub fn toggle_anchor_mode(controller: &Rc<StartupController>, page: &LabelTplPage, on: bool) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        session.model.set_ocr_anchor_mode(on);
        session.model.reset_ocr_master_rule_to_auto();
    }
    render_all(controller, page);
}

/// 关闭二级弹窗返回工作台。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn close_sub_dialog(controller: &Rc<StartupController>, page: &LabelTplPage) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        match session.sub_dialog {
            SubDialog::Test => {
                session.test = TestDialogState::default();
                session.test_rules.clear();
                session.test_ocr_master = None;
                session.test_qr_master = None;
            }
            SubDialog::Escape => session.escape = None,
            SubDialog::ConfirmResult => session.result = None,
            SubDialog::QrInput => session.qr_input = None,
            SubDialog::Message => session.pending_message = None,
            SubDialog::None => return,
        }
        session.sub_dialog = SubDialog::None;
    }
    render_state(controller, page);
}

/// 更新格式转换弹窗勾选态。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `index`：模板下标；
/// 形参 `checked`：勾选态。
pub fn escape_toggle(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    index: usize,
    checked: bool,
) {
    let mut changed = false;
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(state) = session.escape.as_mut() else {
            return;
        };
        if let Some(slot) = state.checked.get_mut(index) {
            *slot = checked;
            changed = true;
        }
    }
    if changed {
        render_escape_data_only(controller, page);
    }
}

/// 更新格式转换弹窗日期源选中项。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `index`：源项下标。
pub fn escape_source_selected(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    index: usize,
) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(state) = session.escape.as_mut() else {
            return;
        };
        if index < state.source_items.len() {
            state.source_index = index;
        }
    }
    render_escape_data_only(controller, page);
}

/// 更新格式转换弹窗日期目标编辑文本。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `text`：目标格式文本。
pub fn escape_target_edited(controller: &Rc<StartupController>, page: &LabelTplPage, text: String) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(state) = session.escape.as_mut() else {
            return;
        };
        state.target_text = text;
    }
    render_escape_data_only(controller, page);
}

/// 更新确认配置结果弹窗规则行编辑文本。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `index`：规则行下标；
/// 形参 `ocr_text`：识别提取规则文本；
/// 形参 `escape_text`：替换规则文本；
/// 形参 `qr_text`：二维码提取规则文本。
pub fn confirm_rule_edited(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    index: usize,
    ocr_text: String,
    escape_text: String,
    qr_text: String,
) {
    let _ = controller;
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(state) = session.result.as_mut() else {
            return;
        };
        let Some(entry) = state.entries.get_mut(index) else {
            return;
        };
        entry.ocr_text = ocr_text;
        entry.escape_text = escape_text;
        entry.qr_text = qr_text;
    }
}

/// 更新确认配置结果弹窗主规则编辑文本。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `track`：0 识别匹配规则、1 二维码匹配规则；
/// 形参 `text`：当前文本。
pub fn confirm_master_edited(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    track: usize,
    text: String,
) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(state) = session.result.as_mut() else {
            return;
        };
        if track == 1 {
            state.qr_master_text = text;
        } else {
            state.ocr_master_text = text;
        }
    }
    let _ = controller;
}

/// 恢复确认配置结果弹窗主规则到打开时值。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `track`：0 识别匹配规则、1 二维码匹配规则。
pub fn confirm_master_restore(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    track: usize,
) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(state) = session.result.as_mut() else {
            return;
        };
        if track == 1 {
            state.qr_master_text = state.qr_initial.clone();
        } else {
            state.ocr_master_text = state.ocr_initial.clone();
        }
    }
    render_state(controller, page);
}

/// 重置工作台界面全局状态（会话结束/登出）。
///
/// 形参 `window`：主窗口实例。
pub fn reset_window_state(window: &AppWindow) {
    let state = window.global::<RuleGenState>();
    state.set_lines(ModelRc::new(VecModel::from(Vec::<RuleGenLine>::new())));
    state.set_line_segments(ModelRc::new(
        VecModel::from(Vec::<RuleGenSegmentRow>::new()),
    ));
    state.set_line_ignored(ModelRc::new(
        VecModel::from(Vec::<RuleGenIgnoredRow>::new()),
    ));
    state.set_qr_cards(ModelRc::new(VecModel::from(Vec::<RuleGenQrCard>::new())));
    state.set_qr_segments(ModelRc::new(
        VecModel::from(Vec::<RuleGenSegmentRow>::new()),
    ));
    state.set_qr_ignored(ModelRc::new(
        VecModel::from(Vec::<RuleGenIgnoredRow>::new()),
    ));
    state.set_overlays(ModelRc::new(VecModel::from(Vec::<RuleGenOverlay>::new())));
    state.set_image(Image::default());
    state.set_sub_dialog(0);
    state.set_lines_loading(false);
    state.set_qr_loading(false);
    state.set_drag_active(false);
    state.set_view_only(false);
    state.set_active_tab(0);
    state.set_lines_error("".into());
    state.set_qr_error("".into());
    state.set_ocr_master_display("".into());
    state.set_qr_master_display("".into());
    state.set_qr_ambiguity("".into());
    state.set_anchor_mode(false);
    state.set_line_ignored_mode(false);
    state.set_qr_ignored_mode(false);
    state.set_line_ignore_unmarked(false);
    state.set_qr_ignore_unmarked(false);
    state.set_ocr_master_sync_seq(0);
    state.set_qr_master_sync_seq(0);
    state.set_focus_seq(0);
    state.set_focus_target(0);
}

/// 重置工作台界面全局状态（会话结束/登出）。
///
/// 形参 `controller`：启动流控制器。
pub fn reset_state(controller: &StartupController) {
    if let Some(window) = controller.window.upgrade() {
        reset_window_state(&window);
    }
}

// ===== Slint 渲染 =====

/// 判断主规则显示值是否变化：返回 `(文字轨变化, 码轨变化)`。
///
/// 形参 `current_ocr`：界面当前文字轨显示值；
/// 形参 `current_qr`：界面当前码轨显示值；
/// 形参 `next_ocr`：模型最新文字轨显示值；
/// 形参 `next_qr`：模型最新码轨显示值。
pub fn master_display_changed(
    current_ocr: &str,
    current_qr: &str,
    next_ocr: &str,
    next_qr: &str,
) -> (bool, bool) {
    (current_ocr != next_ocr, current_qr != next_qr)
}

/// 主规则输入草稿的同步动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterSyncAction {
    /// 提交/恢复：即使显示值未变、输入框持焦也强制回写显示值。
    Force,
    /// 显示值变化且输入框未持焦：回写显示值。
    Update,
    /// 保留草稿：持焦编辑中的显示变化，或与本次事件无关。
    Skip,
}

/// 决定主规则输入草稿的同步动作（Slint 行组件镜像规则的纯逻辑模型）。
///
/// 形参 `track`：本行所属轨（0 文字轨、1 码轨）；
/// 形参 `event_track`：本次提交/恢复事件所属轨（`None` 表示普通显示重绘）；
/// 形参 `display_changed`：本轨显示值是否变化；
/// 形参 `focused`：本轨输入框是否持焦。
pub fn master_sync_action(
    track: usize,
    event_track: Option<usize>,
    display_changed: bool,
    focused: bool,
) -> MasterSyncAction {
    if event_track == Some(track) {
        MasterSyncAction::Force
    } else if display_changed && !focused {
        MasterSyncAction::Update
    } else {
        MasterSyncAction::Skip
    }
}

/// 写入双主规则显示值；仅在显示值变化时更新属性。
///
/// 显示值变化只驱动未持焦输入框回写草稿；持焦输入框的提交/恢复回显由按轨递增的
/// `ocr-master-sync-seq`/`qr-master-sync-seq` 单独触发，一轨刷新不会覆盖另一轨
/// 持焦中的未提交草稿。
///
/// 形参 `state`：工作台 Slint 全局状态；
/// 形参 `ocr`：模型最新文字轨显示值；
/// 形参 `qr`：模型最新码轨显示值。
fn publish_master_displays(state: &RuleGenState, ocr: String, qr: String) {
    let current_ocr = state.get_ocr_master_display();
    let current_qr = state.get_qr_master_display();
    let (ocr_changed, qr_changed) = master_display_changed(&current_ocr, &current_qr, &ocr, &qr);
    if ocr_changed {
        state.set_ocr_master_display(ocr.into());
    }
    if qr_changed {
        state.set_qr_master_display(qr.into());
    }
}

/// 提交/恢复后强制回显本轨的模型显示值。
///
/// 提交/恢复是本轨显式事件：即使组合显示值与之前相同（如清空回车回到自动规则）、
/// 输入框仍持焦，也要把模型显示值回写输入框，避免留下与服务端不一致的草稿。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `track`：0 文字轨、1 码轨。
fn force_master_sync(controller: &Rc<StartupController>, track: usize) {
    if master_sync_action(track, Some(track), false, true) != MasterSyncAction::Force {
        return;
    }
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let state = window.global::<RuleGenState>();
    if track == 1 {
        state.set_qr_master_sync_seq(state.get_qr_master_sync_seq().wrapping_add(1));
    } else {
        state.set_ocr_master_sync_seq(state.get_ocr_master_sync_seq().wrapping_add(1));
    }
}

/// 请求把焦点送回工作台按钮（打开或二级弹窗关闭后由 `focus-seq` 响应）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `target`：焦点目标（0 默认按钮、1 测试按钮）。
fn request_workbench_focus(controller: &Rc<StartupController>, target: i32) {
    if let Some(window) = controller.window.upgrade() {
        let state = window.global::<RuleGenState>();
        state.set_focus_target(target);
        state.set_focus_seq(state.get_focus_seq().wrapping_add(1));
    }
}

/// 二级弹窗从展开切回无（关闭）时是否应归还工作台焦点。
///
/// 形参 `previous`：变更前的二级弹窗下标；
/// 形参 `next`：变更后的二级弹窗下标。
pub fn should_restore_workbench_focus(previous: i32, next: i32) -> bool {
    previous != 0 && next == 0
}

/// 二级弹窗关闭后的工作台焦点目标：测试弹窗（下标 2）关闭回「测试」按钮（源焦点
/// 始终留在触发测试的按钮上），其余回默认按钮。
///
/// 形参 `previous`：变更前的二级弹窗下标；
/// 形参 `next`：变更后的二级弹窗下标。
pub fn workbench_focus_target(previous: i32, next: i32) -> i32 {
    if next == 0 && previous == 2 { 1 } else { 0 }
}

/// 渲染全部工作台界面状态（主区 + 二级弹窗 + 拖选预览）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn render_all(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let _perf = perf::scope("rulegen.render_all");
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    {
        let session = page.rulegen.borrow();
        let Some(session) = session.as_ref() else {
            return;
        };
        let state = window.global::<RuleGenState>();
        state.set_view_only(session.input.view_only);
        state.set_active_tab(session.tab as i32);
        state.set_lines_loading(session.lines_loading);
        state.set_qr_loading(session.qr_loading);
        state.set_lines_error(session.lines_error.clone().unwrap_or_default().into());
        state.set_qr_error(session.qr_error.clone().unwrap_or_default().into());
        state.set_line_ignored_mode(session.line_ignored_mode);
        state.set_qr_ignored_mode(session.qr_ignored_mode);
        state.set_line_ignore_unmarked(!session.line_ignore_unmarked_lines.is_empty());
        state.set_qr_ignore_unmarked(session.qr_ignore_unmarked_ranges.is_some());
        state.set_anchor_mode(session.model.is_ocr_anchor_mode());
        publish_master_displays(
            &state,
            session.model.compose_ocr_master_rule(),
            session.model.compose_qr_master_rule(),
        );
        state.set_qr_ambiguity(qr_ambiguity_text(&session.model).into());
        state.set_empty_lines_hint(RULEGEN_EMPTY_LINES_HINT.into());
        state.set_image(session.image.clone().unwrap_or_default());
        state.set_image_width(session.image_width);
        state.set_image_height(session.image_height);
        state.set_overlays(ModelRc::new(VecModel::from(build_overlays(session))));
        state.set_selected_segment(
            session
                .selected_segment
                .map_or(-1, |identity| i32::try_from(identity).unwrap_or(i32::MAX)),
        );
        state.set_lines(ModelRc::new(VecModel::from(build_lines(session))));
        state.set_line_segments(ModelRc::new(VecModel::from(build_segment_rows(
            session,
            SegSource::Line,
        ))));
        state.set_line_ignored(ModelRc::new(VecModel::from(build_ignored_rows(
            session,
            SegSource::Line,
        ))));
        state.set_qr_cards(ModelRc::new(VecModel::from(build_qr_cards(session))));
        state.set_qr_segments(ModelRc::new(VecModel::from(build_segment_rows(
            session,
            SegSource::Qr,
        ))));
        state.set_qr_ignored(ModelRc::new(VecModel::from(build_ignored_rows(
            session,
            SegSource::Qr,
        ))));
        state.set_drag_active(false);
    }
    render_sub_dialog_and_kind(controller, page);
}

/// 仅渲染状态属性与模型（不重建二级弹窗数据），供拖选预览与轻量交互使用。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn render_state(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    {
        let session = page.rulegen.borrow();
        let Some(session) = session.as_ref() else {
            return;
        };
        let state = window.global::<RuleGenState>();
        state.set_active_tab(session.tab as i32);
        state.set_lines_loading(session.lines_loading);
        state.set_qr_loading(session.qr_loading);
        state.set_lines_error(session.lines_error.clone().unwrap_or_default().into());
        state.set_qr_error(session.qr_error.clone().unwrap_or_default().into());
        state.set_line_ignored_mode(session.line_ignored_mode);
        state.set_qr_ignored_mode(session.qr_ignored_mode);
        state.set_line_ignore_unmarked(!session.line_ignore_unmarked_lines.is_empty());
        state.set_qr_ignore_unmarked(session.qr_ignore_unmarked_ranges.is_some());
        state.set_anchor_mode(session.model.is_ocr_anchor_mode());
        publish_master_displays(
            &state,
            session.model.compose_ocr_master_rule(),
            session.model.compose_qr_master_rule(),
        );
        state.set_qr_ambiguity(qr_ambiguity_text(&session.model).into());
    }
    render_sub_dialog_and_kind(controller, page);
}

/// 仅刷新拖选预览属性与行/码字符样式（不重建模型容器）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn render_drag(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let session = page.rulegen.borrow();
    let Some(session) = session.as_ref() else {
        return;
    };
    let state = window.global::<RuleGenState>();
    if let Some(drag) = session.line_drag {
        state.set_drag_active(true);
        state.set_drag_kind(0);
        state.set_drag_anchor_line(drag.anchor_line as i32);
        state.set_drag_anchor_offset(drag.anchor_offset as i32);
        state.set_drag_current_line(drag.current_line as i32);
        state.set_drag_current_offset(drag.current_offset as i32);
    } else if let Some(drag) = session.qr_drag {
        state.set_drag_active(true);
        state.set_drag_kind(1);
        state.set_drag_anchor_line(-1);
        state.set_drag_anchor_offset(drag.anchor_offset as i32);
        state.set_drag_current_line(-1);
        state.set_drag_current_offset(drag.current_offset as i32);
    } else {
        state.set_drag_active(false);
    }
}

/// 先写二级弹窗数据再切换其可见类别，避免组件以旧数据挂载。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
fn render_sub_dialog_and_kind(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let index = {
        let session = page.rulegen.borrow();
        session
            .as_ref()
            .map_or(0, |session| sub_dialog_index(&session.sub_dialog))
    };
    render_sub_dialog(controller, page);
    if let Some(window) = controller.window.upgrade() {
        let state = window.global::<RuleGenState>();
        let previous = state.get_sub_dialog();
        state.set_sub_dialog(index);
        if should_restore_workbench_focus(previous, index) {
            request_workbench_focus(controller, workbench_focus_target(previous, index));
        }
    }
}

/// 渲染二级弹窗数据（按当前类别写入对应全局状态）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn render_sub_dialog(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let session = page.rulegen.borrow();
    let Some(session) = session.as_ref() else {
        return;
    };
    match session.sub_dialog {
        SubDialog::Test => render_test_data(&window, session),
        SubDialog::Escape => render_escape_data(&window, session),
        SubDialog::ConfirmResult => render_confirm_data(&window, session),
        SubDialog::QrInput => render_qr_input_data(&window, session),
        SubDialog::Message | SubDialog::None => {}
    }
}

/// 仅刷新格式转换模板弹窗数据（不重建工作台主区）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
fn render_escape_data_only(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let session = page.rulegen.borrow();
    let Some(session) = session.as_ref() else {
        return;
    };
    render_escape_values(&window, session);
}

/// 渲染回测弹窗数据。
///
/// 形参 `window`：主窗口实例；
/// 形参 `session`：工作台会话。
fn render_test_data(window: &AppWindow, session: &RuleGenSession) {
    let state = window.global::<RuleGenTestState>();
    state.set_ocr_text(session.test.ocr_text.clone().into());
    let inputs: Vec<RuleGenTestInput> = session
        .test
        .qr_displays
        .iter()
        .enumerate()
        .map(|(index, text)| RuleGenTestInput {
            index: index as i32,
            text: text.clone().into(),
        })
        .collect();
    state.set_qr_inputs(ModelRc::new(VecModel::from(inputs)));
    render_test_results_data(window, session);
}

/// 仅刷新回测结果与各码行命中标记模型（不重建码输入行，避免输入暂停时丢失焦点）。
///
/// 形参 `window`：主窗口实例；
/// 形参 `session`：工作台会话。
fn render_test_results_data(window: &AppWindow, session: &RuleGenSession) {
    let state = window.global::<RuleGenTestState>();
    let hits: Vec<bool> = session.test.qr_hits.clone();
    state.set_qr_hits(ModelRc::new(VecModel::from(hits)));
    let results: Vec<RuleGenTestResult> = session
        .test
        .results
        .iter()
        .map(|row| RuleGenTestResult {
            field: row.field.clone().into(),
            ocr_value: row.ocr_value.clone().into(),
            qr_value: row.qr_value.clone().into(),
        })
        .collect();
    state.set_results(ModelRc::new(VecModel::from(results)));
}

/// 渲染格式转换模板弹窗数据（模板列表仅在打开弹窗/全量渲染时重建）。
///
/// 形参 `window`：主窗口实例；
/// 形参 `session`：工作台会话。
fn render_escape_data(window: &AppWindow, session: &RuleGenSession) {
    let state = window.global::<RuleGenEscapeState>();
    let templates: Vec<RuleGenEscapeTemplate> = ESCAPE_TEMPLATES
        .iter()
        .map(|template| RuleGenEscapeTemplate {
            name: template.name.into(),
            hint: template.hint.into(),
        })
        .collect();
    state.set_templates(ModelRc::new(VecModel::from(templates)));
    render_escape_values(window, session);
}

/// 刷新格式转换模板弹窗的取值类状态（不重建模板列表模型，保留勾选/下拉组件与焦点）。
///
/// 形参 `window`：主窗口实例；
/// 形参 `session`：工作台会话。
fn render_escape_values(window: &AppWindow, session: &RuleGenSession) {
    let Some(state_data) = session.escape.as_ref() else {
        return;
    };
    let state = window.global::<RuleGenEscapeState>();
    let checks: Vec<bool> = state_data.checked.clone();
    state.set_checked(ModelRc::new(VecModel::from(checks)));
    let sources: Vec<SlintComboItem> = state_data
        .source_items
        .iter()
        .map(|item| SlintComboItem {
            value: item.clone().into(),
            label: item.clone().into(),
        })
        .collect();
    state.set_source_items(ModelRc::new(VecModel::from(sources)));
    state.set_source_index(state_data.source_index as i32);
    state.set_target_text(state_data.target_text.clone().into());
    state.set_target_items(ModelRc::new(VecModel::from(
        state_data
            .target_items
            .iter()
            .map(|item| SlintComboItem {
                value: item.clone().into(),
                label: item.clone().into(),
            })
            .collect::<Vec<_>>(),
    )));
}

/// 渲染确认配置结果弹窗数据。
///
/// 形参 `window`：主窗口实例；
/// 形参 `session`：工作台会话。
fn render_confirm_data(window: &AppWindow, session: &RuleGenSession) {
    let Some(state_data) = session.result.as_ref() else {
        return;
    };
    let state = window.global::<RuleGenConfirmState>();
    let rows: Vec<RuleGenResultRow> = state_data
        .entries
        .iter()
        .map(|entry| RuleGenResultRow {
            field: entry.planned.target_field.clone().into(),
            ocr_text: entry.ocr_text.clone().into(),
            escape_text: entry.escape_text.clone().into(),
            qr_text: entry.qr_text.clone().into(),
        })
        .collect();
    state.set_rows(ModelRc::new(VecModel::from(rows)));
    state.set_ocr_visible(state_data.ocr_visible);
    state.set_qr_visible(state_data.qr_visible);
    state.set_ocr_master_text(state_data.ocr_master_text.clone().into());
    state.set_qr_master_text(state_data.qr_master_text.clone().into());
    let anomalies: Vec<SharedString> = state_data
        .anomalies
        .iter()
        .map(|item| item.clone().into())
        .collect();
    state.set_anomalies(ModelRc::new(VecModel::from(anomalies)));
}

/// 渲染二维码内容输入弹窗数据。
///
/// 形参 `window`：主窗口实例；
/// 形参 `session`：工作台会话。
fn render_qr_input_data(window: &AppWindow, session: &RuleGenSession) {
    let Some(input) = session.qr_input.as_ref() else {
        return;
    };
    let state = window.global::<RuleGenQrInputState>();
    state.set_title(
        if input.index.is_some() {
            QR_INPUT_TITLE_EDIT
        } else {
            QR_INPUT_TITLE_ADD
        }
        .into(),
    );
    state.set_text(input.text.clone().into());
    state.set_error_visible(input.error_visible);
}

/// 写入二维码输入弹窗文本（用户编辑）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `text`：输入框当前文本。
pub fn qr_input_edited(controller: &Rc<StartupController>, page: &LabelTplPage, text: String) {
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        let Some(input) = session.qr_input.as_mut() else {
            return;
        };
        input.text = text;
        input.error_visible = false;
    }
    // 错误提示随输入复位，无需重建整个工作台。
    if let Some(window) = controller.window.upgrade() {
        window
            .global::<RuleGenQrInputState>()
            .set_error_visible(false);
    }
    let _ = page;
}

/// 渲染工作台重试/错误等轻量消息层。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `title`：标题；
/// 形参 `message`：正文；
/// 形参 `accept_text`：确认按钮文案；
/// 形参 `banner`：危险横幅；
/// 形参 `danger`：是否危险确认。
pub fn render_message(
    controller: &Rc<StartupController>,
    title: &str,
    message: &str,
    accept_text: &str,
    banner: &str,
    danger: bool,
) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let state = window.global::<RuleGenMessageState>();
    state.set_title(title.into());
    state.set_message(message.into());
    state.set_accept_text(accept_text.into());
    state.set_banner(banner.into());
    state.set_danger(danger);
}

/// 构造码轨歧义警示文本（命中数 >1 才显示）。
///
/// 文案不带 `⚠` 前缀：Slint 侧用 Feather alert-triangle 图标呈现警示，
/// 避免打包字体缺字回退。
///
/// 形参 `model`：工作台模型。
fn qr_ambiguity_text(model: &WorkbenchModel) -> String {
    let hits = model.qr_master_rule_hit_count();
    if hits > 1 {
        format!("该规则会同时命中图中 {hits} 个码,识别顺序变化可能选错码,建议圈选一段独有内容")
    } else {
        String::new()
    }
}

/// 二级弹窗类别到 Slint `sub-dialog` 下标。
///
/// 形参 `dialog`：二级弹窗类别。
fn sub_dialog_index(dialog: &SubDialog) -> i32 {
    match dialog {
        SubDialog::None => 0,
        SubDialog::Message => 1,
        SubDialog::Test => 2,
        SubDialog::Escape => 3,
        SubDialog::ConfirmResult => 4,
        SubDialog::QrInput => 5,
    }
}

/// 构造行轨字符与段模型（含选择/忽略/拖选预览样式）。
///
/// 形参 `session`：工作台会话。
fn build_lines(session: &RuleGenSession) -> Vec<RuleGenLine> {
    let snapshot = session.model.snapshot();
    snapshot
        .lines
        .iter()
        .map(|line| {
            let mut styles = vec![0i32; Utf16Str::from_str(&line.text).len()];
            for segment in &line.segments {
                let style = if session.selected_segment == Some(segment.identity()) {
                    3
                } else {
                    1
                };
                paint_range(&mut styles, segment.start(), segment.end(), style);
            }
            for range in &line.ignored_ranges {
                paint_range(&mut styles, range.start, range.end, 2);
            }
            let rows = build_char_rows(&line.text, &styles);
            RuleGenLine {
                index: line.index as i32,
                text: line.text.clone().into(),
                rows: ModelRc::new(VecModel::from(rows)),
                unit_count: Utf16Str::from_str(&line.text).len() as i32,
                manual: line.manual_rule.is_some(),
                x: line.bounds.map_or(0.0, |bounds| bounds.x),
                y: line.bounds.map_or(0.0, |bounds| bounds.y),
                width: line.bounds.map_or(0.0, |bounds| bounds.width),
                height: line.bounds.map_or(0.0, |bounds| bounds.height),
            }
        })
        .collect()
}

/// 构造按 `\n` 拆分的字符行模型。
///
/// 形参 `text`：行文本（换行符作为行分隔，不产生渲染单元）；
/// 形参 `styles`：按 UTF-16 码元对齐的样式（0 普通、1 段、2 忽略、3 选中段）。
fn build_char_rows(text: &str, styles: &[i32]) -> Vec<RuleGenCharRow> {
    let mut rows = Vec::new();
    let mut offset = 0usize;
    for row_text in text_rows(text) {
        let mut chars = Vec::new();
        for ch in row_text.chars() {
            let style = styles.get(offset).copied().unwrap_or(0);
            chars.push(RuleGenChar {
                ch: display_char(ch).into(),
                width: display_char_width(ch),
                style,
                start: offset as i32,
                end: (offset + ch.len_utf16()) as i32,
            });
            offset += ch.len_utf16();
        }
        rows.push(RuleGenCharRow {
            chars: ModelRc::new(VecModel::from(chars)),
        });
        // 每个拆分结果后都有一个换行符（末尾已剔除的行也按原偏移推进，不再产生单元）。
        offset += 1;
    }
    rows
}

/// 把区间样式写入按 UTF-16 码元对齐的样式数组。
///
/// 形参 `styles`：样式数组；
/// 形参 `start`：起始偏移；
/// 形参 `end`：结束偏移；
/// 形参 `style`：样式值。
fn paint_range(styles: &mut [i32], start: usize, end: usize, style: i32) {
    let start = start.min(styles.len());
    let end = end.min(styles.len());
    for slot in styles.iter_mut().take(end).skip(start) {
        *slot = style;
    }
}

/// 构造段配置行模型（行轨或码轨）。
///
/// 形参 `session`：工作台会话；
/// 形参 `source`：段来源轨。
fn build_segment_rows(session: &RuleGenSession, source: SegSource) -> Vec<RuleGenSegmentRow> {
    let segments: Vec<&SegmentEntry> = match source {
        SegSource::Line => session.model.all_line_segments(),
        SegSource::Qr => session.model.qr_segments().iter().collect(),
    };
    segments
        .into_iter()
        .map(|segment| {
            let used: BTreeSet<String> = session
                .model
                .used_fields_of_same_range_siblings(segment)
                .into_iter()
                .collect();
            let fields = build_field_items(&session.field_pool, &used);
            let field_label = segment
                .field()
                .map(|code| field_name(&session.field_names, code))
                .unwrap_or_else(|| "选目标字段".to_owned());
            RuleGenSegmentRow {
                source: if source == SegSource::Qr { 1 } else { 0 },
                identity: segment.identity() as i32,
                line: if source == SegSource::Qr {
                    -1
                } else {
                    segment.source_index() as i32
                },
                text: segment.text().into(),
                tier: match segment.tier() {
                    ValueTier::Unrestricted => 0,
                    ValueTier::Numeric => 1,
                    ValueTier::Alphanumeric => 2,
                },
                field: segment.field().unwrap_or_default().into(),
                field_label: field_label.into(),
                ref_text: segment.extraction_ref().into(),
                escape: segment.escape().unwrap_or_default().into(),
                fields: ModelRc::new(VecModel::from(fields)),
            }
        })
        .collect()
}

/// 构造忽略通配行模型（行轨按行序/起始排序，码轨按起始排序）。
///
/// 形参 `session`：工作台会话；
/// 形参 `source`：段来源轨。
fn build_ignored_rows(session: &RuleGenSession, source: SegSource) -> Vec<RuleGenIgnoredRow> {
    let mut rows = Vec::new();
    match source {
        SegSource::Line => {
            for line in session.model.snapshot().lines {
                for range in line.ignored_ranges {
                    let text = Utf16Str::from_str(&line.text).slice(range.start, range.end);
                    rows.push(RuleGenIgnoredRow {
                        source: 0,
                        line: line.index as i32,
                        start: range.start as i32,
                        end: range.end as i32,
                        text: text.into(),
                    });
                }
            }
        }
        SegSource::Qr => {
            let content = session.model.selected_qr_content().to_owned();
            let mut ranges: Vec<FoldedRange> = session.model.qr_ignored_ranges().to_vec();
            ranges.sort_by_key(|range| range.start);
            for range in ranges {
                let text = Utf16Str::from_str(&content).slice(range.start, range.end);
                rows.push(RuleGenIgnoredRow {
                    source: 1,
                    line: -1,
                    start: range.start as i32,
                    end: range.end as i32,
                    text: text.into(),
                });
            }
        }
    }
    rows
}

/// 构造二维码卡片模型（仅选中卡渲染段标记样式）。
///
/// 形参 `session`：工作台会话。
fn build_qr_cards(session: &RuleGenSession) -> Vec<RuleGenQrCard> {
    let selected = session.model.selected_qr_index();
    session
        .model
        .qr_contents()
        .into_iter()
        .enumerate()
        .map(|(index, content)| {
            let is_selected = selected == Some(index);
            let mut styles = vec![0i32; Utf16Str::from_str(content).len()];
            if is_selected {
                for segment in session.model.qr_segments() {
                    let style = if session.selected_segment == Some(segment.identity()) {
                        3
                    } else {
                        1
                    };
                    paint_range(&mut styles, segment.start(), segment.end(), style);
                }
                for range in session.model.qr_ignored_ranges() {
                    paint_range(&mut styles, range.start, range.end, 2);
                }
            }
            RuleGenQrCard {
                index: index as i32,
                content: content.into(),
                rows: ModelRc::new(VecModel::from(build_char_rows(content, &styles))),
                unit_count: Utf16Str::from_str(content).len() as i32,
                manual: session.model.is_qr_manual(index),
                selected: is_selected,
            }
        })
        .collect()
}

/// 构造目标字段下拉项（按禁用集合过滤）。
///
/// 形参 `field_pool`：启用字段池；
/// 形参 `disabled`：禁用字段编码集合。
fn build_field_items(
    field_pool: &[OcrLabelField],
    disabled: &BTreeSet<String>,
) -> Vec<SlintComboItem> {
    field_pool
        .iter()
        .filter(|field| !disabled.contains(&field.field_code))
        .map(|field| SlintComboItem {
            value: field.field_code.clone().into(),
            label: format!("{} {}", field.field_name, field.field_code).into(),
        })
        .collect()
}

/// 构造图片叠层矩形（行框/段/忽略/二维码标记，像素坐标）。
///
/// 形参 `session`：工作台会话。
fn build_overlays(session: &RuleGenSession) -> Vec<RuleGenOverlay> {
    let mut overlays = Vec::new();
    for line in session.model.snapshot().lines {
        let Some(bounds) = line.bounds else {
            continue;
        };
        overlays.push(RuleGenOverlay {
            x: bounds.x,
            y: bounds.y,
            width: bounds.width,
            height: bounds.height,
            kind: 0,
            identity: -1,
            selected: false,
        });
        let unit_len = Utf16Str::from_str(&line.text).len().max(1) as f32;
        let unit_width = bounds.width / unit_len;
        for segment in &line.segments {
            let selected = session.selected_segment == Some(segment.identity());
            overlays.push(RuleGenOverlay {
                x: bounds.x + segment.start() as f32 * unit_width,
                y: bounds.y,
                width: (segment.end() - segment.start()) as f32 * unit_width,
                height: bounds.height,
                kind: 1,
                identity: segment.identity() as i32,
                selected,
            });
        }
        for range in &line.ignored_ranges {
            overlays.push(RuleGenOverlay {
                x: bounds.x + range.start as f32 * unit_width,
                y: bounds.y,
                width: range.len() as f32 * unit_width,
                height: bounds.height,
                kind: 2,
                identity: -1,
                selected: false,
            });
        }
    }
    if let Some(qr) = &session.qr_result {
        for (index, entry) in qr.iter().enumerate() {
            let Some(bbox) = &entry.bbox else {
                continue;
            };
            overlays.push(RuleGenOverlay {
                x: bbox.left as f32,
                y: bbox.top as f32,
                width: bbox.width as f32,
                height: bbox.height as f32,
                kind: 3,
                identity: index as i32,
                selected: session.model.selected_qr_index() == Some(index),
            });
        }
    }
    overlays
}

/// 绑定工作台与四个二级弹窗的全部 Slint 回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let state = window.global::<RuleGenState>();

    {
        let controller = Rc::clone(controller);
        state.on_close(move || run_with_page(&controller, |page| request_close(&controller, page)));
    }
    {
        let controller = Rc::clone(controller);
        state.on_test_requested(move || {
            run_with_page(&controller, |page| open_test_dialog(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_confirm_requested(move || {
            run_with_page(&controller, |page| open_confirm_result(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_tab_changed(move |tab| {
            run_with_page(&controller, |page| set_tab(&controller, page, tab as usize))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_ignored_mode_changed(move |on| {
            run_with_page(&controller, |page| set_ignored_mode(&controller, page, on))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_reference_image(move || {
            let path = with_page(&controller, |page| {
                page.rulegen
                    .borrow()
                    .as_ref()
                    .map(|session| session.input.image_path.clone())
            })
            .flatten();
            if let Some(path) = path {
                open_image_preview(&controller, &path);
            }
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_retry(move || {
            run_with_page(&controller, |page| retry_recognition(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_line_press(move |line, x, y| {
            run_with_page(&controller, |page| {
                line_press(&controller, page, line as usize, x, y)
            })
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_line_drag(move |x, y| {
            run_with_page(&controller, |page| line_drag(&controller, page, x, y))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_line_release(move |x, y| {
            run_with_page(&controller, |page| line_release(&controller, page, x, y))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_qr_press(move |index, x, y| {
            run_with_page(&controller, |page| {
                qr_press(&controller, page, index as usize, x, y)
            })
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_qr_drag(move |x, y| {
            run_with_page(&controller, |page| qr_drag(&controller, page, x, y))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_qr_release(move |x, y| {
            run_with_page(&controller, |page| qr_release(&controller, page, x, y))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_line_clear(move || {
            run_with_page(&controller, |page| clear_line_marks(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_qr_clear(move || {
            run_with_page(&controller, |page| clear_qr_marks(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_line_ignore_unmarked_toggle(move || {
            run_with_page(&controller, |page| {
                toggle_line_ignore_unmarked(&controller, page)
            })
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_qr_ignore_unmarked_toggle(move || {
            run_with_page(&controller, |page| {
                toggle_qr_ignore_unmarked(&controller, page)
            })
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_qr_select(move |index| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            run_with_page(&controller, |page| {
                let mut guard = page.rulegen.borrow_mut();
                let Some(session) = guard.as_mut() else {
                    return;
                };
                if session.model.selected_qr_index() == Some(index) {
                    return;
                }
                session.model.select_qr(index);
                session.qr_ignore_unmarked_ranges = None;
                drop(guard);
                render_all(&controller, page);
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_qr_add(move || {
            run_with_page(&controller, |page| open_qr_input(&controller, page, None))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_qr_edit(move |index| {
            let index = usize::try_from(index).ok();
            run_with_page(&controller, |page| open_qr_input(&controller, page, index));
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_qr_delete(move |index| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            run_with_page(&controller, |page| {
                request_delete_qr(&controller, page, index)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_segment_select(move |identity| {
            let identity = u64::try_from(identity).ok();
            run_with_page(&controller, |page| {
                select_segment(&controller, page, identity)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_segment_cancel(move |identity| {
            if let Ok(identity) = u64::try_from(identity) {
                run_with_page(&controller, |page| {
                    cancel_segment(&controller, page, identity)
                });
            }
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_ignored_cancel(move |source, line, start, end| {
            let source = usize::try_from(source).unwrap_or(0);
            let line = usize::try_from(line).unwrap_or(0);
            let start = usize::try_from(start).unwrap_or(0);
            let end = usize::try_from(end).unwrap_or(0);
            run_with_page(&controller, |page| {
                cancel_ignored(&controller, page, source, line, start, end)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_field_selected(move |identity, code| {
            let Ok(identity) = u64::try_from(identity) else {
                return;
            };
            let code = code.to_string();
            run_with_page(&controller, |page| {
                select_field(&controller, page, identity, &code)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_tier_selected(move |identity, tier| {
            let Ok(identity) = u64::try_from(identity) else {
                return;
            };
            let tier = match tier {
                1 => ValueTier::Numeric,
                2 => ValueTier::Alphanumeric,
                _ => ValueTier::Unrestricted,
            };
            run_with_page(&controller, |page| {
                select_tier(&controller, page, identity, tier)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_escape_committed(move |identity, text| {
            let Ok(identity) = u64::try_from(identity) else {
                return;
            };
            let text = text.to_string();
            run_with_page(&controller, |page| {
                commit_escape(&controller, page, identity, &text)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_escape_open(move |identity| {
            let Ok(identity) = u64::try_from(identity) else {
                return;
            };
            run_with_page(&controller, |page| {
                open_escape_dialog(&controller, page, identity)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_master_committed(move |track, text| {
            let track = usize::from(track != 0);
            let text = text.to_string();
            run_with_page(&controller, |page| {
                commit_master_rule(&controller, page, track, &text)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_master_blurred(move |track, text| {
            let track = usize::from(track != 0);
            let text = text.to_string();
            run_with_page(&controller, |page| {
                master_blur(&controller, page, track, &text)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_master_restore(move |track| {
            let track = usize::from(track != 0);
            run_with_page(&controller, |page| {
                restore_master_rule(&controller, page, track)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_anchor_changed(move |on| {
            run_with_page(&controller, |page| {
                toggle_anchor_mode(&controller, page, on)
            })
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_sub_close(move || {
            run_with_page(&controller, |page| close_sub_dialog(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_message_resolve(move |accepted| {
            run_with_page(&controller, |page| {
                resolve_message(&controller, page, accepted)
            })
        });
    }
    {
        let controller = Rc::clone(controller);
        state.on_image_clicked(move |x, y| {
            run_with_page(&controller, |page| image_clicked(&controller, page, x, y))
        });
    }

    let test_state = window.global::<RuleGenTestState>();
    {
        let controller = Rc::clone(controller);
        test_state.on_qr_edited(move |index, text| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            let text = text.to_string();
            run_with_page(&controller, |page| {
                test_qr_edited(&controller, page, index, text)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        test_state.on_run(move || run_with_page(&controller, |page| test_run(&controller, page)));
    }
    {
        let controller = Rc::clone(controller);
        test_state.on_close(move || {
            run_with_page(&controller, |page| close_sub_dialog(&controller, page))
        });
    }

    let escape_state = window.global::<RuleGenEscapeState>();
    {
        let controller = Rc::clone(controller);
        escape_state.on_escape_toggled(move |index, checked| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            run_with_page(&controller, |page| {
                escape_toggle(&controller, page, index, checked)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        escape_state.on_source_selected(move |index| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            run_with_page(&controller, |page| {
                escape_source_selected(&controller, page, index)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        escape_state.on_target_edited(move |text| {
            let text = text.to_string();
            run_with_page(&controller, |page| {
                escape_target_edited(&controller, page, text)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        escape_state.on_apply(move || {
            run_with_page(&controller, |page| apply_escape_dialog(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        escape_state.on_close(move || {
            run_with_page(&controller, |page| close_sub_dialog(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        escape_state.on_cancel_workbench(move || {
            run_with_page(&controller, |page| request_close(&controller, page))
        });
    }

    let confirm_state = window.global::<RuleGenConfirmState>();
    {
        let controller = Rc::clone(controller);
        confirm_state.on_rule_edited(move |index, ocr, escape, qr| {
            let index = usize::try_from(index).unwrap_or(usize::MAX);
            let ocr = ocr.to_string();
            let escape = escape.to_string();
            let qr = qr.to_string();
            run_with_page(&controller, |page| {
                confirm_rule_edited(&controller, page, index, ocr, escape, qr)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        confirm_state.on_master_edited(move |track, text| {
            let track = usize::from(track != 0);
            let text = text.to_string();
            run_with_page(&controller, |page| {
                confirm_master_edited(&controller, page, track, text)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        confirm_state.on_master_restore(move |track| {
            let track = usize::from(track != 0);
            run_with_page(&controller, |page| {
                confirm_master_restore(&controller, page, track)
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        confirm_state.on_back(move || {
            run_with_page(&controller, |page| close_sub_dialog(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        confirm_state.on_apply(move || {
            run_with_page(&controller, |page| apply_confirm_result(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        confirm_state.on_cancel_workbench(move || {
            run_with_page(&controller, |page| request_close(&controller, page))
        });
    }

    let qr_state = window.global::<RuleGenQrInputState>();
    {
        let controller = Rc::clone(controller);
        qr_state.on_text_edited(move |text| {
            let text = text.to_string();
            run_with_page(&controller, |page| qr_input_edited(&controller, page, text));
        });
    }
    {
        let controller = Rc::clone(controller);
        qr_state.on_confirm(move || {
            run_with_page(&controller, |page| confirm_qr_input(&controller, page))
        });
    }
    {
        let controller = Rc::clone(controller);
        qr_state.on_cancel(move || {
            run_with_page(&controller, |page| close_sub_dialog(&controller, page))
        });
    }
}

/// 在标签模板页缓存上执行闭包（工作台仅从该页打开）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `f`：拿到标签模板页实例后执行的闭包。
fn with_page<R>(
    controller: &Rc<StartupController>,
    f: impl FnOnce(&LabelTplPage) -> R,
) -> Option<R> {
    with_cached_page(controller, PageId::OcrLabelTpl, f)
}

/// 在标签模板页缓存上执行无返回闭包（忽略页面未缓存）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `f`：拿到标签模板页实例后执行的闭包。
fn run_with_page(controller: &Rc<StartupController>, f: impl FnOnce(&LabelTplPage)) {
    let _ = with_page(controller, f);
}

/// 回测弹窗码行编辑：记录输入。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `index`：码行下标；
/// 形参 `text`：输入文本。
pub fn test_qr_edited(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    index: usize,
    text: String,
) {
    let _ = controller;
    let mut session = page.rulegen.borrow_mut();
    let Some(session) = session.as_mut() else {
        return;
    };
    if index < session.test.qr_displays.len() {
        session.test.qr_displays[index] = text;
    }
}

/// 回测弹窗执行回测并刷新结果模型。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
pub fn test_run(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let ocr_text = window
        .global::<RuleGenTestState>()
        .get_ocr_text()
        .to_string();
    {
        let mut session = page.rulegen.borrow_mut();
        let Some(session) = session.as_mut() else {
            return;
        };
        session.test.ocr_text = ocr_text;
        refresh_test_state(
            &mut session.test,
            &session.test_rules,
            session.test_ocr_master.as_deref(),
            session.test_qr_master.as_deref(),
        );
    }
    render_test_data_only(controller, page);
}

/// 仅刷新回测弹窗结果模型（不重建工作台主区）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例。
fn render_test_data_only(controller: &Rc<StartupController>, page: &LabelTplPage) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let session = page.rulegen.borrow();
    let Some(session) = session.as_ref() else {
        return;
    };
    render_test_results_data(&window, session);
}

/// 按图片像素坐标命中所属行与段，返回命中段的身份（无段命中返回 `None`）。
///
/// 形参 `model`：工作台模型；
/// 形参 `x`：图片像素 x；
/// 形参 `y`：图片像素 y。
fn segment_identity_at(model: &WorkbenchModel, x: f32, y: f32) -> Option<u64> {
    let hit = model.line_track().hit_test(x, y)?;
    model
        .segments_of(hit.line_index)
        .unwrap_or_default()
        .iter()
        .find(|segment| segment.start() <= hit.char_offset && hit.char_offset < segment.end())
        .map(SegmentEntry::identity)
}

/// 图片画布点击：按图片像素坐标命中所属行与段（命中段则选中，否则清空选中）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `x`：图片像素 x；
/// 形参 `y`：图片像素 y。
pub fn image_clicked(controller: &Rc<StartupController>, page: &LabelTplPage, x: f32, y: f32) {
    let identity = {
        let session = page.rulegen.borrow();
        let Some(session) = session.as_ref() else {
            return;
        };
        segment_identity_at(&session.model, x, y)
    };
    select_segment(controller, page, identity);
}

#[cfg(test)]
mod tests {
    use slint::Model;

    use super::*;

    #[test]
    fn should_downscale_workbench_image_and_report_original_size() {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ol-rulegen-image-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let path = dir.join("big.png");
        image::RgbImage::from_pixel(3000, 1500, image::Rgb([1, 2, 3]))
            .save(&path)
            .expect("写入大图");

        let (buffer, width, height) = decode_workbench_image(&path).expect("解码工作台参考图");
        // 显示用缩略图按上限缩放，但上报界面的尺寸保持原图，保证叠层/点击坐标仍是原图像素。
        assert_eq!((width, height), (3000, 1500));
        assert_eq!(buffer.width(), WORKBENCH_IMAGE_MAX_EDGE);
        assert_eq!(buffer.height(), WORKBENCH_IMAGE_MAX_EDGE / 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 构造测试规则。
    fn rule(field: &str, ocr: Option<&str>, qr: Option<&str>) -> OcrLabelTplRule {
        OcrLabelTplRule {
            id: 0,
            template_id: 0,
            target_field: field.to_owned(),
            ocr_expression: ocr.map(str::to_owned),
            escape_expression: None,
            qrcode_expression: qr.map(str::to_owned),
            enabled: true,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn should_build_group_to_ref_map_with_numeric_tokens() {
        let master = r"(?<seg1>\S+)-(?<seg2>\d+)";
        let expressions = vec!["$seg1$2".to_owned()];
        let map = build_group_to_ref_map(master, &expressions);
        assert_eq!(map.get("seg1").map(String::as_str), Some("$seg1"));
        assert_eq!(map.get("seg2").map(String::as_str), Some("$2"));
    }

    #[test]
    fn should_resync_line_marks_reusing_same_name_config() {
        let mut model = WorkbenchModel::new();
        model.load_lines(
            &["PN: ZXMP6A17GQTA", "LOT:20260826"],
            "PN: ZXMP6A17GQTA\nLOT:20260826",
        );
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(1, 4, 12));
        let seg1 = model.segments_of(0).unwrap()[0].clone();
        assert!(model.set_segment_field(&seg1, Some("pn")));
        assert!(model.set_segment_escape(&seg1, Some("A=>B")));
        let manual = r"(?<seg1>Z\w{3})\nLOT:(?<seg2>\d+)";
        model.manual_edit_ocr_rule(Some(manual));
        let outcome = resync_line_marks(&mut model, manual);
        assert!(outcome.warnings.is_empty(), "{outcome:?}");
        let seg1_new = &model.segments_of(0).unwrap()[0];
        assert_eq!(seg1_new.text(), "ZXMP");
        assert_eq!(seg1_new.start(), 4);
        assert_eq!(seg1_new.end(), 8);
        assert_eq!(seg1_new.field(), Some("pn"));
        assert_eq!(seg1_new.escape(), Some("A=>B"));
        assert_eq!(seg1_new.extraction_ref(), "$seg1");
        assert_eq!(model.segments_of(1).unwrap()[0].text(), "20260826");
        assert!(model.segments_of(1).unwrap()[0].field().is_none());
        assert_eq!(model.segments_of(1).unwrap()[0].extraction_ref(), "$seg2");
        assert_eq!(model.manual_ocr_rule(), Some(manual));
    }

    #[test]
    fn should_keep_marks_and_warn_when_line_rule_misses_or_is_broken() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ZXMP6A17GQTA", "LOT:20260826"], "");
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(1, 4, 12));
        let miss = resync_line_marks(&mut model, r"(?<seg1>Z\w{3})\nNOMATCH");
        assert_eq!(
            miss.warnings,
            vec!["第 2 行未命中手改正则,该行标记未同步".to_owned()]
        );
        assert_eq!(model.segments_of(1).unwrap().len(), 1);
        let mut broken_model = WorkbenchModel::new();
        broken_model.load_lines(&["PN: ZXMP6A17GQTA"], "");
        assert!(broken_model.add_segment_range(0, 4, 16));
        let broken = resync_line_marks(&mut broken_model, r"(?<seg1>[\w");
        assert_eq!(
            broken.warnings,
            vec!["第 1 行未命中手改正则,该行标记未同步".to_owned()]
        );
        assert_eq!(broken_model.segments_of(0).unwrap().len(), 1);
    }

    #[test]
    fn should_skip_numeric_groups_and_warn() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ZXMP6A17GQTA", "LOT:20260826"], "");
        assert!(model.add_segment_range(0, 4, 16));
        assert!(model.add_segment_range(1, 4, 12));
        let outcome = resync_line_marks(&mut model, r"(\w+[:：][\s　]*)(?<seg1>\S+)\n\w+");
        assert_eq!(
            outcome.warnings,
            vec!["1 个数字组未同步(数字组无组名身份,无法建段)".to_owned()]
        );
    }

    #[test]
    fn should_resync_qr_marks_and_keep_track_config_separate() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: LINE"], "");
        model.load_qr_contents(&["*PZXMP6A17GQTA*1P"]);
        assert!(model.add_segment_range(0, 4, 8));
        let line_seg = model.segments_of(0).unwrap()[0].clone();
        assert!(model.set_segment_field(&line_seg, Some("pn")));
        assert!(model.add_qr_segment(1, 4));
        let qr_seg = model.qr_segments()[0].clone();
        assert!(model.set_segment_field(&qr_seg, Some("sn")));
        let rule = r"\*(?<seg1>[^\*]*)\*(?<seg2>[^\*]*)";
        let outcome = resync_qr_marks(&mut model, rule);
        assert!(outcome.warnings.is_empty(), "{outcome:?}");
        let qr_seg1 = model
            .qr_segments()
            .iter()
            .find(|segment| segment.group_name() == "seg1")
            .expect("码轨 seg1");
        assert_eq!(qr_seg1.field(), Some("sn"));
        assert_eq!(
            model
                .segments_of(0)
                .unwrap()
                .iter()
                .find(|segment| segment.group_name() == "seg1")
                .and_then(|segment| segment.field()),
            Some("pn")
        );

        let miss = resync_qr_marks(&mut model, r"ZZZ(?<x>.+)");
        assert_eq!(
            miss.warnings,
            vec!["该码未命中手改正则,标记未同步".to_owned()]
        );
        let broken = resync_qr_marks(&mut model, "(unclosed");
        assert_eq!(
            broken.warnings,
            vec!["该码手改正则编译失败,标记未同步".to_owned()]
        );
    }

    #[test]
    fn should_map_manual_qr_content_by_policy() {
        assert!(normalize_manual_qr_content("   ", false).is_none());
        assert!(normalize_manual_qr_content(r"\x{1C}", true).is_none());
        let input = "\\x{1C}AB";
        assert_eq!(
            normalize_manual_qr_content(input, false).as_deref(),
            Some("\u{1c}AB")
        );
        assert_eq!(
            normalize_manual_qr_content(input, true).as_deref(),
            Some("AB")
        );
        assert_eq!(
            apply_sanitize_policy(vec!["A\u{200b}B".to_owned()], true),
            vec!["AB".to_owned()]
        );
    }

    #[test]
    fn should_build_cross_line_ranges() {
        let texts = vec!["ABCD".to_owned(), "EFGH".to_owned(), "IJKL".to_owned()];
        assert_eq!(
            cross_line_ranges(&texts, 0, 2, 2, 1),
            vec![(0, 2, 4), (1, 0, 4), (2, 0, 1)]
        );
        assert_eq!(
            cross_line_ranges(&texts, 2, 3, 0, 1),
            vec![(0, 1, 4), (1, 0, 4), (2, 0, 3)]
        );
        assert_eq!(cross_line_ranges(&texts, 1, 1, 1, 3), vec![(1, 1, 3)]);
        assert_eq!(dragged_line_at(0, 0.0, &texts), (0, 0.0));
        assert_eq!(dragged_line_at(0, 32.0, &texts), (1, 2.0));
        assert_eq!(dragged_line_at(2, -32.0, &texts), (1, 0.0));

        // 锚点行包含两行文本时，行内第二行仍属于锚点行；跨过可视高度才进入下一行。
        let multiline = vec!["A\nB".to_owned(), "C".to_owned()];
        assert_eq!(dragged_line_at(0, 26.0, &multiline), (0, 26.0));
        assert_eq!(dragged_line_at(0, 56.0, &multiline), (1, 0.0));
    }

    #[test]
    fn should_reproduce_existing_master_and_segments() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ZXMP6A17GQTA", "LOT:20260826"], "");
        let rules = vec![rule("pn", Some("$seg1"), None)];
        reproduce_existing(
            &mut model,
            &rules,
            r"PN[:：][\s　]*(?<seg1>\S+)\nLOT[:：][\s　]*(?<seg2>\S+)",
            "",
        );
        assert_eq!(model.segments_of(0).unwrap()[0].text(), "ZXMP6A17GQTA");
        assert_eq!(model.segments_of(0).unwrap()[0].field(), Some("pn"));
        assert_eq!(model.segments_of(0).unwrap()[0].extraction_ref(), "$seg1");
        assert_eq!(model.segments_of(1).unwrap()[0].extraction_ref(), "$seg2");
        assert!(model.manual_ocr_rule().is_some());
    }

    #[test]
    fn should_apply_plan_field_level_and_keep_remarks() {
        use crate::pages::label_tpl::DetailDraft;
        let baseline_rules = vec![
            OcrLabelTplRule {
                id: 1,
                template_id: 5,
                target_field: "pn".to_owned(),
                ocr_expression: Some("$old".to_owned()),
                escape_expression: Some("old=>new".to_owned()),
                qrcode_expression: None,
                enabled: true,
                remark: Some("keep".to_owned()),
                created_by: "u".to_owned(),
                created_at: "t".to_owned(),
                updated_by: "u".to_owned(),
                updated_at: "t".to_owned(),
            },
            rule("lot", Some("$lot"), None),
        ];
        let mut draft = DetailDraft::new(DetailMode::Edit, None, false);
        draft.rules = baseline_rules.clone();
        let mut plan = ConfirmPlan {
            new_rules: vec![
                PlannedRule {
                    target_field: "pn".to_owned(),
                    ocr_expression: None,
                    escape: None,
                    qrcode_expression: Some("$q".to_owned()),
                    source_label: "二维码".to_owned(),
                    anomaly: None,
                },
                PlannedRule {
                    target_field: "date".to_owned(),
                    ocr_expression: Some("$d".to_owned()),
                    escape: Some("@date:yyyyMMdd=>yyyy-MM-dd".to_owned()),
                    qrcode_expression: None,
                    source_label: "识别文本".to_owned(),
                    anomaly: None,
                },
            ],
            conflicts: Vec::new(),
            ocr_master_rule_plan: Some(MasterRulePlan {
                old_value: None,
                new_value: Some("MASTER".to_owned()),
            }),
            qr_master_rule_plan: Some(MasterRulePlan {
                old_value: Some("OLD".to_owned()),
                new_value: None,
            }),
            anomalies: Vec::new(),
            qr_ambiguous: false,
        };
        plan.ocr_master_rule_plan.as_mut().unwrap().old_value = Some(String::new());
        let outcome = apply_plan_to_draft(&mut draft, &baseline_rules, &plan);
        assert_eq!(outcome.changed_count, 2);
        assert_eq!(draft.ocr_match_rule, "MASTER");
        assert_eq!(draft.qrcode_match_rule, "");
        assert!(draft.dirty);
        let pn = draft.rules.iter().find(|r| r.target_field == "pn").unwrap();
        assert_eq!(pn.qrcode_expression.as_deref(), Some("$q"));
        assert_eq!(pn.ocr_expression.as_deref(), Some("$old"));
        assert_eq!(pn.escape_expression.as_deref(), Some("old=>new"));
        assert_eq!(pn.remark.as_deref(), Some("keep"));
        let date = draft
            .rules
            .iter()
            .find(|r| r.target_field == "date")
            .unwrap();
        assert_eq!(date.ocr_expression.as_deref(), Some("$d"));
        assert_eq!(
            date.escape_expression.as_deref(),
            Some("@date:yyyyMMdd=>yyyy-MM-dd")
        );
        assert!(draft.rules.iter().any(|r| r.target_field == "lot"));
        assert_eq!(
            apply_success_toast(outcome.changed_count),
            "已生成/覆盖 2 条规则并回填主规则,尚未保存,请点击「保存」生效"
        );
    }

    #[test]
    fn should_build_test_results_with_ocr_and_qr_tracks() {
        let rules = vec![
            PlannedRule {
                target_field: "pn".to_owned(),
                ocr_expression: Some("$seg1".to_owned()),
                escape: None,
                qrcode_expression: None,
                source_label: "识别文本".to_owned(),
                anomaly: None,
            },
            PlannedRule {
                target_field: "sn".to_owned(),
                ocr_expression: None,
                escape: None,
                qrcode_expression: Some("$seg1".to_owned()),
                source_label: "二维码".to_owned(),
                anomaly: None,
            },
        ];
        let inputs = TestInputs {
            ocr_text: "PN: ABC".to_owned(),
            qr_contents: vec!["*SN123*".to_owned()],
        };
        let rows = build_test_results(
            &rules,
            &inputs,
            Some(r"PN[:：]\s*(?<seg1>\S+)"),
            Some(r"\*(?<seg1>[^\*]*)\*"),
            JavaTz { offset_seconds: 0 },
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].ocr_value.as_deref(), Some("ABC"));
        assert_eq!(rows[1].qr_value.as_deref(), Some("SN123"));
        assert_eq!(
            qr_hit_marks(&rules, Some(r"\*(?<seg1>[^\*]*)\*"), &inputs.qr_contents),
            vec![true]
        );
    }

    #[test]
    fn should_apply_escape_templates_bidirectionally() {
        let selected = [ESCAPE_TEMPLATES[0], ESCAPE_TEMPLATES[5]];
        let outcome =
            apply_escape_templates("CUSTOM=>X", &selected, Some("@date:epoch=>yyyy-MM-dd"))
                .expect("有新增");
        assert_eq!(outcome.added, 3);
        assert_eq!(outcome.removed, 0);
        assert_eq!(
            outcome.text,
            "CUSTOM=>X\nO=>0\n\\s=>\n@date:epoch=>yyyy-MM-dd"
        );
        let removed = apply_escape_templates("O=>0\nCUSTOM=>X\n@date:epoch=>yyyy-MM-dd", &[], None)
            .expect("有移除");
        assert_eq!(removed.removed, 2);
        assert_eq!(removed.text, "CUSTOM=>X");
        assert!(apply_escape_templates("CUSTOM=>X", &[], None).is_none());
        assert_eq!(escape_feedback(None), "内容已与所选一致,无需改动");
        assert_eq!(
            escape_feedback(Some(&removed)),
            "已移除 2 条,保存模板后才生效"
        );
        assert_eq!(
            escape_dialog_state(Some("O=>0\n@date:epoch=>yyyy-MM-dd")).target_text,
            "yyyy-MM-dd"
        );
        assert_eq!(
            first_date_directive_body(Some("A=>B\n@date:epoch")).as_deref(),
            Some("epoch")
        );
        assert_eq!(
            date_directive_line(DATE_SOURCE_AUTO, "yyyy-MM-dd").as_deref(),
            Some("@date:yyyy-MM-dd")
        );
    }

    #[test]
    fn should_validate_confirm_result_and_build_final_plan() {
        let plan = ConfirmPlan {
            new_rules: vec![PlannedRule {
                target_field: "pn".to_owned(),
                ocr_expression: Some("$seg1".to_owned()),
                escape: None,
                qrcode_expression: None,
                source_label: "识别文本".to_owned(),
                anomaly: None,
            }],
            conflicts: Vec::new(),
            ocr_master_rule_plan: Some(MasterRulePlan {
                old_value: None,
                new_value: Some(r"(?<seg1>\S+)".to_owned()),
            }),
            qr_master_rule_plan: None,
            anomalies: vec!["警示".to_owned()],
            qr_ambiguous: true,
        };
        let names = BTreeMap::from([("pn".to_owned(), "料号".to_owned())]);
        let mut state = confirm_result_state(&plan, &names, "", "");
        assert!(state.ocr_visible);
        assert!(!state.qr_visible);
        assert_eq!(state.ocr_initial, r"(?<seg1>\S+)");
        assert!(validate_confirm_result(&state).is_empty());
        state.entries[0].ocr_text = "$missing".to_owned();
        let errors = validate_confirm_result(&state);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("字段「料号」识别提取规则引用 $missing"));
        state.entries[0].ocr_text = "$seg1".to_owned();
        state.ocr_master_text = "(unclosed".to_owned();
        assert!(!validate_confirm_result(&state).is_empty());
        state.ocr_master_text = String::new();
        state.entries[0].escape_text = "@date:a\n@date:b".to_owned();
        assert_eq!(
            validate_confirm_result(&state),
            vec!["字段「料号」替换规则的 @date: 日期指令最多只能有一条".to_owned()]
        );
        state.entries[0].escape_text = String::new();
        state.ocr_master_text = r"(?<seg1>\S+)".to_owned();
        let final_plan = final_confirm_plan(&state, true);
        assert!(final_plan.ocr_master_rule_plan.is_some());
        assert!(final_plan.anomalies.contains(&"警示".to_owned()));
        assert!(final_plan.qr_ambiguous);
    }

    #[test]
    fn should_decide_close_and_abandon_texts() {
        assert_eq!(close_decision(true, false, true), CloseDecision::CloseNow);
        assert_eq!(close_decision(false, true, true), CloseDecision::CloseNow);
        assert_eq!(close_decision(false, false, false), CloseDecision::CloseNow);
        assert_eq!(
            close_decision(false, false, true),
            CloseDecision::ConfirmAbandon
        );
        assert_eq!(abandon_message(3), "已标记 3 处内容，确认放弃?");
        assert_eq!(
            violation_message(&["a".to_owned(), "b".to_owned()]),
            "还有 2 处需要处理: a; b"
        );
    }

    #[test]
    fn should_restore_secondary_dialog_after_abandon_cancel() {
        let mut sub_dialog = SubDialog::ConfirmResult;
        let mut resume = None;
        stage_abandon_message(&mut sub_dialog, &mut resume);
        assert_eq!(sub_dialog, SubDialog::Message);
        assert_eq!(resume, Some(SubDialog::ConfirmResult));

        restore_after_message_cancel(&mut sub_dialog, &mut resume);
        assert_eq!(sub_dialog, SubDialog::ConfirmResult);
        assert_eq!(resume, None);

        // 工作台顶层触发放弃确认时没有可恢复的二级层，取消后回到工作台。
        let mut top = SubDialog::None;
        let mut top_resume = None;
        stage_abandon_message(&mut top, &mut top_resume);
        assert_eq!(top_resume, None);
        restore_after_message_cancel(&mut top, &mut top_resume);
        assert_eq!(top, SubDialog::None);
    }

    #[test]
    fn should_cache_recognition_by_path_size_mtime_and_policy() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ol-rulegen-cache-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("label.png");
        std::fs::write(&path, b"one").unwrap();

        cache_guard().clear();
        let first = recognition_cache_key(&path, false).expect("文件元数据可读");
        let same = recognition_cache_key(&path, false).unwrap();
        let sanitized = recognition_cache_key(&path, true).unwrap();
        assert_eq!(first, same);
        assert_ne!(first, sanitized, "净化策略必须纳入缓存键");
        assert_eq!(first.file_len, 3);

        let blocks = vec![OcrTextBlock {
            text: "PN: A".to_owned(),
            x: 1,
            y: 2,
            width: 30,
            height: 10,
            confidence: 0.9,
        }];
        let qr = vec![WorkbenchQr {
            content: "SN".to_owned(),
            bbox: None,
        }];
        cache_store(first.clone(), blocks.clone(), qr.clone());
        let (hit_blocks, hit_qr) = cache_lookup(&first).expect("同键命中");
        assert_eq!(hit_blocks, blocks);
        assert_eq!(hit_qr, qr);

        // 内容大小改变：缓存键变化，旧键不再对应新文件。
        std::fs::write(&path, b"two-longer").unwrap();
        let resized = recognition_cache_key(&path, false).unwrap();
        assert_ne!(resized, first);
        assert_ne!(resized.file_len, first.file_len);

        // LRU 上限 8：连续写入 9 个键淘汰最旧条目。
        cache_guard().clear();
        for index in 0..RECOGNITION_CACHE_MAX_ENTRIES {
            let key = RecognitionCacheKey {
                path: dir.join(format!("k{index}")),
                file_len: index as u64,
                modified: std::time::UNIX_EPOCH,
                sanitize: false,
            };
            cache_store(key, Vec::new(), Vec::new());
        }
        let oldest = cache_guard().front().unwrap().key.clone();
        let newest_key = RecognitionCacheKey {
            path: dir.join("k-new"),
            file_len: 99,
            modified: std::time::UNIX_EPOCH,
            sanitize: true,
        };
        cache_store(newest_key.clone(), Vec::new(), Vec::new());
        assert_eq!(cache_guard().len(), RECOGNITION_CACHE_MAX_ENTRIES);
        assert!(cache_lookup(&oldest).is_none(), "最旧条目应被淘汰");
        assert!(cache_lookup(&newest_key).is_some());
        cache_guard().clear();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_apply_recognition_results_and_record_track_errors() {
        let input = RuleGenOpenInput {
            template_code: "T".to_owned(),
            image_path: PathBuf::from("C:/fake/label.png"),
            existing_rules: Vec::new(),
            existing_ocr_master: String::new(),
            existing_qr_master: String::new(),
            sanitize: false,
            view_only: false,
        };
        let mut session = RuleGenSession::new(7, input, Vec::new());
        let blocks = vec![OcrTextBlock {
            text: "PN: ABC".to_owned(),
            x: 0,
            y: 0,
            width: 80,
            height: 20,
            confidence: 1.0,
        }];
        let qr = vec![WorkbenchQr {
            content: "SN123".to_owned(),
            bbox: None,
        }];
        apply_recognition(&mut session, Ok(blocks.clone()), Ok(qr.clone()));
        assert_eq!(session.model.line_count(), 1);
        assert_eq!(session.model.selected_qr_content(), "SN123");
        assert!(session.lines_error.is_none());
        assert!(session.qr_error.is_none());
        assert!(session.recognition.is_some());

        // 文字轨失败：只记文字轨错误，不清空已有行；码轨仍可应用。
        apply_recognition(
            &mut session,
            Err(AppError::internal("引擎异常")),
            Ok(Vec::new()),
        );
        assert_eq!(
            session.lines_error.as_deref(),
            Some("文字识别失败:引擎异常")
        );
        assert!(session.qr_error.is_none());
        assert_eq!(session.model.line_count(), 1, "失败不覆盖既有行");
        assert_eq!(session.model.qr_count(), 0);
        assert!(session.recognition.is_none(), "两轨未均成功不写回测上下文");
    }

    #[test]
    fn should_build_open_input_from_detail_draft() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ol-rulegen-input-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pending = dir.join("pending.png");
        let persisted = dir.join("persisted.png");
        std::fs::write(&pending, b"p").unwrap();
        std::fs::write(&persisted, b"o").unwrap();

        let mut draft = DetailDraft::new(DetailMode::Edit, None, false);
        draft.code = "TYPED".to_owned();
        draft.ocr_match_rule = "OCR-OLD".to_owned();
        draft.qrcode_match_rule = "QR-OLD".to_owned();
        draft.pending_image = Some(pending.clone());
        draft.image_path = Some(persisted.display().to_string());
        draft.qr_sanitize = true;
        draft.mark_dirty();
        let source = OcrLabelTpl {
            id: 5,
            code: "ENTITY".to_owned(),
            name: "N".to_owned(),
            image_path: None,
            priority: 0,
            enabled: true,
            ocr_match_rule: Some("OCR-OLD".to_owned()),
            qrcode_match_rule: Some("QR-OLD".to_owned()),
            qrcode_content_sanitize: None,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
            rules: Vec::new(),
            sups: Vec::new(),
        };
        let input = open_input_from_draft(&draft, DetailMode::Edit, Some(&source)).unwrap();
        assert_eq!(input.template_code, "TYPED");
        assert_eq!(input.image_path, pending, "待落盘文件优先");
        assert_eq!(input.existing_ocr_master, "OCR-OLD");
        assert_eq!(input.existing_qr_master, "QR-OLD");
        assert!(input.sanitize);
        assert!(!input.view_only);

        // 编码空白回退实体编码；查看模式 viewOnly=true。
        draft.code = "  ".to_owned();
        let view = open_input_from_draft(&draft, DetailMode::View, Some(&source)).unwrap();
        assert_eq!(view.template_code, "ENTITY");
        assert!(view.view_only);

        // 新增/复制模式清空编码，空白输入框回退为空串且不可写查看态。
        draft.code = String::new();
        let add = open_input_from_draft(&draft, DetailMode::Add, Some(&source)).unwrap();
        assert_eq!(add.template_code, "");
        assert!(!add.view_only);
        let copy = open_input_from_draft(&draft, DetailMode::Copy, Some(&source)).unwrap();
        assert_eq!(copy.template_code, "");
        assert!(!copy.view_only);

        // 图片不存在：返回 None（入口提示选图）。
        draft.pending_image = Some(dir.join("missing.png"));
        assert!(open_input_from_draft(&draft, DetailMode::Edit, None).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_collect_confirm_violation_texts() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ABC"], "");
        model.load_qr_contents(&["SN123"]);
        assert!(model.add_segment_range(0, 4, 7));
        assert!(model.add_qr_segment(0, 2));
        let violations = confirm_violations(&model);
        assert_eq!(
            violations,
            vec![
                "行 1 选中的『ABC』还没有选择目标字段".to_owned(),
                "二维码片段『SN』还没有选择目标字段".to_owned(),
            ]
        );
        assert_eq!(
            violation_message(&violations),
            "还有 2 处需要处理: 行 1 选中的『ABC』还没有选择目标字段; 二维码片段『SN』还没有选择目标字段"
        );
    }

    #[test]
    fn should_rewrite_master_warnings_with_exact_text() {
        let rules = vec![
            rule("pn", Some("$missing"), Some("$1")),
            rule("sn", Some("$1"), Some(r"(\d+)=>$1")),
        ];
        let warnings = warnings_after_master_rewrite(&rules, r"(?<seg1>\S+)", "");
        assert_eq!(
            warnings,
            vec![
                "字段 \"pn\": 识别提取规则引用 $missing 超出现有捕获组/命名组(规则原文: \"$missing\"),保存前请确认或修正该引用".to_owned(),
                "字段 \"pn\": 该语法引用主表分组,需先在「基本信息」配置二维码匹配规则(规则原文: \"$1\"),保存前请确认或修正该引用".to_owned(),
            ]
        );
        // 提供二维码主规则后按实际捕获组校验，单 => 形态不参与重算。
        let with_master = warnings_after_master_rewrite(
            &[rule("sn", None, Some(r"(\d+)=>$1"))],
            "",
            r"(?<seg1>\S+)",
        );
        assert!(with_master.is_empty());
    }

    #[test]
    fn should_build_line_chars_and_image_overlays() {
        let input = RuleGenOpenInput {
            template_code: "T".to_owned(),
            image_path: PathBuf::from("C:/fake/label.png"),
            existing_rules: Vec::new(),
            existing_ocr_master: String::new(),
            existing_qr_master: String::new(),
            sanitize: false,
            view_only: false,
        };
        let mut session = RuleGenSession::new(1, input, Vec::new());
        session.model.load_ocr_blocks(&[OcrTextBlock {
            text: "PN: AB".to_owned(),
            x: 10,
            y: 20,
            width: 70,
            height: 20,
            confidence: 0.9,
        }]);
        assert!(session.model.add_segment_range(0, 4, 6));
        session.model.register_ignored_range(0, 0, 2);
        let segment_identity = session.model.segments_of(0).unwrap()[0].identity();
        session.selected_segment = Some(segment_identity);
        let lines = build_lines(&session);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].x, 10.0);
        assert_eq!(lines[0].unit_count, 6);
        let mut styles = Vec::new();
        for index in 0..lines[0].rows.row_count() {
            let row = lines[0].rows.row_data(index).expect("字符行存在");
            for char_index in 0..row.chars.row_count() {
                let ch = row.chars.row_data(char_index).expect("字符单元存在");
                styles.push(ch.style);
            }
        }
        assert_eq!(styles, vec![2, 2, 0, 0, 3, 3]);
        let overlays = build_overlays(&session);
        assert!(overlays.iter().any(|o| o.kind == 0 && o.width == 70.0));
        assert!(
            overlays
                .iter()
                .any(|o| o.kind == 1 && o.identity == segment_identity as i32 && o.selected)
        );
        assert!(overlays.iter().any(|o| o.kind == 2));
        // 码内容样式与选中态。
        session.model.load_qr_contents(&["A BC"]);
        let cards = build_qr_cards(&session);
        assert_eq!(cards.len(), 1);
        assert!(cards[0].selected);
        assert_eq!(cards[0].unit_count, 4);

        assert_eq!(char_cell_width('A'), CHAR_CELL_NARROW);
        assert_eq!(char_cell_width('中'), CHAR_CELL_WIDE);
        assert_eq!(offset_at_x("AB", 0.0), 0);
        assert_eq!(offset_at_x("AB", 6.0), 1);
        assert_eq!(offset_at_x("AB", 20.0), 2);
        // 不可见格式字符显示为 \x{XX}，宽度按六字符计，命中映射与显示一致。
        assert_eq!(display_char('\u{1C}'), "\\x{1C}");
        assert_eq!(display_char_width('\u{1C}'), CHAR_CELL_NARROW * 6.0);
        assert_eq!(offset_at_x("\u{1C}A", 20.0), 0);
        assert_eq!(offset_at_x("\u{1C}A", 56.0), 1);
        // `\n` 拆行后按 y 命中：第二行起始偏移跨过换行符。
        assert_eq!(offset_at_xy("AB\nCD", 0.0, 0.0), 0);
        assert_eq!(offset_at_xy("AB\nCD", 20.0, 0.0), 2);
        assert_eq!(offset_at_xy("AB\nCD", 0.0, 26.0), 3);
        assert_eq!(offset_at_xy("AB\nCD", 20.0, 26.0), 5);
        // 空行仍保留行高，命中落到该行起始偏移。
        assert_eq!(offset_at_xy("\nA", 0.0, 0.0), 0);
        assert_eq!(offset_at_xy("\nA", 0.0, 26.0), 1);

        let rows = build_char_rows("AB\nCD", &[0, 1, 0, 2, 3]);
        assert_eq!(rows.len(), 2);
        let row0: Vec<_> = rows[0].chars.iter().map(|ch| ch.ch.to_string()).collect();
        let row0_styles: Vec<_> = rows[0].chars.iter().map(|ch| ch.style).collect();
        let row1: Vec<_> = rows[1]
            .chars
            .iter()
            .map(|ch| (ch.start, ch.style))
            .collect();
        assert_eq!(row0, vec!["A", "B"]);
        assert_eq!(row0_styles, vec![0, 1]);
        assert_eq!(row1, vec![(3, 2), (4, 3)]);
    }

    #[test]
    fn should_report_qr_ambiguity_only_when_hits_exceed_one() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: X"], "");
        model.load_qr_contents(&["*SN1*", "*XN1*"]);
        assert!(model.add_qr_segment(1, 3));
        model.set_segment_field(&model.qr_segments()[0].clone(), Some("sn"));
        assert_eq!(
            model.qr_master_rule_hit_count(),
            2,
            "rule={}",
            model.compose_qr_master_rule()
        );
        assert_eq!(
            qr_ambiguity_text(&model),
            "该规则会同时命中图中 2 个码,识别顺序变化可能选错码,建议圈选一段独有内容"
        );
        assert_eq!(qr_ambiguity_text(&WorkbenchModel::new()), "");
    }

    #[test]
    fn should_clear_master_rule_via_confirm_plan_when_input_empty() {
        let plan = ConfirmPlan {
            new_rules: vec![PlannedRule {
                target_field: "pn".to_owned(),
                ocr_expression: Some("$1".to_owned()),
                escape: None,
                qrcode_expression: None,
                source_label: "识别文本".to_owned(),
                anomaly: None,
            }],
            conflicts: Vec::new(),
            ocr_master_rule_plan: None,
            qr_master_rule_plan: None,
            anomalies: Vec::new(),
            qr_ambiguous: false,
        };
        let mut state = confirm_result_state(&plan, &BTreeMap::new(), "OLD-OCR", "OLD-QR");
        assert!(state.ocr_visible);
        assert!(state.qr_visible);
        assert_eq!(state.ocr_initial, "OLD-OCR");
        state.ocr_master_text = String::new();
        state.qr_master_text = "  NEW-QR  ".to_owned();
        let final_plan = final_confirm_plan(&state, false);
        let ocr = final_plan.ocr_master_rule_plan.expect("清空意图计划");
        assert_eq!(ocr.old_value.as_deref(), Some("OLD-OCR"));
        assert_eq!(ocr.new_value, None);
        let qr = final_plan.qr_master_rule_plan.expect("编辑回填计划");
        assert_eq!(qr.old_value.as_deref(), Some("OLD-QR"));
        assert_eq!(qr.new_value.as_deref(), Some("NEW-QR"));
        assert_eq!(
            final_plan.new_rules[0].ocr_expression.as_deref(),
            Some("$1")
        );
    }

    #[test]
    fn should_remove_or_replace_date_directive_and_merge_templates() {
        let selected = [ESCAPE_TEMPLATES[0]];
        let current = "O=>0\n@date:epoch=>yyyyMMdd\nCUSTOM=>Y";
        let changed = apply_escape_templates(current, &selected, Some("@date:yyyy-MM-dd"))
            .expect("日期指令改写");
        assert_eq!(changed.removed, 1);
        assert_eq!(changed.added, 1);
        assert_eq!(changed.text, "O=>0\nCUSTOM=>Y\n@date:yyyy-MM-dd");
        assert!(
            apply_escape_templates(
                "O=>0\nCUSTOM=>Y\n@date:yyyy-MM-dd",
                &selected,
                Some("@date:yyyy-MM-dd")
            )
            .is_none(),
            "同一日期指令与模板行原位保留零变更"
        );
        let removed = apply_escape_templates(
            "O=>0\nCUSTOM=>Y\n@date:yyyy-MM-dd",
            &[ESCAPE_TEMPLATES[0]],
            None,
        )
        .expect("仅移除日期");
        assert_eq!(removed.removed, 1);
        assert_eq!(removed.added, 0);
        assert_eq!(removed.text, "O=>0\nCUSTOM=>Y");
        let mut state = escape_dialog_state(Some("CUSTOM=>Y\n@date:yyyy/MM/dd=>yyyy-MM-dd"));
        assert_eq!(state.target_text, "yyyy-MM-dd");
        assert_eq!(state.source_items[state.source_index], "yyyy/MM/dd");
        state.checked[0] = true;
        assert_eq!(state.checked.iter().filter(|checked| **checked).count(), 1);
    }

    #[test]
    fn should_finalize_confirm_result_with_blank_cells_folded() {
        let plan = ConfirmPlan {
            new_rules: vec![PlannedRule {
                target_field: "pn".to_owned(),
                ocr_expression: Some("$seg1".to_owned()),
                escape: Some("A=>B".to_owned()),
                qrcode_expression: None,
                source_label: "识别文本".to_owned(),
                anomaly: Some("anomaly".to_owned()),
            }],
            conflicts: Vec::new(),
            ocr_master_rule_plan: None,
            qr_master_rule_plan: None,
            anomalies: Vec::new(),
            qr_ambiguous: false,
        };
        let mut state = confirm_result_state(&plan, &BTreeMap::new(), "", "");
        state.entries[0].ocr_text = "  $seg1  ".to_owned();
        state.entries[0].escape_text = "   ".to_owned();
        state.entries[0].qr_text = "  ".to_owned();
        assert!(validate_confirm_result(&state).is_empty());
        let final_plan = final_confirm_plan(&state, false);
        let merged = &final_plan.new_rules[0];
        assert_eq!(merged.ocr_expression.as_deref(), Some("$seg1"));
        assert_eq!(merged.escape, None, "空白折叠为未配置");
        assert_eq!(merged.qrcode_expression, None);
        assert_eq!(merged.anomaly.as_deref(), Some("anomaly"));
        assert_eq!(
            confirm_apply_error(&["a".to_owned(), "b".to_owned()]),
            "规则有问题: a; b"
        );
    }

    #[test]
    fn should_format_ref_mismatch_warning_with_deduped_refs() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ABC-DEF", "LOT: 2026"], "");
        assert!(model.add_segment_range(0, 4, 7)); // seg1 ABC
        assert!(model.add_segment_range(0, 8, 11)); // seg2 DEF
        assert!(model.add_segment_range(1, 5, 9)); // seg3 2026
        let segs = model.segments_of(0).unwrap();
        let mismatches: Vec<&SegmentEntry> = segs.iter().collect();
        assert_eq!(
            format_ref_mismatch_warning("行 1 的", &mismatches).as_deref(),
            Some(
                "行 1 的匹配规则已手改,但提取引用 $seg1、$seg2 在该正则中不存在(识别时将取空),请调整组名或重新选段"
            )
        );
        assert_eq!(format_ref_mismatch_warning("二维码", &[]), None);
        // 同引用多段只提示一次。
        let mut dup_model = WorkbenchModel::new();
        dup_model.load_lines(&["PN: AB"], "");
        // 显式回显允许重复组名/引用（脏数据）：警示按引用去重只提示一次。
        assert!(
            dup_model
                .reproduce_segment(
                    SegSource::Line,
                    0,
                    4,
                    6,
                    Some("seg1"),
                    None,
                    Some("$seg1"),
                    None
                )
                .is_some()
        );
        assert!(
            dup_model
                .reproduce_segment(
                    SegSource::Line,
                    0,
                    4,
                    6,
                    Some("seg1"),
                    None,
                    Some("$seg1"),
                    None
                )
                .is_some()
        );
        let dup = dup_model.segments_of(0).unwrap();
        let dup_refs: Vec<&SegmentEntry> = dup.iter().collect();
        let msg = format_ref_mismatch_warning("二维码", &dup_refs).unwrap();
        assert_eq!(msg.matches("$seg1").count(), 1);
        assert!(!msg.contains("$seg2"));

        // 手改主规则后按行聚合失配引用。
        let matched = model
            .ocr_ref_mismatch(r"(?<seg1>\S+)")
            .into_iter()
            .collect::<Vec<_>>();
        assert!(!matched.is_empty());
        let text = format_ocr_ref_mismatch_warning(&model, r"(?<seg1>\S+)").unwrap();
        assert!(text.starts_with("行 1 的匹配规则已手改,但提取引用"));
        assert!(text.contains("\n行 2 的匹配规则已手改,但提取引用"));
    }

    #[test]
    fn should_reject_ref_mismatch_focus_warn_when_uncommitted_or_warned() {
        assert!(should_warn_ref_mismatch_on_focus_lost(
            Some("A"),
            "A",
            false
        ));
        assert!(!should_warn_ref_mismatch_on_focus_lost(
            Some("A"),
            "A",
            true
        ));
        assert!(!should_warn_ref_mismatch_on_focus_lost(
            Some("B"),
            "A",
            false
        ));
        assert!(!should_warn_ref_mismatch_on_focus_lost(None, "A", false));
    }

    /// 构造最小打开输入。
    fn open_input(view_only: bool) -> RuleGenOpenInput {
        RuleGenOpenInput {
            template_code: "T".to_owned(),
            image_path: PathBuf::from("C:/fake/label.png"),
            existing_rules: Vec::new(),
            existing_ocr_master: String::new(),
            existing_qr_master: String::new(),
            sanitize: false,
            view_only,
        }
    }

    /// 构造最小目标字段。
    fn field(code: &str, name: &str) -> OcrLabelField {
        OcrLabelField {
            id: 0,
            field_code: code.to_owned(),
            field_name: name.to_owned(),
            enabled: true,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn should_present_saved_qr_rule_and_reproduce_marks_on_manual_entry() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ABC"], "");
        model.load_qr_contents(&["OTHER"]);
        let saved = r"\*(?<sn>[^*]*)\*";
        // 空白主规则不建占位卡。
        present_saved_qr_rule_for_manual_entry(&mut model, "   ");
        assert_eq!(model.qr_count(), 1);

        present_saved_qr_rule_for_manual_entry(&mut model, saved);
        assert_eq!(model.qr_count(), 2, "无码命中时补一张空手动码卡");
        let index = model.selected_qr_index().expect("空手动码卡选中");
        assert!(model.is_qr_manual(index));
        assert_eq!(model.selected_qr_content(), "");
        assert_eq!(model.manual_qr_rule(), Some(saved));

        // 补录内容后按已存主规则恢复段配置与字段绑定。
        let rules = vec![rule("sn", None, Some("$sn"))];
        assert!(model.replace_qr_content(index, "*SN123*"));
        reproduce_saved_qr_marks_on_selected(&mut model, &rules, saved);
        let segment = model
            .qr_segments()
            .iter()
            .find(|segment| segment.group_name() == "sn")
            .expect("按已存规则回显码段");
        assert_eq!(segment.text(), "SN123");
        assert_eq!(segment.field(), Some("sn"));
        assert_eq!(segment.extraction_ref(), "$sn");

        // 已有码命中已存规则时不再追加空占位卡。
        let mut matched = WorkbenchModel::new();
        matched.load_lines(&["PN: ABC"], "");
        matched.load_qr_contents(&["*SN123*"]);
        present_saved_qr_rule_for_manual_entry(&mut matched, saved);
        assert_eq!(matched.qr_count(), 1);
    }

    #[test]
    fn should_reproduce_existing_anchor_mode_segments() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ABC", "LOT: 2026"], "");
        let first = r"PN[:：]\s*(?<pn>\S+)";
        let second = r"LOT[:：]\s*(?<lot>\S+)";
        let master = format!("{first}{ANCHOR_GAP}{second}");
        let rules = vec![
            rule("pn", Some("$pn"), None),
            rule("lot", Some("$lot"), None),
        ];
        reproduce_existing(&mut model, &rules, &master, "");
        assert!(model.is_ocr_anchor_mode());
        assert_eq!(model.manual_ocr_rule(), Some(master.as_str()));
        assert_eq!(model.segments_of(0).unwrap()[0].text(), "ABC");
        assert_eq!(model.segments_of(0).unwrap()[0].field(), Some("pn"));
        assert_eq!(model.segments_of(1).unwrap()[0].text(), "2026");
        assert_eq!(model.segments_of(1).unwrap()[0].field(), Some("lot"));
    }

    #[test]
    fn should_prefill_test_state_from_recognition_cache() {
        let mut session = RuleGenSession::new(3, open_input(false), vec![field("pn", "料号")]);
        session.model.load_ocr_blocks(&[OcrTextBlock {
            text: "PN: ABC".to_owned(),
            x: 0,
            y: 0,
            width: 80,
            height: 20,
            confidence: 0.9,
        }]);
        assert!(session.model.add_segment_range(0, 4, 7));
        let segment = session.model.segments_of(0).unwrap()[0].clone();
        assert!(session.model.set_segment_field(&segment, Some("pn")));
        let plan = build_confirm_plan(&session.model, &[], "", "");

        // 无缓存：空文本与一条空码输入行，结果行无提取值。
        let empty = build_test_state(&session, &plan);
        assert_eq!(empty.ocr_text, "");
        assert_eq!(empty.qr_displays, vec![String::new()]);
        assert_eq!(empty.results.len(), 1);
        assert_eq!(empty.results[0].field, "pn");
        assert_eq!(empty.results[0].ocr_value, "");
        assert_eq!(empty.results[0].qr_value, "");

        // 有双轨缓存：预填 OCR 全文与码内容并立即回测。
        session.recognition = Some((
            vec![OcrTextBlock {
                text: "PN: ABC".to_owned(),
                x: 0,
                y: 0,
                width: 80,
                height: 20,
                confidence: 0.9,
            }],
            vec![WorkbenchQr {
                content: "*SN123*".to_owned(),
                bbox: None,
            }],
        ));
        let filled = build_test_state(&session, &plan);
        assert_eq!(filled.ocr_text, "PN: ABC");
        assert_eq!(filled.qr_displays, vec!["*SN123*".to_owned()]);
        assert_eq!(filled.results.len(), 1);
        assert_eq!(filled.results[0].field, "pn");
        assert_eq!(filled.results[0].ocr_value, "ABC");
    }

    #[test]
    fn should_report_qr_hit_miss() {
        let rules = vec![PlannedRule {
            target_field: "sn".to_owned(),
            ocr_expression: None,
            escape: None,
            qrcode_expression: Some("$seg1".to_owned()),
            source_label: "二维码".to_owned(),
            anomaly: None,
        }];
        assert_eq!(
            qr_hit_marks(
                &rules,
                Some(r"\*(?<seg1>[^\*]*)\*"),
                &["NO-MARKER".to_owned()]
            ),
            vec![false]
        );
    }

    #[test]
    fn should_guard_test_and_confirm_dialogs() {
        // 无标记：测试提示无可试跑规则，确认提示先标记内容。
        let empty = RuleGenSession::new(1, open_input(false), Vec::new());
        assert_eq!(
            prepare_test_dialog_plan(&empty),
            Err((ToastKind::Info, RULEGEN_NO_TEST_RULES_INFO.to_owned()))
        );
        assert_eq!(
            prepare_confirm_result_plan(&empty),
            Err((ToastKind::Info, RULEGEN_NO_MARKS_INFO.to_owned()))
        );

        // 有段但未选字段：两入口均报违规。
        let mut invalid = RuleGenSession::new(2, open_input(false), Vec::new());
        invalid.model.load_lines(&["PN: ABC"], "");
        assert!(invalid.model.add_segment_range(0, 4, 7));
        let violations = confirm_violations(&invalid.model);
        let expected = (ToastKind::Error, violation_message(&violations));
        assert_eq!(prepare_test_dialog_plan(&invalid), Err(expected.clone()));
        assert_eq!(prepare_confirm_result_plan(&invalid), Err(expected));

        // 合法段：返回带规则的确认计划。
        let mut valid = RuleGenSession::new(3, open_input(false), vec![field("pn", "料号")]);
        valid.model.load_lines(&["PN: ABC"], "");
        assert!(valid.model.add_segment_range(0, 4, 7));
        let segment = valid.model.segments_of(0).unwrap()[0].clone();
        assert!(valid.model.set_segment_field(&segment, Some("pn")));
        let plan = prepare_test_dialog_plan(&valid).expect("测试计划可构建");
        assert_eq!(plan.new_rules.len(), 1);
        let confirm = prepare_confirm_result_plan(&valid).expect("确认计划可构建");
        assert_eq!(confirm.new_rules.len(), 1);
    }

    #[test]
    fn should_toggle_ignore_unmarked_and_restore_on_second_click() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ABC", "LOT: 2026"], "");
        assert!(model.add_segment_range(0, 4, 7));
        let mut tracked_lines = Vec::new();
        assert!(toggle_line_unmarked_marks(&mut model, &mut tracked_lines));
        assert_eq!(tracked_lines, vec![1]);
        assert_eq!(
            model.ignored_ranges_of(1).unwrap(),
            &[FoldedRange::new(0, 9)]
        );
        assert!(toggle_line_unmarked_marks(&mut model, &mut tracked_lines));
        assert!(tracked_lines.is_empty());
        assert!(model.ignored_ranges_of(1).unwrap().is_empty());

        let mut qr_model = WorkbenchModel::new();
        qr_model.load_qr_contents(&["ABCDEF"]);
        assert!(qr_model.add_qr_segment(0, 2));
        let mut tracked_qr = None;
        assert!(toggle_qr_unmarked_marks(&mut qr_model, &mut tracked_qr));
        assert!(tracked_qr.is_some());
        assert!(!qr_model.qr_ignored_ranges().is_empty());
        assert!(toggle_qr_unmarked_marks(&mut qr_model, &mut tracked_qr));
        assert!(tracked_qr.is_none());
        assert!(qr_model.qr_ignored_ranges().is_empty());
    }

    #[test]
    fn should_commit_drag_release_in_segment_and_ignore_modes() {
        let mut line_model = WorkbenchModel::new();
        line_model.load_lines(&["ABCD"], "");
        assert!(commit_line_release_ranges(
            &mut line_model,
            &[(0, 1, 3)],
            false
        ));
        assert_eq!(line_model.segments_of(0).unwrap()[0].text(), "BC");
        assert!(commit_line_release_ranges(
            &mut line_model,
            &[(0, 0, 1)],
            true
        ));
        assert_eq!(
            line_model.ignored_ranges_of(0).unwrap(),
            &[FoldedRange::new(0, 1)]
        );
        assert!(!commit_line_release_ranges(&mut line_model, &[], true));

        let mut qr_model = WorkbenchModel::new();
        qr_model.load_qr_contents(&["ABCD"]);
        assert!(commit_qr_release_range(&mut qr_model, 0, 2, false));
        assert_eq!(qr_model.qr_segments()[0].text(), "AB");
        assert!(commit_qr_release_range(&mut qr_model, 2, 4, true));
        assert_eq!(qr_model.qr_ignored_ranges(), &[FoldedRange::new(2, 4)]);
        assert!(!commit_qr_release_range(&mut qr_model, 2, 2, true));
    }

    #[test]
    fn should_select_segment_on_image_click() {
        let mut model = WorkbenchModel::new();
        model.load_ocr_blocks(&[OcrTextBlock {
            text: "ABCD".to_owned(),
            x: 10,
            y: 20,
            width: 80,
            height: 20,
            confidence: 0.9,
        }]);
        assert!(model.add_segment_range(0, 1, 3));
        let identity = model.segments_of(0).unwrap()[0].identity();
        assert_eq!(segment_identity_at(&model, 35.0, 25.0), Some(identity));
        assert_eq!(segment_identity_at(&model, 12.0, 25.0), None);
        assert_eq!(segment_identity_at(&model, 35.0, 100.0), None);
    }

    #[test]
    fn should_cache_only_when_both_recognition_tracks_succeed() {
        let both = Ok(WorkbenchRecognition {
            blocks: Ok(vec![OcrTextBlock {
                text: "PN: A".to_owned(),
                x: 0,
                y: 0,
                width: 30,
                height: 10,
                confidence: 0.9,
            }]),
            qr: Ok(vec![WorkbenchQr {
                content: "SN".to_owned(),
                bbox: None,
            }]),
        });
        assert!(cacheable_recognition(&both).is_some());
        let partial = Ok(WorkbenchRecognition {
            blocks: Ok(Vec::new()),
            qr: Err(AppError::internal("码轨失败")),
        });
        assert!(cacheable_recognition(&partial).is_none());
        let failed: Result<WorkbenchRecognition, AppError> = Err(AppError::internal("整体失败"));
        assert!(cacheable_recognition(&failed).is_none());
    }

    #[test]
    fn should_draw_qr_overlay_when_only_qr_track_succeeds() {
        use ol_core::model::ocr::BarcodeBbox;

        let mut session = RuleGenSession::new(5, open_input(false), Vec::new());
        apply_recognition(
            &mut session,
            Err(AppError::internal("OCR 异常")),
            Ok(vec![WorkbenchQr {
                content: "QR".to_owned(),
                bbox: Some(BarcodeBbox {
                    left: 5,
                    top: 6,
                    width: 7,
                    height: 8,
                }),
            }]),
        );
        assert!(session.recognition.is_none(), "两轨未均成功不写回测上下文");
        let overlays = build_overlays(&session);
        assert!(overlays.iter().any(|overlay| {
            overlay.kind == 3 && overlay.x == 5.0 && overlay.y == 6.0 && overlay.width == 7.0
        }));
    }

    #[test]
    fn should_keep_full_text_for_ignored_rows() {
        let mut session = RuleGenSession::new(6, open_input(false), Vec::new());
        let long_text = "012345678901234567890123456789";
        session.model.load_lines(&[long_text], "");
        session.model.register_ignored_range(0, 0, 30);
        let rows = build_ignored_rows(&session, SegSource::Line);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].text, long_text,
            "忽略色块交 Slint 按宽度省略，不预截断"
        );
    }

    #[test]
    fn should_refresh_master_display_only_when_composed_rule_changes() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ABC"], "");
        assert!(model.add_segment_range(0, 4, 7));
        let auto = model.compose_ocr_master_rule();
        assert_eq!(master_display_changed("", "", &auto, ""), (true, false));
        // 输入框内未提交草稿不改变模型显示值：非提交事件不得强制回写草稿。
        assert_eq!(master_display_changed(&auto, "", &auto, ""), (false, false));
        assert_eq!(
            master_sync_action(0, None, false, true),
            MasterSyncAction::Skip
        );
        // 清空输入并回车：手改锁释放回自动合成，显示值变化。
        model.manual_edit_ocr_rule(Some("MANUAL"));
        let manual = model.compose_ocr_master_rule();
        assert_eq!(manual, "MANUAL");
        model.reset_ocr_master_rule_to_auto();
        let restored = model.compose_ocr_master_rule();
        assert_eq!(restored, auto);
        assert_eq!(
            master_display_changed(&manual, "", &restored, ""),
            (true, false)
        );
        // 提交/恢复即使显示值未变也强制回显持焦输入框。
        assert_eq!(
            master_sync_action(0, Some(0), false, true),
            MasterSyncAction::Force
        );
    }

    #[test]
    fn should_force_echo_auto_master_rule_after_empty_commit() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ABC"], "");
        assert!(model.add_segment_range(0, 4, 7));
        let auto = model.compose_ocr_master_rule();
        assert!(!auto.is_empty());
        // 已是自动态时清空输入框回车：空白解除手改（本就未锁定），显示值不变。
        model.manual_edit_ocr_rule(Some(""));
        assert_eq!(model.manual_ocr_rule(), None);
        let committed = model.compose_ocr_master_rule();
        assert_eq!(committed, auto);
        assert_eq!(
            master_sync_action(0, Some(0), committed != auto, true),
            MasterSyncAction::Force,
            "显示值未变的提交也必须强制回显自动规则，不能留下空输入框"
        );
    }

    #[test]
    fn should_force_echo_when_empty_commit_clears_manual_master_rule() {
        let mut model = WorkbenchModel::new();
        model.load_lines(&["PN: ABC"], "");
        assert!(model.add_segment_range(0, 4, 7));
        model.manual_edit_ocr_rule(Some("MANUAL"));
        let manual = model.compose_ocr_master_rule();
        assert_eq!(manual, "MANUAL");
        // 清空回车：手改空白解除，模型回到自动合成。
        model.manual_edit_ocr_rule(Some(""));
        assert_eq!(model.manual_ocr_rule(), None);
        let restored = model.compose_ocr_master_rule();
        assert_eq!(restored, model.auto_ocr_master_rule());
        assert_ne!(restored, manual);
        assert_eq!(
            master_sync_action(0, Some(0), restored != manual, true),
            MasterSyncAction::Force
        );
    }

    #[test]
    fn should_force_master_sync_on_commit_even_when_display_unchanged() {
        for (track, event_track) in [(0usize, Some(0usize)), (1, Some(1))] {
            for focused in [false, true] {
                assert_eq!(
                    master_sync_action(track, event_track, false, focused),
                    MasterSyncAction::Force,
                    "本轨提交/恢复恒强制回显"
                );
            }
        }
    }

    #[test]
    fn should_not_clobber_focused_master_draft_on_cross_track_sync() {
        // 码轨提交只递增码轨强制同步序号：文字轨持焦草稿保持不动。
        assert_eq!(
            master_sync_action(0, Some(1), false, true),
            MasterSyncAction::Skip
        );
        assert_eq!(
            master_sync_action(1, Some(0), false, true),
            MasterSyncAction::Skip
        );
        // 本轨普通显示变化但输入框持焦：保留未提交草稿。
        assert_eq!(
            master_sync_action(0, None, true, true),
            MasterSyncAction::Skip
        );
    }

    #[test]
    fn should_update_master_draft_on_unfocused_display_change() {
        assert_eq!(
            master_sync_action(0, None, true, false),
            MasterSyncAction::Update
        );
        assert_eq!(
            master_sync_action(1, None, true, false),
            MasterSyncAction::Update
        );
        // 另一轨的提交事件不阻断本轨未持焦显示变化的普通回写。
        assert_eq!(
            master_sync_action(0, Some(1), true, false),
            MasterSyncAction::Update
        );
    }

    #[test]
    fn should_restore_workbench_focus_only_when_sub_dialog_closes() {
        assert!(should_restore_workbench_focus(1, 0));
        assert!(should_restore_workbench_focus(5, 0));
        assert!(!should_restore_workbench_focus(0, 0));
        assert!(!should_restore_workbench_focus(0, 2));
        assert!(!should_restore_workbench_focus(2, 3));
    }

    #[test]
    fn should_return_focus_to_test_button_after_test_dialog_closes() {
        // 源测试弹窗不夺焦：焦点留在工作台「测试」，关闭后仍回到「测试」。
        assert_eq!(workbench_focus_target(2, 0), 1);
        // 其余二级弹窗关闭回到默认按钮（编辑态确认/查看态测试）。
        assert_eq!(workbench_focus_target(1, 0), 0);
        assert_eq!(workbench_focus_target(3, 0), 0);
        assert_eq!(workbench_focus_target(4, 0), 0);
        assert_eq!(workbench_focus_target(5, 0), 0);
        // 未发生关闭（打开/层间切换）不改变焦点目标。
        assert_eq!(workbench_focus_target(0, 2), 0);
        assert_eq!(workbench_focus_target(1, 4), 0);
    }

    #[test]
    fn should_keep_rulegen_visual_and_accessibility_contract() {
        let workbench =
            include_str!("../../ui/dialogs/rulegen_workbench_dialog.slint").replace("\r\n", "\n");
        let test_dialog =
            include_str!("../../ui/dialogs/rulegen_test_dialog.slint").replace("\r\n", "\n");
        let confirm =
            include_str!("../../ui/dialogs/rulegen_confirm_dialog.slint").replace("\r\n", "\n");
        let escape = include_str!("../../ui/dialogs/rulegen_escape_template_dialog.slint")
            .replace("\r\n", "\n");
        let qr =
            include_str!("../../ui/dialogs/rulegen_qr_content_dialog.slint").replace("\r\n", "\n");

        // 识别中遮罩：覆盖主体、拦截输入、Spinner + 文案、读屏进度语义。
        assert!(workbench.contains("accessible-role: progress-indicator"));
        assert!(workbench.contains("Spinner {"));
        assert!(workbench.contains("background: Theme.bg.with-alpha(0.62)"));
        assert!(workbench.contains("mouse-cursor: wait"));
        assert!(workbench.contains("accessible-label: \"识别中…\""));

        // 工具栏/按钮 Ikonli 图标与下划线标签（无 Unicode 字形占位）。
        assert!(workbench.contains("component RuleGenTab"));
        assert!(workbench.contains("height: Theme.toolbar-height"));
        assert!(workbench.contains("FeatherIcons.x"));
        assert!(workbench.contains("FeatherIcons.image"));
        assert!(workbench.contains("FeatherIcons.rotate_ccw"));
        assert!(workbench.contains("FeatherIcons.plus"));
        assert!(workbench.contains("FeatherIcons.list"));
        assert!(
            workbench.contains("FeatherIcons.check") || test_dialog.contains("FeatherIcons.check")
        );
        for source in [&workbench, &test_dialog, &confirm, &escape, &qr] {
            assert!(!source.contains("\"✕\""), "关闭按钮不得使用 ✕ 文本占位");
            assert!(
                source.contains("FeatherIcons.x"),
                "弹窗右上关闭应为 Feather x 图标"
            );
            assert!(
                source.contains("Theme.font-title-4"),
                "弹窗标题应为 17.5px 令牌"
            );
            assert!(
                source.contains("drop-shadow-blur: Theme.shadow-blur-3"),
                "弹窗应带 DialogFrame 阴影"
            );
        }
        assert!(
            !test_dialog.contains("\"✓\""),
            "测试命中标记不得使用 ✓ 文本占位"
        );
        assert!(
            !workbench.contains("Colors.black"),
            "遮罩应使用 Theme.scrim"
        );

        // 弹窗尺寸/按钮基线：测试弹窗 800px；确认警示区带可见滚动条；footer 26px 按钮。
        assert!(test_dialog.contains("width: min(800px, parent.width - 80px)"));
        assert!(confirm.contains("TableScrollBar"));
        assert!(confirm.contains("label: \"警示滚动条\""));
        assert!(escape.contains("apply-button := Button {"));
        assert!(escape.contains("small: true;"));
        assert!(qr.contains("confirm-button := Button {"));
        assert!(qr.contains("small: true;"));
        assert!(workbench.contains("danger-button := Button {"));
        assert!(workbench.contains("variant: 3;"));
        assert!(workbench.contains("small: true;"));

        // 识别中焦点循环跳过主体（隐藏控件不可聚焦/不可激活）；标签页读屏与方向键切换。
        assert!(workbench.contains("property <bool> body-loading: RuleGenState.active-tab == 0"));
        assert!(workbench.contains("if root.body-loading {"));
        assert!(workbench.contains("root.cycle-loading-focus(backwards);"));
        assert!(workbench.contains("changed body-loading => {"));
        assert!(workbench.contains("accessible-role: tab-list"));
        assert!(workbench.contains("accessible-item-index: root.index"));
        assert!(workbench.contains("accessible-item-count: root.count"));
        assert!(workbench.contains("Key.LeftArrow"));
        assert!(workbench.contains("Key.RightArrow"));
        assert!(workbench.contains("function select-tab(index: int)"));
        // 段配置窄面板横向滚动（最小内容宽 720px，宽面板仍按源比例铺满）。
        assert!(workbench.contains("segment-min-content-width: 720px"));
        assert!(workbench.contains("TableScrollBar"));
        assert!(workbench.contains("label: \"段配置水平滚动条\""));
        assert!(workbench.contains("label: \"二维码列表水平滚动条\""));

        // P-279：测试弹窗不抢焦点；确认/格式模板 Esc 走工作台取消链；Rust 已接线。
        assert!(!test_dialog.contains("init =>"), "测试弹窗不得抢初始焦点");
        assert!(test_dialog.contains("RuleGenTestState.close()"));
        assert!(confirm.contains("RuleGenConfirmState.cancel-workbench()"));
        assert!(escape.contains("RuleGenEscapeState.cancel-workbench()"));
        let rust = include_str!("rulegen.rs");
        assert!(rust.contains("confirm_state.on_cancel_workbench"));
        assert!(rust.contains("escape_state.on_cancel_workbench"));
        assert!(workbench.contains("focus-default-control(RuleGenState.focus-target)"));
    }
}
