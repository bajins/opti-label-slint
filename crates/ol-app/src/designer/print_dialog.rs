//! 设计器打印弹窗纯逻辑：表单草稿/校验、取值收集、取数合并、打印请求与预览调度。
//!
//! 核心逻辑逐行对齐源 `PrintDialog`：12 字段打印设置回填/校验/结果构建，取值输入框按
//! 「普通字段 → 自定义变量 → 查询参数」收集并按标识去重，取数结果首行只补手动行空缺、
//! 首个非空数据集的完整行列表写入 `printTableDatas`，打印请求只写打印机名、模板字节与
//! 打印数据（不设 `prtToolType`）。
//!
//! 设计意图：弹窗的界面与后台任务留在设计器控制器，本模块保持无 Slint 依赖、可全量单测；
//! 数据源取数经 [`DatasetFetcher`] 注入，预览系统参数经 `ol-print` 的指令环境入口注入。

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::NaiveDateTime;
use ol_core::javacompat::floatdec::java_float_to_string;
use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::print::context::{InstructionEnv, PdfPrintContext};
use ol_core::print::data::PrintData;
use ol_core::print::defaults::normalize;
use ol_core::print::model::{PanelDataSource, PanelDataset, PrintAttribute, PrintPanel};
use ol_print::engine::{
    ContentSource, PrintError, PrintQueueHandle, PrintQueueService, PrintRequest, PrintTaskManager,
    RenderMode, enqueue_optilabel,
};
use serde_json::{Error as JsonError, Value, to_vec};

use crate::designer::data;
use crate::designer::dataset_fetch::DatasetFetcher;
use crate::designer::model::{self, DesignerDoc};

/// 预览渲染 DPI（与打印链金图光栅化口径一致）。
pub const PREVIEW_DPI: f32 = 96.0;
/// 参数与取值改动防抖停顿（毫秒）。
pub const DEBOUNCE_MILLIS: u64 = 300;
/// 引擎纵向词表常量（仅 `"p"` 为纵向）。
pub const ORIENTATION_PORTRAIT: &str = "p";
/// 横向打印方向常量。
pub const ORIENTATION_LANDSCAPE: &str = "landscape";
/// 模板数据中的表格行列表键（源 `PrintModelUtil.PRINT_TABLE_DATES_NAME`）。
pub const PRINT_TABLE_DATAS_NAME: &str = "printTableDatas";
/// 打印链模板格式标识（模板字节序列化为 JSON）。
pub const TEMPLATE_FORMAT_JSON: &str = "json";
/// 弹窗标题。
pub const PRINT_DIALOG_TITLE: &str = "打印";
/// 未选打印机时的表单错误文案。
pub const NO_PRINTER_MESSAGE: &str = "未找到可用打印机";
/// 取数失败的前缀（预览内联错误与提交取数失败共用）。
pub const PREVIEW_FAILED_PREFIX: &str = "预览失败：";
/// 渲染失败的用户可见脱敏文案。
pub const PREVIEW_RENDER_FAILED_MESSAGE: &str = "预览失败，请检查模板内容或数据源配置后重试";
/// 打印提交成功文案。
pub const PRINT_SUBMITTED_MESSAGE: &str = "打印任务已提交";
/// 打印提交失败文案（不泄露内部异常）。
pub const PRINT_FAILED_MESSAGE: &str = "打印失败，请检查打印机或数据源后重试";
/// 校验：纸张宽高。
pub const VALIDATE_PAPER: &str = "纸张宽高必须为大于 0 的数字";
/// 校验：打印份数。
pub const VALIDATE_COPY: &str = "打印份数必须为不小于 1 的整数";
/// 校验：行列数。
pub const VALIDATE_COUNT: &str = "行数与列数必须为不小于 1 的整数";
/// 校验：边距与间距。
pub const VALIDATE_MARGIN: &str = "边距与间距必须为不小于 0 的整数";
/// 打印设置字段编码：打印份数。
pub const SETTING_COPY_NUM: i32 = 0;
/// 打印设置字段编码：纸张宽度。
pub const SETTING_PAPER_WIDTH: i32 = 1;
/// 打印设置字段编码：纸张高度。
pub const SETTING_PAPER_HEIGHT: i32 = 2;
/// 打印设置字段编码：左边距。
pub const SETTING_LEFT_MARGIN: i32 = 3;
/// 打印设置字段编码：右边距。
pub const SETTING_RIGHT_MARGIN: i32 = 4;
/// 打印设置字段编码：上边距。
pub const SETTING_TOP_MARGIN: i32 = 5;
/// 打印设置字段编码：下边距。
pub const SETTING_BOTTOM_MARGIN: i32 = 6;
/// 打印设置字段编码：列数。
pub const SETTING_COL_NUM: i32 = 7;
/// 打印设置字段编码：行数。
pub const SETTING_ROW_NUM: i32 = 8;
/// 打印设置字段编码：列间距。
pub const SETTING_COL_MARGIN: i32 = 9;
/// 打印设置字段编码：行间距。
pub const SETTING_ROW_MARGIN: i32 = 10;
/// 打印设置字段数量。
pub const SETTING_COUNT: i32 = 11;

/// 默认打印份数。
const DEFAULT_COPY_NUM: i32 = 1;
/// 默认纸张宽度（mm）。
const DEFAULT_PAPER_WIDTH: f32 = 60.0;
/// 默认纸张高度（mm）。
const DEFAULT_PAPER_HEIGHT: f32 = 50.0;
/// 默认边距/间距（mm）。
const DEFAULT_SPACING: i32 = 0;
/// 默认行列数。
const DEFAULT_COUNT: i32 = 1;

/// 打印设置表单草稿：与控件文本一一对应，缺省字段按设计器默认值回填。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintDraft {
    /// 打印份数文本。
    pub copy_num: String,
    /// 纸张宽度文本。
    pub paper_width: String,
    /// 纸张高度文本。
    pub paper_height: String,
    /// 左边距文本。
    pub left_margin: String,
    /// 右边距文本。
    pub right_margin: String,
    /// 上边距文本。
    pub top_margin: String,
    /// 下边距文本。
    pub bottom_margin: String,
    /// 列数文本。
    pub col_num: String,
    /// 行数文本。
    pub row_num: String,
    /// 列间距文本。
    pub col_margin: String,
    /// 行间距文本。
    pub row_margin: String,
    /// 打印方向原始值（旧模板的 `portrait`/`0` 原样保留，未编辑不归一）。
    pub orientation: String,
}

impl PrintDraft {
    /// 由既有打印属性回填草稿（缺失字段使用设计器默认值）。
    ///
    /// 形参 `attribute`：既有打印属性（可为空属性）。
    pub fn from_attribute(attribute: &PrintAttribute) -> Self {
        Self {
            copy_num: int_text(attribute.print_copy_num, DEFAULT_COPY_NUM),
            paper_width: float_text(attribute.print_paper_width, DEFAULT_PAPER_WIDTH),
            paper_height: float_text(attribute.print_paper_height, DEFAULT_PAPER_HEIGHT),
            left_margin: int_text(attribute.print_left_margin, DEFAULT_SPACING),
            right_margin: int_text(attribute.print_right_margin, DEFAULT_SPACING),
            top_margin: int_text(attribute.print_top_margin, DEFAULT_SPACING),
            bottom_margin: int_text(attribute.print_bottom_margin, DEFAULT_SPACING),
            col_num: int_text(attribute.print_paper_col_num, DEFAULT_COUNT),
            row_num: int_text(attribute.print_paper_row_num, DEFAULT_COUNT),
            col_margin: int_text(attribute.print_paper_col_margin, DEFAULT_SPACING),
            row_margin: int_text(attribute.print_paper_row_margin, DEFAULT_SPACING),
            orientation: normalized_orientation(attribute.print_orientation.as_deref()),
        }
    }

    /// 按控件编码写入字段文本；未知编码忽略。
    ///
    /// 形参 `field`：打印设置字段编码；
    /// 形参 `text`：控件文本。
    pub fn set_field(&mut self, field: i32, text: &str) {
        let slot = match field {
            SETTING_COPY_NUM => &mut self.copy_num,
            SETTING_PAPER_WIDTH => &mut self.paper_width,
            SETTING_PAPER_HEIGHT => &mut self.paper_height,
            SETTING_LEFT_MARGIN => &mut self.left_margin,
            SETTING_RIGHT_MARGIN => &mut self.right_margin,
            SETTING_TOP_MARGIN => &mut self.top_margin,
            SETTING_BOTTOM_MARGIN => &mut self.bottom_margin,
            SETTING_COL_NUM => &mut self.col_num,
            SETTING_ROW_NUM => &mut self.row_num,
            SETTING_COL_MARGIN => &mut self.col_margin,
            SETTING_ROW_MARGIN => &mut self.row_margin,
            _ => return,
        };
        *slot = text.to_owned();
    }
}

/// 打印取值输入：标识即 `$P{id}` 引用名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintInput {
    /// 字段/变量/查询参数标识。
    pub id: String,
    /// 当前输入文本。
    pub value: String,
}

/// 打印弹窗会话模型：渲染面板副本、表单草稿、取值与打印机选择。
#[derive(Debug, Clone)]
pub struct PrintDialogModel {
    /// 是否为 EDIT 会话（true 时打印确认后回写打印属性；VIEW 只读会话为 false）。
    pub commit: bool,
    /// 会话渲染面板副本（纸张置首、模型列表已归一）。
    pub panel: PrintPanel,
    /// 打印设置草稿。
    pub draft: PrintDraft,
    /// 取值输入（按字段→变量→查询参数顺序去重）。
    pub inputs: Vec<PrintInput>,
    /// 本机打印机名称（已排序）。
    pub printer_names: Vec<String>,
    /// 当前打印机下标；`None` 表示未选择。
    pub printer_index: Option<usize>,
}

impl PrintDialogModel {
    /// 由设计器文档创建打印会话模型。
    ///
    /// 形参 `doc`：设计器文档（只读快照来源）；
    /// 形参 `commit`：打印确认后是否回写打印属性（VIEW 为 false）；
    /// 形参 `printer_names`：已排序的本机打印机名称；
    /// 形参 `default_printer`：系统默认打印机名称（存在且命中列表时预选）。
    pub fn new(
        doc: &DesignerDoc,
        commit: bool,
        printer_names: Vec<String>,
        default_printer: Option<&str>,
    ) -> Self {
        let attribute =
            build_initial_attribute(&doc.panel, doc.paper.width as f32, doc.paper.height as f32);
        let panel = model::print_panel(doc, attribute.clone());
        let draft = PrintDraft::from_attribute(&attribute);
        let inputs = collect_inputs(&panel);
        let printer_index = default_printer
            .and_then(|default| printer_names.iter().position(|name| name == default));
        Self {
            commit,
            panel,
            draft,
            inputs,
            printer_names,
            printer_index,
        }
    }

    /// 返回当前选中的打印机名称。
    pub fn selected_printer(&self) -> Option<&str> {
        self.printer_index
            .and_then(|index| self.printer_names.get(index))
            .map(String::as_str)
    }

    /// 设置打印机下标：越界或负数按未选择处理。
    ///
    /// 形参 `index`：打印机下拉下标。
    pub fn set_printer_index(&mut self, index: i32) {
        self.printer_index = usize::try_from(index)
            .ok()
            .filter(|index| *index < self.printer_names.len());
    }

    /// 写入第 `index` 个取值输入文本；越界忽略。
    ///
    /// 形参 `index`：取值输入下标；
    /// 形参 `text`：输入文本。
    pub fn set_input_value(&mut self, index: usize, text: &str) {
        if let Some(input) = self.inputs.get_mut(index) {
            input.value = text.to_owned();
        }
    }

    /// 校验当前表单草稿。
    pub fn validate(&self) -> Vec<String> {
        validate(&self.draft)
    }

    /// 校验通过后把草稿写入面板副本的打印属性；非法时返回错误且保留上次合法属性。
    pub fn apply_attribute(&mut self) -> Result<PrintAttribute, Vec<String>> {
        let errors = self.validate();
        if !errors.is_empty() {
            return Err(errors);
        }
        let attribute = build_result(&self.draft);
        self.panel.print_attribute = Some(attribute.clone());
        Ok(attribute)
    }

    /// 由当前草稿构建打印属性（不校验，调用方应先校验）。
    pub fn attribute(&self) -> PrintAttribute {
        build_result(&self.draft)
    }

    /// 用当前取值与渲染面板后台取数（首行合并与 `printTableDatas` 规则见 [`build_datas`]）。
    ///
    /// 形参 `fetcher`：数据源取数实现（生产为默认取数器，测试注入假实现）。
    pub fn build_datas(&self, fetcher: &dyn DatasetFetcher) -> Result<Vec<PrintData>, String> {
        build_datas(&self.panel, &self.inputs, fetcher)
    }

    /// 构建打印请求：模板字节为写入会话属性后的面板 JSON，不设置 `prtToolType`。
    ///
    /// 形参 `printer`：目标打印机名称；
    /// 形参 `attribute`：会话打印属性（确认时刻的草稿结果）；
    /// 形参 `datas`：取数合并后的打印数据行。
    pub fn print_request(
        &self,
        printer: &str,
        attribute: PrintAttribute,
        datas: Vec<PrintData>,
    ) -> Result<PrintRequest, JsonError> {
        print_request_from_panel(&self.panel, attribute, printer, datas)
    }
}

/// 防抖刷新的预览决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewDecision {
    /// 参数校验失败：展示表单错误并立即停止预览进度（保留上次合法预览）。
    ShowErrors,
    /// 校验通过但缺快照（会话已关闭等）：什么也不做。
    Skip,
    /// 校验通过：清空错误并显示进度，发起后台渲染。
    Launch,
}

/// 根据校验结果与快照可用性决定是否发起预览。
///
/// 源 `PrintDialog.applySessionAttribute` 在校验失败分支只写表单错误标签并返回，
/// 不进入 `refreshPreview`，因此预览进度必须在失败分支立即结束而不是停留在进行中。
///
/// 形参 `errors`：表单校验错误（空表示通过）；
/// 形参 `has_snapshot`：会话快照是否可用。
pub fn preview_decision(errors: &[String], has_snapshot: bool) -> PreviewDecision {
    if !errors.is_empty() {
        PreviewDecision::ShowErrors
    } else if has_snapshot {
        PreviewDecision::Launch
    } else {
        PreviewDecision::Skip
    }
}

/// 预览/取值防抖计时器：以毫秒时钟记录最后一次改动后的截止时刻。
#[derive(Debug, Clone, Default)]
pub struct PrintDebounce {
    /// 截止时刻（毫秒）；`None` 表示无待处理改动。
    deadline_ms: Option<u64>,
}

impl PrintDebounce {
    /// 创建无待处理改动的计时器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 从 `now_ms` 重新开始 300ms 防抖。
    ///
    /// 形参 `now_ms`：当前毫秒时钟。
    pub fn restart(&mut self, now_ms: u64) {
        self.deadline_ms = Some(now_ms.saturating_add(DEBOUNCE_MILLIS));
    }

    /// 判断防抖是否已到期（到期不自动清除，需调用 [`PrintDebounce::take_due`]）。
    ///
    /// 形参 `now_ms`：当前毫秒时钟。
    pub fn is_due(&self, now_ms: u64) -> bool {
        self.deadline_ms.is_some_and(|deadline| now_ms >= deadline)
    }

    /// 到期时清除并返回 true；未到期或无改动返回 false。
    ///
    /// 形参 `now_ms`：当前毫秒时钟。
    pub fn take_due(&mut self, now_ms: u64) -> bool {
        if self.is_due(now_ms) {
            self.deadline_ms = None;
            true
        } else {
            false
        }
    }

    /// 取消待处理的防抖。
    pub fn cancel(&mut self) {
        self.deadline_ms = None;
    }

    /// 是否存在待处理的改动。
    pub fn pending(&self) -> bool {
        self.deadline_ms.is_some()
    }
}

/// 解析整数：空白或非法值返回 `None`（对齐源 `Integer.parseInt(text.trim())`）。
///
/// 形参 `text`：待解析文本。
pub fn parse_int(text: &str) -> Option<i32> {
    if java_is_blank(text) {
        return None;
    }
    java_trim(text).parse::<i32>().ok()
}

/// 解析单精度浮点：空白或非法值返回 `None`；接受 Java 的 `f/F/d/D` 后缀。
///
/// 形参 `text`：待解析文本。
pub fn parse_float(text: &str) -> Option<f32> {
    if java_is_blank(text) {
        return None;
    }
    let trimmed = java_trim(text);
    // Java `Float.parseFloat` 接受尾缀；剥离后为空（如单独 "f"）仍交给解析失败。
    let without_suffix = trimmed
        .strip_suffix(['f', 'F', 'd', 'D'])
        .filter(|rest| !rest.is_empty())
        .unwrap_or(trimmed);
    without_suffix.parse::<f32>().ok()
}

/// 校验打印设置草稿：按字段组聚合，返回源文案顺序。
///
/// 形参 `draft`：打印设置草稿。
pub fn validate(draft: &PrintDraft) -> Vec<String> {
    let mut errors = Vec::with_capacity(4);
    let paper_width = parse_float(&draft.paper_width);
    let paper_height = parse_float(&draft.paper_height);
    if paper_width.is_none_or(|value| value <= 0.0) || paper_height.is_none_or(|value| value <= 0.0)
    {
        errors.push(VALIDATE_PAPER.to_owned());
    }
    if parse_int(&draft.copy_num).is_none_or(|value| value < 1) {
        errors.push(VALIDATE_COPY.to_owned());
    }
    let col_num = parse_int(&draft.col_num);
    let row_num = parse_int(&draft.row_num);
    if col_num.is_none_or(|value| value < 1) || row_num.is_none_or(|value| value < 1) {
        errors.push(VALIDATE_COUNT.to_owned());
    }
    let margins = [
        &draft.left_margin,
        &draft.right_margin,
        &draft.top_margin,
        &draft.bottom_margin,
        &draft.col_margin,
        &draft.row_margin,
    ];
    if margins
        .iter()
        .any(|text| parse_int(text).is_none_or(|value| value < 0))
    {
        errors.push(VALIDATE_MARGIN.to_owned());
    }
    errors
}

/// 由草稿构建打印属性（不做校验，非法文本按缺失值写入）。
///
/// 形参 `draft`：打印设置草稿。
pub fn build_result(draft: &PrintDraft) -> PrintAttribute {
    PrintAttribute {
        print_copy_num: parse_int(&draft.copy_num),
        print_paper_width: parse_float(&draft.paper_width),
        print_paper_height: parse_float(&draft.paper_height),
        print_left_margin: parse_int(&draft.left_margin),
        print_right_margin: parse_int(&draft.right_margin),
        print_top_margin: parse_int(&draft.top_margin),
        print_bottom_margin: parse_int(&draft.bottom_margin),
        print_paper_col_num: parse_int(&draft.col_num),
        print_paper_row_num: parse_int(&draft.row_num),
        print_paper_col_margin: parse_int(&draft.col_margin),
        print_paper_row_margin: parse_int(&draft.row_margin),
        print_orientation: Some(draft.orientation.clone()),
    }
}

/// 归一打印方向回填值：空白归引擎纵向词表 `"p"`，其余值原样保留。
///
/// 形参 `value`：既有方向值（可为空）。
pub fn normalized_orientation(value: Option<&str>) -> String {
    match value {
        Some(text) if !java_is_blank(text) => text.to_owned(),
        _ => ORIENTATION_PORTRAIT.to_owned(),
    }
}

/// 打印方向下拉显示下标：精确 `"p"` 为纵向 0，其余（含旧 `portrait`/`0`）按横向 1。
///
/// 形参 `value`：打印方向原始值。
pub fn orientation_index(value: Option<&str>) -> i32 {
    if normalized_orientation(value) == ORIENTATION_PORTRAIT {
        0
    } else {
        1
    }
}

/// 打印方向下拉下标对应的引擎词表值：0 纵向 `"p"`、其余横向 `"landscape"`。
///
/// 形参 `index`：下拉下标。
pub fn orientation_value(index: i32) -> &'static str {
    if index == 0 {
        ORIENTATION_PORTRAIT
    } else {
        ORIENTATION_LANDSCAPE
    }
}

/// 应用打印方向下拉选择：写入引擎词表值并返回是否发生变化。
///
/// 源表单在旧值 `portrait` 显示「横向」后重新选择「横向」时，值会由 `portrait` 变为
/// `landscape` 并触发参数刷新；已为同一词表值时不改动、不触发刷新。
///
/// 形参 `draft`：打印设置草稿（就地写入方向）；
/// 形参 `index`：下拉下标（0 纵向、1 横向）。
pub fn select_orientation(draft: &mut PrintDraft, index: i32) -> bool {
    let next = orientation_value(index);
    if draft.orientation == next {
        return false;
    }
    draft.orientation = next.to_owned();
    true
}

/// 为弹窗准备打印属性初值副本：缺失字段按面板纸张 → 画布纸张 → 60×50mm 补齐。
///
/// 与源 `buildInitialAttribute` 一致返回副本，不修改设计器共享面板。
///
/// 形参 `panel`：设计器面板（打印属性与纸张回退来源）；
/// 形参 `paper_width`：画布纸张宽度（mm）；
/// 形参 `paper_height`：画布纸张高度（mm）。
pub fn build_initial_attribute(
    panel: &PrintPanel,
    paper_width: f32,
    paper_height: f32,
) -> PrintAttribute {
    normalize(
        panel.print_attribute.clone(),
        Some(panel),
        Some(paper_width),
        Some(paper_height),
    )
}

/// 收集弹窗取值输入：普通字段 → 自定义变量 → 查询参数，按标识去重（先出现者优先）。
///
/// 形参 `panel`：渲染面板（数据源/数据集/变量/查询参数声明来源）。
pub fn collect_inputs(panel: &PrintPanel) -> Vec<PrintInput> {
    let mut inputs = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |id: Option<&str>, value: &str| {
        let Some(id) = id.filter(|id| !java_is_blank(id)) else {
            return;
        };
        if seen.insert(id.to_owned()) {
            inputs.push(PrintInput {
                id: id.to_owned(),
                value: value.to_owned(),
            });
        }
    };
    for field in data::all_fields(panel) {
        add(field.id.as_deref(), "");
    }
    for variable in panel.model_parameter_list.iter().flatten() {
        add(
            variable.id.as_deref(),
            variable.value.as_deref().unwrap_or_default(),
        );
    }
    for param in panel.query_param_list.iter().flatten() {
        add(
            param.id.as_deref(),
            param.default_value.as_deref().unwrap_or_default(),
        );
    }
    inputs
}

/// 把取值输入快照为单行打印数据（保持输入顺序）。
///
/// 形参 `inputs`：取值输入列表。
pub fn build_data_row(inputs: &[PrintInput]) -> PrintData {
    inputs
        .iter()
        .map(|input| (input.id.clone(), Value::String(input.value.clone())))
        .collect()
}

/// 按查询参数列表从取值输入提取 `:param` 取值（缺失输入框的参数跳过）。
///
/// 形参 `panel`：查询参数声明来源；
/// 形参 `inputs`：取值输入列表。
pub fn build_query_params(panel: &PrintPanel, inputs: &[PrintInput]) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for param in panel.query_param_list.iter().flatten() {
        let Some(id) = param.id.as_deref().filter(|id| !java_is_blank(id)) else {
            continue;
        };
        if let Some(input) = inputs.iter().find(|input| input.id == id) {
            params.insert(id.to_owned(), input.value.clone());
        }
    }
    params
}

/// 组装预览/打印数据：手动表单行 + 数据源实时取数合并。
///
/// 手动行包含普通字段/自定义变量/查询参数的当前输入值；随后按模板数据源→数据集顺序取数：
/// 各数据集首行只补手动行空缺（手动非空值优先），首个非空数据集的完整行列表写入
/// `printTableDatas`；所有数据集均无结果时退回手动行单行数据。
///
/// 形参 `panel`：渲染面板（数据源/数据集/查询参数声明来源）；
/// 形参 `inputs`：取值输入列表；
/// 形参 `fetcher`：数据源取数实现。
pub fn build_datas(
    panel: &PrintPanel,
    inputs: &[PrintInput],
    fetcher: &dyn DatasetFetcher,
) -> Result<Vec<PrintData>, String> {
    let mut manual_row = build_data_row(inputs);
    let Some(sources) = panel.datasource_list.as_deref() else {
        return Ok(vec![manual_row]);
    };
    let query_params = build_query_params(panel, inputs);
    let mut dataset_rows: Vec<Vec<PrintData>> = Vec::new();
    for source in sources {
        for dataset in &source.datasets {
            let resolved = resolve_source(source, dataset, sources);
            dataset_rows.push(fetcher.fetch(
                resolved,
                dataset,
                &query_params,
                &dataset.fields,
                &dataset.calc_fields,
            )?);
        }
    }
    let mut merged = false;
    let mut table_rows: Option<&Vec<PrintData>> = None;
    for rows in &dataset_rows {
        if rows.is_empty() {
            continue;
        }
        merged = true;
        if table_rows.is_none() {
            table_rows = Some(rows);
        }
        if let Some(first) = rows.first() {
            merge_missing(&mut manual_row, first);
        }
    }
    if !merged {
        return Ok(vec![manual_row]);
    }
    if let Some(rows) = table_rows {
        let table = Value::Array(rows.iter().map(|row| Value::Object(row.clone())).collect());
        manual_row.insert(PRINT_TABLE_DATAS_NAME.to_owned(), table);
    }
    Ok(vec![manual_row])
}

/// 解析数据集所属数据源：优先按 `dataSourceId` 在模板数据源中查找，缺失时回退容器数据源。
///
/// 形参 `owner`：数据集所在容器数据源；
/// 形参 `dataset`：数据集；
/// 形参 `all_sources`：模板全部数据源。
fn resolve_source<'a>(
    owner: &'a PanelDataSource,
    dataset: &PanelDataset,
    all_sources: &'a [PanelDataSource],
) -> &'a PanelDataSource {
    let Some(data_source_id) = dataset
        .data_source_id
        .as_deref()
        .filter(|id| !java_is_blank(id))
    else {
        return owner;
    };
    all_sources
        .iter()
        .find(|source| source.id.as_deref() == Some(data_source_id))
        .unwrap_or(owner)
}

/// 把取数行合并进手动行：仅当手动行缺失或为 Java 空白字符串时写入取数值。
///
/// 形参 `manual_row`：手动表单行（就地合并）；
/// 形参 `fetched_row`：取数首行。
fn merge_missing(manual_row: &mut PrintData, fetched_row: &PrintData) {
    for (key, value) in fetched_row {
        let replace = match manual_row.get(key) {
            None => true,
            Some(Value::String(current)) => java_is_blank(current),
            // 源 `String.valueOf(current).isBlank()` 对数字/对象等非字符串值均为非空白。
            Some(_) => false,
        };
        if replace {
            manual_row.insert(key.clone(), value.clone());
        }
    }
}

/// 组装打印请求三要素：目标打印机、模板字节与打印数据。
///
/// 形参 `printer`：目标打印机名称；
/// 形参 `template_bytes`：会话属性序列化后的模板 JSON 字节；
/// 形参 `datas`：取数合并后的打印数据行。
pub fn build_print_request(
    printer: &str,
    template_bytes: Vec<u8>,
    datas: Vec<PrintData>,
) -> PrintRequest {
    PrintRequest {
        print_service_name: Some(printer.to_owned()),
        temp_data_byte: Some(template_bytes),
        print_datas: Some(datas),
        ..PrintRequest::default()
    }
}

/// 由渲染面板与确认时刻的打印属性组装打印请求：面板副本写入属性后序列化为
/// JSON 模板字节（不作为 `jsonData`），不设置 `prtToolType`。
///
/// 形参 `panel`：渲染面板副本（会话面板）；
/// 形参 `attribute`：确认时刻的会话打印属性；
/// 形参 `printer`：目标打印机名称；
/// 形参 `datas`：取数合并后的打印数据行。
pub fn print_request_from_panel(
    panel: &PrintPanel,
    attribute: PrintAttribute,
    printer: &str,
    datas: Vec<PrintData>,
) -> Result<PrintRequest, JsonError> {
    let mut panel = panel.clone();
    panel.print_attribute = Some(attribute);
    let template_bytes = to_vec(&panel)?;
    Ok(build_print_request(printer, template_bytes, datas))
}

/// 构建预览/打印系统参数：固定首页页码与当前本地日期时间。
///
/// 形参 `now`：当前本地时间（不含时区）。
pub fn build_sys_params(now: NaiveDateTime) -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    params.insert("currentPage".to_owned(), "1".to_owned());
    params.insert("totalPage".to_owned(), "1".to_owned());
    params.insert("Date".to_owned(), now.format("%Y-%m-%d").to_string());
    params.insert("Time".to_owned(), now.format("%H:%M:%S").to_string());
    params.insert(
        "Datetime".to_owned(),
        now.format("%Y-%m-%d %H:%M:%S").to_string(),
    );
    params
}

/// 构建预览指令环境：固定系统参数 + 本地墙钟与偏移。
///
/// 形参 `now`：当前本地时间（不含时区）；
/// 形参 `tz_offset_seconds`：本地时区相对 UTC 的偏移秒数。
pub fn preview_env(now: NaiveDateTime, tz_offset_seconds: i32) -> InstructionEnv {
    InstructionEnv {
        now,
        tz_offset_seconds,
        sys_params: build_sys_params(now),
    }
}

/// 按 Rust 字符串序排序打印机名称（对齐打印模板页测试打印下拉口径）。
///
/// 形参 `names`：打印机名称列表。
pub fn sort_printer_names(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names
}

/// 直调 OPTI_LABEL 队列提交打印任务（不经 `PrintDispatcher`）。
///
/// 先提交任务标识再入队：模板来源、矢量渲染、先转 PDF、JSON 模板格式、默认打印上下文、
/// 无回调地址。
///
/// 形参 `queue`：打印队列服务；
/// 形参 `tasks`：打印任务表（生成并记录任务标识）；
/// 形参 `request`：打印请求（打印机名/模板字节/打印数据已组装）。
pub fn submit_direct(
    queue: &PrintQueueService,
    tasks: &PrintTaskManager,
    request: &PrintRequest,
) -> Result<PrintQueueHandle, PrintError> {
    let task_id = tasks.submit();
    enqueue_optilabel(
        queue,
        request,
        ContentSource::Template,
        RenderMode::Vector,
        true,
        Some(TEMPLATE_FORMAT_JSON.to_owned()),
        PdfPrintContext::create_default(),
        &task_id,
        None,
    )
}

/// 整数回填文本：缺失时使用默认值。
///
/// 形参 `value`：既有值；
/// 形参 `fallback`：缺失时的默认值。
fn int_text(value: Option<i32>, fallback: i32) -> String {
    value.unwrap_or(fallback).to_string()
}

/// 浮点回填文本：缺失时使用默认值，按 Java `Float.toString` 输出。
///
/// 形参 `value`：既有值；
/// 形参 `fallback`：缺失时的默认值。
fn float_text(value: Option<f32>, fallback: f32) -> String {
    java_float_to_string(value.unwrap_or(fallback))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use chrono::{NaiveDate, NaiveTime};
    use ol_core::error::AppError;
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::data::PrintData;
    use ol_core::print::dispatch::RawPrinterBackend;
    use ol_core::print::model::{
        ModelParameter, PanelDataSource, PanelDataset, PanelField, PanelQueryParam, PrintAttribute,
        PrintPanel,
    };
    use ol_print::engine::{
        BitmapPrinterBackend, DocPrinterBackend, PrintCallbackExecutor, PrintError, PrintPage,
        PrintQueueService, PrintSettings, PrintTaskManager, PrintTaskStatus, PrinterCatalog,
        RenderBackends, UnavailableHtmlRenderer,
    };
    use ol_print::fonts::{FontConfig, FontRegistry};
    use serde_json::{Value, json};

    use super::*;
    use crate::designer::dataset_fetch::DatasetFetcher;
    use crate::designer::model::DesignerDoc;

    /// 构造普通字段。
    ///
    /// 形参 `id`：字段标识（`$P{id}` 引用名）。
    fn field(id: &str) -> PanelField {
        PanelField {
            id: Some(id.to_owned()),
            ..PanelField::default()
        }
    }

    /// 构造数据集。
    ///
    /// 形参 `id`：数据集标识；
    /// 形参 `query`：取数表达式；
    /// 形参 `fields`：普通字段标识；
    /// 形参 `calc_fields`：计算字段标识。
    fn dataset(id: &str, query: &str, fields: &[&str], calc_fields: &[&str]) -> PanelDataset {
        PanelDataset {
            id: Some(id.to_owned()),
            name: Some(id.to_owned()),
            query: Some(query.to_owned()),
            fields: fields.iter().map(|id| field(id)).collect(),
            calc_fields: calc_fields.iter().map(|id| field(id)).collect(),
            ..PanelDataset::default()
        }
    }

    /// 构造数据源。
    ///
    /// 形参 `id`：数据源标识；
    /// 形参 `datasets`：数据集列表。
    fn source(id: &str, datasets: Vec<PanelDataset>) -> PanelDataSource {
        PanelDataSource {
            id: Some(id.to_owned()),
            name: Some(id.to_owned()),
            r#type: Some("DATABASE".to_owned()),
            datasets,
            ..PanelDataSource::default()
        }
    }

    /// 构造自定义变量。
    ///
    /// 形参 `id`：变量标识；
    /// 形参 `value`：变量默认值。
    fn variable(id: &str, value: &str) -> ModelParameter {
        ModelParameter {
            id: Some(id.to_owned()),
            value: Some(value.to_owned()),
            ..ModelParameter::default()
        }
    }

    /// 构造查询参数。
    ///
    /// 形参 `id`：参数标识；
    /// 形参 `default_value`：默认值，`None` 表示缺失。
    fn query_param(id: &str, default_value: Option<&str>) -> PanelQueryParam {
        PanelQueryParam {
            id: Some(id.to_owned()),
            default_value: default_value.map(str::to_owned),
            ..PanelQueryParam::default()
        }
    }

    /// 构造单行打印数据。
    ///
    /// 形参 `entries`：按键值顺序写入的字段。
    fn row(entries: &[(&str, Value)]) -> PrintData {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect()
    }

    /// 取数调用记录：数据源标识、数据集标识与查询参数。
    type FetchCall = (String, String, HashMap<String, String>);
    /// 位图打印记录：打印机、份数与页面尺寸。
    type BitmapRecord = (String, u32, Vec<(u32, u32)>);

    /// 记录调用并返回预设行的假取数器。
    struct FakeFetcher {
        /// 数据集标识 → 返回行。
        rows: HashMap<String, Vec<PrintData>>,
        /// 固定错误（优先于预设行）。
        error: Option<String>,
        /// 调用记录：数据源标识、数据集标识与查询参数。
        calls: Mutex<Vec<FetchCall>>,
    }

    impl FakeFetcher {
        /// 以预设行构造假取数器。
        ///
        /// 形参 `rows`：数据集标识 → 返回行。
        fn new(rows: HashMap<String, Vec<PrintData>>) -> Self {
            Self {
                rows,
                error: None,
                calls: Mutex::new(Vec::new()),
            }
        }

        /// 记录一次调用并返回预设结果。
        fn fetch(
            &self,
            source: &PanelDataSource,
            dataset: &PanelDataset,
            params: &HashMap<String, String>,
            _fields: &[PanelField],
            _calc_fields: &[PanelField],
        ) -> Result<Vec<PrintData>, String> {
            self.calls.lock().expect("调用记录锁").push((
                source.id.clone().unwrap_or_default(),
                dataset.id.clone().unwrap_or_default(),
                params.clone(),
            ));
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            Ok(self
                .rows
                .get(dataset.id.as_deref().unwrap_or_default())
                .cloned()
                .unwrap_or_default())
        }
    }

    impl DatasetFetcher for FakeFetcher {
        /// 见 [`FakeFetcher::fetch`]。
        fn fetch(
            &self,
            source: &PanelDataSource,
            dataset: &PanelDataset,
            params: &HashMap<String, String>,
            fields: &[PanelField],
            calc_fields: &[PanelField],
        ) -> Result<Vec<PrintData>, String> {
            FakeFetcher::fetch(self, source, dataset, params, fields, calc_fields)
        }
    }

    /// 构造测试用设计器文档（空白纸张与给定面板）。
    ///
    /// 形参 `panel`：面板内容；
    /// 形参 `paper_width`：纸张宽度（mm）；
    /// 形参 `paper_height`：纸张高度（mm）。
    fn doc_with(panel: PrintPanel, paper_width: i32, paper_height: i32) -> DesignerDoc {
        let mut doc = DesignerDoc::new_blank();
        doc.panel = panel;
        doc.paper.width = paper_width;
        doc.paper.height = paper_height;
        doc.panel.paper_width = paper_width as f32;
        doc.panel.paper_height = paper_height as f32;
        doc
    }

    /// 返回本测试独占的字体目录路径（不创建目录，空字体注册表使用）。
    ///
    /// 形参 `label`：子目录标识。
    fn unique_font_dir(label: &str) -> std::path::PathBuf {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "ol-app-print-dialog-{}-{sequence}-{label}",
            std::process::id()
        ))
    }

    #[test]
    fn should_collect_inputs_in_source_order_with_defaults_and_dedupe() {
        let mut panel = PrintPanel::default();
        let mut first = dataset("d1", "q1", &["qty", "code"], &["total"]);
        first.fields.push(field(""));
        let second = dataset("d2", "q2", &["qty"], &[]);
        panel.datasource_list = Some(vec![source("s1", vec![first]), source("s2", vec![second])]);
        panel.model_parameter_list = Some(vec![
            variable("seq", "0001"),
            variable("qty", "9"),
            variable("", "ignored"),
        ]);
        panel.query_param_list = Some(vec![
            query_param("code", Some("A1")),
            query_param("", Some("ignored")),
            query_param("free", None),
        ]);

        let inputs = collect_inputs(&panel);
        let ids: Vec<&str> = inputs.iter().map(|input| input.id.as_str()).collect();
        assert_eq!(ids, ["qty", "code", "seq", "free"]);
        // 普通字段先出现时无默认值；同名变量与查询参数被去重跳过。
        assert_eq!(inputs[0].value, "");
        assert_eq!(inputs[1].value, "");
        assert_eq!(inputs[2].value, "0001");
        assert_eq!(inputs[3].value, "");
    }

    #[test]
    fn should_build_manual_row_preserving_input_order() {
        let inputs = vec![
            PrintInput {
                id: "b".to_owned(),
                value: "2".to_owned(),
            },
            PrintInput {
                id: "a".to_owned(),
                value: String::new(),
            },
        ];
        let data = build_data_row(&inputs);
        let keys: Vec<&str> = data.keys().map(String::as_str).collect();
        assert_eq!(keys, ["b", "a"]);
        assert_eq!(data.get("b"), Some(&Value::String("2".to_owned())));
        assert_eq!(data.get("a"), Some(&Value::String(String::new())));
    }

    #[test]
    fn should_merge_first_non_empty_dataset_rows_and_manual_values() {
        let mut main = dataset("d_main", "q", &[], &[]);
        main.data_source_id = Some("s2".to_owned());
        let later = dataset("d_later", "q2", &[], &[]);
        let panel = PrintPanel {
            datasource_list: Some(vec![
                source("s1", vec![dataset("d_empty", "q0", &[], &[]), main, later]),
                source("s2", vec![]),
            ]),
            query_param_list: Some(vec![query_param("code", Some("A1"))]),
            ..PrintPanel::default()
        };
        let mut rows = HashMap::new();
        rows.insert(
            "d_main".to_owned(),
            vec![
                row(&[
                    ("CODE", json!("A1")),
                    ("NAME", json!("电感")),
                    ("QTY", json!(3)),
                ]),
                row(&[("CODE", json!("B2")), ("NAME", json!("电容"))]),
            ],
        );
        rows.insert(
            "d_later".to_owned(),
            vec![row(&[("CODE", json!("C3")), ("NAME", json!("电阻"))])],
        );
        let fetcher = FakeFetcher::new(rows);
        let inputs = vec![
            PrintInput {
                id: "CODE".to_owned(),
                value: String::new(),
            },
            PrintInput {
                id: "NAME".to_owned(),
                value: "手动名称".to_owned(),
            },
            PrintInput {
                id: "QTY".to_owned(),
                value: "  ".to_owned(),
            },
            PrintInput {
                id: "code".to_owned(),
                value: "A1".to_owned(),
            },
        ];

        let datas = build_datas(&panel, &inputs, &fetcher).expect("取数应成功");
        assert_eq!(datas.len(), 1);
        let data = &datas[0];
        assert_eq!(data.get("CODE"), Some(&json!("A1")));
        // 手动非空值优先；Java 空白判定命中的手动值被取数覆盖。
        assert_eq!(data.get("NAME"), Some(&json!("手动名称")));
        assert_eq!(data.get("QTY"), Some(&json!(3)));
        let table = data
            .get(PRINT_TABLE_DATAS_NAME)
            .and_then(Value::as_array)
            .expect("应写入 printTableDatas");
        // 首个非空数据集的完整行列表，后续非空数据集不替换。
        assert_eq!(table.len(), 2);
        assert_eq!(table[0].get("CODE"), Some(&json!("A1")));
        assert_eq!(table[1].get("CODE"), Some(&json!("B2")));

        let calls = fetcher.calls.lock().expect("调用记录锁");
        assert_eq!(calls.len(), 3);
        // 数据集声明的数据源优先于容器数据源。
        assert_eq!(calls[1].0, "s2");
        assert_eq!(calls[1].2.get("code").map(String::as_str), Some("A1"));
    }

    #[test]
    fn should_fall_back_to_manual_row_without_result_rows() {
        let inputs = vec![PrintInput {
            id: "code".to_owned(),
            value: "B9".to_owned(),
        }];
        let fetcher = FakeFetcher::new(HashMap::new());

        let empty_panel = PrintPanel::default();
        let datas = build_datas(&empty_panel, &inputs, &fetcher).expect("无数据源应成功");
        assert_eq!(datas, vec![build_data_row(&inputs)]);
        assert!(datas[0].get(PRINT_TABLE_DATAS_NAME).is_none());

        let panel = PrintPanel {
            datasource_list: Some(vec![source(
                "s1",
                vec![dataset("d1", "SELECT 1", &[], &[])],
            )]),
            ..PrintPanel::default()
        };
        let datas = build_datas(&panel, &inputs, &fetcher).expect("空结果应回退");
        assert_eq!(datas.len(), 1);
        assert_eq!(datas[0].get("code"), Some(&json!("B9")));
        assert!(datas[0].get(PRINT_TABLE_DATAS_NAME).is_none());
    }

    #[test]
    fn should_propagate_dataset_fetch_error() {
        let panel = PrintPanel {
            datasource_list: Some(vec![source(
                "s1",
                vec![dataset("d1", "SELECT 1", &[], &[])],
            )]),
            ..PrintPanel::default()
        };
        let mut fetcher = FakeFetcher::new(HashMap::new());
        fetcher.error = Some("数据库取数失败：连接超时".to_owned());
        let error = build_datas(&panel, &[], &fetcher).expect_err("应返回取数错误");
        assert_eq!(error, "数据库取数失败：连接超时");
    }

    #[test]
    fn should_build_print_request_with_template_bytes_and_no_tool_type() {
        let panel = PrintPanel::default();
        let doc = doc_with(panel, 60, 40);
        let model = PrintDialogModel::new(&doc, true, Vec::new(), None);
        let attribute = build_result(&model.draft);
        let datas = vec![row(&[("code", json!("A1"))])];

        let request = model
            .print_request("测试打印机", attribute.clone(), datas.clone())
            .expect("模板序列化应成功");
        assert_eq!(request.print_service_name.as_deref(), Some("测试打印机"));
        assert_eq!(request.prt_tool_type, None, "不得设置 prtToolType");
        assert_eq!(request.json_data, None, "模板字节走 tempDataByte");
        assert_eq!(request.temp_path, None);
        assert_eq!(request.print_datas.as_ref(), Some(&datas));
        let bytes = request.temp_data_byte.expect("应写入模板字节");
        assert!(!bytes.is_empty());

        let decoded: PrintPanel = serde_json::from_slice(&bytes).expect("模板应为面板 JSON");
        assert_eq!(
            decoded
                .print_attribute
                .as_ref()
                .map(|value| value.print_paper_width),
            Some(attribute.print_paper_width)
        );
        let models = decoded.model_list.expect("模型列表应存在");
        assert_eq!(models[0].classify.as_deref(), Some("paper"));
        assert_eq!(models[0].z_index, 1);
    }

    #[test]
    fn should_validate_fields_in_source_order() {
        let valid = PrintDraft::from_attribute(&PrintAttribute::default());
        assert!(validate(&valid).is_empty(), "默认值应通过校验");

        let mut invalid = valid;
        invalid.paper_width = "abc".to_owned();
        invalid.paper_height = "0".to_owned();
        invalid.copy_num = "2x".to_owned();
        invalid.col_num = "0".to_owned();
        invalid.row_num = "1".to_owned();
        invalid.left_margin = String::new();
        invalid.right_margin = "-1".to_owned();
        assert_eq!(
            validate(&invalid),
            vec![
                VALIDATE_PAPER.to_owned(),
                VALIDATE_COPY.to_owned(),
                VALIDATE_COUNT.to_owned(),
                VALIDATE_MARGIN.to_owned(),
            ]
        );
    }

    #[test]
    fn should_build_result_from_all_fields() {
        let mut draft = PrintDraft::from_attribute(&PrintAttribute::default());
        draft.copy_num = "3".to_owned();
        draft.paper_width = "80".to_owned();
        draft.paper_height = "45".to_owned();
        draft.left_margin = "1".to_owned();
        draft.right_margin = "2".to_owned();
        draft.top_margin = "3".to_owned();
        draft.bottom_margin = "4".to_owned();
        draft.col_num = "2".to_owned();
        draft.row_num = "4".to_owned();
        draft.col_margin = "5".to_owned();
        draft.row_margin = "6".to_owned();
        draft.orientation = "landscape".to_owned();

        assert_eq!(
            build_result(&draft),
            PrintAttribute {
                print_copy_num: Some(3),
                print_paper_width: Some(80.0),
                print_paper_height: Some(45.0),
                print_left_margin: Some(1),
                print_right_margin: Some(2),
                print_top_margin: Some(3),
                print_bottom_margin: Some(4),
                print_paper_col_num: Some(2),
                print_paper_row_num: Some(4),
                print_paper_col_margin: Some(5),
                print_paper_row_margin: Some(6),
                print_orientation: Some("landscape".to_owned()),
            }
        );
    }

    #[test]
    fn should_fill_initial_attribute_from_canvas_without_mutating_panel() {
        let panel = PrintPanel::default();
        let attribute = build_initial_attribute(&panel, 80.0, 45.0);
        assert_eq!(attribute.print_copy_num, Some(1));
        assert_eq!(attribute.print_paper_width, Some(80.0));
        assert_eq!(attribute.print_paper_height, Some(45.0));
        assert_eq!(attribute.print_orientation.as_deref(), Some("p"));
        assert!(panel.print_attribute.is_none(), "不得触碰共享面板");

        let panel = PrintPanel {
            print_attribute: Some(PrintAttribute {
                print_copy_num: Some(3),
                print_paper_height: Some(40.0),
                print_orientation: Some("landscape".to_owned()),
                ..PrintAttribute::default()
            }),
            ..PrintPanel::default()
        };
        let attribute = build_initial_attribute(&panel, 100.0, 70.0);
        assert_eq!(attribute.print_copy_num, Some(3));
        assert_eq!(attribute.print_paper_width, Some(100.0));
        assert_eq!(attribute.print_paper_height, Some(40.0));
        assert_eq!(attribute.print_orientation.as_deref(), Some("landscape"));
        assert_eq!(
            panel
                .print_attribute
                .as_ref()
                .and_then(|attr| attr.print_paper_width),
            None,
            "共享实例保持缺失"
        );
    }

    #[test]
    fn should_format_draft_with_source_defaults() {
        let draft = PrintDraft::from_attribute(&PrintAttribute::default());
        assert_eq!(draft.copy_num, "1");
        assert_eq!(draft.paper_width, "60.0");
        assert_eq!(draft.paper_height, "50.0");
        assert_eq!(draft.left_margin, "0");
        assert_eq!(draft.right_margin, "0");
        assert_eq!(draft.top_margin, "0");
        assert_eq!(draft.bottom_margin, "0");
        assert_eq!(draft.col_num, "1");
        assert_eq!(draft.row_num, "1");
        assert_eq!(draft.col_margin, "0");
        assert_eq!(draft.row_margin, "0");
        assert_eq!(draft.orientation, "p");
        assert_eq!(orientation_index(Some(&draft.orientation)), 0);
    }

    #[test]
    fn should_normalize_orientation_like_source() {
        assert_eq!(normalized_orientation(None), "p");
        assert_eq!(normalized_orientation(Some("   ")), "p");
        assert_eq!(normalized_orientation(Some("portrait")), "portrait");
        assert_eq!(normalized_orientation(Some("p")), "p");
        assert_eq!(orientation_index(None), 0);
        assert_eq!(orientation_index(Some("p")), 0);
        // 源转换器按精确常量匹配，其余（含大写 P / portrait / 0）按横向显示。
        assert_eq!(orientation_index(Some("P")), 1);
        assert_eq!(orientation_index(Some("portrait")), 1);
        assert_eq!(orientation_index(Some("0")), 1);
        assert_eq!(orientation_index(Some("landscape")), 1);
        assert_eq!(orientation_value(0), "p");
        assert_eq!(orientation_value(1), "landscape");

        // 旧值 portrait 显示「横向」，重新选择「横向」时归一为引擎词表 landscape。
        let mut legacy = PrintDraft::from_attribute(&PrintAttribute {
            print_orientation: Some("portrait".to_owned()),
            ..PrintAttribute::default()
        });
        assert_eq!(legacy.orientation, "portrait");
        assert_eq!(orientation_index(Some(&legacy.orientation)), 1);
        assert!(select_orientation(&mut legacy, 1));
        assert_eq!(legacy.orientation, "landscape");
        assert!(!select_orientation(&mut legacy, 1), "相同词表值不重复触发");
        assert!(select_orientation(&mut legacy, 0));
        assert_eq!(legacy.orientation, "p");
    }

    #[test]
    fn should_debounce_300ms_from_last_change() {
        let mut debounce = PrintDebounce::new();
        assert!(!debounce.is_due(0));
        debounce.restart(1_000);
        assert!(!debounce.is_due(1_299));
        assert!(debounce.is_due(1_300));
        assert!(debounce.take_due(1_300));
        assert!(!debounce.take_due(1_301));
        debounce.restart(2_000);
        debounce.cancel();
        assert!(!debounce.is_due(9_999));
        assert!(!debounce.pending());
    }

    #[test]
    fn should_decide_preview_launch_only_after_validation_passes() {
        // 校验失败：只展示错误并结束进度，不进入渲染（源 applySessionAttribute 提前返回）。
        assert_eq!(
            preview_decision(&["纸张宽高必须为大于 0 的数字".to_owned()], true),
            PreviewDecision::ShowErrors
        );
        assert_eq!(preview_decision(&[], false), PreviewDecision::Skip);
        assert_eq!(preview_decision(&[], true), PreviewDecision::Launch);
    }

    #[test]
    fn should_build_sys_params_with_fixed_pages_and_local_clock() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 27)
            .expect("日期合法")
            .and_time(NaiveTime::from_hms_opt(8, 9, 10).expect("时间合法"));
        let params = build_sys_params(now);
        assert_eq!(params.len(), 5);
        assert_eq!(params.get("currentPage").map(String::as_str), Some("1"));
        assert_eq!(params.get("totalPage").map(String::as_str), Some("1"));
        assert_eq!(params.get("Date").map(String::as_str), Some("2026-12-27"));
        assert_eq!(params.get("Time").map(String::as_str), Some("08:09:10"));
        assert_eq!(
            params.get("Datetime").map(String::as_str),
            Some("2026-12-27 08:09:10")
        );

        let env = preview_env(now, 28_800);
        assert_eq!(env.now, now);
        assert_eq!(env.tz_offset_seconds, 28_800);
        assert_eq!(env.sys_params, params);
    }

    #[test]
    fn should_sort_printers_and_select_default_when_present() {
        assert_eq!(
            sort_printer_names(vec!["z".to_owned(), "A".to_owned(), "中".to_owned()]),
            vec!["A".to_owned(), "z".to_owned(), "中".to_owned()]
        );

        let panel = PrintPanel::default();
        let doc = doc_with(panel, 60, 50);
        let names = vec!["Printer-A".to_owned(), "Printer-B".to_owned()];
        let model = PrintDialogModel::new(&doc, true, names.clone(), Some("Printer-B"));
        assert_eq!(model.printer_index, Some(1));
        assert_eq!(model.selected_printer(), Some("Printer-B"));
        assert!(model.commit, "EDIT 会话应回写打印属性");

        let view = PrintDialogModel::new(&doc, false, names, Some("missing"));
        assert_eq!(view.printer_index, None);
        assert!(!view.commit, "VIEW 会话不得回写打印属性");

        let mut model = view;
        model.set_printer_index(-5);
        assert_eq!(model.printer_index, None);
        model.set_printer_index(99);
        assert_eq!(model.printer_index, None);
        model.set_printer_index(0);
        assert_eq!(model.selected_printer(), Some("Printer-A"));
    }

    #[test]
    fn should_apply_attribute_and_keep_last_value_on_invalid() {
        let doc = doc_with(PrintPanel::default(), 60, 50);
        let mut model = PrintDialogModel::new(&doc, true, Vec::new(), None);
        model.draft.paper_width = "88".to_owned();
        let attribute = model.apply_attribute().expect("合法值应应用");
        assert_eq!(attribute.print_paper_width, Some(88.0));
        assert_eq!(
            model
                .panel
                .print_attribute
                .as_ref()
                .and_then(|attr| attr.print_paper_width),
            Some(88.0)
        );

        model.draft.paper_width = "12x".to_owned();
        let errors = model.apply_attribute().expect_err("非法值不应应用");
        assert_eq!(errors, vec![VALIDATE_PAPER.to_owned()]);
        assert_eq!(
            model
                .panel
                .print_attribute
                .as_ref()
                .and_then(|attr| attr.print_paper_width),
            Some(88.0),
            "非法输入保留上次合法会话属性"
        );
    }

    #[test]
    fn should_render_default_paper_preview_at_96dpi() {
        let doc = doc_with(PrintPanel::default(), 60, 50);
        let model = PrintDialogModel::new(&doc, true, Vec::new(), None);
        let fonts = FontRegistry::discover(&FontConfig {
            fonts_dir: unique_font_dir("no-fonts"),
            fonts_default: String::new(),
            fonts_optional: String::new(),
            use_ttf: true,
            system_font_dirs: Vec::new(),
        });
        let env = preview_env(
            NaiveDate::from_ymd_opt(2026, 12, 27)
                .expect("日期合法")
                .and_hms_opt(8, 9, 10)
                .expect("时间合法"),
            0,
        );
        let image = ol_print::preview::render_preview_with_env(
            &model.panel,
            &[],
            &PdfPrintContext::create_default(),
            &fonts,
            true,
            PREVIEW_DPI,
            &env,
        )
        .expect("预览应成功");
        // 60×50mm @ 96dpi 与 render_preview 的像素口径一致：227×189。
        assert_eq!(image.dimensions(), (227, 189));
    }

    // ===== 直调队列：假后端捕获模板批量打印 =====

    /// 无操作 RAW 后端。
    struct FakeRaw;

    impl RawPrinterBackend for FakeRaw {
        /// 不发送任何字节。
        fn send_raw(&self, _printer_name: &str, _data: &[u8]) -> Result<(), AppError> {
            Ok(())
        }
    }

    /// 无操作文档投递后端。
    struct FakeDoc;

    impl DocPrinterBackend for FakeDoc {
        /// 不投递任何文档。
        fn send_document(
            &self,
            _printer: &str,
            _datatype: &str,
            _bytes: &[u8],
        ) -> Result<(), PrintError> {
            Ok(())
        }
    }

    /// 记录位图打印页的假后端。
    #[derive(Default)]
    struct FakeBitmap {
        /// 每次打印的（打印机、份数、页面尺寸）记录。
        records: Mutex<Vec<BitmapRecord>>,
    }

    impl BitmapPrinterBackend for FakeBitmap {
        /// 记录本次打印并返回成功。
        fn print_pages(
            &self,
            printer: &str,
            pages: &[PrintPage],
            copies: u32,
        ) -> Result<(), PrintError> {
            self.records.lock().expect("位图记录锁").push((
                printer.to_owned(),
                copies,
                pages
                    .iter()
                    .map(|page| (page.width_px, page.height_px))
                    .collect(),
            ));
            Ok(())
        }

        /// 固定返回 72 DPI。
        fn printer_dpi(&self, _printer: &str) -> Option<u32> {
            Some(72)
        }
    }

    /// 固定返回一台打印机的目录。
    struct FakeCatalog {
        /// 打印机名称。
        name: String,
    }

    impl PrinterCatalog for FakeCatalog {
        /// 返回固定名称。
        fn list_printer_names(&self) -> Vec<String> {
            vec![self.name.clone()]
        }
    }

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> std::path::PathBuf {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-app-print-dialog-{}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("应可创建临时目录");
        dir
    }

    /// 删除临时目录（Windows 句柄延迟释放，短间隔重试）。
    fn remove_temp_dir(dir: &std::path::Path) {
        for _ in 0..100 {
            if std::fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 构造直调队列服务与假后端记录句柄。
    fn build_queue(
        dir: &std::path::Path,
    ) -> (
        PrintQueueService,
        Arc<PrintTaskManager>,
        Arc<FakeBitmap>,
        Arc<PrintSettings>,
    ) {
        let bitmap = Arc::new(FakeBitmap::default());
        let fonts = Arc::new(FontRegistry::discover(&FontConfig {
            fonts_dir: dir.join("fonts"),
            fonts_default: String::new(),
            fonts_optional: String::new(),
            use_ttf: true,
            system_font_dirs: Vec::new(),
        }));
        let backends = RenderBackends::new(
            Arc::new(FakeRaw),
            Arc::new(FakeDoc),
            Arc::clone(&bitmap) as Arc<dyn BitmapPrinterBackend>,
            Arc::new(UnavailableHtmlRenderer),
            Arc::clone(&fonts),
            None,
        );
        let tasks = Arc::new(PrintTaskManager::new());
        let callback = Arc::new(PrintCallbackExecutor::new());
        let settings = Arc::new(PrintSettings {
            user_dir: dir.to_path_buf(),
            ..PrintSettings::default()
        });
        let queue = PrintQueueService::new(
            backends,
            Arc::clone(&tasks),
            callback,
            Arc::clone(&settings),
            fonts,
            None,
            Arc::new(FakeCatalog {
                name: "Printer-Label".to_owned(),
            }),
        );
        (queue, tasks, bitmap, settings)
    }

    #[test]
    fn should_submit_directly_to_optilabel_queue_and_track_task() {
        let dir = temp_dir();
        let (queue, tasks, bitmap, settings) = build_queue(&dir);
        let doc = doc_with(PrintPanel::default(), 60, 40);
        let model = PrintDialogModel::new(&doc, true, Vec::new(), None);
        let attribute = build_result(&model.draft);
        let datas = vec![row(&[("code", json!("A1"))])];
        let request = model
            .print_request("Printer-Label", attribute, datas)
            .expect("模板序列化应成功");

        let handle = submit_direct(&queue, &tasks, &request).expect("入队应成功");
        let result = handle
            .wait_result(Duration::from_secs(5))
            .expect("任务应完成");
        assert_eq!(result.status, PrintTaskStatus::Success);
        assert_eq!(result.result_msg.as_deref(), Some("打印成功"));
        assert_eq!(
            tasks.query(handle.task_id()).map(|item| item.status),
            Some(PrintTaskStatus::Success),
            "taskId 应已在任务表提交并更新"
        );

        let records = bitmap.records.lock().expect("位图记录锁");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, "Printer-Label");
        assert_eq!(records[0].1, 1);
        assert_eq!(records[0].2.len(), 1);
        drop(records);

        let date_dir = settings.user_dir.join("pdf").join(
            chrono::Local::now()
                .date_naive()
                .format("%Y-%m-%d")
                .to_string(),
        );
        let pdf_files = std::fs::read_dir(&date_dir)
            .expect("应生成 PDF 目录")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pdf"))
            .count();
        assert_eq!(pdf_files, 1, "直调队列应生成模板批次 PDF");

        queue.shutdown(Duration::from_secs(1));
        drop(queue);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_return_printer_missing_error_without_touching_backends() {
        let dir = temp_dir();
        let (queue, tasks, bitmap, _settings) = build_queue(&dir);
        let doc = doc_with(PrintPanel::default(), 60, 40);
        let model = PrintDialogModel::new(&doc, true, Vec::new(), None);
        let request = model
            .print_request("Unknown", build_result(&model.draft), vec![row(&[])])
            .expect("模板序列化应成功");

        let error = submit_direct(&queue, &tasks, &request).expect_err("未知打印机应报错");
        assert_eq!(
            error.message(),
            "打印机服务不存在: Unknown",
            "enqueue_optilabel 的打印机缺失文案"
        );
        assert!(bitmap.records.lock().expect("位图记录锁").is_empty());

        queue.shutdown(Duration::from_secs(1));
        drop(queue);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_keep_unescaped_placeholder_cleanup_out_of_print_request() {
        // 模板字节必须是完整 PrintPanel JSON（含 paper 组件），而不是绘画稿或其他结构。
        let doc = doc_with(PrintPanel::default(), 60, 40);
        let model = PrintDialogModel::new(&doc, true, Vec::new(), None);
        let request = model
            .print_request("Printer-Label", build_result(&model.draft), vec![row(&[])])
            .expect("模板序列化应成功");
        let decoded: PrintPanel =
            serde_json::from_slice(&request.temp_data_byte.expect("应有模板字节"))
                .expect("应为面板 JSON");
        assert_eq!(decoded.paper_width, 60.0);
        assert_eq!(decoded.paper_height, 40.0);
        assert_eq!(
            decoded.model_list.as_ref().map(Vec::len),
            Some(1),
            "空白模板仅含 paper 组件"
        );
        assert_eq!(
            decoded
                .print_attribute
                .as_ref()
                .and_then(|attr| attr.print_paper_width),
            Some(60.0)
        );
    }
}
