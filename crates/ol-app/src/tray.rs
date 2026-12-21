//! 系统托盘：菜单「显示主界面」「退出」，左键单击恢复主窗口。
//!
//! 托盘依赖 Windows 消息循环；图标或菜单创建失败时静默跳过，不影响主窗口运行。
//! 托盘事件在创建托盘的主线程上触发，回调内部再通过 Slint 事件循环执行界面操作。

/// Windows 平台实现。
#[cfg(windows)]
mod platform {
    use std::sync::{Arc, Mutex};

    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    /// 菜单项标识：显示主界面。
    const MENU_ID_SHOW: &str = "show";

    /// 菜单项标识：退出程序。
    const MENU_ID_EXIT: &str = "exit";

    /// 托盘图标边长（像素）。
    const ICON_SIZE: u32 = 32;

    /// 托盘事件处理器共享的闭包；包装为互斥锁以满足事件处理器的 `Send + Sync` 约束。
    type SharedCallback = Arc<Mutex<Box<dyn Fn() + Send>>>;

    /// 托盘句柄：持有图标、菜单与菜单项，保证整个进程生命周期内不被释放。
    pub struct Tray {
        /// 托盘图标本身；释放后图标从系统托盘消失。
        _icon: TrayIcon,
        /// 右键菜单；与图标内部持有的克隆共同维持菜单存活。
        _menu: Menu,
        /// 「显示主界面」菜单项。
        _show_item: MenuItem,
        /// 「退出」菜单项。
        _exit_item: MenuItem,
    }

    /// 安装系统托盘。
    ///
    /// - `show_cb`：左键单击托盘图标或选择「显示主界面」时调用；
    /// - `exit_cb`：选择「退出」时调用。
    ///
    /// 图标或菜单创建失败时返回 `None`，不向外抛出错误。
    pub fn install(
        show_cb: impl Fn() + Send + 'static,
        exit_cb: impl Fn() + Send + 'static,
    ) -> Option<Tray> {
        let icon = build_icon()?;
        let show_item = MenuItem::with_id(MENU_ID_SHOW, "显示主界面", true, None);
        let exit_item = MenuItem::with_id(MENU_ID_EXIT, "退出", true, None);
        let menu = Menu::new();
        menu.append_items(&[&show_item, &exit_item]).ok()?;

        // 左键单击只恢复窗口，不弹出菜单；右键沿用默认行为弹出菜单。
        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_tooltip("图码通")
            .with_icon(icon)
            .with_menu_on_left_click(false)
            .build()
            .ok()?;

        let show: SharedCallback = Arc::new(Mutex::new(Box::new(show_cb)));
        let exit: SharedCallback = Arc::new(Mutex::new(Box::new(exit_cb)));

        let show_for_click = Arc::clone(&show);
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                call_callback(&show_for_click);
            }
        }));

        let show_for_menu = Arc::clone(&show);
        let exit_for_menu = Arc::clone(&exit);
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            let id = event.id().as_ref();
            if id == MENU_ID_SHOW {
                call_callback(&show_for_menu);
            } else if id == MENU_ID_EXIT {
                call_callback(&exit_for_menu);
            }
        })));

        Some(Tray {
            _icon: tray_icon,
            _menu: menu,
            _show_item: show_item,
            _exit_item: exit_item,
        })
    }

    /// 调用托盘事件共享闭包。
    ///
    /// - `callback`：托盘事件共享的闭包；互斥锁中毒时仍取回内部闭包继续执行，
    ///   避免一次异常导致托盘操作永久失效。
    fn call_callback(callback: &SharedCallback) {
        match callback.lock() {
            Ok(callback) => callback(),
            Err(poisoned) => (poisoned.into_inner())(),
        }
    }

    /// 生成 32×32 的圆形托盘图标：蓝色圆盘加白色中心点，不依赖外部资源文件。
    fn build_icon() -> Option<Icon> {
        /// 图标圆心坐标（32px 画布）。
        const CENTER: f32 = 15.5;
        /// 中心白点半径（像素）。
        const INNER_RADIUS: f32 = 7.0;
        /// 外圈主色圆盘半径（像素）。
        const OUTER_RADIUS: f32 = 15.0;
        let mut rgba = Vec::with_capacity((ICON_SIZE * ICON_SIZE * 4) as usize);
        for y in 0..ICON_SIZE {
            for x in 0..ICON_SIZE {
                let dx = x as f32 - CENTER;
                let dy = y as f32 - CENTER;
                let distance = (dx * dx + dy * dy).sqrt();
                // 中心白点保证小尺寸下仍可辨识，外圈使用应用主色。
                let pixel = if distance <= INNER_RADIUS {
                    [0xff, 0xff, 0xff, 0xff]
                } else if distance <= OUTER_RADIUS {
                    [0x09, 0x69, 0xda, 0xff]
                } else {
                    [0x00, 0x00, 0x00, 0x00]
                };
                rgba.extend_from_slice(&pixel);
            }
        }
        Icon::from_rgba(rgba, ICON_SIZE, ICON_SIZE).ok()
    }
}

/// 非 Windows 平台不提供托盘能力。
#[cfg(not(windows))]
mod platform {
    /// 占位类型，保持接口在非 Windows 平台一致。
    pub struct Tray;

    /// 非 Windows 平台始终返回 `None`。
    ///
    /// - `_show_cb`：显示主界面回调（未使用）；
    /// - `_exit_cb`：退出回调（未使用）。
    pub fn install(
        _show_cb: impl Fn() + Send + 'static,
        _exit_cb: impl Fn() + Send + 'static,
    ) -> Option<Tray> {
        None
    }
}

pub use platform::{Tray, install};
