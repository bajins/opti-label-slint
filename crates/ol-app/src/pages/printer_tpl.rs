//! 打印模板管理页：列表分页、引擎分流弹窗（新建/文件/测试打印）、设计器详情状态机与纯逻辑视图模型。
//!
//! 核心逻辑：列表复用 [`PagedTableState`] 的服务端分页语义（首次进入与切回刷新、单列排序、
//! 勾选联动工具栏）；行交互按引擎分流——OPTI_LABEL 进入设计器详情（查看/新增/复制/编辑
//! 四态与工具栏/确认/保存/删除状态机，详情返回或删除后显式刷新列表且列表分页/排序/选中
//! 保留），其他引擎打开文件弹窗（VIEW/EDIT/COPY），文件选择统一经 [`copy_template_file`]
//! 复制到数据目录下的 `templates` 并同名覆盖。
//!
//! 纯函数负责：引擎下拉项与下标映射、行分流目标、详情模式预填/深拷贝、工具栏可用矩阵、
//! 离开/放弃/删除确认文案、保存字段与草稿组装、校验失败弹窗、表单预填/校验、文件标签、
//! 副本名称、测试打印数据 JSON 解析与 [`PrintRequest`] 构造。列表查询、保存、删除与测试
//! 打印均经后台任务执行；异步结果以进程级递增令牌校验，避免旧会话或已关闭弹窗的结果误投递。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ol_core::audit;
use ol_core::error::AppError;
use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::model::{PrinterTpl, PrtToolType};
use ol_core::paging::PageResult;
use ol_core::print::data::PrintData;
use ol_core::print::validate::ValidationError;
use ol_core::service::printer_tpl::{PrinterTplDraft, PrinterTplService};
use ol_print::engine::{ContentValue, PrintRequest};
use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel};

use crate::app::{
    AppWindow, ComboItem as SlintComboItem, PrintInputRow, PrinterPrintDialogState,
    PrinterTplCreateState, PrinterTplFileState, PrinterTplPageState, PrinterTplPrintState,
    TableCell, TableColumn, TableRow,
};
use crate::designer::model::{self, DesignerDoc};
use crate::dialog::{DialogLayer, MessageSpec};
use crate::nav::PageId;
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::pages::printer_designer::{self, DesignerController};
use crate::print_services::map_print_error;
use crate::shell::{close_top_dialog, open_layer, open_message, with_cached_page};
use crate::slint_ids::{from_slint_id, to_slint_id};
use crate::table::{CellAlign, CellKind, PagedTableState, SelectionState};
use crate::toast::ToastKind;

/// 模板保存成功通知文案。
pub const TPL_SAVED_TOAST: &str = "模板保存成功";
/// 模板文件复制失败提示前缀。
pub const TPL_UPLOAD_ERROR_PREFIX: &str = "上传失败: ";
/// 未选择模板文件时的展示文案。
pub const TPL_FILE_UNSELECTED: &str = "未选择文件";
/// 打印数据 JSON 解析失败提示前缀。
pub const TPL_JSON_ERROR_PREFIX: &str = "打印数据 JSON 解析失败: ";
/// 测试打印成功提示前缀。
pub const TPL_PRINT_RESULT_PREFIX: &str = "打印结果: ";
/// 测试打印失败提示前缀。
pub const TPL_PRINT_FAILED_PREFIX: &str = "打印失败: ";
/// 文件弹窗保存时引擎类型缺失（库中非法值）的提示。
pub const TPL_ENGINE_MISSING: &str = "打印模板未配置引擎类型";
/// 模板文件选择对话框过滤名称。
const TEMPLATE_FILE_FILTER: &str = "模板文件";
/// 详情保存字段校验：名称必填提示。
pub const DETAIL_NAME_EMPTY: &str = "模板名称不能为空";
/// 详情保存字段校验：引擎必选提示。
pub const DETAIL_ENGINE_MISSING: &str = "请选择引擎类型";
/// 详情保存字段校验：内容必填提示。
pub const DETAIL_CONTENT_EMPTY: &str = "模板内容不能为空";
/// 详情保存成功通知文案（保存后保持编辑态）。
pub const DETAIL_SAVED_TOAST: &str = "模板保存成功，可继续编辑";
/// 详情删除成功通知文案。
pub const DETAIL_DELETED_TOAST: &str = "已删除打印模板";
/// 详情结构校验失败弹窗标题。
pub const DETAIL_VALIDATE_TITLE: &str = "模板校验失败";
/// 详情结构校验失败弹窗正文前缀。
pub const DETAIL_VALIDATE_PREFIX: &str = "模板结构校验未通过：\n";

/// 详情视图模式：查看、新增、复制与编辑四态互斥（对齐源 `DetailMode`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailMode {
    /// 查看：设计器只读，工具栏可新增/复制/编辑/删除/打印/返回。
    View,
    /// 新增：以新建弹窗预填（可为空白）进入，保存走插入。
    Add,
    /// 复制：名称追加「（副本）」并清空主键，保存走插入。
    Copy,
    /// 编辑：直接修改源模板并保留主键，保存走更新。
    Edit,
}

impl DetailMode {
    /// 判断是否为查看（只读）模式。
    pub fn is_view(self) -> bool {
        matches!(self, Self::View)
    }
}

/// 详情工具栏按钮可用态快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DetailToolbarState {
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
    /// 打印按钮是否可用。
    pub print: bool,
    /// 返回按钮是否可用。
    pub back: bool,
}

/// 判断源模板是否已持久化（数据库主键大于 0；0 表示未入库草稿）。
///
/// 形参 `source`：源模板。
pub fn has_persisted_source(source: Option<&PrinterTpl>) -> bool {
    source.is_some_and(|template| template.id > 0)
}

/// 按模式、源模板持久化状态与设计器就绪状态计算详情工具栏可用态。
///
/// 形参 `mode`：当前详情模式；
/// 形参 `persisted_source`：是否存在已持久化的源模板；
/// 形参 `designer_ready`：设计器文档是否已加载（决定打印入口是否可用）。
///
/// 查看态仅新增恒可用，复制/编辑/删除要求源模板已持久化，保存/放弃禁用；其他模式仅
/// 保存/放弃/打印/返回可用；返回恒可用。
pub fn detail_toolbar_state(
    mode: DetailMode,
    persisted_source: bool,
    designer_ready: bool,
) -> DetailToolbarState {
    let is_view = mode.is_view();
    let persisted = is_view && persisted_source;
    DetailToolbarState {
        add: is_view,
        copy: persisted,
        edit: persisted,
        save: !is_view,
        revert: !is_view,
        delete: persisted,
        print: designer_ready,
        back: true,
    }
}

/// 空白详情模板：未持久化主键 0、未选引擎、无纸张/内容/备注。
fn blank_detail_template() -> PrinterTpl {
    PrinterTpl {
        id: 0,
        name: String::new(),
        engine_type: None,
        paper_width: None,
        paper_height: None,
        template_content: None,
        remark: None,
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 复制模式深拷贝：名称追加「（副本）」、主键归零并清空审计列，保留引擎/纸张/内容/备注。
///
/// 形参 `source`：源模板；缺失时返回空白模板。
fn deep_copy_for_paste(source: Option<&PrinterTpl>) -> PrinterTpl {
    let Some(source) = source else {
        return blank_detail_template();
    };
    PrinterTpl {
        id: 0,
        name: copy_name(&source.name),
        engine_type: source.engine_type,
        paper_width: source.paper_width,
        paper_height: source.paper_height,
        template_content: source.template_content.clone(),
        remark: source.remark.clone(),
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 按模式从源实体生成详情预填模板。
///
/// 形参 `mode`：目标详情模式；
/// 形参 `source`：源模板（新增为新建弹窗预填，可为 `None` 表示空白新增）。
///
/// 查看/编辑克隆源（缺失视为空白）；新增透传预填（缺失视为空白）；复制深拷贝源并追加
/// 「（副本）」、清空主键。
fn detail_prefill(mode: DetailMode, source: Option<&PrinterTpl>) -> PrinterTpl {
    match mode {
        DetailMode::Add => source.cloned().unwrap_or_else(blank_detail_template),
        DetailMode::Copy => deep_copy_for_paste(source),
        DetailMode::View | DetailMode::Edit => {
            source.cloned().unwrap_or_else(blank_detail_template)
        }
    }
}

/// 详情进入/切换的准备结果：预填实体与已加载的设计器文档。
#[derive(Debug)]
struct PreparedDetail {
    /// 写入设计器会话的预填实体（名称/引擎/纸张/备注/原内容）。
    prefill: PrinterTpl,
    /// 由预填内容加载的设计器文档。
    doc: DesignerDoc,
}

/// 按模式准备详情预填实体并加载设计器文档。
///
/// 形参 `mode`：目标详情模式；
/// 形参 `source`：源模板（新增为预填，可为 `None`）。
///
/// 模板内容解析失败返回带前缀的业务错误，由详情页提示并保持当前视图。
fn prepare_detail_entry(
    mode: DetailMode,
    source: Option<&PrinterTpl>,
) -> Result<PreparedDetail, AppError> {
    let prefill = detail_prefill(mode, source);
    let doc = printer_designer::load_designer_doc(&prefill)?;
    Ok(PreparedDetail { prefill, doc })
}

/// 把列表行交互动作映射为详情模式（OPTI_LABEL 行查看/编辑/复制）。
///
/// 形参 `action`：行交互动作。
fn row_detail_mode(action: RowAction) -> DetailMode {
    match action {
        RowAction::View => DetailMode::View,
        RowAction::Edit => DetailMode::Edit,
        RowAction::Copy => DetailMode::Copy,
    }
}

/// 判断详情模式打开打印弹窗时是否回写 `printAttribute`（VIEW 为只读会话打印）。
///
/// 形参 `mode`：当前详情模式。
pub(crate) fn print_commits_template(mode: DetailMode) -> bool {
    !mode.is_view()
}

/// 构造详情切换/返回确认弹窗规格（危险确认，「继续」在左，「取消」在右）。
///
/// 形参 `action`：动作名（「返回列表」「新增」「复制」），拼接在句尾。
fn detail_leave_confirm(action: &str) -> MessageSpec {
    MessageSpec::danger_confirm(
        "操作确认",
        format!("确认放弃当前内容并{action}?"),
        "继续",
        "当前未保存的内容将丢失",
    )
}

/// 按模式决定切换/返回是否需要确认弹窗；查看态只读无改动可丢失，直接执行。
///
/// 形参 `mode`：当前详情模式；
/// 形参 `action`：动作名。
fn detail_leave_guard_spec(mode: DetailMode, action: &str) -> Option<MessageSpec> {
    if mode.is_view() {
        None
    } else {
        Some(detail_leave_confirm(action))
    }
}

/// 放弃确认弹窗规格：危险确认，「放弃」在左，「取消」在右。
fn detail_revert_confirm() -> MessageSpec {
    MessageSpec::danger_confirm(
        "放弃确认",
        "确认放弃当前所有改动?",
        "放弃",
        "放弃后未保存的改动将丢失",
    )
}

/// 详情删除确认弹窗规格：正文插值模板名称。
///
/// 形参 `name`：待删除模板名称。
fn detail_delete_confirm(name: &str) -> MessageSpec {
    MessageSpec::danger_confirm(
        "删除确认",
        format!("确认删除打印模板「{name}」?"),
        "删除",
        "此操作不可恢复",
    )
}

/// 详情保存结构校验失败弹窗规格：逐行拼接全部错误明细。
///
/// 形参 `errors`：结构校验错误列表（按源顺序）。
fn detail_validation_error_spec(errors: &[ValidationError]) -> MessageSpec {
    let detail = errors
        .iter()
        .map(|error| error.message.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    MessageSpec::error(
        DETAIL_VALIDATE_TITLE,
        format!("{DETAIL_VALIDATE_PREFIX}{detail}"),
    )
}

/// 放弃操作的回退目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevertOutcome {
    /// 查看态无操作（按钮已禁用）。
    Noop,
    /// 新增无源实体可回退，返回列表。
    BackToList,
    /// 复制/编辑回到查看态源实体。
    ViewSource,
}

/// 按模式决定放弃操作的回退目标。
///
/// 形参 `mode`：当前详情模式。
fn revert_outcome(mode: DetailMode) -> RevertOutcome {
    match mode {
        DetailMode::View => RevertOutcome::Noop,
        DetailMode::Add => RevertOutcome::BackToList,
        DetailMode::Copy | DetailMode::Edit => RevertOutcome::ViewSource,
    }
}

/// 校验保存字段：名称 → 引擎 → 内容（对齐源 `handleSave` 的检查顺序）。
///
/// 形参 `name`：模板名称；
/// 形参 `engine`：打印引擎类型；
/// 形参 `content`：序列化后的模板内容。
///
/// 名称与内容按 Java 空白语义判空；通过返回 `Ok(())`，否则返回首条 toast 文案。
fn check_save_fields(
    name: &str,
    engine: Option<PrtToolType>,
    content: Option<&str>,
) -> Result<(), &'static str> {
    if java_is_blank(name) {
        return Err(DETAIL_NAME_EMPTY);
    }
    if engine.is_none() {
        return Err(DETAIL_ENGINE_MISSING);
    }
    if content.is_none_or(java_is_blank) {
        return Err(DETAIL_CONTENT_EMPTY);
    }
    Ok(())
}

/// 组装详情保存草稿：先序列化文档（失败返回带前缀错误），再按名称/引擎/内容校验字段，
/// 最后由 [`model::save_template`] 生成草稿并补齐主键与备注。
///
/// 形参 `doc`：当前设计器文档；
/// 形参 `prefill`：当前会话预填实体（提供名称/引擎/备注/主键）；
/// 形参 `mode`：当前详情模式（仅编辑态携带已持久化主键走更新）。
///
/// 返回的错误字符串可直接作为错误通知展示；`model::save_template` 的错误已含
/// 「模板序列化失败：」前缀，调用方不得重复追加。
fn build_save_draft(
    doc: &DesignerDoc,
    prefill: &PrinterTpl,
    mode: DetailMode,
) -> Result<PrinterTplDraft, String> {
    // 序列化先于字段校验：对齐源先由 getPrinterTpl 导出内容再检查名称/引擎/内容。
    let serialized = model::serialize_panel(doc).map_err(|error| error.to_string())?;
    check_save_fields(
        &prefill.name,
        prefill.engine_type,
        Some(serialized.as_str()),
    )
    .map_err(str::to_owned)?;
    let Some(engine) = prefill.engine_type else {
        // check_save_fields 已拦截，此处仅作类型收窄兜底。
        return Err(DETAIL_ENGINE_MISSING.to_owned());
    };
    let mut draft =
        model::save_template(doc, &prefill.name, engine).map_err(|error| error.to_string())?;
    // 编辑态且源模板已持久化才携带主键（保存后重进编辑继续走更新）；新增/复制走插入。
    draft.id = if mode == DetailMode::Edit && prefill.id > 0 {
        Some(prefill.id)
    } else {
        None
    };
    draft.remark = prefill.remark.clone();
    Ok(draft)
}

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 列表行交互动作：双击查看、右键编辑与右键复制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowAction {
    /// 查看（只读文件弹窗）。
    View,
    /// 编辑（可编辑文件弹窗）。
    Edit,
    /// 复制（名称加「（副本）」并按新增保存）。
    Copy,
}

/// 行交互按引擎类型分流的目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowTarget {
    /// OPTI_LABEL：设计器详情页。
    Designer,
    /// 其他引擎：文件弹窗。
    FileDialog,
}

/// 文件弹窗模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileMode {
    /// 查看：全部字段只读，仅可关闭。
    View,
    /// 编辑：保留源主键更新。
    Edit,
    /// 复制：名称加「（副本）」并按新增插入。
    Copy,
}

impl FileMode {
    /// 返回弹窗标题（对齐源「查看」「编辑」「复制」）。
    fn title(self) -> &'static str {
        match self {
            Self::View => "查看",
            Self::Edit => "编辑",
            Self::Copy => "复制",
        }
    }

    /// 把行交互动作映射为文件弹窗模式。
    ///
    /// 形参 `action`：行交互动作。
    fn from_row_action(action: RowAction) -> Self {
        match action {
            RowAction::View => Self::View,
            RowAction::Edit => Self::Edit,
            RowAction::Copy => Self::Copy,
        }
    }
}

/// 新建模板表单草稿：宽度与高度保留原始文本，提交时统一校验。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CreateForm {
    /// 选中的引擎类型；`None` 表示未选择。
    engine: Option<PrtToolType>,
    /// 模板名称原始输入。
    name: String,
    /// 纸张宽度原始输入。
    paper_width: String,
    /// 纸张高度原始输入。
    paper_height: String,
    /// 是否已选择并复制模板文件。
    file_selected: bool,
    /// 备注原始输入。
    remark: String,
}

/// 新建模板校验通过后的值。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CreateParsed {
    /// 引擎类型。
    engine: PrtToolType,
    /// 模板名称。
    name: String,
    /// 纸张宽度（空白为 `None`）。
    paper_width: Option<i32>,
    /// 纸张高度（空白为 `None`）。
    paper_height: Option<i32>,
    /// 备注。
    remark: String,
}

/// 文件弹窗表单草稿。
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileForm {
    /// 只读引擎类型。
    engine: Option<PrtToolType>,
    /// 模板名称原始输入。
    name: String,
    /// 纸张宽度原始输入。
    paper_width: String,
    /// 纸张高度原始输入。
    paper_height: String,
    /// 备注原始输入。
    remark: String,
    /// 当前模板文件路径（已持久化或新复制）。
    content_path: Option<String>,
}

/// 文件弹窗校验通过后的值。
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileParsed {
    /// 引擎类型。
    engine: PrtToolType,
    /// 模板名称。
    name: String,
    /// 纸张宽度（空白为 `None`）。
    paper_width: Option<i32>,
    /// 纸张高度（空白为 `None`）。
    paper_height: Option<i32>,
    /// 备注。
    remark: String,
    /// 模板文件路径。
    content_path: String,
}

/// 文件弹窗按模式预填的表单值。
#[derive(Debug, Clone, PartialEq, Eq)]
struct FilePrefill {
    /// 模板名称（复制模式追加「（副本）」）。
    name: String,
    /// 引擎类型。
    engine: Option<PrtToolType>,
    /// 纸张宽度文本。
    paper_width: String,
    /// 纸张高度文本。
    paper_height: String,
    /// 备注。
    remark: String,
    /// 模板文件路径。
    content_path: Option<String>,
}

/// 解析纸张尺寸输入：Java 空白视为未填写，其余按 Java trim 语义解析 32 位整数。
///
/// 形参 `text`：宽度或高度原始输入。
fn parse_paper_size(text: &str) -> Result<Option<i32>, ()> {
    if java_is_blank(text) {
        return Ok(None);
    }
    java_trim(text).parse::<i32>().map(Some).map_err(|_| ())
}

/// 校验新建模板表单，按引擎、名称、尺寸、文件的顺序收集错误。
///
/// 形参 `form`：新建模板表单草稿。
///
/// 基础字段（引擎/名称/尺寸）任一不合法时只返回基础错误，与源表单校验通过后才检查文件
/// 的行为一致；尺寸非法只报一条「纸张尺寸必须为数字」。OPTI_LABEL 引擎不要求文件。
fn validate_create_form(form: &CreateForm) -> Result<CreateParsed, Vec<String>> {
    let mut errors = Vec::new();
    if form.engine.is_none() {
        errors.push("请选择引擎类型".to_owned());
    }
    if java_is_blank(&form.name) {
        errors.push("模板名称不能为空".to_owned());
    }
    let width = parse_paper_size(&form.paper_width);
    let height = parse_paper_size(&form.paper_height);
    if width.is_err() || height.is_err() {
        errors.push("纸张尺寸必须为数字".to_owned());
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let Some(engine) = form.engine else {
        return Err(vec!["请选择引擎类型".to_owned()]);
    };
    if engine != PrtToolType::OptiLabel && !form.file_selected {
        return Err(vec!["请先选择文件".to_owned()]);
    }
    Ok(CreateParsed {
        engine,
        name: form.name.clone(),
        paper_width: width.ok().flatten(),
        paper_height: height.ok().flatten(),
        remark: form.remark.clone(),
    })
}

/// 校验文件弹窗表单：引擎存在、名称必填、尺寸为数字且模板文件已选择。
///
/// 形参 `form`：文件弹窗表单草稿。
///
/// 引擎类型来自库中既有行，仅当库值无法识别时为 `None`，此时无法保存并提示修正；
/// 基础字段通过后才检查模板文件是否已选择。
fn validate_file_form(form: &FileForm) -> Result<FileParsed, Vec<String>> {
    let mut errors = Vec::new();
    if form.engine.is_none() {
        errors.push(TPL_ENGINE_MISSING.to_owned());
    }
    if java_is_blank(&form.name) {
        errors.push("模板名称不能为空".to_owned());
    }
    let width = parse_paper_size(&form.paper_width);
    let height = parse_paper_size(&form.paper_height);
    if width.is_err() || height.is_err() {
        errors.push("纸张尺寸必须为数字".to_owned());
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let Some(engine) = form.engine else {
        return Err(vec![TPL_ENGINE_MISSING.to_owned()]);
    };
    let Some(content_path) = form
        .content_path
        .as_deref()
        .filter(|path| !java_is_blank(path))
        .map(str::to_owned)
    else {
        return Err(vec!["请先选择文件".to_owned()]);
    };
    Ok(FileParsed {
        engine,
        name: form.name.clone(),
        paper_width: width.ok().flatten(),
        paper_height: height.ok().flatten(),
        remark: form.remark.clone(),
        content_path,
    })
}

/// 按模式从源模板预填文件弹窗表单。
///
/// 形参 `mode`：文件弹窗模式；
/// 形参 `source`：源打印模板。
///
/// 复制模式名称追加「（副本）」，其余字段与源一致；可空字段回落空串/`None`。
fn file_prefill(mode: FileMode, source: &PrinterTpl) -> FilePrefill {
    FilePrefill {
        name: if mode == FileMode::Copy {
            copy_name(&source.name)
        } else {
            source.name.clone()
        },
        engine: source.engine_type,
        paper_width: source
            .paper_width
            .map(|value| value.to_string())
            .unwrap_or_default(),
        paper_height: source
            .paper_height
            .map(|value| value.to_string())
            .unwrap_or_default(),
        remark: source.remark.clone().unwrap_or_default(),
        content_path: source.template_content.clone(),
    }
}

/// 返回全部引擎类型的枚举名，顺序与编码升序一致（下标即可回查类型）。
fn engine_names() -> Vec<&'static str> {
    PrtToolType::ALL
        .iter()
        .map(|engine| engine.as_str())
        .collect()
}

/// 把引擎下拉下标还原为引擎类型；-1 或越界返回 `None`。
///
/// 形参 `index`：下拉选中下标。
fn engine_from_index(index: i32) -> Option<PrtToolType> {
    usize::try_from(index)
        .ok()
        .and_then(|index| PrtToolType::ALL.get(index).copied())
}

/// 引擎类型展示文本：合法值取枚举名，库中非法值显示空串。
///
/// 形参 `engine`：引擎类型。
fn engine_text(engine: Option<PrtToolType>) -> String {
    engine
        .map(|engine| engine.as_str().to_owned())
        .unwrap_or_default()
}

/// 按引擎类型判断行交互目标。
///
/// 形参 `engine`：行模板的引擎类型。
fn row_target(engine: Option<PrtToolType>) -> RowTarget {
    if engine == Some(PrtToolType::OptiLabel) {
        RowTarget::Designer
    } else {
        RowTarget::FileDialog
    }
}

/// 打印模板展示名称：列表与测试打印标题共用同一来源。
///
/// 形参 `template`：打印模板。
fn template_display_name(template: &PrinterTpl) -> String {
    template.name.clone()
}

/// 构造测试打印弹窗标题 `测试打印 - {name}`。
///
/// 形参 `template`：打印模板。
fn print_dialog_title(template: &PrinterTpl) -> String {
    format!("测试打印 - {}", template_display_name(template))
}

/// 复制模式名称：源名称追加全角括号「（副本）」。
///
/// 形参 `name`：源模板名称。
fn copy_name(name: &str) -> String {
    format!("{name}（副本）")
}

/// 解析测试打印数据 JSON：空/空白文本返回空列表，否则必须是对象数组。
///
/// 形参 `json`：多行 JSON 文本。
///
/// 失败返回带前缀的完整提示文案；元素非对象同样视为解析失败（对齐源按
/// `List<Map<String,Object>>` 反序列化的行为）。值类型保留 JSON 类型。
fn parse_print_datas(json: &str) -> Result<Vec<PrintData>, String> {
    if java_is_blank(json) {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<PrintData>>(json)
        .map_err(|error| format!("{TPL_JSON_ERROR_PREFIX}{error}"))
}

/// 模板文件复制目录：数据目录下的 `templates`（正常安装布局等价于源 `./data/templates`）。
///
/// 形参 `data_dir`：应用数据目录。
fn templates_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("templates")
}

/// 把选中的模板文件复制到模板目录，保持原文件名并覆盖同名文件。
///
/// 形参 `source`：用户选择的源文件路径；
/// 形参 `templates_dir`：目标模板目录（不存在时创建）。
///
/// 源文件已在目标路径时视为同名覆盖并直接成功（对齐 Java `Files.copy` 同文件语义）；
/// 返回复制后的目标路径，失败返回底层错误文案。
fn copy_template_file(source: &Path, templates_dir: &Path) -> Result<PathBuf, String> {
    let Some(name) = source.file_name() else {
        return Err("源文件名为空".to_owned());
    };
    fs::create_dir_all(templates_dir).map_err(|error| error.to_string())?;
    let target = templates_dir.join(name);
    let same_file = source == target
        || (target.is_file()
            && fs::canonicalize(source)
                .ok()
                .zip(fs::canonicalize(&target).ok())
                .is_some_and(|(source_path, target_path)| source_path == target_path));
    if !same_file {
        fs::copy(source, &target).map_err(|error| error.to_string())?;
    }
    Ok(target)
}

/// 模板文件展示标签：空白/缺失显示「未选择文件」，否则显示文件名（无文件名回落路径）。
///
/// 形参 `path`：模板文件路径。
fn file_label(path: Option<&str>) -> String {
    match path.filter(|path| !java_is_blank(path)) {
        Some(path) => Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_owned()),
        None => TPL_FILE_UNSELECTED.to_owned(),
    }
}

/// 本机打印机名称按字典序排序。
///
/// 形参 `names`：打印机枚举结果。
fn sort_printers(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names
}

/// 计算「测试打印」入口是否可用：恰好选中一行且没有在途打印。
///
/// 形参 `selected`：当前选中行数；
/// 形参 `in_flight`：是否有测试打印正在后台执行。
fn can_test_print_entry(selected: usize, in_flight: bool) -> bool {
    selected == 1 && !in_flight
}

/// 按下拉下标取测试打印目标打印机名称。
///
/// 形参 `printers`：已加载并排序的打印机名称；
/// 形参 `index`：Slint 下拉下标，`-1` 或越界表示未选择。
fn selected_test_printer(printers: &[String], index: i32) -> Option<&str> {
    usize::try_from(index)
        .ok()
        .and_then(|index| printers.get(index))
        .map(String::as_str)
}

/// 构造列表批量删除确认弹窗规格：正文插值数量，危险按钮「删除」。
///
/// 形参 `count`：待删除模板数量。
fn delete_confirm(count: usize) -> MessageSpec {
    MessageSpec::danger_confirm(
        "删除确认",
        format!("确定要删除选中的 {count} 个打印模板吗?"),
        "删除",
        "此操作不可恢复",
    )
}

/// 构造测试打印请求：保留 JSON 值类型的打印数据行，按引擎写入模板内容字段。
///
/// 形参 `template`：打印模板（引擎类型与模板内容）；
/// 形参 `printer`：目标打印机名称；
/// 形参 `datas`：已解析的打印数据行。
///
/// OPTI_LABEL 的模板内容（PrintPanel JSON）写入 `json_data`，其他引擎的文件路径写入
/// `temp_path`；不关联识别号（对齐源测试打印入口）。
fn build_test_print_request(
    template: &PrinterTpl,
    printer: &str,
    datas: Vec<PrintData>,
) -> PrintRequest {
    let mut request = PrintRequest {
        prt_tool_type: template.engine_type.map(PrtToolType::code),
        print_service_name: Some(printer.to_owned()),
        print_datas: Some(datas),
        ocr_no: None,
        ..PrintRequest::default()
    };
    match template.engine_type {
        Some(PrtToolType::OptiLabel) => {
            request.json_data = Some(ContentValue::Text(
                template.template_content.clone().unwrap_or_default(),
            ));
        }
        _ => {
            request.temp_path = template.template_content.clone();
        }
    }
    request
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

/// 构建打印模板列表列定义（不含表格内置勾选列）。
///
/// 列顺序与源列表一致：模板名称、引擎类型、纸张宽度(mm)、纸张高度(mm)、备注与四列审计；
/// 全部列可排序，排序键与仓储白名单一致。最小宽取源 `TableUtils` 像素值
/// （业务列字符数 × 15 + 40；审计用户 110、时间 170），`stretch` 取同值复现源按最小宽平铺。
fn table_columns() -> Vec<TableColumn> {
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
        column("name", "模板名称", 100, CellAlign::Left, CellKind::Text),
        column(
            "engine_type",
            "引擎类型",
            100,
            CellAlign::Center,
            CellKind::Text,
        ),
        column(
            "paper_width",
            "纸张宽度(mm)",
            130,
            CellAlign::Center,
            CellKind::Number,
        ),
        column(
            "paper_height",
            "纸张高度(mm)",
            130,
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

/// 把打印模板转换为表格行模型。
///
/// 形参 `template`：打印模板；
/// 形参 `selected`：该行是否已勾选。
fn table_row(template: &PrinterTpl, selected: bool) -> TableRow {
    let size_text = |value: Option<i32>| value.map(|value| value.to_string()).unwrap_or_default();
    let cells = vec![
        table_cell(template_display_name(template), CellKind::Text),
        table_cell(engine_text(template.engine_type), CellKind::Text),
        table_cell(size_text(template.paper_width), CellKind::Number),
        table_cell(size_text(template.paper_height), CellKind::Number),
        table_cell(template.remark.clone().unwrap_or_default(), CellKind::Text),
        table_cell(template.created_by.clone(), CellKind::Text),
        table_cell(template.created_at.clone(), CellKind::DateTime),
        table_cell(template.updated_by.clone(), CellKind::Text),
        table_cell(template.updated_at.clone(), CellKind::DateTime),
    ];
    TableRow {
        id: to_slint_id(template.id),
        selected,
        cells: ModelRc::new(VecModel::from(cells)),
    }
}

/// 把当前页打印模板与勾选集合转换为行模型列表。
///
/// 形参 `items`：当前页打印模板；
/// 形参 `table`：分页表格状态（提供当前页勾选行编号）。
fn rows_from_items(items: &[PrinterTpl], table: &PagedTableState) -> Vec<TableRow> {
    let selected = table.selected_ids();
    items
        .iter()
        .map(|item| table_row(item, selected.contains(&item.id)))
        .collect()
}

/// 把字符串列表转换为 Slint 下拉选项模型（值与标签同文本）。
///
/// 形参 `labels`：选项文本列表。
fn combo_model(labels: Vec<String>) -> ModelRc<SlintComboItem> {
    let items: Vec<SlintComboItem> = labels
        .into_iter()
        .map(|label| {
            let value: SharedString = label.as_str().into();
            SlintComboItem {
                value,
                label: label.into(),
            }
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

/// 构建引擎类型下拉模型：7 项枚举名，顺序与编码升序一致。
fn engine_items_model() -> ModelRc<SlintComboItem> {
    combo_model(engine_names().into_iter().map(str::to_owned).collect())
}

/// 构造空的下拉选项模型。
fn empty_combo_items() -> ModelRc<SlintComboItem> {
    ModelRc::new(VecModel::from(Vec::<SlintComboItem>::new()))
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

/// 新建模板弹窗会话：已复制的模板文件与文件选择令牌。
struct CreateSession {
    /// 已复制到模板目录的文件路径；尚未选择时为 `None`。
    copied_path: Option<PathBuf>,
    /// 最近一次文件选择令牌，用于丢弃已关闭弹窗的迟到复制结果。
    copy_token: u64,
}

/// 文件弹窗会话：模式、目标主键、引擎与当前模板文件。
struct FileSession {
    /// 弹窗模式。
    mode: FileMode,
    /// 更新目标主键；编辑为 `Some`，复制为 `None`。
    id: Option<i64>,
    /// 只读引擎类型（用于保存草稿）。
    engine: Option<PrtToolType>,
    /// 当前模板文件路径（已持久化或新复制）。
    content_path: Option<String>,
    /// 最近一次文件选择令牌，用于丢弃已关闭弹窗的迟到复制结果。
    copy_token: u64,
}

/// 测试打印弹窗会话：请求令牌、待打印模板与本机打印机名称。
struct PrintSession {
    /// 打印机枚举请求令牌，用于丢弃关闭后迟到的结果。
    token: u64,
    /// 待打印模板。
    template: PrinterTpl,
    /// 已加载并排序的本机打印机名称（下标与下拉一致）。
    printers: Vec<String>,
    /// 打印机枚举是否仍在进行（期间禁用确认，避免把「未加载」误判为「未选择」）。
    printers_loading: bool,
}

/// 文件复制目标弹窗：新建模板或文件弹窗。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyTarget {
    /// 新建模板弹窗。
    Create,
    /// 文件弹窗。
    File,
}

/// 设计器详情会话：当前模式、源实体、预填元信息、会话令牌与在途标记。
struct DetailSession {
    /// 会话令牌：用于丢弃被替换会话的旧保存/删除回调。
    token: u64,
    /// 当前详情模式。
    mode: DetailMode,
    /// 源实体（查看/编辑/复制的母本；新增为新建弹窗预填，可为 `None`）。
    source: Option<PrinterTpl>,
    /// 当前会话预填：提供名称/引擎/备注/主键与原模板内容。
    prefill: PrinterTpl,
    /// 是否有保存任务在途。
    saving: bool,
    /// 是否有详情删除任务在途。
    deleting: bool,
}

/// 打印模板管理页控制器：列表分页状态、当前页模板、三个弹窗会话与设计器详情会话。
pub struct PrinterTplPage {
    /// 启动流控制器弱引用，避免控制器与页面缓存形成引用环。
    controller: Weak<StartupController>,
    /// 分页表格状态（页码、页大小、排序与选中集合）。
    table: RefCell<PagedTableState>,
    /// 当前页打印模板，用于行分流与测试打印取实体。
    items: RefCell<Vec<PrinterTpl>>,
    /// 列表查询请求令牌，用于丢弃乱序或跨实例的旧结果。
    load_token: Cell<u64>,
    /// 是否已完成首次加载：cacheable 页 `activate` 首次加载后幂等（对齐 UI 契约）。
    loaded: Cell<bool>,
    /// 测试打印是否在途：打印期间禁用入口，避免后台并发派发。
    print_in_flight: Cell<bool>,
    /// 新建模板弹窗会话；未打开时为 `None`。
    create_session: RefCell<Option<CreateSession>>,
    /// 文件弹窗会话；未打开时为 `None`。
    file_session: RefCell<Option<FileSession>>,
    /// 测试打印弹窗会话；未打开时为 `None`。
    print_session: RefCell<Option<PrintSession>>,
    /// 设计器控制器（首次打开详情时创建，页面重建时随页面释放）。
    designer: RefCell<Option<Rc<DesignerController>>>,
    /// 当前设计器详情会话；显示列表时为 `None`，草稿随缓存页保留。
    detail: RefCell<Option<DetailSession>>,
}

impl PrinterTplPage {
    /// 按模式进入/切换详情：准备预填与文档、创建/复用设计器并刷新工具栏。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `mode`：目标详情模式；
    /// 形参 `source`：源模板（新增为新建弹窗预填，可为 `None` 表示空白新增）。
    ///
    /// 模板内容加载失败返回错误且不改变当前会话，由调用方提示；成功时打开设计器并写回
    /// 详情会话（新会话令牌使旧保存/删除回调失效）。
    fn apply_detail_mode(
        &self,
        controller: &Rc<StartupController>,
        mode: DetailMode,
        source: Option<PrinterTpl>,
    ) -> Result<(), AppError> {
        let prepared = prepare_detail_entry(mode, source.as_ref())?;
        let Some(window) = controller.window.upgrade() else {
            return Ok(());
        };
        // 先复制现有句柄再按需创建，避免 RefCell 借用重叠。
        let existing = self.designer.borrow().clone();
        let designer = existing.unwrap_or_else(|| {
            let designer = DesignerController::create(Rc::downgrade(controller));
            *self.designer.borrow_mut() = Some(Rc::clone(&designer));
            designer
        });
        designer.open_doc(prepared.doc, mode.is_view());
        *self.detail.borrow_mut() = Some(DetailSession {
            token: next_request_token(),
            mode,
            source,
            prefill: prepared.prefill,
            saving: false,
            deleting: false,
        });
        self.render_detail_state(&window);
        // 工具栏点击后焦点留在按钮上，把焦点交还设计器根使快捷键立即可用。
        designer.request_focus();
        Ok(())
    }

    /// 回到列表视图：结束详情会话、关闭设计器（实例保留复用）并显式刷新列表。
    ///
    /// 形参 `controller`：启动流控制器。
    ///
    /// 缓存页 `activate` 首次加载后幂等，但源 `showList` 每次切回都刷新列表，因此详情
    /// 返回/删除后在此显式重查；列表分页/排序/选中状态保存在控制器中不随切换丢失。
    fn show_list(&self, controller: &Rc<StartupController>) {
        *self.detail.borrow_mut() = None;
        if let Some(designer) = self.designer.borrow().as_ref() {
            designer.close();
        }
        if let Some(window) = controller.window.upgrade() {
            self.render_detail_state(&window);
        }
        self.reload(controller);
    }

    /// 把详情工具栏可用态与只读提示同步到 Slint 全局。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `PrinterTplPageState`。
    ///
    /// 保存/删除在途期间整体禁用工具栏：源为同步调用天然互斥，Rust 后台任务期间需阻止
    /// 重复派发与切换导致的结果丢弃。
    fn render_detail_state(&self, window: &AppWindow) {
        let global = window.global::<PrinterTplPageState>();
        let detail = self.detail.borrow();
        let Some(session) = detail.as_ref() else {
            global.set_detail_visible(false);
            global.set_readonly_hint_visible(false);
            global.set_add_enabled(false);
            global.set_copy_enabled(false);
            global.set_edit_enabled(false);
            global.set_save_enabled(false);
            global.set_revert_enabled(false);
            global.set_delete_enabled(false);
            global.set_print_enabled(false);
            global.set_back_enabled(false);
            return;
        };
        let busy = session.saving || session.deleting;
        let designer_ready = self.designer.borrow().is_some();
        let toolbar = detail_toolbar_state(
            session.mode,
            has_persisted_source(session.source.as_ref()),
            designer_ready,
        );
        global.set_detail_visible(true);
        global.set_readonly_hint_visible(session.mode.is_view());
        global.set_add_enabled(toolbar.add && !busy);
        global.set_copy_enabled(toolbar.copy && !busy);
        global.set_edit_enabled(toolbar.edit && !busy);
        global.set_save_enabled(toolbar.save && !busy);
        global.set_revert_enabled(toolbar.revert && !busy);
        global.set_delete_enabled(toolbar.delete && !busy);
        global.set_print_enabled(toolbar.print && !busy);
        global.set_back_enabled(toolbar.back && !busy);
    }

    /// 发起一次分页查询：在后台线程调用服务，结果回界面线程路由。
    ///
    /// 形参 `controller`：启动流控制器，提供配置服务与后台任务入口。
    fn reload(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let Some(service) = tpl_service(controller) else {
            window.global::<PrinterTplPageState>().set_loading(false);
            return;
        };
        let query = self.table.borrow().query();
        let token = next_request_token();
        self.load_token.set(token);
        window.global::<PrinterTplPageState>().set_loading(true);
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
        result: Result<PageResult<PrinterTpl>, AppError>,
    ) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        match result {
            Ok(page) => {
                let ids: Vec<i64> = page.content.iter().map(|item| item.id).collect();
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
                window.global::<PrinterTplPageState>().set_loading(false);
                self.sync_table(&window);
            }
            Err(error) => {
                window.global::<PrinterTplPageState>().set_loading(false);
                self.sync_table(&window);
                controller.toast(ToastKind::Error, error.to_string());
            }
        }
    }

    /// 把分页表格状态与当前页行模型同步到 Slint 全局 `PrinterTplPageState`。
    ///
    /// 形参 `window`：主窗口实例，用于访问页面全局。
    fn sync_table(&self, window: &AppWindow) {
        let global = window.global::<PrinterTplPageState>();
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
        // 测试打印仅对单选行启用，且在途打印期间禁用（避免后台并发派发）。
        global.set_can_test_print(can_test_print_entry(
            table.selected_ids().len(),
            self.print_in_flight.get(),
        ));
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

    /// 打开新建模板弹窗并写入初始空白状态。
    ///
    /// 形参 `controller`：启动流控制器。
    fn open_create(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        if self.create_session.borrow().is_some() {
            return;
        }
        let global = window.global::<PrinterTplCreateState>();
        global.set_engine_items(engine_items_model());
        global.set_engine_index(-1);
        global.set_name("".into());
        global.set_paper_width("".into());
        global.set_paper_height("".into());
        global.set_file_label(TPL_FILE_UNSELECTED.into());
        global.set_remark("".into());
        global.set_errors(empty_errors());
        *self.create_session.borrow_mut() = Some(CreateSession {
            copied_path: None,
            copy_token: 0,
        });
        open_layer(controller, DialogLayer::PrinterTplCreate);
    }

    /// 打开非 OPTI_LABEL 模板的文件弹窗并按模式预填。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `mode`：文件弹窗模式；
    /// 形参 `template`：源打印模板。
    fn open_file(&self, controller: &Rc<StartupController>, mode: FileMode, template: PrinterTpl) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        if self.file_session.borrow().is_some() {
            return;
        }
        let prefill = file_prefill(mode, &template);
        let id = if mode == FileMode::Edit {
            Some(template.id)
        } else {
            None
        };
        *self.file_session.borrow_mut() = Some(FileSession {
            mode,
            id,
            engine: prefill.engine,
            content_path: prefill.content_path.clone(),
            copy_token: 0,
        });
        let global = window.global::<PrinterTplFileState>();
        global.set_title(mode.title().into());
        global.set_view_mode(mode == FileMode::View);
        global.set_engine_text(engine_text(prefill.engine).into());
        global.set_name(prefill.name.into());
        global.set_paper_width(prefill.paper_width.into());
        global.set_paper_height(prefill.paper_height.into());
        global.set_remark(prefill.remark.into());
        global.set_file_label(file_label(prefill.content_path.as_deref()).into());
        global.set_errors(empty_errors());
        open_layer(controller, DialogLayer::PrinterTplFile);
    }

    /// 打开测试打印弹窗并异步加载本机打印机名称。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `template`：待打印模板。
    ///
    /// 打印机枚举在后台执行，结果以会话令牌校验后写入下拉；枚举期间弹窗标记加载中并禁用
    /// 确认，避免慢枚举被误判为「请选择打印机」；关闭弹窗后迟到结果丢弃。
    fn open_print(&self, controller: &Rc<StartupController>, template: PrinterTpl) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        if self.print_session.borrow().is_some() || self.print_in_flight.get() {
            return;
        }
        let token = next_request_token();
        *self.print_session.borrow_mut() = Some(PrintSession {
            token,
            template: template.clone(),
            printers: Vec::new(),
            printers_loading: true,
        });
        let global = window.global::<PrinterTplPrintState>();
        global.set_title(print_dialog_title(&template).into());
        global.set_printer_items(empty_combo_items());
        global.set_printer_index(-1);
        global.set_printers_loading(true);
        global.set_data_json("".into());
        global.set_errors(empty_errors());
        open_layer(controller, DialogLayer::PrinterTplPrint);
        let lister = Arc::clone(&controller.context.printer_lister);
        controller.spawn_task(
            move || -> Result<Vec<String>, AppError> {
                Ok(sort_printers(lister.list_printer_names()))
            },
            move |controller, result| {
                deliver_printer_names(controller, token, result.unwrap_or_default())
            },
        );
    }
}

impl PageController for PrinterTplPage {
    /// 首次进入页面时刷新列表并重写列定义；后续激活幂等（cacheable 页契约）。
    ///
    /// 详情切换/返回、保存与删除等本页操作会主动调用
    /// [`PrinterTplPage::reload`]/[`PrinterTplPage::show_list`] 刷新列表；重新激活时按详情
    /// 会话同步工具栏与可见态，草稿随缓存页保留。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let global = window.global::<PrinterTplPageState>();
        global.set_columns(ModelRc::new(VecModel::from(table_columns())));
        self.render_detail_state(&window);
        if self.loaded.replace(true) {
            return;
        }
        self.reload(&controller);
    }

    /// 以 `&dyn Any` 暴露自身，供当前页下转型访问。
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 创建打印模板管理页控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<PrinterTplPage> {
    Rc::new(PrinterTplPage {
        controller: Rc::downgrade(controller),
        table: RefCell::new(PagedTableState::new()),
        items: RefCell::new(Vec::new()),
        load_token: Cell::new(0),
        loaded: Cell::new(false),
        print_in_flight: Cell::new(false),
        create_session: RefCell::new(None),
        file_session: RefCell::new(None),
        print_session: RefCell::new(None),
        designer: RefCell::new(None),
        detail: RefCell::new(None),
    })
}

/// 在页面缓存中访问打印模板页控制器（不要求其为当前页）。
///
/// 形参 `controller`：启动流控制器，提供页面缓存；
/// 形参 `f`：拿到打印模板页控制器后执行的闭包；闭包内不得再借用会话状态。
fn with_printer_page<R>(
    controller: &Rc<StartupController>,
    f: impl FnOnce(&PrinterTplPage) -> R,
) -> Option<R> {
    with_cached_page::<PrinterTplPage, R>(controller, PageId::PrinterTpl, f)
}

/// 取得打印模板服务；配置服务尚未就绪时提示错误通知并返回 `None`。
///
/// 形参 `controller`：启动流控制器。
fn tpl_service(controller: &Rc<StartupController>) -> Option<Arc<PrinterTplService>> {
    let service = controller
        .context
        .config_services
        .get()
        .map(|services| Arc::clone(&services.printer_tpl));
    if service.is_none() {
        controller.toast(ToastKind::Error, "配置服务尚未就绪");
    }
    service
}

/// 把分页列表查询结果投递到当前打印模板页实例；令牌不匹配或页面已切换时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起查询时的请求令牌；
/// 形参 `result`：后台查询结果。
fn deliver_page_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<PageResult<PrinterTpl>, AppError>,
) {
    let _ = with_printer_page(controller, move |page: &PrinterTplPage| {
        if page.load_token.get() != token {
            return;
        }
        page.handle_page_result(controller, result);
    });
}

/// 把打印机枚举结果投递到仍匹配会话令牌的测试打印弹窗。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起枚举时的会话令牌；
/// 形参 `names`：已排序的本机打印机名称。
fn deliver_printer_names(controller: &Rc<StartupController>, token: u64, names: Vec<String>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let applied = with_printer_page(controller, |page: &PrinterTplPage| {
        let mut session = page.print_session.borrow_mut();
        match session.as_mut() {
            Some(session) if session.token == token => {
                session.printers = names.clone();
                session.printers_loading = false;
                true
            }
            _ => false,
        }
    });
    if applied != Some(true) {
        return;
    }
    let global = window.global::<PrinterTplPrintState>();
    global.set_printers_loading(false);
    global.set_printer_items(combo_model(names));
}

/// 把分页或选中状态变化同步到表格全局并检查窗口可用性。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `f`：拿到页面后执行的状态变更。
fn with_table_page(
    controller: &Rc<StartupController>,
    f: impl FnOnce(&PrinterTplPage, &AppWindow),
) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_printer_page(controller, move |page: &PrinterTplPage| {
        f(page, &window);
    });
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
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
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
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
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
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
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
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
        let changed = page.table.borrow_mut().jump_to_page(text);
        if changed {
            page.reload(controller);
        }
    });
}

/// 工具栏「新增」：打开新建模板弹窗。
///
/// 形参 `controller`：启动流控制器。
fn request_add(controller: &Rc<StartupController>) {
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
        page.open_create(controller);
    });
}

/// 工具栏「删除」：弹出批量删除确认，确认后删除勾选行。
///
/// 形参 `controller`：启动流控制器。
fn request_delete(controller: &Rc<StartupController>) {
    let Some(ids) = with_printer_page(controller, |page: &PrinterTplPage| {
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
        delete_confirm(count),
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
        move || service.delete_many(&ids),
        move |controller, result| match result {
            Ok(_) => {
                controller.toast(ToastKind::Success, format!("已删除 {count} 个打印模板"));
                let _ = with_printer_page(controller, |page: &PrinterTplPage| {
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

/// 工具栏「测试打印」：仅单选行时打开测试打印弹窗。
///
/// 形参 `controller`：启动流控制器。
fn request_test_print(controller: &Rc<StartupController>) {
    let allowed = with_printer_page(controller, |page: &PrinterTplPage| {
        !page.print_in_flight.get()
    });
    if allowed != Some(true) {
        return;
    }
    let Some(selected) = with_printer_page(controller, |page: &PrinterTplPage| {
        let ids = page.table.borrow().selected_ids();
        if ids.len() == 1 {
            ids.first().copied()
        } else {
            None
        }
    }) else {
        return;
    };
    let Some(id) = selected else {
        return;
    };
    let template = with_printer_page(controller, |page: &PrinterTplPage| {
        page.items
            .borrow()
            .iter()
            .find(|template| template.id == id)
            .cloned()
    })
    .flatten();
    let Some(template) = template else {
        return;
    };
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
        page.open_print(controller, template);
    });
}

/// 行交互按引擎分流：OPTI_LABEL 进入设计器详情，其他引擎打开文件弹窗。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row_id`：界面回传的行编号；
/// 形参 `action`：查看/编辑/复制。
fn open_row_action(controller: &Rc<StartupController>, row_id: i32, action: RowAction) {
    let Some(id) = from_slint_id(row_id) else {
        return;
    };
    let template = with_printer_page(controller, |page: &PrinterTplPage| {
        page.items
            .borrow()
            .iter()
            .find(|template| template.id == id)
            .cloned()
    })
    .flatten();
    let Some(template) = template else {
        return;
    };
    match row_target(template.engine_type) {
        RowTarget::Designer => {
            // 查看/编辑直接进入对应模式；复制由详情预填深拷贝（名称加副本、id 清空）。
            switch_detail_mode(controller, row_detail_mode(action), Some(template));
        }
        RowTarget::FileDialog => {
            let mode = FileMode::from_row_action(action);
            let _ = with_printer_page(controller, |page: &PrinterTplPage| {
                page.open_file(controller, mode, template);
            });
        }
    }
}

/// 按模式切换详情；加载失败时提示错误并保持当前视图。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `mode`：目标详情模式；
/// 形参 `source`：源模板（新增为预填，可为 `None`）。
fn switch_detail_mode(
    controller: &Rc<StartupController>,
    mode: DetailMode,
    source: Option<PrinterTpl>,
) -> bool {
    let Some(result) = with_printer_page(controller, |page: &PrinterTplPage| {
        page.apply_detail_mode(controller, mode, source)
    }) else {
        return false;
    };
    match result {
        Ok(()) => true,
        Err(error) => {
            controller.toast(ToastKind::Error, error.to_string());
            false
        }
    }
}

/// 详情切换/返回目标动作，用于确认弹窗确认后执行。
#[derive(Clone, Copy)]
enum DetailLeaveIntent {
    /// 返回列表。
    Back,
    /// 切换到新增模式。
    Add,
    /// 切换到复制模式。
    Copy,
}

/// 非查看态执行切换/退出类操作前的统一确认；查看态直接执行。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `action`：动作名（「返回列表」「新增」「复制」）；
/// 形参 `intent`：确认后执行的动作。
fn run_detail_leave_guard(
    controller: &Rc<StartupController>,
    action: &str,
    intent: DetailLeaveIntent,
) {
    let info = with_printer_page(controller, |page: &PrinterTplPage| {
        page.detail.borrow().as_ref().map(|session| {
            (
                session.token,
                session.mode,
                session.saving,
                session.deleting,
            )
        })
    })
    .flatten();
    let Some((token, mode, saving, deleting)) = info else {
        return;
    };
    // 后台保存在途期间不得切换（结果会落到已替换的会话上）。
    if saving || deleting {
        return;
    }
    let Some(spec) = detail_leave_guard_spec(mode, action) else {
        execute_detail_leave_intent(controller, intent);
        return;
    };
    open_message(
        controller,
        spec,
        Some(Box::new(move |controller| {
            let current = with_printer_page(controller, |page: &PrinterTplPage| {
                page.detail.borrow().as_ref().map(|session| session.token)
            })
            .flatten();
            if current != Some(token) {
                return;
            }
            execute_detail_leave_intent(controller, intent);
        })),
    );
}

/// 执行详情离开动作：返回列表、进入新增或进入复制。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `intent`：离开动作。
fn execute_detail_leave_intent(controller: &Rc<StartupController>, intent: DetailLeaveIntent) {
    match intent {
        DetailLeaveIntent::Back => {
            let _ = with_printer_page(controller, |page: &PrinterTplPage| {
                page.show_list(controller);
            });
        }
        DetailLeaveIntent::Add => {
            switch_detail_mode(controller, DetailMode::Add, None);
        }
        DetailLeaveIntent::Copy => {
            let source = with_printer_page(controller, |page: &PrinterTplPage| {
                page.detail
                    .borrow()
                    .as_ref()
                    .and_then(|session| session.source.clone())
            })
            .flatten();
            if let Some(source) = source
                && has_persisted_source(Some(&source))
            {
                switch_detail_mode(controller, DetailMode::Copy, Some(source));
            }
        }
    }
}

/// 详情工具栏「新增」：查看态直接进入新增，非查看态先确认放弃当前内容。
///
/// 形参 `controller`：启动流控制器。
fn detail_add(controller: &Rc<StartupController>) {
    run_detail_leave_guard(controller, "新增", DetailLeaveIntent::Add);
}

/// 详情工具栏「复制」：仅查看态且存在持久化源时进入复制模式。
///
/// 形参 `controller`：启动流控制器。
fn detail_copy(controller: &Rc<StartupController>) {
    let info = with_printer_page(controller, |page: &PrinterTplPage| {
        page.detail.borrow().as_ref().map(|session| {
            (
                session.mode,
                session.saving,
                session.deleting,
                has_persisted_source(session.source.as_ref()),
            )
        })
    })
    .flatten();
    let Some((mode, saving, deleting, persisted)) = info else {
        return;
    };
    if mode != DetailMode::View || saving || deleting || !persisted {
        return;
    }
    run_detail_leave_guard(controller, "复制", DetailLeaveIntent::Copy);
}

/// 详情工具栏「编辑」：查看态且存在持久化源时切换到编辑模式。
///
/// 形参 `controller`：启动流控制器。
fn detail_edit(controller: &Rc<StartupController>) {
    let source = with_printer_page(controller, |page: &PrinterTplPage| {
        let detail = page.detail.borrow();
        let session = detail.as_ref()?;
        if session.mode != DetailMode::View || session.saving || session.deleting {
            return None;
        }
        let source = session.source.as_ref()?;
        if !has_persisted_source(Some(source)) {
            return None;
        }
        Some(source.clone())
    })
    .flatten();
    let Some(source) = source else {
        return;
    };
    switch_detail_mode(controller, DetailMode::Edit, Some(source));
}

/// 详情工具栏「返回」：经离开守卫回到列表并刷新。
///
/// 形参 `controller`：启动流控制器。
fn detail_back(controller: &Rc<StartupController>) {
    run_detail_leave_guard(controller, "返回列表", DetailLeaveIntent::Back);
}

/// 详情工具栏「放弃」：确认后新增返回列表，复制/编辑回到查看态源实体。
///
/// 形参 `controller`：启动流控制器。
fn detail_revert(controller: &Rc<StartupController>) {
    let info = with_printer_page(controller, |page: &PrinterTplPage| {
        page.detail.borrow().as_ref().map(|session| {
            (
                session.token,
                session.mode,
                session.source.clone(),
                session.saving,
                session.deleting,
            )
        })
    })
    .flatten();
    let Some((token, mode, source, saving, deleting)) = info else {
        return;
    };
    if mode == DetailMode::View || saving || deleting {
        return;
    }
    open_message(
        controller,
        detail_revert_confirm(),
        Some(Box::new(move |controller| {
            let current = with_printer_page(controller, |page: &PrinterTplPage| {
                page.detail
                    .borrow()
                    .as_ref()
                    .map(|session| (session.token, session.saving, session.deleting))
            })
            .flatten();
            let Some((current_token, saving, deleting)) = current else {
                return;
            };
            if current_token != token || saving || deleting {
                return;
            }
            match revert_outcome(mode) {
                RevertOutcome::Noop => {}
                RevertOutcome::BackToList => {
                    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
                        page.show_list(controller);
                    });
                }
                RevertOutcome::ViewSource => match source {
                    Some(source) => {
                        switch_detail_mode(controller, DetailMode::View, Some(source));
                    }
                    None => {
                        let _ = with_printer_page(controller, |page: &PrinterTplPage| {
                            page.show_list(controller);
                        });
                    }
                },
            }
        })),
    );
}

/// 详情工具栏「保存」：校验字段与模板结构后在后台保存，成功以保存实体重进编辑态。
///
/// 形参 `controller`：启动流控制器。
///
/// 校验顺序对齐源：序列化/字段（名称→引擎→内容）失败为 toast；`validate_save` 失败弹
/// 「模板校验失败」并选中首个出错目标。保存期间禁用工具栏并锁会话令牌，避免重复提交。
fn detail_save(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let Some(designer) = with_printer_page(controller, |page: &PrinterTplPage| {
        page.designer.borrow().clone()
    })
    .flatten() else {
        return;
    };
    let info = with_printer_page(controller, |page: &PrinterTplPage| {
        page.detail.borrow().as_ref().and_then(|session| {
            if session.mode == DetailMode::View || session.saving || session.deleting {
                return None;
            }
            Some((session.token, session.mode, session.prefill.clone()))
        })
    })
    .flatten();
    let Some((token, mode, prefill)) = info else {
        return;
    };
    let doc = designer.current_doc();
    let draft = match build_save_draft(&doc, &prefill, mode) {
        Ok(draft) => draft,
        Err(message) => {
            controller.toast(ToastKind::Error, message);
            // toast 不进入弹窗，焦点仍在工具栏按钮：立即交还设计器恢复快捷键。
            designer.request_focus();
            return;
        }
    };
    let errors = designer.validate_for_save();
    if !errors.is_empty() {
        open_message(controller, detail_validation_error_spec(&errors), None);
        return;
    }
    let marked = with_printer_page(controller, |page: &PrinterTplPage| {
        let mut detail = page.detail.borrow_mut();
        match detail.as_mut() {
            Some(session) if session.token == token && !session.saving && !session.deleting => {
                session.saving = true;
                true
            }
            _ => false,
        }
    });
    if marked != Some(true) {
        return;
    }
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
        page.render_detail_state(&window);
    });
    let Some(service) = tpl_service(controller) else {
        reset_detail_saving(controller, token);
        designer.request_focus();
        return;
    };
    // 审计人在界面线程捕获，经 with_actor 带入后台线程（仓储按线程审计人写审计列）。
    let actor = controller.audit_actor();
    controller.spawn_task(
        move || audit::with_actor(&actor, || service.save(draft)),
        move |controller, result| match result {
            Ok(saved) => {
                let matched = with_printer_page(controller, |page: &PrinterTplPage| {
                    page.detail
                        .borrow()
                        .as_ref()
                        .is_some_and(|session| session.token == token && session.saving)
                });
                if matched != Some(true) {
                    return;
                }
                controller.toast(ToastKind::Success, DETAIL_SAVED_TOAST);
                // 保存成功后保持编辑态：以含 id/审计列的保存实体重进，后续保存走更新。
                let applied = switch_detail_mode(controller, DetailMode::Edit, Some(saved));
                if !applied {
                    // 回读失败时退回列表，避免旧的未持久化会话在下次保存时重复插入。
                    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
                        page.show_list(controller);
                    });
                }
            }
            Err(error) => {
                controller.toast(ToastKind::Error, error.to_string());
                reset_detail_saving(controller, token);
                // 失败 toast 后交还设计器焦点，保证 Delete/方向键/Ctrl+Z 继续可用。
                request_designer_focus(controller);
            }
        },
    );
}

/// 详情工具栏 toast/无弹窗路径结束后，把键盘焦点交还当前设计器。
///
/// 形参 `controller`：启动流控制器；详情或设计器不存在时静默忽略。
fn request_designer_focus(controller: &Rc<StartupController>) {
    let designer = with_printer_page(controller, |page: &PrinterTplPage| {
        if page.detail.borrow().is_some() {
            page.designer.borrow().clone()
        } else {
            None
        }
    })
    .flatten();
    if let Some(designer) = designer {
        designer.request_focus();
    }
}

/// 解除详情会话的保存在途标记并重绘工具栏（仅会话令牌仍匹配时生效）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的会话令牌。
fn reset_detail_saving(controller: &Rc<StartupController>, token: u64) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
        let reset = {
            let mut detail = page.detail.borrow_mut();
            match detail.as_mut() {
                Some(session) if session.token == token => {
                    session.saving = false;
                    true
                }
                _ => false,
            }
        };
        if reset {
            page.render_detail_state(&window);
        }
    });
}

/// 详情工具栏「删除」：查看态且存在持久化源时弹出删除确认。
///
/// 形参 `controller`：启动流控制器。
fn detail_delete(controller: &Rc<StartupController>) {
    let info = with_printer_page(controller, |page: &PrinterTplPage| {
        let detail = page.detail.borrow();
        let session = detail.as_ref()?;
        if session.mode != DetailMode::View || session.saving || session.deleting {
            return None;
        }
        let source = session.source.as_ref()?;
        if !has_persisted_source(Some(source)) {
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

/// 在后台删除详情模板；成功后提示并回到列表并刷新，失败解除在途标记。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起删除时的详情会话令牌；
/// 形参 `id`：待删除模板主键。
fn delete_detail_template(controller: &Rc<StartupController>, token: u64, id: i64) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let marked = with_printer_page(controller, |page: &PrinterTplPage| {
        let mut detail = page.detail.borrow_mut();
        match detail.as_mut() {
            Some(session) if session.token == token && !session.saving && !session.deleting => {
                session.deleting = true;
                true
            }
            _ => false,
        }
    });
    if marked != Some(true) {
        return;
    }
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
        page.render_detail_state(&window);
    });
    let Some(service) = tpl_service(controller) else {
        reset_detail_deleting(controller, token);
        return;
    };
    let actor = controller.audit_actor();
    controller.spawn_task(
        move || audit::with_actor(&actor, || service.delete(id)),
        move |controller, result| match result {
            Ok(()) => {
                controller.toast(ToastKind::Success, DETAIL_DELETED_TOAST);
                let matched = with_printer_page(controller, |page: &PrinterTplPage| {
                    page.detail
                        .borrow()
                        .as_ref()
                        .is_some_and(|session| session.token == token)
                });
                if matched == Some(true) {
                    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
                        page.show_list(controller);
                    });
                } else {
                    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
                        page.reload(controller);
                    });
                }
            }
            Err(error) => {
                controller.toast(ToastKind::Error, error.to_string());
                reset_detail_deleting(controller, token);
            }
        },
    );
}

/// 解除详情会话的删除在途标记并重绘工具栏（仅会话令牌仍匹配时生效）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起删除时的会话令牌。
fn reset_detail_deleting(controller: &Rc<StartupController>, token: u64) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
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
            page.render_detail_state(&window);
        }
    });
}

/// 详情工具栏「打印」：按当前详情模式打开设计器打印弹窗。
///
/// 形参 `controller`：启动流控制器。
///
/// VIEW 为只读会话打印（确认后不回写模板），其余模式回写 `printAttribute`；
/// 打印服务/设计器未就绪或保存、删除在途时静默忽略。
fn detail_print(controller: &Rc<StartupController>) {
    let info = with_printer_page(controller, |page: &PrinterTplPage| {
        let designer = page.designer.borrow().clone()?;
        let detail = page.detail.borrow();
        let session = detail.as_ref()?;
        if session.saving || session.deleting {
            return None;
        }
        Some((designer, session.mode))
    })
    .flatten();
    let Some((designer, mode)) = info else {
        return;
    };
    designer.open_print_dialog(print_commits_template(mode));
}

/// 清理新建模板弹窗会话。
///
/// 形参 `controller`：启动流控制器。
fn clear_create_session(controller: &Rc<StartupController>) {
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
        *page.create_session.borrow_mut() = None;
    });
}

/// 清理文件弹窗会话。
///
/// 形参 `controller`：启动流控制器。
fn clear_file_session(controller: &Rc<StartupController>) {
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
        *page.file_session.borrow_mut() = None;
    });
}

/// 清理测试打印弹窗会话。
///
/// 形参 `controller`：启动流控制器。
fn clear_print_session(controller: &Rc<StartupController>) {
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
        *page.print_session.borrow_mut() = None;
    });
}

/// 取消新建模板弹窗：清理会话并关闭顶层弹窗。
///
/// 形参 `controller`：启动流控制器。
fn cancel_create(controller: &Rc<StartupController>) {
    clear_create_session(controller);
    close_top_dialog(controller);
}

/// 取消文件弹窗：清理会话并关闭顶层弹窗。
///
/// 形参 `controller`：启动流控制器。
fn cancel_file(controller: &Rc<StartupController>) {
    clear_file_session(controller);
    close_top_dialog(controller);
}

/// 取消测试打印弹窗：清理会话并关闭顶层弹窗。
///
/// 形参 `controller`：启动流控制器。
fn cancel_print(controller: &Rc<StartupController>) {
    clear_print_session(controller);
    close_top_dialog(controller);
}

/// 新建模板弹窗选择文件：弹出系统文件对话框并在后台复制到模板目录。
///
/// 形参 `controller`：启动流控制器。
fn select_create_file(controller: &Rc<StartupController>) {
    let open = with_printer_page(controller, |page: &PrinterTplPage| {
        page.create_session.borrow().is_some()
    });
    if open != Some(true) {
        return;
    }
    let Some(source) = rfd::FileDialog::new()
        .add_filter(TEMPLATE_FILE_FILTER, &["*"])
        .pick_file()
    else {
        return;
    };
    start_copy(controller, source, CopyTarget::Create);
}

/// 文件弹窗选择模板文件：查看态忽略，其余在后台复制并回填。
///
/// 形参 `controller`：启动流控制器。
fn select_file_template(controller: &Rc<StartupController>) {
    let editable = with_printer_page(controller, |page: &PrinterTplPage| {
        page.file_session
            .borrow()
            .as_ref()
            .is_some_and(|session| session.mode != FileMode::View)
    });
    if editable != Some(true) {
        return;
    }
    let Some(source) = rfd::FileDialog::new()
        .add_filter(TEMPLATE_FILE_FILTER, &["*"])
        .pick_file()
    else {
        return;
    };
    start_copy(controller, source, CopyTarget::File);
}

/// 启动后台文件复制：先占用目标弹窗会话的选择令牌，再投递复制任务。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `source`：用户选择的源文件；
/// 形参 `target`：复制结果回填的弹窗。
fn start_copy(controller: &Rc<StartupController>, source: PathBuf, target: CopyTarget) {
    let templates = templates_dir(&controller.context.data_dir);
    let token = next_request_token();
    let marked = with_printer_page(controller, |page: &PrinterTplPage| match target {
        CopyTarget::Create => match page.create_session.borrow_mut().as_mut() {
            Some(session) => {
                session.copy_token = token;
                true
            }
            None => false,
        },
        CopyTarget::File => match page.file_session.borrow_mut().as_mut() {
            Some(session) => {
                session.copy_token = token;
                true
            }
            None => false,
        },
    });
    if marked != Some(true) {
        return;
    }
    controller.spawn_task(
        move || copy_template_file(&source, &templates).map_err(AppError::internal),
        move |controller, result| deliver_copy(controller, token, target, result),
    );
}

/// 回填文件复制结果：令牌匹配时更新会话路径与界面文件标签，失败提示上传错误。
///
/// 先校验选择令牌再提示错误：弹窗已关闭或选择已被新令牌取代时，迟到的失败结果不再弹出
/// 「上传失败」通知。单线程界面事件下令牌校验与回填之间不会被其他回调插入。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起复制时的选择令牌；
/// 形参 `target`：复制结果回填的弹窗；
/// 形参 `result`：复制结果。
fn deliver_copy(
    controller: &Rc<StartupController>,
    token: u64,
    target: CopyTarget,
    result: Result<PathBuf, AppError>,
) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let matched = with_printer_page(controller, |page: &PrinterTplPage| match target {
        CopyTarget::Create => page
            .create_session
            .borrow()
            .as_ref()
            .is_some_and(|session| session.copy_token == token),
        CopyTarget::File => page
            .file_session
            .borrow()
            .as_ref()
            .is_some_and(|session| session.copy_token == token),
    });
    if matched != Some(true) {
        return;
    }
    let path = match result {
        Ok(path) => path,
        Err(error) => {
            controller.toast(
                ToastKind::Error,
                format!("{TPL_UPLOAD_ERROR_PREFIX}{error}"),
            );
            return;
        }
    };
    let display = path.display().to_string();
    let applied = with_printer_page(controller, |page: &PrinterTplPage| match target {
        CopyTarget::Create => match page.create_session.borrow_mut().as_mut() {
            Some(session) if session.copy_token == token => {
                session.copied_path = Some(path.clone());
                true
            }
            _ => false,
        },
        CopyTarget::File => match page.file_session.borrow_mut().as_mut() {
            Some(session) if session.copy_token == token => {
                session.content_path = Some(display.clone());
                true
            }
            _ => false,
        },
    });
    if applied != Some(true) {
        return;
    }
    let label = file_label(Some(&display));
    match target {
        CopyTarget::Create => {
            let state = window.global::<PrinterTplCreateState>();
            state.set_file_label(label.into());
        }
        CopyTarget::File => {
            let state = window.global::<PrinterTplFileState>();
            state.set_file_label(label.into());
        }
    }
}

/// 新建模板弹窗确认：校验后按引擎分流保存或进入设计器新增模式。
///
/// 形参 `controller`：启动流控制器。
fn confirm_create(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let Some(copied) = with_printer_page(controller, |page: &PrinterTplPage| {
        page.create_session
            .borrow()
            .as_ref()
            .map(|session| session.copied_path.clone())
    }) else {
        return;
    };
    let Some(copied) = copied else {
        return;
    };
    let global = window.global::<PrinterTplCreateState>();
    let form = CreateForm {
        engine: engine_from_index(global.get_engine_index()),
        name: global.get_name().to_string(),
        paper_width: global.get_paper_width().to_string(),
        paper_height: global.get_paper_height().to_string(),
        file_selected: copied.is_some(),
        remark: global.get_remark().to_string(),
    };
    let parsed = match validate_create_form(&form) {
        Ok(parsed) => parsed,
        Err(errors) => {
            global.set_errors(errors_model(errors));
            return;
        }
    };
    global.set_errors(empty_errors());
    // OPTI_LABEL 由设计器接管：关闭弹窗并以表单预填进入详情「新增」模式。
    if parsed.engine == PrtToolType::OptiLabel {
        let template = PrinterTpl {
            id: 0,
            name: parsed.name,
            engine_type: Some(PrtToolType::OptiLabel),
            paper_width: parsed.paper_width,
            paper_height: parsed.paper_height,
            template_content: None,
            remark: Some(parsed.remark),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        };
        clear_create_session(controller);
        close_top_dialog(controller);
        switch_detail_mode(controller, DetailMode::Add, Some(template));
        return;
    }
    let Some(content) = copied else {
        global.set_errors(errors_model(vec!["请先选择文件".to_owned()]));
        return;
    };
    let Some(service) = tpl_service(controller) else {
        return;
    };
    let draft = PrinterTplDraft {
        id: None,
        name: parsed.name,
        engine_type: parsed.engine,
        paper_width: parsed.paper_width,
        paper_height: parsed.paper_height,
        template_content: Some(content.display().to_string()),
        remark: Some(parsed.remark),
    };
    clear_create_session(controller);
    close_top_dialog(controller);
    controller.spawn_task(
        move || service.save(draft),
        move |controller, result| match result {
            Ok(_) => {
                controller.toast(ToastKind::Success, TPL_SAVED_TOAST);
                let _ = with_printer_page(controller, |page: &PrinterTplPage| {
                    page.reload(controller);
                });
            }
            Err(error) => controller.toast(ToastKind::Error, error.to_string()),
        },
    );
}

/// 文件弹窗确认：编辑/复制校验通过后保存并刷新列表。
///
/// 形参 `controller`：启动流控制器。
fn confirm_file(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let Some(session) = with_printer_page(controller, |page: &PrinterTplPage| {
        page.file_session.borrow().as_ref().map(|session| {
            (
                session.mode,
                session.id,
                session.engine,
                session.content_path.clone(),
            )
        })
    }) else {
        return;
    };
    let Some((mode, id, engine, content_path)) = session else {
        return;
    };
    if mode == FileMode::View {
        return;
    }
    let global = window.global::<PrinterTplFileState>();
    let form = FileForm {
        engine,
        name: global.get_name().to_string(),
        paper_width: global.get_paper_width().to_string(),
        paper_height: global.get_paper_height().to_string(),
        remark: global.get_remark().to_string(),
        content_path,
    };
    let parsed = match validate_file_form(&form) {
        Ok(parsed) => parsed,
        Err(errors) => {
            global.set_errors(errors_model(errors));
            return;
        }
    };
    global.set_errors(empty_errors());
    let Some(service) = tpl_service(controller) else {
        return;
    };
    let draft = PrinterTplDraft {
        id,
        name: parsed.name,
        engine_type: parsed.engine,
        paper_width: parsed.paper_width,
        paper_height: parsed.paper_height,
        template_content: Some(parsed.content_path),
        remark: Some(parsed.remark),
    };
    clear_file_session(controller);
    close_top_dialog(controller);
    controller.spawn_task(
        move || service.save(draft),
        move |controller, result| match result {
            Ok(_) => {
                controller.toast(ToastKind::Success, TPL_SAVED_TOAST);
                let _ = with_printer_page(controller, |page: &PrinterTplPage| {
                    page.reload(controller);
                });
            }
            Err(error) => controller.toast(ToastKind::Error, error.to_string()),
        },
    );
}

/// 测试打印弹窗确认：校验打印机选择与打印数据 JSON，随后关闭弹窗并在后台调度打印。
///
/// 形参 `controller`：启动流控制器。
///
/// 打印机枚举完成前确认按钮禁用（Enter 默认动作同样被 `primary-enabled` 拦截），避免慢
/// 枚举被误判为未选择；未选打印机保持弹窗打开并显示表单错误；JSON 解析失败在弹窗关闭后
/// 以通知提示并中止（对齐源先关闭表单再解析数据的行为）；打印成功显示 `打印结果: ...`，
/// 失败显示 `打印失败: ...`。打印在途期间工具栏入口禁用，完成后再按选中状态恢复。
fn confirm_print(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let printer_index = window.global::<PrinterTplPrintState>().get_printer_index();
    let Some(session) = with_printer_page(controller, |page: &PrinterTplPage| {
        page.print_session.borrow().as_ref().map(|session| {
            (
                session.token,
                session.template.clone(),
                session.printers_loading,
                selected_test_printer(&session.printers, printer_index).map(str::to_owned),
            )
        })
    }) else {
        return;
    };
    let Some((token, template, loading, printer)) = session else {
        return;
    };
    // 枚举未完成时确认按钮已禁用；键盘默认动作/直接回调也在此兜底。
    if loading {
        return;
    }
    let global = window.global::<PrinterTplPrintState>();
    let Some(printer) = printer else {
        global.set_errors(errors_model(vec!["请选择打印机".to_owned()]));
        return;
    };
    global.set_errors(empty_errors());
    let data_text = global.get_data_json().to_string();
    let cleared = with_printer_page(controller, |page: &PrinterTplPage| {
        let mut session = page.print_session.borrow_mut();
        match session.as_ref() {
            Some(current) if current.token == token => {
                *session = None;
                true
            }
            _ => false,
        }
    });
    if cleared != Some(true) {
        return;
    }
    close_top_dialog(controller);
    let datas = match parse_print_datas(&data_text) {
        Ok(datas) => datas,
        Err(message) => {
            controller.toast(ToastKind::Error, message);
            return;
        }
    };
    let Some(print) = controller.context.print_services.get() else {
        controller.toast(
            ToastKind::Error,
            format!("{TPL_PRINT_FAILED_PREFIX}打印服务尚未就绪"),
        );
        return;
    };
    let dispatcher = Arc::clone(&print.dispatcher);
    let runtime = print.runtime.clone();
    // 进入在途态：禁用工具栏入口，避免后台并发派发（源在 UI 线程同步打印天然互斥）。
    let _ = with_printer_page(controller, |page: &PrinterTplPage| {
        page.print_in_flight.set(true);
        window
            .global::<PrinterTplPageState>()
            .set_can_test_print(false);
    });
    controller.spawn_task(
        move || {
            let mut request = build_test_print_request(&template, &printer, datas);
            dispatcher
                .print(&mut request, &runtime)
                .map_err(map_print_error)
        },
        move |controller, result| {
            // 先恢复在途态与入口可用性，再提示结果，避免重复派发。
            let _ = with_printer_page(controller, |page: &PrinterTplPage| {
                page.print_in_flight.set(false);
                if let Some(window) = controller.window.upgrade() {
                    page.sync_table(&window);
                }
            });
            match result {
                Ok(result) => controller.toast(
                    ToastKind::Success,
                    format!("{TPL_PRINT_RESULT_PREFIX}{result}"),
                ),
                Err(error) => controller.toast(
                    ToastKind::Error,
                    format!("{TPL_PRINT_FAILED_PREFIX}{error}"),
                ),
            }
        },
    );
}

/// 绑定打印模板页与三个弹窗的全部 Slint 全局回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let page = window.global::<PrinterTplPageState>();

    {
        let controller = Rc::clone(controller);
        page.on_add_clicked(move || request_add(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_delete_clicked(move || request_delete(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_test_print_clicked(move || request_test_print(&controller));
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
        page.on_row_view(move |row_id| open_row_action(&controller, row_id, RowAction::View));
    }

    {
        let controller = Rc::clone(controller);
        page.on_row_edit(move |row_id| open_row_action(&controller, row_id, RowAction::Edit));
    }

    {
        let controller = Rc::clone(controller);
        page.on_row_copy(move |row_id| open_row_action(&controller, row_id, RowAction::Copy));
    }

    {
        let controller = Rc::clone(controller);
        page.on_detail_add_clicked(move || detail_add(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_detail_copy_clicked(move || detail_copy(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_detail_edit_clicked(move || detail_edit(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_detail_save_clicked(move || detail_save(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_detail_revert_clicked(move || detail_revert(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_detail_delete_clicked(move || detail_delete(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_detail_print_clicked(move || detail_print(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page.on_detail_back(move || detail_back(&controller));
    }

    let create = window.global::<PrinterTplCreateState>();

    {
        let controller = Rc::clone(controller);
        create.on_confirm(move || confirm_create(&controller));
    }

    {
        let controller = Rc::clone(controller);
        create.on_cancel(move || cancel_create(&controller));
    }

    {
        let controller = Rc::clone(controller);
        create.on_select_file(move || select_create_file(&controller));
    }

    let file = window.global::<PrinterTplFileState>();

    {
        let controller = Rc::clone(controller);
        file.on_confirm(move || confirm_file(&controller));
    }

    {
        let controller = Rc::clone(controller);
        file.on_cancel(move || cancel_file(&controller));
    }

    {
        let controller = Rc::clone(controller);
        file.on_select_file(move || select_file_template(&controller));
    }

    let print = window.global::<PrinterTplPrintState>();

    {
        let controller = Rc::clone(controller);
        print.on_confirm(move || confirm_print(&controller));
    }

    {
        let controller = Rc::clone(controller);
        print.on_cancel(move || cancel_print(&controller));
    }
}

/// 复位新建模板弹窗全局状态：清空输入、引擎选择、文件标签与错误列表。
///
/// 形参 `window`：主窗口实例，用于同步 `PrinterTplCreateState`。
fn reset_create_state(window: &AppWindow) {
    let state = window.global::<PrinterTplCreateState>();
    state.set_engine_items(empty_combo_items());
    state.set_engine_index(-1);
    state.set_name("".into());
    state.set_paper_width("".into());
    state.set_paper_height("".into());
    state.set_file_label(TPL_FILE_UNSELECTED.into());
    state.set_remark("".into());
    state.set_errors(empty_errors());
}

/// 复位文件弹窗全局状态：清空标题、输入、文件标签与错误列表。
///
/// 形参 `window`：主窗口实例，用于同步 `PrinterTplFileState`。
fn reset_file_state(window: &AppWindow) {
    let state = window.global::<PrinterTplFileState>();
    state.set_title("".into());
    state.set_view_mode(false);
    state.set_engine_text("".into());
    state.set_name("".into());
    state.set_paper_width("".into());
    state.set_paper_height("".into());
    state.set_remark("".into());
    state.set_file_label(TPL_FILE_UNSELECTED.into());
    state.set_errors(empty_errors());
}

/// 复位测试打印弹窗全局状态：清空标题、打印机下拉、打印数据与错误列表。
///
/// 形参 `window`：主窗口实例，用于同步 `PrinterTplPrintState`。
fn reset_print_state(window: &AppWindow) {
    let state = window.global::<PrinterTplPrintState>();
    state.set_title("".into());
    state.set_printer_items(empty_combo_items());
    state.set_printer_index(-1);
    state.set_printers_loading(false);
    state.set_data_json("".into());
    state.set_errors(empty_errors());
}

/// 重置打印模板页与三个弹窗的全部 Slint 全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例。
pub fn reset_page_globals(window: &AppWindow) {
    let page = window.global::<PrinterTplPageState>();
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
    page.set_can_test_print(false);
    page.set_detail_visible(false);
    page.set_readonly_hint_visible(false);
    page.set_add_enabled(false);
    page.set_copy_enabled(false);
    page.set_edit_enabled(false);
    page.set_save_enabled(false);
    page.set_revert_enabled(false);
    page.set_delete_enabled(false);
    page.set_print_enabled(false);
    page.set_back_enabled(false);
    reset_create_state(window);
    reset_file_state(window);
    reset_print_state(window);
    reset_designer_print_state(window);
    // 设计器画布位图/叠层/面板行模型（含图片 base64）与工具栏随会话结束一并复位。
    printer_designer::reset_page_globals(window);
}

/// 复位设计器打印弹窗全局状态：隐藏并清空预览、错误与提交态。
///
/// 形参 `window`：主窗口实例，用于同步 `PrinterPrintDialogState`。
fn reset_designer_print_state(window: &AppWindow) {
    let state = window.global::<PrinterPrintDialogState>();
    state.set_visible(false);
    state.set_printer_items(ModelRc::new(VecModel::from(Vec::<SlintComboItem>::new())));
    state.set_printer_index(-1);
    state.set_inputs(ModelRc::new(VecModel::from(Vec::<PrintInputRow>::new())));
    state.set_preview_image(Image::default());
    state.set_preview_progress(false);
    state.set_form_error("".into());
    state.set_preview_error("".into());
    state.set_print_busy(false);
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ol_core::db::{open_pool, run_migrations};
    use ol_core::model::{PrinterTpl, PrtToolType};
    use ol_core::print::model::PrintModel;
    use ol_core::print::validate::{ValidationError, ValidationTarget};
    use ol_core::service::printer_tpl::PrinterTplService;
    use ol_print::engine::ContentValue;
    use slint::Model;

    use super::{
        CreateForm, CreateParsed, DETAIL_CONTENT_EMPTY, DETAIL_DELETED_TOAST,
        DETAIL_ENGINE_MISSING, DETAIL_NAME_EMPTY, DETAIL_SAVED_TOAST, DETAIL_VALIDATE_PREFIX,
        DETAIL_VALIDATE_TITLE, DetailMode, DetailToolbarState, FileForm, FileMode, FileParsed,
        FilePrefill, RevertOutcome, RowAction, RowTarget, TPL_ENGINE_MISSING, TPL_FILE_UNSELECTED,
        TPL_JSON_ERROR_PREFIX, TPL_PRINT_FAILED_PREFIX, TPL_PRINT_RESULT_PREFIX, TPL_SAVED_TOAST,
        TPL_UPLOAD_ERROR_PREFIX, blank_detail_template, build_save_draft, build_test_print_request,
        can_test_print_entry, check_save_fields, copy_name, copy_template_file,
        deep_copy_for_paste, delete_confirm, detail_delete_confirm, detail_leave_confirm,
        detail_leave_guard_spec, detail_prefill, detail_revert_confirm, detail_toolbar_state,
        detail_validation_error_spec, engine_from_index, engine_names, file_label, file_prefill,
        parse_print_datas, prepare_detail_entry, print_commits_template, print_dialog_title,
        revert_outcome, row_detail_mode, row_target, rows_from_items, selected_test_printer,
        sort_printers, table_columns, table_row, template_display_name, templates_dir,
        validate_create_form, validate_file_form,
    };
    use crate::designer::model::{self, DesignerDoc};
    use crate::dialog::MessageVariant;
    use crate::table::PagedTableState;

    /// 测试临时目录序号，保证并行用例互不干扰。
    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-app-printer-tpl-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；文件句柄可能延迟释放，短间隔重试。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 构造打印模板实体。
    ///
    /// 形参 `id`：主键；
    /// 形参 `name`：模板名称；
    /// 形参 `engine`：引擎类型；
    /// 形参 `content`：模板内容。
    fn sample_tpl(
        id: i64,
        name: &str,
        engine: Option<PrtToolType>,
        content: Option<&str>,
    ) -> PrinterTpl {
        PrinterTpl {
            id,
            name: name.to_owned(),
            engine_type: engine,
            paper_width: Some(60),
            paper_height: Some(40),
            template_content: content.map(str::to_owned),
            remark: Some("备注".to_owned()),
            created_by: "alice".to_owned(),
            created_at: "2026-01-01 00:00:00".to_owned(),
            updated_by: "bob".to_owned(),
            updated_at: "2026-01-02 00:00:00".to_owned(),
        }
    }

    #[test]
    fn should_list_engine_names_in_code_order() {
        assert_eq!(
            engine_names(),
            vec![
                "OPTI_LABEL",
                "BARTENDER",
                "CODESOFT",
                "ZPL",
                "TSPL",
                "EPL",
                "ESCPOS"
            ]
        );
        assert_eq!(engine_from_index(0), Some(PrtToolType::OptiLabel));
        assert_eq!(engine_from_index(3), Some(PrtToolType::Zpl));
        assert_eq!(engine_from_index(6), Some(PrtToolType::EscPos));
        assert_eq!(engine_from_index(-1), None);
        assert_eq!(engine_from_index(7), None);
    }

    #[test]
    fn should_route_rows_by_engine() {
        assert_eq!(
            row_target(Some(PrtToolType::OptiLabel)),
            RowTarget::Designer
        );
        for engine in [
            PrtToolType::Bartender,
            PrtToolType::CodeSoft,
            PrtToolType::Zpl,
            PrtToolType::Tspl,
            PrtToolType::Epl,
            PrtToolType::EscPos,
        ] {
            assert_eq!(row_target(Some(engine)), RowTarget::FileDialog);
        }
        // 库中非法引擎值映射为 `None`，按文件模板处理。
        assert_eq!(row_target(None), RowTarget::FileDialog);
    }

    #[test]
    fn should_display_template_name_and_print_title() {
        let tpl = sample_tpl(1, "Zebra", Some(PrtToolType::Zpl), None);
        assert_eq!(template_display_name(&tpl), "Zebra");
        assert_eq!(print_dialog_title(&tpl), "测试打印 - Zebra");

        let mut blank = tpl.clone();
        blank.name = String::new();
        assert_eq!(template_display_name(&blank), "");
        assert_eq!(print_dialog_title(&blank), "测试打印 - ");
    }

    #[test]
    fn should_append_copy_suffix_to_name() {
        assert_eq!(copy_name("Zebra"), "Zebra（副本）");
        assert_eq!(copy_name(""), "（副本）");
    }

    #[test]
    fn should_prefill_file_form_for_each_mode() {
        let source = sample_tpl(
            42,
            "Zebra",
            Some(PrtToolType::Zpl),
            Some("C:\\templates\\a.btw"),
        );
        let view = file_prefill(FileMode::View, &source);
        assert_eq!(
            view,
            FilePrefill {
                name: "Zebra".to_owned(),
                engine: Some(PrtToolType::Zpl),
                paper_width: "60".to_owned(),
                paper_height: "40".to_owned(),
                remark: "备注".to_owned(),
                content_path: Some("C:\\templates\\a.btw".to_owned()),
            }
        );
        assert_eq!(file_prefill(FileMode::Edit, &source), view);
        let copy = file_prefill(FileMode::Copy, &source);
        assert_eq!(copy.name, "Zebra（副本）");
        assert_eq!(copy.content_path, view.content_path);

        // 可空字段与缺失引擎回落空串。
        let mut bare = source.clone();
        bare.paper_width = None;
        bare.paper_height = None;
        bare.remark = None;
        bare.engine_type = None;
        bare.template_content = None;
        let bare_prefill = file_prefill(FileMode::Edit, &bare);
        assert_eq!(bare_prefill.paper_width, "");
        assert_eq!(bare_prefill.paper_height, "");
        assert_eq!(bare_prefill.remark, "");
        assert_eq!(bare_prefill.engine, None);
        assert_eq!(bare_prefill.content_path, None);
    }

    #[test]
    fn should_validate_create_form_like_source() {
        let mut form = CreateForm {
            engine: Some(PrtToolType::Zpl),
            name: "Zebra".to_owned(),
            paper_width: "60".to_owned(),
            paper_height: "40".to_owned(),
            file_selected: true,
            remark: "备注".to_owned(),
        };
        assert_eq!(
            validate_create_form(&form),
            Ok(CreateParsed {
                engine: PrtToolType::Zpl,
                name: "Zebra".to_owned(),
                paper_width: Some(60),
                paper_height: Some(40),
                remark: "备注".to_owned(),
            })
        );

        // 引擎必选、名称必填、尺寸数字校验按顺序收集；基础错误存在时不检查文件。
        form.engine = None;
        form.name = "  ".to_owned();
        form.paper_width = "宽".to_owned();
        form.paper_height = "高".to_owned();
        form.file_selected = false;
        assert_eq!(
            validate_create_form(&form),
            Err(vec![
                "请选择引擎类型".to_owned(),
                "模板名称不能为空".to_owned(),
                "纸张尺寸必须为数字".to_owned(),
            ])
        );

        // 非 OPTI_LABEL 引擎必须选择文件。
        form.engine = Some(PrtToolType::Zpl);
        form.name = "Zebra".to_owned();
        form.paper_width = String::new();
        form.paper_height = String::new();
        assert_eq!(
            validate_create_form(&form),
            Err(vec!["请先选择文件".to_owned()])
        );

        // OPTI_LABEL 引擎不要求文件（设计器稍后填充内容）。
        form.engine = Some(PrtToolType::OptiLabel);
        let parsed = validate_create_form(&form).unwrap();
        assert_eq!(parsed.engine, PrtToolType::OptiLabel);
        assert_eq!(parsed.paper_width, None);
        assert_eq!(parsed.paper_height, None);

        // 尺寸允许 Java trim 语义的空白包裹，负数原样解析（对齐源 Integer.parseInt）。
        form.engine = Some(PrtToolType::Epl);
        form.file_selected = true;
        form.paper_width = " 60 ".to_owned();
        form.paper_height = "-1".to_owned();
        let parsed = validate_create_form(&form).unwrap();
        assert_eq!(parsed.paper_width, Some(60));
        assert_eq!(parsed.paper_height, Some(-1));
    }

    #[test]
    fn should_validate_file_form_require_name_and_file() {
        let mut form = FileForm {
            engine: Some(PrtToolType::Tspl),
            name: "Zebra".to_owned(),
            paper_width: "60".to_owned(),
            paper_height: "40".to_owned(),
            remark: String::new(),
            content_path: Some("C:\\templates\\a.btw".to_owned()),
        };
        assert_eq!(
            validate_file_form(&form),
            Ok(FileParsed {
                engine: PrtToolType::Tspl,
                name: "Zebra".to_owned(),
                paper_width: Some(60),
                paper_height: Some(40),
                remark: String::new(),
                content_path: "C:\\templates\\a.btw".to_owned(),
            })
        );

        // 引擎缺失（库中非法值）无法保存。
        form.engine = None;
        assert_eq!(
            validate_file_form(&form),
            Err(vec!["打印模板未配置引擎类型".to_owned()])
        );

        // 名称必填、尺寸必须为数字。
        form.engine = Some(PrtToolType::Tspl);
        form.name = " ".to_owned();
        form.paper_width = "abc".to_owned();
        assert_eq!(
            validate_file_form(&form),
            Err(vec![
                "模板名称不能为空".to_owned(),
                "纸张尺寸必须为数字".to_owned(),
            ])
        );

        // 基础校验通过后必须已选择文件。
        form.name = "Zebra".to_owned();
        form.paper_width = String::new();
        form.content_path = None;
        assert_eq!(
            validate_file_form(&form),
            Err(vec!["请先选择文件".to_owned()])
        );
        form.content_path = Some("   ".to_owned());
        assert_eq!(
            validate_file_form(&form),
            Err(vec!["请先选择文件".to_owned()])
        );
    }

    #[test]
    fn should_parse_print_datas_as_typed_object_array() {
        assert!(parse_print_datas("").unwrap().is_empty());
        assert!(parse_print_datas("   ").unwrap().is_empty());

        let datas = parse_print_datas(r#"[{"name":"test","qty":3,"ok":true}]"#).unwrap();
        assert_eq!(datas.len(), 1);
        assert_eq!(
            datas[0].get("name"),
            Some(&serde_json::Value::String("test".to_owned()))
        );
        assert_eq!(datas[0].get("qty"), Some(&serde_json::json!(3)));
        assert_eq!(datas[0].get("ok"), Some(&serde_json::json!(true)));
    }

    #[test]
    fn should_reject_invalid_print_datas_with_prefixed_message() {
        for text in [
            "not json",
            r#"{"name":"test"}"#,
            r#"[1]"#,
            r#"[{"name":"test"},null]"#,
        ] {
            let error = parse_print_datas(text).unwrap_err();
            assert!(
                error.starts_with("打印数据 JSON 解析失败: "),
                "意外错误文案: {error}"
            );
        }
    }

    #[test]
    fn should_copy_template_file_creating_dir_and_overwriting() {
        let root = temp_dir();
        let templates = root.join("data").join("templates");
        let source_dir = root.join("src");
        fs::create_dir_all(&source_dir).unwrap();
        let source = source_dir.join("a.btw");
        fs::write(&source, "one").unwrap();

        let target = copy_template_file(&source, &templates).unwrap();
        assert_eq!(target, templates.join("a.btw"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "one");

        // 同名覆盖。
        fs::write(&source, "two").unwrap();
        let again = copy_template_file(&source, &templates).unwrap();
        assert_eq!(again, target);
        assert_eq!(fs::read_to_string(&target).unwrap(), "two");

        // 源文件已在模板目录内时视为同名覆盖：成功且内容不变。
        let same = copy_template_file(&target, &templates).unwrap();
        assert_eq!(same, target);
        assert_eq!(fs::read_to_string(&target).unwrap(), "two");

        // 无源文件名与源文件缺失均返回错误文案。
        assert_eq!(
            copy_template_file(Path::new(""), &templates).unwrap_err(),
            "源文件名为空"
        );
        assert!(
            !copy_template_file(&source_dir.join("missing.btw"), &templates)
                .unwrap_err()
                .is_empty()
        );

        remove_temp_dir(&root);
    }

    #[test]
    fn should_resolve_templates_dir_under_data_dir() {
        assert_eq!(
            templates_dir(Path::new("data")),
            PathBuf::from("data").join("templates")
        );
        assert_eq!(
            templates_dir(Path::new("C:\\app\\data")),
            PathBuf::from("C:\\app\\data").join("templates")
        );
    }

    #[test]
    fn should_label_selected_file() {
        assert_eq!(file_label(None), "未选择文件");
        assert_eq!(file_label(Some("")), "未选择文件");
        assert_eq!(file_label(Some("  ")), "未选择文件");
        assert_eq!(file_label(Some("C:\\templates\\a.btw")), "a.btw");
        assert_eq!(file_label(Some("a.btw")), "a.btw");
    }

    #[test]
    fn should_sort_printer_names_naturally() {
        assert_eq!(
            sort_printers(vec![
                "Zebra 2".to_owned(),
                "Alpha".to_owned(),
                "zebra".to_owned()
            ]),
            vec!["Alpha".to_owned(), "Zebra 2".to_owned(), "zebra".to_owned()]
        );
    }

    #[test]
    fn should_gate_test_print_entry_on_selection_and_in_flight() {
        // 仅单选行且无在途打印时可点「测试打印」。
        assert!(can_test_print_entry(1, false));
        assert!(!can_test_print_entry(0, false));
        assert!(!can_test_print_entry(2, false));
        assert!(!can_test_print_entry(1, true), "在途打印期间应禁用入口");
        assert!(!can_test_print_entry(2, true));
    }

    #[test]
    fn should_require_printer_selection_for_test_print() {
        let printers = vec!["Alpha".to_owned(), "Zebra".to_owned()];
        // 未选择（-1）或下标越界均返回 None，由确认逻辑提示「请选择打印机」。
        assert_eq!(selected_test_printer(&printers, -1), None);
        assert_eq!(selected_test_printer(&printers, 2), None);
        assert_eq!(selected_test_printer(&[], 0), None);
        assert_eq!(selected_test_printer(&printers, 0), Some("Alpha"));
        assert_eq!(selected_test_printer(&printers, 1), Some("Zebra"));
    }

    #[test]
    fn should_build_delete_confirm_with_exact_wording() {
        let spec = delete_confirm(3);
        assert_eq!(spec.variant, MessageVariant::DangerConfirm);
        assert_eq!(spec.title, "删除确认");
        assert_eq!(spec.message, "确定要删除选中的 3 个打印模板吗?");
        assert_eq!(spec.confirm_button_text(), "删除");
        assert_eq!(spec.banner_text().as_deref(), Some("此操作不可恢复"));
    }

    #[test]
    fn should_build_table_columns_with_expected_titles() {
        let columns = table_columns();
        let titles: Vec<String> = columns
            .iter()
            .map(|column| column.title.to_string())
            .collect();
        assert_eq!(
            titles,
            vec![
                "模板名称",
                "引擎类型",
                "纸张宽度(mm)",
                "纸张高度(mm)",
                "备注",
                "创建人",
                "创建时间",
                "更新人",
                "更新时间"
            ]
        );
        assert!(columns.iter().all(|column| column.sortable));
        assert_eq!(columns[0].key.to_string(), "name");
        assert_eq!(columns[8].key.to_string(), "updated_at");
    }

    #[test]
    fn should_build_printer_tpl_columns_with_pixel_min_widths() {
        let columns = table_columns();
        let widths: Vec<i32> = columns.iter().map(|column| column.min_width).collect();
        assert_eq!(
            widths,
            vec![100, 100, 130, 130, 70, 110, 170, 110, 170],
            "列宽应为源 TableUtils 像素下限（字符数 × 15 + 40；审计用户 110、时间 170）"
        );
        assert!(
            columns
                .iter()
                .all(|column| column.stretch == column.min_width),
            "伸展权重应取像素宽，复现源按最小宽平铺"
        );
    }

    #[test]
    fn should_keep_printer_tpl_page_and_dialog_icon_contract() {
        let page = include_str!("../../ui/pages/printer_tpl.slint");
        for needle in [
            "PageContainer {",
            "ListToolbar {",
            "FeatherIcons.plus",
            "FeatherIcons.trash",
            "FeatherIcons.printer",
            "FeatherIcons.copy",
            "FeatherIcons.edit",
            "FeatherIcons.save",
            "FeatherIcons.rotate_ccw",
            "FeatherIcons.arrow_left",
            "FeatherIcons.lock",
            "height: Theme.toolbar-height",
        ] {
            assert!(page.contains(needle), "打印模板页缺少视觉契约：{needle}");
        }
        let create = include_str!("../../ui/dialogs/printer_tpl_create_dialog.slint");
        assert!(
            create.contains("icon-glyph: FeatherIcons.upload"),
            "新建模板弹窗「选择文件」应带上传图标"
        );
        let file = include_str!("../../ui/dialogs/printer_tpl_file_dialog.slint");
        assert!(
            file.contains("icon-glyph: FeatherIcons.upload"),
            "文件弹窗「选择文件」应带上传图标"
        );
    }

    #[test]
    fn should_build_row_cells_for_template() {
        let tpl = sample_tpl(42, "Zebra", Some(PrtToolType::Zpl), None);
        let row = table_row(&tpl, true);
        assert_eq!(row.id, 42);
        assert!(row.selected);
        let cells: Vec<(String, i32)> = row
            .cells
            .iter()
            .map(|cell| (cell.text.to_string(), cell.kind))
            .collect();
        assert_eq!(
            cells,
            vec![
                ("Zebra".to_owned(), 0),
                ("ZPL".to_owned(), 0),
                ("60".to_owned(), 3),
                ("40".to_owned(), 3),
                ("备注".to_owned(), 0),
                ("alice".to_owned(), 0),
                ("2026-01-01 00:00:00".to_owned(), 2),
                ("bob".to_owned(), 0),
                ("2026-01-02 00:00:00".to_owned(), 2),
            ]
        );

        // 可空字段与未知引擎显示空串；尺寸空值仍保留数字列类型。
        let mut bare = tpl.clone();
        bare.engine_type = None;
        bare.paper_width = None;
        bare.paper_height = None;
        bare.remark = None;
        let row = table_row(&bare, false);
        let cells: Vec<(String, i32)> = row
            .cells
            .iter()
            .map(|cell| (cell.text.to_string(), cell.kind))
            .collect();
        assert_eq!(cells[1], (String::new(), 0));
        assert_eq!(cells[2], (String::new(), 3));
        assert_eq!(cells[3], (String::new(), 3));
        assert_eq!(cells[4], (String::new(), 0));
    }

    #[test]
    fn should_keep_exact_ui_wording() {
        assert_eq!(TPL_SAVED_TOAST, "模板保存成功");
        assert_eq!(TPL_UPLOAD_ERROR_PREFIX, "上传失败: ");
        assert_eq!(TPL_FILE_UNSELECTED, "未选择文件");
        assert_eq!(TPL_JSON_ERROR_PREFIX, "打印数据 JSON 解析失败: ");
        assert_eq!(TPL_PRINT_RESULT_PREFIX, "打印结果: ");
        assert_eq!(TPL_PRINT_FAILED_PREFIX, "打印失败: ");
        assert_eq!(TPL_ENGINE_MISSING, "打印模板未配置引擎类型");
        assert_eq!(format!("已删除 {} 个打印模板", 3), "已删除 3 个打印模板");
    }

    #[test]
    fn should_build_rows_with_selection_flags_from_table_state() {
        let items = vec![
            sample_tpl(7, "A", Some(PrtToolType::Zpl), None),
            sample_tpl(8, "B", Some(PrtToolType::Epl), None),
        ];
        let mut table = PagedTableState::new();
        assert_eq!(table.apply_result(vec![7, 8], 2), None);
        table.toggle_row(8);
        let rows = rows_from_items(&items, &table);
        assert_eq!(rows.len(), 2);
        assert!(!rows[0].selected);
        assert!(rows[1].selected);
        assert_eq!(rows[0].id, 7);
        assert_eq!(rows[1].id, 8);
    }

    #[test]
    fn should_build_test_print_request_for_each_engine() {
        let datas = parse_print_datas(r#"[{"name":"test"}]"#).unwrap();
        let opti = sample_tpl(
            1,
            "模板",
            Some(PrtToolType::OptiLabel),
            Some(r#"{"panels":[]}"#),
        );
        let request = build_test_print_request(&opti, "Zebra", datas);
        assert_eq!(request.prt_tool_type, Some(1));
        assert_eq!(request.print_service_name.as_deref(), Some("Zebra"));
        assert_eq!(request.print_datas.as_ref().map(Vec::len), Some(1));
        assert_eq!(request.ocr_no, None);
        assert!(
            matches!(request.json_data, Some(ContentValue::Text(ref text)) if text == r#"{"panels":[]}"#)
        );
        assert!(request.temp_path.is_none());

        let zpl = sample_tpl(
            2,
            "ZPL",
            Some(PrtToolType::Zpl),
            Some("C:\\templates\\a.zpl"),
        );
        let request = build_test_print_request(&zpl, "Zebra", Vec::new());
        assert_eq!(request.prt_tool_type, Some(4));
        assert_eq!(request.temp_path.as_deref(), Some("C:\\templates\\a.zpl"));
        assert!(request.json_data.is_none());
    }

    /// 构造详情保存测试用空白文档：纸张 80×60，含一个文本组件。
    fn detail_doc_with_text() -> DesignerDoc {
        let mut doc = DesignerDoc::new_blank();
        doc.paper.width = 80;
        doc.paper.height = 60;
        doc.models.push(PrintModel {
            classify: Some("text".to_owned()),
            title: Some("文本".to_owned()),
            code_text: Some("<div>文本</div>".to_owned()),
            left: 5,
            top: 5,
            width: 20,
            height: 10,
            z_index: 2,
            ..PrintModel::default()
        });
        doc
    }

    /// 构造新建模板弹窗预填的 OPTI_LABEL 模板（未持久化，id 为 0）。
    fn detail_prefill_template() -> PrinterTpl {
        PrinterTpl {
            id: 0,
            name: "标签A".to_owned(),
            engine_type: Some(PrtToolType::OptiLabel),
            paper_width: Some(80),
            paper_height: Some(60),
            template_content: None,
            remark: Some("备注".to_owned()),
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn should_compute_detail_toolbar_matrix_by_mode_and_persisted_source() {
        let view_persisted = detail_toolbar_state(DetailMode::View, true, true);
        assert_eq!(
            view_persisted,
            DetailToolbarState {
                add: true,
                copy: true,
                edit: true,
                save: false,
                revert: false,
                delete: true,
                print: true,
                back: true,
            }
        );
        // VIEW 且无持久化源：仅新增/打印/返回可用。
        let view_new = detail_toolbar_state(DetailMode::View, false, true);
        assert!(view_new.add);
        assert!(!view_new.copy);
        assert!(!view_new.edit);
        assert!(!view_new.delete);
        assert!(view_new.print);
        assert!(view_new.back);
        for mode in [DetailMode::Add, DetailMode::Copy, DetailMode::Edit] {
            let state = detail_toolbar_state(mode, true, true);
            assert!(!state.add, "mode={mode:?}");
            assert!(!state.copy, "mode={mode:?}");
            assert!(!state.edit, "mode={mode:?}");
            assert!(state.save, "mode={mode:?}");
            assert!(state.revert, "mode={mode:?}");
            assert!(!state.delete, "mode={mode:?}");
            assert!(state.print, "mode={mode:?}");
            assert!(state.back, "mode={mode:?}");
        }
        // 设计器未就绪时打印禁用（源 designerPane == null）。
        assert!(!detail_toolbar_state(DetailMode::Edit, true, false).print);
    }

    #[test]
    fn should_write_back_print_attribute_only_outside_view_mode() {
        // 源 `openPrintDialog(currentMode != DetailMode.VIEW)`：VIEW 只读会话打印不落模板。
        assert!(!print_commits_template(DetailMode::View));
        for mode in [DetailMode::Add, DetailMode::Copy, DetailMode::Edit] {
            assert!(print_commits_template(mode), "mode={mode:?}");
        }
    }

    #[test]
    fn should_keep_new_template_meta_when_applying_add_with_prefill() {
        // 对齐源 PrinterTplDetailViewMetaPrefillTest：ADD 保留名称/引擎/纸张/备注且不带 id。
        let prefill = detail_prefill_template();
        let entry = prepare_detail_entry(DetailMode::Add, Some(&prefill)).expect("预填应可加载");
        assert_eq!(entry.prefill, prefill);
        assert_eq!((entry.doc.paper.width, entry.doc.paper.height), (80, 60));
        assert!(entry.doc.models.is_empty());
        let draft =
            build_save_draft(&entry.doc, &entry.prefill, DetailMode::Add).expect("草稿应可组装");
        assert_eq!(draft.id, None);
        assert_eq!(draft.name, "标签A");
        assert_eq!(draft.engine_type, PrtToolType::OptiLabel);
        assert_eq!(draft.paper_width, Some(80));
        assert_eq!(draft.paper_height, Some(60));
        assert_eq!(draft.remark.as_deref(), Some("备注"));
        assert!(draft.template_content.is_some());
    }

    #[test]
    fn should_deep_copy_template_for_copy_mode_and_clear_identity() {
        let source = sample_tpl(
            42,
            "标签",
            Some(PrtToolType::OptiLabel),
            Some(r#"{"modelList":[]}"#),
        );
        let copy = deep_copy_for_paste(Some(&source));
        assert_eq!(copy.id, 0);
        assert_eq!(copy.name, "标签（副本）");
        assert_eq!(copy.engine_type, source.engine_type);
        assert_eq!(copy.paper_width, source.paper_width);
        assert_eq!(copy.paper_height, source.paper_height);
        assert_eq!(copy.template_content, source.template_content);
        assert_eq!(copy.remark, source.remark);
        assert!(copy.created_by.is_empty());
        assert!(copy.created_at.is_empty());
        assert!(copy.updated_by.is_empty());
        assert!(copy.updated_at.is_empty());

        // 无源时返回空白模板。
        let blank = deep_copy_for_paste(None);
        assert_eq!(blank, blank_detail_template());
        assert_eq!(blank.id, 0);
        assert_eq!(blank.name, "");
        assert_eq!(blank.engine_type, None);
    }

    #[test]
    fn should_prefill_detail_by_mode() {
        let source = sample_tpl(
            7,
            "模板",
            Some(PrtToolType::OptiLabel),
            Some(r#"{"modelList":[]}"#),
        );
        assert_eq!(detail_prefill(DetailMode::View, Some(&source)), source);
        assert_eq!(detail_prefill(DetailMode::Edit, Some(&source)), source);
        let copy = detail_prefill(DetailMode::Copy, Some(&source));
        assert_eq!(copy.name, "模板（副本）");
        assert_eq!(copy.id, 0);
        let add = detail_prefill(DetailMode::Add, None);
        assert_eq!(add, blank_detail_template());
    }

    #[test]
    fn should_report_template_load_failure_for_detail_entry() {
        let mut broken = detail_prefill_template();
        broken.template_content = Some("{broken".to_owned());
        let error =
            prepare_detail_entry(DetailMode::Edit, Some(&broken)).expect_err("损坏模板应加载失败");
        assert!(
            error.to_string().contains("模板内容解析失败："),
            "错误应带解析前缀：{error}"
        );
    }

    #[test]
    fn should_prepare_detail_entry_for_view_and_copy_modes() {
        let source = sample_tpl(
            9,
            "模板A",
            Some(PrtToolType::OptiLabel),
            Some(
                r#"{"modelList":[{"classify":"paper","width":60,"height":40},{"classify":"text","title":"文本"}]}"#,
            ),
        );
        let view = prepare_detail_entry(DetailMode::View, Some(&source)).expect("查看应可加载");
        assert_eq!(view.prefill, source);
        assert_eq!(view.doc.models.len(), 1);
        let copy = prepare_detail_entry(DetailMode::Copy, Some(&source)).expect("复制应可加载");
        assert_eq!(copy.prefill.name, "模板A（副本）");
        assert_eq!(copy.prefill.id, 0);
        assert_eq!(copy.doc.models.len(), 1);
    }

    #[test]
    fn should_map_row_actions_to_detail_modes() {
        assert_eq!(row_detail_mode(RowAction::View), DetailMode::View);
        assert_eq!(row_detail_mode(RowAction::Edit), DetailMode::Edit);
        assert_eq!(row_detail_mode(RowAction::Copy), DetailMode::Copy);
    }

    #[test]
    fn should_build_exact_detail_confirm_specs() {
        // 查看态切换/返回无需确认；非查看态均需危险确认。
        assert_eq!(detail_leave_guard_spec(DetailMode::View, "返回列表"), None);
        for (mode, action, message) in [
            (DetailMode::Add, "新增", "确认放弃当前内容并新增?"),
            (DetailMode::Copy, "复制", "确认放弃当前内容并复制?"),
            (DetailMode::Edit, "返回列表", "确认放弃当前内容并返回列表?"),
        ] {
            let spec = detail_leave_guard_spec(mode, action).expect("非查看态应确认");
            assert_eq!(spec, detail_leave_confirm(action));
            assert_eq!(spec.variant, MessageVariant::DangerConfirm);
            assert_eq!(spec.title, "操作确认");
            assert_eq!(spec.message, message);
            assert_eq!(spec.confirm_button_text(), "继续");
            assert_eq!(
                spec.banner_text().as_deref(),
                Some("当前未保存的内容将丢失")
            );
        }

        let revert = detail_revert_confirm();
        assert_eq!(revert.variant, MessageVariant::DangerConfirm);
        assert_eq!(revert.title, "放弃确认");
        assert_eq!(revert.message, "确认放弃当前所有改动?");
        assert_eq!(revert.confirm_button_text(), "放弃");
        assert_eq!(
            revert.banner_text().as_deref(),
            Some("放弃后未保存的改动将丢失")
        );

        let delete = detail_delete_confirm("标签A");
        assert_eq!(delete.variant, MessageVariant::DangerConfirm);
        assert_eq!(delete.title, "删除确认");
        assert_eq!(delete.message, "确认删除打印模板「标签A」?");
        assert_eq!(delete.confirm_button_text(), "删除");
        assert_eq!(delete.banner_text().as_deref(), Some("此操作不可恢复"));

        let errors = vec![
            ValidationError {
                target: ValidationTarget::Paper,
                message: "纸张宽高必须大于 0".to_owned(),
            },
            ValidationError {
                target: ValidationTarget::Model(1),
                message: "模板只允许一个动态表格".to_owned(),
            },
        ];
        let spec = detail_validation_error_spec(&errors);
        assert_eq!(spec.variant, MessageVariant::Error);
        assert_eq!(spec.title, DETAIL_VALIDATE_TITLE);
        assert_eq!(
            spec.message,
            format!("{DETAIL_VALIDATE_PREFIX}纸张宽高必须大于 0\n模板只允许一个动态表格")
        );
        assert_eq!(spec.confirm_button_text(), "关闭");
        assert_eq!(spec.cancel_button_text(), None);
    }

    #[test]
    fn should_decide_revert_outcome_by_mode() {
        assert_eq!(revert_outcome(DetailMode::View), RevertOutcome::Noop);
        assert_eq!(revert_outcome(DetailMode::Add), RevertOutcome::BackToList);
        assert_eq!(revert_outcome(DetailMode::Copy), RevertOutcome::ViewSource);
        assert_eq!(revert_outcome(DetailMode::Edit), RevertOutcome::ViewSource);
    }

    #[test]
    fn should_validate_save_fields_in_source_order() {
        // 名称 → 引擎 → 内容。
        assert_eq!(check_save_fields("  ", None, None), Err(DETAIL_NAME_EMPTY));
        assert_eq!(
            check_save_fields("标签", None, None),
            Err(DETAIL_ENGINE_MISSING)
        );
        assert_eq!(
            check_save_fields("标签", Some(PrtToolType::OptiLabel), None),
            Err(DETAIL_CONTENT_EMPTY)
        );
        assert_eq!(
            check_save_fields("标签", Some(PrtToolType::OptiLabel), Some("  ")),
            Err(DETAIL_CONTENT_EMPTY)
        );
        assert_eq!(
            check_save_fields("标签", Some(PrtToolType::OptiLabel), Some("{}")),
            Ok(())
        );
        assert_eq!(DETAIL_NAME_EMPTY, "模板名称不能为空");
        assert_eq!(DETAIL_ENGINE_MISSING, "请选择引擎类型");
        assert_eq!(DETAIL_CONTENT_EMPTY, "模板内容不能为空");
    }

    #[test]
    fn should_build_save_draft_with_id_and_remark_by_mode() {
        let doc = detail_doc_with_text();
        let mut prefill = detail_prefill_template();
        let add = build_save_draft(&doc, &prefill, DetailMode::Add).expect("新增草稿应成功");
        assert_eq!(add.id, None);
        assert_eq!(add.paper_width, Some(80));
        assert_eq!(add.paper_height, Some(60));
        assert_eq!(add.remark.as_deref(), Some("备注"));
        let content = add.template_content.clone().expect("模板内容应存在");
        let loaded = model::load_template(&content).expect("保存内容应可回读");
        assert_eq!((loaded.paper.width, loaded.paper.height), (80, 60));
        assert_eq!(loaded.models.len(), 1);
        assert_eq!(loaded.models[0].title.as_deref(), Some("文本"));

        let copy = build_save_draft(&doc, &prefill, DetailMode::Copy).expect("复制草稿应成功");
        assert_eq!(copy.id, None);

        prefill.id = 42;
        let edit = build_save_draft(&doc, &prefill, DetailMode::Edit).expect("编辑草稿应成功");
        assert_eq!(edit.id, Some(42));
        assert_eq!(edit.remark.as_deref(), Some("备注"));

        // 备注缺失时保持 None；名称/引擎缺失在字段校验阶段失败。
        prefill.remark = None;
        let edit = build_save_draft(&doc, &prefill, DetailMode::Edit).expect("编辑草稿应成功");
        assert_eq!(edit.remark, None);
        prefill.name = " ".to_owned();
        assert_eq!(
            build_save_draft(&doc, &prefill, DetailMode::Edit),
            Err(DETAIL_NAME_EMPTY.to_owned())
        );
        prefill.name = "标签".to_owned();
        prefill.engine_type = None;
        assert_eq!(
            build_save_draft(&doc, &prefill, DetailMode::Edit),
            Err(DETAIL_ENGINE_MISSING.to_owned())
        );
    }

    #[test]
    fn should_persist_and_reload_detail_draft_through_service() {
        let dir = temp_dir();
        let db_path = dir.join("detail.db");
        let pool = open_pool(&db_path, "detail-key").unwrap();
        {
            let mut conn = pool.get().unwrap();
            run_migrations(&mut conn).unwrap();
        }
        let service = PrinterTplService::new(pool);
        let doc = detail_doc_with_text();
        let prefill = detail_prefill_template();
        let draft = build_save_draft(&doc, &prefill, DetailMode::Add).expect("新增草稿应可组装");
        let saved = service.save(draft).expect("保存应成功");
        assert!(saved.id > 0);
        assert_eq!(saved.name, "标签A");
        assert_eq!(saved.engine_type, Some(PrtToolType::OptiLabel));
        assert_eq!(
            (saved.paper_width, saved.paper_height),
            (Some(80), Some(60))
        );
        assert_eq!(saved.remark.as_deref(), Some("备注"));
        let reloaded = model::load_template(saved.template_content.as_deref().unwrap_or_default())
            .expect("保存内容应可回读");
        assert_eq!((reloaded.paper.width, reloaded.paper.height), (80, 60));
        assert_eq!(reloaded.models.len(), 1);
        assert_eq!(reloaded.models[0].title.as_deref(), Some("文本"));

        // 保存后以保存实体重进编辑：草稿带源主键走更新而非重复插入，审计与备注保留。
        let mut edit_prefill = saved.clone();
        edit_prefill.name = "标签B".to_owned();
        edit_prefill.template_content = None;
        let edit_draft =
            build_save_draft(&reloaded, &edit_prefill, DetailMode::Edit).expect("编辑草稿应可组装");
        assert_eq!(edit_draft.id, Some(saved.id));
        let updated = service.save(edit_draft).expect("更新应成功");
        assert_eq!(updated.id, saved.id);
        assert_eq!(updated.name, "标签B");
        assert_eq!(updated.created_by, saved.created_by);
        assert_eq!(updated.created_at, saved.created_at);
        assert_eq!(updated.remark, saved.remark);
        let all = service.find_all().expect("列表应可查询");
        assert_eq!(all.len(), 1);
        drop(service);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_render_detail_toolbar_and_readonly_hint_in_slint() {
        let source = include_str!("../../ui/pages/printer_tpl.slint");
        let detail = source
            .split("if PrinterTplPageState.detail-visible : VerticalLayout")
            .nth(1)
            .expect("应存在详情视图分支");
        assert!(
            detail.contains("只读模式：点击工具栏「编辑」后可修改模板"),
            "详情应包含 VIEW 只读提示文案"
        );
        // 按钮顺序 [新增][复制][编辑][保存][放弃][删除] ... [打印] ... [返回]。
        let mut cursor = 0;
        for label in ["新增", "复制", "编辑", "保存", "放弃", "删除"] {
            let needle = format!("text: \"{label}\"");
            let position = detail[cursor..]
                .find(&needle)
                .unwrap_or_else(|| panic!("详情工具栏缺少按钮 {label}"));
            cursor += position + needle.len();
        }
        for label in ["打印", "返回"] {
            let needle = format!("text: \"{label}\"");
            let position = detail[cursor..]
                .find(&needle)
                .unwrap_or_else(|| panic!("详情工具栏缺少按钮 {label}"));
            cursor += position + needle.len();
        }
        for forbidden in ["撤销", "放弃修改", "打印设置", "打印预览"] {
            assert!(
                !detail.contains(forbidden),
                "详情工具栏不应出现旧文案 {forbidden}"
            );
        }
    }

    #[test]
    fn should_keep_detail_toast_wording() {
        assert_eq!(DETAIL_SAVED_TOAST, "模板保存成功，可继续编辑");
        assert_eq!(DETAIL_DELETED_TOAST, "已删除打印模板");
    }
}
