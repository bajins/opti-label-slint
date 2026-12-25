//! 条码位图渲染（矩阵码裁剪放大、一维码静区/缩放、文字带与季度旋转）。
//!
//! 对齐源 `BarcodeToImageWriter` 的公共语义：
//! - 矩阵码编码后裁剪有效包围盒，按整数像素倍率放大到目标宽高（源
//!   `MatrixToImageWriter.toBufferedImageNotResizeForPdf`），不绘制码文字；
//! - 一维码按「模块串 + 净静区」拉伸到目标宽度、目标高度，条高由码制决定
//!   （普通一维码满高、POSTNET 矮/高条、Royal Mail CBC 与 USPS IM 四态条）；
//! - `text_size > 0` 时在条码区下方追加白色文字带（高度截断到条码区高度），并按
//!   `BarcodeTextLayout` 分段计算每段的绘制起点与基线；字形不写入位图，由光栅/PDF
//!   后端按 [`RenderedTextSegment`] 或 Task 3 的 `TextLayout` 矢量绘制（源 PDF 链同口径）；
//! - 旋转仅接受 0/90/180/270（其他值归零），先按未旋转画布渲染再整体顺时针旋转，
//!   90/270 交换宽高；文字段坐标始终为未旋转位图坐标。
//!
//! 位图确定性：同一输入与同一字体文件逐字节一致；不依赖 HashMap 遍历顺序。

use image::{Rgba, RgbaImage};
use ol_core::error::AppError;
use tracing::warn;

use super::encode::{
    BitMatrix, FourState, FourStateBars, LinearPattern, PostnetBar, encode_linear_pattern,
    encode_matrix, quiet_modules,
};
use super::format::{BarcodeFormat, normalize_rotation};
use super::text_layout::{SegmentAlign, layout_text};
use crate::fonts::{FontId, FontRegistry};

/// 位图单边像素上限（防止异常模板参数触发超大分配）。
const MAX_BARCODE_SIDE: u32 = 8192;
/// 位图总像素上限（RGBA 约 64 MiB）。
const MAX_BARCODE_PIXELS: u64 = 16_777_216;
/// POSTNET 矮条高度占全高比例（标准矮条 0.050in / 高条 0.125in）。
const POSTNET_SHORT_RATIO: f32 = 0.4;

/// 不透明白色。
const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);
/// 不透明黑色。
const BLACK: Rgba<u8> = Rgba([0, 0, 0, 255]);

/// 条码位图与码文字段。
#[derive(Debug, Clone, PartialEq)]
pub struct BarcodeImage {
    /// 条码位图（未含字形；文字带为白色）。
    pub image: RgbaImage,
    /// 码文字段（x/y 为未旋转位图坐标；无文字带时为空）。
    pub text_segments: Vec<RenderedTextSegment>,
}

/// 已计算绘制位置的码文字段。
#[derive(Debug, Clone, PartialEq)]
pub struct RenderedTextSegment {
    /// 段文本（校验位已按 [`super::complete_code_text`] 补全）。
    pub text: String,
    /// 文本绘制起点 X（未旋转位图坐标，源 `textAlignX` 口径，非负）。
    pub x: f32,
    /// 文本基线 Y（未旋转位图坐标，源 Graphics 链 `barcodeH + textSize*0.9` 口径）。
    pub y: f32,
    /// 区域起点（相对条码宽度的 [0,1] 比例）。
    pub area_start_ratio: f32,
    /// 区域宽度（相对条码宽度的 [0,1] 比例；0 表示点定位）。
    pub area_width_ratio: f32,
    /// 区域内对齐方式。
    pub align: SegmentAlign,
}

/// 按目标尺寸换算像素边长（源 `max(1, round(value))` 口径）。
///
/// 形参 `value`：目标宽或高（像素）。
///
/// 0/负数/NaN 钳到 1 像素；±Infinity 或超过安全上限返回 `None`。
fn target_side(value: f32) -> Option<u32> {
    // 源 `Math.max(1, Math.round(widthPx))`：0、负数与 NaN（Math.round 得 0）均落到
    // 1 像素；±Infinity 在源为整数上限，这里按安全上限拒绝。
    if value.is_nan() {
        return Some(1);
    }
    if !value.is_finite() {
        return None;
    }
    let rounded = value.round().max(1.0);
    if rounded > MAX_BARCODE_SIDE as f32 {
        return None;
    }
    Some(rounded as u32)
}

/// 校验位图尺寸不超过内存上限。
///
/// 形参 `width`：宽（像素）；`height`：高（像素）。
fn check_image_size(width: u32, height: u32) -> Result<(), AppError> {
    let pixels = u64::from(width) * u64::from(height);
    if width == 0 || height == 0 {
        return Err(AppError::internal("条码位图尺寸为 0"));
    }
    if width > MAX_BARCODE_SIDE || height > MAX_BARCODE_SIDE || pixels > MAX_BARCODE_PIXELS {
        return Err(AppError::internal(format!(
            "条码位图尺寸超出上限: {width}x{height}"
        )));
    }
    Ok(())
}

/// 创建白色不透明画布。
///
/// 形参 `width`：宽（像素）；`height`：高（像素）。
fn white_canvas(width: u32, height: u32) -> Result<RgbaImage, AppError> {
    check_image_size(width, height)?;
    Ok(RgbaImage::from_pixel(width, height, WHITE))
}

/// 将一列像素涂黑。
///
/// 形参 `image`：目标画布；`x`：列号；`y0`：起始行；`y1`：结束行（不含）。
fn fill_column(image: &mut RgbaImage, x: u32, y0: u32, y1: u32) {
    let height = image.height();
    for y in y0.min(height)..y1.min(height) {
        image.put_pixel(x, y, BLACK);
    }
}

/// 把模块串按净静区与目标宽度拉伸绘制。
///
/// 形参 `image`：目标画布（条码区）；`modules`：true 为黑条的模块串；
/// `quiet`：左右各净静区模块数；`height`：条码区高度。
fn draw_modules(image: &mut RgbaImage, modules: &[bool], quiet: usize, height: u32) {
    if modules.is_empty() {
        return;
    }
    let width = image.width();
    let total = quiet + modules.len() + quiet;
    if total == 0 {
        return;
    }
    for x in 0..width {
        // 最近邻映射到模块列：整数运算避免浮点误差累积。
        let module = (u64::from(x) * total as u64 / u64::from(width)) as usize;
        let dark = module >= quiet && module < quiet + modules.len() && modules[module - quiet];
        if dark {
            fill_column(image, x, 0, height);
        }
    }
}

/// 绘制 POSTNET 两态条（条宽为条距的 1/2，矮条底部对齐）。
///
/// 形参 `image`：目标画布；`bars`：逐条高度；`height`：条码区高度。
fn draw_postnet(image: &mut RgbaImage, bars: &[PostnetBar], height: u32) {
    let count = bars.len();
    if count == 0 {
        return;
    }
    let width = u64::from(image.width());
    let short_height = ((height as f32) * POSTNET_SHORT_RATIO).round().max(1.0) as u32;
    for (index, bar) in bars.iter().enumerate() {
        let left = (index as u64 * width / count as u64) as u32;
        let right = (((index as u64 + 1) * width / count as u64) as u32).min(image.width());
        // 条宽取条距一半，余下为条间空白。
        let bar_right = (left + (right - left) / 2).max(left + 1).min(image.width());
        let (top, bottom) = match bar {
            PostnetBar::Full => (0, height),
            PostnetBar::Short => (height.saturating_sub(short_height), height),
        };
        for x in left..bar_right {
            fill_column(image, x, top, bottom);
        }
    }
}

/// 绘制四态条（上延/下延/全高/跟踪条）。
///
/// 形参 `image`：目标画布；`bars`：四态编码结果；`height`：条码区高度。
fn draw_four_state(image: &mut RgbaImage, bars: &FourStateBars, height: u32) {
    let count = bars.states.len();
    if count == 0 {
        return;
    }
    let width = u64::from(image.width());
    let track = ((height as f32) * bars.track_ratio).round().max(1.0) as u32;
    let ascender = ((height as f32) * bars.ascender_ratio).round().max(1.0) as u32;
    let segment = track.saturating_add(ascender).min(height);
    for (index, state) in bars.states.iter().enumerate() {
        let left = (index as u64 * width / count as u64) as u32;
        let right = (((index as u64 + 1) * width / count as u64) as u32).min(image.width());
        let bar_width = ((right - left) as f32 * bars.module_ratio).round().max(1.0) as u32;
        let bar_right = (left + bar_width).min(image.width());
        let (top, bottom) = match state {
            FourState::Full => (0, height),
            FourState::Track => {
                let top = height.saturating_sub(track) / 2;
                (top, (top + track).min(height))
            }
            FourState::Ascender => (0, segment),
            FourState::Descender => (height.saturating_sub(segment), height),
        };
        for x in left..bar_right {
            fill_column(image, x, top, bottom);
        }
    }
}

/// 顺时针旋转位图 90/180/270 度（白底不透明）。
///
/// 形参 `source`：源位图；`degrees`：归一化后的旋转角。
fn rotate_image(source: &RgbaImage, degrees: i32) -> RgbaImage {
    let source_w = source.width();
    let source_h = source.height();
    let quarter = degrees == 90 || degrees == 270;
    let target_w = if quarter { source_h } else { source_w };
    let target_h = if quarter { source_w } else { source_h };
    if target_w == 0 || target_h == 0 {
        return RgbaImage::new(target_w, target_h);
    }
    let mut target = RgbaImage::from_pixel(target_w, target_h, WHITE);
    for y in 0..source_h {
        for x in 0..source_w {
            let pixel = *source.get_pixel(x, y);
            let (target_x, target_y) = match degrees {
                90 => (source_h - 1 - y, x),
                180 => (source_w - 1 - x, source_h - 1 - y),
                270 => (y, source_w - 1 - x),
                _ => (x, y),
            };
            target.put_pixel(target_x, target_y, pixel);
        }
    }
    target
}

/// 将矩阵码裁剪有效包围盒后按整数倍率放大绘制。
///
/// 形参 `matrix`：编码位矩阵（含静区）；`target_w`：目标宽（像素）；
/// `target_h`：目标高（像素）。
///
/// 返回 `Ok(None)` 表示目标尺寸非法或矩阵全白（无可绘制内容）。
pub fn render_matrix_image(
    matrix: &BitMatrix,
    target_w: f32,
    target_h: f32,
) -> Result<Option<RgbaImage>, AppError> {
    let Some(target_w) = target_side(target_w) else {
        warn!(target_w, "矩阵码目标宽度非法，跳过渲染");
        return Ok(None);
    };
    let Some(target_h) = target_side(target_h) else {
        warn!(target_h, "矩阵码目标高度非法，跳过渲染");
        return Ok(None);
    };
    let width = matrix.width();
    let height = matrix.height();
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut has_black = false;
    for y in 0..height {
        for x in 0..width {
            if matrix.get(x, y) {
                has_black = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if !has_black {
        warn!("矩阵码位矩阵全白，跳过渲染");
        return Ok(None);
    }
    let crop_w = max_x - min_x + 1;
    let crop_h = max_y - min_y + 1;
    let scale_x = target_w as f32 / crop_w as f32;
    let scale_y = target_h as f32 / crop_h as f32;
    let scale = scale_x.min(scale_y).floor().max(1.0) as u32;
    // 整数倍率放大；尺寸已在 target_side 上限内，乘法仍需检查。
    let out_w = crop_w
        .checked_mul(scale)
        .ok_or_else(|| AppError::internal("矩阵码放大宽度溢出"))?;
    let out_h = crop_h
        .checked_mul(scale)
        .ok_or_else(|| AppError::internal("矩阵码放大高度溢出"))?;
    let mut image = white_canvas(out_w, out_h)?;
    for y in 0..crop_h {
        for x in 0..crop_w {
            if !matrix.get(min_x + x, min_y + y) {
                continue;
            }
            for dy in 0..scale {
                for dx in 0..scale {
                    image.put_pixel(x * scale + dx, y * scale + dy, BLACK);
                }
            }
        }
    }
    Ok(Some(image))
}

/// 计算文本宽度（逐字符先主字体、后可选字体回退，hmtx 千分位取整）。
///
/// 形参 `fonts`：字体注册表；`primary`：主字体（可为 `None`）；
/// `text`：待测文本；`font_size`：字号（像素）。
fn measure_text(fonts: &FontRegistry, primary: Option<FontId>, text: &str, font_size: f32) -> f32 {
    let mut total = 0.0f32;
    for c in text.chars() {
        let mut face = None;
        if let Some(primary) = primary
            && fonts.glyph(primary, c).is_some()
        {
            face = Some(primary);
        }
        if face.is_none() {
            for optional in fonts.optional_ids() {
                if fonts.glyph(*optional, c).is_some() {
                    face = Some(*optional);
                    break;
                }
            }
        }
        let Some(face) = face else {
            continue;
        };
        let font_face = fonts.face(face);
        let Some(advance) = font_face.advance(c) else {
            continue;
        };
        let scale = 1000.0 / f32::from(font_face.units_per_em);
        total += (advance as f32 * scale).round();
    }
    total * font_size / 1000.0
}

/// 解析码文字体：有效名称经注册表解析（含 default/任意字体回退），否则为空。
///
/// 形参 `fonts`：字体注册表；`text_font`：模板 `qrCodeTextFont` 原值。
pub(crate) fn resolve_text_font(fonts: &FontRegistry, text_font: Option<&str>) -> Option<FontId> {
    let name = text_font.filter(|name| {
        !name.is_empty()
            && !ol_core::javacompat::str::java_is_blank(name)
            && *name != "null"
            && *name != "undefined"
    });
    match name {
        Some(name) => fonts.resolve(name),
        None => fonts.resolve(""),
    }
}

/// 源 `textAlignX`：居中/左/右换算绘制起点，右对齐超宽钳到 0。
///
/// 形参 `align`：对齐方式；`area_start`：区域起点；`area_width`：区域宽度；
/// `text_width`：文本实际宽度。
fn text_align_x(align: SegmentAlign, area_start: f32, area_width: f32, text_width: f32) -> f32 {
    match align {
        SegmentAlign::Center => area_start + ((area_width - text_width) / 2.0).max(0.0),
        SegmentAlign::Left => area_start,
        SegmentAlign::Right => (area_start + area_width - text_width).max(0.0),
    }
}

/// 计算码文字段（源 `BarcodeTextLayout.layout` + Graphics 链基线）。
///
/// 形参 `format`：码制名原值（分段规则）；`code_text`：编码文本；
/// `padding_type`：非 EAN/UPC 对齐（1 居中、2 左、3 右）；
/// `canvas_w`：未旋转画布宽（像素）；`barcode_h`：条码区高度（像素）；
/// `text_h`：文字带高度（像素）；`fonts`：字体注册表；`text_font`：码文字体名。
#[allow(clippy::too_many_arguments)]
fn render_text_segments(
    format: &str,
    code_text: &str,
    padding_type: i32,
    canvas_w: u32,
    barcode_h: u32,
    text_h: u32,
    fonts: &FontRegistry,
    text_font: Option<&str>,
) -> Vec<RenderedTextSegment> {
    let primary = resolve_text_font(fonts, text_font);
    let baseline = (barcode_h as f32 + text_h as f32 * 0.9).round();
    let canvas_w_f = canvas_w as f32;
    layout_text(code_text, format, padding_type)
        .into_iter()
        .map(|segment| {
            let area_start = segment.area_start_ratio * canvas_w_f;
            let area_width = segment.area_width_ratio * canvas_w_f;
            let text_width = measure_text(fonts, primary, &segment.text, text_h as f32);
            RenderedTextSegment {
                x: text_align_x(segment.align, area_start, area_width, text_width),
                y: baseline,
                text: segment.text,
                area_start_ratio: segment.area_start_ratio,
                area_width_ratio: segment.area_width_ratio,
                align: segment.align,
            }
        })
        .collect()
}

/// 渲染一维码（含文字带与旋转）。
///
/// 形参 `barcode_format`：归一化后的码制；`format_name`：原始码制名（分段规则）；
/// `code_text`：编码内容；`width`：条码区宽（像素）；`height`：条码区高（像素）；
/// `text_size`：请求文字带高度（像素）；`rotation`：归一化旋转角；
/// `padding_type`：非 EAN/UPC 对齐；`fonts`：字体注册表；`text_font`：码文字体名。
#[allow(clippy::too_many_arguments)]
fn render_linear(
    barcode_format: BarcodeFormat,
    format_name: &str,
    code_text: &str,
    width: u32,
    height: u32,
    text_size: f32,
    rotation: i32,
    padding_type: i32,
    fonts: &FontRegistry,
    text_font: Option<&str>,
) -> Result<BarcodeImage, AppError> {
    let pattern = encode_linear_pattern(barcode_format, code_text)?;
    let text_h = if text_size.is_finite() && text_size > 0.0 {
        (text_size.round().max(0.0) as u32).min(height)
    } else {
        0
    };
    let canvas_h = height
        .checked_add(text_h)
        .ok_or_else(|| AppError::internal("条码画布高度溢出"))?;
    let mut canvas = white_canvas(width, canvas_h)?;
    let quiet = quiet_modules(barcode_format);
    match &pattern {
        LinearPattern::Modules(modules) => draw_modules(&mut canvas, modules, quiet, height),
        LinearPattern::Postnet(bars) => draw_postnet(&mut canvas, bars, height),
        LinearPattern::FourState(bars) => draw_four_state(&mut canvas, bars, height),
    }
    let text_segments = if text_h > 0 {
        render_text_segments(
            format_name,
            code_text,
            padding_type,
            width,
            height,
            text_h,
            fonts,
            text_font,
        )
    } else {
        Vec::new()
    };
    let image = if rotation == 0 {
        canvas
    } else {
        rotate_image(&canvas, rotation)
    };
    Ok(BarcodeImage {
        image,
        text_segments,
    })
}

/// 渲染条码位图（一维码与矩阵码统一入口）。
///
/// 形参 `format`：码制名（未注册回退 `CODE_128`）；
/// 形参 `code_text`：编码内容（空内容返回错误，源透传编码异常）；
/// 形参 `target_w`/`target_h`：未旋转条码区宽高（像素）；
/// 形参 `text_size`：码文字号（像素，`<=0` 不绘制文字带，超过条码区高度时截断）；
/// 形参 `rotate`：旋转角（0/90/180/270，其他值按 0）；
/// 形参 `padding_type`：非 EAN/UPC 码文字对齐（1 居中、2 左、3 右）；
/// 形参 `fonts`：字体注册表（码文字度量与缺字回退）；
/// 形参 `text_font`：码文字体名（空/null/undefined 使用注册表默认/任意字体）。
///
/// 目标尺寸为 ±Infinity 或超过安全上限时返回 `Ok(None)`（不绘制，不 panic）；
/// 0/负数/NaN 按源 `Math.max(1, Math.round(value))` 钳到 1 像素（负无穷在源同样钳到
/// 1 像素，这里按安全上限拒绝并登记差异）。
#[allow(clippy::too_many_arguments)]
pub fn render_barcode(
    format: &str,
    code_text: &str,
    target_w: f32,
    target_h: f32,
    text_size: f32,
    rotate: i32,
    padding_type: i32,
    fonts: &FontRegistry,
    text_font: Option<&str>,
) -> Result<Option<BarcodeImage>, AppError> {
    if code_text.is_empty() {
        return Err(AppError::internal("条码内容为空"));
    }
    let Some(width) = target_side(target_w) else {
        warn!(target_w, "条码目标宽度非法，跳过渲染");
        return Ok(None);
    };
    let Some(height) = target_side(target_h) else {
        warn!(target_h, "条码目标高度非法，跳过渲染");
        return Ok(None);
    };
    let rotation = normalize_rotation(rotate);
    let barcode_format = BarcodeFormat::from_name(format).unwrap_or(BarcodeFormat::Code128);
    if barcode_format.is_matrix() {
        let matrix = encode_matrix(barcode_format, code_text, None)?;
        let Some(mut image) = render_matrix_image(&matrix, width as f32, height as f32)? else {
            return Ok(None);
        };
        if rotation != 0 {
            image = rotate_image(&image, rotation);
        }
        return Ok(Some(BarcodeImage {
            image,
            text_segments: Vec::new(),
        }));
    }
    let rendered = render_linear(
        barcode_format,
        format,
        code_text,
        width,
        height,
        text_size,
        rotation,
        padding_type,
        fonts,
        text_font,
    )?;
    Ok(Some(rendered))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fonts::FontRegistry;
    use crate::fonts::test_support::{TempDir, config, copy_font, windows_font};

    /// 构造空字体注册表（无字体时码文字宽为 0）。
    fn empty_registry(label: &str) -> (TempDir, FontRegistry) {
        let dir = TempDir::new(label);
        let registry = FontRegistry::discover(&config(dir.path()));
        (dir, registry)
    }

    /// 统计非白像素数。
    fn dark_pixels(image: &RgbaImage) -> usize {
        image.pixels().filter(|pixel| **pixel != WHITE).count()
    }

    #[test]
    fn should_rotate_pixels_clockwise() {
        let mut source = RgbaImage::from_pixel(3, 2, WHITE);
        for (x, y, value) in [
            (0u32, 0u32, 1u8),
            (1, 0, 2),
            (2, 0, 3),
            (0, 1, 4),
            (1, 1, 5),
            (2, 1, 6),
        ] {
            source.put_pixel(x, y, Rgba([value, 0, 0, 255]));
        }
        let red = |image: &RgbaImage, x: u32, y: u32| image.get_pixel(x, y)[0];

        let rotated = rotate_image(&source, 90);
        assert_eq!((rotated.width(), rotated.height()), (2, 3));
        assert_eq!(
            [
                red(&rotated, 0, 0),
                red(&rotated, 1, 0),
                red(&rotated, 0, 1),
                red(&rotated, 1, 1),
                red(&rotated, 0, 2),
                red(&rotated, 1, 2)
            ],
            [4, 1, 5, 2, 6, 3]
        );

        let rotated = rotate_image(&source, 180);
        assert_eq!((rotated.width(), rotated.height()), (3, 2));
        assert_eq!(
            [
                red(&rotated, 0, 0),
                red(&rotated, 1, 0),
                red(&rotated, 2, 0),
                red(&rotated, 0, 1),
                red(&rotated, 1, 1),
                red(&rotated, 2, 1)
            ],
            [6, 5, 4, 3, 2, 1]
        );

        let rotated = rotate_image(&source, 270);
        assert_eq!((rotated.width(), rotated.height()), (2, 3));
        assert_eq!(
            [
                red(&rotated, 0, 0),
                red(&rotated, 1, 0),
                red(&rotated, 0, 1),
                red(&rotated, 1, 1),
                red(&rotated, 0, 2),
                red(&rotated, 1, 2)
            ],
            [3, 6, 2, 5, 1, 4]
        );
    }

    #[test]
    fn should_align_text_like_source() {
        assert_eq!(text_align_x(SegmentAlign::Right, 0.0, 10.0, 50.0), 0.0);
        assert_eq!(text_align_x(SegmentAlign::Right, 0.0, 50.0, 40.0), 10.0);
        assert_eq!(text_align_x(SegmentAlign::Left, 5.0, 50.0, 10.0), 5.0);
        assert_eq!(text_align_x(SegmentAlign::Center, 0.0, 50.0, 10.0), 20.0);
        assert_eq!(text_align_x(SegmentAlign::Center, 0.0, 10.0, 50.0), 0.0);
    }

    #[test]
    fn should_reject_empty_text() {
        let (_dir, fonts) = empty_registry("empty-text");
        assert!(render_barcode("CODE_128", "", 100.0, 40.0, 0.0, 0, 1, &fonts, None).is_err());
        assert!(render_barcode("QR_CODE", "", 100.0, 100.0, 0.0, 0, 1, &fonts, None).is_err());
    }

    #[test]
    fn should_return_none_for_infinite_or_oversized_dimensions() {
        let (_dir, fonts) = empty_registry("invalid-dims");
        for (width, height) in [
            (100.0, f32::INFINITY),
            (f32::NEG_INFINITY, 40.0),
            (1.0e9, 40.0),
            (100.0, 1.0e9),
        ] {
            let result = render_barcode("CODE_128", "123", width, height, 0.0, 0, 1, &fonts, None)
                .expect("非法尺寸不应返回错误");
            assert!(result.is_none(), "{width}x{height}");
        }
    }

    #[test]
    fn should_clamp_zero_negative_nan_and_subpixel_dimensions_to_one() {
        let (_dir, fonts) = empty_registry("subpixel");
        for (width, height, expected) in [
            (0.4, 0.4, (1, 1)),
            (0.0, 0.0, (1, 1)),
            (-5.0, -5.0, (1, 1)),
            (f32::NAN, f32::NAN, (1, 1)),
            (0.0, 40.0, (1, 40)),
            (100.0, 0.0, (100, 1)),
        ] {
            let rendered =
                render_barcode("CODE_128", "123", width, height, 0.0, 0, 1, &fonts, None)
                    .unwrap_or_else(|error| panic!("{width}x{height}: {error}"))
                    .unwrap_or_else(|| panic!("{width}x{height}: 应钳到 1 像素"));
            assert_eq!(
                (rendered.image.width(), rendered.image.height()),
                expected,
                "{width}x{height}"
            );
        }
    }

    #[test]
    fn should_add_text_band_and_segments_only_when_text_size_positive() {
        let (_dir, fonts) = empty_registry("text-band");
        let rendered = render_barcode("CODE_128", "123456", 100.0, 40.0, 10.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        assert_eq!((rendered.image.width(), rendered.image.height()), (100, 50));
        assert_eq!(rendered.text_segments.len(), 1);
        let segment = &rendered.text_segments[0];
        assert_eq!(segment.text, "123456");
        // 空字体注册表：文字宽 0，居中段起点为区域中点，基线为 40 + 9。
        assert_eq!(segment.x, 50.0);
        assert_eq!(segment.y, 49.0);
        assert_eq!(segment.area_start_ratio, 0.0);
        assert_eq!(segment.area_width_ratio, 1.0);
        assert_eq!(segment.align, SegmentAlign::Center);
        // text_size=0 不产生文字带与分段。
        let rendered = render_barcode("CODE_128", "123456", 100.0, 40.0, 0.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        assert_eq!((rendered.image.width(), rendered.image.height()), (100, 40));
        assert!(rendered.text_segments.is_empty());
    }

    #[test]
    fn should_cap_text_band_to_barcode_height() {
        let (_dir, fonts) = empty_registry("text-cap");
        let rendered = render_barcode("CODE_128", "123456", 100.0, 40.0, 100.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        assert_eq!((rendered.image.width(), rendered.image.height()), (100, 80));
    }

    #[test]
    fn should_swap_dimensions_for_quarter_rotation() {
        let (_dir, fonts) = empty_registry("rotation");
        let rendered = render_barcode("CODE_128", "123456", 100.0, 40.0, 10.0, 90, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        assert_eq!((rendered.image.width(), rendered.image.height()), (50, 100));
        // 文字段坐标保持未旋转口径。
        assert_eq!(rendered.text_segments[0].y, 49.0);
        let rendered = render_barcode(
            "CODE_128", "123456", 100.0, 40.0, 10.0, 270, 1, &fonts, None,
        )
        .expect("渲染")
        .expect("应有位图");
        assert_eq!((rendered.image.width(), rendered.image.height()), (50, 100));
        let rendered = render_barcode(
            "CODE_128", "123456", 100.0, 40.0, 10.0, 180, 1, &fonts, None,
        )
        .expect("渲染")
        .expect("应有位图");
        assert_eq!((rendered.image.width(), rendered.image.height()), (100, 50));
    }

    #[test]
    fn should_normalize_unknown_rotation_to_zero() {
        let (_dir, fonts) = empty_registry("rotation-normalize");
        let base = render_barcode("CODE_128", "123456", 100.0, 40.0, 0.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        for rotation in [45, -90, 360, i32::MIN, i32::MAX] {
            let other = render_barcode(
                "CODE_128", "123456", 100.0, 40.0, 0.0, rotation, 1, &fonts, None,
            )
            .expect("渲染")
            .expect("应有位图");
            assert_eq!(other.image, base.image, "rotation={rotation}");
        }
    }

    #[test]
    fn should_fallback_unknown_format_to_code128() {
        let (_dir, fonts) = empty_registry("fallback");
        let fallback = render_barcode("NOT_A_FORMAT", "X1", 120.0, 60.0, 0.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        let code128 = render_barcode("CODE_128", "X1", 120.0, 60.0, 0.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        assert_eq!(fallback.image, code128.image);
    }

    #[test]
    fn should_render_code128_deterministically() {
        let (_dir, fonts) = empty_registry("deterministic");
        let first = render_barcode("CODE_128", "ABC-123", 200.0, 60.0, 0.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        let second = render_barcode("CODE_128", "ABC-123", 200.0, 60.0, 0.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        assert_eq!(first.image, second.image);
    }

    #[test]
    fn should_render_matrix_and_ignore_text_band() {
        let (_dir, fonts) = empty_registry("matrix");
        let rendered = render_barcode("QR_CODE", "HELLO", 120.0, 120.0, 10.0, 0, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        assert_eq!(rendered.image.width(), rendered.image.height());
        assert!(rendered.image.width() <= 120);
        assert!(rendered.text_segments.is_empty(), "矩阵码不绘制码文字");
        assert!(dark_pixels(&rendered.image) > 0);
        let rotated = render_barcode("QR_CODE", "HELLO", 120.0, 120.0, 0.0, 90, 1, &fonts, None)
            .expect("渲染")
            .expect("应有位图");
        assert_eq!(
            (rotated.image.width(), rotated.image.height()),
            (rendered.image.height(), rendered.image.width())
        );
    }

    #[test]
    fn should_render_postnet_and_four_state_bars() {
        let (_dir, fonts) = empty_registry("heighted");
        for (format, content) in [
            ("POSTNET", "12345"),
            ("Royal Mail Customer Barcode", "HELLO"),
            ("USPS Intelligent Mail", "0123456709498765432101234567891"),
        ] {
            let rendered = render_barcode(format, content, 160.0, 40.0, 0.0, 0, 1, &fonts, None)
                .expect("渲染")
                .expect("应有位图");
            assert!(dark_pixels(&rendered.image) > 0, "{format}");
        }
    }

    #[test]
    fn should_render_ean_with_quiet_zone() {
        let (_dir, fonts) = empty_registry("ean-quiet");
        let rendered = render_barcode(
            "EAN_13",
            "6901234567892",
            200.0,
            60.0,
            0.0,
            0,
            1,
            &fonts,
            None,
        )
        .expect("渲染")
        .expect("应有位图");
        assert!(dark_pixels(&rendered.image) > 0);
        // 首列应为净静区（白），条码内容不贴边。
        assert_eq!(*rendered.image.get_pixel(0, 30), WHITE);
        assert_eq!(*rendered.image.get_pixel(199, 30), WHITE);
    }

    #[test]
    fn should_measure_text_with_selected_font() {
        let Some(arial) = windows_font("arial.ttf") else {
            eprintln!("SKIP should_measure_text_with_selected_font: 缺少 arial.ttf");
            return;
        };
        let dir = TempDir::new("font-measure");
        copy_font(&arial, &dir.path().join("arial.ttf"));
        let registry = FontRegistry::discover(&config(dir.path()));
        let primary = registry.resolve("Arial").expect("Arial 应可解析");
        let text_width = registry.measure(primary, "123456", 10.0);
        let rendered = render_barcode(
            "CODE_128",
            "123456",
            200.0,
            40.0,
            10.0,
            0,
            1,
            &registry,
            Some("Arial"),
        )
        .expect("渲染")
        .expect("应有位图");
        let segment = &rendered.text_segments[0];
        assert_eq!(segment.x, (200.0 - text_width) / 2.0 + 0.0);
        assert_eq!(segment.y, 49.0);
        assert!(text_width > 0.0, "字体度量应大于 0");
    }

    #[test]
    fn should_render_all_registered_formats() {
        let (_dir, fonts) = empty_registry("all-formats");
        let samples = [
            ("QR_CODE", "HELLO"),
            ("CODE_128", "ABC-123"),
            ("CODE_93", "HELLO93"),
            ("ITF", "123456"),
            ("PDF_417", "HELLO"),
            ("CODE_39", "HELLO-39"),
            ("CODABAR", "A1234B"),
            ("DATA_MATRIX", "ABC123"),
            ("AZTEC", "HELLO"),
            ("POSTNET", "12345"),
            ("UPC_A", "123456789012"),
            ("UPC_E", "12345670"),
            ("EAN_13", "6901234567892"),
            ("EAN_8", "12345670"),
            ("CODE_11", "123-45"),
            ("MSI/Plessey", "1234"),
            ("Standard 2 of 5", "12345"),
            ("CODE_39 Extended", "Hello"),
            ("CODE_93 Extended", "Hello"),
            ("Royal Mail Customer Barcode", "HELLO"),
            ("USPS Intelligent Mail", "0123456709498765432101234567891"),
            ("CODE_128A", "ABC123"),
            ("CODE_128B", "Abc123"),
            ("CODE_128C", "123456"),
            ("UCC_128", "0941919600001"),
            ("GS1_128", "0941919600001"),
            ("BOOKLAND", "0306406152"),
        ];
        assert_eq!(samples.len(), 27, "源项目共注册 27 种码制");
        for (format, content) in samples {
            let rendered = render_barcode(format, content, 160.0, 60.0, 0.0, 0, 1, &fonts, None)
                .unwrap_or_else(|error| panic!("{format}: {error}"))
                .unwrap_or_else(|| panic!("{format}: 应有位图"));
            assert!(dark_pixels(&rendered.image) > 0, "{format}");
        }
    }
}
