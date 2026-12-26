//! 文本排版与 glyph run。
//!
//! 复刻源 `PdfTextRenderer.writeTextToPdf` 的绘制前处理：字面转义替换与分段、按 UTF-16
//! 码元断行、水平/垂直对齐与 90/270 旋转的宽高互换，并把每行拆成「字符 → 字体面 → glyph id」
//! 的绘制 run。坐标一律为组件盒左上原点的文本坐标系（旋转由绘制后端施加），GlyphRun 的
//! y 为基线（行顶 + 字号）。
//!
//! 源语义要点：
//! - 主字体支持全部字符时按整段 `getStringWidth(substring)` 判宽断行，字间距不参与断行；
//! - 主字体缺字时按「主字体 + fonts_optional」逐字符回退，断行宽度含字间距（源逐字符模式）；
//! - 空段占一行但不绘制，行顶超出盒高的行及其后续行截断；
//! - UTF-16 断行切在代理对中间时按 U+FFFD 替换孤立代理；
//! - 源在没有任何字体支持某字符时抛异常中止渲染，本实现使用主字体 glyph 0 并告警一次。

pub(crate) mod geometry;
mod runs;
mod wrap;

use std::fmt;
use std::sync::Arc;

use ol_core::javacompat::floatdec;
use tracing::warn;

use crate::fonts::{FontId, FontRegistry};

/// 水平对齐方式；未知值在调用方归一为 [`TextAlign::Left`]。
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum TextAlign {
    /// 左对齐。
    Left,
    /// 居中。
    Center,
    /// 右对齐。
    Right,
}

/// 垂直对齐方式；缺失或未知值在调用方归一为 [`TextVAlign::Top`]。
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum TextVAlign {
    /// 顶部对齐。
    Top,
    /// 垂直居中。
    Center,
    /// 底部对齐。
    Bottom,
}

/// 单个文本组件的排版参数（组件盒、页面、对齐与样式）。
#[derive(Debug, Clone, Copy)]
pub struct TextStyle {
    /// 字号（pt）。
    pub font_size: f32,
    /// 组件盒宽度（pt）；旋转 90/270 时内部与 `box_h` 互换。
    pub box_w: f32,
    /// 组件盒高度（pt）；旋转 90/270 时内部与 `box_w` 互换。
    pub box_h: f32,
    /// 页面宽度（pt），仅用于字间距的缩放系数。
    pub page_w: f32,
    /// 页面高度（pt），仅用于字间距的缩放系数。
    pub page_h: f32,
    /// 水平对齐。
    pub align: TextAlign,
    /// 垂直对齐。
    pub valign: TextVAlign,
    /// 旋转角度；仅 90/270 参与排版（宽高互换），其余值由绘制后端处理。
    pub rotate: i32,
    /// 字间距（pt）；大于 0 时参与 glyph 间距。
    pub letter_spacing: f32,
    /// 是否下划线（仅记录，绘制由后端处理）。
    pub underline: bool,
    /// 是否粗体（仅记录，绘制由后端处理）。
    pub bold: bool,
    /// 是否斜体（仅记录，绘制由后端处理）。
    pub italic: bool,
}

/// 单个 glyph 的绘制信息。
#[derive(Debug, Clone, Copy)]
pub struct GlyphRun {
    /// 该 glyph 使用的字体面。
    pub face: FontId,
    /// 字体 cmap 中的 glyph id。
    pub glyph_id: u16,
    /// 基线起点 X（组件盒左上原点，向右为正）。
    pub x: f32,
    /// 基线起点 Y（组件盒左上原点，向下为正；等于行顶 + 字号）。
    pub y: f32,
    /// 字号（pt）。
    pub font_size: f32,
}

/// 一行可绘制文本及其 glyph run。
#[derive(Debug, Clone)]
pub struct TextLine {
    /// 行文本（已按 UTF-16 断行；孤立代理替换为 U+FFFD）。
    pub text: String,
    /// 行起点 X（对齐后的组件盒内偏移）。
    pub x: f32,
    /// 行顶 Y（组件盒内偏移，向下为正）。
    pub y: f32,
    /// 行宽（源 `lineW`；整段模式不含字间距，逐字符模式含字间距）。
    pub width: f32,
    /// 逐字符 glyph run；空行没有 glyph。
    pub glyphs: Vec<GlyphRun>,
}

/// 绘制后端需要的字体资产：注册表已缓存的字体字节与 TTC 面索引。
///
/// 渲染 plan 不携带字体注册表，光栅/PDF 后端只能凭 `FontId` 栅格化 glyph；
/// 排版时把用到的字体面字节随布局结果携带，避免后端依赖全局状态或重复读盘。
#[derive(Clone)]
pub struct TextFont {
    /// 注册表字体标识，对应 [`GlyphRun::face`]。
    pub id: FontId,
    /// TTC 字体面索引（普通 TTF 为 0）。
    pub face_index: u32,
    /// 字体文件原始字节（与注册表共享同一 `Arc`）。
    pub data: Arc<Vec<u8>>,
}

impl fmt::Debug for TextFont {
    /// 只输出标识与字节长度，避免调试输出打印整份字体字节。
    ///
    /// 形参 `formatter`：目标格式化器。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TextFont")
            .field("id", &self.id)
            .field("face_index", &self.face_index)
            .field("bytes", &self.data.len())
            .finish()
    }
}

/// 组件级绘制样式与旋转几何：源 PDF 文本矩阵所需的旋转角、粗斜体/下划线开关与组件盒。
#[derive(Debug, Clone, Copy)]
pub struct TextRunStyle {
    /// 是否粗体（源 PDF `FILL_STROKE` 模拟）。
    pub bold: bool,
    /// 是否斜体（源 PDF shear 0.25 模拟）。
    pub italic: bool,
    /// 是否绘制下划线。
    pub underline: bool,
    /// 组件旋转角：绘制后端按源的 0/90/180/270 分支持处理，其余值按 0 处理。
    pub rotate: i32,
    /// 组件盒左上角绝对 X（pt）；绘制项平移到页面坐标时同步累加。
    pub origin_x: f32,
    /// 组件盒左上角绝对 Y（pt）；绘制项平移到页面坐标时同步累加。
    pub origin_y: f32,
    /// 组件盒宽（pt，未旋转）。
    pub box_w: f32,
    /// 组件盒高（pt，未旋转）。
    pub box_h: f32,
    /// 生效字间距（pt）：源 `setCharacterSpacing` 的数值，`letter_spacing <= 0` 时为 `None`。
    /// PDF 后端据此设置 `Tc`，光栅后端已把间距写入 glyph 坐标、不使用本字段。
    pub char_space: Option<f32>,
}

/// 一个文本组件的排版结果。
#[derive(Debug, Clone)]
pub struct TextLayout {
    /// 可绘制行（空段占行但不进入本列表，超出盒高的行被截断）。
    pub lines: Vec<TextLine>,
    /// 文本块总高（行数×字号 + 行距总和，含空段与截断前的行）。
    pub total_height: f32,
    /// 字号（pt），供绘制后端复用。
    pub font_size: f32,
    /// 布局实际使用的字体面（按 glyph 出现顺序去重；后端用于建立 fontdb 映射）。
    pub fonts: Vec<TextFont>,
    /// 组件绘制样式与旋转几何（后端施加粗斜体/下划线/旋转）。
    pub style: TextRunStyle,
}

/// 内部排版空间：旋转互换后的组件盒、行距与字间距。
pub(crate) struct LayoutSpaces {
    /// 字号（pt）。
    pub(crate) font_size: f32,
    /// 断行盒宽（旋转 90/270 时取原盒高）。
    pub(crate) box_w: f32,
    /// 断行盒高（旋转 90/270 时取原盒宽）。
    pub(crate) box_h: f32,
    /// 行距（源 `textSpace`，字号的一半）。
    pub(crate) text_space: f32,
    /// 字间距（源 `charSpace`）；`letter_spacing <= 0` 时为 `None`。
    pub(crate) char_space: Option<f32>,
}

impl LayoutSpaces {
    /// 由组件样式计算排版空间。
    ///
    /// 形参 `style`：组件排版参数。
    pub(crate) fn new(style: &TextStyle) -> Self {
        let (box_w, box_h) = if style.rotate == 90 || style.rotate == 270 {
            (style.box_h, style.box_w)
        } else {
            (style.box_w, style.box_h)
        };
        // 源按 `fontSize * 10 / 20` 计算行距；保持同一运算顺序以对齐浮点结果。
        let text_space = style.font_size * 10.0 / 20.0;
        let char_space = if style.letter_spacing > 0.0 {
            let width_scale = style.page_w / box_w;
            let height_scale = style.page_h / box_h;
            let scale = java_min(width_scale, height_scale);
            Some(style.letter_spacing * 10.0 / 20.0 / scale)
        } else {
            None
        };
        Self {
            font_size: style.font_size,
            box_w,
            box_h,
            text_space,
            char_space,
        }
    }
}

/// Java `Math.min(float, float)` 语义：任一参数为 NaN 时返回 NaN，`-0.0` 小于 `+0.0`。
///
/// 形参 `left`：左操作数；
/// 形参 `right`：右操作数。
fn java_min(left: f32, right: f32) -> f32 {
    if left.is_nan() {
        return left;
    }
    if right.is_nan() {
        return right;
    }
    if left == 0.0 && right == 0.0 {
        return if left.is_sign_negative() || right.is_sign_negative() {
            -0.0
        } else {
            left
        };
    }
    if left <= right { left } else { right }
}

/// 复刻源 `writeTextToPdf` 的字面替换与 Java `String.split` 分段语义。
///
/// 替换顺序与源一致：字面 `\u00A0` → 空格、`--\n--` → 换行、字面 `\u000D` → 空、
/// 字面 `\u000A` → `--\n--`，最后按 `--\n--` 切分并丢弃尾部空串；空输入保留一个空段。
///
/// 形参 `raw`：组件原始文本（尚未做实体清理与 `$P/$T` 替换）。
pub fn prepare_text(raw: &str) -> Vec<String> {
    /// 源使用的换行占位符。
    const MARKER: &str = "--\n--";
    let replaced = raw
        .replace("\\u00A0", " ")
        .replace(MARKER, "\n")
        .replace("\\u000D", "")
        .replace("\\u000A", MARKER);
    if replaced.is_empty() {
        // Java 对空输入的无匹配 split 返回一个空串，而不是零长度数组。
        return vec![String::new()];
    }
    let mut segments: Vec<String> = replaced.split(MARKER).map(str::to_owned).collect();
    // Java String.split 默认丢弃尾部空串；首部与中间空串保留（占行不绘制）。
    while segments.last().is_some_and(String::is_empty) {
        segments.pop();
    }
    segments
}

/// 对原始文本做排版。
///
/// 形参 `text`：组件原始文本（内部先经 [`prepare_text`] 预处理）；
/// 形参 `style`：排版参数；
/// 形参 `fonts`：字体注册表（提供度量、glyph 与可选字体回退链）；
/// 形参 `primary`：主字体标识；`None` 时仅用可选字体回退，无法匹配的字符不产生 glyph。
pub fn layout_text(
    text: &str,
    style: &TextStyle,
    fonts: &FontRegistry,
    primary: Option<FontId>,
) -> TextLayout {
    let spaces = LayoutSpaces::new(style);
    let segments = prepare_text(text);
    let (wrapped, mut unresolved) = if wrap::requires_fallback(&segments, fonts, primary) {
        wrap::wrap_fallback(&segments, &spaces, fonts, primary)
    } else {
        match primary {
            // requires_fallback 为 false 时主字体必然存在。
            Some(primary) => wrap::wrap_primary(&segments, &spaces, fonts, primary),
            None => (Vec::new(), false),
        }
    };
    let line_count = wrapped.len();
    // 源 `totalTextHeight = 字号×行数 + 行距×(行数-1)`；没有分段时源得到负行距，
    // 不参与任何绘制，这里归一为 0，避免对外暴露无意义的负高度。
    let total_height = if line_count == 0 {
        0.0
    } else {
        floatdec::add(
            spaces.font_size * line_count as f32,
            spaces.text_space * (line_count as f32 - 1.0),
        )
    };
    let v_offset = runs::v_offset(style.valign, spaces.box_h, total_height);
    let mut lines = Vec::new();
    for (index, wrapped_line) in wrapped.into_iter().enumerate() {
        // 源先跳过空行再判断截断；y 单调递增，因此截断结果一致。
        if wrapped_line.text.is_empty() {
            continue;
        }
        let y = floatdec::add(
            floatdec::add(
                spaces.font_size * index as f32,
                spaces.text_space * index as f32,
            ),
            v_offset,
        );
        if y >= spaces.box_h {
            break;
        }
        let x = runs::align_x(style.align, spaces.box_w, wrapped_line.width);
        let glyphs = runs::line_glyphs(&wrapped_line, x, y, &spaces, fonts);
        if wrapped_line.chars.iter().any(|layout_char| {
            layout_char.glyph_id == 0 && fonts.glyph(layout_char.face, layout_char.ch).is_none()
        }) {
            unresolved = true;
        }
        lines.push(TextLine {
            text: wrapped_line.text,
            x,
            y,
            width: wrapped_line.width,
            glyphs,
        });
    }
    if unresolved {
        // 源在无可用字体时抛出异常中止整份渲染；这里降级为 glyph 0（.notdef）并只告警一次。
        warn!("文本排版缺少可用字形，使用主字体 glyph 0 或缺省跳过；字符可能显示为空白");
    }
    let mut used_fonts: Vec<TextFont> = Vec::new();
    for line in &lines {
        for glyph in &line.glyphs {
            if used_fonts.iter().any(|font| font.id == glyph.face) {
                continue;
            }
            let face = fonts.face(glyph.face);
            // 无效标识返回空字体：没有字节可交给后端，由后端按缺字降级处理。
            if face.data().is_empty() {
                continue;
            }
            used_fonts.push(TextFont {
                id: glyph.face,
                face_index: face.face_index,
                data: face.data_arc(),
            });
        }
    }
    TextLayout {
        lines,
        total_height,
        font_size: style.font_size,
        fonts: used_fonts,
        style: TextRunStyle {
            bold: style.bold,
            italic: style.italic,
            underline: style.underline,
            rotate: style.rotate,
            // 起点由绘制项装配平移到页面绝对坐标时填写。
            origin_x: 0.0,
            origin_y: 0.0,
            box_w: style.box_w,
            box_h: style.box_h,
            char_space: spaces.char_space,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::Once;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ol_core::javacompat::floatdec;
    use tracing::span::{Attributes, Id, Record};
    use tracing::subscriber::set_global_default;
    use tracing::{Event, Level, Metadata, Subscriber};

    use crate::fonts::FontRegistry;
    use crate::fonts::test_support::{TempDir, config, copy_font, windows_font};

    use super::*;

    /// 构造只含 Arial 的临时注册表；缺少本机字体时返回 `None` 供测试跳过。
    ///
    /// 形参 `label`：临时目录标签。
    fn arial_registry(label: &str) -> Option<(TempDir, FontRegistry, FontId)> {
        let arial = windows_font("arial.ttf")?;
        let dir = TempDir::new(label);
        copy_font(&arial, &dir.path().join("arial.ttf"));
        let registry = FontRegistry::discover(&config(dir.path()));
        let primary = registry.resolve("Arial")?;
        Some((dir, registry, primary))
    }

    /// 构造 Arial 主字体 + 宋体可选字体的临时注册表；缺少本机字体时返回 `None`。
    ///
    /// 形参 `label`：临时目录标签。
    fn fallback_registry(label: &str) -> Option<(TempDir, FontRegistry, FontId, FontId)> {
        let arial = windows_font("arial.ttf")?;
        let simsun = windows_font("simsun.ttc")?;
        let dir = TempDir::new(label);
        copy_font(&arial, &dir.path().join("arial.ttf"));
        // 本地扫描只接受 .ttf 后缀；TTC 按 face 0 解析，与源按文件路径加载一致。
        copy_font(&simsun, &dir.path().join("simsun.ttf"));
        let mut font_config = config(dir.path());
        font_config.fonts_optional = String::from("simsun.ttf");
        let registry = FontRegistry::discover(&font_config);
        let primary = registry.resolve("Arial")?;
        let optional = *registry.optional_ids().first()?;
        Some((dir, registry, primary, optional))
    }

    /// 构造默认排版参数：左对齐、顶部对齐、无旋转与字间距。
    ///
    /// 形参 `font_size`：字号；`box_w`：盒宽；`box_h`：盒高。
    fn base_style(font_size: f32, box_w: f32, box_h: f32) -> TextStyle {
        TextStyle {
            font_size,
            box_w,
            box_h,
            page_w: box_w,
            page_h: box_h,
            align: TextAlign::Left,
            valign: TextVAlign::Top,
            rotate: 0,
            letter_spacing: 0.0,
            underline: false,
            bold: false,
            italic: false,
        }
    }

    /// 收集行文本，便于整体断言断行结果。
    ///
    /// 形参 `layout`：排版结果。
    fn line_texts(layout: &TextLayout) -> Vec<&str> {
        layout.lines.iter().map(|line| line.text.as_str()).collect()
    }

    /// 断言两个浮点值足够接近（绘制游标允许 1e-4 的累加误差）。
    ///
    /// 形参 `actual`：实际值；`expected`：期望值。
    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() <= 1e-4,
            "实际 {actual} 与期望 {expected} 误差过大"
        );
    }

    /// 进程级告警计数 subscriber 安装标记：只安装一次。
    static INSTALL_WARN_SUBSCRIBER: Once = Once::new();

    thread_local! {
        /// 当前线程的告警计数槽：仅 `with_warning_count` 执行期间有值。
        static ACTIVE_WARN_COUNTER: RefCell<Option<Arc<AtomicUsize>>> = const { RefCell::new(None) };
    }

    /// 统计当前线程 WARN 事件的极简全局 subscriber。
    ///
    /// 使用全局默认而非线程局部默认：tracing 的 callsite interest 缓存在并行测试中可能被
    /// 无线程订阅者的调用线程改写为 never，导致线程局部订阅者漏计事件；全局订阅者让
    /// interest 恒为 always，事件按线程写入当前活动计数器。
    struct WarnCounter;

    impl Subscriber for WarnCounter {
        fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _span: &Id, _values: &Record<'_>) {}

        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() == Level::WARN {
                ACTIVE_WARN_COUNTER.with(|slot| {
                    if let Some(counter) = slot.borrow().as_ref() {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        }

        fn enter(&self, _span: &Id) {}

        fn exit(&self, _span: &Id) {}
    }

    /// 在当前线程执行闭包并统计其中的 WARN 事件数。
    ///
    /// 形参 `run`：待执行的排版闭包。
    fn with_warning_count<T>(run: impl FnOnce() -> T) -> (T, usize) {
        INSTALL_WARN_SUBSCRIBER.call_once(|| {
            // 其它测试未安装全局订阅者；安装失败时计数可能为 0，由用例断言显式暴露。
            let _ = set_global_default(WarnCounter);
        });
        let counter = Arc::new(AtomicUsize::new(0));
        ACTIVE_WARN_COUNTER.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&counter)));
        let value = run();
        ACTIVE_WARN_COUNTER.with(|slot| *slot.borrow_mut() = None);
        (value, counter.load(Ordering::SeqCst))
    }

    #[test]
    fn should_prepare_text_literally_like_java() {
        assert_eq!(prepare_text(""), vec![String::new()]);
        assert!(prepare_text("\\u000A").is_empty());
        assert_eq!(
            prepare_text("a\\u000Ab"),
            vec![String::from("a"), String::from("b")]
        );
        assert_eq!(prepare_text("a\\u000A"), vec![String::from("a")]);
        assert_eq!(
            prepare_text("\\u000Ab"),
            vec![String::new(), String::from("b")]
        );
        // 真实"--\n--"在分段前已替换为换行，不再作为分隔符。
        assert_eq!(prepare_text("a--\n--b"), vec![String::from("a\nb")]);
        assert_eq!(prepare_text("a\nb"), vec![String::from("a\nb")]);
        assert_eq!(prepare_text("a\\u00A0b"), vec![String::from("a b")]);
        assert_eq!(prepare_text("a\\u000Db"), vec![String::from("ab")]);
        assert_eq!(
            prepare_text("\\u000A--\n--"),
            vec![String::new(), String::from("\n")]
        );
        assert!(prepare_text("\\u000A\\u000A").is_empty());
    }

    #[test]
    fn should_wrap_by_utf16_code_units_without_panicking() {
        let units: Vec<u16> = "ab\u{1F600}".encode_utf16().collect();
        assert_eq!(units.len(), 4);
        let ranges = wrap::wrap_segment_ranges(&units, 3.0, |slice| slice.len() as f32);
        assert_eq!(ranges, vec![(0, 3), (3, 4)]);
        // 切在代理对中间时孤立代理替换为 U+FFFD，不 panic。
        assert_eq!(String::from_utf16_lossy(&units[0..3]), "ab\u{FFFD}");
        assert_eq!(String::from_utf16_lossy(&units[3..4]), "\u{FFFD}");
        let ranges = wrap::wrap_segment_ranges(&units, 5.0, |slice| slice.len() as f32);
        assert_eq!(ranges, vec![(0, 4)]);
    }

    #[test]
    fn should_wrap_by_utf16_and_measure_java() {
        let Some((_dir, registry, arial)) = arial_registry("wrap") else {
            eprintln!("SKIP should_wrap_by_utf16_and_measure_java: 缺少 Arial");
            return;
        };
        let style = base_style(10.0, 20.0, 200.0);
        let layout = layout_text("aaaaa", &style, &registry, Some(arial));
        assert_eq!(line_texts(&layout), ["aaa", "aa"]);
        assert_eq!(layout.total_height, 25.0);
        for (index, line) in layout.lines.iter().enumerate() {
            assert_eq!(line.width, registry.measure(arial, &line.text, 10.0));
            assert_eq!(line.x, 0.0);
            assert_eq!(line.y, index as f32 * 15.0);
            assert_eq!(line.glyphs.len(), line.text.chars().count());
            for (glyph, ch) in line.glyphs.iter().zip(line.text.chars()) {
                assert_eq!(glyph.face, arial);
                assert_eq!(Some(glyph.glyph_id), registry.glyph(arial, ch));
                assert_eq!(glyph.y, line.y + 10.0);
            }
        }
        // 逐 glyph 起点：行起点 + 前缀步进之和。
        assert_eq!(layout.lines[0].glyphs[0].x, 0.0);
        assert_eq!(
            layout.lines[0].glyphs[1].x,
            registry.measure(arial, "a", 10.0)
        );

        let style = base_style(10.0, 12.0, 200.0);
        let layout = layout_text("ab cd", &style, &registry, Some(arial));
        // Java 在 i=1 处量得 "ab " 超宽后提交 substring(0, 2)="ab"（右端不含 i+1）。
        assert_eq!(line_texts(&layout), ["ab", " c", "d"]);
        assert_eq!(layout.lines[0].width, registry.measure(arial, "ab", 10.0));
        assert_eq!(
            layout.lines[1].glyphs[1].x,
            registry.measure(arial, " ", 10.0)
        );
    }

    #[test]
    fn should_align_horizontally_and_vertically() {
        let Some((_dir, registry, arial)) = arial_registry("align") else {
            eprintln!("SKIP should_align_horizontally_and_vertically: 缺少 Arial");
            return;
        };
        let mut style = base_style(10.0, 200.0, 30.0);
        let line_w = registry.measure(arial, "Hello", 10.0);
        let center_x = floatdec::div(
            floatdec::sub(200.0, line_w),
            2.0,
            floatdec::DEFAULT_DIV_SCALE,
        )
        .expect("除数非零");
        for (align, expected_x) in [
            (TextAlign::Left, 0.0),
            (TextAlign::Center, center_x),
            (TextAlign::Right, floatdec::sub(200.0, line_w)),
        ] {
            style.align = align;
            let layout = layout_text("Hello", &style, &registry, Some(arial));
            assert_eq!(layout.lines.len(), 1);
            assert_eq!(layout.lines[0].x, expected_x);
            assert_eq!(layout.lines[0].width, line_w);
        }

        style.align = TextAlign::Left;
        style.box_h = 100.0;
        style.valign = TextVAlign::Center;
        let layout = layout_text("Hello", &style, &registry, Some(arial));
        assert_eq!(layout.total_height, 10.0);
        assert_eq!(layout.lines[0].y, 45.0);
        assert_eq!(layout.lines[0].glyphs[0].y, 55.0);
        style.valign = TextVAlign::Bottom;
        let layout = layout_text("Hello", &style, &registry, Some(arial));
        assert_eq!(layout.lines[0].y, 90.0);

        // 两行：总高 25，垂直居中偏移 37.5；行索引参与 y。
        style.valign = TextVAlign::Center;
        let layout = layout_text("a\\u000Ab", &style, &registry, Some(arial));
        assert_eq!(layout.total_height, 25.0);
        assert_eq!(layout.lines[0].y, 37.5);
        assert_eq!(layout.lines[1].y, 52.5);

        // 空段占行但不绘制：第二行的行索引仍为 1。
        let layout = layout_text("\\u000Aab", &style, &registry, Some(arial));
        assert_eq!(layout.total_height, 25.0);
        assert_eq!(line_texts(&layout), ["ab"]);
        assert_eq!(layout.lines[0].y, 52.5);

        // 超高退化 top：三行总高 40 > 20，第三行 y=30 被截断。
        style.box_h = 20.0;
        style.valign = TextVAlign::Bottom;
        let layout = layout_text("a\\u000Ab\\u000Ac", &style, &registry, Some(arial));
        assert_eq!(line_texts(&layout), ["a", "b"]);

        // 旋转 90/270 交换宽高：原宽 200 的文本在 30 宽内断行。
        let mut style = base_style(10.0, 200.0, 30.0);
        style.rotate = 90;
        let layout = layout_text("abcdefghij", &style, &registry, Some(arial));
        assert_eq!(line_texts(&layout), ["abcde", "fghij"]);
        style.rotate = 270;
        let layout = layout_text("abcdefghij", &style, &registry, Some(arial));
        assert_eq!(line_texts(&layout), ["abcde", "fghij"]);
        style.rotate = 0;
        let layout = layout_text("abcdefghij", &style, &registry, Some(arial));
        assert_eq!(line_texts(&layout), ["abcdefghij"]);
        // 旋转后垂直居中按互换后的盒高 200 计算。
        style.rotate = 90;
        style.valign = TextVAlign::Center;
        let layout = layout_text("a\\u000Ab", &style, &registry, Some(arial));
        assert_eq!(layout.lines[0].y, 87.5);
    }

    #[test]
    fn should_space_glyphs_without_affecting_primary_wrapping() {
        let Some((_dir, registry, arial)) = arial_registry("letter-spacing") else {
            eprintln!("SKIP should_space_glyphs_without_affecting_primary_wrapping: 缺少 Arial");
            return;
        };
        let mut style = base_style(10.0, 14.0, 200.0);
        style.page_w = 14.0;
        style.page_h = 200.0;
        style.letter_spacing = 3.0;
        let layout = layout_text("aaaaa", &style, &registry, Some(arial));
        // 断行只看 hmtx 宽度：盒宽 14 时在 i=1（"aaa" 超宽）断出 "aa"。
        assert_eq!(line_texts(&layout), ["aa", "aa", "a"]);
        let char_space = 3.0f32 * 10.0 / 20.0;
        let char_w = registry.measure(arial, "a", 10.0);
        assert_eq!(layout.lines[0].width, registry.measure(arial, "aa", 10.0));
        assert_eq!(layout.lines[0].glyphs[0].x, 0.0);
        assert_close(layout.lines[0].glyphs[1].x, char_w + char_space);
    }

    #[test]
    fn should_fallback_glyphs_by_optional_fonts() {
        let Some((_dir, registry, arial, simsun)) = fallback_registry("fallback") else {
            eprintln!("SKIP should_fallback_glyphs_by_optional_fonts: 缺少 Arial 或宋体");
            return;
        };
        let style = base_style(10.0, 200.0, 30.0);
        let (layout, warnings) =
            with_warning_count(|| layout_text("A中B中中C", &style, &registry, Some(arial)));
        assert_eq!(warnings, 0);
        assert_eq!(layout.lines.len(), 1);
        let line = &layout.lines[0];
        assert_eq!(line.text, "A中B中中C");
        let faces: Vec<FontId> = line.glyphs.iter().map(|glyph| glyph.face).collect();
        assert_eq!(faces, [arial, simsun, arial, simsun, simsun, arial]);
        for (glyph, ch) in line.glyphs.iter().zip(line.text.chars()) {
            assert_eq!(Some(glyph.glyph_id), registry.glyph(glyph.face, ch));
        }

        // 行宽与分组游标：逐字符模式行宽含每个字符的字间距（此处为 0）。
        let width: f32 = line
            .glyphs
            .iter()
            .zip(line.text.chars())
            .map(|(glyph, ch)| {
                let mut buffer = [0u8; 4];
                registry.measure(glyph.face, ch.encode_utf8(&mut buffer), 10.0)
            })
            .sum();
        assert_eq!(line.width, width);

        let char_a = registry.measure(arial, "A", 10.0);
        let char_b = registry.measure(arial, "B", 10.0);
        let char_cn = registry.measure(simsun, "中", 10.0);
        let char_cn2 = registry.measure(simsun, "中中", 10.0);
        assert_eq!(line.glyphs[0].x, 0.0);
        assert_close(line.glyphs[1].x, char_a);
        assert_close(line.glyphs[2].x, char_a + char_cn);
        assert_close(line.glyphs[3].x, char_a + char_cn + char_b);
        assert_close(line.glyphs[4].x, char_a + char_cn + char_b + char_cn);
        assert_close(line.glyphs[5].x, char_a + char_cn + char_b + char_cn2);
    }

    #[test]
    fn should_wrap_fallback_by_char_width_including_letter_spacing() {
        let Some((_dir, registry, arial, _simsun)) = fallback_registry("fallback-spacing") else {
            eprintln!(
                "SKIP should_wrap_fallback_by_char_width_including_letter_spacing: 缺少 Arial 或宋体"
            );
            return;
        };
        // 逐字符模式（源 calTextLengthByChar）断行宽包含字间距：盒宽 25 时
        // 两个汉字 = 2×(字宽+5) 超宽，无字间距时 2×字宽 仍可容纳。
        let mut style = base_style(10.0, 200.0, 100.0);
        style.page_w = 200.0;
        style.page_h = 100.0;
        style.letter_spacing = 10.0;
        style.box_w = 25.0;
        let layout = layout_text("中中中", &style, &registry, Some(arial));
        assert_eq!(line_texts(&layout), ["中", "中", "中"]);
        style.letter_spacing = 0.0;
        let layout = layout_text("中中中", &style, &registry, Some(arial));
        // 无字间距时 i=1 量得三个汉字超宽，提交前两个汉字。
        assert_eq!(line_texts(&layout), ["中中", "中"]);
    }

    #[test]
    fn should_use_glyph_zero_and_warn_once_when_no_font_has_char() {
        let Some((_dir, registry, arial, _simsun)) = fallback_registry("missing") else {
            eprintln!(
                "SKIP should_use_glyph_zero_and_warn_once_when_no_font_has_char: 缺少 Arial 或宋体"
            );
            return;
        };
        let style = base_style(10.0, 200.0, 30.0);
        let text = "A\u{10FFFD}B";
        let (layout, warnings) =
            with_warning_count(|| layout_text(text, &style, &registry, Some(arial)));
        assert_eq!(warnings, 1);
        assert_eq!(layout.lines.len(), 1);
        let line = &layout.lines[0];
        assert_eq!(line.text, text);
        assert_eq!(line.glyphs.len(), 3);
        assert_eq!(line.glyphs[1].face, arial);
        assert_eq!(line.glyphs[1].glyph_id, 0);
        assert_eq!(line.glyphs[1].x, registry.measure(arial, "A", 10.0));
    }

    #[test]
    fn should_not_panic_without_primary_font() {
        let Some((_dir, registry, _arial)) = arial_registry("no-primary") else {
            eprintln!("SKIP should_not_panic_without_primary_font: 缺少 Arial");
            return;
        };
        let style = base_style(10.0, 100.0, 30.0);
        let (layout, warnings) = with_warning_count(|| layout_text("abc", &style, &registry, None));
        assert_eq!(warnings, 1);
        assert_eq!(line_texts(&layout), ["abc"]);
        assert!(layout.lines[0].glyphs.is_empty());
        assert_eq!(layout.lines[0].width, 0.0);
    }

    #[test]
    fn should_not_loop_on_zero_width_or_empty() {
        let Some((_dir, registry, arial)) = arial_registry("zero-width") else {
            eprintln!("SKIP should_not_loop_on_zero_width_or_empty: 缺少 Arial");
            return;
        };
        let style = base_style(10.0, 0.0, 1000.0);
        let layout = layout_text("abcdef", &style, &registry, Some(arial));
        // 盒宽 0：每个前缀宽度都严格大于 0，逐字符断行且不无限循环。
        assert_eq!(line_texts(&layout), ["a", "b", "c", "d", "e", "f"]);

        // 空文本保留一个空段：占一行高度，但不产生绘制行。
        let layout = layout_text("", &style, &registry, Some(arial));
        assert!(layout.lines.is_empty());
        assert_eq!(layout.total_height, 10.0);

        // 两个纯换行标记在 Java split 后没有分段。
        let layout = layout_text("\\u000A\\u000A", &style, &registry, Some(arial));
        assert!(layout.lines.is_empty());
        assert_eq!(layout.total_height, 0.0);

        // 负盒宽与无主字体：宽度恒 0 > -1，仍逐字符断行且无 panic。
        let empty_dir = TempDir::new("zero-width-empty");
        let empty_registry = FontRegistry::discover(&config(empty_dir.path()));
        let mut style = base_style(10.0, -1.0, 1000.0);
        style.font_size = 0.0;
        let layout = layout_text("abcdef", &style, &empty_registry, None);
        assert_eq!(layout.lines.len(), 6);
        assert_eq!(layout.total_height, 0.0);
    }
}
