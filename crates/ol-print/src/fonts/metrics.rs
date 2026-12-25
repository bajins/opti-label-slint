//! 字体面加载、glyph 映射与 hmtx 度量。
//!
//! 加载时把字体文件字节（`Arc<Vec<u8>>` 共享）、cmap 字形映射与 hmtx 步进表一次性提取：
//! 字形映射按字符预解析，避免每次度量重复解析字体；度量本身不缓存，每次线性求和。
//! 宽度口径对齐 Java：`Math.round(advance * 1000f / unitsPerEm)` 取整到 1/1000 em 后求和。

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ol_core::error::AppError;
use ttf_parser::name::Name;
use ttf_parser::{Face, FaceParsingError, GlyphId, RawFace};

use super::FontId;

/// 名称表语言：Windows 简体中文 LCID。
const LANG_SIMPLIFIED_CHINESE: u16 = 0x0804;
/// 名称表语言：Windows 英文（美国）LCID。
const LANG_ENGLISH_US: u16 = 0x0409;
/// 名称表 ID：字体全名。
const NAME_ID_FULL: u16 = 4;
/// 名称表 ID：字体家族名。
const NAME_ID_FAMILY: u16 = 1;
/// 每 em 的 PDF 宽度单位。
const PDF_UNITS_PER_EM: f32 = 1000.0;

/// 单个字体面（TTF 文件或 TTC 的某一 face）及其度量数据。
pub struct FontFace {
    /// 字体标识。
    pub id: FontId,
    /// 显示名（名称表优先简体中文，其次英文，再全名/家族名；均无时用文件名去后缀）。
    pub display_name: String,
    /// 字体文件路径。
    pub path: PathBuf,
    /// TTC 字体面索引；普通 TTF 为 0。
    pub face_index: u32,
    /// `head` 表 unitsPerEm。
    pub units_per_em: u16,
    /// `hhea` 表 ascender（字体单位）。
    pub ascender: i16,
    /// `hhea` 表 descender（字体单位，通常为负）。
    pub descender: i16,
    /// `hhea` 表 lineGap（字体单位）。
    pub line_gap: i16,
    /// 字体文件原始字节，供光栅/PDF 后端共享加载。
    data: Arc<Vec<u8>>,
    /// 字符 → glyph id（加载时由 cmap 预解析）。
    glyphs: HashMap<char, u16>,
    /// hmtx 水平步进，按 glyph id 索引（字体单位）。
    advances: Vec<u16>,
    /// 名称表别名（简体中文全名/家族名、英文全名/家族名、任意语言全名/家族名）。
    aliases: Vec<String>,
}

impl FontFace {
    /// 从字体文件加载一个字体面。
    ///
    /// 形参 `id`：调用方分配的字体标识；`path`：字体文件路径；
    /// `face_index`：TTC 字体面索引（普通 TTF 传 0）。
    ///
    /// 读取失败、格式损坏、face 索引越界或 `unitsPerEm` 为 0 时返回 [`AppError`]。
    pub fn load(id: FontId, path: &Path, face_index: u32) -> Result<Self, AppError> {
        let data = fs::read(path).map_err(|error| {
            AppError::internal(format!("读取字体失败: {}: {error}", path.display()))
        })?;
        Self::from_shared(id, path, face_index, Arc::new(data))
    }

    /// 从已读取的共享字节构造字体面（目录扫描复用同一份字节）。
    ///
    /// 形参 `id`：调用方分配的字体标识；`path`：字体文件路径（仅用于诊断与展示）；
    /// `face_index`：TTC 字体面索引；`data`：完整字体文件字节。
    pub(crate) fn from_shared(
        id: FontId,
        path: &Path,
        face_index: u32,
        data: Arc<Vec<u8>>,
    ) -> Result<Self, AppError> {
        let face = Face::parse(&data, face_index).map_err(|error| {
            AppError::internal(format!(
                "解析字体失败: {} (face {face_index}): {error}",
                path.display()
            ))
        })?;
        // ttf-parser 对缺失表较宽容；再校验表目录全部落在文件范围内，截断文件必须拒绝。
        validate_table_bounds(&data, face_index).map_err(|error| {
            AppError::internal(format!(
                "字体文件不完整: {} (face {face_index}): {error}",
                path.display()
            ))
        })?;
        let units_per_em = face.units_per_em();
        if units_per_em == 0 {
            return Err(AppError::internal(format!(
                "字体 unitsPerEm 为 0: {}",
                path.display()
            )));
        }
        let aliases = collect_name_aliases(&face);
        let display_name = aliases
            .first()
            .cloned()
            .unwrap_or_else(|| file_stem_name(path));
        let glyphs = collect_glyphs(&face);
        let advances = collect_advances(&face);
        Ok(Self {
            id,
            display_name,
            path: path.to_path_buf(),
            face_index,
            units_per_em,
            ascender: face.ascender(),
            descender: face.descender(),
            line_gap: face.line_gap(),
            data,
            glyphs,
            advances,
            aliases,
        })
    }

    /// 构造无效标识使用的空字体：无字形、无步进、度量恒为 0。
    pub(crate) fn empty() -> Self {
        Self {
            id: FontId(u32::MAX),
            display_name: String::new(),
            path: PathBuf::new(),
            face_index: 0,
            units_per_em: 1000,
            ascender: 0,
            descender: 0,
            line_gap: 0,
            data: Arc::new(Vec::new()),
            glyphs: HashMap::new(),
            advances: Vec::new(),
            aliases: Vec::new(),
        }
    }

    /// 返回字符的 glyph id；字体缺字返回 `None`。
    ///
    /// 形参 `c`：待查询字符。
    pub fn glyph(&self, c: char) -> Option<u16> {
        self.glyphs.get(&c).copied()
    }

    /// 返回字符的 hmtx 水平步进（字体单位）；缺字返回 `None`。
    ///
    /// 形参 `c`：待查询字符。
    pub fn advance(&self, c: char) -> Option<u32> {
        let glyph = self.glyph(c)?;
        self.advances
            .get(usize::from(glyph))
            .map(|advance| u32::from(*advance))
    }

    /// 计算文本宽度（单位 pt）。
    ///
    /// 等价于 Java `getStringWidth(text) * font_size / 1000`：逐字符取
    /// `Math.round(advance * 1000f / unitsPerEm)` 后求和，再乘字号除 1000；缺字按 0 宽跳过。
    ///
    /// 形参 `text`：待测文本；`font_size`：字号（pt）。
    pub fn measure(&self, text: &str, font_size: f32) -> f32 {
        let scale = PDF_UNITS_PER_EM / f32::from(self.units_per_em);
        let mut total = 0.0f32;
        for c in text.chars() {
            let Some(glyph) = self.glyphs.get(&c) else {
                continue;
            };
            let Some(advance) = self.advances.get(usize::from(*glyph)) else {
                continue;
            };
            // Java Math.round(float) 为 floor(x + 0.5)，步进非负时与 f32::round 等价。
            total += (f32::from(*advance) * scale).round();
        }
        total * font_size / PDF_UNITS_PER_EM
    }

    /// 返回字体文件原始字节。
    pub fn data(&self) -> &[u8] {
        self.data.as_slice()
    }

    /// 返回与注册表共享的字体字节句柄（供排版结果携带给绘制后端，避免复制字体数据）。
    pub fn data_arc(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.data)
    }

    /// 返回名称表别名（显示名集合），供系统字体回退注册所有可用名称。
    pub(crate) fn name_aliases(&self) -> &[String] {
        &self.aliases
    }
}

/// 判断文件名是否为 TTF（忽略大小写，按 ASCII 字节比较）。
///
/// 形参 `file_name`：字体文件名。
pub(crate) fn is_ttf_file_name(file_name: &str) -> bool {
    let bytes = file_name.as_bytes();
    bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".ttf")
}

/// 去掉 TTF 文件名末尾后缀；调用前须确认 [`is_ttf_file_name`] 为真。
///
/// 形参 `file_name`：字体文件名。
pub(crate) fn ttf_stem(file_name: &str) -> &str {
    file_name
        .get(..file_name.len().saturating_sub(4))
        .unwrap_or(file_name)
}

/// 校验 sfnt 表目录中每个非空表都完整落在文件字节范围内。
///
/// ttf-parser 的 `Face::parse` 只要求 head/hhea/maxp，文件被截断时其余表会被当作缺失而
/// 静默接受；这里按表目录的 offset+length 显式检查，保证截断字体在加载阶段即被拒绝。
///
/// 形参 `data`：字体文件字节；`face_index`：TTC 字体面索引（普通 TTF 传 0）。
fn validate_table_bounds(data: &[u8], face_index: u32) -> Result<(), FaceParsingError> {
    let raw_face = RawFace::parse(data, face_index)?;
    let file_len = data.len() as u64;
    for record in raw_face.table_records {
        let start = u64::from(record.offset);
        let length = u64::from(record.length);
        if length > 0 && start.saturating_add(length) > file_len {
            return Err(FaceParsingError::MalformedFont);
        }
    }
    Ok(())
}

/// 取文件名去后缀作为显示名兜底（名称表没有任何可用名称时使用）。
///
/// 形参 `path`：字体文件路径。
fn file_stem_name(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 提取名称表别名：简体中文全名→简体中文家族名→英文全名→英文家族名→任意语言全名→家族名。
///
/// 形参 `face`：已解析的字体面。
fn collect_name_aliases(face: &Face<'_>) -> Vec<String> {
    let mut aliases = Vec::new();
    for language_id in [LANG_SIMPLIFIED_CHINESE, LANG_ENGLISH_US] {
        for name_id in [NAME_ID_FULL, NAME_ID_FAMILY] {
            if let Some(name) = localized_name(face, name_id, language_id) {
                push_unique(&mut aliases, name);
            }
        }
    }
    for name_id in [NAME_ID_FULL, NAME_ID_FAMILY] {
        let name = face
            .names()
            .into_iter()
            .filter(|name| name.name_id == name_id)
            .find_map(non_empty_name);
        if let Some(name) = name {
            push_unique(&mut aliases, name);
        }
    }
    aliases
}

/// 查找指定名称 ID 与语言 ID 的首个非空名称。
///
/// 形参 `face`：已解析的字体面；`name_id`：名称表记录 ID；`language_id`：语言 LCID。
fn localized_name(face: &Face<'_>, name_id: u16, language_id: u16) -> Option<String> {
    face.names()
        .into_iter()
        .filter(|name| name.name_id == name_id && name.language_id == language_id)
        .find_map(non_empty_name)
}

/// 把可解码且非空的名称记录转为字符串。
///
/// 形参 `name`：名称表记录。
fn non_empty_name(name: Name<'_>) -> Option<String> {
    name.to_string().filter(|text| !text.is_empty())
}

/// 按顺序去重后追加别名。
///
/// 形参 `aliases`：别名集合；`name`：待追加名称。
fn push_unique(aliases: &mut Vec<String>, name: String) {
    if !aliases.contains(&name) {
        aliases.push(name);
    }
}

/// 提取 cmap 中全部 Unicode 字符到 glyph id 的映射。
///
/// 形参 `face`：已解析的字体面。
fn collect_glyphs(face: &Face<'_>) -> HashMap<char, u16> {
    let mut codepoints = BTreeSet::new();
    if let Some(cmap) = face.tables().cmap {
        for subtable in cmap.subtables {
            if subtable.is_unicode() {
                subtable.codepoints(|codepoint| {
                    if let Some(c) = char::from_u32(codepoint) {
                        codepoints.insert(c);
                    }
                });
            }
        }
    }
    let mut glyphs = HashMap::with_capacity(codepoints.len());
    for c in codepoints {
        if let Some(glyph) = face.glyph_index(c) {
            // glyph 0 表示缺字；与 PDFBox 缺字抛异常的口径对齐，排版层据此做字体回退。
            if glyph.0 == 0 {
                continue;
            }
            glyphs.insert(c, glyph.0);
        }
    }
    glyphs
}

/// 提取按 glyph id 索引的 hmtx 水平步进；缺失项填 0。
///
/// 形参 `face`：已解析的字体面。
fn collect_advances(face: &Face<'_>) -> Vec<u16> {
    let mut advances = vec![0u16; usize::from(face.number_of_glyphs())];
    for (glyph, slot) in advances.iter_mut().enumerate() {
        // glyph id 来自 maxp 数量上限（u16），可安全回退转换。
        let glyph_id = GlyphId(glyph as u16);
        if let Some(advance) = face.glyph_hor_advance(glyph_id) {
            *slot = advance;
        }
    }
    advances
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::fonts::test_support::{TempDir, windows_font};

    use super::*;

    #[test]
    fn should_load_font_and_compute_hmtx_widths() {
        let Some(arial) = windows_font("arial.ttf") else {
            eprintln!(
                "SKIP should_load_font_and_compute_hmtx_widths: 缺少 C:\\Windows\\Fonts\\arial.ttf"
            );
            return;
        };
        let face = FontFace::load(FontId(0), &arial, 0).expect("加载 Arial");

        assert_eq!(face.id, FontId(0));
        assert_eq!(face.path, arial);
        assert_eq!(face.face_index, 0);
        assert!((16..=16384).contains(&face.units_per_em));
        assert!(face.ascender > 0);
        assert_eq!(
            face.data().len(),
            fs::metadata(&arial).expect("字体元数据").len() as usize
        );
        assert!(face.glyph('H').is_some());
        assert!(face.advance('H').is_some());
        assert_eq!(face.glyph('\u{10FFFD}'), None);
        assert_eq!(face.advance('\u{10FFFD}'), None);
        assert_eq!(face.measure("", 10.0), 0.0);
        assert_eq!(face.measure("\u{10FFFD}", 10.0), 0.0);

        // 实现须与 hmtx 原始步进及 Java 的 1/1000 em 取整保持一致。
        let scale = PDF_UNITS_PER_EM / f32::from(face.units_per_em);
        let mut expected = 0.0f32;
        for c in "Hello".chars() {
            let advance = face.advance(c).expect("Hello 字符应有步进");
            expected += (advance as f32 * scale).round();
        }
        assert_eq!(face.measure("Hello", 10.0), expected * 10.0 / 1000.0);
        assert_eq!(face.measure("Hello", 12.5), expected * 12.5 / 1000.0);
    }

    #[test]
    fn should_handle_ttc_face_zero_and_reject_invalid_index() {
        let Some(simsun) = windows_font("simsun.ttc") else {
            eprintln!(
                "SKIP should_handle_ttc_face_zero_and_reject_invalid_index: 缺少 C:\\Windows\\Fonts\\simsun.ttc"
            );
            return;
        };
        let face = FontFace::load(FontId(0), &simsun, 0).expect("加载宋体 face 0");

        assert_eq!(face.face_index, 0);
        assert!(face.units_per_em > 0);
        assert!(face.glyph('中').is_some());
        assert!(face.measure("宋体测试", 10.0) > 0.0);
        assert!(FontFace::load(FontId(1), &simsun, 99).is_err());
    }

    #[test]
    fn should_reject_truncated_font() {
        let Some(arial) = windows_font("arial.ttf") else {
            eprintln!("SKIP should_reject_truncated_font: 缺少 C:\\Windows\\Fonts\\arial.ttf");
            return;
        };
        let bytes = fs::read(&arial).expect("读取 Arial");
        let dir = TempDir::new("truncated");
        let truncated = dir.path().join("truncated.ttf");
        fs::write(&truncated, &bytes[..bytes.len() / 2]).expect("写入截断字体");
        let empty = dir.path().join("empty.ttf");
        fs::write(&empty, b"").expect("写入空文件");

        assert!(FontFace::load(FontId(0), &truncated, 0).is_err());
        assert!(FontFace::load(FontId(1), &empty, 0).is_err());
        assert!(FontFace::load(FontId(2), &dir.path().join("missing.ttf"), 0).is_err());
    }
}
