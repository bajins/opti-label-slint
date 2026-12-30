//! 主窗口的 Rust 侧封装：创建 Slint 组件、安装原生窗口行为并驱动关闭流程。
//!
//! 关闭行为优先使用内存中的当前值；服务就绪后从系统配置读取已持久化值并回填，
//! 用户在关闭行为弹窗中的选择会写回系统配置，服务不可用时仅保留在内存中。

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ol_core::model::CloseAction;
use slint::{CloseRequestResponse, ComponentHandle, PlatformError, Weak};
use tracing::{error, warn};

use crate::close_handler::{CloseDecision, CloseInput, decide_close, decide_close_with_tray};
use crate::context::{AppContext, SystemConfigCell};
use crate::native_window;

slint::include_modules!();

/// 加载页在 `AppWindow.page` 中的编号。
pub const PAGE_LOADING: i32 = 0;

/// 日志目录名（相对当前工作目录），与日志初始化路径一致。
pub const LOG_DIR: &str = "logs";

/// 启动错误页编号；启动期页面的最后一个编号。
pub const PAGE_STARTUP_ERROR: i32 = 9;

/// 登录成功后的主界面占位页编号。
pub const PAGE_PLACEHOLDER: i32 = 10;

/// 窗口最小宽度（逻辑像素，100% DPI）；原生窗口最小尺寸由
/// [`physical_min_window_size`] 按 DPI 缩放后传入。
pub const MIN_WINDOW_WIDTH: u32 = 1024;

/// 窗口最小高度（逻辑像素，100% DPI）；原生窗口最小尺寸由
/// [`physical_min_window_size`] 按 DPI 缩放后传入。
pub const MIN_WINDOW_HEIGHT: u32 = 680;

/// 原生窗口行为安装失败后的重试间隔。
const NATIVE_RETRY_DELAY: Duration = Duration::from_millis(50);

/// 原生窗口行为的最大尝试次数；窗口句柄通常在首轮事件循环之后才可用。
const NATIVE_MAX_ATTEMPTS: u32 = 40;

/// 主窗口运行期状态，由界面回调与关闭流程共享。
#[derive(Default)]
pub(crate) struct AppState {
    /// 已生效的关闭行为；`None` 表示尚未配置（首次关闭需询问）。
    close_action: Cell<Option<CloseAction>>,
    /// 系统配置服务单元格；服务就绪后可读出持久化关闭行为并写回用户选择。
    system_config: RefCell<Option<SystemConfigCell>>,
    /// 窗口是否已置顶。
    pinned: Cell<bool>,
    /// 系统托盘是否可用；不可用时禁止「最小化到托盘」，避免窗口无法恢复。
    tray_available: Cell<bool>,
    /// 原生窗口句柄；窗口创建前为 `None`。
    hwnd: Cell<Option<isize>>,
}

impl AppState {
    /// 绑定系统配置服务单元格，并尝试立即读入已持久化的关闭行为。
    ///
    /// 形参 `cell`：与 [`crate::context::AppContext::system_config`] 共享的单元格。
    pub(crate) fn attach_system_config(&self, cell: SystemConfigCell) {
        if let Some(service) = cell.get()
            && let Some(action) = service.get_close_action()
        {
            self.close_action.set(Some(action));
        }
        *self.system_config.borrow_mut() = Some(cell);
    }

    /// 服务就绪后把持久化的关闭行为读入内存；读取失败时保留当前值。
    pub(crate) fn refresh_close_action(&self) {
        let cell = self.system_config.borrow();
        let Some(service) = cell.as_ref().and_then(|cell| cell.get()) else {
            return;
        };
        if let Some(action) = service.get_close_action() {
            self.close_action.set(Some(action));
        }
    }

    /// 记录用户选择的关闭行为并尽力持久化；服务未就绪时仅保留在内存中。
    ///
    /// 形参 `action`：用户选择的关闭行为。
    fn persist_close_action(&self, action: CloseAction) {
        self.close_action.set(Some(action));
        let cell = self.system_config.borrow();
        let Some(service) = cell.as_ref().and_then(|cell| cell.get()) else {
            return;
        };
        if let Err(error) = service.set_close_action(action) {
            warn!("保存关闭行为失败：{error}");
        }
    }
}

/// 应用主窗口句柄，持有 Slint 生成的强引用组件实例与运行期状态。
pub struct AppWindowUi {
    window: AppWindow,
    state: Rc<AppState>,
}

impl AppWindowUi {
    /// 创建主窗口实例。
    ///
    /// 返回 `PlatformError` 表示 Slint 后端初始化或窗口创建失败。
    pub fn new() -> Result<Self, PlatformError> {
        Ok(Self {
            window: AppWindow::new()?,
            state: Rc::new(AppState::default()),
        })
    }

    /// 显示主窗口。
    ///
    /// 返回 `PlatformError` 表示窗口显示失败。
    pub fn show(&self) -> Result<(), PlatformError> {
        self.window.show()
    }

    /// 返回内部 Slint 组件句柄，供属性设置与弱引用创建使用。
    pub fn window(&self) -> &AppWindow {
        &self.window
    }

    /// 返回运行期状态共享句柄，供主界面控制器在服务就绪后刷新关闭行为。
    pub(crate) fn shared_state(&self) -> Rc<AppState> {
        Rc::clone(&self.state)
    }

    /// 绑定系统配置服务单元格；服务尚未就绪时先挂接，就绪后由控制器再次刷新。
    ///
    /// 形参 `cell`：与 [`crate::context::AppContext::system_config`] 共享的单元格。
    pub fn attach_system_config(&self, cell: SystemConfigCell) {
        self.state.attach_system_config(cell);
    }

    /// 记录系统托盘是否可用，并同步到界面状态。
    ///
    /// 托盘不可用时界面隐藏「最小化到托盘」选项，关闭流程回退为退出确认。
    ///
    /// 形参 `available`：托盘图标与菜单是否安装成功。
    pub fn set_tray_available(&self, available: bool) {
        self.state.tray_available.set(available);
        self.window.set_tray_available(available);
    }

    /// 绑定标题栏、窗口控制与关闭弹窗的全部界面回调。
    pub fn bind_callbacks(&self) {
        let weak = self.window.as_weak();

        {
            let weak = weak.clone();
            self.window.on_minimize(move || {
                if let Some(window) = weak.upgrade() {
                    window.window().set_minimized(true);
                }
            });
        }

        {
            let weak = weak.clone();
            self.window.on_maximize(move || {
                if let Some(window) = weak.upgrade() {
                    let api = window.window();
                    api.set_maximized(!api.is_maximized());
                }
            });
        }

        {
            let weak = weak.clone();
            let state = Rc::clone(&self.state);
            self.window.on_toggled_pin(move || {
                if let Some(window) = weak.upgrade() {
                    toggle_pinned(&window, &state);
                }
            });
        }

        {
            let state = Rc::clone(&self.state);
            self.window.on_drag(move || {
                if let Some(hwnd) = state.hwnd.get() {
                    native_window::start_drag(hwnd);
                }
            });
        }

        {
            let weak = weak.clone();
            let state = Rc::clone(&self.state);
            self.window.on_request_close(move || {
                if let Some(window) = weak.upgrade() {
                    let _ = request_close(&window, &state);
                }
            });
        }

        {
            let weak = weak.clone();
            let state = Rc::clone(&self.state);
            self.window.on_close_hide_to_tray(move || {
                if let Some(window) = weak.upgrade() {
                    choose_hide_to_tray(&window, &state);
                }
            });
        }

        {
            let weak = weak.clone();
            let state = Rc::clone(&self.state);
            self.window.on_close_choose_exit(move || {
                if let Some(window) = weak.upgrade() {
                    // 选择后记录并持久化关闭行为，再进入退出确认。
                    state.persist_close_action(CloseAction::Exit);
                    window.set_close_action_dialog_visible(false);
                    window.set_confirm_exit_visible(true);
                }
            });
        }

        {
            let weak = weak.clone();
            self.window.on_close_cancel(move || {
                if let Some(window) = weak.upgrade() {
                    let _ = apply_close_decision(&window, CloseDecision::Cancel);
                }
            });
        }

        {
            let weak = weak.clone();
            self.window.on_confirm_exit_accept(move || {
                // 确认后直接结束进程；确保窗口仍然存活，避免已销毁的界面触发退出。
                if weak.upgrade().is_some() {
                    exit_now();
                }
            });
        }

        {
            let weak = weak.clone();
            self.window.on_confirm_exit_cancel(move || {
                if let Some(window) = weak.upgrade() {
                    let _ = apply_close_decision(&window, CloseDecision::Cancel);
                }
            });
        }

        // 启动错误页的「打开日志目录」与「退出」不依赖运行期上下文，始终可用。
        self.window.on_startup_error_open_log(open_log_directory);
        self.window.on_startup_error_exit(move || exit_now());
    }

    /// 绑定启动错误页的重试动作：由重试回调执行进程重启。
    ///
    /// 形参 `context`：应用运行期上下文；守卫由上下文持有，重启前取出并释放。
    pub fn bind_startup_error_retry(&self, context: Arc<AppContext>) {
        let weak = self.window.as_weak();
        self.window.on_startup_error_retry(move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            restart_application(&context, &window);
        });
    }

    /// 注册系统关闭请求的处理：标题栏 ✕、Alt+F4 与任务栏关闭都会进入统一关闭流程。
    pub fn install_close_handler(&self) {
        let weak = self.window.as_weak();
        let state = Rc::clone(&self.state);
        self.window.window().on_close_requested(move || {
            let Some(window) = weak.upgrade() else {
                return CloseRequestResponse::HideWindow;
            };
            request_close(&window, &state)
        });
    }

    /// 安装无边框窗口的原生行为；窗口句柄尚未就绪时按固定间隔重试。
    ///
    /// - `min_width`：窗口最小宽度（物理像素）；
    /// - `min_height`：窗口最小高度（物理像素）。
    pub fn setup_native_behaviors(&self, min_width: u32, min_height: u32) {
        attempt_native_behaviors(
            self.window.as_weak(),
            Rc::clone(&self.state),
            min_width,
            min_height,
            0,
        );
    }
}

/// 工作区信息不可用时的窗口宽度回退值（与源初始设计尺寸一致）。
const FALLBACK_WINDOW_WIDTH: u32 = 1200;

/// 工作区信息不可用时的窗口高度回退值。
const FALLBACK_WINDOW_HEIGHT: u32 = 800;

/// 计算初始窗口尺寸：屏幕的 75%×80%，且不小于 1024×680。
///
/// - `screen_width`：显示器宽度（逻辑像素，与返回值同单位）；
/// - `screen_height`：显示器高度（逻辑像素，与返回值同单位）。
///
/// 源 JavaFX `Screen` 使用逻辑像素；调用 [`initial_window_size_scaled`] 时再按 DPI 换算。
pub fn initial_window_size(screen_width: u32, screen_height: u32) -> (u32, u32) {
    (
        (screen_width * 75 / 100).max(MIN_WINDOW_WIDTH),
        (screen_height * 80 / 100).max(MIN_WINDOW_HEIGHT),
    )
}

/// 把 DPI 缩放因子归一为有限正数；非法值按 100%。
///
/// - `scale`：显示器缩放因子（96 DPI = 1.0）。
fn normalized_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

/// 按逻辑像素把数值乘回物理像素（四舍五入并避免 0）。
///
/// - `logical`：逻辑像素值；
/// - `scale`：归一后的 DPI 缩放因子。
fn to_physical(logical: u32, scale: f32) -> u32 {
    ((logical as f64) * (scale as f64))
        .round()
        .max(1.0)
        .min(f64::from(u32::MAX)) as u32
}

/// 计算初始窗口物理尺寸：先把物理屏幕换算为逻辑像素，按源 75%×80% 且不小于
/// 1024×680 求得逻辑窗口尺寸，再乘回 DPI 缩放。
///
/// - `physical_width`：主显示器宽度（物理像素）；
/// - `physical_height`：主显示器高度（物理像素）；
/// - `scale`：DPI 缩放因子（96 DPI = 1.0；非法值按 1.0）。
pub fn initial_window_size_scaled(
    physical_width: u32,
    physical_height: u32,
    scale: f32,
) -> (u32, u32) {
    let scale = normalized_scale(scale);
    let logical_width = ((physical_width as f64) / (scale as f64)).round().max(1.0) as u32;
    let logical_height = ((physical_height as f64) / (scale as f64)).round().max(1.0) as u32;
    let (width, height) = initial_window_size(logical_width, logical_height);
    (to_physical(width, scale), to_physical(height, scale))
}

/// 按指定 DPI 缩放计算原生窗口最小物理尺寸（1024×680 逻辑像素折算）。
///
/// - `scale`：DPI 缩放因子（96 DPI = 1.0；非法值按 1.0）。
pub fn physical_min_window(scale: f32) -> (u32, u32) {
    let scale = normalized_scale(scale);
    (
        to_physical(MIN_WINDOW_WIDTH, scale),
        to_physical(MIN_WINDOW_HEIGHT, scale),
    )
}

/// 返回当前主显示器 DPI 下原生窗口的最小物理尺寸（1024×680 逻辑像素折算）。
///
/// 原生窗口行为层按物理像素保存最小尺寸；200% 缩放时应为 2048×1360，
/// 而不是固定 1024×680，否则窗口可被缩到逻辑 512px 宽造成裁切。
pub fn physical_min_window_size() -> (u32, u32) {
    physical_min_window(native_window::primary_monitor_scale())
}

/// 判断页面编号是否属于启动期页面（加载、许可证、数据库、登录、开发者、启动错误）。
///
/// - `page`：`AppWindow.page` 的当前值。
pub fn is_startup_page(page: i32) -> bool {
    (PAGE_LOADING..=PAGE_STARTUP_ERROR).contains(&page)
}

/// 设置初始窗口尺寸与位置：主显示器 75%×80%，在工作区内居中，且不小于 1024×680（逻辑像素）。
///
/// 需在 `show` 之前调用，避免先显示再调整造成可见跳动；显示器信息不可用时回退
/// 1200×800 逻辑像素（同样按 DPI 折算）。源 JavaFX 以逻辑像素计算，Windows 显示器
/// 查询返回物理像素，因此这里按系统 DPI 先换算逻辑尺寸再乘回物理尺寸。
///
/// - `window`：Slint 顶层窗口。
pub fn apply_initial_window_geometry(window: &slint::Window) {
    // 屏幕尺寸取显示器范围（源 75%×80% 的基准）；Slint 1.19 未暴露显示器 API，
    // 由 native_window 通过 Win32 查询主显示器与系统 DPI。
    let scale = normalized_scale(native_window::primary_monitor_scale());
    let (width, height) = native_window::primary_monitor_size()
        .map(|(screen_width, screen_height)| {
            initial_window_size_scaled(screen_width, screen_height, scale)
        })
        .unwrap_or((
            to_physical(FALLBACK_WINDOW_WIDTH, scale),
            to_physical(FALLBACK_WINDOW_HEIGHT, scale),
        ));
    // 居中于工作区（避开任务栏）；工作区不可用时退回显示器/主屏尺寸。
    let (left, top, area_width, area_height) =
        native_window::primary_work_area().unwrap_or_else(|| {
            let (screen_width, screen_height) = native_window::primary_screen_size();
            (0, 0, screen_width, screen_height)
        });
    let x = left + i32::try_from(area_width.saturating_sub(width) / 2).unwrap_or(0);
    let y = top + i32::try_from(area_height.saturating_sub(height) / 2).unwrap_or(0);

    window.set_size(slint::WindowSize::Physical(slint::PhysicalSize::new(
        width, height,
    )));
    window.set_position(slint::WindowPosition::Physical(
        slint::PhysicalPosition::new(x, y),
    ));
}

/// 恢复并聚焦主窗口（托盘左键单击或菜单「显示主界面」）。
///
/// - `window`：主窗口组件实例。
pub fn show_main_window(window: &AppWindow) {
    let api = window.window();
    api.set_minimized(false);
    if let Err(error) = window.show() {
        error!("显示主窗口失败：{error}");
        return;
    }
    match native_window::window_hwnd(api) {
        Ok(hwnd) => native_window::focus_window(hwnd),
        Err(error) => warn!("获取窗口句柄失败，无法聚焦主窗口：{error}"),
    }
}

/// 统一的进程退出入口：执行统一停机（停止目录监控与 OCR HTTP、合并 WAL）后结束进程。
pub fn exit_now() -> ! {
    crate::shutdown::exit_process()
}

/// 返回日志目录：当前工作目录下的 [`LOG_DIR`]，与日志初始化使用同一相对路径。
pub fn log_directory() -> PathBuf {
    std::env::current_dir()
        .map(|dir| dir.join(LOG_DIR))
        .unwrap_or_else(|_| PathBuf::from(LOG_DIR))
}

/// 显示启动错误页并同步页面动作所依赖的状态。
///
/// 形参 `window`：主窗口组件实例；
/// 形参 `title`：错误标题；
/// 形参 `text`：错误正文；
/// 形参 `retry_enabled`：是否显示「重试」；单实例冲突时没有可释放的守卫，重试无意义。
pub fn show_startup_error(window: &AppWindow, title: &str, text: &str, retry_enabled: bool) {
    window.set_startup_error_title(title.into());
    window.set_startup_error_text(text.into());
    window.set_startup_error_log_path(log_directory().display().to_string().into());
    window.set_startup_error_retry_enabled(retry_enabled);
    window.set_page(PAGE_STARTUP_ERROR);
}

/// 打开日志目录；目录不存在时先创建，失败只记录告警。
fn open_log_directory() {
    let directory = log_directory();
    if let Err(error) = std::fs::create_dir_all(&directory) {
        warn!("创建日志目录失败：{error}");
    }
    if let Err(error) = open::that(&directory) {
        warn!("打开日志目录失败：{error}");
    }
}

/// 重启应用：释放已打开资源与单实例锁后，以当前工作目录启动新进程并退出当前进程。
///
/// 形参 `context`：应用运行期上下文；
/// 形参 `window`：主窗口组件实例，启动失败时用于在页面内提示日志路径。
///
/// 顺序不可交换：新进程启动时会立即探测同一锁文件与服务器端口，若当前进程仍持有资源，
/// 会被误判为「应用已在运行」而再次进入启动错误页。停机在界面线程执行（最多数秒），
/// 成功启动新进程后直接结束当前进程；启动失败时保留错误页供用户重试或打开日志目录。
fn restart_application(context: &AppContext, window: &AppWindow) {
    crate::shutdown::shutdown(context);
    if !context.release_instance_guard() {
        warn!("重启前未持有单实例守卫（可能已释放），继续启动新进程");
    }
    let spawn_result = std::env::current_exe().and_then(|exe| {
        let mut command = std::process::Command::new(exe);
        if let Ok(working_directory) = std::env::current_dir() {
            command.current_dir(working_directory);
        }
        // 透传命令行参数（如 --server-port），避免重试后丢失用户指定的端口。
        command.args(std::env::args_os().skip(1));
        command.spawn().map(|_| ())
    });
    match spawn_result {
        Ok(()) => std::process::exit(0),
        Err(error) => {
            error!("重启应用失败：{error}");
            let log_path = log_directory().display().to_string();
            // 保留原启动错误正文，在其后追加重启失败与日志目录提示。
            let original = window.get_startup_error_text().to_string();
            window
                .set_startup_error_text(restart_failure_text(&original, &error, &log_path).into());
            window.set_startup_error_log_path(log_path.into());
        }
    }
}

/// 构造重启失败正文：保留原启动错误正文，并追加失败原因与日志目录。
///
/// 重复重试失败时先剥离上一次追加的「重启失败…」段落再写入新提示，
/// 避免失败文案在正文中不断叠加。
///
/// 形参 `original`：启动错误页当前正文（可能为空或已含上次失败提示）；
/// 形参 `error`：启动新进程失败的原因；
/// 形参 `log_path`：日志目录绝对路径。
fn restart_failure_text(original: &str, error: &std::io::Error, log_path: &str) -> String {
    let hint = format!("重启失败：{error}\n请查看日志目录：{log_path}");
    // 以上一次追加的失败段落为界截断原正文；若整段都是失败提示则只保留新提示。
    let base = original
        .split_once("\n重启失败：")
        .map_or(original, |(before, _)| before);
    let base = if base.starts_with("重启失败：") {
        ""
    } else {
        base
    };
    if base.is_empty() {
        hint
    } else {
        format!("{base}\n{hint}")
    }
}

/// 切换窗口置顶状态，并同步界面与原生窗口。
///
/// - `window`：主窗口组件实例；
/// - `state`：运行期状态，保存置顶状态与窗口句柄。
fn toggle_pinned(window: &AppWindow, state: &AppState) {
    let pinned = !state.pinned.get();
    state.pinned.set(pinned);
    window.set_pinned(pinned);
    if let Some(hwnd) = state.hwnd.get()
        && let Err(error) = native_window::set_always_on_top(hwnd, pinned)
    {
        warn!("切换窗口置顶失败：{error}");
    }
}

/// 执行一次关闭判定并应用结果。
///
/// - `window`：主窗口组件实例；
/// - `state`：运行期状态，提供已配置的关闭行为。
///
/// 返回给 Slint 的关闭应答：需要保留窗口时返回 `KeepWindowShown`，
/// 隐藏到托盘时返回 `HideWindow` 交由 Slint 完成隐藏。
fn request_close(window: &AppWindow, state: &AppState) -> CloseRequestResponse {
    // 服务就绪前进入的主界面也能在首次关闭时读取持久化配置。
    state.refresh_close_action();
    // 启动期页面（含启动错误页）关闭即退出；主界面占位页起走统一的关闭行为流程。
    let input = if is_startup_page(window.get_page()) {
        CloseInput::StartupPage
    } else {
        CloseInput::MainWindow
    };
    let decision =
        decide_close_with_tray(input, state.close_action.get(), state.tray_available.get());
    apply_close_decision(window, decision)
}

/// 按关闭判定结果执行界面动作。
///
/// - `window`：主窗口组件实例；
/// - `decision`：关闭判定结果。
fn apply_close_decision(window: &AppWindow, decision: CloseDecision) -> CloseRequestResponse {
    match decision {
        // 启动期页面直接退出，无需展示界面。
        CloseDecision::ExitDirect => exit_now(),
        CloseDecision::AskOnce => {
            window.set_close_action_dialog_visible(true);
            CloseRequestResponse::KeepWindowShown
        }
        // 隐藏失败时按统一关闭判定回退为退出确认，避免窗口无响应。
        CloseDecision::HideToTray => match window.hide() {
            Ok(()) => CloseRequestResponse::HideWindow,
            Err(error) => {
                warn!("隐藏到托盘失败，转为退出确认：{error}");
                apply_close_decision(window, decide_close(CloseInput::HideFailed, None))
            }
        },
        CloseDecision::ConfirmExit => {
            window.set_confirm_exit_visible(true);
            CloseRequestResponse::KeepWindowShown
        }
        // 取消关闭：收起所有关闭弹窗并保持窗口显示。
        CloseDecision::Cancel => {
            window.set_close_action_dialog_visible(false);
            window.set_confirm_exit_visible(false);
            CloseRequestResponse::KeepWindowShown
        }
    }
}

/// 执行「最小化到托盘」选择：记录关闭行为并隐藏窗口。
///
/// 托盘不可用时按钮已在界面隐藏，这里仍按托盘感知判定兜底，避免隐藏后无法恢复。
///
/// - `window`：主窗口组件实例；
/// - `state`：运行期状态，记录用户选择的关闭行为并读取托盘可用性。
fn choose_hide_to_tray(window: &AppWindow, state: &AppState) {
    // I13：选择后先写配置再执行。托盘不可用时本次选择仍需持久化——随后回退的退出确认
    // 不改变用户已表达的选择，下次关闭仍按「最小化到托盘」判定。
    state.persist_close_action(CloseAction::HideToTray);
    let decision = decide_close_with_tray(
        CloseInput::MainWindow,
        Some(CloseAction::HideToTray),
        state.tray_available.get(),
    );
    window.set_close_action_dialog_visible(false);
    if decision != CloseDecision::HideToTray {
        let _ = apply_close_decision(window, decision);
        return;
    }
    // 选择已持久化，这里直接隐藏窗口；失败时按统一判定回退退出确认。
    if let Err(error) = window.hide() {
        warn!("隐藏到托盘失败，转为退出确认：{error}");
        let fallback = decide_close(CloseInput::HideFailed, state.close_action.get());
        let _ = apply_close_decision(window, fallback);
    }
}

/// 尝试安装原生窗口行为，成功前按固定间隔重试。
///
/// - `weak`：主窗口弱引用；窗口已释放时停止重试；
/// - `state`：运行期状态，用于记录窗口句柄并同步置顶状态；
/// - `min_width`：窗口最小宽度（物理像素）；
/// - `min_height`：窗口最小高度（物理像素）；
/// - `attempt`：当前是第几次尝试。
fn attempt_native_behaviors(
    weak: Weak<AppWindow>,
    state: Rc<AppState>,
    min_width: u32,
    min_height: u32,
    attempt: u32,
) {
    let Some(window) = weak.upgrade() else {
        return;
    };
    match native_window::install_window_behaviors(window.window(), min_width, min_height) {
        Ok(()) => {
            if let Ok(hwnd) = native_window::window_hwnd(window.window()) {
                state.hwnd.set(Some(hwnd));
                // 安装完成前用户可能已切换置顶，这里补一次同步。
                if state.pinned.get()
                    && let Err(error) = native_window::set_always_on_top(hwnd, true)
                {
                    warn!("恢复窗口置顶状态失败：{error}");
                }
            }
        }
        // 窗口尚未创建时句柄不可用，属于预期内失败，静默等待下一轮。
        Err(_) if attempt + 1 < NATIVE_MAX_ATTEMPTS => {
            slint::Timer::single_shot(NATIVE_RETRY_DELAY, move || {
                attempt_native_behaviors(weak, state, min_width, min_height, attempt + 1);
            });
        }
        Err(error) => error!("安装无边框窗口行为失败：{error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        initial_window_size, initial_window_size_scaled, physical_min_window,
        physical_min_window_size, restart_failure_text,
    };

    #[test]
    fn should_append_restart_failure_to_original_startup_error_text() {
        let error = std::io::Error::other("拒绝访问");
        let text = restart_failure_text("启动过程中发生异常", &error, "C:/app/logs");
        // 原启动错误必须保留，失败原因与日志目录追加在后。
        assert!(text.starts_with("启动过程中发生异常\n"));
        assert!(text.contains("重启失败：拒绝访问"));
        assert!(text.contains("请查看日志目录：C:/app/logs"));

        // 无原正文时只显示重启失败提示，不留前导空行。
        let bare = restart_failure_text("", &error, "C:/app/logs");
        assert!(bare.starts_with("重启失败：拒绝访问"));

        // 重复失败时替换上一段失败提示，正文中只保留一条「重启失败」。
        let second_error = std::io::Error::other("配额不足");
        let again = restart_failure_text(&text, &second_error, "C:/app/logs");
        assert!(again.starts_with("启动过程中发生异常\n重启失败：配额不足"));
        assert_eq!(again.matches("重启失败：").count(), 1);
        assert_eq!(again.matches("请查看日志目录：").count(), 1);
        assert!(!again.contains("拒绝访问"));
        // 整段本来就是失败提示时同样只保留最新一条。
        let bare_again = restart_failure_text(&bare, &second_error, "C:/app/logs");
        assert!(bare_again.starts_with("重启失败：配额不足"));
        assert_eq!(bare_again.matches("重启失败：").count(), 1);
    }

    #[test]
    fn should_size_window_to_source_ratio() {
        assert_eq!(initial_window_size(3200, 2000), (2400, 1600));
        assert_eq!(initial_window_size(1280, 720), (1024, 680));
        // 常规 1080p 屏幕：75%×80% 不触发下限。
        assert_eq!(initial_window_size(1920, 1080), (1440, 864));
    }

    /// 初始窗口按逻辑像素计算后乘 DPI：100/150/200% 下逻辑尺寸一致，
    /// 物理尺寸随缩放放大，1024×680 下限也按逻辑像素保持。
    #[test]
    fn should_scale_initial_window_size_with_dpi() {
        // 100%：物理=逻辑，1920×1080 → 1440×864。
        assert_eq!(initial_window_size_scaled(1920, 1080, 1.0), (1440, 864));
        // 150%：物理 2880×1620 → 逻辑 1920×1080 → 物理 2160×1296。
        assert_eq!(initial_window_size_scaled(2880, 1620, 1.5), (2160, 1296));
        // 200%：物理 3840×2160 → 逻辑 1920×1080 → 物理 2880×1728。
        assert_eq!(initial_window_size_scaled(3840, 2160, 2.0), (2880, 1728));
        // 小屏 + 150%：逻辑 911×512 触发 1024×680 下限 → 物理 1536×1020。
        assert_eq!(initial_window_size_scaled(1366, 768, 1.5), (1536, 1020));
        // 非法/零缩放按 100% 处理，不产生 0 尺寸。
        assert_eq!(initial_window_size_scaled(1920, 1080, 0.0), (1440, 864));
        assert_eq!(
            initial_window_size_scaled(1920, 1080, f32::NAN),
            (1440, 864)
        );
    }

    /// 原生最小窗口尺寸按 DPI 折算为物理像素（100/150/200%）。
    #[test]
    fn should_scale_physical_min_window_with_dpi() {
        assert_eq!(physical_min_window(1.0), (1024, 680));
        assert_eq!(physical_min_window(1.5), (1536, 1020));
        assert_eq!(physical_min_window(2.0), (2048, 1360));
        assert_eq!(physical_min_window(0.0), (1024, 680));
        let (width, height) = physical_min_window_size();
        assert!(width >= 1024 && height >= 680);
    }

    #[test]
    fn should_bind_app_name_to_window_and_startup_pages() {
        let app = include_str!("../ui/app.slint");
        // 应用名由 Rust 从配置 app.name 注入，窗口标题、启动期标题栏与退出确认均读取该属性。
        assert!(app.contains("in property <string> app-name: \"图码通\";"));
        assert_eq!(app.matches("title: root.app-name;").count(), 2);
        assert!(app.contains("app-name: root.app-name;"));
        // 加载页与登录页标题同样来自 app-name，不再硬编码应用名（P-290）。
        for (name, source) in [
            ("loading", include_str!("../ui/pages/loading.slint")),
            ("login", include_str!("../ui/pages/login.slint")),
        ] {
            assert!(
                source.contains("in property <string> app-name;"),
                "{name} 页应接收 app-name"
            );
            assert!(
                source.contains("text: root.app-name;"),
                "{name} 页标题应读取 app-name"
            );
            assert!(!source.contains("\"图码通\""), "{name} 页不得硬编码应用名");
        }
        // 退出确认、加载页与登录页均由根应用名注入。
        assert!(app.matches("app-name: root.app-name;").count() >= 3);
    }

    #[test]
    fn should_expose_startup_error_actions_in_ui() {
        let page = include_str!("../ui/pages/startup_error.slint");
        for expected in [
            "callback retry();",
            "callback open-log-dir();",
            "callback exit();",
            "text: \"重试\"",
            "text: \"打开日志目录\"",
            "text: \"退出\"",
        ] {
            assert!(page.contains(expected), "启动错误页缺少：{expected}");
        }
        let app = include_str!("../ui/app.slint");
        assert!(app.contains("root.startup-error-retry();"));
        assert!(app.contains("root.startup-error-open-log();"));
        assert!(app.contains("root.startup-error-exit();"));
        assert!(app.contains("retry-enabled: root.startup-error-retry-enabled"));
    }
}
