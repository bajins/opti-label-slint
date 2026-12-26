//! 图片自绘式渲染策略。
//!
//! 核心逻辑：对齐源 `ImageRenderStrategy`——解码图片字节后在白底 A4 画布上居中 1:1 绘制
//! 原图（不随 DPI 缩放图片像素），仅输出首页。页面像素尺寸按
//! `round(595×dpi/72)` × `round(842×dpi/72)` 计算，`dpi<=0` 时按 72（缩放系数 1）。
//!
//! 图片解码失败对齐源 `IllegalArgumentException`，统一转为系统错误；图片大于页面时从页面
//! 左上角绘制并裁剪超出部分。

use crate::engine::backend::PrintPage;
use crate::engine::error::PrintError;
use crate::engine::strategy::{
    POINTS_PER_INCH, RenderBackends, RenderRequest, RenderStrategy, a4_pixels, ctx_dpi,
    ensure_self_drawn, print_pages, require_bytes,
};
use std::slice::from_ref;

use image::DynamicImage;
use image::load_from_memory;

/// 策略名称（用于错误文案）。
const STRATEGY_NAME: &str = "ImageRenderStrategy";

/// 图片自绘式渲染策略（无状态）。
pub struct ImageRenderStrategy;

impl RenderStrategy for ImageRenderStrategy {
    /// 解码图片、居中合成到白底 A4 页面并打印。
    ///
    /// 形参 `request`：渲染请求，内容必须为图片字节；
    /// 形参 `printer`：目标打印机名；
    /// 形参 `backends`：渲染后端集合（位图后端）。
    fn render(
        &self,
        request: &RenderRequest<'_>,
        printer: &str,
        backends: &RenderBackends,
    ) -> Result<(), PrintError> {
        ensure_self_drawn(STRATEGY_NAME, request.mode)?;
        let bytes = require_bytes(request.content, STRATEGY_NAME)?;
        let image = load_from_memory(bytes).map_err(|error| {
            PrintError::system(format!("ImageRenderStrategy 无法解码图片字节: {error}"))
        })?;
        let dpi = ctx_dpi(request.ctx, POINTS_PER_INCH);
        let page = compose_centered_page(&image, dpi)?;
        print_pages(backends, printer, from_ref(&page), request.ctx)
    }
}

/// 把图片 1:1 居中合成到白底 A4 页面。
///
/// 形参 `image`：已解码图片；
/// 形参 `dpi`：页面渲染 DPI。
fn compose_centered_page(image: &DynamicImage, dpi: f32) -> Result<PrintPage, PrintError> {
    let (page_width, page_height) = a4_pixels(dpi)?;
    let mut page = PrintPage::white(page_width, page_height)?;
    let rgba = image.to_rgba8();
    let (image_width, image_height) = rgba.dimensions();
    // 居中偏移：页面减图片尺寸除 2，负值钳为 0（图片大于页面时从左上角绘制）。
    let offset_x = ((i64::from(page_width) - i64::from(image_width)).max(0) / 2) as u32;
    let offset_y = ((i64::from(page_height) - i64::from(image_height)).max(0) / 2) as u32;
    // 只复制落在页面范围内的像素（超出部分裁剪），透明/半透明像素与白底合成。
    let copy_width = image_width.min(page_width - offset_x);
    let copy_height = image_height.min(page_height - offset_y);
    let source = rgba.as_raw();
    for row in 0..copy_height {
        let source_row = row as usize * image_width as usize * 4;
        let target_row = (offset_y + row) as usize * page_width as usize * 4;
        for col in 0..copy_width {
            let source_index = source_row + col as usize * 4;
            let target_index = target_row + (offset_x + col) as usize * 4;
            page.rgba[target_index..target_index + 4].copy_from_slice(&blend_over_white(
                source[source_index],
                source[source_index + 1],
                source[source_index + 2],
                source[source_index + 3],
            ));
        }
    }
    Ok(page)
}

/// 把非预乘 RGBA 像素与不透明白底做 source-over 合成。
///
/// 形参 `red`：源像素红色通道；
/// 形参 `green`：源像素绿色通道；
/// 形参 `blue`：源像素蓝色通道；
/// 形参 `alpha`：源像素 alpha（0 完全透明，255 完全不透明）。
fn blend_over_white(red: u8, green: u8, blue: u8, alpha: u8) -> [u8; 4] {
    let weight = u32::from(alpha);
    let inverse = u32::from(u8::MAX - alpha);
    // 每通道 round((src×alpha + 255×inverse)/255)：+127 实现四舍五入。
    let blend = |channel: u8| -> u8 {
        ((u32::from(channel) * weight + u32::from(u8::MAX) * inverse + 127) / 255) as u8
    };
    // 输出页面为不透明白底，alpha 通道固定 255。
    [blend(red), blend(green), blend(blue), u8::MAX]
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use image::{ImageFormat, Rgba, RgbaImage};
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::model::PrintPanel;

    use super::{ImageRenderStrategy, blend_over_white};
    use crate::engine::backend::PrintPage;
    use crate::engine::error::PrintError;
    use crate::engine::request::{ContentSource, RenderMode};
    use crate::engine::strategy::test_support::{
        FakeBitmap, FakeDoc, FakeHtml, backends, empty_fonts,
    };
    use crate::engine::strategy::{RenderContent, RenderRequest, RenderStrategy};

    /// 测试图片颜色（不透明红）。
    const RED: [u8; 4] = [200, 10, 20, 255];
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
            source: ContentSource::Image,
            mode,
            content_to_pdf: false,
            content,
            ctx,
        }
    }

    /// 编码指定尺寸的纯色 PNG。
    ///
    /// 形参 `width`/`height`：图片像素尺寸；
    /// 形参 `color`：像素颜色。
    fn solid_png(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        let image = RgbaImage::from_pixel(width, height, Rgba(color));
        let mut cursor = Cursor::new(Vec::new());
        image
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("测试 PNG 应编码成功");
        cursor.into_inner()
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

    /// 渲染给定 PNG 并返回位图页列表。
    ///
    /// 形参 `png`：PNG 字节；
    /// 形参 `ctx`：打印上下文。
    fn render_pages(png: &[u8], ctx: &PdfPrintContext) -> Vec<PrintPage> {
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("image-alpha"),
            None,
        );
        ImageRenderStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Bytes(png), ctx),
                "Printer-Image",
                &set,
            )
            .expect("图片渲染应成功");
        bitmap.pages()
    }

    #[test]
    fn should_blend_pixel_channels_over_white() {
        assert_eq!(blend_over_white(0, 0, 0, 0), WHITE);
        assert_eq!(blend_over_white(200, 10, 20, 0), WHITE);
        assert_eq!(blend_over_white(200, 10, 20, 255), [200, 10, 20, 255]);
        assert_eq!(blend_over_white(200, 10, 20, 128), [227, 132, 137, 255]);
        assert_eq!(blend_over_white(255, 255, 255, 128), WHITE);
        // alpha=1 的黑色几乎完全由白底决定。
        assert_eq!(blend_over_white(0, 0, 0, 1), [254, 254, 254, 255]);
    }

    #[test]
    fn should_compose_transparent_pixels_over_white() {
        // 全透明像素的 RGB 是 0（常见透明 PNG）：必须与白底合成后输出白色，
        // 不能把 RGB=0 原样写入页面（GDI BI_RGB 忽略 alpha，会打印成黑色）。
        let png = solid_png(4, 2, [200, 10, 20, 0]);
        let ctx = PdfPrintContext::create_default();
        let pages = render_pages(&png, &ctx);
        assert_eq!(pixel(&pages[0], 295, 420), WHITE);
        assert_eq!(pixel(&pages[0], 298, 421), WHITE);
        assert_eq!(pixel(&pages[0], 0, 0), WHITE);
    }

    #[test]
    fn should_blend_semi_transparent_pixels_over_white() {
        // alpha=128：输出 = round(src×128/255 + 255×127/255)，alpha 固定 255。
        let png = solid_png(4, 2, [200, 10, 20, 128]);
        let ctx = PdfPrintContext::create_default();
        let pages = render_pages(&png, &ctx);
        assert_eq!(pixel(&pages[0], 295, 420), [227, 132, 137, 255]);
    }

    #[test]
    fn should_center_image_on_white_a4_page_at_1_to_1_pixels() {
        let png = solid_png(4, 2, RED);
        let mut ctx = PdfPrintContext::create_default();
        ctx.copies = 2;
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("image-center"),
            None,
        );
        ImageRenderStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Bytes(&png), &ctx),
                "Printer-Image",
                &set,
            )
            .expect("图片渲染应成功");
        let records = bitmap.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].printer, "Printer-Image");
        assert_eq!(records[0].copies, 2);
        assert_eq!(records[0].pages.len(), 1, "图片策略仅输出首页");
        let page = &records[0].pages[0];
        assert_eq!((page.width_px, page.height_px), (595, 842));
        // 居中偏移：x=(595-4)/2=295，y=(842-2)/2=420。
        assert_eq!(pixel(page, 295, 420), RED);
        assert_eq!(pixel(page, 298, 421), RED);
        assert_eq!(pixel(page, 294, 420), WHITE);
        assert_eq!(pixel(page, 295, 419), WHITE);
        assert_eq!(pixel(page, 299, 420), WHITE);
        assert_eq!(pixel(page, 295, 422), WHITE);
        // 图片保持 1:1 像素，不随页面缩放。
        assert_eq!(pixel(page, 0, 0), WHITE);
    }

    #[test]
    fn should_scale_page_with_dpi_but_keep_image_pixels() {
        let png = solid_png(4, 2, RED);
        let mut ctx = PdfPrintContext::create_default();
        ctx.dpi = 144.0;
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("image-dpi"),
            None,
        );
        ImageRenderStrategy
            .render(
                &request(RenderMode::Bitmap, RenderContent::Bytes(&png), &ctx),
                "Printer-Image",
                &set,
            )
            .expect("144 DPI 图片渲染应成功");
        let pages = bitmap.pages();
        assert_eq!((pages[0].width_px, pages[0].height_px), (1190, 1684));
        // x=(1190-4)/2=593，y=(1684-2)/2=841。
        assert_eq!(pixel(&pages[0], 593, 841), RED);
        assert_eq!(pixel(&pages[0], 596, 842), RED);
        assert_eq!(pixel(&pages[0], 592, 841), WHITE);
    }

    #[test]
    fn should_clip_image_larger_than_page_from_top_left() {
        let png = solid_png(600, 900, RED);
        let ctx = PdfPrintContext::create_default();
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("image-clip"),
            None,
        );
        ImageRenderStrategy
            .render(
                &request(RenderMode::VectorDraw, RenderContent::Bytes(&png), &ctx),
                "Printer-Image",
                &set,
            )
            .expect("超大图片渲染应成功");
        let pages = bitmap.pages();
        assert_eq!((pages[0].width_px, pages[0].height_px), (595, 842));
        assert_eq!(pixel(&pages[0], 0, 0), RED);
        assert_eq!(pixel(&pages[0], 594, 841), RED);
    }

    #[test]
    fn should_report_decode_failure_and_reject_invalid_requests() {
        let ctx = PdfPrintContext::create_default();
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("image-errors"),
            None,
        );
        let error = ImageRenderStrategy
            .render(
                &request(
                    RenderMode::Vector,
                    RenderContent::Bytes(b"not an image"),
                    &ctx,
                ),
                "P",
                &set,
            )
            .expect_err("非法图片字节应报错");
        assert!(matches!(error, PrintError::System(_)));
        assert!(
            error
                .message()
                .contains("ImageRenderStrategy 无法解码图片字节"),
            "错误文案: {}",
            error.message()
        );

        let panel = PrintPanel::default();
        let error = ImageRenderStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Panel(&panel), &ctx),
                "P",
                &set,
            )
            .expect_err("Panel 内容应被拒绝");
        assert!(matches!(error, PrintError::System(_)));

        let error = ImageRenderStrategy
            .render(
                &request(RenderMode::Raw, RenderContent::Bytes(b"x"), &ctx),
                "P",
                &set,
            )
            .expect_err("文档投递式应被拒绝");
        assert_eq!(
            error,
            PrintError::System("ImageRenderStrategy 不支持渲染模式: RAW".to_owned())
        );
    }
}
