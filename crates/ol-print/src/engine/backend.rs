//! 打印引擎后端端口与位图页数据模型。
//!
//! 核心逻辑：`ol-print` 只定义平台无关的端口 trait，Windows FFI 实现位于 `ol-app::winspool`，
//! 测试注入内存假后端即可覆盖策略路由与参数传递：
//! - [`PrintPage`]：单页 RGBA8 位图（行优先，长度 = 宽 × 高 × 4）；
//! - [`BitmapPrinterBackend`]：自绘式策略统一出口（批量打印、可选流式逐页打印与 DPI 查询）；
//! - [`BitmapPrintJob`]：流式打印作业（PDF 等逐页渲染来源按页提交，内存只驻留当前页）；
//! - [`DocPrinterBackend`]：文档投递式策略出口（按 datatype 发送原始文档字节）；
//! - [`PrinterCatalog`]：系统打印机枚举端口；
//! - [`HtmlRenderer`]：HTML 渲染端口，P5 起由 `ol-app::webview2` 提供 WebView2 实现；
//!   [`UnavailableHtmlRenderer`] 保留给未装配端口或测试场景。
//!
//! 设计意图：端口与实现分离，使策略可脱离 Winspool 单测，也保持 `ol-print` 不依赖 `ol-app`
//! 与 Slint。

use image::RgbaImage;

use crate::engine::error::PrintError;

/// 单页允许的最大像素数（1 亿像素 ≈ 400MB RGBA），超过返回系统错误而非分配。
pub(crate) const MAX_PAGE_PIXELS: u64 = 100_000_000;

/// 校验页面像素尺寸：宽高非零且像素总数不超过 1 亿像素上限。
///
/// 形参 `width_px`：页面像素宽度；
/// 形参 `height_px`：页面像素高度。
///
/// 供位图页构造与平台渲染器（HTML 截图等）在分配前共用同一上限与错误文案。
pub fn ensure_page_size(width_px: u32, height_px: u32) -> Result<(), PrintError> {
    let pixels = u64::from(width_px) * u64::from(height_px);
    if width_px == 0 || height_px == 0 || pixels > MAX_PAGE_PIXELS {
        return Err(PrintError::system(format!(
            "位图页面尺寸非法: {width_px}×{height_px}"
        )));
    }
    Ok(())
}

/// HTML 渲染尚未接入时的固定系统错误文案（占位实现使用；P5 生产装配不再使用）。
pub const UNAVAILABLE_HTML_MESSAGE: &str = "HTML 渲染尚未接入";

/// 单页位图：RGBA8 行优先像素数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintPage {
    /// 页面像素宽度。
    pub width_px: u32,
    /// 页面像素高度。
    pub height_px: u32,
    /// RGBA8 行优先像素，长度必须等于 `width_px × height_px × 4`。
    pub rgba: Vec<u8>,
}

impl PrintPage {
    /// 由 RGBA 图像构造位图页。
    ///
    /// 形参 `image`：已解码的 RGBA 图像，尺寸即页面像素尺寸。
    pub fn from_rgba_image(image: RgbaImage) -> Self {
        let (width_px, height_px) = image.dimensions();
        Self {
            width_px,
            height_px,
            rgba: image.into_raw(),
        }
    }

    /// 构造纯白底位图页；零尺寸或像素数超限返回系统错误，避免超大分配。
    ///
    /// 形参 `width_px`：页面像素宽度；
    /// 形参 `height_px`：页面像素高度。
    pub fn white(width_px: u32, height_px: u32) -> Result<Self, PrintError> {
        ensure_page_size(width_px, height_px)?;
        let pixels = u64::from(width_px) * u64::from(height_px);
        let len = usize::try_from(pixels * 4)
            .map_err(|_| PrintError::system(format!("位图页面过大: {width_px}×{height_px}")))?;
        Ok(Self {
            width_px,
            height_px,
            rgba: vec![u8::MAX; len],
        })
    }
}

/// 流式位图打印作业：后端在一个打印作业内逐页接收页面。
///
/// 调用方按物理页序提交页面（多份打印时按份重复提交），全部页面提交成功后必须调用
/// [`BitmapPrintJob::finish`]；未 finish 即丢弃作业视为中止，由后端 RAII 清理已打开的
/// 文档/页面层级。该接口用于 PDF 等逐页渲染来源，避免一次持有全部页面位图。
pub trait BitmapPrintJob {
    /// 在作业内打印一页；调用顺序即物理页序。
    ///
    /// 形参 `page`：待打印位图页。
    fn print_page(&mut self, page: PrintPage) -> Result<(), PrintError>;

    /// 成功结束打印作业（结束文档并刷新到打印队列）。
    fn finish(&mut self) -> Result<(), PrintError>;
}

/// 位图打印后端：自绘式策略把渲染结果统一交给该端口打印。
pub trait BitmapPrinterBackend: Send + Sync {
    /// 按份数与页序打印位图页；空页列表或 0 份视为空操作。
    ///
    /// 形参 `printer`：目标打印机名；
    /// 形参 `pages`：待打印位图页（按页序）；
    /// 形参 `copies`：打印份数。
    fn print_pages(
        &self,
        printer: &str,
        pages: &[PrintPage],
        copies: u32,
    ) -> Result<(), PrintError>;

    /// 是否支持 [`BitmapPrinterBackend::begin_print_job`] 流式打印。
    ///
    /// 默认不支持；内存假后端与不关心峰值内存的调用方沿用聚合接口。
    fn supports_streaming(&self) -> bool {
        false
    }

    /// 打开一个流式打印作业（单作业内逐页提交）。
    ///
    /// 默认实现返回系统错误；支持流式的后端（GDI）在作业内复用同一设备上下文与文档，
    /// 内存只驻留当前页。
    ///
    /// 形参 `printer`：目标打印机名。
    fn begin_print_job(&self, printer: &str) -> Result<Box<dyn BitmapPrintJob>, PrintError> {
        Err(PrintError::system(format!(
            "位图后端不支持流式打印: {printer}"
        )))
    }

    /// 查询打印机横向分辨率（DPI）；无法获取时返回 `None`。
    ///
    /// 形参 `printer`：目标打印机名。
    fn printer_dpi(&self, printer: &str) -> Option<u32>;
}

/// 文档投递式打印后端：按 datatype 把原始文档字节投递到打印机。
pub trait DocPrinterBackend: Send + Sync {
    /// 发送一份文档字节。
    ///
    /// 形参 `printer`：目标打印机名；
    /// 形参 `datatype`：Winspool 数据类型（如 `RAW`/`PDF`/`TEXT`/`PNG`）；
    /// 形参 `bytes`：待投递的文档字节。
    fn send_document(&self, printer: &str, datatype: &str, bytes: &[u8]) -> Result<(), PrintError>;
}

/// 打印机枚举端口：返回系统可见打印机名称列表。
pub trait PrinterCatalog: Send + Sync {
    /// 返回系统打印机名称列表（枚举失败返回空列表）。
    fn list_printer_names(&self) -> Vec<String>;
}

/// HTML 渲染端口：P5 由 `ol-app::webview2` 注入 WebView2 实现（HTML→PDF 与截图）。
pub trait HtmlRenderer: Send + Sync {
    /// 把 HTML 字节渲染为成品 PDF 字节（供 HTML 转 PDF 路径复用 PDF 策略）。
    ///
    /// 形参 `html`：HTML 文本字节。
    fn render_pdf(&self, html: &[u8]) -> Result<Vec<u8>, PrintError>;

    /// 把 HTML 字节光栅化为白底页面位图（供 HTML 不转 PDF 的自绘式策略）。
    ///
    /// 形参 `html`：HTML 文本字节；
    /// 形参 `width`：目标页面像素宽度；
    /// 形参 `height`：目标页面像素高度。
    fn rasterize_html(&self, html: &[u8], width: u32, height: u32)
    -> Result<PrintPage, PrintError>;
}

/// 占位 HTML 渲染器（未装配端口/测试场景）：所有请求返回统一系统错误。
pub struct UnavailableHtmlRenderer;

impl HtmlRenderer for UnavailableHtmlRenderer {
    /// 返回 HTML 渲染尚未接入的系统错误。
    ///
    /// 形参 `_html`：HTML 字节（占位实现忽略）。
    fn render_pdf(&self, _html: &[u8]) -> Result<Vec<u8>, PrintError> {
        Err(PrintError::system(UNAVAILABLE_HTML_MESSAGE))
    }

    /// 返回 HTML 渲染尚未接入的系统错误。
    ///
    /// 形参 `_html`：HTML 字节（占位实现忽略）；
    /// 形参 `_width`：目标像素宽度（占位实现忽略）；
    /// 形参 `_height`：目标像素高度（占位实现忽略）。
    fn rasterize_html(
        &self,
        _html: &[u8],
        _width: u32,
        _height: u32,
    ) -> Result<PrintPage, PrintError> {
        Err(PrintError::system(UNAVAILABLE_HTML_MESSAGE))
    }
}

#[cfg(test)]
mod tests {
    use super::{PrintPage, UnavailableHtmlRenderer};
    use crate::engine::backend::{HtmlRenderer, UNAVAILABLE_HTML_MESSAGE};
    use crate::engine::error::PrintError;

    #[test]
    fn should_build_white_page_and_reject_invalid_sizes() {
        let page = PrintPage::white(3, 2).expect("3×2 白页应成功");
        assert_eq!(page.width_px, 3);
        assert_eq!(page.height_px, 2);
        assert_eq!(page.rgba.len(), 3 * 2 * 4);
        assert!(page.rgba.iter().all(|&byte| byte == 255));

        assert!(matches!(PrintPage::white(0, 1), Err(PrintError::System(_))));
        assert!(matches!(PrintPage::white(1, 0), Err(PrintError::System(_))));
        // 超过 1 亿像素上限必须拒绝而非分配。
        assert!(matches!(
            PrintPage::white(100_001, 1_000),
            Err(PrintError::System(_))
        ));
    }

    #[test]
    fn should_return_unavailable_error_for_placeholder_html_renderer() {
        let renderer = UnavailableHtmlRenderer;
        let pdf_error = renderer
            .render_pdf(b"<p>x</p>")
            .expect_err("占位渲染器应报错");
        assert_eq!(
            pdf_error,
            PrintError::System(UNAVAILABLE_HTML_MESSAGE.to_owned())
        );
        let html_error = renderer
            .rasterize_html(b"<p>x</p>", 100, 100)
            .expect_err("占位渲染器应报错");
        assert_eq!(
            html_error,
            PrintError::System(UNAVAILABLE_HTML_MESSAGE.to_owned())
        );
    }
}
