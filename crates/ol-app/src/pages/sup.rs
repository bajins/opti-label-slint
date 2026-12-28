//! 供应商管理页：表单纯逻辑、弹窗规格、表格模型与页面控制器。
//!
//! 核心逻辑：纯函数负责表单预填（新增/编辑/复制/查看）、必填校验、实体归一与弹窗文案，
//! 均可在无界面环境下单测；[`SupPage`] 作为页面控制器持有分页表格状态、当前页列表项与
//! 表单草稿，所有列表查询、按主键回查、保存、删除、导入与模板写盘均经后台任务执行，
//! 结果回到界面线程后只更新 Slint 全局状态、消息弹窗与通知。
//!
//! 交互约定：表格当前页状态由 [`PagedTableState`] 驱动（翻页/排序/筛选清空选中，当前页
//! 删空自动回退重查）；新增/复制的主键恒为 0 走插入，编辑/查看保留源主键，查看态切编辑
//! 仅解除只读并保留主键；导入按 [`ImportTaskResult`] 分类路由到明细弹窗、IO 弹窗或成功通知。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ol_core::error::AppError;
use ol_core::excel::{SupImportRow, parse_sup_workbook, write_sup_template};
use ol_core::javacompat::str::java_is_blank;
use ol_core::model::{OcrLabelSup, OcrLabelSupListItem, SYSTEM_ACTOR, normalize_trimmed_text};
use ol_core::paging::PageResult;
use ol_core::service::ocr_label_sup::{OcrLabelSupService, SupImportSummary};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::app::{AppWindow, SupFormState, SupPageState, TableCell, TableColumn, TableRow};
use crate::dialog::{DialogLayer, MessageSpec, limit_error_lines};
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::shell::{self, open_layer, open_message, with_current_page};
use crate::slint_ids::{from_slint_id, to_slint_id};
use crate::table::{CellAlign, CellKind, PagedTableState, SelectionState, format_enabled};
use crate::toast::ToastKind;

use super::import_flow::{ImportTaskResult, run_import_task};

/// 表单弹窗模式：新增、编辑、复制与查看。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormMode {
    /// 新增：空白表单，保存走插入。
    Add,
    /// 编辑：预填源实体并保留主键，保存走更新。
    Edit,
    /// 复制：清空编码且主键归零，保存走插入。
    Copy,
    /// 查看：预填源实体且字段只读，可切换为编辑态。
    View,
}

impl FormMode {
    /// 返回传给 Slint `SupFormState.mode` 的模式下标：新增 0、编辑 1、复制 2、查看 3。
    pub fn index(self) -> i32 {
        match self {
            FormMode::Add => 0,
            FormMode::Edit => 1,
            FormMode::Copy => 2,
            FormMode::View => 3,
        }
    }
}

/// 供应商表单草稿：与界面输入字段一一对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupForm {
    /// 主键；新增与复制为 0，编辑与查看保留源主键。
    pub id: i64,
    /// 供应商编码原始输入。
    pub code: String,
    /// 供应商名称原始输入。
    pub name: String,
    /// 是否启用。
    pub enabled: bool,
    /// 备注原始输入。
    pub remark: String,
}

/// 返回表单弹窗标题。
///
/// 形参 `mode`：表单模式。
pub fn dialog_title(mode: FormMode) -> &'static str {
    match mode {
        FormMode::Add => "新增",
        FormMode::Edit => "编辑",
        FormMode::Copy => "复制",
        FormMode::View => "查看",
    }
}

/// 构造空白新增表单：主键为 0、编码与名称为空、默认启用、无备注。
fn blank_form() -> SupForm {
    SupForm {
        id: 0,
        code: String::new(),
        name: String::new(),
        enabled: true,
        remark: String::new(),
    }
}

/// 按模式与源实体预填表单草稿。
///
/// 形参 `mode`：表单模式；
/// 形参 `source`：编辑/查看/复制的源实体；新增为 `None`。
///
/// 新增恒为空表单且主键为 0；复制清空编码并保留名称/启用/备注且主键强制为 0；
/// 编辑与查看预填全部字段并保留源主键；源实体缺失时回落为空白启用表单。
pub fn form_for(mode: FormMode, source: Option<&OcrLabelSup>) -> SupForm {
    match mode {
        FormMode::Add => blank_form(),
        FormMode::Copy => match source {
            Some(source) => SupForm {
                id: 0,
                code: String::new(),
                name: source.name.clone(),
                enabled: source.enabled,
                remark: source.remark.clone().unwrap_or_default(),
            },
            None => blank_form(),
        },
        FormMode::Edit | FormMode::View => match source {
            Some(source) => SupForm {
                id: source.id,
                code: source.code.clone(),
                name: source.name.clone(),
                enabled: source.enabled,
                remark: source.remark.clone().unwrap_or_default(),
            },
            None => blank_form(),
        },
    }
}

/// 校验供应商表单必填项，按编码、名称顺序收集全部错误。
///
/// 形参 `form`：待校验的表单草稿。
///
/// 空白判定采用 Java 语义（半角/全角空格与制表符均视为空白），首尾带空格的原始值非空。
pub fn validate(form: &SupForm) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if java_is_blank(&form.code) {
        errors.push("编码不能为空".to_owned());
    }
    if java_is_blank(&form.name) {
        errors.push("名称不能为空".to_owned());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 供应商表单字段级错误：与必填字段一一对应，供 FormRow 就地提示。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SupFieldErrors {
    /// 编码字段错误。
    pub code: String,
    /// 名称字段错误。
    pub name: String,
}

/// 把校验错误列表映射为字段级错误（未知错误仅保留在汇总列表中）。
///
/// 形参 `errors`：校验返回的错误文案列表。
pub fn field_errors(errors: &[String]) -> SupFieldErrors {
    let mut fields = SupFieldErrors::default();
    for error in errors {
        match error.as_str() {
            "编码不能为空" => fields.code = error.clone(),
            "名称不能为空" => fields.name = error.clone(),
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
        .filter(|error| field_errors(std::slice::from_ref(*error)) == SupFieldErrors::default())
        .cloned()
        .collect()
}

/// 把表单草稿转换为持久化实体。
///
/// 形参 `form`：表单草稿。
///
/// 主键、编码与名称保持原值不裁剪（与源提交原样落库一致）；备注按 Java trim 语义归一，
/// 空串转为 `None`。
pub fn to_entity(form: &SupForm) -> OcrLabelSup {
    OcrLabelSup {
        id: form.id,
        code: form.code.clone(),
        name: form.name.clone(),
        enabled: form.enabled,
        remark: normalize_trimmed_text(&form.remark),
        created_by: String::new(),
        created_at: String::new(),
        updated_by: String::new(),
        updated_at: String::new(),
    }
}

/// 删除确认弹窗规格：危险确认、红色「删除」按钮与不可恢复横幅。
///
/// 形参 `count`：待删除的供应商数量。
pub fn delete_confirm(count: usize) -> MessageSpec {
    MessageSpec::danger_confirm(
        "删除确认",
        format!("确定要删除选中的 {count} 个供应商吗?"),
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
        format!("确定导入 {file_name} 吗?已存在的供应商将按 Excel 更新,错误将阻止导入。"),
    )
}

/// 导入成功通知文案。
///
/// 形参 `inserted`：新增条数；
/// 形参 `updated`：更新条数。
pub fn import_success_text(inserted: usize, updated: usize) -> String {
    format!("导入完成: 新增 {inserted} 条, 更新 {updated} 条")
}

/// 导入失败弹窗规格：错误类型，明细超过 20 行时截断并汇总总错误条数。
///
/// 形参 `detail`：换行分隔的错误明细。
pub fn import_failed_dialog(detail: &str) -> MessageSpec {
    MessageSpec::error("导入失败", limit_error_lines(detail, 20))
}

/// 导入文件读取/解析失败弹窗规格：固定友好文案，不暴露底层异常。
pub fn import_io_error_dialog() -> MessageSpec {
    MessageSpec::error(
        "导入失败",
        "读取或解析导入文件失败,请检查文件是否可读及格式是否正确",
    )
}

/// 模板保存失败弹窗规格：固定提示检查磁盘空间与保存路径。
pub fn template_failed_dialog() -> MessageSpec {
    MessageSpec::error(
        "模板下载失败",
        "模板文件保存失败,请检查磁盘空间与保存路径是否可写",
    )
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

/// 供应商导入模板默认文件名。
pub const SUP_TEMPLATE_FILE_NAME: &str = "供应商导入模板.xlsx";
/// 保存成功通知文案。
pub const SUP_SAVED_TOAST: &str = "供应商保存成功";
/// 模板保存成功通知文案。
pub const SUP_TEMPLATE_SAVED_TOAST: &str = "模板已保存";

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 删除成功通知文案。
///
/// 形参 `count`：已删除数量。
pub fn sup_deleted_toast(count: usize) -> String {
    format!("已删除 {count} 个供应商")
}

/// 构建供应商表格列定义（不含表格内置的勾选列）。
///
/// 列顺序为编码、名称、启用、关联模板数、备注与四列审计；编码/名称/启用/备注/审计可排序，
/// 排序键与仓储白名单一致；关联模板数居中展示且不可排序。最小宽取源 `TableUtils`
/// 像素值（字符数 × 15 + 40；启用 90、审计人 110、时间 170），伸展权重取像素宽以
/// 复现源按最小宽比例平铺的自适应列宽。
fn table_columns() -> Vec<TableColumn> {
    let text_column = |key: &str, title: &str, min_width: i32, sortable: bool| TableColumn {
        key: key.into(),
        title: title.into(),
        min_width,
        stretch: min_width,
        align: CellAlign::Left.index(),
        kind: CellKind::Text.index(),
        sortable,
    };
    let center_column =
        |key: &str, title: &str, min_width: i32, kind: CellKind, sortable: bool| TableColumn {
            key: key.into(),
            title: title.into(),
            min_width,
            stretch: min_width,
            align: CellAlign::Center.index(),
            kind: kind.index(),
            sortable,
        };
    vec![
        text_column("code", "编码", 130, true),
        text_column("name", "名称", 220, true),
        center_column("enabled", "启用", 90, CellKind::Enabled, true),
        center_column("template_count", "关联模板数", 100, CellKind::Number, false),
        text_column("remark", "备注", 70, true),
        center_column("created_by", "创建人", 110, CellKind::Text, true),
        center_column("created_at", "创建时间", 170, CellKind::DateTime, true),
        center_column("updated_by", "更新人", 110, CellKind::Text, true),
        center_column("updated_at", "更新时间", 170, CellKind::DateTime, true),
    ]
}

/// 把供应商列表项转换为表格行模型。
///
/// 形参 `item`：分页列表项（供应商实体与关联模板数）；
/// 形参 `selected`：该行是否已勾选。
fn table_row(item: &OcrLabelSupListItem, selected: bool) -> TableRow {
    let sup = &item.sup;
    let cells = vec![
        TableCell {
            text: sup.code.clone().into(),
            kind: CellKind::Text.index(),
        },
        TableCell {
            text: sup.name.clone().into(),
            kind: CellKind::Text.index(),
        },
        TableCell {
            text: format_enabled(sup.enabled).into(),
            kind: CellKind::Enabled.index(),
        },
        TableCell {
            text: item.template_count.to_string().into(),
            kind: CellKind::Number.index(),
        },
        TableCell {
            text: sup.remark.clone().unwrap_or_default().into(),
            kind: CellKind::Text.index(),
        },
        TableCell {
            text: sup.created_by.clone().into(),
            kind: CellKind::Text.index(),
        },
        TableCell {
            text: sup.created_at.clone().into(),
            kind: CellKind::DateTime.index(),
        },
        TableCell {
            text: sup.updated_by.clone().into(),
            kind: CellKind::Text.index(),
        },
        TableCell {
            text: sup.updated_at.clone().into(),
            kind: CellKind::DateTime.index(),
        },
    ];
    TableRow {
        id: to_slint_id(sup.id),
        selected,
        cells: ModelRc::new(VecModel::from(cells)),
    }
}

/// 把当前页列表项与勾选集合转换为行模型列表。
///
/// 形参 `items`：当前页列表项；
/// 形参 `table`：分页表格状态（提供当前页勾选行编号）。
fn rows_from_items(items: &[OcrLabelSupListItem], table: &PagedTableState) -> Vec<TableRow> {
    let selected = table.selected_ids();
    items
        .iter()
        .map(|item| table_row(item, selected.contains(&item.sup.id)))
        .collect()
}

/// 表单会话：当前模式、草稿与会话令牌；草稿主键即当前源 id。
struct FormSession {
    /// 会话令牌：用于丢弃被取消/替换会话的旧保存回调。
    token: u64,
    /// 当前表单模式；查看态切换编辑后更新为 [`FormMode::Edit`]。
    mode: FormMode,
    /// 表单草稿，保持字段原值并随输入回调同步。
    draft: SupForm,
}

/// 供应商管理页控制器：持有分页表格、当前页数据、关键字草稿与表单会话。
pub struct SupPage {
    /// 启动流控制器弱引用，避免控制器与页面缓存形成引用环。
    controller: Weak<StartupController>,
    /// 分页表格状态（页码、页大小、排序、筛选与选中集合）。
    table: RefCell<PagedTableState>,
    /// 当前页列表项，用于勾选变化时重建行模型。
    items: RefCell<Vec<OcrLabelSupListItem>>,
    /// 关键字输入草稿，查询仅在回车或点击「查询」时应用。
    keyword: RefCell<String>,
    /// 当前表单会话；未打开弹窗时为 `None`。
    form: RefCell<Option<FormSession>>,
    /// 是否已在本次页面实例内触发过首次加载。
    loaded: Cell<bool>,
    /// 列表查询请求令牌，用于丢弃乱序或跨实例的旧结果。
    load_token: Cell<u64>,
    /// 是否已有行操作（查看/编辑/复制）在途，防止重复弹层。
    row_action_pending: Cell<bool>,
    /// 最近一次行操作请求令牌。
    row_action_token: Cell<u64>,
    /// 表单保存是否在途，避免重复提交。
    submitting: Cell<bool>,
    /// 导入任务是否在途，避免重复发起。
    importing: Cell<bool>,
}

impl SupPage {
    /// 发起一次分页查询：在后台线程调用服务，结果回界面线程路由。
    ///
    /// 形参 `controller`：启动流控制器，提供配置服务与后台任务入口。
    fn reload(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let Some(service) = sup_service(controller) else {
            window.global::<SupPageState>().set_loading(false);
            return;
        };
        let query = self.table.borrow().query();
        let token = next_request_token();
        self.load_token.set(token);
        window.global::<SupPageState>().set_loading(true);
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
        result: Result<PageResult<OcrLabelSupListItem>, AppError>,
    ) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        match result {
            Ok(page) => {
                let ids: Vec<i64> = page.content.iter().map(|item| item.sup.id).collect();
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
                window.global::<SupPageState>().set_loading(false);
                self.sync_table(&window);
            }
            Err(error) => {
                window.global::<SupPageState>().set_loading(false);
                self.sync_table(&window);
                controller.toast(ToastKind::Error, error.to_string());
            }
        }
    }

    /// 把分页表格状态与当前页行模型同步到 Slint 全局 `SupPageState`。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `SupPageState` 全局。
    fn sync_table(&self, window: &AppWindow) {
        let global = window.global::<SupPageState>();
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

    /// 判断当前是否允许打开新的表单弹窗：无表单会话且弹窗栈中无供应商表单层。
    ///
    /// 形参 `layer_open`：弹窗栈中是否已存在供应商表单层。
    fn can_open_form(&self, layer_open: bool) -> bool {
        self.form.borrow().is_none() && !layer_open
    }

    /// 尝试开始一次行操作：已有表单会话或行操作在途时拒绝，否则记录请求令牌并标记在途。
    ///
    /// 形参 `token`：本次行操作的请求令牌。
    fn begin_row_action(&self, token: u64) -> bool {
        if self.form.borrow().is_some() || self.row_action_pending.replace(true) {
            return false;
        }
        self.row_action_token.set(token);
        true
    }

    /// 校验行操作结果：仅在途标记仍为 `true` 且令牌匹配时解除在途并返回 `true`，
    /// 过期令牌或重复投递直接丢弃。
    ///
    /// 形参 `token`：发起行操作时的请求令牌。
    fn finish_row_action(&self, token: u64) -> bool {
        if !self.row_action_pending.get() || self.row_action_token.get() != token {
            return false;
        }
        self.row_action_pending.set(false);
        true
    }

    /// 打开表单弹窗并写入全部全局状态，随后压入弹窗栈。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `mode`：表单模式；
    /// 形参 `source`：源实体（编辑/查看/复制提供，新增为 `None`）。
    ///
    /// 已有表单会话或弹窗栈中已存在供应商表单层时忽略本次打开，避免快速重复点击
    /// 行操作或异步回查结果叠加多层弹窗。
    fn open_form(
        &self,
        controller: &Rc<StartupController>,
        mode: FormMode,
        source: Option<OcrLabelSup>,
    ) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let layer_open = controller
            .dialogs
            .borrow()
            .stack
            .contains(DialogLayer::SupForm);
        if !self.can_open_form(layer_open) {
            return;
        }
        let draft = form_for(mode, source.as_ref());
        let global = window.global::<SupFormState>();
        global.set_visible(true);
        global.set_mode(mode.index());
        global.set_title(dialog_title(mode).into());
        global.set_code(draft.code.clone().into());
        global.set_name(draft.name.clone().into());
        global.set_enabled(draft.enabled);
        global.set_remark(draft.remark.clone().into());
        global.set_view_mode(mode == FormMode::View);
        global.set_edit_allowed(true);
        global.set_code_error("".into());
        global.set_name_error("".into());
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
        open_layer(controller, DialogLayer::SupForm);
    }

    /// 同步全局当前值到草稿并校验，通过后标记提交在途并返回会话令牌与待保存实体。
    ///
    /// 形参 `window`：主窗口实例，用于读取 `SupFormState` 全局输入值。
    ///
    /// 无打开的表单会话、保存已在途或校验失败时返回 `None`；校验失败把错误列表写回全局。
    fn prepare_submit(&self, window: &AppWindow) -> Option<(u64, OcrLabelSup)> {
        if self.submitting.get() {
            return None;
        }
        let global = window.global::<SupFormState>();
        let mut form = self.form.borrow_mut();
        let session = form.as_mut()?;
        // 以界面当前值为准同步草稿：输入框双向绑定与回调可能跨帧到达。
        session.draft.code = global.get_code().to_string();
        session.draft.name = global.get_name().to_string();
        session.draft.enabled = global.get_enabled();
        session.draft.remark = global.get_remark().to_string();
        if let Err(errors) = validate(&session.draft) {
            let fields = field_errors(&errors);
            let unmapped = unmapped_errors(&errors);
            global.set_code_error(fields.code.into());
            global.set_name_error(fields.name.into());
            global.set_errors(errors_model(unmapped));
            return None;
        }
        global.set_code_error("".into());
        global.set_name_error("".into());
        global.set_errors(empty_errors());
        self.submitting.set(true);
        Some((session.token, to_entity(&session.draft)))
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

impl PageController for SupPage {
    /// 首次激活时写入列定义与关键字并加载列表；再次激活复用已加载状态。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let global = window.global::<SupPageState>();
        global.set_columns(ModelRc::new(VecModel::from(table_columns())));
        global.set_keyword(self.keyword.borrow().clone().into());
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

/// 创建供应商管理页控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<SupPage> {
    Rc::new(SupPage {
        controller: Rc::downgrade(controller),
        table: RefCell::new(PagedTableState::new()),
        items: RefCell::new(Vec::new()),
        keyword: RefCell::new(String::new()),
        form: RefCell::new(None),
        loaded: Cell::new(false),
        load_token: Cell::new(0),
        row_action_pending: Cell::new(false),
        row_action_token: Cell::new(0),
        submitting: Cell::new(false),
        importing: Cell::new(false),
    })
}

/// 绑定供应商管理页与表单弹窗的全部 Slint 全局回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let page_global = window.global::<SupPageState>();

    {
        let controller = Rc::clone(controller);
        page_global.on_add_clicked(move || {
            let _ = with_current_page(&controller, |page: &SupPage| {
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
            let _ = with_current_page(&controller, |page: &SupPage| {
                page.apply_keyword(&controller, &keyword);
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_keyword_changed(move |keyword| {
            let _ = with_current_page(&controller, |page: &SupPage| {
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

    let form_global = window.global::<SupFormState>();

    {
        let controller = Rc::clone(controller);
        form_global.on_confirm(move || confirm_form(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_cancel(move || close_sup_form(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_edit_requested(move || edit_requested(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_code_changed(move |text| {
            let text = text.to_string();
            update_draft(&controller, move |draft| draft.code = text);
            if let Some(window) = controller.window.upgrade() {
                window.global::<SupFormState>().set_code_error("".into());
            }
        });
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_name_changed(move |text| {
            let text = text.to_string();
            update_draft(&controller, move |draft| draft.name = text);
            if let Some(window) = controller.window.upgrade() {
                window.global::<SupFormState>().set_name_error("".into());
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

    {
        let controller = Rc::clone(controller);
        form_global.on_enabled_changed(move |enabled| {
            update_draft(&controller, move |draft| draft.enabled = enabled);
            // 回写全局使确认提交时以界面当前值为准。
            if let Some(window) = controller.window.upgrade() {
                window.global::<SupFormState>().set_enabled(enabled);
            }
        });
    }
}

/// 重置供应商分页与表单全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例，用于同步 `SupPageState` 与 `SupFormState`。
pub fn reset_page_globals(window: &AppWindow) {
    let page = window.global::<SupPageState>();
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

/// 复位表单全局到初始空白状态：关闭弹窗、清空输入与错误列表。
///
/// 形参 `window`：主窗口实例，用于同步 `SupFormState`。
fn reset_form_state(window: &AppWindow) {
    let form = window.global::<SupFormState>();
    form.set_visible(false);
    form.set_mode(FormMode::Add.index());
    form.set_title("".into());
    form.set_code("".into());
    form.set_name("".into());
    form.set_remark("".into());
    form.set_enabled(true);
    form.set_view_mode(false);
    form.set_edit_allowed(true);
    form.set_code_error("".into());
    form.set_name_error("".into());
    form.set_errors(empty_errors());
    form.set_audit_created_by("".into());
    form.set_audit_created_at("".into());
    form.set_audit_updated_by("".into());
    form.set_audit_updated_at("".into());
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

/// 把分页列表查询结果投递到当前供应商页实例；页面已切换或令牌过期时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起查询时的请求令牌；
/// 形参 `result`：后台查询结果。
fn deliver_page_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<PageResult<OcrLabelSupListItem>, AppError>,
) {
    let _ = with_current_page(controller, move |page: &SupPage| {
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
fn with_table_page(controller: &Rc<StartupController>, f: impl FnOnce(&SupPage, &AppWindow)) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, move |page: &SupPage| f(page, &window));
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
    let _ = with_current_page(controller, |page: &SupPage| {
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
    let _ = with_current_page(controller, |page: &SupPage| {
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
    let _ = with_current_page(controller, |page: &SupPage| {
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
    let _ = with_current_page(controller, |page: &SupPage| {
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
    let Some(service) = sup_service(controller) else {
        return;
    };
    let token = next_request_token();
    let accepted = with_current_page(controller, |page: &SupPage| page.begin_row_action(token));
    if accepted != Some(true) {
        return;
    }
    controller.spawn_task(
        move || service.find_by_id(id),
        move |controller, result| {
            let deliver =
                with_current_page(controller, |page: &SupPage| page.finish_row_action(token));
            if deliver != Some(true) {
                return;
            }
            match result {
                Ok(Some(source)) => {
                    let _ = with_current_page(controller, move |page: &SupPage| {
                        page.open_form(controller, mode, Some(source));
                    });
                }
                Ok(None) => {
                    controller.toast(ToastKind::Error, format!("供应商不存在: id={id}"));
                    let _ = with_current_page(controller, |page: &SupPage| {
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
    let prepared = with_current_page(controller, |page: &SupPage| page.prepare_submit(&window));
    let Some(Some((token, entity))) = prepared else {
        return;
    };
    save_supplier(controller, token, entity);
}

/// 在后台保存供应商；仅当会话令牌仍匹配时关闭表单，避免旧保存结果影响新会话。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的表单会话令牌；
/// 形参 `entity`：待保存实体。
fn save_supplier(controller: &Rc<StartupController>, token: u64, entity: OcrLabelSup) {
    let Some(service) = sup_service(controller) else {
        let _ = with_current_page(controller, |page: &SupPage| {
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
                let still_current =
                    with_current_page(controller, |page: &SupPage| page.take_form_if_token(token))
                        == Some(true);
                if still_current {
                    if let Some(window) = controller.window.upgrade() {
                        reset_form_state(&window);
                    }
                    close_form_layer_if_top(controller);
                }
                controller.toast(ToastKind::Success, SUP_SAVED_TOAST);
                let _ = with_current_page(controller, |page: &SupPage| page.reload(controller));
            }
            Err(error) => {
                let _ = with_current_page(controller, |page: &SupPage| {
                    page.clear_submitting(token);
                });
                controller.toast(ToastKind::Error, error.to_string());
            }
        },
    );
}

/// 查看态点击「编辑」：切换到编辑模式并移除审计显示，保留源主键走更新。
///
/// 形参 `controller`：启动流控制器。
fn edit_requested(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let switched = with_current_page(controller, |page: &SupPage| {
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
    let global = window.global::<SupFormState>();
    global.set_mode(FormMode::Edit.index());
    global.set_title(dialog_title(FormMode::Edit).into());
    global.set_view_mode(false);
    global.set_errors(empty_errors());
    global.set_audit_created_by("".into());
    global.set_audit_created_at("".into());
    global.set_audit_updated_by("".into());
    global.set_audit_updated_at("".into());
}

/// 关闭供应商表单弹窗：清理页面会话、复位表单全局，并在栈顶仍为表单层时弹出。
///
/// 形参 `controller`：启动流控制器。
fn close_sup_form(controller: &Rc<StartupController>) {
    let _ = with_current_page(controller, |page: &SupPage| page.clear_form());
    if let Some(window) = controller.window.upgrade() {
        reset_form_state(&window);
    }
    close_form_layer_if_top(controller);
}

/// 当弹窗栈顶层为供应商表单层时弹出顶层弹窗。
///
/// 形参 `controller`：启动流控制器。
fn close_form_layer_if_top(controller: &Rc<StartupController>) {
    let is_top = {
        controller
            .dialogs
            .borrow()
            .stack
            .top()
            .is_some_and(|layer| layer == DialogLayer::SupForm)
    };
    if is_top {
        shell::close_top_dialog(controller);
    }
}

/// 供输入回调更新当前表单草稿字段。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `apply`：修改草稿字段的闭包。
fn update_draft(controller: &StartupController, apply: impl FnOnce(&mut SupForm)) {
    let _ = with_current_page(controller, move |page: &SupPage| {
        if let Some(session) = page.form.borrow_mut().as_mut() {
            apply(&mut session.draft);
        }
    });
}

/// 读取当前登录用户名作为审计操作人；无会话时回落系统操作人。
///
/// 形参 `controller`：启动流控制器。
fn current_actor(controller: &StartupController) -> String {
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
    let Some(ids) = with_current_page(controller, |page: &SupPage| {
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
            delete_suppliers(controller, &ids, count);
        })),
    );
}

/// 执行批量删除：成功后清空选中、提示并重载（删空回退由表格状态驱动）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `ids`：待删除的供应商主键列表；
/// 形参 `count`：待删除数量（用于成功通知）。
fn delete_suppliers(controller: &Rc<StartupController>, ids: &[i64], count: usize) {
    let Some(service) = sup_service(controller) else {
        return;
    };
    let ids = ids.to_vec();
    controller.spawn_task(
        move || service.delete(&ids),
        move |controller, result| match result {
            Ok(()) => {
                controller.toast(ToastKind::Success, sup_deleted_toast(count));
                let _ = with_current_page(controller, |page: &SupPage| {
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
        .set_title("选择供应商导入文件")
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
    let Some(service) = sup_service(controller) else {
        return;
    };
    // 同一页面实例已有导入在途时忽略重复触发；页面已切走时仍允许执行但不再刷新列表。
    if with_current_page(controller, |page: &SupPage| page.importing.replace(true)) == Some(true) {
        return;
    }
    set_importing(controller, true);
    let actor = current_actor(controller);
    controller.spawn_task(
        move || -> Result<ImportTaskResult<SupImportSummary>, AppError> {
            let result = run_import_task(
                &path,
                |bytes| -> Result<(Vec<SupImportRow>, Vec<String>), AppError> {
                    let parsed = parse_sup_workbook(bytes)?;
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
                        import_success_text(summary.inserted, summary.updated),
                    );
                    let _ = with_current_page(controller, |page: &SupPage| {
                        page.importing.set(false);
                        page.reload(controller);
                    });
                }
                Ok(other) => {
                    let _ = with_current_page(controller, |page: &SupPage| {
                        page.importing.set(false);
                    });
                    if let Some(spec) = import_result_dialog(&other) {
                        open_message(controller, spec, None);
                    }
                }
                Err(error) => {
                    let _ = with_current_page(controller, |page: &SupPage| {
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
        window.global::<SupPageState>().set_importing(importing);
    }
}

/// 选择保存路径并在后台生成空白导入模板；成功提示，失败弹窗。
///
/// 形参 `controller`：启动流控制器。
fn download_template(controller: &Rc<StartupController>) {
    let Some(path) = rfd::FileDialog::new()
        .set_title("保存供应商导入模板")
        .set_file_name(SUP_TEMPLATE_FILE_NAME)
        .add_filter("Excel 文件", &["xlsx"])
        .save_file()
    else {
        return;
    };
    controller.spawn_task(
        move || {
            let bytes = write_sup_template()?;
            fs::write(&path, bytes)
                .map_err(|error| AppError::internal(format!("写入供应商导入模板失败：{error}")))?;
            Ok(())
        },
        |controller, result| match result {
            Ok(()) => controller.toast(ToastKind::Success, SUP_TEMPLATE_SAVED_TOAST),
            Err(_) => open_message(controller, template_failed_dialog(), None),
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
    use std::cell::{Cell, RefCell};
    use std::rc::Weak;

    use ol_core::model::{OcrLabelSup, OcrLabelSupListItem};
    use slint::Model;

    use super::{
        FormMode, FormSession, SUP_SAVED_TOAST, SUP_TEMPLATE_FILE_NAME, SUP_TEMPLATE_SAVED_TOAST,
        SupFieldErrors, SupForm, SupPage, delete_confirm, dialog_title, field_errors, form_for,
        import_confirm, import_failed_dialog, import_io_error_dialog, import_result_dialog,
        import_success_text, next_request_token, rows_from_items, sup_deleted_toast, table_columns,
        table_row, template_failed_dialog, to_entity, unmapped_errors, validate,
    };
    use crate::dialog::{MessageSpec, MessageVariant};
    use crate::pages::import_flow::ImportTaskResult;
    use crate::table::{CellAlign, CellKind, PagedTableState};

    /// 构造含全部字段的供应商源实体。
    fn sample_sup() -> OcrLabelSup {
        OcrLabelSup {
            id: 42,
            code: "SUP-1".to_owned(),
            name: "供应商一".to_owned(),
            enabled: false,
            remark: Some("备注".to_owned()),
            created_by: "alice".to_owned(),
            created_at: "2026-01-01 00:00:00".to_owned(),
            updated_by: "bob".to_owned(),
            updated_at: "2026-01-02 00:00:00".to_owned(),
        }
    }

    #[test]
    fn should_prefill_supplier_form_for_each_mode() {
        let source = sample_sup();

        let add = form_for(FormMode::Add, None);
        assert_eq!(
            add,
            SupForm {
                id: 0,
                code: String::new(),
                name: String::new(),
                enabled: true,
                remark: String::new(),
            }
        );
        // 新增无视源对象：恒为空表单且 id 为 0。
        assert_eq!(form_for(FormMode::Add, Some(&source)), add);

        let edit = form_for(FormMode::Edit, Some(&source));
        assert_eq!(
            edit,
            SupForm {
                id: 42,
                code: "SUP-1".to_owned(),
                name: "供应商一".to_owned(),
                enabled: false,
                remark: "备注".to_owned(),
            }
        );
        let view = form_for(FormMode::View, Some(&source));
        assert_eq!(view, edit);

        // 复制：id 清零、编码清空，名称/启用/备注保留。
        let copy = form_for(FormMode::Copy, Some(&source));
        assert_eq!(
            copy,
            SupForm {
                id: 0,
                code: String::new(),
                name: "供应商一".to_owned(),
                enabled: false,
                remark: "备注".to_owned(),
            }
        );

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

        // to_entity 保留主键：复制走新增（id=0），编辑走更新（保留源 id）。
        assert_eq!(to_entity(&edit).id, 42);
        let entity = to_entity(&copy);
        assert_eq!(entity.id, 0);
        assert_eq!(entity.code, "");
        assert_eq!(entity.name, "供应商一");
        assert!(!entity.enabled);
    }

    #[test]
    fn should_validate_supplier_form() {
        let mut form = SupForm {
            id: 0,
            code: String::new(),
            name: String::new(),
            enabled: true,
            remark: String::new(),
        };
        assert_eq!(
            validate(&form),
            Err(vec!["编码不能为空".to_owned(), "名称不能为空".to_owned()])
        );

        // 半角空格、制表符与全角空格在 Java 语义下均为空白。
        form.code = " \t".to_owned();
        form.name = "\u{3000} ".to_owned();
        assert_eq!(
            validate(&form),
            Err(vec!["编码不能为空".to_owned(), "名称不能为空".to_owned()])
        );

        // 仅名称为空白。
        form.code = " A ".to_owned();
        form.name = "   ".to_owned();
        assert_eq!(validate(&form), Err(vec!["名称不能为空".to_owned()]));

        // 仅编码为空白。
        form.code = String::new();
        form.name = " B ".to_owned();
        assert_eq!(validate(&form), Err(vec!["编码不能为空".to_owned()]));

        // 完整表单通过：首尾带空格的原始值视为非空。
        form.code = " A ".to_owned();
        assert_eq!(validate(&form), Ok(()));

        // NBSP 不属于 Java 空白，保持有效。
        form.code = "\u{00A0}".to_owned();
        assert_eq!(validate(&form), Ok(()));
    }

    #[test]
    fn should_normalize_supplier_entity_remark() {
        let form = SupForm {
            id: 7,
            code: " A ".to_owned(),
            name: " B ".to_owned(),
            enabled: false,
            remark: " 备注 ".to_owned(),
        };
        let entity = to_entity(&form);
        assert_eq!(entity.id, 7);
        // 编码与名称不 trim，与源提交原样落库一致。
        assert_eq!(entity.code, " A ");
        assert_eq!(entity.name, " B ");
        assert!(!entity.enabled);
        assert_eq!(entity.remark.as_deref(), Some("备注"));

        for empty in ["", "   "] {
            let mut blank = form.clone();
            blank.remark = empty.to_owned();
            assert_eq!(to_entity(&blank).remark, None);
        }
    }

    #[test]
    fn should_build_supplier_dialog_specs() {
        assert_eq!(SUP_TEMPLATE_FILE_NAME, "供应商导入模板.xlsx");
        assert_eq!(SUP_SAVED_TOAST, "供应商保存成功");
        assert_eq!(SUP_TEMPLATE_SAVED_TOAST, "模板已保存");
        assert_eq!(sup_deleted_toast(3), "已删除 3 个供应商");

        let delete = delete_confirm(3);
        assert_eq!(
            delete,
            MessageSpec::danger_confirm(
                "删除确认",
                "确定要删除选中的 3 个供应商吗?",
                "删除",
                "此操作不可恢复",
            )
        );
        assert_eq!(delete.variant, MessageVariant::DangerConfirm);
        assert_eq!(delete.title, "删除确认");
        assert_eq!(delete.message, "确定要删除选中的 3 个供应商吗?");
        assert_eq!(delete.confirm_button_text(), "删除");
        assert_eq!(delete.cancel_button_text(), Some("取消"));
        assert_eq!(delete.banner_text().as_deref(), Some("此操作不可恢复"));

        let confirm = import_confirm("供应商导入.xlsx");
        assert_eq!(confirm.variant, MessageVariant::Confirm);
        assert_eq!(confirm.title, "导入确认");
        assert_eq!(
            confirm.message,
            "确定导入 供应商导入.xlsx 吗?已存在的供应商将按 Excel 更新,错误将阻止导入。"
        );
        assert_eq!(confirm.confirm_button_text(), "确认");
        assert_eq!(confirm.cancel_button_text(), Some("取消"));

        assert_eq!(import_success_text(0, 0), "导入完成: 新增 0 条, 更新 0 条");
        assert_eq!(import_success_text(2, 5), "导入完成: 新增 2 条, 更新 5 条");

        // 25 行错误截断为前 20 行并追加总条数汇总。
        let lines: Vec<String> = (1..=25).map(|index| format!("第{index}行: 错误")).collect();
        let detail = lines.join("\n");
        let failed = import_failed_dialog(&detail);
        assert_eq!(failed.variant, MessageVariant::Error);
        assert_eq!(failed.title, "导入失败");
        assert_eq!(
            failed.message,
            format!("{}\n...共 25 条错误", lines[..20].join("\n"))
        );
        assert_eq!(failed.confirm_button_text(), "关闭");
        assert!(!failed.cancel_visible());

        // 20 行以内原样展示。
        let twenty = lines[..20].join("\n");
        assert_eq!(import_failed_dialog(&twenty).message, twenty);

        let io = import_io_error_dialog();
        assert_eq!(
            io,
            MessageSpec::error(
                "导入失败",
                "读取或解析导入文件失败,请检查文件是否可读及格式是否正确",
            )
        );
        let template = template_failed_dialog();
        assert_eq!(
            template,
            MessageSpec::error(
                "模板下载失败",
                "模板文件保存失败,请检查磁盘空间与保存路径是否可写",
            )
        );

        // 导入任务结果到弹窗的纯函数映射。
        assert_eq!(
            import_result_dialog(&ImportTaskResult::<usize>::Summary(1)),
            None
        );
        assert_eq!(
            import_result_dialog(&ImportTaskResult::<usize>::ParseErrors(
                "第2行: a\n第3行: b".to_owned()
            )),
            Some(import_failed_dialog("第2行: a\n第3行: b"))
        );
        assert_eq!(
            import_result_dialog(&ImportTaskResult::<usize>::FileError("读取失败".to_owned())),
            Some(import_io_error_dialog())
        );
    }

    #[test]
    fn should_build_supplier_table_columns_and_rows() {
        let columns = table_columns();
        let titles: Vec<&str> = columns.iter().map(|column| column.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "编码",
                "名称",
                "启用",
                "关联模板数",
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
                "code",
                "name",
                "enabled",
                "template_count",
                "remark",
                "created_by",
                "created_at",
                "updated_by",
                "updated_at",
            ]
        );
        let widths: Vec<i32> = columns.iter().map(|column| column.min_width).collect();
        assert_eq!(widths, [130, 220, 90, 100, 70, 110, 170, 110, 170]);
        // 关联模板数居中且不可排序，其余 8 列可排序。
        assert_eq!(columns[3].align, CellAlign::Center.index());
        assert_eq!(columns[3].kind, CellKind::Number.index());
        assert!(!columns[3].sortable);
        assert_eq!(columns.iter().filter(|column| column.sortable).count(), 8);
        assert_eq!(columns[2].kind, CellKind::Enabled.index());
        assert_eq!(columns[6].kind, CellKind::DateTime.index());
        assert_eq!(columns[8].kind, CellKind::DateTime.index());

        let item = OcrLabelSupListItem {
            sup: sample_sup(),
            template_count: 3,
        };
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
                "已禁用",
                "3",
                "备注",
                "alice",
                "2026-01-01 00:00:00",
                "bob",
                "2026-01-02 00:00:00",
            ]
        );

        // 备注为空时展示空串；列表转换按表格状态标记勾选行。
        let mut no_remark = sample_sup();
        no_remark.id = 7;
        no_remark.remark = None;
        no_remark.enabled = true;
        let items = vec![
            item,
            OcrLabelSupListItem {
                sup: no_remark,
                template_count: 0,
            },
        ];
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
        assert_eq!(second_cells[2], "已启用");
        assert_eq!(second_cells[4], "");
    }

    /// 构造不依赖运行期控制器的供应商页控制器，用于验证令牌与防重入逻辑。
    fn test_page() -> SupPage {
        SupPage {
            controller: Weak::new(),
            table: RefCell::new(PagedTableState::new()),
            items: RefCell::new(Vec::new()),
            keyword: RefCell::new(String::new()),
            form: RefCell::new(None),
            loaded: Cell::new(false),
            load_token: Cell::new(0),
            row_action_pending: Cell::new(false),
            row_action_token: Cell::new(0),
            submitting: Cell::new(false),
            importing: Cell::new(false),
        }
    }

    #[test]
    fn should_allocate_process_wide_unique_request_tokens() {
        let first = next_request_token();
        let second = next_request_token();
        let third = next_request_token();
        assert!(first > 0);
        assert!(first < second && second < third);
    }

    #[test]
    fn should_guard_row_actions_against_duplicates_and_stale_tokens() {
        let page = test_page();
        // 首次行操作被接受并记录令牌；在途期间再次触发被拒绝且不覆盖令牌。
        assert!(page.begin_row_action(10));
        assert!(page.row_action_pending.get());
        assert_eq!(page.row_action_token.get(), 10);
        assert!(!page.begin_row_action(11));
        assert_eq!(page.row_action_token.get(), 10);

        // 过期令牌的结果被丢弃且不解除在途标记。
        assert!(!page.finish_row_action(9));
        assert!(page.row_action_pending.get());
        // 匹配令牌解除在途标记，可开始下一次行操作。
        assert!(page.finish_row_action(10));
        assert!(!page.row_action_pending.get());
        // 同一令牌的重复投递不再生效，避免重复打开弹窗或重复提示。
        assert!(!page.finish_row_action(10));
        assert!(page.begin_row_action(12));
        assert!(page.finish_row_action(12));
        assert!(!page.finish_row_action(12));

        // 未发起行操作时即使令牌为初始值 0 也不得通过校验。
        assert!(!test_page().finish_row_action(0));

        // 已有表单会话时拒绝新行操作。
        *page.form.borrow_mut() = Some(FormSession {
            token: 5,
            mode: FormMode::Add,
            draft: form_for(FormMode::Add, None),
        });
        assert!(!page.begin_row_action(13));
        assert!(!page.row_action_pending.get());
        assert!(!page.can_open_form(false));

        // 页面重建后新实例令牌归零，旧令牌结果无法匹配。
        let rebuilt = test_page();
        assert!(!rebuilt.finish_row_action(13));
        assert_eq!(rebuilt.row_action_token.get(), 0);
    }

    #[test]
    fn should_block_open_form_when_session_or_layer_exists() {
        let page = test_page();
        assert!(page.can_open_form(false));
        assert!(!page.can_open_form(true));
        // 新增/编辑先防重：弹窗栈已有供应商表单层时拒绝，即使页面会话为空。
        *page.form.borrow_mut() = Some(FormSession {
            token: 1,
            mode: FormMode::Edit,
            draft: form_for(FormMode::Edit, None),
        });
        assert!(!page.can_open_form(false));
        assert!(!page.can_open_form(true));
    }

    #[test]
    fn should_close_only_matching_form_session_tokens() {
        let page = test_page();
        *page.form.borrow_mut() = Some(FormSession {
            token: 7,
            mode: FormMode::Edit,
            draft: form_for(FormMode::Edit, None),
        });
        page.submitting.set(true);

        // 旧会话令牌无法解除提交态或清理新会话。
        page.clear_submitting(6);
        assert!(page.submitting.get());
        assert!(!page.take_form_if_token(6));
        assert!(page.form.borrow().is_some());

        // 匹配令牌解除提交态并清理会话。
        page.clear_submitting(7);
        assert!(!page.submitting.get());
        page.submitting.set(true);
        assert!(page.take_form_if_token(7));
        assert!(page.form.borrow().is_none());
        assert!(!page.submitting.get());
        // 会话已清理后重复令牌不再生效。
        assert!(!page.take_form_if_token(7));
        page.clear_submitting(7);
        assert!(!page.submitting.get());
    }

    #[test]
    fn should_build_supplier_columns_with_pixel_min_widths() {
        let columns = table_columns();
        assert_eq!(
            columns
                .iter()
                .map(|column| column.min_width)
                .collect::<Vec<_>>(),
            vec![130, 220, 90, 100, 70, 110, 170, 110, 170]
        );
        assert!(
            columns
                .iter()
                .all(|column| column.stretch == column.min_width)
        );
        assert!(!columns[3].sortable, "关联模板数不可排序");
    }

    #[test]
    fn should_map_supplier_validation_errors_to_fields() {
        let errors = vec!["编码不能为空".to_owned(), "名称不能为空".to_owned()];
        assert_eq!(
            field_errors(&errors),
            SupFieldErrors {
                code: "编码不能为空".to_owned(),
                name: "名称不能为空".to_owned(),
            }
        );
        assert_eq!(
            field_errors(&["其他错误".to_owned()]),
            SupFieldErrors::default()
        );
        assert_eq!(
            unmapped_errors(&["编码不能为空".to_owned(), "其他错误".to_owned()]),
            vec!["其他错误".to_owned()]
        );
        assert!(unmapped_errors(&errors).is_empty());
    }

    #[test]
    fn should_keep_supplier_page_and_form_layout_contract() {
        let page = include_str!("../../ui/pages/sup.slint");
        assert!(page.contains("ListToolbar"));
        assert!(page.contains("PageContainer"));
        assert!(page.contains("enabled: !SupPageState.importing"));
        assert!(page.contains("FeatherIcons.upload"));
        let form = include_str!("../../ui/dialogs/sup_form_dialog.slint");
        assert_eq!(form.matches("FormRow {").count(), 8);
        assert!(form.contains("error-text: SupFormState.code-error"));
        assert!(form.contains("error-text: SupFormState.name-error"));
        assert!(!form.contains("visible: error != "));
    }

    #[test]
    fn should_scroll_long_message_dialog_body_with_fixed_footer() {
        let source = include_str!("../../ui/dialogs/message_dialog.slint");
        assert!(source.contains("message-flick := Flickable"));
        assert!(source.contains("height: min(message-text.preferred-height, 260px)"));
        assert!(source.contains("root.scroll-message(120px)"));
    }
}
