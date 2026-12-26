//! PDF 自绘式渲染策略。
//!
//! 核心逻辑：处理 PDF 来源以及先转 PDF 的 TEMPLATE/HTML 来源在 `VECTOR`/`BITMAP`/
//! `VECTOR_DRAW` 三种自绘式模式下的打印。源实现按模式分别走 PDFBox 矢量页、位图渲染与
//! 矢量绘制流；Rust 统一经 pdfium 按目标 DPI 光栅化为位图页，再交给位图后端打印（差异登记
//! parity）。
//!
//! 内存策略：位图后端支持流式打印（GDI）时逐页光栅化并立即提交到同一次打印作业，任何时刻
//! 只驻留一页 RGBA，避免多页大 PDF 全量驻留导致 OOM；多份打印按份重复光栅化（保持逐份
//! 页序，代价是重复渲染）。后端不支持流式时回退聚合路径（测试假后端等）。
//!
//! DPI 口径：上下文给出正 DPI 时直接使用；否则查询打印机 DPI，无法获取时回退 72（对齐源
//! BITMAP 路径的 72 兜底）。份数取 `max(1, ctx.copies)`。

use image::RgbaImage;
use ol_core::print::context::PdfPrintContext;

use crate::engine::backend::{BitmapPrintJob, PrintPage};
use crate::engine::error::PrintError;
use crate::engine::strategy::{
    DEFAULT_PDF_DPI, RenderBackends, RenderRequest, RenderStrategy, copies, ensure_self_drawn,
    map_app_error, positive_dpi, print_pages, printer_dpi, require_bytes,
};
use crate::source::{rasterize_pdf, rasterize_pdf_visit};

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
        let page_count = copies(request.ctx);
        if backends.bitmap.supports_streaming() {
            return stream_pdf(pdf, dpi, backends, printer, page_count);
        }
        // 回退聚合路径：一次性持有全部页面（仅用于不支持流式的后端）。
        let images =
            rasterize_pdf(pdf, dpi, backends.pdfium_dir.as_deref()).map_err(map_app_error)?;
        let pages: Vec<PrintPage> = images.into_iter().map(PrintPage::from_rgba_image).collect();
        print_pages(backends, printer, &pages, request.ctx)
    }
}

/// 按份数逐页流式打印 PDF：每份重复渲染一遍文档，内存只驻留当前页。
///
/// 形参 `pdf`：PDF 文件字节；
/// 形参 `dpi`：光栅化 DPI；
/// 形参 `backends`：渲染后端集合；
/// 形参 `printer`：目标打印机名；
/// 形参 `copies`：打印份数（调用方保证 ≥1）。
fn stream_pdf(
    pdf: &[u8],
    dpi: f32,
    backends: &RenderBackends,
    printer: &str,
    copies: u32,
) -> Result<(), PrintError> {
    let mut job = backends.bitmap.begin_print_job(printer)?;
    print_copies(job.as_mut(), copies, |emit| {
        rasterize_pdf_visit::<PrintError, _>(
            pdf,
            dpi,
            backends.pdfium_dir.as_deref(),
            |_index, image: RgbaImage| emit(PrintPage::from_rgba_image(image)),
        )
    })?;
    job.finish()
}

/// 以「每份渲染一遍并逐页提交」的方式驱动流式作业。
///
/// 形参 `job`：已打开的流式打印作业；
/// 形参 `copies`：打印份数（0 按 1 处理）；
/// 形参 `render_pass`：单份渲染回调，通过 `emit` 按页序提交页面。
///
/// 任一阶段失败立即返回错误；作业由调用方丢弃（后端 RAII 中止未完成的文档）。
fn print_copies<F>(
    job: &mut dyn BitmapPrintJob,
    copies: u32,
    mut render_pass: F,
) -> Result<(), PrintError>
where
    F: FnMut(&mut dyn FnMut(PrintPage) -> Result<(), PrintError>) -> Result<(), PrintError>,
{
    for _ in 0..copies.max(1) {
        render_pass(&mut |page| job.print_page(page))?;
    }
    Ok(())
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

    use super::{PdfRenderStrategy, effective_dpi, print_copies};
    use crate::engine::backend::{BitmapPrintJob, PrintPage};
    use crate::engine::error::PrintError;
    use crate::engine::request::{ContentSource, RenderMode};
    use crate::engine::strategy::test_support::{
        FakeBitmap, FakeDoc, FakeHtml, backends, empty_fonts,
    };
    use crate::engine::strategy::{RenderContent, RenderRequest, RenderStrategy};

    /// 记录页序与完成状态的假流式作业。
    #[derive(Default)]
    struct RecordingJob {
        /// 按提交顺序记录的页面。
        pages: Vec<PrintPage>,
        /// 是否调用了 `finish`。
        finished: bool,
    }

    impl BitmapPrintJob for RecordingJob {
        /// 记录一页。
        ///
        /// 形参 `page`：待打印位图页。
        fn print_page(&mut self, page: PrintPage) -> Result<(), PrintError> {
            self.pages.push(page);
            Ok(())
        }

        /// 标记作业完成。
        fn finish(&mut self) -> Result<(), PrintError> {
            self.finished = true;
            Ok(())
        }
    }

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
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("pdf-missing"),
            Some(missing_dir.clone()),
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
        // 不支持流式的后端走聚合路径：不打开流式作业。
        assert!(bitmap.records().is_empty(), "聚合路径在绑定 pdfium 前失败");
        assert!(bitmap.stream_records().is_empty());

        // 支持流式的后端先打开作业，再在逐页光栅化阶段因缺少 pdfium 失败，作业被丢弃
        // （未 finish），避免聚合驻留；该路径的页序控制由 print_copies 单测覆盖。
        let streaming = Arc::new(FakeBitmap::new(None).with_streaming());
        let streaming_set = backends(
            streaming.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("pdf-missing-stream"),
            Some(missing_dir),
        );
        let error = PdfRenderStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Bytes(b"%PDF-1.4"), &ctx),
                "P",
                &streaming_set,
            )
            .expect_err("流式路径缺少 pdfium 同样应报错");
        assert!(error.message().contains("pdfium 动态库未找到"));
        let records = streaming.stream_records();
        assert_eq!(records.len(), 1, "应打开一次流式打印作业");
        assert_eq!(records[0].printer, "P");
        assert!(records[0].pages.is_empty());
        assert!(!records[0].finished, "失败路径不应 finish 作业");
    }

    #[test]
    fn should_stream_each_copy_page_wise_in_order() {
        // 两份 × 每份两页：页序必须是「份内按页、份间重复」，与逐份打印一致。
        let mut job = RecordingJob::default();
        let mut pass = 0u32;
        print_copies(&mut job, 2, |emit| {
            pass += 1;
            emit(PrintPage::white(pass, 1)?)?;
            emit(PrintPage::white(pass, 2)?)?;
            Ok(())
        })
        .expect("两份页面应全部提交");
        let shape: Vec<(u32, u32)> = job
            .pages
            .iter()
            .map(|page| (page.width_px, page.height_px))
            .collect();
        assert_eq!(shape, vec![(1, 1), (1, 2), (2, 1), (2, 2)]);
        // print_copies 不负责 finish（由调用方在全部份数成功后调用）。
        assert!(!job.finished);
    }

    #[test]
    fn should_treat_zero_copies_as_one_and_stop_on_first_error() {
        // 0 份按 1 份处理（对齐 Copies(max(1, ...))）。
        let mut job = RecordingJob::default();
        let mut passes = 0;
        print_copies(&mut job, 0, |emit| {
            passes += 1;
            emit(PrintPage::white(1, 1)?)
        })
        .expect("0 份应按 1 份打印");
        assert_eq!(passes, 1);
        assert_eq!(job.pages.len(), 1);

        // 渲染/打印错误立即中止，不再继续后续份数。
        let mut failing = RecordingJob::default();
        let mut failing_passes = 0;
        let error = print_copies(&mut failing, 3, |emit| {
            failing_passes += 1;
            emit(PrintPage::white(1, 1)?)?;
            Err(PrintError::system("流式打印失败"))
        })
        .expect_err("页面错误应中止");
        assert_eq!(error, PrintError::System("流式打印失败".to_owned()));
        assert_eq!(failing_passes, 1);
        assert_eq!(failing.pages.len(), 1);
        assert!(!failing.finished);
    }
}
