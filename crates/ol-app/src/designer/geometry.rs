//! 设计器画布几何：毫米/像素换算、视觉包围盒、命中测试、框选、钳制、8 向缩放、旋转与网格/标尺。
//!
//! 核心逻辑：坐标一律以毫米（mm）存储，显示像素按真实物理比例
//! `MM_TO_PX = 96 / 25.4` 与画布缩放 `zoom` 换算；组件旋转 90/270 时视觉盒宽高交换，
//! 并以模型中心为枢轴叠加 `(w-h)/2`、`(h-w)/2` 的偏移。所有取整统一走
//! `ol_core::javacompat::floatdec::java_round`，与源 Java `Math.round` 保持一致。
//!
//! 设计意图：画布交互状态机与 Slint 叠层只消费本模块的纯函数，
//! 不在视图层重复推导视觉盒、钳制与缩放语义；本模块不依赖 Slint，可独立单测。

use ol_core::javacompat::floatdec::java_round;
use ol_core::print::model::PrintModel;

/// 1mm 对应的逻辑像素（真实物理比例 96/25.4）。
pub const MM_TO_PX: f32 = 96.0 / 25.4;
/// 组件 8 向缩放的最小宽/高（毫米），对齐源 `SelectionOverlay.MIN_SIZE_MM`。
pub const MIN_SIZE_MM: i32 = 2;
/// 纸张 resize handle 的最小宽/高（毫米），对齐源 `DesignerCanvasPane` 纸张缩放分支。
pub const PAPER_MIN_SIZE_MM: i32 = 10;
/// 框选手势启动与移动点击死区的像素阈值，对齐源 `DesignerCanvasPane.MARQUEE_THRESHOLD_PX`。
pub const MARQUEE_THRESHOLD_PX: f32 = 3.0;
/// 设计器缩放下限，对齐源 `DesignerScale.MIN_ZOOM`。
pub const ZOOM_MIN: f32 = 0.2;
/// 设计器缩放上限，对齐源 `DesignerScale.MAX_ZOOM`。
pub const ZOOM_MAX: f32 = 5.0;
/// Ctrl+滚轮放大系数（源 `handleZoom` 向上滚轮 ×1.1）。
pub const ZOOM_STEP: f32 = 1.1;
/// Ctrl+滚轮缩小系数（源 `handleZoom` 向下滚轮 ×0.9，不是除以放大系数）。
pub const ZOOM_OUT_STEP: f32 = 0.9;
/// 面板未配置有效 `gridSize` 时的缺省网格间距（毫米）。
pub const DEFAULT_GRID_STEP_MM: i32 = 5;

/// 轴对齐包围盒（毫米）：左/上缘与宽高。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    /// 左缘（毫米）。
    pub left: f32,
    /// 上缘（毫米）。
    pub top: f32,
    /// 宽度（毫米）。
    pub width: f32,
    /// 高度（毫米）。
    pub height: f32,
}

impl Bounds {
    /// 构造包围盒。
    ///
    /// 形参 `left`：左缘（毫米）；
    /// 形参 `top`：上缘（毫米）；
    /// 形参 `width`：宽度（毫米）；
    /// 形参 `height`：高度（毫米）。
    pub fn new(left: f32, top: f32, width: f32, height: f32) -> Self {
        Self {
            left,
            top,
            width,
            height,
        }
    }

    /// 右缘（毫米）。
    pub fn right(&self) -> f32 {
        self.left + self.width
    }

    /// 下缘（毫米）。
    pub fn bottom(&self) -> f32 {
        self.top + self.height
    }

    /// 点是否落在盒内：与 JavaFX `Rectangle.contains` 一致，左/上含、右/下不含。
    ///
    /// 形参 `x`：点横坐标（毫米）；
    /// 形参 `y`：点纵坐标（毫米）。
    pub fn contains(&self, x: f32, y: f32) -> bool {
        (self.left..self.right()).contains(&x) && (self.top..self.bottom()).contains(&y)
    }

    /// 两盒是否严格相交：仅边缘接触不算（源橡皮筋框选语义）。
    ///
    /// 形参 `other`：另一包围盒。
    pub fn intersects(&self, other: &Bounds) -> bool {
        self.left < other.right()
            && other.left < self.right()
            && self.top < other.bottom()
            && other.top < self.bottom()
    }
}

/// 毫米转显示像素（含缩放）。
///
/// 非正或非有限 zoom 视为无效输入，返回 0，避免产生 NaN/Infinity。
///
/// 形参 `mm`：毫米值；
/// 形参 `zoom`：画布缩放倍数。
pub fn mm_to_px(mm: f32, zoom: f32) -> f32 {
    if !zoom.is_finite() || zoom <= 0.0 {
        return 0.0;
    }
    mm * MM_TO_PX * zoom
}

/// 显示像素转毫米（含缩放）。
///
/// 非正或非有限 zoom 视为无效输入，返回 0，避免除零与 NaN/Infinity。
///
/// 形参 `px`：显示像素值；
/// 形参 `zoom`：画布缩放倍数。
pub fn px_to_mm(px: f32, zoom: f32) -> f32 {
    if !zoom.is_finite() || zoom <= 0.0 {
        return 0.0;
    }
    px / (MM_TO_PX * zoom)
}

/// 画布像素坐标转纸张内毫米坐标。
///
/// 形参 `canvas_x`：画布 x（像素）；
/// 形参 `canvas_y`：画布 y（像素）；
/// 形参 `paper_origin_px`：纸张左上角在画布中的像素原点；
/// 形参 `zoom`：画布缩放倍数。
pub fn canvas_to_paper_mm(
    canvas_x: f32,
    canvas_y: f32,
    paper_origin_px: (f32, f32),
    zoom: f32,
) -> (f32, f32) {
    (
        px_to_mm(canvas_x - paper_origin_px.0, zoom),
        px_to_mm(canvas_y - paper_origin_px.1, zoom),
    )
}

/// 纸张内毫米坐标转画布像素坐标。
///
/// 形参 `x_mm`：纸张内 x（毫米）；
/// 形参 `y_mm`：纸张内 y（毫米）；
/// 形参 `paper_origin_px`：纸张左上角在画布中的像素原点；
/// 形参 `zoom`：画布缩放倍数。
pub fn paper_to_canvas_px(
    x_mm: f32,
    y_mm: f32,
    paper_origin_px: (f32, f32),
    zoom: f32,
) -> (f32, f32) {
    (
        paper_origin_px.0 + mm_to_px(x_mm, zoom),
        paper_origin_px.1 + mm_to_px(y_mm, zoom),
    )
}

/// 旋转后的视觉尺寸与枢轴偏移（毫米）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VisualMetrics {
    /// 视觉盒左缘相对模型 `left` 的水平偏移（毫米）。
    pub offset_x: f32,
    /// 视觉盒上缘相对模型 `top` 的垂直偏移（毫米）。
    pub offset_y: f32,
    /// 视觉宽度（毫米）。
    pub width: f32,
    /// 视觉高度（毫米）。
    pub height: f32,
}

/// 是否四分之一转（90/270）：此时视觉盒宽高与模型宽高互换。
///
/// 形参 `rotate`：旋转角（度）。
pub fn is_quarter_turn(rotate: i32) -> bool {
    rotate == 90 || rotate == 270
}

/// 计算旋转后的视觉尺寸与枢轴偏移。
///
/// 四分之一转时视觉盒绕节点中心旋转：偏移为 `((w-h)/2, (h-w)/2)`、宽高交换；
/// 其他角度（含 0/180 与非法角度）不产生偏移、不交换宽高。
///
/// 形参 `width`：模型宽（毫米）；
/// 形参 `height`：模型高（毫米）；
/// 形参 `rotate`：旋转角（度）。
pub fn visual_metrics(width: i32, height: i32, rotate: i32) -> VisualMetrics {
    if is_quarter_turn(rotate) {
        VisualMetrics {
            offset_x: (width as f32 - height as f32) / 2.0,
            offset_y: (height as f32 - width as f32) / 2.0,
            width: height as f32,
            height: width as f32,
        }
    } else {
        VisualMetrics {
            offset_x: 0.0,
            offset_y: 0.0,
            width: width as f32,
            height: height as f32,
        }
    }
}

/// 组件当前几何的视觉包围盒（毫米）。
///
/// 形参 `model`：组件模型。
pub fn visual_bounds(model: &PrintModel) -> Bounds {
    visual_bounds_at(
        model.left as f32,
        model.top as f32,
        model.width,
        model.height,
        model.rotate,
    )
}

/// 按任意落点计算视觉包围盒（毫米）。
///
/// `left_mm/top_mm` 允许是拖拽中的小数落点，视觉尺寸与枢轴偏移仍由整数模型宽高与
/// 旋转角决定。
///
/// 形参 `left_mm`：模型 left（毫米，可为小数）；
/// 形参 `top_mm`：模型 top（毫米，可为小数）；
/// 形参 `width`：模型宽（毫米）；
/// 形参 `height`：模型高（毫米）；
/// 形参 `rotate`：旋转角（度）。
pub fn visual_bounds_at(left_mm: f32, top_mm: f32, width: i32, height: i32, rotate: i32) -> Bounds {
    let metrics = visual_metrics(width, height, rotate);
    Bounds::new(
        left_mm + metrics.offset_x,
        top_mm + metrics.offset_y,
        metrics.width,
        metrics.height,
    )
}

/// 多组件视觉包围盒的并集。
///
/// 下标越界的项忽略；没有任何有效下标时返回 `None`。
///
/// 形参 `models`：组件列表；
/// 形参 `indices`：参与并集的下标。
pub fn group_bounds(models: &[PrintModel], indices: &[usize]) -> Option<Bounds> {
    let mut union: Option<Bounds> = None;
    for &index in indices {
        let Some(model) = models.get(index) else {
            continue;
        };
        let bounds = visual_bounds(model);
        union = Some(match union {
            Some(current) => {
                let left = current.left.min(bounds.left);
                let top = current.top.min(bounds.top);
                let right = current.right().max(bounds.right());
                let bottom = current.bottom().max(bounds.bottom());
                Bounds::new(left, top, right - left, bottom - top)
            }
            None => bounds,
        });
    }
    union
}

/// 命中测试：返回点所在的最顶层组件下标（末位最顶层）。
///
/// 与源画布的透明拾取层一致，只用视觉包围盒判定（旋转 90/270 按交换后的视觉盒），
/// 右/下边缘不命中。纸张不在 `models` 中，需由调用方在组件未命中时自行判定。
///
/// 形参 `models`：纸张之外的组件列表（顺序即绘制层级）；
/// 形参 `x_mm`：命中点 x（纸张内毫米）；
/// 形参 `y_mm`：命中点 y（纸张内毫米）。
pub fn hit_test(models: &[PrintModel], x_mm: f32, y_mm: f32) -> Option<usize> {
    models
        .iter()
        .enumerate()
        .rev()
        .find(|(_, model)| visual_bounds(model).contains(x_mm, y_mm))
        .map(|(index, _)| index)
}

/// 橡皮筋框选：返回与框选矩形严格相交的组件下标（按模型列表顺序）。
///
/// 矩形以画布像素给出（可含负宽高，内部归一化为左上角 + 宽高），减去纸张像素原点后
/// 按 zoom 换算为纸张内毫米；相交判定与源 `modelsIntersecting` 一致，仅边缘接触不算。
///
/// 形参 `models`：纸张之外的组件列表；
/// 形参 `rect`：框选矩形 `(x, y, width, height)`（画布像素，可为负宽高）；
/// 形参 `paper_origin_px`：纸张左上角在画布中的像素原点；
/// 形参 `zoom`：画布缩放倍数。
pub fn marquee_indices(
    models: &[PrintModel],
    rect: (f32, f32, f32, f32),
    paper_origin_px: (f32, f32),
    zoom: f32,
) -> Vec<usize> {
    let mut left_px = rect.0 - paper_origin_px.0;
    let mut top_px = rect.1 - paper_origin_px.1;
    let mut width_px = rect.2;
    let mut height_px = rect.3;
    // 任意方向拖拽：负宽高归一化为左上角起点（源 updateMarqueeRect 语义）。
    if width_px < 0.0 {
        left_px += width_px;
        width_px = -width_px;
    }
    if height_px < 0.0 {
        top_px += height_px;
        height_px = -height_px;
    }
    let frame = Bounds::new(
        px_to_mm(left_px, zoom),
        px_to_mm(top_px, zoom),
        px_to_mm(width_px, zoom),
        px_to_mm(height_px, zoom),
    );
    models
        .iter()
        .enumerate()
        .filter(|(_, model)| frame.intersects(&visual_bounds(model)))
        .map(|(index, _)| index)
        .collect()
}

/// 手势位移是否达到最小拖拽距离。
///
/// 源画布对框选启动与移动落位共用 3px 死区：距离小于阈值视为点击。调用方需传入
/// 与源 `sceneX/sceneY` 同量纲的像素坐标（渲染画布像素，已含 zoom）。
///
/// 形参 `press_px`：按下点像素坐标；
/// 形参 `current_px`：当前点像素坐标；
/// 形参 `threshold_px`：最小拖拽距离（像素）。
pub fn exceeds_drag_threshold(
    press_px: (f32, f32),
    current_px: (f32, f32),
    threshold_px: f32,
) -> bool {
    let dx = current_px.0 - press_px.0;
    let dy = current_px.1 - press_px.1;
    (dx * dx + dy * dy).sqrt() >= threshold_px
}

/// 单轴模型坐标钳制：视觉盒须落在 `[0, 纸张尺寸 - 视觉尺寸]`，再反解模型整数坐标。
///
/// 与源 `clampQuarterTurnModelMm`/`clampDragMm` 一致：模型可行区间下界向上取整、
/// 上界向下取整；区间为空（组件比纸张大）时取左界，最后按 Java `Math.round` 取整。
///
/// 形参 `desired_mm`：期望的模型坐标（毫米）；
/// 形参 `bound_mm`：纸张宽或高（毫米）；
/// 形参 `visual_size_mm`：该方向的视觉尺寸（毫米）；
/// 形参 `pivot_offset_mm`：该方向的枢轴偏移（毫米，视觉左/上缘减模型坐标）。
fn clamp_model_axis(
    desired_mm: f32,
    bound_mm: f32,
    visual_size_mm: f32,
    pivot_offset_mm: f32,
) -> i32 {
    if desired_mm.is_nan() {
        return 0;
    }
    let min_model_mm = (-pivot_offset_mm).ceil() as i32;
    let max_model_mm = (bound_mm - visual_size_mm - pivot_offset_mm).floor() as i32;
    // 与 Java Math.max(min, Math.min(max, desired)) 等价：区间为空时落在左界。
    let upper = if desired_mm < max_model_mm as f32 {
        desired_mm
    } else {
        max_model_mm as f32
    };
    let clamped = if upper > min_model_mm as f32 {
        upper
    } else {
        min_model_mm as f32
    };
    java_round(clamped)
}

/// 把单个组件按视觉盒钳制在纸张内。
///
/// 旋转 90/270 时先按视觉盒反解模型整数坐标，保证视觉盒完整落在纸张内；组件比纸张
/// 大时按源行为贴左/上（不强行压缩尺寸）。
///
/// 形参 `model`：待钳制的组件模型；
/// 形参 `paper_w`：纸张宽度（毫米）；
/// 形参 `paper_h`：纸张高度（毫米）。
pub fn clamp_to_paper(model: &mut PrintModel, paper_w: f32, paper_h: f32) {
    let (left, top) = clamp_model_at(
        model.left as f32,
        model.top as f32,
        model.width,
        model.height,
        model.rotate,
        paper_w,
        paper_h,
    );
    model.left = left;
    model.top = top;
}

/// 按视觉盒把任意小数落点钳制为模型整数坐标（拖拽预览与落位共用）。
///
/// 与 [`clamp_to_paper`] 同一算法，但接受拖拽中的小数落点：先按视觉盒可行区间
/// `[ceil(-枢轴偏移), floor(纸张尺寸-视觉尺寸-枢轴偏移)]` 钳制，再按 Java `Math.round`
/// 取整；区间为空（组件比纸张大）时贴左/上。非有限落点按 0 处理。
///
/// 形参 `left_mm`：期望的模型 left（毫米，可为小数）；
/// 形参 `top_mm`：期望的模型 top（毫米，可为小数）；
/// 形参 `width`：模型宽（毫米）；
/// 形参 `height`：模型高（毫米）；
/// 形参 `rotate`：旋转角（度）；
/// 形参 `paper_w`：纸张宽度（毫米）；
/// 形参 `paper_h`：纸张高度（毫米）。
pub fn clamp_model_at(
    left_mm: f32,
    top_mm: f32,
    width: i32,
    height: i32,
    rotate: i32,
    paper_w: f32,
    paper_h: f32,
) -> (i32, i32) {
    let metrics = visual_metrics(width, height, rotate);
    (
        clamp_model_axis(left_mm, paper_w, metrics.width, metrics.offset_x),
        clamp_model_axis(top_mm, paper_h, metrics.height, metrics.offset_y),
    )
}

/// 组位移整数步进钳制：取 `[ceil(-组左缘), floor(纸张尺寸-组右缘)]` 内最接近的整数。
///
/// 区间为空（组比纸张宽/高）时取左界，与源 `applySnap` 组拖落位一致。
///
/// 形参 `step`：期望步进（毫米）；
/// 形参 `min_step_mm`：可行步进下界（毫米）；
/// 形参 `max_step_mm`：可行步进上界（毫米）。
pub fn clamp_group_step(step: i32, min_step_mm: f32, max_step_mm: f32) -> i32 {
    let min_step = min_step_mm.ceil() as i32;
    let max_step = max_step_mm.floor() as i32;
    // 与 Java Math.max(min, Math.min(max, step)) 等价。
    let upper = if step < max_step { step } else { max_step };
    if upper > min_step { upper } else { min_step }
}

/// 多组件整体位移：按组视觉包围盒钳制后对每个成员施加同一整数步进。
///
/// 与源组拖落位一致：组左/上缘不越出纸张原点，右/下缘不越出纸张尺寸（组超纸时贴左上），
/// 相对间距保持不变；下标越界忽略、重复下标只位移一次。
///
/// 形参 `models`：组件列表；
/// 形参 `indices`：参与位移的组件下标；
/// 形参 `dx`：期望水平步进（毫米）；
/// 形参 `dy`：期望垂直步进（毫米）；
/// 形参 `paper_w`：纸张宽度（毫米）；
/// 形参 `paper_h`：纸张高度（毫米）。
pub fn move_models(
    models: &mut [PrintModel],
    indices: &[usize],
    dx: i32,
    dy: i32,
    paper_w: f32,
    paper_h: f32,
) {
    let Some(bounds) = group_bounds(models, indices) else {
        return;
    };
    let step_x = clamp_group_step(dx, -bounds.left, paper_w - bounds.right());
    let step_y = clamp_group_step(dy, -bounds.top, paper_h - bounds.bottom());
    if step_x == 0 && step_y == 0 {
        return;
    }
    for (index, model) in models.iter_mut().enumerate() {
        if !indices.contains(&index) {
            continue;
        }
        model.left = model.left.saturating_add(step_x);
        model.top = model.top.saturating_add(step_y);
    }
}

/// 8 向缩放柄方位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    /// 北侧（上边中点）。
    N,
    /// 南侧（下边中点）。
    S,
    /// 东侧（右边中点）。
    E,
    /// 西侧（左边中点）。
    W,
    /// 东北角。
    NE,
    /// 西北角。
    NW,
    /// 东南角。
    SE,
    /// 西南角。
    SW,
}

impl Handle {
    /// 该柄是否作用于视觉盒西侧（左）边。
    pub fn moves_west(self) -> bool {
        matches!(self, Self::NW | Self::W | Self::SW)
    }

    /// 该柄是否作用于视觉盒东侧（右）边。
    pub fn moves_east(self) -> bool {
        matches!(self, Self::NE | Self::E | Self::SE)
    }

    /// 该柄是否作用于视觉盒北侧（上）边。
    pub fn moves_north(self) -> bool {
        matches!(self, Self::NW | Self::N | Self::NE)
    }

    /// 该柄是否作用于视觉盒南侧（下）边。
    pub fn moves_south(self) -> bool {
        matches!(self, Self::SW | Self::S | Self::SE)
    }
}

/// 按 8 向缩放柄调整组件几何。
///
/// 对齐源 `SelectionOverlay.resizeComponent`：以对侧边为锚，跨过对边时宽/高塌缩到
/// [`MIN_SIZE_MM`]；右/下增长钳制到纸张，左/上收缩钳制到 0。`dx_mm/dy_mm` 是相对
/// 按下点的累计位移，`model` 须是按下时的几何快照（与源 `DragState` 语义一致）；
/// 旋转 90/270 时在视觉盒空间计算后反解模型宽高与 left/top。
///
/// 形参 `model`：按下时的组件几何快照（写回目标）；
/// 形参 `handle`：被拖拽的柄方位；
/// 形参 `dx_mm`：指针水平累计位移（毫米，非有限值按 0 处理）；
/// 形参 `dy_mm`：指针垂直累计位移（毫米，非有限值按 0 处理）；
/// 形参 `paper_w`：纸张宽度（毫米，非有限值视为无上限）；
/// 形参 `paper_h`：纸张高度（毫米，非有限值视为无上限）。
pub fn resize_model(
    model: &mut PrintModel,
    handle: Handle,
    dx_mm: f32,
    dy_mm: f32,
    paper_w: f32,
    paper_h: f32,
) {
    let start = visual_bounds(model);
    let start_left = model.left;
    let start_top = model.top;
    let start_width = model.width;
    let start_height = model.height;
    let dx = if dx_mm.is_finite() { dx_mm } else { 0.0 };
    let dy = if dy_mm.is_finite() { dy_mm } else { 0.0 };
    let paper_w = if paper_w.is_finite() {
        paper_w
    } else {
        f32::INFINITY
    };
    let paper_h = if paper_h.is_finite() {
        paper_h
    } else {
        f32::INFINITY
    };
    let mut left = start.left;
    let mut top = start.top;
    let mut right = start.right();
    let mut bottom = start.bottom();
    // 对侧边固定：W/N 侧移动并塌缩/扩张，E/S 侧移动对应边，移动范围受纸张与最小尺寸约束。
    if handle.moves_west() {
        let max_left = right - MIN_SIZE_MM as f32;
        left = (start.left + dx).clamp(0.0_f32.min(max_left), max_left);
    } else if handle.moves_east() {
        let min_right = start.left + MIN_SIZE_MM as f32;
        right = (right + dx).clamp(min_right, paper_w.max(min_right));
    }
    if handle.moves_north() {
        let max_top = bottom - MIN_SIZE_MM as f32;
        top = (start.top + dy).clamp(0.0_f32.min(max_top), max_top);
    } else if handle.moves_south() {
        let min_bottom = start.top + MIN_SIZE_MM as f32;
        bottom = (bottom + dy).clamp(min_bottom, paper_h.max(min_bottom));
    }
    if is_quarter_turn(model.rotate) {
        // 四分之一转：模型宽=视觉高、模型高=视觉宽；left/top 由视觉左/上缘反推枢轴偏移。
        let width_mm = java_round(bottom - top).max(MIN_SIZE_MM);
        let height_mm = java_round(right - left).max(MIN_SIZE_MM);
        model.width = width_mm;
        model.height = height_mm;
        model.left = java_round(left - (width_mm - height_mm) as f32 / 2.0);
        model.top = java_round(top - (height_mm - width_mm) as f32 / 2.0);
    } else {
        let width_mm = java_round(right - left).max(MIN_SIZE_MM);
        let height_mm = java_round(bottom - top).max(MIN_SIZE_MM);
        model.width = width_mm;
        model.height = height_mm;
        // 对侧锚点固定：W/N 侧由固定边反推 left/top，E/S 侧位置不变。
        model.left = if handle.moves_west() {
            start_left + (start_width - width_mm)
        } else {
            start_left
        };
        model.top = if handle.moves_north() {
            start_top + (start_height - height_mm)
        } else {
            start_top
        };
    }
}

/// 旋转组件并保持枢轴点的视觉位置。
///
/// 旋转只改变视觉盒方向：90/270 交换视觉宽高并绕模型中心叠加枢轴偏移；180 与 0 同形。
/// 传入旧视觉盒的中心可复刻源属性面板「只改 rotate、left/top 不变」的行为；传入其他
/// 枢轴（如某角）时保持该点在纸张上的位置不变，最终 left/top 按 Java `Math.round` 取整。
///
/// 形参 `model`：待旋转的组件模型；
/// 形参 `new_rotate`：新的旋转角（度，通常取 0/90/180/270）；
/// 形参 `pivot`：保持视觉位置不变的枢轴点（纸张内毫米，非有限值回退视觉中心）。
pub fn rotate_model(model: &mut PrintModel, new_rotate: i32, pivot: (f32, f32)) {
    let current = visual_bounds(model);
    let pivot_x = if pivot.0.is_finite() {
        pivot.0
    } else {
        current.left + current.width / 2.0
    };
    let pivot_y = if pivot.1.is_finite() {
        pivot.1
    } else {
        current.top + current.height / 2.0
    };
    let (fraction_x, fraction_y) = if current.width > 0.0 && current.height > 0.0 {
        (
            (pivot_x - current.left) / current.width,
            (pivot_y - current.top) / current.height,
        )
    } else {
        (0.5, 0.5)
    };
    let metrics = visual_metrics(model.width, model.height, new_rotate);
    let visual_left = pivot_x - fraction_x * metrics.width;
    let visual_top = pivot_y - fraction_y * metrics.height;
    model.rotate = new_rotate;
    model.left = java_round(visual_left - metrics.offset_x);
    model.top = java_round(visual_top - metrics.offset_y);
}

/// 网格间距（毫米）：`gridSize` 非正时回退默认 5mm。
///
/// 网格是否显示由面板 `gridShow` 控制，不在本函数表达。
///
/// 形参 `grid_size`：面板配置的网格间距（毫米）。
pub fn grid_step_mm(grid_size: i32) -> i32 {
    if grid_size > 0 {
        grid_size
    } else {
        DEFAULT_GRID_STEP_MM
    }
}

/// 标尺刻度级别：10mm 大刻度、5mm 中刻度、其余 1mm 小刻度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulerTickType {
    /// 大刻度（10mm 倍数）。
    Major,
    /// 中刻度（5mm 倍数，非 10）。
    Medium,
    /// 小刻度（其余整数毫米）。
    Minor,
}

/// 单个标尺刻度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RulerTick {
    /// 刻度对应的整数毫米值。
    pub mm: i32,
    /// 刻度级别。
    pub kind: RulerTickType,
}

/// 判定整数毫米对应的刻度级别。
///
/// 对负整数同样成立（如 -10 为大刻度、-5 为中刻度）。
///
/// 形参 `mm`：整数毫米值。
pub fn ruler_tick_type(mm: i32) -> RulerTickType {
    if mm % 10 == 0 {
        RulerTickType::Major
    } else if mm % 5 == 0 {
        RulerTickType::Medium
    } else {
        RulerTickType::Minor
    }
}

/// 生成可见范围内的全部标尺刻度。
///
/// 遍历 `floor(start_mm)` 到 `ceil(end_mm)` 闭区间；端点非整数时向外取整以覆盖完整
/// 可视范围。非有限输入或异常巨大的范围返回空列表（避免无界分配）。
///
/// 形参 `start_mm`：可见范围起点（毫米）；
/// 形参 `end_mm`：可见范围终点（毫米）。
pub fn ruler_ticks(start_mm: f32, end_mm: f32) -> Vec<RulerTick> {
    if !start_mm.is_finite() || !end_mm.is_finite() {
        return Vec::new();
    }
    let from = start_mm.floor() as i32;
    let to = end_mm.ceil() as i32;
    let count = i64::from(to) - i64::from(from) + 1;
    if count <= 0 || count > 100_000 {
        return Vec::new();
    }
    (from..=to)
        .map(|mm| RulerTick {
            mm,
            kind: ruler_tick_type(mm),
        })
        .collect()
}

/// 计算标尺/网格的可见毫米范围。
///
/// 对齐源 `DesignerScale.visibleMmRange`：内容像素小于视口时不可滚动（起点 0，终点为
/// 视口可容纳的毫米）；否则按滚动值取内容内偏移。非有限视口/内容返回 `(0, 0)`，
/// 非有限滚动值按 0 处理。
///
/// 形参 `viewport_px`：视口像素尺寸；
/// 形参 `content_mm`：可滚动内容（纸张）毫米尺寸；
/// 形参 `zoom`：画布缩放倍数；
/// 形参 `scroll_value`：滚动位置 `[0,1]`（0 为起点、1 为终点）。
pub fn visible_mm_range(
    viewport_px: f32,
    content_mm: f32,
    zoom: f32,
    scroll_value: f32,
) -> (f32, f32) {
    if !viewport_px.is_finite() || !content_mm.is_finite() {
        return (0.0, 0.0);
    }
    let scroll = if scroll_value.is_finite() {
        scroll_value
    } else {
        0.0
    };
    let content_px = mm_to_px(content_mm, zoom);
    let scrollable_px = (content_px - viewport_px).max(0.0);
    let offset_px = scroll * scrollable_px;
    let start_mm = px_to_mm(offset_px, zoom);
    (start_mm, start_mm + px_to_mm(viewport_px, zoom))
}

#[cfg(test)]
mod tests {
    use ol_core::print::model::PrintModel;

    use super::{
        Bounds, DEFAULT_GRID_STEP_MM, Handle, MARQUEE_THRESHOLD_PX, MIN_SIZE_MM, MM_TO_PX,
        PAPER_MIN_SIZE_MM, RulerTickType, ZOOM_MAX, ZOOM_MIN, ZOOM_OUT_STEP, ZOOM_STEP,
        canvas_to_paper_mm, clamp_model_at, clamp_to_paper, exceeds_drag_threshold, grid_step_mm,
        group_bounds, hit_test, is_quarter_turn, marquee_indices, mm_to_px, move_models,
        paper_to_canvas_px, px_to_mm, resize_model, rotate_model, ruler_tick_type, ruler_ticks,
        visible_mm_range, visual_bounds, visual_bounds_at, visual_metrics,
    };

    /// 毫米/像素断言容差。
    const EPS: f32 = 1e-4;

    /// 断言两个浮点值足够接近。
    ///
    /// 形参 `actual`：实际值；
    /// 形参 `expected`：期望值；
    /// 形参 `context`：断言上下文。
    fn assert_close(actual: f32, expected: f32, context: &str) {
        assert!(
            (actual - expected).abs() <= EPS,
            "{context}: 期望 {expected}，实际 {actual}"
        );
    }

    /// 构造无旋转组件模型。
    ///
    /// 形参 `left`：左边距（mm）；
    /// 形参 `top`：上边距（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）。
    fn component(left: i32, top: i32, width: i32, height: i32) -> PrintModel {
        PrintModel {
            classify: Some("box".to_owned()),
            left,
            top,
            width,
            height,
            ..PrintModel::default()
        }
    }

    /// 构造指定旋转角的组件模型。
    ///
    /// 形参 `left`：左边距（mm）；
    /// 形参 `top`：上边距（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）；
    /// 形参 `rotate`：旋转角（度）。
    fn rotated(left: i32, top: i32, width: i32, height: i32, rotate: i32) -> PrintModel {
        let mut model = component(left, top, width, height);
        model.rotate = rotate;
        model
    }

    #[test]
    fn should_expose_source_constants() {
        assert_close(MM_TO_PX, 96.0 / 25.4, "MM_TO_PX");
        assert_eq!(MIN_SIZE_MM, 2, "源 SelectionOverlay 组件最小 2mm");
        assert_eq!(PAPER_MIN_SIZE_MM, 10, "源纸张 resize 最小 10mm");
        assert_eq!(MARQUEE_THRESHOLD_PX, 3.0);
        assert_eq!(ZOOM_MIN, 0.2);
        assert_eq!(ZOOM_MAX, 5.0);
        assert_close(ZOOM_STEP, 1.1, "ZOOM_STEP");
        assert_close(ZOOM_OUT_STEP, 0.9, "ZOOM_OUT_STEP");
        assert_eq!(DEFAULT_GRID_STEP_MM, 5);
    }

    #[test]
    fn should_convert_mm_and_px_with_zoom() {
        assert_close(mm_to_px(25.4, 1.0), 96.0, "25.4mm=96px");
        for zoom in [0.2, 1.0, 5.0] {
            let px = mm_to_px(25.4, zoom);
            assert_close(px, 96.0 * zoom, "mm→px 随 zoom 线性");
            assert_close(px_to_mm(px, zoom), 25.4, "px→mm 往返");
        }
        // 吸附阈值换算：10px 在 zoom=1 时为 2.6458mm，zoom=2 时减半。
        assert_close(px_to_mm(10.0, 1.0), 2.645_833_3, "10px@1.0");
        assert_close(px_to_mm(10.0, 2.0), 1.322_916_7, "10px@2.0");
        // 非法 zoom 不得产生 NaN/Infinity。
        assert_eq!(px_to_mm(10.0, 0.0), 0.0);
        assert_eq!(px_to_mm(10.0, f32::NAN), 0.0);
        assert_eq!(mm_to_px(10.0, f32::NAN), 0.0);
    }

    #[test]
    fn should_convert_canvas_and_paper_coordinates() {
        let origin = (120.0, 80.0);
        for zoom in [0.2, 1.0, 5.0] {
            let (canvas_x, canvas_y) = paper_to_canvas_px(12.0, 34.0, origin, zoom);
            assert_close(
                canvas_x,
                origin.0 + mm_to_px(12.0, zoom),
                "纸张 mm→画布 px x",
            );
            assert_close(
                canvas_y,
                origin.1 + mm_to_px(34.0, zoom),
                "纸张 mm→画布 px y",
            );
            let (x, y) = canvas_to_paper_mm(canvas_x, canvas_y, origin, zoom);
            assert_close(x, 12.0, "画布 px→纸张 mm x");
            assert_close(y, 34.0, "画布 px→纸张 mm y");
        }
    }

    #[test]
    fn should_compute_visual_box_per_rotation() {
        // 0/180：视觉盒与模型盒一致（180 不交换宽高）。
        assert_eq!(
            visual_bounds(&component(10, 10, 30, 10)),
            Bounds::new(10.0, 10.0, 30.0, 10.0)
        );
        assert_eq!(
            visual_bounds(&rotated(10, 10, 30, 10, 180)),
            Bounds::new(10.0, 10.0, 30.0, 10.0)
        );
        // 90/270：宽高交换，绕节点中心旋转产生枢轴偏移。
        let quarter = Bounds::new(20.0, 0.0, 10.0, 30.0);
        assert_eq!(visual_bounds(&rotated(10, 10, 30, 10, 90)), quarter);
        assert_eq!(visual_bounds(&rotated(10, 10, 30, 10, 270)), quarter);
        // 与源 CanvasRotatedPickRealPipelineTest 一致：30×10@(15,15) 旋转 90 → (25,5,10,30)。
        assert_eq!(
            visual_bounds(&rotated(15, 15, 30, 10, 90)),
            Bounds::new(25.0, 5.0, 10.0, 30.0)
        );
        // 奇数尺寸产生半毫米偏移。
        let odd = visual_bounds(&rotated(10, 10, 30, 11, 90));
        assert_close(odd.left, 19.5, "奇数宽高 offsetX");
        assert_close(odd.top, 0.5, "奇数宽高 offsetY");
        assert_close(odd.width, 11.0, "奇数视觉宽");
        assert_close(odd.height, 30.0, "奇数视觉高");
        // 非 90/270 的角度按 0/180 处理（源 isQuarterTurn 只认 90/270）。
        assert_eq!(
            visual_bounds(&rotated(10, 10, 30, 10, 45)),
            Bounds::new(10.0, 10.0, 30.0, 10.0)
        );
        assert!(is_quarter_turn(90));
        assert!(is_quarter_turn(270));
        assert!(!is_quarter_turn(0));
        assert!(!is_quarter_turn(180));
        assert!(!is_quarter_turn(360));
    }

    #[test]
    fn should_report_visual_metrics_for_arbitrary_left_top() {
        let quarter = visual_metrics(30, 10, 90);
        assert_close(quarter.offset_x, 10.0, "offsetX");
        assert_close(quarter.offset_y, -10.0, "offsetY");
        assert_close(quarter.width, 10.0, "视觉宽");
        assert_close(quarter.height, 30.0, "视觉高");
        let upright = visual_metrics(30, 10, 0);
        assert_close(upright.offset_x, 0.0, "无旋转 offsetX");
        assert_close(upright.offset_y, 0.0, "无旋转 offsetY");
        let odd = visual_metrics(31, 10, 270);
        assert_close(odd.offset_x, 10.5, "奇数 offsetX");
        assert_close(odd.offset_y, -10.5, "奇数 offsetY");
        let at = visual_bounds_at(5.0, 6.0, 30, 10, 90);
        assert_eq!(at, Bounds::new(15.0, -4.0, 10.0, 30.0));
    }

    #[test]
    fn should_hit_test_topmost_visual_box() {
        let models = [component(0, 0, 20, 20), component(5, 5, 10, 10)];
        // 末位最顶层：重叠区命中后者。
        assert_eq!(hit_test(&models, 6.0, 6.0), Some(1));
        // 只落在底层组件内。
        assert_eq!(hit_test(&models, 15.0, 15.0), Some(0));
        // 右/下边缘不含（与 JavaFX Rectangle.contains 半开区间一致）。
        assert_eq!(hit_test(&models, 20.0, 20.0), None);
        assert_eq!(hit_test(&models, 0.0, 0.0), Some(0));
        assert_eq!(hit_test(&[], 1.0, 1.0), None);
        // 旋转组件按视觉盒命中：视觉独有区命中，模型独有区不命中。
        let rotated_models = [rotated(15, 15, 30, 10, 90)];
        assert_eq!(hit_test(&rotated_models, 30.0, 8.0), Some(0));
        assert_eq!(hit_test(&rotated_models, 18.0, 20.0), None);
    }

    #[test]
    fn should_clamp_single_model_by_visual_box() {
        let mut model = component(100, 100, 30, 10);
        clamp_to_paper(&mut model, 60.0, 40.0);
        assert_eq!((model.left, model.top), (30, 30));

        let mut model = component(-5, -8, 30, 10);
        clamp_to_paper(&mut model, 60.0, 40.0);
        assert_eq!((model.left, model.top), (0, 0));

        // 旋转 90：30×10 视觉盒 10×30，模型可行区间按枢轴偏移反解。
        let mut model = rotated(100, 100, 30, 10, 90);
        clamp_to_paper(&mut model, 60.0, 40.0);
        assert_eq!((model.left, model.top), (40, 20));
        let mut model = rotated(-100, -100, 30, 10, 90);
        clamp_to_paper(&mut model, 60.0, 40.0);
        assert_eq!((model.left, model.top), (-10, 10));

        // 组件比纸张还宽：模型 left 贴 0，视觉盒允许越出纸右（源行为）。
        let mut model = component(10, 10, 70, 10);
        clamp_to_paper(&mut model, 60.0, 40.0);
        assert_eq!((model.left, model.top), (0, 10));

        // 纸张不足组件尺寸时贴左上。
        let mut model = component(10, 10, 30, 10);
        clamp_to_paper(&mut model, 0.0, 0.0);
        assert_eq!((model.left, model.top), (0, 0));

        // 已在内保持不变。
        let mut model = component(10, 10, 30, 10);
        clamp_to_paper(&mut model, 60.0, 40.0);
        assert_eq!((model.left, model.top), (10, 10));
    }

    #[test]
    fn should_clamp_fractional_drag_landing_by_visual_box() {
        // 非四分之一转：可行区间 [0, 纸宽-组件宽]，按 Math.round 取整。
        assert_eq!(clamp_model_at(49.6, 30.4, 10, 10, 0, 60.0, 40.0), (50, 30));
        assert_eq!(clamp_model_at(-0.4, -0.4, 10, 10, 0, 60.0, 40.0), (0, 0));
        assert_eq!(
            clamp_model_at(100.0, 100.0, 10, 10, 0, 60.0, 40.0),
            (50, 30)
        );
        // 四分之一转：按枢轴偏移反解模型区间，先钳制后取整。
        assert_eq!(
            clamp_model_at(-9.6, 0.0, 30, 10, 90, 60.0, 40.0),
            (-10, 10),
            "视觉盒贴纸张左上"
        );
        assert_eq!(
            clamp_model_at(40.6, 100.0, 30, 10, 90, 60.0, 40.0),
            (40, 20),
            "视觉盒贴纸张右下"
        );
        // NaN 落点按 0 处理；+Infinity 被区间上界钳制，不产生 NaN。
        assert_eq!(
            clamp_model_at(f32::NAN, f32::INFINITY, 10, 10, 0, 60.0, 40.0),
            (0, 30)
        );
    }

    #[test]
    fn should_union_group_visual_bounds() {
        let models = [component(10, 10, 10, 10), component(20, 15, 10, 10)];
        let union = group_bounds(&models, &[0, 1]).expect("组包围盒应存在");
        assert_eq!(union, Bounds::new(10.0, 10.0, 20.0, 15.0));

        // 旋转组员按视觉盒参与并集。
        let models = [rotated(20, 20, 30, 10, 90), component(35, 10, 10, 10)];
        let union = group_bounds(&models, &[0, 1]).expect("旋转组包围盒应存在");
        assert_eq!(union, Bounds::new(30.0, 10.0, 15.0, 30.0));

        // 越界下标忽略；全无效或无下标返回 None。
        let union = group_bounds(&models, &[0, 9]).expect("有效下标应产生包围盒");
        assert_eq!(union, Bounds::new(30.0, 10.0, 10.0, 30.0));
        assert_eq!(group_bounds(&models, &[]), None);
        assert_eq!(group_bounds(&models, &[9]), None);
    }

    #[test]
    fn should_move_group_clamped_by_group_visual_box() {
        // 与源 CanvasMultiSelectTest 一致：组右缘 57mm，右拖 +30 仅允许 +3。
        let mut models = [component(45, 10, 10, 10), component(47, 12, 10, 10)];
        move_models(&mut models, &[0, 1], 30, 0, 60.0, 50.0);
        assert_eq!(
            models
                .iter()
                .map(|model| (model.left, model.top))
                .collect::<Vec<_>>(),
            [(48, 10), (50, 12)]
        );

        // 左移按组最小左缘钳制。
        let mut models = [component(10, 10, 10, 10), component(20, 15, 10, 10)];
        move_models(&mut models, &[0, 1], -30, 0, 60.0, 50.0);
        assert_eq!(
            models
                .iter()
                .map(|model| (model.left, model.top))
                .collect::<Vec<_>>(),
            [(0, 10), (10, 15)]
        );

        // 旋转组员用视觉盒钳制右缘：视觉右缘 45mm，右拖 +100 仅允许 +15。
        let mut models = [rotated(20, 20, 30, 10, 90), component(35, 10, 10, 10)];
        move_models(&mut models, &[0, 1], 100, 0, 60.0, 40.0);
        assert_eq!(
            models
                .iter()
                .map(|model| (model.left, model.top))
                .collect::<Vec<_>>(),
            [(35, 20), (50, 10)]
        );

        // 组比纸张还宽时贴左（步进被压到 0）。
        let mut models = [component(0, 0, 70, 10)];
        move_models(&mut models, &[0], 5, 0, 60.0, 40.0);
        assert_eq!(models[0].left, 0);

        // 重复下标只位移一次；越界下标忽略；空下标不动作。
        let mut models = [component(10, 10, 10, 10)];
        move_models(&mut models, &[0, 0], 2, 0, 60.0, 40.0);
        assert_eq!(models[0].left, 12);
        move_models(&mut models, &[9], 5, 0, 60.0, 40.0);
        assert_eq!(models[0].left, 12);
        move_models(&mut models, &[], 5, 0, 60.0, 40.0);
        assert_eq!(models[0].left, 12);
    }

    #[test]
    fn should_resize_from_handles_with_opposite_anchor() {
        // SE：按裸位移取整（源 SnapGuideTest resize 用例：+1.5mm → 22mm），位置不变。
        let mut model = component(10, 10, 20, 20);
        resize_model(&mut model, Handle::SE, 1.5, 0.0, 60.0, 40.0);
        assert_eq!(
            (model.left, model.top, model.width, model.height),
            (10, 10, 22, 20)
        );

        // SE 两轴同时扩张：21.5→22、22.5→23（Java Math.round 半进）。
        let mut model = component(10, 10, 20, 20);
        resize_model(&mut model, Handle::SE, 1.5, 2.5, 60.0, 40.0);
        assert_eq!(
            (model.left, model.top, model.width, model.height),
            (10, 10, 22, 23)
        );

        // NW：对侧边（右/下）固定，左/上移动。
        let mut model = component(10, 10, 20, 20);
        resize_model(&mut model, Handle::NW, 2.0, 3.0, 60.0, 40.0);
        assert_eq!(
            (model.left, model.top, model.width, model.height),
            (12, 13, 18, 17)
        );

        // NW 越过对边：宽高塌缩到 2mm，不翻转。
        let mut model = component(10, 10, 20, 20);
        resize_model(&mut model, Handle::NW, 100.0, 100.0, 60.0, 40.0);
        assert_eq!(
            (model.left, model.top, model.width, model.height),
            (28, 28, 2, 2)
        );

        // E/S 增长钳制到纸张边界，W/N 收缩钳制到 0。
        let mut model = component(10, 10, 20, 20);
        resize_model(&mut model, Handle::E, 100.0, 0.0, 60.0, 40.0);
        assert_eq!((model.left, model.width), (10, 50));
        let mut model = component(10, 10, 20, 20);
        resize_model(&mut model, Handle::W, -100.0, 0.0, 60.0, 40.0);
        assert_eq!((model.left, model.width), (0, 30));
        let mut model = component(10, 10, 20, 20);
        resize_model(&mut model, Handle::S, 0.0, 100.0, 60.0, 40.0);
        assert_eq!((model.top, model.height), (10, 30));
        let mut model = component(10, 10, 20, 20);
        resize_model(&mut model, Handle::N, 0.0, -100.0, 60.0, 40.0);
        assert_eq!((model.top, model.height), (0, 30));

        // E 向左越过对边：宽塌缩到 2mm，left 不变。
        let mut model = component(10, 10, 20, 20);
        resize_model(&mut model, Handle::E, -100.0, 0.0, 60.0, 40.0);
        assert_eq!((model.left, model.width), (10, 2));

        // 非有限位移视为 0，不修改几何。
        let mut model = component(10, 10, 20, 20);
        resize_model(&mut model, Handle::SE, f32::NAN, f32::INFINITY, 60.0, 40.0);
        assert_eq!(
            (model.left, model.top, model.width, model.height),
            (10, 10, 20, 20)
        );
    }

    #[test]
    fn should_resize_quarter_turn_by_visual_box() {
        // 30×10 rotate=90 的视觉盒 10×30@(25,5)；SE 右拖 +2 → 视觉 12×30。
        let mut model = rotated(15, 15, 30, 10, 90);
        resize_model(&mut model, Handle::SE, 2.0, 0.0, 60.0, 40.0);
        assert_eq!(
            (model.left, model.top, model.width, model.height),
            (16, 14, 30, 12)
        );

        // NW 对角拖 +2/+3：视觉盒 8×27@(27,8)，反解模型几何的 .5 取整按 Java 半进。
        let mut model = rotated(15, 15, 30, 10, 90);
        resize_model(&mut model, Handle::NW, 2.0, 3.0, 60.0, 40.0);
        assert_eq!(
            (model.left, model.top, model.width, model.height),
            (18, 18, 27, 8)
        );

        // 视觉盒完整落在纸张内：东侧钳制到纸右 60。
        let mut model = rotated(15, 15, 30, 10, 90);
        resize_model(&mut model, Handle::E, 100.0, 0.0, 60.0, 40.0);
        assert_eq!(
            (model.left, model.top, model.width, model.height),
            (28, 3, 30, 35)
        );
    }

    #[test]
    fn should_rotate_about_pivot_keeping_visual_position() {
        // 以视觉中心为枢轴旋转：left/top 不变（视觉盒中心 = 模型中心）。
        for rotate in [90, 180, 270, 0] {
            let mut model = component(10, 10, 30, 10);
            rotate_model(&mut model, rotate, (25.0, 15.0));
            assert_eq!(
                (model.left, model.top, model.rotate),
                (10, 10, rotate),
                "rotate={rotate}"
            );
        }

        // 以视觉左上角为枢轴：旋转 90 后该角留在原位。
        let mut model = component(10, 10, 30, 10);
        rotate_model(&mut model, 90, (10.0, 10.0));
        assert_eq!((model.left, model.top, model.rotate), (0, 20, 90));

        // 以视觉右下角为枢轴：旋转 90 后该角留在原位。
        let mut model = component(10, 10, 30, 10);
        rotate_model(&mut model, 90, (40.0, 20.0));
        assert_eq!((model.left, model.top, model.rotate), (20, 0, 90));

        // 非中心枢轴按归一化位置映射并四舍五入到整数模型坐标。
        let mut model = component(10, 10, 30, 10);
        rotate_model(&mut model, 90, (10.5, 10.5));
        assert_eq!((model.left, model.top), (0, 19));

        // 奇数尺寸以中心旋转仍保持整数坐标。
        let mut model = component(10, 10, 31, 10);
        rotate_model(&mut model, 90, (25.5, 15.0));
        assert_eq!((model.left, model.top), (10, 10));
    }

    #[test]
    fn should_select_marquee_by_strict_intersection() {
        let models = [
            component(10, 10, 10, 10),
            component(20, 15, 10, 10),
            component(40, 35, 10, 10),
        ];
        // 纸张位于 (20,15)mm：框选画布局部 (5,5)→(55,40)mm，扣除纸张原点后换算回纸张内 mm。
        let origin = (mm_to_px(20.0, 1.0), mm_to_px(15.0, 1.0));
        let rect = (
            mm_to_px(5.0, 1.0),
            mm_to_px(5.0, 1.0),
            mm_to_px(50.0, 1.0),
            mm_to_px(35.0, 1.0),
        );
        assert_eq!(marquee_indices(&models, rect, origin, 1.0), vec![0, 1]);

        // 反向拖拽（负宽高）归一化后等价。
        let reversed = (
            mm_to_px(55.0, 1.0),
            mm_to_px(40.0, 1.0),
            -mm_to_px(50.0, 1.0),
            -mm_to_px(35.0, 1.0),
        );
        assert_eq!(marquee_indices(&models, reversed, origin, 1.0), vec![0, 1]);

        // zoom=2：画布 px 按 zoom 缩放后仍还原同一 mm 框选（局部毫米 × zoom + 缩放后的纸张原点）。
        let origin = (mm_to_px(20.0, 2.0), mm_to_px(15.0, 2.0));
        let rect = (
            mm_to_px(5.0, 2.0),
            mm_to_px(5.0, 2.0),
            mm_to_px(50.0, 2.0),
            mm_to_px(35.0, 2.0),
        );
        assert_eq!(marquee_indices(&models, rect, origin, 2.0), vec![0, 1]);

        // 旋转组件按视觉盒相交：视觉盒 (25,5,10,30) 与 (20,0)-(30,10) 重叠。
        let models = [rotated(15, 15, 30, 10, 90)];
        let rect = (
            mm_to_px(20.0, 1.0),
            0.0,
            mm_to_px(10.0, 1.0),
            mm_to_px(10.0, 1.0),
        );
        assert_eq!(marquee_indices(&models, rect, (0.0, 0.0), 1.0), vec![0]);

        // 仅边缘接触不算相交（严格相交，与源一致）。
        let models = [component(10, 10, 10, 10)];
        let touch = (0.0, 0.0, mm_to_px(10.0, 1.0), mm_to_px(30.0, 1.0));
        assert!(marquee_indices(&models, touch, (0.0, 0.0), 1.0).is_empty());
        let overlap = (0.0, 0.0, mm_to_px(10.1, 1.0), mm_to_px(30.0, 1.0));
        assert_eq!(marquee_indices(&models, overlap, (0.0, 0.0), 1.0), vec![0]);

        // 零面积框与空模型列表不选中任何组件。
        assert!(marquee_indices(&models, (0.0, 0.0, 0.0, 0.0), (0.0, 0.0), 1.0).is_empty());
        assert!(marquee_indices(&[], rect, (0.0, 0.0), 1.0).is_empty());
    }

    #[test]
    fn should_apply_drag_threshold_on_scene_pixels() {
        // 2px×2px = 2.828px < 3px：视为点击。
        assert!(!exceeds_drag_threshold(
            (0.0, 0.0),
            (2.0, 2.0),
            MARQUEE_THRESHOLD_PX
        ));
        // 恰好 3px 达到阈值（源判断为 distance < 3 时不启动）。
        assert!(exceeds_drag_threshold(
            (0.0, 0.0),
            (3.0, 0.0),
            MARQUEE_THRESHOLD_PX
        ));
        assert!(exceeds_drag_threshold(
            (0.0, 0.0),
            (0.0, -5.0),
            MARQUEE_THRESHOLD_PX
        ));
        assert!(!exceeds_drag_threshold(
            (1.0, 1.0),
            (1.0, 1.0),
            MARQUEE_THRESHOLD_PX
        ));
    }

    #[test]
    fn should_compute_grid_and_ruler_ticks() {
        assert_eq!(grid_step_mm(0), 5);
        assert_eq!(grid_step_mm(-3), 5);
        assert_eq!(grid_step_mm(5), 5);
        assert_eq!(grid_step_mm(12), 12);

        assert_eq!(ruler_tick_type(10), RulerTickType::Major);
        assert_eq!(ruler_tick_type(0), RulerTickType::Major);
        assert_eq!(ruler_tick_type(5), RulerTickType::Medium);
        assert_eq!(ruler_tick_type(1), RulerTickType::Minor);
        assert_eq!(ruler_tick_type(-10), RulerTickType::Major);
        assert_eq!(ruler_tick_type(-5), RulerTickType::Medium);
        assert_eq!(ruler_tick_type(-1), RulerTickType::Minor);

        // floor(start) 到 ceil(end) 闭区间。
        let ticks = ruler_ticks(0.2, 10.2);
        assert_eq!(ticks.len(), 12);
        assert_eq!((ticks[0].mm, ticks[0].kind), (0, RulerTickType::Major));
        assert_eq!((ticks[11].mm, ticks[11].kind), (11, RulerTickType::Minor));
        assert_eq!(
            ticks.iter().find(|tick| tick.mm == 5).map(|tick| tick.kind),
            Some(RulerTickType::Medium)
        );
        assert_eq!(ruler_ticks(-0.2, 0.2).len(), 3);
        assert!(ruler_ticks(f32::NAN, 10.0).is_empty());
        assert!(ruler_ticks(0.0, f32::INFINITY).is_empty());
    }

    #[test]
    fn should_compute_visible_mm_range_by_zoom_and_scroll() {
        // 视口 60mm、内容 120mm、滚到中间：可见 30..90mm。
        let viewport = mm_to_px(60.0, 1.0);
        let (start, end) = visible_mm_range(viewport, 120.0, 1.0, 0.5);
        assert_close(start, 30.0, "scroll=0.5 起点");
        assert_close(end, 90.0, "scroll=0.5 终点");

        for zoom in [0.2, 1.0, 5.0] {
            let viewport = mm_to_px(60.0, zoom);
            let (start, end) = visible_mm_range(viewport, 120.0, zoom, 0.0);
            assert_close(start, 0.0, "起点");
            assert_close(end, 60.0, "终点");
            let (start, end) = visible_mm_range(viewport, 120.0, zoom, 1.0);
            assert_close(start, 60.0, "滚到底起点");
            assert_close(end, 120.0, "滚到底终点");
        }

        // 内容小于视口：不可滚动，终点为视口能容纳的 mm。
        let viewport = mm_to_px(200.0, 1.0);
        let (start, end) = visible_mm_range(viewport, 120.0, 1.0, 0.7);
        assert_close(start, 0.0, "不可滚动起点");
        assert_close(end, 200.0, "不可滚动终点");

        // 非法 zoom：换算为 0，不产生 NaN。
        let (start, end) = visible_mm_range(100.0, 120.0, 0.0, 0.5);
        assert_eq!((start, end), (0.0, 0.0));
    }
}
