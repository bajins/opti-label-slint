//! Opti-Label 桌面端入口：初始化日志与单实例守卫，创建无边框主窗口，
//! 先显示加载页再在后台执行启动判定（许可证 → 数据库 → 管理员 → 服务装配），
//! 安装系统托盘后进入事件循环。

mod about;
mod app;
mod close_handler;
mod com;
mod combo;
mod context;
mod context_menu;
mod countdown;
pub mod designer;
mod dialog;
mod discovery_services;
mod image_preview;
mod native_window;
mod nav;
mod ocr_services;
mod page_host;
mod pages;
mod ports;
mod print_services;
mod session;
mod shell;
mod shutdown;
mod slint_ids;
mod startup;
mod table;
mod tasks;
mod theme;
mod toast;
mod tray;
mod webview2;
mod winspool;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use ol_core::config::load_config;
use ol_core::fingerprint::collect_hardware_fingerprint;
use ol_core::logging::init_logging;
use ol_core::perf;
use ol_core::single_instance::{InstanceError, try_acquire};
use slint::ComponentHandle;
use tracing::warn;

use app::{AppWindowUi, PAGE_LOADING};
use context::build_context;
use pages::StartupController;

/// 应用数据目录，与源项目保持一致。
const DATA_DIR: &str = "data";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // 最外层兜底：日志可能尚未初始化或初始化失败，标准错误是唯一可靠出口。
            eprintln!("启动失败：{error}");
            ExitCode::FAILURE
        }
    }
}

/// 初始化日志、创建设置并运行主窗口事件循环。
///
/// 返回 `Err(String)` 表示窗口创建、显示、上下文初始化或事件循环运行失败。
fn run() -> Result<(), String> {
    perf::init();
    perf::mark("process_start");
    // 硬件指纹采集走 WMI（约 40ms）：与日志、配置、窗口创建并行，最后在装配上下文前汇合。
    let fingerprint_handle = std::thread::Builder::new()
        .name("fingerprint".to_owned())
        .spawn(collect_hardware_fingerprint)
        .ok();
    let data_dir = PathBuf::from(DATA_DIR);
    {
        let _perf = perf::scope("startup.logging");
        // 日志初始化失败不阻断启动：界面仍可运行，错误输出到标准错误流。
        if let Err(error) = init_logging(&app::log_directory(), false) {
            // 日志初始化失败时订阅者未就绪，只能用标准错误报告原因。
            eprintln!("初始化日志失败：{error}");
        }
    }

    let (config, app_name, preferences) = {
        let _perf = perf::scope("startup.config");
        let cli_port = parse_server_port_arg(std::env::args().skip(1));
        let env_port = std::env::var("OPTILABEL_SERVER_PORT").ok();
        let config = load_config(&data_dir, cli_port, env_port.as_deref());
        // 托盘提示使用配置中的应用名称；config 随后移交 build_context，先取出避免借用失效。
        let app_name = config.app.name.clone();
        let preferences = theme::load_preferences(&data_dir);
        (config, app_name, preferences)
    };

    let ui = {
        let _perf = perf::scope("startup.window_new");
        AppWindowUi::new().map_err(|error| error.to_string())?
    };
    {
        let _perf = perf::scope("startup.ui_bind");
        // 应用名来自配置（app.name）：窗口标题、启动期标题栏与关闭确认在首帧前读取。
        ui.window().set_app_name(app_name.as_str().into());
        // 主题偏好在首帧前应用，避免启动期闪烁。
        theme::apply_preferences(ui.window(), &preferences);
        ui.window().set_page(PAGE_LOADING);
        ui.bind_callbacks();
        // 表格右键菜单全局桥接注册一次，由各页面的分页表格复用。
        table::bind_menu(ui.window().as_weak());
        ui.install_close_handler();
    }

    // 单实例守卫由运行期上下文持有（重试路径取出并释放后启动新进程）。
    let guard = {
        let _perf = perf::scope("startup.single_instance");
        match try_acquire(&data_dir.join("optilabel.lock"), config.server.port) {
            Ok(guard) => guard,
            Err(InstanceError::AlreadyRunning) => {
                // 没有可释放的守卫：重试无意义，隐藏重试并仅提供日志目录与退出。
                app::show_startup_error(
                    ui.window(),
                    "应用已在运行",
                    &InstanceError::AlreadyRunning.to_string(),
                    false,
                );
                // 初始尺寸与居中在显示前设置，避免先以默认尺寸显示再跳变。
                app::apply_initial_window_geometry(ui.window().window());
                ui.show().map_err(|error| error.to_string())?;
                let (min_width, min_height) = app::physical_min_window_size();
                ui.setup_native_behaviors(min_width, min_height);
                return slint::run_event_loop_until_quit().map_err(|error| error.to_string());
            }
        }
    };

    // 等待并行采集的硬件指纹（失败或线程异常时回退为同步采集）。
    let fingerprint = {
        let _perf = perf::scope("startup.fingerprint_join");
        fingerprint_handle
            .and_then(|handle| handle.join().ok())
            .unwrap_or_else(collect_hardware_fingerprint)
    };
    let context = {
        let _perf = perf::scope("startup.context_build");
        build_context(config, data_dir, fingerprint).map_err(|error| error.to_string())?
    };
    {
        let _perf = perf::scope("startup.context_install");
        // 守卫移入上下文：启动错误页的重试回调取出并释放文件锁后启动新进程。
        context.store_instance_guard(guard);
        // 停机上下文随装配成功一次性安装：此后所有退出路径统一停止监控与 HTTP 服务并合并 WAL。
        shutdown::install(Arc::clone(&context));
        // 启动错误页重试需要上下文以取出单实例守卫；页面的其他动作已在 bind_callbacks 绑定。
        ui.bind_startup_error_retry(Arc::clone(&context));
        // 系统配置服务稍后才就绪，这里先挂接单元格，服务就绪时由控制器刷新关闭行为。
        ui.attach_system_config(Arc::clone(&context.system_config));
    }
    let controller = {
        let _perf = perf::scope("startup.controller_wire");
        let controller = StartupController::new(&ui, context, preferences);
        controller.wire();
        controller
    };
    // 后台启动判定与首帧渲染并行：在窗口显示前投递，结果由界面线程轮询回收。
    controller.start();
    perf::mark("startup_task_started");

    {
        let _perf = perf::scope("startup.window_show");
        // 初始尺寸与居中在显示前设置，避免先以默认尺寸显示再跳变。
        app::apply_initial_window_geometry(ui.window().window());
        ui.show().map_err(|error| error.to_string())?;
        // 窗口句柄通常在首轮事件循环后才可用，安装失败时内部会自动重试。
        let (min_width, min_height) = app::physical_min_window_size();
        ui.setup_native_behaviors(min_width, min_height);
    }
    perf::mark("window_shown");

    // 托盘句柄必须存活到事件循环结束，否则系统托盘图标会被立即移除。
    let tray = {
        let _perf = perf::scope("startup.tray_install");
        install_tray(&ui, &app_name)
    };
    // 托盘不可用时界面隐藏「最小化到托盘」，关闭流程回退为退出确认。
    ui.set_tray_available(tray.is_some());
    let _tray = tray;
    // 控制器持有界面回调；单实例守卫由上下文持有直到进程结束。
    let _controller = controller;
    perf::mark("event_loop_start");
    // 隐藏到托盘后没有可见窗口，必须使用「直到显式退出」的事件循环，否则程序会自行结束。
    slint::run_event_loop_until_quit().map_err(|error| error.to_string())
}

/// 解析 `--server-port <port>` 与 `--server-port=<port>` 命令行参数。
///
/// 非法值（非数字、0、越界）会被忽略并继续查找后续参数。
///
/// 形参 `args`：跳过程序名后的命令行参数。
fn parse_server_port_arg(mut args: impl Iterator<Item = String>) -> Option<u16> {
    while let Some(argument) = args.next() {
        if let Some(value) = argument.strip_prefix("--server-port=") {
            if let Some(port) = valid_port(value) {
                return Some(port);
            }
        } else if argument == "--server-port"
            && let Some(value) = args.next()
            && let Some(port) = valid_port(&value)
        {
            return Some(port);
        }
    }
    None
}

/// 把命令行端口文本解析为合法端口；0 与非法值返回 `None`。
///
/// 形参 `value`：命令行中的端口文本。
fn valid_port(value: &str) -> Option<u16> {
    value.trim().parse::<u16>().ok().filter(|port| *port != 0)
}

/// 安装系统托盘：左键或「显示主界面」恢复窗口，「退出」清理后直接退出进程。
///
/// - `ui`：主窗口句柄，用于创建弱引用；
/// - `app_name`：托盘图标悬停提示（配置 `app.name`）。
///
/// 托盘不可用时返回 `None`，程序继续以普通窗口方式运行。
fn install_tray(ui: &AppWindowUi, app_name: &str) -> Option<tray::Tray> {
    let weak = ui.window().as_weak();
    let show_cb = move || {
        let weak = weak.clone();
        // 托盘事件在窗口消息循环中触发，通过事件循环队列切回 Slint 界面线程执行显示。
        if let Err(error) = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                app::show_main_window(&window);
            }
        }) {
            warn!("恢复主窗口失败：{error}");
        }
    };
    // 菜单「退出」按托盘退出语义直接结束进程，不经过关闭行为弹窗。
    tray::install(
        show_cb,
        move || {
            app::exit_now();
        },
        app_name,
    )
}
