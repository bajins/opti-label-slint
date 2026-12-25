//! 绘制项 → PDF 内容流。
//!
//! 坐标：plan 为左上原点 pt，PDF 为左下原点 pt；所有落笔点统一 `y = page_h - y`。
//! 形状语义对齐源 `PdfBoxUtil`/`PdfTextRenderer`：
//! - 直角矩形边框按半线宽向内侧绘制四条独立线（源 `rectangle`），矩形填充/圆角矩形
//!   用单一路径（源 `fillAndStrokeEvenOdd`，偶奇填充）；
//! - 直线/路径/表格边框按描边样式设置颜色、线宽与虚线（相位 2pt，与源一致）；
//! - 文本按「连续同字体字形」分组为 run：`Tm` 定位到 run 首字形基线，粗体用
//!   `FILL_STROKE` + 线宽 `字号/10`，仅斜体用 shear 0.25 且忽略旋转（源分支），
//!   粗体+斜体按源 `Matrix.rotate` 左乘顺序组合（先旋转后 shear），字间距用 `Tc`，
//!   字形间用 TJ offset 修正 printpdf `/W` 截断宽度与排版四舍五入宽度的差；
//! - 图片/条码位图按 300 DPI 基准尺寸换算缩放，作为图像 XObject 放置。
//!
//! 非有限坐标、非法尺寸/线宽的绘制项确定性跳过（不 panic），与光栅后端一致。

use std::mem::take;

use printpdf::{
    Codepoint, Color, Line, LineDashPattern, LinePoint, Op, PaintMode, PdfDocument, PdfFontHandle,
    Point, Polygon, PolygonRing, Pt, RawImage, RawImageData, RawImageFormat, Rect, Rgb, TextItem,
    TextMatrix, TextRenderingMode, WindingOrder, XObjectTransform,
};

use crate::fonts::FontRegistry;
use crate::render::{BorderType, DrawItem, PathCommand, RectPt, Rgba, StrokeStyle};
use crate::text::geometry::{glyph_baseline, normalize_rotation, underline_segment};
use crate::text::{GlyphRun, TextLayout, TextLine, TextRunStyle};

use super::font::{CachedFont, FontCache};

/// 圆角矩形贝塞尔控制点系数：4/3×(√2−1)，与光栅后端一致。
const KAPPA: f32 = 0.552_284_8;
/// 源边框虚线的相位（pt）。
const DASH_PHASE_PT: f32 = 2.0;
/// 源斜体剪切系数（`ITALIC_SHEAR_FACTOR`）。
const ITALIC_SHEAR: f32 = 0.25;
/// 图片 XObject 的基准 DPI：像素按 72/300 pt 缩放后再乘目标缩放。
const IMAGE_DPI: f32 = 300.0;

/// 绘制一个绘制项，把内容流操作追加到 `ops`。
///
/// 形参 `doc`：目标文档（图片/字体资源注册）；
/// 形参 `fonts`：字体注册表；
/// 形参 `cache`：文档级字体缓存；
/// 形参 `page_h`：页高（pt，y 翻转基准）；
/// 形参 `ops`：当前页内容流操作；
/// 形参 `item`：绘制项。
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_item(
    doc: &mut PdfDocument,
    fonts: &FontRegistry,
    cache: &mut FontCache,
    page_h: f32,
    ops: &mut Vec<Op>,
    item: &DrawItem,
) {
    match item {
        DrawItem::Rect {
            rect,
            fill,
            stroke,
            radius,
        } => draw_rect(ops, page_h, rect, *fill, stroke.as_ref(), *radius),
        DrawItem::Line { from, to, stroke } => draw_stroke_line(ops, page_h, *from, *to, stroke),
        DrawItem::Path {
            commands,
            fill,
            stroke,
        } => draw_path(ops, page_h, commands, *fill, stroke.as_ref()),
        DrawItem::Text { layout, color } => {
            draw_text(doc, fonts, cache, page_h, ops, layout, *color);
        }
        DrawItem::Image { rect, image } => draw_image(doc, page_h, ops, rect, image),
        DrawItem::Barcode { rect, image, text } => {
            draw_image(doc, page_h, ops, rect, image);
            for layout in text {
                // 源代码文字以黑色矢量绘制。
                draw_text(doc, fonts, cache, page_h, ops, layout, [0, 0, 0, 255]);
            }
        }
        DrawItem::TableBorder {
            rect,
            border_type,
            stroke,
        } => draw_table_border(ops, page_h, rect, *border_type, stroke),
    }
}

/// 判断一组坐标是否全部有限。
///
/// 形参 `values`：待检查坐标。
fn finite(values: &[f32]) -> bool {
    values.iter().all(|value| value.is_finite())
}

/// RGBA 转 PDF RGB 颜色（alpha 不进入 PDF 颜色，源同样只设置 RGB）。
///
/// 形参 `color`：直通 RGBA。
fn color_of(color: Rgba) -> Color {
    Color::Rgb(Rgb::new(
        f32::from(color[0]) / 255.0,
        f32::from(color[1]) / 255.0,
        f32::from(color[2]) / 255.0,
        None,
    ))
}

/// 构造 PDF 点（左上原点 → 左下原点）。
///
/// 形参 `page_h`：页高（pt）；`point`：左上原点坐标（pt）。
fn pdf_point(page_h: f32, point: (f32, f32)) -> Point {
    Point {
        x: Pt(point.0),
        y: Pt(page_h - point.1),
    }
}

/// 描边样式是否可用：线宽有限且为正。
///
/// 形参 `stroke`：描边样式。
fn valid_stroke(stroke: &StrokeStyle) -> bool {
    stroke.width.is_finite() && stroke.width > 0.0
}

/// 设置描边颜色、线宽与虚线。
///
/// 形参 `ops`：内容流；`stroke`：描边样式（调用方已保证线宽有效）。
fn set_stroke(ops: &mut Vec<Op>, stroke: &StrokeStyle) {
    ops.push(Op::SetOutlineColor {
        col: color_of(stroke.color),
    });
    ops.push(Op::SetOutlineThickness {
        pt: Pt(stroke.width),
    });
    ops.push(Op::SetLineDashPattern {
        dash: dash_pattern(stroke.dash.as_deref()),
    });
}

/// 虚线模式：非法/空数组退化为实线；相位固定 2pt（源 `setLineDashPattern(..., 2.0F)`）。
///
/// 形参 `dash`：交替的实线段/空白段长度（pt）。
fn dash_pattern(dash: Option<&[f32]>) -> LineDashPattern {
    match dash {
        Some(values)
            if !values.is_empty()
                && values.iter().all(|value| value.is_finite() && *value > 0.0) =>
        {
            LineDashPattern::new(DASH_PHASE_PT, values)
        }
        _ => LineDashPattern::solid(),
    }
}

/// 追加一条直线描边。
///
/// 形参 `ops`：内容流；`page_h`：页高；`from`/`to`：端点（左上原点 pt）；
/// `stroke`：描边样式。
fn draw_stroke_line(
    ops: &mut Vec<Op>,
    page_h: f32,
    from: (f32, f32),
    to: (f32, f32),
    stroke: &StrokeStyle,
) {
    if !valid_stroke(stroke) || !finite(&[from.0, from.1, to.0, to.1]) {
        return;
    }
    set_stroke(ops, stroke);
    ops.push(Op::DrawLine {
        line: Line {
            points: vec![
                LinePoint {
                    p: pdf_point(page_h, from),
                    bezier: false,
                },
                LinePoint {
                    p: pdf_point(page_h, to),
                    bezier: false,
                },
            ],
            is_closed: false,
        },
    });
}

/// 绘制矩形（填充/描边/圆角）。
///
/// 形参 `ops`：内容流；`page_h`：页高；`rect`：矩形（左上原点 pt）；
/// `fill`：填充色；`stroke`：描边样式；`radius`：圆角半径（pt）。
fn draw_rect(
    ops: &mut Vec<Op>,
    page_h: f32,
    rect: &RectPt,
    fill: Option<Rgba>,
    stroke: Option<&StrokeStyle>,
    radius: f32,
) {
    if !finite(&[rect.x, rect.y, rect.w, rect.h]) || rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    let stroke = stroke.filter(|stroke| valid_stroke(stroke));
    let radius = clamp_radius(rect, radius);
    if radius > 0.0 {
        draw_path(
            ops,
            page_h,
            &rounded_rect_commands(rect, radius),
            fill,
            stroke,
        );
        return;
    }
    let mode = match (fill, stroke) {
        (Some(_), None) => PaintMode::Fill,
        (Some(_), Some(_)) => PaintMode::FillStroke,
        (None, Some(_)) => {
            // 源 `PdfBoxUtil.rectangle`：四条线按半线宽向内侧独立描边。
            if let Some(stroke) = stroke {
                set_stroke(ops, stroke);
            }
            draw_box_lines(
                ops,
                page_h,
                rect,
                stroke.map(|stroke| stroke.width).unwrap_or(0.0),
            );
            return;
        }
        (None, None) => return,
    };
    if let Some(fill) = fill {
        ops.push(Op::SetFillColor {
            col: color_of(fill),
        });
    }
    if let Some(stroke) = stroke {
        set_stroke(ops, stroke);
    }
    ops.push(Op::DrawRectangle {
        rectangle: Rect {
            x: Pt(rect.x),
            y: Pt(page_h - rect.y - rect.h),
            width: Pt(rect.w),
            height: Pt(rect.h),
            mode: Some(mode),
            winding_order: Some(WindingOrder::NonZero),
        },
    });
}

/// 直角矩形的四条向内侧偏移的边线（源 `PdfBoxUtil.rectangle`）。
///
/// 形参 `ops`：内容流；`page_h`：页高；`rect`：矩形（左上原点 pt）；`width`：线宽。
fn draw_box_lines(ops: &mut Vec<Op>, page_h: f32, rect: &RectPt, width: f32) {
    let inset = width / 2.0;
    let left = rect.x + inset;
    let right = rect.x + rect.w - inset;
    let top = rect.y + inset;
    let bottom = rect.y + rect.h - inset;
    for (from, to) in [
        ((left, rect.y), (left, rect.y + rect.h)),
        ((rect.x, top), (rect.x + rect.w, top)),
        ((right, rect.y), (right, rect.y + rect.h)),
        ((rect.x, bottom), (rect.x + rect.w, bottom)),
    ] {
        ops.push(Op::DrawLine {
            line: Line {
                points: vec![
                    LinePoint {
                        p: pdf_point(page_h, from),
                        bezier: false,
                    },
                    LinePoint {
                        p: pdf_point(page_h, to),
                        bezier: false,
                    },
                ],
                is_closed: false,
            },
        });
    }
}

/// 圆角半径收敛：NaN/负数按 0，超过短边一半按 `min(w,h)/2`。
///
/// 形参 `rect`：矩形；`radius`：配置半径（pt）。
fn clamp_radius(rect: &RectPt, radius: f32) -> f32 {
    if !radius.is_finite() || radius <= 0.0 {
        return 0.0;
    }
    radius.min((rect.w.min(rect.h) / 2.0).max(0.0))
}

/// 构造圆角矩形路径命令（左上原点），控制点系数与光栅后端一致。
///
/// 形参 `rect`：矩形；`radius`：已收敛的圆角半径（pt）。
fn rounded_rect_commands(rect: &RectPt, radius: f32) -> Vec<PathCommand> {
    let (x, y, w, h) = (rect.x, rect.y, rect.w, rect.h);
    let k = radius * KAPPA;
    vec![
        PathCommand::MoveTo(x + radius, y),
        PathCommand::LineTo(x + w - radius, y),
        PathCommand::CubicTo(
            x + w - radius + k,
            y,
            x + w,
            y + radius - k,
            x + w,
            y + radius,
        ),
        PathCommand::LineTo(x + w, y + h - radius),
        PathCommand::CubicTo(
            x + w,
            y + h - radius + k,
            x + w - radius + k,
            y + h,
            x + w - radius,
            y + h,
        ),
        PathCommand::LineTo(x + radius, y + h),
        PathCommand::CubicTo(
            x + radius - k,
            y + h,
            x,
            y + h - radius + k,
            x,
            y + h - radius,
        ),
        PathCommand::LineTo(x, y + radius),
        PathCommand::CubicTo(x, y + radius - k, x + radius - k, y, x + radius, y),
    ]
}

/// 绘制任意路径（填充用偶奇规则，描边逐子路径）。
///
/// 形参 `ops`：内容流；`page_h`：页高；`commands`：路径命令（左上原点 pt）；
/// `fill`：填充色；`stroke`：描边样式。
fn draw_path(
    ops: &mut Vec<Op>,
    page_h: f32,
    commands: &[PathCommand],
    fill: Option<Rgba>,
    stroke: Option<&StrokeStyle>,
) {
    let Some(rings) = path_rings(commands, page_h) else {
        return;
    };
    if rings.is_empty() {
        return;
    }
    let stroke = stroke.filter(|stroke| valid_stroke(stroke));
    if let Some(fill) = fill {
        if let Some(stroke) = stroke {
            set_stroke(ops, stroke);
        }
        ops.push(Op::SetFillColor {
            col: color_of(fill),
        });
        ops.push(Op::DrawPolygon {
            polygon: Polygon {
                rings: rings
                    .into_iter()
                    .map(|points| PolygonRing { points })
                    .collect(),
                mode: if stroke.is_some() {
                    PaintMode::FillStroke
                } else {
                    PaintMode::Fill
                },
                // 源圆弧/椭圆/箭头路径使用 fillAndStrokeEvenOdd。
                winding_order: WindingOrder::EvenOdd,
            },
        });
        return;
    }
    let Some(stroke) = stroke else {
        return;
    };
    set_stroke(ops, stroke);
    for points in rings {
        if points.len() < 2 {
            continue;
        }
        ops.push(Op::DrawLine {
            line: Line {
                points,
                is_closed: false,
            },
        });
    }
}

/// 把左上原点路径命令转换为 PDF 点环；任一坐标非有限返回 `None`。
///
/// 形参 `commands`：路径命令；`page_h`：页高。
fn path_rings(commands: &[PathCommand], page_h: f32) -> Option<Vec<Vec<LinePoint>>> {
    let mut rings: Vec<Vec<LinePoint>> = Vec::new();
    let mut current: Vec<LinePoint> = Vec::new();
    for command in commands {
        match *command {
            PathCommand::MoveTo(x, y) => {
                if !finite(&[x, y]) {
                    return None;
                }
                if !current.is_empty() {
                    rings.push(take(&mut current));
                }
                current.push(LinePoint {
                    p: pdf_point(page_h, (x, y)),
                    bezier: false,
                });
            }
            PathCommand::LineTo(x, y) => {
                if !finite(&[x, y]) {
                    return None;
                }
                current.push(LinePoint {
                    p: pdf_point(page_h, (x, y)),
                    bezier: false,
                });
            }
            PathCommand::CubicTo(c1x, c1y, c2x, c2y, x, y) => {
                if !finite(&[c1x, c1y, c2x, c2y, x, y]) {
                    return None;
                }
                current.push(LinePoint {
                    p: pdf_point(page_h, (c1x, c1y)),
                    bezier: true,
                });
                current.push(LinePoint {
                    p: pdf_point(page_h, (c2x, c2y)),
                    bezier: true,
                });
                current.push(LinePoint {
                    p: pdf_point(page_h, (x, y)),
                    bezier: false,
                });
            }
        }
    }
    if !current.is_empty() {
        rings.push(current);
    }
    Some(rings)
}

/// 线段端点对（左上原点 pt）：起止点。
type Segment = ((f32, f32), (f32, f32));

/// 绘制表格单元格边框（四线/三线/无底/仅左右，线宽按半线宽内缩）。
///
/// 形参 `ops`：内容流；`page_h`：页高；`rect`：单元格（左上原点 pt）；
/// `border_type`：边框类型；`stroke`：描边样式。
fn draw_table_border(
    ops: &mut Vec<Op>,
    page_h: f32,
    rect: &RectPt,
    border_type: BorderType,
    stroke: &StrokeStyle,
) {
    if !finite(&[rect.x, rect.y, rect.w, rect.h]) || !valid_stroke(stroke) {
        return;
    }
    let inset = stroke.width / 2.0;
    let left = rect.x + inset;
    let top = rect.y + inset;
    let right = rect.x + rect.w - inset;
    let bottom = rect.y + rect.h - inset;
    let vertical_left = ((left, rect.y), (left, rect.y + rect.h));
    let vertical_right = ((right, rect.y), (right, rect.y + rect.h));
    let horizontal_top = ((rect.x, top), (rect.x + rect.w, top));
    let horizontal_bottom = ((rect.x, bottom), (rect.x + rect.w, bottom));
    let lines: &[Segment] = match border_type {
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
    set_stroke(ops, stroke);
    for (from, to) in lines {
        ops.push(Op::DrawLine {
            line: Line {
                points: vec![
                    LinePoint {
                        p: pdf_point(page_h, *from),
                        bezier: false,
                    },
                    LinePoint {
                        p: pdf_point(page_h, *to),
                        bezier: false,
                    },
                ],
                is_closed: false,
            },
        });
    }
}

/// 绘制文本布局：按字体分组生成 glyph run 与下划线。
///
/// 形参 `doc`：目标文档；`fonts`：字体注册表；`cache`：字体缓存；`page_h`：页高；
/// `ops`：内容流；`layout`：排版结果（绝对坐标）；`color`：文字颜色。
#[allow(clippy::too_many_arguments)]
fn draw_text(
    doc: &mut PdfDocument,
    fonts: &FontRegistry,
    cache: &mut FontCache,
    page_h: f32,
    ops: &mut Vec<Op>,
    layout: &TextLayout,
    color: Rgba,
) {
    if layout.lines.is_empty() {
        return;
    }
    let style = &layout.style;
    let rotate = normalize_rotation(style.rotate);
    let matrix = text_matrix(rotate, style.bold, style.italic);
    let char_space = style
        .char_space
        .filter(|value| value.is_finite())
        .unwrap_or(0.0);
    for line in &layout.lines {
        let glyphs: Vec<(&GlyphRun, char)> = line.glyphs.iter().zip(line.text.chars()).collect();
        let mut index = 0;
        while index < glyphs.len() {
            let face = glyphs[index].0.face;
            let font_size = glyphs[index].0.font_size;
            if !font_size.is_finite() || font_size <= 0.0 {
                index += 1;
                continue;
            }
            let mut end = index + 1;
            while end < glyphs.len()
                && glyphs[end].0.face == face
                && glyphs[end].0.font_size == font_size
            {
                end += 1;
            }
            if let Some((x, y)) = baseline_point(style, line, glyphs[index].0, rotate, page_h) {
                let cached = cache.resolve(doc, fonts, face);
                let matrix_raw = [matrix[0], matrix[1], matrix[2], matrix[3], x, y];
                emit_text_run(
                    ops,
                    cached,
                    style,
                    color,
                    font_size,
                    char_space,
                    matrix_raw,
                    &glyphs[index..end],
                );
            }
            index = end;
        }
        if style.underline
            && let Some(segment) = underline_segment(style, line, layout.font_size, rotate)
        {
            let stroke = StrokeStyle {
                width: segment.width,
                color,
                dash: None,
            };
            draw_stroke_line(ops, page_h, segment.from, segment.to, &stroke);
        }
    }
}

/// 计算 run 首字形的 PDF 文本矩阵位移。
///
/// 形参 `style`：组件样式；`line`：所在行；`glyph`：run 首字形；
/// `rotate`：归一后的旋转角；`page_h`：页高。
fn baseline_point(
    style: &TextRunStyle,
    line: &TextLine,
    glyph: &GlyphRun,
    rotate: i32,
    page_h: f32,
) -> Option<(f32, f32)> {
    let (x, y) = glyph_baseline(style, line, glyph, rotate);
    let pdf_y = page_h - y;
    (x.is_finite() && pdf_y.is_finite()).then_some((x, pdf_y))
}

/// 生成一个字体 run 的文本操作。
///
/// 形参 `ops`：内容流；`cached`：PDF 字体资源；`style`：组件样式；
/// `color`：文字颜色；`font_size`：字号；`char_space`：字间距（pt）；
/// `matrix`：文本矩阵（a b c d e f）；`glyphs`：run 内字形与字符。
#[allow(clippy::too_many_arguments)]
fn emit_text_run(
    ops: &mut Vec<Op>,
    cached: &CachedFont,
    style: &TextRunStyle,
    color: Rgba,
    font_size: f32,
    char_space: f32,
    matrix: [f32; 6],
    glyphs: &[(&GlyphRun, char)],
) {
    if glyphs.is_empty() {
        return;
    }
    let builtin = matches!(cached.handle, PdfFontHandle::Builtin(_));
    let items = if builtin {
        builtin_items(cached, font_size, char_space, glyphs)
    } else {
        glyph_id_items(cached, font_size, char_space, glyphs)
    };
    if items.is_empty() {
        return;
    }
    ops.push(Op::StartTextSection);
    // 源 `PdfTextRenderer.writeTextToPdf` 在每个文本组件开头把虚线重置为实线
    // （`setLineDashPattern({10000}, 0)`）；不重置会让粗体 FILL_STROKE 描边继承前一个
    // 虚线边框的 dash 状态。
    ops.push(Op::SetLineDashPattern {
        dash: LineDashPattern::solid(),
    });
    ops.push(Op::SetFillColor {
        col: color_of(color),
    });
    if style.bold {
        // 源 `setMatrixFontBoldOrItalic`：粗体 = 填充 + 描边，线宽 `字号/10`。
        ops.push(Op::SetTextRenderingMode {
            mode: TextRenderingMode::FillStroke,
        });
        ops.push(Op::SetOutlineColor {
            col: color_of(color),
        });
        ops.push(Op::SetOutlineThickness {
            pt: Pt(font_size / 10.0),
        });
    } else {
        ops.push(Op::SetTextRenderingMode {
            mode: TextRenderingMode::Fill,
        });
    }
    ops.push(Op::SetFont {
        font: cached.handle.clone(),
        size: Pt(font_size),
    });
    ops.push(Op::SetTextMatrix {
        matrix: TextMatrix::Raw(matrix),
    });
    // Tc 在文本对象内生效；显式写 0 以清除上一个 run 的字间距。
    ops.push(Op::SetCharacterSpacing {
        multiplier: char_space,
    });
    ops.push(Op::ShowText { items });
    ops.push(Op::EndTextSection);
}

/// 嵌入字体 run 的 TJ 项：glyph id + 千分之一字号的 TJ offset。
///
/// 形参 `cached`：字体资源（提供 `/W` 前进量）；`font_size`：字号；
/// `char_space`：字间距（pt）；`glyphs`：run 内字形。
fn glyph_id_items(
    cached: &CachedFont,
    font_size: f32,
    char_space: f32,
    glyphs: &[(&GlyphRun, char)],
) -> Vec<TextItem> {
    let mut codepoints = Vec::with_capacity(glyphs.len());
    for (index, (glyph, ch)) in glyphs.iter().enumerate() {
        let offset = glyph_offset(cached, font_size, char_space, glyphs, index);
        codepoints.push(Codepoint::with_cid(glyph.glyph_id, offset, ch.to_string()));
    }
    vec![TextItem::GlyphIds(codepoints)]
}

/// 内置字体 run 的 TJ 项：按字符编码的文本 + TJ offset（内置字体只有一字节码）。
///
/// 形参 `cached`：字体资源；`font_size`：字号；`char_space`：字间距（pt）；
/// `glyphs`：run 内字形。
fn builtin_items(
    cached: &CachedFont,
    font_size: f32,
    char_space: f32,
    glyphs: &[(&GlyphRun, char)],
) -> Vec<TextItem> {
    let mut items = Vec::with_capacity(glyphs.len() * 2);
    for (index, (_, ch)) in glyphs.iter().enumerate() {
        items.push(TextItem::Text(ch.to_string()));
        let offset = glyph_offset(cached, font_size, char_space, glyphs, index);
        if offset != 0.0 {
            items.push(TextItem::Offset(offset));
        }
    }
    items
}

/// 计算字形后的 TJ offset（千分之一字号，正数向左）。
///
/// 自然前进量取 PDF `/W` 宽度加字间距；目标前进量取排版阶段下一个字形的基线差。
/// 末字形无需修正，返回 0。
///
/// 形参 `cached`：字体资源；`font_size`：字号；`char_space`：字间距（pt）；
/// `glyphs`：run 内字形；`index`：当前字形下标。
fn glyph_offset(
    cached: &CachedFont,
    font_size: f32,
    char_space: f32,
    glyphs: &[(&GlyphRun, char)],
    index: usize,
) -> f32 {
    let Some((next, _)) = glyphs.get(index + 1) else {
        return 0.0;
    };
    let glyph = glyphs[index].0;
    let natural = cached.advance_pt(glyph.glyph_id, font_size) + char_space;
    let target = next.x - glyph.x;
    let offset = (natural - target) * 1000.0 / font_size;
    if offset.is_finite() { offset } else { 0.0 }
}

/// 文本矩阵（a b c d）：源 `ReadFontsUtils.setMatrixFontBoldOrItalic` 的四分支。
///
/// - 普通/粗体：按旋转角 `r` 的 PDF 矩阵 `(cos r, −sin r, sin r, cos r)`（源
///   `getRotateInstance(2π−r)`）；
/// - 仅斜体：shear 0.25，源忽略旋转角；
/// - 粗体+斜体：源先构造 shear 矩阵再 `Matrix.rotate`（左乘），行向量下先旋转后
///   shear，组合为 `R·K`。
///
/// 形参 `rotate`：归一后的旋转角（0/90/180/270）；
/// 形参 `bold`：是否粗体；`italic`：是否斜体。
fn text_matrix(rotate: i32, bold: bool, italic: bool) -> [f32; 6] {
    let (cos, sin) = match rotate {
        90 => (0.0, 1.0),
        180 => (-1.0, 0.0),
        270 => (0.0, -1.0),
        _ => (1.0, 0.0),
    };
    let rotation = [cos, -sin, sin, cos];
    if italic && !bold {
        // 源分支：仅斜体时只应用 shear，旋转角被忽略。
        return [1.0, 0.0, ITALIC_SHEAR, 1.0, 0.0, 0.0];
    }
    if italic {
        let [a, b, c, d] = rotation;
        return [a + b * ITALIC_SHEAR, b, c + d * ITALIC_SHEAR, d, 0.0, 0.0];
    }
    [rotation[0], rotation[1], rotation[2], rotation[3], 0.0, 0.0]
}

/// 绘制位图为图像 XObject（300 DPI 基准尺寸 + 目标缩放）。
///
/// 形参 `doc`：目标文档；`page_h`：页高；`ops`：内容流；`rect`：目标矩形；
/// `image`：RGBA 位图。
fn draw_image(
    doc: &mut PdfDocument,
    page_h: f32,
    ops: &mut Vec<Op>,
    rect: &RectPt,
    image: &image::RgbaImage,
) {
    let (width, height) = image.dimensions();
    if width == 0
        || height == 0
        || !finite(&[rect.x, rect.y, rect.w, rect.h])
        || rect.w <= 0.0
        || rect.h <= 0.0
    {
        return;
    }
    let raw = RawImage {
        pixels: RawImageData::U8(image.as_raw().clone()),
        width: width as usize,
        height: height as usize,
        data_format: RawImageFormat::RGBA8,
        tag: Vec::new(),
    };
    let id = doc.add_image(&raw);
    // 图片在 300 DPI 下的自然尺寸（pt），再乘目标缩放铺满 rect。
    let natural_w = width as f32 * 72.0 / IMAGE_DPI;
    let natural_h = height as f32 * 72.0 / IMAGE_DPI;
    let scale_x = rect.w / natural_w;
    let scale_y = rect.h / natural_h;
    if !scale_x.is_finite() || !scale_y.is_finite() {
        return;
    }
    ops.push(Op::UseXobject {
        id,
        transform: XObjectTransform {
            translate_x: Some(Pt(rect.x)),
            translate_y: Some(Pt(page_h - rect.y - rect.h)),
            dpi: Some(IMAGE_DPI),
            scale_x: Some(scale_x),
            scale_y: Some(scale_y),
            ..XObjectTransform::default()
        },
    });
}

#[cfg(test)]
mod tests {
    use printpdf::BuiltinFont;

    use crate::fonts::test_support::{TempDir, config};
    use crate::fonts::{FontId, FontRegistry};
    use crate::text::{GlyphRun, TextLayout, TextLine, TextRunStyle};

    use super::*;

    /// 构造使用未知字体面（必然回退 Courier）的合成文本布局。
    ///
    /// 形参 `bold`：是否粗体。
    fn synthetic_layout(bold: bool) -> TextLayout {
        TextLayout {
            lines: vec![TextLine {
                text: String::from("AB"),
                x: 10.0,
                y: 20.0,
                width: 12.0,
                glyphs: vec![
                    GlyphRun {
                        face: FontId(999),
                        glyph_id: 1,
                        x: 10.0,
                        y: 32.0,
                        font_size: 12.0,
                    },
                    GlyphRun {
                        face: FontId(999),
                        glyph_id: 2,
                        x: 16.0,
                        y: 32.0,
                        font_size: 12.0,
                    },
                ],
            }],
            total_height: 12.0,
            font_size: 12.0,
            fonts: Vec::new(),
            style: TextRunStyle {
                bold,
                italic: false,
                underline: false,
                rotate: 0,
                origin_x: 0.0,
                origin_y: 0.0,
                box_w: 100.0,
                box_h: 50.0,
                char_space: None,
            },
        }
    }

    /// 空字体注册表（文本走 Courier 回退）。
    fn empty_fonts(label: &str) -> (TempDir, FontRegistry) {
        let dir = TempDir::new(label);
        let registry = FontRegistry::discover(&config(dir.path()));
        (dir, registry)
    }

    /// 普通文本矩阵：按旋转角（PDFBox `getRotateInstance(2π−r)` 左乘）。
    #[test]
    fn should_build_rotation_text_matrix() {
        assert_eq!(text_matrix(0, false, false), [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        assert_eq!(
            text_matrix(90, false, false),
            [0.0, -1.0, 1.0, 0.0, 0.0, 0.0]
        );
        assert_eq!(
            text_matrix(180, false, false),
            [-1.0, 0.0, 0.0, -1.0, 0.0, 0.0]
        );
        assert_eq!(
            text_matrix(270, false, false),
            [0.0, 1.0, -1.0, 0.0, 0.0, 0.0]
        );
    }

    /// 仅斜体：源忽略旋转角，只应用 shear。
    #[test]
    fn should_ignore_rotation_for_italic_only_like_source() {
        for rotate in [0, 90, 180, 270] {
            assert_eq!(
                text_matrix(rotate, false, true),
                [1.0, 0.0, ITALIC_SHEAR, 1.0, 0.0, 0.0]
            );
        }
    }

    /// 粗体+斜体：源 `Matrix.rotate` 左乘，行向量下先旋转后 shear（`R·K`）。
    #[test]
    fn should_compose_rotation_before_italic_shear_like_pdfbox() {
        assert_eq!(
            text_matrix(0, true, true),
            [1.0, 0.0, ITALIC_SHEAR, 1.0, 0.0, 0.0]
        );
        assert_eq!(
            text_matrix(90, true, true),
            [-0.25, -1.0, 1.0, 0.0, 0.0, 0.0]
        );
        // 180：R=-I，线性部分为 -K。
        assert_eq!(
            text_matrix(180, true, true),
            [-1.0, 0.0, -0.25, -1.0, 0.0, 0.0]
        );
        assert_eq!(
            text_matrix(270, true, true),
            [0.25, 1.0, -1.0, 0.0, 0.0, 0.0]
        );
    }

    /// 虚线：合法数组按 2pt 相位，非法/空数组退化为实线。
    #[test]
    fn should_build_dash_pattern_with_source_phase() {
        let pattern = dash_pattern(Some(&[4.0, 2.0]));
        assert_eq!(pattern.offset, DASH_PHASE_PT);
        assert_eq!(pattern.pattern.as_slice(), &[4.0, 2.0]);
        assert!(dash_pattern(None).pattern.is_empty());
        assert!(dash_pattern(Some(&[])).pattern.is_empty());
        assert!(dash_pattern(Some(&[0.0, 2.0])).pattern.is_empty());
        assert!(dash_pattern(Some(&[f32::NAN])).pattern.is_empty());
    }

    /// 圆角半径收敛：超过短边一半钳制，非法值为 0。
    #[test]
    fn should_clamp_radius() {
        let rect = RectPt {
            x: 0.0,
            y: 0.0,
            w: 20.0,
            h: 10.0,
        };
        assert_eq!(clamp_radius(&rect, 2.0), 2.0);
        assert_eq!(clamp_radius(&rect, 50.0), 5.0);
        assert_eq!(clamp_radius(&rect, -1.0), 0.0);
        assert_eq!(clamp_radius(&rect, f32::NAN), 0.0);
    }

    /// 路径环：MoveTo 开启新子路径，CubicTo 展开为两个控制点 + 终点。
    #[test]
    fn should_split_path_rings_and_beziers() {
        let commands = vec![
            PathCommand::MoveTo(0.0, 0.0),
            PathCommand::LineTo(10.0, 0.0),
            PathCommand::CubicTo(12.0, 1.0, 12.0, 4.0, 10.0, 5.0),
            PathCommand::MoveTo(20.0, 20.0),
            PathCommand::LineTo(30.0, 20.0),
        ];
        let rings = path_rings(&commands, 100.0).expect("合法路径");
        assert_eq!(rings.len(), 2);
        assert_eq!(rings[0].len(), 5);
        assert!(rings[0][2].bezier && rings[0][3].bezier && !rings[0][4].bezier);
        assert_eq!(rings[0][0].p.y.0, 100.0);
        assert_eq!(rings[1].len(), 2);
        assert!(path_rings(&[PathCommand::LineTo(f32::NAN, 0.0)], 100.0).is_none());
    }

    /// 字形 offset：自然前进量与目标前进量之差换算为千分之一字号（正数向左）。
    #[test]
    fn should_compute_glyph_offsets_from_pdf_widths() {
        let cached = CachedFont {
            handle: PdfFontHandle::Builtin(BuiltinFont::Courier),
            widths: None,
        };
        let first = GlyphRun {
            face: FontId(0),
            glyph_id: 1,
            x: 0.0,
            y: 0.0,
            font_size: 10.0,
        };
        let second = GlyphRun {
            face: FontId(0),
            glyph_id: 2,
            x: 7.0,
            y: 0.0,
            font_size: 10.0,
        };
        let glyphs = [(&first, 'A'), (&second, 'B')];
        // Courier 6pt 自然前进量，目标 7pt：向右多走 1pt → offset = -100。
        assert_eq!(glyph_offset(&cached, 10.0, 0.0, &glyphs, 0), -100.0);
        // 带 1pt 字间距：自然 7pt == 目标 → 0。
        assert_eq!(glyph_offset(&cached, 10.0, 1.0, &glyphs, 0), 0.0);
        // 末字形固定 0。
        assert_eq!(glyph_offset(&cached, 10.0, 0.0, &glyphs, 1), 0.0);
    }

    /// 粗体文本前必须把虚线重置为实线：源在每个文本组件开头设置实线 dash，
    /// 否则 FILL_STROKE 描边会继承前一个虚线边框的 dash 状态。
    #[test]
    fn should_reset_dash_before_bold_text_after_dashed_border() {
        let (_dir, fonts) = empty_fonts("pdf-draw-dash");
        let mut doc = PdfDocument::new("dash-reset");
        let mut cache = FontCache::new();
        let mut ops = Vec::new();
        draw_item(
            &mut doc,
            &fonts,
            &mut cache,
            200.0,
            &mut ops,
            &DrawItem::Line {
                from: (10.0, 10.0),
                to: (190.0, 10.0),
                stroke: StrokeStyle {
                    width: 1.0,
                    color: [0, 0, 0, 255],
                    dash: Some(vec![2.0, 2.0]),
                },
            },
        );
        draw_item(
            &mut doc,
            &fonts,
            &mut cache,
            200.0,
            &mut ops,
            &DrawItem::Text {
                layout: synthetic_layout(true),
                color: [0, 0, 0, 255],
            },
        );
        let mode_index = ops
            .iter()
            .position(|op| {
                matches!(
                    op,
                    Op::SetTextRenderingMode {
                        mode: TextRenderingMode::FillStroke
                    }
                )
            })
            .expect("粗体文本应设置 FILL_STROKE");
        let dash = ops[..mode_index]
            .iter()
            .rev()
            .find_map(|op| match op {
                Op::SetLineDashPattern { dash } => Some(dash),
                _ => None,
            })
            .expect("文本前应设置虚线模式");
        assert!(
            dash.pattern.is_empty(),
            "粗体文本前应重置为实线，实际 {dash:?}"
        );
    }

    /// 文本矩阵位移等于字形基线（y 翻转到 PDF 左下原点），Courier run 以字符文本输出。
    #[test]
    fn should_place_text_run_and_glyphs_at_layout_coordinates() {
        let (_dir, fonts) = empty_fonts("pdf-draw-baseline");
        let mut doc = PdfDocument::new("baseline");
        let mut cache = FontCache::new();
        let mut ops = Vec::new();
        draw_item(
            &mut doc,
            &fonts,
            &mut cache,
            200.0,
            &mut ops,
            &DrawItem::Text {
                layout: synthetic_layout(false),
                color: [0, 0, 0, 255],
            },
        );
        let matrix = ops
            .iter()
            .find_map(|op| match op {
                Op::SetTextMatrix {
                    matrix: TextMatrix::Raw(raw),
                } => Some(*raw),
                _ => None,
            })
            .expect("应设置文本矩阵");
        assert_eq!(matrix, [1.0, 0.0, 0.0, 1.0, 10.0, 168.0]);
        let items = ops
            .iter()
            .find_map(|op| match op {
                Op::ShowText { items } => Some(items),
                _ => None,
            })
            .expect("应输出文本项");
        assert!(matches!(items.first(), Some(TextItem::Text(text)) if text == "A"));
        assert!(
            matches!(items.get(1), Some(TextItem::Offset(value)) if (*value - 100.0).abs() < 1e-4)
        );
    }
}
