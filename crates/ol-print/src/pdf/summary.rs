//! PDF 文档结构摘要：页数、页面尺寸、旋转、操作数、图像、字体与文本 run。
//!
//! 摘要只包含结构信息，不含时间戳、文档 ID 或随机的资源标识；对同一渲染计划与字体
//! 两次生成的摘要逐值一致，用作结构 Golden 的断言对象（PDF 字节本身受文档 ID 影响
//! 不逐字节稳定）。
//!
//! 读取分两路：printpdf `PdfDocument::parse` 回读页面尺寸与内容流对象（操作数、字体
//! 句柄、文本 run），lopdf 直接读页面字典补充 printpdf 模型不承载的信息（`/Rotate`、
//! 图像 XObject 计数）。字体名取内容流 `Tf` 的句柄：内置字体用标准 PDF 名，嵌入字体
//! 用渲染时写入的稳定资源名。

use lopdf::{Dictionary, Document, Object, ObjectId};
use ol_core::error::AppError;
use printpdf::{BuiltinFont, Op, PdfDocument, PdfFontHandle, PdfParseOptions};
use tracing::debug;

/// PDF 文档结构摘要。
#[derive(Debug, Clone, PartialEq)]
pub struct PdfSummary {
    /// 页数。
    pub pages: usize,
    /// 每页媒体框宽高（pt，按页序）。
    pub page_sizes: Vec<(f32, f32)>,
    /// 每页 `/Rotate` 角度（按页序，缺省 0）。
    pub rotation: Vec<i32>,
    /// 每页内容流操作数（printpdf 回读的对象数）。
    pub ops: Vec<usize>,
    /// 图像 XObject 数（文档级，按对象号去重）。
    pub images: usize,
    /// 字体名（按首次使用顺序去重；内置字体为标准 PDF 名）。
    pub fonts: Vec<String>,
    /// 文本 run 数（每个 `ShowText` 操作计一次）。
    pub text_runs: usize,
}

/// 回读 PDF 字节生成结构摘要。
///
/// 形参 `bytes`：PDF 文件字节。
pub fn summarize(bytes: &[u8]) -> Result<PdfSummary, AppError> {
    let mut warnings = Vec::new();
    let parsed = PdfDocument::parse(bytes, &PdfParseOptions::default(), &mut warnings)
        .map_err(|error| AppError::internal(format!("PDF 解析失败: {error}")))?;
    if !warnings.is_empty() {
        debug!(count = warnings.len(), "PDF 回读告警");
    }
    let loaded = Document::load_mem(bytes)
        .map_err(|error| AppError::internal(format!("PDF 结构读取失败: {error}")))?;
    let lopdf_pages = loaded.get_pages();
    let mut rotation = Vec::with_capacity(parsed.pages.len());
    // 页面资源字典可能共享同一份文档级 XObject 字典；按对象号去重得到文档图像数。
    let mut image_ids: Vec<ObjectId> = Vec::new();
    for index in 0..parsed.pages.len() {
        let number = u32::try_from(index + 1).unwrap_or(u32::MAX);
        let Some(id) = lopdf_pages.get(&number) else {
            rotation.push(0);
            continue;
        };
        let Ok(dictionary) = loaded.get_object(*id).and_then(|object| object.as_dict()) else {
            rotation.push(0);
            continue;
        };
        rotation.push(read_rotation(dictionary));
        collect_image_ids(&loaded, dictionary, &mut image_ids);
    }
    let mut ops = Vec::with_capacity(parsed.pages.len());
    let mut fonts: Vec<String> = Vec::new();
    let mut text_runs = 0usize;
    for page in &parsed.pages {
        ops.push(page.ops.len());
        for op in &page.ops {
            match op {
                Op::ShowText { .. } => text_runs += 1,
                Op::SetFont { font, .. } => {
                    let name = font_display_name(font);
                    if !fonts.contains(&name) {
                        fonts.push(name);
                    }
                }
                _ => {}
            }
        }
    }
    let page_sizes = parsed
        .pages
        .iter()
        .map(|page| (page.media_box.width.0, page.media_box.height.0))
        .collect();
    Ok(PdfSummary {
        pages: parsed.page_count(),
        page_sizes,
        rotation,
        ops,
        images: image_ids.len(),
        fonts,
        text_runs,
    })
}

/// 读取页面 `/Rotate`：缺省或非数值按 0。
///
/// 形参 `dictionary`：页面字典。
fn read_rotation(dictionary: &Dictionary) -> i32 {
    match dictionary.get(b"Rotate") {
        Ok(Object::Integer(value)) => i32::try_from(*value).unwrap_or(0),
        Ok(Object::Real(value)) => i32::try_from(*value as i64).unwrap_or(0),
        _ => 0,
    }
}

/// 收集页面资源中的图像 XObject 对象号（跨页去重）。
///
/// 形参 `doc`：lopdf 文档；`page`：页面字典；`image_ids`：输出对象号集合。
fn collect_image_ids(doc: &Document, page: &Dictionary, image_ids: &mut Vec<ObjectId>) {
    let Ok(resources) = page
        .get(b"Resources")
        .and_then(|object| doc.dereference(object).map(|(_, object)| object))
    else {
        return;
    };
    let Ok(resources) = resources.as_dict() else {
        return;
    };
    let Ok(xobjects) = resources
        .get(b"XObject")
        .and_then(|object| doc.dereference(object).map(|(_, object)| object))
    else {
        return;
    };
    let Ok(xobjects) = xobjects.as_dict() else {
        return;
    };
    for (_, value) in xobjects.iter() {
        let Ok((id, object)) = doc.dereference(value) else {
            continue;
        };
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|value| value.as_name().ok());
        if subtype != Some(b"Image".as_slice()) {
            continue;
        }
        // 直接对象没有对象号，无法跨页比较；printpdf 写出的图像总是间接对象，
        // 因此此处只对带对象号的引用去重。
        if let Some(id) = id
            && !image_ids.contains(&id)
        {
            image_ids.push(id);
        }
    }
}

/// 字体句柄的稳定展示名。
///
/// 形参 `handle`：内容流 `Tf` 的字体句柄。
fn font_display_name(handle: &PdfFontHandle) -> String {
    match handle {
        PdfFontHandle::Builtin(font) => builtin_font_name(*font).to_owned(),
        PdfFontHandle::External(id) => id.0.clone(),
    }
}

/// 内置字体的标准 PDF 名称。
///
/// 形参 `font`：内置字体。
fn builtin_font_name(font: BuiltinFont) -> &'static str {
    match font {
        BuiltinFont::TimesRoman => "Times-Roman",
        BuiltinFont::TimesBold => "Times-Bold",
        BuiltinFont::TimesItalic => "Times-Italic",
        BuiltinFont::TimesBoldItalic => "Times-BoldItalic",
        BuiltinFont::Helvetica => "Helvetica",
        BuiltinFont::HelveticaBold => "Helvetica-Bold",
        BuiltinFont::HelveticaOblique => "Helvetica-Oblique",
        BuiltinFont::HelveticaBoldOblique => "Helvetica-BoldOblique",
        BuiltinFont::Courier => "Courier",
        BuiltinFont::CourierOblique => "Courier-Oblique",
        BuiltinFont::CourierBold => "Courier-Bold",
        BuiltinFont::CourierBoldOblique => "Courier-BoldOblique",
        BuiltinFont::Symbol => "Symbol",
        BuiltinFont::ZapfDingbats => "ZapfDingbats",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 内置字体名称与 PDF 标准名一致。
    #[test]
    fn should_name_builtin_fonts_like_pdf() {
        assert_eq!(builtin_font_name(BuiltinFont::Courier), "Courier");
        assert_eq!(builtin_font_name(BuiltinFont::Helvetica), "Helvetica");
        assert_eq!(
            builtin_font_name(BuiltinFont::TimesBoldItalic),
            "Times-BoldItalic"
        );
    }

    /// `/Rotate` 缺省为 0，整数与实数均可读取。
    #[test]
    fn should_read_rotation_from_page_dictionary() {
        let mut dictionary = Dictionary::new();
        assert_eq!(read_rotation(&dictionary), 0);
        dictionary.set("Rotate", Object::Integer(90));
        assert_eq!(read_rotation(&dictionary), 90);
        dictionary.set("Rotate", Object::Integer(-180));
        assert_eq!(read_rotation(&dictionary), -180);
        dictionary.set("Rotate", Object::Real(45.0));
        assert_eq!(read_rotation(&dictionary), 45);
    }
}
