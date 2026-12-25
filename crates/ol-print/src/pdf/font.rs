//! PDF 字体缓存：注册表字体面 → printpdf 嵌入字体，缺失时回退内置 Courier。
//!
//! 同一文档内按 [`FontId`] 复用字体资源：首次使用时解析字体字节并把资源写入文档，
//! 后续绘制项只取回资源名与 glyph 宽度。资源名由字体展示名净化后加序号构成（稳定、
//! 可读），既避免 printpdf 默认的随机资源名让结构摘要不确定，也便于回读定位字体。
//!
//! glyph 前进量按 printpdf 写入 PDF `/W` 的口径计算：字体单位宽度乘 1000 除
//! `unitsPerEm` 后向零截断。布局阶段用的是 Java 的逐字符四舍五入宽度，两者可能相差
//! 1/1000 em；draw 侧按差值给出 TJ offset，保证字形落点与 plan 完全一致。

use std::collections::{BTreeMap, HashMap};

use printpdf::font::PdfFont;
use printpdf::{BuiltinFont, FontId as PdfFontResId, ParsedFont, PdfDocument, PdfFontHandle};
use tracing::warn;

use crate::fonts::{FontId, FontRegistry};

/// 嵌入字体的 PDF `/W` 计算数据。
pub(crate) struct FontWidths {
    /// glyph id → hmtx 步进（字体单位）。
    glyph_widths: BTreeMap<u16, u16>,
    /// 每 em 字体单位。
    units_per_em: u16,
}

impl FontWidths {
    /// 返回 glyph 在给定字号下的前进量（pt），口径与 printpdf 的 `/W` 一致。
    ///
    /// 形参 `glyph_id`：字体 cmap 内的 glyph id；
    /// 形参 `font_size`：字号（pt）。
    pub(crate) fn advance_pt(&self, glyph_id: u16, font_size: f32) -> f32 {
        // printpdf 缺省宽度 1000（`/DW`），与实际写出一致。
        let width = self.glyph_widths.get(&glyph_id).copied().unwrap_or(1000);
        let per_em = f32::from(self.units_per_em);
        if per_em <= 0.0 {
            return 0.0;
        }
        // 与 printpdf 的 `(w as f32 * 1000.0 / units_per_em) as i64` 同口径（向零截断）。
        let width_1000 = (f32::from(width) * 1000.0 / per_em) as i64;
        width_1000 as f32 * font_size / 1000.0
    }
}

/// 单个注册表字体的 PDF 资源与宽度数据。
pub(crate) struct CachedFont {
    /// 内容流 `Tf` 使用的字体句柄。
    pub(crate) handle: PdfFontHandle,
    /// 嵌入字体的宽度数据；内置 Courier 回退为 `None`（标准宽度 600）。
    pub(crate) widths: Option<FontWidths>,
}

impl CachedFont {
    /// 返回字形前进量（pt）：嵌入字体按 `/W` 口径，内置 Courier 固定 600/1000 em。
    ///
    /// 形参 `glyph_id`：glyph id；
    /// 形参 `font_size`：字号（pt）。
    pub(crate) fn advance_pt(&self, glyph_id: u16, font_size: f32) -> f32 {
        match &self.widths {
            Some(widths) => widths.advance_pt(glyph_id, font_size),
            None => 600.0 * font_size / 1000.0,
        }
    }
}

/// 字体缓存：注册表字体标识 → PDF 资源（同一文档内复用）。
pub(crate) struct FontCache {
    /// 已解析字体。
    entries: HashMap<FontId, CachedFont>,
    /// 理论不可达的兜底（插入后立即命中，仅用于消除 `unwrap`）。
    fallback: CachedFont,
    /// 下一个稳定资源名序号。
    next_index: usize,
}

impl FontCache {
    /// 构造空缓存。
    pub(crate) fn new() -> Self {
        Self {
            entries: HashMap::new(),
            fallback: CachedFont {
                handle: PdfFontHandle::Builtin(BuiltinFont::Courier),
                widths: None,
            },
            next_index: 0,
        }
    }

    /// 取得（必要时创建）字形使用的 PDF 字体资源。
    ///
    /// 字体字节为空或解析失败时，回退内置 Courier 并告警一次；同一 [`FontId`] 的后续
    /// 绘制项复用该回退，不重复告警。
    ///
    /// 形参 `doc`：目标文档（解析成功时注册字体资源）；
    /// 形参 `fonts`：字体注册表（提供字体字节、TTC 面索引与展示名）；
    /// 形参 `id`：注册表字体标识（可来自排版结果的 glyph run）。
    pub(crate) fn resolve(
        &mut self,
        doc: &mut PdfDocument,
        fonts: &FontRegistry,
        id: FontId,
    ) -> &CachedFont {
        if !self.entries.contains_key(&id) {
            let cached = self.load(doc, fonts, id);
            self.entries.insert(id, cached);
        }
        match self.entries.get(&id) {
            Some(cached) => cached,
            None => &self.fallback,
        }
    }

    /// 解析字体并注册到文档；失败回退 Courier。
    ///
    /// 形参 `doc`：目标文档；`fonts`：字体注册表；`id`：注册表字体标识。
    fn load(&mut self, doc: &mut PdfDocument, fonts: &FontRegistry, id: FontId) -> CachedFont {
        let face = fonts.face(id);
        let mut parse_warnings = Vec::new();
        let parsed = if face.data().is_empty() {
            None
        } else {
            ParsedFont::from_bytes(
                face.data(),
                usize::try_from(face.face_index).unwrap_or(usize::MAX),
                &mut parse_warnings,
            )
        };
        let Some(parsed) = parsed else {
            warn!(
                "字体不可嵌入，回退内置 Courier：FontId={:?} 路径={} face={}",
                id,
                face.path.display(),
                face.face_index
            );
            return CachedFont {
                handle: PdfFontHandle::Builtin(BuiltinFont::Courier),
                widths: None,
            };
        };
        if !parse_warnings.is_empty() {
            warn!(
                "字体解析告警 {} 条：FontId={:?} 路径={}",
                parse_warnings.len(),
                id,
                face.path.display()
            );
        }
        let widths = FontWidths {
            glyph_widths: parsed.glyph_widths.clone(),
            units_per_em: parsed.units_per_em,
        };
        let index = self.next_index;
        self.next_index += 1;
        let resource = PdfFontResId(stable_font_name(&face.display_name, index));
        doc.resources
            .fonts
            .map
            .insert(resource.clone(), PdfFont::new(parsed));
        CachedFont {
            handle: PdfFontHandle::External(resource),
            widths: Some(widths),
        }
    }
}

/// 生成稳定的 PDF 字体资源名。
///
/// 保留 ASCII 字母、数字、`-`、`_`，其余字符替换为 `_`（PDF 名称分隔符与空白不能
/// 直接出现）；展示名为空时用 `Font`。序号保证同名字体（如两个目录下的同名文件）
/// 不会互相覆盖，且资源名在两次生成间稳定。
///
/// 形参 `display_name`：注册表字体展示名；
/// 形参 `index`：本次生成中的字体注册顺序。
fn stable_font_name(display_name: &str, index: usize) -> String {
    let mut stem = String::with_capacity(display_name.len());
    for ch in display_name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            stem.push(ch);
        } else {
            stem.push('_');
        }
    }
    if stem.is_empty() {
        stem.push_str("Font");
    }
    format!("{stem}-{index}")
}

#[cfg(test)]
mod tests {
    use super::stable_font_name;

    /// 资源名只含 PDF 名称安全字符并带稳定序号。
    #[test]
    fn should_build_stable_pdf_font_names() {
        assert_eq!(stable_font_name("Arial", 0), "Arial-0");
        assert_eq!(stable_font_name("SimSun", 2), "SimSun-2");
        assert_eq!(stable_font_name("宋体", 1), "__-1");
        assert_eq!(stable_font_name("My Font", 3), "My_Font-3");
        assert_eq!(stable_font_name("", 0), "Font-0");
    }
}
