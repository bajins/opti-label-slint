//! 主界面会话状态：当前角色、当前页面与页面缓存，以及登出时的统一清理。
//!
//! 会话域在每次登录成功后重建；登出或授权到期时清空当前会话、页面缓存与编辑态，
//! 下一次登录按新角色重新构建导航树。

use std::env::{current_dir, var_os};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use image::{ImageFormat, RgbaImage};
use ol_core::audit;
use ol_core::error::AppError;
use ol_core::javacompat::str::java_trim;
use ol_core::license_service::{Clock, SystemClock};
use ol_core::model::{CloseAction, Role, SYSTEM_ACTOR, User};
use ol_core::perf;
use ol_ocr::watch::{AutoStartOutcome, WATCH_AUTO_START_TITLE};
use open::that as open_url;
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use tracing::{error, info, warn};

use crate::about::build_about_info;
use crate::app::{
    AboutData, AppWindow, DialogState, MessageData, NavRow, PAGE_PLACEHOLDER, SearchResult,
    ToastState, show_main_window,
};
use crate::context::AppContext;
use crate::countdown::{self, CountdownLevel, header_countdown};
use crate::dialog::{
    CloseTopOutcome, DialogConfirmCallback, DialogLayer, DialogUiState, MessageSpec,
};
use crate::image_preview::PreviewState;
use crate::nav::{self, PageId};
use crate::page_host::{PageCache, PageController, is_cacheable};
use crate::pages::{
    StartupController, database_query, factory, field, label_tpl, license, login, ocr_log,
    ocr_match, printer_query, printer_tpl, sup, sup_mtrl, system_config, user,
};
use crate::session::Session;

/// 图片预览请求令牌序列：新请求或会话清理时递增，丢弃迟到的后台解码结果。
static IMAGE_PREVIEW_REQUEST: AtomicU64 = AtomicU64::new(0);
use crate::table;
use crate::theme::{self, AccentColor};
use crate::toast::ToastKind;

/// 文件夹监控自动恢复失败（启动异常）时弹窗使用的警告标题。
pub const WATCH_AUTO_START_FAILED_TITLE: &str = "监控启动失败";

/// 主界面会话内的界面状态。
pub struct ShellState {
    /// 当前登录角色。
    pub role: Role,
    /// 当前页面；未选择页面时为 `None`。
    pub current_page: Option<PageId>,
    /// 页面控制器缓存；缓存页常驻，其余页面离开时移除。
    pub cache: PageCache<Rc<dyn PageController>>,
}

impl ShellState {
    /// 按角色创建空白会话状态。
    ///
    /// 形参 `role`：当前登录角色。
    pub fn for_role(role: Role) -> Self {
        Self {
            role,
            current_page: None,
            cache: PageCache::new(),
        }
    }

    /// 校验权限后设置当前页面；越权页面不会写入状态。
    ///
    /// 形参 `page`：待设置的页面。
    ///
    /// 返回 `true` 表示页面已生效；`false` 表示角色无权访问且当前页面保持不变。
    pub fn set_current_page(&mut self, page: PageId) -> bool {
        if nav::accessible_page(self.role, page).is_none() {
            return false;
        }
        self.current_page = Some(page);
        true
    }

    /// 记录一次页面切换：权限校验通过后更新当前页，不触碰页面缓存。
    ///
    /// 形参 `page`：待切换的页面。
    ///
    /// 返回 `true` 表示切换成功；`false` 表示越权被拒绝，状态保持不变。
    pub fn select_page(&mut self, page: PageId) -> bool {
        self.set_current_page(page)
    }

    /// 清空当前页面与页面缓存；角色保留到下次登录重建。
    pub fn reset(&mut self) {
        self.current_page = None;
        self.cache.clear();
    }
}

/// 按当前页面的控制器具体类型下转型并在闭包中访问。
///
/// 形参 `state`：主界面会话状态；
/// 形参 `f`：拿到具体控制器引用后执行的闭包。
///
/// 当前页缺失、未缓存或控制器类型不匹配时返回 `None`。
pub fn with_page<T: PageController + 'static, R>(
    state: &ShellState,
    f: impl FnOnce(&T) -> R,
) -> Option<R> {
    let page = state.current_page?;
    let controller = state.cache.get(page)?;
    controller.as_any().downcast_ref::<T>().map(f)
}

/// 在主界面当前页面的控制器上按类型下转型访问。
///
/// 形参 `controller`：启动流控制器，提供会话状态与页面缓存；
/// 形参 `f`：拿到具体页面控制器引用后执行的闭包。
///
/// 当前页缺失、未缓存或类型不匹配时返回 `None`。
pub fn with_current_page<T: PageController + 'static, R>(
    controller: &StartupController,
    f: impl FnOnce(&T) -> R,
) -> Option<R> {
    with_page(&controller.shell.borrow(), f)
}

/// 从页面缓存中按页面标识与控制器具体类型取引用，不要求该页面为当前页。
///
/// 形参 `state`：主界面会话状态；
/// 形参 `page`：缓存页面标识；
///
/// 页面未缓存或控制器类型不匹配时返回 `None`。
pub fn cached_page<T: PageController + 'static>(state: &ShellState, page: PageId) -> Option<&T> {
    state.cache.get(page)?.as_any().downcast_ref::<T>()
}

/// 在页面缓存中按类型下转型访问指定页面的控制器（不要求其为当前页）。
///
/// 形参 `controller`：启动流控制器，提供会话状态与页面缓存；
/// 形参 `page`：缓存页面标识；
/// 形参 `f`：拿到具体页面控制器引用后执行的闭包；闭包内不得再借用会话状态。
///
/// 页面未缓存或控制器类型不匹配时返回 `None`。
pub fn with_cached_page<T: PageController + 'static, R>(
    controller: &StartupController,
    page: PageId,
    f: impl FnOnce(&T) -> R,
) -> Option<R> {
    let state = controller.shell.borrow();
    let page_controller = cached_page::<T>(&state, page)?;
    Some(f(page_controller))
}

/// 清空会话并重置界面状态，供登出与授权到期共用。
///
/// 形参 `session`：应用上下文中的当前会话单元格；
/// 形参 `state`：主界面会话状态。
///
/// 角色统一重置为操作员，避免登出后残留管理员权限。
pub fn reset_session(session: &RwLock<Option<Session>>, state: &mut ShellState) {
    if let Ok(mut current) = session.write() {
        *current = None;
    }
    // 登出后不保留管理员身份：防止快速切换账号时短暂的越权导航。
    state.role = Role::Operator;
    state.reset();
}

/// 登出：清空应用上下文中的会话并返回全新的空白界面状态。
///
/// 形参 `ctx`：应用运行期上下文。
pub fn logout(ctx: &AppContext) -> ShellState {
    let mut state = ShellState::for_role(Role::Operator);
    reset_session(&ctx.session, &mut state);
    state
}

/// 绑定主界面壳的全部界面回调。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };

    {
        let controller = Rc::clone(controller);
        window.on_shell_nav_select(move |page| select_page(&controller, page));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_toggle_group(move |index| toggle_group(&controller, index));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_nav_key(move |key| handle_nav_key(&controller, key));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_logout(move || logout_to_login(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_search_query_changed(move |query| refresh_search(&controller, &query));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_theme_apply(move |dark, accent, scale| {
            apply_theme(&controller, dark, accent, scale);
        });
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_homepage_open(move || open_homepage(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_countdown_tick(move || tick_countdown(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_expiry_check(move || enforce_expiry(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_screenshot(move || take_screenshot(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_diagnostics_copy(move || copy_diagnostics(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_shell_fullscreen(move |fullscreen| set_fullscreen(&controller, fullscreen));
    }

    bind_toast(controller);
    bind_pages(controller);
}

/// 激活指定页面：校验权限、维护页面缓存并刷新内容区标题与页面编号。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：待切换的页面。
///
/// 返回 `true` 表示切换成功；`false` 表示越权被拒绝或窗口不可用，状态保持不变。
pub fn activate_page(controller: &Rc<StartupController>, page: PageId) -> bool {
    let _perf = perf::scope("ui.activate_page");
    let Some(window) = controller.window.upgrade() else {
        return false;
    };
    {
        let mut state = controller.shell.borrow_mut();
        let previous = state.current_page;
        // 界面回调不可信：越权页面保持当前页与缓存不变，仅记录告警。
        if !state.select_page(page) {
            warn!(
                "拒绝越权页面切换：角色 {} 无权访问「{}」",
                state.role.as_str(),
                page.title()
            );
            return false;
        }
        // 离开非缓存页时销毁实例，下次进入重新创建并加载。
        if let Some(previous) = previous
            && previous != page
            && !is_cacheable(previous)
        {
            state.cache.remove(previous);
        }
    }
    let instance = factory::create(controller, page);
    // 缓存页复用既有实例；激活在释放会话状态借用后执行，避免页面回调重入借用。
    let active = controller
        .shell
        .borrow_mut()
        .cache
        .get_or_insert_with(page, || instance)
        .clone();
    {
        let _perf_page = perf::scope(page_activate_name(page));
        active.activate();
    }
    // 页面切换前关闭表格右键菜单，避免浮层跨页残留。
    table::close_menu(&window);
    window.set_shell_current_page(page.index());
    window.set_shell_page_title(page.title().into());
    true
}

/// 页面激活阶段的固定采样名，用于在火焰图中区分各页面激活耗时。
///
/// 形参 `page`：待激活页面。
fn page_activate_name(page: PageId) -> &'static str {
    match page {
        PageId::OcrMatch => "page.ocr_match.activate",
        PageId::OcrLabelTpl => "page.label_tpl.activate",
        PageId::OcrLabelSup => "page.sup.activate",
        PageId::OcrLabelSupMtrl => "page.sup_mtrl.activate",
        PageId::OcrLabelField => "page.field.activate",
        PageId::OcrLog => "page.ocr_log.activate",
        PageId::PrinterTpl => "page.printer_tpl.activate",
        PageId::PrinterQuery => "page.printer_query.activate",
        PageId::UserManage => "page.user.activate",
        PageId::DatabaseQuery => "page.database_query.activate",
        PageId::SystemConfig => "page.system_config.activate",
    }
}

/// 绑定通知宿主的关闭与悬停暂停回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind_toast(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };

    {
        let state = window.global::<ToastState>();
        let controller = Rc::clone(controller);
        state.on_dismiss(move |id| dismiss_toast(&controller, id));
    }

    {
        let state = window.global::<ToastState>();
        let controller = Rc::clone(controller);
        state.on_hover_pause(move |id, hovered| hover_pause_toast(&controller, id, hovered));
    }
}

/// 手动关闭通知：按编号移除队列条目并刷新通知宿主。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `id`：界面回传的通知编号。
fn dismiss_toast(controller: &StartupController, id: i32) {
    let Ok(id) = u64::try_from(id) else {
        return;
    };
    controller.toast_queue.borrow_mut().dismiss(id);
    controller.refresh_toasts();
}

/// 悬停时暂停通知倒计时，移出时恢复。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `id`：界面回传的通知编号；
/// 形参 `hovered`：是否处于悬停状态。
fn hover_pause_toast(controller: &StartupController, id: i32, hovered: bool) {
    let Ok(id) = u64::try_from(id) else {
        return;
    };
    let now = Instant::now();
    let mut queue = controller.toast_queue.borrow_mut();
    if hovered {
        queue.pause(id, now);
    } else {
        queue.resume(id, now);
    }
}

/// 绑定全部业务页面的界面回调；各页面任务在此注册各自的 `bind`。
///
/// 形参 `controller`：启动流控制器。
pub fn bind_pages(controller: &Rc<StartupController>) {
    ocr_match::bind(controller);
    ocr_log::bind(controller);
    sup::bind(controller);
    sup_mtrl::bind(controller);
    field::bind(controller);
    user::bind(controller);
    label_tpl::bind(controller);
    printer_tpl::bind(controller);
    printer_query::bind(controller);
    database_query::bind(controller);
    system_config::bind(controller);
}

/// 重置全部业务页面的 Slint 全局状态，避免重新登录时短暂显示旧会话数据。
///
/// 形参 `window`：主窗口组件实例。
///
/// 逐页复位列表、详情、编辑草稿、表单、错误、loading、选中与弹窗 flag 到默认值。
pub fn reset_page_globals(window: &AppWindow) {
    ocr_match::reset_page_globals(window);
    ocr_log::reset_page_globals(window);
    sup::reset_page_globals(window);
    sup_mtrl::reset_page_globals(window);
    field::reset_page_globals(window);
    user::reset_page_globals(window);
    label_tpl::reset_page_globals(window);
    printer_tpl::reset_page_globals(window);
    printer_query::reset_page_globals(window);
    database_query::reset_page_globals(window);
    system_config::reset_page_globals(window);
}

/// 绑定通用弹窗的界面回调：`DialogState` 全部回调与根窗口品牌双击（打开关于弹窗）。
///
/// 形参 `controller`：启动流控制器，提供弹窗栈、预览状态与窗口弱引用。
pub fn bind_dialogs(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };

    {
        let state = window.global::<DialogState>();
        let controller = Rc::clone(controller);
        state.on_message_confirm(move || confirm_message(&controller));
    }

    {
        let state = window.global::<DialogState>();
        let controller = Rc::clone(controller);
        state.on_message_cancel(move || close_top_dialog(&controller));
    }

    {
        let state = window.global::<DialogState>();
        let controller = Rc::clone(controller);
        state.on_message_detail_toggle(move || toggle_message_detail(&controller));
    }

    {
        let state = window.global::<DialogState>();
        let controller = Rc::clone(controller);
        state.on_image_close(move || close_top_dialog(&controller));
    }

    {
        let state = window.global::<DialogState>();
        let controller = Rc::clone(controller);
        state.on_image_zoom_requested(
            move |factor, cursor_x, cursor_y, view_w, view_h, image_w, image_h| {
                zoom_preview(
                    &controller,
                    factor,
                    (cursor_x, cursor_y),
                    (view_w, view_h),
                    (image_w, image_h),
                );
            },
        );
    }

    {
        let state = window.global::<DialogState>();
        let controller = Rc::clone(controller);
        state.on_image_pan_requested(move |dx, dy, view_w, view_h, image_w, image_h| {
            pan_preview(&controller, dx, dy, (view_w, view_h), (image_w, image_h));
        });
    }

    {
        let state = window.global::<DialogState>();
        let controller = Rc::clone(controller);
        state.on_image_reset_requested(move || reset_preview(&controller));
    }

    {
        let state = window.global::<DialogState>();
        let controller = Rc::clone(controller);
        state.on_about_close(move || close_top_dialog(&controller));
    }

    {
        let controller = Rc::clone(controller);
        window.on_brand_double_clicked(move || open_about(&controller));
    }
}

/// 打开指定层级的弹窗：压入弹窗栈并同步写回 `DialogState.kind`。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `layer`：待打开的弹窗层级。
pub fn open_layer(controller: &Rc<StartupController>, layer: DialogLayer) {
    controller.dialogs.borrow_mut().stack.push(layer);
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    window.global::<DialogState>().set_kind(layer.kind());
}

/// 关闭顶层弹窗：弹出弹窗栈、清理被关闭消息层的挂起回调并同步 `DialogState.kind`。
///
/// 形参 `controller`：启动流控制器。
///
/// 若弹出的是消息层且队列中存在后续消息，则立即写入该消息数据并重新压入消息层，
/// 保留其确认回调；关闭非消息层不会清空下方消息层的挂起回调。
pub fn close_top_dialog(controller: &Rc<StartupController>) {
    let (kind, next_message, generation) = {
        let mut dialogs = controller.dialogs.borrow_mut();
        let next_message = match dialogs.close_top() {
            CloseTopOutcome::NextMessage(spec) => Some(spec),
            CloseTopOutcome::Empty
            | CloseTopOutcome::NonMessage
            | CloseTopOutcome::MessageClosed => None,
        };
        (
            dialogs.stack.top().map_or(0, DialogLayer::kind),
            next_message,
            dialogs.message_generation,
        )
    };
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let state = window.global::<DialogState>();
    if let Some(spec) = next_message {
        // 先写新消息数据再推进代际，MessageDialog 收到代际变化时可按新类型重置默认焦点。
        state.set_message(build_message_data(&spec));
        state.set_message_generation(generation);
    }
    state.set_kind(kind);
}

/// 会话复位后清空的应用级弹窗可见性。
///
/// `kind` 复位通用弹窗宿主（关于、识别日志详情、规则工作台等全部按 kind 渲染的层级），
/// 另两项复位位于根窗口、不随 Shell 销毁的关闭行为选择与退出确认模态弹窗。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AppDialogVisibility {
    /// 通用弹窗宿主类型编号；0 表示无弹窗。
    pub kind: i32,
    /// 关闭行为选择弹窗是否可见。
    pub close_action: bool,
    /// 退出确认弹窗是否可见。
    pub confirm_exit: bool,
}

/// 会话结束时的弹窗纯逻辑清理：清空弹窗栈与挂起确认回调，复位图片预览状态，
/// 并把全部应用级弹窗可见性恢复为关闭，供界面层写回 Slint 状态。
///
/// 形参 `dialogs`：弹窗界面状态；
/// 形参 `preview`：图片预览缩放与平移状态；
/// 形参 `visibility`：应用级弹窗可见性镜像。
fn reset_dialog_state(
    dialogs: &mut DialogUiState,
    preview: &mut PreviewState,
    visibility: &mut AppDialogVisibility,
) {
    dialogs.reset();
    *preview = PreviewState::new();
    *visibility = AppDialogVisibility::default();
}

/// 重置全部通用弹窗界面状态：清理弹窗栈、挂起确认回调与预览状态，并同步 Slint 侧状态。
///
/// 形参 `controller`：启动流控制器。
pub fn reset_dialogs(controller: &StartupController) {
    // 作废在途图片预览解码，避免会话切换后迟到结果弹出旧图片。
    IMAGE_PREVIEW_REQUEST.fetch_add(1, Ordering::Relaxed);
    let mut visibility = AppDialogVisibility::default();
    reset_dialog_state(
        &mut controller.dialogs.borrow_mut(),
        &mut controller.preview_state.borrow_mut(),
        &mut visibility,
    );
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    // 会话切换/结束时复位表格右键菜单，避免跨会话残留菜单状态。
    table::reset_menu(&window);
    let state = window.global::<DialogState>();
    state.set_kind(visibility.kind);
    // 关闭行为选择与退出确认位于根窗口（不随 Shell 销毁），登出/到期时必须一并收起，
    // 否则登录页会残留上一会话的应用级弹窗。
    window.set_close_action_dialog_visible(visibility.close_action);
    window.set_confirm_exit_visible(visibility.confirm_exit);
    // 释放已加载图片并复位缩放/偏移，避免下一次会话短暂显示旧预览。
    state.set_preview_image(Image::default());
    state.set_preview_image_width(0.0);
    state.set_preview_image_height(0.0);
    state.set_image_path("".into());
    state.set_image_title("".into());
    state.set_preview_zoom(1.0);
    state.set_preview_offset_x(0.0);
    state.set_preview_offset_y(0.0);
}

/// 诊断信息内容：版本、日志目录、API 端口（含运行状态）与数据库路径。
#[derive(Debug, Clone, PartialEq, Eq)]
struct DiagnosticsInfo {
    /// 应用版本。
    version: String,
    /// 日志目录。
    log_path: String,
    /// API 监听端口。
    api_port: String,
    /// API 服务状态（已启动/未启动）。
    api_status: String,
    /// 数据库文件路径；未配置时为空串或占位文案。
    db_path: String,
}

impl DiagnosticsInfo {
    /// 生成可复制的纯文本：每行「字段: 值」，字段顺序与信息页一致。
    fn to_text(&self) -> String {
        format!(
            "版本: {}\n日志目录: {}\nAPI 端口: {}（{}）\n数据库: {}",
            self.version, self.log_path, self.api_port, self.api_status, self.db_path
        )
    }
}

/// 按运行期上下文收集诊断信息（版本、日志目录、API 端口与状态、数据库路径）。
///
/// 形参 `controller`：启动流控制器。
fn diagnostics_info(controller: &StartupController) -> DiagnosticsInfo {
    let context = &controller.context;
    let server_running = context
        .ocr_services
        .get()
        .is_some_and(|services| services.is_server_running());
    DiagnosticsInfo {
        version: context.config.app.version.clone(),
        log_path: log_path(),
        api_port: context.config.server.port.to_string(),
        api_status: if server_running {
            "已启动".to_owned()
        } else {
            "未启动".to_owned()
        },
        // 主界面阶段数据库已就绪；`.dbpass` 异常时退回占位文案，避免空白行。
        // 展示绝对路径：数据库路径由数据目录拼接而来，直接展示会得到相对路径。
        db_path: crate::context::database_path(context)
            .map(|path| {
                std::path::absolute(&path)
                    .unwrap_or(path)
                    .display()
                    .to_string()
            })
            .unwrap_or_else(|| "未配置".to_owned()),
    }
}

/// 把诊断信息复制到剪贴板，并以通知反馈结果。
///
/// 形参 `controller`：启动流控制器。
fn copy_diagnostics(controller: &Rc<StartupController>) {
    let text = diagnostics_info(controller).to_text();
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
        Ok(()) => controller.toast(ToastKind::Success, "诊断信息已复制"),
        Err(error) => controller.toast(ToastKind::Error, format!("复制到剪贴板失败: {error}")),
    }
}

/// 把消息弹窗规格转换为 Slint `MessageData`。
///
/// 形参 `spec`：消息弹窗规格。
fn build_message_data(spec: &MessageSpec) -> MessageData {
    let banner = spec.banner_text();
    MessageData {
        variant: spec.variant.index(),
        title: spec.title.clone().into(),
        message: spec.message.clone().into(),
        detail: spec.detail.clone().unwrap_or_default().into(),
        detail_visible: false,
        detail_toggle_visible: spec.detail_toggle_visible(),
        confirm_text: spec.confirm_button_text().into(),
        cancel_text: spec
            .cancel_button_text()
            .unwrap_or_default()
            .to_owned()
            .into(),
        cancel_visible: spec.cancel_visible(),
        banner: banner.clone().unwrap_or_default().into(),
        banner_visible: banner.is_some(),
        danger: spec.is_danger(),
    }
}

/// 打开通用消息弹窗；已有消息层打开时排队等待当前消息关闭后再展示。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `spec`：消息弹窗规格；
/// 形参 `on_confirm`：确认后执行的回调；弹窗先关闭再调用，取消或关闭弹窗时丢弃。
///
/// 同一时刻最多存在一个消息层，排队消息各自保留规格与确认回调，避免后台错误弹窗
/// 覆盖正在等待用户确认的危险操作弹窗并清空其回调。
pub fn open_message(
    controller: &Rc<StartupController>,
    spec: MessageSpec,
    on_confirm: Option<DialogConfirmCallback>,
) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let data = build_message_data(&spec);
    let (queued, generation) = {
        let mut dialogs = controller.dialogs.borrow_mut();
        let queued = dialogs.stage_or_queue_message(spec, on_confirm);
        (queued, dialogs.message_generation)
    };
    if queued {
        return;
    }
    let state = window.global::<DialogState>();
    state.set_message(data);
    state.set_message_generation(generation);
    open_layer(controller, DialogLayer::Message);
}

/// 打开图片预览弹窗：加载图片成功后写入预览数据并压栈，失败时以错误通知提示并放弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `path`：图片文件路径。
pub fn open_image_preview(controller: &Rc<StartupController>, path: &Path) {
    let _perf = perf::scope("ui.image_preview_request");
    let title = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let image_path = path.display().to_string();
    let job_path = path.to_path_buf();
    let token = IMAGE_PREVIEW_REQUEST.fetch_add(1, Ordering::Relaxed) + 1;
    controller.spawn_task(
        move || -> Result<(SharedPixelBuffer<Rgba8Pixel>, u32, u32), AppError> {
            let _perf = perf::scope("ui.image_preview_decode_job");
            let image =
                image::open(&job_path).map_err(|error| AppError::internal(error.to_string()))?;
            let rgba = image.to_rgba8();
            let (width, height) = rgba.dimensions();
            Ok((
                SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba.into_raw(), width, height),
                width,
                height,
            ))
        },
        move |controller, result| {
            let _perf = perf::scope("ui.image_preview_apply");
            if IMAGE_PREVIEW_REQUEST.load(Ordering::Relaxed) != token {
                return;
            }
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            match result {
                Ok((buffer, width, height)) => {
                    *controller.preview_state.borrow_mut() = PreviewState::new();
                    let state = window.global::<DialogState>();
                    state.set_preview_image(Image::from_rgba8(buffer));
                    state.set_preview_image_width(width as f32);
                    state.set_preview_image_height(height as f32);
                    state.set_preview_zoom(1.0);
                    state.set_preview_offset_x(0.0);
                    state.set_preview_offset_y(0.0);
                    state.set_image_path(image_path.into());
                    state.set_image_title(title.into());
                    open_layer(controller, DialogLayer::ImagePreview);
                }
                Err(error) => {
                    controller.toast(ToastKind::Error, format!("图片预览加载失败: {error}"));
                }
            }
        },
    );
}

/// 打开关于弹窗，读取应用配置、授权状态与构建期注入的 Rust 版本。
///
/// 形参 `controller`：启动流控制器。
pub fn open_about(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let info = build_about_info(
        &controller.context.config,
        &controller.context.license,
        env!("OL_RUSTC_VERSION"),
    );
    let data = AboutData {
        app_name: info.app_name.into(),
        version: info.version.into(),
        os: info.os.into(),
        rust_version: info.rust_version.into(),
        license_status: info.license_status.into(),
        expiry: info.expiry.into(),
        first_install: info.first_install.into(),
    };
    window.global::<DialogState>().set_about(data);
    open_layer(controller, DialogLayer::About);
}

/// 消息弹窗确认：取出挂起回调，先关闭弹窗再执行回调（回调内可继续打开新弹窗）。
///
/// 形参 `controller`：启动流控制器。
fn confirm_message(controller: &Rc<StartupController>) {
    let callback = controller.dialogs.borrow_mut().pending_confirm.take();
    close_top_dialog(controller);
    if let Some(callback) = callback {
        callback(controller);
    }
}

/// 切换消息弹窗详情区域的展开状态。
///
/// 形参 `controller`：启动流控制器。
fn toggle_message_detail(controller: &StartupController) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let state = window.global::<DialogState>();
    let mut message = state.get_message();
    message.detail_visible = !message.detail_visible;
    state.set_message(message);
}

/// 应用滚轮缩放并回写预览缩放与偏移。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `factor`：缩放倍率；
/// 形参 `cursor`：光标在视口内的坐标；
/// 形参 `view`：视口宽高；
/// 形参 `image`：原始图片宽高。
fn zoom_preview(
    controller: &StartupController,
    factor: f32,
    cursor: (f32, f32),
    view: (f32, f32),
    image: (f32, f32),
) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let mut preview = controller.preview_state.borrow_mut();
    preview.zoom_by(factor, cursor, view, image);
    let state = window.global::<DialogState>();
    state.set_preview_zoom(preview.zoom);
    state.set_preview_offset_x(preview.offset_x);
    state.set_preview_offset_y(preview.offset_y);
}

/// 应用拖拽平移并回写预览偏移。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `dx`：横向位移；
/// 形参 `dy`：纵向位移；
/// 形参 `view`：视口宽高；
/// 形参 `image`：原始图片宽高。
fn pan_preview(
    controller: &StartupController,
    dx: f32,
    dy: f32,
    view: (f32, f32),
    image: (f32, f32),
) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let mut preview = controller.preview_state.borrow_mut();
    preview.pan_by(dx, dy, view, image);
    let state = window.global::<DialogState>();
    state.set_preview_offset_x(preview.offset_x);
    state.set_preview_offset_y(preview.offset_y);
}

/// 双击复位预览缩放与偏移。
///
/// 形参 `controller`：启动流控制器。
fn reset_preview(controller: &StartupController) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let mut preview = controller.preview_state.borrow_mut();
    preview.reset();
    let state = window.global::<DialogState>();
    state.set_preview_zoom(preview.zoom);
    state.set_preview_offset_x(preview.offset_x);
    state.set_preview_offset_y(preview.offset_y);
}

/// 登录成功后初始化主界面壳：重建会话状态、导航树、用户信息、主题与倒计时。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `user`：已认证用户。
pub fn enter(controller: &Rc<StartupController>, user: &User) {
    let _perf = perf::scope("shell.enter");
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    // 新会话从干净的弹窗、通知、页面全局状态与页面缓存开始：旧会话状态不得带入新会话。
    {
        let _perf = perf::scope("shell.clear_session_state");
        clear_session_state(controller, &window);
    }

    // 默认页为识别中心；每次登录重建会话状态与页面缓存。
    {
        let mut state = controller.shell.borrow_mut();
        *state = ShellState::for_role(user.role);
        // 默认页经同一权限入口设置，避免恢复路径留下越权页。
        state.set_current_page(PageId::OcrMatch);
    }
    *controller.nav_expanded.borrow_mut() = vec![true; nav::nav_tree(user.role).len()];

    let config = &controller.context.config;
    window.set_shell_app_name(config.app.name.clone().into());
    window.set_shell_version(config.app.version.clone().into());
    window.set_shell_homepage(config.app.homepage.clone().into());
    window.set_shell_admin(user.role == Role::Admin);
    window.set_shell_username(user.username.clone().into());
    window.set_shell_role(user.role.as_str().into());
    window.set_shell_created_at(user.created_at.clone().into());
    window.set_shell_updated_at(user.updated_at.clone().into());
    window.set_shell_login_time(
        user.login_time
            .clone()
            .unwrap_or_else(|| "--".to_owned())
            .into(),
    );
    window.set_shell_current_page(PageId::OcrMatch.index());
    window.set_shell_page_title(PageId::OcrMatch.title().into());
    window.set_shell_search_results(ModelRc::new(VecModel::from(Vec::new())));
    window.set_shell_search_empty(true);
    // 诊断信息页在打开时读取的只读数据：日志目录、API 端口/状态与数据库路径。
    // HTTP 服务随登录前完成的服务装配启动；绑定失败时状态保持「未启动」并由日志暴露原因。
    let diagnostics = diagnostics_info(controller);
    window.set_shell_log_path(diagnostics.log_path.clone().into());
    window.set_shell_api_port(diagnostics.api_port.clone().into());
    window.set_shell_api_status(diagnostics.api_status.clone().into());
    window.set_shell_db_path(diagnostics.db_path.clone().into());

    let preferences = *controller.preferences.borrow();
    window.set_shell_theme_dark(preferences.dark);
    window.set_shell_theme_accent(preferences.accent.index());
    window.set_shell_theme_scale_index(theme::scale_index(preferences.scale));

    // 新会话从非全屏开始，避免上一次会话退出后残留原生全屏。
    window.set_shell_fullscreen_active(false);
    window.window().set_fullscreen(false);
    refresh_nav(controller, user.role);
    focus_current_nav_page(controller);
    refresh_countdown(controller);
    window.set_page(PAGE_PLACEHOLDER);
    // 新会话从登录成功起视为活跃：此后开始的识别按当前代际登记并进入 UI 队列。
    if let Some(services) = controller.context.ocr_services.get() {
        services.set_session_active(true);
    }
    // 识别中心是默认页：经统一页面入口激活（页面控制器尚未接入时展示占位内容）。
    let _ = activate_page(controller, PageId::OcrMatch);
    // 与源项目 onLoginSuccess → warmUpAsync 对齐：把引擎池加载、白图识别与条码冷启动
    // 挪到登录后的空闲期，避免首张业务图片承担秒级冷启动成本。
    {
        let _perf = perf::scope("shell.warmup_async");
        if let Some(services) = controller.context.ocr_services.get() {
            services.pipeline.warm_up_async();
        }
    }
    // 登录后按监控开关记忆状态后台自动恢复监控，并处理提示与隐藏到托盘。
    {
        let _perf = perf::scope("shell.auto_start_watch");
        auto_start_watch(controller);
    }
    perf::mark("main_page_shown");
}

/// 登录后自动恢复文件夹监控：后台预检查询数据库与启动监控，结果回到界面线程处理。
///
/// 形参 `controller`：启动流控制器。
///
/// OCR 服务尚未装配（例如测试直接构造上下文）时为空操作；启动异常不阻断登录。
/// 后台任务以登录时刻的会话代际与监控停止代际为栅栏：任务真正执行前若已登出或停止监控，
/// 不会把旧会话的监控重新拉起。
fn auto_start_watch(controller: &Rc<StartupController>) {
    let Some(services) = controller.context.ocr_services.get() else {
        return;
    };
    let starter = Arc::clone(&services.starter);
    let epoch = controller.context.session_epoch.clone();
    let expected_epoch = epoch.current();
    let expected_generation = services.watch.generation();
    controller.spawn_task(
        move || -> Result<AutoStartOutcome, AppError> {
            // 登录到任务真正执行之间可能已登出：旧会话代际直接返回干净结果。
            if epoch.current() != expected_epoch {
                return Ok(AutoStartOutcome::Clean);
            }
            Ok(starter.auto_start_if_needed_guarded(expected_generation))
        },
        |controller, result| match result {
            Ok(outcome) => deliver_auto_start(controller, outcome),
            Err(error) => warn!("文件夹监控自动恢复失败：{error}"),
        },
    );
}

/// 自动恢复结果对应的界面动作计划。
pub struct AutoStartPlan {
    /// 需要打开的警告弹窗（标题, 正文）；`None` 表示无需提示。
    pub warning: Option<(&'static str, String)>,
    /// 无警告时是否按窗口关闭行为隐藏到系统托盘。
    pub hide_to_tray: bool,
}

/// 按自动恢复结果、窗口关闭行为与托盘可用性计算界面动作。
///
/// 形参 `outcome`：监控自动恢复结果；
/// 形参 `close_action`：已配置的窗口关闭行为，`None` 表示尚未配置；
/// 形参 `tray_available`：系统托盘是否可用。
///
/// 仅在启动正常（无需警告）且关闭行为为隐藏到托盘、托盘确实可用时才隐藏；任何警告
/// 都必须保持窗口可见，避免用户看不到提示。
pub fn plan_auto_start(
    outcome: AutoStartOutcome,
    close_action: Option<CloseAction>,
    tray_available: bool,
) -> AutoStartPlan {
    match outcome {
        AutoStartOutcome::DataNotReady(message) => AutoStartPlan {
            warning: Some((WATCH_AUTO_START_TITLE, message)),
            hide_to_tray: false,
        },
        AutoStartOutcome::StartFailed(message) => AutoStartPlan {
            warning: Some((WATCH_AUTO_START_FAILED_TITLE, message)),
            hide_to_tray: false,
        },
        AutoStartOutcome::Clean | AutoStartOutcome::Started => AutoStartPlan {
            warning: None,
            hide_to_tray: close_action == Some(CloseAction::HideToTray) && tray_available,
        },
    }
}

/// 处理监控自动恢复结果：需要时打开警告弹窗，否则按关闭行为隐藏到托盘。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `outcome`：监控自动恢复结果。
fn deliver_auto_start(controller: &Rc<StartupController>, outcome: AutoStartOutcome) {
    let close_action = controller
        .context
        .system_config
        .get()
        .and_then(|service| service.get_close_action());
    let tray_available = controller
        .window
        .upgrade()
        .is_some_and(|window| window.get_tray_available());
    let plan = plan_auto_start(outcome, close_action, tray_available);
    if let Some((title, message)) = plan.warning {
        open_message(controller, MessageSpec::warning(title, message), None);
        return;
    }
    if !plan.hide_to_tray {
        return;
    }
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    match window.window().hide() {
        Ok(()) => info!("已按窗口关闭行为隐藏到系统托盘"),
        Err(error) => warn!("自动隐藏到系统托盘失败：{error}"),
    }
}

/// 重建扁平导航行模型（分组行 + 展开分组内的页面行）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `role`：当前登录角色。
///
/// 分组行携带 Material 分组图标；页面行不含图标，`tagged` 预留给 "new" 标签。
fn refresh_nav(controller: &StartupController, role: Role) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let expanded = controller.nav_expanded.borrow();
    let mut rows = Vec::new();
    for (group_index, (title, items)) in nav::nav_tree(role).into_iter().enumerate() {
        let group_expanded = expanded.get(group_index).copied().unwrap_or(true);
        let icon = nav::group_icon_id(title);
        rows.push(NavRow {
            group: true,
            title: title.into(),
            page: -1,
            group_index: i32::try_from(group_index).unwrap_or(0),
            expanded: group_expanded,
            icon: icon.into(),
            tagged: false,
        });
        if group_expanded {
            rows.extend(items.into_iter().map(|item| NavRow {
                group: false,
                title: item.title.into(),
                page: item.page.index(),
                group_index: i32::try_from(group_index).unwrap_or(0),
                expanded: false,
                icon: "".into(),
                tagged: false,
            }));
        }
    }
    window.set_shell_nav_rows(ModelRc::new(VecModel::from(rows)));
}

/// 选择页面回调：把界面传入的页面编号交给页面激活流程。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page`：界面传入的页面编号。
fn select_page(controller: &Rc<StartupController>, page: i32) {
    let Some(page) = PageId::from_index(page) else {
        return;
    };
    let _ = activate_page(controller, page);
    focus_current_nav_page(controller);
}

/// 把导航树键盘焦点行定位到当前页面所在行。
///
/// 形参 `controller`：启动流控制器。
fn focus_current_nav_page(controller: &StartupController) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let Some(current) = controller.shell.borrow().current_page else {
        return;
    };
    let rows = window.get_shell_nav_rows();
    let page_index = current.index();
    for index in 0..rows.row_count() {
        if let Some(row) = rows.row_data(index)
            && !row.group
            && row.page == page_index
        {
            window.set_shell_nav_focus(i32::try_from(index).unwrap_or(0));
            return;
        }
    }
}

/// 处理导航树方向键/Enter：按可见行移动焦点，落到页面行即切换页面。
///
/// 键值：0 上、1 下、2 左、3 右、4 Home、5 End、6 激活。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `key`：Sidebar 传入的键编码。
fn handle_nav_key(controller: &Rc<StartupController>, key: i32) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let rows = window.get_shell_nav_rows();
    let count = rows.row_count();
    if count == 0 {
        return;
    }
    let raw_focus = window.get_shell_nav_focus();
    let focus = if raw_focus >= 0 && (raw_focus as usize) < count {
        raw_focus as usize
    } else {
        // 尚无焦点时从当前页面行开始；找不到时落在首行。
        let current = controller.shell.borrow().current_page.map(PageId::index);
        (0..count)
            .find(|&index| {
                rows.row_data(index)
                    .is_some_and(|row| !row.group && Some(row.page) == current)
            })
            .unwrap_or(0)
    };
    let Some(row) = rows.row_data(focus) else {
        return;
    };
    let mut target = focus;
    match key {
        0 => {
            target = target.saturating_sub(1);
        }
        1 => {
            if target + 1 < count {
                target += 1;
            }
        }
        2 => {
            if row.group {
                if row.expanded {
                    toggle_group(controller, row.group_index);
                    window.set_shell_nav_focus(i32::try_from(focus).unwrap_or(0));
                    return;
                }
            } else if let Some(parent) = (0..focus).rev().find(|&index| {
                rows.row_data(index)
                    .is_some_and(|item| item.group && item.group_index == row.group_index)
            }) {
                target = parent;
            } else {
                return;
            }
        }
        3 => {
            if row.group {
                if !row.expanded {
                    toggle_group(controller, row.group_index);
                    window.set_shell_nav_focus(i32::try_from(focus).unwrap_or(0));
                    return;
                }
                if focus + 1 < count
                    && rows
                        .row_data(focus + 1)
                        .is_some_and(|next| !next.group && next.group_index == row.group_index)
                {
                    target = focus + 1;
                } else {
                    return;
                }
            } else {
                return;
            }
        }
        4 => target = 0,
        5 => target = count - 1,
        6 => {
            if row.group {
                toggle_group(controller, row.group_index);
                window.set_shell_nav_focus(i32::try_from(focus).unwrap_or(0));
            } else {
                select_page(controller, row.page);
            }
            return;
        }
        _ => return,
    }
    window.set_shell_nav_focus(i32::try_from(target).unwrap_or(0));
    if let Some(target_row) = rows.row_data(target)
        && !target_row.group
    {
        select_page(controller, target_row.page);
    }
}

/// 切换导航分组展开状态并重建导航行模型。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：分组序号。
///
/// 展开/折叠后按分组序号重新定位焦点行：鼠标点击分组行与键盘左右键共用该入口，
/// 保证 Slint 侧导航焦点与 Rust 焦点行同步且不破坏单向绑定。
fn toggle_group(controller: &Rc<StartupController>, index: i32) {
    let role = controller.shell.borrow().role;
    let Ok(group_index) = usize::try_from(index) else {
        return;
    };
    let mut expanded = controller.nav_expanded.borrow_mut();
    let Some(slot) = expanded.get_mut(group_index) else {
        return;
    };
    *slot = !*slot;
    drop(expanded);
    refresh_nav(controller, role);
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let rows = window.get_shell_nav_rows();
    for row_index in 0..rows.row_count() {
        if let Some(row) = rows.row_data(row_index)
            && row.group
            && row.group_index == index
        {
            window.set_shell_nav_focus(i32::try_from(row_index).unwrap_or(0));
            return;
        }
    }
}

/// 搜索关键字是否为空：与源 Java 一致，按 `java_trim` 去除首尾空白后判断。
///
/// 形参 `query`：搜索框原始关键字。
///
/// 仅空白字符（空格、制表符、换行）视为空，用于选择「您的搜索结果将显示在此处」占位文案；
/// 含任一可见字符时显示「没有匹配的页面」。
fn search_query_is_empty(query: &str) -> bool {
    java_trim(query).is_empty()
}

/// 按关键字刷新搜索结果（匹配标题、类名、关键词与拼音）。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `query`：搜索关键字。
fn refresh_search(controller: &Rc<StartupController>, query: &str) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let role = controller.shell.borrow().role;
    // 源搜索弹窗在空关键字时不返回结果，必须输入关键字后再选择。空态文案由 Rust 提供：
    // 仅空白关键字仍视为空，避免界面用未 trim 的 query 判断而与过滤结果不一致。
    let empty = search_query_is_empty(query);
    window.set_shell_search_empty(empty);
    let rows: Vec<SearchResult> = if empty {
        Vec::new()
    } else {
        nav::search_items(role, query)
            .into_iter()
            .map(|(group, page, title)| SearchResult {
                group: group.into(),
                title: title.into(),
                page: page.index(),
            })
            .collect()
    };
    window.set_shell_search_results(ModelRc::new(VecModel::from(rows)));
}

/// 应用主题弹窗选择：更新偏好、注入令牌并持久化。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `dark`：是否深色；
/// 形参 `accent_index`：强调色色块下标；
/// 形参 `scale_percent`：界面缩放百分比（按支持档位归一后持久化）。
fn apply_theme(
    controller: &Rc<StartupController>,
    dark: bool,
    accent_index: i32,
    scale_percent: i32,
) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let accent = AccentColor::from_index(accent_index).unwrap_or(AccentColor::Blue);
    let scale = u32::try_from(scale_percent)
        .map(theme::clamp_scale)
        .unwrap_or(100);
    let preferences = {
        let mut current = controller.preferences.borrow_mut();
        current.dark = dark;
        current.accent = accent;
        current.scale = scale;
        *current
    };
    theme::apply_preferences(&window, &preferences);
    window.set_shell_theme_dark(preferences.dark);
    window.set_shell_theme_accent(preferences.accent.index());
    window.set_shell_theme_scale_index(theme::scale_index(preferences.scale));
    if let Err(error) = theme::save_preferences(&controller.context.data_dir, &preferences) {
        warn!("保存主题偏好失败：{error}");
    }
}

/// 打开应用主页（系统默认浏览器）；主页为空时无动作。
///
/// 形参 `controller`：启动流控制器。
fn open_homepage(controller: &Rc<StartupController>) {
    let homepage = controller.context.config.app.homepage.trim();
    if homepage.is_empty() {
        return;
    }
    if let Err(error) = open_url(homepage) {
        warn!("打开应用主页失败：{error}");
    }
}

/// 刷新标题栏倒计时文案与颜色级别。
///
/// 形参 `controller`：启动流控制器。
fn refresh_countdown(controller: &StartupController) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    match header_countdown(
        SystemClock.now_local(),
        SystemClock.now_utc(),
        &controller.context.license,
    ) {
        Some(countdown) => {
            window.set_shell_countdown_text(countdown.text.into());
            window.set_shell_countdown_level(countdown.level.index());
            window.set_shell_countdown_visible(true);
        }
        None => {
            window.set_shell_countdown_level(CountdownLevel::None.index());
            window.set_shell_countdown_visible(false);
        }
    }
}

/// 切换原生窗口全屏；HeaderBar 的显示/隐藏由界面侧按同一状态协调。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `fullscreen`：`true` 进入全屏，`false` 退出全屏。
fn set_fullscreen(controller: &StartupController, fullscreen: bool) {
    if let Some(window) = controller.window.upgrade() {
        window.set_shell_fullscreen_active(fullscreen);
        window.window().set_fullscreen(fullscreen);
    }
}

/// 倒计时每秒回调：刷新文案，并在到期瞬间触发一次运行期守卫。
///
/// 形参 `controller`：启动流控制器。
fn tick_countdown(controller: &Rc<StartupController>) {
    refresh_countdown(controller);
    if countdown::is_expired(
        SystemClock.now_local(),
        SystemClock.now_utc(),
        &controller.context.license,
    ) {
        enforce_expiry(controller);
    }
}

/// 会话切换/结束的公共清理：作废旧会话任务、清空通知与弹窗、异步停止文件夹监控并复位页面全局。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `window`：主窗口组件实例。
fn clear_session_state(controller: &Rc<StartupController>, window: &AppWindow) {
    // 会话结束即清空当前审计人：后续写库回落为 system，避免沿用上一个用户身份。
    audit::clear_current_actor();
    // OCR 识别日志审计人同步复位；锁中毒时提供者读取失败，同样回退系统操作人。
    if let Ok(mut actor) = controller.context.ocr_actor.write() {
        *actor = SYSTEM_ACTOR.to_owned();
    }
    // 先标记会话不活跃并丢弃旧事件（在代际推进前）：在途识别按开始时刻的代际登记，
    // 结束后即使晚到也不会进入下一次登录的 UI 队列。
    if let Some(services) = controller.context.ocr_services.get() {
        services.set_session_active(false);
        services.clear_ui_events();
    }
    // 推进会话代际并清理待处理任务：旧会话在途结果全部作废。
    controller.reset_session_epoch();
    controller.clear_toasts();
    // 异步停止监控：不在 UI 线程同步等待线程回收，避免登出卡顿。
    controller.context.watch_port.stop_async();
    reset_page_globals(window);
    reset_dialogs(controller);
}

/// 运行期到期守卫：失效授权缓存、清会话与页面缓存、恢复窗口并跳转许可证激活页。
///
/// 形参 `controller`：启动流控制器。
fn enforce_expiry(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    // 只在主界面生效，避免登出后残留的定时回调重复触发。
    if window.get_page() != PAGE_PLACEHOLDER {
        return;
    }
    if !countdown::is_expired(
        SystemClock.now_local(),
        SystemClock.now_utc(),
        &controller.context.license,
    ) {
        return;
    }

    controller.context.license.invalidate_cache();
    clear_session_state(controller, &window);
    *controller.shell.borrow_mut() = logout(&controller.context);
    controller.nav_expanded.borrow_mut().clear();
    reset_shell_properties(&window);
    // 授权到期时恢复可能隐藏在托盘中的主窗口。
    show_main_window(&window);
    license::show(controller);
}

/// 退出登录：清会话、丢弃主界面状态与缓存，回到登录页（保留试用模式返回箭头）。
///
/// 形参 `controller`：启动流控制器。
fn logout_to_login(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    clear_session_state(controller, &window);
    *controller.shell.borrow_mut() = logout(&controller.context);
    controller.nav_expanded.borrow_mut().clear();
    reset_shell_properties(&window);
    // 登录页沿用现有试用模式状态，试用进入时仍显示返回许可证激活页的箭头。
    login::show(controller);
}

/// 清空主界面相关的界面属性，避免下次登录短暂显示上一次会话内容。
///
/// 形参 `window`：主窗口组件实例。
fn reset_shell_properties(window: &AppWindow) {
    // 会话结束时必须退出原生全屏，否则下次进入登录页仍是全屏窗口。
    window.set_shell_fullscreen_active(false);
    window.window().set_fullscreen(false);
    window.set_shell_current_page(-1);
    window.set_shell_page_title("".into());
    window.set_shell_nav_rows(ModelRc::new(VecModel::from(Vec::new())));
    window.set_shell_nav_focus(-1);
    window.set_shell_search_results(ModelRc::new(VecModel::from(Vec::new())));
    window.set_shell_search_empty(true);
    window.set_shell_countdown_visible(false);
}

/// 当前页面截图：抓取窗口像素、编码 PNG 并弹出另存对话框。
///
/// 形参 `controller`：启动流控制器。
fn take_screenshot(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let buffer = match window.window().take_snapshot() {
        Ok(buffer) => buffer,
        Err(error) => {
            error!("截图失败：{error}");
            return;
        }
    };
    let (width, height) = (buffer.width(), buffer.height());
    let Some(full) = RgbaImage::from_raw(width, height, buffer.as_bytes().to_vec()) else {
        error!("截图数据格式无效");
        return;
    };
    let fullscreen = window.get_shell_fullscreen_active();
    let scale = window.window().scale_factor();
    // 侧栏宽度随 UI 缩放（Theme.sidebar-width = 270 × ui_scale），裁剪时需一并折算。
    let ui_scale_percent = controller.preferences.borrow().scale;
    let Some((x, y, crop_w, crop_h)) =
        page_snapshot_rect(width, height, scale, ui_scale_percent, fullscreen)
    else {
        error!("截图区域超出窗口范围");
        return;
    };
    // 源仅截取当前页内容区（userContentArea）：裁掉侧边栏（270px）与顶栏（40px，全屏时无）。
    let image = image::imageops::crop_imm(&full, x, y, crop_w, crop_h).to_image();

    let mut dialog = rfd::FileDialog::new()
        .set_file_name("snapshot.png")
        .add_filter("PNG 图片", &["png"]);
    if let Some(home) = user_home_dir() {
        dialog = dialog.set_directory(home);
    }
    let Some(path) = dialog.save_file() else {
        return;
    };
    if let Err(error) = image.save_with_format(&path, ImageFormat::Png) {
        error!("保存截图失败：{error}");
    }
}

/// 计算当前页内容区在窗口快照中的裁剪矩形（物理像素）。
///
/// 形参 `width`/`height`：窗口快照像素尺寸；
/// 形参 `scale`：窗口缩放因子（逻辑像素 → 物理像素）；
/// 形参 `ui_scale_percent`：界面缩放百分比（按支持档位归一，决定侧栏宽度令牌）；
/// 形参 `fullscreen`：是否全屏（全屏时顶栏隐藏）。
///
/// 内容区 = 去掉左侧 270px × UI 缩放 的侧边栏与 40px 顶栏后的区域；超出窗口时返回 `None`。
fn page_snapshot_rect(
    width: u32,
    height: u32,
    scale: f32,
    ui_scale_percent: u32,
    fullscreen: bool,
) -> Option<(u32, u32, u32, u32)> {
    const SIDEBAR_WIDTH: f64 = 270.0;
    const HEADER_HEIGHT: f64 = 40.0;
    if width == 0 || height == 0 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let ui_scale = f64::from(theme::clamp_scale(ui_scale_percent)) / 100.0;
    let window_scale = f64::from(scale);
    let left = ((SIDEBAR_WIDTH * ui_scale * window_scale).round() as i64).clamp(0, i64::from(width))
        as u32;
    let top = ((if fullscreen { 0.0 } else { HEADER_HEIGHT } * window_scale).round() as i64)
        .clamp(0, i64::from(height)) as u32;
    let crop_w = width.checked_sub(left)?;
    let crop_h = height.checked_sub(top)?;
    if crop_w == 0 || crop_h == 0 {
        return None;
    }
    Some((left, top, crop_w, crop_h))
}

/// 返回当前用户主目录，供截图对话框作为初始目录。
fn user_home_dir() -> Option<PathBuf> {
    var_os("USERPROFILE")
        .or_else(|| var_os("HOME"))
        .map(PathBuf::from)
}

/// 返回日志目录的绝对路径，供诊断弹窗展示。
fn log_path() -> String {
    current_dir()
        .map(|dir| dir.join("logs").display().to_string())
        .unwrap_or_else(|_| "logs".to_owned())
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::RwLock;

    use ol_core::model::{CloseAction, Role, User};
    use ol_ocr::watch::{AutoStartOutcome, WATCH_AUTO_START_TITLE};

    use super::{
        AppDialogVisibility, DiagnosticsInfo, ShellState, WATCH_AUTO_START_FAILED_TITLE,
        cached_page, page_snapshot_rect, plan_auto_start, reset_dialog_state, reset_session,
        search_query_is_empty, with_page,
    };

    #[test]
    fn should_keep_page_fade_timer_started_by_pending_flag() {
        let shell = include_str!("../ui/pages/shell.slint");
        // 定时器必须由 current-page 变化置位的 pending 属性驱动；常量 running:false
        // 会让仅调用 restart() 的定时器无法启动，切页后页面停在透明态。
        assert!(shell.contains("property <bool> page-fade-pending: false;"));
        assert!(shell.contains("running: root.page-fade-pending;"));
        assert!(shell.contains("root.page-fade-pending = true;"));
        assert!(shell.contains("root.page-fade-pending = false;"));
        assert!(shell.contains("root.page-opacity = 1;"));
        // 页面淡入恢复源 MainLayer 的 500ms；200ms 为早期占位值。
        assert!(shell.contains("duration: 500ms;"));
        assert!(!shell.contains("duration: 200ms;"));
    }

    #[test]
    fn should_gate_user_popover_on_logout_focus() {
        let header = include_str!("../ui/layout/header_bar.slint").replace("\r\n", "\n");
        // 弹层只在打开时实例化：隐藏时不产生任何焦点停靠点。
        assert!(header.contains("if root.user-popover-visible : UserPopover"));
        // 焦点门控必须镜像唯一的可聚焦子元素「退出登录」，而不是 FocusScope 自身。
        // FocusScope.has-focus 只表示自身聚焦：初始焦点在 logout-focus 时若用
        // popover-scope.has-focus，会一直为 false（焦点外移关闭永远不生效）。
        assert!(header.contains("property <bool> focus-inside: logout-focus.has-focus;"));
        assert!(
            !header.contains("popover-scope.has-focus"),
            "不得用 FocusScope 自身焦点状态判断焦点是否仍在弹层内"
        );
        // 点击用户名/时间等内容不得把焦点从「退出登录」抢到 FocusScope，否则 Tab 圈闭
        // 时焦点在两者之间跳动，会被误判为焦点外移并关闭弹层。
        assert!(header.contains("focus-on-click: false;"));
        // 仅当「退出登录」失焦时才通知外部收起弹层。
        assert!(header.contains(
            "changed focus-inside => {\n        if (!root.focus-inside) {\n            root.focus-lost();"
        ));
        // 打开即聚焦「退出登录」；Tab/Backtab 只把焦点圈回「退出登录」，不关闭弹层。
        assert!(header.contains("init => {\n        logout-focus.focus();"));
        assert!(header.contains(
            "if event.text == Key.Tab || event.text == Key.Backtab {\n                logout-focus.focus();"
        ));
        // 关闭后（Esc/退出/点击外部遮罩）把焦点归还用户按钮；
        // 焦点外移（点击顶栏窗口按钮等）触发的关闭不抢回焦点。
        assert!(header.contains("property <bool> restore-user-focus: true;"));
        assert!(header.contains(
            "changed user-popover-visible => {\n        if (!root.user-popover-visible) {\n            if (root.restore-user-focus) {\n                user-focus.focus();"
        ));
        assert!(header.contains("focus-lost => {\n            root.restore-user-focus = false;"));
        assert!(header.contains("root.restore-user-focus = true;"));
        // 旧常驻 0x0 退出焦点停靠点必须已移除。
        assert!(!header.contains("\n    logout-focus := FocusScope {"));
    }

    #[test]
    fn should_treat_whitespace_only_search_as_empty() {
        // 与 Rust 过滤逻辑一致：仅空白（空格/制表符/换行）按空关键字处理，显示占位文案；
        // 含可见字符的关键字显示「没有匹配的页面」。
        assert!(search_query_is_empty(""));
        assert!(search_query_is_empty("   "));
        assert!(search_query_is_empty("\t\n "));
        assert!(!search_query_is_empty("识别"));
        assert!(!search_query_is_empty(" 识别 "));
    }

    #[test]
    fn should_render_window_buttons_with_source_svg_icons() {
        let title_bar = include_str!("../ui/widgets/title_bar.slint");
        // 源窗口控制 SVG（含真实图钉）经 Image.colorize 着色，并保留 500ms Tooltip。
        for icon in [
            "window-pin.svg",
            "window-minimize.svg",
            "window-maximize.svg",
            "window-restore.svg",
            "window-close.svg",
        ] {
            assert!(title_bar.contains(icon), "缺少窗口控制图标：{icon}");
        }
        assert!(title_bar.contains("colorize: root.icon-color"));
        assert!(title_bar.contains("Tooltip"));
        // 关闭按钮悬停使用危险色背景与白色图标。
        assert!(title_bar.contains("Theme.danger-emphasis"));
        assert!(title_bar.contains("Theme.on-primary"));
    }

    #[test]
    fn should_keep_nav_focus_written_by_rust_only() {
        let sidebar = include_str!("../ui/layout/sidebar.slint");
        // 侧栏只读取 nav-focus 的单向绑定：鼠标激活仅触发回调，由 Rust 回写焦点行，
        // 避免给绑定赋值后键盘导航失去同步；焦点行变化时自动滚入视口。
        assert!(sidebar.contains("focused: index == root.nav-focus;"));
        assert!(!sidebar.contains("root.nav-focus ="));
        assert!(sidebar.contains("ensure-visible(ScrollBehavior.instant)"));
    }

    #[test]
    fn should_crop_screenshot_to_page_content_area() {
        // 100% UI 缩放保持既有行为：侧栏 270 逻辑像素 × 窗口 DPI 缩放。
        assert_eq!(
            page_snapshot_rect(1920, 1080, 1.0, 100, false),
            Some((270, 40, 1650, 1040))
        );
        assert_eq!(
            page_snapshot_rect(1920, 1080, 1.0, 100, true),
            Some((270, 0, 1650, 1080))
        );
        assert_eq!(
            page_snapshot_rect(2880, 1620, 1.5, 100, false),
            Some((405, 60, 2475, 1560))
        );
        // UI 缩放作用于侧栏宽度令牌：150% → 405，200% → 540（与显示 DPI 独立）。
        assert_eq!(
            page_snapshot_rect(1920, 1080, 1.0, 150, false),
            Some((405, 40, 1515, 1040))
        );
        assert_eq!(
            page_snapshot_rect(1920, 1080, 1.0, 200, false),
            Some((540, 40, 1380, 1040))
        );
        // UI 200% + 150% DPI：侧栏 540 × 1.5 = 810，顶栏 40 × 1.5 = 60。
        assert_eq!(
            page_snapshot_rect(2880, 1620, 1.5, 200, false),
            Some((810, 60, 2070, 1560))
        );
        // 非标准档位按支持档位向下归一（如 240 → 200）。
        assert_eq!(
            page_snapshot_rect(1920, 1080, 1.0, 240, false),
            Some((540, 40, 1380, 1040))
        );
        // 窗口小于侧边栏/顶栏时没有可截内容区。
        assert_eq!(page_snapshot_rect(200, 100, 1.0, 100, false), None);
        assert_eq!(page_snapshot_rect(1920, 1080, 0.0, 100, false), None);
        assert_eq!(page_snapshot_rect(0, 1080, 1.0, 100, false), None);
    }
    use crate::dialog::{DialogLayer, DialogUiState};
    use crate::image_preview::PreviewState;
    use crate::nav::PageId;
    use crate::page_host::PageController;
    use crate::session::Session;

    /// 仅用于验证会话清理与缓存语义的占位页面控制器。
    struct DummyPage;

    impl PageController for DummyPage {
        /// 占位页面无需激活动作。
        fn activate(&self) {}

        /// 暴露自身供下转型使用。
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// 构造指定角色的测试用户。
    fn user(role: Role) -> User {
        User {
            id: 1,
            username: "tester".to_owned(),
            password_hash: "hash".to_owned(),
            role,
            enabled: true,
            login_time: Some("2026-12-21 10:00:00".to_owned()),
            created_at: "2026-12-20 10:00:00".to_owned(),
            updated_at: "2026-12-21 10:00:00".to_owned(),
            remark: None,
            created_by: "system".to_owned(),
            updated_by: "system".to_owned(),
        }
    }

    #[test]
    fn should_reset_session_on_logout() {
        let session = RwLock::new(Some(Session {
            user: user(Role::Admin),
        }));
        let mut state = ShellState::for_role(Role::Admin);
        state.current_page = Some(PageId::UserManage);
        state.cache.insert(
            PageId::OcrMatch,
            Rc::new(DummyPage) as Rc<dyn PageController>,
        );

        reset_session(&session, &mut state);

        assert!(session.read().unwrap().is_none());
        assert!(state.current_page.is_none());
        assert!(state.cache.is_empty());
        assert_eq!(state.role, Role::Operator);
    }

    #[test]
    fn should_plan_auto_start_warnings_and_hide_behavior() {
        // 识别基础数据缺失：以「无法启动监控」为标题提示，窗口保持可见。
        let not_ready = plan_auto_start(
            AutoStartOutcome::DataNotReady("缺失正文".to_owned()),
            Some(CloseAction::HideToTray),
            true,
        );
        assert_eq!(
            not_ready.warning,
            Some((WATCH_AUTO_START_TITLE, "缺失正文".to_owned()))
        );
        assert!(!not_ready.hide_to_tray);

        // 启动失败：以「监控启动失败」为标题提示，窗口保持可见。
        let failed_message = "无法启动文件夹监控: C:/watch\n请检查目录权限后重试。".to_owned();
        let failed = plan_auto_start(
            AutoStartOutcome::StartFailed(failed_message.clone()),
            Some(CloseAction::HideToTray),
            true,
        );
        assert_eq!(
            failed.warning,
            Some((WATCH_AUTO_START_FAILED_TITLE, failed_message))
        );
        assert!(!failed.hide_to_tray);

        // 正常结果：仅在关闭行为为隐藏到托盘且托盘可用时隐藏。
        for outcome in [AutoStartOutcome::Clean, AutoStartOutcome::Started] {
            let hidden = plan_auto_start(outcome.clone(), Some(CloseAction::HideToTray), true);
            assert!(hidden.warning.is_none());
            assert!(hidden.hide_to_tray);
            assert!(
                !plan_auto_start(outcome.clone(), Some(CloseAction::HideToTray), false)
                    .hide_to_tray
            );
            assert!(!plan_auto_start(outcome.clone(), Some(CloseAction::Exit), true).hide_to_tray);
            assert!(!plan_auto_start(outcome, None, true).hide_to_tray);
        }
    }

    #[test]
    fn should_reject_admin_page_when_operator_selects() {
        let mut state = ShellState::for_role(Role::Operator);
        assert!(state.select_page(PageId::OcrMatch));

        assert!(!state.select_page(PageId::UserManage));

        assert_eq!(state.current_page, Some(PageId::OcrMatch));
        assert!(state.cache.get(PageId::UserManage).is_none());
        assert!(state.cache.is_empty());
    }

    #[test]
    fn should_allow_admin_pages_when_admin_selects() {
        let mut state = ShellState::for_role(Role::Admin);

        assert!(state.select_page(PageId::UserManage));
        assert!(state.select_page(PageId::DatabaseQuery));

        assert_eq!(state.current_page, Some(PageId::DatabaseQuery));
        // select_page 仅做权限与当前页记录，不触碰页面缓存。
        assert!(state.cache.is_empty());
    }

    #[test]
    fn should_allow_operator_to_select_system_config() {
        let mut state = ShellState::for_role(Role::Operator);

        assert!(state.select_page(PageId::SystemConfig));

        assert_eq!(state.current_page, Some(PageId::SystemConfig));
        assert!(state.cache.is_empty());
    }

    #[test]
    fn should_clear_page_cache_on_reset() {
        let mut state = ShellState::for_role(Role::Admin);
        state.cache.insert(
            PageId::OcrMatch,
            Rc::new(DummyPage) as Rc<dyn PageController>,
        );
        state.cache.insert(
            PageId::OcrLabelTpl,
            Rc::new(DummyPage) as Rc<dyn PageController>,
        );
        assert_eq!(state.cache.len(), 2);

        state.reset();

        assert!(state.current_page.is_none());
        assert!(state.cache.is_empty());
        assert_eq!(state.cache.len(), 0);
    }

    #[test]
    fn should_reset_dialogs_and_preview_state_on_session_reset() {
        let mut dialogs = DialogUiState::new();
        dialogs.stack.push(DialogLayer::SupForm);
        dialogs.stack.push(DialogLayer::Message);
        let confirm_executed = Rc::new(Cell::new(false));
        let flag = Rc::clone(&confirm_executed);
        dialogs.pending_confirm = Some(Box::new(move |_| flag.set(true)));
        let mut preview = PreviewState::new();
        preview.zoom = 2.5;
        preview.offset_x = 12.0;
        preview.offset_y = -8.0;
        let mut visibility = AppDialogVisibility::default();

        reset_dialog_state(&mut dialogs, &mut preview, &mut visibility);

        assert!(dialogs.stack.is_empty());
        assert!(dialogs.pending_confirm.is_none());
        assert!(!confirm_executed.get(), "挂起的确认回调应被丢弃而不是执行");
        assert_eq!(preview, PreviewState::new());
        assert_eq!(visibility, AppDialogVisibility::default());
    }

    #[test]
    fn should_clear_all_application_dialogs_on_session_reset() {
        // 会话复位（登出/授权到期）时，通用弹窗宿主（关于/识别日志详情/规则工作台经
        // DialogState.kind 承载）与根窗口的关闭行为选择/退出确认必须全部清除，
        // 否则登录页会残留上一会话的弹窗。
        let mut dialogs = DialogUiState::new();
        dialogs.stack.push(DialogLayer::About);
        dialogs.stack.push(DialogLayer::OcrLogDetail);
        dialogs.stack.push(DialogLayer::RuleGenWorkbench);
        let mut preview = PreviewState::new();
        let mut visibility = AppDialogVisibility {
            kind: 10,
            close_action: true,
            confirm_exit: true,
        };

        reset_dialog_state(&mut dialogs, &mut preview, &mut visibility);

        assert!(dialogs.stack.is_empty());
        assert_eq!(visibility.kind, 0, "通用弹窗宿主必须关闭");
        assert!(!visibility.close_action, "关闭行为选择弹窗必须关闭");
        assert!(!visibility.confirm_exit, "退出确认弹窗必须关闭");
    }

    #[test]
    fn should_compose_diagnostics_text_with_all_sections() {
        // 诊断信息页的可复制文本：版本、日志目录、API 端口（含运行状态）与数据库路径；
        // 字段间以换行分隔，供用户粘贴到问题反馈中。
        let info = DiagnosticsInfo {
            version: "1.0.0".to_owned(),
            log_path: "C:/app/logs".to_owned(),
            api_port: "8080".to_owned(),
            api_status: "已启动".to_owned(),
            db_path: "C:/app/data/optilabel.db".to_owned(),
        };

        assert_eq!(
            info.to_text(),
            "版本: 1.0.0\n日志目录: C:/app/logs\nAPI 端口: 8080（已启动）\n数据库: C:/app/data/optilabel.db"
        );
    }

    #[test]
    fn should_access_cached_page_when_not_current_page() {
        let mut state = ShellState::for_role(Role::Admin);
        assert!(state.set_current_page(PageId::OcrMatch));
        state.cache.insert(
            PageId::OcrLabelTpl,
            Rc::new(DummyPage) as Rc<dyn PageController>,
        );

        // 当前页 OcrMatch 未缓存：当前页下转型查不到；缓存中的非当前页仍可访问。
        assert!(with_page(&state, |_page: &DummyPage| ()).is_none());
        assert!(cached_page::<DummyPage>(&state, PageId::OcrMatch).is_none());
        assert_eq!(
            cached_page::<DummyPage>(&state, PageId::OcrLabelTpl).map(|_| 1),
            Some(1)
        );

        // 切换当前页后既有缓存仍可访问，且与当前页 helper 指向同一实例。
        assert!(state.set_current_page(PageId::OcrLabelTpl));
        assert_eq!(
            cached_page::<DummyPage>(&state, PageId::OcrLabelTpl).map(|_| 2),
            Some(2)
        );
        assert_eq!(with_page(&state, |_page: &DummyPage| 3), Some(3));
    }

    #[test]
    fn should_not_leave_unauthorized_page_on_current_page_set() {
        let mut state = ShellState::for_role(Role::Operator);
        assert!(!state.set_current_page(PageId::DatabaseQuery));
        assert!(state.current_page.is_none());

        assert!(state.set_current_page(PageId::OcrMatch));
        assert!(!state.set_current_page(PageId::UserManage));
        assert_eq!(state.current_page, Some(PageId::OcrMatch));
    }

    #[test]
    fn should_align_search_dialog_empty_state_and_navigation() {
        // Slint 源文件使用 CRLF；归一化后按多行片段核对。
        let shell = include_str!("../ui/pages/shell.slint").replace("\r\n", "\n");
        // 空关键字显示源占位文案，非空无匹配显示「没有匹配的页面」；空态由 Rust 提供的
        // empty-query 决定（与 Java trim 过滤一致），界面不得直接用未 trim 的 query 判断。
        assert!(shell.contains(
            "text: root.empty-query ? \"您的搜索结果将显示在此处\" : \"没有匹配的页面\";"
        ));
        assert!(shell.contains("empty-query: root.search-empty;"));
        assert!(!shell.contains("root.query == \"\""));
        assert!(!shell.contains("未找到匹配页面"));
        // AppWindow 暴露 Rust 计算的空态布尔值。
        assert!(include_str!("../ui/app.slint").contains("shell-search-empty: true;"));
        assert!(include_str!("../ui/app.slint").contains("search-empty: root.shell-search-empty;"));
        // 结果行尾部显示回车图标（Material keyboard_return），提示双击/Enter 打开。
        assert!(shell.contains("glyph: MaterialIcons.keyboard_return;"));
        // 单击只选中并把焦点移入结果列表；双击才导航。
        assert!(shell.contains("// 单击只选中（源 ListCell 仅双击导航），并把焦点移入结果列表，"));
        assert!(shell.contains("double-clicked => {\n                                        root.selected = i;\n                                        root.open-page(result.page);"));
        // 高亮行自动滚入视口。
        assert!(shell.contains("self.ensure-visible(ScrollBehavior.instant);"));
        // 无结果时「打开」禁用；底部关闭按钮文案为「关闭」。
        assert!(shell.contains("enabled: root.results.length > 0;"));
        assert!(shell.contains("text: \"关闭\";"));
    }

    #[test]
    fn should_render_theme_dialog_as_three_column_grid_without_footer() {
        let shell = include_str!("../ui/pages/shell.slint").replace("\r\n", "\n");
        assert!(shell.contains("text: \"选择主题\";"));
        // 简化模型只有浅/深 + 5 强调色 + 缩放，不再恢复源主题库。
        assert!(!shell.contains("Army Dark"));
        // 主题弹窗内容不含文字「关闭」footer，只保留右上关闭图标。
        let start = shell
            .find("component ThemeDialog")
            .expect("主题弹窗组件缺失");
        let end = start
            + shell[start..]
                .find("component InfoRow")
                .expect("诊断行组件缺失");
        let theme = &shell[start..end];
        assert!(
            !theme.contains("text: \"关闭\""),
            "主题弹窗不应再有 footer 关闭按钮"
        );
        assert!(theme.contains("label: \"关闭\""));
        // 3 列视觉网格：3 行卡片 + 第 4 行缩放跨 3 列；colspan 必须是 GridLayout 的直接
        // 子元素（放在 Row 内不生效）。
        assert!(theme.contains("GridLayout {"));
        assert_eq!(theme.matches("GridLayout {").count(), 1);
        assert!(theme.contains("row: 3;"));
        assert!(theme.contains("colspan: 3;"));
        assert!(!theme.contains("colspan: 2;"));
        assert!(!theme.contains("Row {"));
        // 缩放令牌 + 窗口钳制 + 内容可滚动 + 焦点跟随（P-307/P-320）。
        assert!(theme.contains("min(Theme.theme-dialog-width, root.width - Theme.spacing-20 * 2)"));
        assert!(theme.contains("theme-flick := Flickable {"));
        assert!(theme.contains("changed scale-focused => {"));
        assert!(theme.contains("changed grid-focused => {"));
        // 焦点环外扩 4px，与激活态描边之间留白，便于区分（组件定义位于 ThemeDialog 之前）。
        assert!(shell.contains("x: -Theme.spacing-4;"));
        assert!(shell.contains("width: parent.width + Theme.spacing-4 * 2;"));
        // 浅/深与色块均可聚焦、方向键移动、Enter/Space 应用；色块按编号区分无障碍名称。
        assert!(shell.contains("accessible-role: radio-button;"));
        assert!(shell.contains("accessible-label: \"强调色 \" + root.index;"));
        assert!(shell.contains("public function take-focus()"));
        assert!(shell.contains("root.move-tile(-1, 0);"));
        assert!(shell.contains("root.move-tile(1, 0);"));
        assert!(shell.contains("root.move-tile(0, -1);"));
        assert!(shell.contains("root.move-tile(0, 1);"));
    }

    #[test]
    fn should_render_diagnostics_info_with_copy_action() {
        let shell = include_str!("../ui/pages/shell.slint");
        assert!(shell.contains("text: \"诊断信息\";"));
        for label in ["版本", "日志目录", "API 端口", "数据库"] {
            assert!(
                shell.contains(&format!("label: \"{label}\";")),
                "诊断信息缺少字段：{label}"
            );
        }
        assert!(shell.contains("text: \"复制信息\";"));
        assert!(shell.contains("copy-info"));
        // Shell 把复制回调转发到根窗口，由 Rust 拼装文本并写入剪贴板。
        let app = include_str!("../ui/app.slint");
        assert!(app.contains("callback shell-diagnostics-copy();"));
        assert!(app.contains("diagnostics-copy => {"));
    }

    #[test]
    fn should_align_user_popover_logout_and_focus_exit() {
        let header = include_str!("../ui/layout/header_bar.slint");
        // 弹层非交互区吞掉点击，避免穿透到 Shell 的关闭层。
        assert!(header.contains("// 吞掉弹层内非交互区域的点击"));
        // 焦点移出弹层（窗口按钮等）时收起弹层。
        assert!(header.contains("callback focus-lost();"));
        assert!(header.contains("changed focus-inside =>"));
        assert!(header.contains("if (!root.focus-inside) {"));
        // 拖动区按下即先收起弹层。
        assert!(header.contains("// 点击/拖动标题栏空白区即离开用户弹层：先收起弹层再开始拖动。"));
        // 退出登录为源要求的整宽危险填充按钮（danger-emphasis 底 + 白字）。
        assert!(header.contains("background: Theme.danger-emphasis;"));
        assert!(header.contains("color: Theme.on-primary;"));
    }

    #[test]
    fn should_trap_close_dialogs_tab_focus() {
        let app = include_str!("../ui/app.slint");
        // 关闭行为选择弹窗：三个按钮均有 id，捕获 Tab/Backtab，初始焦点取消。
        assert!(app.contains("tray-button := Button"));
        assert!(app.contains("exit-button := Button"));
        assert!(app.contains("cancel-button := Button"));
        assert!(app.contains("// Tab/Backtab 在三个按钮间循环，焦点不逃逸到标题栏/页面（I3）。"));
        assert!(app.contains("// 取消按钮为默认按钮：弹窗出现时获得初始焦点，Enter 触发取消。"));
        // 关闭行为弹窗始终显示三项；托盘可用性只参与关闭判定与 I13 回退，不再作为
        // 弹窗参数（旧 tray-available 属性/实参已移除）。
        assert!(!app.contains("in property <bool> tray-available"));
        assert!(!app.contains("tray-available: root.tray-available;"));
        // 退出确认弹窗：Tab 圈闭，危险按钮在左、取消在右，Enter/Esc 仍为取消。
        assert!(app.contains(
            "// 捕获阶段拦截 Tab/Backtab：在「退出」「取消」之间循环，焦点不逃逸（I3）；"
        ));
        let start = app
            .find("component ConfirmExitDialog")
            .expect("退出确认弹窗缺失");
        let dialog = &app[start..];
        let exit = dialog.find("exit-button := Button").expect("危险按钮缺失");
        let cancel = dialog
            .find("cancel-button := Button")
            .expect("取消按钮缺失");
        assert!(exit < cancel, "危险按钮必须在取消按钮左侧");
    }
}
