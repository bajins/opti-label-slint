//! 无边框主窗口的原生行为：标题栏拖动、8px 边缘缩放、最小尺寸约束、置顶与聚焦。
//!
//! Slint 的窗口 API 不暴露拖动与置顶，这里用 Windows 子类化处理相关消息；
//! 所有 Win32 调用集中在本模块，其余模块只使用本模块导出的安全封装。

#![allow(unsafe_code)]

use std::time::Instant;

/// 原生窗口层捕获的鼠标按键（仅用于登录页开发者隐藏手势）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeMouseButton {
    /// 左键。
    Left,
    /// 右键。
    Right,
}

/// 一次已配对的鼠标释放事件；`at` 为释放发生时刻，供手势间隔判定。
#[derive(Debug, Clone, Copy)]
pub struct NativeMouseClick {
    /// 按键。
    pub button: NativeMouseButton,
    /// 释放时刻。
    pub at: Instant,
}

/// Windows 平台实现。
#[cfg(windows)]
mod platform {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};
    use std::time::Instant;

    use ol_core::error::AppError;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use tracing::warn;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DwmSetWindowAttribute,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    };
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, GetWindowRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT,
        HTCAPTION, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HWND_NOTOPMOST, HWND_TOPMOST,
        IsZoomed, MINMAXINFO, SM_CXSCREEN, SM_CYSCREEN, SWP_NOMOVE, SWP_NOSIZE, SendMessageW,
        SetForegroundWindow, SetWindowPos, WM_GETMINMAXINFO, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
        WM_LBUTTONUP, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN,
        WM_RBUTTONUP,
    };

    use super::{NativeMouseButton, NativeMouseClick};

    /// 窗口子类化标识；单窗口应用使用固定值即可。
    const SUBCLASS_ID: usize = 0x0F1A_0001;

    /// 边缘缩放判定宽度（物理像素，暂不随 DPI 缩放）。
    const RESIZE_BORDER: i32 = 8;

    /// 窗口最小宽度（物理像素）；由安装函数写入。
    static MIN_WIDTH: AtomicU32 = AtomicU32::new(1024);

    /// 窗口最小高度（物理像素）；由安装函数写入。
    static MIN_HEIGHT: AtomicU32 = AtomicU32::new(680);

    /// 已按下按钮：0 无、1 左键、2 右键；释放时只有同键才生成点击。
    static PRESSED_BUTTON: AtomicU8 = AtomicU8::new(0);

    /// 窗口过程捕获、等待根轮询消费的鼠标释放队列（上限 64，防止异常无界增长）。
    static MOUSE_QUEUE: Mutex<VecDeque<NativeMouseClick>> = Mutex::new(VecDeque::new());

    /// 队列上限。
    const MOUSE_QUEUE_CAP: usize = 64;

    /// 把原始句柄整数转换为 windows 库的 `HWND` 包装类型。
    ///
    /// - `hwnd`：`raw-window-handle` 暴露的窗口句柄整数值。
    fn hwnd_from_isize(hwnd: isize) -> HWND {
        HWND(hwnd as *mut core::ffi::c_void)
    }

    /// 提取 Slint 窗口对应的原生 HWND。
    ///
    /// - `window`：Slint 顶层窗口；窗口尚未创建或后端不支持时返回错误。
    pub fn window_hwnd(window: &slint::Window) -> Result<isize, AppError> {
        let handle = window.window_handle();
        let raw = handle
            .window_handle()
            .map_err(|error| AppError::internal(format!("无法获取原生窗口句柄：{error}")))?;
        match raw.as_raw() {
            RawWindowHandle::Win32(win32) => Ok(win32.hwnd.get()),
            _ => Err(AppError::internal(
                "当前窗口不是 Win32 窗口，无法安装原生窗口行为",
            )),
        }
    }

    /// 返回主屏分辨率（物理像素）；查询失败时回退 1920×1080。
    pub fn primary_screen_size() -> (u32, u32) {
        let width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        if width > 0 && height > 0 {
            (width as u32, height as u32)
        } else {
            (1920, 1080)
        }
    }

    /// 返回主显示器工作区（物理像素，排除任务栏）：(left, top, width, height)。
    ///
    /// 窗口创建前无法确定所在显示器，按源 `Screen.getPrimary().getVisualBounds()` 语义
    /// 取主显示器；查询失败时返回 `None`，由调用方回退固定尺寸。
    pub fn primary_work_area() -> Option<(i32, i32, u32, u32)> {
        let (_, work) = primary_monitor_rects()?;
        let width = u32::try_from(work.right - work.left).ok()?;
        let height = u32::try_from(work.bottom - work.top).ok()?;
        Some((work.left, work.top, width, height))
    }

    /// 返回主显示器分辨率（物理像素）；窗口创建前取主显示器，查询失败返回 `None`。
    pub fn primary_monitor_size() -> Option<(u32, u32)> {
        let (monitor, _) = primary_monitor_rects()?;
        let width = u32::try_from(monitor.right - monitor.left).ok()?;
        let height = u32::try_from(monitor.bottom - monitor.top).ok()?;
        Some((width, height))
    }

    /// 返回系统 DPI 缩放因子（96 DPI = 1.0）；查询失败回退 1.0。
    ///
    /// 源 JavaFX `Screen` 尺寸为逻辑像素，Rust 以物理像素计算 75%×80% 与 1024×680
    /// 下限时需先除以此因子再乘回，避免高 DPI 下窗口过大。
    pub fn primary_monitor_scale() -> f32 {
        // SAFETY: GetDpiForSystem 无参数且无副作用，返回系统 DPI（失败时为 0）。
        let dpi = unsafe { GetDpiForSystem() };
        if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
    }

    /// 查询主显示器的监视器范围与工作区范围。
    ///
    /// 返回 `(rcMonitor, rcWork)`；无显示器或查询失败时返回 `None`。
    fn primary_monitor_rects() -> Option<(RECT, RECT)> {
        // SAFETY: 无副作用的位置查询；坐标 (0,0) 配默认标志总是返回主显示器句柄。
        let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: info 为合法的 MONITORINFO 且已写入 cbSize；成功时系统只写入该结构。
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return None;
        }
        Some((info.rcMonitor, info.rcWork))
    }

    /// 为无边框窗口恢复 Windows 11 圆角（DWM 属性 33，`DWMWCP_ROUND`）。
    ///
    /// 旧版 Windows 不支持该属性时返回错误，由调用方记录后继续运行。
    ///
    /// - `hwnd`：目标窗口句柄。
    pub fn set_rounded_corners(hwnd: isize) -> Result<(), AppError> {
        let preference = DWMWCP_ROUND;
        // SAFETY: 窗口句柄来自 Slint 顶层窗口；属性指针指向本栈上的 4 字节枚举值，
        // 长度与 DWM 期望的 DWM_WINDOW_CORNER_PREFERENCE 一致，调用期间保持有效。
        unsafe {
            DwmSetWindowAttribute(
                hwnd_from_isize(hwnd),
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &preference as *const DWM_WINDOW_CORNER_PREFERENCE as *const core::ffi::c_void,
                std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            )
            .map_err(|error| AppError::internal(format!("设置窗口圆角失败：{error}")))
        }
    }

    /// 安装无边框窗口行为：子类化窗口以处理边缘缩放与最小尺寸约束。
    ///
    /// - `window`：Slint 顶层窗口；
    /// - `min_width`：窗口最小宽度（物理像素）；
    /// - `min_height`：窗口最小高度（物理像素）。
    pub fn install_window_behaviors(
        window: &slint::Window,
        min_width: u32,
        min_height: u32,
    ) -> Result<(), AppError> {
        let hwnd = window_hwnd(window)?;
        MIN_WIDTH.store(min_width, Ordering::Relaxed);
        MIN_HEIGHT.store(min_height, Ordering::Relaxed);
        // 子类化回调会先于 winit 的窗口过程处理消息，卸载由系统在窗口销毁时完成。
        let installed = unsafe {
            SetWindowSubclass(hwnd_from_isize(hwnd), Some(subclass_proc), SUBCLASS_ID, 0)
        };
        if installed.as_bool() {
            // 圆角只影响视觉：旧系统或禁用了 DWM 组合时记录后继续，不影响窗口可用性。
            if let Err(error) = set_rounded_corners(hwnd) {
                warn!("设置窗口圆角失败（系统可能不支持 DWM 圆角）：{error}");
            }
            Ok(())
        } else {
            Err(AppError::internal("安装窗口子类化失败"))
        }
    }

    /// 让系统进入原生窗口拖动循环。
    ///
    /// - `hwnd`：目标窗口句柄。
    pub fn start_drag(hwnd: isize) {
        unsafe {
            let _ = ReleaseCapture();
            // 发送非客户区左键按下消息，由系统接管后续移动与释放。
            SendMessageW(
                hwnd_from_isize(hwnd),
                WM_NCLBUTTONDOWN,
                Some(WPARAM(HTCAPTION as usize)),
                Some(LPARAM(0)),
            );
        }
    }

    /// 设置或取消窗口置顶。
    ///
    /// - `hwnd`：目标窗口句柄；
    /// - `top`：`true` 表示置顶，`false` 表示取消置顶。
    pub fn set_always_on_top(hwnd: isize, top: bool) -> Result<(), AppError> {
        let insert_after = if top { HWND_TOPMOST } else { HWND_NOTOPMOST };
        unsafe {
            SetWindowPos(
                hwnd_from_isize(hwnd),
                Some(insert_after),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            )
            .map_err(|error| AppError::internal(format!("设置窗口置顶失败：{error}")))
        }
    }

    /// 把窗口带到前台并聚焦。
    ///
    /// - `hwnd`：目标窗口句柄；系统可能因前台权限限制忽略该请求。
    pub fn focus_window(hwnd: isize) {
        // SetForegroundWindow 失败只表示系统拒绝抢焦点，窗口仍可用，无需向上报错。
        let _ = unsafe { SetForegroundWindow(hwnd_from_isize(hwnd)) };
    }

    /// 取出窗口过程捕获的全部鼠标释放事件（保持发生顺序）。
    ///
    /// 返回值为空表示没有新点击；调用方应在登录页之外丢弃这些事件，避免旧手势在
    /// 重新进入登录页时被消费。
    pub fn take_mouse_clicks() -> Vec<NativeMouseClick> {
        MOUSE_QUEUE
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default()
    }

    /// 把一次已配对的鼠标释放事件放入队列。
    ///
    /// - `button`：释放的按键。
    fn push_mouse_click(button: NativeMouseButton) {
        let Ok(mut queue) = MOUSE_QUEUE.lock() else {
            return;
        };
        if queue.len() < MOUSE_QUEUE_CAP {
            queue.push_back(NativeMouseClick {
                button,
                at: Instant::now(),
            });
        }
    }

    /// 子类化回调：叠加边缘命中测试与最小尺寸约束，其余消息交给默认处理。
    ///
    /// 鼠标消息只记录按下/释放配对；不消费消息，点击仍正常交给 Slint。
    ///
    /// - `hwnd`：被处理的窗口句柄；
    /// - `message`：窗口消息编号；
    /// - `wparam`：消息附加参数；
    /// - `lparam`：消息附加参数，`WM_GETMINMAXINFO` 时指向 `MINMAXINFO`。
    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _subclass_id: usize,
        _reference_data: usize,
    ) -> LRESULT {
        match message {
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                PRESSED_BUTTON.store(1, Ordering::Relaxed);
            }
            WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => {
                PRESSED_BUTTON.store(2, Ordering::Relaxed);
            }
            WM_LBUTTONUP => {
                // 只有释放键与最近按下键一致时才生成一次完整点击；不一致的释放
                // 不清除按下状态（源 pressedButton 配对语义）。
                if PRESSED_BUTTON
                    .compare_exchange(1, 0, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    push_mouse_click(NativeMouseButton::Left);
                }
            }
            WM_RBUTTONUP => {
                if PRESSED_BUTTON
                    .compare_exchange(2, 0, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    push_mouse_click(NativeMouseButton::Right);
                }
            }
            WM_NCHITTEST => {
                let hit = unsafe { hit_test_resize_border(hwnd, lparam) };
                if hit != 0 {
                    return LRESULT(hit as isize);
                }
            }
            WM_GETMINMAXINFO => {
                // 先让 winit 写入按 DPI 折算的尺寸约束，再叠加本应用的物理像素下限。
                let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
                let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                let min_width = MIN_WIDTH.load(Ordering::Relaxed) as i32;
                let min_height = MIN_HEIGHT.load(Ordering::Relaxed) as i32;
                info.ptMinTrackSize.x = info.ptMinTrackSize.x.max(min_width);
                info.ptMinTrackSize.y = info.ptMinTrackSize.y.max(min_height);
                return result;
            }
            _ => {}
        }
        unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
    }

    /// 在窗口未最大化时判定光标是否位于 8px 边缘。
    ///
    /// - `hwnd`：目标窗口句柄；
    /// - `lparam`：`WM_NCHITTEST` 自带的屏幕坐标；为 0 时回退到当前光标位置。
    ///
    /// 返回对应的 `HT*` 命中值；0 表示不在边缘，应交给默认命中测试。
    unsafe fn hit_test_resize_border(hwnd: HWND, lparam: LPARAM) -> u32 {
        if unsafe { IsZoomed(hwnd) }.as_bool() {
            return 0;
        }
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return 0;
        }
        // 优先使用消息附带的屏幕坐标；合成消息没有坐标时才读取当前光标位置。
        let point = match screen_point_from_lparam(lparam) {
            Some(point) => point,
            None => {
                let mut cursor = POINT::default();
                if unsafe { GetCursorPos(&mut cursor) }.is_err() {
                    return 0;
                }
                cursor
            }
        };
        // 光标不在窗口内时不参与边缘命中，避免拖动缩放过程中方向被误切换。
        if point.x < rect.left
            || point.x >= rect.right
            || point.y < rect.top
            || point.y >= rect.bottom
        {
            return 0;
        }
        let near_left = point.x < rect.left + RESIZE_BORDER;
        let near_right = point.x >= rect.right - RESIZE_BORDER;
        let near_top = point.y < rect.top + RESIZE_BORDER;
        let near_bottom = point.y >= rect.bottom - RESIZE_BORDER;
        match (near_left, near_right, near_top, near_bottom) {
            (true, _, true, _) => HTTOPLEFT,
            (_, true, true, _) => HTTOPRIGHT,
            (true, _, _, true) => HTBOTTOMLEFT,
            (_, true, _, true) => HTBOTTOMRIGHT,
            (true, _, _, _) => HTLEFT,
            (_, true, _, _) => HTRIGHT,
            (_, _, true, _) => HTTOP,
            (_, _, _, true) => HTBOTTOM,
            _ => 0,
        }
    }

    /// 从 `WM_NCHITTEST` 的 `lparam` 中解包屏幕坐标。
    ///
    /// - `lparam`：低 16 位为 x、高 16 位为 y；为 0 表示没有携带坐标。
    ///
    /// 坐标按 16 位有符号数解释，支持位于主屏左侧或上方的负坐标显示器。
    fn screen_point_from_lparam(lparam: LPARAM) -> Option<POINT> {
        if lparam.0 == 0 {
            return None;
        }
        let raw = lparam.0 as u32;
        let x = (raw & 0xFFFF) as u16 as i16 as i32;
        let y = ((raw >> 16) & 0xFFFF) as u16 as i16 as i32;
        Some(POINT { x, y })
    }

    #[cfg(test)]
    mod tests {
        use super::{NativeMouseButton, push_mouse_click, take_mouse_clicks};

        #[test]
        fn should_queue_and_drain_native_mouse_clicks() {
            let _ = take_mouse_clicks();
            push_mouse_click(NativeMouseButton::Right);
            push_mouse_click(NativeMouseButton::Left);
            let clicks = take_mouse_clicks();
            assert_eq!(clicks.len(), 2);
            assert_eq!(clicks[0].button, NativeMouseButton::Right);
            assert_eq!(clicks[1].button, NativeMouseButton::Left);
            assert!(take_mouse_clicks().is_empty());
        }
    }
}

/// 非 Windows 平台的空实现：项目目标为 Windows，其他平台保持可编译但不提供原生行为。
#[cfg(not(windows))]
mod platform {
    use ol_core::error::AppError;

    /// 非 Windows 平台无需安装窗口行为。
    ///
    /// - `_window`：Slint 顶层窗口（未使用）；
    /// - `_min_width`：窗口最小宽度（未使用）；
    /// - `_min_height`：窗口最小高度（未使用）。
    pub fn install_window_behaviors(
        _window: &slint::Window,
        _min_width: u32,
        _min_height: u32,
    ) -> Result<(), AppError> {
        Ok(())
    }

    /// 非 Windows 平台没有 HWND。
    ///
    /// - `_window`：Slint 顶层窗口（未使用）。
    pub fn window_hwnd(_window: &slint::Window) -> Result<isize, AppError> {
        Err(AppError::internal("当前平台不支持原生窗口行为"))
    }

    /// 非 Windows 平台返回与 1200×800 初始窗口对应的虚拟主屏分辨率。
    pub fn primary_screen_size() -> (u32, u32) {
        (1600, 1000)
    }

    /// 非 Windows 平台没有主显示器工作区信息。
    pub fn primary_work_area() -> Option<(i32, i32, u32, u32)> {
        None
    }

    /// 非 Windows 平台没有主显示器尺寸信息。
    pub fn primary_monitor_size() -> Option<(u32, u32)> {
        None
    }

    /// 非 Windows 平台无系统 DPI 查询，按 100% 处理。
    pub fn primary_monitor_scale() -> f32 {
        1.0
    }

    /// 非 Windows 平台的圆角为空操作。
    ///
    /// - `_hwnd`：窗口句柄（未使用）。
    pub fn set_rounded_corners(_hwnd: isize) -> Result<(), AppError> {
        Ok(())
    }

    /// 非 Windows 平台的拖动为空操作。
    ///
    /// - `_hwnd`：窗口句柄（未使用）。
    pub fn start_drag(_hwnd: isize) {}

    /// 非 Windows 平台的置顶为空操作。
    ///
    /// - `_hwnd`：窗口句柄（未使用）；
    /// - `_top`：是否置顶（未使用）。
    pub fn set_always_on_top(_hwnd: isize, _top: bool) -> Result<(), AppError> {
        Ok(())
    }

    /// 非 Windows 平台没有原生鼠标事件捕获。
    pub fn take_mouse_clicks() -> Vec<super::NativeMouseClick> {
        Vec::new()
    }

    /// 非 Windows 平台的聚焦为空操作。
    ///
    /// - `_hwnd`：窗口句柄（未使用）。
    pub fn focus_window(_hwnd: isize) {}
}

pub use platform::{
    focus_window, install_window_behaviors, primary_monitor_scale, primary_monitor_size,
    primary_screen_size, primary_work_area, set_always_on_top, start_drag, take_mouse_clicks,
    window_hwnd,
};
