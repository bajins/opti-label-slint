//! SVG 自绘式渲染策略。
//!
//! 核心逻辑：对齐源 `SvgRenderStrategy`——把 SVG 光栅化为白底位图后仅输出首页。尺寸优先
//! 取 SVG 自身宽高（`usvg` 解析后的内在尺寸），为 0、非有限或超出画布上限时回退 A4 页面
//! 像素（`round(595×dpi/72)` × `round(842×dpi/72)`，`dpi<=0` 时按 72）。
//!
//! 实现差异：源使用 svgSalamander/AWT 渲染，Rust 使用 resvg/usvg 并仅允许 data URI 图片
//! （差异登记 parity）。

use crate::engine::backend::PrintPage;
use std::slice::from_ref;

use crate::engine::error::PrintError;
use crate::engine::strategy::{
    POINTS_PER_INCH, RenderBackends, RenderRequest, RenderStrategy, a4_pixels, ctx_dpi,
    ensure_self_drawn, map_app_error, print_pages, require_bytes,
};
use crate::source::{MAX_SVG_DIMENSION, rasterize_svg, svg_intrinsic_size};

/// 策略名称（用于错误文案）。
const STRATEGY_NAME: &str = "SvgRenderStrategy";

/// SVG 自绘式渲染策略（无状态）。
pub struct SvgRenderStrategy;

impl RenderStrategy for SvgRenderStrategy {
    /// 解析 SVG 尺寸、光栅化并打印为单页位图。
    ///
    /// 形参 `request`：渲染请求，内容必须为 SVG 字节；
    /// 形参 `printer`：目标打印机名；
    /// 形参 `backends`：渲染后端集合（位图后端）。
    fn render(
        &self,
        request: &RenderRequest<'_>,
        printer: &str,
        backends: &RenderBackends,
    ) -> Result<(), PrintError> {
        ensure_self_drawn(STRATEGY_NAME, request.mode)?;
        let svg = require_bytes(request.content, STRATEGY_NAME)?;
        let dpi = ctx_dpi(request.ctx, POINTS_PER_INCH);
        let (fallback_width, fallback_height) = a4_pixels(dpi)?;
        let (width, height) = resolve_size(svg, fallback_width, fallback_height)?;
        let image = rasterize_svg(svg, width, height).map_err(map_app_error)?;
        let page = PrintPage::from_rgba_image(image);
        print_pages(backends, printer, from_ref(&page), request.ctx)
    }
}

/// 解析 SVG 目标画布尺寸：每轴优先内在尺寸，无效时回退 A4 页面像素。
///
/// 形参 `svg`：SVG 字节；
/// 形参 `fallback_width`：回退宽度（像素）；
/// 形参 `fallback_height`：回退高度（像素）。
fn resolve_size(
    svg: &[u8],
    fallback_width: u32,
    fallback_height: u32,
) -> Result<(u32, u32), PrintError> {
    let (width, height) = svg_intrinsic_size(svg).map_err(map_app_error)?;
    Ok((
        valid_dimension(width).unwrap_or(fallback_width),
        valid_dimension(height).unwrap_or(fallback_height),
    ))
}

/// 把内在尺寸取整为合法像素尺寸；非有限、非正或超过画布上限返回 `None`。
///
/// 形参 `value`：SVG 内在宽或高（像素，浮点）。
fn valid_dimension(value: f32) -> Option<u32> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let rounded = value.round();
    if rounded < 1.0 || rounded > MAX_SVG_DIMENSION as f32 {
        return None;
    }
    Some(rounded as u32)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::model::PrintPanel;

    use super::{SvgRenderStrategy, valid_dimension};
    use crate::engine::backend::PrintPage;
    use crate::engine::error::PrintError;
    use crate::engine::request::{ContentSource, RenderMode};
    use crate::engine::strategy::test_support::{
        FakeBitmap, FakeDoc, FakeHtml, backends, empty_fonts,
    };
    use crate::engine::strategy::{RenderContent, RenderRequest, RenderStrategy};

    /// 不透明白。
    const WHITE: [u8; 4] = [255, 255, 255, 255];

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
            source: ContentSource::Svg,
            mode,
            content_to_pdf: false,
            content,
            ctx,
        }
    }

    /// 取页面指定坐标的 RGBA 像素。
    ///
    /// 形参 `page`：位图页；
    /// 形参 `x`/`y`：像素坐标。
    fn pixel(page: &PrintPage, x: u32, y: u32) -> [u8; 4] {
        let index = ((y * page.width_px + x) * 4) as usize;
        [
            page.rgba[index],
            page.rgba[index + 1],
            page.rgba[index + 2],
            page.rgba[index + 3],
        ]
    }

    #[test]
    fn should_validate_intrinsic_dimension() {
        assert_eq!(valid_dimension(100.4), Some(100));
        assert_eq!(valid_dimension(100.6), Some(101));
        assert_eq!(valid_dimension(1.0), Some(1));
        assert_eq!(valid_dimension(10_000.0), Some(10_000));
        assert_eq!(valid_dimension(10_000.6), None);
        assert_eq!(valid_dimension(0.0), None);
        assert_eq!(valid_dimension(0.2), None);
        assert_eq!(valid_dimension(-5.0), None);
        assert_eq!(valid_dimension(f32::NAN), None);
        assert_eq!(valid_dimension(f32::INFINITY), None);
    }

    #[test]
    fn should_rasterize_svg_at_intrinsic_size_on_white_background() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"><rect x="10" y="10" width="40" height="20" fill="#e02020"/></svg>"##;
        let mut ctx = PdfPrintContext::create_default();
        ctx.copies = 2;
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("svg-size"),
            None,
        );
        SvgRenderStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Bytes(svg), &ctx),
                "Printer-Svg",
                &set,
            )
            .expect("SVG 渲染应成功");
        let records = bitmap.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].printer, "Printer-Svg");
        assert_eq!(records[0].copies, 2);
        assert_eq!(records[0].pages.len(), 1, "SVG 策略仅输出首页");
        let page = &records[0].pages[0];
        assert_eq!((page.width_px, page.height_px), (100, 50));
        assert_eq!(pixel(page, 0, 0), WHITE, "SVG 透明区域应合成到白底");
        let inside = pixel(page, 20, 15);
        assert!(
            inside[0] > 200 && inside[1] < 80,
            "矩形内部颜色: {inside:?}"
        );
    }

    #[test]
    fn should_fallback_to_a4_pixels_when_intrinsic_size_invalid() {
        // 内在尺寸超过画布上限：回退 A4 595×842（dpi=0 → 72）。
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="99999" height="99999"><rect width="10" height="10" fill="#000000"/></svg>"##;
        let ctx = PdfPrintContext::create_default();
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("svg-fallback"),
            None,
        );
        SvgRenderStrategy
            .render(
                &request(RenderMode::Bitmap, RenderContent::Bytes(svg), &ctx),
                "Printer-Svg",
                &set,
            )
            .expect("回退 A4 的 SVG 渲染应成功");
        let pages = bitmap.pages();
        assert_eq!((pages[0].width_px, pages[0].height_px), (595, 842));

        // 无效尺寸的 SVG 解析失败仍返回系统错误。
        let error = SvgRenderStrategy
            .render(
                &request(
                    RenderMode::Vector,
                    RenderContent::Bytes(b"<svg><rect"),
                    &ctx,
                ),
                "P",
                &set,
            )
            .expect_err("坏 SVG 应报错");
        assert!(matches!(error, PrintError::System(_)));
        assert!(
            error.message().starts_with("SVG 解析失败: "),
            "错误文案: {}",
            error.message()
        );
    }

    #[test]
    fn should_reject_panel_content_and_doc_delivery_mode() {
        let ctx = PdfPrintContext::create_default();
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("svg-errors"),
            None,
        );
        let panel = PrintPanel::default();
        let error = SvgRenderStrategy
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
                .contains("SvgRenderStrategy 要求 content 为 byte[]")
        );

        let error = SvgRenderStrategy
            .render(
                &request(RenderMode::Raw, RenderContent::Bytes(b"x"), &ctx),
                "P",
                &set,
            )
            .expect_err("文档投递式应被拒绝");
        assert_eq!(
            error,
            PrintError::System("SvgRenderStrategy 不支持渲染模式: RAW".to_owned())
        );
    }
}
