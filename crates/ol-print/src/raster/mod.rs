//! tiny-skia 光栅后端。
//!
//! 把渲染 plan 按 DPI 缩放绘制到 `tiny-skia` pixmap：矩形/线/路径/表格边框、图片与条码
//! 位图、glyph mask 合成与粗斜体模拟，输出确定性的 RGBA 页面图像。
//!
//! 坐标口径：plan 为「左上原点、pt 单位」；像素 = `pt × dpi/72`，页尺寸按
//! `round(pt×scale)` 计算；`dpi<=0`（含 NaN）回退 96。每页独立白底 pixmap，按绘制项顺序
//! 合成。页旋转只处理 90° 的整数倍（90/180/270，其余角度告警一次并按未旋转输出），
//! 与 PDF `/Rotate` 的显示语义一致：旋转后图像宽高互换。
//!
//! 内存：页面像素总数超过 [`MAX_PAGE_PIXELS`] 或尺寸非有限/非正时返回 [`AppError`]，
//! 不尝试分配超大缓冲、不 panic。
//!
//! 确定性：抗锯齿固定开启、图片缩放固定最近邻、字体与依赖版本由像素 Golden 固定；
//! 不依赖任何哈希表遍历顺序。

mod canvas;
mod text;

use image::RgbaImage;
use ol_core::error::AppError;
use tiny_skia::{Color, Pixmap};
use tracing::warn;

use crate::render::{DrawItem, RenderPlan};

/// `dpi<=0` 时的默认 DPI（与源预览默认值一致）。
const DEFAULT_DPI: f32 = 96.0;
/// 单页允许的最大像素数（100M 像素 ≈ 400MB RGBA），超过返回错误而非分配。
const MAX_PAGE_PIXELS: u64 = 100_000_000;
/// 页面默认背景色（不透明白色，保持既有 Golden 行为）。
pub const DEFAULT_PAGE_BACKGROUND: [u8; 4] = [255, 255, 255, 255];
/// 条码码文字形颜色：源码文字以黑色绘制。
const BARCODE_TEXT: [u8; 4] = [0, 0, 0, 255];

/// 把渲染 plan 栅格化为逐页 RGBA 图像（默认白底）。
///
/// 形参 `plan`：渲染计划（左上原点、pt 单位）；
/// 形参 `dpi`：目标 DPI，`<= 0` 或非有限时按 96 处理。
pub fn render_plan(plan: &RenderPlan, dpi: f32) -> Result<Vec<RgbaImage>, AppError> {
    render_plan_with_background(plan, dpi, DEFAULT_PAGE_BACKGROUND)
}

/// 以指定页面背景色把渲染 plan 栅格化为逐页 RGBA 图像。
///
/// 形参 `plan`：渲染计划（左上原点、pt 单位）；
/// 形参 `dpi`：目标 DPI，`<= 0` 或非有限时按 96 处理；
/// 形参 `background`：页面底色 RGBA（设计器画布按面板背景色传入，默认白色）。
pub fn render_plan_with_background(
    plan: &RenderPlan,
    dpi: f32,
    background: [u8; 4],
) -> Result<Vec<RgbaImage>, AppError> {
    let _perf = ol_core::perf::scope("print.raster");
    let dpi = if dpi.is_finite() && dpi > 0.0 {
        dpi
    } else {
        DEFAULT_DPI
    };
    let scale = dpi / 72.0;
    let (width, height) = page_pixels(plan.page_width_pt, plan.page_height_pt, scale)?;
    let mut rasterizer = text::TextRasterizer::new(plan);
    let mut pages = Vec::with_capacity(plan.pages.len());
    let mut warned_rotation = false;
    for page in &plan.pages {
        let mut pixmap = Pixmap::new(width, height)
            .ok_or_else(|| AppError::internal(format!("分配页面像素缓冲失败：{width}×{height}")))?;
        pixmap.fill(Color::from_rgba8(
            background[0],
            background[1],
            background[2],
            background[3],
        ));
        for item in &page.items {
            draw_item(&mut pixmap, item, scale, &mut rasterizer);
        }
        let image = into_image(pixmap)?;
        let rotation = page.rotation.rem_euclid(360);
        if !matches!(rotation, 0 | 90 | 180 | 270) && !warned_rotation {
            warned_rotation = true;
            warn!(
                "页面旋转角 {} 不是 90 的整数倍，按未旋转输出",
                page.rotation
            );
        }
        pages.push(rotate_image(image, rotation));
    }
    Ok(pages)
}

/// 计算页面像素尺寸：`round(pt × scale)`；非法尺寸或超限返回 [`AppError`]。
///
/// 形参 `width_pt`/`height_pt`：页面尺寸（pt）；`scale`：`dpi/72`。
fn page_pixels(width_pt: f32, height_pt: f32, scale: f32) -> Result<(u32, u32), AppError> {
    if !width_pt.is_finite()
        || !height_pt.is_finite()
        || width_pt <= 0.0
        || height_pt <= 0.0
        || !scale.is_finite()
        || scale <= 0.0
    {
        return Err(AppError::internal(format!(
            "页面尺寸非法：{width_pt}×{height_pt} pt，缩放 {scale}"
        )));
    }
    let width = (f64::from(width_pt) * f64::from(scale)).round();
    let height = (f64::from(height_pt) * f64::from(scale)).round();
    let max = f64::from(u32::MAX);
    if !(1.0..=max).contains(&width) || !(1.0..=max).contains(&height) {
        return Err(AppError::internal(format!(
            "页面像素尺寸超出范围：{width}×{height}"
        )));
    }
    let pixels = width as u64 * height as u64;
    if pixels > MAX_PAGE_PIXELS {
        return Err(AppError::internal(format!(
            "页面像素数量过大：{width}×{height}（上限 {MAX_PAGE_PIXELS}）"
        )));
    }
    Ok((width as u32, height as u32))
}

/// 把 tiny-skia pixmap 转为直通 RGBA 图像（反预乘，白底页 alpha 恒为 255）。
///
/// 形参 `pixmap`：已绘制的页面画布。
fn into_image(pixmap: Pixmap) -> Result<RgbaImage, AppError> {
    let width = pixmap.width();
    let height = pixmap.height();
    let data = pixmap.take_demultiplied();
    RgbaImage::from_raw(width, height, data)
        .ok_or_else(|| AppError::internal("页面像素缓冲尺寸不一致".to_owned()))
}

/// 按页旋转角旋转 RGBA 图像（仅 0/90/180/270）。旋转后宽高互换。
///
/// 形参 `image`：未旋转页面；`rotation`：归一后的旋转角。
fn rotate_image(image: RgbaImage, rotation: i32) -> RgbaImage {
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return image;
    }
    let (out_width, out_height) = match rotation {
        90 | 270 => (height, width),
        180 => (width, height),
        _ => return image,
    };
    let source = image.as_raw();
    let mut target = vec![0u8; source.len()];
    for y in 0..height {
        for x in 0..width {
            // 源像素 → 目标像素（顺时针旋转）。
            let (dest_x, dest_y) = match rotation {
                90 => (height - 1 - y, x),
                180 => (width - 1 - x, height - 1 - y),
                270 => (y, width - 1 - x),
                _ => (x, y),
            };
            let source_index = ((y * width + x) * 4) as usize;
            let target_index = ((dest_y * out_width + dest_x) * 4) as usize;
            target[target_index..target_index + 4]
                .copy_from_slice(&source[source_index..source_index + 4]);
        }
    }
    match RgbaImage::from_raw(out_width, out_height, target) {
        Some(rotated) => rotated,
        // 尺寸与缓冲长度由上面的循环保证一致；理论不可达时保持原图，绝不 panic。
        None => image,
    }
}

/// 按绘制项分派画布图元。
///
/// 形参 `pixmap`：页面画布；`item`：绘制项；`scale`：`dpi/72`；
/// `rasterizer`：文本栅格化会话。
fn draw_item(
    pixmap: &mut Pixmap,
    item: &DrawItem,
    scale: f32,
    rasterizer: &mut text::TextRasterizer,
) {
    match item {
        DrawItem::Rect {
            rect,
            fill,
            stroke,
            radius,
        } => canvas::draw_rect(pixmap, rect, *fill, stroke.as_ref(), *radius, scale),
        DrawItem::Line { from, to, stroke } => {
            canvas::draw_line(pixmap, *from, *to, stroke, scale);
        }
        DrawItem::Path {
            commands,
            fill,
            stroke,
        } => canvas::draw_path(pixmap, commands, *fill, stroke.as_ref(), scale),
        DrawItem::Text { layout, color } => rasterizer.draw_layout(pixmap, layout, *color, scale),
        DrawItem::Image { rect, image } => canvas::draw_image(pixmap, rect, image, scale),
        DrawItem::Barcode { rect, image, text } => {
            canvas::draw_image(pixmap, rect, image, scale);
            for layout in text {
                rasterizer.draw_layout(pixmap, layout, BARCODE_TEXT, scale);
            }
        }
        DrawItem::TableBorder {
            rect,
            border_type,
            stroke,
        } => canvas::draw_table_border(pixmap, rect, *border_type, stroke, scale),
    }
}

#[cfg(test)]
mod tests {
    use image::Rgba;

    use super::*;

    /// 页尺寸按四舍五入，非法输入返回错误。
    #[test]
    fn should_compute_page_pixels_with_rounding() {
        assert_eq!(page_pixels(200.0, 100.0, 1.0).expect("200×100"), (200, 100));
        assert_eq!(
            page_pixels(200.0, 100.0, 96.0 / 72.0).expect("96 DPI"),
            (267, 133)
        );
        assert!(page_pixels(0.0, 100.0, 1.0).is_err());
        assert!(page_pixels(f32::NAN, 100.0, 1.0).is_err());
        assert!(page_pixels(f32::MAX, 100.0, 1.0).is_err());
        assert!(page_pixels(100_000.0, 100_000.0, 1_000_000.0 / 72.0).is_err());
    }

    /// 页旋转：宽高互换且四个角像素按顺时针落位。
    #[test]
    fn should_rotate_page_pixels_clockwise() {
        let mut image = RgbaImage::new(2, 3);
        image.put_pixel(0, 0, Rgba([1, 0, 0, 255]));
        image.put_pixel(1, 0, Rgba([2, 0, 0, 255]));
        image.put_pixel(0, 1, Rgba([3, 0, 0, 255]));
        image.put_pixel(1, 2, Rgba([4, 0, 0, 255]));

        let rotated = rotate_image(image.clone(), 90);
        assert_eq!(rotated.dimensions(), (3, 2));
        assert_eq!(rotated.get_pixel(2, 0).0[0], 1);
        assert_eq!(rotated.get_pixel(2, 1).0[0], 2);
        assert_eq!(rotated.get_pixel(1, 0).0[0], 3);
        assert_eq!(rotated.get_pixel(0, 1).0[0], 4);

        let rotated = rotate_image(image.clone(), 180);
        assert_eq!(rotated.dimensions(), (2, 3));
        assert_eq!(rotated.get_pixel(1, 2).0[0], 1);
        assert_eq!(rotated.get_pixel(0, 2).0[0], 2);

        let rotated = rotate_image(image.clone(), 270);
        assert_eq!(rotated.dimensions(), (3, 2));
        assert_eq!(rotated.get_pixel(0, 1).0[0], 1);
        assert_eq!(rotated.get_pixel(0, 0).0[0], 2);
        assert_eq!(rotated.get_pixel(1, 1).0[0], 3);
        assert_eq!(rotated.get_pixel(2, 0).0[0], 4);

        // 非 90 倍数与 0 度保持原图。
        let rotated = rotate_image(image.clone(), 45);
        assert_eq!(rotated.dimensions(), (2, 3));
        assert_eq!(rotated.get_pixel(0, 0).0[0], 1);
    }
}
