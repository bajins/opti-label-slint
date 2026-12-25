//! 预处理分段、UTF-16 断行与逐字符字体回退。
//!
//! 断行游标按 UTF-16 码元推进，与 Java `String.substring` 的索引单位一致；当选宽子串
//! 切在代理对中间时，用 `String::from_utf16_lossy` 把孤立代理替换为 U+FFFD。
//!
//! 两种断行模式的宽度口径与源一致：
//! - 整段模式：`font.getStringWidth(substring) * fontSize / 1000`，字间距不参与；
//! - 逐字符模式：逐字符 `charW + charSpace` 累加（源 `calTextLengthByChar`），字间距参与。

use crate::fonts::{FontId, FontRegistry};

use super::LayoutSpaces;

/// 单个待绘制字符的排版结果。
#[derive(Debug, Clone, Copy)]
pub(crate) struct LayoutChar {
    /// 字符（孤立代理已替换为 U+FFFD）。
    pub(crate) ch: char,
    /// 选定的字体面。
    pub(crate) face: FontId,
    /// 字体 cmap 中的 glyph id；缺字时为 0。
    pub(crate) glyph_id: u16,
    /// 该字符的步进（pt，不含字间距）。
    pub(crate) advance: f32,
}

/// 断行后的一行。
pub(crate) struct WrappedLine {
    /// 行文本。
    pub(crate) text: String,
    /// 行宽（源 `lineW`）。
    pub(crate) width: f32,
    /// 逐字符信息。
    pub(crate) chars: Vec<LayoutChar>,
    /// 是否按逐字符回退模式绘制（影响 glyph 游标推进语义）。
    pub(crate) grouped: bool,
}

impl WrappedLine {
    /// 构造空段占位行。
    pub(crate) fn empty() -> Self {
        Self {
            text: String::new(),
            width: 0.0,
            chars: Vec::new(),
            grouped: false,
        }
    }
}

/// 按 Java `collectWrappedLinesByFont` 的游标规则切分一个非空段。
///
/// 对每个非末位码元 `i`，度量 `[start, i+2)` 的宽度，严格大于盒宽时在 `i+1` 断行；
/// 到达末位码元时把剩余部分作为最后一行。
///
/// 形参 `units`：段的 UTF-16 码元（必须非空）；
/// 形参 `box_w`：断行盒宽；
/// 形参 `measure`：UTF-16 码元切片的宽度函数。
pub(crate) fn wrap_segment_ranges(
    units: &[u16],
    box_w: f32,
    measure: impl Fn(&[u16]) -> f32,
) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    if units.is_empty() {
        return ranges;
    }
    let mut start = 0usize;
    let last = units.len() - 1;
    for index in 0..units.len() {
        if index == last {
            // 到达段末：剩余文本成为最后一行。
            ranges.push((start, units.len()));
        } else if measure(&units[start..index + 2]) > box_w {
            // 从段首游标累加至 i+2 超宽时，当前行截止到 i+1。
            ranges.push((start, index + 1));
            start = index + 1;
        }
    }
    ranges
}

/// 判断是否需要逐字符字体回退：主字体缺失或任一字符缺字。
///
/// 形参 `segments`：预处理后的文本段；
/// 形参 `fonts`：字体注册表；
/// 形参 `primary`：主字体标识。
///
/// 与源一致：源对每个完整分段调用 `getStringWidth`，任一字符缺字即切换整段为逐字符模式。
pub(crate) fn requires_fallback(
    segments: &[String],
    fonts: &FontRegistry,
    primary: Option<FontId>,
) -> bool {
    let Some(primary) = primary else {
        return true;
    };
    segments
        .iter()
        .any(|segment| segment.chars().any(|ch| fonts.glyph(primary, ch).is_none()))
}

/// 整段模式断行：所有字符使用主字体度量与绘制。
///
/// 形参 `segments`：预处理后的文本段；
/// 形参 `spaces`：排版空间与字间距；
/// 形参 `fonts`：字体注册表；
/// 形参 `primary`：已确认支持全部字符的主字体。
///
/// 返回行列表与「孤立代理替换字符缺字」标记。
pub(crate) fn wrap_primary(
    segments: &[String],
    spaces: &LayoutSpaces,
    fonts: &FontRegistry,
    primary: FontId,
) -> (Vec<WrappedLine>, bool) {
    let mut lines = Vec::new();
    let mut unresolved = false;
    for segment in segments {
        if segment.is_empty() {
            lines.push(WrappedLine::empty());
            continue;
        }
        let units: Vec<u16> = segment.encode_utf16().collect();
        let measure = |slice: &[u16]| {
            let text = String::from_utf16_lossy(slice);
            fonts.measure(primary, &text, spaces.font_size)
        };
        for (start, end) in wrap_segment_ranges(&units, spaces.box_w, measure) {
            let text = String::from_utf16_lossy(&units[start..end]);
            // 行宽按源重新度量整行，而不是复用断行判据中的累计值。
            let width = fonts.measure(primary, &text, spaces.font_size);
            let mut chars = Vec::with_capacity(text.len());
            for ch in text.chars() {
                let glyph = fonts.glyph(primary, ch);
                if glyph.is_none() {
                    // 仅当断行切在代理对中间时可能出现（U+FFFD 缺字）。
                    unresolved = true;
                }
                chars.push(LayoutChar {
                    ch,
                    face: primary,
                    glyph_id: glyph.unwrap_or(0),
                    advance: char_measure(fonts, primary, ch, spaces.font_size),
                });
            }
            lines.push(WrappedLine {
                text,
                width,
                chars,
                grouped: false,
            });
        }
    }
    (lines, unresolved)
}

/// 逐字符回退模式断行：每个字符按「主字体 + 可选字体」顺序匹配。
///
/// 形参 `segments`：预处理后的文本段；
/// 形参 `spaces`：排版空间与字间距；
/// 形参 `fonts`：字体注册表；
/// 形参 `primary`：主字体标识（可为 `None`）。
///
/// 返回行列表与「无任何字体可用」标记。
pub(crate) fn wrap_fallback(
    segments: &[String],
    spaces: &LayoutSpaces,
    fonts: &FontRegistry,
    primary: Option<FontId>,
) -> (Vec<WrappedLine>, bool) {
    let faces = fallback_faces(primary, fonts);
    let char_space = spaces.char_space.unwrap_or(0.0);
    let mut lines = Vec::new();
    let mut unresolved = false;
    for segment in segments {
        if segment.is_empty() {
            lines.push(WrappedLine::empty());
            continue;
        }
        let units: Vec<u16> = segment.encode_utf16().collect();
        let measure = |slice: &[u16]| {
            let text = String::from_utf16_lossy(slice);
            let mut total = 0.0f32;
            for ch in text.chars() {
                if let Some((face, _)) = match_face(fonts, &faces, ch) {
                    // 源 calTextLengthByChar：先加字符宽，再加一个字间距。
                    total += char_measure(fonts, face, ch, spaces.font_size);
                    total += char_space;
                }
            }
            total
        };
        for (start, end) in wrap_segment_ranges(&units, spaces.box_w, measure) {
            let text = String::from_utf16_lossy(&units[start..end]);
            let mut chars = Vec::with_capacity(text.len());
            let mut width = 0.0f32;
            for ch in text.chars() {
                match match_face(fonts, &faces, ch) {
                    Some((face, glyph_id)) => {
                        let advance = char_measure(fonts, face, ch, spaces.font_size);
                        width += advance;
                        width += char_space;
                        chars.push(LayoutChar {
                            ch,
                            face,
                            glyph_id,
                            advance,
                        });
                    }
                    None => {
                        unresolved = true;
                        // 无任何字体可用：源抛异常中止；这里保留主字体 glyph 0，
                        // 无主字体时跳过该字符（不产生 glyph run）。
                        if let Some(primary) = primary {
                            chars.push(LayoutChar {
                                ch,
                                face: primary,
                                glyph_id: 0,
                                advance: 0.0,
                            });
                        }
                    }
                }
            }
            lines.push(WrappedLine {
                text,
                width,
                chars,
                grouped: true,
            });
        }
    }
    (lines, unresolved)
}

/// 构造逐字符回退的字体尝试顺序：主字体在前，随后按配置顺序的可选字体。
///
/// 形参 `primary`：主字体标识；
/// 形参 `fonts`：字体注册表。
pub(crate) fn fallback_faces(primary: Option<FontId>, fonts: &FontRegistry) -> Vec<FontId> {
    let mut faces = Vec::with_capacity(1 + fonts.optional_ids().len());
    if let Some(primary) = primary {
        faces.push(primary);
    }
    for id in fonts.optional_ids() {
        if !faces.contains(id) {
            faces.push(*id);
        }
    }
    faces
}

/// 按尝试顺序返回首个支持该字符的字体面与 glyph id。
///
/// 形参 `fonts`：字体注册表；
/// 形参 `faces`：字体尝试顺序；
/// 形参 `ch`：待匹配字符。
fn match_face(fonts: &FontRegistry, faces: &[FontId], ch: char) -> Option<(FontId, u16)> {
    faces
        .iter()
        .find_map(|face| fonts.glyph(*face, ch).map(|glyph_id| (*face, glyph_id)))
}

/// 计算单字符步进（pt，不含字间距）。
///
/// 形参 `fonts`：字体注册表；
/// 形参 `face`：字符使用的字体面；
/// 形参 `ch`：待度量字符；
/// 形参 `font_size`：字号（pt）。
fn char_measure(fonts: &FontRegistry, face: FontId, ch: char, font_size: f32) -> f32 {
    let mut buffer = [0u8; 4];
    fonts.measure(face, ch.encode_utf8(&mut buffer), font_size)
}
