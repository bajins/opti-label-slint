//! HTML（不转 PDF）自绘式渲染策略。
//!
//! 核心逻辑：对齐源 `HtmlGraphicsStrategy`——HTML 字节按 A4 页面像素尺寸交给
//! [`HtmlRenderer::rasterize_html`] 光栅化为白底位图，仅输出首页。页面像素尺寸为
//! `round(595×dpi/72)` × `round(842×dpi/72)`，`dpi<=0` 时按 72。
//!
//! 端口说明：P3c 默认实现 [`UnavailableHtmlRenderer`](crate::engine::backend::UnavailableHtmlRenderer)
//! 返回系统错误「HTML 渲染尚未接入」；P5 起 `PrintServices` 注入 `ol-app::webview2` 的
//! WebView2 实现（截图白底合成，差异见 parity P-224）。

use std::slice::from_ref;

use crate::engine::error::PrintError;
use crate::engine::strategy::{
    POINTS_PER_INCH, RenderBackends, RenderRequest, RenderStrategy, a4_pixels, ctx_dpi,
    ensure_self_drawn, print_pages, require_bytes,
};

/// 策略名称（用于错误文案）。
const STRATEGY_NAME: &str = "HtmlGraphicsStrategy";

/// HTML（不转 PDF）自绘式渲染策略（无状态）。
pub struct HtmlGraphicsStrategy;

impl RenderStrategy for HtmlGraphicsStrategy {
    /// 光栅化 HTML 并打印为单页位图。
    ///
    /// 形参 `request`：渲染请求，内容必须为 HTML 字节；
    /// 形参 `printer`：目标打印机名；
    /// 形参 `backends`：渲染后端集合（HTML 渲染端口与位图后端）。
    fn render(
        &self,
        request: &RenderRequest<'_>,
        printer: &str,
        backends: &RenderBackends,
    ) -> Result<(), PrintError> {
        ensure_self_drawn(STRATEGY_NAME, request.mode)?;
        let html = require_bytes(request.content, STRATEGY_NAME)?;
        let dpi = ctx_dpi(request.ctx, POINTS_PER_INCH);
        let (width, height) = a4_pixels(dpi)?;
        let page = backends.html.rasterize_html(html, width, height)?;
        print_pages(backends, printer, from_ref(&page), request.ctx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::model::PrintPanel;

    use super::HtmlGraphicsStrategy;
    use crate::engine::backend::{HtmlRenderer, UNAVAILABLE_HTML_MESSAGE, UnavailableHtmlRenderer};
    use crate::engine::error::PrintError;
    use crate::engine::request::{ContentSource, RenderMode};
    use crate::engine::strategy::test_support::{
        FakeBitmap, FakeDoc, FakeHtml, backends, empty_fonts,
    };
    use crate::engine::strategy::{RenderContent, RenderRequest, RenderStrategy};

    /// 构造测试用渲染请求。
    ///
    /// 形参 `mode`：渲染模式；
    /// 形参 `content`：请求内容；
    /// 形参 `ctx`：打印上下文。
    fn request<'a>(
        mode: RenderMode,
        content: RenderContent<'a>,
        ctx: &'a PdfPrintContext,
    ) -> RenderRequest<'a> {
        RenderRequest {
            source: ContentSource::Html,
            mode,
            content_to_pdf: false,
            content,
            ctx,
        }
    }

    #[test]
    fn should_route_html_to_renderer_and_print_single_page() {
        let html_bytes = b"<p>hello</p>";
        let mut ctx = PdfPrintContext::create_default();
        ctx.copies = 2;
        let bitmap = Arc::new(FakeBitmap::new(None));
        let html = Arc::new(FakeHtml::new());
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            html.clone(),
            empty_fonts("html-render"),
            None,
        );
        HtmlGraphicsStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Bytes(html_bytes), &ctx),
                "Printer-Html",
                &set,
            )
            .expect("HTML 自绘渲染应成功");
        assert_eq!(
            html.records(),
            vec![(html_bytes.to_vec(), 595, 842)],
            "HTML 渲染器应收到原始字节与 A4 像素尺寸"
        );
        let records = bitmap.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].printer, "Printer-Html");
        assert_eq!(records[0].copies, 2);
        assert_eq!(records[0].pages.len(), 1, "HTML 策略仅输出首页");
        assert_eq!(
            (records[0].pages[0].width_px, records[0].pages[0].height_px),
            (595, 842)
        );

        // 上下文 DPI 缩放页面像素尺寸。
        ctx.dpi = 144.0;
        let bitmap_dpi = Arc::new(FakeBitmap::new(None));
        let html_dpi = Arc::new(FakeHtml::new());
        let set_dpi = backends(
            bitmap_dpi.clone(),
            Arc::new(FakeDoc::new()),
            html_dpi.clone(),
            empty_fonts("html-dpi"),
            None,
        );
        HtmlGraphicsStrategy
            .render(
                &request(
                    RenderMode::VectorDraw,
                    RenderContent::Bytes(html_bytes),
                    &ctx,
                ),
                "Printer-Html",
                &set_dpi,
            )
            .expect("144 DPI HTML 渲染应成功");
        assert_eq!(html_dpi.records(), vec![(html_bytes.to_vec(), 1190, 1684)]);
        let pages = bitmap_dpi.pages();
        assert_eq!((pages[0].width_px, pages[0].height_px), (1190, 1684));
    }

    #[test]
    fn should_propagate_renderer_failure_and_placeholder_error() {
        let ctx = PdfPrintContext::create_default();
        let injected = PrintError::System("HTML 渲染 PDF 失败".to_owned());
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::failing(injected.clone())),
            empty_fonts("html-failure"),
            None,
        );
        let error = HtmlGraphicsStrategy
            .render(
                &request(RenderMode::Bitmap, RenderContent::Bytes(b"<p>x</p>"), &ctx),
                "P",
                &set,
            )
            .expect_err("渲染器错误应上抛");
        assert_eq!(error, injected);

        // P3c 默认占位渲染器返回统一系统错误。
        let placeholder = UnavailableHtmlRenderer;
        assert_eq!(
            placeholder
                .rasterize_html(b"<p>x</p>", 10, 10)
                .expect_err("占位实现应报错"),
            PrintError::System(UNAVAILABLE_HTML_MESSAGE.to_owned())
        );
        assert_eq!(
            placeholder
                .render_pdf(b"<p>x</p>")
                .expect_err("占位实现应报错"),
            PrintError::System(UNAVAILABLE_HTML_MESSAGE.to_owned())
        );
    }

    #[test]
    fn should_reject_panel_content_and_doc_delivery_mode() {
        let ctx = PdfPrintContext::create_default();
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("html-errors"),
            None,
        );
        let panel = PrintPanel::default();
        let error = HtmlGraphicsStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Panel(&panel), &ctx),
                "P",
                &set,
            )
            .expect_err("Panel 内容应被拒绝");
        assert!(matches!(error, PrintError::System(_)));
        assert!(
            error
                .message()
                .contains("HtmlGraphicsStrategy 要求 content 为 byte[]")
        );

        let error = HtmlGraphicsStrategy
            .render(
                &request(RenderMode::Raw, RenderContent::Bytes(b"x"), &ctx),
                "P",
                &set,
            )
            .expect_err("文档投递式应被拒绝");
        assert_eq!(
            error,
            PrintError::System("HtmlGraphicsStrategy 不支持渲染模式: RAW".to_owned())
        );
    }
}
