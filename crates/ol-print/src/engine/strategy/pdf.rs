//! PDF 自绘式渲染策略。
//!
//! 核心逻辑：处理 PDF 来源以及先转 PDF 的 TEMPLATE/HTML 来源在 `VECTOR`/`BITMAP`/
//! `VECTOR_DRAW` 三种自绘式模式下的打印。源实现按模式分别走 PDFBox 矢量页、位图渲染与
//! 矢量绘制流；Rust 统一经 pdfium 按目标 DPI 光栅化为位图页，再交给位图后端打印（差异登记
//! parity）。
//!
//! DPI 口径：上下文给出正 DPI 时直接使用；否则查询打印机 DPI，无法获取时回退 72（对齐源
//! BITMAP 路径的 72 兜底）。份数取 `max(1, ctx.copies)`。

use ol_core::print::context::PdfPrintContext;

use crate::engine::backend::PrintPage;
use crate::engine::error::PrintError;
use crate::engine::strategy::{
    DEFAULT_PDF_DPI, RenderBackends, RenderRequest, RenderStrategy, ensure_self_drawn,
    map_app_error, positive_dpi, print_pages, printer_dpi, require_bytes,
};
use crate::source::rasterize_pdf;

/// 策略名称（用于错误文案）。
const STRATEGY_NAME: &str = "PdfRenderStrategy";

/// PDF 自绘式渲染策略（无状态）。
pub struct PdfRenderStrategy;

impl RenderStrategy for PdfRenderStrategy {
    /// 光栅化 PDF 并打印为位图页。
    ///
    /// 形参 `request`：渲染请求，内容必须为 PDF 字节；
    /// 形参 `printer`：目标打印机名；
    /// 形参 `backends`：渲染后端集合（pdfium 目录与位图后端）。
    fn render(
        &self,
        request: &RenderRequest<'_>,
        printer: &str,
        backends: &RenderBackends,
    ) -> Result<(), PrintError> {
        ensure_self_drawn(STRATEGY_NAME, request.mode)?;
        let pdf = require_bytes(request.content, STRATEGY_NAME)?;
        let dpi = effective_dpi(request.ctx, backends, printer);
        let images =
            rasterize_pdf(pdf, dpi, backends.pdfium_dir.as_deref()).map_err(map_app_error)?;
        let pages: Vec<PrintPage> = images.into_iter().map(PrintPage::from_rgba_image).collect();
        print_pages(backends, printer, &pages, request.ctx)
    }
}

/// 计算 PDF 光栅化有效 DPI。
///
/// 形参 `ctx`：打印渲染上下文；
/// 形参 `backends`：渲染后端集合；
/// 形参 `printer`：目标打印机名。
fn effective_dpi(ctx: &PdfPrintContext, backends: &RenderBackends, printer: &str) -> f32 {
    positive_dpi(ctx.dpi).unwrap_or_else(|| printer_dpi(backends, printer, DEFAULT_PDF_DPI))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process;
    use std::sync::Arc;

    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::model::PrintPanel;

    use super::{PdfRenderStrategy, effective_dpi};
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
            source: ContentSource::Pdf,
            mode,
            content_to_pdf: false,
            content,
            ctx,
        }
    }

    #[test]
    fn should_choose_effective_dpi_from_context_then_printer_then_72() {
        let mut ctx = PdfPrintContext::create_default();
        let bitmap = Arc::new(FakeBitmap::new(Some(203)));
        let doc = Arc::new(FakeDoc::new());
        let html = Arc::new(FakeHtml::new());
        let set = backends(
            bitmap.clone(),
            doc.clone(),
            html.clone(),
            empty_fonts("pdf-dpi"),
            None,
        );

        // 上下文 DPI 优先于打印机 DPI。
        ctx.dpi = 144.0;
        assert_eq!(effective_dpi(&ctx, &set, "P"), 144.0);
        // 上下文为 0 → 打印机 DPI。
        ctx.dpi = 0.0;
        assert_eq!(effective_dpi(&ctx, &set, "P"), 203.0);
        // 打印机 DPI 为 0 视为无效 → 72。
        let zero = Arc::new(FakeBitmap::new(Some(0)));
        let set_zero = backends(
            zero,
            doc.clone(),
            html.clone(),
            empty_fonts("pdf-dpi-zero"),
            None,
        );
        assert_eq!(effective_dpi(&ctx, &set_zero, "P"), 72.0);
        // 打印机 DPI 不可用 → 72。
        let none = Arc::new(FakeBitmap::new(None));
        let set_none = backends(none, doc, html, empty_fonts("pdf-dpi-none"), None);
        assert_eq!(effective_dpi(&ctx, &set_none, "P"), 72.0);
    }

    #[test]
    fn should_reject_non_bytes_content_and_doc_delivery_mode() {
        let ctx = PdfPrintContext::create_default();
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("pdf-errors"),
            None,
        );
        let panel = PrintPanel::default();
        let error = PdfRenderStrategy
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
                .contains("PdfRenderStrategy 要求 content 为 byte[]")
        );

        let error = PdfRenderStrategy
            .render(
                &request(RenderMode::Raw, RenderContent::Bytes(b"%PDF"), &ctx),
                "P",
                &set,
            )
            .expect_err("文档投递式应被拒绝");
        assert_eq!(
            error,
            PrintError::System("PdfRenderStrategy 不支持渲染模式: RAW".to_owned())
        );
    }

    #[test]
    fn should_report_missing_pdfium_as_system_error() {
        let ctx = PdfPrintContext::create_default();
        let missing_dir = PathBuf::from(format!(
            "ol-print-missing-pdfium-{}-not-created",
            process::id()
        ));
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("pdf-missing"),
            Some(missing_dir),
        );
        let error = PdfRenderStrategy
            .render(
                &request(RenderMode::Bitmap, RenderContent::Bytes(b"%PDF-1.4"), &ctx),
                "P",
                &set,
            )
            .expect_err("缺少 pdfium 应报错");
        assert!(matches!(error, PrintError::System(_)));
        assert!(
            error.message().contains("pdfium 动态库未找到"),
            "错误文案: {}",
            error.message()
        );
    }
}
