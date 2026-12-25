//! 渲染 plan 的共享数据模型：坐标模式、输入、页计划与绘制项。
//!
//! 核心逻辑：以「左上原点、pt 单位、`Vec<PagePlan>`」统一表达两种坐标模式的布局结果。
//! 分页与坐标换算由各坐标模式的分页器（Graphics/LegacyPdf）产生；组件绘制项由绘制项生成
//! 逻辑按分段填充。本模块只承载数据定义与毫米转点系数，不包含任何分页或绘制算法。
//!
//! 坐标口径：模板尺寸以毫米定义，plan 内页尺寸与绘制项坐标以点（pt）表达，
//! `pt = mm × 2.8346457`；源 Graphics 渲染器的 DPI 缩放（`dpi/72`）不进入 plan，
//! 由光栅后端在像素化时统一施加，PDF 后端使用 `dpi=0`（缩放为 1）。

use crate::text::TextLayout;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::model::PrintPanel;

/// 表格单元格边框类型，复用打印指令域的同名枚举（四线/三线/无底/仅左右）。
pub use ol_core::print::plan::BorderType;

/// 毫米转点系数：1mm ≈ 2.8346457pt，与源 Graphics 渲染器/PDF 生成器一致。
pub const POINTS_PER_MM: f32 = 2.8346457;

/// 毫米转 plan 点坐标（只乘 [`POINTS_PER_MM`]，不乘 DPI 缩放）。
///
/// 对齐源 `PrintPanelGraphicsRenderer#toPoint` 在不含 `dpiScale` 时的乘法；
/// 光栅后端在像素化阶段再乘 `dpi/72`。
///
/// 形参 `mm`：模板坐标系中的毫米值。
pub fn to_points(mm: f32) -> f32 {
    mm * POINTS_PER_MM
}

/// 坐标模式：决定分页与组件坐标换算公式。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CoordinateMode {
    /// PDF 生成器模式：组件坐标只除以缩放比例后直接与已乘系数的纸偏移相加。
    LegacyPdf,
    /// Graphics2D 模式：模板毫米统一乘系数的左上原点坐标，表格溢出独占新页。
    Graphics,
}

/// 渲染输入：一份模板、数据行、打印上下文与页面尺寸。
///
/// 页面尺寸由调用方决定（Graphics 预览默认 A4，PDF 路径取打印属性纸尺寸），
/// 以便同一模板在预览与打印之间共享分页逻辑。
#[derive(Debug, Clone, Copy)]
pub struct RenderInput<'a> {
    /// 打印模板面板。
    pub panel: &'a PrintPanel,
    /// 打印数据行，每个元素对应一个标签；空列表按 1 个占位标签渲染。
    pub datas: &'a [PrintData],
    /// 打印渲染上下文（DPI/方向/份数等）。
    pub ctx: &'a PdfPrintContext,
    /// 页面宽度（毫米）。
    pub page_width_mm: f32,
    /// 页面高度（毫米）。
    pub page_height_mm: f32,
}

/// 颜色：RGBA 四通道。
pub type Rgba = [u8; 4];

/// 轴对齐矩形（左上原点，pt 单位）。
#[derive(Debug, Clone, Copy)]
pub struct RectPt {
    /// 左上角 X。
    pub x: f32,
    /// 左上角 Y。
    pub y: f32,
    /// 宽度。
    pub w: f32,
    /// 高度。
    pub h: f32,
}

/// 描边样式。
#[derive(Debug, Clone)]
pub struct StrokeStyle {
    /// 线宽（pt）。
    pub width: f32,
    /// 描边颜色。
    pub color: Rgba,
    /// 虚线模式：按「实线段、空白段」交替的 pt 长度；`None` 为实线。
    pub dash: Option<Vec<f32>>,
}

/// 路径绘制命令（左上原点，pt 单位）。
#[derive(Debug, Clone, Copy)]
pub enum PathCommand {
    /// 移动到新子路径起点。
    MoveTo(f32, f32),
    /// 直线连接到目标点。
    LineTo(f32, f32),
    /// 三次贝塞尔曲线：两个控制点与终点。
    CubicTo(f32, f32, f32, f32, f32, f32),
}

/// 与后端无关的绘制项（左上原点，pt 单位）。
#[derive(Debug, Clone)]
pub enum DrawItem {
    /// 矩形（可填充、描边、圆角）。
    Rect {
        /// 矩形几何。
        rect: RectPt,
        /// 填充颜色；`None` 不填充。
        fill: Option<Rgba>,
        /// 描边样式；`None` 不描边。
        stroke: Option<StrokeStyle>,
        /// 圆角半径（pt），0 为直角。
        radius: f32,
    },
    /// 直线段。
    Line {
        /// 起点坐标。
        from: (f32, f32),
        /// 终点坐标。
        to: (f32, f32),
        /// 描边样式。
        stroke: StrokeStyle,
    },
    /// 任意路径。
    Path {
        /// 路径命令序列。
        commands: Vec<PathCommand>,
        /// 填充颜色；`None` 不填充。
        fill: Option<Rgba>,
        /// 描边样式；`None` 不描边。
        stroke: Option<StrokeStyle>,
    },
    /// 文本（已排版 glyph run）。
    Text {
        /// 文本排版结果。
        layout: TextLayout,
        /// 文字颜色。
        color: Rgba,
    },
    /// 位图（已解码并缩放目标区域）。
    Image {
        /// 目标矩形。
        rect: RectPt,
        /// 像素数据。
        image: image::RgbaImage,
    },
    /// 条码位图与其文字段。
    Barcode {
        /// 目标矩形。
        rect: RectPt,
        /// 条码像素数据。
        image: image::RgbaImage,
        /// 码文字排版段。
        text: Vec<TextLayout>,
    },
    /// 表格单元格边框。
    TableBorder {
        /// 单元格矩形。
        rect: RectPt,
        /// 边框类型。
        border_type: BorderType,
        /// 描边样式。
        stroke: StrokeStyle,
    },
}

/// 单页计划：按绘制顺序排列的绘制项与页面旋转。
#[derive(Debug, Clone)]
pub struct PagePlan {
    /// 该页全部绘制项（左上原点，pt 单位）。
    pub items: Vec<DrawItem>,
    /// 页面旋转角度（度）：源 `Integer.parseInt(printOrientation)` 原样透传（不限 0/90/180/270），
    /// 解析失败为 0。
    pub rotation: i32,
}

/// 渲染计划：坐标模式、页面尺寸（pt）与有序页列表。
#[derive(Debug, Clone)]
pub struct RenderPlan {
    /// 坐标模式。
    pub mode: CoordinateMode,
    /// 页面宽度（pt）。
    pub page_width_pt: f32,
    /// 页面高度（pt）。
    pub page_height_pt: f32,
    /// 有序页计划。
    pub pages: Vec<PagePlan>,
}
