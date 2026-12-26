//! PrintPanel 模板自绘式渲染策略（`contentToPdf=false`）。
//!
//! 核心逻辑：对齐源 `PrintPanelGraphicsStrategy` 的空数据占位绘制语义——以 A4 595×842pt
//! 为页面构建 Graphics 渲染计划（空数据列表按 1 个占位标签渲染），经光栅后端输出位图页。
//! 源实现按模式分别投递矢量流（`VECTOR`/`VECTOR_DRAW`）或预渲染位图（`BITMAP`），Rust
//! 三种模式统一光栅化后交给位图后端打印（差异登记 parity）。
//!
//! DPI 口径：上下文给出正 DPI 时直接使用；否则查询打印机 DPI，无法获取时回退 300。
//! 份数取 `max(1, ctx.copies)`；空计划兜底一页 A4 白底。

use ol_core::print::context::PdfPrintContext;

use crate::engine::backend::PrintPage;
use crate::engine::error::PrintError;
use crate::engine::strategy::{
    A4_HEIGHT_PT, A4_WIDTH_PT, DEFAULT_GRAPHICS_DPI, RenderBackends, RenderRequest, RenderStrategy,
    a4_pixels, ensure_self_drawn, map_app_error, positive_dpi, print_pages, printer_dpi,
    require_panel,
};
use crate::raster::render_plan;
use crate::render::{POINTS_PER_MM, RenderInput, build_plan_graphics};

/// 策略名称（用于错误文案）。
const STRATEGY_NAME: &str = "PrintPanelGraphicsStrategy";

/// PrintPanel 模板自绘式渲染策略（无状态）。
pub struct PrintPanelGraphicsStrategy;

impl RenderStrategy for PrintPanelGraphicsStrategy {
    /// 构建 Graphics 计划、光栅化并打印为位图页。
    ///
    /// 形参 `request`：渲染请求，内容必须为模板面板；
    /// 形参 `printer`：目标打印机名；
    /// 形参 `backends`：渲染后端集合（字体注册表与位图后端）。
    fn render(
        &self,
        request: &RenderRequest<'_>,
        printer: &str,
        backends: &RenderBackends,
    ) -> Result<(), PrintError> {
        ensure_self_drawn(STRATEGY_NAME, request.mode)?;
        let panel = require_panel(request.content, STRATEGY_NAME)?;
        let dpi = effective_dpi(request.ctx, backends, printer);
        let input = RenderInput {
            panel,
            datas: &[],
            ctx: request.ctx,
            page_width_mm: A4_WIDTH_PT / POINTS_PER_MM,
            page_height_mm: A4_HEIGHT_PT / POINTS_PER_MM,
        };
        let plan = build_plan_graphics(&input, &backends.fonts).map_err(map_app_error)?;
        let images = render_plan(&plan, dpi).map_err(map_app_error)?;
        let pages: Vec<PrintPage> = if images.is_empty() {
            // 空计划兜底：至少一页 A4 白底，避免位图后端收到空页列表。
            let (width_px, height_px) = a4_pixels(dpi)?;
            vec![PrintPage::white(width_px, height_px)?]
        } else {
            images.into_iter().map(PrintPage::from_rgba_image).collect()
        };
        print_pages(backends, printer, &pages, request.ctx)
    }
}

/// 计算 Graphics 光栅化有效 DPI。
///
/// 形参 `ctx`：打印渲染上下文；
/// 形参 `backends`：渲染后端集合；
/// 形参 `printer`：目标打印机名。
fn effective_dpi(ctx: &PdfPrintContext, backends: &RenderBackends, printer: &str) -> f32 {
    positive_dpi(ctx.dpi).unwrap_or_else(|| printer_dpi(backends, printer, DEFAULT_GRAPHICS_DPI))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::model::{PrintAttribute, PrintModel, PrintPanel};

    use super::{PrintPanelGraphicsStrategy, effective_dpi};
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
            source: ContentSource::Template,
            mode,
            content_to_pdf: false,
            content,
            ctx,
        }
    }

    /// 构造含单个黑色边框组件的 60×40mm 面板（图形断言不依赖字体）。
    fn border_panel() -> PrintPanel {
        PrintPanel {
            paper_width: 60.0,
            paper_height: 40.0,
            paper_scale: 1,
            model_list: Some(vec![PrintModel {
                classify: Some("box".to_owned()),
                title: Some("边框".to_owned()),
                left: 1,
                top: 1,
                width: 58,
                height: 38,
                border: true,
                border_width: 1,
                border_line_solid: true,
                border_color: Some("#000000".to_owned()),
                ..PrintModel::default()
            }]),
            print_attribute: Some(PrintAttribute {
                print_paper_width: Some(60.0),
                print_paper_height: Some(40.0),
                print_paper_col_num: Some(1),
                print_paper_row_num: Some(1),
                print_orientation: Some("p".to_owned()),
                ..PrintAttribute::default()
            }),
            ..PrintPanel::default()
        }
    }

    #[test]
    fn should_choose_effective_dpi_from_context_then_printer_then_300() {
        let mut ctx = PdfPrintContext::create_default();
        let bitmap = Arc::new(FakeBitmap::new(Some(150)));
        let doc = Arc::new(FakeDoc::new());
        let html = Arc::new(FakeHtml::new());
        let set = backends(
            bitmap.clone(),
            doc.clone(),
            html.clone(),
            empty_fonts("panel-dpi"),
            None,
        );
        ctx.dpi = 72.0;
        assert_eq!(effective_dpi(&ctx, &set, "P"), 72.0);
        ctx.dpi = 0.0;
        assert_eq!(effective_dpi(&ctx, &set, "P"), 150.0);

        let none = Arc::new(FakeBitmap::new(None));
        let set_none = backends(none, doc, html, empty_fonts("panel-dpi-none"), None);
        assert_eq!(effective_dpi(&ctx, &set_none, "P"), 300.0);
    }

    #[test]
    fn should_render_empty_panel_as_white_a4_page_with_copies() {
        let panel = PrintPanel::default();
        let mut ctx = PdfPrintContext::create_default();
        ctx.copies = 2;
        let bitmap = Arc::new(FakeBitmap::new(Some(150)));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("panel-empty"),
            None,
        );
        PrintPanelGraphicsStrategy
            .render(
                &request(RenderMode::Bitmap, RenderContent::Panel(&panel), &ctx),
                "Printer-Panel",
                &set,
            )
            .expect("空面板渲染应成功");
        let records = bitmap.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].printer, "Printer-Panel");
        assert_eq!(records[0].copies, 2);
        assert_eq!(records[0].pages.len(), 1);
        let page = &records[0].pages[0];
        assert_eq!((page.width_px, page.height_px), (1240, 1754));
        assert!(
            page.rgba.iter().all(|&byte| byte == 255),
            "空面板应为纯白页"
        );

        // 上下文 DPI 优先：72 DPI → 595×842。
        ctx.dpi = 72.0;
        let bitmap_ctx = Arc::new(FakeBitmap::new(Some(150)));
        let set_ctx = backends(
            bitmap_ctx.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("panel-ctx-dpi"),
            None,
        );
        PrintPanelGraphicsStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Panel(&panel), &ctx),
                "Printer-Panel",
                &set_ctx,
            )
            .expect("72 DPI 渲染应成功");
        let pages = bitmap_ctx.pages();
        assert_eq!((pages[0].width_px, pages[0].height_px), (595, 842));
    }

    #[test]
    fn should_fallback_to_300_dpi_when_printer_dpi_unavailable() {
        let panel = PrintPanel::default();
        let ctx = PdfPrintContext::create_default();
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("panel-300"),
            None,
        );
        PrintPanelGraphicsStrategy
            .render(
                &request(RenderMode::VectorDraw, RenderContent::Panel(&panel), &ctx),
                "Printer-Panel",
                &set,
            )
            .expect("回退 300 DPI 渲染应成功");
        let pages = bitmap.pages();
        assert_eq!((pages[0].width_px, pages[0].height_px), (2479, 3508));
        assert_eq!(pages[0].rgba.len(), 2479 * 3508 * 4);
    }

    #[test]
    fn should_render_panel_components_with_ink() {
        let panel = border_panel();
        let mut ctx = PdfPrintContext::create_default();
        ctx.dpi = 72.0;
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("panel-border"),
            None,
        );
        PrintPanelGraphicsStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Panel(&panel), &ctx),
                "Printer-Panel",
                &set,
            )
            .expect("边框面板渲染应成功");
        let pages = bitmap.pages();
        assert_eq!((pages[0].width_px, pages[0].height_px), (595, 842));
        assert!(
            pages[0]
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| *px != [255, 255, 255, 255]),
            "边框组件应绘制非白像素"
        );
    }

    #[test]
    fn should_reject_bytes_content_and_doc_delivery_mode() {
        let ctx = PdfPrintContext::create_default();
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("panel-errors"),
            None,
        );
        let error = PrintPanelGraphicsStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Bytes(b"x"), &ctx),
                "P",
                &set,
            )
            .expect_err("字节内容应被拒绝");
        assert!(matches!(error, PrintError::System(_)));
        assert!(
            error
                .message()
                .contains("PrintPanelGraphicsStrategy 要求 content 为 PrintPanel")
        );

        let panel = PrintPanel::default();
        let error = PrintPanelGraphicsStrategy
            .render(
                &request(RenderMode::Raw, RenderContent::Panel(&panel), &ctx),
                "P",
                &set,
            )
            .expect_err("文档投递式应被拒绝");
        assert_eq!(
            error,
            PrintError::System("PrintPanelGraphicsStrategy 不支持渲染模式: RAW".to_owned())
        );
    }
}
