//! 文本与码文字形的栅格化。
//!
//! 字体来源：排版结果 [`TextLayout`] 携带的注册表字体字节；`render_plan` 不再接收字体
//! 注册表，因此本模块按 `FontId` 把字节装入 `fontdb`，由 `cosmic-text::SwashCache` 按
//! `CacheKey`（fontdb id、glyph id、像素字号、亚像素分箱、字重、标志）栅格化为 alpha mask，
//! 再按 `GlyphRun` 的基线坐标以字形颜色预乘后合成到页面。
//!
//! 源 PDF 语义：
//! - 旋转按 `calculateRotatedCoords` 的 0/90/180/270 公式由「组件盒原点 + 行/字形偏移」换算；
//! - 粗体为填充 + 描边（本实现以半径 `字号/20` 的掩膜膨胀近似，等价 PDF FILL_STROKE 线宽
//!   `字号/10` 的中心描边外扩）；
//! - 斜体为 shear 0.25（屏幕坐标下 `x -= 0.25y`）；
//! - 下划线按源 `calculateRotatedCoords` 的端点与 `字号/10` 线宽绘制；
//! - 字体面不可用时以系统 `arial.ttf` 按 ASCII 字符回退；仍不可用则跳过文本并告警一次。

use std::fs;
use std::sync::Arc;

use cosmic_text::{CacheKey, CacheKeyFlags, FontSystem, SwashCache, SwashContent, SwashImage};
use fontdb::{ID, Source, Weight};
use tiny_skia::{FilterQuality, IntSize, Pixmap, PixmapPaint, Transform};
use tracing::warn;

use crate::fonts::FontId;
use crate::render::{DrawItem, RenderPlan, Rgba, StrokeStyle};
use crate::text::{GlyphRun, TextFont, TextLayout, TextLine, TextRunStyle};

use super::canvas;

/// 缺字体时的系统回退字体路径（仅 ASCII 标牌使用）。
const SYSTEM_ARIAL: &str = r"C:\Windows\Fonts\arial.ttf";
/// 斜体剪切系数（源 `ITALIC_SHEAR_FACTOR`）。
const ITALIC_SHEAR: f32 = 0.25;
/// 下划线距文本块顶部的额外高度系数（源 `spaceHeight = 字号×6/5`）。
const UNDERLINE_SPACE: f32 = 6.0 / 5.0;
/// 粗体描边外扩半径系数（源 FILL_STROKE 线宽 `字号/10` 的中心描边）。
const BOLD_STROKE: f32 = 1.0 / 20.0;
/// 粗体掩膜膨胀的最大半径（像素），防御异常字号导致的巨量卷积。
const MAX_BOLD_GROW: i32 = 16;
/// 单个字形像素字号上限：超出视为异常模板，跳过绘制避免超大分配。
const MAX_GLYPH_PX: f32 = 4096.0;
/// 字形基线像素坐标的绝对值上限（2^30）：防止 cosmic-text 亚像素分箱的 `as i32` 饱和后
/// `trunc + 1` 溢出（debug panic / release 回绕）以及掩膜坐标加法溢出。
const MAX_GLYPH_COORD_PX: f32 = 1_073_741_824.0;

/// 字体标识到 fontdb 字体面的映射。
struct FaceEntry {
    /// 注册表字体标识。
    font_id: FontId,
    /// fontdb 分配的字体面 ID（与 `CacheKey` 同一类型）。
    db_id: ID,
}

/// 单个 glyph 的栅格化结果：有像素、成功但无像素（如 0×0 字形）、或字体面缺少该字形。
enum Rasterized {
    /// 成功栅格化出的 alpha 掩膜。
    Pixels(MaskImage),
    /// 字形有效但没有任何像素（0×0 位图），视为成功且不触发字体回退。
    Empty,
    /// fontdb 中没有该字形（`get_image` 返回 `None`），需要按字符回退。
    Missing,
}

/// 一张已栅格化的 glyph alpha 掩膜，附带位图左上角的页面像素坐标。
struct MaskImage {
    /// 行优先 alpha 数据。
    data: Vec<u8>,
    /// 位图左上角的页面像素 X。
    x: i32,
    /// 位图左上角的页面像素 Y。
    y: i32,
    /// 位图宽（像素）。
    width: u32,
    /// 位图高（像素）。
    height: u32,
}

/// 文本栅格化会话：字体系统、字形缓存与字体面映射（一次 `render_plan` 内复用）。
pub(crate) struct TextRasterizer {
    /// cosmic-text 字体系统（仅装入 plan 携带的字体 + 惰性回退 Arial）。
    font_system: FontSystem,
    /// 字形位图缓存。
    cache: SwashCache,
    /// 注册表字体标识到 fontdb 面的映射（按 plan 中首次出现顺序，确定性）。
    faces: Vec<FaceEntry>,
    /// 系统 Arial 的 fontdb ID；`None` 表示未尝试或加载失败。
    arial_id: Option<ID>,
    /// 是否已尝试加载系统 Arial。
    arial_tried: bool,
    /// 缺字体警告是否已输出（每次渲染最多一次）。
    warned_missing: bool,
    /// 彩色位图字形警告是否已输出（每次渲染最多一次）。
    warned_color_glyph: bool,
}

impl TextRasterizer {
    /// 收集 plan 中全部文本布局的字体资产并建立 fontdb 映射。
    ///
    /// 形参 `plan`：渲染计划。
    pub(crate) fn new(plan: &RenderPlan) -> Self {
        let mut assets: Vec<&TextFont> = Vec::new();
        for page in &plan.pages {
            for item in &page.items {
                let layouts: Vec<&TextLayout> = match item {
                    DrawItem::Text { layout, .. } => vec![layout],
                    DrawItem::Barcode { text, .. } => text.iter().collect(),
                    _ => Vec::new(),
                };
                for layout in layouts {
                    collect_fonts(layout, &mut assets);
                }
            }
        }
        let mut database = fontdb::Database::new();
        let mut faces = Vec::with_capacity(assets.len());
        for font in assets {
            let data: Arc<dyn AsRef<[u8]> + Send + Sync> = font.data.clone();
            let ids = database.load_font_source(Source::Binary(data));
            match ids.get(font.face_index as usize) {
                Some(db_id) => faces.push(FaceEntry {
                    font_id: font.id,
                    db_id: *db_id,
                }),
                None => warn!(
                    "字体面索引越界，跳过该字体：FontId={:?} face={}",
                    font.id, font.face_index
                ),
            }
        }
        let font_system = FontSystem::new_with_locale_and_db(String::from("zh-CN"), database);
        Self {
            font_system,
            cache: SwashCache::new(),
            faces,
            arial_id: None,
            arial_tried: false,
            warned_missing: false,
            warned_color_glyph: false,
        }
    }

    /// 绘制一个文本布局（含下划线）。
    ///
    /// 形参 `pixmap`：目标画布；`layout`：排版结果（绝对坐标）；`color`：文字颜色；
    /// `scale`：`dpi/72`。
    pub(crate) fn draw_layout(
        &mut self,
        pixmap: &mut Pixmap,
        layout: &TextLayout,
        color: Rgba,
        scale: f32,
    ) {
        if layout.lines.is_empty() || !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let rotate = normalize_rotation(layout.style.rotate);
        for line in &layout.lines {
            for (glyph, ch) in line.glyphs.iter().zip(line.text.chars()) {
                self.draw_glyph(pixmap, &layout.style, line, glyph, ch, rotate, color, scale);
            }
            if layout.style.underline {
                self.draw_underline(pixmap, layout, line, rotate, color, scale);
            }
        }
    }

    /// 绘制单个 glyph。
    ///
    /// 形参 `pixmap`：目标画布；`style`：组件样式；`line`：所在行；`glyph`：字形；
    /// `ch`：该字形对应字符（缺字回退用）；`rotate`：归一后的旋转角；
    /// `color`：文字颜色；`scale`：`dpi/72`。
    #[allow(clippy::too_many_arguments)]
    fn draw_glyph(
        &mut self,
        pixmap: &mut Pixmap,
        style: &TextRunStyle,
        line: &TextLine,
        glyph: &GlyphRun,
        ch: char,
        rotate: i32,
        color: Rgba,
        scale: f32,
    ) {
        let font_size_px = glyph.font_size * scale;
        if !font_size_px.is_finite() || font_size_px <= 0.0 || font_size_px > MAX_GLYPH_PX {
            return;
        }
        let baseline = glyph_baseline(style, line, glyph, rotate);
        let baseline_px = (baseline.0 * scale, baseline.1 * scale);
        if !baseline_px.0.is_finite() || !baseline_px.1.is_finite() {
            return;
        }
        // 极端坐标在 cosmic-text 亚像素分箱/掩膜坐标加法中会溢出，提前安全跳过。
        if baseline_px.0.abs() > MAX_GLYPH_COORD_PX || baseline_px.1.abs() > MAX_GLYPH_COORD_PX {
            return;
        }
        let Some((db_id, glyph_id)) = self.resolve_glyph(glyph, ch) else {
            return;
        };
        let mask = match self.rasterize(db_id, glyph_id, font_size_px, baseline_px) {
            Rasterized::Pixels(mask) => mask,
            // 0×0 字形是成功结果，不做系统字体回退也不告警。
            Rasterized::Empty => return,
            Rasterized::Missing => {
                // 面上无该 glyph：尝试系统 Arial 回退（按字符重新映射）。
                let Some((arial_id, arial_glyph)) = self.arial_glyph(ch) else {
                    return;
                };
                match self.rasterize(arial_id, arial_glyph, font_size_px, baseline_px) {
                    Rasterized::Pixels(mask) => mask,
                    Rasterized::Empty => return,
                    Rasterized::Missing => {
                        self.warn_missing();
                        return;
                    }
                }
            }
        };
        // 粗体掩膜膨胀：源 FILL_STROKE 以 `字号/10` 线宽描边，视觉等价半径 `字号/20`。
        let mask = if style.bold {
            dilate_mask(mask, font_size_px * BOLD_STROKE)
        } else {
            mask
        };
        self.draw_mask(pixmap, &mask, style, baseline_px, color);
    }

    /// 解析字形使用的 fontdb 面与 glyph id。
    ///
    /// 形参 `glyph`：字形；`ch`：对应字符（面缺失时回退用）。
    fn resolve_glyph(&mut self, glyph: &GlyphRun, ch: char) -> Option<(ID, u16)> {
        if let Some(entry) = self.faces.iter().find(|entry| entry.font_id == glyph.face) {
            return Some((entry.db_id, glyph.glyph_id));
        }
        // 注册表字体不可用：按字符映射系统 Arial；仍不可用则整体跳过并告警一次。
        match self.arial_glyph(ch) {
            Some((id, glyph_id)) => Some((id, glyph_id)),
            None => {
                self.warn_missing();
                None
            }
        }
    }

    /// 按 `CacheKey` 栅格化 glyph 为 alpha 掩膜。
    ///
    /// 形参 `db_id`：fontdb 面 ID；`glyph_id`：字形 ID；`font_size_px`：像素字号；
    /// `baseline_px`：基线像素坐标（供亚像素分箱，调用方保证在安全范围内）。
    fn rasterize(
        &mut self,
        db_id: ID,
        glyph_id: u16,
        font_size_px: f32,
        baseline_px: (f32, f32),
    ) -> Rasterized {
        let (key, x_int, y_int) = CacheKey::new(
            db_id,
            glyph_id,
            font_size_px,
            baseline_px,
            Weight::NORMAL,
            CacheKeyFlags::empty(),
        );
        let image = self.cache.get_image(&mut self.font_system, key);
        let Some(image): Option<&SwashImage> = image.as_ref() else {
            return Rasterized::Missing;
        };
        if image.placement.width == 0 || image.placement.height == 0 {
            return Rasterized::Empty;
        }
        if !matches!(image.content, SwashContent::Mask) {
            // 彩色/子像素字形（emoji 等）不在标签字体范围；每次渲染最多告警一次。
            if !self.warned_color_glyph {
                self.warned_color_glyph = true;
                warn!("跳过非灰度字形（彩色位图字体），glyph={glyph_id}");
            }
            return Rasterized::Empty;
        }
        // 位图左上角 = 分箱后的基线整数坐标 + swash 放置偏移；绘制时减去基线得到局部偏移。
        // 用 i64 计算并检查回 i32，即使上游坐标守卫失效也不会在加法处 panic。
        let x = i64::from(x_int) + i64::from(image.placement.left);
        let y = i64::from(y_int) - i64::from(image.placement.top);
        let (Ok(x), Ok(y)) = (i32::try_from(x), i32::try_from(y)) else {
            return Rasterized::Empty;
        };
        Rasterized::Pixels(MaskImage {
            data: image.data.clone(),
            x,
            y,
            width: image.placement.width,
            height: image.placement.height,
        })
    }

    /// 把掩膜以文字颜色合成到页面（含旋转/斜体变换）。
    ///
    /// 形参 `pixmap`：目标画布；`mask`：glyph 掩膜；`style`：组件样式；
    /// `baseline_px`：基线像素坐标；`color`：文字颜色。
    fn draw_mask(
        &mut self,
        pixmap: &mut Pixmap,
        mask: &MaskImage,
        style: &TextRunStyle,
        baseline_px: (f32, f32),
        color: Rgba,
    ) {
        let Some(glyph) = glyph_pixmap(mask, color) else {
            return;
        };
        let rotate = normalize_rotation(style.rotate);
        let (a, b, c, d) = glyph_transform(rotate, style.italic);
        let gx = mask.x as f32 - baseline_px.0;
        let gy = mask.y as f32 - baseline_px.1;
        let tx = baseline_px.0 + a * gx + c * gy;
        let ty = baseline_px.1 + b * gx + d * gy;
        let transform = Transform::from_row(a, b, c, d, tx, ty);
        let paint = PixmapPaint {
            quality: if rotate == 0 && !style.italic {
                FilterQuality::Nearest
            } else {
                FilterQuality::Bilinear
            },
            ..PixmapPaint::default()
        };
        pixmap.draw_pixmap(0, 0, glyph.as_ref(), &paint, transform, None);
    }

    /// 绘制一行下划线（源 `calculateRotatedCoords` 端点）。
    ///
    /// 形参 `pixmap`：目标画布；`layout`：排版结果；`line`：行；`rotate`：旋转角；
    /// `color`：文字颜色；`scale`：`dpi/72`。
    fn draw_underline(
        &mut self,
        pixmap: &mut Pixmap,
        layout: &TextLayout,
        line: &TextLine,
        rotate: i32,
        color: Rgba,
        scale: f32,
    ) {
        let Some(segment) = underline_segment(&layout.style, line, layout.font_size, rotate) else {
            return;
        };
        let stroke = StrokeStyle {
            width: segment.width,
            color,
            dash: None,
        };
        canvas::draw_line(pixmap, segment.from, segment.to, &stroke, scale);
    }

    /// 惰性加载系统 Arial 并返回 fontdb ID。
    fn ensure_arial(&mut self) -> Option<ID> {
        if !self.arial_tried {
            self.arial_tried = true;
            if let Ok(bytes) = fs::read(SYSTEM_ARIAL) {
                let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(bytes);
                let ids = self
                    .font_system
                    .db_mut()
                    .load_font_source(Source::Binary(data));
                self.arial_id = ids.first().copied();
            }
        }
        self.arial_id
    }

    /// 把字符映射为系统 Arial 的 glyph；字体缺失或缺字返回 `None`。
    ///
    /// 形参 `ch`：待映射字符。
    fn arial_glyph(&mut self, ch: char) -> Option<(ID, u16)> {
        let id = self.ensure_arial()?;
        let font = self.font_system.get_font(id, Weight::NORMAL)?;
        let glyph = font.as_swash().charmap().map(ch);
        if glyph == 0 {
            return None;
        }
        Some((id, glyph))
    }

    /// 输出一次缺字体/缺字形告警（每次渲染最多一次）。
    fn warn_missing(&mut self) {
        if !self.warned_missing {
            self.warned_missing = true;
            warn!("文本字体缺失且系统 Arial 不可用，跳过无法映射的字形");
        }
    }
}

/// 收集布局使用的字体资产（按 `FontId` 去重，保持首次出现顺序）。
///
/// 形参 `layout`：排版结果；`assets`：输出资产列表。
fn collect_fonts<'a>(layout: &'a TextLayout, assets: &mut Vec<&'a TextFont>) {
    for font in &layout.fonts {
        if !assets.iter().any(|existing| existing.id == font.id) {
            assets.push(font);
        }
    }
}

/// 计算字形掩膜的 2D 仿射系数（旋转 + 斜体剪切）。
///
/// 源 `ReadFontsUtils.setMatrixFontBoldOrItalic` 对粗体+斜体先构造剪切矩阵，再调用
/// PDFBox `Matrix.rotate`；该方法为左乘（行向量约定下先旋转、再剪切）。屏幕坐标为 y 向下，
/// 剪切表现为 `x -= shear·y`。返回 `(a, b, c, d)`：`x' = a·x + c·y`、`y' = b·x + d·y`。
///
/// 形参 `rotate`：归一后的旋转角；`italic`：是否斜体。
pub(crate) fn glyph_transform(rotate: i32, italic: bool) -> (f32, f32, f32, f32) {
    let (cos, sin) = match rotate {
        90 => (0.0, 1.0),
        180 => (-1.0, 0.0),
        270 => (0.0, -1.0),
        _ => (1.0, 0.0),
    };
    let shear = if italic { ITALIC_SHEAR } else { 0.0 };
    // 屏幕坐标（y 向下）下先顺时针旋转，再剪切 x -= shear·y（与 PDFBox 左乘同序）。
    // 组合矩阵 K·R：K = [[1, -shear], [0, 1]]、R = [[cos, -sin], [sin, cos]]。
    let a = cos - shear * sin;
    let b = sin;
    let c = -(sin + shear * cos);
    let d = cos;
    (a, b, c, d)
}

/// 归一旋转角：仅精确的 90/180/270 参与旋转，其余（含 360/450/负数）按 0 处理。
///
/// 与排版阶段（`rotate == 90 || rotate == 270`）及源 `calculateRotatedCoords` 的
/// 精确分支保持一致；不把 -90/450 折算为 270/90。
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
/// 形参 `style`：组件样式与盒几何；`line`：所在行；`glyph`：字形；
/// `rotate`：归一后的旋转角。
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

/// 下划线几何：线段端点与线宽（pt）。
pub(crate) struct UnderlineSegment {
    /// 起点（页面绝对 pt）。
    pub from: (f32, f32),
    /// 终点（页面绝对 pt）。
    pub to: (f32, f32),
    /// 线宽（pt，源 `fontSize/10`）。
    pub width: f32,
}

/// 计算下划线端点与线宽（pt），复刻源 `calculateRotatedCoords` 的下划线分支。
///
/// 形参 `style`：组件样式与盒几何；`line`：所在行；`font_size`：字号（pt）；
/// `rotate`：归一后的旋转角。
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

/// 把 glyph alpha 掩膜以圆形核膨胀（粗体模拟）。
///
/// 形参 `mask`：原始掩膜；`radius_px`：外扩半径（像素）。
fn dilate_mask(mask: MaskImage, radius_px: f32) -> MaskImage {
    if !radius_px.is_finite() || radius_px <= 0.0 {
        return mask;
    }
    let grow = (radius_px.ceil() as i32).min(MAX_BOLD_GROW);
    if grow <= 0 {
        return mask;
    }
    let limit = radius_px + 0.5;
    let mut offsets = Vec::new();
    for dy in -grow..=grow {
        for dx in -grow..=grow {
            let distance = ((dx * dx + dy * dy) as f32).sqrt();
            if distance <= limit {
                offsets.push((dx, dy));
            }
        }
    }
    let width = mask.width as i32;
    let height = mask.height as i32;
    let new_width = (width + 2 * grow) as u32;
    let new_height = (height + 2 * grow) as u32;
    let mut data = vec![0u8; new_width as usize * new_height as usize];
    for y in 0..height {
        for x in 0..width {
            let alpha = mask.data[(y * width + x) as usize];
            if alpha == 0 {
                continue;
            }
            let base_x = x + grow;
            let base_y = y + grow;
            for &(dx, dy) in &offsets {
                let target_x = base_x + dx;
                let target_y = base_y + dy;
                if target_x < 0
                    || target_y < 0
                    || target_x >= new_width as i32
                    || target_y >= new_height as i32
                {
                    continue;
                }
                let index = target_y as usize * new_width as usize + target_x as usize;
                data[index] = data[index].max(alpha);
            }
        }
    }
    MaskImage {
        data,
        x: mask.x - grow,
        y: mask.y - grow,
        width: new_width,
        height: new_height,
    }
}

/// 把 alpha 掩膜按文字颜色预乘为 tiny-skia pixmap。
///
/// 形参 `mask`：glyph 掩膜；`color`：文字颜色（RGBA）。
fn glyph_pixmap(mask: &MaskImage, color: Rgba) -> Option<Pixmap> {
    if mask.width == 0 || mask.height == 0 {
        return None;
    }
    let mut data = Vec::with_capacity(mask.data.len() * 4);
    let color_alpha = u16::from(color[3]);
    let premultiply = |channel: u8, alpha: u16| ((u16::from(channel) * alpha + 127) / 255) as u8;
    for &coverage in &mask.data {
        let alpha = (u16::from(coverage) * color_alpha + 127) / 255;
        data.push(premultiply(color[0], alpha));
        data.push(premultiply(color[1], alpha));
        data.push(premultiply(color[2], alpha));
        data.push(alpha as u8);
    }
    Pixmap::from_vec(data, IntSize::from_wh(mask.width, mask.height)?)
}

#[cfg(test)]
mod tests {
    use crate::text::{GlyphRun, TextLine, TextRunStyle};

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

    /// 粗体+斜体：源 PDFBox `Matrix.rotate` 左乘，行向量下先旋转后剪切；90/270 与
    /// 「先剪切后旋转」结果不同，必须按源顺序。
    #[test]
    fn should_compose_rotation_before_italic_shear_like_pdfbox() {
        assert_eq!(glyph_transform(0, true), (1.0, 0.0, -0.25, 1.0));
        // 180 时 R=-I 与剪切可交换，两种顺序一致。
        assert_eq!(glyph_transform(180, true), (-1.0, 0.0, 0.25, -1.0));
        // 90：K·R = [[-0.25, -1], [1, 0]]；旧顺序 R·K 为 [[0, -1], [1, -0.25]]。
        assert_eq!(glyph_transform(90, true), (-0.25, 1.0, -1.0, 0.0));
        assert_eq!(glyph_transform(270, true), (0.25, -1.0, 1.0, 0.0));
        // 非斜体只旋转。
        assert_eq!(glyph_transform(90, false), (0.0, 1.0, -1.0, 0.0));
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

    /// 掩膜膨胀：半径 0.7 时扩展一圈，alpha 以 max 传播。
    #[test]
    fn should_dilate_mask_for_bold_without_panicking() {
        let mask = MaskImage {
            data: vec![255],
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let dilated = dilate_mask(mask, 0.7);
        assert_eq!((dilated.width, dilated.height), (3, 3));
        assert_eq!((dilated.x, dilated.y), (-1, -1));
        // 3×3 全 1 的 plus 形（半径 1 以内，不含对角）。
        assert_eq!(dilated.data[4], 255);
        assert_eq!(dilated.data[1], 255);
        assert_eq!(dilated.data[0], 0);
        let unchanged = dilate_mask(
            MaskImage {
                data: vec![255],
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            0.0,
        );
        assert_eq!((unchanged.width, unchanged.height), (1, 1));
    }

    /// 颜色预乘：半透明文字各通道减半。
    #[test]
    fn should_premultiply_glyph_color() {
        let mask = MaskImage {
            data: vec![128],
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let pixmap = glyph_pixmap(&mask, [255, 0, 0, 255]).expect("字形位图");
        assert_eq!(pixmap.data()[0], 128);
        assert_eq!(pixmap.data()[3], 128);
    }
}
