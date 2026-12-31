//! 标签模板管理页：列表与详情状态机（VIEW/ADD/COPY/EDIT）、参考图、子表与纯逻辑。
//!
//! 核心逻辑：纯函数负责工具栏可用态、模式切换与深拷贝、基本字段校验、确认弹窗规格、
//! 从图生成入口边界、二维码净化策略解析、可空文本归一、审计占位、参考图来源判定与
//! 待选/清除置脏、规则查看与关联供应商表单标题/候选/校验/内存增删改；[`DetailDraft`]
//! 作为详情表单草稿与界面输入一一对应，保存前转换为待持久化模板实体。
//! 列表查询、按主键回查、模板图落盘、保存、重载与删除均经后台任务执行，所有异步结果
//! 使用进程级递增令牌校验，避免旧结果误投递到新会话或新页面实例。
//!
//! 交互约定：详情页内嵌于 [`LabelTplPage`]，通过 `list-visible`/`detail-visible` 切换；
//! VIEW 只读且可直接进入新增/复制/编辑，非 VIEW 的返回/新增/复制需经离开确认，放弃
//! 需经放弃确认；参考图选择仅暂存 `pending_image`，保存时先落盘再保存模板；模板保存
//! 后总是把净化策略固化为显式布尔覆盖。字段回调先与草稿比较，仅在值变化时置脏，
//! 预填期间不会误置脏。规则子表双击打开纯查看弹窗；关联供应商子表支持勾选取消关联
//! （经确认后仅改内存并置脏）与双击查看/编辑，候选供应商池在弹窗打开时异步加载。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ol_core::error::AppError;
use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::model::{
    OcrLabelSup, OcrLabelTpl, OcrLabelTplListItem, OcrLabelTplRule, OcrLabelTplSup, SYSTEM_ACTOR,
    normalize_empty_text, normalize_trimmed_text,
};
use ol_core::paging::PageResult;
use ol_core::service::ocr_label_sup::OcrLabelSupService;
use ol_core::service::ocr_label_tpl::OcrLabelTplService;
use slint::{
    ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
};

use crate::app::{
    AppWindow, ComboItem as SlintComboItem, LabelTplPageState, TableCell, TableColumn, TableRow,
    TplRuleViewState, TplSupRelState,
};
use crate::combo::{ComboItem, filter_combo_items, sup_combo_item, sup_display};
use crate::dialog::{DialogLayer, MessageSpec};
use crate::nav::PageId;
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::pages::rulegen::{self, RuleGenOpenInput, RuleGenSession};
use crate::shell::{
    close_top_dialog, open_image_preview, open_layer, open_message, with_cached_page,
};
use crate::slint_ids::{from_slint_id, to_slint_id};
use crate::table::{CellAlign, CellKind, PagedTableState, SelectionState, format_enabled};
use crate::toast::ToastKind;

/// 保存成功通知文案。
pub const TPL_SAVED_TOAST: &str = "标签模板保存成功";
/// 详情删除成功通知文案。
pub const TPL_DELETED_TOAST: &str = "已删除标签模板";
/// 模板参考图文件加载失败提示前缀。
pub const TPL_IMAGE_MISSING_WARNING_PREFIX: &str = "模板参考图文件加载失败: ";
/// 列表参考图文件不存在提示前缀。
pub const TPL_LIST_IMAGE_MISSING_PREFIX: &str = "参考图文件不存在: ";
/// 模板图落盘失败提示前缀。
pub const TPL_IMAGE_SAVE_ERROR_PREFIX: &str = "模板图保存失败: ";
/// 图片预览加载失败提示前缀。
pub const TPL_IMAGE_PREVIEW_ERROR_PREFIX: &str = "图片预览加载失败: ";
/// 从图生成无可用参考图时的警告文案。
pub const RULEGEN_NO_IMAGE_WARNING: &str = "请先选择一张标签图片，再从图生成";

/// 列表参考图列下标（不含表格内置勾选列）。
const LIST_IMAGE_COLUMN: usize = 2;
/// 规则子表空态文案。
const RULE_EMPTY_TEXT: &str = "暂无规则，选择图片后点击「从图生成」一键配置";
/// 关联供应商子表空态文案。
const SUP_EMPTY_TEXT: &str = "未关联供应商，点击「关联」添加";
/// 关联供应商弹窗宽度。
const SUP_REL_DIALOG_WIDTH: i32 = 600;
/// 参考图选择对话框过滤扩展名。
const IMAGE_FILTER_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "bmp", "gif"];
/// 详情参考图缩略图最长边（像素）：展示区为 200×140，缩略后避免大图整图常驻与 UI 卡顿。
const DETAIL_THUMBNAIL_MAX_EDGE: u32 = 512;

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 详情视图模式：查看、新增、复制与编辑四态互斥。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailMode {
    /// 查看：字段只读，可新增/复制/编辑/删除/返回。
    View,
    /// 新增：空白表单，主键为 0，保存走插入。
    Add,
    /// 复制：以源模板预填，编码清空、主键归零。
    Copy,
    /// 编辑：直接修改源模板并保留主键。
    Edit,
}

/// 详情工具栏按钮可用态快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolbarState {
    /// 新增按钮是否可用。
    pub add: bool,
    /// 复制按钮是否可用。
    pub copy: bool,
    /// 编辑按钮是否可用。
    pub edit: bool,
    /// 保存按钮是否可用。
    pub save: bool,
    /// 放弃按钮是否可用。
    pub revert: bool,
    /// 删除按钮是否可用。
    pub delete: bool,
    /// 返回按钮是否可用。
    pub back: bool,
    /// 从图生成按钮是否可用。
    pub rulegen: bool,
}

/// 按模式、是否存在持久化源与是否已有参考图计算工具栏可用态。
///
/// 形参 `mode`：当前详情模式；
/// 形参 `has_persisted_source`：是否存在已持久化的源模板（主键大于 0）；
/// 形参 `has_image`：当前是否持有可用参考图。
pub fn toolbar_state(
    mode: DetailMode,
    has_persisted_source: bool,
    has_image: bool,
) -> ToolbarState {
    let is_view = mode == DetailMode::View;
    let persisted = is_view && has_persisted_source;
    ToolbarState {
        add: is_view,
        copy: persisted,
        edit: persisted,
        save: !is_view,
        revert: !is_view,
        delete: persisted,
        back: true,
        rulegen: has_image,
    }
}

/// 构造空白默认模板实体：主键 0、编码与名称为空、默认启用、优先级 0、无子表。
fn default_template() -> OcrLabelTpl {
    OcrLabelTpl {
        id: 0,
        code: String::new(),
        name: String::new(),
        image_path: None,
        priority: 0,
        enabled: true,
        ocr_match_rule: None,
        qrcode_match_rule: None,
        qrcode_content_sanitize: None,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
        rules: Vec::new(),
        sups: Vec::new(),
    }
}

/// 复制单条模板规则：保留业务配置，主键、反向引用与审计列归零。
///
/// 形参 `rule`：源规则。
fn copy_rule(rule: &OcrLabelTplRule) -> OcrLabelTplRule {
    OcrLabelTplRule {
        id: 0,
        template_id: 0,
        target_field: rule.target_field.clone(),
        ocr_expression: rule.ocr_expression.clone(),
        escape_expression: rule.escape_expression.clone(),
        qrcode_expression: rule.qrcode_expression.clone(),
        enabled: rule.enabled,
        remark: rule.remark.clone(),
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 复制单条模板-供应商关联：保留供应商实体与关联配置，主键、反向引用与审计列归零。
///
/// 形参 `link`：源关联记录。
fn copy_sup_link(link: &OcrLabelTplSup) -> OcrLabelTplSup {
    OcrLabelTplSup {
        id: 0,
        template_id: 0,
        sup_id: link.sup_id,
        priority: link.priority,
        identifier: link.identifier.clone(),
        feature_rule: link.feature_rule.clone(),
        sup: link.sup.clone(),
        remark: link.remark.clone(),
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 深拷贝模板用于复制模式：编码清空、主键归零，保留参考图、主规则、净化策略、备注、
/// 优先级、启用与规则/关联配置，并清空子表主键与反向引用。
///
/// 形参 `source`：待复制的源模板。
fn copy_template(source: &OcrLabelTpl) -> OcrLabelTpl {
    OcrLabelTpl {
        id: 0,
        code: String::new(),
        name: source.name.clone(),
        image_path: source.image_path.clone(),
        priority: source.priority,
        enabled: source.enabled,
        ocr_match_rule: source.ocr_match_rule.clone(),
        qrcode_match_rule: source.qrcode_match_rule.clone(),
        qrcode_content_sanitize: source.qrcode_content_sanitize,
        remark: source.remark.clone(),
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
        rules: source.rules.iter().map(copy_rule).collect(),
        sups: source.sups.iter().map(copy_sup_link).collect(),
    }
}

/// 按模式从源实体生成工作模板。
///
/// 形参 `mode`：目标模式；
/// 形参 `source`：源模板，新增为 `None`，查看/编辑/复制提供。
///
/// 查看/编辑克隆源（缺失视为默认）；新增恒为默认实体（忽略源）；复制深拷贝源并清空
/// 编码与主键（缺失视为默认）。
pub fn apply_mode(mode: DetailMode, source: Option<&OcrLabelTpl>) -> OcrLabelTpl {
    match mode {
        DetailMode::View | DetailMode::Edit => source.cloned().unwrap_or_else(default_template),
        DetailMode::Add => default_template(),
        DetailMode::Copy => source.map(copy_template).unwrap_or_else(default_template),
    }
}

/// 校验模板基本字段并按顺序收集错误，通过时返回解析后的优先级整数。
///
/// 形参 `code`：模板编码原始输入；
/// 形参 `name`：模板名称原始输入；
/// 形参 `priority`：优先级原始文本。
///
/// 编码/名称/优先级按 Java 空白语义判空；优先级非空白时按 Java trim 语义裁剪后解析
/// 为 32 位整数，失败仅报「优先级必须为整数」，空值不重复报整数错误。
pub fn validate_basic(code: &str, name: &str, priority: &str) -> Result<i32, Vec<String>> {
    let mut errors = Vec::new();
    if java_is_blank(code) {
        errors.push("编码不能为空".to_owned());
    }
    if java_is_blank(name) {
        errors.push("名称不能为空".to_owned());
    }
    let parsed = if java_is_blank(priority) {
        errors.push("优先级不能为空".to_owned());
        None
    } else {
        match java_trim(priority).parse::<i32>() {
            Ok(value) => Some(value),
            Err(_) => {
                errors.push("优先级必须为整数".to_owned());
                None
            }
        }
    };
    match (errors.is_empty(), parsed) {
        (true, Some(value)) => Ok(value),
        _ => Err(errors),
    }
}

/// 模板基本字段级错误：与编码/名称/优先级一一对应，供详情表单就地提示。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BasicFieldErrors {
    /// 编码错误。
    pub code: String,
    /// 名称错误。
    pub name: String,
    /// 优先级错误。
    pub priority: String,
}

/// 把基本字段校验错误映射为字段级错误（未知错误仅保留在汇总列表）。
///
/// 形参 `errors`：`validate_basic` 返回的错误列表。
pub fn basic_field_errors(errors: &[String]) -> BasicFieldErrors {
    let mut fields = BasicFieldErrors::default();
    for error in errors {
        match error.as_str() {
            "编码不能为空" => fields.code = error.clone(),
            "名称不能为空" => fields.name = error.clone(),
            "优先级不能为空" | "优先级必须为整数" => fields.priority = error.clone(),
            _ => {}
        }
    }
    fields
}

/// 过滤已映射到字段级提示的错误，仅返回需在汇总列表展示的未知错误。
///
/// 形参 `errors`：`validate_basic` 返回的错误列表。
pub fn basic_unmapped_errors(errors: &[String]) -> Vec<String> {
    errors
        .iter()
        .filter(|error| {
            basic_field_errors(std::slice::from_ref(*error)) == BasicFieldErrors::default()
        })
        .cloned()
        .collect()
}

/// 放弃确认弹窗规格：危险确认，「放弃」在左，「取消」在右。
pub fn revert_confirm() -> MessageSpec {
    MessageSpec::danger_confirm(
        "放弃确认",
        "确认放弃当前所有改动?",
        "放弃",
        "放弃后未保存的改动将丢失",
    )
}

/// 离开当前详情前的确认弹窗规格：按是否脏区分提示，动作名拼接在句尾。
///
/// 形参 `dirty`：当前详情是否存在未保存改动；
/// 形参 `action`：即将执行的动作名（如「返回列表」「新增」「复制」）。
pub fn leave_confirm(dirty: bool, action: &str) -> MessageSpec {
    let message = if dirty {
        format!("当前有未保存的改动,确认放弃并{action}?")
    } else {
        format!("确认放弃当前内容并{action}?")
    };
    MessageSpec::danger_confirm("操作确认", message, "继续", "当前未保存的内容将丢失")
}

/// 详情删除确认弹窗规格：正文插值模板名称。
///
/// 形参 `name`：待删除模板名称。
pub fn detail_delete_confirm(name: &str) -> MessageSpec {
    MessageSpec::danger_confirm(
        "删除确认",
        format!("确认删除标签模板「{name}」?关联的规则也会一并删除。"),
        "删除",
        "此操作不可恢复",
    )
}

/// 列表批量删除确认弹窗规格：正文插值待删除数量。
///
/// 形参 `count`：待删除模板数量。
pub fn list_delete_confirm(count: usize) -> MessageSpec {
    MessageSpec::danger_confirm(
        "删除确认",
        format!("确定要删除选中的 {count} 个标签模板吗?"),
        "删除",
        "此操作不可恢复",
    )
}

/// 从图生成入口判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleGenAction {
    /// 无可用参考图，提示警告。
    WarnNoImage,
    /// 有参考图，打开工作台（查看态只读）。
    OpenWorkbench,
}

/// 按是否有图与模式判定「从图生成」入口动作；查看态也允许只读打开工作台。
///
/// 形参 `has_image`：当前是否持有可用参考图；
/// 形参 `_mode`：当前详情模式（保留以表达查看态亦可只读打开）。
pub fn rulegen_action(has_image: bool, _mode: DetailMode) -> RuleGenAction {
    if has_image {
        RuleGenAction::OpenWorkbench
    } else {
        RuleGenAction::WarnNoImage
    }
}

/// 关联供应商弹窗模式：纯查看、编辑已有关系与新增关联三态互斥。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupRelDialogMode {
    /// 主表 VIEW 态双击已有关系：纯只读，不允许切换编辑。
    ViewOnly,
    /// 非 VIEW 态双击已有关系：直接编辑，供应商下拉只读预选。
    Edit,
    /// 点击「关联」新增：供应商可选，其余字段可编辑。
    New,
}

/// 关联供应商弹窗表单状态快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupRelDialogState {
    /// 弹窗标题。
    pub title: &'static str,
    /// 弹窗模式。
    pub mode: SupRelDialogMode,
    /// 查看态是否允许切换到编辑。
    pub edit_allowed: bool,
    /// 供应商下拉是否可选。
    pub supplier_selectable: bool,
}

/// 规则查看弹窗标题。
pub fn rule_view_dialog_title() -> &'static str {
    "查看规则"
}

/// 按主表模式与是否新增计算关联供应商弹窗标题。
///
/// 形参 `mode`：主表详情模式；
/// 形参 `is_new`：是否新增关联。
///
/// 主表查看态恒为「查看关联」；否则新增为「关联供应商」，编辑已有关系为「编辑关联」。
pub fn sup_link_dialog_title(mode: DetailMode, is_new: bool) -> &'static str {
    if mode == DetailMode::View {
        "查看关联"
    } else if is_new {
        "关联供应商"
    } else {
        "编辑关联"
    }
}

/// 计算关联供应商弹窗的候选供应商池。
///
/// 形参 `all`：全部供应商；
/// 形参 `linked`：当前模板已关联记录；
/// 形参 `editing_sup_id`：正在编辑的关联自身供应商主键，从排除集合移除。
///
/// 仅保留启用且未被当前模板关联的供应商；编辑已有关系时把自身从排除集合移除，
/// 使已选供应商仍可出现在候选中；保持 `all` 的原有顺序。
pub fn sup_link_candidates(
    all: &[OcrLabelSup],
    linked: &[OcrLabelTplSup],
    editing_sup_id: Option<i64>,
) -> Vec<OcrLabelSup> {
    let mut excluded: HashSet<i64> = linked.iter().map(|link| link.sup_id).collect();
    if let Some(id) = editing_sup_id {
        excluded.remove(&id);
    }
    all.iter()
        .filter(|sup| sup.enabled && !excluded.contains(&sup.id))
        .cloned()
        .collect()
}

/// 关联供应商弹窗：未选择供应商错误文案。
pub const SUP_REL_SUP_REQUIRED: &str = "请从下拉选择供应商";
/// 关联供应商弹窗：优先级整数格式错误文案。
pub const SUP_REL_PRIORITY_INVALID: &str = "优先级必须为整数";

/// 关联供应商弹窗字段级错误：与可校验字段一一对应，供 FormRow 就地提示。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SupRelFieldErrors {
    /// 供应商选择错误。
    pub supplier: String,
    /// 优先级格式错误。
    pub priority: String,
}

/// 把关联供应商校验错误映射为字段级错误（未知错误仅保留在汇总列表）。
///
/// 形参 `errors`：`sup_rel_validate` 返回的错误列表。
pub fn sup_rel_field_errors(errors: &[String]) -> SupRelFieldErrors {
    let mut fields = SupRelFieldErrors::default();
    for error in errors {
        match error.as_str() {
            SUP_REL_SUP_REQUIRED => fields.supplier = error.clone(),
            SUP_REL_PRIORITY_INVALID => fields.priority = error.clone(),
            _ => {}
        }
    }
    fields
}

/// 过滤已映射到字段级提示的错误，仅返回需在汇总列表展示的未知错误。
///
/// 形参 `errors`：`sup_rel_validate` 返回的错误列表。
pub fn sup_rel_unmapped_errors(errors: &[String]) -> Vec<String> {
    errors
        .iter()
        .filter(|error| {
            sup_rel_field_errors(std::slice::from_ref(*error)) == SupRelFieldErrors::default()
        })
        .cloned()
        .collect()
}

/// 校验关联供应商弹窗表单。
///
/// 形参 `is_new`：是否新增关联；
/// 形参 `selected`：当前选中的供应商；
/// 形参 `editor_text`：供应商编辑器文本（新增时需与选中项展示文案一致）；
/// 形参 `priority_text`：优先级原始文本。
///
/// 新增时选中为空或编辑器文本与 `sup_display(selected)` 不一致报「请从下拉选择供应商」；
/// 优先级非空白时按 Java trim 语义解析 32 位整数，失败报「优先级必须为整数」；
/// 编辑已有关系不校验供应商选择（下拉只读预选）。
pub fn sup_rel_validate(
    is_new: bool,
    selected: Option<&OcrLabelSup>,
    editor_text: &str,
    priority_text: &str,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if is_new && !selected.is_some_and(|sup| sup_display(sup) == editor_text) {
        errors.push(SUP_REL_SUP_REQUIRED.to_owned());
    }
    if !java_is_blank(priority_text) && java_trim(priority_text).parse::<i32>().is_err() {
        errors.push(SUP_REL_PRIORITY_INVALID.to_owned());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 取消关联确认弹窗规格。
///
/// 形参 `count`：待解除关联的供应商数量。
///
/// 普通确认弹窗，标题「取消关联确认」，正文插值数量，按钮「确认」「取消」。
pub fn sup_unlink_confirm(count: usize) -> MessageSpec {
    MessageSpec::confirm(
        "取消关联确认",
        format!("确认解除选中的 {count} 个供应商的关联?保存后才会持久化。"),
    )
}

/// 在内存工作模板中新增或替换一条关联供应商记录。
///
/// 形参 `working`：内存工作模板；
/// 形参 `editing_index`：编辑目标下标；新增为 `None`；
/// 形参 `sup`：关联供应商实体；
/// 形参 `identifier`：标识字段原始输入；
/// 形参 `feature_rule`：特征规则原始输入；
/// 形参 `priority`：解析后的优先级。
///
/// 新增追加记录（保留当前模板主键作为 `template_id`）；编辑替换指定下标记录并保留其
/// 主键、模板引用、备注与审计列。`identifier`/`feature_rule` 经 `normalize_empty_text`
/// 归一（空串转 `None`，非空不 trim）；越界编辑下标不产生修改。
pub fn apply_sup_rel(
    working: &mut OcrLabelTpl,
    editing_index: Option<usize>,
    sup: OcrLabelSup,
    identifier: String,
    feature_rule: String,
    priority: Option<i32>,
) {
    let identifier = normalize_empty_text(&identifier);
    let feature_rule = normalize_empty_text(&feature_rule);
    match editing_index {
        Some(index) => {
            if let Some(existing) = working.sups.get_mut(index) {
                existing.sup_id = sup.id;
                existing.priority = priority;
                existing.identifier = identifier;
                existing.feature_rule = feature_rule;
                existing.sup = Some(sup);
            }
        }
        None => {
            working.sups.push(OcrLabelTplSup {
                id: 0,
                template_id: working.id,
                sup_id: sup.id,
                priority,
                identifier,
                feature_rule,
                sup: Some(sup),
                remark: None,
                created_by: String::new(),
                created_at: String::new(),
                updated_by: String::new(),
                updated_at: String::new(),
            });
        }
    }
}

/// 按选中索引批量移除内存工作模板中的关联记录。
///
/// 形参 `working`：内存工作模板；
/// 形参 `selected_indices`：待移除记录的行下标集合。
///
/// 按行下标（兼容未持久化主键为 0 的记录）保留未选中记录；重复或越界下标忽略。
pub fn remove_linked_sups(working: &mut OcrLabelTpl, selected_indices: &[usize]) {
    let selected: HashSet<usize> = selected_indices.iter().copied().collect();
    let mut index = 0usize;
    working.sups.retain(|_| {
        let keep = !selected.contains(&index);
        index += 1;
        keep
    });
}

/// 按主表模式与关联记录计算关联供应商弹窗表单状态。
///
/// 形参 `mode`：主表详情模式；
/// 形参 `rel`：双击的关联记录；新增弹窗为 `None`。
///
/// 主表 VIEW 态恒为纯查看（`edit_allowed=false`、供应商只读）；非 VIEW 双击已有关系
/// 直接进入编辑（供应商只读禁用、其余字段可编辑）；新增时供应商可选。
pub fn sup_rel_form_state(mode: DetailMode, rel: Option<&OcrLabelTplSup>) -> SupRelDialogState {
    if mode == DetailMode::View {
        return SupRelDialogState {
            title: sup_link_dialog_title(mode, rel.is_none()),
            mode: SupRelDialogMode::ViewOnly,
            edit_allowed: false,
            supplier_selectable: false,
        };
    }
    match rel {
        Some(_) => SupRelDialogState {
            title: sup_link_dialog_title(mode, false),
            mode: SupRelDialogMode::Edit,
            edit_allowed: true,
            supplier_selectable: false,
        },
        None => SupRelDialogState {
            title: sup_link_dialog_title(mode, true),
            mode: SupRelDialogMode::New,
            edit_allowed: true,
            supplier_selectable: true,
        },
    }
}

/// 标签模板详情视图的折叠与帮助状态：两张卡片与三处字段帮助各自独立。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LabelTplDetailState {
    /// 卡片展开状态：0 基本信息、1 模板参考图。
    cards: [bool; 2],
    /// 字段帮助 Popover 状态：0 识别匹配规则、1 二维码匹配规则、2 净化码内容。
    helps: [bool; 3],
}

impl Default for LabelTplDetailState {
    /// 默认两张卡片展开、三处帮助关闭（对齐源 TitledPane 初始状态）。
    fn default() -> Self {
        Self {
            cards: [true, true],
            helps: [false, false, false],
        }
    }
}

impl LabelTplDetailState {
    /// 创建默认状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 切换指定卡片折叠状态；越界下标忽略。
    ///
    /// 形参 `index`：卡片下标（0 基本信息、1 参考图）。
    pub fn toggle_card(&mut self, index: usize) {
        if let Some(expanded) = self.cards.get_mut(index) {
            *expanded = !*expanded;
        }
    }

    /// 设置指定卡片展开状态；越界下标忽略。
    ///
    /// 形参 `index`：卡片下标；
    /// 形参 `expanded`：是否展开。
    pub fn set_card(&mut self, index: usize, expanded: bool) {
        if self.card_expanded(index) != expanded {
            self.toggle_card(index);
        }
    }

    /// 返回指定卡片是否展开；越界下标按展开处理。
    ///
    /// 形参 `index`：卡片下标。
    pub fn card_expanded(&self, index: usize) -> bool {
        self.cards.get(index).copied().unwrap_or(true)
    }

    /// 切换指定帮助 Popover 开关；越界下标忽略。
    ///
    /// 形参 `index`：帮助下标（0 识别匹配规则、1 二维码匹配规则、2 净化码内容）。
    pub fn toggle_help(&mut self, index: usize) {
        if let Some(open) = self.helps.get_mut(index) {
            *open = !*open;
        }
    }

    /// 设置指定帮助 Popover 开关；越界下标忽略。
    ///
    /// 形参 `index`：帮助下标；
    /// 形参 `open`：是否打开。
    pub fn set_help(&mut self, index: usize, open: bool) {
        if let Some(value) = self.helps.get_mut(index) {
            *value = open;
        }
    }

    /// 返回指定帮助 Popover 是否打开；越界下标按关闭处理。
    ///
    /// 形参 `index`：帮助下标。
    pub fn help_open(&self, index: usize) -> bool {
        self.helps.get(index).copied().unwrap_or(false)
    }
}

/// 子表排序状态：稳定列键与方向；`None` 表示保持源顺序。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortOrder {
    /// 列稳定键。
    pub key: String,
    /// 是否升序。
    pub asc: bool,
}

/// 按 JavaFX 默认比较器比较可空值：空值升序在前、降序随整体反转在后。
///
/// 形参 `left`：左侧值；
/// 形参 `right`：右侧值。
fn compare_optional<T: Ord>(left: Option<&T>, right: Option<&T>) -> CmpOrdering {
    match (left, right) {
        (None, None) => CmpOrdering::Equal,
        (None, Some(_)) => CmpOrdering::Less,
        (Some(_), None) => CmpOrdering::Greater,
        (Some(left), Some(right)) => left.cmp(right),
    }
}

/// 按 Java `String.compareTo` 语义比较文本：UTF-16 码元序（非 BMP 字符与代理对一致）。
///
/// 形参 `left`：左侧文本；
/// 形参 `right`：右侧文本。
fn compare_text(left: &str, right: &str) -> CmpOrdering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// 按 JavaFX 字符串比较语义比较可空文本；空值升序在前，非空值按 UTF-16 码元序比较。
///
/// 形参 `left`：左侧文本；
/// 形参 `right`：右侧文本。
fn compare_optional_text(left: Option<&str>, right: Option<&str>) -> CmpOrdering {
    match (left, right) {
        (None, None) => CmpOrdering::Equal,
        (None, Some(_)) => CmpOrdering::Less,
        (Some(_), None) => CmpOrdering::Greater,
        (Some(left), Some(right)) => compare_text(left, right),
    }
}

/// 比较两条规则在指定列键上的值；未知键视为相等（保持源顺序）。
///
/// 形参 `left`：左侧规则；
/// 形参 `right`：右侧规则；
/// 形参 `key`：列稳定键。
fn compare_rule_column(left: &OcrLabelTplRule, right: &OcrLabelTplRule, key: &str) -> CmpOrdering {
    match key {
        "target_field" => compare_text(&left.target_field, &right.target_field),
        "ocr_expression" => compare_optional_text(
            left.ocr_expression.as_deref(),
            right.ocr_expression.as_deref(),
        ),
        "escape_expression" => compare_optional_text(
            left.escape_expression.as_deref(),
            right.escape_expression.as_deref(),
        ),
        "qrcode_expression" => compare_optional_text(
            left.qrcode_expression.as_deref(),
            right.qrcode_expression.as_deref(),
        ),
        "enabled" => left.enabled.cmp(&right.enabled),
        "remark" => compare_optional_text(left.remark.as_deref(), right.remark.as_deref()),
        "created_by" => compare_text(&left.created_by, &right.created_by),
        "created_at" => compare_text(&left.created_at, &right.created_at),
        "updated_by" => compare_text(&left.updated_by, &right.updated_by),
        "updated_at" => compare_text(&left.updated_at, &right.updated_at),
        _ => CmpOrdering::Equal,
    }
}

/// 比较两条关联在指定列键上的值；未知键视为相等（保持源顺序）。
///
/// 形参 `left`：左侧关联；
/// 形参 `right`：右侧关联；
/// 形参 `key`：列稳定键。
fn compare_sup_column(left: &OcrLabelTplSup, right: &OcrLabelTplSup, key: &str) -> CmpOrdering {
    let left_sup = left.sup.as_ref();
    let right_sup = right.sup.as_ref();
    match key {
        "code" => compare_optional_text(
            left_sup.map(|sup| sup.code.as_str()),
            right_sup.map(|sup| sup.code.as_str()),
        ),
        "name" => compare_optional_text(
            left_sup.map(|sup| sup.name.as_str()),
            right_sup.map(|sup| sup.name.as_str()),
        ),
        "identifier" => {
            compare_optional_text(left.identifier.as_deref(), right.identifier.as_deref())
        }
        "feature_rule" => {
            compare_optional_text(left.feature_rule.as_deref(), right.feature_rule.as_deref())
        }
        "priority" => compare_optional(left.priority.as_ref(), right.priority.as_ref()),
        "remark" => compare_optional_text(left.remark.as_deref(), right.remark.as_deref()),
        "created_by" => compare_text(&left.created_by, &right.created_by),
        "created_at" => compare_text(&left.created_at, &right.created_at),
        "updated_by" => compare_text(&left.updated_by, &right.updated_by),
        "updated_at" => compare_text(&left.updated_at, &right.updated_at),
        _ => CmpOrdering::Equal,
    }
}

/// 把源下标按比较器排序：升序直接比较，降序整体反转（空值随之前后移动）。
///
/// 形参 `len`：源行数；
/// 形参 `order`：排序状态；
/// 形参 `compare`：按源下标比较两行的函数。
fn sorted_indices(
    len: usize,
    order: &SortOrder,
    compare: impl Fn(usize, usize) -> CmpOrdering,
) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..len).collect();
    // Rust 的 slice 排序稳定，等值行保持源顺序，与 JavaFX 稳定排序一致。
    indices.sort_by(|&left, &right| {
        let ordering = compare(left, right);
        if order.asc {
            ordering
        } else {
            ordering.reverse()
        }
    });
    indices
}

/// 计算规则子表的展示下标顺序：按列键排序，`None` 保持源顺序。
///
/// 形参 `rules`：规则集合；
/// 形参 `order`：排序状态。
fn sorted_rule_indices(rules: &[OcrLabelTplRule], order: Option<&SortOrder>) -> Vec<usize> {
    match order {
        Some(order) => sorted_indices(rules.len(), order, |left, right| {
            compare_rule_column(&rules[left], &rules[right], &order.key)
        }),
        None => (0..rules.len()).collect(),
    }
}

/// 计算关联供应商子表的展示下标顺序：按列键排序，`None` 保持源顺序。
///
/// 形参 `sups`：关联集合；
/// 形参 `order`：排序状态。
fn sorted_sup_indices(sups: &[OcrLabelTplSup], order: Option<&SortOrder>) -> Vec<usize> {
    match order {
        Some(order) => sorted_indices(sups.len(), order, |left, right| {
            compare_sup_column(&sups[left], &sups[right], &order.key)
        }),
        None => (0..sups.len()).collect(),
    }
}

/// 关联供应商子表表头三态：0 未选、1 部分选中、2 全选。
///
/// 形参 `row_count`：当前子表行数；
/// 形参 `selected`：已勾选源下标集合。
pub fn sup_select_all_state(row_count: usize, selected: &BTreeSet<usize>) -> i32 {
    if row_count == 0 || selected.is_empty() {
        0
    } else if selected.len() == row_count {
        2
    } else {
        1
    }
}

/// 全选/清空关联供应商子表勾选。
///
/// 形参 `selected`：勾选下标集合；
/// 形参 `row_count`：当前子表行数；
/// 形参 `select`：true 全选、false 清空。
pub fn toggle_all_sup_rows(selected: &mut BTreeSet<usize>, row_count: usize, select: bool) {
    selected.clear();
    if select {
        selected.extend(0..row_count);
    }
}

/// 详情表单草稿：与详情页输入控件一一对应，保存时转换为模板实体。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailDraft {
    /// 模板主键；新增与复制为 0，编辑与查看保留源主键。
    pub id: i64,
    /// 模板编码原始输入。
    pub code: String,
    /// 模板名称原始输入。
    pub name: String,
    /// 优先级原始输入文本。
    pub priority: String,
    /// 是否启用。
    pub enabled: bool,
    /// 识别匹配规则（恒只读，原始文本）。
    pub ocr_match_rule: String,
    /// 二维码匹配规则（恒只读，原始文本）。
    pub qrcode_match_rule: String,
    /// 净化码内容开关（保存时固化为显式覆盖）。
    pub qr_sanitize: bool,
    /// 备注原始输入。
    pub remark: String,
    /// 模板参考图已持久化路径。
    pub image_path: Option<String>,
    /// 用户新选但尚未落盘的参考图文件。
    pub pending_image: Option<PathBuf>,
    /// 规则集合。
    pub rules: Vec<OcrLabelTplRule>,
    /// 关联供应商集合。
    pub sups: Vec<OcrLabelTplSup>,
    /// 是否存在未保存改动。
    pub dirty: bool,
}

impl DetailDraft {
    /// 按模式与源实体构造详情草稿。
    ///
    /// 形参 `mode`：详情模式；
    /// 形参 `source`：源模板，新增为 `None`；
    /// 形参 `system_sanitize`：系统配置的净化码内容默认值。
    ///
    /// 净化初值 = 模板覆盖 `qrcode_content_sanitize` 优先、缺失时跟随系统配置；优先级
    /// 取源值字符串；参考图取源路径；待选图片为空；脏标记复位为 `false`。
    pub fn new(mode: DetailMode, source: Option<&OcrLabelTpl>, system_sanitize: bool) -> Self {
        let template = apply_mode(mode, source);
        Self {
            id: template.id,
            code: template.code,
            name: template.name,
            priority: template.priority.to_string(),
            enabled: template.enabled,
            ocr_match_rule: template.ocr_match_rule.unwrap_or_default(),
            qrcode_match_rule: template.qrcode_match_rule.unwrap_or_default(),
            qr_sanitize: template.qrcode_content_sanitize.unwrap_or(system_sanitize),
            remark: template.remark.unwrap_or_default(),
            image_path: template.image_path,
            pending_image: None,
            rules: template.rules,
            sups: template.sups,
            dirty: false,
        }
    }

    /// 标记草稿存在未保存改动。
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// 校验基本字段并转换为待持久化模板实体。
    ///
    /// 基本字段校验失败返回按顺序收集的错误列表（不产出实体）；通过时写回基本字段与
    /// 子表：主规则与规则表达式、关联标识与特征规则、参考图路径经 `normalize_empty_text`
    /// 归一（仅零长度空串转 `None`，不 trim）；备注经 `normalize_trimmed_text` 裁剪；
    /// 净化策略总是写入 `Some(draft.qr_sanitize)`；审计列留空由服务层写入。
    pub fn to_template(&self) -> Result<OcrLabelTpl, Vec<String>> {
        let priority = validate_basic(&self.code, &self.name, &self.priority)?;
        let mut rules = self.rules.clone();
        for rule in &mut rules {
            rule.ocr_expression = rule
                .ocr_expression
                .as_deref()
                .and_then(normalize_empty_text);
            rule.escape_expression = rule
                .escape_expression
                .as_deref()
                .and_then(normalize_empty_text);
            rule.qrcode_expression = rule
                .qrcode_expression
                .as_deref()
                .and_then(normalize_empty_text);
        }
        let mut sups = self.sups.clone();
        for link in &mut sups {
            link.identifier = link.identifier.as_deref().and_then(normalize_empty_text);
            link.feature_rule = link.feature_rule.as_deref().and_then(normalize_empty_text);
        }
        Ok(OcrLabelTpl {
            id: self.id,
            code: self.code.clone(),
            name: self.name.clone(),
            image_path: self.image_path.as_deref().and_then(normalize_empty_text),
            priority,
            enabled: self.enabled,
            ocr_match_rule: normalize_empty_text(&self.ocr_match_rule),
            qrcode_match_rule: normalize_empty_text(&self.qrcode_match_rule),
            qrcode_content_sanitize: Some(self.qr_sanitize),
            remark: normalize_trimmed_text(&self.remark),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
            rules,
            sups,
        })
    }

    /// 返回详情页审计两行四格的「标签, 取值」列表。
    ///
    /// 形参 `source`：源模板（查看/编辑模式提供）；
    /// 形参 `mode`：当前详情模式。
    ///
    /// 查看/编辑返回源的创建人、创建时间、更新人、更新时间；新增/复制四项均返回 `--`，
    /// 源缺失时同样回落 `--`。
    pub fn audit_rows(
        &self,
        source: Option<&OcrLabelTpl>,
        mode: DetailMode,
    ) -> [(String, String); 4] {
        match (mode, source) {
            (DetailMode::View | DetailMode::Edit, Some(source)) => [
                ("创建人".to_owned(), source.created_by.clone()),
                ("创建时间".to_owned(), source.created_at.clone()),
                ("更新人".to_owned(), source.updated_by.clone()),
                ("更新时间".to_owned(), source.updated_at.clone()),
            ],
            _ => [
                ("创建人".to_owned(), "--".to_owned()),
                ("创建时间".to_owned(), "--".to_owned()),
                ("更新人".to_owned(), "--".to_owned()),
                ("更新时间".to_owned(), "--".to_owned()),
            ],
        }
    }
}

/// 参考图展示来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    /// 无可用参考图。
    None,
    /// 尚未落盘的待选文件，界面显示完整路径 Label。
    PendingFile(String),
    /// 已持久化且文件存在，界面显示完整路径 Hyperlink。
    PersistedLink(String),
}

/// 详情参考图缩略图加载状态：按源路径缓存，详情重复重绘不再重复解码大图。
enum ThumbnailState {
    /// 无参考图或已清除。
    Empty,
    /// 正在后台加载的源路径。
    Loading(String),
    /// 已加载完成的源路径与缩略图。
    Ready { key: String, image: Image },
    /// 加载失败的源路径；同一路径不再自动重试，避免重绘反复提示。
    Failed(String),
}

/// 参考图缩略图加载失败时的提示口径。
enum ThumbnailFailure {
    /// 待选图片解码失败：沿用原「图片预览加载失败」提示（带解码错误）。
    Preview,
    /// 已持久化图片缺失或无法解码：沿用原「模板参考图文件加载失败」提示（带路径）。
    Persisted(String),
}

/// 判断当前是否持有可用参考图：待选图片优先，否则持久化路径非空白且文件存在。
///
/// 形参 `pending`：待落盘的参考图路径；
/// 形参 `image_path`：已持久化的参考图路径。
pub fn has_image(pending: Option<&Path>, image_path: Option<&str>) -> bool {
    pending.is_some()
        || image_path.is_some_and(|path| !java_is_blank(path) && Path::new(path).is_file())
}

/// 按待选与持久化路径判定参考图展示来源。
///
/// 形参 `pending`：待落盘的参考图路径；
/// 形参 `image_path`：已持久化的参考图路径。
///
/// 待选文件优先并返回完整路径（对齐源 `showImagePath` 的待选 Label 文案）；否则持久化
/// 路径非空白时返回完整路径链接（文件缺失时仍保留链接供点击定位），其余返回 `None`。
pub fn image_source(pending: Option<&Path>, image_path: Option<&str>) -> ImageSource {
    if let Some(path) = pending {
        return ImageSource::PendingFile(path.display().to_string());
    }
    match image_path {
        Some(path) if !java_is_blank(path) => ImageSource::PersistedLink(path.to_owned()),
        _ => ImageSource::None,
    }
}

/// 当无待选图片且持久化路径非空白但文件缺失时返回加载失败提示，否则返回 `None`。
///
/// 形参 `pending`：待落盘的参考图路径；
/// 形参 `image_path`：已持久化的参考图路径。
pub fn missing_image_warning(pending: Option<&Path>, image_path: Option<&str>) -> Option<String> {
    if pending.is_some() {
        return None;
    }
    match image_path {
        Some(path) if !java_is_blank(path) && !Path::new(path).is_file() => {
            Some(format!("{TPL_IMAGE_MISSING_WARNING_PREFIX}{path}"))
        }
        _ => None,
    }
}

/// 选择参考图：暂存待落盘路径并标记脏。
///
/// 形参 `draft`：详情草稿；
/// 形参 `path`：用户选定的源图片路径。
pub fn select_image(draft: &mut DetailDraft, path: PathBuf) {
    draft.pending_image = Some(path);
    draft.mark_dirty();
}

/// 清除参考图：清空待选与持久化路径并标记脏。
///
/// 形参 `draft`：详情草稿。
pub fn clear_image(draft: &mut DetailDraft) {
    draft.pending_image = None;
    draft.image_path = None;
    draft.mark_dirty();
}

/// 构造单元格模型。
///
/// 形参 `text`：单元格文本；
/// 形参 `kind`：单元格渲染类型。
fn table_cell(text: String, kind: CellKind) -> TableCell {
    TableCell {
        text: text.into(),
        kind: kind.index(),
    }
}

/// 把无符号计数饱和转换为 Slint `int`。
///
/// 形参 `value`：页索引、页大小或总页数等计数。
fn count_to_slint(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// 把校验错误列表转换为 Slint 字符串模型。
///
/// 形参 `errors`：校验错误文本列表。
fn errors_model(errors: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        errors
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}

/// 构造空的错误列表模型。
fn empty_errors() -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(Vec::<SharedString>::new()))
}

/// 删除成功通知文案：`已删除 N 个标签模板`。
///
/// 形参 `count`：已删除数量。
fn list_deleted_toast(count: usize) -> String {
    format!("已删除 {count} 个标签模板")
}

/// 取路径文件名（无文件名时回落完整路径文本）。
///
/// 形参 `path`：参考图路径。
fn image_file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

/// 构造列表参考图单元格：非空白路径显示文件名链接，空白显示空文本。
///
/// 形参 `path`：模板参考图路径。
fn image_cell(path: Option<&str>) -> TableCell {
    match path.filter(|value| !java_is_blank(value)) {
        Some(path) => table_cell(image_file_name(path), CellKind::Link),
        None => table_cell(String::new(), CellKind::Text),
    }
}

/// 构建标签模板列表列定义（不含表格内置勾选列）。
///
/// 列顺序为编码、名称、参考图、规则数、供应商数、启用、备注与四列审计；参考图与两个
/// 计数列不可排序，其余列排序键与仓储白名单一致。最小宽取源 `TableUtils` 像素值
///（字符数 × 15 + 40；启用 90、审计人 110、时间 170），伸展权重取像素宽以复现源
/// “按最小宽比例平铺”的自适应列宽。
fn table_columns() -> Vec<TableColumn> {
    let column = |key: &str,
                  title: &str,
                  min_width: i32,
                  align: CellAlign,
                  kind: CellKind,
                  sortable: bool| TableColumn {
        key: key.into(),
        title: title.into(),
        min_width,
        stretch: min_width,
        align: align.index(),
        kind: kind.index(),
        sortable,
    };
    vec![
        column("code", "编码", 70, CellAlign::Left, CellKind::Text, true),
        column("name", "名称", 100, CellAlign::Left, CellKind::Text, true),
        column(
            "image_path",
            "参考图",
            130,
            CellAlign::Left,
            CellKind::Link,
            false,
        ),
        column("", "规则数", 85, CellAlign::Center, CellKind::Number, false),
        column(
            "",
            "供应商数",
            100,
            CellAlign::Center,
            CellKind::Number,
            false,
        ),
        column(
            "enabled",
            "启用",
            90,
            CellAlign::Center,
            CellKind::Enabled,
            true,
        ),
        column("remark", "备注", 70, CellAlign::Left, CellKind::Text, true),
        column(
            "created_by",
            "创建人",
            110,
            CellAlign::Center,
            CellKind::Text,
            true,
        ),
        column(
            "created_at",
            "创建时间",
            170,
            CellAlign::Center,
            CellKind::DateTime,
            true,
        ),
        column(
            "updated_by",
            "更新人",
            110,
            CellAlign::Center,
            CellKind::Text,
            true,
        ),
        column(
            "updated_at",
            "更新时间",
            170,
            CellAlign::Center,
            CellKind::DateTime,
            true,
        ),
    ]
}

/// 把标签模板列表项转换为表格行模型。
///
/// 形参 `item`：列表项（模板基础字段与规则/供应商计数）；
/// 形参 `selected`：该行是否已勾选。
fn table_row(item: &OcrLabelTplListItem, selected: bool) -> TableRow {
    let tpl = &item.tpl;
    let cells = vec![
        table_cell(tpl.code.clone(), CellKind::Text),
        table_cell(tpl.name.clone(), CellKind::Text),
        image_cell(tpl.image_path.as_deref()),
        table_cell(item.rule_count.to_string(), CellKind::Number),
        table_cell(item.sup_count.to_string(), CellKind::Number),
        table_cell(format_enabled(tpl.enabled).to_owned(), CellKind::Enabled),
        table_cell(tpl.remark.clone().unwrap_or_default(), CellKind::Text),
        table_cell(tpl.created_by.clone(), CellKind::Text),
        table_cell(tpl.created_at.clone(), CellKind::DateTime),
        table_cell(tpl.updated_by.clone(), CellKind::Text),
        table_cell(tpl.updated_at.clone(), CellKind::DateTime),
    ];
    TableRow {
        id: to_slint_id(tpl.id),
        selected,
        cells: ModelRc::new(VecModel::from(cells)),
    }
}

/// 把当前页列表项与勾选集合转换为行模型列表。
///
/// 形参 `items`：当前页列表项；
/// 形参 `table`：分页表格状态（提供当前页勾选行编号）。
fn rows_from_items(items: &[OcrLabelTplListItem], table: &PagedTableState) -> Vec<TableRow> {
    let selected = table.selected_ids();
    items
        .iter()
        .map(|item| table_row(item, selected.contains(&item.tpl.id)))
        .collect()
}

/// 构建规则子表列定义：目标字段、识别提取规则、替换规则、二维码提取规则、启用、备注与审计。
///
/// 列键用于本地排序（源 TableView 列默认允许表头排序）；最小宽取源像素值，伸展权重
/// 取像素宽，复现源按最小宽比例平铺的列宽策略。
fn rule_columns() -> Vec<TableColumn> {
    let column =
        |key: &str, title: &str, min_width: i32, align: CellAlign, kind: CellKind| TableColumn {
            key: key.into(),
            title: title.into(),
            min_width,
            stretch: min_width,
            align: align.index(),
            kind: kind.index(),
            sortable: true,
        };
    vec![
        column(
            "target_field",
            "目标字段",
            220,
            CellAlign::Left,
            CellKind::Text,
        ),
        column(
            "ocr_expression",
            "识别提取规则",
            160,
            CellAlign::Left,
            CellKind::Text,
        ),
        column(
            "escape_expression",
            "替换规则",
            130,
            CellAlign::Left,
            CellKind::Text,
        ),
        column(
            "qrcode_expression",
            "二维码提取规则",
            145,
            CellAlign::Left,
            CellKind::Text,
        ),
        column("enabled", "启用", 90, CellAlign::Center, CellKind::Enabled),
        column("remark", "备注", 70, CellAlign::Left, CellKind::Text),
        column(
            "created_by",
            "创建人",
            110,
            CellAlign::Center,
            CellKind::Text,
        ),
        column(
            "created_at",
            "创建时间",
            170,
            CellAlign::Center,
            CellKind::DateTime,
        ),
        column(
            "updated_by",
            "更新人",
            110,
            CellAlign::Center,
            CellKind::Text,
        ),
        column(
            "updated_at",
            "更新时间",
            170,
            CellAlign::Center,
            CellKind::DateTime,
        ),
    ]
}

/// 把规则集合转换为子表行模型（行编号取源下标，兼容未持久化规则主键为 0）。
///
/// 形参 `rules`：规则集合；
/// 形参 `order`：展示排序状态；行编号始终指向源集合下标，双击/闪烁定位不受排序影响。
fn rule_rows(rules: &[OcrLabelTplRule], order: Option<&SortOrder>) -> Vec<TableRow> {
    sorted_rule_indices(rules, order)
        .into_iter()
        .map(|index| {
            let rule = &rules[index];
            let cells = vec![
                table_cell(rule.target_field.clone(), CellKind::Text),
                table_cell(
                    rule.ocr_expression.clone().unwrap_or_default(),
                    CellKind::Text,
                ),
                table_cell(
                    rule.escape_expression.clone().unwrap_or_default(),
                    CellKind::Text,
                ),
                table_cell(
                    rule.qrcode_expression.clone().unwrap_or_default(),
                    CellKind::Text,
                ),
                table_cell(format_enabled(rule.enabled).to_owned(), CellKind::Enabled),
                table_cell(rule.remark.clone().unwrap_or_default(), CellKind::Text),
                table_cell(rule.created_by.clone(), CellKind::Text),
                table_cell(rule.created_at.clone(), CellKind::DateTime),
                table_cell(rule.updated_by.clone(), CellKind::Text),
                table_cell(rule.updated_at.clone(), CellKind::DateTime),
            ];
            TableRow {
                id: to_slint_id(i64::try_from(index).unwrap_or(i64::MAX)),
                selected: false,
                cells: ModelRc::new(VecModel::from(cells)),
            }
        })
        .collect()
}

/// 构建关联供应商子表列定义：勾选、编码、名称、标识字段、特征规则、优先级、备注与审计。
///
/// 勾选列固定 40px 不参与平铺；其余列键用于本地排序，最小宽取源像素值、伸展权重取
/// 像素宽（与规则子表一致）。
fn sup_columns() -> Vec<TableColumn> {
    let column =
        |key: &str, title: &str, min_width: i32, align: CellAlign, kind: CellKind| TableColumn {
            key: key.into(),
            title: title.into(),
            min_width,
            stretch: min_width,
            align: align.index(),
            kind: kind.index(),
            sortable: true,
        };
    vec![
        // 勾选列为子表固定的复选框列，不参与剩余宽度平铺。
        TableColumn {
            key: "".into(),
            title: "勾选".into(),
            min_width: 40,
            stretch: 0,
            align: CellAlign::Center.index(),
            kind: CellKind::Text.index(),
            sortable: false,
        },
        column("code", "编码", 85, CellAlign::Left, CellKind::Text),
        column("name", "名称", 115, CellAlign::Left, CellKind::Text),
        column(
            "identifier",
            "标识字段",
            100,
            CellAlign::Left,
            CellKind::Text,
        ),
        column(
            "feature_rule",
            "特征规则",
            115,
            CellAlign::Left,
            CellKind::Text,
        ),
        column(
            "priority",
            "优先级",
            70,
            CellAlign::Center,
            CellKind::Number,
        ),
        column("remark", "备注", 70, CellAlign::Left, CellKind::Text),
        column(
            "created_by",
            "创建人",
            110,
            CellAlign::Center,
            CellKind::Text,
        ),
        column(
            "created_at",
            "创建时间",
            170,
            CellAlign::Center,
            CellKind::DateTime,
        ),
        column(
            "updated_by",
            "更新人",
            110,
            CellAlign::Center,
            CellKind::Text,
        ),
        column(
            "updated_at",
            "更新时间",
            170,
            CellAlign::Center,
            CellKind::DateTime,
        ),
    ]
}

/// 把关联供应商集合与勾选下标转换为子表行模型（行编号取源下标，兼容未持久化关联主键为 0）。
///
/// 形参 `sups`：模板-供应商关联集合；
/// 形参 `selected_indices`：已勾选行的源下标集合；
/// 形参 `order`：展示排序状态；行编号始终指向源集合下标。
fn sup_rows(
    sups: &[OcrLabelTplSup],
    selected_indices: &BTreeSet<usize>,
    order: Option<&SortOrder>,
) -> Vec<TableRow> {
    sorted_sup_indices(sups, order)
        .into_iter()
        .map(|index| {
            let link = &sups[index];
            let (code, name) = match link.sup.as_ref() {
                Some(sup) => (sup.code.clone(), sup.name.clone()),
                None => (String::new(), String::new()),
            };
            let priority = match link.priority {
                Some(priority) => table_cell(priority.to_string(), CellKind::Number),
                None => table_cell(String::new(), CellKind::Text),
            };
            let cells = vec![
                // 勾选列由子表组件按行 selected 渲染为复选框，单元格文本保留占位对齐。
                table_cell(String::new(), CellKind::Text),
                table_cell(code, CellKind::Text),
                table_cell(name, CellKind::Text),
                table_cell(link.identifier.clone().unwrap_or_default(), CellKind::Text),
                table_cell(
                    link.feature_rule.clone().unwrap_or_default(),
                    CellKind::Text,
                ),
                priority,
                table_cell(link.remark.clone().unwrap_or_default(), CellKind::Text),
                table_cell(link.created_by.clone(), CellKind::Text),
                table_cell(link.created_at.clone(), CellKind::DateTime),
                table_cell(link.updated_by.clone(), CellKind::Text),
                table_cell(link.updated_at.clone(), CellKind::DateTime),
            ];
            TableRow {
                id: to_slint_id(i64::try_from(index).unwrap_or(i64::MAX)),
                selected: selected_indices.contains(&index),
                cells: ModelRc::new(VecModel::from(cells)),
            }
        })
        .collect()
}

/// 详情会话：当前模式、源模板、草稿、保存态与会话令牌。
struct DetailSession {
    /// 会话令牌：用于丢弃被替换/取消会话的旧保存回调。
    token: u64,
    /// 当前详情模式。
    mode: DetailMode,
    /// 已持久化源模板（查看/编辑/复制的母本）；新增为 `None`。
    source: Option<OcrLabelTpl>,
    /// 详情表单草稿，与界面输入同步。
    draft: DetailDraft,
    /// 关联供应商子表已勾选行下标集合（按行下标标识，兼容未持久化行）。
    selected_sups: BTreeSet<usize>,
    /// 规则子表展示排序；`None` 保持源顺序。
    rule_sort: Option<SortOrder>,
    /// 关联供应商子表展示排序；`None` 保持源顺序。
    sup_sort: Option<SortOrder>,
    /// 是否有保存任务在途。
    saving: bool,
    /// 是否有详情删除任务在途。
    deleting: bool,
}

/// 关联供应商弹窗会话：模式、目标记录位置与候选供应商池。
struct SupRelSession {
    /// 会话令牌：用于丢弃关闭或重开后迟到的供应商候选结果。
    token: u64,
    /// 表单状态快照（标题、模式、可编辑性与供应商可选性）。
    form: SupRelDialogState,
    /// 是否新增关联。
    is_new: bool,
    /// 编辑或查看的关联记录下标；新增为 `None`。
    editing_index: Option<usize>,
    /// 正在编辑的关联自身供应商主键，用于候选池保留自身；新增为 `None`。
    editing_sup_id: Option<i64>,
    /// 当前选中的供应商：新增时由下拉选中回填，编辑/查看时为只读预选。
    selected_sup: Option<OcrLabelSup>,
    /// 全部候选供应商（启用且未关联，编辑时保留自身）。
    candidates: Vec<OcrLabelSup>,
    /// 当前写入下拉的过滤结果，供选中下标回查供应商。
    visible_items: Vec<ComboItem>,
}

/// 保存任务结果：成功重载、模板图落盘失败或保存失败（携带已落盘的新图路径）。
enum SaveTaskOutcome {
    /// 保存并重载成功。
    Saved {
        /// 按主键重载后的完整详情（装箱避免撑大枚举）。
        reloaded: Box<OcrLabelTpl>,
    },
    /// 模板图落盘失败，保存中止。
    ImageFailed {
        /// 服务错误消息。
        message: String,
    },
    /// 模板保存或重载失败；若新图已落盘则携带其路径供草稿复用。
    SaveFailed {
        /// 服务错误消息。
        message: String,
        /// 本次成功落盘的模板图路径。
        stored_image: Option<String>,
    },
}

/// 标签模板管理页控制器：持有分页表格、当前页列表项与详情会话。
pub struct LabelTplPage {
    /// 启动流控制器弱引用，避免控制器与页面缓存形成引用环。
    controller: Weak<StartupController>,
    /// 分页表格状态（页码、页大小、排序、筛选与选中集合）。
    table: RefCell<PagedTableState>,
    /// 当前页列表项，用于勾选变化时重建行模型与链接点击回查路径。
    items: RefCell<Vec<OcrLabelTplListItem>>,
    /// 当前详情会话；显示列表时为 `None`。
    detail: RefCell<Option<DetailSession>>,
    /// 当前关联供应商弹窗会话；未打开时为 `None`。
    sup_session: RefCell<Option<SupRelSession>>,
    /// 详情折叠卡片与字段帮助 Popover 状态。
    detail_state: Cell<LabelTplDetailState>,
    /// 是否已在本次页面实例内触发过首次加载。
    loaded: Cell<bool>,
    /// 列表查询请求令牌，用于丢弃乱序或跨实例的旧结果。
    load_token: Cell<u64>,
    /// 是否已有行操作（查看/编辑/复制）在途，防止重复进入详情。
    row_action_pending: Cell<bool>,
    /// 最近一次行操作请求令牌。
    row_action_token: Cell<u64>,
    /// 从图生成工作台会话；未打开时为 `None`。
    pub rulegen: RefCell<Option<RuleGenSession>>,
    /// 详情参考图缩略图加载状态（按源路径缓存）。
    thumbnail: RefCell<ThumbnailState>,
    /// 当前缩略图请求令牌，用于丢弃迟到或已被替换的结果。
    thumbnail_token: Cell<u64>,
}

impl LabelTplPage {
    /// 发起一次分页查询：在后台线程调用服务，结果回界面线程路由。
    ///
    /// 形参 `controller`：启动流控制器，提供配置服务与后台任务入口。
    fn reload(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let Some(service) = tpl_service(controller) else {
            window.global::<LabelTplPageState>().set_loading(false);
            return;
        };
        let query = self.table.borrow().query();
        let token = next_request_token();
        self.load_token.set(token);
        window.global::<LabelTplPageState>().set_loading(true);
        controller.spawn_task(
            move || service.page(query),
            move |controller, result| deliver_page_result(controller, token, result),
        );
    }

    /// 处理列表查询结果：应用分页状态、必要时自动回退重查，并同步全局模型。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `result`：服务返回的当前页结果或错误。
    fn handle_page_result(
        &self,
        controller: &Rc<StartupController>,
        result: Result<PageResult<OcrLabelTplListItem>, AppError>,
    ) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        match result {
            Ok(page) => {
                let ids: Vec<i64> = page.content.iter().map(|item| item.tpl.id).collect();
                let fallback = self
                    .table
                    .borrow_mut()
                    .apply_result(ids, page.total_elements);
                self.items.replace(page.content);
                if fallback.is_some() {
                    // 当前页已空且非首页：表格状态已回退一页，保持加载态并按新页码重查。
                    self.reload(controller);
                    return;
                }
                window.global::<LabelTplPageState>().set_loading(false);
                self.sync_table(&window);
            }
            Err(error) => {
                window.global::<LabelTplPageState>().set_loading(false);
                self.sync_table(&window);
                controller.toast(ToastKind::Error, error.to_string());
            }
        }
    }

    /// 把分页表格状态与当前页行模型同步到 Slint 全局 `LabelTplPageState`。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `LabelTplPageState` 全局。
    fn sync_table(&self, window: &AppWindow) {
        let global = window.global::<LabelTplPageState>();
        let table = self.table.borrow();
        let items = self.items.borrow();
        let rows = rows_from_items(&items, &table);
        global.set_rows(ModelRc::new(VecModel::from(rows)));
        global.set_total_elements(to_slint_id(table.total_elements()));
        global.set_page_index(count_to_slint(table.page_index()));
        global.set_page_size(count_to_slint(table.page_size()));
        global.set_total_pages(count_to_slint(table.total_pages()));
        global.set_selection_text(table.selection_text().into());
        let selection_state = table.selection_state();
        global.set_select_all_state(selection_state.index());
        global.set_can_delete(selection_state != SelectionState::None);
        match table.sort() {
            Some(sort) => {
                global.set_sort_key(sort.key.clone().into());
                global.set_sort_asc(sort.ascending);
            }
            None => {
                global.set_sort_key("".into());
                global.set_sort_asc(true);
            }
        }
    }

    /// 回到列表视图：结束详情会话、复位详情展示状态并重载列表。
    ///
    /// 形参 `controller`：启动流控制器。
    fn show_list(&self, controller: &Rc<StartupController>) {
        *self.detail.borrow_mut() = None;
        *self.sup_session.borrow_mut() = None;
        if let Some(window) = controller.window.upgrade() {
            let global = window.global::<LabelTplPageState>();
            global.set_list_visible(true);
            global.set_detail_visible(false);
            global.set_busy(false);
            global.set_dirty(false);
            global.set_errors(empty_errors());
            global.set_code_error("".into());
            global.set_name_error("".into());
            global.set_priority_error("".into());
            global.set_has_image(false);
            global.set_image_label("未选择图片".into());
            global.set_image_label_visible(true);
            global.set_image_link("".into());
            global.set_image_link_visible(false);
            global.set_image_thumbnail(Image::default());
            global.set_image_thumbnail_visible(false);
            global.set_image_clear_enabled(false);
            global.set_rulegen_enabled(false);
            global.set_rule_rows(ModelRc::new(VecModel::from(Vec::<TableRow>::new())));
            global.set_sup_rows(ModelRc::new(VecModel::from(Vec::<TableRow>::new())));
            global.set_sup_link_enabled(false);
            global.set_sup_unlink_enabled(false);
            global.set_tab_index(0);
        }
        self.reload(controller);
    }

    /// 以指定模式与源模板进入详情视图，并重置页签到首个 Tab。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `mode`：目标详情模式；
    /// 形参 `source`：源模板（新增为 `None`）。
    fn open_detail(
        &self,
        controller: &Rc<StartupController>,
        mode: DetailMode,
        source: Option<OcrLabelTpl>,
    ) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let system = system_sanitize(controller);
        let draft = DetailDraft::new(mode, source.as_ref(), system);
        *self.detail.borrow_mut() = Some(DetailSession {
            token: next_request_token(),
            mode,
            source,
            draft,
            selected_sups: BTreeSet::new(),
            rule_sort: None,
            sup_sort: None,
            saving: false,
            deleting: false,
        });
        *self.sup_session.borrow_mut() = None;
        window.global::<LabelTplPageState>().set_tab_index(0);
        render_detail(controller, self, &window);
    }
}

impl PageController for LabelTplPage {
    /// 首次激活时写入列定义并加载列表；再次激活复用已加载状态（保留详情编辑会话）。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let global = window.global::<LabelTplPageState>();
        global.set_columns(ModelRc::new(VecModel::from(table_columns())));
        if self.loaded.replace(true) {
            return;
        }
        global.set_list_visible(true);
        global.set_detail_visible(false);
        self.reload(&controller);
    }

    /// 以 `&dyn Any` 暴露自身，供当前页下转型访问。
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 创建标签模板管理页控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<LabelTplPage> {
    Rc::new(LabelTplPage {
        controller: Rc::downgrade(controller),
        table: RefCell::new(PagedTableState::new()),
        items: RefCell::new(Vec::new()),
        detail: RefCell::new(None),
        sup_session: RefCell::new(None),
        detail_state: Cell::new(LabelTplDetailState::new()),
        loaded: Cell::new(false),
        load_token: Cell::new(0),
        row_action_pending: Cell::new(false),
        row_action_token: Cell::new(0),
        rulegen: RefCell::new(None),
        thumbnail: RefCell::new(ThumbnailState::Empty),
        thumbnail_token: Cell::new(0),
    })
}

/// 从详情页内存态构造工作台打开输入；编码以输入框为准，图片暂存文件优先。
impl LabelTplPage {
    /// 从详情页当前内存态构造工作台打开输入（净化策略取草稿下拉当前值）。
    ///
    /// 返回 `None` 表示无详情会话或参考图不可用。
    pub(crate) fn rulegen_open_input(&self) -> Option<RuleGenOpenInput> {
        let detail = self.detail.borrow();
        let session = detail.as_ref()?;
        let input =
            rulegen::open_input_from_draft(&session.draft, session.mode, session.source.as_ref())?;
        Some(input)
    }
}

/// 在页面缓存中访问标签模板页控制器（不要求其为当前页）。
///
/// 形参 `controller`：启动流控制器，提供页面缓存；
/// 形参 `f`：拿到标签模板页控制器后执行的闭包；闭包内不得再借用会话状态。
///
/// 标签模板页属于常驻缓存页，离开页面后异步结果仍经此投递；页面未缓存或类型不匹配时
/// 返回 `None`。
fn with_tpl_page<R>(
    controller: &Rc<StartupController>,
    f: impl FnOnce(&LabelTplPage) -> R,
) -> Option<R> {
    with_cached_page::<LabelTplPage, R>(controller, PageId::OcrLabelTpl, f)
}

/// 判断给定当前页标识是否指向标签模板页。
///
/// 形参 `current_page`：主界面会话的当前页标识。
fn is_tpl_page(current_page: Option<PageId>) -> bool {
    current_page == Some(PageId::OcrLabelTpl)
}

/// 判断标签模板页当前是否为主界面当前页。
///
/// 形参 `controller`：启动流控制器。
fn is_tpl_page_current(controller: &StartupController) -> bool {
    is_tpl_page(controller.shell.borrow().current_page)
}

/// 行操作结果回投：令牌匹配时复位在途标记并返回 `true`，旧令牌忽略。
///
/// 形参 `page`：标签模板页控制器；
/// 形参 `token`：发起行操作时的请求令牌。
fn complete_row_action(page: &LabelTplPage, token: u64) -> bool {
    if page.row_action_token.get() != token {
        return false;
    }
    page.row_action_pending.set(false);
    true
}

/// 保存失败后的会话状态清理：解除保存在途标记，并在新图已落盘时回写路径、清空待选。
///
/// 形参 `session`：当前详情会话；
/// 形参 `stored_image`：本次成功落盘的模板图路径。
fn mark_save_failed(session: &mut DetailSession, stored_image: Option<String>) {
    session.saving = false;
    if let Some(stored) = stored_image {
        session.draft.image_path = Some(stored);
        session.draft.pending_image = None;
    }
}

/// 保存成功后构造查看态会话：按重载详情重建草稿并复位在途标记。
///
/// 形参 `reloaded`：按主键重载后的完整详情；
/// 形参 `system_sanitize`：系统配置的净化码内容默认值。
fn view_session_after_save(reloaded: OcrLabelTpl, system_sanitize: bool) -> DetailSession {
    let draft = DetailDraft::new(DetailMode::View, Some(&reloaded), system_sanitize);
    DetailSession {
        token: next_request_token(),
        mode: DetailMode::View,
        source: Some(reloaded),
        draft,
        selected_sups: BTreeSet::new(),
        rule_sort: None,
        sup_sort: None,
        saving: false,
        deleting: false,
    }
}

/// 取得标签模板服务；配置服务尚未就绪时提示错误通知并返回 `None`。
///
/// 形参 `controller`：启动流控制器。
fn tpl_service(controller: &Rc<StartupController>) -> Option<Arc<OcrLabelTplService>> {
    let service = controller
        .context
        .config_services
        .get()
        .map(|services| Arc::clone(&services.tpl));
    if service.is_none() {
        controller.toast(ToastKind::Error, "配置服务尚未就绪");
    }
    service
}

/// 取得供应商服务；配置服务尚未就绪时提示错误通知并返回 `None`。
///
/// 形参 `controller`：启动流控制器。
fn sup_service(controller: &Rc<StartupController>) -> Option<Arc<OcrLabelSupService>> {
    let service = controller
        .context
        .config_services
        .get()
        .map(|services| Arc::clone(&services.sup));
    if service.is_none() {
        controller.toast(ToastKind::Error, "配置服务尚未就绪");
    }
    service
}

/// 读取系统配置的净化码内容默认值；服务缺失时回落 `false`。
///
/// 形参 `controller`：启动流控制器。
fn system_sanitize(controller: &Rc<StartupController>) -> bool {
    controller
        .context
        .system_config
        .get()
        .is_some_and(|service| service.resolve_qr_content_sanitize(None))
}

/// 读取当前登录用户名作为审计操作人；无会话时回落系统操作人。
///
/// 形参 `controller`：启动流控制器。
fn current_actor(controller: &Rc<StartupController>) -> String {
    controller
        .context
        .session
        .read()
        .ok()
        .and_then(|session| {
            session
                .as_ref()
                .map(|session| session.user.username.clone())
        })
        .unwrap_or_else(|| SYSTEM_ACTOR.to_owned())
}

/// 把分页列表查询结果投递到当前标签模板页实例；令牌不匹配或页面已切换时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起查询时的请求令牌；
/// 形参 `result`：后台查询结果。
fn deliver_page_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<PageResult<OcrLabelTplListItem>, AppError>,
) {
    let _ = with_tpl_page(controller, move |page: &LabelTplPage| {
        // 仅接受最新一次请求的结果，避免连续翻页或重建页面后旧响应覆盖新数据。
        if page.load_token.get() != token {
            return;
        }
        page.handle_page_result(controller, result);
    });
}

/// 把分页或选中状态变化同步到表格全局并检查窗口可用性。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `f`：拿到当前页后执行的状态变更。
fn with_table_page(controller: &Rc<StartupController>, f: impl FnOnce(&LabelTplPage, &AppWindow)) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, move |page: &LabelTplPage| f(page, &window));
}

/// 切换指定行勾选并刷新表格全局。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row_id`：界面回传的行编号。
fn toggle_row(controller: &Rc<StartupController>, row_id: i32) {
    let Some(id) = from_slint_id(row_id) else {
        return;
    };
    with_table_page(controller, move |page, window| {
        page.table.borrow_mut().toggle_row(id);
        page.sync_table(window);
    });
}

/// 切换当前页全选并刷新表格全局。
///
/// 形参 `controller`：启动流控制器。
fn toggle_all(controller: &Rc<StartupController>) {
    with_table_page(controller, |page, window| {
        page.table.borrow_mut().toggle_all();
        page.sync_table(window);
    });
}

/// 点击列头切换排序；排序变化后回到首页重查。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `key`：列排序键。
fn request_sort(controller: &Rc<StartupController>, key: &str) {
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let changed = page.table.borrow_mut().cycle_sort(key);
        if changed {
            page.reload(controller);
        }
    });
}

/// 请求翻页；页码变化后重查。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page_index`：目标页索引（0 起始）。
fn request_page(controller: &Rc<StartupController>, page_index: i32) {
    let Ok(page_index) = u32::try_from(page_index) else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let changed = page.table.borrow_mut().request_page(page_index);
        if changed {
            page.reload(controller);
        }
    });
}

/// 请求修改每页条数；变化后重查。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page_size`：目标每页条数。
fn request_page_size(controller: &Rc<StartupController>, page_size: i32) {
    let Ok(page_size) = u32::try_from(page_size) else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let changed = page.table.borrow_mut().request_page_size(page_size);
        if changed {
            page.reload(controller);
        }
    });
}

/// 按页码输入框文本跳页；跳转成功时重查。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `text`：界面回传的页码原始文本。
fn request_jump(controller: &Rc<StartupController>, text: &str) {
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let changed = page.table.borrow_mut().jump_to_page(text);
        if changed {
            page.reload(controller);
        }
    });
}

/// 在后台按主键回查最新详情，成功后以目标模式打开详情视图。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row_id`：界面回传的行编号；
/// 形参 `mode`：目标详情模式（查看/编辑/复制）。
///
/// 已有详情或行操作在途时忽略重复触发；结果回投前校验请求令牌，页面重建后旧结果不会
/// 误开详情。
fn open_row_action(controller: &Rc<StartupController>, row_id: i32, mode: DetailMode) {
    let Some(id) = from_slint_id(row_id) else {
        return;
    };
    let Some(service) = tpl_service(controller) else {
        return;
    };
    let token = next_request_token();
    let accepted = with_tpl_page(controller, |page: &LabelTplPage| {
        if page.detail.borrow().is_some() || page.row_action_pending.replace(true) {
            return false;
        }
        page.row_action_token.set(token);
        true
    });
    if accepted != Some(true) {
        return;
    }
    controller.spawn_task(
        move || service.find_detail_by_id(id),
        move |controller, result| {
            let deliver = with_tpl_page(controller, |page: &LabelTplPage| {
                complete_row_action(page, token)
            });
            if deliver != Some(true) {
                return;
            }
            match result {
                Ok(source) => {
                    // 仅在用户仍停留在标签模板页时自动进入详情；离页期间复位在途标记后
                    // 丢弃结果，返回列表后可重新触发。
                    if is_tpl_page_current(controller) {
                        let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                            page.open_detail(controller, mode, Some(source));
                        });
                    }
                }
                Err(error) => {
                    controller.toast(ToastKind::Error, error.to_string());
                    // 无论当前页在何处都刷新缓存页列表与 loading 态，返回后即可看到结果。
                    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                        page.reload(controller);
                    });
                }
            }
        },
    );
}

/// 点击列表参考图链接：文件不存在时提示警告，否则打开图片预览。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row_id`：界面回传的行编号；
/// 形参 `column`：界面回传的列下标。
fn click_cell_link(controller: &Rc<StartupController>, row_id: i32, column: i32) {
    let Ok(column_index) = usize::try_from(column) else {
        return;
    };
    if column_index != LIST_IMAGE_COLUMN {
        return;
    }
    let Some(id) = from_slint_id(row_id) else {
        return;
    };
    let path = with_tpl_page(controller, |page: &LabelTplPage| {
        page.items
            .borrow()
            .iter()
            .find(|item| item.tpl.id == id)
            .and_then(|item| item.tpl.image_path.clone())
    })
    .flatten();
    let Some(path) = path else {
        return;
    };
    if java_is_blank(&path) {
        return;
    }
    if !Path::new(&path).is_file() {
        controller.toast(
            ToastKind::Error,
            format!("{TPL_LIST_IMAGE_MISSING_PREFIX}{path}"),
        );
        return;
    }
    open_image_preview(controller, Path::new(&path));
}

/// 弹出列表批量删除确认；确认后在后台批量删除并提示结果。
///
/// 形参 `controller`：启动流控制器。
fn request_delete(controller: &Rc<StartupController>) {
    let Some(ids) = with_tpl_page(controller, |page: &LabelTplPage| {
        page.table.borrow().selected_ids()
    }) else {
        return;
    };
    if ids.is_empty() {
        return;
    }
    let count = ids.len();
    open_message(
        controller,
        list_delete_confirm(count),
        Some(Box::new(move |controller| {
            delete_templates(controller, &ids, count);
        })),
    );
}

/// 执行列表批量删除：成功后清空选中、提示并重载（删空回退由表格状态驱动）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `ids`：待删除的模板主键列表；
/// 形参 `count`：待删除数量（用于成功通知）。
fn delete_templates(controller: &Rc<StartupController>, ids: &[i64], count: usize) {
    let Some(service) = tpl_service(controller) else {
        return;
    };
    let ids = ids.to_vec();
    controller.spawn_task(
        move || service.delete(&ids),
        move |controller, result| match result {
            Ok(()) => {
                controller.toast(ToastKind::Success, list_deleted_toast(count));
                let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                    page.table.borrow_mut().clear_selection();
                    if let Some(window) = controller.window.upgrade() {
                        page.sync_table(&window);
                    }
                    page.reload(controller);
                });
            }
            Err(error) => controller.toast(ToastKind::Error, error.to_string()),
        },
    );
}

/// 离开当前详情的目标动作，用于确认弹窗确认后执行。
#[derive(Clone, Copy)]
enum LeaveIntent {
    /// 返回列表。
    Back,
    /// 切换到新增模式。
    Add,
    /// 切换到复制模式。
    Copy,
}

/// 非查看态切换或返回前的统一确认；查看态直接执行。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `action`：动作名（「返回列表」「新增」「复制」）；
/// 形参 `intent`：确认后执行的动作。
fn run_leave_guard(controller: &Rc<StartupController>, action: &str, intent: LeaveIntent) {
    let info = with_tpl_page(controller, |page: &LabelTplPage| {
        let detail = page.detail.borrow();
        let session = detail.as_ref()?;
        Some((session.mode, session.draft.dirty, session.saving))
    })
    .flatten();
    let Some((mode, dirty, saving)) = info else {
        return;
    };
    if saving {
        return;
    }
    if mode == DetailMode::View {
        execute_leave_intent(controller, intent);
        return;
    }
    open_message(
        controller,
        leave_confirm(dirty, action),
        Some(Box::new(move |controller| {
            execute_leave_intent(controller, intent);
        })),
    );
}

/// 执行离开动作：返回列表、打开新增或无确认应用复制模式。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `intent`：离开动作。
fn execute_leave_intent(controller: &Rc<StartupController>, intent: LeaveIntent) {
    match intent {
        LeaveIntent::Back => {
            let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                page.show_list(controller);
            });
        }
        LeaveIntent::Add => apply_detail_mode(controller, DetailMode::Add, None),
        LeaveIntent::Copy => {
            let source = with_tpl_page(controller, |page: &LabelTplPage| {
                page.detail
                    .borrow()
                    .as_ref()
                    .and_then(|session| session.source.clone())
            })
            .flatten();
            if let Some(source) = source
                && source.id > 0
            {
                apply_detail_mode(controller, DetailMode::Copy, Some(source));
            }
        }
    }
}

/// 在详情内应用新模式与源模板，替换会话并重绘详情（保留当前 Tab）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `mode`：目标模式；
/// 形参 `source`：源模板（新增为 `None`）。
fn apply_detail_mode(
    controller: &Rc<StartupController>,
    mode: DetailMode,
    source: Option<OcrLabelTpl>,
) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let system = system_sanitize(controller);
    let _ = with_tpl_page(controller, move |page: &LabelTplPage| {
        let draft = DetailDraft::new(mode, source.as_ref(), system);
        *page.detail.borrow_mut() = Some(DetailSession {
            token: next_request_token(),
            mode,
            source,
            draft,
            selected_sups: BTreeSet::new(),
            rule_sort: None,
            sup_sort: None,
            saving: false,
            deleting: false,
        });
        *page.sup_session.borrow_mut() = None;
        render_detail(controller, page, &window);
    });
}

/// 详情工具栏「新增」：查看态直接进入新增，非查看态先确认放弃当前内容。
///
/// 形参 `controller`：启动流控制器。
fn detail_add(controller: &Rc<StartupController>) {
    let blocked = with_tpl_page(controller, |page: &LabelTplPage| {
        page.detail
            .borrow()
            .as_ref()
            .is_some_and(|session| session.saving)
    });
    if blocked != Some(false) {
        return;
    }
    run_leave_guard(controller, "新增", LeaveIntent::Add);
}

/// 详情工具栏「复制」：仅查看态且存在持久化源时可用，经离开守卫进入复制模式。
///
/// 形参 `controller`：启动流控制器。
fn detail_copy(controller: &Rc<StartupController>) {
    let eligible = with_tpl_page(controller, |page: &LabelTplPage| {
        let detail = page.detail.borrow();
        let Some(session) = detail.as_ref() else {
            return false;
        };
        session.mode == DetailMode::View
            && !session.saving
            && session.source.as_ref().is_some_and(|source| source.id > 0)
    });
    if eligible != Some(true) {
        return;
    }
    run_leave_guard(controller, "复制", LeaveIntent::Copy);
}

/// 详情工具栏「编辑」：查看态且存在持久化源时切换到编辑模式。
///
/// 形参 `controller`：启动流控制器。
fn detail_edit(controller: &Rc<StartupController>) {
    let source = with_tpl_page(controller, |page: &LabelTplPage| {
        let detail = page.detail.borrow();
        let session = detail.as_ref()?;
        if session.mode != DetailMode::View || session.saving {
            return None;
        }
        let source = session.source.as_ref()?;
        if source.id <= 0 {
            return None;
        }
        Some(source.clone())
    })
    .flatten();
    let Some(source) = source else {
        return;
    };
    apply_detail_mode(controller, DetailMode::Edit, Some(source));
}

/// 详情工具栏「返回」：经离开守卫回到列表并重载。
///
/// 形参 `controller`：启动流控制器。
fn detail_back(controller: &Rc<StartupController>) {
    run_leave_guard(controller, "返回列表", LeaveIntent::Back);
}

/// 详情工具栏「放弃」：确认后新增返回列表，复制/编辑回到查看态源实体。
///
/// 形参 `controller`：启动流控制器。
fn detail_revert(controller: &Rc<StartupController>) {
    let info = with_tpl_page(controller, |page: &LabelTplPage| {
        let detail = page.detail.borrow();
        let session = detail.as_ref()?;
        if session.mode == DetailMode::View || session.saving {
            return None;
        }
        Some((session.mode, session.token))
    })
    .flatten();
    let Some((mode, token)) = info else {
        return;
    };
    open_message(
        controller,
        revert_confirm(),
        Some(Box::new(move |controller| {
            let current = with_tpl_page(controller, |page: &LabelTplPage| {
                let detail = page.detail.borrow();
                let session = detail.as_ref()?;
                if session.token != token {
                    return None;
                }
                Some(session.mode)
            })
            .flatten();
            if current != Some(mode) {
                return;
            }
            match mode {
                DetailMode::Add => {
                    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                        page.show_list(controller);
                    });
                }
                DetailMode::Copy | DetailMode::Edit => {
                    let source = with_tpl_page(controller, |page: &LabelTplPage| {
                        page.detail
                            .borrow()
                            .as_ref()
                            .and_then(|session| session.source.clone())
                    })
                    .flatten();
                    match source {
                        Some(source) => {
                            apply_detail_mode(controller, DetailMode::View, Some(source));
                        }
                        None => {
                            let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                                page.show_list(controller);
                            });
                        }
                    }
                }
                DetailMode::View => {}
            }
        })),
    );
}

/// 详情工具栏「删除」：查看态且存在持久化源时弹出删除确认。
///
/// 形参 `controller`：启动流控制器。
fn detail_delete(controller: &Rc<StartupController>) {
    let info = with_tpl_page(controller, |page: &LabelTplPage| {
        let detail = page.detail.borrow();
        let session = detail.as_ref()?;
        if session.mode != DetailMode::View || session.saving || session.deleting {
            return None;
        }
        let source = session.source.as_ref()?;
        if source.id <= 0 {
            return None;
        }
        Some((session.token, source.id, source.name.clone()))
    })
    .flatten();
    let Some((token, id, name)) = info else {
        return;
    };
    open_message(
        controller,
        detail_delete_confirm(&name),
        Some(Box::new(move |controller| {
            delete_detail_template(controller, token, id);
        })),
    );
}

/// 在后台删除当前详情模板；成功后提示并回到列表，会话已切换时只刷新列表。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起删除时的详情会话令牌；
/// 形参 `id`：待删除模板主键。
///
/// 启动任务前先在会话上置 `deleting` 并重绘禁用删除按钮，防止任务在途重复确认或重复
/// 提示；失败时解除标记并恢复按钮，成功时清空详情并切回列表。
fn delete_detail_template(controller: &Rc<StartupController>, token: u64, id: i64) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let started = with_tpl_page(controller, |page: &LabelTplPage| {
        let marked = {
            let mut detail = page.detail.borrow_mut();
            match detail.as_mut() {
                Some(session) if session.token == token && !session.deleting && !session.saving => {
                    session.deleting = true;
                    true
                }
                _ => false,
            }
        };
        if marked {
            render_detail(controller, page, &window);
        }
        marked
    });
    if started != Some(true) {
        return;
    }
    let Some(service) = tpl_service(controller) else {
        reset_deleting_flag(controller, token);
        return;
    };
    controller.spawn_task(
        move || service.delete(&[id]),
        move |controller, result| match result {
            Ok(()) => {
                controller.toast(ToastKind::Success, TPL_DELETED_TOAST);
                let switched = with_tpl_page(controller, |page: &LabelTplPage| {
                    let matched = {
                        let mut detail = page.detail.borrow_mut();
                        match detail.as_mut() {
                            Some(session) if session.token == token => {
                                *detail = None;
                                true
                            }
                            _ => false,
                        }
                    };
                    if matched {
                        page.show_list(controller);
                    }
                    matched
                });
                if switched != Some(true) {
                    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                        page.reload(controller);
                    });
                }
            }
            Err(error) => {
                controller.toast(ToastKind::Error, error.to_string());
                reset_deleting_flag(controller, token);
            }
        },
    );
}

/// 解除详情会话的删除在途标记并重绘详情（仅会话令牌仍匹配时生效）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起删除时的详情会话令牌。
fn reset_deleting_flag(controller: &Rc<StartupController>, token: u64) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let reset = {
            let mut detail = page.detail.borrow_mut();
            match detail.as_mut() {
                Some(session) if session.token == token => {
                    session.deleting = false;
                    true
                }
                _ => false,
            }
        };
        if reset {
            render_detail(controller, page, &window);
        }
    });
}

/// 详情工具栏「保存」：校验、模板图落盘并在后台保存，成功后重载回到查看态。
///
/// 形参 `controller`：启动流控制器。
///
/// 先从界面同步当前字段到草稿再校验；校验失败把错误写入全局并中止；保存在途时忽略
/// 重复点击；保存期间禁用保存按钮，结束后恢复。
fn detail_save(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let prepared = with_tpl_page(controller, |page: &LabelTplPage| {
        let prepared = {
            let mut detail = page.detail.borrow_mut();
            let session = detail.as_mut()?;
            if session.mode == DetailMode::View || session.saving {
                return None;
            }
            // 以界面当前值为准同步文本字段：输入框双向绑定与回调可能跨帧到达。
            let global = window.global::<LabelTplPageState>();
            session.draft.code = global.get_code().to_string();
            session.draft.name = global.get_name().to_string();
            session.draft.priority = global.get_priority().to_string();
            session.draft.remark = global.get_remark().to_string();
            session.draft.ocr_match_rule = global.get_ocr_match_rule().to_string();
            session.draft.qrcode_match_rule = global.get_qrcode_match_rule().to_string();
            session.draft.enabled = global.get_enabled();
            session.draft.qr_sanitize = global.get_qr_sanitize();
            let template = match session.draft.to_template() {
                Ok(template) => template,
                Err(errors) => {
                    let fields = basic_field_errors(&errors);
                    global.set_code_error(fields.code.into());
                    global.set_name_error(fields.name.into());
                    global.set_priority_error(fields.priority.into());
                    global.set_errors(errors_model(basic_unmapped_errors(&errors)));
                    // 触发滚动序号：Slint 侧把首个错误字段滚入详情可视区。
                    global.set_validation_seq(global.get_validation_seq().wrapping_add(1));
                    return None;
                }
            };
            global.set_code_error("".into());
            global.set_name_error("".into());
            global.set_priority_error("".into());
            global.set_errors(empty_errors());
            session.saving = true;
            let token = session.token;
            let pending = session.draft.pending_image.clone();
            let code = template.code.clone();
            Some((token, template, pending, code))
        };
        if prepared.is_some() {
            // 进入保存在途态：置 busy 使表单控件只读/禁用，并禁用全部详情工具栏按钮。
            let global = window.global::<LabelTplPageState>();
            global.set_busy(true);
            global.set_add_enabled(false);
            global.set_copy_enabled(false);
            global.set_edit_enabled(false);
            global.set_save_enabled(false);
            global.set_revert_enabled(false);
            global.set_delete_enabled(false);
            global.set_back_enabled(false);
            global.set_rulegen_enabled(false);
            global.set_image_clear_enabled(false);
            global.set_sup_link_enabled(false);
            global.set_sup_unlink_enabled(false);
        }
        prepared
    })
    .flatten();
    let Some((token, template, pending, code)) = prepared else {
        return;
    };
    let Some(service) = tpl_service(controller) else {
        finish_save_failure(controller, token, |session| mark_save_failed(session, None));
        return;
    };
    let actor = current_actor(controller);
    controller.spawn_task(
        move || -> Result<SaveTaskOutcome, AppError> {
            let stored_image = match pending {
                Some(path) => match service.store_template_image(&code, &path) {
                    Ok(stored) => Some(stored),
                    Err(error) => {
                        return Ok(SaveTaskOutcome::ImageFailed {
                            message: error.to_string(),
                        });
                    }
                },
                None => None,
            };
            let mut template = template;
            if let Some(stored) = stored_image.as_ref() {
                template.image_path = Some(stored.clone());
            }
            let saved = match service.save(&template, &actor) {
                Ok(saved) => saved,
                Err(error) => {
                    return Ok(SaveTaskOutcome::SaveFailed {
                        message: error.to_string(),
                        stored_image,
                    });
                }
            };
            match service.find_detail_by_id(saved.id) {
                Ok(reloaded) => Ok(SaveTaskOutcome::Saved {
                    reloaded: Box::new(reloaded),
                }),
                Err(error) => Ok(SaveTaskOutcome::SaveFailed {
                    message: error.to_string(),
                    stored_image,
                }),
            }
        },
        move |controller, result| deliver_save_result(controller, token, result),
    );
}

/// 保存失败或中止后清理会话保存态并重绘详情，仅当会话令牌仍匹配时执行。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的会话令牌；
/// 形参 `apply`：在会话上执行的清理/回写操作。
///
/// 返回 `true` 表示令牌匹配且已执行并重绘。
fn finish_save_failure(
    controller: &Rc<StartupController>,
    token: u64,
    apply: impl FnOnce(&mut DetailSession),
) -> bool {
    let Some(window) = controller.window.upgrade() else {
        return false;
    };
    let done = with_tpl_page(controller, |page: &LabelTplPage| {
        let applied = {
            let mut detail = page.detail.borrow_mut();
            match detail.as_mut() {
                Some(session) if session.token == token => {
                    apply(session);
                    true
                }
                _ => false,
            }
        };
        if applied {
            render_detail(controller, page, &window);
        }
        applied
    });
    done == Some(true)
}

/// 投递保存任务结果：成功切换到查看态并重载，失败按类别提示错误。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的会话令牌；
/// 形参 `result`：后台保存任务结果。
fn deliver_save_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<SaveTaskOutcome, AppError>,
) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let system = system_sanitize(controller);
    match result {
        Ok(SaveTaskOutcome::Saved { reloaded }) => {
            let matched = with_tpl_page(controller, move |page: &LabelTplPage| {
                let replaced = {
                    let mut detail = page.detail.borrow_mut();
                    let same = detail
                        .as_ref()
                        .is_some_and(|session| session.token == token);
                    if !same {
                        return false;
                    }
                    *detail = Some(view_session_after_save(*reloaded, system));
                    true
                };
                if replaced {
                    render_detail(controller, page, &window);
                }
                replaced
            });
            if matched == Some(true) {
                controller.toast(ToastKind::Success, TPL_SAVED_TOAST);
            }
        }
        Ok(SaveTaskOutcome::ImageFailed { message }) => {
            if finish_save_failure(controller, token, |session| {
                mark_save_failed(session, None);
            }) {
                controller.toast(
                    ToastKind::Error,
                    format!("{TPL_IMAGE_SAVE_ERROR_PREFIX}{message}"),
                );
            }
        }
        Ok(SaveTaskOutcome::SaveFailed {
            message,
            stored_image,
        }) => {
            if finish_save_failure(controller, token, |session| {
                // 新图已落盘但模板保存失败：回写路径并清空待选，重试时不再重复复制。
                mark_save_failed(session, stored_image);
            }) {
                controller.toast(ToastKind::Error, message);
            }
        }
        Err(error) => {
            if finish_save_failure(controller, token, |session| {
                mark_save_failed(session, None);
            }) {
                controller.toast(ToastKind::Error, error.to_string());
            }
        }
    }
}

/// 选择参考图（仅非查看态且空闲）：经系统文件对话框选图后暂存为待选图片并重绘。
///
/// 形参 `controller`：启动流控制器。
fn choose_image(controller: &Rc<StartupController>) {
    let eligible = with_tpl_page(controller, |page: &LabelTplPage| {
        page.detail
            .borrow()
            .as_ref()
            .is_some_and(|session| session.mode != DetailMode::View && !session.saving)
    });
    if eligible != Some(true) {
        return;
    }
    let Some(path) = rfd::FileDialog::new()
        .add_filter("图片", &IMAGE_FILTER_EXTENSIONS)
        .pick_file()
    else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let accepted = {
            let mut detail = page.detail.borrow_mut();
            match detail.as_mut() {
                Some(session) if session.mode != DetailMode::View && !session.saving => {
                    select_image(&mut session.draft, path);
                    true
                }
                _ => false,
            }
        };
        if accepted && let Some(window) = controller.window.upgrade() {
            render_detail(controller, page, &window);
        }
    });
}

/// 清除参考图（仅非查看态且空闲）：清空持久化与待选路径并重绘。
///
/// 形参 `controller`：启动流控制器。
fn clear_detail_image(controller: &Rc<StartupController>) {
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let accepted = {
            let mut detail = page.detail.borrow_mut();
            match detail.as_mut() {
                Some(session) if session.mode != DetailMode::View && !session.saving => {
                    clear_image(&mut session.draft);
                    true
                }
                _ => false,
            }
        };
        if accepted && let Some(window) = controller.window.upgrade() {
            render_detail(controller, page, &window);
        }
    });
}

/// 点击详情参考图完整路径链接：文件不存在时提示警告，否则打开图片预览。
///
/// 形参 `controller`：启动流控制器。
fn detail_image_link_clicked(controller: &Rc<StartupController>) {
    let path = with_tpl_page(controller, |page: &LabelTplPage| {
        page.detail
            .borrow()
            .as_ref()
            .and_then(|session| session.draft.image_path.clone())
    })
    .flatten();
    let Some(path) = path else {
        return;
    };
    if java_is_blank(&path) {
        return;
    }
    if !Path::new(&path).is_file() {
        controller.toast(
            ToastKind::Error,
            format!("{TPL_LIST_IMAGE_MISSING_PREFIX}{path}"),
        );
        return;
    }
    open_image_preview(controller, Path::new(&path));
}

/// 点击规则 Tab「从图生成」：无图警告提示，有图打开工作台（查看态只读），不修改任何数据。
///
/// 形参 `controller`：启动流控制器。
fn rulegen_clicked(controller: &Rc<StartupController>) {
    let action = with_tpl_page(controller, |page: &LabelTplPage| {
        page.detail.borrow().as_ref().map(|session| {
            let available = has_image(
                session.draft.pending_image.as_deref(),
                session.draft.image_path.as_deref(),
            );
            rulegen_action(available, session.mode)
        })
    })
    .flatten();
    match action {
        Some(RuleGenAction::WarnNoImage) => {
            controller.toast(ToastKind::Warning, RULEGEN_NO_IMAGE_WARNING);
        }
        Some(RuleGenAction::OpenWorkbench) => {
            let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                // 防重入：工作台已打开时忽略重复点击；图片在点击与读取之间失效时同样警告。
                if rulegen::workbench_open(page) {
                    return;
                }
                let Some(input) = page.rulegen_open_input() else {
                    controller.toast(ToastKind::Warning, RULEGEN_NO_IMAGE_WARNING);
                    return;
                };
                rulegen::open(controller, page, input);
            });
        }
        None => {}
    }
}

/// 把工作台确认计划回填详情内存（不落库），并触发引用告警、脏标记与变更行闪烁。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `baseline`：打开工作台时的存量规则基准（字段级覆盖判定基准）；
/// 形参 `plan`：确认计划。
///
/// 返回 `false` 表示详情会话已不存在（工作台面板已失效），调用方不再关闭工作台。
pub(crate) fn rulegen_apply_plan(
    controller: &Rc<StartupController>,
    baseline: &[OcrLabelTplRule],
    plan: &ol_ocr::rulegen::ConfirmPlan,
) -> bool {
    let outcome = with_tpl_page(controller, |page: &LabelTplPage| {
        let mut detail = page.detail.borrow_mut();
        let session = detail.as_mut()?;
        Some(rulegen::apply_plan_to_draft(
            &mut session.draft,
            baseline,
            plan,
        ))
    });
    let Some(Some(outcome)) = outcome else {
        return false;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        if let Some(window) = controller.window.upgrade() {
            // 回填定位使用源下标：复位排序，保证滚动/闪烁/选中行与展示下标一致。
            if let Some(session) = page.detail.borrow_mut().as_mut() {
                session.rule_sort = None;
            }
            render_detail(controller, page, &window);
            let global = window.global::<LabelTplPageState>();
            global.set_tab_index(0);
            global.set_rule_scroll_row(
                outcome
                    .first_changed_index
                    .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX)),
            );
            global.set_rule_scroll_seq(global.get_rule_scroll_seq().wrapping_add(1));
            global.set_rule_flash_row(
                outcome
                    .first_changed_index
                    .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX)),
            );
            global.set_rule_flash_seq(global.get_rule_flash_seq().wrapping_add(1));
            global.set_rule_selected_row(
                outcome
                    .first_changed_index
                    .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX)),
            );
        }
    });
    for warning in &outcome.warnings {
        controller.toast(ToastKind::Warning, warning.clone());
    }
    controller.toast(
        ToastKind::Success,
        rulegen::apply_success_toast(outcome.changed_count),
    );
    true
}

/// 规则/关联供应商 Tab 切换回调：仅接受 0/1 并回写全局页签下标。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：界面回传的页签下标。
fn tab_changed(controller: &Rc<StartupController>, index: i32) {
    if (index == 0 || index == 1)
        && let Some(window) = controller.window.upgrade()
    {
        window.global::<LabelTplPageState>().set_tab_index(index);
    }
}

/// 供输入回调修改详情草稿字段；仅当字段值实际变化时置脏并清除旧校验错误。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `mutate`：修改草稿并返回是否发生变化的闭包。
///
/// 预填期间界面回填触发的回调携带相同值，不会误置脏；查看态或保存在途时拒绝修改，
/// 避免界面禁用前的跨帧回调在保存中静默改写草稿。
fn change_field(controller: &Rc<StartupController>, mutate: impl FnOnce(&mut DetailDraft) -> bool) {
    let changed = with_tpl_page(controller, move |page: &LabelTplPage| {
        let mut detail = page.detail.borrow_mut();
        let Some(session) = detail.as_mut() else {
            return false;
        };
        if session.mode == DetailMode::View || session.saving {
            return false;
        }
        mutate(&mut session.draft)
    });
    if changed == Some(true)
        && let Some(window) = controller.window.upgrade()
    {
        let global = window.global::<LabelTplPageState>();
        global.set_dirty(true);
        global.set_errors(empty_errors());
        global.set_code_error("".into());
        global.set_name_error("".into());
        global.set_priority_error("".into());
    }
}

/// 渲染参考图展示区：按来源写入文件名/完整路径，缩略图经后台解码并按路径缓存。
///
/// 形参 `controller`：启动流控制器（异步加载与错误提示）；
/// 形参 `page`：标签模板页实例（承载缩略图缓存）；
/// 形参 `window`：主窗口实例；
/// 形参 `draft`：详情草稿（提供待选与持久化路径）。
///
/// 持久化路径文件缺失或无法解码时按同一文案提示并回显「未选择图片」；待选图片加载
/// 失败提示图片预览加载失败并保留文件名。缩略图只在首次遇到该路径时解码，详情重绘
/// 直接复用缓存。
fn render_image(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    window: &AppWindow,
    draft: &DetailDraft,
) {
    let global = window.global::<LabelTplPageState>();
    let pending = draft.pending_image.as_deref();
    let image_path = draft.image_path.as_deref();
    global.set_has_image(has_image(pending, image_path));
    if let Some(warning) = missing_image_warning(pending, image_path) {
        controller.toast(ToastKind::Warning, warning);
    }
    match image_source(pending, image_path) {
        ImageSource::None => {
            global.set_image_label("未选择图片".into());
            global.set_image_label_visible(true);
            global.set_image_link("".into());
            global.set_image_link_visible(false);
            clear_detail_thumbnail(page, &global);
        }
        ImageSource::PendingFile(name) => {
            global.set_image_label(name.into());
            global.set_image_label_visible(true);
            global.set_image_link("".into());
            global.set_image_link_visible(false);
            let Some(path) = pending else {
                clear_detail_thumbnail(page, &global);
                return;
            };
            show_detail_thumbnail(
                controller,
                page,
                &global,
                path.to_path_buf(),
                ThumbnailFailure::Preview,
            );
        }
        ImageSource::PersistedLink(path) => {
            global.set_image_label_visible(false);
            global.set_image_link(path.clone().into());
            global.set_image_link_visible(true);
            show_detail_thumbnail(
                controller,
                page,
                &global,
                PathBuf::from(&path),
                ThumbnailFailure::Persisted(path),
            );
        }
    }
}

/// 后台解码模板参考图缩略图：详情展示区只有 200×140，超过最长边上限时等比缩略。
///
/// 形参 `path`：参考图文件路径。
fn decode_detail_thumbnail(path: &Path) -> Result<SharedPixelBuffer<Rgba8Pixel>, AppError> {
    let image = image::open(path).map_err(|error| AppError::internal(error.to_string()))?;
    let image = if image.width().max(image.height()) > DETAIL_THUMBNAIL_MAX_EDGE {
        image.thumbnail(DETAIL_THUMBNAIL_MAX_EDGE, DETAIL_THUMBNAIL_MAX_EDGE)
    } else {
        image
    };
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &rgba.into_raw(),
        width,
        height,
    ))
}

/// 清空详情参考图缩略图并作废在途加载。
///
/// 形参 `page`：标签模板页实例；
/// 形参 `global`：标签模板页 Slint 全局状态。
fn clear_detail_thumbnail(page: &LabelTplPage, global: &LabelTplPageState) {
    page.thumbnail_token.set(next_request_token());
    *page.thumbnail.borrow_mut() = ThumbnailState::Empty;
    global.set_image_thumbnail(Image::default());
    global.set_image_thumbnail_visible(false);
}

/// 展示详情参考图缩略图：命中缓存直接回填，否则后台解码；同一路径只解码一次。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `global`：标签模板页 Slint 全局状态；
/// 形参 `path`：参考图文件路径；
/// 形参 `failure`：加载失败时的提示口径。
fn show_detail_thumbnail(
    controller: &Rc<StartupController>,
    page: &LabelTplPage,
    global: &LabelTplPageState,
    path: PathBuf,
    failure: ThumbnailFailure,
) {
    let key = path.display().to_string();
    {
        let state = page.thumbnail.borrow();
        match &*state {
            ThumbnailState::Ready {
                key: ready_key,
                image,
            } if ready_key == &key => {
                global.set_image_thumbnail(image.clone());
                global.set_image_thumbnail_visible(true);
                return;
            }
            // 正在加载同一路径：等待回调回填。
            ThumbnailState::Loading(loading) if loading == &key => return,
            // 同一路径已失败：保持空缩略图，避免详情重绘反复解码与重复提示。
            ThumbnailState::Failed(failed) if failed == &key => {
                global.set_image_thumbnail(Image::default());
                global.set_image_thumbnail_visible(false);
                return;
            }
            _ => {}
        }
    }
    let token = next_request_token();
    page.thumbnail_token.set(token);
    *page.thumbnail.borrow_mut() = ThumbnailState::Loading(key.clone());
    // 新图加载完成前不复用上一张缩略图，避免详情切换时短暂串图。
    global.set_image_thumbnail(Image::default());
    global.set_image_thumbnail_visible(false);
    controller.spawn_task(
        move || decode_detail_thumbnail(&path),
        move |controller, result| {
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            let applied = with_tpl_page(controller, |page: &LabelTplPage| {
                page.thumbnail_token.get() == token
                    && matches!(
                        &*page.thumbnail.borrow(),
                        ThumbnailState::Loading(loading) if loading == &key
                    )
            });
            if applied != Some(true) {
                return;
            }
            let global = window.global::<LabelTplPageState>();
            match result {
                Ok(buffer) => {
                    let image = Image::from_rgba8(buffer);
                    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                        if page.thumbnail_token.get() == token {
                            *page.thumbnail.borrow_mut() = ThumbnailState::Ready {
                                key: key.clone(),
                                image: image.clone(),
                            };
                        }
                    });
                    global.set_image_thumbnail(image);
                    global.set_image_thumbnail_visible(true);
                }
                Err(error) => {
                    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                        if page.thumbnail_token.get() == token {
                            *page.thumbnail.borrow_mut() = ThumbnailState::Failed(key.clone());
                        }
                    });
                    global.set_image_thumbnail(Image::default());
                    global.set_image_thumbnail_visible(false);
                    match failure {
                        ThumbnailFailure::Preview => controller.toast(
                            ToastKind::Error,
                            format!("{TPL_IMAGE_PREVIEW_ERROR_PREFIX}{error}"),
                        ),
                        ThumbnailFailure::Persisted(path) => controller.toast(
                            ToastKind::Warning,
                            format!("{TPL_IMAGE_MISSING_WARNING_PREFIX}{path}"),
                        ),
                    }
                }
            }
        },
    );
}

/// 把下拉选项列表转换为 Slint 模型。
///
/// 形参 `items`：下拉选项列表。
fn combo_items_model(items: Vec<ComboItem>) -> ModelRc<SlintComboItem> {
    ModelRc::new(VecModel::from(
        items
            .into_iter()
            .map(|item| SlintComboItem {
                value: item.value.into(),
                label: item.label.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// 构造空的下拉选项模型。
fn empty_combo_items() -> ModelRc<SlintComboItem> {
    ModelRc::new(VecModel::from(Vec::<SlintComboItem>::new()))
}

/// 把候选供应商池转换为下拉选项（值为编码、标签为 `名称 (编码)`）。
///
/// 形参 `candidates`：候选供应商列表。
fn sup_combo_items(candidates: &[OcrLabelSup]) -> Vec<ComboItem> {
    candidates.iter().map(sup_combo_item).collect()
}

/// 按搜索关键字过滤供应商下拉选项，返回保序的匹配子集。
///
/// 形参 `items`：全部候选下拉项；
/// 形参 `query`：搜索关键字；为空时返回全部。
fn filter_sup_combo_items(items: &[ComboItem], query: &str) -> Vec<ComboItem> {
    filter_combo_items(items, query)
        .into_iter()
        .filter_map(|index| items.get(index).cloned())
        .collect()
}

/// 取得关联记录的供应商实体；关联查询未填充时以主键构造空壳实体兜底。
///
/// 形参 `rel`：模板-供应商关联记录。
fn relation_sup(rel: &OcrLabelTplSup) -> OcrLabelSup {
    rel.sup.clone().unwrap_or_else(|| OcrLabelSup {
        id: rel.sup_id,
        code: String::new(),
        name: String::new(),
        enabled: true,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    })
}

/// 以详情草稿子表构造最小内存工作模板，供关联增删纯函数复用。
///
/// 形参 `draft`：详情草稿（提供模板主键与关联集合）。
fn working_template_for_sups(draft: &DetailDraft) -> OcrLabelTpl {
    let mut working = default_template();
    working.id = draft.id;
    working.sups.clone_from(&draft.sups);
    working
}

/// 把详情会话的关联供应商子表行、按钮可用态与脏标记同步到 `LabelTplPageState`。
///
/// 形参 `window`：主窗口实例；
/// 形参 `session`：当前详情会话。
fn sync_sup_table_global(window: &AppWindow, session: &DetailSession) {
    let global = window.global::<LabelTplPageState>();
    let view_mode = session.mode == DetailMode::View;
    let busy = session.saving;
    global.set_sup_rows(ModelRc::new(VecModel::from(sup_rows(
        &session.draft.sups,
        &session.selected_sups,
        session.sup_sort.as_ref(),
    ))));
    global.set_sup_select_all_state(sup_select_all_state(
        session.draft.sups.len(),
        &session.selected_sups,
    ));
    match session.sup_sort.as_ref() {
        Some(sort) => {
            global.set_sup_sort_key(sort.key.clone().into());
            global.set_sup_sort_asc(sort.asc);
        }
        None => {
            global.set_sup_sort_key("".into());
            global.set_sup_sort_asc(true);
        }
    }
    global.set_sup_link_enabled(!view_mode && !busy);
    global.set_sup_unlink_enabled(!view_mode && !busy && !session.selected_sups.is_empty());
    global.set_dirty(session.draft.dirty);
}

/// 把详情会话的字段、审计、工具栏、子表行与参考图状态渲染到 `LabelTplPageState`。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：标签模板页实例；
/// 形参 `window`：主窗口实例。
fn render_detail(controller: &Rc<StartupController>, page: &LabelTplPage, window: &AppWindow) {
    let detail = page.detail.borrow();
    let Some(session) = detail.as_ref() else {
        return;
    };
    let global = window.global::<LabelTplPageState>();
    let mode = session.mode;
    let draft = &session.draft;
    let view_mode = mode == DetailMode::View;
    let busy = session.saving;
    global.set_list_visible(false);
    global.set_detail_visible(true);
    global.set_view_mode(view_mode);
    global.set_busy(busy);
    global.set_copy_mode(mode == DetailMode::Copy);
    global.set_code(draft.code.clone().into());
    global.set_name(draft.name.clone().into());
    global.set_priority(draft.priority.clone().into());
    global.set_enabled(draft.enabled);
    global.set_ocr_match_rule(draft.ocr_match_rule.clone().into());
    global.set_qrcode_match_rule(draft.qrcode_match_rule.clone().into());
    global.set_qr_sanitize(draft.qr_sanitize);
    global.set_remark(draft.remark.clone().into());
    global.set_errors(empty_errors());
    global.set_code_error("".into());
    global.set_name_error("".into());
    global.set_priority_error("".into());
    let audit = draft.audit_rows(session.source.as_ref(), mode);
    global.set_audit_created_by(audit[0].1.clone().into());
    global.set_audit_created_at(audit[1].1.clone().into());
    global.set_audit_updated_by(audit[2].1.clone().into());
    global.set_audit_updated_at(audit[3].1.clone().into());
    global.set_dirty(draft.dirty);
    global.set_rule_columns(ModelRc::new(VecModel::from(rule_columns())));
    global.set_rule_rows(ModelRc::new(VecModel::from(rule_rows(
        &draft.rules,
        session.rule_sort.as_ref(),
    ))));
    match session.rule_sort.as_ref() {
        Some(sort) => {
            global.set_rule_sort_key(sort.key.clone().into());
            global.set_rule_sort_asc(sort.asc);
        }
        None => {
            global.set_rule_sort_key("".into());
            global.set_rule_sort_asc(true);
        }
    }
    // 折叠/帮助状态由页面实例持有：详情重建（保存/模式切换）保持用户当前展开状态。
    let detail_state = page.detail_state.get();
    global.set_basic_card_expanded(detail_state.card_expanded(0));
    global.set_image_card_expanded(detail_state.card_expanded(1));
    global.set_help_match_open(detail_state.help_open(0));
    global.set_help_qrcode_open(detail_state.help_open(1));
    global.set_help_sanitize_open(detail_state.help_open(2));
    global.set_rule_empty_text(RULE_EMPTY_TEXT.into());
    // 详情重建时复位上一会话的回填滚动/闪烁目标，避免旧行号在新模板上重放。
    global.set_rule_flash_row(-1);
    global.set_rule_flash_seq(0);
    global.set_rule_scroll_row(-1);
    global.set_rule_scroll_seq(0);
    global.set_rule_selected_row(-1);
    global.set_sup_columns(ModelRc::new(VecModel::from(sup_columns())));
    global.set_sup_empty_text(SUP_EMPTY_TEXT.into());
    sync_sup_table_global(window, session);

    render_image(controller, page, window, draft);

    let has_persisted_source = session.source.as_ref().is_some_and(|source| source.id > 0);
    let has_available_image =
        has_image(draft.pending_image.as_deref(), draft.image_path.as_deref());
    let toolbar = toolbar_state(mode, has_persisted_source, has_available_image);
    global.set_add_enabled(toolbar.add && !busy);
    global.set_copy_enabled(toolbar.copy && !busy);
    global.set_edit_enabled(toolbar.edit && !busy);
    global.set_save_enabled(toolbar.save && !busy);
    global.set_revert_enabled(toolbar.revert && !busy);
    global.set_delete_enabled(toolbar.delete && !busy && !session.deleting);
    global.set_back_enabled(toolbar.back && !busy);
    global.set_rulegen_enabled(toolbar.rulegen && !busy);
    let can_clear = !view_mode
        && !busy
        && (draft.pending_image.is_some()
            || draft
                .image_path
                .as_deref()
                .is_some_and(|path| !java_is_blank(path)));
    global.set_image_clear_enabled(can_clear);
}

/// 规则子表双击行：把规则快照写入 `TplRuleViewState` 并打开纯查看弹窗。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row_id`：界面回传的行编号（规则下标）。
///
/// 弹窗已打开或下标无效时忽略；`None` 表达式与备注按空串展示。
fn rule_row_activated(controller: &Rc<StartupController>, row_id: i32) {
    let Some(index) = usize::try_from(row_id).ok() else {
        return;
    };
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let rule = with_tpl_page(controller, |page: &LabelTplPage| {
        let detail = page.detail.borrow();
        detail.as_ref()?.draft.rules.get(index).cloned()
    })
    .flatten();
    let Some(rule) = rule else {
        return;
    };
    if controller
        .dialogs
        .borrow()
        .stack
        .contains(DialogLayer::TplRuleView)
    {
        return;
    }
    let global = window.global::<TplRuleViewState>();
    global.set_visible(true);
    global.set_title(rule_view_dialog_title().into());
    global.set_target_field(rule.target_field.into());
    global.set_ocr_expression(rule.ocr_expression.unwrap_or_default().into());
    global.set_escape_expression(rule.escape_expression.unwrap_or_default().into());
    global.set_qrcode_expression(rule.qrcode_expression.unwrap_or_default().into());
    global.set_enabled(rule.enabled);
    global.set_remark(rule.remark.unwrap_or_default().into());
    global.set_audit_created_by(rule.created_by.into());
    global.set_audit_created_at(rule.created_at.into());
    global.set_audit_updated_by(rule.updated_by.into());
    global.set_audit_updated_at(rule.updated_at.into());
    open_layer(controller, DialogLayer::TplRuleView);
}

/// 关闭规则查看弹窗：隐藏全局状态并弹出顶层弹窗。
///
/// 形参 `controller`：启动流控制器。
fn rule_view_close(controller: &Rc<StartupController>) {
    if let Some(window) = controller.window.upgrade() {
        window.global::<TplRuleViewState>().set_visible(false);
    }
    close_top_dialog(controller);
}

/// 打开关联供应商弹窗：`target` 为空表示新增，否则查看/编辑指定关联记录。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `target`：双击的关联记录下标；新增为 `None`。
///
/// 立即写入弹窗全局并压入弹窗栈，同时在后台调用 `find_enabled` 加载候选供应商池；
/// 结果经会话令牌校验后回填下拉选项，避免关闭/重开后旧结果误投递。
fn open_sup_rel_dialog(controller: &Rc<StartupController>, target: Option<usize>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let Some(service) = sup_service(controller) else {
        return;
    };
    let opened = with_tpl_page(controller, |page: &LabelTplPage| {
        if page.sup_session.borrow().is_some()
            || controller
                .dialogs
                .borrow()
                .stack
                .contains(DialogLayer::TplSupRel)
        {
            return None;
        }
        let (form, rel) = {
            let detail = page.detail.borrow();
            let session = detail.as_ref()?;
            if session.saving {
                return None;
            }
            match target {
                None => {
                    if session.mode == DetailMode::View {
                        return None;
                    }
                    (sup_rel_form_state(session.mode, None), None)
                }
                Some(index) => {
                    let rel = session.draft.sups.get(index)?.clone();
                    let form = sup_rel_form_state(session.mode, Some(&rel));
                    (form, Some(rel))
                }
            }
        };
        let current_sup = rel.as_ref().map(relation_sup);
        let editing_sup_id = current_sup.as_ref().map(|sup| sup.id);
        let token = next_request_token();
        let global = window.global::<TplSupRelState>();
        global.set_visible(true);
        global.set_title(form.title.into());
        global.set_width(SUP_REL_DIALOG_WIDTH);
        global.set_view_mode(form.mode == SupRelDialogMode::ViewOnly);
        global.set_edit_allowed(form.edit_allowed);
        global.set_supplier_selectable(form.supplier_selectable);
        global.set_sup_items(empty_combo_items());
        global.set_sup_editor_text(
            current_sup
                .as_ref()
                .map(sup_display)
                .unwrap_or_default()
                .into(),
        );
        global.set_sup_selected_value(
            current_sup
                .as_ref()
                .map(|sup| sup.code.clone())
                .unwrap_or_default()
                .into(),
        );
        let (identifier, feature_rule, priority) = match rel.as_ref() {
            Some(rel) => (
                rel.identifier.clone().unwrap_or_default(),
                rel.feature_rule.clone().unwrap_or_default(),
                rel.priority
                    .map(|value| value.to_string())
                    .unwrap_or_default(),
            ),
            None => (String::new(), String::new(), String::new()),
        };
        global.set_identifier(identifier.into());
        global.set_feature_rule(feature_rule.into());
        global.set_priority(priority.into());
        match rel.as_ref() {
            Some(rel) => {
                global.set_audit_created_by(rel.created_by.clone().into());
                global.set_audit_created_at(rel.created_at.clone().into());
                global.set_audit_updated_by(rel.updated_by.clone().into());
                global.set_audit_updated_at(rel.updated_at.clone().into());
            }
            None => {
                global.set_audit_created_by("".into());
                global.set_audit_created_at("".into());
                global.set_audit_updated_by("".into());
                global.set_audit_updated_at("".into());
            }
        }
        global.set_errors(empty_errors());
        global.set_supplier_error("".into());
        global.set_priority_error("".into());
        *page.sup_session.borrow_mut() = Some(SupRelSession {
            token,
            form,
            is_new: rel.is_none(),
            editing_index: target,
            editing_sup_id,
            selected_sup: current_sup,
            candidates: Vec::new(),
            visible_items: Vec::new(),
        });
        open_layer(controller, DialogLayer::TplSupRel);
        Some(token)
    })
    .flatten();
    if let Some(token) = opened {
        controller.spawn_task(
            move || service.find_enabled(),
            move |controller, result| deliver_sup_candidates(controller, token, result),
        );
    }
}

/// 投递启用供应商查询结果：按令牌回填弹窗候选池。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：打开弹窗时的会话令牌；
/// 形参 `result`：后台查询结果。
///
/// 候选池基于当前草稿关联集合与编辑目标重新计算，保证弹窗打开期间新增的关联不被重复
/// 列出；弹窗已关闭或已重开时丢弃过期结果。
fn deliver_sup_candidates(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<Vec<OcrLabelSup>, AppError>,
) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    match result {
        Ok(all) => {
            let _ = with_tpl_page(controller, |page: &LabelTplPage| {
                let items = {
                    let mut sup_slot = page.sup_session.borrow_mut();
                    let Some(session) = sup_slot.as_mut() else {
                        return;
                    };
                    if session.token != token {
                        return;
                    }
                    let detail = page.detail.borrow();
                    let Some(detail_session) = detail.as_ref() else {
                        return;
                    };
                    let candidates = sup_link_candidates(
                        &all,
                        &detail_session.draft.sups,
                        session.editing_sup_id,
                    );
                    let items = sup_combo_items(&candidates);
                    session.candidates = candidates;
                    session.visible_items.clone_from(&items);
                    items
                };
                window
                    .global::<TplSupRelState>()
                    .set_sup_items(combo_items_model(items));
            });
        }
        Err(error) => {
            let active = with_tpl_page(controller, |page: &LabelTplPage| {
                page.sup_session
                    .borrow()
                    .as_ref()
                    .is_some_and(|session| session.token == token)
            });
            if active == Some(true) {
                controller.toast(ToastKind::Error, error.to_string());
            }
        }
    }
}

/// 供应商搜索文本变化：按关键字过滤候选并刷新下拉，保留当前选中供应商以检测手改。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `query`：编辑器当前文本。
fn sup_query_changed(controller: &Rc<StartupController>, query: &str) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let query = query.to_owned();
    let _ = with_tpl_page(controller, move |page: &LabelTplPage| {
        let items = {
            let mut sup_slot = page.sup_session.borrow_mut();
            let Some(session) = sup_slot.as_mut() else {
                return;
            };
            let all = sup_combo_items(&session.candidates);
            let filtered = filter_sup_combo_items(&all, &query);
            session.visible_items.clone_from(&filtered);
            filtered
        };
        let global = window.global::<TplSupRelState>();
        global.set_sup_items(combo_items_model(items));
        global.set_errors(empty_errors());
        global.set_supplier_error("".into());
    });
}

/// 选中供应商下拉候选项：按过滤列表下标回查供应商并回填编辑器展示文案。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：界面回传的候选下标（对应当前过滤列表）。
fn sup_selected(controller: &Rc<StartupController>, index: i32) {
    let Ok(index) = usize::try_from(index) else {
        return;
    };
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, move |page: &LabelTplPage| {
        let update = {
            let mut sup_slot = page.sup_session.borrow_mut();
            let Some(session) = sup_slot.as_mut() else {
                return;
            };
            let Some(item) = session.visible_items.get(index).cloned() else {
                return;
            };
            let Some(sup) = session
                .candidates
                .iter()
                .find(|sup| sup.code == item.value)
                .cloned()
            else {
                return;
            };
            let all = sup_combo_items(&session.candidates);
            session.visible_items.clone_from(&all);
            session.selected_sup = Some(sup.clone());
            (sup, all)
        };
        let (sup, all) = update;
        let global = window.global::<TplSupRelState>();
        global.set_sup_items(combo_items_model(all));
        global.set_sup_editor_text(sup_display(&sup).into());
        global.set_sup_selected_value(sup.code.into());
        global.set_errors(empty_errors());
        global.set_supplier_error("".into());
        global.set_priority_error("".into());
    });
}

/// 关联供应商下拉失焦：按编辑器完整展示文本精确匹配候选并回填选中项。
///
/// 源 `StringConverter.fromString` 在失焦时用「名称 (编码)」匹配；匹配失败或文本为空
/// 时清空选中项，保留编辑器文本供用户修正。
///
/// 形参 `controller`：启动流控制器。
fn sup_blurred(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let text = window
        .global::<TplSupRelState>()
        .get_sup_editor_text()
        .to_string();
    let matched = with_tpl_page(controller, |page: &LabelTplPage| {
        let mut sup_slot = page.sup_session.borrow_mut();
        let session = sup_slot.as_mut()?;
        if !session.is_new {
            return None;
        }
        let sup = session
            .candidates
            .iter()
            .find(|sup| sup_display(sup) == text)
            .cloned();
        session.selected_sup = sup.clone();
        Some(sup)
    });
    let global = window.global::<TplSupRelState>();
    match matched {
        Some(Some(Some(sup))) => {
            global.set_sup_selected_value(sup.code.into());
            global.set_errors(empty_errors());
            global.set_supplier_error("".into());
        }
        Some(Some(None)) => global.set_sup_selected_value("".into()),
        _ => {}
    }
}

/// 确认关联供应商弹窗：读取表单、校验后写回草稿关联记录并置脏。
///
/// 形参 `controller`：启动流控制器。
///
/// 新增校验供应商展示文本与选中项一致；校验失败把错误写入弹窗全局并保持打开；
/// 成功后新增追加或编辑替换内存记录，关闭弹窗并刷新子表，不落库直到模板保存。
fn sup_rel_confirm(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let global = window.global::<TplSupRelState>();
        let prepared = {
            let sup_slot = page.sup_session.borrow();
            let Some(session) = sup_slot.as_ref() else {
                return;
            };
            if session.form.mode == SupRelDialogMode::ViewOnly {
                return;
            }
            let editor_text = global.get_sup_editor_text().to_string();
            let priority_text = global.get_priority().to_string();
            if let Err(errors) = sup_rel_validate(
                session.is_new,
                session.selected_sup.as_ref(),
                &editor_text,
                &priority_text,
            ) {
                let fields = sup_rel_field_errors(&errors);
                global.set_supplier_error(fields.supplier.into());
                global.set_priority_error(fields.priority.into());
                global.set_errors(errors_model(sup_rel_unmapped_errors(&errors)));
                global.set_validation_seq(global.get_validation_seq().wrapping_add(1));
                return;
            }
            global.set_supplier_error("".into());
            global.set_priority_error("".into());
            let Some(sup) = session.selected_sup.clone() else {
                return;
            };
            let identifier = global.get_identifier().to_string();
            let feature_rule = global.get_feature_rule().to_string();
            let priority = if java_is_blank(&priority_text) {
                None
            } else {
                java_trim(&priority_text).parse::<i32>().ok()
            };
            (
                session.editing_index,
                sup,
                identifier,
                feature_rule,
                priority,
            )
        };
        let (editing_index, sup, identifier, feature_rule, priority) = prepared;
        let changed = {
            let mut detail = page.detail.borrow_mut();
            let Some(session) = detail.as_mut() else {
                return;
            };
            if session.mode == DetailMode::View || session.saving {
                return;
            }
            if let Some(index) = editing_index
                && index >= session.draft.sups.len()
            {
                return;
            }
            let mut working = working_template_for_sups(&session.draft);
            apply_sup_rel(
                &mut working,
                editing_index,
                sup,
                identifier,
                feature_rule,
                priority,
            );
            session.draft.sups = working.sups;
            session.draft.mark_dirty();
            sync_sup_table_global(&window, session);
            true
        };
        if changed {
            *page.sup_session.borrow_mut() = None;
            global.set_visible(false);
            global.set_errors(empty_errors());
            global.set_supplier_error("".into());
            global.set_priority_error("".into());
            close_top_dialog(controller);
        }
    });
}

/// 取消/关闭关联供应商弹窗：清理会话、隐藏全局并弹出顶层弹窗。
///
/// 形参 `controller`：启动流控制器。
fn sup_rel_cancel(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        *page.sup_session.borrow_mut() = None;
    });
    let global = window.global::<TplSupRelState>();
    global.set_visible(false);
    global.set_errors(empty_errors());
    global.set_supplier_error("".into());
    global.set_priority_error("".into());
    close_top_dialog(controller);
}

/// 点击关联供应商 Tab 的「关联」：打开新增关联弹窗（查看态禁用由界面保证）。
///
/// 形参 `controller`：启动流控制器。
fn sup_link_clicked(controller: &Rc<StartupController>) {
    open_sup_rel_dialog(controller, None);
}

/// 关联供应商子表双击行：按主表模式打开纯查看或编辑弹窗。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row_id`：界面回传的行编号（关联记录下标）。
fn sup_row_activated(controller: &Rc<StartupController>, row_id: i32) {
    let Some(index) = usize::try_from(row_id).ok() else {
        return;
    };
    open_sup_rel_dialog(controller, Some(index));
}

/// 判断关联供应商子表行是否允许切换勾选：查看态只读且保存中锁定。
///
/// 形参 `mode`：当前详情模式；
/// 形参 `saving`：是否正在保存。
fn can_toggle_sup_row(mode: DetailMode, saving: bool) -> bool {
    mode != DetailMode::View && !saving
}

/// 关联供应商子表勾选/取消勾选行：更新选中集合并刷新子表与按钮可用态。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row_id`：界面回传的行编号（关联记录下标）。
///
/// 查看态拒绝勾选，避免只读详情被键盘/鼠标操作改变选中态并误启用「取消关联」。
fn sup_row_toggled(controller: &Rc<StartupController>, row_id: i32) {
    let Some(index) = usize::try_from(row_id).ok() else {
        return;
    };
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, move |page: &LabelTplPage| {
        let mut detail = page.detail.borrow_mut();
        let Some(session) = detail.as_mut() else {
            return;
        };
        if !can_toggle_sup_row(session.mode, session.saving) || index >= session.draft.sups.len() {
            return;
        }
        if !session.selected_sups.remove(&index) {
            session.selected_sups.insert(index);
        }
        sync_sup_table_global(&window, session);
    });
}

/// 详情卡片折叠回调：更新页面持有的展开状态并回写全局（两向绑定已同步）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：卡片下标（0 基本信息、1 参考图）；
/// 形参 `expanded`：新展开状态。
fn set_detail_card(controller: &Rc<StartupController>, index: usize, expanded: bool) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let mut state = page.detail_state.get();
        state.set_card(index, expanded);
        page.detail_state.set(state);
    });
    let global = window.global::<LabelTplPageState>();
    if index == 0 {
        global.set_basic_card_expanded(expanded);
    } else if index == 1 {
        global.set_image_card_expanded(expanded);
    }
}

/// 字段帮助 Popover 开关回调：独立切换指定帮助并回写全局。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：帮助下标（0 识别匹配规则、1 二维码匹配规则、2 净化码内容）。
fn toggle_detail_help(controller: &Rc<StartupController>, index: usize) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let mut state = page.detail_state.get();
        state.toggle_help(index);
        page.detail_state.set(state);
    });
    let open = with_tpl_page(controller, |page: &LabelTplPage| {
        page.detail_state.get().help_open(index)
    })
    .unwrap_or(false);
    let global = window.global::<LabelTplPageState>();
    match index {
        0 => global.set_help_match_open(open),
        1 => global.set_help_qrcode_open(open),
        2 => global.set_help_sanitize_open(open),
        _ => {}
    }
}

/// 字段帮助 Popover 关闭回调（外部点击/Esc）：清除指定帮助开关。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：帮助下标；
/// 形参 `open`：目标开关状态（固定为 false）。
fn set_detail_help(controller: &Rc<StartupController>, index: usize, open: bool) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let mut state = page.detail_state.get();
        state.set_help(index, open);
        page.detail_state.set(state);
    });
    let global = window.global::<LabelTplPageState>();
    match index {
        0 => global.set_help_match_open(open),
        1 => global.set_help_qrcode_open(open),
        2 => global.set_help_sanitize_open(open),
        _ => {}
    }
}

/// 规则子表列头排序：同列切换升降序，不同列从升序开始，并按新顺序重建行模型。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `key`：列稳定键。
fn request_rule_sort(controller: &Rc<StartupController>, key: &str) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let mut detail = page.detail.borrow_mut();
        let Some(session) = detail.as_mut() else {
            return;
        };
        let asc = match session.rule_sort.as_ref() {
            Some(sort) if sort.key == key => !sort.asc,
            _ => true,
        };
        session.rule_sort = Some(SortOrder {
            key: key.to_owned(),
            asc,
        });
        let global = window.global::<LabelTplPageState>();
        global.set_rule_sort_key(key.into());
        global.set_rule_sort_asc(asc);
        global.set_rule_rows(ModelRc::new(VecModel::from(rule_rows(
            &session.draft.rules,
            session.rule_sort.as_ref(),
        ))));
    });
}

/// 关联供应商子表列头排序：同列切换升降序，不同列从升序开始，并按新顺序重建行模型。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `key`：列稳定键。
fn request_sup_sort(controller: &Rc<StartupController>, key: &str) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let mut detail = page.detail.borrow_mut();
        let Some(session) = detail.as_mut() else {
            return;
        };
        let asc = match session.sup_sort.as_ref() {
            Some(sort) if sort.key == key => !sort.asc,
            _ => true,
        };
        session.sup_sort = Some(SortOrder {
            key: key.to_owned(),
            asc,
        });
        sync_sup_table_global(&window, session);
    });
}

/// 关联供应商子表表头全选/清空：仅非查看态且空闲时生效。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `select`：true 全选当前全部关联、false 清空勾选。
fn sup_select_all(controller: &Rc<StartupController>, select: bool) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_tpl_page(controller, |page: &LabelTplPage| {
        let mut detail = page.detail.borrow_mut();
        let Some(session) = detail.as_mut() else {
            return;
        };
        if !can_toggle_sup_row(session.mode, session.saving) {
            return;
        }
        toggle_all_sup_rows(&mut session.selected_sups, session.draft.sups.len(), select);
        sync_sup_table_global(&window, session);
    });
}

/// 点击「取消关联」：弹确认框，确认后按选中下标从内存移除关联并置脏。
///
/// 形参 `controller`：启动流控制器。
///
/// 仅非查看态且存在勾选行时生效；确认后清理选中集合并刷新子表，不落库直到模板保存。
fn sup_unlink_clicked(controller: &Rc<StartupController>) {
    let info = with_tpl_page(controller, |page: &LabelTplPage| {
        let detail = page.detail.borrow();
        let session = detail.as_ref()?;
        if session.mode == DetailMode::View || session.saving || session.selected_sups.is_empty() {
            return None;
        }
        let indices: Vec<usize> = session.selected_sups.iter().copied().collect();
        Some((session.token, indices))
    })
    .flatten();
    let Some((token, indices)) = info else {
        return;
    };
    let count = indices.len();
    open_message(
        controller,
        sup_unlink_confirm(count),
        Some(Box::new(move |controller| {
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            let _ = with_tpl_page(controller, move |page: &LabelTplPage| {
                let mut detail = page.detail.borrow_mut();
                let Some(session) = detail.as_mut() else {
                    return;
                };
                if session.token != token || session.mode == DetailMode::View || session.saving {
                    return;
                }
                let mut working = working_template_for_sups(&session.draft);
                remove_linked_sups(&mut working, &indices);
                session.draft.sups = working.sups;
                session.draft.mark_dirty();
                session.selected_sups.clear();
                sync_sup_table_global(&window, session);
            });
        })),
    );
}

/// 绑定标签模板页全部 Slint 全局回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let page = window.global::<LabelTplPageState>();

    {
        let controller = Rc::clone(controller);
        page.on_add_clicked(move || {
            let _ = with_tpl_page(&controller, |page: &LabelTplPage| {
                if page.detail.borrow().is_some() || page.row_action_pending.get() {
                    return;
                }
                page.open_detail(&controller, DetailMode::Add, None);
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        page.on_delete_clicked(move || request_delete(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_select_row(move |row_id| toggle_row(&controller, row_id));
    }

    {
        let controller = Rc::clone(controller);
        page.on_select_all(move || toggle_all(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_sort_requested(move |key| request_sort(&controller, &key));
    }

    {
        let controller = Rc::clone(controller);
        page.on_page_requested(move |page_index| request_page(&controller, page_index));
    }

    {
        let controller = Rc::clone(controller);
        page.on_page_size_changed(move |page_size| request_page_size(&controller, page_size));
    }

    {
        let controller = Rc::clone(controller);
        page.on_jump_requested(move |text| request_jump(&controller, &text));
    }

    {
        let controller = Rc::clone(controller);
        page.on_cell_link_clicked(move |row_id, column| {
            click_cell_link(&controller, row_id, column);
        });
    }

    {
        let controller = Rc::clone(controller);
        page.on_row_view(move |row_id| open_row_action(&controller, row_id, DetailMode::View));
    }

    {
        let controller = Rc::clone(controller);
        page.on_row_edit(move |row_id| open_row_action(&controller, row_id, DetailMode::Edit));
    }

    {
        let controller = Rc::clone(controller);
        page.on_row_copy(move |row_id| open_row_action(&controller, row_id, DetailMode::Copy));
    }

    {
        let controller = Rc::clone(controller);
        page.on_detail_add_clicked(move || detail_add(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_copy_clicked(move || detail_copy(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_edit_clicked(move || detail_edit(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_save_clicked(move || detail_save(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_revert_clicked(move || detail_revert(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_detail_delete_clicked(move || detail_delete(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_back_clicked(move || detail_back(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_code_changed(move |text| {
            let text = text.to_string();
            change_field(&controller, move |draft| {
                if draft.code == text {
                    return false;
                }
                draft.code = text;
                draft.mark_dirty();
                true
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        page.on_name_changed(move |text| {
            let text = text.to_string();
            change_field(&controller, move |draft| {
                if draft.name == text {
                    return false;
                }
                draft.name = text;
                draft.mark_dirty();
                true
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        page.on_priority_changed(move |text| {
            let text = text.to_string();
            change_field(&controller, move |draft| {
                if draft.priority == text {
                    return false;
                }
                draft.priority = text;
                draft.mark_dirty();
                true
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        page.on_enabled_changed(move |value| {
            change_field(&controller, move |draft| {
                if draft.enabled == value {
                    return false;
                }
                draft.enabled = value;
                draft.mark_dirty();
                true
            });
            if let Some(window) = controller.window.upgrade() {
                window.global::<LabelTplPageState>().set_enabled(value);
            }
        });
    }

    {
        let controller = Rc::clone(controller);
        page.on_qr_sanitize_changed(move |value| {
            change_field(&controller, move |draft| {
                if draft.qr_sanitize == value {
                    return false;
                }
                draft.qr_sanitize = value;
                draft.mark_dirty();
                true
            });
            if let Some(window) = controller.window.upgrade() {
                window.global::<LabelTplPageState>().set_qr_sanitize(value);
            }
        });
    }

    {
        let controller = Rc::clone(controller);
        page.on_remark_changed(move |text| {
            let text = text.to_string();
            change_field(&controller, move |draft| {
                if draft.remark == text {
                    return false;
                }
                draft.remark = text;
                draft.mark_dirty();
                true
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        page.on_image_select_requested(move || choose_image(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_image_clear_requested(move || clear_detail_image(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_image_link_clicked(move || detail_image_link_clicked(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_rulegen_clicked(move || rulegen_clicked(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_tpl_tab_changed(move |index| tab_changed(&controller, index));
    }

    {
        let controller = Rc::clone(controller);
        page.on_basic_card_toggled(move |expanded| set_detail_card(&controller, 0, expanded));
    }

    {
        let controller = Rc::clone(controller);
        page.on_image_card_toggled(move |expanded| set_detail_card(&controller, 1, expanded));
    }

    {
        let controller = Rc::clone(controller);
        page.on_help_toggled(move |index| {
            if let Ok(index) = usize::try_from(index) {
                toggle_detail_help(&controller, index);
            }
        });
    }

    {
        let controller = Rc::clone(controller);
        page.on_help_dismissed(move |index| {
            if let Ok(index) = usize::try_from(index) {
                set_detail_help(&controller, index, false);
            }
        });
    }

    {
        let controller = Rc::clone(controller);
        page.on_rule_sort_requested(move |key| request_rule_sort(&controller, &key));
    }

    {
        let controller = Rc::clone(controller);
        page.on_sup_sort_requested(move |key| request_sup_sort(&controller, &key));
    }

    {
        let controller = Rc::clone(controller);
        page.on_sup_select_all(move |select| sup_select_all(&controller, select));
    }

    {
        let controller = Rc::clone(controller);
        page.on_rule_row_activated(move |row_id| rule_row_activated(&controller, row_id));
    }

    {
        let controller = Rc::clone(controller);
        page.on_sup_row_activated(move |row_id| sup_row_activated(&controller, row_id));
    }

    {
        let controller = Rc::clone(controller);
        page.on_sup_row_toggled(move |row_id| sup_row_toggled(&controller, row_id));
    }

    {
        let controller = Rc::clone(controller);
        page.on_sup_link_clicked(move || sup_link_clicked(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_sup_unlink_clicked(move || sup_unlink_clicked(&controller));
    }

    let rule_view_state = window.global::<TplRuleViewState>();
    {
        let controller = Rc::clone(controller);
        rule_view_state.on_close(move || rule_view_close(&controller));
    }

    let sup_rel_state = window.global::<TplSupRelState>();
    {
        let controller = Rc::clone(controller);
        sup_rel_state.on_confirm(move || sup_rel_confirm(&controller));
    }

    {
        let controller = Rc::clone(controller);
        sup_rel_state.on_cancel(move || sup_rel_cancel(&controller));
    }

    {
        // 纯查看与编辑直开模式下不会出现查看→编辑切换，保留回调契约。
        sup_rel_state.on_edit_requested(move || {});
    }

    {
        let controller = Rc::clone(controller);
        sup_rel_state.on_sup_query_changed(move |query| sup_query_changed(&controller, &query));
    }

    {
        let controller = Rc::clone(controller);
        sup_rel_state.on_sup_selected(move |index| sup_selected(&controller, index));
    }

    {
        let controller = Rc::clone(controller);
        sup_rel_state.on_sup_blurred(move || sup_blurred(&controller));
    }

    // 从图生成工作台（含二级弹窗）的全局回调。
    rulegen::bind(controller);
}

/// 重置规则查看弹窗全局状态：隐藏并清空规则字段与审计列。
///
/// 形参 `window`：主窗口实例，用于访问 `TplRuleViewState` 全局。
fn reset_rule_view_state(window: &AppWindow) {
    let state = window.global::<TplRuleViewState>();
    state.set_visible(false);
    state.set_title(rule_view_dialog_title().into());
    state.set_target_field("".into());
    state.set_ocr_expression("".into());
    state.set_escape_expression("".into());
    state.set_qrcode_expression("".into());
    state.set_enabled(true);
    state.set_remark("".into());
    state.set_audit_created_by("".into());
    state.set_audit_created_at("".into());
    state.set_audit_updated_by("".into());
    state.set_audit_updated_at("".into());
}

/// 重置关联供应商弹窗全局状态：隐藏并清空表单、候选项、错误与审计列。
///
/// 形参 `window`：主窗口实例，用于访问 `TplSupRelState` 全局。
fn reset_sup_rel_state(window: &AppWindow) {
    let state = window.global::<TplSupRelState>();
    state.set_visible(false);
    state.set_title("".into());
    state.set_width(SUP_REL_DIALOG_WIDTH);
    state.set_view_mode(false);
    state.set_edit_allowed(true);
    state.set_supplier_selectable(false);
    state.set_sup_items(empty_combo_items());
    state.set_sup_editor_text("".into());
    state.set_sup_selected_value("".into());
    state.set_supplier_error("".into());
    state.set_priority_error("".into());
    state.set_validation_seq(0);
    state.set_identifier("".into());
    state.set_feature_rule("".into());
    state.set_priority("".into());
    state.set_audit_created_by("".into());
    state.set_audit_created_at("".into());
    state.set_audit_updated_by("".into());
    state.set_audit_updated_at("".into());
    state.set_errors(empty_errors());
}

/// 重置标签模板页全部 Slint 全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例，用于同步 `LabelTplPageState`。
///
/// 回到列表态并复位分页、详情草稿、工具栏、错误、参考图、页签与子表行模型。
pub fn reset_page_globals(window: &AppWindow) {
    let page = window.global::<LabelTplPageState>();
    page.set_list_visible(true);
    page.set_detail_visible(false);
    page.set_columns(ModelRc::new(VecModel::from(Vec::<TableColumn>::new())));
    page.set_rows(ModelRc::new(VecModel::from(Vec::<TableRow>::new())));
    page.set_total_elements(0);
    page.set_page_index(0);
    page.set_page_size(20);
    page.set_total_pages(1);
    page.set_selection_text("未选中".into());
    page.set_select_all_state(0);
    page.set_sort_key("".into());
    page.set_sort_asc(true);
    page.set_loading(false);
    page.set_can_delete(false);
    page.set_add_enabled(false);
    page.set_copy_enabled(false);
    page.set_edit_enabled(false);
    page.set_save_enabled(false);
    page.set_revert_enabled(false);
    page.set_delete_enabled(false);
    page.set_back_enabled(true);
    page.set_rulegen_enabled(false);
    page.set_view_mode(true);
    page.set_busy(false);
    page.set_copy_mode(false);
    page.set_code("".into());
    page.set_name("".into());
    page.set_priority("".into());
    page.set_enabled(true);
    page.set_ocr_match_rule("".into());
    page.set_qrcode_match_rule("".into());
    page.set_qr_sanitize(false);
    page.set_remark("".into());
    page.set_errors(empty_errors());
    page.set_code_error("".into());
    page.set_name_error("".into());
    page.set_priority_error("".into());
    page.set_audit_created_by("".into());
    page.set_audit_created_at("".into());
    page.set_audit_updated_by("".into());
    page.set_audit_updated_at("".into());
    page.set_has_image(false);
    page.set_image_label("未选择图片".into());
    page.set_image_label_visible(true);
    page.set_image_link("".into());
    page.set_image_link_visible(false);
    page.set_image_thumbnail(Image::default());
    page.set_image_thumbnail_visible(false);
    page.set_image_clear_enabled(false);
    page.set_dirty(false);
    page.set_tab_index(0);
    page.set_rule_columns(ModelRc::new(VecModel::from(Vec::<TableColumn>::new())));
    page.set_rule_rows(ModelRc::new(VecModel::from(Vec::<TableRow>::new())));
    page.set_rule_empty_text(RULE_EMPTY_TEXT.into());
    page.set_sup_columns(ModelRc::new(VecModel::from(Vec::<TableColumn>::new())));
    page.set_sup_rows(ModelRc::new(VecModel::from(Vec::<TableRow>::new())));
    page.set_sup_empty_text(SUP_EMPTY_TEXT.into());
    page.set_sup_link_enabled(false);
    page.set_sup_unlink_enabled(false);
    page.set_rule_sort_key("".into());
    page.set_rule_sort_asc(true);
    page.set_sup_sort_key("".into());
    page.set_sup_sort_asc(true);
    page.set_sup_select_all_state(0);
    page.set_basic_card_expanded(true);
    page.set_image_card_expanded(true);
    page.set_help_match_open(false);
    page.set_help_qrcode_open(false);
    page.set_help_sanitize_open(false);
    page.set_rule_flash_row(-1);
    page.set_rule_flash_seq(0);
    page.set_rule_scroll_row(-1);
    page.set_rule_scroll_seq(0);
    page.set_rule_selected_row(-1);
    reset_rule_view_state(window);
    reset_sup_rel_state(window);
    rulegen::reset_window_state(window);
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::rc::Weak;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ol_core::model::{OcrLabelSup, OcrLabelTpl, OcrLabelTplRule, OcrLabelTplSup};

    use super::{
        DETAIL_THUMBNAIL_MAX_EDGE, DetailDraft, DetailMode, ImageSource, LabelTplDetailState,
        LabelTplPage, RULEGEN_NO_IMAGE_WARNING, RuleGenAction, SUP_REL_PRIORITY_INVALID,
        SUP_REL_SUP_REQUIRED, SortOrder, SupRelDialogMode, TPL_DELETED_TOAST,
        TPL_IMAGE_MISSING_WARNING_PREFIX, TPL_IMAGE_PREVIEW_ERROR_PREFIX,
        TPL_IMAGE_SAVE_ERROR_PREFIX, TPL_LIST_IMAGE_MISSING_PREFIX, TPL_SAVED_TOAST,
        ThumbnailState, ToolbarState, apply_mode, apply_sup_rel, can_toggle_sup_row, clear_image,
        complete_row_action, decode_detail_thumbnail, detail_delete_confirm, has_image,
        image_source, is_tpl_page, leave_confirm, list_delete_confirm, mark_save_failed,
        missing_image_warning, remove_linked_sups, revert_confirm, rule_columns,
        rule_view_dialog_title, rulegen_action, select_image, sorted_rule_indices,
        sorted_sup_indices, sup_columns, sup_link_candidates, sup_link_dialog_title,
        sup_rel_field_errors, sup_rel_form_state, sup_rel_unmapped_errors, sup_rel_validate,
        sup_select_all_state, sup_unlink_confirm, table_columns, toggle_all_sup_rows,
        toolbar_state, validate_basic, view_session_after_save,
    };
    use crate::combo::sup_display;
    use crate::dialog::MessageVariant;
    use crate::nav::PageId;
    use crate::pages::rulegen::RULEGEN_DIALOG_TITLE;
    use crate::table::PagedTableState;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 构造不依赖运行期控制器的标签模板页状态，用于验证在途标记复位逻辑。
    fn test_page() -> LabelTplPage {
        LabelTplPage {
            controller: Weak::new(),
            table: RefCell::new(PagedTableState::new()),
            items: RefCell::new(Vec::new()),
            detail: RefCell::new(None),
            sup_session: RefCell::new(None),
            detail_state: Cell::new(LabelTplDetailState::new()),
            loaded: Cell::new(false),
            load_token: Cell::new(0),
            row_action_pending: Cell::new(false),
            row_action_token: Cell::new(0),
            rulegen: RefCell::new(None),
            thumbnail: RefCell::new(ThumbnailState::Empty),
            thumbnail_token: Cell::new(0),
        }
    }

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ol-label-tpl-{}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn should_downscale_detail_thumbnail_to_max_edge() {
        let dir = temp_dir();
        let big = dir.join("big.png");
        image::RgbImage::from_pixel(1200, 600, image::Rgb([10, 20, 30]))
            .save(&big)
            .unwrap();
        let buffer = decode_detail_thumbnail(&big).expect("解码模板缩略图");
        assert_eq!(buffer.width(), DETAIL_THUMBNAIL_MAX_EDGE);
        assert_eq!(buffer.height(), DETAIL_THUMBNAIL_MAX_EDGE / 2);

        let small = dir.join("small.png");
        image::RgbImage::from_pixel(320, 200, image::Rgb([1, 2, 3]))
            .save(&small)
            .unwrap();
        let buffer = decode_detail_thumbnail(&small).expect("小图不缩放");
        assert_eq!((buffer.width(), buffer.height()), (320, 200));
        cleanup(&dir);
    }

    /// 删除临时目录；Windows 句柄延迟释放时有限重试。
    fn cleanup(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 构造含规则、供应商关联与审计列的完整模板实体。
    fn sample_template() -> OcrLabelTpl {
        let sup = OcrLabelSup {
            id: 5,
            code: "SUP-1".to_owned(),
            name: "供应商一".to_owned(),
            enabled: true,
            remark: Some("供应备注".to_owned()),
            created_by: "sys".to_owned(),
            created_at: "2025-12-01 00:00:00".to_owned(),
            updated_by: "sys".to_owned(),
            updated_at: "2025-12-01 00:00:00".to_owned(),
        };
        OcrLabelTpl {
            id: 9,
            code: "TPL-1".to_owned(),
            name: "模板一".to_owned(),
            image_path: Some("C:/refs/a.png".to_owned()),
            priority: 3,
            enabled: false,
            ocr_match_rule: Some("M".to_owned()),
            qrcode_match_rule: Some("Q".to_owned()),
            qrcode_content_sanitize: Some(true),
            remark: Some("备注".to_owned()),
            created_by: "alice".to_owned(),
            created_at: "2026-01-01 00:00:00".to_owned(),
            updated_by: "bob".to_owned(),
            updated_at: "2026-01-02 00:00:00".to_owned(),
            rules: vec![OcrLabelTplRule {
                id: 11,
                template_id: 9,
                target_field: "lotno".to_owned(),
                ocr_expression: Some("lot-$1".to_owned()),
                escape_expression: Some("O=>0".to_owned()),
                qrcode_expression: Some("$1".to_owned()),
                enabled: true,
                remark: Some("规则备注".to_owned()),
                created_by: "alice".to_owned(),
                created_at: "2026-01-01 00:00:00".to_owned(),
                updated_by: "alice".to_owned(),
                updated_at: "2026-01-01 00:00:00".to_owned(),
            }],
            sups: vec![OcrLabelTplSup {
                id: 21,
                template_id: 9,
                sup_id: 5,
                priority: Some(2),
                identifier: Some("ID-1".to_owned()),
                feature_rule: Some("F".to_owned()),
                sup: Some(sup),
                remark: Some("关联备注".to_owned()),
                created_by: "alice".to_owned(),
                created_at: "2026-01-01 00:00:00".to_owned(),
                updated_by: "alice".to_owned(),
                updated_at: "2026-01-01 00:00:00".to_owned(),
            }],
        }
    }

    /// 构造指定启用态的供应商实体。
    fn sample_sup(id: i64, code: &str, name: &str, enabled: bool) -> OcrLabelSup {
        OcrLabelSup {
            id,
            code: code.to_owned(),
            name: name.to_owned(),
            enabled,
            remark: None,
            created_by: "sys".to_owned(),
            created_at: "2026-01-01 00:00:00".to_owned(),
            updated_by: "sys".to_owned(),
            updated_at: "2026-01-01 00:00:00".to_owned(),
        }
    }

    /// 构造只含主键与供应商引用的最小关联记录。
    fn sample_link(id: i64, sup_id: i64) -> OcrLabelTplSup {
        OcrLabelTplSup {
            id,
            template_id: 9,
            sup_id,
            priority: None,
            identifier: None,
            feature_rule: None,
            sup: None,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn should_compute_toolbar_state_for_each_mode() {
        let view = toolbar_state(DetailMode::View, true, true);
        assert_eq!(
            view,
            ToolbarState {
                add: true,
                copy: true,
                edit: true,
                save: false,
                revert: false,
                delete: true,
                back: true,
                rulegen: true,
            }
        );
        let view_no_src = toolbar_state(DetailMode::View, false, true);
        assert_eq!(
            view_no_src,
            ToolbarState {
                add: true,
                copy: false,
                edit: false,
                save: false,
                revert: false,
                delete: false,
                back: true,
                rulegen: true,
            }
        );
        let view_no_img = toolbar_state(DetailMode::View, true, false);
        assert!(!view_no_img.rulegen);
        assert!(
            view_no_img.add
                && view_no_img.copy
                && view_no_img.edit
                && view_no_img.delete
                && view_no_img.back
        );
        for mode in [DetailMode::Add, DetailMode::Copy, DetailMode::Edit] {
            for has in [false, true] {
                for has_src in [false, true] {
                    let state = toolbar_state(mode, has_src, has);
                    assert_eq!(
                        state,
                        ToolbarState {
                            add: false,
                            copy: false,
                            edit: false,
                            save: true,
                            revert: true,
                            delete: false,
                            back: true,
                            rulegen: has,
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn should_apply_detail_mode_with_deep_copy() {
        let source = sample_template();
        let original = source.clone();

        let add = apply_mode(DetailMode::Add, Some(&source));
        assert_eq!(add.id, 0);
        assert_eq!(add.code, "");
        assert_eq!(add.name, "");
        assert_eq!(add.priority, 0);
        assert!(add.enabled);
        assert_eq!(add.image_path, None);
        assert_eq!(add.ocr_match_rule, None);
        assert_eq!(add.qrcode_match_rule, None);
        assert_eq!(add.qrcode_content_sanitize, None);
        assert_eq!(add.remark, None);
        assert!(add.rules.is_empty());
        assert!(add.sups.is_empty());

        assert_eq!(apply_mode(DetailMode::Edit, Some(&source)), source);
        assert_eq!(apply_mode(DetailMode::View, Some(&source)), source);
        assert_eq!(
            apply_mode(DetailMode::View, None),
            apply_mode(DetailMode::Add, None)
        );
        assert_eq!(
            apply_mode(DetailMode::Edit, None),
            apply_mode(DetailMode::Add, None)
        );
        assert_eq!(
            apply_mode(DetailMode::Copy, None),
            apply_mode(DetailMode::Add, None)
        );

        let copy = apply_mode(DetailMode::Copy, Some(&source));
        assert_eq!(copy.id, 0);
        assert_eq!(copy.code, "");
        assert_eq!(copy.name, source.name);
        assert_eq!(copy.image_path, source.image_path);
        assert_eq!(copy.priority, source.priority);
        assert_eq!(copy.enabled, source.enabled);
        assert_eq!(copy.ocr_match_rule, source.ocr_match_rule);
        assert_eq!(copy.qrcode_match_rule, source.qrcode_match_rule);
        assert_eq!(copy.qrcode_content_sanitize, source.qrcode_content_sanitize);
        assert_eq!(copy.remark, source.remark);
        assert_eq!(copy.rules.len(), 1);
        assert_eq!(copy.rules[0].id, 0);
        assert_eq!(copy.rules[0].template_id, 0);
        assert_eq!(copy.rules[0].target_field, "lotno");
        assert_eq!(copy.rules[0].ocr_expression.as_deref(), Some("lot-$1"));
        assert_eq!(copy.rules[0].escape_expression.as_deref(), Some("O=>0"));
        assert_eq!(copy.rules[0].qrcode_expression.as_deref(), Some("$1"));
        assert_eq!(copy.rules[0].remark.as_deref(), Some("规则备注"));
        assert!(copy.rules[0].enabled);
        assert_eq!(copy.sups.len(), 1);
        assert_eq!(copy.sups[0].id, 0);
        assert_eq!(copy.sups[0].template_id, 0);
        assert_eq!(copy.sups[0].sup_id, 5);
        assert_eq!(copy.sups[0].priority, Some(2));
        assert_eq!(copy.sups[0].identifier.as_deref(), Some("ID-1"));
        assert_eq!(copy.sups[0].feature_rule.as_deref(), Some("F"));
        assert_eq!(copy.sups[0].remark.as_deref(), Some("关联备注"));
        assert_eq!(
            copy.sups[0].sup.as_ref().map(|sup| sup.code.as_str()),
            Some("SUP-1")
        );
        assert_eq!(source, original, "复制不得修改源实体");
    }

    #[test]
    fn should_validate_template_basic_fields() {
        assert_eq!(
            validate_basic("", "n", "1"),
            Err(vec!["编码不能为空".to_owned()])
        );
        assert_eq!(
            validate_basic(" \t\u{3000}", "n", "1"),
            Err(vec!["编码不能为空".to_owned()])
        );
        assert_eq!(
            validate_basic("c", "", "1"),
            Err(vec!["名称不能为空".to_owned()])
        );
        assert_eq!(
            validate_basic("c", "\u{3000}", "1"),
            Err(vec!["名称不能为空".to_owned()])
        );
        assert_eq!(
            validate_basic("c", "n", ""),
            Err(vec!["优先级不能为空".to_owned()])
        );
        assert_eq!(
            validate_basic("c", "n", " \t\u{3000}"),
            Err(vec!["优先级不能为空".to_owned()])
        );
        assert_eq!(
            validate_basic("", "", ""),
            Err(vec![
                "编码不能为空".to_owned(),
                "名称不能为空".to_owned(),
                "优先级不能为空".to_owned(),
            ])
        );
        assert_eq!(
            validate_basic("c", "n", "abc"),
            Err(vec!["优先级必须为整数".to_owned()])
        );
        assert_eq!(
            validate_basic("c", "n", "1.5"),
            Err(vec!["优先级必须为整数".to_owned()])
        );
        assert_eq!(validate_basic("c", "n", " 10 "), Ok(10));
        assert_eq!(validate_basic("c", "n", "-2"), Ok(-2));
    }

    #[test]
    fn should_build_template_confirm_specs() {
        let revert = revert_confirm();
        assert_eq!(revert.variant, MessageVariant::DangerConfirm);
        assert_eq!(revert.variant.index(), 3);
        assert_eq!(revert.title, "放弃确认");
        assert_eq!(revert.message, "确认放弃当前所有改动?");
        assert_eq!(revert.confirm_button_text(), "放弃");
        assert_eq!(revert.cancel_button_text(), Some("取消"));
        assert_eq!(
            revert.banner_text(),
            Some("放弃后未保存的改动将丢失".to_owned())
        );
        assert!(revert.is_danger());

        let dirty = leave_confirm(true, "返回列表");
        assert_eq!(dirty.variant, MessageVariant::DangerConfirm);
        assert_eq!(dirty.title, "操作确认");
        assert_eq!(dirty.message, "当前有未保存的改动,确认放弃并返回列表?");
        assert_eq!(dirty.confirm_button_text(), "继续");
        assert_eq!(dirty.cancel_button_text(), Some("取消"));
        assert_eq!(
            dirty.banner_text(),
            Some("当前未保存的内容将丢失".to_owned())
        );

        let clean_add = leave_confirm(false, "新增");
        assert_eq!(clean_add.title, "操作确认");
        assert_eq!(clean_add.message, "确认放弃当前内容并新增?");
        assert_eq!(clean_add.confirm_button_text(), "继续");
        assert_eq!(
            clean_add.banner_text(),
            Some("当前未保存的内容将丢失".to_owned())
        );

        let clean_copy = leave_confirm(false, "复制");
        assert_eq!(clean_copy.message, "确认放弃当前内容并复制?");
        assert_eq!(clean_copy.confirm_button_text(), "继续");

        let detail = detail_delete_confirm("模板一");
        assert_eq!(detail.variant, MessageVariant::DangerConfirm);
        assert_eq!(detail.title, "删除确认");
        assert_eq!(
            detail.message,
            "确认删除标签模板「模板一」?关联的规则也会一并删除。"
        );
        assert_eq!(detail.confirm_button_text(), "删除");
        assert_eq!(detail.cancel_button_text(), Some("取消"));
        assert_eq!(detail.banner_text(), Some("此操作不可恢复".to_owned()));

        let list = list_delete_confirm(3);
        assert_eq!(list.variant, MessageVariant::DangerConfirm);
        assert_eq!(list.title, "删除确认");
        assert_eq!(list.message, "确定要删除选中的 3 个标签模板吗?");
        assert_eq!(list.confirm_button_text(), "删除");
        assert_eq!(list.cancel_button_text(), Some("取消"));
        assert_eq!(list.banner_text(), Some("此操作不可恢复".to_owned()));
    }

    #[test]
    fn should_rulegen_entry_boundary() {
        for mode in [
            DetailMode::View,
            DetailMode::Add,
            DetailMode::Copy,
            DetailMode::Edit,
        ] {
            assert_eq!(rulegen_action(false, mode), RuleGenAction::WarnNoImage);
            assert_eq!(rulegen_action(true, mode), RuleGenAction::OpenWorkbench);
        }
        assert_eq!(RULEGEN_NO_IMAGE_WARNING, "请先选择一张标签图片，再从图生成");
        assert_eq!(RULEGEN_DIALOG_TITLE, "从图生成 · 规则配置");
    }

    #[test]
    fn should_resolve_qr_sanitize_initial_and_persist_bool() {
        let mut source = sample_template();
        source.qrcode_content_sanitize = Some(true);
        let draft = DetailDraft::new(DetailMode::View, Some(&source), false);
        assert!(draft.qr_sanitize);
        assert_eq!(
            draft.to_template().unwrap().qrcode_content_sanitize,
            Some(true)
        );

        source.qrcode_content_sanitize = None;
        assert!(DetailDraft::new(DetailMode::View, Some(&source), true).qr_sanitize);
        assert!(!DetailDraft::new(DetailMode::View, Some(&source), false).qr_sanitize);

        source.qrcode_content_sanitize = Some(false);
        assert!(!DetailDraft::new(DetailMode::View, Some(&source), true).qr_sanitize);

        let mut add = DetailDraft::new(DetailMode::Add, None, false);
        add.code = "TPL-X".to_owned();
        add.name = "名称".to_owned();
        add.qr_sanitize = true;
        assert_eq!(
            add.to_template().unwrap().qrcode_content_sanitize,
            Some(true)
        );
        add.qr_sanitize = false;
        assert_eq!(
            add.to_template().unwrap().qrcode_content_sanitize,
            Some(false)
        );
    }

    #[test]
    fn should_normalize_empty_text_on_save_and_keep_whitespace() {
        let mut draft = DetailDraft::new(DetailMode::Add, None, false);
        draft.code = "TPL-N".to_owned();
        draft.name = "N".to_owned();
        draft.priority = "0".to_owned();
        draft.ocr_match_rule = String::new();
        draft.qrcode_match_rule = String::new();
        draft.remark = "  备注  ".to_owned();
        draft.image_path = Some(String::new());
        draft.rules = vec![OcrLabelTplRule {
            id: 3,
            template_id: 5,
            target_field: "lotno".to_owned(),
            ocr_expression: Some(String::new()),
            escape_expression: Some(" ".to_owned()),
            qrcode_expression: Some(String::new()),
            enabled: true,
            remark: Some("规则备注".to_owned()),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }];
        draft.sups = vec![OcrLabelTplSup {
            id: 4,
            template_id: 5,
            sup_id: 2,
            priority: Some(1),
            identifier: Some(String::new()),
            feature_rule: Some(" ".to_owned()),
            sup: None,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }];

        let tpl = draft.to_template().unwrap();
        assert_eq!(tpl.ocr_match_rule, None);
        assert_eq!(tpl.qrcode_match_rule, None);
        assert_eq!(tpl.remark.as_deref(), Some("备注"));
        assert_eq!(tpl.image_path, None);
        assert_eq!(tpl.rules.len(), 1);
        assert_eq!(tpl.rules[0].ocr_expression, None);
        assert_eq!(tpl.rules[0].escape_expression.as_deref(), Some(" "));
        assert_eq!(tpl.rules[0].qrcode_expression, None);
        assert_eq!(tpl.sups.len(), 1);
        assert_eq!(tpl.sups[0].identifier, None);
        assert_eq!(tpl.sups[0].feature_rule.as_deref(), Some(" "));

        draft.remark = "   ".to_owned();
        assert_eq!(draft.to_template().unwrap().remark, None);
        draft.qrcode_match_rule = " ".to_owned();
        assert_eq!(
            draft.to_template().unwrap().qrcode_match_rule.as_deref(),
            Some(" ")
        );

        let reloaded = DetailDraft::new(DetailMode::View, Some(&tpl), false);
        assert_eq!(reloaded.ocr_match_rule, "");
        assert_eq!(reloaded.qrcode_match_rule, "");
        assert_eq!(reloaded.image_path, None);
        let again = reloaded.to_template().unwrap();
        assert_eq!(again.ocr_match_rule, None);
        assert_eq!(again.qrcode_match_rule, None);
        assert_eq!(again.image_path, None);
    }

    #[test]
    fn should_show_double_dash_audit_for_add_and_copy() {
        let source = sample_template();
        let labels = ["创建人", "创建时间", "更新人", "更新时间"];

        let add = DetailDraft::new(DetailMode::Add, None, false);
        for (index, (label, value)) in add.audit_rows(None, DetailMode::Add).iter().enumerate() {
            assert_eq!(label, labels[index]);
            assert_eq!(value, "--");
        }
        let copy = DetailDraft::new(DetailMode::Copy, Some(&source), false);
        for (label, value) in copy.audit_rows(Some(&source), DetailMode::Copy) {
            assert!(labels.contains(&label.as_str()));
            assert_eq!(value, "--");
        }
        for mode in [DetailMode::View, DetailMode::Edit] {
            let draft = DetailDraft::new(mode, Some(&source), false);
            let rows = draft.audit_rows(Some(&source), mode);
            assert_eq!(rows[0], ("创建人".to_owned(), "alice".to_owned()));
            assert_eq!(
                rows[1],
                ("创建时间".to_owned(), "2026-01-01 00:00:00".to_owned())
            );
            assert_eq!(rows[2], ("更新人".to_owned(), "bob".to_owned()));
            assert_eq!(
                rows[3],
                ("更新时间".to_owned(), "2026-01-02 00:00:00".to_owned())
            );
        }
    }

    #[test]
    fn should_determine_has_image_and_describe_image_source() {
        let dir = temp_dir();
        let source = dir.join("source.png");
        fs::write(&source, b"img").unwrap();
        let missing = dir.join("missing.png");
        let missing_str = missing.to_string_lossy().into_owned();
        let source_str = source.to_string_lossy().into_owned();

        assert!(has_image(Some(&source), None));
        assert!(has_image(Some(&missing), None));
        assert_eq!(
            image_source(Some(&source), Some(&missing_str)),
            ImageSource::PendingFile(source_str.clone())
        );
        assert_eq!(
            missing_image_warning(Some(&source), Some(&missing_str)),
            None
        );

        assert!(has_image(None, Some(&source_str)));
        assert_eq!(
            image_source(None, Some(&source_str)),
            ImageSource::PersistedLink(source_str.clone())
        );
        assert_eq!(missing_image_warning(None, Some(&source_str)), None);
        assert_eq!(image_source(None, None), ImageSource::None);

        assert!(!has_image(None, Some(&missing_str)));
        assert_eq!(
            image_source(None, Some(&missing_str)),
            ImageSource::PersistedLink(missing_str.clone())
        );
        assert_eq!(
            missing_image_warning(None, Some(&missing_str)),
            Some(format!("模板参考图文件加载失败: {missing_str}"))
        );

        for blank in ["", "   ", "\t\u{3000}"] {
            assert!(!has_image(None, Some(blank)));
            assert_eq!(image_source(None, Some(blank)), ImageSource::None);
            assert_eq!(missing_image_warning(None, Some(blank)), None);
        }
        assert!(!has_image(None, None));
        assert_eq!(missing_image_warning(None, None), None);

        let mut draft = DetailDraft::new(DetailMode::Add, None, false);
        assert!(!draft.dirty);
        select_image(&mut draft, source.clone());
        assert!(draft.dirty);
        assert_eq!(draft.pending_image.as_deref(), Some(source.as_path()));
        assert_eq!(
            image_source(draft.pending_image.as_deref(), draft.image_path.as_deref()),
            ImageSource::PendingFile(source_str.clone())
        );
        assert!(has_image(
            draft.pending_image.as_deref(),
            draft.image_path.as_deref()
        ));

        draft.pending_image = None;
        draft.image_path = Some(source_str.clone());
        assert_eq!(
            image_source(draft.pending_image.as_deref(), draft.image_path.as_deref()),
            ImageSource::PersistedLink(source_str.clone())
        );

        let mut edited = DetailDraft::new(DetailMode::Edit, Some(&sample_template()), false);
        edited.pending_image = Some(source.clone());
        edited.image_path = Some(source_str.clone());
        edited.dirty = false;
        clear_image(&mut edited);
        assert!(edited.dirty);
        assert_eq!(edited.pending_image, None);
        assert_eq!(edited.image_path, None);
        assert!(!has_image(
            edited.pending_image.as_deref(),
            edited.image_path.as_deref()
        ));
        assert_eq!(
            image_source(
                edited.pending_image.as_deref(),
                edited.image_path.as_deref()
            ),
            ImageSource::None
        );

        cleanup(&dir);
    }

    #[test]
    fn should_use_exact_image_error_prefixes() {
        assert_eq!(TPL_IMAGE_MISSING_WARNING_PREFIX, "模板参考图文件加载失败: ");
        assert_eq!(TPL_LIST_IMAGE_MISSING_PREFIX, "参考图文件不存在: ");
        assert_eq!(TPL_IMAGE_SAVE_ERROR_PREFIX, "模板图保存失败: ");
        assert_eq!(TPL_IMAGE_PREVIEW_ERROR_PREFIX, "图片预览加载失败: ");
        assert_eq!(TPL_SAVED_TOAST, "标签模板保存成功");
        assert_eq!(TPL_DELETED_TOAST, "已删除标签模板");
    }

    #[test]
    fn should_reset_inflight_flags_and_keep_offpage_results_in_cache() {
        // 仅标签模板页为当前页时才允许自动进入详情。
        assert!(is_tpl_page(Some(PageId::OcrLabelTpl)));
        assert!(!is_tpl_page(Some(PageId::OcrMatch)));
        assert!(!is_tpl_page(None));

        // 行操作结果回投：令牌匹配即复位 pending（即使离页），旧令牌忽略且保留新状态。
        let page = test_page();
        page.row_action_pending.set(true);
        page.row_action_token.set(7);
        assert!(!complete_row_action(&page, 6));
        assert!(page.row_action_pending.get());
        assert!(complete_row_action(&page, 7));
        assert!(!page.row_action_pending.get());

        // 保存成功：重建查看态会话，解除保存/删除在途标记并清空脏。
        let mut reloaded = sample_template();
        reloaded.name = "保存后".to_owned();
        let session = view_session_after_save(reloaded.clone(), false);
        assert_eq!(session.mode, DetailMode::View);
        assert!(!session.saving);
        assert!(!session.deleting);
        assert_eq!(
            session.source.as_ref().map(|tpl| tpl.name.as_str()),
            Some("保存后")
        );
        assert_eq!(session.draft.name, "保存后");
        assert!(!session.draft.dirty);
        assert!(session.token > 0);

        // 保存失败：解除 saving；新图已落盘时回写路径并清空待选，避免重试重复复制。
        let mut session = view_session_after_save(sample_template(), false);
        session.mode = DetailMode::Edit;
        session.saving = true;
        session.draft.pending_image = Some(PathBuf::from("C:/tmp/new.png"));
        session.draft.image_path = Some("C:/old.png".to_owned());
        mark_save_failed(&mut session, Some("C:/stored/new.png".to_owned()));
        assert!(!session.saving);
        assert_eq!(
            session.draft.image_path.as_deref(),
            Some("C:/stored/new.png")
        );
        assert_eq!(session.draft.pending_image, None);
        session.saving = true;
        mark_save_failed(&mut session, None);
        assert!(!session.saving);
        assert_eq!(
            session.draft.image_path.as_deref(),
            Some("C:/stored/new.png")
        );
    }

    #[test]
    fn should_filter_sup_link_candidates() {
        let all = vec![
            sample_sup(1, "S-1", "供应商一", true),
            sample_sup(2, "S-2", "供应商二", true),
            sample_sup(3, "S-3", "供应商三", false),
            sample_sup(4, "S-4", "供应商四", true),
        ];
        let linked = vec![sample_link(1, 2), sample_link(2, 3)];
        let ids = |items: Vec<OcrLabelSup>| items.into_iter().map(|sup| sup.id).collect::<Vec<_>>();

        // 仅启用且未关联；禁用供应商即使未关联也排除。
        assert_eq!(ids(sup_link_candidates(&all, &linked, None)), vec![1, 4]);
        // 编辑自身时从排除集合移除，保留当前关联的供应商。
        assert_eq!(
            ids(sup_link_candidates(&all, &linked, Some(2))),
            vec![1, 2, 4]
        );
        // 编辑目标是禁用供应商时仍按启用条件排除。
        assert_eq!(ids(sup_link_candidates(&all, &linked, Some(3))), vec![1, 4]);
        // 没有已关联记录时返回全部启用供应商并保持原顺序。
        assert_eq!(ids(sup_link_candidates(&all, &[], None)), vec![1, 2, 4]);
    }

    #[test]
    fn should_validate_sup_relation_form_with_display_text() {
        let sup = sample_sup(7, "SUP-1", "示例供应商", true);
        let display = sup_display(&sup);
        assert_eq!(display, "示例供应商 (SUP-1)");

        // 新增未选或编辑器文本不是「名称 (编码)」均报供应商未选。
        assert_eq!(
            sup_rel_validate(true, None, "", ""),
            Err(vec!["请从下拉选择供应商".to_owned()])
        );
        assert_eq!(sup_rel_validate(true, Some(&sup), &display, ""), Ok(()));
        assert_eq!(
            sup_rel_validate(true, Some(&sup), "示例供应商 (错)", ""),
            Err(vec!["请从下拉选择供应商".to_owned()])
        );
        assert_eq!(
            sup_rel_validate(true, Some(&sup), "SUP-1", ""),
            Err(vec!["请从下拉选择供应商".to_owned()])
        );

        // 优先级非空白必须为整数，空白合法。
        assert_eq!(
            sup_rel_validate(true, Some(&sup), &display, "abc"),
            Err(vec!["优先级必须为整数".to_owned()])
        );
        assert_eq!(
            sup_rel_validate(true, None, "", "abc"),
            Err(vec![
                "请从下拉选择供应商".to_owned(),
                "优先级必须为整数".to_owned(),
            ])
        );
        for blank in ["", " ", "\t\u{3000}"] {
            assert_eq!(sup_rel_validate(true, Some(&sup), &display, blank), Ok(()));
        }
        assert_eq!(sup_rel_validate(true, Some(&sup), &display, " 5 "), Ok(()));
        assert_eq!(sup_rel_validate(true, Some(&sup), &display, "-2"), Ok(()));

        // 编辑已有关系时不校验供应商选择，优先级仍校验。
        assert_eq!(sup_rel_validate(false, None, "任意文本", ""), Ok(()));
        assert_eq!(
            sup_rel_validate(false, None, "", "1.5"),
            Err(vec!["优先级必须为整数".to_owned()])
        );

        // 字段级错误映射：供应商与优先级分别落到对应字段，全部映射后汇总列表为空。
        let errors = vec![
            SUP_REL_SUP_REQUIRED.to_owned(),
            SUP_REL_PRIORITY_INVALID.to_owned(),
        ];
        let fields = sup_rel_field_errors(&errors);
        assert_eq!(fields.supplier, SUP_REL_SUP_REQUIRED);
        assert_eq!(fields.priority, SUP_REL_PRIORITY_INVALID);
        assert!(sup_rel_unmapped_errors(&errors).is_empty());
        let mixed = vec![SUP_REL_SUP_REQUIRED.to_owned(), "标识字段过长".to_owned()];
        assert_eq!(sup_rel_field_errors(&mixed).supplier, SUP_REL_SUP_REQUIRED);
        assert_eq!(sup_rel_field_errors(&mixed).priority, "");
        assert_eq!(
            sup_rel_unmapped_errors(&mixed),
            vec!["标识字段过长".to_owned()]
        );
    }

    #[test]
    fn should_build_sup_rel_titles_modes_and_unlink_confirm() {
        assert_eq!(rule_view_dialog_title(), "查看规则");
        assert_eq!(sup_link_dialog_title(DetailMode::View, true), "查看关联");
        assert_eq!(sup_link_dialog_title(DetailMode::View, false), "查看关联");
        for mode in [DetailMode::Add, DetailMode::Copy, DetailMode::Edit] {
            assert_eq!(sup_link_dialog_title(mode, true), "关联供应商");
            assert_eq!(sup_link_dialog_title(mode, false), "编辑关联");

            let edit = sup_rel_form_state(mode, Some(&sample_link(1, 5)));
            assert_eq!(edit.title, "编辑关联");
            assert_eq!(edit.mode, SupRelDialogMode::Edit);
            assert!(edit.edit_allowed);
            assert!(!edit.supplier_selectable);

            let new = sup_rel_form_state(mode, None);
            assert_eq!(new.title, "关联供应商");
            assert_eq!(new.mode, SupRelDialogMode::New);
            assert!(new.edit_allowed);
            assert!(new.supplier_selectable);
        }

        let view = sup_rel_form_state(DetailMode::View, Some(&sample_link(1, 5)));
        assert_eq!(view.title, "查看关联");
        assert_eq!(view.mode, SupRelDialogMode::ViewOnly);
        assert!(!view.edit_allowed);
        assert!(!view.supplier_selectable);
        let view_new = sup_rel_form_state(DetailMode::View, None);
        assert_eq!(view_new.title, "查看关联");
        assert_eq!(view_new.mode, SupRelDialogMode::ViewOnly);

        let confirm = sup_unlink_confirm(3);
        assert_eq!(confirm.variant, MessageVariant::Confirm);
        assert_eq!(confirm.variant.index(), 2);
        assert_eq!(confirm.title, "取消关联确认");
        assert_eq!(
            confirm.message,
            "确认解除选中的 3 个供应商的关联?保存后才会持久化。"
        );
        assert_eq!(confirm.confirm_button_text(), "确认");
        assert_eq!(confirm.cancel_button_text(), Some("取消"));
        assert_eq!(confirm.banner_text(), None);
        assert!(!confirm.is_danger());
        assert_eq!(
            sup_unlink_confirm(1).message,
            "确认解除选中的 1 个供应商的关联?保存后才会持久化。"
        );
    }

    #[test]
    fn should_apply_and_remove_sup_relations_in_working_template() {
        let mut working = sample_template();

        // 新增关联追加到末尾，template_id 取当前模板主键，空串归一为 None。
        apply_sup_rel(
            &mut working,
            None,
            sample_sup(7, "SUP-2", "供应商二", true),
            "ID-2".to_owned(),
            String::new(),
            Some(3),
        );
        assert_eq!(working.sups.len(), 2);
        let appended = &working.sups[1];
        assert_eq!(appended.id, 0);
        assert_eq!(appended.template_id, 9);
        assert_eq!(appended.sup_id, 7);
        assert_eq!(appended.priority, Some(3));
        assert_eq!(appended.identifier.as_deref(), Some("ID-2"));
        assert_eq!(appended.feature_rule, None);
        assert_eq!(
            appended.sup.as_ref().map(|sup| sup.code.as_str()),
            Some("SUP-2")
        );
        assert_eq!(appended.remark, None);

        // 仅空格保留 Some(" ")，非空原样保留不 trim；空串归一 None。
        apply_sup_rel(
            &mut working,
            None,
            sample_sup(8, "SUP-3", "供应商三", true),
            " ".to_owned(),
            " ".to_owned(),
            None,
        );
        assert_eq!(working.sups[2].identifier.as_deref(), Some(" "));
        assert_eq!(working.sups[2].feature_rule.as_deref(), Some(" "));
        apply_sup_rel(
            &mut working,
            None,
            sample_sup(9, "SUP-4", "供应商四", true),
            String::new(),
            String::new(),
            None,
        );
        assert_eq!(working.sups[3].identifier, None);
        assert_eq!(working.sups[3].feature_rule, None);

        // 编辑替换目标位置，保留位置、主键、模板引用、备注与审计列。
        apply_sup_rel(
            &mut working,
            Some(0),
            sample_sup(5, "SUP-1", "供应商一改", false),
            "ID-9".to_owned(),
            " ".to_owned(),
            None,
        );
        assert_eq!(working.sups.len(), 4);
        let edited = &working.sups[0];
        assert_eq!(edited.id, 21);
        assert_eq!(edited.template_id, 9);
        assert_eq!(edited.sup_id, 5);
        assert_eq!(edited.priority, None);
        assert_eq!(edited.identifier.as_deref(), Some("ID-9"));
        assert_eq!(edited.feature_rule.as_deref(), Some(" "));
        assert_eq!(edited.remark.as_deref(), Some("关联备注"));
        assert_eq!(edited.created_by, "alice");
        assert!(edited.sup.as_ref().is_some_and(|sup| !sup.enabled));

        // 替换中间位置不影响其它记录顺序。
        apply_sup_rel(
            &mut working,
            Some(1),
            sample_sup(7, "SUP-2", "供应商二", true),
            String::new(),
            "F2".to_owned(),
            Some(1),
        );
        let order: Vec<i64> = working.sups.iter().map(|link| link.sup_id).collect();
        assert_eq!(order, vec![5, 7, 8, 9]);
        assert_eq!(working.sups[1].feature_rule.as_deref(), Some("F2"));
        assert_eq!(working.sups[1].template_id, 9);

        // 按索引批量移除（兼容重复与越界索引）。
        remove_linked_sups(&mut working, &[0, 2, 2, 99]);
        let remaining: Vec<i64> = working.sups.iter().map(|link| link.sup_id).collect();
        assert_eq!(remaining, vec![7, 9]);
    }

    #[test]
    fn should_reject_sup_row_toggle_in_view_mode() {
        // 查看态与保存中均拒绝勾选；新增/复制/编辑且空闲时允许。
        assert!(!can_toggle_sup_row(DetailMode::View, false));
        assert!(!can_toggle_sup_row(DetailMode::View, true));
        for mode in [DetailMode::Add, DetailMode::Copy, DetailMode::Edit] {
            assert!(can_toggle_sup_row(mode, false));
            assert!(!can_toggle_sup_row(mode, true));
        }
    }

    #[test]
    fn should_build_label_tpl_list_columns_with_pixel_min_widths() {
        let columns = table_columns();
        let widths: Vec<i32> = columns.iter().map(|column| column.min_width).collect();
        // 源 TableUtils：字符数 × 15 + 40；启用 90、审计人 110、时间 170。
        assert_eq!(
            widths,
            vec![70, 100, 130, 85, 100, 90, 70, 110, 170, 110, 170]
        );
        assert!(
            columns
                .iter()
                .all(|column| column.stretch == column.min_width)
        );
        assert!(!columns[2].sortable, "参考图列不可排序");
        assert!(!columns[3].sortable, "规则数列不可排序");
        assert!(!columns[4].sortable, "供应商数列不可排序");
        assert_eq!(
            columns
                .iter()
                .filter(|column| column.sortable)
                .map(|column| column.key.as_str())
                .collect::<Vec<_>>(),
            vec![
                "code",
                "name",
                "enabled",
                "remark",
                "created_by",
                "created_at",
                "updated_by",
                "updated_at"
            ]
        );
    }

    #[test]
    fn should_build_rule_columns_with_pixel_min_widths_and_sort_keys() {
        let columns = rule_columns();
        assert_eq!(
            columns
                .iter()
                .map(|column| column.min_width)
                .collect::<Vec<_>>(),
            vec![220, 160, 130, 145, 90, 70, 110, 170, 110, 170]
        );
        assert!(
            columns
                .iter()
                .all(|column| column.stretch == column.min_width)
        );
        assert_eq!(
            columns
                .iter()
                .map(|column| column.key.as_str())
                .collect::<Vec<_>>(),
            vec![
                "target_field",
                "ocr_expression",
                "escape_expression",
                "qrcode_expression",
                "enabled",
                "remark",
                "created_by",
                "created_at",
                "updated_by",
                "updated_at"
            ]
        );
        // 源 TableView 列默认可排序（本地排序）。
        assert!(columns.iter().all(|column| column.sortable));
    }

    #[test]
    fn should_build_sup_columns_with_pixel_min_widths_and_fixed_checkbox() {
        let columns = sup_columns();
        assert_eq!(columns[0].min_width, 40);
        assert_eq!(columns[0].stretch, 0);
        assert!(!columns[0].sortable);
        assert_eq!(
            columns[1..]
                .iter()
                .map(|column| column.min_width)
                .collect::<Vec<_>>(),
            vec![85, 115, 100, 115, 70, 70, 110, 170, 110, 170]
        );
        assert!(
            columns[1..]
                .iter()
                .all(|column| column.stretch == column.min_width)
        );
        assert!(columns[1..].iter().all(|column| column.sortable));
        assert_eq!(
            columns[1..]
                .iter()
                .map(|column| column.key.as_str())
                .collect::<Vec<_>>(),
            vec![
                "code",
                "name",
                "identifier",
                "feature_rule",
                "priority",
                "remark",
                "created_by",
                "created_at",
                "updated_by",
                "updated_at"
            ]
        );
    }

    #[test]
    fn should_toggle_detail_cards_and_help_entries_independently() {
        let mut state = LabelTplDetailState::default();
        assert!(state.card_expanded(0));
        assert!(state.card_expanded(1));
        state.toggle_card(0);
        assert!(!state.card_expanded(0));
        assert!(state.card_expanded(1));
        state.toggle_card(0);
        assert!(state.card_expanded(0));

        assert!(!state.help_open(0));
        assert!(!state.help_open(1));
        assert!(!state.help_open(2));
        state.toggle_help(1);
        assert!(!state.help_open(0));
        assert!(state.help_open(1));
        assert!(!state.help_open(2));
        state.set_help(2, true);
        assert!(state.help_open(1));
        assert!(state.help_open(2));
        state.set_help(1, false);
        assert!(!state.help_open(1));
        // 越界下标不改变任何状态。
        state.toggle_card(9);
        state.toggle_help(9);
        assert!(state.card_expanded(0));
        assert!(state.card_expanded(1));
    }

    #[test]
    fn should_sort_rule_indices_by_target_field_both_directions() {
        let mut rules = sample_template().rules;
        rules[0].target_field = "zeta".to_owned();
        let mut second = rules[0].clone();
        second.id = 12;
        second.target_field = "alpha".to_owned();
        rules.push(second);

        let asc = sorted_rule_indices(
            &rules,
            Some(&SortOrder {
                key: "target_field".to_owned(),
                asc: true,
            }),
        );
        assert_eq!(asc, vec![1, 0]);
        let desc = sorted_rule_indices(
            &rules,
            Some(&SortOrder {
                key: "target_field".to_owned(),
                asc: false,
            }),
        );
        assert_eq!(desc, vec![0, 1]);
        assert_eq!(sorted_rule_indices(&rules, None), vec![0, 1]);
    }

    #[test]
    fn should_sort_sup_indices_by_priority_with_nulls_first_ascending() {
        let mut sups = vec![sample_link(1, 5), sample_link(2, 6), sample_link(3, 7)];
        sups[0].priority = Some(2);
        sups[1].priority = None;
        sups[2].priority = Some(1);

        let asc = sorted_sup_indices(
            &sups,
            Some(&SortOrder {
                key: "priority".to_owned(),
                asc: true,
            }),
        );
        // 对齐 JavaFX 默认比较器：空值升序在前、降序在后。
        assert_eq!(asc, vec![1, 2, 0]);
        let desc = sorted_sup_indices(
            &sups,
            Some(&SortOrder {
                key: "priority".to_owned(),
                asc: false,
            }),
        );
        assert_eq!(desc, vec![0, 2, 1]);
    }

    #[test]
    fn should_compute_sup_select_all_tri_state_and_toggle_rows() {
        let empty = BTreeSet::new();
        assert_eq!(sup_select_all_state(0, &empty), 0);
        assert_eq!(sup_select_all_state(3, &empty), 0);
        let mut partial = BTreeSet::from([1]);
        assert_eq!(sup_select_all_state(3, &partial), 1);
        partial.extend([0, 2]);
        assert_eq!(sup_select_all_state(3, &partial), 2);

        let mut selected = BTreeSet::from([1]);
        toggle_all_sup_rows(&mut selected, 3, true);
        assert_eq!(selected, BTreeSet::from([0, 1, 2]));
        toggle_all_sup_rows(&mut selected, 3, false);
        assert!(selected.is_empty());
        let mut stale = BTreeSet::from([9]);
        toggle_all_sup_rows(&mut stale, 2, true);
        assert_eq!(stale, BTreeSet::from([0, 1]));
    }

    #[test]
    fn should_keep_label_tpl_detail_and_subtable_layout_contract() {
        let source = include_str!("../../ui/pages/label_tpl.slint");
        // 两张详情卡可折叠并带帮助入口；SubTable 消费像素下限与伸展权重。
        assert_eq!(source.matches("collapsible: true").count(), 2);
        assert!(source.contains("help_circle"));
        assert!(source.contains("PopupWindow"));
        assert!(
            source.contains(
                "horizontal-stretch: col-index == root.checkbox-column ? 0 : col.stretch"
            )
        );
        assert!(
            !source.contains(
                "horizontal-stretch: col-index == root.checkbox-column ? 0 : col.min-width"
            )
        );
        assert!(source.contains("select-all-state"));
        assert!(source.contains("sort-requested"));
        // 子表横向滚动：表头与表体共享 content-x，使用可见滚动条与内容宽。
        assert!(source.contains("x: sub-flick.content-x"));
        assert!(source.contains("content-width: root.content-width"));
        assert!(source.contains("TableScrollBar"));
        // 滚动定位的横向参数取正向滚动距离（Flickable.content-x 为负）。
        assert!(
            source.contains(
                "{ x: -sub-flick.content-x, y: root.scroll-row * Theme.table-row-height }"
            )
        );
        // 子表表头 40 / 行 42 与源 TableView 默认密度一致，行高随主题令牌缩放。
        assert!(source.contains("height: Theme.table-header-height;"));
        assert!(source.contains("height: Theme.table-row-height;"));
        assert!(!source.contains("height: 32px;"));
        assert!(source.contains("accessible-label: \"全选\""));
        assert!(!source.contains("accessible-label: \"全选当前页\""));
        // 帮助图标紧跟标签（标签不再拉伸，行尾留弹性占位）。
        assert!(source.contains("弹性占位"));
        assert!(source.contains("horizontal-stretch: 1;"));
    }

    /// I8 字段级校验：关联供应商弹窗与详情基本信息字段就地错误、提交首错滚动接线。
    #[test]
    fn should_keep_label_tpl_field_level_error_contract() {
        let page = include_str!("../../ui/pages/label_tpl.slint").replace("\r\n", "\n");
        for needle in [
            "in-out property <string> code-error;",
            "in-out property <string> name-error;",
            "in-out property <string> priority-error;",
            "error-text: LabelTplPageState.code-error;",
            "error-text: LabelTplPageState.name-error;",
            "error-text: LabelTplPageState.priority-error;",
        ] {
            assert!(page.contains(needle), "LabelTplPageState 缺少：{needle}");
        }
        let dialog =
            include_str!("../../ui/dialogs/tpl_sup_rel_dialog.slint").replace("\r\n", "\n");
        for needle in [
            "in-out property <string> supplier-error;",
            "in-out property <string> priority-error;",
            "error-text: TplSupRelState.supplier-error;",
            "error-text: TplSupRelState.priority-error;",
            "frame.reveal-item(supplier-row.y, supplier-row.height);",
            "changed validation-seq => {",
        ] {
            assert!(dialog.contains(needle), "TplSupRelDialog 缺少：{needle}");
        }
        let frame = include_str!("../../ui/dialogs/form_dialog_frame.slint");
        assert!(frame.contains("public function reveal-item"));
        let detail = include_str!("../../ui/dialogs/ocr_log_detail_dialog.slint");
        assert!(detail.contains("{ x: -body.content-x, y: row-y }"));
    }
}
