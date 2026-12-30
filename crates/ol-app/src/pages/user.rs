//! 用户管理页：表单纯逻辑、弹窗规格、表格模型与页面控制器。
//!
//! 核心逻辑：纯函数负责表单预填（新增/编辑/查看）、必填校验、提交数据归一与弹窗文案，
//! 均可在无界面环境下单测；[`UserPage`] 作为页面控制器持有分页表格状态、当前页列表项
//! 与表单草稿。列表查询、按主键回查、创建、更新与删除均经后台任务执行，结果回到界面
//! 线程后只更新 Slint 全局状态、消息弹窗与通知。
//!
//! 交互约定：编辑/查看保留源主键，新增主键恒为 0 走创建；编辑态密码留空表示不修改，
//! 查看态密码以掩码展示并追加审计四行，可切换为编辑态；提交前按 Java 空白语义校验
//! 用户名与新增密码必填，提交数据用 `java_trim` 裁剪用户名、用 `normalize_trimmed_text`
//! 归一备注；所有异步结果用进程级递增令牌校验，避免页面销毁重建后旧结果误投递或重复弹层。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ol_core::error::AppError;
use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::model::{Role, SYSTEM_ACTOR, User, normalize_trimmed_text};
use ol_core::paging::PageResult;
use ol_core::service::user::UserService;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tracing::warn;

use crate::app::{AppWindow, TableCell, TableColumn, TableRow, UserFormState, UserPageState};
use crate::dialog::{DialogLayer, MessageSpec};
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::session::Session;
use crate::shell::{self, open_layer, open_message, with_current_page};
use crate::slint_ids::{from_slint_id, to_slint_id};
use crate::table::{CellAlign, CellKind, PagedTableState, SelectionState, format_enabled};
use crate::toast::ToastKind;

/// 查看态密码字段固定掩码（不展示真实哈希）。
pub const PASSWORD_MASK: &str = "********";
/// 用户名必填校验文案。
pub const USERNAME_REQUIRED: &str = "用户名不能为空";
/// 新增态密码必填校验文案。
pub const PASSWORD_REQUIRED: &str = "密码不能为空";

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 表单弹窗模式：新增、编辑与查看。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormMode {
    /// 新增：空白表单，保存走创建。
    Add,
    /// 编辑：预填源实体并保留主键，保存走更新。
    Edit,
    /// 查看：预填源实体且字段只读，可切换为编辑态。
    View,
}

impl FormMode {
    /// 返回传给 Slint `UserFormState.mode` 的模式下标：新增 0、编辑 1、查看 2。
    ///
    /// 形参 `self`：表单模式。
    pub fn index(self) -> i32 {
        match self {
            FormMode::Add => 0,
            FormMode::Edit => 1,
            FormMode::View => 2,
        }
    }
}

/// 用户表单草稿：与界面输入字段一一对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserForm {
    /// 主键；新增为 0，编辑与查看保留源主键。
    pub id: i64,
    /// 用户名原始输入。
    pub username: String,
    /// 密码原始输入；编辑态空白表示不修改，查看态显示掩码。
    pub password: String,
    /// 用户角色；仅新增表单可调整。
    pub role: Role,
    /// 是否启用。
    pub enabled: bool,
    /// 备注原始输入。
    pub remark: String,
}

/// 用户提交数据：由表单草稿归一而来，供创建与更新服务调用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserSubmission {
    /// 裁剪后的用户名。
    pub username: String,
    /// 明文密码；编辑态空白为 `None` 表示不修改，新增态原样保留。
    pub password: Option<String>,
    /// 用户角色。
    pub role: Role,
    /// 是否启用。
    pub enabled: bool,
    /// 归一后的备注；空白为 `None`。
    pub remark: Option<String>,
}

/// 构造空白新增用户表单：主键为 0、字段为空、默认操作员且启用。
fn blank_form() -> UserForm {
    UserForm {
        id: 0,
        username: String::new(),
        password: String::new(),
        role: Role::Operator,
        enabled: true,
        remark: String::new(),
    }
}

/// 按模式与源实体预填表单草稿。
///
/// 形参 `mode`：表单模式；
/// 形参 `source`：编辑/查看的源实体；新增为 `None`。
///
/// 新增恒为空白表单且主键为 0；编辑与查看预填用户名/角色/启用/备注并保留源主键，
/// 编辑态密码为空（留空表示不修改），查看态密码显示固定掩码；源实体缺失时回落空白表单。
pub fn form_for(mode: FormMode, source: Option<&User>) -> UserForm {
    match mode {
        FormMode::Add => blank_form(),
        FormMode::Edit | FormMode::View => match source {
            Some(source) => UserForm {
                id: source.id,
                username: source.username.clone(),
                password: if mode == FormMode::View {
                    PASSWORD_MASK.to_owned()
                } else {
                    String::new()
                },
                role: source.role,
                enabled: source.enabled,
                remark: source.remark.clone().unwrap_or_default(),
            },
            None => blank_form(),
        },
    }
}

/// 按模式校验用户表单必填项，按用户名、密码顺序收集全部错误。
///
/// 形参 `form`：待校验的用户表单草稿；
/// 形参 `mode`：表单模式。
///
/// 用户名恒必填；密码仅新增态必填，编辑态空白表示不修改。两字段均按 Java 空白语义
/// 判空（半角/全角空格与制表符视为空白，NBSP 不视为空白），首尾带空格的原始值非空。
pub fn validate(form: &UserForm, mode: FormMode) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if java_is_blank(&form.username) {
        errors.push(USERNAME_REQUIRED.to_owned());
    }
    if mode == FormMode::Add && java_is_blank(&form.password) {
        errors.push(PASSWORD_REQUIRED.to_owned());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 用户表单字段级错误：与可校验字段一一对应，供 FormRow 就地提示。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserFieldErrors {
    /// 用户名字段错误。
    pub username: String,
    /// 密码字段错误。
    pub password: String,
}

/// 把校验错误列表映射为字段级错误（未知错误仅保留在汇总列表中）。
///
/// 形参 `errors`：校验返回的错误文案列表。
pub fn field_errors(errors: &[String]) -> UserFieldErrors {
    let mut fields = UserFieldErrors::default();
    for error in errors {
        match error.as_str() {
            USERNAME_REQUIRED => fields.username = error.clone(),
            PASSWORD_REQUIRED => fields.password = error.clone(),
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
        .filter(|error| field_errors(std::slice::from_ref(*error)) == UserFieldErrors::default())
        .cloned()
        .collect()
}

/// 把表单草稿转换为提交数据。
///
/// 形参 `form`：用户表单草稿；
/// 形参 `mode`：表单模式。
///
/// 用户名按 `java_trim` 裁剪；新增态密码原样保留（校验已拦截空白），编辑/查看态
/// 空白密码归一为 `None` 表示不修改，非空白密码原样保留不裁剪；备注经
/// `normalize_trimmed_text` 归一，空串转 `None`；角色与启用状态原样透传。
pub fn to_entity(form: &UserForm, mode: FormMode) -> UserSubmission {
    let password = match mode {
        FormMode::Add => Some(form.password.clone()),
        FormMode::Edit | FormMode::View => {
            if java_is_blank(&form.password) {
                None
            } else {
                Some(form.password.clone())
            }
        }
    };
    UserSubmission {
        username: java_trim(&form.username).to_owned(),
        password,
        role: form.role,
        enabled: form.enabled,
        remark: normalize_trimmed_text(&form.remark),
    }
}

/// 返回表单弹窗标题。
///
/// 形参 `mode`：表单模式。
pub fn dialog_title(mode: FormMode) -> &'static str {
    match mode {
        FormMode::Add => "新增",
        FormMode::Edit => "编辑",
        FormMode::View => "查看",
    }
}

/// 删除确认弹窗规格：危险确认、红色「删除」按钮与不可恢复横幅。
///
/// 形参 `count`：待删除的用户数量。
pub fn delete_confirm(count: usize) -> MessageSpec {
    MessageSpec::danger_confirm(
        "删除确认",
        format!("确定要删除选中的 {count} 个用户吗？"),
        "删除",
        "此操作不可恢复",
    )
}

/// 创建成功通知文案。
///
/// 形参 `username`：裁剪后的用户名。
pub fn created_text(username: &str) -> String {
    format!("用户 {username} 创建成功")
}

/// 更新成功通知文案。
///
/// 形参 `username`：裁剪后的用户名。
pub fn updated_text(username: &str) -> String {
    format!("用户 {username} 更新成功")
}

/// 删除成功通知文案。
///
/// 形参 `count`：已删除数量。
pub fn deleted_text(count: usize) -> String {
    format!("已删除 {count} 个用户")
}

/// 返回列表角色列显示的角色标签。
///
/// 形参 `role`：用户角色。
pub fn role_label(role: Role) -> &'static str {
    match role {
        Role::Admin => "ADMIN",
        Role::Operator => "OPERATOR",
    }
}

/// 返回角色在表单下拉中的下标：ADMIN 0、OPERATOR 1。
///
/// 形参 `role`：用户角色。
fn role_index(role: Role) -> i32 {
    match role {
        Role::Admin => 0,
        Role::Operator => 1,
    }
}

/// 把表单角色下拉下标还原为角色；非法下标回落为 OPERATOR。
///
/// 形参 `index`：下拉选中下标。
fn role_from_index(index: i32) -> Role {
    if index == 0 {
        Role::Admin
    } else {
        Role::Operator
    }
}

/// 从会话解析当前登录用户主键与用户名；无会话时回落 0 与系统操作人。
///
/// 形参 `session`：当前登录会话快照。
fn session_identity(session: Option<&Session>) -> (i64, String) {
    session
        .map(|session| (session.user.id, session.user.username.clone()))
        .unwrap_or_else(|| (0, SYSTEM_ACTOR.to_owned()))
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

/// 构建用户表格列定义（不含表格内置的勾选列）。
///
/// 列顺序为用户名、角色、启用、备注与四列审计；全部列可排序，排序键与仓储白名单
/// 一致：`username/role/enabled/remark/created_by/created_at/updated_by/updated_at`。
fn table_columns() -> Vec<TableColumn> {
    let text_column = |key: &str, title: &str, min_width: i32, align: CellAlign| TableColumn {
        key: key.into(),
        title: title.into(),
        min_width,
        // 源 TableUtils.redistributeColumns 按 minWidth 比例平铺剩余宽度。
        stretch: min_width,
        align: align.index(),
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
        // 与源 UserManageView 的列像素下限一致（85/70/90/70/110/170/110/170），
        // 窄窗下触发横向滚动、宽屏按同一比例平铺。
        text_column("username", "用户名", 85, CellAlign::Left),
        center_column("role", "角色", 70, CellKind::Text),
        center_column("enabled", "启用", 90, CellKind::Enabled),
        text_column("remark", "备注", 70, CellAlign::Left),
        center_column("created_by", "创建人", 110, CellKind::Text),
        center_column("created_at", "创建时间", 170, CellKind::DateTime),
        center_column("updated_by", "更新人", 110, CellKind::Text),
        center_column("updated_at", "更新时间", 170, CellKind::DateTime),
    ]
}

/// 把用户实体转换为表格行模型。
///
/// 形参 `item`：用户实体；
/// 形参 `selected`：该行是否已勾选。
fn table_row(item: &User, selected: bool) -> TableRow {
    let cells = vec![
        table_cell(item.username.clone(), CellKind::Text),
        table_cell(role_label(item.role).to_owned(), CellKind::Text),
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
fn rows_from_items(items: &[User], table: &PagedTableState) -> Vec<TableRow> {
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
    draft: UserForm,
}

/// 用户管理页控制器：持有分页表格、当前页数据与表单会话。
pub struct UserPage {
    /// 启动流控制器弱引用，避免控制器与页面缓存形成引用环。
    controller: Weak<StartupController>,
    /// 分页表格状态（页码、页大小、排序与选中集合）。
    table: RefCell<PagedTableState>,
    /// 当前页列表项，用于勾选变化时重建行模型。
    items: RefCell<Vec<User>>,
    /// 当前表单会话；未打开弹窗时为 `None`。
    form: RefCell<Option<FormSession>>,
    /// 是否已在本次页面实例内触发过首次加载。
    loaded: Cell<bool>,
    /// 列表查询请求令牌，用于丢弃乱序或跨实例的旧结果。
    load_token: Cell<u64>,
    /// 是否已有行操作（查看/编辑）在途，防止重复弹层。
    row_action_pending: Cell<bool>,
    /// 最近一次行操作请求令牌。
    row_action_token: Cell<u64>,
    /// 表单保存是否在途，避免重复提交。
    submitting: Cell<bool>,
}

impl UserPage {
    /// 发起一次分页查询：在后台线程调用服务，结果回界面线程路由。
    ///
    /// 形参 `controller`：启动流控制器，提供配置服务与后台任务入口。
    fn reload(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let Some(service) = user_service(controller) else {
            window.global::<UserPageState>().set_loading(false);
            return;
        };
        let query = self.table.borrow().query();
        let token = next_request_token();
        self.load_token.set(token);
        window.global::<UserPageState>().set_loading(true);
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
        result: Result<PageResult<User>, AppError>,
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
                window.global::<UserPageState>().set_loading(false);
                self.sync_table(&window);
            }
            Err(error) => {
                window.global::<UserPageState>().set_loading(false);
                self.sync_table(&window);
                notify_service_error(controller, "加载用户", &error);
            }
        }
    }

    /// 把分页表格状态与当前页行模型同步到 Slint 全局 `UserPageState`。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `UserPageState` 全局。
    fn sync_table(&self, window: &AppWindow) {
        let global = window.global::<UserPageState>();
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
    /// 形参 `source`：源实体（编辑/查看提供，新增为 `None`）。
    ///
    /// 已有表单会话或弹窗栈中已存在用户表单层时忽略本次打开，避免快速重复点击
    /// 行操作或异步回查结果叠加多层弹窗。
    fn open_form(&self, controller: &Rc<StartupController>, mode: FormMode, source: Option<User>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        if self.form.borrow().is_some() {
            return;
        }
        // 双重防护：若会话状态异常缺失但弹窗栈仍有用户表单层，同样不重复压栈。
        let layer_open = controller
            .dialogs
            .borrow()
            .stack
            .contains(DialogLayer::UserForm);
        if layer_open {
            return;
        }
        let draft = form_for(mode, source.as_ref());
        let global = window.global::<UserFormState>();
        global.set_visible(true);
        global.set_mode(mode.index());
        global.set_title(dialog_title(mode).into());
        global.set_username(draft.username.clone().into());
        global.set_password(draft.password.clone().into());
        global.set_role_index(role_index(draft.role));
        global.set_enabled(draft.enabled);
        global.set_remark(draft.remark.clone().into());
        global.set_view_mode(mode == FormMode::View);
        global.set_edit_allowed(true);
        global.set_username_error("".into());
        global.set_password_error("".into());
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
        open_layer(controller, DialogLayer::UserForm);
    }

    /// 同步全局当前值到草稿并校验，通过后标记提交在途并返回会话令牌与提交数据。
    ///
    /// 形参 `window`：主窗口实例，用于读取 `UserFormState` 全局输入值。
    ///
    /// 无打开的表单会话、查看态或保存已在途时返回 `None`；字段校验失败把错误列表写回
    /// 全局并返回 `None`；全部通过时返回会话令牌、模式、目标主键与转换后的提交数据。
    fn prepare_submit(&self, window: &AppWindow) -> Option<(u64, FormMode, i64, UserSubmission)> {
        if self.submitting.get() {
            return None;
        }
        let global = window.global::<UserFormState>();
        let mut form = self.form.borrow_mut();
        let session = form.as_mut()?;
        // 查看态只读，不允许提交；切换编辑后会话模式已更新为编辑。
        if session.mode == FormMode::View {
            return None;
        }
        // 以界面当前值为准同步草稿：输入框双向绑定与回调可能跨帧到达。
        session.draft.username = global.get_username().to_string();
        session.draft.password = global.get_password().to_string();
        session.draft.role = role_from_index(global.get_role_index());
        session.draft.enabled = global.get_enabled();
        session.draft.remark = global.get_remark().to_string();
        if let Err(errors) = validate(&session.draft, session.mode) {
            let fields = field_errors(&errors);
            global.set_username_error(fields.username.into());
            global.set_password_error(fields.password.into());
            global.set_errors(errors_model(unmapped_errors(&errors)));
            return None;
        }
        global.set_username_error("".into());
        global.set_password_error("".into());
        global.set_errors(empty_errors());
        self.submitting.set(true);
        let submission = to_entity(&session.draft, session.mode);
        Some((session.token, session.mode, session.draft.id, submission))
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

impl PageController for UserPage {
    /// 首次激活时写入列定义并加载列表；再次激活复用已加载状态。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        window
            .global::<UserPageState>()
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

/// 创建用户管理页控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<UserPage> {
    Rc::new(UserPage {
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

/// 绑定用户管理页与表单弹窗的全部 Slint 全局回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let page_global = window.global::<UserPageState>();

    {
        let controller = Rc::clone(controller);
        page_global.on_add_clicked(move || {
            let _ = with_current_page(&controller, |page: &UserPage| {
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

    let form_global = window.global::<UserFormState>();

    {
        let controller = Rc::clone(controller);
        form_global.on_confirm(move || confirm_form(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_cancel(move || close_user_form(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_edit_requested(move || edit_requested(&controller));
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_username_changed(move |text| {
            let text = text.to_string();
            update_draft(&controller, move |draft| draft.username = text);
        });
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_password_changed(move |text| {
            let text = text.to_string();
            update_draft(&controller, move |draft| draft.password = text);
        });
    }

    {
        let controller = Rc::clone(controller);
        form_global.on_role_selected(move |index| {
            let role = role_from_index(index);
            update_draft(&controller, move |draft| draft.role = role);
            // 回写全局使确认提交与角色下拉展示保持一致。
            if let Some(window) = controller.window.upgrade() {
                window
                    .global::<UserFormState>()
                    .set_role_index(role_index(role));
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
                window.global::<UserFormState>().set_enabled(enabled);
            }
        });
    }
}

/// 重置用户分页与表单全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例，用于同步 `UserPageState` 与 `UserFormState`。
pub fn reset_page_globals(window: &AppWindow) {
    let page = window.global::<UserPageState>();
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
/// 形参 `window`：主窗口实例，用于同步 `UserFormState`。
fn reset_form_state(window: &AppWindow) {
    let form = window.global::<UserFormState>();
    form.set_visible(false);
    form.set_mode(FormMode::Add.index());
    form.set_title("".into());
    form.set_username("".into());
    form.set_password("".into());
    form.set_role_index(role_index(Role::Operator));
    form.set_enabled(true);
    form.set_remark("".into());
    form.set_view_mode(false);
    form.set_edit_allowed(true);
    form.set_username_error("".into());
    form.set_password_error("".into());
    form.set_errors(empty_errors());
    form.set_audit_created_by("".into());
    form.set_audit_created_at("".into());
    form.set_audit_updated_by("".into());
    form.set_audit_updated_at("".into());
}

/// 取得用户管理服务；配置服务尚未就绪时提示错误通知并返回 `None`。
///
/// 形参 `controller`：启动流控制器。
fn user_service(controller: &Rc<StartupController>) -> Option<Arc<UserService>> {
    let service = controller
        .context
        .config_services
        .get()
        .map(|services| Arc::clone(&services.user));
    if service.is_none() {
        controller.toast(ToastKind::Error, "配置服务尚未就绪");
    }
    service
}

/// 读取当前会话的登录用户主键与用户名；无会话时回落 0 与系统操作人。
///
/// 形参 `controller`：启动流控制器。
fn current_identity(controller: &StartupController) -> (i64, String) {
    let guard = controller.context.session.read().ok();
    session_identity(guard.as_deref().and_then(|session| session.as_ref()))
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

/// 把分页列表查询结果投递到当前用户管理页实例；令牌不匹配或页面已切换时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起查询时的请求令牌；
/// 形参 `result`：后台查询结果。
fn deliver_page_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<PageResult<User>, AppError>,
) {
    let _ = with_current_page(controller, move |page: &UserPage| {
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
fn with_table_page(controller: &Rc<StartupController>, f: impl FnOnce(&UserPage, &AppWindow)) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, move |page: &UserPage| f(page, &window));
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
    let _ = with_current_page(controller, |page: &UserPage| {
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
    let _ = with_current_page(controller, |page: &UserPage| {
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
    let _ = with_current_page(controller, |page: &UserPage| {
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
    let _ = with_current_page(controller, |page: &UserPage| {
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
/// 形参 `mode`：目标表单模式（查看/编辑）。
///
/// 已有表单打开或行操作在途时忽略重复触发，防止双击等快速操作叠加多层弹窗；
/// 结果回投前校验请求令牌，页面重建后旧结果不会误开弹窗。
fn open_row_action(controller: &Rc<StartupController>, row_id: i32, mode: FormMode) {
    let Some(id) = from_slint_id(row_id) else {
        return;
    };
    let Some(service) = user_service(controller) else {
        return;
    };
    let token = next_request_token();
    let accepted = with_current_page(controller, |page: &UserPage| {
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
            let deliver = with_current_page(controller, |page: &UserPage| {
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
                    let _ = with_current_page(controller, move |page: &UserPage| {
                        page.open_form(controller, mode, Some(source));
                    });
                }
                Ok(None) => {
                    warn!("按主键回查用户失败：id={id} 不存在");
                    controller.toast(ToastKind::Error, format!("用户不存在: id={id}"));
                    let _ = with_current_page(controller, |page: &UserPage| {
                        page.reload(controller);
                    });
                }
                Err(error) => notify_service_error(controller, "查询用户", &error),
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
    let prepared = with_current_page(controller, |page: &UserPage| page.prepare_submit(&window));
    let Some(Some((token, mode, id, submission))) = prepared else {
        return;
    };
    save_form(controller, token, mode, id, submission);
}

/// 在后台创建或更新用户；仅当会话令牌仍匹配时关闭表单，避免旧保存结果影响新会话。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的表单会话令牌；
/// 形参 `mode`：保存时的表单模式（新增走创建，编辑走更新）；
/// 形参 `id`：编辑目标用户主键；
/// 形参 `submission`：归一后的提交数据。
fn save_form(
    controller: &Rc<StartupController>,
    token: u64,
    mode: FormMode,
    id: i64,
    submission: UserSubmission,
) {
    let Some(service) = user_service(controller) else {
        let _ = with_current_page(controller, |page: &UserPage| {
            page.clear_submitting(token);
        });
        return;
    };
    let (current_user_id, actor) = current_identity(controller);
    // 成功通知使用裁剪后的用户名；提交数据归一后即与落库一致。
    let username = submission.username.clone();
    match mode {
        FormMode::Add => {
            let password = submission.password.clone().unwrap_or_default();
            controller.spawn_task(
                move || {
                    service.create_user(
                        &submission.username,
                        &password,
                        submission.role,
                        submission.remark.as_deref(),
                        &actor,
                    )
                },
                move |controller, result| {
                    finish_save(controller, token, result, created_text(&username));
                },
            );
        }
        FormMode::Edit => controller.spawn_task(
            move || {
                service.update_user(
                    id,
                    &submission.username,
                    submission.password.as_deref(),
                    submission.enabled,
                    submission.remark.as_deref(),
                    current_user_id,
                    &actor,
                )
            },
            move |controller, result| {
                finish_save(controller, token, result, updated_text(&username));
            },
        ),
        FormMode::View => {
            let _ = with_current_page(controller, |page: &UserPage| {
                page.clear_submitting(token);
            });
        }
    }
}

/// 处理保存结果：成功时按会话令牌关闭弹窗、提示成功并重载；失败时解除提交在途并提示错误。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起保存时的表单会话令牌；
/// 形参 `result`：服务保存结果；
/// 形参 `success_text`：成功通知文案。
fn finish_save(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<User, AppError>,
    success_text: String,
) {
    match result {
        Ok(_user) => {
            // 仅当仍是同一表单会话时关闭弹窗；会话已被取消或替换时保留新状态。
            let still_current =
                with_current_page(controller, |page: &UserPage| page.take_form_if_token(token))
                    == Some(true);
            if still_current {
                if let Some(window) = controller.window.upgrade() {
                    reset_form_state(&window);
                }
                close_form_layer_if_top(controller);
            }
            controller.toast(ToastKind::Success, success_text);
            let _ = with_current_page(controller, |page: &UserPage| {
                page.reload(controller);
            });
        }
        Err(error) => {
            let _ = with_current_page(controller, |page: &UserPage| {
                page.clear_submitting(token);
            });
            notify_service_error(controller, "保存用户", &error);
        }
    }
}

/// 查看态点击「编辑」：切换到编辑模式、隐藏审计并清空密码掩码，保留源主键走更新。
///
/// 形参 `controller`：启动流控制器。
fn edit_requested(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let switched = with_current_page(controller, |page: &UserPage| {
        let mut form = page.form.borrow_mut();
        let Some(session) = form.as_mut() else {
            return false;
        };
        if session.mode != FormMode::View {
            return false;
        }
        session.mode = FormMode::Edit;
        // 清空查看态密码掩码，编辑态留空表示不修改。
        session.draft.password.clear();
        true
    });
    if switched != Some(true) {
        return;
    }
    let global = window.global::<UserFormState>();
    global.set_mode(FormMode::Edit.index());
    global.set_title(dialog_title(FormMode::Edit).into());
    global.set_view_mode(false);
    global.set_password("".into());
    global.set_username_error("".into());
    global.set_password_error("".into());
    global.set_errors(empty_errors());
    global.set_audit_created_by("".into());
    global.set_audit_created_at("".into());
    global.set_audit_updated_by("".into());
    global.set_audit_updated_at("".into());
}

/// 关闭用户表单弹窗：清理页面会话、复位表单全局，并在栈顶仍为表单层时弹出。
///
/// 形参 `controller`：启动流控制器。
fn close_user_form(controller: &Rc<StartupController>) {
    let _ = with_current_page(controller, |page: &UserPage| page.clear_form());
    if let Some(window) = controller.window.upgrade() {
        reset_form_state(&window);
    }
    close_form_layer_if_top(controller);
}

/// 当弹窗栈顶层为用户表单层时弹出顶层弹窗。
///
/// 形参 `controller`：启动流控制器。
fn close_form_layer_if_top(controller: &Rc<StartupController>) {
    let is_top = controller
        .dialogs
        .borrow()
        .stack
        .top()
        .is_some_and(|layer| layer == DialogLayer::UserForm);
    if is_top {
        shell::close_top_dialog(controller);
    }
}

/// 供输入回调更新当前表单草稿字段并清除旧校验错误。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `apply`：修改草稿字段的闭包。
fn update_draft(controller: &Rc<StartupController>, apply: impl FnOnce(&mut UserForm)) {
    let updated = with_current_page(controller, move |page: &UserPage| {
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
        let form = window.global::<UserFormState>();
        form.set_username_error("".into());
        form.set_password_error("".into());
        form.set_errors(empty_errors());
    }
}

/// 弹出删除确认；确认后在后台批量删除并提示结果。
///
/// 形参 `controller`：启动流控制器。
fn request_delete(controller: &Rc<StartupController>) {
    let Some(ids) = with_current_page(controller, |page: &UserPage| {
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
            delete_users(controller, &ids, count);
        })),
    );
}

/// 执行批量删除：成功后清空选中、提示并重载；受保护用户被拒绝时提示服务错误且不删除。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `ids`：待删除的用户主键列表；
/// 形参 `count`：待删除数量（用于成功通知）。
fn delete_users(controller: &Rc<StartupController>, ids: &[i64], count: usize) {
    let Some(service) = user_service(controller) else {
        return;
    };
    let (current_user_id, _actor) = current_identity(controller);
    let ids = ids.to_vec();
    controller.spawn_task(
        move || service.delete_users(&ids, current_user_id),
        move |controller, result| match result {
            Ok(()) => {
                controller.toast(ToastKind::Success, deleted_text(count));
                let _ = with_current_page(controller, |page: &UserPage| {
                    page.table.borrow_mut().clear_selection();
                    if let Some(window) = controller.window.upgrade() {
                        page.sync_table(&window);
                    }
                    page.reload(controller);
                });
            }
            Err(error) => notify_service_error(controller, "删除用户", &error),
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
    use ol_core::model::{Role, User};
    use slint::Model;

    use super::{
        FormMode, PASSWORD_MASK, UserFieldErrors, UserForm, created_text, delete_confirm,
        deleted_text, dialog_title, field_errors, form_for, role_from_index, role_index,
        role_label, rows_from_items, session_identity, table_columns, table_row, to_entity,
        unmapped_errors, updated_text, validate,
    };
    use crate::dialog::{MessageSpec, MessageVariant};
    use crate::session::Session;
    use crate::table::{CellAlign, CellKind, PagedTableState};

    /// 构造含全部字段的用户源实体。
    fn sample_user() -> User {
        User {
            id: 7,
            username: "alice".to_owned(),
            password_hash: "hash".to_owned(),
            role: Role::Admin,
            enabled: false,
            login_time: Some("2026-12-20 10:00:00".to_owned()),
            created_at: "2026-12-19 09:00:00".to_owned(),
            updated_at: "2026-12-21 11:00:00".to_owned(),
            remark: Some("备注".to_owned()),
            created_by: "system".to_owned(),
            updated_by: "admin".to_owned(),
        }
    }

    /// 构造空白新增用户表单草稿（默认操作员且启用）。
    fn blank_user_form() -> UserForm {
        UserForm {
            id: 0,
            username: String::new(),
            password: String::new(),
            role: Role::Operator,
            enabled: true,
            remark: String::new(),
        }
    }

    #[test]
    fn should_prefill_user_form_for_each_mode() {
        let source = sample_user();

        let add = form_for(FormMode::Add, Some(&source));
        assert_eq!(add, blank_user_form());
        assert_eq!(add.id, 0);
        assert_eq!(add.role, Role::Operator);
        assert!(add.enabled);
        assert_eq!(add.password, "");
        assert_eq!(form_for(FormMode::Add, None), add);

        let edit = form_for(FormMode::Edit, Some(&source));
        assert_eq!(
            edit,
            UserForm {
                id: 7,
                username: "alice".to_owned(),
                password: String::new(),
                role: Role::Admin,
                enabled: false,
                remark: "备注".to_owned(),
            }
        );
        let view = form_for(FormMode::View, Some(&source));
        assert_eq!(
            view,
            UserForm {
                id: 7,
                username: "alice".to_owned(),
                password: PASSWORD_MASK.to_owned(),
                role: Role::Admin,
                enabled: false,
                remark: "备注".to_owned(),
            }
        );
        assert_eq!(PASSWORD_MASK, "********");

        // 源实体缺失回落空白表单；无备注预填为空串。
        assert_eq!(form_for(FormMode::Edit, None), blank_user_form());
        assert_eq!(form_for(FormMode::View, None), blank_user_form());
        let mut plain = source.clone();
        plain.remark = None;
        assert_eq!(form_for(FormMode::Edit, Some(&plain)).remark, "");
        assert_eq!(form_for(FormMode::View, Some(&plain)).remark, "");

        assert_eq!(dialog_title(FormMode::Add), "新增");
        assert_eq!(dialog_title(FormMode::Edit), "编辑");
        assert_eq!(dialog_title(FormMode::View), "查看");
        assert_eq!(FormMode::Add.index(), 0);
        assert_eq!(FormMode::Edit.index(), 1);
        assert_eq!(FormMode::View.index(), 2);

        // 角色下拉下标与角色互转：ADMIN 0、OPERATOR 1，非法下标回落 OPERATOR。
        assert_eq!(role_index(Role::Admin), 0);
        assert_eq!(role_index(Role::Operator), 1);
        assert_eq!(role_from_index(0), Role::Admin);
        assert_eq!(role_from_index(1), Role::Operator);
        assert_eq!(role_from_index(-1), Role::Operator);
        assert_eq!(role_from_index(9), Role::Operator);
    }

    #[test]
    fn should_validate_and_normalize_user_form_by_mode() {
        let mut form = blank_user_form();
        assert_eq!(
            validate(&form, FormMode::Add),
            Err(vec!["用户名不能为空".to_owned(), "密码不能为空".to_owned(),])
        );

        // 全角空格与制表符在 Java 空白语义下均视为空白。
        form.username = "\u{3000} ".to_owned();
        form.password = "\t".to_owned();
        assert_eq!(
            validate(&form, FormMode::Add),
            Err(vec!["用户名不能为空".to_owned(), "密码不能为空".to_owned(),])
        );

        // 仅用户名空白。
        form.username = " ".to_owned();
        form.password = "secret".to_owned();
        assert_eq!(
            validate(&form, FormMode::Add),
            Err(vec!["用户名不能为空".to_owned()])
        );

        // 仅密码空白：新增拦截；编辑合法。
        form.username = "alice".to_owned();
        form.password = "\u{3000}\t ".to_owned();
        assert_eq!(
            validate(&form, FormMode::Add),
            Err(vec!["密码不能为空".to_owned()])
        );
        assert_eq!(validate(&form, FormMode::Edit), Ok(()));

        form.password = String::new();
        assert_eq!(validate(&form, FormMode::Edit), Ok(()));
        form.username = "\u{3000}".to_owned();
        assert_eq!(
            validate(&form, FormMode::Edit),
            Err(vec!["用户名不能为空".to_owned()])
        );

        // NBSP 不属于 Java 空白。
        form.username = "\u{00A0}".to_owned();
        form.password = "\u{00A0}".to_owned();
        assert_eq!(validate(&form, FormMode::Add), Ok(()));

        // 新增提交：用户名与备注归一，密码保留原始输入不裁剪。
        form = UserForm {
            id: 0,
            username: "  alice  ".to_owned(),
            password: "  p@ss  ".to_owned(),
            role: Role::Admin,
            enabled: false,
            remark: " 备注 ".to_owned(),
        };
        assert_eq!(validate(&form, FormMode::Add), Ok(()));
        let submission = to_entity(&form, FormMode::Add);
        assert_eq!(submission.username, "alice");
        assert_eq!(submission.password.as_deref(), Some("  p@ss  "));
        assert_eq!(submission.role, Role::Admin);
        assert!(!submission.enabled);
        assert_eq!(submission.remark.as_deref(), Some("备注"));

        // 新增空白密码不进入提交，由校验拦截。
        form.password = "   ".to_owned();
        assert!(validate(&form, FormMode::Add).is_err());

        // 备注空白归一为 None。
        for empty in ["", "   ", "\t"] {
            form.remark = empty.to_owned();
            assert_eq!(to_entity(&form, FormMode::Add).remark, None);
        }

        // 编辑提交：空白密码归一为 None，非空白密码原样保留。
        let mut edit = UserForm {
            id: 7,
            username: "  alice ".to_owned(),
            password: String::new(),
            role: Role::Operator,
            enabled: true,
            remark: "   ".to_owned(),
        };
        let sub = to_entity(&edit, FormMode::Edit);
        assert_eq!(sub.username, "alice");
        assert_eq!(sub.password, None);
        assert_eq!(sub.remark, None);
        for blank in ["", "   ", "\t", "\u{3000}"] {
            edit.password = blank.to_owned();
            assert_eq!(to_entity(&edit, FormMode::Edit).password, None);
            assert_eq!(validate(&edit, FormMode::Edit), Ok(()));
        }
        edit.password = "  newpass  ".to_owned();
        let sub = to_entity(&edit, FormMode::Edit);
        assert_eq!(sub.password.as_deref(), Some("  newpass  "));
        assert_eq!(sub.role, Role::Operator);
        assert!(sub.enabled);
    }

    #[test]
    fn should_build_user_dialog_texts() {
        let delete = delete_confirm(3);
        assert_eq!(
            delete,
            MessageSpec::danger_confirm(
                "删除确认",
                "确定要删除选中的 3 个用户吗？",
                "删除",
                "此操作不可恢复",
            )
        );
        assert_eq!(delete.variant, MessageVariant::DangerConfirm);
        assert_eq!(delete.confirm_button_text(), "删除");
        assert_eq!(delete.cancel_button_text(), Some("取消"));
        assert_eq!(delete.banner_text().as_deref(), Some("此操作不可恢复"));
        assert_eq!(delete_confirm(1).message, "确定要删除选中的 1 个用户吗？");
        assert!(delete.message.ends_with('？'));

        assert_eq!(created_text("alice"), "用户 alice 创建成功");
        assert_eq!(updated_text("bob"), "用户 bob 更新成功");
        assert_eq!(deleted_text(3), "已删除 3 个用户");
        assert_eq!(deleted_text(1), "已删除 1 个用户");

        assert_eq!(role_label(Role::Admin), "ADMIN");
        assert_eq!(role_label(Role::Operator), "OPERATOR");
    }

    #[test]
    fn should_build_user_table_columns_and_rows() {
        let columns = table_columns();
        let titles: Vec<&str> = columns.iter().map(|column| column.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "用户名",
                "角色",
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
                "username",
                "role",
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
        assert_eq!(columns[0].align, CellAlign::Left.index());
        assert_eq!(columns[1].align, CellAlign::Center.index());
        assert_eq!(columns[2].align, CellAlign::Center.index());
        assert_eq!(columns[2].kind, CellKind::Enabled.index());
        assert_eq!(columns[5].kind, CellKind::DateTime.index());
        assert_eq!(columns[7].kind, CellKind::DateTime.index());

        let row = table_row(&sample_user(), true);
        assert_eq!(row.id, 7);
        assert!(row.selected);
        let cells: Vec<String> = row
            .cells
            .iter()
            .map(|cell| cell.text.as_str().to_owned())
            .collect();
        assert_eq!(
            cells,
            [
                "alice",
                "ADMIN",
                "已禁用",
                "备注",
                "system",
                "2026-12-19 09:00:00",
                "admin",
                "2026-12-21 11:00:00",
            ]
        );

        // 启用且无备注的操作员行展示「已启用」与空串；rows_from_items 按表格状态标记勾选。
        let mut operator = sample_user();
        operator.id = 9;
        operator.username = "bob".to_owned();
        operator.role = Role::Operator;
        operator.enabled = true;
        operator.remark = None;
        let items = vec![sample_user(), operator];
        let mut table = PagedTableState::new();
        table.apply_result(vec![7, 9], 2);
        table.toggle_row(9);
        let rows = rows_from_items(&items, &table);
        assert_eq!(rows.len(), 2);
        assert!(!rows[0].selected);
        assert!(rows[1].selected);
        assert_eq!(rows[1].id, 9);
        let second_cells: Vec<String> = rows[1]
            .cells
            .iter()
            .map(|cell| cell.text.as_str().to_owned())
            .collect();
        assert_eq!(second_cells[1], "OPERATOR");
        assert_eq!(second_cells[2], "已启用");
        assert_eq!(second_cells[3], "");
    }

    #[test]
    fn should_resolve_session_identity_with_system_fallback() {
        assert_eq!(session_identity(None), (0, "system".to_owned()));
        let session = Session {
            user: sample_user(),
        };
        assert_eq!(session_identity(Some(&session)), (7, "alice".to_owned()));
    }

    #[test]
    fn should_map_user_validation_errors_to_fields() {
        // 用户名与密码错误分别映射到字段级提示，汇总列表不再重复展示。
        let errors = vec!["用户名不能为空".to_owned(), "密码不能为空".to_owned()];
        assert_eq!(
            field_errors(&errors),
            UserFieldErrors {
                username: "用户名不能为空".to_owned(),
                password: "密码不能为空".to_owned(),
            }
        );
        assert!(unmapped_errors(&errors).is_empty());

        // 仅用户名错误：密码字段保持空提示。
        let errors = vec!["用户名不能为空".to_owned()];
        assert_eq!(
            field_errors(&errors),
            UserFieldErrors {
                username: "用户名不能为空".to_owned(),
                password: String::new(),
            }
        );
        assert!(unmapped_errors(&errors).is_empty());

        // 未知错误不映射字段，保留在汇总列表。
        let errors = vec!["用户名已存在".to_owned(), "密码不能为空".to_owned()];
        assert_eq!(
            field_errors(&errors),
            UserFieldErrors {
                username: String::new(),
                password: "密码不能为空".to_owned(),
            }
        );
        assert_eq!(unmapped_errors(&errors), vec!["用户名已存在".to_owned()]);
        assert_eq!(field_errors(&[]), UserFieldErrors::default());
    }

    #[test]
    fn should_use_source_pixel_widths_and_proportional_stretch() {
        let columns = table_columns();
        let min_widths: Vec<i32> = columns.iter().map(|column| column.min_width).collect();
        assert_eq!(min_widths, [85, 70, 90, 70, 110, 170, 110, 170]);
        // 源 TableUtils.redistributeColumns 按 minWidth 比例平铺剩余宽度，
        // 故伸展权重必须与像素下限同值，而不是等权 1。
        assert!(
            columns
                .iter()
                .all(|column| column.stretch == column.min_width)
        );
    }

    #[test]
    fn should_keep_user_page_and_form_visual_contract() {
        let page = include_str!("../../ui/pages/user.slint").replace("\r\n", "\n");
        for needle in [
            "PageContainer {",
            "ListToolbar {",
            "FeatherIcons.plus",
            "FeatherIcons.trash",
            "row-height: Theme.table-row-height",
            "striped: true",
        ] {
            assert!(page.contains(needle), "用户管理页缺少视觉契约：{needle}");
        }

        let form = include_str!("../../ui/dialogs/user_form_dialog.slint").replace("\r\n", "\n");
        for needle in [
            "FormRow {",
            "label: \"用户名\";",
            "label: \"密码\";",
            "label: UserFormState.mode == 0 ? \"角色\" : \"启用\";",
            "label: \"备注\";",
            "error-text: UserFormState.username-error",
            "error-text: UserFormState.password-error",
            "error: UserFormState.username-error != \"\"",
            "error: UserFormState.password-error != \"\"",
            "password: !root.view-mode",
        ] {
            assert!(
                form.contains(needle),
                "用户表单缺少字段级/FormRow 契约：{needle}"
            );
        }
        // 源表单为 130px 左标签栅格，不再使用“标签在上、控件在下”的纵向堆叠。
        assert!(
            !form.contains("text: \"用户名\";"),
            "用户名标签应改由 FormRow 承载"
        );
        assert!(
            form.matches("FormRow {").count() >= 8,
            "新增/编辑/查看字段行应全部使用 FormRow"
        );
    }
}
