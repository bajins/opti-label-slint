//! Opti-Label 桌面端入口：创建 Slint 主窗口、切换到加载页并进入事件循环。

mod app;
mod theme;

use std::process::ExitCode;

use app::AppWindowUi;

/// 加载页在 `AppWindow.page` 中的编号。
const PAGE_LOADING: i32 = 0;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("启动失败：{error}");
            ExitCode::FAILURE
        }
    }
}

/// 创建主窗口、设置初始页面并运行 Slint 事件循环。
///
/// 返回 `slint::PlatformError` 表示窗口创建、显示或事件循环运行失败。
fn run() -> Result<(), slint::PlatformError> {
    let ui = AppWindowUi::new()?;
    ui.window().set_page(PAGE_LOADING);
    ui.show()?;
    slint::run_event_loop()
}
