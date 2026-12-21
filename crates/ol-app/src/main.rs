//! Opti-Label 桌面端入口：创建无边框主窗口，安装原生窗口行为与系统托盘后进入事件循环。

mod app;
mod close_handler;
mod native_window;
mod theme;
mod tray;

use std::process::ExitCode;

use slint::ComponentHandle;

use app::{AppWindowUi, PAGE_LOADING};

/// 窗口最小宽度（逻辑像素），同时作为原生窗口最小尺寸。
const MIN_WINDOW_WIDTH: u32 = 1024;

/// 窗口最小高度（逻辑像素），同时作为原生窗口最小尺寸。
const MIN_WINDOW_HEIGHT: u32 = 680;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("启动失败：{error}");
            ExitCode::FAILURE
        }
    }
}

/// 创建主窗口、安装窗口行为与托盘并运行 Slint 事件循环。
///
/// 返回 `slint::PlatformError` 表示窗口创建、显示或事件循环运行失败。
fn run() -> Result<(), slint::PlatformError> {
    let ui = AppWindowUi::new()?;
    ui.window().set_page(PAGE_LOADING);
    ui.bind_callbacks();
    ui.install_close_handler();
    ui.show()?;
    // 窗口句柄通常在首轮事件循环后才可用，安装失败时内部会自动重试。
    ui.setup_native_behaviors(MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT);

    // 托盘句柄必须存活到事件循环结束，否则系统托盘图标会被立即移除。
    let _tray = install_tray(&ui);

    // 隐藏到托盘后没有可见窗口，必须使用「直到显式退出」的事件循环，否则程序会自行结束。
    slint::run_event_loop_until_quit()
}

/// 安装系统托盘：左键或「显示主界面」恢复窗口，「退出」清理后直接退出进程。
///
/// - `ui`：主窗口句柄，用于创建弱引用。
///
/// 托盘不可用时返回 `None`，程序继续以普通窗口方式运行。
fn install_tray(ui: &AppWindowUi) -> Option<tray::Tray> {
    let weak = ui.window().as_weak();
    let show_cb = move || {
        let weak = weak.clone();
        // 托盘事件在窗口消息循环中触发，通过事件循环队列切回 Slint 界面线程执行显示。
        if let Err(error) = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                app::show_main_window(&window);
            }
        }) {
            eprintln!("恢复主窗口失败：{error}");
        }
    };
    // 菜单「退出」按托盘退出语义直接结束进程，不经过关闭行为弹窗。
    tray::install(show_cb, move || {
        app::exit_now();
    })
}
