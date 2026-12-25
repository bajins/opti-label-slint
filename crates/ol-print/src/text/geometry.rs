//! 文本旋转几何：基线、下划线与旋转角归一。
//!
//! 光栅与 PDF 后端共用同一组公式，复刻源 `PdfTextRenderer.calculateRotatedCoords` 的
//! 0/90/180/270 四分支：组件盒原点为绝对坐标，行/字形偏移是相对原点的文本空间量；
//! 旋转 90/270 的 `box_w`/`box_h` 语义来自排版阶段的宽高互换，后端只做坐标换算。
//!
//! 非 0/90/180/270 的组件旋转按 0 处理：源 `calculateRotatedCoords` 对未知角度返回
//! `(0, 0)` 位置，且排版阶段只在 90/270 时互换宽高，按 0 处理是确定性且不丢文本的选择。

use super::{GlyphRun, TextLine, TextRunStyle};

/// 斜体 shear 后移系数之外的旋转归一：仅精确 90/180/270 生效，其余（含 360/450/负数）按 0。
///
/// 形参 `rotate`：组件旋转角（度）。
pub(crate) fn normalize_rotation(rotate: i32) -> i32 {
    match rotate {
        90 => 90,
        180 => 180,
        270 => 270,
        _ => 0,
    }
}

/// 计算 glyph 基线的页面坐标（pt），复刻源 `calculateRotatedCoords` 的四种旋转。
///
/// 形参 `style`：组件样式与盒几何；
/// 形参 `line`：所在行；
/// 形参 `glyph`：字形；
/// 形参 `rotate`：归一后的旋转角。
pub(crate) fn glyph_baseline(
    style: &TextRunStyle,
    line: &TextLine,
    glyph: &GlyphRun,
    rotate: i32,
) -> (f32, f32) {
    let u = glyph.x - style.origin_x;
    let v = glyph.y - style.origin_y;
    let x_start = line.x - style.origin_x;
    match rotate {
        90 => (
            style.origin_x + style.box_w - x_start - v,
            style.origin_y + u,
        ),
        180 => (
            style.origin_x + style.box_w - u,
            style.origin_y + style.box_h - v,
        ),
        270 => (
            style.origin_x + v,
            style.origin_y + style.box_h - x_start - u,
        ),
        _ => (glyph.x, glyph.y),
    }
}

/// 下划线几何：线段端点与线宽（pt，左上原点页面坐标）。
pub(crate) struct UnderlineSegment {
    /// 起点（页面绝对 pt）。
    pub from: (f32, f32),
    /// 终点（页面绝对 pt）。
    pub to: (f32, f32),
    /// 线宽（pt，源 `fontSize/10`）。
    pub width: f32,
}

/// 下划线距文本块顶部的额外高度系数（源 `spaceHeight = 字号×6/5`）。
const UNDERLINE_SPACE: f32 = 6.0 / 5.0;

/// 计算下划线端点与线宽（pt），复刻源 `calculateRotatedCoords` 的下划线分支。
///
/// 形参 `style`：组件样式与盒几何；
/// 形参 `line`：所在行；
/// 形参 `font_size`：字号（pt）；
/// 形参 `rotate`：归一后的旋转角。
pub(crate) fn underline_segment(
    style: &TextRunStyle,
    line: &TextLine,
    font_size: f32,
    rotate: i32,
) -> Option<UnderlineSegment> {
    if !font_size.is_finite() || font_size <= 0.0 {
        return None;
    }
    let line_width = font_size / 10.0;
    let space_height = font_size * UNDERLINE_SPACE;
    let x_start = line.x - style.origin_x;
    let y_start = line.y - style.origin_y;
    let segment = match rotate {
        0 => {
            let text_x = style.origin_x + x_start;
            let text_y = style.origin_y + y_start;
            let y = text_y + line_width / 2.0 + space_height;
            UnderlineSegment {
                from: (text_x, y),
                to: (text_x + line.width, y),
                width: line_width,
            }
        }
        90 => {
            let text_x = style.origin_x + style.box_w - x_start - font_size - y_start;
            let text_y = style.origin_y + x_start - font_size;
            let x = text_x - line_width / 2.0 - (space_height - font_size);
            let y = text_y + font_size;
            UnderlineSegment {
                from: (x, y),
                to: (x, y + line.width),
                width: line_width,
            }
        }
        180 => {
            let text_x = style.origin_x + style.box_w - x_start;
            let text_y = style.origin_y + style.box_h - y_start - 2.0 * font_size;
            let y = text_y - line_width / 2.0 + (2.0 * font_size - space_height);
            UnderlineSegment {
                from: (text_x, y),
                to: (text_x - line.width, y),
                width: line_width,
            }
        }
        270 => {
            let text_x = style.origin_x + y_start + font_size;
            let text_y = style.origin_y + style.box_h - 2.0 * x_start - font_size;
            let x = text_x + line_width / 2.0 + (space_height - font_size);
            let y = text_y + font_size;
            UnderlineSegment {
                from: (x, y),
                to: (x, y - line.width),
                width: line_width,
            }
        }
        _ => return None,
    };
    if !segment.from.0.is_finite()
        || !segment.from.1.is_finite()
        || !segment.to.0.is_finite()
        || !segment.to.1.is_finite()
    {
        return None;
    }
    Some(segment)
}

#[cfg(test)]
mod tests {
    use crate::fonts::FontId;

    use super::*;

    /// 构造测试用组件样式。
    fn style() -> TextRunStyle {
        TextRunStyle {
            bold: false,
            italic: false,
            underline: false,
            rotate: 0,
            origin_x: 10.0,
            origin_y: 20.0,
            box_w: 100.0,
            box_h: 30.0,
            char_space: None,
        }
    }

    /// 构造测试用行与字形（行内偏移 xStart=5、yStart=7、字形前缀 3、字号 12）。
    fn line_and_glyph() -> (TextLine, GlyphRun) {
        let line = TextLine {
            text: String::from("A"),
            x: 15.0,
            y: 27.0,
            width: 30.0,
            glyphs: Vec::new(),
        };
        let glyph = GlyphRun {
            face: FontId(0),
            glyph_id: 1,
            x: 18.0,
            y: 39.0,
            font_size: 12.0,
        };
        (line, glyph)
    }

    /// 旋转角归一。
    #[test]
    fn should_normalize_rotation_like_source() {
        assert_eq!(normalize_rotation(0), 0);
        assert_eq!(normalize_rotation(90), 90);
        assert_eq!(normalize_rotation(180), 180);
        assert_eq!(normalize_rotation(270), 270);
        assert_eq!(normalize_rotation(360), 0);
        assert_eq!(normalize_rotation(-90), 0);
        assert_eq!(normalize_rotation(450), 0);
        assert_eq!(normalize_rotation(45), 0);
    }

    /// 四种旋转的基线公式（与源 calculateRotatedCoords 推导值一致）。
    #[test]
    fn should_transform_baseline_for_quarter_turns() {
        let style = style();
        let (line, glyph) = line_and_glyph();
        assert_eq!(glyph_baseline(&style, &line, &glyph, 0), (18.0, 39.0));
        // 90：x = 10 + 100 - 5 - 19 = 86；y = 20 + (18 - 10) = 28。
        assert_eq!(glyph_baseline(&style, &line, &glyph, 90), (86.0, 28.0));
        // 180：x = 10 + 100 - 8 = 102；y = 20 + 30 - 19 = 31。
        assert_eq!(glyph_baseline(&style, &line, &glyph, 180), (102.0, 31.0));
        // 270：x = 10 + 19 = 29；y = 20 + 30 - 5 - 8 = 37。
        assert_eq!(glyph_baseline(&style, &line, &glyph, 270), (29.0, 37.0));
    }

    /// 下划线端点：0 度位于基线下 fontSize/10/2 + fontSize*6/5。
    #[test]
    fn should_place_underline_like_source() {
        let mut style = style();
        style.origin_x = 0.0;
        style.origin_y = 0.0;
        let line = TextLine {
            text: String::from("A"),
            x: 0.0,
            y: 0.0,
            width: 30.0,
            glyphs: Vec::new(),
        };
        let segment = underline_segment(&style, &line, 10.0, 0).expect("下划线");
        assert_eq!(segment.width, 1.0);
        assert_eq!(segment.from, (0.0, 0.5 + 12.0));
        assert_eq!(segment.to, (30.0, 12.5));
        let segment = underline_segment(&style, &line, 10.0, 90).expect("旋转下划线");
        // textX = 0 + 100 - 0 - 10 - 0 = 90；x = 90 - 0.5 - 2 = 87.5；y = 0 + 0 - 10 + 10 = 0。
        assert_eq!(segment.from, (87.5, 0.0));
        assert_eq!(segment.to, (87.5, 30.0));
    }
}
