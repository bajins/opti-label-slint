//! 纯文本自绘式渲染策略。
//!
//! 核心逻辑：对齐源 `TextRenderStrategy`——UTF-8 损失性解码文本，`\r\n`/`\r` 归一为 `\n`，
//! 以 A4 595×842pt 为页面、字号 12pt 按 DPI 缩放（像素 = `round(pt×dpi/72)`），从左上角
//! 逐行绘制，行高取字体度量（`ascender - descender + lineGap`），仅输出首页。
//!
//! 字体口径：源使用 Java 逻辑字体 SansSerif 与 AWT `FontMetrics.getHeight`；Rust 从字体
//! 注册表解析回退字体（SansSerif → Arial → SimSun），按 hmtx 度量与字体 `hhea` 行高排版，
//! 字形由既有光栅后端栅格化（差异登记 parity）。

use crate::engine::backend::PrintPage;
use crate::engine::error::PrintError;
use crate::engine::strategy::{
    A4_HEIGHT_PT, A4_WIDTH_PT, POINTS_PER_INCH, RenderBackends, RenderRequest, RenderStrategy,
    ctx_dpi, ensure_self_drawn, map_app_error, print_pages, require_bytes,
};
use crate::fonts::{FontId, FontRegistry};
use crate::raster::render_plan;
use crate::render::{CoordinateMode, DrawItem, PagePlan, RenderPlan};
use crate::text::{GlyphRun, TextFont, TextLayout, TextLine, TextRunStyle};

/// 策略名称（用于错误文案）。
const STRATEGY_NAME: &str = "TextRenderStrategy";
/// 默认字号（pt，源 `DEFAULT_FONT_SIZE`）。
const FONT_SIZE_PT: f32 = 12.0;
/// 文本颜色：黑色。
const TEXT_COLOR: [u8; 4] = [0, 0, 0, 255];
/// 主字体回退候选名（按顺序解析注册表，最终回退到默认/任意本地字体）。
const FONT_CANDIDATES: [&str; 5] = [
    "SansSerif",
    "Arial",
    "SimSun",
    "微软雅黑",
    "Microsoft YaHei",
];

/// 纯文本自绘式渲染策略（无状态）。
pub struct TextRenderStrategy;

impl RenderStrategy for TextRenderStrategy {
    /// 排版文本、光栅化并打印为单页位图。
    ///
    /// 形参 `request`：渲染请求，内容必须为文本字节；
    /// 形参 `printer`：目标打印机名；
    /// 形参 `backends`：渲染后端集合（字体注册表与位图后端）。
    fn render(
        &self,
        request: &RenderRequest<'_>,
        printer: &str,
        backends: &RenderBackends,
    ) -> Result<(), PrintError> {
        ensure_self_drawn(STRATEGY_NAME, request.mode)?;
        let bytes = require_bytes(request.content, STRATEGY_NAME)?;
        let normalized = normalize_newlines(&String::from_utf8_lossy(bytes));
        let dpi = ctx_dpi(request.ctx, POINTS_PER_INCH);
        let layout = build_layout(&normalized, &backends.fonts);
        let plan = RenderPlan {
            mode: CoordinateMode::Graphics,
            page_width_pt: A4_WIDTH_PT,
            page_height_pt: A4_HEIGHT_PT,
            pages: vec![PagePlan {
                items: vec![DrawItem::Text {
                    layout,
                    color: TEXT_COLOR,
                }],
                rotation: 0,
            }],
        };
        let images = render_plan(&plan, dpi).map_err(map_app_error)?;
        let pages: Vec<PrintPage> = images.into_iter().map(PrintPage::from_rgba_image).collect();
        print_pages(backends, printer, &pages, request.ctx)
    }
}

/// 归一化换行：`\r\n` 与单独的 `\r` 均转为 `\n`（对齐源替换顺序）。
///
/// 形参 `text`：已解码文本。
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// 解析主字体：按候选名顺序取首个可解析字体。
///
/// 形参 `fonts`：字体注册表。
fn resolve_primary_font(fonts: &FontRegistry) -> Option<FontId> {
    FONT_CANDIDATES
        .into_iter()
        .find_map(|name| fonts.resolve(name))
}

/// 计算字体在指定字号下的上升高度与行高（pt，按整数像素四舍五入）。
///
/// 形参 `fonts`：字体注册表；
/// 形参 `id`：主字体标识；
/// 形参 `font_size`：字号（pt）。
fn line_metrics(fonts: &FontRegistry, id: FontId, font_size: f32) -> (f32, f32) {
    let face = fonts.face(id);
    let units = f32::from(face.units_per_em);
    let ascent = (f32::from(face.ascender) * font_size / units)
        .round()
        .max(0.0);
    let height_units =
        i32::from(face.ascender) - i32::from(face.descender) + i32::from(face.line_gap);
    let line_height = (height_units as f32 * font_size / units).round().max(1.0);
    (ascent, line_height)
}

/// 为字符匹配首个可用字体面（主字体优先，其次可选字体）。
///
/// 形参 `fonts`：字体注册表；
/// 形参 `primary`：主字体标识；
/// 形参 `ch`：待匹配字符。
fn match_glyph(fonts: &FontRegistry, primary: Option<FontId>, ch: char) -> Option<(FontId, u16)> {
    let mut faces = Vec::with_capacity(1 + fonts.optional_ids().len());
    if let Some(id) = primary {
        faces.push(id);
    }
    for id in fonts.optional_ids() {
        if !faces.contains(id) {
            faces.push(*id);
        }
    }
    faces
        .into_iter()
        .find_map(|face| fonts.glyph(face, ch).map(|glyph_id| (face, glyph_id)))
}

/// 计算单字符步进（pt）；缺字按 0 宽处理。
///
/// 形参 `fonts`：字体注册表；
/// 形参 `face`：字符使用的字体面；
/// 形参 `ch`：待度量字符。
fn measure_char(fonts: &FontRegistry, face: FontId, ch: char) -> f32 {
    let mut buffer = [0u8; 4];
    fonts.measure(face, ch.encode_utf8(&mut buffer), FONT_SIZE_PT)
}

/// 按源逐行左对齐语义构造文本布局（不做断行与模板转义替换）。
///
/// 形参 `text`：已归一化换行的文本；
/// 形参 `fonts`：字体注册表。
fn build_layout(text: &str, fonts: &FontRegistry) -> TextLayout {
    build_layout_segments(text.split('\n'), fonts)
}

/// 按分段迭代构造文本布局；只消费首页高度内的分段，不预收集全部行。
///
/// 形参 `segments`：按行切分的文本分段迭代器；
/// 形参 `fonts`：字体注册表。
fn build_layout_segments<'a>(
    segments: impl Iterator<Item = &'a str>,
    fonts: &FontRegistry,
) -> TextLayout {
    let primary = resolve_primary_font(fonts);
    let (ascent, line_height) = match primary {
        Some(id) => line_metrics(fonts, id, FONT_SIZE_PT),
        // 无可用字体时仅保留行高推进，不产生可绘制字形。
        None => (FONT_SIZE_PT, FONT_SIZE_PT),
    };
    let mut lines = Vec::new();
    let mut used_fonts: Vec<TextFont> = Vec::new();
    let mut line_top = 0.0f32;
    for segment in segments {
        if line_top >= A4_HEIGHT_PT {
            // 超出一页的行不可见：停止排版并短路迭代，避免超长文本生成海量 glyph。
            break;
        }
        if !segment.is_empty() && primary.is_some() {
            let mut glyphs = Vec::new();
            let mut pen = 0.0f32;
            for ch in segment.chars() {
                if pen >= A4_WIDTH_PT {
                    // 超出页面右边的字形不可见：停止累计，避免超长单行占用大量内存。
                    break;
                }
                // 所有字体面均缺字时保留主字体 glyph 0（.notdef），与既有文本排版降级一致。
                let Some((face, glyph_id)) =
                    match_glyph(fonts, primary, ch).or_else(|| primary.map(|face| (face, 0)))
                else {
                    continue;
                };
                let advance = measure_char(fonts, face, ch);
                glyphs.push(GlyphRun {
                    face,
                    glyph_id,
                    x: pen,
                    y: line_top + ascent,
                    font_size: FONT_SIZE_PT,
                });
                pen += advance;
                if !used_fonts.iter().any(|font| font.id == face) {
                    let font_face = fonts.face(face);
                    used_fonts.push(TextFont {
                        id: face,
                        face_index: font_face.face_index,
                        data: font_face.data_arc(),
                    });
                }
            }
            lines.push(TextLine {
                text: segment.to_owned(),
                x: 0.0,
                y: line_top,
                width: pen,
                glyphs,
            });
        }
        // 空行不绘制但推进行距，保持后续行位置（对齐源 split 后逐行递增）。
        line_top += line_height;
    }
    let style = TextRunStyle {
        bold: false,
        italic: false,
        underline: false,
        rotate: 0,
        origin_x: 0.0,
        origin_y: 0.0,
        box_w: A4_WIDTH_PT,
        box_h: A4_HEIGHT_PT,
        char_space: None,
    };
    TextLayout {
        lines,
        total_height: line_top,
        font_size: FONT_SIZE_PT,
        fonts: used_fonts,
        style,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::model::PrintPanel;

    use super::{
        TextRenderStrategy, build_layout, build_layout_segments, line_metrics, normalize_newlines,
        resolve_primary_font,
    };
    use crate::engine::error::PrintError;
    use crate::engine::request::{ContentSource, RenderMode};
    use crate::engine::strategy::test_support::{
        FakeBitmap, FakeDoc, FakeHtml, arial_fonts, backends, empty_fonts,
    };
    use crate::engine::strategy::{
        A4_HEIGHT_PT, A4_WIDTH_PT, RenderContent, RenderRequest, RenderStrategy,
    };

    /// 构造测试用渲染请求。
    ///
    /// 形参 `mode`：渲染模式；
    /// 形参 `content`：请求内容；
    /// 形参 `ctx`：打印上下文。
    fn request<'a>(
        mode: RenderMode,
        content: RenderContent<'a>,
        ctx: &'a PdfPrintContext,
    ) -> RenderRequest<'a> {
        RenderRequest {
            source: ContentSource::Text,
            mode,
            content_to_pdf: false,
            content,
            ctx,
        }
    }

    /// 统计页面中非白像素数量。
    ///
    /// 形参 `rgba`：RGBA 像素数据。
    fn ink_pixels(rgba: &[u8]) -> usize {
        rgba.as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px != [255, 255, 255, 255])
            .count()
    }

    /// 返回页面中非白像素的最小/最大行号（无像素时返回 `None`）。
    ///
    /// 形参 `rgba`：RGBA 像素数据；
    /// 形参 `width`：页面宽度。
    fn ink_row_range(rgba: &[u8], width: u32) -> Option<(u32, u32)> {
        let mut min_row = None;
        let mut max_row = None;
        for (index, px) in rgba.as_chunks::<4>().0.iter().enumerate() {
            if *px == [255, 255, 255, 255] {
                continue;
            }
            let row = index as u32 / width;
            min_row = Some(min_row.map_or(row, |current: u32| current.min(row)));
            max_row = Some(max_row.map_or(row, |current: u32| current.max(row)));
        }
        match (min_row, max_row) {
            (Some(min), Some(max)) => Some((min, max)),
            _ => None,
        }
    }

    #[test]
    fn should_normalize_crlf_and_cr_to_lf() {
        assert_eq!(normalize_newlines("a\r\nb\rc\nd"), "a\nb\nc\nd");
        assert_eq!(normalize_newlines("\r\n\r"), "\n\n");
        assert_eq!(normalize_newlines("plain"), "plain");
    }

    #[test]
    fn should_render_multiline_text_on_single_a4_page_with_copies() {
        let Some(fonts) = arial_fonts("text-render") else {
            eprintln!(
                "SKIP should_render_multiline_text_on_single_a4_page_with_copies: 缺少 arial.ttf"
            );
            return;
        };
        let primary = resolve_primary_font(&fonts).expect("Arial 注册表应解析出主字体");
        let (ascent, line_height) = line_metrics(&fonts, primary, 12.0);
        let layout = build_layout("Hello\nWorld", &fonts);
        assert_eq!(layout.lines.len(), 2, "两行文本应产生两行布局");
        assert_eq!(layout.lines[0].x, 0.0, "行起点左对齐为 0");
        assert_eq!(layout.lines[0].y, 0.0, "首行行顶为 0");
        assert_eq!(layout.lines[1].y, line_height, "第二行行顶推进一个行高");
        assert_eq!(
            layout.lines[0].glyphs[0].y,
            layout.lines[0].y + ascent,
            "字形基线 = 行顶 + 字体上升高度"
        );

        let mut ctx = PdfPrintContext::create_default();
        ctx.copies = 2;
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            fonts,
            None,
        );
        TextRenderStrategy
            .render(
                &request(
                    RenderMode::Vector,
                    RenderContent::Bytes(b"Hello\nWorld"),
                    &ctx,
                ),
                "Printer-Text",
                &set,
            )
            .expect("文本渲染应成功");
        let records = bitmap.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].printer, "Printer-Text");
        assert_eq!(records[0].copies, 2);
        assert_eq!(records[0].pages.len(), 1, "文本策略仅输出首页");
        let page = &records[0].pages[0];
        assert_eq!((page.width_px, page.height_px), (595, 842));
        let (min_row, max_row) =
            ink_row_range(&page.rgba, page.width_px).expect("文本应绘制非白像素");
        assert!(min_row < line_height as u32, "首行应在首个行高内");
        assert!(
            max_row >= line_height as u32,
            "第二行应落在首个行高之后（line_height={line_height}, max_row={max_row}）"
        );
    }

    #[test]
    fn should_render_empty_text_as_white_page() {
        let ctx = PdfPrintContext::create_default();
        let bitmap = Arc::new(FakeBitmap::new(None));
        let set = backends(
            bitmap.clone(),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("text-empty"),
            None,
        );
        TextRenderStrategy
            .render(
                &request(RenderMode::Bitmap, RenderContent::Bytes(b""), &ctx),
                "Printer-Text",
                &set,
            )
            .expect("空文本渲染应成功");
        let pages = bitmap.pages();
        assert_eq!((pages[0].width_px, pages[0].height_px), (595, 842));
        assert_eq!(ink_pixels(&pages[0].rgba), 0, "空文本应输出纯白页");
    }

    #[test]
    fn should_scale_page_and_font_with_context_dpi_and_normalize_newlines() {
        let Some(fonts) = arial_fonts("text-dpi") else {
            eprintln!(
                "SKIP should_scale_page_and_font_with_context_dpi_and_normalize_newlines: 缺少 arial.ttf"
            );
            return;
        };
        let render = |text: &[u8], dpi: f32| {
            let mut ctx = PdfPrintContext::create_default();
            ctx.dpi = dpi;
            let bitmap = Arc::new(FakeBitmap::new(None));
            let set = backends(
                bitmap.clone(),
                Arc::new(FakeDoc::new()),
                Arc::new(FakeHtml::new()),
                arial_fonts("text-dpi-inner").expect("Arial 应可加载"),
                None,
            );
            TextRenderStrategy
                .render(
                    &request(RenderMode::Vector, RenderContent::Bytes(text), &ctx),
                    "Printer-Text",
                    &set,
                )
                .expect("文本渲染应成功");
            bitmap.pages().remove(0)
        };
        let page_72 = render(b"A", 72.0);
        let page_144 = render(b"A", 144.0);
        assert_eq!((page_72.width_px, page_72.height_px), (595, 842));
        assert_eq!((page_144.width_px, page_144.height_px), (1190, 1684));
        let ink_72 = ink_pixels(&page_72.rgba);
        let ink_144 = ink_pixels(&page_144.rgba);
        assert!(ink_72 > 0 && ink_144 > 0, "文本应产生墨迹");
        assert!(
            ink_144 > ink_72 * 2,
            "DPI 翻倍后字形墨迹应显著增大: 72={ink_72}, 144={ink_144}"
        );

        // CRLF 与 CR 归一化后与 LF 输出逐像素一致。
        let lf = render(b"A\nB", 72.0);
        let crlf = render(b"A\r\nB", 72.0);
        let cr = render(b"A\rB", 72.0);
        assert_eq!(lf.rgba, crlf.rgba, "CRLF 应归一为 LF");
        assert_eq!(lf.rgba, cr.rgba, "CR 应归一为 LF");

        // 字体注册表确实被使用（非空布局），避免空字体导致误判。
        let layout = build_layout("A", &fonts);
        assert_eq!(layout.lines.len(), 1);
        assert!(!layout.fonts.is_empty(), "布局应携带使用的字体资产");
    }

    #[test]
    fn should_consume_only_first_page_segments_without_collecting_all() {
        use std::cell::Cell;

        // 直接迭代分段并在首页高度耗尽时短路：不预收集全部行（50 MiB 全换行文本会放大数百 MB）。
        let consumed = Cell::new(0usize);
        let segments = (0..1_000_000).map(|_| {
            consumed.set(consumed.get() + 1);
            ""
        });
        let layout = build_layout_segments(segments, &empty_fonts("text-stream"));
        assert!(layout.lines.is_empty());
        assert!(
            consumed.get() <= 100,
            "只应消费首页高度内的分段，实际消费 {}",
            consumed.get()
        );
        assert!(layout.total_height <= A4_HEIGHT_PT + 20.0);
    }

    #[test]
    fn should_bound_glyph_layout_to_first_page() {
        let Some(fonts) = arial_fonts("text-bounds") else {
            eprintln!("SKIP should_bound_glyph_layout_to_first_page: 缺少 arial.ttf");
            return;
        };
        // 超长单行：只保留落在页面宽度内的字形。
        let long_line = "A".repeat(10_000);
        let layout = build_layout(&long_line, &fonts);
        assert_eq!(layout.lines.len(), 1);
        assert!(
            layout.lines[0].glyphs.len() < 10_000,
            "超长单行应截断不可见字形"
        );
        assert!(
            layout.lines[0]
                .glyphs
                .iter()
                .all(|glyph| glyph.x < A4_WIDTH_PT),
            "保留的字形起点应落在页面宽度内"
        );

        // 超多行：只排版首页可见的行。
        let many_lines = "A\n".repeat(1_000);
        let layout = build_layout(&many_lines, &fonts);
        assert!(layout.lines.len() < 1_000, "超出首页的行应停止排版");
        assert!(
            layout.total_height <= A4_HEIGHT_PT + 20.0,
            "排版高度应约束在一页附近: {}",
            layout.total_height
        );
    }

    #[test]
    fn should_reject_panel_content_and_doc_delivery_mode() {
        let ctx = PdfPrintContext::create_default();
        let set = backends(
            Arc::new(FakeBitmap::new(None)),
            Arc::new(FakeDoc::new()),
            Arc::new(FakeHtml::new()),
            empty_fonts("text-errors"),
            None,
        );
        let panel = PrintPanel::default();
        let error = TextRenderStrategy
            .render(
                &request(RenderMode::Vector, RenderContent::Panel(&panel), &ctx),
                "P",
                &set,
            )
            .expect_err("Panel 内容应被拒绝");
        assert!(matches!(error, PrintError::System(_)));
        assert!(
            error
                .message()
                .contains("TextRenderStrategy 要求 content 为 byte[]")
        );

        let error = TextRenderStrategy
            .render(
                &request(RenderMode::Raw, RenderContent::Bytes(b"x"), &ctx),
                "P",
                &set,
            )
            .expect_err("文档投递式应被拒绝");
        assert_eq!(
            error,
            PrintError::System("TextRenderStrategy 不支持渲染模式: RAW".to_owned())
        );
    }
}
