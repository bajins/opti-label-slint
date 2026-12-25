//! 光栅画布图元：矩形/圆角矩形、直线、任意路径、表格边框与位图叠加。
//!
//! 所有坐标以 pt 传入、乘 `dpi/72` 后落到像素；颜色为直通 RGBA，传入 tiny-skia 前
//! 由 [`Color::from_rgba8`] 处理。`tiny-skia` 使用预乘 alpha，位图叠加前显式预乘。
//! 任何非有限坐标或非法尺寸都静默跳过，保证坏绘制项不 panic、不影响其余图元。
//! 虚线相位与源 PDF 内容流一致：在每段线起笔时按 2pt 相位重新开始（表格四条边分别描边）。

use tiny_skia::{
    Color, FillRule, FilterQuality, IntSize, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Rect,
    Stroke, StrokeDash, Transform,
};

use crate::render::{BorderType, PathCommand, RectPt, Rgba, StrokeStyle};

/// 圆角矩形贝塞尔控制点系数：4/3×(√2−1)，与椭圆四段贝塞尔的圆弧近似一致。
const KAPPA: f32 = 0.552_284_8;
/// 源 PDF 边框虚线的相位（pt）。
const DASH_PHASE_PT: f32 = 2.0;
/// 默认抗锯齿：固定开启，输出确定性由 Golden 固化。
const ANTI_ALIAS: bool = true;

/// 判断一组坐标是否全部有限。
///
/// 形参 `values`：待检查坐标。
fn finite(values: &[f32]) -> bool {
    values.iter().all(|value| value.is_finite())
}

/// 按页面缩放换算 pt 到像素。
///
/// 形参 `value`：pt 值；`scale`：`dpi/72`。
fn px(value: f32, scale: f32) -> f32 {
    value * scale
}

/// 把 RGBA 颜色转为 tiny-skia 颜色。
///
/// 形参 `color`：直通 RGBA。
fn color_of(color: Rgba) -> Color {
    Color::from_rgba8(color[0], color[1], color[2], color[3])
}

/// 构造实心绘制笔刷。
///
/// 形参 `color`：填充/描边颜色。
fn paint_of(color: Rgba) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color(color_of(color));
    paint.anti_alias = ANTI_ALIAS;
    paint
}

/// 把 plan 描边样式换算为 tiny-skia 描边；非法宽度返回 `None`。
///
/// 形参 `stroke`：plan 描边样式（pt）；`scale`：`dpi/72`。
pub(crate) fn stroke_of(stroke: &StrokeStyle, scale: f32) -> Option<Stroke> {
    if !stroke.width.is_finite() || stroke.width <= 0.0 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let dash = stroke.dash.as_ref().and_then(|values| {
        if values.is_empty()
            || values
                .iter()
                .any(|value| !value.is_finite() || *value < 0.0)
        {
            return None;
        }
        let scaled: Vec<f32> = values.iter().map(|value| value * scale).collect();
        // 仅当周期非零时启用虚线；否则按实线绘制（tiny-skia 对非法 dash 返回 None）。
        StrokeDash::new(scaled, DASH_PHASE_PT * scale)
    });
    Some(Stroke {
        width: stroke.width * scale,
        dash,
        ..Stroke::default()
    })
}

/// 圆角半径收敛：NaN/负数按 0，超过短边一半按 `min(w,h)/2`。
///
/// 形参 `rect`：矩形（pt）；`radius`：配置半径（pt）。
pub(crate) fn clamp_radius(rect: &RectPt, radius: f32) -> f32 {
    if !radius.is_finite() || radius <= 0.0 || !rect.w.is_finite() || !rect.h.is_finite() {
        return 0.0;
    }
    let half = (rect.w.min(rect.h) / 2.0).max(0.0);
    radius.min(half)
}

/// 构造缩放后的矩形路径（圆角可选）；坐标非法或尺寸非正返回 `None`。
///
/// 形参 `rect`：矩形（pt）；`radius`：圆角半径（pt）；`scale`：`dpi/72`。
pub(crate) fn rect_path(rect: &RectPt, radius: f32, scale: f32) -> Option<Path> {
    let x = px(rect.x, scale);
    let y = px(rect.y, scale);
    let w = px(rect.w, scale);
    let h = px(rect.h, scale);
    if !finite(&[x, y, w, h]) || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let mut builder = PathBuilder::new();
    let radius = px(clamp_radius(rect, radius), scale);
    if radius <= 0.0 {
        builder.push_rect(Rect::from_xywh(x, y, w, h)?);
    } else {
        let k = radius * KAPPA;
        builder.move_to(x + radius, y);
        builder.line_to(x + w - radius, y);
        builder.cubic_to(
            x + w - radius + k,
            y,
            x + w,
            y + radius - k,
            x + w,
            y + radius,
        );
        builder.line_to(x + w, y + h - radius);
        builder.cubic_to(
            x + w,
            y + h - radius + k,
            x + w - radius + k,
            y + h,
            x + w - radius,
            y + h,
        );
        builder.line_to(x + radius, y + h);
        builder.cubic_to(
            x + radius - k,
            y + h,
            x,
            y + h - radius + k,
            x,
            y + h - radius,
        );
        builder.line_to(x, y + radius);
        builder.cubic_to(x, y + radius - k, x + radius - k, y, x + radius, y);
        builder.close();
    }
    builder.finish()
}

/// 绘制矩形（填充 + 描边 + 圆角）。
///
/// 形参 `pixmap`：目标画布；`rect`：矩形（pt）；`fill`：填充色；`stroke`：描边样式；
/// `radius`：圆角半径（pt）；`scale`：`dpi/72`。
pub(crate) fn draw_rect(
    pixmap: &mut Pixmap,
    rect: &RectPt,
    fill: Option<Rgba>,
    stroke: Option<&StrokeStyle>,
    radius: f32,
    scale: f32,
) {
    let Some(path) = rect_path(rect, radius, scale) else {
        return;
    };
    if let Some(fill) = fill {
        pixmap.fill_path(
            &path,
            &paint_of(fill),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    if let Some(stroke) = stroke {
        let Some(geometry) = stroke_of(stroke, scale) else {
            return;
        };
        pixmap.stroke_path(
            &path,
            &paint_of(stroke.color),
            &geometry,
            Transform::identity(),
            None,
        );
    }
}

/// 绘制直线。
///
/// 形参 `pixmap`：目标画布；`from`/`to`：端点（pt）；`stroke`：描边样式；
/// `scale`：`dpi/72`。
pub(crate) fn draw_line(
    pixmap: &mut Pixmap,
    from: (f32, f32),
    to: (f32, f32),
    stroke: &StrokeStyle,
    scale: f32,
) {
    let Some(geometry) = stroke_of(stroke, scale) else {
        return;
    };
    let x1 = px(from.0, scale);
    let y1 = px(from.1, scale);
    let x2 = px(to.0, scale);
    let y2 = px(to.1, scale);
    if !finite(&[x1, y1, x2, y2]) {
        return;
    }
    let mut builder = PathBuilder::new();
    builder.move_to(x1, y1);
    builder.line_to(x2, y2);
    let Some(path) = builder.finish() else {
        return;
    };
    pixmap.stroke_path(
        &path,
        &paint_of(stroke.color),
        &geometry,
        Transform::identity(),
        None,
    );
}

/// 绘制任意路径（move/line/cubic，可填充与描边）。
///
/// 形参 `pixmap`：目标画布；`commands`：路径命令（pt）；`fill`：填充色；
/// `stroke`：描边样式；`scale`：`dpi/72`。
pub(crate) fn draw_path(
    pixmap: &mut Pixmap,
    commands: &[PathCommand],
    fill: Option<Rgba>,
    stroke: Option<&StrokeStyle>,
    scale: f32,
) {
    if commands.is_empty() {
        return;
    }
    let mut builder = PathBuilder::new();
    let mut has_point = false;
    for command in commands {
        match *command {
            PathCommand::MoveTo(x, y) => {
                let (x, y) = (px(x, scale), px(y, scale));
                if !finite(&[x, y]) {
                    return;
                }
                builder.move_to(x, y);
                has_point = true;
            }
            PathCommand::LineTo(x, y) => {
                let (x, y) = (px(x, scale), px(y, scale));
                if !finite(&[x, y]) {
                    return;
                }
                builder.line_to(x, y);
            }
            PathCommand::CubicTo(x1, y1, x2, y2, x3, y3) => {
                let coords = [
                    px(x1, scale),
                    px(y1, scale),
                    px(x2, scale),
                    px(y2, scale),
                    px(x3, scale),
                    px(y3, scale),
                ];
                if !finite(&coords) {
                    return;
                }
                builder.cubic_to(
                    coords[0], coords[1], coords[2], coords[3], coords[4], coords[5],
                );
            }
        }
    }
    if !has_point {
        return;
    }
    let Some(path) = builder.finish() else {
        return;
    };
    if let Some(fill) = fill {
        pixmap.fill_path(
            &path,
            &paint_of(fill),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    if let Some(stroke) = stroke {
        let Some(geometry) = stroke_of(stroke, scale) else {
            return;
        };
        pixmap.stroke_path(
            &path,
            &paint_of(stroke.color),
            &geometry,
            Transform::identity(),
            None,
        );
    }
}

/// 绘制表格单元格边框（源 `PdfBoxUtil` 四条线按半线宽内缩）。
///
/// 形参 `pixmap`：目标画布；`rect`：单元格矩形（pt）；`border_type`：边框类型；
/// `stroke`：描边样式；`scale`：`dpi/72`。
pub(crate) fn draw_table_border(
    pixmap: &mut Pixmap,
    rect: &RectPt,
    border_type: BorderType,
    stroke: &StrokeStyle,
    scale: f32,
) {
    if !finite(&[rect.x, rect.y, rect.w, rect.h]) {
        return;
    }
    let Some(geometry) = stroke_of(stroke, scale) else {
        return;
    };
    let left = px(rect.x, scale);
    let top = px(rect.y, scale);
    let right = px(rect.x + rect.w, scale);
    let bottom = px(rect.y + rect.h, scale);
    let inset = geometry.width / 2.0;
    let vertical_left = (left + inset, top, left + inset, bottom);
    let vertical_right = (right - inset, top, right - inset, bottom);
    let horizontal_top = (left, top + inset, right, top + inset);
    let horizontal_bottom = (left, bottom - inset, right, bottom - inset);
    let lines: &[(f32, f32, f32, f32)] = match border_type {
        BorderType::FourLine => &[
            vertical_left,
            horizontal_top,
            vertical_right,
            horizontal_bottom,
        ],
        BorderType::ThreeLine => &[vertical_left, vertical_right, horizontal_bottom],
        BorderType::NoBottom => &[vertical_left, horizontal_top, vertical_right],
        BorderType::OnlyLeftRight => &[vertical_left, vertical_right],
    };
    for &(x1, y1, x2, y2) in lines {
        let mut builder = PathBuilder::new();
        builder.move_to(x1, y1);
        builder.line_to(x2, y2);
        let Some(path) = builder.finish() else {
            continue;
        };
        pixmap.stroke_path(
            &path,
            &paint_of(stroke.color),
            &geometry,
            Transform::identity(),
            None,
        );
    }
}

/// 把直通 RGBA 位图预乘 alpha 后转为 tiny-skia pixmap。
///
/// 形参 `image`：RGBA 位图；空图像返回 `None`。
pub(crate) fn premultiplied_pixmap(image: &image::RgbaImage) -> Option<Pixmap> {
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let mut data = Vec::with_capacity(image.as_raw().len());
    for pixel in image.pixels() {
        let [r, g, b, a] = pixel.0;
        let alpha = u16::from(a);
        data.push(((u16::from(r) * alpha + 127) / 255) as u8);
        data.push(((u16::from(g) * alpha + 127) / 255) as u8);
        data.push(((u16::from(b) * alpha + 127) / 255) as u8);
        data.push(a);
    }
    Pixmap::from_vec(data, IntSize::from_wh(width, height)?)
}

/// 绘制位图（缩放/拉伸、最近邻采样、source-over alpha 混合）。
///
/// 形参 `pixmap`：目标画布；`rect`：目标矩形（pt）；`image`：RGBA 位图；
/// `scale`：`dpi/72`。
pub(crate) fn draw_image(pixmap: &mut Pixmap, rect: &RectPt, image: &image::RgbaImage, scale: f32) {
    let target_w = px(rect.w, scale);
    let target_h = px(rect.h, scale);
    if !finite(&[px(rect.x, scale), px(rect.y, scale), target_w, target_h])
        || target_w <= 0.0
        || target_h <= 0.0
    {
        return;
    }
    let Some(source) = premultiplied_pixmap(image) else {
        return;
    };
    let source_w = source.width() as f32;
    let source_h = source.height() as f32;
    let transform = Transform::from_scale(target_w / source_w, target_h / source_h)
        .post_translate(px(rect.x, scale), px(rect.y, scale));
    let paint = PixmapPaint {
        // 源 Graphics 的 Java2D 默认插值为最近邻；PDF 图片默认不插值。
        quality: FilterQuality::Nearest,
        ..PixmapPaint::default()
    };
    pixmap.draw_pixmap(0, 0, source.as_ref(), &paint, transform, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 断言半径收敛规则。
    #[test]
    fn should_clamp_radius_to_half_short_edge() {
        let rect = RectPt {
            x: 0.0,
            y: 0.0,
            w: 40.0,
            h: 20.0,
        };
        assert_eq!(clamp_radius(&rect, 100.0), 10.0);
        assert_eq!(clamp_radius(&rect, -5.0), 0.0);
        assert_eq!(clamp_radius(&rect, f32::NAN), 0.0);
        let rect = RectPt {
            x: 0.0,
            y: 0.0,
            w: f32::NAN,
            h: 20.0,
        };
        assert_eq!(clamp_radius(&rect, 3.0), 0.0);
    }

    /// 断言描边几何：线宽与虚线按 DPI 缩放、相位固定 2pt。
    #[test]
    fn should_scale_stroke_and_dash() {
        let stroke = StrokeStyle {
            width: 2.0,
            color: [1, 2, 3, 4],
            dash: Some(vec![4.0, 2.0]),
        };
        let geometry = stroke_of(&stroke, 96.0 / 72.0).expect("合法描边");
        assert!((geometry.width - 2.0 * 96.0 / 72.0).abs() < 1e-6);
        assert!(geometry.dash.is_some());
        let invalid = StrokeStyle {
            width: 0.0,
            color: [0, 0, 0, 255],
            dash: None,
        };
        assert!(stroke_of(&invalid, 1.0).is_none());
        let nan = StrokeStyle {
            width: f32::NAN,
            color: [0, 0, 0, 255],
            dash: None,
        };
        assert!(stroke_of(&nan, 1.0).is_none());
    }

    /// 断言非法矩形不产生路径。
    #[test]
    fn should_skip_invalid_rect_paths() {
        let rect = RectPt {
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 10.0,
        };
        assert!(rect_path(&rect, 0.0, 1.0).is_none());
        let rect = RectPt {
            x: f32::INFINITY,
            y: 0.0,
            w: 10.0,
            h: 10.0,
        };
        assert!(rect_path(&rect, 0.0, 1.0).is_none());
    }

    /// 断言位图预乘：50% alpha 的颜色分量减半。
    #[test]
    fn should_premultiply_image_alpha() {
        let image = image::RgbaImage::from_pixel(1, 1, image::Rgba([200, 100, 50, 128]));
        let pixmap = premultiplied_pixmap(&image).expect("预乘位图");
        let data = pixmap.data();
        assert_eq!(data[3], 128);
        assert_eq!(data[0], ((200u16 * 128 + 127) / 255) as u8);
        assert_eq!(data[1], ((100u16 * 128 + 127) / 255) as u8);
        assert_eq!(data[2], ((50u16 * 128 + 127) / 255) as u8);
    }
}
