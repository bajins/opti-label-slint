//! 页面模块：启动流页面（许可证激活、数据库初始化、登录与开发者信息页）、
//! 主界面业务页（供应商管理、供应商物料、目标字段、用户管理、数据库查询等）以及跨页面复用的 Excel 导入任务编排。
//!
//! [`StartupController`] 持有应用上下文与窗口弱引用，负责启动判定、页面路由以及
//! 登录会话写入。启动判定与数据库/服务装配在后台任务中完成，结果回到界面线程后由
//! [`StartupController::apply_startup_state`] 切换到目标页面，加载页在此之前保持显示。
//! 页面回调只通过控制器访问共享状态，避免各页重复持有上下文副本。

pub mod database_query;
pub mod db_setup;
pub mod developer;
pub mod factory;
pub mod field;
pub mod import_flow;
pub mod label_tpl;
pub mod license;
pub mod login;
pub mod ocr_log;
pub mod ocr_match;
pub mod printer_designer;
pub mod printer_query;
pub mod printer_tpl;
pub mod rulegen;
pub mod sup;
pub mod sup_mtrl;
pub mod system_config;
pub mod user;

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, NaiveDateTime, Utc};
use ol_core::audit;
use ol_core::error::AppError;
use ol_core::license_service::{Clock, LicenseValidator, SystemClock};
use ol_core::model::{Role, User};
use ol_core::perf;
use ol_ocr::events::OcrDoneEvent;
use slint::{ComponentHandle, Model, ModelRc, VecModel, Weak};

use crate::app::{AppState, AppWindow, AppWindowUi, ToastItem, ToastState, show_startup_error};
use crate::context::{self, AppContext};
use crate::countdown::{self, CountdownLevel, CountdownText};
use crate::dialog::DialogUiState;
use crate::image_preview::PreviewState;
use crate::nav::PageId;
use crate::session::Session;
use crate::shell::{self, ShellState};
use crate::slint_ids::toast_id_to_slint;
use crate::startup::{StartupGate, StartupState, decide_startup_state};
use crate::tasks::{PendingTasks, TaskHandler, deliver_task_outcome};
use crate::theme::ThemePreferences;
use crate::toast::{ToastKind, ToastQueue};

/// 许可证激活页编号。
pub const PAGE_LICENSE: i32 = 1;
/// 数据库初始化页编号。
pub const PAGE_DB_SETUP: i32 = 2;
/// 登录页编号。
pub const PAGE_LOGIN: i32 = 3;
/// 开发者验证页编号。
pub const PAGE_DEVELOPER: i32 = 4;

/// 数据库缺少启用管理员时数据库修复页的提示文本。
pub const ADMIN_REPAIR_MESSAGE: &str =
    "当前数据库没有启用状态的管理员账户，请配置管理员账户以完成恢复";

/// 按 id 增量同步通知行模型：保留未变化行实例与悬停态，移除失效行、更新内容变化行并追加新行。
///
/// 形参 `model`：Slint 现有通知行模型（`ToastState.items` 持有的 `VecModel`）；
/// 形参 `desired`：按插入顺序排列的目标通知快照。
fn reconcile_toast_model(model: &VecModel<ToastItem>, desired: &[ToastItem]) {
    let existing: Vec<ToastItem> = (0..model.row_count())
        .filter_map(|row| model.row_data(row))
        .collect();
    let mut keep = vec![false; existing.len()];
    let mut matched_desired = Vec::new();
    let mut desired_index = 0;
    for (row, item) in existing.iter().enumerate() {
        if desired_index < desired.len() && desired[desired_index].id == item.id {
            keep[row] = true;
            matched_desired.push(desired_index);
            desired_index += 1;
        }
    }
    // 倒序移除失效行，避免删除时下标漂移；保留行的相对顺序不变。
    for row in (0..existing.len()).rev() {
        if !keep[row] {
            model.remove(row);
        }
    }
    for (row, desired_index) in matched_desired.into_iter().enumerate() {
        let target = &desired[desired_index];
        let changed = model
            .row_data(row)
            .is_none_or(|current| current.kind != target.kind || current.message != target.message);
        if changed {
            model.set_row_data(row, target.clone());
        }
    }
    for item in &desired[desired_index..] {
        model.push(item.clone());
    }
}

/// 启动流控制器：封装上下文、窗口弱引用与页面间共享的临时状态。
pub struct StartupController {
    /// 应用运行期上下文。
    pub context: Arc<AppContext>,
    /// 主窗口弱引用。
    pub window: Weak<AppWindow>,
    /// 主窗口运行期状态，用于服务就绪后刷新关闭行为。
    pub app_state: Rc<AppState>,
    /// 主界面会话状态（当前角色、当前页面与页面缓存）。
    pub shell: RefCell<ShellState>,
    /// 导航分组展开状态，与当前角色的导航分组一一对应。
    pub nav_expanded: RefCell<Vec<bool>>,
    /// 当前主题偏好；主题弹窗修改后持久化并立即应用。
    pub preferences: RefCell<ThemePreferences>,
    /// 是否处于试用模式（登录页显示返回许可证页的箭头）。
    pub trial_mode: Cell<bool>,
    /// 登录页最近记录的鼠标按键，用于识别「右右左右」开发者入口手势。
    pub mouse_events: RefCell<Vec<(login::MouseButton, Instant)>>,
    /// 待回收结果的后台任务处理器表，按会话代际隔离。
    pub pending_tasks: RefCell<PendingTasks>,
    /// 登录认证是否仍在后台执行，用于忽略重复提交。
    pub login_busy: Cell<bool>,
    /// 登录请求令牌：每次进入登录页递增，用于丢弃旧认证结果。
    pub login_request: Cell<u64>,
    /// 启动任务在途闸门：拒绝启动判定/服务装配期间的重复点击，避免并发装配服务。
    pub startup_gate: Cell<StartupGate>,
    /// 全局通知队列，供界面通知展示与过期刷新共用。
    pub toast_queue: RefCell<ToastQueue>,
    /// 弹窗栈与消息弹窗挂起的确认回调。
    pub dialogs: RefCell<DialogUiState>,
    /// 图片预览的缩放与平移状态。
    pub preview_state: RefCell<PreviewState>,
}

impl StartupController {
    /// 创建启动流控制器。
    ///
    /// 形参 `ui`：主窗口封装，用于取得窗口弱引用与运行期状态；
    /// 形参 `context`：应用运行期上下文；
    /// 形参 `preferences`：启动时读取的主题偏好。
    pub fn new(
        ui: &AppWindowUi,
        context: Arc<AppContext>,
        preferences: ThemePreferences,
    ) -> Rc<Self> {
        let initial_generation = context.session_epoch.current();
        Rc::new(Self {
            context,
            window: ui.window().as_weak(),
            app_state: ui.shared_state(),
            // 登录前没有会话，先以权限最低的角色占位。
            shell: RefCell::new(ShellState::for_role(Role::Operator)),
            nav_expanded: RefCell::new(Vec::new()),
            preferences: RefCell::new(preferences),
            trial_mode: Cell::new(false),
            mouse_events: RefCell::new(Vec::new()),
            pending_tasks: RefCell::new(PendingTasks::new(initial_generation)),
            login_busy: Cell::new(false),
            login_request: Cell::new(0),
            startup_gate: Cell::new(StartupGate::default()),
            toast_queue: RefCell::new(ToastQueue::new()),
            dialogs: RefCell::new(DialogUiState::new()),
            preview_state: RefCell::new(PreviewState::new()),
        })
    }

    /// 绑定全部启动页面与主界面壳的界面回调。
    pub fn wire(self: &Rc<Self>) {
        // 根轮询独立于页面：登录页、数据库配置页与主界面壳期间都能回收后台任务。
        if let Some(window) = self.window.upgrade() {
            let controller = Rc::clone(self);
            window.on_app_poll_tasks(move || controller.poll_tasks());
            let controller = Rc::clone(self);
            window.on_startup_countdown_tick(move || refresh_startup_countdown(&controller));
        }
        license::bind(self);
        db_setup::bind(self);
        login::bind(self);
        developer::bind(self);
        shell::bind(self);
        shell::bind_dialogs(self);
    }

    /// 投递后台启动判定任务并立即返回；加载页保持显示，结果回到界面线程后由
    /// [`Self::apply_startup_state`] 切换到目标页面。
    ///
    /// 已有启动任务在途时静默忽略：重复装配会各起一个 OCR HTTP 服务，而
    /// `OnceLock` 只保留其中一个实例，另一实例的监控绑定将被丢弃。
    pub fn start(self: &Rc<Self>) {
        if !self.begin_startup() {
            return;
        }
        let context = Arc::clone(&self.context);
        self.spawn_task(
            move || prepare_startup(&context),
            |controller, result| controller.apply_startup_state(result),
        );
    }

    /// 授权激活成功或进入试用后继续启动：后台完成判定与服务装配，结果回到界面线程后落点。
    ///
    /// 形参 `trial`：本次是否通过试用进入（决定登录页是否显示返回箭头）。
    ///
    /// 启动任务在途时静默忽略第二次点击（例如试用与导入授权文件连点），避免并发装配；
    /// 被忽略的请求不改变试用标记，`trial_mode` 始终反映实际执行的那次请求。
    pub fn continue_after_license(self: &Rc<Self>, trial: bool) {
        if !self.begin_startup() {
            return;
        }
        self.trial_mode.set(trial);
        let context = Arc::clone(&self.context);
        self.spawn_task(
            move || prepare_startup_after_license(&context),
            |controller, result| controller.apply_startup_state(result),
        );
    }

    /// 尝试占用启动闸门；已有启动任务在途时返回 `false`。
    fn begin_startup(&self) -> bool {
        let mut gate = self.startup_gate.get();
        if !gate.try_begin() {
            return false;
        }
        self.startup_gate.set(gate);
        true
    }

    /// 释放启动闸门；启动任务完成（无论成功或失败）后调用。
    fn end_startup(&self) {
        let mut gate = self.startup_gate.get();
        gate.finish();
        self.startup_gate.set(gate);
    }

    /// 应用后台启动判定的结果：在界面线程释放启动闸门并切换到目标页面。
    ///
    /// 形参 `result`：后台启动任务返回的目标状态或错误。
    ///
    /// 失败时进入启动错误页：页面提供「重试」「打开日志目录」「退出」，重试由进程重启
    /// 完成，避免在同一进程内二次装配服务。
    pub fn apply_startup_state(self: &Rc<Self>, result: Result<StartupState, AppError>) {
        let _perf = perf::scope("startup.apply_state");
        // 先释放闸门：随后的页面回调（重试/导入授权）必须能再次发起启动任务。
        self.end_startup();
        match result {
            Ok(StartupState::LicenseActivation) => {
                license::show(self);
                perf::mark("page_license_shown");
            }
            Ok(StartupState::DatabaseSetup) => {
                db_setup::show(self);
                perf::mark("page_db_setup_shown");
            }
            Ok(StartupState::AdminRepair { db_name }) => {
                db_setup::show_repair(self, ADMIN_REPAIR_MESSAGE, &db_name);
                perf::mark("page_db_repair_shown");
            }
            Ok(StartupState::Login) => {
                // 服务已在后台装配完成，这里只把持久化的关闭行为读入内存。
                self.app_state.refresh_close_action();
                login::show(self);
                perf::mark("page_login_shown");
            }
            Err(error) => {
                if let Some(window) = self.window.upgrade() {
                    show_startup_error(&window, "启动失败", &startup_failure_text(&error), true);
                    perf::mark("page_startup_error_shown");
                }
            }
        }
    }

    /// 数据库初始化完成后准备连接池与服务，并补写首装时间与启动时间。
    ///
    /// 返回错误表示数据库可打开但服务初始化失败，由调用方决定提示方式。
    ///
    /// 启动判定改为后台任务后，生产路径与数据库初始化页都直接调用 [`prepare_services`]；
    /// 本方法当前没有调用方，仅保留与后台启动等价的同步装配入口。
    #[expect(
        dead_code,
        reason = "启动任务与数据库初始化页直接调用 prepare_services，当前无调用方"
    )]
    pub fn activate_services_after_database(&self) -> Result<(), AppError> {
        prepare_services(&self.context)?;
        // 服务就绪后把持久化的关闭行为读入内存。
        self.app_state.refresh_close_action();
        Ok(())
    }

    /// 登录成功后写入会话、构建主界面会话状态并进入主界面壳。
    ///
    /// 形参 `user`：已通过认证的用户。
    pub fn login_succeeded(self: &Rc<Self>, user: User) {
        // 新会话开始前清空启动阶段遗留的处理器：旧任务结果即使晚到也无处理器可执行。
        self.pending_tasks
            .borrow_mut()
            .reset(self.context.session_epoch.current());
        if let Ok(mut session) = self.context.session.write() {
            *session = Some(Session { user: user.clone() });
        }
        shell::enter(self, &user);
        // 进入主界面会先清理旧会话状态（含审计人与 OCR 审计人），故在清理完成后再登记当前用户。
        audit::set_current_actor(&user.username);
        // OCR 服务在登录前装配并常驻：审计人经共享状态在每次日志落库时读取。
        // 锁中毒时保持原值；OCR 提供者读取失败同样回退系统操作人。
        if let Ok(mut actor) = self.context.ocr_actor.write() {
            *actor = user.username.clone();
        }
    }

    /// 返回当前会话的审计人用户名：存在登录会话时取用户名，否则回落为 `"system"`。
    ///
    /// 后台任务在界面线程调用本方法捕获发起时的审计人，再经 `audit::with_actor` 带入工作线程。
    pub(crate) fn audit_actor(&self) -> String {
        self.context
            .session
            .read()
            .ok()
            .and_then(|session| {
                session
                    .as_ref()
                    .map(|session| session.user.username.clone())
            })
            .unwrap_or_else(|| "system".to_owned())
    }

    /// 提交后台任务，并在界面线程轮询时把结果回调给 `on_done`。
    ///
    /// 形参 `self`：启动流控制器共享句柄；
    /// 形参 `job`：在后台阻塞线程池执行的闭包，返回 `Result<T, AppError>`；
    /// 形参 `on_done`：结果回到界面线程后的处理回调，仅在控制器仍存活时调用。
    ///
    /// 处理器只捕获控制器弱引用，避免控制器与处理器表互相持有形成引用环。
    pub fn spawn_task<T, F>(
        self: &Rc<Self>,
        job: F,
        on_done: impl FnOnce(&Rc<StartupController>, Result<T, AppError>) + 'static,
    ) where
        T: Send + 'static,
        F: FnOnce() -> Result<T, AppError> + Send + 'static,
    {
        let request_id = self.context.tasks.allocate_request_id();
        let session_generation = self.context.session_epoch.current();
        let weak_controller = Rc::downgrade(self);
        let handler: TaskHandler = Box::new(move |outcome| {
            if let Some(controller) = weak_controller.upgrade() {
                deliver_task_outcome::<T>(outcome, |result| on_done(&controller, result));
            }
        });
        self.pending_tasks
            .borrow_mut()
            .register(request_id, session_generation, handler);
        self.context
            .tasks
            .spawn_blocking(request_id, session_generation, job);
    }

    /// 回收已完成的后台任务并在释放处理器表借用后逐个执行回调。
    ///
    /// 形参 `self`：启动流控制器共享句柄。
    ///
    /// 代际不一致或未知请求编号的结果被静默丢弃；先收集再执行保证回调内可再次
    /// 提交任务或推进会话代际而不会触发 `RefCell` 重复借用。
    pub fn poll_tasks(self: &Rc<Self>) {
        // 原生窗口层按真实释放时刻捕获鼠标点击；仅登录页参与开发者隐藏手势。
        login::drain_native_mouse_clicks(self);
        let results = self.context.tasks.drain_completed();
        let pending: Vec<(TaskHandler, Box<dyn Any + Send>)> = {
            let mut pending_tasks = self.pending_tasks.borrow_mut();
            results
                .into_iter()
                .filter_map(|result| {
                    let handler = pending_tasks.take_handler(&result)?;
                    Some((handler, result.outcome))
                })
                .collect()
        };
        // 借用已释放：回调中允许再次调用 spawn_task 或 reset_session_epoch。
        for (handler, outcome) in pending {
            handler(outcome);
        }
        // 根轮询顺带清理到期的界面通知并同步通知宿主。
        let expired = self.toast_queue.borrow_mut().expire(Instant::now());
        if expired {
            self.refresh_toasts();
        }
        // OCR 完成事件交给识别中心缓存页消费；页面尚未创建时保留在服务队列，
        // 避免登录前或页面未激活时静默丢弃事件。
        let _ =
            shell::with_cached_page(self, PageId::OcrMatch, |page: &ocr_match::OcrMatchPage| {
                let events = self.drain_ocr_events();
                if !events.is_empty() {
                    page.handle_ocr_events(events);
                }
            });
    }

    /// 取出全部已桥接到界面线程的 OCR 完成事件，保持投递顺序。
    ///
    /// OCR 服务尚未装配时返回空列表；根轮询把事件分发给识别中心缓存页，
    /// 未消费事件由服务队列按容量丢弃最旧条目。
    pub fn drain_ocr_events(&self) -> Vec<OcrDoneEvent> {
        self.context
            .ocr_services
            .get()
            .map(|services| services.drain_ui_events())
            .unwrap_or_default()
    }

    /// 推入一条界面通知并刷新通知宿主。
    ///
    /// 形参 `kind`：通知类型；
    /// 形参 `message`：通知文案。
    pub fn toast(&self, kind: ToastKind, message: impl Into<String>) {
        self.toast_queue
            .borrow_mut()
            .push(Instant::now(), kind, message);
        self.refresh_toasts();
    }

    /// 清空通知队列并同步通知宿主，供会话切换/结束时清理旧会话通知。
    pub(crate) fn clear_toasts(&self) {
        *self.toast_queue.borrow_mut() = ToastQueue::new();
        self.refresh_toasts();
    }

    /// 把通知队列快照同步到 Slint 的 `ToastState.items`。
    ///
    /// 优先在既有 `VecModel` 上按 id 增量更新，保留未变化行的组件实例与悬停态，
    /// 避免重建模型丢失悬停暂停导致通知倒计时卡住；模型不可增量更新时退化为整体替换。
    pub(crate) fn refresh_toasts(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let items: Vec<ToastItem> = self
            .toast_queue
            .borrow()
            .items()
            .into_iter()
            .map(|item| ToastItem {
                id: toast_id_to_slint(item.id),
                kind: item.kind.index(),
                message: item.message.into(),
            })
            .collect();
        let global = window.global::<ToastState>();
        let existing = global.get_items();
        if let Some(model) = existing.as_any().downcast_ref::<VecModel<ToastItem>>() {
            reconcile_toast_model(model, &items);
        } else {
            global.set_items(ModelRc::new(VecModel::from(items)));
        }
    }

    /// 推进会话代际并清空待处理任务处理器，使旧会话的在途结果全部失效。
    pub fn reset_session_epoch(&self) -> u64 {
        let new_generation = self.context.session_epoch.bump();
        self.pending_tasks.borrow_mut().reset(new_generation);
        new_generation
    }
}

/// 启动期倒计时刷新结果：标题栏倒计时与到期守卫动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StartupCountdownView {
    /// 是否执行到期守卫（仅登录页且授权/试用已到期）。
    pub enforce_expiry: bool,
    /// 标题栏倒计时；`None` 表示隐藏。
    pub countdown: Option<CountdownText>,
}

/// 计算启动期倒计时展示与到期守卫动作。
///
/// 形参 `now_local`：当前本地时间；
/// 形参 `now_utc`：当前 UTC 时间；
/// 形参 `page`：当前页面编号；
/// 形参 `license`：授权校验器。
///
/// 登录页是启动流末页：到期时触发守卫回到许可证页；许可证页本身是守卫落点，不重复
/// 触发（`license::show` 末尾的倒计时刷新会再次调用本函数，必须避免递归）。
pub(crate) fn startup_countdown_view(
    now_local: NaiveDateTime,
    now_utc: DateTime<Utc>,
    page: i32,
    license: &LicenseValidator,
) -> StartupCountdownView {
    if page == PAGE_LOGIN && countdown::is_expired(now_local, now_utc, license) {
        return StartupCountdownView {
            enforce_expiry: true,
            countdown: None,
        };
    }
    // 源仅在试用有效或正式授权临近过期时显示标题栏倒计时；试用已过期/无授权时
    // 不显示「试用已过期」倒计时（许可证页状态文案由页面自身展示）。
    if !license.is_valid() && !license.is_trial_active() {
        return StartupCountdownView {
            enforce_expiry: false,
            countdown: None,
        };
    }
    StartupCountdownView {
        enforce_expiry: false,
        countdown: countdown::header_countdown(now_local, now_utc, license),
    }
}

/// 启动期到期守卫：失效授权缓存、停止已启动的文件夹监控并回到许可证激活页。
///
/// 形参 `controller`：启动流控制器。
pub(crate) fn enforce_startup_expiry(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let view = startup_countdown_view(
        SystemClock.now_local(),
        SystemClock.now_utc(),
        window.get_page(),
        &controller.context.license,
    );
    if !view.enforce_expiry {
        return;
    }
    expire_license(&controller.context);
    license::show(controller);
}

/// 失效授权缓存并停止启动期已启动的文件夹监控；守卫可能每秒触发，操作保持幂等。
///
/// 形参 `context`：应用运行期上下文。
fn expire_license(context: &AppContext) {
    context.license.invalidate_cache();
    if context.watch_port.is_watching() {
        context.watch_port.stop_async();
    }
}

/// 刷新启动期标题栏倒计时文案、颜色级别与可见性，并在登录页到期时执行守卫。
///
/// 由启动期每秒定时器、许可证页与登录页在写入自身状态文案后调用，避免
/// `header_countdown` 内部的试用状态判定早于页面文案计算执行。许可证页可见期间
/// 同时刷新状态文案与试用按钮（F2：到期后按钮立即禁用）。
///
/// 形参 `controller`：启动流控制器，提供窗口弱引用与授权校验器。
pub(crate) fn refresh_startup_countdown(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let page = window.get_page();
    if page == PAGE_LICENSE {
        license::refresh_state(controller);
    }
    let view = startup_countdown_view(
        SystemClock.now_local(),
        SystemClock.now_utc(),
        page,
        &controller.context.license,
    );
    if view.enforce_expiry {
        enforce_startup_expiry(controller);
        return;
    }
    match view.countdown {
        Some(countdown) => {
            window.set_startup_countdown_text(countdown.text.into());
            window.set_startup_countdown_level(countdown.level.index());
            window.set_startup_countdown_visible(true);
        }
        None => {
            window.set_startup_countdown_level(CountdownLevel::None.index());
            window.set_startup_countdown_visible(false);
        }
    }
}

/// 构造启动失败的错误正文；标题与正文文案与规格逐字一致。
///
/// 形参 `error`：后台启动任务返回的错误。
fn startup_failure_text(error: &AppError) -> String {
    format!("启动过程中发生异常，请重试或联系技术支持。\n{error}")
}

/// 后台启动判定：冷启动时重新校验授权，再依次检查数据库、启用管理员与服务装配。
///
/// 形参 `context`：应用运行期上下文。
pub fn prepare_startup(context: &AppContext) -> Result<StartupState, AppError> {
    prepare_startup_inner(context, false)
}

/// 授权激活成功或进入试用后的后台启动判定：授权门槛已由调用方确认，不再校验授权文件。
///
/// 形参 `context`：应用运行期上下文。
fn prepare_startup_after_license(context: &AppContext) -> Result<StartupState, AppError> {
    prepare_startup_inner(context, true)
}

/// 后台启动判定的公共流程：授权 → 数据库就绪 → 启用管理员；仅登录分支装配服务。
///
/// 形参 `context`：应用运行期上下文；
/// 形参 `license_gate_passed`：调用方是否已确认授权门槛（激活成功或试用中）。为真时
/// 跳过授权文件校验：试用用户没有授权文件，重新校验会把其判定回许可证激活页。
///
/// 数据库配置页与管理员修复页提交后都会重写 `.dbpass`：提前装配服务会让登录仍连接
/// 旧库，因此只有登录分支执行 [`prepare_services`]。
fn prepare_startup_inner(
    context: &AppContext,
    license_gate_passed: bool,
) -> Result<StartupState, AppError> {
    let _perf = perf::scope("startup.prepare");
    let license_valid = license_gate_passed || context.license.is_valid();
    if !license_valid {
        return Ok(StartupState::LicenseActivation);
    }
    let Some(started) = context::open_startup_database(context)? else {
        return Ok(StartupState::DatabaseSetup);
    };
    let state = decide_startup_state(license_valid, true, started.has_admin, &started.db_name);
    if state == StartupState::Login {
        prepare_services_inner(context, Some(started.pool))?;
    }
    Ok(state)
}

/// 数据库可用后准备连接池与服务，并补写首装时间与本次启动时间。
///
/// 形参 `context`：应用运行期上下文。
pub fn prepare_services(context: &AppContext) -> Result<(), AppError> {
    prepare_services_inner(context, None)
}

/// 以可选预打开连接池准备服务并补写首装与启动时间。
///
/// 形参 `context`：应用运行期上下文；
/// 形参 `preopened`：启动期已打开的连接池，`None` 表示由装配函数自行打开。
fn prepare_services_inner(
    context: &AppContext,
    preopened: Option<ol_core::db::DbPool>,
) -> Result<(), AppError> {
    let _perf = perf::scope("startup.prepare_services");
    context::ensure_services_with_pool(context, preopened)?;
    {
        let _perf = perf::scope("startup.sync_first_install");
        context.license.sync_first_install_to_db();
        context.license.record_boot_time();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
    use ol_core::config;
    use ol_core::dbpass::DbPassStore;
    use ol_core::error::AppError;
    use ol_core::license_service::{Clock, LicenseValidator, TrialStore};

    use super::db_setup::{DbSetupForm, initialize_database};
    use super::{
        PAGE_LICENSE, PAGE_LOGIN, expire_license, prepare_services, prepare_startup,
        prepare_startup_after_license, reconcile_toast_model, startup_countdown_view,
        startup_failure_text,
    };
    use crate::context::{build_context, build_context_with_ports};
    use crate::countdown::CountdownLevel;
    use crate::ports::{EmptyPrinterLister, FolderWatchPort};
    use crate::startup::StartupState;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-app-pages-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；连接池后台线程可能短暂持有文件句柄，故重试。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 构造合法的数据库初始化表单输入。
    fn sample_form() -> DbSetupForm {
        DbSetupForm {
            db_name: "optilabel".to_owned(),
            db_user: "sa".to_owned(),
            db_password: "db-pass".to_owned(),
            confirm_db_password: "db-pass".to_owned(),
            file_password: "file-pass".to_owned(),
            confirm_file_password: "file-pass".to_owned(),
            admin_username: "admin".to_owned(),
            admin_password: "admin-pass".to_owned(),
            confirm_admin_password: "admin-pass".to_owned(),
        }
    }

    #[test]
    fn should_prepare_services_after_database_initialization() {
        let dir = temp_dir();
        // 测试使用内核分配端口，避免监听固定 8080 与并行测试或本机进程冲突。
        let mut config = config::defaults();
        config.server.port = 0;
        let context = build_context(config, dir.clone(), "test-fp".to_owned()).unwrap();
        let form = sample_form();
        initialize_database(&context.data_dir, &form).unwrap();

        assert!(context.auth.get().is_none());
        assert!(context.config_services.get().is_none());
        prepare_services(&context).unwrap();
        assert!(context.auth.get().is_some());
        assert!(context.db_pool.get().is_some());
        assert!(context.system_config.get().is_some());
        assert!(context.config_services.get().is_some());
        // OCR 服务与监控端口在同一次装配中填充：引擎池构造不加载模型。
        assert!(context.ocr_services.get().is_some());
        let ocr = context.ocr_services.get().expect("OCR 服务应已装配");
        assert!(ocr.is_server_running());
        let bound_port = ocr
            .server
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|handle| handle.addr.port()));
        assert!(
            bound_port.is_some_and(|port| port != 0),
            "端口 0 应由内核分配实际端口：{bound_port:?}"
        );
        // 可替换监控句柄已绑定真实服务：启动/停止即时生效。
        assert!(!context.watch.is_watching());
        context.watch.start(&dir).expect("监控应可启动");
        assert!(context.watch.is_watching());
        context.watch.stop();
        assert!(!context.watch.is_watching());
        // 首装时间与启动时间已从 `.dbpass` 同步到系统配置。
        let system_config = context.system_config.get().unwrap();
        assert!(system_config.get("first_install_date").is_some());
        assert!(system_config.get("last_boot_time").is_some());

        // 幂等：再次调用保持就绪且不报错。
        prepare_services(&context).unwrap();
        assert!(context.auth.get().is_some());
        assert!(context.config_services.get().is_some());

        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_resolve_startup_state_without_rechecking_license_after_gate() {
        let dir = temp_dir();
        let mut config = config::defaults();
        config.server.port = 0;
        let context = build_context(config, dir.clone(), "test-fp".to_owned()).unwrap();
        initialize_database(&context.data_dir, &sample_form()).unwrap();

        // 冷启动没有授权文件：先回到许可证激活页，不打开数据库也不装配服务。
        assert_eq!(
            prepare_startup(&context).unwrap(),
            StartupState::LicenseActivation
        );
        assert!(context.auth.get().is_none());

        // 激活成功或进入试用后继续启动：授权门槛已通过，不再校验授权文件；
        // 数据库就绪且存在启用管理员时装配服务并进入登录页。
        assert_eq!(
            prepare_startup_after_license(&context).unwrap(),
            StartupState::Login
        );
        assert!(context.auth.get().is_some());
        assert!(context.config_services.get().is_some());

        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_treat_corrupt_database_as_not_ready_without_wiring_services() {
        let dir = temp_dir();
        let mut config = config::defaults();
        config.server.port = 0;
        let context = build_context(config, dir.clone(), "test-fp".to_owned()).unwrap();
        initialize_database(&context.data_dir, &sample_form()).unwrap();
        // 损坏数据库文件（非 SQLCipher 头）：启动判定应回到数据库配置页而非启动错误页。
        fs::write(dir.join("optilabel.db"), vec![b'x'; 256]).unwrap();
        assert_eq!(
            prepare_startup_after_license(&context).unwrap(),
            StartupState::DatabaseSetup
        );
        assert!(context.auth.get().is_none());
        assert!(context.config_services.get().is_none());

        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_build_startup_failure_text_with_spec_wording() {
        assert_eq!(
            startup_failure_text(&AppError::internal("迁移失败")),
            "启动过程中发生异常，请重试或联系技术支持。\n迁移失败"
        );
    }

    #[test]
    fn should_reconcile_toast_model_in_place_preserving_existing_rows() {
        use slint::{Model, VecModel};

        use crate::app::ToastItem;

        /// 构造指定编号、类型与文案的通知行。
        fn row(id: i32, kind: i32, message: &str) -> ToastItem {
            ToastItem {
                id,
                kind,
                message: message.into(),
            }
        }

        let model: VecModel<ToastItem> =
            VecModel::from(vec![row(1, 1, "一"), row(2, 2, "二"), row(3, 3, "三")]);
        // 中间行到期移除、新通知追加：保留行按 id 对齐并压缩，末尾追加新行。
        reconcile_toast_model(&model, &[row(1, 1, "一"), row(3, 3, "三"), row(4, 1, "四")]);
        let rows: Vec<ToastItem> = (0..model.row_count())
            .filter_map(|index| model.row_data(index))
            .collect();
        let ids: Vec<i32> = rows.iter().map(|item| item.id).collect();
        assert_eq!(ids, vec![1, 3, 4]);
        assert_eq!(rows[2].message, "四");

        // 同 id 内容变化时就地更新该行。
        reconcile_toast_model(
            &model,
            &[row(1, 1, "一"), row(3, 2, "三改"), row(4, 1, "四")],
        );
        assert_eq!(
            model
                .row_data(1)
                .map(|item| (item.kind, item.message.to_string())),
            Some((2, "三改".to_owned()))
        );

        // 清空后仅追加。
        reconcile_toast_model(&model, &[]);
        assert_eq!(model.row_count(), 0);
        reconcile_toast_model(&model, &[row(9, 3, "九")]);
        assert_eq!(
            model
                .row_data(0)
                .map(|item| (item.id, item.message.to_string())),
            Some((9, "九".to_owned()))
        );
    }

    /// 构造本地日期时间。
    fn dt(year: i32, month: u32, day: u32, hour: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|date| date.and_hms_opt(hour, 0, 0))
            .expect("测试日期字面量应合法")
    }

    /// 固定时钟：本地与 UTC 使用同一时刻。
    struct FakeClock {
        /// 当前时间。
        now: NaiveDateTime,
    }

    impl Clock for FakeClock {
        /// 返回固定本地时间。
        fn now_local(&self) -> NaiveDateTime {
            self.now
        }

        /// 返回把固定时间视为 UTC 的时刻。
        fn now_utc(&self) -> DateTime<Utc> {
            Utc.from_utc_datetime(&self.now)
        }
    }

    /// 内存版试用记录存储。
    #[derive(Default)]
    struct MemoryTrialStore {
        /// 键值集合。
        values: Mutex<HashMap<String, String>>,
    }

    impl TrialStore for MemoryTrialStore {
        /// 读取指定键。
        fn get(&self, key: &str) -> Option<String> {
            self.values.lock().unwrap().get(key).cloned()
        }

        /// 写入指定键。
        fn set(&self, key: &str, value: &str) {
            self.values
                .lock()
                .unwrap()
                .insert(key.to_owned(), value.to_owned());
        }
    }

    /// 构造首装时间为 `age_days` 天前的校验器。
    ///
    /// 形参 `dir`：测试目录；
    /// 形参 `now`：当前时间；
    /// 形参 `age_days`：首装距今天数。
    fn trial_validator(dir: &Path, now: NaiveDateTime, age_days: i64) -> LicenseValidator {
        let store = Arc::new(MemoryTrialStore::default());
        store.set(
            "first_install_date",
            &(now - Duration::days(age_days))
                .format("%Y-%m-%dT%H:%M:%S")
                .to_string(),
        );
        LicenseValidator::new_with_pubkey(
            dir.join("license.lic"),
            DbPassStore::new(dir.join(".dbpass")),
            store,
            Arc::new(FakeClock { now }),
            "unused-test-pubkey".to_owned(),
        )
    }

    #[test]
    fn should_enforce_startup_expiry_only_on_login_page() {
        let now = dt(2026, 12, 21, 10);
        let now_utc = Utc.from_utc_datetime(&now);

        let expired_dir = temp_dir();
        let expired = trial_validator(&expired_dir, now, 31);
        let login = startup_countdown_view(now, now_utc, PAGE_LOGIN, &expired);
        assert!(login.enforce_expiry, "登录页试用到期必须触发守卫");
        assert_eq!(login.countdown, None);

        // 许可证页是守卫落点：不重复触发，避免 show 内刷新递归；到期试用不显示标题栏倒计时。
        let license_page = startup_countdown_view(now, now_utc, PAGE_LICENSE, &expired);
        assert!(!license_page.enforce_expiry);
        assert_eq!(license_page.countdown, None);

        let active_dir = temp_dir();
        let active = trial_validator(&active_dir, now, 1);
        let active_view = startup_countdown_view(now, now_utc, PAGE_LOGIN, &active);
        assert!(!active_view.enforce_expiry);
        assert_eq!(
            active_view.countdown.map(|countdown| countdown.level),
            Some(CountdownLevel::Warning)
        );

        remove_temp_dir(&expired_dir);
        remove_temp_dir(&active_dir);
    }

    /// 记录启动/停止调用的文件夹监控端口。
    #[derive(Default)]
    struct RecordingWatch {
        /// 当前是否处于监控状态。
        watching: AtomicBool,
        /// 停止调用次数。
        stops: AtomicUsize,
    }

    impl FolderWatchPort for RecordingWatch {
        /// 返回当前监控状态。
        fn is_watching(&self) -> bool {
            self.watching.load(Ordering::SeqCst)
        }

        /// 标记进入监控状态。
        fn start(&self, _dir: &Path) -> Result<(), AppError> {
            self.watching.store(true, Ordering::SeqCst);
            Ok(())
        }

        /// 标记停止并计数。
        fn stop(&self) {
            self.watching.store(false, Ordering::SeqCst);
            self.stops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn should_stop_watch_only_when_started_when_license_expires() {
        let dir = temp_dir();
        let watch = Arc::new(RecordingWatch::default());
        let context = build_context_with_ports(
            config::defaults(),
            dir.clone(),
            "test-fp".to_owned(),
            watch.clone(),
            Arc::new(EmptyPrinterLister),
        )
        .unwrap();

        // 未启动监控：到期守卫不得无谓调用停止。
        expire_license(&context);
        assert_eq!(watch.stops.load(Ordering::SeqCst), 0);

        watch.start(Path::new("unused")).unwrap();
        expire_license(&context);
        assert_eq!(watch.stops.load(Ordering::SeqCst), 1);
        assert!(!watch.is_watching(), "到期守卫后监控必须停止");

        drop(context);
        remove_temp_dir(&dir);
    }
}
