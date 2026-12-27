//! 设计器画布交互状态机：指针事件 → 临时预览 → 释放一次提交。
//!
//! 核心逻辑：所有指针坐标使用「工作区逻辑像素」（zoom=1 基准，等价源 JavaFX `paperPane`
//! 局部坐标），毫米换算恒按 [`MM_TO_PX`](crate::designer::geometry::MM_TO_PX)；画布缩放只在
//! 阈值与纸张拖拽边界处参与（框选/拖拽死区 3 场景像素、吸附阈值 10 场景像素、纸张拖拽边界
//! 对齐源 `DesignerScale.dragBoundMm`）。按下时捕获原始几何，拖拽期间只更新状态机内的预览
//! 副本与参考线，鼠标释放时才调用一次上下文命令/事务提交（一次手势一个撤销项）；Esc 丢弃
//! 预览并恢复原状，不压栈。
//!
//! 设计意图：交互判定与 Slint 完全解耦，UI 只把指针事件、目标节点与视口尺寸转发进来，
//! 并按 [`CanvasEffect`] 重绘叠层/参考线、刷新选中与属性；源画布无旋转手柄（旋转仅由属性
//! 面板命令触发），故状态机不提供旋转拖拽状态。
//!
//! 参考线生命周期：拖拽中随吸附实时显示，释放后保留 [`GUIDE_CLEAR_DELAY_MS`] 毫秒，
//! 由 UI 轮询 [`CanvasInteraction::tick`]（注入毫秒时钟）清除；空白/纸张/组件按下
//! 立即清线（源缩放手柄按下不清）。
//!
//! 空白首击契约：已有选中时空白按下只清空选中，不消费事件也不启动框选，本次手势应交由
//! UI 滚动容器平移（源 `ScrollPane` pannable 语义）；无选中时空白手势独占框选。

use ol_core::error::AppError;
use ol_core::javacompat::floatdec::java_round;
use ol_core::print::model::PrintModel;
use std::mem;

use super::context::{DesignerContext, DesignerSelection};
use super::geometry::{
    self, Bounds, Handle, MARQUEE_THRESHOLD_PX, PAPER_MIN_SIZE_MM, ZOOM_OUT_STEP, ZOOM_STEP,
    clamp_group_step, mm_to_px, px_to_mm,
};
use super::model::DesignerDoc;
use super::snap::{self, Guide, SnapResult};

/// 参考线保留时长（毫秒），对齐源 `SnapGuide.CLEAR_DELAY_MS`。
pub const GUIDE_CLEAR_DELAY_MS: u64 = 1000;

/// 组件缩放手柄边长（逻辑像素），对齐源 `SelectionOverlay.HANDLE_SIZE`。
pub const HANDLE_SIZE_PX: f32 = 8.0;

/// 组件缩放手柄中心外扩量（逻辑像素），等于半个边长。
pub const HANDLE_MARGIN_PX: f32 = HANDLE_SIZE_PX / 2.0;

/// 单次指针事件可携带的修饰键状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    /// Ctrl 是否按下（画布语义：Ctrl/Shift 点击切换选中，Ctrl 拖拽禁用吸附）。
    pub ctrl: bool,
    /// Shift 是否按下（画布语义：与 Ctrl 同为切换选中）。
    pub shift: bool,
}

/// 画布工作区信息：指针坐标以「工作区逻辑像素（zoom=1 基准）」给出，滚动偏移由 UI 折算。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CanvasView {
    /// 工作区视口尺寸（逻辑像素，等价源 `paperPane` 宽高），纸张拖拽边界据此计算。
    pub viewport_px: (f32, f32),
}

impl CanvasView {
    /// 以视口尺寸创建画布视图信息。
    ///
    /// 形参 `viewport_px`：工作区视口宽高（逻辑像素）。
    pub fn new(viewport_px: (f32, f32)) -> Self {
        Self { viewport_px }
    }
}

/// 指针按下时命中的画布目标（由 UI 的节点拾取或 [`pick_target`] 给出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasTarget {
    /// 工作区空白（纸张外灰色区域）。
    Empty,
    /// 纸张主体。
    Paper,
    /// 纸张右下角缩放柄。
    PaperResize,
    /// 某个组件的透明拾取层。
    Model(usize),
    /// 单选焦点组件的 8 向缩放手柄。
    ModelHandle(Handle),
}

/// 画布输入事件（纯枚举，不依赖 Slint）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CanvasEvent {
    /// 鼠标 / 触控按下。
    Press {
        /// 工作区逻辑像素 x。
        x: f32,
        /// 工作区逻辑像素 y。
        y: f32,
        /// 命中的画布目标。
        target: CanvasTarget,
        /// 修饰键。
        modifiers: Modifiers,
    },
    /// 拖拽（主键保持按下）。
    Drag {
        /// 工作区逻辑像素 x。
        x: f32,
        /// 工作区逻辑像素 y。
        y: f32,
        /// Ctrl 是否按下（拖拽中禁用吸附）。
        ctrl: bool,
    },
    /// 释放（源拖拽落位按最后一次拖拽位置，释放坐标只参与点击死区判定）。
    Release {
        /// 工作区逻辑像素 x。
        x: f32,
        /// 工作区逻辑像素 y。
        y: f32,
        /// 当前毫秒时钟（参考线保留窗口起点）。
        now_ms: u64,
    },
    /// 双击（源画布未绑定双击行为，保留事件占位）。
    DoubleClick {
        /// 工作区逻辑像素 x。
        x: f32,
        /// 工作区逻辑像素 y。
        y: f32,
        /// 命中的画布目标。
        target: CanvasTarget,
    },
    /// 右键菜单请求（源画布未绑定右键行为，保留事件占位）。
    ContextMenu {
        /// 工作区逻辑像素 x。
        x: f32,
        /// 工作区逻辑像素 y。
        y: f32,
        /// 命中的画布目标。
        target: CanvasTarget,
    },
    /// Ctrl+滚轮缩放；未按 Ctrl 由 UI 走普通滚动。
    Wheel {
        /// 滚轮纵向增量（正为向上）。
        delta_y: f32,
        /// Ctrl 是否按下。
        ctrl: bool,
    },
    /// Esc：取消当前手势（画布空闲时由快捷键层清空选中）。
    Escape,
}

/// 画布交互对外效果：UI 据此重绘叠层、刷新参考线/选中并提交编辑。
#[derive(Debug, Clone, PartialEq)]
pub enum CanvasEffect {
    /// 重绘画布/叠层（预览几何、框选矩形或缩放变化）。
    Redraw,
    /// 同步吸附参考线（空列表表示清除）。
    Guides(Vec<Guide>),
    /// 选中集发生变化。
    SelectionChanged,
    /// 画布手势已提交文档编辑。
    EditCommitted,
}

/// 当前手势阶段（测试与 UI 状态查询）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasPhase {
    /// 空闲。
    Idle,
    /// 拖动组件（单选或组拖）。
    Dragging,
    /// 橡皮筋框选。
    Marquee,
    /// 组件缩放手柄拖拽。
    Resizing,
    /// 纸张主体拖拽。
    PaperDragging,
    /// 纸张缩放柄拖拽。
    PaperResizing,
}

/// 拖拽成员：组件下标、按下时几何快照与当前预览坐标。
#[derive(Debug, Clone, PartialEq)]
pub struct DragMember {
    /// 组件在 `doc.models` 中的下标。
    pub index: usize,
    /// 按下时的完整几何快照（缩放/落位钳制基准）。
    pub original: PrintModel,
    /// 预览 left（毫米）。
    pub left: i32,
    /// 预览 top（毫米）。
    pub top: i32,
}

/// 画布交互状态机：持有当前手势的临时预览与参考线状态。
///
/// 文档只在释放时通过上下文提交；取消/未越过死区的手势不产生任何文档变更。
#[derive(Debug, Default)]
pub struct CanvasInteraction {
    /// 当前手势阶段及预览数据。
    phase: Phase,
    /// 当前吸附参考线。
    guides: Vec<Guide>,
    /// 参考线自动清除截止时间（毫秒注入时钟）；`None` 表示无待清除窗口。
    guide_expire_ms: Option<u64>,
}

impl CanvasInteraction {
    /// 创建空闲的画布交互状态机。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前手势阶段。
    pub fn phase(&self) -> CanvasPhase {
        match &self.phase {
            Phase::Idle => CanvasPhase::Idle,
            Phase::Dragging(_) => CanvasPhase::Dragging,
            Phase::Marquee(_) => CanvasPhase::Marquee,
            Phase::Resizing(_) => CanvasPhase::Resizing,
            Phase::PaperDragging(_) => CanvasPhase::PaperDragging,
            Phase::PaperResizing(_) => CanvasPhase::PaperResizing,
        }
    }

    /// 返回当前参考线（纸张内毫米）。
    pub fn guides(&self) -> &[Guide] {
        &self.guides
    }

    /// 返回拖拽成员预览（下标、原始几何与预览坐标）；非拖拽阶段为 `None`。
    pub fn drag_members(&self) -> Option<&[DragMember]> {
        match &self.phase {
            Phase::Dragging(state) => Some(&state.members),
            _ => None,
        }
    }

    /// 返回框选矩形（工作区逻辑像素，已归一化为左上角 + 宽高）；未达阈值或非框选阶段为 `None`。
    pub fn marquee_rect(&self) -> Option<Bounds> {
        match &self.phase {
            Phase::Marquee(state) if state.started => {
                Some(normalized_bounds(state.start_px, state.current_px))
            }
            _ => None,
        }
    }

    /// 返回组件缩放预览模型；非缩放阶段为 `None`。
    pub fn resize_preview(&self) -> Option<&PrintModel> {
        match &self.phase {
            Phase::Resizing(state) => Some(&state.preview),
            _ => None,
        }
    }

    /// 返回被缩放的焦点组件下标；非缩放阶段为 `None`。
    pub fn resize_focus(&self) -> Option<usize> {
        match &self.phase {
            Phase::Resizing(state) => Some(state.index),
            _ => None,
        }
    }

    /// 返回纸张拖拽/缩放的预览模型；非纸张手势阶段为 `None`。
    pub fn paper_preview(&self) -> Option<&PrintModel> {
        match &self.phase {
            Phase::PaperDragging(state) => Some(&state.preview),
            Phase::PaperResizing(state) => Some(&state.preview),
            _ => None,
        }
    }

    /// 处理一个画布事件并返回 UI 需要执行的效果。
    ///
    /// 按下/拖拽/滚轮/取消不产生错误；释放时提交编辑命令可能返回错误（快照序列化等内部
    /// 故障），错误向上透传且状态机已回到空闲，不会留下半截手势。
    ///
    /// 形参 `ctx`：设计器上下文（文档、选中、缩放与撤销栈的唯一事实源）；
    /// 形参 `view`：画布工作区信息（视口逻辑像素尺寸）；
    /// 形参 `event`：画布输入事件。
    pub fn handle(
        &mut self,
        ctx: &mut DesignerContext,
        view: CanvasView,
        event: CanvasEvent,
    ) -> Result<Vec<CanvasEffect>, AppError> {
        match event {
            CanvasEvent::Press {
                x,
                y,
                target,
                modifiers,
            } => Ok(self.press(ctx, x, y, target, modifiers)),
            CanvasEvent::Drag { x, y, ctrl } => Ok(self.drag(ctx, view, x, y, ctrl)),
            CanvasEvent::Release { x, y, now_ms } => self.release(ctx, x, y, now_ms),
            CanvasEvent::Wheel { delta_y, ctrl } => Ok(self.wheel(ctx, delta_y, ctrl)),
            CanvasEvent::Escape => Ok(self.cancel()),
            // 源画布未绑定双击/右键行为：保留事件入口但不改变状态。
            CanvasEvent::DoubleClick { .. } | CanvasEvent::ContextMenu { .. } => Ok(Vec::new()),
        }
    }

    /// 驱动参考线超时清除（由 UI 以毫秒时钟轮询）。
    ///
    /// 形参 `now_ms`：当前毫秒时钟。
    pub fn tick(&mut self, now_ms: u64) -> Vec<CanvasEffect> {
        let Some(expire) = self.guide_expire_ms else {
            return Vec::new();
        };
        if now_ms < expire {
            return Vec::new();
        }
        self.guide_expire_ms = None;
        self.guides.clear();
        vec![CanvasEffect::Guides(Vec::new())]
    }

    /// 取消当前手势（Esc/失焦）：丢弃预览并清除参考线，不修改文档、不压栈。
    pub fn cancel(&mut self) -> Vec<CanvasEffect> {
        let was_active = !matches!(&self.phase, Phase::Idle);
        self.phase = Phase::Idle;
        let mut effects = Vec::new();
        if was_active {
            effects.push(CanvasEffect::Redraw);
        }
        if self.clear_guides() {
            effects.push(CanvasEffect::Guides(Vec::new()));
        }
        effects
    }

    /// 处理按下：确定手势阶段并按源语义更新选中集。
    ///
    /// 形参 `ctx`：设计器上下文；
    /// 形参 `x`：工作区逻辑像素 x；
    /// 形参 `y`：工作区逻辑像素 y；
    /// 形参 `target`：命中的画布目标；
    /// 形参 `modifiers`：修饰键。
    fn press(
        &mut self,
        ctx: &mut DesignerContext,
        x: f32,
        y: f32,
        target: CanvasTarget,
        modifiers: Modifiers,
    ) -> Vec<CanvasEffect> {
        let mut effects = Vec::new();
        self.phase = Phase::Idle;
        match target {
            CanvasTarget::Empty => {
                self.hide_guides_effect(&mut effects);
                if !ctx.selection().is_empty() {
                    // 源语义：已有选中时空白首击只取消选中，本手势不启动框选；
                    // press 不被消费，本次拖动应交由 UI 滚动容器平移。
                    if ctx.clear_selection() {
                        effects.push(CanvasEffect::SelectionChanged);
                    }
                } else {
                    self.phase = Phase::Marquee(Box::new(MarqueeState {
                        start_px: (x, y),
                        current_px: (x, y),
                        started: false,
                    }));
                }
            }
            CanvasTarget::Paper => {
                self.hide_guides_effect(&mut effects);
                if ctx.select_paper() {
                    effects.push(CanvasEffect::SelectionChanged);
                }
                let original = ctx.doc().paper.clone();
                self.phase = Phase::PaperDragging(Box::new(PaperDragState {
                    start_px: (x, y),
                    preview: original.clone(),
                    original,
                }));
            }
            CanvasTarget::PaperResize => {
                // 源纸张缩放柄按下不清参考线（与纸张主体/组件按下不同）。
                let original = ctx.doc().paper.clone();
                self.phase = Phase::PaperResizing(Box::new(PaperResizeState {
                    start_px: (x, y),
                    preview: original.clone(),
                    original,
                }));
            }
            CanvasTarget::Model(index) => {
                self.hide_guides_effect(&mut effects);
                if modifiers.ctrl || modifiers.shift {
                    // Ctrl/Shift 点击 = 切换选中，不启动拖拽。
                    if ctx.toggle_model(index) {
                        effects.push(CanvasEffect::SelectionChanged);
                    }
                } else {
                    let multi_selected = !ctx.selection().paper()
                        && ctx.selection().models().len() >= 2
                        && ctx.selection().contains_model(index);
                    if !multi_selected && ctx.select_model_only(index) {
                        effects.push(CanvasEffect::SelectionChanged);
                    }
                    let indices = ctx.selection().models().indices().to_vec();
                    if !indices.is_empty() {
                        self.phase = Phase::Dragging(Box::new(DragState::capture(
                            ctx.doc(),
                            &indices,
                            (x, y),
                        )));
                    }
                }
            }
            CanvasTarget::ModelHandle(handle) => {
                // 缩放手柄只存在于单选非纸张组件；无焦点时视为无操作。
                // 源缩放手柄按下不清参考线（保留上一轮释放后的 1s 窗口）。
                if let Some(index) = ctx.selection().focus_model()
                    && let Some(model) = ctx.doc().models.get(index)
                {
                    self.phase = Phase::Resizing(Box::new(ResizeState {
                        index,
                        start_px: (x, y),
                        preview: model.clone(),
                        original: model.clone(),
                        handle,
                        dx_mm: 0.0,
                        dy_mm: 0.0,
                        dragged: false,
                    }));
                }
            }
        }
        effects
    }

    /// 处理拖拽：只更新临时预览与参考线，不写文档。
    ///
    /// 形参 `ctx`：设计器上下文；
    /// 形参 `view`：画布工作区信息；
    /// 形参 `x`：工作区逻辑像素 x；
    /// 形参 `y`：工作区逻辑像素 y；
    /// 形参 `ctrl`：Ctrl 是否按下（拖拽禁用吸附）。
    fn drag(
        &mut self,
        ctx: &mut DesignerContext,
        view: CanvasView,
        x: f32,
        y: f32,
        ctrl: bool,
    ) -> Vec<CanvasEffect> {
        let phase = mem::replace(&mut self.phase, Phase::Idle);
        let mut effects = Vec::new();
        self.phase = match phase {
            Phase::Dragging(mut state) => {
                state.dragged = true;
                let dx = px_to_mm(x - state.start_px.0, 1.0);
                let dy = px_to_mm(y - state.start_px.1, 1.0);
                state.update_preview(ctx.doc(), dx, dy);
                state.snap = if ctrl {
                    SnapResult::none()
                } else {
                    state.compute_snap(ctx.doc(), ctx.zoom())
                };
                self.guides = state.snap.guides.clone();
                self.guide_expire_ms = None;
                effects.push(CanvasEffect::Redraw);
                effects.push(CanvasEffect::Guides(self.guides.clone()));
                Phase::Dragging(state)
            }
            Phase::Marquee(mut state) => {
                // 源死区以场景像素判定：逻辑像素 × zoom 等于屏幕像素。
                let threshold = MARQUEE_THRESHOLD_PX / ctx.zoom();
                state.started = state.started
                    || geometry::exceeds_drag_threshold(state.start_px, (x, y), threshold);
                state.current_px = (x, y);
                if state.started {
                    effects.push(CanvasEffect::Redraw);
                }
                Phase::Marquee(state)
            }
            Phase::Resizing(mut state) => {
                // 源仅在 MOUSE_DRAGGED 中改几何：记录是否真正拖动，纯点击不得触发钳制。
                state.dragged = true;
                state.dx_mm = px_to_mm(x - state.start_px.0, 1.0);
                state.dy_mm = px_to_mm(y - state.start_px.1, 1.0);
                state.preview = state.original.clone();
                geometry::resize_model(
                    &mut state.preview,
                    state.handle,
                    state.dx_mm,
                    state.dy_mm,
                    ctx.doc().paper.width as f32,
                    ctx.doc().paper.height as f32,
                );
                effects.push(CanvasEffect::Redraw);
                Phase::Resizing(state)
            }
            Phase::PaperDragging(mut state) => {
                let dx = px_to_mm(x - state.start_px.0, 1.0);
                let dy = px_to_mm(y - state.start_px.1, 1.0);
                let bound_w = px_to_mm(view.viewport_px.0, ctx.zoom().min(1.0));
                let bound_h = px_to_mm(view.viewport_px.1, ctx.zoom().min(1.0));
                state.preview.left = clamp_drag_mm(
                    state.original.left as f32,
                    dx,
                    bound_w,
                    state.original.width as f32,
                );
                state.preview.top = clamp_drag_mm(
                    state.original.top as f32,
                    dy,
                    bound_h,
                    state.original.height as f32,
                );
                effects.push(CanvasEffect::Redraw);
                Phase::PaperDragging(state)
            }
            Phase::PaperResizing(mut state) => {
                let dw = px_to_mm(x - state.start_px.0, 1.0);
                let dh = px_to_mm(y - state.start_px.1, 1.0);
                let min_size = PAPER_MIN_SIZE_MM as f32;
                state.preview.width = java_round((state.original.width as f32 + dw).max(min_size));
                state.preview.height =
                    java_round((state.original.height as f32 + dh).max(min_size));
                effects.push(CanvasEffect::Redraw);
                Phase::PaperResizing(state)
            }
            Phase::Idle => Phase::Idle,
        };
        effects
    }

    /// 处理释放：按最后一次拖拽预览落位并一次提交编辑（或按松手点框选）。
    ///
    /// 形参 `ctx`：设计器上下文；
    /// 形参 `x`：工作区逻辑像素 x（框选终点与点击死区判定）；
    /// 形参 `y`：工作区逻辑像素 y；
    /// 形参 `now_ms`：当前毫秒时钟（参考线保留窗口起点）。
    fn release(
        &mut self,
        ctx: &mut DesignerContext,
        x: f32,
        y: f32,
        now_ms: u64,
    ) -> Result<Vec<CanvasEffect>, AppError> {
        let phase = mem::replace(&mut self.phase, Phase::Idle);
        let mut effects = Vec::new();
        match phase {
            Phase::Dragging(state) => {
                let threshold = MARQUEE_THRESHOLD_PX / ctx.zoom();
                let beyond = geometry::exceeds_drag_threshold(state.start_px, (x, y), threshold);
                if state.dragged && beyond {
                    let placements = final_placements(&state, ctx.doc());
                    let changed = ctx.commit_positions(&placements)?;
                    if changed {
                        effects.push(CanvasEffect::EditCommitted);
                    }
                    if !self.guides.is_empty() {
                        self.guide_expire_ms = Some(now_ms.saturating_add(GUIDE_CLEAR_DELAY_MS));
                    }
                    effects.push(CanvasEffect::Redraw);
                    effects.push(CanvasEffect::Guides(self.guides.clone()));
                } else if self.clear_guides() {
                    // 点击抖动：不落位吸附，参考线立即隐藏。
                    effects.push(CanvasEffect::Guides(Vec::new()));
                }
            }
            Phase::Marquee(state) => {
                if state.started {
                    let rect = normalized_rect(state.start_px, (x, y));
                    let origin = paper_origin_px(ctx.doc());
                    let indices = geometry::marquee_indices(&ctx.doc().models, rect, origin, 1.0);
                    ctx.set_model_selection(indices);
                    effects.push(CanvasEffect::SelectionChanged);
                    effects.push(CanvasEffect::Redraw);
                }
            }
            Phase::Resizing(state) => {
                // 源 release 只 commit 不写几何：未收到拖拽事件（纯点击手柄）不得调用
                // `resize_at`——它会按最小尺寸钳制 1mm 高线条并移动 N/S 侧 top。
                if state.dragged {
                    // 源缩放手柄闭包捕获按下时的组件对象：即使手势期间焦点变化，
                    // 释放仍写回按下时捕获的下标。
                    let changed = ctx.resize_at(
                        state.index,
                        &state.original,
                        state.handle,
                        state.dx_mm,
                        state.dy_mm,
                    )?;
                    if changed {
                        effects.push(CanvasEffect::EditCommitted);
                    }
                }
                effects.push(CanvasEffect::Redraw);
            }
            Phase::PaperDragging(state) => {
                let changed = ctx.set_paper_geometry(
                    state.preview.left,
                    state.preview.top,
                    state.preview.width,
                    state.preview.height,
                );
                if changed {
                    effects.push(CanvasEffect::EditCommitted);
                }
                effects.push(CanvasEffect::Redraw);
            }
            Phase::PaperResizing(state) => {
                let changed = ctx.set_paper_geometry(
                    state.preview.left,
                    state.preview.top,
                    state.preview.width,
                    state.preview.height,
                );
                if changed {
                    effects.push(CanvasEffect::EditCommitted);
                }
                effects.push(CanvasEffect::Redraw);
            }
            Phase::Idle => {}
        }
        Ok(effects)
    }

    /// 处理 Ctrl+滚轮缩放（未按 Ctrl 交给 UI 滚动）。
    ///
    /// 形参 `ctx`：设计器上下文（缩放事实源）；
    /// 形参 `delta_y`：滚轮纵向增量（正为向上放大）；
    /// 形参 `ctrl`：Ctrl 是否按下。
    fn wheel(&mut self, ctx: &mut DesignerContext, delta_y: f32, ctrl: bool) -> Vec<CanvasEffect> {
        if !ctrl {
            return Vec::new();
        }
        let factor = if delta_y > 0.0 {
            ZOOM_STEP
        } else if delta_y < 0.0 {
            ZOOM_OUT_STEP
        } else {
            // 零增量（部分设备/横向滚轮）不缩放。
            return Vec::new();
        };
        ctx.zoom_by(factor);
        vec![CanvasEffect::Redraw]
    }

    /// 清除参考线与待清除窗口；返回此前是否存在参考线/窗口。
    fn clear_guides(&mut self) -> bool {
        let had = !self.guides.is_empty() || self.guide_expire_ms.is_some();
        self.guides.clear();
        self.guide_expire_ms = None;
        had
    }

    /// 清除参考线并在存在时追加 `Guides([])` 效果。
    ///
    /// 形参 `effects`：待追加效果的输出列表。
    fn hide_guides_effect(&mut self, effects: &mut Vec<CanvasEffect>) {
        if self.clear_guides() {
            effects.push(CanvasEffect::Guides(Vec::new()));
        }
    }
}

/// 手势阶段（状态机私有，预览数据装箱避免枚举体积膨胀）。
#[derive(Debug, Default)]
enum Phase {
    /// 空闲。
    #[default]
    Idle,
    /// 拖动组件。
    Dragging(Box<DragState>),
    /// 橡皮筋框选。
    Marquee(Box<MarqueeState>),
    /// 组件缩放。
    Resizing(Box<ResizeState>),
    /// 纸张拖拽。
    PaperDragging(Box<PaperDragState>),
    /// 纸张缩放。
    PaperResizing(Box<PaperResizeState>),
}

/// 组件拖拽状态：起点、成员快照、是否发生拖拽与最近吸附。
#[derive(Debug, Clone)]
struct DragState {
    /// 按下点（工作区逻辑像素）。
    start_px: (f32, f32),
    /// 参与位移的组件（不含纸张）。
    members: Vec<DragMember>,
    /// 是否收到过拖拽事件（纯点击不落位）。
    dragged: bool,
    /// 最近一次吸附结果（拖动中只画参考线，释放时应用）。
    snap: SnapResult,
}

impl DragState {
    /// 捕获按下时的组件几何快照。
    ///
    /// 形参 `doc`：设计器文档（几何来源）；
    /// 形参 `indices`：参与位移的组件下标（按选中顺序）；
    /// 形参 `start_px`：按下点（工作区逻辑像素）。
    fn capture(doc: &DesignerDoc, indices: &[usize], start_px: (f32, f32)) -> Self {
        let mut members = Vec::with_capacity(indices.len());
        for &index in indices {
            if let Some(model) = doc.models.get(index) {
                members.push(DragMember {
                    index,
                    original: model.clone(),
                    left: model.left,
                    top: model.top,
                });
            }
        }
        Self {
            start_px,
            members,
            dragged: false,
            snap: SnapResult::none(),
        }
    }

    /// 按指针累计位移更新成员预览坐标。
    ///
    /// 单选按视觉盒钳制；组拖按组原始视觉包围盒连续钳制后统一整数步进取整（保持相对间距）。
    ///
    /// 形参 `doc`：设计器文档（纸张尺寸来源）；
    /// 形参 `dx_mm`：指针水平累计位移（毫米）；
    /// 形参 `dy_mm`：指针垂直累计位移（毫米）。
    fn update_preview(&mut self, doc: &DesignerDoc, dx_mm: f32, dy_mm: f32) {
        let paper_w = doc.paper.width as f32;
        let paper_h = doc.paper.height as f32;
        let dx = if dx_mm.is_finite() { dx_mm } else { 0.0 };
        let dy = if dy_mm.is_finite() { dy_mm } else { 0.0 };
        if self.members.len() == 1 {
            let member = &mut self.members[0];
            let (left, top) = geometry::clamp_model_at(
                member.original.left as f32 + dx,
                member.original.top as f32 + dy,
                member.original.width,
                member.original.height,
                member.original.rotate,
                paper_w,
                paper_h,
            );
            member.left = left;
            member.top = top;
            return;
        }
        let Some(bounds) = union_bounds(self.members.iter().map(|member| {
            geometry::visual_bounds_at(
                member.original.left as f32,
                member.original.top as f32,
                member.original.width,
                member.original.height,
                member.original.rotate,
            )
        })) else {
            return;
        };
        // 源 Math.max(minEdge, Math.min(maxEdge, delta))：组超纸时取左/上界。
        let upper_x = (paper_w - bounds.right()).min(dx);
        let clamped_x = (-bounds.left).max(upper_x);
        let upper_y = (paper_h - bounds.bottom()).min(dy);
        let clamped_y = (-bounds.top).max(upper_y);
        let step_x = java_round(clamped_x);
        let step_y = java_round(clamped_y);
        for member in &mut self.members {
            member.left = member.original.left.saturating_add(step_x);
            member.top = member.original.top.saturating_add(step_y);
        }
    }

    /// 当前预览的视觉包围盒（单选为组件视觉盒，组拖为成员并集）。
    fn preview_bounds(&self) -> Bounds {
        union_bounds(self.members.iter().map(|member| {
            geometry::visual_bounds_at(
                member.left as f32,
                member.top as f32,
                member.original.width,
                member.original.height,
                member.original.rotate,
            )
        }))
        .unwrap_or_else(|| Bounds::new(0.0, 0.0, 0.0, 0.0))
    }

    /// 计算预览盒相对其他组件与纸张的吸附修正与参考线。
    ///
    /// 形参 `doc`：设计器文档（目标组件与纸张尺寸来源）；
    /// 形参 `zoom`：画布缩放倍数（阈值换算到毫米域）。
    fn compute_snap(&self, doc: &DesignerDoc, zoom: f32) -> SnapResult {
        let moving = self.preview_bounds();
        let mut targets = Vec::with_capacity(doc.models.len());
        for (index, model) in doc.models.iter().enumerate() {
            if self.members.iter().any(|member| member.index == index) {
                continue;
            }
            targets.push(geometry::visual_bounds(model));
        }
        snap::compute_snap(
            moving,
            &targets,
            (doc.paper.width as f32, doc.paper.height as f32),
            zoom,
            snap::SNAP_THRESHOLD_PX,
        )
    }
}

/// 框选状态：起点、当前点与是否越过启动阈值。
#[derive(Debug, Clone)]
struct MarqueeState {
    /// 按下点（工作区逻辑像素）。
    start_px: (f32, f32),
    /// 当前指针（工作区逻辑像素）。
    current_px: (f32, f32),
    /// 是否已越过 3 场景像素启动阈值。
    started: bool,
}

/// 组件缩放状态。
#[derive(Debug, Clone)]
struct ResizeState {
    /// 被缩放组件下标（按下时的焦点）。
    index: usize,
    /// 按下点（工作区逻辑像素）。
    start_px: (f32, f32),
    /// 按下时的几何快照。
    original: PrintModel,
    /// 当前预览几何。
    preview: PrintModel,
    /// 被拖拽的柄方位。
    handle: Handle,
    /// 指针水平累计位移（毫米）。
    dx_mm: f32,
    /// 指针垂直累计位移（毫米）。
    dy_mm: f32,
    /// 是否收到过拖拽事件（纯点击不提交几何，对齐源仅 MOUSE_DRAGGED 写模型）。
    dragged: bool,
}

/// 纸张拖拽状态。
#[derive(Debug, Clone)]
struct PaperDragState {
    /// 按下点（工作区逻辑像素）。
    start_px: (f32, f32),
    /// 按下时的纸张模型。
    original: PrintModel,
    /// 当前预览纸张模型。
    preview: PrintModel,
}

/// 纸张缩放状态。
#[derive(Debug, Clone)]
struct PaperResizeState {
    /// 按下点（工作区逻辑像素）。
    start_px: (f32, f32),
    /// 按下时的纸张模型。
    original: PrintModel,
    /// 当前预览纸张模型。
    preview: PrintModel,
}

/// 把多个包围盒并入一个并集；空迭代器返回 `None`。
///
/// 形参 `bounds`：包围盒迭代器。
fn union_bounds(bounds: impl Iterator<Item = Bounds>) -> Option<Bounds> {
    let mut union: Option<Bounds> = None;
    for bound in bounds {
        union = Some(match union {
            Some(current) => Bounds::new(
                current.left.min(bound.left),
                current.top.min(bound.top),
                current.right().max(bound.right()) - current.left.min(bound.left),
                current.bottom().max(bound.bottom()) - current.top.min(bound.top),
            ),
            None => bound,
        });
    }
    union
}

/// 计算释放时的最终落位：单选叠加吸附修正并按视觉盒重新钳制；组拖按预览组盒钳制整数步进。
///
/// 形参 `state`：拖拽状态（预览坐标与吸附结果）；
/// 形参 `doc`：设计器文档（纸张尺寸来源）。
fn final_placements(state: &DragState, doc: &DesignerDoc) -> Vec<(usize, i32, i32)> {
    if state.members.len() == 1 {
        let member = &state.members[0];
        let mut left = member.left;
        let mut top = member.top;
        if state.snap.dx != 0.0 || state.snap.dy != 0.0 {
            let (clamped_left, clamped_top) = geometry::clamp_model_at(
                member.left as f32 + state.snap.dx,
                member.top as f32 + state.snap.dy,
                member.original.width,
                member.original.height,
                member.original.rotate,
                doc.paper.width as f32,
                doc.paper.height as f32,
            );
            left = clamped_left;
            top = clamped_top;
        }
        return vec![(member.index, left, top)];
    }
    // 源 applySnap：无吸附修正时保持预览落位，不做额外钳制。
    if state.snap.dx == 0.0 && state.snap.dy == 0.0 {
        return state
            .members
            .iter()
            .map(|member| (member.index, member.left, member.top))
            .collect();
    }
    let bounds = state.preview_bounds();
    let step_x = clamp_group_step(
        java_round(state.snap.dx),
        -bounds.left,
        doc.paper.width as f32 - bounds.right(),
    );
    let step_y = clamp_group_step(
        java_round(state.snap.dy),
        -bounds.top,
        doc.paper.height as f32 - bounds.bottom(),
    );
    state
        .members
        .iter()
        .map(|member| {
            (
                member.index,
                member.left.saturating_add(step_x),
                member.top.saturating_add(step_y),
            )
        })
        .collect()
}

/// 单轴拖拽钳制：`round(max(0, min(边界-尺寸, 起点+位移)))`，对齐源 `DesignerScale.clampDragMm`。
///
/// 形参 `start_mm`：起点（毫米）；
/// 形参 `delta_mm`：位移（毫米，非有限值按 0）；
/// 形参 `bound_mm`：边界尺寸（毫米，非有限值按 0）；
/// 形参 `size_mm`：被拖对象尺寸（毫米）。
fn clamp_drag_mm(start_mm: f32, delta_mm: f32, bound_mm: f32, size_mm: f32) -> i32 {
    let delta = if delta_mm.is_finite() { delta_mm } else { 0.0 };
    let bound = if bound_mm.is_finite() { bound_mm } else { 0.0 };
    let upper = (bound - size_mm).min(start_mm + delta);
    java_round(0.0_f32.max(upper))
}

/// 归一化矩形为左上角 + 宽高。
///
/// 形参 `start`：起点（任意方向）；
/// 形参 `current`：当前点。
fn normalized_rect(start: (f32, f32), current: (f32, f32)) -> (f32, f32, f32, f32) {
    (
        start.0.min(current.0),
        start.1.min(current.1),
        (current.0 - start.0).abs(),
        (current.1 - start.1).abs(),
    )
}

/// 归一化矩形为 [`Bounds`]。
///
/// 形参 `start`：起点（任意方向）；
/// 形参 `current`：当前点。
fn normalized_bounds(start: (f32, f32), current: (f32, f32)) -> Bounds {
    let (left, top, width, height) = normalized_rect(start, current);
    Bounds::new(left, top, width, height)
}

/// 纸张左上角在工作区中的逻辑像素坐标。
///
/// 形参 `doc`：设计器文档（纸张位置来源）。
pub fn paper_origin_px(doc: &DesignerDoc) -> (f32, f32) {
    (
        mm_to_px(doc.paper.left as f32, 1.0),
        mm_to_px(doc.paper.top as f32, 1.0),
    )
}

/// 指针位置的纸张内毫米坐标（以可见纸张左上为原点）。
///
/// 形参 `doc`：设计器文档（纸张位置来源）；
/// 形参 `x`：工作区逻辑像素 x；
/// 形参 `y`：工作区逻辑像素 y。
pub fn paper_mm_at(doc: &DesignerDoc, x: f32, y: f32) -> (f32, f32) {
    geometry::canvas_to_paper_mm(x, y, paper_origin_px(doc), 1.0)
}

/// 组件缩放手柄的矩形（纸张局部逻辑像素，相对纸张左上；调用方需叠加纸张原点）。
///
/// 与源 `SelectionOverlay` 一致：手柄 8px、中心落在视觉盒角/边中点上。
///
/// 形参 `visual`：组件视觉包围盒（毫米）；
/// 形参 `handle`：手柄方位。
pub fn handle_rect_px(visual: Bounds, handle: Handle) -> (f32, f32, f32, f32) {
    let vx = mm_to_px(visual.left, 1.0);
    let vy = mm_to_px(visual.top, 1.0);
    let vw = mm_to_px(visual.width, 1.0);
    let vh = mm_to_px(visual.height, 1.0);
    let x = if handle.moves_west() {
        vx - HANDLE_MARGIN_PX
    } else if handle.moves_east() {
        vx + vw - HANDLE_MARGIN_PX
    } else {
        vx + vw / 2.0 - HANDLE_MARGIN_PX
    };
    let y = if handle.moves_north() {
        vy - HANDLE_MARGIN_PX
    } else if handle.moves_south() {
        vy + vh - HANDLE_MARGIN_PX
    } else {
        vy + vh / 2.0 - HANDLE_MARGIN_PX
    };
    (x, y, HANDLE_SIZE_PX, HANDLE_SIZE_PX)
}

/// 纸张右下角缩放柄矩形（纸张局部逻辑像素，左上角 + 宽高）。
///
/// 形参 `doc`：设计器文档（纸张尺寸来源）。
pub fn paper_handle_rect_px(doc: &DesignerDoc) -> (f32, f32, f32, f32) {
    (
        mm_to_px(doc.paper.width as f32, 1.0) - HANDLE_MARGIN_PX,
        mm_to_px(doc.paper.height as f32, 1.0) - HANDLE_MARGIN_PX,
        HANDLE_SIZE_PX,
        HANDLE_SIZE_PX,
    )
}

/// 判断点是否落在矩形内（左/上含、右/下不含）。
///
/// 形参 `rect`：矩形（左上角 + 宽高）；
/// 形参 `x`：点 x；
/// 形参 `y`：点 y。
fn contains_rect(rect: (f32, f32, f32, f32), x: f32, y: f32) -> bool {
    x >= rect.0 && x < rect.0 + rect.2 && y >= rect.1 && y < rect.1 + rect.3
}

/// 画布拾取：按源节点层级（选中柄 → 纸张柄 → 组件 → 纸张 → 空白）返回命中目标。
///
/// 组件命中使用视觉包围盒（旋转 90/270 宽高交换）；缩放手柄仅在单选非纸张组件时参与，
/// 纸张缩放柄仅在纸张选中时参与，且柄中心须严格落在纸张内才可见（与源一致）。
///
/// 形参 `doc`：设计器文档；
/// 形参 `selection`：当前选中集；
/// 形参 `x`：工作区逻辑像素 x；
/// 形参 `y`：工作区逻辑像素 y。
pub fn pick_target(
    doc: &DesignerDoc,
    selection: &DesignerSelection,
    x: f32,
    y: f32,
) -> CanvasTarget {
    let origin = paper_origin_px(doc);
    let local_x = x - origin.0;
    let local_y = y - origin.1;
    let paper_w_px = mm_to_px(doc.paper.width as f32, 1.0);
    let paper_h_px = mm_to_px(doc.paper.height as f32, 1.0);

    // 1) 组件 8 柄（选中装饰层置顶，仅单选非纸张组件）。
    if !selection.paper()
        && selection.models().len() == 1
        && let Some(index) = selection.focus_model()
        && let Some(model) = doc.models.get(index)
    {
        let visual = geometry::visual_bounds(model);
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
            let rect = handle_rect_px(visual, handle);
            let center = (rect.0 + HANDLE_MARGIN_PX, rect.1 + HANDLE_MARGIN_PX);
            let visible =
                center.0 > 0.0 && center.0 < paper_w_px && center.1 > 0.0 && center.1 < paper_h_px;
            if visible && contains_rect(rect, local_x, local_y) {
                return CanvasTarget::ModelHandle(handle);
            }
        }
    }

    // 2) 纸张右下缩放柄（纸张选中时可见）。
    if selection.paper() && contains_rect(paper_handle_rect_px(doc), local_x, local_y) {
        return CanvasTarget::PaperResize;
    }

    // 3) 组件（视觉盒，末位最顶层）。
    let x_mm = px_to_mm(local_x, 1.0);
    let y_mm = px_to_mm(local_y, 1.0);
    if let Some(index) = geometry::hit_test(&doc.models, x_mm, y_mm) {
        return CanvasTarget::Model(index);
    }

    // 4) 纸张主体。
    if local_x >= 0.0 && local_y >= 0.0 && local_x < paper_w_px && local_y < paper_h_px {
        return CanvasTarget::Paper;
    }

    // 5) 工作区空白。
    CanvasTarget::Empty
}

#[cfg(test)]
mod tests {
    use ol_core::print::model::{PrintModel, PrintPanel};

    use super::{
        CanvasEffect, CanvasEvent, CanvasInteraction, CanvasPhase, CanvasTarget, CanvasView,
        Modifiers, paper_mm_at, pick_target,
    };
    use crate::designer::context::DesignerContext;
    use crate::designer::geometry::{Handle, group_bounds, mm_to_px, visual_bounds};
    use crate::designer::model::DesignerDoc;
    use crate::designer::snap::{Axis, Guide};

    /// 构造组件。
    ///
    /// 形参 `title`：标题；
    /// 形参 `left`：左边距（mm）；
    /// 形参 `top`：上边距（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）。
    fn sized(title: &str, left: i32, top: i32, width: i32, height: i32) -> PrintModel {
        PrintModel {
            classify: Some("box".to_owned()),
            title: Some(title.to_owned()),
            left,
            top,
            width,
            height,
            ..PrintModel::default()
        }
    }

    /// 构造带旋转角的组件。
    ///
    /// 形参 `left`：左边距（mm）；
    /// 形参 `top`：上边距（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）；
    /// 形参 `rotate`：旋转角（度）。
    fn rotated(left: i32, top: i32, width: i32, height: i32, rotate: i32) -> PrintModel {
        let mut model = sized("R", left, top, width, height);
        model.rotate = rotate;
        model
    }

    /// 构造纸张模型。
    ///
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）。
    fn paper(width: i32, height: i32) -> PrintModel {
        PrintModel {
            classify: Some("paper".to_owned()),
            left: 0,
            top: 0,
            width,
            height,
            ..PrintModel::default()
        }
    }

    /// 构造设计器上下文。
    ///
    /// 形参 `models`：纸张之外的组件；
    /// 形参 `width`：纸张宽度（mm）；
    /// 形参 `height`：纸张高度（mm）。
    fn ctx_with(models: Vec<PrintModel>, width: i32, height: i32) -> DesignerContext {
        let mut panel = PrintPanel {
            paper_width: width as f32,
            paper_height: height as f32,
            ..PrintPanel::default()
        };
        panel.model_list = Some(models.clone());
        DesignerContext::new(DesignerDoc {
            panel,
            paper: paper(width, height),
            models,
        })
    }

    /// 默认画布视口。
    fn view() -> CanvasView {
        CanvasView::new((800.0, 600.0))
    }

    /// 毫米 → 逻辑像素。
    ///
    /// 形参 `mm`：毫米值。
    fn px(mm: f32) -> f32 {
        mm_to_px(mm, 1.0)
    }

    /// 构造按下事件。
    ///
    /// 形参 `x`：逻辑像素 x；
    /// 形参 `y`：逻辑像素 y；
    /// 形参 `target`：命中目标；
    /// 形参 `ctrl`：Ctrl；
    /// 形参 `shift`：Shift。
    fn press(x: f32, y: f32, target: CanvasTarget, ctrl: bool, shift: bool) -> CanvasEvent {
        CanvasEvent::Press {
            x,
            y,
            target,
            modifiers: Modifiers { ctrl, shift },
        }
    }

    /// 构造拖拽事件。
    ///
    /// 形参 `x`：逻辑像素 x；
    /// 形参 `y`：逻辑像素 y；
    /// 形参 `ctrl`：Ctrl。
    fn drag(x: f32, y: f32, ctrl: bool) -> CanvasEvent {
        CanvasEvent::Drag { x, y, ctrl }
    }

    /// 构造释放事件。
    ///
    /// 形参 `x`：逻辑像素 x；
    /// 形参 `y`：逻辑像素 y；
    /// 形参 `now_ms`：当前毫秒时钟。
    fn release(x: f32, y: f32, now_ms: u64) -> CanvasEvent {
        CanvasEvent::Release { x, y, now_ms }
    }

    /// 判断效果列表是否包含满足条件的项。
    ///
    /// 形参 `effects`：效果列表；
    /// 形参 `matcher`：匹配条件。
    fn has_effect(effects: &[CanvasEffect], matcher: impl Fn(&CanvasEffect) -> bool) -> bool {
        effects.iter().any(matcher)
    }

    /// 组件坐标视图。
    ///
    /// 形参 `ctx`：上下文。
    fn lefts(ctx: &DesignerContext) -> Vec<i32> {
        ctx.doc().models.iter().map(|model| model.left).collect()
    }

    #[test]
    fn should_drag_preview_and_commit_once_on_release() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();

        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::SelectionChanged
        )));
        assert_eq!(ctx.selection().models().indices(), &[0]);
        assert_eq!(canvas.phase(), CanvasPhase::Dragging);
        assert_eq!(ctx.doc().models[0].left, 10);

        let effects = canvas
            .handle(&mut ctx, view(), drag(px(20.0), px(15.0), false))
            .expect("拖拽应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::Redraw
        )));
        assert_eq!(ctx.doc().models[0].left, 10, "拖拽中不写文档");
        let members = canvas.drag_members().expect("拖拽成员应存在");
        assert_eq!(members.len(), 1);
        assert_eq!((members[0].left, members[0].top), (15, 10));

        canvas
            .handle(&mut ctx, view(), drag(px(25.0), px(20.0), false))
            .expect("继续拖拽应成功");
        assert_eq!(canvas.drag_members().expect("拖拽成员")[0].left, 20);
        assert_eq!(ctx.doc().models[0].left, 10);

        let effects = canvas
            .handle(&mut ctx, view(), release(px(25.0), px(20.0), 1_000))
            .expect("释放应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::EditCommitted
        )));
        assert_eq!(ctx.doc().models[0].left, 20);
        assert_eq!(ctx.doc().models[0].top, 15);
        assert_eq!(ctx.state().history.undo_len(), 1, "一次拖拽一个撤销项");
        assert_eq!(canvas.phase(), CanvasPhase::Idle);
        assert!(canvas.drag_members().is_none());

        ctx.undo().expect("撤销应成功");
        assert_eq!(
            (ctx.doc().models[0].left, ctx.doc().models[0].top),
            (10, 10)
        );
    }

    #[test]
    fn should_not_commit_when_drag_stays_inside_click_dead_zone() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(15.5), px(15.5), false))
            .expect("微动应成功");
        let effects = canvas
            .handle(&mut ctx, view(), release(px(15.5), px(15.5), 1_000))
            .expect("释放应成功");
        assert!(!has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::EditCommitted
        )));
        assert_eq!(
            (ctx.doc().models[0].left, ctx.doc().models[0].top),
            (10, 10)
        );
        assert_eq!(ctx.state().history.undo_len(), 0, "点击抖动不压栈");
        assert_eq!(canvas.phase(), CanvasPhase::Idle);
    }

    #[test]
    fn should_preview_snap_and_keep_guides_for_one_second() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");

        // 左拖 8mm：预览 left=2，距纸张左缘 0 仅 2mm（阈值 2.6458mm），命中垂直参考线。
        let effects = canvas
            .handle(&mut ctx, view(), drag(px(7.0), px(15.0), false))
            .expect("拖拽应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::Guides(_)
        )));
        assert_eq!(canvas.drag_members().expect("拖拽成员")[0].left, 2);
        assert_eq!(
            canvas.guides(),
            &[Guide {
                axis: Axis::Vertical,
                position_mm: 0.0,
            }]
        );

        let effects = canvas
            .handle(&mut ctx, view(), release(px(7.0), px(15.0), 1_000))
            .expect("释放应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::EditCommitted
        )));
        assert_eq!(ctx.doc().models[0].left, 0, "释放时应用吸附修正");
        assert_eq!(ctx.state().history.undo_len(), 1);
        assert_eq!(canvas.guides().len(), 1, "释放后参考线保留");

        assert!(canvas.tick(1_999).is_empty(), "未到 1s 保留窗口");
        assert_eq!(canvas.guides().len(), 1);
        let effects = canvas.tick(2_000);
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::Guides(_)
        )));
        assert!(canvas.guides().is_empty(), "1s 后参考线自动清除");
    }

    #[test]
    fn should_cancel_drag_on_escape_restoring_original() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(30.0), px(30.0), false))
            .expect("拖拽应成功");
        assert_eq!(canvas.phase(), CanvasPhase::Dragging);

        let effects = canvas
            .handle(&mut ctx, view(), CanvasEvent::Escape)
            .expect("取消应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::Redraw
        )));
        assert_eq!(canvas.phase(), CanvasPhase::Idle);
        assert!(canvas.drag_members().is_none());
        assert_eq!(
            (ctx.doc().models[0].left, ctx.doc().models[0].top),
            (10, 10)
        );
        assert_eq!(ctx.state().history.undo_len(), 0, "取消不压栈");
        assert!(canvas.guides().is_empty());
    }

    #[test]
    fn should_drag_group_and_clamp_by_group_visual_bounds() {
        let mut ctx = ctx_with(
            vec![sized("A", 10, 10, 10, 10), sized("B", 20, 15, 10, 10)],
            60,
            50,
        );
        ctx.set_model_selection([0, 1]);
        let mut canvas = CanvasInteraction::new();

        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        assert_eq!(canvas.phase(), CanvasPhase::Dragging);
        let members = canvas.drag_members().expect("组拖成员");
        assert_eq!(members.len(), 2);
        assert_eq!(ctx.selection().models().indices(), &[0, 1], "组拖保持多选");

        canvas
            .handle(&mut ctx, view(), drag(px(20.0), px(15.0), false))
            .expect("拖拽应成功");
        let members = canvas.drag_members().expect("组拖成员");
        assert_eq!((members[0].left, members[0].top), (15, 10));
        assert_eq!((members[1].left, members[1].top), (25, 15));
        assert_eq!(lefts(&ctx), [10, 20], "拖拽中不写文档");

        let effects = canvas
            .handle(&mut ctx, view(), release(px(20.0), px(15.0), 1_000))
            .expect("释放应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::EditCommitted
        )));
        assert_eq!(lefts(&ctx), [15, 25]);
        assert_eq!(ctx.doc().models[1].top, 15);
        assert_eq!(ctx.state().history.undo_len(), 1);
    }

    #[test]
    fn should_clamp_group_drag_at_paper_edge() {
        let mut ctx = ctx_with(
            vec![sized("A", 45, 10, 10, 10), sized("B", 47, 12, 10, 10)],
            60,
            50,
        );
        ctx.set_model_selection([0, 1]);
        let mut canvas = CanvasInteraction::new();

        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(50.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(80.0), px(15.0), false))
            .expect("拖拽应成功");
        let members = canvas.drag_members().expect("组拖成员");
        assert_eq!((members[0].left, members[1].left), (48, 50), "组右缘贴纸宽");

        canvas
            .handle(&mut ctx, view(), release(px(80.0), px(15.0), 1_000))
            .expect("释放应成功");
        assert_eq!(lefts(&ctx), [48, 50]);
    }

    #[test]
    fn should_snap_group_drag_to_paper_edge() {
        let mut ctx = ctx_with(
            vec![sized("A", 10, 10, 10, 10), sized("B", 20, 10, 10, 10)],
            36,
            40,
        );
        ctx.set_model_selection([0, 1]);
        let mut canvas = CanvasInteraction::new();

        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(20.0), px(15.0), false))
            .expect("拖拽应成功");
        assert_eq!(
            canvas.guides(),
            &[Guide {
                axis: Axis::Vertical,
                position_mm: 36.0,
            }]
        );
        canvas
            .handle(&mut ctx, view(), release(px(20.0), px(15.0), 1_000))
            .expect("释放应成功");
        assert_eq!(lefts(&ctx), [16, 26], "组整体吸附到纸张右缘");
        let bounds = group_bounds(&ctx.doc().models, &[0, 1]).expect("组包围盒");
        assert!((bounds.right() - 36.0).abs() < f32::EPSILON);
    }

    #[test]
    fn should_toggle_selection_with_ctrl_or_shift_without_dragging() {
        let mut ctx = ctx_with(
            vec![sized("A", 0, 0, 10, 10), sized("B", 20, 0, 10, 10)],
            60,
            40,
        );
        ctx.select_model_only(0);
        let mut canvas = CanvasInteraction::new();

        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(px(25.0), px(5.0), CanvasTarget::Model(1), true, false),
            )
            .expect("Ctrl 点击应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::SelectionChanged
        )));
        assert_eq!(ctx.selection().models().indices(), &[0, 1]);
        assert_eq!(canvas.phase(), CanvasPhase::Idle);

        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(px(25.0), px(5.0), CanvasTarget::Model(1), false, true),
            )
            .expect("Shift 点击应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::SelectionChanged
        )));
        assert_eq!(ctx.selection().models().indices(), &[0]);

        canvas
            .handle(&mut ctx, view(), drag(px(40.0), px(20.0), false))
            .expect("无手势拖拽应成功");
        canvas
            .handle(&mut ctx, view(), release(px(40.0), px(20.0), 1_000))
            .expect("无手势释放应成功");
        assert_eq!(ctx.state().history.undo_len(), 0);
    }

    #[test]
    fn should_clear_selection_on_first_empty_press_without_marquee() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        ctx.select_model_only(0);
        let mut canvas = CanvasInteraction::new();

        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(px(5.0), px(5.0), CanvasTarget::Empty, false, false),
            )
            .expect("空白按下应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::SelectionChanged
        )));
        assert!(ctx.selection().is_empty());
        assert_eq!(
            canvas.phase(),
            CanvasPhase::Idle,
            "已有选中时首击不启动框选"
        );

        canvas
            .handle(&mut ctx, view(), drag(px(50.0), px(40.0), false))
            .expect("拖拽应成功");
        canvas
            .handle(&mut ctx, view(), release(px(50.0), px(40.0), 1_000))
            .expect("释放应成功");
        assert!(ctx.selection().is_empty(), "清选后的本次手势不重新框选");
    }

    #[test]
    fn should_marquee_select_intersecting_models_after_threshold() {
        let mut ctx = ctx_with(
            vec![
                sized("A", 10, 10, 10, 10),
                sized("B", 30, 10, 10, 10),
                sized("C", 40, 35, 10, 10),
            ],
            60,
            50,
        );
        let mut canvas = CanvasInteraction::new();

        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(px(5.0), px(5.0), CanvasTarget::Empty, false, false),
            )
            .expect("按下应成功");
        assert!(effects.is_empty());
        assert_eq!(canvas.phase(), CanvasPhase::Marquee);
        assert!(canvas.marquee_rect().is_none(), "未达阈值不创建框选矩形");

        let effects = canvas
            .handle(&mut ctx, view(), drag(px(25.0), px(20.0), false))
            .expect("拖拽应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::Redraw
        )));
        let rect = canvas.marquee_rect().expect("框选矩形应存在");
        assert!((rect.left - px(5.0)).abs() < 1e-3);
        assert!((rect.top - px(5.0)).abs() < 1e-3);
        assert!((rect.width - px(20.0)).abs() < 1e-3);
        assert!((rect.height - px(15.0)).abs() < 1e-3);
        assert!(ctx.selection().is_empty(), "拖动阶段不写入选中集");

        let effects = canvas
            .handle(&mut ctx, view(), release(px(25.0), px(20.0), 1_000))
            .expect("释放应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::SelectionChanged
        )));
        assert_eq!(ctx.selection().models().indices(), &[0]);
        assert_eq!(canvas.phase(), CanvasPhase::Idle);
        assert!(canvas.marquee_rect().is_none());
    }

    #[test]
    fn should_support_reverse_marquee_and_release_point() {
        let mut ctx = ctx_with(
            vec![
                sized("A", 10, 10, 10, 10),
                sized("B", 30, 10, 10, 10),
                sized("C", 40, 35, 10, 10),
            ],
            60,
            50,
        );
        let mut canvas = CanvasInteraction::new();
        // 反向拖拽（右下 → 左上）覆盖 C。
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(55.0), px(45.0), CanvasTarget::Empty, false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(35.0), px(30.0), false))
            .expect("拖拽应成功");
        canvas
            .handle(&mut ctx, view(), release(px(35.0), px(30.0), 1_000))
            .expect("释放应成功");
        assert_eq!(ctx.selection().models().indices(), &[2]);
        ctx.clear_selection();

        // 松手点决定最终矩形：拖到 (25,20) 只覆盖 A，松手 (45,25) 覆盖 A+B。
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(2.0), px(2.0), CanvasTarget::Empty, false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(25.0), px(20.0), false))
            .expect("拖拽应成功");
        canvas
            .handle(&mut ctx, view(), release(px(45.0), px(25.0), 1_000))
            .expect("释放应成功");
        assert_eq!(ctx.selection().models().indices(), &[0, 1]);
    }

    #[test]
    fn should_not_start_marquee_below_threshold() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(5.0), px(5.0), CanvasTarget::Empty, false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(5.0) + 2.0, px(5.0) + 2.0, false))
            .expect("微动应成功");
        assert!(canvas.marquee_rect().is_none());
        canvas
            .handle(
                &mut ctx,
                view(),
                release(px(5.0) + 2.0, px(5.0) + 2.0, 1_000),
            )
            .expect("释放应成功");
        assert!(ctx.selection().is_empty());
        assert_eq!(canvas.phase(), CanvasPhase::Idle);
    }

    #[test]
    fn should_scale_marquee_threshold_by_zoom() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();

        // zoom=1：1 逻辑像素 = 1 场景像素 < 3，不启动。
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(5.0), px(5.0), CanvasTarget::Empty, false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(5.0) + 1.0, px(5.0), false))
            .expect("拖拽应成功");
        assert!(canvas.marquee_rect().is_none());
        canvas
            .handle(&mut ctx, view(), CanvasEvent::Escape)
            .expect("取消应成功");

        // zoom=3：1 逻辑像素 = 3 场景像素，达到阈值。
        ctx.set_zoom(3.0);
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(5.0), px(5.0), CanvasTarget::Empty, false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(5.0) + 1.0, px(5.0), false))
            .expect("拖拽应成功");
        assert!(canvas.marquee_rect().is_some());
    }

    #[test]
    fn should_not_resize_on_handle_click_without_drag() {
        // 源 release 只 commit 不写几何：纯点击缩放手柄不得按最小尺寸钳制几何或入撤销栈。
        let mut ctx = ctx_with(vec![sized("线条", 10, 10, 20, 1)], 60, 50);
        ctx.select_model_only(0);
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(
                    px(30.0),
                    px(10.5),
                    CanvasTarget::ModelHandle(Handle::E),
                    false,
                    false,
                ),
            )
            .expect("按下应成功");
        assert_eq!(canvas.phase(), CanvasPhase::Resizing);
        let effects = canvas
            .handle(&mut ctx, view(), release(px(30.0), px(10.5), 1_000))
            .expect("释放应成功");
        assert!(
            !has_effect(&effects, |effect| matches!(
                effect,
                CanvasEffect::EditCommitted
            )),
            "纯点击不应提交编辑"
        );
        assert_eq!(
            (ctx.doc().models[0].width, ctx.doc().models[0].height),
            (20, 1),
            "1mm 高组件单击 E 柄不应被钳制为 2mm"
        );
        assert_eq!(ctx.state().history.undo_len(), 0, "纯点击不应入撤销栈");

        // N 柄同样：单击不得移动 top 或改写高度。
        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(
                    px(20.0),
                    px(10.0),
                    CanvasTarget::ModelHandle(Handle::N),
                    false,
                    false,
                ),
            )
            .expect("按下应成功");
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, CanvasEffect::EditCommitted))
        );
        canvas
            .handle(&mut ctx, view(), release(px(20.0), px(10.0), 1_100))
            .expect("释放应成功");
        assert_eq!(
            (ctx.doc().models[0].top, ctx.doc().models[0].height),
            (10, 1),
            "单击 N 柄不应移动 top 或改为 2mm"
        );
        assert_eq!(ctx.state().history.undo_len(), 0);
    }

    #[test]
    fn should_resize_focus_from_handle_preview_and_commit_once() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        ctx.select_model_only(0);
        let mut canvas = CanvasInteraction::new();

        canvas
            .handle(
                &mut ctx,
                view(),
                press(
                    px(20.0),
                    px(20.0),
                    CanvasTarget::ModelHandle(Handle::SE),
                    false,
                    false,
                ),
            )
            .expect("按下应成功");
        assert_eq!(canvas.phase(), CanvasPhase::Resizing);
        let effects = canvas
            .handle(&mut ctx, view(), drag(px(25.5), px(23.0), false))
            .expect("拖拽应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::Redraw
        )));
        assert_eq!(
            (ctx.doc().models[0].width, ctx.doc().models[0].height),
            (10, 10)
        );
        let preview = canvas.resize_preview().expect("缩放预览应存在");
        assert_eq!((preview.width, preview.height), (16, 13));
        assert_eq!((preview.left, preview.top), (10, 10));

        let effects = canvas
            .handle(&mut ctx, view(), release(px(25.5), px(23.0), 1_000))
            .expect("释放应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::EditCommitted
        )));
        assert_eq!(
            (ctx.doc().models[0].width, ctx.doc().models[0].height),
            (16, 13)
        );
        assert_eq!(
            (ctx.doc().models[0].left, ctx.doc().models[0].top),
            (10, 10)
        );
        assert_eq!(ctx.state().history.undo_len(), 1);
        assert!(canvas.resize_preview().is_none());
    }

    #[test]
    fn should_resize_captured_component_after_focus_changes_mid_gesture() {
        // 源缩放手柄闭包捕获按下时的组件：手势中焦点变化不应把释放写错组件。
        let mut ctx = ctx_with(
            vec![sized("A", 10, 10, 10, 10), sized("B", 30, 10, 10, 10)],
            60,
            40,
        );
        ctx.select_model_only(0);
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(
                    px(20.0),
                    px(20.0),
                    CanvasTarget::ModelHandle(Handle::SE),
                    false,
                    false,
                ),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(25.5), px(23.0), false))
            .expect("拖拽应成功");

        // 手势期间其他视图改选 B，释放仍应写回按下时捕获的 A。
        ctx.select_model_only(1);
        let effects = canvas
            .handle(&mut ctx, view(), release(px(25.5), px(23.0), 1_000))
            .expect("释放应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::EditCommitted
        )));
        assert_eq!(
            (ctx.doc().models[0].width, ctx.doc().models[0].height),
            (16, 13)
        );
        assert_eq!(
            (ctx.doc().models[1].width, ctx.doc().models[1].height),
            (10, 10),
            "焦点组件不被缩放"
        );
        assert_eq!(
            ctx.selection().models().indices(),
            &[1],
            "选中集保持手势中的变化"
        );
        assert_eq!(ctx.state().history.undo_len(), 1);
    }

    #[test]
    fn should_keep_guides_when_pressing_resize_handle() {
        // 源缩放手柄按下不清参考线（空白/纸张主体/组件按下才清）。
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(7.0), px(15.0), false))
            .expect("拖拽应成功");
        canvas
            .handle(&mut ctx, view(), release(px(7.0), px(15.0), 1_000))
            .expect("释放应成功");
        assert_eq!(canvas.guides().len(), 1);

        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(
                    px(20.0),
                    px(20.0),
                    CanvasTarget::ModelHandle(Handle::SE),
                    false,
                    false,
                ),
            )
            .expect("柄按下应成功");
        assert!(
            !has_effect(&effects, |effect| matches!(effect, CanvasEffect::Guides(_))),
            "柄按下不产生清线效果"
        );
        assert_eq!(canvas.guides().len(), 1, "参考线保留至 1s 窗口");
    }

    #[test]
    fn should_clamp_rotated_group_by_visual_box() {
        // 移植源 CanvasMultiSelectTest：组内含 rotate=90 组件时按视觉盒钳制组右缘。
        // A 30×10@(20,20) 旋转 90 → 视觉盒 (30,10)-(40,40)；B 10×10@(35,10) → 右缘 45。
        let mut ctx = ctx_with(
            vec![rotated(20, 20, 30, 10, 90), sized("B", 35, 10, 10, 10)],
            60,
            40,
        );
        ctx.set_model_selection([0, 1]);
        let mut canvas = CanvasInteraction::new();

        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(35.0), px(20.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(135.0), px(20.0), false))
            .expect("拖拽应成功");
        let members = canvas.drag_members().expect("组拖成员");
        assert_eq!(
            (members[0].left, members[0].top),
            (35, 20),
            "旋转组件按组钳制"
        );
        assert_eq!((members[1].left, members[1].top), (50, 10));

        canvas
            .handle(&mut ctx, view(), release(px(135.0), px(20.0), 1_000))
            .expect("释放应成功");
        assert_eq!(ctx.doc().models[0].left, 35);
        assert_eq!(ctx.doc().models[0].top, 20);
        assert_eq!(ctx.doc().models[1].left, 50);
        let bounds = group_bounds(&ctx.doc().models, &[0, 1]).expect("组包围盒");
        assert!(
            (bounds.right() - 60.0).abs() < f32::EPSILON,
            "组视觉右缘贴纸宽"
        );
    }

    #[test]
    fn should_drag_paper_preview_without_undo() {
        let mut ctx = DesignerContext::blank();
        let mut canvas = CanvasInteraction::new();

        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(px(5.0), px(5.0), CanvasTarget::Paper, false, false),
            )
            .expect("按下应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::SelectionChanged
        )));
        assert!(ctx.selection().paper());
        assert_eq!(canvas.phase(), CanvasPhase::PaperDragging);

        canvas
            .handle(&mut ctx, view(), drag(px(15.0), px(15.0), false))
            .expect("拖拽应成功");
        let preview = canvas.paper_preview().expect("纸张预览应存在");
        assert_eq!((preview.left, preview.top), (10, 10));
        assert_eq!((ctx.doc().paper.left, ctx.doc().paper.top), (0, 0));

        let effects = canvas
            .handle(&mut ctx, view(), release(px(15.0), px(15.0), 1_000))
            .expect("释放应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::EditCommitted
        )));
        assert_eq!((ctx.doc().paper.left, ctx.doc().paper.top), (10, 10));
        assert!(!ctx.can_undo(), "源画布纸张拖拽不入撤销栈");
        assert!(ctx.is_dirty());

        // 继续左拖到负值：钳制在 0。
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Paper, false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(-100.0), px(15.0), false))
            .expect("拖拽应成功");
        let preview = canvas.paper_preview().expect("纸张预览应存在");
        assert_eq!(preview.left, 0);
        canvas
            .handle(&mut ctx, view(), release(px(-100.0), px(15.0), 2_000))
            .expect("释放应成功");
        assert_eq!(ctx.doc().paper.left, 0);
    }

    #[test]
    fn should_resize_paper_with_minimum_10mm() {
        let mut ctx = DesignerContext::blank();
        ctx.set_paper_geometry(0, 0, 60, 50);
        let mut canvas = CanvasInteraction::new();

        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(60.0), px(50.0), CanvasTarget::PaperResize, false, false),
            )
            .expect("按下应成功");
        assert_eq!(canvas.phase(), CanvasPhase::PaperResizing);
        canvas
            .handle(&mut ctx, view(), drag(px(70.0), px(60.0), false))
            .expect("拖拽应成功");
        let preview = canvas.paper_preview().expect("纸张预览应存在");
        assert_eq!((preview.width, preview.height), (70, 60));
        canvas
            .handle(&mut ctx, view(), release(px(70.0), px(60.0), 1_000))
            .expect("释放应成功");
        assert_eq!((ctx.doc().paper.width, ctx.doc().paper.height), (70, 60));
        assert_eq!(
            (ctx.doc().panel.paper_width, ctx.doc().panel.paper_height),
            (70.0, 60.0)
        );
        assert!(!ctx.can_undo());

        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(70.0), px(60.0), CanvasTarget::PaperResize, false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(-100.0), px(-100.0), false))
            .expect("拖拽应成功");
        canvas
            .handle(&mut ctx, view(), release(px(-100.0), px(-100.0), 2_000))
            .expect("释放应成功");
        assert_eq!((ctx.doc().paper.width, ctx.doc().paper.height), (10, 10));
    }

    #[test]
    fn should_zoom_with_ctrl_wheel_and_clamp() {
        let mut ctx = DesignerContext::blank();
        let mut canvas = CanvasInteraction::new();
        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                CanvasEvent::Wheel {
                    delta_y: 1.0,
                    ctrl: true,
                },
            )
            .expect("滚轮应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::Redraw
        )));
        assert!((ctx.zoom() - 1.1).abs() < 1e-5);
        canvas
            .handle(
                &mut ctx,
                view(),
                CanvasEvent::Wheel {
                    delta_y: -1.0,
                    ctrl: true,
                },
            )
            .expect("滚轮应成功");
        assert!((ctx.zoom() - 0.99).abs() < 1e-5);

        ctx.set_zoom(5.0);
        canvas
            .handle(
                &mut ctx,
                view(),
                CanvasEvent::Wheel {
                    delta_y: 1.0,
                    ctrl: true,
                },
            )
            .expect("滚轮应成功");
        assert_eq!(ctx.zoom(), 5.0);
        ctx.set_zoom(0.2);
        canvas
            .handle(
                &mut ctx,
                view(),
                CanvasEvent::Wheel {
                    delta_y: -1.0,
                    ctrl: true,
                },
            )
            .expect("滚轮应成功");
        assert_eq!(ctx.zoom(), 0.2);

        let before = ctx.zoom();
        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                CanvasEvent::Wheel {
                    delta_y: 1.0,
                    ctrl: false,
                },
            )
            .expect("无 Ctrl 滚轮应成功");
        assert!(effects.is_empty());
        assert_eq!(ctx.zoom(), before, "无 Ctrl 滚轮交给 UI 滚动");
    }

    #[test]
    fn should_pick_targets_like_source_node_order() {
        let mut ctx = ctx_with(vec![rotated(15, 15, 30, 10, 90)], 60, 40);
        assert_eq!(
            pick_target(ctx.doc(), ctx.selection(), px(30.0), px(8.0)),
            CanvasTarget::Model(0),
            "旋转视觉盒独有区域命中组件"
        );
        assert_eq!(
            pick_target(ctx.doc(), ctx.selection(), px(18.0), px(20.0)),
            CanvasTarget::Paper,
            "模型盒内视觉空白段落到纸张"
        );
        assert_eq!(
            pick_target(ctx.doc(), ctx.selection(), px(70.0), px(70.0)),
            CanvasTarget::Empty
        );

        // 单选组件的 8 柄置顶：视觉盒 (25,5,10,30) 的 SE/NW 柄中心可命中。
        ctx.select_model_only(0);
        assert_eq!(
            pick_target(ctx.doc(), ctx.selection(), px(35.0), px(35.0)),
            CanvasTarget::ModelHandle(Handle::SE)
        );
        assert_eq!(
            pick_target(ctx.doc(), ctx.selection(), px(25.0), px(5.0)),
            CanvasTarget::ModelHandle(Handle::NW)
        );

        // 纸张选中时右下缩放柄可命中，纸张主体也可命中。
        ctx.select_paper();
        assert_eq!(
            pick_target(ctx.doc(), ctx.selection(), px(60.0) - 1.0, px(40.0) - 1.0),
            CanvasTarget::PaperResize
        );
        assert_eq!(
            pick_target(ctx.doc(), ctx.selection(), px(2.0), px(2.0)),
            CanvasTarget::Paper
        );
    }

    #[test]
    fn should_convert_pointer_to_paper_mm_with_paper_offset() {
        let mut doc = DesignerDoc {
            panel: PrintPanel::default(),
            paper: paper(60, 50),
            models: Vec::new(),
        };
        doc.paper.left = 7;
        doc.paper.top = 5;
        let (x, y) = paper_mm_at(&doc, px(7.0) + px(10.0), px(5.0) + px(20.0));
        assert!((x - 10.0).abs() < 1e-3, "以可见纸张左上为原点: {x}");
        assert!((y - 20.0).abs() < 1e-3);
    }

    #[test]
    fn should_ignore_double_click_context_menu_and_idle_release() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();
        assert!(
            canvas
                .handle(
                    &mut ctx,
                    view(),
                    CanvasEvent::DoubleClick {
                        x: px(15.0),
                        y: px(15.0),
                        target: CanvasTarget::Model(0),
                    },
                )
                .expect("双击应成功")
                .is_empty()
        );
        assert!(
            canvas
                .handle(
                    &mut ctx,
                    view(),
                    CanvasEvent::ContextMenu {
                        x: px(15.0),
                        y: px(15.0),
                        target: CanvasTarget::Model(0),
                    },
                )
                .expect("右键应成功")
                .is_empty()
        );
        assert!(
            canvas
                .handle(&mut ctx, view(), release(px(15.0), px(15.0), 1_000))
                .expect("空闲释放应成功")
                .is_empty()
        );
        assert!(
            canvas
                .handle(&mut ctx, view(), CanvasEvent::Escape)
                .expect("空闲 Esc 应成功")
                .is_empty()
        );
        assert_eq!(canvas.phase(), CanvasPhase::Idle);
        assert!(ctx.selection().is_empty());
    }

    #[test]
    fn should_hide_existing_guides_on_next_press() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(7.0), px(15.0), false))
            .expect("拖拽应成功");
        canvas
            .handle(&mut ctx, view(), release(px(7.0), px(15.0), 1_000))
            .expect("释放应成功");
        assert_eq!(canvas.guides().len(), 1);

        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("再次按下应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::Guides(guides) if guides.is_empty()
        )));
        assert!(canvas.guides().is_empty(), "新手势立即清线");
    }

    #[test]
    fn should_ignore_handle_press_without_focus() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();
        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(
                    px(20.0),
                    px(20.0),
                    CanvasTarget::ModelHandle(Handle::SE),
                    false,
                    false,
                ),
            )
            .expect("按下应成功");
        assert!(effects.is_empty());
        assert_eq!(canvas.phase(), CanvasPhase::Idle);
        assert!(ctx.selection().is_empty());
    }

    #[test]
    fn should_cancel_paper_and_marquee_gestures_on_escape() {
        let mut ctx = DesignerContext::blank();
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(5.0), px(5.0), CanvasTarget::Paper, false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(25.0), px(25.0), false))
            .expect("拖拽应成功");
        canvas
            .handle(&mut ctx, view(), CanvasEvent::Escape)
            .expect("取消应成功");
        assert_eq!((ctx.doc().paper.left, ctx.doc().paper.top), (0, 0));
        assert_eq!(canvas.phase(), CanvasPhase::Idle);
        assert!(ctx.selection().paper(), "取消手势不改变按下的选中");
        ctx.clear_selection();

        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(5.0), px(5.0), CanvasTarget::Empty, false, false),
            )
            .expect("按下应成功");
        assert_eq!(canvas.phase(), CanvasPhase::Marquee);
        canvas
            .handle(&mut ctx, view(), CanvasEvent::Escape)
            .expect("取消应成功");
        assert_eq!(canvas.phase(), CanvasPhase::Idle);
        assert!(canvas.marquee_rect().is_none());
    }

    #[test]
    fn should_apply_press_bounds_for_rotated_component_drag() {
        let mut ctx = ctx_with(vec![rotated(15, 15, 30, 10, 90)], 60, 40);
        ctx.select_model_only(0);
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(30.0), px(8.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        // 左拖 20mm：视觉盒左缘 25→5，模型 left = 视觉 left - 10 = -5；再左拖越界贴纸左。
        canvas
            .handle(&mut ctx, view(), drag(px(10.0), px(8.0), false))
            .expect("拖拽应成功");
        let member = &canvas.drag_members().expect("拖拽成员")[0];
        assert_eq!(member.left, -5);
        assert_eq!(member.top, 15);
        canvas
            .handle(&mut ctx, view(), drag(px(-50.0), px(8.0), false))
            .expect("拖拽应成功");
        let member = &canvas.drag_members().expect("拖拽成员")[0];
        assert_eq!(member.left, -10, "视觉盒贴纸张左缘");
        canvas
            .handle(&mut ctx, view(), release(px(-50.0), px(8.0), 1_000))
            .expect("释放应成功");
        assert_eq!(ctx.doc().models[0].left, -10);
        let bounds = visual_bounds(&ctx.doc().models[0]);
        assert!(bounds.left >= -f32::EPSILON);
    }

    #[test]
    fn should_keep_preview_members_available_for_overlay() {
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        let mut canvas = CanvasInteraction::new();
        canvas
            .handle(
                &mut ctx,
                view(),
                press(px(15.0), px(15.0), CanvasTarget::Model(0), false, false),
            )
            .expect("按下应成功");
        canvas
            .handle(&mut ctx, view(), drag(px(18.0), px(18.0), false))
            .expect("拖拽应成功");
        let members = canvas.drag_members().expect("拖拽成员");
        assert_eq!(members[0].original.left, 10, "保留按下时原始几何");
        assert_eq!((members[0].left, members[0].top), (13, 13));
        assert_eq!(canvas.marquee_rect(), None);
        assert_eq!(canvas.resize_preview(), None);
        assert_eq!(canvas.paper_preview(), None);
    }

    #[test]
    fn should_select_paper_on_paper_press_without_group_drag() {
        // 纸张按下仅选中纸张，不参与组件组拖。
        let mut ctx = ctx_with(vec![sized("A", 10, 10, 10, 10)], 60, 50);
        ctx.select_model_only(0);
        let mut canvas = CanvasInteraction::new();
        let effects = canvas
            .handle(
                &mut ctx,
                view(),
                press(px(5.0), px(5.0), CanvasTarget::Paper, false, false),
            )
            .expect("按下应成功");
        assert!(has_effect(&effects, |effect| matches!(
            effect,
            CanvasEffect::SelectionChanged
        )));
        assert!(ctx.selection().paper());
        assert_eq!(canvas.drag_members(), None);
    }
}
