//! WebView2 HTML 渲染后端：HTML→PDF 与 HTML 截图（Windows FFI 白名单模块）。
//!
//! 核心逻辑：实现 `ol_print::engine::backend::HtmlRenderer` 端口，供打印队列的
//! HTML 转 PDF 路径（`contentToPdf=true`）与 HTML 自绘式路径（`contentToPdf=false`）复用：
//! - [`WebView2HtmlRenderer::render_pdf`]：专用 STA 线程创建隐藏窗口与 WebView2 环境，
//!   `NavigateToString` 后以 `PrintToPdf` 输出 A4（8.27×11.69 英寸）PDF 字节；
//! - [`WebView2HtmlRenderer::rasterize_html`]：按目标像素设置控制器 Bounds 与
//!   `RasterizationScale=1`，`CapturePreview(PNG)` 解码后合成到白底（对齐源
//!   `HtmlGraphicsStrategy` 的透明背景→白底语义）；
//! - 空/仅空白 HTML 返回系统错误「HTML 内容为空」（对齐源 `StringUtils.isBlank`）；
//!   渲染失败/超时返回固定系统错误（PDF 路径「HTML 渲染 PDF 失败」），诊断详情只写日志。
//!
//! 设计意图：WebView2 的 COM 事务全部收敛在每次调用的独立 STA 线程内
//! （`CoInitializeEx` + 消息泵 + 隐藏窗口），调用方线程（UI/tokio）只等待结果；user-data
//! 与输出文件放在 `%TEMP%` 独占目录并在结束时尽力删除；FFI 集中在本模块，每个
//! `unsafe` 块注明安全依据。

#![allow(unsafe_code)]

/// Windows 平台实现：STA 工作线程、隐藏窗口、WebView2 环境/控制器与渲染操作。
#[cfg(windows)]
mod platform {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::thread;
    use std::time::{Duration, Instant};

    use image::imageops::FilterType;
    use image::{ImageFormat, RgbaImage};
    use ol_print::engine::{HtmlRenderer, PrintError, PrintPage, ensure_page_size};
    use tracing::warn;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, COREWEBVIEW2_WEB_ERROR_STATUS,
        CreateCoreWebView2EnvironmentWithOptions, GetAvailableCoreWebView2BrowserVersionString,
        ICoreWebView2, ICoreWebView2_7, ICoreWebView2Controller, ICoreWebView2Controller3,
        ICoreWebView2Environment, ICoreWebView2Environment6, ICoreWebView2EnvironmentOptions,
        ICoreWebView2PrintSettings,
    };
    use webview2_com::{
        CapturePreviewCompletedHandler, CreateCoreWebView2ControllerCompletedHandler,
        CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler,
        PrintToPdfCompletedHandler,
    };
    use windows::Win32::Foundation::{
        GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
    };
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize, IStream,
        STGM_CREATE, STGM_READWRITE, STGM_SHARE_DENY_NONE,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::SHCreateStreamOnFileEx;
    use windows::Win32::UI::WindowsAndMessaging::{
        CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        MSG, PM_REMOVE, PeekMessageW, RegisterClassW, TranslateMessage, UnregisterClassW,
        WINDOW_EX_STYLE, WNDCLASSW, WS_CLIPCHILDREN, WS_POPUP,
    };
    use windows::core::{BOOL, Interface, PCWSTR, PWSTR, Result as WinResult};

    /// 空 HTML（含仅空白）的固定系统错误文案（对齐源 `PrintSystemException`）。
    pub(super) const EMPTY_HTML_MESSAGE: &str = "HTML 内容为空";
    /// HTML→PDF 失败的固定系统错误文案（诊断详情只进日志）。
    pub(super) const PDF_RENDER_FAILED_MESSAGE: &str = "HTML 渲染 PDF 失败";
    /// HTML 光栅化失败的固定系统错误文案（源上抛解析/渲染异常消息，见 parity）。
    pub(super) const RASTER_RENDER_FAILED_MESSAGE: &str = "HTML 渲染失败";

    /// 单次渲染操作的总超时（含环境创建、导航、打印/截图与清理）。
    const RENDER_TIMEOUT: Duration = Duration::from_secs(30);
    /// 消息泵轮询间隔：每轮排空消息队列后短睡，避免忙等占满 CPU。
    const PUMP_INTERVAL: Duration = Duration::from_millis(5);
    /// 临时目录清理的最大重试次数（WebView2 进程可能延迟释放文件句柄）。
    const CLEANUP_RETRIES: usize = 100;
    /// 临时目录清理的重试间隔。
    const CLEANUP_RETRY_INTERVAL: Duration = Duration::from_millis(20);
    /// 临时目录名的最大创建尝试次数（同名目录冲突时递增序号）。
    const TEMP_CREATE_ATTEMPTS: usize = 16;
    /// PDF 打印页面宽度（英寸，A4 宽 8.27）。
    const PDF_PAGE_WIDTH_INCHES: f64 = 8.27;
    /// PDF 打印页面高度（英寸，A4 高 11.69）。
    const PDF_PAGE_HEIGHT_INCHES: f64 = 11.69;
    /// PDF 打印视口宽度：PrintToPdf 按打印设置分页，视口仅用于承载隐藏控制器。
    const PDF_VIEWPORT_WIDTH: u32 = 1024;
    /// PDF 打印视口高度。
    const PDF_VIEWPORT_HEIGHT: u32 = 768;
    /// 截图光栅化比例：1 DIP = 1 像素，保证 Bounds 即目标像素尺寸。
    const RASTERIZATION_SCALE: f64 = 1.0;

    /// 临时目录序号：与进程号组合保证同进程多次调用互不冲突。
    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    /// 隐藏窗口类名序号：同进程内多次调用注册互不相同的窗口类。
    static WINDOW_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    /// WebView2 HTML 渲染器（无持久状态，每次调用独立 STA 线程）。
    pub struct WebView2HtmlRenderer;

    impl WebView2HtmlRenderer {
        /// 创建渲染器；不触碰 WebView2（首次渲染时才启动专用线程）。
        pub fn new() -> Self {
            Self
        }
    }

    impl HtmlRenderer for WebView2HtmlRenderer {
        /// 把 HTML 字节渲染为成品 PDF 字节。
        ///
        /// 形参 `html`：HTML 文本字节（按 UTF-8 损失性解码后判定空白）。
        fn render_pdf(&self, html: &[u8]) -> Result<Vec<u8>, PrintError> {
            let text = decode_non_blank_html(html)?;
            match run_operation(RenderOperation::Pdf { html: text }) {
                Ok(RenderOutcome::Pdf(bytes)) => Ok(bytes),
                Ok(RenderOutcome::Page(_)) => Err(map_pdf_failure("渲染器返回了非 PDF 结果")),
                Err(detail) => Err(map_pdf_failure(&detail)),
            }
        }

        /// 把 HTML 字节光栅化为白底页面位图。
        ///
        /// 形参 `html`：HTML 文本字节；
        /// 形参 `width`：目标页面像素宽度；
        /// 形参 `height`：目标页面像素高度。
        fn rasterize_html(
            &self,
            html: &[u8],
            width: u32,
            height: u32,
        ) -> Result<PrintPage, PrintError> {
            let text = decode_non_blank_html(html)?;
            validate_page_size(width, height)?;
            match run_operation(RenderOperation::Raster {
                html: text,
                width,
                height,
            }) {
                Ok(RenderOutcome::Page(page)) => Ok(page),
                Ok(RenderOutcome::Pdf(_)) => Err(map_raster_failure("渲染器返回了非页面结果")),
                Err(detail) => Err(map_raster_failure(&detail)),
            }
        }
    }

    /// 一次渲染操作。
    enum RenderOperation {
        /// 渲染为 PDF。
        Pdf {
            /// 已解码的 HTML 文本。
            html: String,
        },
        /// 光栅化为白底位图。
        Raster {
            /// 已解码的 HTML 文本。
            html: String,
            /// 目标像素宽度。
            width: u32,
            /// 目标像素高度。
            height: u32,
        },
    }

    impl RenderOperation {
        /// 返回操作携带的 HTML 文本。
        fn html(&self) -> &str {
            match self {
                Self::Pdf { html } | Self::Raster { html, .. } => html,
            }
        }
    }

    /// 工作线程输出。
    enum RenderOutcome {
        /// PDF 字节。
        Pdf(Vec<u8>),
        /// 白底位图页。
        Page(PrintPage),
    }

    /// 判定 HTML 文本是否为 Java `StringUtils.isBlank` 语义的空白。
    ///
    /// 形参 `text`：已解码的 HTML 文本。
    ///
    /// Java `Character.isWhitespace` 包含 `\u0009`~`\u000D`、`\u001C`~`\u001F` 与
    /// Unicode 空格/行/段分隔符，但排除不换行空格（`\u00A0`/`\u2007`/`\u202F`）与
    /// NEL（`\u0085`）；Rust `char::is_whitespace` 与 Java 集合不同，这里逐字对齐 Java。
    pub(super) fn is_blank_html(text: &str) -> bool {
        text.chars().all(|character| {
            matches!(
                character,
                '\u{0009}'..='\u{000D}'
                    | '\u{001C}'..='\u{001F}'
                    | '\u{0020}'
                    | '\u{1680}'
                    | '\u{2000}'..='\u{2006}'
                    | '\u{2008}'..='\u{200A}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{205F}'
                    | '\u{3000}'
            )
        })
    }

    /// 按 UTF-8 损失性解码 HTML 并拒绝空/仅空白内容。
    ///
    /// 形参 `html`：HTML 文本字节。
    pub(super) fn decode_non_blank_html(html: &[u8]) -> Result<String, PrintError> {
        let text = String::from_utf8_lossy(html).into_owned();
        if is_blank_html(&text) {
            return Err(PrintError::system(EMPTY_HTML_MESSAGE));
        }
        Ok(text)
    }

    /// 校验目标像素尺寸不超过 [`PrintPage`] 的上限（0 或超限返回同一系统错误）。
    ///
    /// 形参 `width`：目标像素宽度；
    /// 形参 `height`：目标像素高度。
    pub(super) fn validate_page_size(width: u32, height: u32) -> Result<(), PrintError> {
        ensure_page_size(width, height)
    }

    /// 把工作线程失败详情映射为 PDF 路径的固定系统错误（详情写入日志）。
    ///
    /// 形参 `detail`：内部诊断详情。
    pub(super) fn map_pdf_failure(detail: &str) -> PrintError {
        warn!(detail, "HTML 渲染 PDF 失败");
        PrintError::system(PDF_RENDER_FAILED_MESSAGE)
    }

    /// 把工作线程失败详情映射为光栅化路径的固定系统错误（详情写入日志）。
    ///
    /// 形参 `detail`：内部诊断详情。
    pub(super) fn map_raster_failure(detail: &str) -> PrintError {
        warn!(detail, "HTML 渲染失败");
        PrintError::system(RASTER_RENDER_FAILED_MESSAGE)
    }

    /// 解码 `CapturePreview` 输出的 PNG，并合成到白底页面。
    ///
    /// 形参 `png`：PNG 字节；
    /// 形参 `width`：目标页面像素宽度；
    /// 形参 `height`：目标页面像素高度。
    ///
    /// 截图尺寸与目标不一致时（父窗口 DPI 换算差异）先重采样到目标尺寸，再按 SrcOver
    /// 逐通道合成到白底，保证输出尺寸与源 `HtmlGraphicsStrategy` 一致。
    pub(super) fn decode_capture_png(
        png: &[u8],
        width: u32,
        height: u32,
    ) -> Result<PrintPage, String> {
        let capture = image::load_from_memory_with_format(png, ImageFormat::Png)
            .map_err(|error| format!("截图 PNG 解码失败：{error}"))?
            .to_rgba8();
        Ok(composite_over_white(&capture, width, height))
    }

    /// 把 RGBA 截图合成到白底页面。
    ///
    /// 形参 `capture`：截图 RGBA 图像；
    /// 形参 `width`：目标页面像素宽度；
    /// 形参 `height`：目标页面像素高度。
    fn composite_over_white(capture: &RgbaImage, width: u32, height: u32) -> PrintPage {
        let resized;
        let source = if capture.dimensions() == (width, height) {
            capture
        } else {
            resized = image::imageops::resize(capture, width, height, FilterType::Triangle);
            &resized
        };
        let mut rgba = Vec::with_capacity(source.as_raw().len());
        for pixel in source.pixels() {
            let [red, green, blue, alpha] = pixel.0;
            let alpha = u32::from(alpha);
            // SrcOver 到不透明白底：out = src*alpha + 255*(255-alpha)，四舍五入到整数。
            let blend = |channel: u8| -> u8 {
                ((u32::from(channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8
            };
            rgba.extend_from_slice(&[blend(red), blend(green), blend(blue), u8::MAX]);
        }
        PrintPage {
            width_px: width,
            height_px: height,
            rgba,
        }
    }

    /// 单次调用的独占临时目录；Drop 时尽力删除（Windows 句柄可能延迟释放）。
    pub(super) struct TempWorkspace {
        /// 目录路径。
        path: PathBuf,
    }

    impl TempWorkspace {
        /// 在系统临时目录排他创建 `ol-webview2-<pid>-<seq>` 目录。
        ///
        /// 使用 `create_dir`（非 `create_dir_all`）避免复用上次异常退出遗留的同名目录；
        /// 序号冲突时递增重试，最多 [`TEMP_CREATE_ATTEMPTS`] 次。
        pub(super) fn create() -> std::io::Result<Self> {
            for _ in 0..TEMP_CREATE_ATTEMPTS {
                let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("ol-webview2-{}-{sequence}", std::process::id()));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Ok(Self { path }),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                }
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "WebView2 临时目录重名次数过多",
            ))
        }

        /// 返回目录路径。
        pub(super) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempWorkspace {
        /// 尽力删除临时目录；失败只告警，不阻塞调用方。
        fn drop(&mut self) {
            for _ in 0..CLEANUP_RETRIES {
                match std::fs::remove_dir_all(&self.path) {
                    Ok(()) => return,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                    Err(_) => thread::sleep(CLEANUP_RETRY_INTERVAL),
                }
            }
            warn!(path = %self.path.display(), "WebView2 临时目录清理失败");
        }
    }

    /// 查询已安装 WebView2 Runtime 的版本；渲染前预检与冒烟测试跳过原因共用。
    pub(super) fn runtime_version() -> Option<String> {
        let mut version = PWSTR::null();
        // SAFETY: 只查询注册的运行时版本，不启动浏览器进程；version 为有效输出参数。
        let status =
            unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut version) };
        if status.is_err() || version.is_null() {
            return None;
        }
        // SAFETY: WebView2 API 以 CoTaskMemAlloc 分配版本字符串，调用方负责 CoTaskMemFree。
        let text = unsafe { version.to_string() }.ok();
        // SAFETY: 指针来自上述 WebView2 调用，且只释放一次；释放后不再使用 version。
        unsafe { CoTaskMemFree(Some(version.0.cast())) };
        text
    }

    /// 在专用 STA 线程执行一次渲染操作并等待结果。
    ///
    /// 形参 `operation`：渲染操作。
    fn run_operation(operation: RenderOperation) -> Result<RenderOutcome, String> {
        // 运行时缺失时快速失败，避免启动 loader 后才得到晦涩的 HRESULT 诊断。
        if runtime_version().is_none() {
            return Err("未检测到 WebView2 Runtime".to_owned());
        }
        let workspace = TempWorkspace::create()
            .map_err(|error| format!("创建 WebView2 临时目录失败：{error}"))?;
        let deadline = Instant::now()
            .checked_add(RENDER_TIMEOUT)
            .ok_or_else(|| "WebView2 渲染超时配置非法".to_owned())?;
        let worker = thread::Builder::new()
            .name("optilabel-webview2".to_owned())
            .spawn(move || worker_main(operation, workspace, deadline))
            .map_err(|error| format!("启动 WebView2 工作线程失败：{error}"))?;
        match worker.join() {
            Ok(outcome) => outcome,
            Err(_) => Err("WebView2 工作线程异常终止".to_owned()),
        }
    }

    /// 工作线程入口：初始化 STA，执行渲染并在退出前反初始化 COM。
    ///
    /// 形参 `operation`：渲染操作；
    /// 形参 `workspace`：本次调用的独占临时目录（函数返回时删除）；
    /// 形参 `deadline`：操作截止时间。
    fn worker_main(
        operation: RenderOperation,
        workspace: TempWorkspace,
        deadline: Instant,
    ) -> Result<RenderOutcome, String> {
        // SAFETY: 全新线程，套间初始化只在此处发生一次；WebView2 要求 STA + 消息循环。
        let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if initialized.is_err() {
            return Err(format!("CoInitializeEx 失败（0x{:08X}）", initialized.0));
        }
        let outcome = render_on_sta(&operation, &workspace, deadline);
        // SAFETY: 与成功的 CoInitializeEx 配对；每线程只在退出前反初始化一次。
        unsafe { CoUninitialize() };
        outcome
    }

    /// 在 STA 线程内创建隐藏窗口与 WebView2，按操作类型渲染并清理控制器。
    ///
    /// 形参 `operation`：渲染操作；
    /// 形参 `workspace`：独占临时目录；
    /// 形参 `deadline`：操作截止时间。
    fn render_on_sta(
        operation: &RenderOperation,
        workspace: &TempWorkspace,
        deadline: Instant,
    ) -> Result<RenderOutcome, String> {
        let (viewport_width, viewport_height) = match operation {
            RenderOperation::Pdf { .. } => (PDF_VIEWPORT_WIDTH, PDF_VIEWPORT_HEIGHT),
            RenderOperation::Raster { width, height, .. } => (*width, *height),
        };
        let window = HiddenWindow::create(viewport_width, viewport_height)?;
        let environment = create_environment(workspace, deadline)?;
        let controller = create_controller(&environment, window.handle(), deadline)?;
        let outcome =
            render_with_controller(&environment, &controller, operation, workspace, deadline);
        // SAFETY: 控制器在本线程创建；无论渲染成功与否都先关闭控制器再销毁父窗口。
        let _ = unsafe { controller.Close() };
        outcome
    }

    /// 在已创建的控制器内配置 WebView2 并按操作类型渲染。
    ///
    /// 形参 `environment`：WebView2 环境（PDF 打印设置工厂）；
    /// 形参 `controller`：已创建的 WebView2 控制器；
    /// 形参 `operation`：渲染操作；
    /// 形参 `workspace`：独占临时目录；
    /// 形参 `deadline`：操作截止时间。
    fn render_with_controller(
        environment: &ICoreWebView2Environment,
        controller: &ICoreWebView2Controller,
        operation: &RenderOperation,
        workspace: &TempWorkspace,
        deadline: Instant,
    ) -> Result<RenderOutcome, String> {
        let (viewport_width, viewport_height) = match operation {
            RenderOperation::Pdf { .. } => (PDF_VIEWPORT_WIDTH, PDF_VIEWPORT_HEIGHT),
            RenderOperation::Raster { width, height, .. } => (*width, *height),
        };
        // SAFETY: 控制器由 create_controller 返回且尚未关闭；CoreWebView2 在其生命周期内有效。
        let webview = unsafe { controller.CoreWebView2() }
            .map_err(|error| format!("获取 CoreWebView2 失败：{error}"))?;
        configure_webview(controller, &webview, viewport_width, viewport_height)?;
        navigate(&webview, operation.html(), deadline)?;
        match operation {
            RenderOperation::Pdf { .. } => {
                print_to_pdf(environment, &webview, workspace, deadline).map(RenderOutcome::Pdf)
            }
            RenderOperation::Raster { width, height, .. } => {
                capture_png(&webview, workspace, deadline)
                    .and_then(|png| decode_capture_png(&png, *width, *height))
                    .map(RenderOutcome::Page)
            }
        }
    }

    /// 隐藏窗口的窗口过程：全部消息交系统默认处理（WebView2 自建子窗口的消息由系统分发）。
    ///
    /// 形参 `window`：窗口句柄；
    /// 形参 `message`：消息标识；
    /// 形参 `wparam`：消息参数一；
    /// 形参 `lparam`：消息参数二。
    unsafe extern "system" fn window_proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: 参数由系统按 WNDPROC 契约传入；原样转交默认窗口过程。
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }

    /// 隐藏的顶层弹出窗口：WebView2 控制器的父窗口（不支持消息专用窗口）。
    struct HiddenWindow {
        /// 窗口句柄。
        hwnd: HWND,
        /// 注册的窗口类名（以 NUL 结尾的 UTF-16）。
        class_name: Vec<u16>,
        /// 注册窗口类时使用的模块句柄。
        instance: HINSTANCE,
    }

    impl HiddenWindow {
        /// 注册一次性窗口类并创建指定尺寸的隐藏窗口。
        ///
        /// 形参 `width`：窗口客户区宽度（像素，即 WebView2 视口宽度）；
        /// 形参 `height`：窗口客户区高度（像素，即 WebView2 视口高度）。
        fn create(width: u32, height: u32) -> Result<Self, String> {
            let width = i32::try_from(width).map_err(|_| "WebView2 视口宽度超出范围".to_owned())?;
            let height =
                i32::try_from(height).map_err(|_| "WebView2 视口高度超出范围".to_owned())?;
            // SAFETY: 查询当前进程模块句柄；空模块名为当前可执行文件。
            let module = unsafe { GetModuleHandleW(PCWSTR::null()) }
                .map_err(|error| format!("获取模块句柄失败：{error}"))?;
            let instance = HINSTANCE(module.0);
            let sequence = WINDOW_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let class_name = wide_null(&format!(
                "OptiLabelWebView2-{}-{sequence}",
                std::process::id()
            ));
            let class = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: PCWSTR::from_raw(class_name.as_ptr()),
                ..WNDCLASSW::default()
            };
            // SAFETY: class 指向本函数栈上有效结构；类名以 NUL 结尾且存活至调用结束。
            let atom = unsafe { RegisterClassW(&class) };
            if atom == 0 {
                // SAFETY: GetLastError 只读取当前线程最近的 Win32 错误码。
                let code = unsafe { GetLastError() }.0;
                return Err(format!("注册 WebView2 窗口类失败（Win32 错误 {code}）"));
            }
            let title = wide_null("OptiLabel WebView2");
            // SAFETY: 窗口类已注册；类名/标题以 NUL 结尾并存活至调用结束；无父窗口与菜单；
            // 窗口创建后保持隐藏（WebView2 通过 IsVisible 控制渲染）。
            let hwnd = match unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    PCWSTR::from_raw(class_name.as_ptr()),
                    PCWSTR::from_raw(title.as_ptr()),
                    WS_POPUP | WS_CLIPCHILDREN,
                    0,
                    0,
                    width,
                    height,
                    None,
                    None,
                    Some(instance),
                    None,
                )
            } {
                Ok(hwnd) => hwnd,
                Err(error) => {
                    // SAFETY: 类注册成功但窗口创建失败；以注册时的类名与模块句柄注销。
                    let _ = unsafe {
                        UnregisterClassW(PCWSTR::from_raw(class_name.as_ptr()), Some(instance))
                    };
                    return Err(format!("创建 WebView2 隐藏窗口失败：{error}"));
                }
            };
            Ok(Self {
                hwnd,
                class_name,
                instance,
            })
        }

        /// 返回窗口句柄（WebView2 控制器的父窗口）。
        fn handle(&self) -> HWND {
            self.hwnd
        }
    }

    impl Drop for HiddenWindow {
        /// 销毁窗口并注销窗口类。
        fn drop(&mut self) {
            // SAFETY: hwnd 由本结构创建且只销毁一次；失败（如已销毁）忽略。
            let _ = unsafe { DestroyWindow(self.hwnd) };
            // SAFETY: 类名以 NUL 结尾；instance 与注册时一致；此时已无窗口使用该类。
            let _ = unsafe {
                UnregisterClassW(
                    PCWSTR::from_raw(self.class_name.as_ptr()),
                    Some(self.instance),
                )
            };
        }
    }

    /// 等待通道：跨 COM 回调与轮询循环传递单次结果。
    type Slot<T> = Arc<Mutex<Option<T>>>;

    /// 创建空等待通道。
    fn new_slot<T>() -> Slot<T> {
        Arc::new(Mutex::new(None))
    }

    /// 写入通道结果（调用方保证单次写入；重复写入会覆盖前值）。
    ///
    /// 形参 `slot`：等待通道；
    /// 形参 `value`：写入结果。
    fn fill_slot<T>(slot: &Slot<T>, value: T) {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
    }

    /// 通道是否已有结果。
    ///
    /// 形参 `slot`：等待通道。
    fn slot_filled<T>(slot: &Slot<T>) -> bool {
        slot.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// 取走通道结果。
    ///
    /// 形参 `slot`：等待通道。
    fn take_slot<T>(slot: &Slot<T>) -> Option<T> {
        slot.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// 轮询消息泵直到通道就绪或超时。
    ///
    /// 形参 `deadline`：截止时间；
    /// 形参 `done`：结果就绪判定；
    /// 形参 `waiting_for`：用于超时诊断的操作描述。
    fn pump_until(
        deadline: Instant,
        done: impl Fn() -> bool,
        waiting_for: &str,
    ) -> Result<(), String> {
        loop {
            if done() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!("{waiting_for}超时"));
            }
            pump_messages();
            thread::sleep(PUMP_INTERVAL);
        }
    }

    /// 排空当前线程消息队列（非阻塞），满足 WebView2 回调的消息分发要求。
    fn pump_messages() {
        let mut message = MSG::default();
        // SAFETY: message 为有效 MSG 存储；PeekMessageW 只读取并移除当前线程队列消息。
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            // SAFETY: 消息由 PeekMessageW 填充；TranslateMessage / DispatchMessageW 按 Win32 契约调用。
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    /// 创建 WebView2 环境（user-data 目录位于独占临时目录）。
    ///
    /// 形参 `workspace`：独占临时目录；
    /// 形参 `deadline`：操作截止时间。
    fn create_environment(
        workspace: &TempWorkspace,
        deadline: Instant,
    ) -> Result<ICoreWebView2Environment, String> {
        let user_data = workspace.path().join("user-data");
        std::fs::create_dir_all(&user_data)
            .map_err(|error| format!("创建 WebView2 user-data 目录失败：{error}"))?;
        let user_data = wide_null(&user_data.to_string_lossy());
        let slot: Slot<Result<ICoreWebView2Environment, String>> = new_slot();
        let callback_slot = Arc::clone(&slot);
        let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |result, environment| -> WinResult<()> {
                let outcome = match (result, environment) {
                    (Ok(()), Some(environment)) => Ok(environment),
                    (Err(error), _) => Err(format!("创建 WebView2 环境失败：{error}")),
                    (Ok(()), None) => Err("创建 WebView2 环境失败：回调未返回环境".to_owned()),
                };
                fill_slot(&callback_slot, outcome);
                Ok(())
            },
        ));
        // SAFETY: 本线程已按 STA 初始化；user-data 以 NUL 结尾并存活至调用结束；无环境选项；
        // handler 为有效 COM 回调（异步完成时由消息泵分发）。
        unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                PCWSTR::from_raw(user_data.as_ptr()),
                None::<&ICoreWebView2EnvironmentOptions>,
                &handler,
            )
        }
        .map_err(|error| format!("调用 CreateCoreWebView2EnvironmentWithOptions 失败：{error}"))?;
        pump_until(deadline, || slot_filled(&slot), "等待 WebView2 环境创建")?;
        take_slot(&slot).unwrap_or_else(|| Err("创建 WebView2 环境失败：回调未触发".to_owned()))
    }

    /// 在隐藏窗口中创建 WebView2 控制器。
    ///
    /// 形参 `environment`：WebView2 环境；
    /// 形参 `parent`：控制器父窗口句柄；
    /// 形参 `deadline`：操作截止时间。
    fn create_controller(
        environment: &ICoreWebView2Environment,
        parent: HWND,
        deadline: Instant,
    ) -> Result<ICoreWebView2Controller, String> {
        let slot: Slot<Result<ICoreWebView2Controller, String>> = new_slot();
        let callback_slot = Arc::clone(&slot);
        let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
            move |result, controller| -> WinResult<()> {
                let outcome = match (result, controller) {
                    (Ok(()), Some(controller)) => Ok(controller),
                    (Err(error), _) => Err(format!("创建 WebView2 控制器失败：{error}")),
                    (Ok(()), None) => Err("创建 WebView2 控制器失败：回调未返回控制器".to_owned()),
                };
                fill_slot(&callback_slot, outcome);
                Ok(())
            },
        ));
        // SAFETY: 环境有效；parent 为本线程创建的隐藏窗口；handler 为有效 COM 回调。
        unsafe { environment.CreateCoreWebView2Controller(parent, &handler) }
            .map_err(|error| format!("调用 CreateCoreWebView2Controller 失败：{error}"))?;
        pump_until(deadline, || slot_filled(&slot), "等待 WebView2 控制器创建")?;
        take_slot(&slot).unwrap_or_else(|| Err("创建 WebView2 控制器失败：回调未触发".to_owned()))
    }

    /// 配置控制器尺寸/可见性/光栅化比例与页面设置。
    ///
    /// 形参 `controller`：WebView2 控制器；
    /// 形参 `webview`：控制器内的 CoreWebView2；
    /// 形参 `width`：视口像素宽度；
    /// 形参 `height`：视口像素高度。
    fn configure_webview(
        controller: &ICoreWebView2Controller,
        webview: &ICoreWebView2,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let width = i32::try_from(width).map_err(|_| "WebView2 视口宽度超出范围".to_owned())?;
        let height = i32::try_from(height).map_err(|_| "WebView2 视口高度超出范围".to_owned())?;
        let bounds = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        // SAFETY: 控制器有效；RECT 按值传入。
        unsafe { controller.SetBounds(bounds) }
            .map_err(|error| format!("设置 WebView2 边界失败：{error}"))?;
        // SAFETY: 控制器有效；IsVisible 只切换渲染开关（隐藏父窗口下仍需开启）。
        unsafe { controller.SetIsVisible(true) }
            .map_err(|error| format!("设置 WebView2 可见性失败：{error}"))?;
        let controller3: ICoreWebView2Controller3 = controller
            .cast()
            .map_err(|error| format!("当前 WebView2 不支持 RasterizationScale：{error}"))?;
        // SAFETY: Controller3 接口有效；比例为正有限值。
        unsafe { controller3.SetRasterizationScale(RASTERIZATION_SCALE) }
            .map_err(|error| format!("设置 WebView2 光栅化比例失败：{error}"))?;
        // SAFETY: webview 有效；Settings 返回设置对象引用。
        let settings = unsafe { webview.Settings() }
            .map_err(|error| format!("获取 WebView2 设置失败：{error}"))?;
        // 源渲染器（OpenHTMLtoPDF/Flying Saucer）不执行脚本；关闭脚本避免内容差异与挂起。
        // SAFETY: 设置对象有效。
        unsafe { settings.SetIsScriptEnabled(false) }
            .map_err(|error| format!("关闭 WebView2 脚本失败：{error}"))?;
        Ok(())
    }

    /// 以 `NavigateToString` 加载 HTML 并等待 `NavigationCompleted`。
    ///
    /// 形参 `webview`：CoreWebView2；
    /// 形参 `html`：HTML 文本；
    /// 形参 `deadline`：操作截止时间。
    fn navigate(webview: &ICoreWebView2, html: &str, deadline: Instant) -> Result<(), String> {
        let slot: Slot<Result<(), String>> = new_slot();
        let callback_slot = Arc::clone(&slot);
        let handler = NavigationCompletedEventHandler::create(Box::new(move |_sender, args| {
            let outcome = match args {
                Some(args) => {
                    let mut flag = BOOL::default();
                    // SAFETY: 事件参数有效；flag 为有效输出存储。
                    let success = unsafe { args.IsSuccess(&mut flag) }.is_ok() && flag.as_bool();
                    if success {
                        Ok(())
                    } else {
                        let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                        // SAFETY: 事件参数有效；status 为有效输出存储。
                        let code = match unsafe { args.WebErrorStatus(&mut status) } {
                            Ok(()) => status.0,
                            Err(_) => -1,
                        };
                        Err(format!("HTML 导航未成功（WebErrorStatus={code}）"))
                    }
                }
                None => Err("HTML 导航失败：回调缺少事件参数".to_owned()),
            };
            fill_slot(&callback_slot, outcome);
            Ok(())
        }));
        let mut token = 0i64;
        // SAFETY: webview 有效；token 为有效输出参数；handler 存活至等待结束。
        unsafe { webview.add_NavigationCompleted(&handler, &mut token) }
            .map_err(|error| format!("注册导航完成事件失败：{error}"))?;
        let html = wide_null(html);
        // SAFETY: HTML 以 NUL 结尾并存活至调用结束。
        let navigation = unsafe { webview.NavigateToString(PCWSTR::from_raw(html.as_ptr())) }
            .map_err(|error| format!("NavigateToString 失败：{error}"));
        let outcome = navigation
            .and_then(|()| pump_until(deadline, || slot_filled(&slot), "等待 HTML 导航完成"))
            .and_then(|()| {
                take_slot(&slot).unwrap_or_else(|| Err("HTML 导航失败：回调未触发".to_owned()))
            });
        // SAFETY: 移除本函数注册的事件处理器；token 来自上面成功的 add 调用。
        let _ = unsafe { webview.remove_NavigationCompleted(token) };
        outcome
    }

    /// 以 A4 打印设置把当前页面输出为 PDF 并读取字节。
    ///
    /// 形参 `environment`：WebView2 环境（提供打印设置工厂）；
    /// 形参 `webview`：CoreWebView2；
    /// 形参 `workspace`：独占临时目录（输出文件位置）；
    /// 形参 `deadline`：操作截止时间。
    fn print_to_pdf(
        environment: &ICoreWebView2Environment,
        webview: &ICoreWebView2,
        workspace: &TempWorkspace,
        deadline: Instant,
    ) -> Result<Vec<u8>, String> {
        let environment: ICoreWebView2Environment6 = environment
            .cast()
            .map_err(|error| format!("当前 WebView2 不支持打印设置：{error}"))?;
        // SAFETY: 环境接口有效；CreatePrintSettings 返回新的设置对象。
        let settings: ICoreWebView2PrintSettings = unsafe { environment.CreatePrintSettings() }
            .map_err(|error| format!("创建 WebView2 打印设置失败：{error}"))?;
        // SAFETY: 设置对象有效；数值均为有限常量。
        unsafe {
            settings
                .SetPageWidth(PDF_PAGE_WIDTH_INCHES)
                .map_err(|error| format!("设置打印页面宽度失败：{error}"))?;
            settings
                .SetPageHeight(PDF_PAGE_HEIGHT_INCHES)
                .map_err(|error| format!("设置打印页面高度失败：{error}"))?;
            settings
                .SetShouldPrintBackgrounds(true)
                .map_err(|error| format!("设置打印背景失败：{error}"))?;
            settings
                .SetShouldPrintHeaderAndFooter(false)
                .map_err(|error| format!("关闭打印页眉页脚失败：{error}"))?;
            settings
                .SetScaleFactor(RASTERIZATION_SCALE)
                .map_err(|error| format!("设置打印缩放失败：{error}"))?;
        }
        let pdf_path = workspace.path().join("output.pdf");
        let pdf_path = wide_null(&pdf_path.to_string_lossy());
        let slot: Slot<Result<(), String>> = new_slot();
        let callback_slot = Arc::clone(&slot);
        let handler = PrintToPdfCompletedHandler::create(Box::new(move |result, successful| {
            let outcome = match result {
                Ok(()) if successful => Ok(()),
                Ok(()) => Err("PrintToPdf 返回未成功".to_owned()),
                Err(error) => Err(format!("PrintToPdf 失败：{error}")),
            };
            fill_slot(&callback_slot, outcome);
            Ok(())
        }));
        let webview7: ICoreWebView2_7 = webview
            .cast()
            .map_err(|error| format!("当前 WebView2 不支持 PrintToPdf：{error}"))?;
        // SAFETY: webview 有效；输出路径与设置对象存活至调用结束；handler 为有效 COM 回调。
        unsafe { webview7.PrintToPdf(PCWSTR::from_raw(pdf_path.as_ptr()), &settings, &handler) }
            .map_err(|error| format!("调用 PrintToPdf 失败：{error}"))?;
        pump_until(deadline, || slot_filled(&slot), "等待 PrintToPdf 完成")?;
        take_slot(&slot).unwrap_or_else(|| Err("PrintToPdf 回调未触发".to_owned()))?;
        std::fs::read(workspace.path().join("output.pdf"))
            .map_err(|error| format!("读取 PDF 输出失败：{error}"))
    }

    /// 以 `CapturePreview(PNG)` 截图当前视口并读取 PNG 字节。
    ///
    /// 形参 `webview`：CoreWebView2；
    /// 形参 `workspace`：独占临时目录（截图文件位置）；
    /// 形参 `deadline`：操作截止时间。
    fn capture_png(
        webview: &ICoreWebView2,
        workspace: &TempWorkspace,
        deadline: Instant,
    ) -> Result<Vec<u8>, String> {
        let png_path = workspace.path().join("capture.png");
        let png_wide = wide_null(&png_path.to_string_lossy());
        let mode = (STGM_CREATE | STGM_READWRITE | STGM_SHARE_DENY_NONE).0;
        // SAFETY: 文件由本线程独占创建；模板流为 None；返回的 IStream 保持到等待结束。
        let stream = unsafe {
            SHCreateStreamOnFileEx(
                PCWSTR::from_raw(png_wide.as_ptr()),
                mode,
                FILE_ATTRIBUTE_NORMAL.0,
                true,
                None::<&IStream>,
            )
        }
        .map_err(|error| format!("创建截图输出流失败：{error}"))?;
        let slot: Slot<Result<(), String>> = new_slot();
        let callback_slot = Arc::clone(&slot);
        let handler = CapturePreviewCompletedHandler::create(Box::new(move |result| {
            let outcome = result.map_err(|error| format!("截图失败：{error}"));
            fill_slot(&callback_slot, outcome);
            Ok(())
        }));
        // SAFETY: webview 有效；流与回调存活至等待结束。
        unsafe {
            webview.CapturePreview(
                COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                &stream,
                &handler,
            )
        }
        .map_err(|error| format!("调用 CapturePreview 失败：{error}"))?;
        let outcome = pump_until(deadline, || slot_filled(&slot), "等待 HTML 截图完成")
            .and_then(|()| take_slot(&slot).unwrap_or_else(|| Err("截图回调未触发".to_owned())));
        // 释放流句柄，确保 PNG 已落盘后再读取。
        drop(stream);
        outcome?;
        std::fs::read(&png_path).map_err(|error| format!("读取截图输出失败：{error}"))
    }

    /// 把 Rust 字符串编码为以 NUL 结尾的 UTF-16，供 Win32 宽字符 API 使用。
    ///
    /// 形参 `text`：待编码文本。
    fn wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

/// 非 Windows 平台的显式不支持实现：项目目标为 Windows，其他平台保持可编译。
#[cfg(not(windows))]
mod platform {
    use ol_print::engine::{HtmlRenderer, PrintError, PrintPage};

    /// 非 Windows 平台没有 WebView2，所有渲染请求明确报不支持。
    pub struct WebView2HtmlRenderer;

    impl WebView2HtmlRenderer {
        /// 构造占位渲染器。
        pub fn new() -> Self {
            Self
        }
    }

    impl HtmlRenderer for WebView2HtmlRenderer {
        /// 恒返回系统错误。
        ///
        /// 形参 `_html`：HTML 字节（未使用）。
        fn render_pdf(&self, _html: &[u8]) -> Result<Vec<u8>, PrintError> {
            Err(PrintError::system("当前平台不支持 WebView2 HTML 渲染"))
        }

        /// 恒返回系统错误。
        ///
        /// 形参 `_html`：HTML 字节（未使用）；
        /// 形参 `_width`：目标像素宽度（未使用）；
        /// 形参 `_height`：目标像素高度（未使用）。
        fn rasterize_html(
            &self,
            _html: &[u8],
            _width: u32,
            _height: u32,
        ) -> Result<PrintPage, PrintError> {
            Err(PrintError::system("当前平台不支持 WebView2 HTML 渲染"))
        }
    }
}

pub use platform::WebView2HtmlRenderer;

#[cfg(all(test, windows))]
mod tests {
    use std::io::Cursor;

    use image::{DynamicImage, ImageFormat, RgbaImage};
    use lopdf::Object as PdfObject;
    use ol_print::engine::{HtmlRenderer, PrintError};

    use super::platform::{
        EMPTY_HTML_MESSAGE, PDF_RENDER_FAILED_MESSAGE, RASTER_RENDER_FAILED_MESSAGE, TempWorkspace,
        WebView2HtmlRenderer, decode_capture_png, decode_non_blank_html, is_blank_html,
        map_pdf_failure, map_raster_failure,
    };

    /// 把 RGBA 图像编码为 PNG 字节（仅测试使用）。
    ///
    /// 形参 `image`：待编码图像。
    fn encode_png(image: &RgbaImage) -> Vec<u8> {
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba8(image.clone())
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .expect("PNG 编码应成功");
        bytes
    }

    /// 读取 PDF 首页 MediaBox 的宽高（单位 pt）；缺失或非数值时返回 `None`。
    ///
    /// 形参 `document`：已解析的 PDF 文档。
    fn first_page_media_box(document: &lopdf::Document) -> Option<(f32, f32)> {
        let page_id = document.get_pages().values().next().copied()?;
        let page = document.get_object(page_id).ok()?.as_dict().ok()?;
        let media = page.get(b"MediaBox").ok()?.as_array().ok()?;
        if media.len() != 4 {
            return None;
        }
        // lopdf 0.48 起 `Object::Real` 为 f64；页面尺寸沿用既有 f32 口径。
        let number = |object: &PdfObject| match object {
            PdfObject::Real(value) => Some(*value as f32),
            PdfObject::Integer(value) => Some(*value as f32),
            _ => None,
        };
        let width = number(&media[2])? - number(&media[0])?;
        let height = number(&media[3])? - number(&media[1])?;
        Some((width, height))
    }

    #[test]
    fn should_match_java_string_utils_is_blank_semantics() {
        // 空串、ASCII 空白与控制分隔符（Java 额外把 0x1C~0x1F 视为空白）。
        assert!(is_blank_html(""));
        assert!(is_blank_html(" \t\r\n"));
        assert!(is_blank_html("\u{001C}\u{001D}\u{001E}\u{001F}"));
        assert!(is_blank_html("\u{2028}\u{2029}"));
        assert!(is_blank_html("\u{3000}\u{205F}"));
        // 不换行空格、NEL 不是 Java 空白。
        assert!(!is_blank_html("\u{00A0}"));
        assert!(!is_blank_html("\u{2007}"));
        assert!(!is_blank_html("\u{202F}"));
        assert!(!is_blank_html("\u{0085}"));
        assert!(!is_blank_html(" <p>x</p> "));
    }

    #[test]
    fn should_decode_html_lossily_and_reject_blank_content() {
        for blank in [b"".as_slice(), b" \r\n\t".as_slice()] {
            assert_eq!(
                decode_non_blank_html(blank).expect_err("空白 HTML 应报错"),
                PrintError::System(EMPTY_HTML_MESSAGE.to_owned())
            );
        }
        assert_eq!(
            decode_non_blank_html(b"<p>x</p>").expect("非空 HTML 应解码"),
            "<p>x</p>"
        );
        // 非法 UTF-8 字节按损失性规则替换为 U+FFFD（与源 new String(bytes, UTF_8) 近似）。
        assert_eq!(
            decode_non_blank_html(&[0xFF, b'x']).expect("损失性解码应成功"),
            "\u{FFFD}x"
        );
    }

    #[test]
    fn should_composite_capture_png_over_white_background() {
        let image = RgbaImage::from_raw(
            2,
            2,
            vec![
                10, 20, 30, 0, // 全透明 → 白
                255, 0, 0, 128, // 半透明红 → 与白按 SrcOver 合成
                0, 255, 0, 255, // 不透明绿
                0, 0, 0, 255, // 不透明黑
            ],
        )
        .expect("2×2 图像应可构造");
        let page = decode_capture_png(&encode_png(&image), 2, 2).expect("PNG 解码应成功");
        assert_eq!((page.width_px, page.height_px), (2, 2));
        assert_eq!(&page.rgba[0..4], &[255, 255, 255, 255]);
        assert_eq!(&page.rgba[4..8], &[255, 127, 127, 255]);
        assert_eq!(&page.rgba[8..12], &[0, 255, 0, 255]);
        assert_eq!(&page.rgba[12..16], &[0, 0, 0, 255]);

        // 截图尺寸与目标不一致时重采样到目标尺寸（防御 DPI 换算差异）。
        let small = RgbaImage::from_raw(1, 1, vec![255, 0, 0, 128]).expect("1×1 图像应可构造");
        let page = decode_capture_png(&encode_png(&small), 2, 3).expect("重采样应成功");
        assert_eq!((page.width_px, page.height_px), (2, 3));
        assert_eq!(page.rgba.len(), 2 * 3 * 4);
        assert_eq!(&page.rgba[0..4], &[255, 127, 127, 255]);

        assert!(decode_capture_png(b"not-png", 1, 1).is_err());
    }

    #[test]
    fn should_reject_invalid_raster_sizes_before_touching_webview2() {
        let renderer = WebView2HtmlRenderer::new();
        for (width, height) in [(0, 10), (10, 0), (100_001, 1_000)] {
            let error = renderer
                .rasterize_html(b"<p>x</p>", width, height)
                .expect_err("非法尺寸应报错");
            match error {
                PrintError::System(message) => {
                    assert!(
                        message.contains("位图页面尺寸非法"),
                        "应为 PrintPage 上限错误: {message}"
                    );
                }
                other => panic!("应为系统错误，实际为 {other:?}"),
            }
        }
    }

    #[test]
    fn should_map_blank_inputs_and_failures_to_source_messages() {
        let renderer = WebView2HtmlRenderer::new();
        assert_eq!(
            renderer
                .render_pdf(b" \r\n".as_slice())
                .expect_err("空白 HTML 应报错"),
            PrintError::System(EMPTY_HTML_MESSAGE.to_owned())
        );
        assert_eq!(
            renderer
                .rasterize_html(b"\t".as_slice(), 10, 10)
                .expect_err("空白 HTML 应报错"),
            PrintError::System(EMPTY_HTML_MESSAGE.to_owned())
        );
        assert_eq!(
            map_pdf_failure("创建 WebView2 环境失败"),
            PrintError::System(PDF_RENDER_FAILED_MESSAGE.to_owned())
        );
        assert_eq!(
            map_raster_failure("HtmlGraphicsStrategy 渲染异常"),
            PrintError::System(RASTER_RENDER_FAILED_MESSAGE.to_owned())
        );
        // 固定文案不含内部诊断。
        assert!(!map_pdf_failure("内部细节").message().contains("内部细节"));
        assert!(
            !map_raster_failure("内部细节")
                .message()
                .contains("内部细节")
        );
    }

    #[test]
    fn should_create_unique_temp_workspaces_and_clean_on_drop() {
        let first = TempWorkspace::create().expect("临时目录应创建成功");
        let second = TempWorkspace::create().expect("临时目录应创建成功");
        assert!(first.path().is_dir());
        assert!(second.path().is_dir());
        assert_ne!(first.path(), second.path());
        let name = first
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .expect("目录名应为 UTF-8");
        assert!(name.starts_with("ol-webview2-"));
        assert!(name.contains(&std::process::id().to_string()));
        let first_path = first.path().to_path_buf();
        drop(first);
        assert!(!first_path.exists(), "Drop 应删除临时目录");
        drop(second);
    }

    #[test]
    fn should_render_html_and_png_with_real_webview2_when_smoke_enabled() {
        if std::env::var("OL_WEBVIEW2_SMOKE").as_deref() != Ok("1") {
            eprintln!("SKIP: 未设置 OL_WEBVIEW2_SMOKE=1，跳过真实 WebView2 冒烟");
            return;
        }
        let Some(version) = super::platform::runtime_version() else {
            eprintln!("SKIP: 未检测到 WebView2 Runtime，跳过真实 WebView2 冒烟");
            return;
        };
        eprintln!("WebView2 Runtime 版本: {version}");
        let renderer = WebView2HtmlRenderer::new();
        let html = b"<html><body><h1>Hello</h1></body></html>";
        let pdf = renderer
            .render_pdf(html)
            .expect("WebView2 应渲染出 PDF 字节");
        assert!(pdf.starts_with(b"%PDF"), "PDF 应以 %PDF 魔数开头");
        let document = lopdf::Document::load_mem(&pdf).expect("渲染产物应可被 lopdf 解析");
        assert!(!document.get_pages().is_empty(), "PDF 应至少包含一页");
        // PrintToPdf 设置的 A4 页面（8.27×11.69in = 595.44×841.68pt）应体现在 MediaBox。
        let (page_width, page_height) =
            first_page_media_box(&document).expect("PDF 首页应包含 MediaBox");
        assert!(
            (page_width - 595.44).abs() < 2.0,
            "A4 宽度应约为 595.44pt，实际 {page_width}"
        );
        assert!(
            (page_height - 841.68).abs() < 2.0,
            "A4 高度应约为 841.68pt，实际 {page_height}"
        );

        let page = renderer
            .rasterize_html(
                b"<html><body style=\"margin:0\"><div style=\"width:200px;height:150px;background:#000000\"></div></body></html>",
                200,
                150,
            )
            .expect("WebView2 应返回截图页面");
        assert_eq!((page.width_px, page.height_px), (200, 150));
        assert!(
            page.rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0] < 128 && pixel[1] < 128 && pixel[2] < 128),
            "截图不应为全白（黑色色块应可见）"
        );
    }
}
