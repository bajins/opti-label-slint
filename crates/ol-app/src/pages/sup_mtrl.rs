//! 供应商物料管理页：表单纯逻辑、弹窗规格、表格模型与页面控制器。
//!
//! 核心逻辑：纯函数负责表单预填（新增/编辑/复制/查看）、必填与供应商选中校验、
//! 实体归一、下拉候选过滤与弹窗文案，均可在无界面环境下单测；[`SupMtrlPage`]
//! 作为页面控制器持有分页表格状态、当前页列表项、供应商下拉候选与表单草稿。
//! 列表查询、供应商候选加载、按主键回查、保存、删除、导入与模板写盘均经后台任务
//! 执行，结果回到界面线程后只更新 Slint 全局状态、消息弹窗与通知。
//!
//! 交互约定：编辑/查看保留源主键，新增/复制主键恒为 0 走插入；仅在查看态禁用供应商
//! 下拉，新增/复制/编辑均可选择并提交，提交前校验编辑器文本与选中供应商编码精确一致，
//! 不一致以警告通知提示 `请从下拉选择供应商`；所有异步结果用进程级递增令牌校验，
//! 避免页面销毁重建后旧结果误投递到新实例或重复弹层。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ol_core::error::AppError;
use ol_core::excel::{SupMtrlImportRow, parse_sup_mtrl_workbook, write_sup_mtrl_template};
use ol_core::javacompat::str::java_is_blank;
use ol_core::model::{OcrLabelSup, OcrLabelSupMtrl, SYSTEM_ACTOR, normalize_trimmed_text};
use ol_core::paging::PageResult;
use ol_core::service::ocr_label_sup::OcrLabelSupService;
use ol_core::service::ocr_label_sup_mtrl::{OcrLabelSupMtrlService, SupMtrlImportSummary};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tracing::warn;

use crate::app::{
    AppWindow, ComboItem as SlintComboItem, SupMtrlFormState, SupMtrlPageState, TableCell,
    TableColumn, TableRow,
};
use crate::combo::{ComboItem, filter_combo_items, find_item_by_value, sup_combo_item};
use crate::dialog::{DialogLayer, MessageSpec};
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::shell::{self, open_layer, open_message, with_current_page};
use crate::slint_ids::{from_slint_id, to_slint_id};
use crate::table::{CellAlign, CellKind, PagedTableState, SelectionState};
use crate::toast::ToastKind;

use super::import_flow::{ImportTaskResult, run_import_task};
pub use super::sup::{FormMode, dialog_title};
use super::sup::{import_failed_dialog, import_io_error_dialog, template_failed_dialog};

/// 供应商下拉编辑器文本与选中项不一致时的警告文案。
const SELECT_SUPPLIER_WARNING: &str = "请从下拉选择供应商";

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 供应商物料表单草稿：与界面输入字段一一对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupMtrlForm {
    /// 主键；新增与复制为 0，编辑与查看保留源主键。
    pub id: i64,
    /// 所属供应商主键；新增/复制未选择时为 0。
    pub sup_id: i64,
    /// 供应商编码（界面编辑器显示值）。
    pub sup_code: String,
    /// 供应商物料编码原始输入。
    pub sup_mtrl_code: String,
    /// 标准物料编码原始输入。
    pub mtrl_code: String,
    /// 备注原始输入。
    pub remark: String,
}

/// 构造空白供应商物料表单：主键与供应商主键为 0，其余字段为空串。
fn blank_form() -> SupMtrlForm {
    SupMtrlForm {
        id: 0,
        sup_id: 0,
        sup_code: String::new(),
        sup_mtrl_code: String::new(),
        mtrl_code: String::new(),
        remark: String::new(),
    }
}

/// 按模式与源实体预填表单草稿。
///
/// 形参 `mode`：表单模式；
/// 形参 `source`：编辑/查看/复制的源实体；新增为 `None`。
///
/// 新增恒为空表单且主键为 0；复制清空主键、供应商与供应商物料编码，保留物料编码与备注；
/// 编辑与查看预填全部字段并保留源主键；源实体缺失时回落为空白表单。
pub fn form_for(mode: FormMode, source: Option<&OcrLabelSupMtrl>) -> SupMtrlForm {
    match mode {
        FormMode::Add => blank_form(),
        FormMode::Copy => match source {
            Some(source) => SupMtrlForm {
                id: 0,
                sup_id: 0,
                sup_code: String::new(),
                sup_mtrl_code: String::new(),
                mtrl_code: source.mtrl_code.clone(),
                remark: source.remark.clone().unwrap_or_default(),
            },
            None => blank_form(),
        },
        FormMode::Edit | FormMode::View => match source {
            Some(source) => SupMtrlForm {
                id: source.id,
                sup_id: source.sup_id,
                sup_code: source.sup_code.clone(),
                sup_mtrl_code: source.sup_mtrl_code.clone(),
                mtrl_code: source.mtrl_code.clone(),
                remark: source.remark.clone().unwrap_or_default(),
            },
            None => blank_form(),
        },
    }
}

/// 校验供应商物料表单必填项，按供应商、供应商物料编码、物料编码顺序收集全部错误。
///
/// 形参 `form`：待校验的表单草稿。
///
/// 供应商主键必须为正且供应商编码非 Java 空白；两个编码均按 Java 空白语义判空
/// （半角/全角空格与制表符视为空白，NBSP 不视为空白）。
pub fn validate(form: &SupMtrlForm) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if form.sup_id <= 0 || java_is_blank(&form.sup_code) {
        errors.push("请选择供应商".to_owned());
    }
    if java_is_blank(&form.sup_mtrl_code) {
        errors.push("供应商物料编码不能为空".to_owned());
    }
    if java_is_blank(&form.mtrl_code) {
        errors.push("物料编码不能为空".to_owned());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 校验编辑器文本与下拉选中供应商一致。
///
/// 形参 `selected`：当前下拉选中项；
/// 形参 `editor_text`：编辑器当前文本。
///
/// 未选中或选中项业务值（供应商编码）与编辑器文本不完全一致（区分大小写）时返回
/// `请从下拉选择供应商`；新增/复制/编辑提交前均需调用。
pub fn validate_selected_supplier(
    selected: Option<&ComboItem>,
    editor_text: &str,
) -> Result<(), &'static str> {
    match selected {
        Some(item) if item.value == editor_text => Ok(()),
        _ => Err(SELECT_SUPPLIER_WARNING),
    }
}

/// 供应商物料表单字段级错误：与必填字段一一对应，供 FormRow 就地提示。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SupMtrlFieldErrors {
    /// 供应商字段错误。
    pub sup: String,
    /// 供应商物料编码字段错误。
    pub sup_mtrl_code: String,
    /// 物料编码字段错误。
    pub mtrl_code: String,
}

/// 把校验错误列表映射为字段级错误（未知错误仅保留在汇总列表中）。
///
/// 形参 `errors`：校验返回的错误文案列表。
pub fn field_errors(errors: &[String]) -> SupMtrlFieldErrors {
    let mut fields = SupMtrlFieldErrors::default();
    for error in errors {
        match error.as_str() {
            "请选择供应商" => fields.sup = error.clone(),
            "供应商物料编码不能为空" => fields.sup_mtrl_code = error.clone(),
            "物料编码不能为空" => fields.mtrl_code = error.clone(),
            _ => {}
        }
    }
    fields
}

/// 过滤已映射到字段级提示的错误，仅返回需在汇总列表展示的未知错误。
///
/// 形参 `errors`：校验返回的错误文案列表。
pub fn unmapped_errors(errors: &[String]) -> Vec<String> {
    errors
        .iter()
        .filter(|error| field_errors(std::slice::from_ref(*error)) == SupMtrlFieldErrors::default())
        .cloned()
        .collect()
}

/// 按编辑器文本在全部供应商候选中按编码精确匹配（对齐源 `StringConverter.fromString`）。
///
/// 形参 `candidates`：全部供应商候选（来自 `find_all`）；
/// 形参 `editor_text`：供应商编辑器当前文本。
///
/// 空文本返回 `None`；匹配区分大小写且要求编码全等，无匹配返回 `None`。
pub fn resolve_supplier_by_exact_code<'a>(
    candidates: &'a [OcrLabelSup],
    editor_text: &str,
) -> Option<&'a OcrLabelSup> {
    if editor_text.is_empty() {
        return None;
    }
    candidates
        .iter()
        .find(|supplier| supplier.code == editor_text)
}

/// 提交前解析供应商选中项，并在精确匹配时回填草稿的供应商主键与编码。
///
/// 形参 `candidates`：全部供应商候选（来自 `find_all`）；
/// 形参 `selected_value`：当前下拉选中编码；
/// 形参 `editor_text`：编辑器当前文本；
/// 形参 `draft`：表单草稿，精确匹配成功时写入 `sup_id` 与 `sup_code`。
///
/// 匹配顺序：
/// 1. 全部候选中按编码精确匹配（等价失焦 `fromString` 选中，输入完整编码无需点选下拉）；
/// 2. 候选尚未加载或草稿来自既有记录时，回退为草稿 `sup_id > 0` 且 `sup_code == editor_text`；
/// 3. 最后按当前选中值解析，仅当选中编码与编辑器文本一致时有效。
///
/// 返回 `None` 表示编辑器文本与任何有效选中均不一致，调用方应提示 `请从下拉选择供应商`。
pub fn resolve_submit_supplier_item(
    candidates: &[OcrLabelSup],
    selected_value: &str,
    editor_text: &str,
    draft: &mut SupMtrlForm,
) -> Option<ComboItem> {
    if let Some(supplier) = resolve_supplier_by_exact_code(candidates, editor_text) {
        draft.sup_id = supplier.id;
        draft.sup_code = supplier.code.clone();
        return Some(sup_combo_item(supplier));
    }
    if editor_text.is_empty() {
        return None;
    }
    if draft.sup_id > 0 && draft.sup_code == editor_text {
        return Some(ComboItem {
            value: draft.sup_code.clone(),
            label: String::new(),
        });
    }
    let all = all_sup_items(candidates);
    let item = find_item_by_value(&all, selected_value)?;
    if item.value == editor_text {
        Some(item.clone())
    } else {
        None
    }
}

/// 把表单草稿转换为持久化实体。
///
/// 形参 `form`：供应商物料表单草稿。
///
/// 主键保持原值（新增/复制为 0 走插入，编辑保留源主键走更新）；备注经 `java_trim`
/// 归一后空串转为 `None`；两编码原样交给服务层剥离空白并校验。
pub fn to_entity(form: &SupMtrlForm) -> OcrLabelSupMtrl {
    OcrLabelSupMtrl {
        id: form.id,
        sup_id: form.sup_id,
        sup_code: form.sup_code.clone(),
        sup_name: String::new(),
        sup_mtrl_code: form.sup_mtrl_code.clone(),
        mtrl_code: form.mtrl_code.clone(),
        remark: normalize_trimmed_text(&form.remark),
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 删除确认弹窗规格：危险确认、红色「删除」按钮与不可恢复横幅。
///
/// 形参 `count`：待删除的供应商物料数量。
pub fn delete_confirm(count: usize) -> MessageSpec {
    MessageSpec::danger_confirm(
        "删除确认",
        format!("确定要删除选中的 {count} 条供应商物料吗?"),
        "删除",
        "此操作不可恢复",
    )
}

/// 导入确认弹窗规格：普通确认，正文插值文件名。
///
/// 形参 `file_name`：待导入文件名。
pub fn import_confirm(file_name: &str) -> MessageSpec {
    MessageSpec::confirm(
        "导入确认",
        format!("确定导入 {file_name} 吗?重复数据将跳过,错误将阻止导入。"),
    )
}

/// 导入成功通知文案。
///
/// 形参 `inserted`：新增条数；
/// 形参 `skipped`：跳过已存在条数。
pub fn import_success_text(inserted: usize, skipped: usize) -> String {
    format!("导入完成: 新增 {inserted} 条, 跳过已存在 {skipped} 条")
}

/// 把导入任务结果映射为需要展示的消息弹窗；成功摘要返回 `None`。
///
/// 形参 `result`：导入任务结果。
///
/// 明细/业务校验错误映射为导入失败明细弹窗；文件级或内部错误映射为固定 IO 失败弹窗。
pub fn import_result_dialog<S>(result: &ImportTaskResult<S>) -> Option<MessageSpec> {
    match result {
        ImportTaskResult::Summary(_) => None,
        ImportTaskResult::ParseErrors(detail) => Some(import_failed_dialog(detail)),
        ImportTaskResult::FileError(_) => Some(import_io_error_dialog()),
    }
}

/// 供应商物料导入模板默认文件名。
pub const SUP_MTRL_TEMPLATE_FILE_NAME: &str = "供应商物料导入模板.xlsx";
/// 保存成功通知文案。
pub const SUP_MTRL_SAVED_TOAST: &str = "供应商物料保存成功";
/// 模板保存成功通知文案。
pub const SUP_MTRL_TEMPLATE_SAVED_TOAST: &str = "模板已保存";

/// 删除成功通知文案。
///
/// 形参 `count`：已删除数量。
pub fn sup_mtrl_deleted_toast(count: usize) -> String {
    format!("已删除 {count} 条供应商物料")
}

/// 把全部供应商实体转换为下拉选项（值为编码、标签为 `名称 (编码)`）。
///
/// 形参 `suppliers`：供应商实体列表。
fn all_sup_items(suppliers: &[OcrLabelSup]) -> Vec<ComboItem> {
    suppliers.iter().map(sup_combo_item).collect()
}

/// 按搜索关键字过滤供应商下拉选项，返回保序的匹配子集。
///
/// 形参 `items`：全部候选下拉项；
/// 形参 `query`：搜索关键字；为空时返回全部。
fn filter_sup_items(items: &[ComboItem], query: &str) -> Vec<ComboItem> {
    filter_combo_items(items, query)
        .into_iter()
        .filter_map(|index| items.get(index).cloned())
        .collect()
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

/// 构建单元格模型。
///
/// 形参 `text`：单元格文本；
/// 形参 `kind`：单元格渲染类型。
fn table_cell(text: String, kind: CellKind) -> TableCell {
    TableCell {
        text: text.into(),
        kind: kind.index(),
    }
}

/// 构建供应商物料表格列定义（不含表格内置的勾选列）。
///
/// 列顺序为供应商编码、供应商名称、供应商物料编码、物料编码、备注与四列审计；
/// 全部列可排序，排序键与仓储白名单一致。
fn table_columns() -> Vec<TableColumn> {
    let text_column = |key: &str, title: &str, min_width: i32| TableColumn {
        key: key.into(),
        title: title.into(),
        min_width,
        stretch: min_width,
        align: CellAlign::Left.index(),
        kind: CellKind::Text.index(),
        sortable: true,
    };
    let audit_column = |key: &str, title: &str, min_width: i32, kind: CellKind| TableColumn {
        key: key.into(),
        title: title.into(),
        min_width,
        stretch: min_width,
        align: CellAlign::Center.index(),
        kind: kind.index(),
        sortable: true,
    };
    // 最小宽取源 TableUtils 像素值（字符数 × 15 + 40；审计人 110、时间 170）。
    vec![
        text_column("sup.code", "供应商编码", 160),
        text_column("sup.name", "供应商名称", 220),
        text_column("sup_mtrl_code", "供应商物料编码", 190),
        text_column("mtrl_code", "物料编码", 160),
        text_column("remark", "备注", 70),
        audit_column("created_by", "创建人", 110, CellKind::Text),
        audit_column("created_at", "创建时间", 170, CellKind::DateTime),
        audit_column("updated_by", "更新人", 110, CellKind::Text),
        audit_column("updated_at", "更新时间", 170, CellKind::DateTime),
    ]
}

/// 把供应商物料实体转换为表格行模型。
///
/// 形参 `item`：供应商物料实体（含 JOIN 填充的供应商编码/名称）；
/// 形参 `selected`：该行是否已勾选。
fn table_row(item: &OcrLabelSupMtrl, selected: bool) -> TableRow {
    let cells = vec![
        table_cell(item.sup_code.clone(), CellKind::Text),
        table_cell(item.sup_name.clone(), CellKind::Text),
        table_cell(item.sup_mtrl_code.clone(), CellKind::Text),
        table_cell(item.mtrl_code.clone(), CellKind::Text),
        table_cell(item.remark.clone().unwrap_or_default(), CellKind::Text),
        table_cell(item.created_by.clone(), CellKind::Text),
        table_cell(item.created_at.clone(), CellKind::DateTime),
        table_cell(item.updated_by.clone(), CellKind::Text),
        table_cell(item.updated_at.clone(), CellKind::DateTime),
    ];
    TableRow {
        id: to_slint_id(item.id),
        selected,
        cells: ModelRc::new(VecModel::from(cells)),
    }
}

/// 把当前页列表项与勾选集合转换为行模型列表。
///
/// 形参 `items`：当前页列表项；
/// 形参 `table`：分页表格状态（提供当前页勾选行编号）。
fn rows_from_items(items: &[OcrLabelSupMtrl], table: &PagedTableState) -> Vec<TableRow> {
    let selected = table.selected_ids();
    items
        .iter()
        .map(|item| table_row(item, selected.contains(&item.id)))
        .collect()
}

/// 表单会话：当前模式、草稿与会话令牌；草稿主键即当前源 id。
struct FormSession {
    /// 会话令牌：用于丢弃被取消/替换会话的旧保存回调。
    token: u64,
    /// 当前表单模式；查看态切换编辑后更新为 [`FormMode::Edit`]。
    mode: FormMode,
    /// 表单草稿，保持字段原值并随输入回调同步。
    draft: SupMtrlForm,
}

/// 提交前检查结果：就绪待保存、字段校验失败或供应商选择不一致警告。
enum SubmitCheck {
    /// 校验通过，携带会话令牌与待保存实体。
    Ready {
        /// 发起保存时的表单会话令牌。
        token: u64,
        /// 待保存的实体（装箱避免撑大枚举）。
        entity: Box<OcrLabelSupMtrl>,
    },
    /// 表单字段校验失败，错误已写入界面。
    InvalidForm,
    /// 供应商编辑器文本与选中项不一致，需提示警告。
    SelectionWarning,
}

/// 供应商物料管理页控制器：持有分页表格、当前页数据、供应商候选、关键字草稿与表单会话。
pub struct SupMtrlPage {
    /// 启动流控制器弱引用，避免控制器与页面缓存形成引用环。
    controller: Weak<StartupController>,
    /// 分页表格状态（页码、页大小、排序、筛选与选中集合）。
    table: RefCell<PagedTableState>,
    /// 当前页列表项，用于勾选变化时重建行模型。
    items: RefCell<Vec<OcrLabelSupMtrl>>,
    /// 全部供应商候选（弹窗下拉数据源）。
    sup_candidates: RefCell<Vec<OcrLabelSup>>,
    /// 当前写入界面下拉的过滤结果，供选中下标回查业务值。
    visible_sup_items: RefCell<Vec<ComboItem>>,
    /// 关键字输入草稿，查询仅在回车或点击「查询」时应用。
    keyword: RefCell<String>,
    /// 当前表单会话；未打开弹窗时为 `None`。
    form: RefCell<Option<FormSession>>,
    /// 是否已在本次页面实例内触发过首次加载。
    loaded: Cell<bool>,
    /// 列表查询请求令牌，用于丢弃乱序或跨实例的旧结果。
    load_token: Cell<u64>,
    /// 供应商候选查询请求令牌。
    sup_token: Cell<u64>,
    /// 是否已有行操作（查看/编辑/复制）在途，防止重复弹层。
    row_action_pending: Cell<bool>,
    /// 最近一次行操作请求令牌。
    row_action_token: Cell<u64>,
    /// 表单保存是否在途，避免重复提交。
    submitting: Cell<bool>,
    /// 导入任务是否在途，避免重复发起。
    importing: Cell<bool>,
}

impl SupMtrlPage {
    /// 发起一次分页查询：在后台线程调用服务，结果回界面线程路由。
    ///
    /// 形参 `controller`：启动流控制器，提供配置服务与后台任务入口。
    fn reload(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let Some(service) = mtrl_service(controller) else {
            window.global::<SupMtrlPageState>().set_loading(false);
            return;
        };
        let query = self.table.borrow().query();
        let token = next_request_token();
        self.load_token.set(token);
        window.global::<SupMtrlPageState>().set_loading(true);
        controller.spawn_task(
            move || service.page(query),
            move |controller, result| deliver_page_result(controller, token, result),
        );
    }

    /// 在后台加载全部供应商作为弹窗下拉候选。
    ///
    /// 形参 `controller`：启动流控制器，提供供应商服务与后台任务入口。
    fn load_suppliers(&self, controller: &Rc<StartupController>) {
        let Some(service) = sup_service(controller) else {
            return;
        };
        let token = next_request_token();
        self.sup_token.set(token);
        controller.spawn_task(
            move || service.find_all(),
            move |controller, result| deliver_suppliers_result(controller, token, result),
        );
    }

    /// 处理列表查询结果：应用分页状态、必要时自动回退重查，并同步全局模型。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `result`：服务返回的当前页结果或错误。
    fn handle_page_result(
        &self,
        controller: &Rc<StartupController>,
        result: Result<PageResult<OcrLabelSupMtrl>, AppError>,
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
                window.global::<SupMtrlPageState>().set_loading(false);
                self.sync_table(&window);
            }
            Err(error) => {
                window.global::<SupMtrlPageState>().set_loading(false);
                self.sync_table(&window);
                controller.toast(ToastKind::Error, error.to_string());
            }
        }
    }

    /// 把分页表格状态与当前页行模型同步到 Slint 全局 `SupMtrlPageState`。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `SupMtrlPageState` 全局。
    fn sync_table(&self, window: &AppWindow) {
        let global = window.global::<SupMtrlPageState>();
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

    /// 按搜索关键字刷新供应商下拉候选并写回表单全局。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `SupMtrlFormState` 全局；
    /// 形参 `query`：搜索关键字；为空时展示全部候选。
    fn apply_sup_filter(&self, window: &AppWindow, query: &str) {
        let all = all_sup_items(&self.sup_candidates.borrow());
        let filtered = filter_sup_items(&all, query);
        self.visible_sup_items.replace(filtered.clone());
        let global = window.global::<SupMtrlFormState>();
        global.set_sup_query(query.into());
        global.set_sup_items(combo_items_model(filtered));
    }

    /// 处理供应商搜索输入：更新过滤后的候选列表，保留选中值以检测手改文本不一致。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `SupMtrlFormState` 全局；
    /// 形参 `query`：编辑器当前搜索文本。
    fn update_sup_query(&self, window: &AppWindow, query: &str) {
        if self.form.borrow().is_none() {
            return;
        }
        self.apply_sup_filter(window, query);
        let global = window.global::<SupMtrlFormState>();
        global.set_sup_error("".into());
        global.set_errors(empty_errors());
    }

    /// 处理供应商下拉选中：按过滤列表下标回查供应商并回填草稿与编辑器编码。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `SupMtrlFormState` 全局；
    /// 形参 `index`：界面回传的候选下标（对应当前过滤列表）。
    fn select_supplier(&self, window: &AppWindow, index: i32) {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        if self.form.borrow().is_none() {
            return;
        }
        let Some(item) = self.visible_sup_items.borrow().get(index).cloned() else {
            return;
        };
        let Some(supplier) = self
            .sup_candidates
            .borrow()
            .iter()
            .find(|sup| sup.code == item.value)
            .cloned()
        else {
            return;
        };
        self.apply_selected_supplier(window, supplier);
    }

    /// 将指定供应商写入草稿并同步下拉选中值、编辑器文本与全量候选。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `SupMtrlFormState` 全局；
    /// 形参 `supplier`：已解析出的供应商实体。
    fn apply_selected_supplier(&self, window: &AppWindow, supplier: OcrLabelSup) {
        let all = all_sup_items(&self.sup_candidates.borrow());
        let selected_code = {
            let mut form = self.form.borrow_mut();
            let Some(session) = form.as_mut() else {
                return;
            };
            session.draft.sup_id = supplier.id;
            session.draft.sup_code = supplier.code.clone();
            supplier.code
        };
        self.visible_sup_items.replace(all.clone());
        let global = window.global::<SupMtrlFormState>();
        global.set_sup_selected_value(selected_code.clone().into());
        global.set_sup_editor_text(selected_code.into());
        global.set_sup_query("".into());
        global.set_sup_items(combo_items_model(all));
        global.set_sup_error("".into());
        global.set_errors(empty_errors());
    }

    /// 处理供应商编辑器失焦：按编码精确匹配全部候选（对齐源 `fromString` 行为）。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `SupMtrlFormState` 全局。
    ///
    /// 命中时选中该供应商并回填编码；无匹配时清空下拉选中值但保留草稿，
    /// 提交时编辑器文本与选中不一致仍提示 `请从下拉选择供应商`。
    fn resolve_editor_on_blur(&self, window: &AppWindow) {
        if self.form.borrow().is_none() {
            return;
        }
        let editor_text = window
            .global::<SupMtrlFormState>()
            .get_sup_editor_text()
            .to_string();
        let matched =
            resolve_supplier_by_exact_code(&self.sup_candidates.borrow(), &editor_text).cloned();
        match matched {
            Some(supplier) => self.apply_selected_supplier(window, supplier),
            None => {
                // 源 fromString 无匹配返回 null：清空选中编码，保留编辑器文本供提交校验提示。
                window
                    .global::<SupMtrlFormState>()
                    .set_sup_selected_value("".into());
                window
                    .global::<SupMtrlFormState>()
                    .set_errors(empty_errors());
            }
        }
    }

    /// 打开表单弹窗并写入全部全局状态，随后压入弹窗栈。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `mode`：表单模式；
    /// 形参 `source`：源实体（编辑/查看/复制提供，新增为 `None`）。
    ///
    /// 已有表单会话或弹窗栈中已存在供应商物料表单层时忽略本次打开，避免快速重复点击
    /// 行操作或异步回查结果叠加多层弹窗。
    fn open_form(
        &self,
        controller: &Rc<StartupController>,
        mode: FormMode,
        source: Option<OcrLabelSupMtrl>,
    ) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        if self.form.borrow().is_some() {
            return;
        }
        // 双重防护：若会话状态异常缺失但弹窗栈仍有供应商物料表单层，同样不重复压栈。
        let layer_open = controller
            .dialogs
            .borrow()
            .stack
            .contains(DialogLayer::SupMtrlForm);
        if layer_open {
            return;
        }
        let draft = form_for(mode, source.as_ref());
        let all = all_sup_items(&self.sup_candidates.borrow());
        self.visible_sup_items.replace(all.clone());
        let selected_value = if draft.sup_id > 0 {
            draft.sup_code.clone()
        } else {
            String::new()
        };
        let global = window.global::<SupMtrlFormState>();
        global.set_visible(true);
        global.set_mode(mode.index());
        global.set_title(dialog_title(mode).into());
        global.set_sup_items(combo_items_model(all));
        global.set_sup_query("".into());
        global.set_sup_editor_text(draft.sup_code.clone().into());
        global.set_sup_selected_value(selected_value.into());
        global.set_sup_mtrl_code(draft.sup_mtrl_code.clone().into());
        global.set_mtrl_code(draft.mtrl_code.clone().into());
        global.set_remark(draft.remark.clone().into());
        global.set_view_mode(mode == FormMode::View);
        global.set_edit_allowed(true);
        global.set_sup_error("".into());
        global.set_sup_mtrl_code_error("".into());
        global.set_mtrl_code_error("".into());
        global.set_errors(empty_errors());
        match source.as_ref() {
            Some(source) => {
                global.set_audit_created_by(source.created_by.clone().into());
                global.set_audit_created_at(source.created_at.clone().into());
                global.set_audit_updated_by(source.updated_by.clone().into());
                global.set_audit_updated_at(source.updated_at.clone().into());
            }
            None => {
                global.set_audit_created_by("".into());
                global.set_audit_created_at("".into());
                global.set_audit_updated_by("".into());
                global.set_audit_updated_at("".into());
            }
        }
        self.submitting.set(false);
        *self.form.borrow_mut() = Some(FormSession {
            token: next_request_token(),
            mode,
            draft,
        });
        open_layer(controller, DialogLayer::SupMtrlForm);
    }

    /// 同步全局当前值到草稿并校验，通过后标记提交在途并返回待保存结果。
    ///
    /// 形参 `window`：主窗口实例，用于读取 `SupMtrlFormState` 全局输入值。
    ///
    /// 无打开的表单会话或保存已在途时返回 `None`；字段校验失败写回错误列表；
    /// 编辑器文本与选中供应商不一致返回警告结果；全部通过时把选中供应商的
    /// `id/code` 写入草稿并转成实体（支持编辑模式更换供应商）。
    fn prepare_submit(&self, window: &AppWindow) -> Option<SubmitCheck> {
        if self.submitting.get() {
            return None;
        }
        let global = window.global::<SupMtrlFormState>();
        let mut form = self.form.borrow_mut();
        let session = form.as_mut()?;
        // 以界面当前值为准同步文本字段：输入框双向绑定与回调可能跨帧到达。
        session.draft.sup_mtrl_code = global.get_sup_mtrl_code().to_string();
        session.draft.mtrl_code = global.get_mtrl_code().to_string();
        session.draft.remark = global.get_remark().to_string();

        let editor_text = global.get_sup_editor_text().to_string();
        let selected_value = global.get_sup_selected_value().to_string();
        let candidates = self.sup_candidates.borrow().clone();
        // 提交前按精确编码解析选中项：输入完整编码无需点选下拉即可命中，手改不匹配返回 None。
        let selected_item = resolve_submit_supplier_item(
            &candidates,
            &selected_value,
            &editor_text,
            &mut session.draft,
        );

        if let Err(errors) = validate(&session.draft) {
            let fields = field_errors(&errors);
            let unmapped = unmapped_errors(&errors);
            global.set_sup_error(fields.sup.into());
            global.set_sup_mtrl_code_error(fields.sup_mtrl_code.into());
            global.set_mtrl_code_error(fields.mtrl_code.into());
            global.set_errors(errors_model(unmapped));
            return Some(SubmitCheck::InvalidForm);
        }
        if validate_selected_supplier(selected_item.as_ref(), &editor_text).is_err() {
            global.set_sup_error(SELECT_SUPPLIER_WARNING.into());
            global.set_sup_mtrl_code_error("".into());
            global.set_mtrl_code_error("".into());
            global.set_errors(empty_errors());
            return Some(SubmitCheck::SelectionWarning);
        }
        global.set_sup_error("".into());
        global.set_sup_mtrl_code_error("".into());
        global.set_mtrl_code_error("".into());
        global.set_errors(empty_errors());
        self.submitting.set(true);
        let token = session.token;
        let entity = Box::new(to_entity(&session.draft));
        Some(SubmitCheck::Ready { token, entity })
    }

    /// 清理当前表单会话并复位提交在途标记。
    fn clear_form(&self) {
        *self.form.borrow_mut() = None;
        self.submitting.set(false);
    }

    /// 仅当当前表单会话令牌匹配时清理会话并返回 `true`。
    ///
    /// 形参 `token`：保存任务发起时的表单会话令牌。
    fn take_form_if_token(&self, token: u64) -> bool {
        let mut form = self.form.borrow_mut();
        if form.as_ref().is_some_and(|session| session.token == token) {
            *form = None;
            self.submitting.set(false);
            true
        } else {
            false
        }
    }

    /// 仅当当前表单会话令牌匹配时解除提交在途标记。
    ///
    /// 形参 `token`：保存任务发起时的表单会话令牌。
    fn clear_submitting(&self, token: u64) {
        let form = self.form.borrow();
        if form.as_ref().is_some_and(|session| session.token == token) {
            self.submitting.set(false);
        }
    }

    /// 把关键字草稿写入表格筛选并回到首页重查。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `keyword`：查询关键字原文（空白视为清除筛选）。
    fn apply_keyword(&self, controller: &Rc<StartupController>, keyword: &str) {
        *self.keyword.borrow_mut() = keyword.to_owned();
        self.table.borrow_mut().set_filter("keyword", Some(keyword));
        self.reload(controller);
    }
}

impl PageController for SupMtrlPage {
    /// 首次激活时写入列定义与关键字，并同时加载列表与供应商弹窗候选；再次激活复用已加载状态。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let global = window.global::<SupMtrlPageState>();
        global.set_columns(ModelRc::new(VecModel::from(table_columns())));
        global.set_keyword(self.keyword.borrow().clone().into());
        if self.loaded.replace(true) {
            return;
        }
        self.reload(&controller);
        self.load_suppliers(&controller);
    }

    /// 以 `&dyn Any` 暴露自身，供当前页下转型访问。
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 创建供应商物料管理页控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<SupMtrlPage> {
    Rc::new(SupMtrlPage {
        controller: Rc::downgrade(controller),
        table: RefCell::new(PagedTableState::new()),
        items: RefCell::new(Vec::new()),
        sup_candidates: RefCell::new(Vec::new()),
        visible_sup_items: RefCell::new(Vec::new()),
        keyword: RefCell::new(String::new()),
        form: RefCell::new(None),
        loaded: Cell::new(false),
        load_token: Cell::new(0),
        sup_token: Cell::new(0),
        row_action_pending: Cell::new(false),
        row_action_token: Cell::new(0),
        submitting: Cell::new(false),
        importing: Cell::new(false),
    })
}

/// 绑定供应商物料管理页与表单弹窗的全部 Slint 全局回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let page_global = window.global::<SupMtrlPageState>();

    {
        let controller = Rc::clone(controller);
        page_global.on_add_clicked(move || {
            let _ = with_current_page(&controller, |page: &SupMtrlPage| {
                page.open_form(&controller, FormMode::Add, None);
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_import_clicked(move || choose_import_file(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_template_clicked(move || download_template(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_delete_clicked(move || request_delete(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_query_clicked(move |keyword| {
            let keyword = keyword.to_string();
            let _ = with_current_page(&controller, |page: &SupMtrlPage| {
                page.apply_keyword(&controller, &keyword);
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_keyword_changed(move |keyword| {
            let _ = with_current_page(&controller, |page: &SupMtrlPage| {
                *page.keyword.borrow_mut() = keyword.to_string();
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_select_row(move |row_id| toggle_row(&controller, row_id));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_select_all(move || toggle_all(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_sort_requested(move |key| request_sort(&controller, &key));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_page_requested(move |page_index| request_page(&controller, page_index));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_page_size_changed(move |page_size| {
            request_page_size(&controller, page_size);
        });
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_jump_requested(move |text| request_jump(&controller, &text));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_row_view(move |row_id| open_row_action(&controller, row_id, FormMode::View));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_row_edit(move |row_id| open_row_action(&controller, row_id, FormMode::Edit));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_row_copy(move |row_id| open_row_action(&controller, row_id, FormMode::Copy));
    }

    let form_global = window.global::<SupMtrlFormState>();

    {
        let controller = Rc::clone(controller);
        form_global.on_confirm(move || confirm_form(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_cancel(move || close_mtrl_form(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_edit_requested(move || edit_requested(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_sup_query_changed(move |query| {
            let query = query.to_string();
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            let _ = with_current_page(&controller, |page: &SupMtrlPage| {
                page.update_sup_query(&window, &query);
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_sup_selected(move |index| {
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            let _ = with_current_page(&controller, |page: &SupMtrlPage| {
                page.select_supplier(&window, index);
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_sup_editor_blurred(move || {
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            let _ = with_current_page(&controller, |page: &SupMtrlPage| {
                page.resolve_editor_on_blur(&window);
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_sup_mtrl_code_changed(move |text| {
            let text = text.to_string();
            update_draft(&controller, move |draft| draft.sup_mtrl_code = text);
            if let Some(window) = controller.window.upgrade() {
                window
                    .global::<SupMtrlFormState>()
                    .set_sup_mtrl_code_error("".into());
            }
        });
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_mtrl_code_changed(move |text| {
            let text = text.to_string();
            update_draft(&controller, move |draft| draft.mtrl_code = text);
            if let Some(window) = controller.window.upgrade() {
                window
                    .global::<SupMtrlFormState>()
                    .set_mtrl_code_error("".into());
            }
        });
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_remark_changed(move |text| {
            let text = text.to_string();
            update_draft(&controller, move |draft| draft.remark = text);
        });
    }
}

/// 重置供应商物料分页与表单全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例，用于同步 `SupMtrlPageState` 与 `SupMtrlFormState`。
pub fn reset_page_globals(window: &AppWindow) {
    let page = window.global::<SupMtrlPageState>();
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
    page.set_keyword("".into());
    page.set_can_delete(false);
    page.set_importing(false);
    reset_form_state(window);
}

/// 复位表单全局到初始空白状态：关闭弹窗、清空输入、候选与错误列表。
///
/// 形参 `window`：主窗口实例，用于同步 `SupMtrlFormState`。
fn reset_form_state(window: &AppWindow) {
    let form = window.global::<SupMtrlFormState>();
    form.set_visible(false);
    form.set_mode(FormMode::Add.index());
    form.set_title("".into());
    form.set_sup_items(combo_items_model(Vec::new()));
    form.set_sup_query("".into());
    form.set_sup_editor_text("".into());
    form.set_sup_selected_value("".into());
    form.set_sup_mtrl_code("".into());
    form.set_mtrl_code("".into());
    form.set_remark("".into());
    form.set_view_mode(false);
    form.set_edit_allowed(true);
    form.set_sup_error("".into());
    form.set_sup_mtrl_code_error("".into());
    form.set_mtrl_code_error("".into());
    form.set_errors(empty_errors());
    form.set_audit_created_by("".into());
    form.set_audit_created_at("".into());
    form.set_audit_updated_by("".into());
    form.set_audit_updated_at("".into());
}

/// 取得供应商物料服务；配置服务尚未就绪时提示错误通知并返回 `None`。
///
/// 形参 `controller`：启动流控制器。
fn mtrl_service(controller: &Rc<StartupController>) -> Option<Arc<OcrLabelSupMtrlService>> {
    let service = controller
        .context
        .config_services
        .get()
        .map(|services| Arc::clone(&services.sup_mtrl));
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

/// 把分页列表查询结果投递到当前供应商物料页实例；令牌不匹配或页面已切换时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起查询时的请求令牌；
/// 形参 `result`：后台查询结果。
fn deliver_page_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<PageResult<OcrLabelSupMtrl>, AppError>,
) {
    let _ = with_current_page(controller, move |page: &SupMtrlPage| {
        // 仅接受最新一次请求的结果，避免连续翻页或重建页面后旧响应覆盖新数据。
        if page.load_token.get() != token {
            return;
        }
        page.handle_page_result(controller, result);
    });
}

/// 把供应商候选查询结果投递到当前页面实例；令牌不匹配或页面已切换时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起查询时的请求令牌；
/// 形参 `result`：后台查询结果。
fn deliver_suppliers_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<Vec<OcrLabelSup>, AppError>,
) {
    let still_current = with_current_page(controller, |page: &SupMtrlPage| {
        page.sup_token.get() == token
    });
    if still_current != Some(true) {
        return;
    }
    match result {
        Ok(suppliers) => {
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            let _ = with_current_page(controller, move |page: &SupMtrlPage| {
                if page.sup_token.get() != token {
                    return;
                }
                page.sup_candidates.replace(suppliers);
                // 若候选在弹窗打开后才返回，按当前搜索词刷新下拉候选，避免列表空白。
                if page.form.borrow().is_some() {
                    let query = window
                        .global::<SupMtrlFormState>()
                        .get_sup_query()
                        .to_string();
                    page.apply_sup_filter(&window, &query);
                }
            });
        }
        Err(error) => controller.toast(ToastKind::Error, error.to_string()),
    }
}

/// 把分页或选中状态变化同步到表格全局并检查窗口可用性。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `f`：拿到当前页后执行的状态变更。
fn with_table_page(controller: &Rc<StartupController>, f: impl FnOnce(&SupMtrlPage, &AppWindow)) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, move |page: &SupMtrlPage| f(page, &window));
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
    let _ = with_current_page(controller, |page: &SupMtrlPage| {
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
    let _ = with_current_page(controller, |page: &SupMtrlPage| {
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
    let _ = with_current_page(controller, |page: &SupMtrlPage| {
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
    let _ = with_current_page(controller, |page: &SupMtrlPage| {
        let changed = page.table.borrow_mut().jump_to_page(text);
        if changed {
            page.reload(controller);
        }
    });
}

/// 在后台按主键回查最新实体，成功后以对应模式打开表单弹窗。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row_id`：界面回传的行编号；
/// 形参 `mode`：目标表单模式（查看/编辑/复制）。
///
/// 已有表单打开或行操作在途时忽略重复触发，防止双击等快速操作叠加多层弹窗；
/// 结果回投前校验请求令牌，页面重建后旧结果不会误开弹窗。
fn open_row_action(controller: &Rc<StartupController>, row_id: i32, mode: FormMode) {
    let Some(id) = from_slint_id(row_id) else {
        return;
    };
    let Some(service) = mtrl_service(controller) else {
        return;
    };
    let token = next_request_token();
    let accepted = with_current_page(controller, |page: &SupMtrlPage| {
        if page.form.borrow().is_some() || page.row_action_pending.replace(true) {
            return false;
        }
        page.row_action_token.set(token);
        true
    });
    if accepted != Some(true) {
        return;
    }
    controller.spawn_task(
        move || service.find_by_id(id),
        move |controller, result| {
            let deliver = with_current_page(controller, |page: &SupMtrlPage| {
                if page.row_action_token.get() != token {
                    return false;
                }
                page.row_action_pending.set(false);
                true
            });
            if deliver != Some(true) {
                return;
            }
            match result {
                Ok(Some(source)) => {
                    let _ = with_current_page(controller, move |page: &SupMtrlPage| {
                        page.open_form(controller, mode, Some(source));
                    });
                }
                Ok(None) => {
                    controller.toast(ToastKind::Error, format!("供应商物料不存在: id={id}"));
                    let _ = with_current_page(controller, |page: &SupMtrlPage| {
                        page.reload(controller);
                    });
                }
                Err(error) => controller.toast(ToastKind::Error, error.to_string()),
            }
        },
    );
}

/// 校验表单并提交保存；成功关闭当前会话弹窗、提示成功并重载列表，失败提示服务错误。
///
/// 形参 `controller`：启动流控制器。
fn confirm_form(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let outcome = with_current_page(controller, |page: &SupMtrlPage| {
        page.prepare_submit(&window)
    });
    match outcome.flatten() {
        Some(SubmitCheck::Ready { token, entity }) => save_form(controller, token, *entity),
        Some(SubmitCheck::SelectionWarning) => {
            controller.toast(ToastKind::Warning, SELECT_SUPPLIER_WARNING);
        }
        Some(SubmitCheck::InvalidForm) | None => {}
    }
}

/// 在后台保存供应商物料；仅当会话令牌仍匹配时关闭表单，避免旧保存结果影响新会话。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的表单会话令牌；
/// 形参 `entity`：待保存实体。
fn save_form(controller: &Rc<StartupController>, token: u64, entity: OcrLabelSupMtrl) {
    let Some(service) = mtrl_service(controller) else {
        let _ = with_current_page(controller, |page: &SupMtrlPage| {
            page.clear_submitting(token);
        });
        return;
    };
    let actor = current_actor(controller);
    controller.spawn_task(
        move || service.save(&entity, &actor),
        move |controller, result| match result {
            Ok(_saved) => {
                // 仅当仍是同一表单会话时关闭弹窗；会话已被取消或替换时保留新状态。
                let still_current = with_current_page(controller, |page: &SupMtrlPage| {
                    page.take_form_if_token(token)
                }) == Some(true);
                if still_current {
                    if let Some(window) = controller.window.upgrade() {
                        reset_form_state(&window);
                    }
                    close_form_layer_if_top(controller);
                }
                controller.toast(ToastKind::Success, SUP_MTRL_SAVED_TOAST);
                let _ = with_current_page(controller, |page: &SupMtrlPage| {
                    page.reload(controller);
                });
            }
            Err(error) => {
                let _ = with_current_page(controller, |page: &SupMtrlPage| {
                    page.clear_submitting(token);
                });
                controller.toast(ToastKind::Error, error.to_string());
            }
        },
    );
}

/// 查看态点击「编辑」：切换到编辑模式并移除审计显示，保留源主键与供应商选择。
///
/// 形参 `controller`：启动流控制器。
fn edit_requested(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let switched = with_current_page(controller, |page: &SupMtrlPage| {
        let mut form = page.form.borrow_mut();
        let Some(session) = form.as_mut() else {
            return false;
        };
        if session.mode != FormMode::View {
            return false;
        }
        session.mode = FormMode::Edit;
        true
    });
    if switched != Some(true) {
        return;
    }
    let global = window.global::<SupMtrlFormState>();
    global.set_mode(FormMode::Edit.index());
    global.set_title(dialog_title(FormMode::Edit).into());
    global.set_view_mode(false);
    global.set_errors(empty_errors());
    global.set_audit_created_by("".into());
    global.set_audit_created_at("".into());
    global.set_audit_updated_by("".into());
    global.set_audit_updated_at("".into());
}

/// 关闭供应商物料表单弹窗：清理页面会话、复位表单全局，并在栈顶仍为表单层时弹出。
///
/// 形参 `controller`：启动流控制器。
fn close_mtrl_form(controller: &Rc<StartupController>) {
    let _ = with_current_page(controller, |page: &SupMtrlPage| page.clear_form());
    if let Some(window) = controller.window.upgrade() {
        reset_form_state(&window);
    }
    close_form_layer_if_top(controller);
}

/// 当弹窗栈顶层为供应商物料表单层时弹出顶层弹窗。
///
/// 形参 `controller`：启动流控制器。
fn close_form_layer_if_top(controller: &Rc<StartupController>) {
    let is_top = controller
        .dialogs
        .borrow()
        .stack
        .top()
        .is_some_and(|layer| layer == DialogLayer::SupMtrlForm);
    if is_top {
        shell::close_top_dialog(controller);
    }
}

/// 供输入回调更新当前表单草稿字段并清除旧校验错误。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `apply`：修改草稿字段的闭包。
fn update_draft(controller: &Rc<StartupController>, apply: impl FnOnce(&mut SupMtrlForm)) {
    let updated = with_current_page(controller, move |page: &SupMtrlPage| {
        if let Some(session) = page.form.borrow_mut().as_mut() {
            apply(&mut session.draft);
            true
        } else {
            false
        }
    });
    if updated == Some(true) {
        clear_form_errors(controller);
    }
}

/// 清除表单校验错误列表。
///
/// 形参 `controller`：启动流控制器。
fn clear_form_errors(controller: &Rc<StartupController>) {
    if let Some(window) = controller.window.upgrade() {
        window
            .global::<SupMtrlFormState>()
            .set_errors(empty_errors());
    }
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

/// 弹出删除确认；确认后在后台批量删除并提示结果。
///
/// 形参 `controller`：启动流控制器。
fn request_delete(controller: &Rc<StartupController>) {
    let Some(ids) = with_current_page(controller, |page: &SupMtrlPage| {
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
            delete_materials(controller, &ids, count);
        })),
    );
}

/// 执行批量删除：成功后清空选中、提示并重载（删空回退由表格状态驱动）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `ids`：待删除的供应商物料主键列表；
/// 形参 `count`：待删除数量（用于成功通知）。
fn delete_materials(controller: &Rc<StartupController>, ids: &[i64], count: usize) {
    let Some(service) = mtrl_service(controller) else {
        return;
    };
    let ids = ids.to_vec();
    controller.spawn_task(
        move || service.delete(&ids),
        move |controller, result| match result {
            Ok(()) => {
                controller.toast(ToastKind::Success, sup_mtrl_deleted_toast(count));
                let _ = with_current_page(controller, |page: &SupMtrlPage| {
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

/// 选择导入文件并弹出二次确认。
///
/// 形参 `controller`：启动流控制器。
fn choose_import_file(controller: &Rc<StartupController>) {
    let Some(path) = rfd::FileDialog::new()
        .set_title("选择供应商物料导入文件")
        .add_filter("Excel 文件", &["xlsx", "xls"])
        .pick_file()
    else {
        return;
    };
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    open_message(
        controller,
        import_confirm(&file_name),
        Some(Box::new(move |controller| {
            start_import(controller, path);
        })),
    );
}

/// 在后台读取、解析并导入 Excel，按结果分类路由到通知/明细弹窗/IO 弹窗。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `path`：已确认的导入文件路径。
fn start_import(controller: &Rc<StartupController>, path: PathBuf) {
    let Some(service) = mtrl_service(controller) else {
        return;
    };
    // 同一页面实例已有导入在途时忽略重复触发；页面已切走时仍允许执行但不再刷新列表。
    if with_current_page(controller, |page: &SupMtrlPage| {
        page.importing.replace(true)
    }) == Some(true)
    {
        return;
    }
    set_importing(controller, true);
    let actor = current_actor(controller);
    controller.spawn_task(
        move || -> Result<ImportTaskResult<SupMtrlImportSummary>, AppError> {
            let result = run_import_task(
                &path,
                |bytes| -> Result<(Vec<SupMtrlImportRow>, Vec<String>), AppError> {
                    let parsed = parse_sup_mtrl_workbook(bytes)?;
                    Ok((parsed.rows, parsed.errors))
                },
                |rows| service.import_all(rows, &actor),
            );
            Ok(result)
        },
        |controller, result| {
            set_importing(controller, false);
            match result {
                Ok(ImportTaskResult::Summary(summary)) => {
                    controller.toast(
                        ToastKind::Success,
                        import_success_text(summary.inserted, summary.skipped),
                    );
                    let _ = with_current_page(controller, |page: &SupMtrlPage| {
                        page.importing.set(false);
                        page.reload(controller);
                    });
                }
                Ok(other) => {
                    let _ = with_current_page(controller, |page: &SupMtrlPage| {
                        page.importing.set(false);
                    });
                    if let Some(spec) = import_result_dialog(&other) {
                        open_message(controller, spec, None);
                    }
                }
                Err(error) => {
                    let _ = with_current_page(controller, |page: &SupMtrlPage| {
                        page.importing.set(false);
                    });
                    controller.toast(ToastKind::Error, error.to_string());
                }
            }
        },
    );
}

/// 同步导入中状态到页面全局，驱动「导入」按钮禁用/恢复。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `importing`：是否正在导入。
fn set_importing(controller: &StartupController, importing: bool) {
    if let Some(window) = controller.window.upgrade() {
        window.global::<SupMtrlPageState>().set_importing(importing);
    }
}

/// 选择保存路径并在后台生成空白导入模板；成功提示，失败记录日志并弹窗。
///
/// 形参 `controller`：启动流控制器。
fn download_template(controller: &Rc<StartupController>) {
    let Some(path) = rfd::FileDialog::new()
        .set_title("保存供应商物料导入模板")
        .set_file_name(SUP_MTRL_TEMPLATE_FILE_NAME)
        .add_filter("Excel 文件", &["xlsx"])
        .save_file()
    else {
        return;
    };
    controller.spawn_task(
        move || {
            let bytes = write_sup_mtrl_template()?;
            fs::write(&path, bytes).map_err(|error| {
                AppError::internal(format!("写入供应商物料导入模板失败：{error}"))
            })?;
            Ok(())
        },
        |controller, result| match result {
            Ok(()) => controller.toast(ToastKind::Success, SUP_MTRL_TEMPLATE_SAVED_TOAST),
            Err(error) => {
                warn!("保存供应商物料导入模板失败：{error}");
                open_message(controller, template_failed_dialog(), None);
            }
        },
    );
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

#[cfg(test)]
mod tests {
    use ol_core::model::{OcrLabelSup, OcrLabelSupMtrl};
    use slint::Model;

    use super::{
        FormMode, SUP_MTRL_SAVED_TOAST, SUP_MTRL_TEMPLATE_FILE_NAME, SUP_MTRL_TEMPLATE_SAVED_TOAST,
        SupMtrlFieldErrors, SupMtrlForm, delete_confirm, dialog_title, field_errors,
        filter_sup_items, form_for, import_confirm, import_result_dialog, import_success_text,
        resolve_submit_supplier_item, resolve_supplier_by_exact_code, rows_from_items,
        sup_mtrl_deleted_toast, table_columns, table_row, template_failed_dialog, to_entity,
        unmapped_errors, validate, validate_selected_supplier,
    };
    use crate::combo::{ComboItem, sup_combo_item};
    use crate::dialog::{MessageSpec, MessageVariant};
    use crate::pages::import_flow::ImportTaskResult;
    use crate::table::{CellAlign, CellKind, PagedTableState};

    /// 构造含全部字段的供应商物料源实体。
    fn sample_mtrl() -> OcrLabelSupMtrl {
        OcrLabelSupMtrl {
            id: 42,
            sup_id: 7,
            sup_code: "SUP-1".to_owned(),
            sup_name: "供应商一".to_owned(),
            sup_mtrl_code: "SM-1".to_owned(),
            mtrl_code: "M-1".to_owned(),
            remark: Some("备注".to_owned()),
            created_by: "alice".to_owned(),
            created_at: "2026-01-01 00:00:00".to_owned(),
            updated_by: "bob".to_owned(),
            updated_at: "2026-01-02 00:00:00".to_owned(),
        }
    }

    /// 构造供应商实体，用于下拉候选与显示文案测试。
    fn sample_sup(id: i64, code: &str, name: &str) -> OcrLabelSup {
        OcrLabelSup {
            id,
            code: code.to_owned(),
            name: name.to_owned(),
            enabled: true,
            remark: None,
            created_by: "admin".to_owned(),
            created_at: "2026-01-01 00:00:00".to_owned(),
            updated_by: "admin".to_owned(),
            updated_at: "2026-01-01 00:00:00".to_owned(),
        }
    }

    /// 构造空白供应商物料表单草稿。
    fn blank_form() -> SupMtrlForm {
        SupMtrlForm {
            id: 0,
            sup_id: 0,
            sup_code: String::new(),
            sup_mtrl_code: String::new(),
            mtrl_code: String::new(),
            remark: String::new(),
        }
    }

    #[test]
    fn should_prefill_sup_mtrl_form_for_each_mode() {
        let source = sample_mtrl();

        let add = form_for(FormMode::Add, None);
        assert_eq!(add, blank_form());
        // 新增无视源对象：恒为空白表单且 id 为 0。
        assert_eq!(form_for(FormMode::Add, Some(&source)), add);

        let edit = form_for(FormMode::Edit, Some(&source));
        assert_eq!(
            edit,
            SupMtrlForm {
                id: 42,
                sup_id: 7,
                sup_code: "SUP-1".to_owned(),
                sup_mtrl_code: "SM-1".to_owned(),
                mtrl_code: "M-1".to_owned(),
                remark: "备注".to_owned(),
            }
        );
        let view = form_for(FormMode::View, Some(&source));
        assert_eq!(view, edit);

        // 复制：id 清零、供应商与供应商物料编码清空，物料编码与备注保留。
        let copy = form_for(FormMode::Copy, Some(&source));
        assert_eq!(
            copy,
            SupMtrlForm {
                id: 0,
                sup_id: 0,
                sup_code: String::new(),
                sup_mtrl_code: String::new(),
                mtrl_code: "M-1".to_owned(),
                remark: "备注".to_owned(),
            }
        );
        assert_eq!(form_for(FormMode::Copy, None), blank_form());

        // 源对象无备注时预填为空串。
        let mut plain = source.clone();
        plain.remark = None;
        assert_eq!(form_for(FormMode::Edit, Some(&plain)).remark, "");
        assert_eq!(form_for(FormMode::Copy, Some(&plain)).remark, "");

        // 弹窗标题四态。
        assert_eq!(dialog_title(FormMode::Add), "新增");
        assert_eq!(dialog_title(FormMode::Edit), "编辑");
        assert_eq!(dialog_title(FormMode::Copy), "复制");
        assert_eq!(dialog_title(FormMode::View), "查看");

        // 模式下标与 Slint 契约一致。
        assert_eq!(FormMode::Add.index(), 0);
        assert_eq!(FormMode::Edit.index(), 1);
        assert_eq!(FormMode::Copy.index(), 2);
        assert_eq!(FormMode::View.index(), 3);

        // to_entity 保持主键：复制走新增（id=0），编辑保留源 id 走更新。
        let edit_entity = to_entity(&edit);
        assert_eq!(edit_entity.id, 42);
        assert_eq!(edit_entity.sup_id, 7);
        assert_eq!(edit_entity.sup_code, "SUP-1");
        assert_eq!(edit_entity.sup_name, "");
        let copy_entity = to_entity(&copy);
        assert_eq!(copy_entity.id, 0);
        assert_eq!(copy_entity.sup_id, 0);
        assert_eq!(copy_entity.sup_code, "");
        assert_eq!(copy_entity.sup_mtrl_code, "");
        assert_eq!(copy_entity.mtrl_code, "M-1");
        assert_eq!(copy_entity.remark.as_deref(), Some("备注"));
    }

    #[test]
    fn should_validate_sup_mtrl_form_and_selection() {
        let mut form = blank_form();
        assert_eq!(
            validate(&form),
            Err(vec![
                "请选择供应商".to_owned(),
                "供应商物料编码不能为空".to_owned(),
                "物料编码不能为空".to_owned(),
            ])
        );

        // 全角空格、制表符在 Java 语义下均为空白。
        form.sup_id = 3;
        form.sup_code = "\u{3000} ".to_owned();
        form.sup_mtrl_code = " \t".to_owned();
        form.mtrl_code = "\u{3000}".to_owned();
        assert_eq!(
            validate(&form),
            Err(vec![
                "请选择供应商".to_owned(),
                "供应商物料编码不能为空".to_owned(),
                "物料编码不能为空".to_owned(),
            ])
        );

        // sup_id 无效但编码非空仍报供应商错误。
        form.sup_id = 0;
        form.sup_code = "SUP-1".to_owned();
        form.sup_mtrl_code = "SM-1".to_owned();
        form.mtrl_code = "M-1".to_owned();
        assert_eq!(validate(&form), Err(vec!["请选择供应商".to_owned()]));

        // 完整表单通过：首尾带空格的原始值非空。
        form.sup_id = 7;
        form.sup_code = " SUP-1 ".to_owned();
        assert_eq!(validate(&form), Ok(()));

        // 仅供应商物料编码为空白。
        form.sup_mtrl_code = "\u{3000}".to_owned();
        assert_eq!(
            validate(&form),
            Err(vec!["供应商物料编码不能为空".to_owned()])
        );
        form.sup_mtrl_code = "SM-1".to_owned();

        // 仅物料编码为空白。
        form.mtrl_code = " ".to_owned();
        assert_eq!(validate(&form), Err(vec!["物料编码不能为空".to_owned()]));

        // NBSP 不属于 Java 空白，保持有效。
        form.sup_mtrl_code = "\u{00A0}".to_owned();
        form.mtrl_code = "M-1".to_owned();
        assert_eq!(validate(&form), Ok(()));

        // 编辑器文本必须与选中项 code 精确一致（区分大小写）。
        let old_item = sup_combo_item(&sample_sup(7, "SUP-1", "供应商一"));
        assert_eq!(old_item.value, "SUP-1");
        assert_eq!(old_item.label, "供应商一 (SUP-1)");
        assert_eq!(
            validate_selected_supplier(None, "SUP-1"),
            Err("请从下拉选择供应商")
        );
        assert_eq!(validate_selected_supplier(Some(&old_item), "SUP-1"), Ok(()));
        for editor in ["sup-1", "SUP-2", "", " SUP-1"] {
            assert_eq!(
                validate_selected_supplier(Some(&old_item), editor),
                Err("请从下拉选择供应商")
            );
        }

        // 编辑模式更换供应商：草稿写入新供应商后校验通过，实体携带新 sup_id。
        let source = sample_mtrl();
        let mut edit = form_for(FormMode::Edit, Some(&source));
        let new_item = sup_combo_item(&sample_sup(9, "SUP-2", "供应商二"));
        edit.sup_id = 9;
        edit.sup_code = new_item.value.clone();
        assert_eq!(
            validate_selected_supplier(Some(&new_item), &new_item.value),
            Ok(())
        );
        assert_eq!(validate(&edit), Ok(()));
        let entity = to_entity(&edit);
        assert_eq!(entity.id, 42);
        assert_eq!(entity.sup_id, 9);
        assert_eq!(entity.sup_code, "SUP-2");

        // 编辑模式手改编辑器文本与选中项不一致仍拒绝。
        assert_eq!(
            validate_selected_supplier(Some(&old_item), "SUP-2"),
            Err("请从下拉选择供应商")
        );
        assert_eq!(
            validate_selected_supplier(Some(&new_item), "SUP-1"),
            Err("请从下拉选择供应商")
        );
    }

    #[test]
    fn should_build_sup_mtrl_dialog_specs() {
        assert_eq!(SUP_MTRL_TEMPLATE_FILE_NAME, "供应商物料导入模板.xlsx");
        assert_eq!(SUP_MTRL_SAVED_TOAST, "供应商物料保存成功");
        assert_eq!(SUP_MTRL_TEMPLATE_SAVED_TOAST, "模板已保存");
        assert_eq!(sup_mtrl_deleted_toast(3), "已删除 3 条供应商物料");

        let delete = delete_confirm(3);
        assert_eq!(
            delete,
            MessageSpec::danger_confirm(
                "删除确认",
                "确定要删除选中的 3 条供应商物料吗?",
                "删除",
                "此操作不可恢复",
            )
        );
        assert_eq!(delete.variant, MessageVariant::DangerConfirm);
        assert_eq!(delete.confirm_button_text(), "删除");
        assert_eq!(delete.cancel_button_text(), Some("取消"));
        assert_eq!(delete.banner_text().as_deref(), Some("此操作不可恢复"));

        let confirm = import_confirm("物料导入.xlsx");
        assert_eq!(
            confirm,
            MessageSpec::confirm(
                "导入确认",
                "确定导入 物料导入.xlsx 吗?重复数据将跳过,错误将阻止导入。",
            )
        );
        assert_eq!(confirm.variant, MessageVariant::Confirm);

        assert_eq!(
            import_success_text(0, 0),
            "导入完成: 新增 0 条, 跳过已存在 0 条"
        );
        assert_eq!(
            import_success_text(2, 5),
            "导入完成: 新增 2 条, 跳过已存在 5 条"
        );

        // 导入任务结果路由：成功摘要无弹窗；解析错误截断为 20 行；文件错误走固定 IO 弹窗。
        assert_eq!(
            import_result_dialog(&ImportTaskResult::<usize>::Summary(3)),
            None
        );
        let lines: Vec<String> = (1..=25).map(|index| format!("第{index}行: 错误")).collect();
        let failed =
            import_result_dialog(&ImportTaskResult::<usize>::ParseErrors(lines.join("\n")));
        assert_eq!(
            failed.map(|spec| (spec.title, spec.message)),
            Some((
                "导入失败".to_owned(),
                format!("{}\n...共 25 条错误", lines[..20].join("\n"))
            ))
        );
        let io = import_result_dialog(&ImportTaskResult::<usize>::FileError("读取失败".to_owned()));
        assert_eq!(
            io,
            Some(MessageSpec::error(
                "导入失败",
                "读取或解析导入文件失败,请检查文件是否可读及格式是否正确",
            ))
        );
        assert_eq!(
            template_failed_dialog(),
            MessageSpec::error(
                "模板下载失败",
                "模板文件保存失败,请检查磁盘空间与保存路径是否可写",
            )
        );
    }

    #[test]
    fn should_filter_sup_combo_candidates_and_normalize_remark() {
        let sups = [
            sample_sup(1, "SUP-1", "华东供应商"),
            sample_sup(2, "SUP-2", "华北供应商"),
            sample_sup(3, "ABC-9", "Alpha Labels"),
        ];
        let items: Vec<ComboItem> = sups.iter().map(sup_combo_item).collect();
        assert_eq!(items[0].value, "SUP-1");
        assert_eq!(items[0].label, "华东供应商 (SUP-1)");
        let values = |list: &[ComboItem]| {
            list.iter()
                .map(|item| item.value.clone())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            values(&filter_sup_items(&items, "")),
            ["SUP-1", "SUP-2", "ABC-9"]
        );
        assert_eq!(values(&filter_sup_items(&items, "sup")), ["SUP-1", "SUP-2"]);
        assert_eq!(values(&filter_sup_items(&items, "华北")), ["SUP-2"]);
        assert_eq!(values(&filter_sup_items(&items, "alpha")), ["ABC-9"]);
        assert_eq!(values(&filter_sup_items(&items, "abc-9")), ["ABC-9"]);
        assert!(filter_sup_items(&items, "missing").is_empty());

        // to_entity：备注 trim 后空白归一为 None；两编码原样交给服务清洗。
        let mut form = SupMtrlForm {
            id: 42,
            sup_id: 7,
            sup_code: " SUP-1 ".to_owned(),
            sup_mtrl_code: " SM-1 ".to_owned(),
            mtrl_code: " M-1 ".to_owned(),
            remark: " 备注 ".to_owned(),
        };
        let entity = to_entity(&form);
        assert_eq!(entity.sup_mtrl_code, " SM-1 ");
        assert_eq!(entity.mtrl_code, " M-1 ");
        assert_eq!(entity.remark.as_deref(), Some("备注"));
        for empty in ["", "   ", "\t"] {
            form.remark = empty.to_owned();
            assert_eq!(to_entity(&form).remark, None);
        }
    }

    #[test]
    fn should_build_sup_mtrl_table_columns_and_rows() {
        let columns = table_columns();
        let titles: Vec<&str> = columns.iter().map(|column| column.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "供应商编码",
                "供应商名称",
                "供应商物料编码",
                "物料编码",
                "备注",
                "创建人",
                "创建时间",
                "更新人",
                "更新时间",
            ]
        );
        let keys: Vec<&str> = columns.iter().map(|column| column.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "sup.code",
                "sup.name",
                "sup_mtrl_code",
                "mtrl_code",
                "remark",
                "created_by",
                "created_at",
                "updated_by",
                "updated_at",
            ]
        );
        assert!(columns.iter().all(|column| column.sortable));
        assert_eq!(columns.len(), 9);
        assert_eq!(columns[6].kind, CellKind::DateTime.index());
        assert_eq!(columns[8].kind, CellKind::DateTime.index());
        assert_eq!(columns[5].align, CellAlign::Center.index());
        assert_eq!(columns[0].align, CellAlign::Left.index());

        let item = sample_mtrl();
        let row = table_row(&item, true);
        assert_eq!(row.id, 42);
        assert!(row.selected);
        let cells: Vec<String> = row
            .cells
            .iter()
            .map(|cell| cell.text.as_str().to_owned())
            .collect();
        assert_eq!(
            cells,
            [
                "SUP-1",
                "供应商一",
                "SM-1",
                "M-1",
                "备注",
                "alice",
                "2026-01-01 00:00:00",
                "bob",
                "2026-01-02 00:00:00",
            ]
        );

        // 备注为空展示空串；rows_from_items 按表格状态标记勾选行。
        let mut no_remark = sample_mtrl();
        no_remark.id = 7;
        no_remark.remark = None;
        let items = vec![item, no_remark];
        let mut table = PagedTableState::new();
        table.apply_result(vec![42, 7], 2);
        table.toggle_row(7);
        let rows = rows_from_items(&items, &table);
        assert_eq!(rows.len(), 2);
        assert!(!rows[0].selected);
        assert!(rows[1].selected);
        assert_eq!(rows[1].id, 7);
        let second_cells: Vec<String> = rows[1]
            .cells
            .iter()
            .map(|cell| cell.text.as_str().to_owned())
            .collect();
        assert_eq!(second_cells[4], "");
    }

    #[test]
    fn should_auto_select_supplier_by_exact_code_on_blur_and_submit() {
        let candidates = [
            sample_sup(1, "SUP-1", "供应商一"),
            sample_sup(2, "SUP-2", "供应商二"),
        ];

        // 失焦 fromString 语义：按编码精确匹配全部候选（区分大小写、空串/片段/带空格不命中）。
        assert_eq!(
            resolve_supplier_by_exact_code(&candidates, "SUP-2").map(|sup| sup.id),
            Some(2)
        );
        for missed in ["sup-2", "SUP-", " SUP-2", "SUP-2 ", "", "SUP-3"] {
            assert!(
                resolve_supplier_by_exact_code(&candidates, missed).is_none(),
                "editor={missed:?} 不应命中"
            );
        }

        // 新增态键入完整编码直接提交：精确匹配自动回填草稿并选中，无需点击下拉。
        let mut add = form_for(FormMode::Add, None);
        add.sup_mtrl_code = "SM-1".to_owned();
        add.mtrl_code = "M-1".to_owned();
        let selected = resolve_submit_supplier_item(&candidates, "", "SUP-2", &mut add);
        assert_eq!(
            selected
                .as_ref()
                .map(|item| (item.value.as_str(), item.label.as_str())),
            Some(("SUP-2", "供应商二 (SUP-2)"))
        );
        assert_eq!(add.sup_id, 2);
        assert_eq!(add.sup_code, "SUP-2");
        assert_eq!(validate(&add), Ok(()));
        assert_eq!(
            validate_selected_supplier(selected.as_ref(), "SUP-2"),
            Ok(())
        );

        // 候选尚未加载时，编辑既有记录的编码保留有效选中（回退草稿编码）。
        let mut edit = form_for(FormMode::Edit, Some(&sample_mtrl()));
        let cached = resolve_submit_supplier_item(&[], "SUP-1", "SUP-1", &mut edit);
        assert_eq!(
            cached.as_ref().map(|item| item.value.as_str()),
            Some("SUP-1")
        );
        assert_eq!(edit.sup_id, 7);
        assert_eq!(validate_selected_supplier(cached.as_ref(), "SUP-1"), Ok(()));

        // 手改文本与任何候选/选中均不匹配：不命中且保留原草稿选中，提交提示重新选择。
        let mut mismatched = form_for(FormMode::Edit, Some(&sample_mtrl()));
        let none = resolve_submit_supplier_item(&candidates, "SUP-1", "SUP-9", &mut mismatched);
        assert!(none.is_none());
        assert_eq!(mismatched.sup_id, 7);
        assert_eq!(
            validate_selected_supplier(none.as_ref(), "SUP-9"),
            Err("请从下拉选择供应商")
        );
        // 大小写不一致同样不自动选中且给出警告。
        let mut lower = form_for(FormMode::Edit, Some(&sample_mtrl()));
        let none = resolve_submit_supplier_item(&candidates, "SUP-1", "sup-1", &mut lower);
        assert!(none.is_none());
        assert_eq!(
            validate_selected_supplier(none.as_ref(), "sup-1"),
            Err("请从下拉选择供应商")
        );
    }

    #[test]
    fn should_build_supplier_material_columns_with_pixel_min_widths() {
        let columns = table_columns();
        assert_eq!(
            columns
                .iter()
                .map(|column| column.min_width)
                .collect::<Vec<_>>(),
            vec![160, 220, 190, 160, 70, 110, 170, 110, 170]
        );
        assert!(
            columns
                .iter()
                .all(|column| column.stretch == column.min_width)
        );
    }

    #[test]
    fn should_map_supplier_material_errors_to_fields() {
        let errors = vec![
            "请选择供应商".to_owned(),
            "供应商物料编码不能为空".to_owned(),
            "物料编码不能为空".to_owned(),
        ];
        assert_eq!(
            field_errors(&errors),
            SupMtrlFieldErrors {
                sup: "请选择供应商".to_owned(),
                sup_mtrl_code: "供应商物料编码不能为空".to_owned(),
                mtrl_code: "物料编码不能为空".to_owned(),
            }
        );
        assert_eq!(
            field_errors(&["其他错误".to_owned()]),
            SupMtrlFieldErrors::default()
        );
        assert_eq!(
            unmapped_errors(&["物料编码不能为空".to_owned(), "其他错误".to_owned()]),
            vec!["其他错误".to_owned()]
        );
        assert!(unmapped_errors(&errors).is_empty());
    }

    #[test]
    fn should_keep_supplier_material_page_and_form_layout_contract() {
        let page = include_str!("../../ui/pages/sup_mtrl.slint");
        assert!(page.contains("ListToolbar"));
        assert!(page.contains("PageContainer"));
        assert!(page.contains("enabled: !SupMtrlPageState.importing"));
        let form = include_str!("../../ui/dialogs/sup_mtrl_form_dialog.slint");
        assert_eq!(form.matches("FormRow {").count(), 8);
        assert!(form.contains("error-text: SupMtrlFormState.sup-error"));
        assert!(form.contains("error-text: SupMtrlFormState.sup-mtrl-code-error"));
        assert!(form.contains("error-text: SupMtrlFormState.mtrl-code-error"));
        assert!(!form.contains("visible: error != "));
    }
}
