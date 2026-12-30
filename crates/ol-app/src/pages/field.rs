//! 目标字段管理页：表单纯逻辑、弹窗规格、表格模型与页面控制器。
//!
//! 核心逻辑：纯函数负责表单预填（新增/编辑/复制/查看）、必填校验、实体归一与弹窗文案，
//! 均可在无界面环境下单测；[`FieldPage`] 作为页面控制器持有分页表格状态、当前页列表项
//! 与表单草稿。列表查询、按主键回查、保存与删除均经后台任务执行，结果回到界面线程后
//! 只更新 Slint 全局状态、消息弹窗与通知。
//!
//! 交互约定：编辑/查看保留源主键，新增/复制主键恒为 0 走插入；复制清空字段编码并保留
//! 名称/启用/备注；查看态字段只读并追加审计四行，可切换为编辑态；提交前按 Java 空白
//! 语义校验字段编码与字段名称必填，实体归一用 `java_trim` 裁剪编码、名称与备注；所有
//! 异步结果用进程级递增令牌校验，避免页面销毁重建后旧结果误投递或重复弹层。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ol_core::error::AppError;
use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::model::{OcrLabelField, SYSTEM_ACTOR, normalize_trimmed_text};
use ol_core::paging::PageResult;
use ol_core::service::ocr_label_field::OcrLabelFieldService;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tracing::warn;

use crate::app::{AppWindow, FieldFormState, FieldPageState, TableCell, TableColumn, TableRow};
use crate::dialog::{DialogLayer, MessageSpec};
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::shell::{self, open_layer, open_message, with_current_page};
use crate::slint_ids::{from_slint_id, to_slint_id};
use crate::table::{CellAlign, CellKind, PagedTableState, SelectionState, format_enabled};
use crate::toast::ToastKind;

pub use super::sup::{FormMode, dialog_title};

/// 保存成功通知文案。
pub const FIELD_SAVED_TOAST: &str = "目标字段保存成功";

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 目标字段表单草稿：与界面输入字段一一对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldForm {
    /// 主键；新增与复制为 0，编辑与查看保留源主键。
    pub id: i64,
    /// 字段编码原始输入。
    pub field_code: String,
    /// 字段名称原始输入。
    pub field_name: String,
    /// 是否启用。
    pub enabled: bool,
    /// 备注原始输入。
    pub remark: String,
}

/// 构造空白目标字段表单：主键为 0，编码与名称为空，默认启用，无备注。
fn blank_form() -> FieldForm {
    FieldForm {
        id: 0,
        field_code: String::new(),
        field_name: String::new(),
        enabled: true,
        remark: String::new(),
    }
}

/// 按模式与源实体预填表单草稿。
///
/// 形参 `mode`：表单模式；
/// 形参 `source`：编辑/查看/复制的源实体；新增为 `None`。
///
/// 新增恒为空白启用表单且主键为 0；复制清空字段编码并保留名称/启用/备注且主键强制为 0；
/// 编辑与查看预填全部字段并保留源主键；源实体缺失时回落为空白表单。
pub fn form_for(mode: FormMode, source: Option<&OcrLabelField>) -> FieldForm {
    match mode {
        FormMode::Add => blank_form(),
        FormMode::Copy => match source {
            Some(source) => FieldForm {
                id: 0,
                field_code: String::new(),
                field_name: source.field_name.clone(),
                enabled: source.enabled,
                remark: source.remark.clone().unwrap_or_default(),
            },
            None => blank_form(),
        },
        FormMode::Edit | FormMode::View => match source {
            Some(source) => FieldForm {
                id: source.id,
                field_code: source.field_code.clone(),
                field_name: source.field_name.clone(),
                enabled: source.enabled,
                remark: source.remark.clone().unwrap_or_default(),
            },
            None => blank_form(),
        },
    }
}

/// 字段编码必填错误文案。
pub const FIELD_CODE_REQUIRED: &str = "字段编码不能为空";
/// 字段名称必填错误文案。
pub const FIELD_NAME_REQUIRED: &str = "字段名称不能为空";

/// 校验目标字段表单必填项，按字段编码、字段名称顺序收集全部错误。
///
/// 形参 `form`：待校验的表单草稿。
///
/// 两字段均按 Java 空白语义判空（半角/全角空格与制表符视为空白，NBSP 不视为空白），
/// 首尾带空格的原始值非空。
pub fn validate(form: &FieldForm) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if java_is_blank(&form.field_code) {
        errors.push(FIELD_CODE_REQUIRED.to_owned());
    }
    if java_is_blank(&form.field_name) {
        errors.push(FIELD_NAME_REQUIRED.to_owned());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 目标字段表单字段级错误：与可校验字段一一对应，供 FormRow 就地提示。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FieldFormFieldErrors {
    /// 字段编码错误。
    pub field_code: String,
    /// 字段名称错误。
    pub field_name: String,
}

/// 把校验错误列表映射为字段级错误（未知错误仅保留在汇总列表中）。
///
/// 形参 `errors`：校验返回的错误文案列表。
pub fn field_errors(errors: &[String]) -> FieldFormFieldErrors {
    let mut fields = FieldFormFieldErrors::default();
    for error in errors {
        match error.as_str() {
            FIELD_CODE_REQUIRED => fields.field_code = error.clone(),
            FIELD_NAME_REQUIRED => fields.field_name = error.clone(),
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
        .filter(|error| {
            field_errors(std::slice::from_ref(*error)) == FieldFormFieldErrors::default()
        })
        .cloned()
        .collect()
}

/// 把表单草稿转换为持久化实体。
///
/// 形参 `form`：目标字段表单草稿。
///
/// 主键保持原值（新增/复制为 0 走插入，编辑保留源主键走更新）；字段编码与字段名称按
/// `java_trim` 裁剪首尾控制/空格字符；备注经 `normalize_trimmed_text` 归一，空串转 `None`；
/// 启用状态原样透传。
pub fn to_entity(form: &FieldForm) -> OcrLabelField {
    OcrLabelField {
        id: form.id,
        field_code: java_trim(&form.field_code).to_owned(),
        field_name: java_trim(&form.field_name).to_owned(),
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
/// 形参 `count`：待删除的目标字段数量。
pub fn delete_confirm(count: usize) -> MessageSpec {
    MessageSpec::danger_confirm(
        "删除确认",
        format!("确定要删除选中的 {count} 个目标字段吗?"),
        "删除",
        "此操作不可恢复",
    )
}

/// 删除成功通知文案。
///
/// 形参 `count`：已删除数量。
pub fn field_deleted_toast(count: usize) -> String {
    format!("已删除 {count} 个目标字段")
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

/// 构建目标字段表格列定义（不含表格内置的勾选列）。
///
/// 列顺序为字段编码、字段名称、启用、备注与四列审计；全部列可排序，排序键与仓储白名单
/// 一致：`field_code/field_name/enabled/remark/created_by/created_at/updated_by/updated_at`。
/// 最小宽取源 `TableUtils` 像素值（字符数 × 15 + 40；启用列 90、时间列 170、审计人列 110）。
fn table_columns() -> Vec<TableColumn> {
    let text_column = |key: &str, title: &str, min_width: i32| TableColumn {
        key: key.into(),
        title: title.into(),
        min_width,
        // 源 TableUtils.redistributeColumns 按 minWidth 比例平铺剩余宽度。
        stretch: min_width,
        align: CellAlign::Left.index(),
        kind: CellKind::Text.index(),
        sortable: true,
    };
    let center_column = |key: &str, title: &str, min_width: i32, kind: CellKind| TableColumn {
        key: key.into(),
        title: title.into(),
        min_width,
        stretch: min_width,
        align: CellAlign::Center.index(),
        kind: kind.index(),
        sortable: true,
    };
    vec![
        text_column("field_code", "字段编码", 160),
        text_column("field_name", "字段名称", 160),
        center_column("enabled", "启用", 90, CellKind::Enabled),
        text_column("remark", "备注", 70),
        center_column("created_by", "创建人", 110, CellKind::Text),
        center_column("created_at", "创建时间", 170, CellKind::DateTime),
        center_column("updated_by", "更新人", 110, CellKind::Text),
        center_column("updated_at", "更新时间", 170, CellKind::DateTime),
    ]
}

/// 把目标字段实体转换为表格行模型。
///
/// 形参 `item`：目标字段实体；
/// 形参 `selected`：该行是否已勾选。
fn table_row(item: &OcrLabelField, selected: bool) -> TableRow {
    let cells = vec![
        table_cell(item.field_code.clone(), CellKind::Text),
        table_cell(item.field_name.clone(), CellKind::Text),
        table_cell(format_enabled(item.enabled).to_owned(), CellKind::Enabled),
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
fn rows_from_items(items: &[OcrLabelField], table: &PagedTableState) -> Vec<TableRow> {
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
    draft: FieldForm,
}

/// 目标字段管理页控制器：持有分页表格、当前页数据与表单会话。
pub struct FieldPage {
    /// 启动流控制器弱引用，避免控制器与页面缓存形成引用环。
    controller: Weak<StartupController>,
    /// 分页表格状态（页码、页大小、排序与选中集合）。
    table: RefCell<PagedTableState>,
    /// 当前页列表项，用于勾选变化时重建行模型。
    items: RefCell<Vec<OcrLabelField>>,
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
}

impl FieldPage {
    /// 发起一次分页查询：在后台线程调用服务，结果回界面线程路由。
    ///
    /// 形参 `controller`：启动流控制器，提供配置服务与后台任务入口。
    fn reload(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let Some(service) = field_service(controller) else {
            window.global::<FieldPageState>().set_loading(false);
            return;
        };
        let query = self.table.borrow().query();
        let token = next_request_token();
        self.load_token.set(token);
        window.global::<FieldPageState>().set_loading(true);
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
        result: Result<PageResult<OcrLabelField>, AppError>,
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
                window.global::<FieldPageState>().set_loading(false);
                self.sync_table(&window);
            }
            Err(error) => {
                window.global::<FieldPageState>().set_loading(false);
                self.sync_table(&window);
                notify_service_error(controller, "加载目标字段", &error);
            }
        }
    }

    /// 把分页表格状态与当前页行模型同步到 Slint 全局 `FieldPageState`。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `FieldPageState` 全局。
    fn sync_table(&self, window: &AppWindow) {
        let global = window.global::<FieldPageState>();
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

    /// 打开表单弹窗并写入全部全局状态，随后压入弹窗栈。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `mode`：表单模式；
    /// 形参 `source`：源实体（编辑/查看/复制提供，新增为 `None`）。
    ///
    /// 已有表单会话或弹窗栈中已存在目标字段表单层时忽略本次打开，避免快速重复点击
    /// 行操作或异步回查结果叠加多层弹窗。
    fn open_form(
        &self,
        controller: &Rc<StartupController>,
        mode: FormMode,
        source: Option<OcrLabelField>,
    ) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        if self.form.borrow().is_some() {
            return;
        }
        // 双重防护：若会话状态异常缺失但弹窗栈仍有目标字段表单层，同样不重复压栈。
        let layer_open = controller
            .dialogs
            .borrow()
            .stack
            .contains(DialogLayer::FieldForm);
        if layer_open {
            return;
        }
        let draft = form_for(mode, source.as_ref());
        let global = window.global::<FieldFormState>();
        global.set_visible(true);
        global.set_mode(mode.index());
        global.set_title(dialog_title(mode).into());
        global.set_field_code(draft.field_code.clone().into());
        global.set_field_name(draft.field_name.clone().into());
        global.set_enabled(draft.enabled);
        global.set_remark(draft.remark.clone().into());
        global.set_view_mode(mode == FormMode::View);
        global.set_edit_allowed(true);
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
        open_layer(controller, DialogLayer::FieldForm);
    }

    /// 同步全局当前值到草稿并校验，通过后标记提交在途并返回会话令牌与待保存实体。
    ///
    /// 形参 `window`：主窗口实例，用于读取 `FieldFormState` 全局输入值。
    ///
    /// 无打开的表单会话或保存已在途时返回 `None`；字段校验失败把错误列表写回全局并返回
    /// `None`；全部通过时返回发起保存时的会话令牌与转换后的实体。
    fn prepare_submit(&self, window: &AppWindow) -> Option<(u64, OcrLabelField)> {
        if self.submitting.get() {
            return None;
        }
        let global = window.global::<FieldFormState>();
        let mut form = self.form.borrow_mut();
        let session = form.as_mut()?;
        // 以界面当前值为准同步草稿：输入框双向绑定与回调可能跨帧到达。
        session.draft.field_code = global.get_field_code().to_string();
        session.draft.field_name = global.get_field_name().to_string();
        session.draft.enabled = global.get_enabled();
        session.draft.remark = global.get_remark().to_string();
        if let Err(errors) = validate(&session.draft) {
            let fields = field_errors(&errors);
            global.set_field_code_error(fields.field_code.into());
            global.set_field_name_error(fields.field_name.into());
            global.set_errors(errors_model(unmapped_errors(&errors)));
            global.set_validation_seq(global.get_validation_seq().wrapping_add(1));
            return None;
        }
        global.set_field_code_error("".into());
        global.set_field_name_error("".into());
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
}

impl PageController for FieldPage {
    /// 首次激活时写入列定义并加载列表；再次激活复用已加载状态。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        window
            .global::<FieldPageState>()
            .set_columns(ModelRc::new(VecModel::from(table_columns())));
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

/// 创建目标字段管理页控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<FieldPage> {
    Rc::new(FieldPage {
        controller: Rc::downgrade(controller),
        table: RefCell::new(PagedTableState::new()),
        items: RefCell::new(Vec::new()),
        form: RefCell::new(None),
        loaded: Cell::new(false),
        load_token: Cell::new(0),
        row_action_pending: Cell::new(false),
        row_action_token: Cell::new(0),
        submitting: Cell::new(false),
    })
}

/// 绑定目标字段管理页与表单弹窗的全部 Slint 全局回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let page_global = window.global::<FieldPageState>();

    {
        let controller = Rc::clone(controller);
        page_global.on_add_clicked(move || {
            let _ = with_current_page(&controller, |page: &FieldPage| {
                page.open_form(&controller, FormMode::Add, None);
            });
        });
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_delete_clicked(move || request_delete(&controller));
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
        page_global
            .on_page_size_changed(move |page_size| request_page_size(&controller, page_size));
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

    let form_global = window.global::<FieldFormState>();

    {
        let controller = Rc::clone(controller);
        form_global.on_confirm(move || confirm_form(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_cancel(move || close_field_form(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_edit_requested(move || edit_requested(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_field_code_changed(move |text| {
            let text = text.to_string();
            update_draft(&controller, move |draft| draft.field_code = text);
        });
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_field_name_changed(move |text| {
            let text = text.to_string();
            update_draft(&controller, move |draft| draft.field_name = text);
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
                window.global::<FieldFormState>().set_enabled(enabled);
            }
        });
    }
}

/// 重置目标字段分页与表单全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例，用于同步 `FieldPageState` 与 `FieldFormState`。
pub fn reset_page_globals(window: &AppWindow) {
    let page = window.global::<FieldPageState>();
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
    reset_form_state(window);
}

/// 复位表单全局到初始空白状态：关闭弹窗、清空输入与错误列表。
///
/// 形参 `window`：主窗口实例，用于同步 `FieldFormState`。
fn reset_form_state(window: &AppWindow) {
    let form = window.global::<FieldFormState>();
    form.set_visible(false);
    form.set_mode(FormMode::Add.index());
    form.set_title("".into());
    form.set_field_code("".into());
    form.set_field_name("".into());
    form.set_enabled(true);
    form.set_remark("".into());
    form.set_view_mode(false);
    form.set_edit_allowed(true);
    form.set_errors(empty_errors());
    form.set_field_code_error("".into());
    form.set_field_name_error("".into());
    form.set_validation_seq(0);
    form.set_audit_created_by("".into());
    form.set_audit_created_at("".into());
    form.set_audit_updated_by("".into());
    form.set_audit_updated_at("".into());
}

/// 取得目标字段服务；配置服务尚未就绪时提示错误通知并返回 `None`。
///
/// 形参 `controller`：启动流控制器。
fn field_service(controller: &Rc<StartupController>) -> Option<Arc<OcrLabelFieldService>> {
    let service = controller
        .context
        .config_services
        .get()
        .map(|services| Arc::clone(&services.field));
    if service.is_none() {
        controller.toast(ToastKind::Error, "配置服务尚未就绪");
    }
    service
}

/// 以错误通知提示服务错误；不可预期的内部故障额外记录告警日志。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `action`：失败动作描述（用于日志上下文）；
/// 形参 `error`：服务返回的错误。
fn notify_service_error(controller: &Rc<StartupController>, action: &str, error: &AppError) {
    if matches!(error, AppError::Internal(_)) {
        warn!("{action}失败：{error}");
    }
    controller.toast(ToastKind::Error, error.to_string());
}

/// 把分页列表查询结果投递到当前目标字段页实例；令牌不匹配或页面已切换时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起查询时的请求令牌；
/// 形参 `result`：后台查询结果。
fn deliver_page_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<PageResult<OcrLabelField>, AppError>,
) {
    let _ = with_current_page(controller, move |page: &FieldPage| {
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
fn with_table_page(controller: &Rc<StartupController>, f: impl FnOnce(&FieldPage, &AppWindow)) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, move |page: &FieldPage| f(page, &window));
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
    let _ = with_current_page(controller, |page: &FieldPage| {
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
    let _ = with_current_page(controller, |page: &FieldPage| {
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
    let _ = with_current_page(controller, |page: &FieldPage| {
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
    let _ = with_current_page(controller, |page: &FieldPage| {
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
    let Some(service) = field_service(controller) else {
        return;
    };
    let token = next_request_token();
    let accepted = with_current_page(controller, |page: &FieldPage| {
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
            let deliver = with_current_page(controller, |page: &FieldPage| {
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
                    let _ = with_current_page(controller, move |page: &FieldPage| {
                        page.open_form(controller, mode, Some(source));
                    });
                }
                Ok(None) => {
                    warn!("按主键回查目标字段失败：id={id} 不存在");
                    controller.toast(ToastKind::Error, format!("目标字段不存在: id={id}"));
                    let _ = with_current_page(controller, |page: &FieldPage| {
                        page.reload(controller);
                    });
                }
                Err(error) => notify_service_error(controller, "查询目标字段", &error),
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
    let prepared = with_current_page(controller, |page: &FieldPage| page.prepare_submit(&window));
    let Some(Some((token, entity))) = prepared else {
        return;
    };
    save_form(controller, token, entity);
}

/// 在后台保存目标字段；仅当会话令牌仍匹配时关闭表单，避免旧保存结果影响新会话。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的表单会话令牌；
/// 形参 `entity`：待保存实体。
fn save_form(controller: &Rc<StartupController>, token: u64, entity: OcrLabelField) {
    let Some(service) = field_service(controller) else {
        let _ = with_current_page(controller, |page: &FieldPage| {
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
                let still_current = with_current_page(controller, |page: &FieldPage| {
                    page.take_form_if_token(token)
                }) == Some(true);
                if still_current {
                    if let Some(window) = controller.window.upgrade() {
                        reset_form_state(&window);
                    }
                    close_form_layer_if_top(controller);
                }
                controller.toast(ToastKind::Success, FIELD_SAVED_TOAST);
                let _ = with_current_page(controller, |page: &FieldPage| {
                    page.reload(controller);
                });
            }
            Err(error) => {
                let _ = with_current_page(controller, |page: &FieldPage| {
                    page.clear_submitting(token);
                });
                notify_service_error(controller, "保存目标字段", &error);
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
    let switched = with_current_page(controller, |page: &FieldPage| {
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
    let global = window.global::<FieldFormState>();
    global.set_mode(FormMode::Edit.index());
    global.set_title(dialog_title(FormMode::Edit).into());
    global.set_view_mode(false);
    global.set_errors(empty_errors());
    global.set_audit_created_by("".into());
    global.set_audit_created_at("".into());
    global.set_audit_updated_by("".into());
    global.set_audit_updated_at("".into());
}

/// 关闭目标字段表单弹窗：清理页面会话、复位表单全局，并在栈顶仍为表单层时弹出。
///
/// 形参 `controller`：启动流控制器。
fn close_field_form(controller: &Rc<StartupController>) {
    let _ = with_current_page(controller, |page: &FieldPage| page.clear_form());
    if let Some(window) = controller.window.upgrade() {
        reset_form_state(&window);
    }
    close_form_layer_if_top(controller);
}

/// 当弹窗栈顶层为目标字段表单层时弹出顶层弹窗。
///
/// 形参 `controller`：启动流控制器。
fn close_form_layer_if_top(controller: &Rc<StartupController>) {
    let is_top = controller
        .dialogs
        .borrow()
        .stack
        .top()
        .is_some_and(|layer| layer == DialogLayer::FieldForm);
    if is_top {
        shell::close_top_dialog(controller);
    }
}

/// 供输入回调更新当前表单草稿字段并清除旧校验错误。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `apply`：修改草稿字段的闭包。
fn update_draft(controller: &Rc<StartupController>, apply: impl FnOnce(&mut FieldForm)) {
    let updated = with_current_page(controller, move |page: &FieldPage| {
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

/// 清除表单校验错误列表与字段级错误。
///
/// 形参 `controller`：启动流控制器。
fn clear_form_errors(controller: &Rc<StartupController>) {
    if let Some(window) = controller.window.upgrade() {
        let global = window.global::<FieldFormState>();
        global.set_errors(empty_errors());
        global.set_field_code_error("".into());
        global.set_field_name_error("".into());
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
    let Some(ids) = with_current_page(controller, |page: &FieldPage| {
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
            delete_fields(controller, &ids, count);
        })),
    );
}

/// 执行批量删除：成功后清空选中、提示并重载；被模板规则引用时提示服务错误且不删除。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `ids`：待删除的目标字段主键列表；
/// 形参 `count`：待删除数量（用于成功通知）。
fn delete_fields(controller: &Rc<StartupController>, ids: &[i64], count: usize) {
    let Some(service) = field_service(controller) else {
        return;
    };
    let ids = ids.to_vec();
    controller.spawn_task(
        move || service.delete(&ids),
        move |controller, result| match result {
            Ok(()) => {
                controller.toast(ToastKind::Success, field_deleted_toast(count));
                let _ = with_current_page(controller, |page: &FieldPage| {
                    page.table.borrow_mut().clear_selection();
                    if let Some(window) = controller.window.upgrade() {
                        page.sync_table(&window);
                    }
                    page.reload(controller);
                });
            }
            Err(error) => notify_service_error(controller, "删除目标字段", &error),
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
    use ol_core::model::OcrLabelField;
    use slint::Model;

    use super::{
        FIELD_CODE_REQUIRED, FIELD_NAME_REQUIRED, FIELD_SAVED_TOAST, FieldForm, FormMode,
        delete_confirm, dialog_title, field_deleted_toast, field_errors, form_for, rows_from_items,
        table_columns, table_row, to_entity, unmapped_errors, validate,
    };
    use crate::dialog::{MessageSpec, MessageVariant};
    use crate::table::{CellAlign, CellKind, PagedTableState};

    /// 构造含全部字段的目标字段源实体。
    fn sample_field() -> OcrLabelField {
        OcrLabelField {
            id: 42,
            field_code: "lotno".to_owned(),
            field_name: "批号".to_owned(),
            enabled: false,
            remark: Some("备注".to_owned()),
            created_by: "alice".to_owned(),
            created_at: "2026-01-01 00:00:00".to_owned(),
            updated_by: "bob".to_owned(),
            updated_at: "2026-01-02 00:00:00".to_owned(),
        }
    }

    /// 构造空白目标字段表单草稿（默认启用）。
    fn blank_form() -> FieldForm {
        FieldForm {
            id: 0,
            field_code: String::new(),
            field_name: String::new(),
            enabled: true,
            remark: String::new(),
        }
    }

    #[test]
    fn should_prefill_field_form_for_each_mode() {
        let source = sample_field();

        let add = form_for(FormMode::Add, None);
        assert_eq!(add, blank_form());
        assert_eq!(add.id, 0);
        assert!(add.enabled);
        // 新增无视源对象：恒为空白启用表单且 id 为 0。
        assert_eq!(form_for(FormMode::Add, Some(&source)), add);

        let edit = form_for(FormMode::Edit, Some(&source));
        assert_eq!(
            edit,
            FieldForm {
                id: 42,
                field_code: "lotno".to_owned(),
                field_name: "批号".to_owned(),
                enabled: false,
                remark: "备注".to_owned(),
            }
        );
        let view = form_for(FormMode::View, Some(&source));
        assert_eq!(view, edit);

        // 复制：id 清零、字段编码清空，名称/启用/备注保留。
        let copy = form_for(FormMode::Copy, Some(&source));
        assert_eq!(
            copy,
            FieldForm {
                id: 0,
                field_code: String::new(),
                field_name: "批号".to_owned(),
                enabled: false,
                remark: "备注".to_owned(),
            }
        );
        assert_eq!(form_for(FormMode::Copy, None), blank_form());
        assert_eq!(form_for(FormMode::Edit, None), blank_form());
        assert_eq!(form_for(FormMode::View, None), blank_form());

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
        assert_eq!(edit_entity.field_code, "lotno");
        assert_eq!(edit_entity.field_name, "批号");
        assert!(!edit_entity.enabled);
        assert_eq!(edit_entity.remark.as_deref(), Some("备注"));
        assert_eq!(edit_entity.created_by, "");
        assert_eq!(edit_entity.created_at, "");
        assert_eq!(edit_entity.updated_by, "");
        assert_eq!(edit_entity.updated_at, "");

        let copy_entity = to_entity(&copy);
        assert_eq!(copy_entity.id, 0);
        assert_eq!(copy_entity.field_code, "");
        assert_eq!(copy_entity.field_name, "批号");
        assert!(!copy_entity.enabled);
        assert_eq!(copy_entity.remark.as_deref(), Some("备注"));
    }

    #[test]
    fn should_validate_and_normalize_field_form() {
        let mut form = blank_form();
        assert_eq!(
            validate(&form),
            Err(vec![
                "字段编码不能为空".to_owned(),
                "字段名称不能为空".to_owned(),
            ])
        );

        // 全角空格、制表符在 Java 空白语义下均视为空白。
        form.field_code = "\u{3000} ".to_owned();
        form.field_name = "\t".to_owned();
        assert_eq!(
            validate(&form),
            Err(vec![
                "字段编码不能为空".to_owned(),
                "字段名称不能为空".to_owned(),
            ])
        );

        // 仅字段编码为空白。
        form.field_code = "\u{3000}".to_owned();
        form.field_name = "批号".to_owned();
        assert_eq!(validate(&form), Err(vec!["字段编码不能为空".to_owned()]));

        // 仅字段名称为空白。
        form.field_code = "lotno".to_owned();
        form.field_name = " ".to_owned();
        assert_eq!(validate(&form), Err(vec!["字段名称不能为空".to_owned()]));

        // NBSP 不属于 Java 空白，保持有效。
        form.field_code = "\u{00A0}".to_owned();
        form.field_name = "\u{00A0}".to_owned();
        assert_eq!(validate(&form), Ok(()));

        // 字段级错误映射：两个必填错误分别落到对应字段，未知错误留在汇总列表。
        let errors = vec![
            FIELD_CODE_REQUIRED.to_owned(),
            FIELD_NAME_REQUIRED.to_owned(),
        ];
        let fields = field_errors(&errors);
        assert_eq!(fields.field_code, FIELD_CODE_REQUIRED);
        assert_eq!(fields.field_name, FIELD_NAME_REQUIRED);
        assert!(unmapped_errors(&errors).is_empty());
        let mixed = vec![FIELD_CODE_REQUIRED.to_owned(), "字段编码已存在".to_owned()];
        assert_eq!(field_errors(&mixed).field_code, FIELD_CODE_REQUIRED);
        assert_eq!(field_errors(&mixed).field_name, "");
        assert_eq!(unmapped_errors(&mixed), vec!["字段编码已存在".to_owned()]);
        assert_eq!(field_errors(&[]), super::FieldFormFieldErrors::default());

        // 完整表单通过：首尾带空格的原始值非空。
        form.id = 9;
        form.field_code = "  lotno  ".to_owned();
        form.field_name = "\t 批号 ".to_owned();
        form.enabled = false;
        form.remark = " 备注 ".to_owned();
        assert_eq!(validate(&form), Ok(()));
        let entity = to_entity(&form);
        assert_eq!(entity.id, 9);
        assert_eq!(entity.field_code, "lotno");
        assert_eq!(entity.field_name, "批号");
        assert!(!entity.enabled);
        assert_eq!(entity.remark.as_deref(), Some("备注"));

        // 备注空串/半角空白归一为 None。
        for empty in ["", "   ", "\t", " \t "] {
            form.remark = empty.to_owned();
            assert_eq!(to_entity(&form).remark, None);
        }

        // 启用状态透传，编码与名称按 Java trim 裁剪。
        form.enabled = true;
        form.field_code = "\tlotno ".to_owned();
        form.field_name = " 批号".to_owned();
        let entity = to_entity(&form);
        assert!(entity.enabled);
        assert_eq!(entity.field_code, "lotno");
        assert_eq!(entity.field_name, "批号");
    }

    #[test]
    fn should_build_field_delete_spec_and_toasts() {
        assert_eq!(FIELD_SAVED_TOAST, "目标字段保存成功");
        assert_eq!(field_deleted_toast(3), "已删除 3 个目标字段");
        assert_eq!(field_deleted_toast(1), "已删除 1 个目标字段");

        let delete = delete_confirm(3);
        assert_eq!(
            delete,
            MessageSpec::danger_confirm(
                "删除确认",
                "确定要删除选中的 3 个目标字段吗?",
                "删除",
                "此操作不可恢复",
            )
        );
        assert_eq!(delete.variant, MessageVariant::DangerConfirm);
        assert_eq!(delete.confirm_button_text(), "删除");
        assert_eq!(delete.cancel_button_text(), Some("取消"));
        assert_eq!(delete.banner_text().as_deref(), Some("此操作不可恢复"));
        assert_eq!(
            delete_confirm(1).message,
            "确定要删除选中的 1 个目标字段吗?"
        );
    }

    #[test]
    fn should_build_field_table_columns_and_rows() {
        let columns = table_columns();
        let titles: Vec<&str> = columns.iter().map(|column| column.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "字段编码",
                "字段名称",
                "启用",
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
                "field_code",
                "field_name",
                "enabled",
                "remark",
                "created_by",
                "created_at",
                "updated_by",
                "updated_at",
            ]
        );
        assert!(columns.iter().all(|column| column.sortable));
        assert_eq!(columns.len(), 8);
        // 最小宽取源 TableUtils 像素值：字符数 × 15 + 40；启用列 90、时间列 170、审计人列 110。
        let widths: Vec<i32> = columns.iter().map(|column| column.min_width).collect();
        assert_eq!(widths, [160, 160, 90, 70, 110, 170, 110, 170]);
        // 宽窗口剩余宽度按 min_width 比例分配（源 TableUtils.redistributeColumns）。
        assert!(
            columns
                .iter()
                .all(|column| column.stretch == column.min_width)
        );
        assert_eq!(columns[2].kind, CellKind::Enabled.index());
        assert_eq!(columns[2].align, CellAlign::Center.index());
        assert_eq!(columns[0].align, CellAlign::Left.index());
        assert_eq!(columns[5].kind, CellKind::DateTime.index());
        assert_eq!(columns[7].kind, CellKind::DateTime.index());

        let item = sample_field();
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
                "lotno",
                "批号",
                "已禁用",
                "备注",
                "alice",
                "2026-01-01 00:00:00",
                "bob",
                "2026-01-02 00:00:00",
            ]
        );

        // 启用且无备注的行展示「已启用」与空串；rows_from_items 按表格状态标记勾选。
        let mut enabled = sample_field();
        enabled.id = 7;
        enabled.enabled = true;
        enabled.remark = None;
        let items = vec![item, enabled];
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
        assert_eq!(second_cells[3], "");
    }

    /// I8 字段级校验：目标字段表单就地错误、提交首错滚动与焦点跟随接线。
    #[test]
    fn should_keep_field_form_field_level_error_and_focus_follow_contract() {
        let page = include_str!("../../ui/pages/field.slint").replace("\r\n", "\n");
        for needle in [
            "in-out property <string> field-code-error;",
            "in-out property <string> field-name-error;",
            "in-out property <int> validation-seq: 0;",
        ] {
            assert!(page.contains(needle), "FieldFormState 缺少：{needle}");
        }
        let dialog = include_str!("../../ui/dialogs/field_form_dialog.slint").replace("\r\n", "\n");
        for needle in [
            "error-text: FieldFormState.field-code-error;",
            "error-text: FieldFormState.field-name-error;",
            "error: FieldFormState.field-code-error != \"\";",
            "frame.reveal-item(code-row.y, code-row.height);",
            "frame.reveal-item(remark-row.y, remark-row.height);",
            "changed validation-seq => {",
        ] {
            assert!(dialog.contains(needle), "FieldFormDialog 缺少：{needle}");
        }
        let form_row = include_str!("../../ui/widgets/form_row.slint");
        assert!(form_row.contains("error-text"));
        assert!(form_row.contains("accessible-live-region: polite;"));
    }
}
