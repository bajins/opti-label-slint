//! 设计器 Slint 视图模型：画布布局、渲染面板、叠层几何、工具箱与图层行的纯函数。
//!
//! 核心逻辑：把设计器状态（文档、选中集、画布交互预览）折算为 Slint 可直接渲染的
//! 屏幕像素几何——工作区逻辑像素经 `zoom` 缩放并叠加滚动偏移得到视口坐标；纸张、选中框、
//! 8 向手柄、纸张柄、框选矩形、吸附参考线、网格线、四条标尺刻度与图层行全部在此计算。
//! 画布位图由 `ol_print::preview::render_preview_with_background` 生成：渲染面板把
//! `[纸张] + 组件` 拼回 `modelList`、同步纸张宽高与打印属性纸尺寸（单标签 1×1、零页边距、
//! 方向 0、面板缩放 1），页面底色取面板 `bg_color`；正常尺寸下位图 DPI 为 `96 × zoom`
//! （`round(毫米 × 96 × zoom ÷ 25.4)`），超过 16M 像素时按比例降低 DPI 避免超大内存。
//!
//! 设计意图：Slint 只画几何、不参与命中与坐标换算；所有布局/叠层函数可在无界面下单元
//! 测试，保证 mm↔px 换算、滚动偏移、旋转视觉盒与画布交互状态机（`canvas`）的口径一致。

use ol_core::error::AppError;
use ol_core::javacompat::floatdec::java_round;
use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::print::model::{PrintModel, PrintPanel};

use super::canvas::{self, CanvasInteraction, CanvasTarget, CanvasView};
use super::context::{DesignerContext, DesignerSelection, SelectionFocus};
use super::geometry::{self, Bounds, Handle, RulerTickType, ZOOM_OUT_STEP, ZOOM_STEP};
use super::model::{DEFAULT_PAPER_HEIGHT, DEFAULT_PAPER_WIDTH, DesignerDoc};
use super::property::text_display_content;
use super::snap::Axis;
use super::toolbox::{self, ToolboxDefaults};

/// 设计器面板默认宽度（逻辑像素，对齐源 `TplDesignerPane.setPrefSize(1100, 640)`）。
pub const DEFAULT_WIDTH_PX: f32 = 1100.0;
/// 设计器面板默认高度（逻辑像素）。
pub const DEFAULT_HEIGHT_PX: f32 = 640.0;
/// 左侧 TabPane 固定宽度（逻辑像素，控件库/图层）。
pub const LEFT_PANEL_WIDTH_PX: f32 = 218.0;
/// 右侧 TabPane 固定宽度（逻辑像素，属性/数据）。
pub const RIGHT_PANEL_WIDTH_PX: f32 = 240.0;
/// 标尺条宽度（逻辑像素，四条标尺统一）。
pub const RULER_SIZE_PX: f32 = 20.0;
/// 底部状态栏高度（逻辑像素）。
pub const STATUS_BAR_HEIGHT_PX: f32 = 28.0;
/// 标尺刻度字号（像素，源绘制为 8px，主题化后取 9px）。
pub const RULER_FONT_SIZE_PX: f32 = 9.0;
/// 画布预览基准 DPI：位图 DPI = 96 × zoom。
pub const PREVIEW_BASE_DPI: f32 = 96.0;
/// 单张画布预览位图的像素上限（约 64MB RGBA），超出时按比例降低渲染 DPI 后拉伸显示。
pub const MAX_PREVIEW_PIXELS: u64 = 16_000_000;
/// 面板背景色缺省/非法时的纸张底色（不透明白色，对齐源 `paperFillColor` 回退）。
pub const PAPER_FILL_WHITE: [u8; 4] = [255, 255, 255, 255];
/// 吸附参考线视觉粗细（屏幕像素）。
pub const GUIDE_THICKNESS_PX: f32 = 2.0;
/// 吸附游标十字总长（毫米，源 `SnapGuide.CURSOR_MARK_MM`）。
pub const CURSOR_MARK_MM: f32 = 8.0;
/// 单条标尺最多生成的刻度数（低缩放大视口时限制 Slint 模型规模）。
pub const MAX_RULER_TICKS: usize = 4000;
/// 单轴最多生成的网格线数（异常网格间距时避免无界分配）。
pub const MAX_GRID_LINES: usize = 2000;
/// 画布无障碍名称（读屏说明可用的键盘操作）。
pub const CANVAS_ACCESSIBLE_LABEL: &str =
    "打印模板设计器画布（方向键微移、Delete 删除、Ctrl+Z 撤销、Ctrl+滚轮缩放）";

/// 工具箱条目：界面文案、打印引擎 classify 与单字图标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolboxEntry {
    /// 条目显示名（对齐源 `DesignerToolboxPane.ENTRIES`）。
    pub label: &'static str,
    /// 点击新增的 classify。
    pub classify: &'static str,
    /// 图层行使用的简洁字形（单字/符号；控件库改用 [`Self::icon`] 的 Feather 图标）。
    pub glyph: &'static str,
    /// 工具箱 Feather 图标的稳定标识（Slint 侧映射为图标字体码点）。
    pub icon: &'static str,
}

/// 工具箱 19 项，顺序即界面展示顺序（源控件库）。
pub const TOOLBOX_ENTRIES: [ToolboxEntry; 19] = [
    ToolboxEntry {
        label: "文本框",
        classify: "text",
        glyph: "T",
        icon: "type",
    },
    ToolboxEntry {
        label: "富文本",
        classify: "richtext",
        glyph: "R",
        icon: "file_text",
    },
    ToolboxEntry {
        label: "线条",
        classify: "line",
        glyph: "—",
        icon: "minus",
    },
    ToolboxEntry {
        label: "波浪线",
        classify: "breakeLine",
        glyph: "≈",
        icon: "activity",
    },
    ToolboxEntry {
        label: "箭头",
        classify: "arrow",
        glyph: "→",
        icon: "arrow_right",
    },
    ToolboxEntry {
        label: "图形",
        classify: "box",
        glyph: "□",
        icon: "square",
    },
    ToolboxEntry {
        label: "复选框",
        classify: "checkbox",
        glyph: "✓",
        icon: "check_square",
    },
    ToolboxEntry {
        label: "条形码",
        classify: "barcode",
        glyph: "▥",
        icon: "bar_chart",
    },
    ToolboxEntry {
        label: "二维码",
        classify: "qrcode",
        glyph: "▦",
        icon: "grid",
    },
    ToolboxEntry {
        label: "图片",
        classify: "image",
        glyph: "▣",
        icon: "image",
    },
    ToolboxEntry {
        label: "表格",
        classify: "table",
        glyph: "⊞",
        icon: "tablet",
    },
    ToolboxEntry {
        label: "矩表",
        classify: "tablix",
        glyph: "⊟",
        icon: "columns",
    },
    ToolboxEntry {
        label: "列表",
        classify: "list",
        glyph: "☰",
        icon: "list",
    },
    ToolboxEntry {
        label: "带状列表",
        classify: "bandedlist",
        glyph: "≣",
        icon: "layout",
    },
    ToolboxEntry {
        label: "容器",
        classify: "container",
        glyph: "▭",
        icon: "box",
    },
    ToolboxEntry {
        label: "图表",
        classify: "chart",
        glyph: "◔",
        icon: "pie_chart",
    },
    ToolboxEntry {
        label: "数据条",
        classify: "bullet",
        glyph: "▬",
        icon: "sliders",
    },
    ToolboxEntry {
        label: "迷你图",
        classify: "sparkline",
        glyph: "⌇",
        icon: "trending_up",
    },
    ToolboxEntry {
        label: "目录",
        classify: "tableofcontents",
        glyph: "目",
        icon: "book",
    },
];

/// 工具箱新增结果：新增成功或表格唯一性拒绝。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddToolOutcome {
    /// 已新增组件，附带新组件下标。
    Added(usize),
    /// 模板已存在表格组件，拒绝重复添加。
    DuplicateTable,
}

/// 屏幕矩形（逻辑像素，视口坐标）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ScreenRect {
    /// 左缘。
    pub x: f32,
    /// 上缘。
    pub y: f32,
    /// 宽度。
    pub width: f32,
    /// 高度。
    pub height: f32,
}

/// 画布布局：缩放、滚动偏移（场景像素）与视口尺寸（逻辑像素）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasLayout {
    /// 画布缩放倍数（0.2～5.0）。
    pub zoom: f32,
    /// 水平滚动偏移（场景像素，等于工作区逻辑像素 × zoom 的视口起点）。
    pub scroll_x: f32,
    /// 垂直滚动偏移（场景像素）。
    pub scroll_y: f32,
    /// 视口宽度（逻辑像素）。
    pub viewport_w: f32,
    /// 视口高度（逻辑像素）。
    pub viewport_h: f32,
}

impl Default for CanvasLayout {
    /// 默认布局：100% 缩放、无滚动、空视口。
    fn default() -> Self {
        Self {
            zoom: 1.0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            viewport_w: 0.0,
            viewport_h: 0.0,
        }
    }
}

impl CanvasLayout {
    /// 创建指定缩放与视口尺寸的布局（滚动归零）。
    ///
    /// 形参 `zoom`：画布缩放倍数；
    /// 形参 `viewport`：视口宽高（逻辑像素）。
    pub fn new(zoom: f32, viewport: (f32, f32)) -> Self {
        Self {
            zoom,
            scroll_x: 0.0,
            scroll_y: 0.0,
            viewport_w: viewport.0,
            viewport_h: viewport.1,
        }
        .clamped()
    }

    /// 返回最大滚动偏移：内容场景尺寸（视口 × zoom）减去视口，负值归零。
    pub fn max_scroll(&self) -> (f32, f32) {
        let max_x = (self.viewport_w * self.zoom - self.viewport_w).max(0.0);
        let max_y = (self.viewport_h * self.zoom - self.viewport_h).max(0.0);
        (max_x, max_y)
    }

    /// 返回滚动偏移钳制到 `[0, 最大滚动]` 后的布局副本。
    pub fn clamped(mut self) -> Self {
        let (max_x, max_y) = self.max_scroll();
        self.scroll_x = if self.scroll_x.is_finite() {
            self.scroll_x.clamp(0.0, max_x)
        } else {
            0.0
        };
        self.scroll_y = if self.scroll_y.is_finite() {
            self.scroll_y.clamp(0.0, max_y)
        } else {
            0.0
        };
        self
    }

    /// 视口坐标 → 工作区逻辑像素（zoom=1 基准，等价源 `paperPane` 局部坐标）。
    ///
    /// 形参 `x`：视口 x（逻辑像素）；
    /// 形参 `y`：视口 y（逻辑像素）。
    pub fn screen_to_workspace(&self, x: f32, y: f32) -> (f32, f32) {
        if !self.zoom.is_finite() || self.zoom <= 0.0 {
            return (0.0, 0.0);
        }
        (
            (x + self.scroll_x) / self.zoom,
            (y + self.scroll_y) / self.zoom,
        )
    }

    /// 工作区逻辑像素 → 视口坐标。
    ///
    /// 形参 `x`：工作区 x（逻辑像素）；
    /// 形参 `y`：工作区 y（逻辑像素）。
    pub fn workspace_to_screen(&self, x: f32, y: f32) -> (f32, f32) {
        (x * self.zoom - self.scroll_x, y * self.zoom - self.scroll_y)
    }

    /// 纸张在视口中的屏幕矩形（纸张位置 + 纸张尺寸，按 zoom 缩放并叠加滚动偏移）。
    ///
    /// 形参 `paper`：纸张模型（left/top/width/height 毫米）。
    pub fn paper_screen_rect(&self, paper: &PrintModel) -> ScreenRect {
        let (x, y) = self.workspace_to_screen(
            geometry::mm_to_px(paper.left as f32, 1.0),
            geometry::mm_to_px(paper.top as f32, 1.0),
        );
        ScreenRect {
            x,
            y,
            width: geometry::mm_to_px(paper.width as f32, self.zoom),
            height: geometry::mm_to_px(paper.height as f32, self.zoom),
        }
    }

    /// 视口坐标 → 纸张内毫米坐标（以纸张左上为原点）。
    ///
    /// 形参 `doc`：设计器文档（纸张位置来源）；
    /// 形参 `x`：视口 x（逻辑像素）；
    /// 形参 `y`：视口 y（逻辑像素）。
    pub fn paper_mm_at_screen(&self, doc: &DesignerDoc, x: f32, y: f32) -> (f32, f32) {
        let (wx, wy) = self.screen_to_workspace(x, y);
        canvas::paper_mm_at(doc, wx, wy)
    }

    /// 返回传给画布交互状态机的视图信息（工作区逻辑尺寸 = 视口逻辑尺寸）。
    pub fn canvas_view(&self) -> CanvasView {
        CanvasView::new((self.viewport_w, self.viewport_h))
    }
}

/// 视口坐标 → 指定纸张模型的纸张内毫米坐标（支持纸张拖拽/缩放预览）。
///
/// 形参 `paper`：有效纸张模型（含预览位置/尺寸）；
/// 形参 `layout`：画布布局；
/// 形参 `x`：视口 x（逻辑像素）；
/// 形参 `y`：视口 y（逻辑像素）。
pub fn paper_mm_at_screen_on_paper(
    paper: &PrintModel,
    layout: &CanvasLayout,
    x: f32,
    y: f32,
) -> (f32, f32) {
    let (workspace_x, workspace_y) = layout.screen_to_workspace(x, y);
    let origin = (
        geometry::mm_to_px(paper.left as f32, 1.0),
        geometry::mm_to_px(paper.top as f32, 1.0),
    );
    geometry::canvas_to_paper_mm(workspace_x, workspace_y, origin, 1.0)
}

/// 选中框/框选矩形（屏幕像素）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameRect {
    /// 左缘。
    pub x: f32,
    /// 上缘。
    pub y: f32,
    /// 宽度。
    pub width: f32,
    /// 高度。
    pub height: f32,
    /// 是否为焦点组件（多选时实线强调）。
    pub focused: bool,
}

/// 缩放手柄矩形（屏幕像素）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HandleRect {
    /// 左缘。
    pub x: f32,
    /// 上缘。
    pub y: f32,
    /// 边长（等于 8 × zoom）。
    pub size: f32,
}

/// 叠层线段（屏幕像素）：吸附参考线。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineRect {
    /// 左缘。
    pub x: f32,
    /// 上缘。
    pub y: f32,
    /// 宽度。
    pub width: f32,
    /// 高度。
    pub height: f32,
}

/// 画布叠层场景：全部几何均为视口像素，Slint 直接绘制。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OverlayScene {
    /// 选中组件框（按选中顺序）。
    pub frames: Vec<FrameRect>,
    /// 单选焦点组件的 8 向缩放手柄（不可见方位已剔除）。
    pub handles: Vec<HandleRect>,
    /// 纸张右下角缩放柄（纸张选中时可见）。
    pub paper_handle: Option<HandleRect>,
    /// 橡皮筋框选矩形。
    pub marquee: Option<FrameRect>,
    /// 吸附参考线线段。
    pub guide_lines: Vec<LineRect>,
}

/// 画布内容叠层：位图无法呈现的组件占位框与变量原文。
///
/// 位图由打印引擎渲染：`needPrint != Y` 的组件被整组跳过、报表类/未知类型没有绘制规则、
/// `$P{}`/`$T{}` 在空数据下被清理。源设计器始终为每个模型创建内容节点（报表类画虚线占位框、
/// 文本族渲染蓝色 `$P{}` chip、条码按字面内容编码或降级占位框），本叠层按源语义补齐可见性。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CanvasAnnotations {
    /// 报表类/未知类型组件的占位框（源 `ComponentNodeFactory.createReportPlaceholder`）。
    pub placeholders: Vec<PlaceholderBox>,
    /// 文本族/条码二维码的原文叠层（保留 `$P{}`/`$T{}`/codeText 可见）。
    pub ghosts: Vec<GhostText>,
}

/// 报表类/未知类型占位框（视口像素，旋转后的视觉盒；叠层文字不随组件旋转）。
#[derive(Debug, Clone, PartialEq)]
pub struct PlaceholderBox {
    /// 视觉盒左缘（视口像素）。
    pub x: f32,
    /// 视觉盒上缘（视口像素）。
    pub y: f32,
    /// 视觉盒宽度（视口像素）。
    pub width: f32,
    /// 视觉盒高度（视口像素）。
    pub height: f32,
    /// 中文类型名。
    pub type_name: String,
    /// 控件标题（可为空串）。
    pub title: String,
}

/// 变量原文叠层（视口像素，旋转后的视觉盒；叠层文字不随组件旋转）。
#[derive(Debug, Clone, PartialEq)]
pub struct GhostText {
    /// 视觉盒左缘（视口像素）。
    pub x: f32,
    /// 视觉盒上缘（视口像素）。
    pub y: f32,
    /// 视觉盒宽度（视口像素）。
    pub width: f32,
    /// 视觉盒高度（视口像素）。
    pub height: f32,
    /// 展示文本（文本族已剥离 `<div>` 前缀；条码为原始 codeText）。
    pub text: String,
    /// 字体族（空串表示 Slint 默认字体）。
    pub font_family: String,
    /// 字体字号（视口像素，已按缩放折算）。
    pub font_size: f32,
    /// 字体颜色 RGBA（源默认黑色）。
    pub color: [u8; 4],
    /// 是否加粗。
    pub bold: bool,
    /// 是否斜体。
    pub italic: bool,
    /// 是否下划线。
    pub underline: bool,
    /// 水平对齐：0 左、1 中、2 右。
    pub h_align: i32,
    /// 垂直对齐：0 顶、1 中、2 底。
    pub v_align: i32,
    /// 是否为条码/二维码原文（Slint 使用小号等宽样式提示）。
    pub code: bool,
}

/// 标尺刻度（视口像素位置 + 级别）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AxisTick {
    /// 刻度毫米值。
    pub mm: i32,
    /// 刻度级别（10/5/1mm）。
    pub kind: RulerTickType,
    /// 视口像素位置（水平标尺为 x、垂直标尺为 y）。
    pub screen: f32,
}

/// 创建空白设计器文档：纸张取预填宽高（非正回退 60×50mm），并同步面板镜像。
///
/// 形参 `paper_width`：预填纸张宽度（毫米，可空）；
/// 形参 `paper_height`：预填纸张高度（毫米，可空）。
pub fn blank_template_doc(paper_width: Option<i32>, paper_height: Option<i32>) -> DesignerDoc {
    let width = paper_width
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_PAPER_WIDTH);
    let height = paper_height
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_PAPER_HEIGHT);
    let mut doc = DesignerDoc::new_blank();
    doc.paper.width = width;
    doc.paper.height = height;
    doc.panel.paper_width = width as f32;
    doc.panel.paper_height = height as f32;
    doc
}

/// 画布预览 DPI：`96 × zoom`。
///
/// 形参 `zoom`：画布缩放倍数。
pub fn render_dpi(zoom: f32) -> f32 {
    if zoom.is_finite() && zoom > 0.0 {
        PREVIEW_BASE_DPI * zoom
    } else {
        PREVIEW_BASE_DPI
    }
}

/// 页面位图尺寸（像素）：`round(毫米 × 96 × zoom ÷ 25.4)`。
///
/// 非正/非有限纸张或缩放返回 0。
///
/// 形参 `paper_mm`：纸张边长（毫米）；
/// 形参 `zoom`：画布缩放倍数。
pub fn page_px(paper_mm: f32, zoom: f32) -> u32 {
    if !paper_mm.is_finite() || paper_mm <= 0.0 || !zoom.is_finite() || zoom <= 0.0 {
        return 0;
    }
    // 与 render_preview 的页面换算一致：mm → pt（×72/25.4）→ 像素（×dpi/72）。
    java_round(paper_mm * PREVIEW_BASE_DPI * zoom / 25.4).max(0) as u32
}

/// 按纸张尺寸限制像素数的画布渲染 DPI：正常纸张/缩放下等于 `96 × zoom`，
/// 超出 [`MAX_PREVIEW_PIXELS`] 时按比例降低并向下取整，避免大纸张高倍率占用数百 MB。
///
/// 形参 `paper_w`：纸张宽度（毫米）；
/// 形参 `paper_h`：纸张高度（毫米）；
/// 形参 `zoom`：画布缩放倍数。
pub fn render_dpi_for_paper(paper_w: f32, paper_h: f32, zoom: f32) -> f32 {
    let dpi = render_dpi(zoom);
    if !paper_w.is_finite() || !paper_h.is_finite() || paper_w <= 0.0 || paper_h <= 0.0 {
        return dpi;
    }
    let pixels = |candidate: f32| -> u64 {
        let width = u64::from(page_px_from_dpi(paper_w, candidate));
        let height = u64::from(page_px_from_dpi(paper_h, candidate));
        width.saturating_mul(height)
    };
    if pixels(dpi) <= MAX_PREVIEW_PIXELS {
        return dpi;
    }
    let ratio = (MAX_PREVIEW_PIXELS as f64 / pixels(dpi) as f64).sqrt() as f32;
    let mut lowered = (dpi * ratio).max(1.0);
    while lowered > 1.0 && pixels(lowered) > MAX_PREVIEW_PIXELS {
        lowered = (lowered * 0.98).max(1.0);
    }
    lowered
}

/// 按 DPI 计算页面像素边长（与 `render_preview` 页宽 `round(pt×dpi/72)` 同口径）。
///
/// 形参 `paper_mm`：纸张边长（毫米）；
/// 形参 `dpi`：渲染 DPI。
fn page_px_from_dpi(paper_mm: f32, dpi: f32) -> u32 {
    if !paper_mm.is_finite() || paper_mm <= 0.0 || !dpi.is_finite() || dpi <= 0.0 {
        return 0;
    }
    java_round(paper_mm * dpi / 25.4).max(1) as u32
}

/// 解析面板背景色为纸张底色 RGBA：空白/非法回退白色；支持 `#RGB`/`#RRGGBB`/`#RRGGBBAA`
/// 与 `0x` 前缀十六进制（对齐源 `DesignerCanvasPane.paperFillColor()` 的 `Color.web` 口径子集）。
///
/// 形参 `panel`：面板级属性（`bg_color` 来源）。
pub fn paper_fill_rgba(panel: &PrintPanel) -> [u8; 4] {
    let Some(raw) = panel.bg_color.as_deref() else {
        return PAPER_FILL_WHITE;
    };
    if java_is_blank(raw) {
        return PAPER_FILL_WHITE;
    }
    parse_web_hex(java_trim(raw)).unwrap_or(PAPER_FILL_WHITE)
}

/// 解析 `#RGB`/`#RRGGBB`/`#RRGGBBAA` 或 `0x` 前缀颜色为 RGBA（工具栏色块/纸张底色共用）。
///
/// 形参 `text`：颜色文本（允许 Java 空白包裹）。
pub fn parse_color_rgba(text: &str) -> Option<[u8; 4]> {
    parse_web_hex(java_trim(text))
}

/// 解析 `#RGB`/`#RRGGBB`/`#RRGGBBAA` 或 `0x` 前缀的十六进制颜色为 RGBA。
///
/// 形参 `text`：已去除 Java 空白的颜色文本。
fn parse_web_hex(text: &str) -> Option<[u8; 4]> {
    let hex = text
        .strip_prefix('#')
        .or_else(|| text.strip_prefix("0x"))
        .or_else(|| text.strip_prefix("0X"))?;
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let digit = |index: usize| -> Option<u8> {
        let byte = hex.as_bytes().get(index)?;
        char::from(*byte).to_digit(16).map(|value| value as u8)
    };
    match hex.len() {
        3 => Some([digit(0)? * 17, digit(1)? * 17, digit(2)? * 17, 255]),
        6 => Some([
            digit(0)? * 16 + digit(1)?,
            digit(2)? * 16 + digit(3)?,
            digit(4)? * 16 + digit(5)?,
            255,
        ]),
        8 => Some([
            digit(0)? * 16 + digit(1)?,
            digit(2)? * 16 + digit(3)?,
            digit(4)? * 16 + digit(5)?,
            digit(6)? * 16 + digit(7)?,
        ]),
        _ => None,
    }
}

/// 构造画布渲染用的面板副本：`[纸张] + 组件` 按序写回 `modelList` 并重排 zIndex，
/// 纸张宽高同步为纸模型值；打印属性收敛为「单张标签」口径（页尺寸=纸张、1×1 槽位、
/// 零页边距、方向 0、面板缩放 1），与设计器画布的单纸张呈现一致。入参文档不被修改。
///
/// 可见性对齐源设计器（每个模型都建内容节点）：强制 `needPrint=Y` 使眼睛关闭的组件仍在
/// 画布显示；表格内组件（`inTable`）脱离表格合成按独立节点绘制（源画布同样逐个模型绘制）；
/// 文本族/条码中带 `$P{}`/`$T{}` 的内容清空后由 [`canvas_annotations`] 原文叠层呈现，
/// 避免打印引擎在空数据下把占位符清理为空。
///
/// 形参 `doc`：设计器文档。
pub fn render_panel(doc: &DesignerDoc) -> PrintPanel {
    let page_width = doc.paper.width as f32;
    let page_height = doc.paper.height as f32;
    let mut panel = doc.panel.clone();
    panel.paper_width = page_width;
    panel.paper_height = page_height;
    // 画布展示单个标签本体：打印排版用的面板缩放、页边距、行列拼版与旋转都不参与画布。
    panel.paper_scale = 1;
    let mut attribute = panel.print_attribute.take().unwrap_or_default();
    attribute.print_paper_width = Some(page_width);
    attribute.print_paper_height = Some(page_height);
    attribute.print_orientation = Some("0".to_owned());
    attribute.print_left_margin = Some(0);
    attribute.print_right_margin = Some(0);
    attribute.print_top_margin = Some(0);
    attribute.print_bottom_margin = Some(0);
    attribute.print_paper_col_num = Some(1);
    attribute.print_paper_row_num = Some(1);
    attribute.print_paper_col_margin = Some(0);
    attribute.print_paper_row_margin = Some(0);
    panel.print_attribute = Some(attribute);
    let mut models = Vec::with_capacity(doc.models.len() + 1);
    let mut paper = doc.paper.clone();
    paper.z_index = 1;
    models.push(paper);
    for (index, model) in doc.models.iter().enumerate() {
        let mut model = model.clone();
        model.z_index = index as i32 + 2;
        model.need_print = Some("Y".to_owned());
        model.in_table = false;
        if has_placeholder_token(model.code_text.as_deref()) {
            // 占位符原文由叠层绘制；打印引擎在空数据下会清理占位符，位图保持空白。
            model.code_text = None;
            model.pre_value = None;
        }
        models.push(model);
    }
    panel.model_list = Some(models);
    panel
}

/// 在画布上按视口坐标拾取按下目标（滚动/缩放换算后交给 `canvas::pick_target`）。
///
/// 形参 `doc`：设计器文档；
/// 形参 `selection`：当前选中集；
/// 形参 `layout`：画布布局；
/// 形参 `x`：视口 x（逻辑像素）；
/// 形参 `y`：视口 y（逻辑像素）。
pub fn target_at_screen(
    doc: &DesignerDoc,
    selection: &DesignerSelection,
    layout: &CanvasLayout,
    x: f32,
    y: f32,
) -> CanvasTarget {
    let (workspace_x, workspace_y) = layout.screen_to_workspace(x, y);
    canvas::pick_target(doc, selection, workspace_x, workspace_y)
}

/// 吸附游标十字：指针在纸张内且存在参考线时返回两条互相垂直的短线段（屏幕像素）。
///
/// 形参 `paper`：有效纸张模型（含预览位置/尺寸）；
/// 形参 `layout`：画布布局；
/// 形参 `pointer`：指针视口坐标（逻辑像素）。
pub fn cursor_cross_lines(
    paper: &PrintModel,
    layout: &CanvasLayout,
    pointer: (f32, f32),
) -> Vec<LineRect> {
    let (x_mm, y_mm) = paper_mm_at_screen_on_paper(paper, layout, pointer.0, pointer.1);
    if !x_mm.is_finite()
        || !y_mm.is_finite()
        || x_mm < 0.0
        || y_mm < 0.0
        || x_mm > paper.width as f32
        || y_mm > paper.height as f32
    {
        return Vec::new();
    }
    let half = geometry::mm_to_px(CURSOR_MARK_MM / 2.0, layout.zoom);
    let thickness = GUIDE_THICKNESS_PX;
    vec![
        LineRect {
            x: pointer.0 - half,
            y: pointer.1 - thickness / 2.0,
            width: half * 2.0,
            height: thickness,
        },
        LineRect {
            x: pointer.0 - thickness / 2.0,
            y: pointer.1 - half,
            width: thickness,
            height: half * 2.0,
        },
    ]
}

/// 计算画布叠层几何（选中框、8 柄、纸张柄、框选、参考线），使用交互预览覆盖文档几何。
///
/// 形参 `doc`：设计器文档；
/// 形参 `selection`：当前选中集；
/// 形参 `interaction`：画布交互状态机（拖拽/缩放/纸张手势预览）；
/// 形参 `layout`：画布布局。
pub fn overlay_scene(
    doc: &DesignerDoc,
    selection: &DesignerSelection,
    interaction: &CanvasInteraction,
    layout: &CanvasLayout,
) -> OverlayScene {
    let paper = effective_paper(doc, interaction);
    let paper_rect = layout.paper_screen_rect(&paper);
    let mut scene = OverlayScene::default();

    for &index in selection.models().indices() {
        let Some(model) = effective_model(doc, interaction, index) else {
            continue;
        };
        let rect = mm_rect_to_screen(geometry::visual_bounds(&model), &paper, layout);
        scene.frames.push(FrameRect {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            focused: is_focused_model(selection, index),
        });
    }

    // 8 柄只属于单选非纸张组件；柄中心严格落在纸张内才可见（对齐画布拾取规则）。
    if !selection.paper()
        && selection.models().len() == 1
        && let Some(index) = selection.focus_model()
        && let Some(model) = effective_model(doc, interaction, index)
    {
        let visual = geometry::visual_bounds(&model);
        let paper_w_px = geometry::mm_to_px(paper.width as f32, 1.0);
        let paper_h_px = geometry::mm_to_px(paper.height as f32, 1.0);
        for handle in [
            Handle::NW,
            Handle::N,
            Handle::NE,
            Handle::E,
            Handle::SE,
            Handle::S,
            Handle::SW,
            Handle::W,
        ] {
            let rect = canvas::handle_rect_px(visual, handle);
            let center_x = rect.0 + canvas::HANDLE_MARGIN_PX;
            let center_y = rect.1 + canvas::HANDLE_MARGIN_PX;
            if center_x > 0.0 && center_x < paper_w_px && center_y > 0.0 && center_y < paper_h_px {
                let screen = paper_local_rect_to_screen(rect, &paper, layout);
                scene.handles.push(HandleRect {
                    x: screen.x,
                    y: screen.y,
                    size: screen.width,
                });
            }
        }
    }

    if selection.paper() {
        let handle_x = geometry::mm_to_px(paper.width as f32, 1.0) - canvas::HANDLE_MARGIN_PX;
        let handle_y = geometry::mm_to_px(paper.height as f32, 1.0) - canvas::HANDLE_MARGIN_PX;
        let screen = paper_local_rect_to_screen(
            (
                handle_x,
                handle_y,
                canvas::HANDLE_SIZE_PX,
                canvas::HANDLE_SIZE_PX,
            ),
            &paper,
            layout,
        );
        scene.paper_handle = Some(HandleRect {
            x: screen.x,
            y: screen.y,
            size: screen.width,
        });
    }

    if let Some(marquee) = interaction.marquee_rect() {
        scene.marquee = Some(FrameRect {
            x: marquee.left * layout.zoom - layout.scroll_x,
            y: marquee.top * layout.zoom - layout.scroll_y,
            width: marquee.width * layout.zoom,
            height: marquee.height * layout.zoom,
            focused: false,
        });
    }

    for guide in interaction.guides() {
        let position = geometry::mm_to_px(guide.position_mm, layout.zoom);
        scene.guide_lines.push(match guide.axis {
            Axis::Vertical => LineRect {
                x: paper_rect.x + position,
                y: paper_rect.y,
                width: GUIDE_THICKNESS_PX,
                height: paper_rect.height,
            },
            Axis::Horizontal => LineRect {
                x: paper_rect.x,
                y: paper_rect.y + position,
                width: paper_rect.width,
                height: GUIDE_THICKNESS_PX,
            },
        });
    }
    scene
}

/// 报表类 classify（源 `ComponentNodeFactory` 占位框分支，table 在 Rust 位图中真实渲染）。
pub const REPORT_PLACEHOLDER_CLASSIFIES: [&str; 10] = [
    "richtext",
    "checkbox",
    "tablix",
    "list",
    "bandedlist",
    "container",
    "chart",
    "bullet",
    "sparkline",
    "tableofcontents",
];

/// 判断组件是否由打印引擎在画布位图中真实绘制。
///
/// 文本族与条码在带占位符时改由原文叠层呈现，但仍有位图背景/边框等视觉；
/// 报表类与未知 classify 没有引擎绘制规则，由占位框叠层保底可见。
///
/// 形参 `classify`：组件分类（可为 None）。
pub fn is_renderable_classify(classify: Option<&str>) -> bool {
    matches!(
        classify,
        Some(
            "text"
                | "varText"
                | "box"
                | "circleRectangle"
                | "circle"
                | "ellipse"
                | "triangle"
                | "diamond"
                | "line"
                | "breakeLine"
                | "arrow"
                | "barcode"
                | "qrcode"
                | "image"
                | "table"
        )
    )
}

/// 判断文本/条码内容是否含 `$P{...}` 或 `$T{...}` 占位符。
///
/// 形参 `text`：待检查文本（可为 None）。
pub fn has_placeholder_token(text: Option<&str>) -> bool {
    text.is_some_and(|text| text.contains("$P{") || text.contains("$T{"))
}

/// 计算画布内容叠层：报表类占位框与占位符原文。
///
/// 使用交互预览中的有效几何（拖拽/缩放中的组件跟随预览），与选中框/参考线同一坐标系。
///
/// 形参 `doc`：设计器文档；
/// 形参 `interaction`：画布交互状态机（预览几何覆盖文档）；
/// 形参 `layout`：画布布局。
pub fn canvas_annotations(
    doc: &DesignerDoc,
    interaction: &CanvasInteraction,
    layout: &CanvasLayout,
) -> CanvasAnnotations {
    let paper = effective_paper(doc, interaction);
    let mut annotations = CanvasAnnotations::default();
    for index in 0..doc.models.len() {
        let Some(model) = effective_model(doc, interaction, index) else {
            continue;
        };
        let classify = model.classify.as_deref();
        let rect = mm_rect_to_screen(geometry::visual_bounds(&model), &paper, layout);
        if !is_renderable_classify(classify) {
            annotations.placeholders.push(PlaceholderBox {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
                type_name: match classify {
                    Some(classify) => toolbox::type_name(classify).to_owned(),
                    None => String::new(),
                },
                title: model.title.clone().unwrap_or_default(),
            });
            continue;
        }
        if !has_placeholder_token(model.code_text.as_deref()) {
            continue;
        }
        let (text, code) = match classify {
            Some("barcode" | "qrcode") => (model.code_text.clone().unwrap_or_default(), true),
            _ => (text_display_content(&model), false),
        };
        let color = model
            .font_color
            .as_deref()
            .and_then(parse_web_hex)
            .unwrap_or([0, 0, 0, 255]);
        annotations.ghosts.push(GhostText {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
            text,
            font_family: model.font_family.clone().unwrap_or_default(),
            font_size: if code {
                12.0 * layout.zoom
            } else {
                model.font_size.max(1.0) * layout.zoom
            },
            color,
            bold: model.font_bold,
            italic: model.font_italic,
            underline: model.font_underline,
            h_align: match model.font_align.as_deref() {
                Some("center") => 1,
                Some("right") => 2,
                _ => 0,
            },
            v_align: match model.font_v_align.as_deref() {
                Some("center") => 1,
                Some("bottom") => 2,
                _ => 0,
            },
            code,
        });
    }
    annotations
}

/// 网格线视口位置：返回（垂直线 x 列表、水平线 y 列表）。
///
/// 面板 `gridShow=0` 时不画线；`gridSize` 非正回退 5mm。
///
/// 形参 `panel`：面板级属性（网格显示与间距）；
/// 形参 `layout`：画布布局。
pub fn grid_lines(panel: &PrintPanel, layout: &CanvasLayout) -> (Vec<f32>, Vec<f32>) {
    if panel.grid_show == 0 {
        return (Vec::new(), Vec::new());
    }
    let step = geometry::grid_step_mm(panel.grid_size) as f32;
    let start_x = geometry::px_to_mm(layout.scroll_x, layout.zoom);
    let end_x = start_x + geometry::px_to_mm(layout.viewport_w, layout.zoom);
    let start_y = geometry::px_to_mm(layout.scroll_y, layout.zoom);
    let end_y = start_y + geometry::px_to_mm(layout.viewport_h, layout.zoom);
    (
        axis_grid_lines(start_x, end_x, step, layout, true),
        axis_grid_lines(start_y, end_y, step, layout, false),
    )
}

/// 标尺可见刻度：水平轴取滚动 x 与视口宽，垂直轴取滚动 y 与视口高。
///
/// 形参 `layout`：画布布局；
/// 形参 `horizontal`：true 为水平标尺（x），false 为垂直标尺（y）。
pub fn ruler_axis_ticks(layout: &CanvasLayout, horizontal: bool) -> Vec<AxisTick> {
    if !layout.zoom.is_finite() || layout.zoom <= 0.0 {
        return Vec::new();
    }
    let (scroll, viewport) = if horizontal {
        (layout.scroll_x, layout.viewport_w)
    } else {
        (layout.scroll_y, layout.viewport_h)
    };
    let start_mm = geometry::px_to_mm(scroll, layout.zoom);
    let end_mm = start_mm + geometry::px_to_mm(viewport, layout.zoom);
    let ticks = geometry::ruler_ticks(start_mm, end_mm);
    // 极端缩放/大视口下按 1/2/5/10/20… 阶梯抽稀刻度：步长均整除 10，保证大刻度标签保留。
    const STRIDES: [usize; 15] = [
        1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 2000, 5000, 10000, 20000, 50000,
    ];
    let stride = STRIDES
        .iter()
        .copied()
        .find(|stride| ticks.len().div_ceil(*stride) <= MAX_RULER_TICKS)
        .unwrap_or(50000);
    ticks
        .into_iter()
        .filter(|tick| tick.mm.rem_euclid(stride as i32) == 0)
        .filter_map(|tick| {
            let screen = geometry::mm_to_px(tick.mm as f32, layout.zoom) - scroll;
            if screen >= -1.0 && screen <= viewport + 1.0 {
                Some(AxisTick {
                    mm: tick.mm,
                    kind: tick.kind,
                    screen,
                })
            } else {
                None
            }
        })
        .collect()
}

/// 缩小后重新吸附纸张到新的可视边缘（源 `rescrapePaperToEdge`）：仅缩小且纸张原本贴右/下边时移动。
///
/// 形参 `paper`：纸张模型（left/top/width/height 毫米）；
/// 形参 `viewport`：视口宽高（逻辑像素）；
/// 形参 `old_zoom`：缩放前倍数；
/// 形参 `new_zoom`：缩放后倍数。
///
/// 返回重算后的 `(left, top)`（可能与原值相同，由调用方等值短路）；未缩小或输入无效返回 `None`。
pub fn rescraped_paper(
    paper: &PrintModel,
    viewport: (f32, f32),
    old_zoom: f32,
    new_zoom: f32,
) -> Option<(i32, i32)> {
    if !old_zoom.is_finite()
        || !new_zoom.is_finite()
        || old_zoom <= 0.0
        || new_zoom <= 0.0
        || !viewport.0.is_finite()
        || !viewport.1.is_finite()
        || viewport.0 <= 0.0
        || viewport.1 <= 0.0
        || new_zoom >= old_zoom
    {
        return None;
    }
    // 边界与源一致：zoom<1 按可见视口换算，zoom>=1 按工作区换算。
    let old_bound_w = geometry::px_to_mm(viewport.0, old_zoom.min(1.0));
    let old_bound_h = geometry::px_to_mm(viewport.1, old_zoom.min(1.0));
    let new_bound_w = geometry::px_to_mm(viewport.0, new_zoom.min(1.0));
    let new_bound_h = geometry::px_to_mm(viewport.1, new_zoom.min(1.0));
    let width = paper.width as f32;
    let height = paper.height as f32;
    // 边缘容差：拖到最右/最下时整数坐标与边界差值不足 1mm。
    const TOLERANCE_MM: f32 = 1.0;
    let mut left = paper.left as f32;
    let mut top = paper.top as f32;
    if left + width >= old_bound_w - TOLERANCE_MM {
        left = java_round(new_bound_w - width) as f32;
    }
    if top + height >= old_bound_h - TOLERANCE_MM {
        top = java_round(new_bound_h - height) as f32;
    }
    left = java_round(left.max(0.0).min((new_bound_w - width).max(0.0))) as f32;
    top = java_round(top.max(0.0).min((new_bound_h - height).max(0.0))) as f32;
    Some((left as i32, top as i32))
}

/// Slint 滚轮增量 → Ctrl+滚轮缩放方向：负值（向上滚）放大、正值缩小、0 不缩放。
///
/// 形参 `slint_delta_y`：Slint `PointerScrollEvent.delta-y`（正值表示向下滚动）。
pub fn wheel_zoom_factor(slint_delta_y: f32) -> Option<f32> {
    if !slint_delta_y.is_finite() || slint_delta_y == 0.0 {
        return None;
    }
    if slint_delta_y < 0.0 {
        Some(ZOOM_STEP)
    } else {
        Some(ZOOM_OUT_STEP)
    }
}

/// 在上下文中新增工具箱控件：默认几何/内容 + 选中新组件，一次撤销项；表格全局唯一。
///
/// 形参 `ctx`：设计器上下文（可编辑状态由调用方保证）；
/// 形参 `classify`：工具箱条目 classify。
pub fn add_tool_model(
    ctx: &mut DesignerContext,
    classify: &str,
) -> Result<AddToolOutcome, AppError> {
    // 表格绑定面板级表结构（表头/表数据/行列），多表格会让打印链数据源歧义。
    if classify == "table"
        && ctx
            .doc()
            .models
            .iter()
            .any(|model| model.classify.as_deref() == Some("table"))
    {
        return Ok(AddToolOutcome::DuplicateTable);
    }
    let model = toolbox::create_default_model(classify, ToolboxDefaults::default());
    let index = ctx.doc().models.len();
    ctx.run_edit(move |doc, selection| {
        doc.models.push(model);
        let count = doc.models.len();
        selection.select_only(index, count);
        Ok(())
    })?;
    Ok(AddToolOutcome::Added(index))
}

/// 判断选中焦点是否为指定组件下标。
///
/// 形参 `selection`：选中集；
/// 形参 `index`：组件下标。
fn is_focused_model(selection: &DesignerSelection, index: usize) -> bool {
    selection.focus() == Some(SelectionFocus::Model(index))
}

/// 有效纸张模型：纸张手势期间取预览值，否则取文档纸张。
///
/// 形参 `doc`：设计器文档；
/// 形参 `interaction`：画布交互状态机。
pub fn effective_paper(doc: &DesignerDoc, interaction: &CanvasInteraction) -> PrintModel {
    interaction
        .paper_preview()
        .cloned()
        .unwrap_or_else(|| doc.paper.clone())
}

/// 有效组件模型：缩放预览优先；拖拽预览覆盖 left/top；否则取文档模型。
///
/// 形参 `doc`：设计器文档；
/// 形参 `interaction`：画布交互状态机；
/// 形参 `index`：组件下标。
fn effective_model(
    doc: &DesignerDoc,
    interaction: &CanvasInteraction,
    index: usize,
) -> Option<PrintModel> {
    if interaction.resize_focus() == Some(index)
        && let Some(preview) = interaction.resize_preview()
    {
        return Some(preview.clone());
    }
    if let Some(members) = interaction.drag_members()
        && let Some(member) = members.iter().find(|member| member.index == index)
    {
        let mut model = member.original.clone();
        model.left = member.left;
        model.top = member.top;
        return Some(model);
    }
    doc.models.get(index).cloned()
}

/// 视觉包围盒 → 视口矩形：叠加纸张左上偏移、按 zoom 缩放并减去滚动偏移。
///
/// 形参 `visual`：组件视觉包围盒（毫米，相对纸张左上）；
/// 形参 `paper`：有效纸张模型；
/// 形参 `layout`：画布布局。
fn mm_rect_to_screen(visual: Bounds, paper: &PrintModel, layout: &CanvasLayout) -> ScreenRect {
    let origin_x = geometry::mm_to_px(paper.left as f32, 1.0);
    let origin_y = geometry::mm_to_px(paper.top as f32, 1.0);
    let (x, y) = layout.workspace_to_screen(
        origin_x + geometry::mm_to_px(visual.left, 1.0),
        origin_y + geometry::mm_to_px(visual.top, 1.0),
    );
    ScreenRect {
        x,
        y,
        width: geometry::mm_to_px(visual.width, layout.zoom),
        height: geometry::mm_to_px(visual.height, layout.zoom),
    }
}

/// 纸张局部逻辑像素矩形 → 视口矩形（手柄/纸张柄共用）。
///
/// 形参 `rect`：纸张局部矩形 `(x, y, width, height)`（zoom=1 逻辑像素）；
/// 形参 `paper`：有效纸张模型；
/// 形参 `layout`：画布布局。
fn paper_local_rect_to_screen(
    rect: (f32, f32, f32, f32),
    paper: &PrintModel,
    layout: &CanvasLayout,
) -> ScreenRect {
    let origin_x = geometry::mm_to_px(paper.left as f32, 1.0);
    let origin_y = geometry::mm_to_px(paper.top as f32, 1.0);
    let (x, y) = layout.workspace_to_screen(origin_x + rect.0, origin_y + rect.1);
    ScreenRect {
        x,
        y,
        width: rect.2 * layout.zoom,
        height: rect.3 * layout.zoom,
    }
}

/// 生成单轴网格线位置（视口像素）。
///
/// 形参 `start_mm`：可见范围起点（毫米）；
/// 形参 `end_mm`：可见范围终点（毫米）；
/// 形参 `step_mm`：网格间距（毫米，正数）；
/// 形参 `layout`：画布布局（含该轴滚动偏移与视口尺寸）；
/// 形参 `horizontal`：true 为水平轴（x 与视口宽），false 为垂直轴。
fn axis_grid_lines(
    start_mm: f32,
    end_mm: f32,
    step_mm: f32,
    layout: &CanvasLayout,
    horizontal: bool,
) -> Vec<f32> {
    if !start_mm.is_finite() || !end_mm.is_finite() || step_mm <= 0.0 {
        return Vec::new();
    }
    let first = (start_mm / step_mm).floor() * step_mm;
    let last = (end_mm / step_mm).ceil() * step_mm;
    let mut eff_step = step_mm;
    let count = ((last - first) / step_mm).round() as i64 + 1;
    if count <= 0 {
        return Vec::new();
    }
    // 极端缩放/4K 视口下抽稀网格，避免把上万个矩形塞进 Slint 模型。
    if count as usize > MAX_GRID_LINES {
        let factor = (count as usize).div_ceil(MAX_GRID_LINES) as f32;
        eff_step = step_mm * factor;
    }
    let (scroll, viewport) = if horizontal {
        (layout.scroll_x, layout.viewport_w)
    } else {
        (layout.scroll_y, layout.viewport_h)
    };
    let mut lines = Vec::with_capacity(MAX_GRID_LINES.min(count as usize) + 1);
    let mut mm = (start_mm / eff_step).floor() * eff_step;
    while mm <= end_mm + eff_step * 0.5 {
        let pos = geometry::mm_to_px(mm, layout.zoom) - scroll;
        // 只保留视口内（含半像素边缘）的线，避免把不可见线段塞进 Slint 模型。
        if pos >= -1.0 && pos <= viewport + 1.0 {
            lines.push(pos);
        }
        mm += eff_step;
    }
    lines
}

#[cfg(test)]
mod tests {
    use ol_core::javacompat::floatdec::java_round;
    use ol_core::print::context::PdfPrintContext;
    use ol_core::print::model::{PrintAttribute, PrintModel, PrintPanel};
    use ol_print::fonts::{FontConfig, FontRegistry};
    use ol_print::preview::{render_preview, render_preview_with_background};

    use super::{
        AddToolOutcome, CanvasLayout, TOOLBOX_ENTRIES, add_tool_model, blank_template_doc,
        canvas_annotations, grid_lines, overlay_scene, page_px, paper_fill_rgba, render_dpi,
        render_dpi_for_paper, render_panel, rescraped_paper, ruler_axis_ticks, target_at_screen,
        wheel_zoom_factor,
    };
    use crate::designer::canvas::{
        CanvasEvent, CanvasInteraction, CanvasTarget, CanvasView, Modifiers, handle_rect_px,
        paper_handle_rect_px,
    };
    use crate::designer::context::DesignerContext;
    use crate::designer::geometry::{self, RulerTickType, mm_to_px};
    use crate::designer::model::DesignerDoc;
    use crate::designer::snap::Axis;
    use crate::designer::toolbox::TOOLBOX_CLASSIFIES;

    /// 毫米/像素断言容差。
    const EPS: f32 = 1e-3;

    /// 断言浮点接近。
    ///
    /// 形参 `actual`：实际值；
    /// 形参 `expected`：期望值。
    fn close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < EPS,
            "actual={actual} expected={expected}"
        );
    }

    /// 构造带纸张宽高的设计器文档。
    ///
    /// 形参 `models`：纸张之外的组件；
    /// 形参 `paper_w`：纸张宽度（毫米）；
    /// 形参 `paper_h`：纸张高度（毫米）；
    /// 形参 `paper_left`：纸张左偏移（毫米）；
    /// 形参 `paper_top`：纸张上偏移（毫米）。
    fn doc_with(
        models: Vec<PrintModel>,
        paper_w: i32,
        paper_h: i32,
        paper_left: i32,
        paper_top: i32,
    ) -> DesignerDoc {
        let mut panel = PrintPanel {
            paper_width: paper_w as f32,
            paper_height: paper_h as f32,
            ..PrintPanel::default()
        };
        panel.model_list = Some(models.clone());
        DesignerDoc {
            panel,
            paper: PrintModel {
                classify: Some("paper".to_owned()),
                left: paper_left,
                top: paper_top,
                width: paper_w,
                height: paper_h,
                ..PrintModel::default()
            },
            models,
        }
    }

    /// 构造组件。
    ///
    /// 形参 `classify`：分类；
    /// 形参 `left`：左（毫米）；
    /// 形参 `top`：上（毫米）；
    /// 形参 `width`：宽（毫米）；
    /// 形参 `height`：高（毫米）；
    /// 形参 `rotate`：旋转角（度）。
    fn model(
        classify: &str,
        left: i32,
        top: i32,
        width: i32,
        height: i32,
        rotate: i32,
    ) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            title: Some(classify.to_owned()),
            left,
            top,
            width,
            height,
            rotate,
            ..PrintModel::default()
        }
    }

    #[test]
    fn should_expose_source_layout_metrics_and_toolbox_order() {
        assert_eq!(super::DEFAULT_WIDTH_PX, 1100.0);
        assert_eq!(super::DEFAULT_HEIGHT_PX, 640.0);
        assert_eq!(super::LEFT_PANEL_WIDTH_PX, 218.0);
        assert_eq!(super::RIGHT_PANEL_WIDTH_PX, 240.0);
        assert_eq!(super::RULER_SIZE_PX, 20.0);
        assert_eq!(super::RULER_FONT_SIZE_PX, 9.0);
        assert_eq!(super::STATUS_BAR_HEIGHT_PX, 28.0);
        assert_eq!(TOOLBOX_ENTRIES.len(), 19);
        let labels: Vec<&str> = TOOLBOX_ENTRIES.iter().map(|entry| entry.label).collect();
        assert_eq!(
            labels,
            vec![
                "文本框",
                "富文本",
                "线条",
                "波浪线",
                "箭头",
                "图形",
                "复选框",
                "条形码",
                "二维码",
                "图片",
                "表格",
                "矩表",
                "列表",
                "带状列表",
                "容器",
                "图表",
                "数据条",
                "迷你图",
                "目录"
            ]
        );
        assert_eq!(
            TOOLBOX_ENTRIES
                .iter()
                .map(|entry| entry.classify)
                .collect::<Vec<_>>(),
            TOOLBOX_CLASSIFIES.to_vec()
        );
    }

    #[test]
    fn should_compute_render_dpi_and_page_pixels() {
        assert_eq!(render_dpi(1.0), 96.0);
        assert_eq!(render_dpi(2.0), 192.0);
        assert_eq!(page_px(60.0, 1.0), 227);
        assert_eq!(page_px(50.0, 1.0), 189);
        assert_eq!(page_px(60.0, 2.0), 454);
        assert_eq!(page_px(50.0, 2.0), 378);
        assert_eq!(page_px(60.0, 0.5), 113);
        assert_eq!(page_px(50.0, 0.5), 94);
        assert_eq!(page_px(33.0, 1.0), 125);
        assert_eq!(page_px(0.0, 1.0), 0);
        assert_eq!(page_px(60.0, 0.0), 0);
        assert_eq!(page_px(f32::NAN, 1.0), 0);
    }

    #[test]
    fn should_cap_render_dpi_for_large_paper_and_high_zoom() {
        assert_eq!(render_dpi_for_paper(60.0, 50.0, 1.0), 96.0);
        assert_eq!(render_dpi_for_paper(60.0, 50.0, 5.0), 480.0);
        let capped = render_dpi_for_paper(210.0, 297.0, 5.0);
        assert!(capped < 480.0, "A4@5x 超出像素上限应降低 DPI");
        let width = u64::from(super::page_px_from_dpi(210.0, capped));
        let height = u64::from(super::page_px_from_dpi(297.0, capped));
        assert!(width * height <= super::MAX_PREVIEW_PIXELS);
    }

    #[test]
    fn should_parse_paper_fill_from_panel_bg_color() {
        let panel = |bg: Option<&str>| PrintPanel {
            bg_color: bg.map(str::to_owned),
            ..PrintPanel::default()
        };
        assert_eq!(paper_fill_rgba(&panel(None)), super::PAPER_FILL_WHITE);
        assert_eq!(paper_fill_rgba(&panel(Some("  "))), super::PAPER_FILL_WHITE);
        assert_eq!(
            paper_fill_rgba(&panel(Some("#FFFFFF"))),
            [255, 255, 255, 255]
        );
        assert_eq!(paper_fill_rgba(&panel(Some("#000000"))), [0, 0, 0, 255]);
        assert_eq!(paper_fill_rgba(&panel(Some("#f00"))), [255, 0, 0, 255]);
        assert_eq!(
            paper_fill_rgba(&panel(Some(" #ff000080 "))),
            [255, 0, 0, 128]
        );
        assert_eq!(paper_fill_rgba(&panel(Some("0x00FF00"))), [0, 255, 0, 255]);
        assert_eq!(
            paper_fill_rgba(&panel(Some("not-a-color"))),
            super::PAPER_FILL_WHITE
        );
        assert_eq!(
            paper_fill_rgba(&panel(Some("#12"))),
            super::PAPER_FILL_WHITE
        );
        assert_eq!(
            paper_fill_rgba(&panel(Some("#GGGGGG"))),
            super::PAPER_FILL_WHITE
        );
    }

    #[test]
    fn should_build_render_panel_with_paper_first_and_synced_attributes() {
        let mut doc = doc_with(
            vec![
                model("text", 10, 5, 10, 10, 0),
                model("box", 20, 10, 5, 5, 0),
            ],
            80,
            60,
            0,
            0,
        );
        doc.models[0].z_index = 99;
        doc.panel.print_attribute = Some(PrintAttribute {
            print_paper_width: Some(100.0),
            print_paper_height: Some(120.0),
            print_copy_num: Some(3),
            ..PrintAttribute::default()
        });

        let panel = render_panel(&doc);
        let models = panel.model_list.as_ref().expect("应写入模型列表");
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].classify.as_deref(), Some("paper"));
        assert_eq!((models[0].width, models[0].height), (80, 60));
        assert_eq!(models[0].z_index, 1);
        assert_eq!(models[1].classify.as_deref(), Some("text"));
        assert_eq!(models[1].z_index, 2);
        assert_eq!(models[2].classify.as_deref(), Some("box"));
        assert_eq!(models[2].z_index, 3);
        assert_eq!(panel.paper_width, 80.0);
        assert_eq!(panel.paper_height, 60.0);
        let attribute = panel.print_attribute.as_ref().expect("打印属性应保留");
        assert_eq!(attribute.print_paper_width, Some(80.0));
        assert_eq!(attribute.print_paper_height, Some(60.0));
        assert_eq!(attribute.print_copy_num, Some(3), "其他打印属性保持不变");
        assert_eq!(
            attribute.print_orientation.as_deref(),
            Some("0"),
            "画布预览不受打印方向旋转影响"
        );
        assert_eq!(
            (
                attribute.print_left_margin,
                attribute.print_top_margin,
                attribute.print_right_margin,
                attribute.print_bottom_margin
            ),
            (Some(0), Some(0), Some(0), Some(0)),
            "画布预览不带页边距"
        );
        assert_eq!(
            (attribute.print_paper_col_num, attribute.print_paper_row_num),
            (Some(1), Some(1)),
            "画布预览为单张标签"
        );
        assert_eq!(panel.paper_scale, 1, "画布预览按 100% 呈现标签");
        // 入参文档不被修改：仅渲染副本同步。
        assert_eq!(doc.models[0].z_index, 99);
        assert_eq!(doc.panel.paper_width, 80.0);
        assert_eq!(
            doc.panel
                .print_attribute
                .as_ref()
                .and_then(|attribute| attribute.print_paper_width),
            Some(100.0)
        );
    }

    #[test]
    fn should_force_canvas_components_visible_and_blank_placeholder_content() {
        let mut doc = doc_with(
            vec![
                model("text", 10, 5, 10, 10, 0),
                model("table", 20, 10, 5, 5, 0),
            ],
            80,
            60,
            0,
            0,
        );
        doc.models[0].need_print = Some("N".to_owned());
        doc.models[0].code_text = Some("<div>$P{code}</div>".to_owned());
        doc.models[1].in_table = true;
        let panel = render_panel(&doc);
        let models = panel.model_list.as_ref().expect("应写入模型列表");
        assert_eq!(
            models[1].need_print.as_deref(),
            Some("Y"),
            "眼睛关闭的组件在画布仍应显示（源始终创建内容节点）"
        );
        assert!(!models[2].in_table, "表格内组件按独立节点绘制");
        assert_eq!(
            models[1].code_text, None,
            "含占位符的文本由原文叠层呈现，位图不再按空数据清理"
        );
        assert_eq!(
            doc.models[0].code_text.as_deref(),
            Some("<div>$P{code}</div>"),
            "入参文档不被修改"
        );
    }

    #[test]
    fn should_annotate_report_placeholders_and_placeholder_text() {
        let mut text = model("text", 5, 5, 20, 5, 0);
        text.code_text = Some("<div>编号：$P{code}</div>".to_owned());
        let mut barcode = model("barcode", 30, 30, 15, 10, 90);
        barcode.code_text = Some("$P{code}".to_owned());
        let plain = model("text", 0, 0, 5, 5, 0);
        let report = model("richtext", 10, 10, 20, 10, 0);
        let doc = doc_with(
            vec![
                text,
                barcode,
                plain,
                report,
                model("mystery", 1, 1, 3, 3, 0),
            ],
            60,
            50,
            0,
            0,
        );
        let layout = CanvasLayout::new(1.0, (800.0, 600.0));
        let annotations = canvas_annotations(&doc, &CanvasInteraction::new(), &layout);
        assert_eq!(annotations.placeholders.len(), 2, "报表类与未知类型占位");
        assert_eq!(annotations.placeholders[0].type_name, "富文本");
        assert_eq!(annotations.placeholders[0].title, "richtext");
        assert_eq!(annotations.placeholders[1].type_name, "mystery");
        assert!(
            (annotations.placeholders[0].x - mm_to_px(10.0, 1.0)).abs() < EPS,
            "占位框几何取组件盒屏幕坐标"
        );
        assert_eq!(annotations.ghosts.len(), 2, "文本与条码占位符各一条原文");
        assert_eq!(annotations.ghosts[0].text, "编号：$P{code}");
        assert!(!annotations.ghosts[0].code);
        assert_eq!(annotations.ghosts[1].text, "$P{code}");
        assert!(annotations.ghosts[1].code);
        assert!(
            (annotations.ghosts[1].height - mm_to_px(15.0, 1.0)).abs() < EPS,
            "旋转 90° 的原文叠层取交换后的视觉盒"
        );
        assert_eq!(
            annotations.ghosts[1].font_size, 12.0,
            "条码原文使用小号字号"
        );
    }

    #[test]
    fn should_render_blank_panel_at_paper_pixel_size() {
        let mut doc = blank_template_doc(Some(60), Some(50));
        assert_eq!((doc.paper.width, doc.paper.height), (60, 50));
        assert_eq!(doc.panel.paper_width, 60.0);
        assert_eq!(doc.panel.paper_height, 50.0);
        doc.panel.bg_color = Some("#102030".to_owned());
        let panel = render_panel(&doc);
        assert_eq!(paper_fill_rgba(&panel), [16, 32, 48, 255]);
        let attribute = panel
            .print_attribute
            .as_ref()
            .expect("画布渲染应物化单标签打印属性");
        assert_eq!(attribute.print_paper_width, Some(60.0));
        assert_eq!(attribute.print_paper_height, Some(50.0));
        assert_eq!(attribute.print_orientation.as_deref(), Some("0"));
        assert_eq!(
            (attribute.print_paper_col_num, attribute.print_paper_row_num),
            (Some(1), Some(1))
        );
        let fonts = FontRegistry::discover(&FontConfig {
            fonts_dir: std::env::temp_dir().join("ol-designer-view-nonexistent-fonts"),
            system_font_dirs: Vec::new(),
            ..FontConfig::default()
        });
        let image = render_preview_with_background(
            &panel,
            &[],
            &PdfPrintContext::create_default(),
            &fonts,
            true,
            render_dpi(1.0),
            paper_fill_rgba(&panel),
        )
        .expect("空白面板应渲染");
        assert_eq!(image.dimensions(), (page_px(60.0, 1.0), page_px(50.0, 1.0)));
        assert_eq!(
            image.get_pixel(0, 0).0,
            [16, 32, 48, 255],
            "应使用面板背景色"
        );
        let image2 = render_preview(
            &panel,
            &[],
            &PdfPrintContext::create_default(),
            &fonts,
            true,
            render_dpi(2.0),
        )
        .expect("空白面板应渲染");
        assert_eq!(
            image2.dimensions(),
            (page_px(60.0, 2.0), page_px(50.0, 2.0))
        );
    }

    #[test]
    fn should_fall_back_default_paper_for_blank_template() {
        assert_eq!(
            blank_template_doc(None, None).paper.width,
            super::DEFAULT_PAPER_WIDTH
        );
        let doc = blank_template_doc(Some(0), Some(-5));
        assert_eq!(
            (doc.paper.width, doc.paper.height),
            (super::DEFAULT_PAPER_WIDTH, super::DEFAULT_PAPER_HEIGHT)
        );
        let doc = blank_template_doc(Some(80), Some(60));
        assert_eq!((doc.paper.width, doc.paper.height), (80, 60));
        assert_eq!(doc.panel.paper_width, 80.0);
        assert_eq!(doc.panel.paper_height, 60.0);
    }

    #[test]
    fn should_map_screen_pointer_with_zoom_and_scroll() {
        let doc = doc_with(vec![], 60, 50, 10, 5);
        let layout = CanvasLayout {
            zoom: 2.0,
            scroll_x: 30.0,
            scroll_y: 10.0,
            viewport_w: 400.0,
            viewport_h: 300.0,
        };
        let rect = layout.paper_screen_rect(&doc.paper);
        close(rect.x, geometry::mm_to_px(10.0, 2.0) - 30.0);
        close(rect.y, geometry::mm_to_px(5.0, 2.0) - 10.0);
        close(rect.width, geometry::mm_to_px(60.0, 2.0));
        close(rect.height, geometry::mm_to_px(50.0, 2.0));

        let (x_mm, y_mm) =
            layout.paper_mm_at_screen(&doc, rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
        close(x_mm, 30.0);
        close(y_mm, 25.0);
        // 滚动偏移与缩放的逆变换一致：纸张左上回到工作区逻辑像素原点。
        let (wx, wy) = layout.screen_to_workspace(rect.x, rect.y);
        close(wx, geometry::mm_to_px(10.0, 1.0));
        close(wy, geometry::mm_to_px(5.0, 1.0));
        assert_eq!(layout.max_scroll(), (400.0, 300.0));
        assert_eq!(
            CanvasLayout {
                scroll_x: -5.0,
                scroll_y: 900.0,
                ..layout
            }
            .clamped()
            .scroll_x,
            0.0
        );
        assert_eq!(
            CanvasLayout {
                scroll_x: -5.0,
                scroll_y: 900.0,
                ..layout
            }
            .clamped()
            .scroll_y,
            300.0
        );
    }

    #[test]
    fn should_map_pointer_against_paper_preview() {
        let mut paper = doc_with(vec![], 60, 50, 20, 10).paper;
        let layout = CanvasLayout {
            zoom: 2.0,
            scroll_x: 40.0,
            scroll_y: 20.0,
            viewport_w: 400.0,
            viewport_h: 300.0,
        };
        let rect = layout.paper_screen_rect(&paper);
        let (x_mm, y_mm) = super::paper_mm_at_screen_on_paper(
            &paper,
            &layout,
            rect.x + mm_to_px(5.0, 2.0),
            rect.y + mm_to_px(7.0, 2.0),
        );
        close(x_mm, 5.0);
        close(y_mm, 7.0);
        // 纸张预览位置改变后，同一屏幕点对应新的纸张内坐标。
        paper.left = 30;
        let rect2 = layout.paper_screen_rect(&paper);
        let origin_shift = rect2.x - rect.x;
        let (x_mm, _) = super::paper_mm_at_screen_on_paper(
            &paper,
            &layout,
            rect.x + mm_to_px(5.0, 2.0),
            rect.y + mm_to_px(7.0, 2.0),
        );
        close(x_mm, 5.0 - geometry::px_to_mm(origin_shift, 2.0));
    }

    #[test]
    fn should_pick_canvas_target_through_scroll_and_zoom() {
        let doc = doc_with(vec![model("box", 10, 5, 10, 10, 0)], 60, 50, 0, 0);
        let selection = super::DesignerSelection::new();
        let layout = CanvasLayout::default();
        assert_eq!(
            target_at_screen(&doc, &selection, &layout, 1.0, 1.0),
            CanvasTarget::Paper
        );
        assert_eq!(
            target_at_screen(&doc, &selection, &layout, 300.0, 250.0),
            CanvasTarget::Empty
        );
        assert_eq!(
            target_at_screen(
                &doc,
                &selection,
                &layout,
                mm_to_px(15.0, 1.0),
                mm_to_px(10.0, 1.0)
            ),
            CanvasTarget::Model(0)
        );

        let zoomed = CanvasLayout {
            zoom: 2.0,
            scroll_x: 30.0,
            scroll_y: 10.0,
            viewport_w: 400.0,
            viewport_h: 300.0,
        };
        let rect = zoomed.paper_screen_rect(&doc.paper);
        let point_x = rect.x + mm_to_px(15.0, 2.0);
        let point_y = rect.y + mm_to_px(10.0, 2.0);
        assert_eq!(
            target_at_screen(&doc, &selection, &zoomed, point_x, point_y),
            CanvasTarget::Model(0)
        );
    }

    #[test]
    fn should_build_selection_frames_and_handles_with_rotation() {
        let doc = doc_with(
            vec![
                model("text", 10, 5, 10, 10, 0),
                model("box", 20, 10, 12, 6, 90),
            ],
            60,
            50,
            0,
            0,
        );
        let mut ctx = DesignerContext::new(doc);
        ctx.select_model_only(0);
        let interaction = CanvasInteraction::new();
        let layout = CanvasLayout::default();
        let scene = overlay_scene(ctx.doc(), ctx.selection(), &interaction, &layout);
        assert_eq!(scene.frames.len(), 1);
        assert!(scene.frames[0].focused);
        close(scene.frames[0].x, mm_to_px(10.0, 1.0));
        close(scene.frames[0].y, mm_to_px(5.0, 1.0));
        close(scene.frames[0].width, mm_to_px(10.0, 1.0));
        close(scene.frames[0].height, mm_to_px(10.0, 1.0));
        assert_eq!(scene.handles.len(), 8);
        // NW 柄：视觉左上角外扩 4px。
        close(scene.handles[0].x, mm_to_px(10.0, 1.0) - 4.0);
        close(scene.handles[0].y, mm_to_px(5.0, 1.0) - 4.0);
        close(scene.handles[0].size, 8.0);
        assert!(scene.paper_handle.is_none());

        // 旋转 90°：视觉盒宽高交换并绕中心偏移（w=12,h=6 → 视觉 6×12，左/上偏移 +3/-3mm）。
        ctx.select_model_only(1);
        let scene = overlay_scene(ctx.doc(), ctx.selection(), &interaction, &layout);
        assert_eq!(scene.frames.len(), 1);
        close(scene.frames[0].x, mm_to_px(23.0, 1.0));
        close(scene.frames[0].y, mm_to_px(7.0, 1.0));
        close(scene.frames[0].width, mm_to_px(6.0, 1.0));
        close(scene.frames[0].height, mm_to_px(12.0, 1.0));
    }

    #[test]
    fn should_hide_handles_whose_center_leaves_paper() {
        let doc = doc_with(vec![model("box", 0, 0, 10, 10, 0)], 60, 50, 0, 0);
        let mut ctx = DesignerContext::new(doc);
        ctx.select_model_only(0);
        let interaction = CanvasInteraction::new();
        let scene = overlay_scene(
            ctx.doc(),
            ctx.selection(),
            &interaction,
            &CanvasLayout::default(),
        );
        // 组件贴纸张左上：NW/N/W/NE/SW 的柄中心落在纸张边界（严格内部才可见），仅 E/S/SE 可见。
        assert_eq!(scene.handles.len(), 3);
    }

    #[test]
    fn should_show_paper_handle_and_dashed_multi_selection_without_handles() {
        let doc = doc_with(
            vec![
                model("text", 10, 5, 10, 10, 0),
                model("box", 20, 20, 10, 10, 0),
            ],
            60,
            50,
            10,
            5,
        );
        let mut ctx = DesignerContext::new(doc);
        ctx.set_model_selection([0, 1]);
        let interaction = CanvasInteraction::new();
        let layout = CanvasLayout {
            zoom: 2.0,
            scroll_x: 10.0,
            scroll_y: 5.0,
            viewport_w: 400.0,
            viewport_h: 300.0,
        };
        let scene = overlay_scene(ctx.doc(), ctx.selection(), &interaction, &layout);
        assert_eq!(scene.frames.len(), 2);
        assert!(!scene.frames[0].focused);
        assert!(scene.frames[1].focused);
        assert!(scene.handles.is_empty(), "多选不显示 8 柄");
        assert!(scene.paper_handle.is_none());

        ctx.select_paper();
        let scene = overlay_scene(ctx.doc(), ctx.selection(), &interaction, &layout);
        assert!(scene.frames.is_empty());
        let handle = scene.paper_handle.expect("纸张选中应显示缩放柄");
        let (local_x, local_y, _, _) = paper_handle_rect_px(ctx.doc());
        let paper = &ctx.doc().paper;
        let expected_x = (mm_to_px(paper.left as f32, 1.0) + local_x) * 2.0 - 10.0;
        let expected_y = (mm_to_px(paper.top as f32, 1.0) + local_y) * 2.0 - 5.0;
        close(handle.x, expected_x);
        close(handle.y, expected_y);
        close(handle.size, 16.0);
    }

    #[test]
    fn should_use_drag_and_resize_previews_in_overlay() {
        let doc = doc_with(vec![model("text", 10, 5, 10, 10, 0)], 60, 50, 0, 0);
        let mut ctx = DesignerContext::new(doc);
        ctx.select_model_only(0);
        let mut interaction = CanvasInteraction::new();
        let view = ctx_view();
        interaction
            .handle(
                &mut ctx,
                view,
                CanvasEvent::Press {
                    x: mm_to_px(15.0, 1.0),
                    y: mm_to_px(10.0, 1.0),
                    target: CanvasTarget::Model(0),
                    modifiers: Modifiers::default(),
                },
            )
            .expect("按下不应失败");
        interaction
            .handle(
                &mut ctx,
                view,
                CanvasEvent::Drag {
                    x: mm_to_px(20.0, 1.0),
                    y: mm_to_px(10.0, 1.0),
                    ctrl: true,
                },
            )
            .expect("拖拽不应失败");
        let layout = CanvasLayout::default();
        let scene = overlay_scene(ctx.doc(), ctx.selection(), &interaction, &layout);
        close(scene.frames[0].x, mm_to_px(15.0, 1.0));
        close(scene.frames[0].y, mm_to_px(5.0, 1.0));
        interaction.cancel();

        // 缩放预览：拖 SE 柄 +5.29mm → 宽度取整 15mm、高度不变。
        let visual = geometry::visual_bounds(&ctx.doc().models[0]);
        let (hx, hy, _, _) = handle_rect_px(visual, geometry::Handle::SE);
        let start = (hx + 4.0, hy + 4.0);
        interaction
            .handle(
                &mut ctx,
                view,
                CanvasEvent::Press {
                    x: start.0,
                    y: start.1,
                    target: CanvasTarget::ModelHandle(geometry::Handle::SE),
                    modifiers: Modifiers::default(),
                },
            )
            .expect("按下不应失败");
        interaction
            .handle(
                &mut ctx,
                view,
                CanvasEvent::Drag {
                    x: start.0 + 20.0,
                    y: start.1,
                    ctrl: true,
                },
            )
            .expect("拖拽不应失败");
        let scene = overlay_scene(ctx.doc(), ctx.selection(), &interaction, &layout);
        close(scene.frames[0].x, mm_to_px(10.0, 1.0));
        close(scene.frames[0].width, mm_to_px(15.0, 1.0));
        close(scene.frames[0].height, mm_to_px(10.0, 1.0));
        assert_eq!(scene.handles.len(), 8);
    }

    #[test]
    fn should_map_marquee_and_snap_guides_to_screen() {
        let doc = doc_with(
            vec![
                model("text", 10, 5, 10, 10, 0),
                model("box", 20, 30, 10, 10, 0),
            ],
            60,
            50,
            0,
            0,
        );
        // 框选：空选中空白拖出 45×25 逻辑像素。
        let mut ctx = DesignerContext::new(doc.clone());
        let mut interaction = CanvasInteraction::new();
        let view = ctx_view();
        interaction
            .handle(
                &mut ctx,
                view,
                CanvasEvent::Press {
                    x: 5.0,
                    y: 5.0,
                    target: CanvasTarget::Empty,
                    modifiers: Modifiers::default(),
                },
            )
            .expect("按下不应失败");
        interaction
            .handle(
                &mut ctx,
                view,
                CanvasEvent::Drag {
                    x: 50.0,
                    y: 30.0,
                    ctrl: false,
                },
            )
            .expect("拖拽不应失败");
        let layout = CanvasLayout {
            zoom: 2.0,
            scroll_x: 10.0,
            scroll_y: 0.0,
            viewport_w: 400.0,
            viewport_h: 300.0,
        };
        let scene = overlay_scene(ctx.doc(), ctx.selection(), &interaction, &layout);
        let marquee = scene.marquee.expect("应显示框选矩形");
        close(marquee.x, 0.0);
        close(marquee.y, 10.0);
        close(marquee.width, 90.0);
        close(marquee.height, 50.0);

        // 吸附参考线：把 m0 左缘拖到 m1 左缘（20mm）。
        let mut ctx = DesignerContext::new(doc);
        ctx.select_model_only(0);
        let mut interaction = CanvasInteraction::new();
        interaction
            .handle(
                &mut ctx,
                view,
                CanvasEvent::Press {
                    x: mm_to_px(15.0, 1.0),
                    y: mm_to_px(10.0, 1.0),
                    target: CanvasTarget::Model(0),
                    modifiers: Modifiers::default(),
                },
            )
            .expect("按下不应失败");
        interaction
            .handle(
                &mut ctx,
                view,
                CanvasEvent::Drag {
                    x: mm_to_px(25.0, 1.0),
                    y: mm_to_px(10.0, 1.0),
                    ctrl: false,
                },
            )
            .expect("拖拽不应失败");
        assert_eq!(interaction.guides().len(), 1);
        assert_eq!(interaction.guides()[0].axis, Axis::Vertical);
        close(interaction.guides()[0].position_mm, 20.0);
        let scene = overlay_scene(
            ctx.doc(),
            ctx.selection(),
            &interaction,
            &CanvasLayout::default(),
        );
        assert_eq!(scene.guide_lines.len(), 1);
        close(scene.guide_lines[0].x, mm_to_px(20.0, 1.0));
        close(scene.guide_lines[0].y, 0.0);
        close(scene.guide_lines[0].width, super::GUIDE_THICKNESS_PX);
        close(scene.guide_lines[0].height, mm_to_px(50.0, 1.0));
    }

    #[test]
    fn should_build_grid_lines_following_scroll_and_settings() {
        let mut panel = PrintPanel {
            grid_show: 1,
            grid_size: 5,
            ..PrintPanel::default()
        };
        let layout = CanvasLayout {
            zoom: 1.0,
            scroll_x: 10.0,
            scroll_y: 10.0,
            viewport_w: 400.0,
            viewport_h: 300.0,
        };
        let (xs, ys) = grid_lines(&panel, &layout);
        assert!(!xs.is_empty() && !ys.is_empty());
        close(xs[0], mm_to_px(5.0, 1.0) - 10.0);
        close(ys[0], mm_to_px(5.0, 1.0) - 10.0);
        assert!(xs.iter().all(|x| *x >= -1.0 && *x <= 401.0));
        // 间距 0 → 回退 5mm，位置一致。
        panel.grid_size = 0;
        assert_eq!(grid_lines(&panel, &layout).0, xs);
        // 网格关闭 → 空线列表。
        panel.grid_show = 0;
        assert!(grid_lines(&panel, &layout).0.is_empty());
    }

    #[test]
    fn should_generate_ruler_ticks_for_visible_range() {
        let layout = CanvasLayout {
            zoom: 1.0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            viewport_w: 400.0,
            viewport_h: 300.0,
        };
        let ticks = ruler_axis_ticks(&layout, true);
        assert_eq!(ticks[0].mm, 0);
        assert_eq!(ticks[0].kind, RulerTickType::Major);
        close(ticks[0].screen, 0.0);
        let tick5 = ticks
            .iter()
            .find(|tick| tick.mm == 5)
            .expect("应有 5mm 中刻度");
        assert_eq!(tick5.kind, RulerTickType::Medium);
        close(tick5.screen, mm_to_px(5.0, 1.0));
        let tick1 = ticks
            .iter()
            .find(|tick| tick.mm == 1)
            .expect("应有 1mm 小刻度");
        assert_eq!(tick1.kind, RulerTickType::Minor);
        let tick10 = ticks
            .iter()
            .find(|tick| tick.mm == 10)
            .expect("应有 10mm 大刻度");
        assert_eq!(tick10.kind, RulerTickType::Major);
        assert!(
            ticks
                .iter()
                .all(|tick| tick.screen >= -1.0 && tick.screen <= 401.0)
        );

        let vertical = ruler_axis_ticks(&layout, false);
        assert!(
            vertical
                .iter()
                .all(|tick| tick.screen >= -1.0 && tick.screen <= 301.0)
        );
        let scrolled = CanvasLayout {
            scroll_x: 100.0,
            ..layout
        };
        let ticks = ruler_axis_ticks(&scrolled, true);
        let tick27 = ticks
            .iter()
            .find(|tick| tick.mm == 27)
            .expect("应有 27mm 小刻度");
        close(tick27.screen, mm_to_px(27.0, 1.0) - 100.0);
    }

    #[test]
    fn should_downsample_grid_and_ruler_at_extreme_zoom() {
        let layout = CanvasLayout {
            zoom: 0.2,
            scroll_x: 0.0,
            scroll_y: 0.0,
            viewport_w: 4000.0,
            viewport_h: 3000.0,
        };
        let panel = PrintPanel {
            grid_show: 1,
            grid_size: 1,
            ..PrintPanel::default()
        };
        let (xs, ys) = grid_lines(&panel, &layout);
        assert!(!xs.is_empty() && !ys.is_empty());
        assert!(xs.len() <= super::MAX_GRID_LINES + 1);
        assert!(ys.len() <= super::MAX_GRID_LINES + 1);
        let ticks = ruler_axis_ticks(&layout, true);
        assert!(!ticks.is_empty());
        assert!(ticks.len() <= super::MAX_RULER_TICKS + 1);
        // 10mm 大刻度在抽稀后保留。
        assert!(ticks.iter().any(|tick| tick.mm % 10 == 0));
    }

    #[test]
    fn should_build_cursor_cross_only_inside_paper() {
        let paper = doc_with(vec![], 60, 50, 10, 5).paper;
        let layout = CanvasLayout {
            zoom: 2.0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            viewport_w: 400.0,
            viewport_h: 300.0,
        };
        let rect = layout.paper_screen_rect(&paper);
        let center = (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
        let lines = super::cursor_cross_lines(&paper, &layout, center);
        assert_eq!(lines.len(), 2);
        let half = mm_to_px(super::CURSOR_MARK_MM / 2.0, 2.0);
        close(lines[0].width, half * 2.0);
        close(lines[0].x, center.0 - half);
        close(lines[1].height, half * 2.0);
        close(lines[1].y, center.1 - half);
        // 纸张外不画游标。
        assert!(super::cursor_cross_lines(&paper, &layout, (rect.x - 5.0, center.1)).is_empty());
        assert!(
            super::cursor_cross_lines(&paper, &layout, (center.0, rect.y + rect.height + 5.0))
                .is_empty()
        );
    }

    #[test]
    fn should_rescrape_paper_after_zoom_out() {
        let paper = PrintModelPaper::new(204, 0, 60, 50);
        let moved = rescraped_paper(paper.as_model(), (1000.0, 800.0), 1.0, 0.5)
            .expect("贴右边缘的纸张应重新吸附");
        let new_bound = geometry::px_to_mm(1000.0, 0.5);
        assert_eq!(moved.0, java_round_f32(new_bound - 60.0));
        // 未贴边保持原位。
        let centered = PrintModelPaper::new(100, 50, 60, 50);
        assert_eq!(
            rescraped_paper(centered.as_model(), (1000.0, 800.0), 1.0, 0.5),
            Some((100, 50))
        );
        // 放大不重吸附。
        assert_eq!(
            rescraped_paper(paper.as_model(), (1000.0, 800.0), 1.0, 2.0),
            None
        );
        // 贴下边缘同样吸附。
        let bottom = PrintModelPaper::new(0, 209, 60, 50);
        let moved = rescraped_paper(bottom.as_model(), (1000.0, 800.0), 1.0, 0.5)
            .expect("贴下边缘的纸张应重新吸附");
        let bound_h = geometry::px_to_mm(800.0, 0.5);
        assert_eq!(moved.1, java_round_f32(bound_h - 50.0));
    }

    #[test]
    fn should_map_wheel_direction_to_zoom_factor() {
        assert_eq!(wheel_zoom_factor(-1.0), Some(geometry::ZOOM_STEP));
        assert_eq!(wheel_zoom_factor(1.0), Some(geometry::ZOOM_OUT_STEP));
        assert_eq!(wheel_zoom_factor(0.0), None);
        assert_eq!(geometry::ZOOM_STEP, 1.1);
        assert_eq!(geometry::ZOOM_OUT_STEP, 0.9);
    }

    #[test]
    fn should_add_toolbox_model_with_defaults_and_selection() {
        let mut ctx = DesignerContext::blank();
        let outcome = add_tool_model(&mut ctx, "text").expect("新增文本应成功");
        assert_eq!(outcome, AddToolOutcome::Added(0));
        assert_eq!(ctx.doc().models.len(), 1);
        assert_eq!(ctx.selection().focus_model(), Some(0));
        let model = &ctx.doc().models[0];
        assert_eq!(model.classify.as_deref(), Some("text"));
        assert_eq!((model.left, model.top), (5, 5));
        assert_eq!((model.width, model.height), (30, 10));
        assert_eq!(model.code_text.as_deref(), Some("<div>文本</div>"));
        assert!(ctx.can_undo());
        assert!(ctx.undo().expect("撤销应成功"));
        assert!(ctx.doc().models.is_empty());

        // 表格全局唯一：第二次添加被拒绝且不产生编辑。
        let _ = add_tool_model(&mut ctx, "table");
        assert_eq!(
            add_tool_model(&mut ctx, "table").expect("表格检查不应报错"),
            AddToolOutcome::DuplicateTable
        );
        assert_eq!(ctx.doc().models.len(), 1);
    }

    /// 构造画布交互测试视口。
    fn ctx_view() -> CanvasView {
        CanvasView::new((400.0, 300.0))
    }

    /// Java `Math.round` 测试副本。
    ///
    /// 形参 `value`：浮点值。
    fn java_round_f32(value: f32) -> i32 {
        java_round(value)
    }

    /// 纸张构造辅助（避免多次写全字段）。
    struct PrintModelPaper {
        /// 纸张模型。
        model: PrintModel,
    }

    impl PrintModelPaper {
        /// 创建纸张模型。
        ///
        /// 形参 `left`：左（毫米）；
        /// 形参 `top`：上（毫米）；
        /// 形参 `width`：宽（毫米）；
        /// 形参 `height`：高（毫米）。
        fn new(left: i32, top: i32, width: i32, height: i32) -> Self {
            Self {
                model: PrintModel {
                    classify: Some("paper".to_owned()),
                    left,
                    top,
                    width,
                    height,
                    ..PrintModel::default()
                },
            }
        }

        /// 返回纸张模型引用。
        fn as_model(&self) -> &PrintModel {
            &self.model
        }
    }
}
