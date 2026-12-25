//! 行对齐与逐字符 glyph run 生成。
//!
//! 坐标算术中源使用 `BigDecimalUtil` 的部分（对齐偏移、垂直偏移、基线）走
//! [`ol_core::javacompat::floatdec`]；逐 glyph 的前进量为自建绘制游标，按二进制浮点累加，
//! 与源「PDF 阅读器按 glyph 宽度推进」的语义一致。

use ol_core::javacompat::floatdec;

use crate::fonts::FontRegistry;

use super::wrap::WrappedLine;
use super::{GlyphRun, LayoutSpaces, TextAlign, TextVAlign};

/// 按 `calculateXStartByAlign` 计算行起点。
///
/// 形参 `align`：水平对齐；
/// 形参 `box_w`：断行盒宽（旋转 90/270 时已互换）；
/// 形参 `line_w`：行宽。
pub(crate) fn align_x(align: TextAlign, box_w: f32, line_w: f32) -> f32 {
    match align {
        // 左对齐（及未知对齐的归一值）从 0 开始。
        TextAlign::Left => 0.0,
        TextAlign::Center => half(floatdec::sub(box_w, line_w)),
        TextAlign::Right => floatdec::sub(box_w, line_w),
    }
}

/// 按 `calculateYOffsetByVAlign` 计算文本块垂直偏移。
///
/// 形参 `valign`：垂直对齐；
/// 形参 `box_h`：断行盒高（旋转 90/270 时已互换）；
/// 形参 `total_height`：文本块总高；剩余空间不大于 0 时偏移为 0。
pub(crate) fn v_offset(valign: TextVAlign, box_h: f32, total_height: f32) -> f32 {
    // 文本总高超过盒高时不偏移，保持既有的 top 截断行为。
    let free = floatdec::sub(box_h, total_height);
    if free <= 0.0 {
        return 0.0;
    }
    match valign {
        TextVAlign::Top => 0.0,
        TextVAlign::Center => half(free),
        TextVAlign::Bottom => free,
    }
}

/// 按源 `BigDecimalUtil.div(value, 2)` 语义折半。
///
/// 形参 `value`：待折半的浮点值。
fn half(value: f32) -> f32 {
    match floatdec::div(value, 2.0, floatdec::DEFAULT_DIV_SCALE) {
        Ok(quotient) => quotient,
        // 除数为常量 2，不可能触发除零；保留原生折半作为防御性兜底。
        Err(_) => value / 2.0,
    }
}

/// 生成一行的 glyph run。
///
/// 形参 `line`：断行结果；
/// 形参 `x`：行起点 X；
/// 形参 `y`：行顶 Y；
/// 形参 `spaces`：字号与字间距；
/// 形参 `fonts`：字体注册表（逐字符回退模式需要按整组宽度推进分组游标）。
pub(crate) fn line_glyphs(
    line: &WrappedLine,
    x: f32,
    y: f32,
    spaces: &LayoutSpaces,
    fonts: &FontRegistry,
) -> Vec<GlyphRun> {
    // 源代码的文本矩阵 Y 为行顶 + 字号（再换算为 PDF 左下原点）。
    let baseline = floatdec::add(y, spaces.font_size);
    let mut glyphs = Vec::with_capacity(line.chars.len());
    if line.grouped {
        grouped_glyphs(line, x, baseline, spaces, fonts, &mut glyphs);
    } else {
        let mut pen = x;
        for layout_char in &line.chars {
            glyphs.push(GlyphRun {
                face: layout_char.face,
                glyph_id: layout_char.glyph_id,
                x: pen,
                y: baseline,
                font_size: spaces.font_size,
            });
            pen += layout_char.advance;
            if let Some(char_space) = spaces.char_space {
                pen += char_space;
            }
        }
    }
    glyphs
}

/// 逐字符回退模式的分组绘制游标。
///
/// 与源 `writeTextAndLineToPdfForSingleChar` 一致：连续同字体字符合并为一组，组内字形
/// 按「字宽 + 字间距」前进（由 PDF 字符间距产生），组间游标只推进「组宽 + 一次字间距」。
///
/// 形参 `line`：断行结果；
/// 形参 `x`：行起点 X；
/// 形参 `baseline`：基线 Y；
/// 形参 `spaces`：字号与字间距；
/// 形参 `fonts`：字体注册表；
/// 形参 `glyphs`：输出 glyph run 列表。
fn grouped_glyphs(
    line: &WrappedLine,
    x: f32,
    baseline: f32,
    spaces: &LayoutSpaces,
    fonts: &FontRegistry,
    glyphs: &mut Vec<GlyphRun>,
) {
    let mut group_start = x;
    let mut index = 0usize;
    while index < line.chars.len() {
        let face = line.chars[index].face;
        let mut end = index + 1;
        while end < line.chars.len() && line.chars[end].face == face {
            end += 1;
        }
        let mut group_text = String::with_capacity(end - index);
        for layout_char in &line.chars[index..end] {
            group_text.push(layout_char.ch);
        }
        // 源组宽：font.getStringWidth(组文本) * 字号 / 1000。
        let group_width = fonts.measure(face, &group_text, spaces.font_size);
        let mut pen = group_start;
        for layout_char in &line.chars[index..end] {
            glyphs.push(GlyphRun {
                face: layout_char.face,
                glyph_id: layout_char.glyph_id,
                x: pen,
                y: baseline,
                font_size: spaces.font_size,
            });
            pen += layout_char.advance;
            if let Some(char_space) = spaces.char_space {
                pen += char_space;
            }
        }
        group_start += group_width;
        if let Some(char_space) = spaces.char_space {
            group_start += char_space;
        }
        index = end;
    }
}
