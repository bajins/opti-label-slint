//! 主窗口的 Rust 侧封装：集中创建 Slint 组件实例，并提供显示与句柄访问入口。

use slint::{ComponentHandle, PlatformError};

slint::include_modules!();

/// 应用主窗口句柄，持有 Slint 生成的强引用组件实例。
pub struct AppWindowUi {
    window: AppWindow,
}

impl AppWindowUi {
    /// 创建主窗口实例。
    ///
    /// 返回 `PlatformError` 表示 Slint 后端初始化或窗口创建失败。
    pub fn new() -> Result<Self, PlatformError> {
        Ok(Self {
            window: AppWindow::new()?,
        })
    }

    /// 显示主窗口。
    ///
    /// 返回 `PlatformError` 表示窗口显示失败。
    pub fn show(&self) -> Result<(), PlatformError> {
        self.window.show()
    }

    /// 返回内部 Slint 组件句柄，供属性设置与回调绑定使用。
    pub fn window(&self) -> &AppWindow {
        &self.window
    }
}
