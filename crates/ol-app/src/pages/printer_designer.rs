//! 设计器 Slint 控制器：画布事件桥、后台预览渲染与全局状态同步。
//!
//! 核心逻辑：控制器持有 [`DesignerContext`]（文档/选中/缩放/撤销）与
//! [`CanvasInteraction`]（拖拽/缩放/框选预览），把 Slint 的指针、滚轮、键盘与面板事件
//! 换算为工作区逻辑像素后交给纯状态机；状态机返回的效果决定重绘叠层、刷新图层/状态栏
//! 或提交编辑。画布位图经 [`render_preview_with_background`] 在后台阻塞线程池生成
//! （正常尺寸 DPI = 96 × zoom，超过 16M 像素时降 DPI；底色取面板 `bgColor`），
//! 结果以递增令牌校验后回界面线程转 `slint::Image`，迟到结果丢弃；编辑/缩放/加载时按需
//! 请求，渲染在途期间的多次请求合并为最后一次。
//!
//! 设计意图：控制器可被任意宿主页创建（打印模板详情、后续任务），只通过
//! [`DesignerController::open_doc`]/[`current_doc`](DesignerController::current_doc)/
//! [`set_readonly`](DesignerController::set_readonly) 等接口与宿主交互，不写入 `PageId`，
//! 避免把设计器生命周期绑死在独立页面。

use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ol_core::error::AppError;
use ol_core::javacompat::str::java_is_blank;
use ol_core::model::PrinterTpl;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::model::PrintModel;
use ol_print::fonts::{FontConfig, FontRegistry};
use ol_print::preview::render_preview_with_background;
use slint::{
    Color, ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode,
    VecModel,
};
use tracing::warn;

use crate::app::{
    AppWindow, DesignerFrame, DesignerHandle, DesignerLayerRow, DesignerLine, DesignerPaneState,
    DesignerTick, DesignerToolItem,
};
use crate::designer::canvas::{
    CanvasEffect, CanvasEvent, CanvasInteraction, CanvasPhase, CanvasTarget, HANDLE_MARGIN_PX,
    Modifiers,
};
use crate::designer::context::{DesignerContext, DesignerMode};
use crate::designer::geometry::RulerTickType;
use crate::designer::model::{self, DesignerDoc};
use crate::designer::shortcuts::{KeyEvent, ShortcutAction, ShortcutKey, map_shortcut};
use crate::designer::status;
use crate::designer::view::{self, CanvasLayout};
use crate::pages::StartupController;
use crate::toast::ToastKind;

/// 打印模板详情的设计器会话：来源模板（保存/放弃状态机在后续任务消费）与只读标记。
#[allow(dead_code, reason = "保存/放弃/模式切换状态机在打印模板详情任务消费")]
pub struct DesignerSession {
    /// 打开设计器时使用的模板预填（名称/引擎/纸张/备注/原内容）。
    pub template: PrinterTpl,
    /// 是否只读（VIEW 模式）。
    pub readonly: bool,
}

/// 把打印模板内容加载为设计器文档：空白内容创建空白文档（纸张取模板宽高），
/// 非空内容按模板 JSON 解析（失败返回业务错误供宿主提示）。
///
/// 形参 `template`：打印模板（OPTI_LABEL 引擎）。
pub fn load_designer_doc(template: &PrinterTpl) -> Result<DesignerDoc, AppError> {
    match template
        .template_content
        .as_deref()
        .filter(|content| !java_is_blank(content))
    {
        Some(content) => model::load_template(content),
        None => Ok(view::blank_template_doc(
            template.paper_width,
            template.paper_height,
        )),
    }
}

/// 空白首击平移手势：按下点与按下时的滚动偏移（视口像素）。
struct PanGesture {
    /// 按下点（视口像素）。
    start: (f32, f32),
    /// 按下时的滚动偏移（场景像素）。
    scroll: (f32, f32),
}

/// 设计器控制器：单一设计器实例的 UI 桥与后台渲染调度。
#[allow(dead_code, reason = "保存/放弃/模式切换状态机在打印模板详情任务调用")]
pub struct DesignerController {
    /// 宿主启动控制器弱引用（窗口、后台任务与通知）。
    host: Weak<StartupController>,
    /// 设计器状态中枢。
    ctx: RefCell<DesignerContext>,
    /// 画布交互状态机。
    interaction: RefCell<CanvasInteraction>,
    /// 当前画布布局（缩放/滚动/视口）。
    layout: Cell<CanvasLayout>,
    /// 空白首击拖动平移手势。
    pan: RefCell<Option<PanGesture>>,
    /// 最近一次指针位置（视口像素），用于布局变化后刷新坐标文本。
    last_pointer: Cell<Option<(f32, f32)>>,
    /// 设计器是否处于打开（详情可见）状态；关闭后忽略事件与迟到渲染。
    open: Cell<bool>,
    /// 渲染请求令牌：每次请求递增，只有最新令牌的结果写回画布。
    render_token: Cell<u64>,
    /// 是否有渲染任务在途。
    render_in_flight: Cell<bool>,
    /// 在途期间是否有新的渲染请求（完成后合并启动一次）。
    render_pending: Cell<bool>,
    /// 字体服务缺失时的后台兜底注册表（只扫描一次）。
    fallback_fonts: Arc<OnceLock<Arc<FontRegistry>>>,
    /// 文档变更回调（宿主刷新工具栏/未保存标记）。
    on_changed: RefCell<Option<Rc<dyn Fn()>>>,
    /// 控制器创建时刻（毫秒时钟基准，供参考线 1s 过期）。
    epoch: Instant,
    /// 参考线过期轮询定时器（200ms；控制器释放时自动停止）。
    timer: Timer,
    /// 控制器自身的弱引用（创建后填充，供后台任务回调回投）。
    self_weak: OnceCell<Weak<DesignerController>>,
}

#[allow(dead_code, reason = "保存/放弃/模式切换状态机在打印模板详情任务调用")]
impl DesignerController {
    /// 创建设计器控制器并绑定 Slint 全局回调。
    ///
    /// 形参 `host`：启动流控制器弱引用（窗口无法升级时所有事件静默忽略）。
    pub fn create(host: Weak<StartupController>) -> Rc<Self> {
        let controller = Rc::new(Self {
            host,
            ctx: RefCell::new(DesignerContext::blank()),
            interaction: RefCell::new(CanvasInteraction::new()),
            layout: Cell::new(CanvasLayout::default()),
            pan: RefCell::new(None),
            last_pointer: Cell::new(None),
            open: Cell::new(false),
            render_token: Cell::new(0),
            render_in_flight: Cell::new(false),
            render_pending: Cell::new(false),
            fallback_fonts: Arc::new(OnceLock::new()),
            on_changed: RefCell::new(None),
            epoch: Instant::now(),
            timer: Timer::default(),
            self_weak: OnceCell::new(),
        });
        let _ = controller.self_weak.set(Rc::downgrade(&controller));
        let weak = Rc::downgrade(&controller);
        controller
            .timer
            .start(TimerMode::Repeated, Duration::from_millis(200), move || {
                if let Some(controller) = weak.upgrade() {
                    controller.tick();
                }
            });
        let weak = Rc::downgrade(&controller);
        controller.with_global(|global| bind_global(global, weak));
        controller
    }

    /// 打开设计器文档并刷新全部视图；`readonly` 为 true 进入 VIEW 只读模式。
    ///
    /// 形参 `doc`：待加载的设计器文档（通常来自 `load_template` 或空白模板）；
    /// 形参 `readonly`：是否只读（禁用画布/工具箱/图层与快捷键编辑）。
    pub fn open_doc(&self, doc: DesignerDoc, readonly: bool) {
        {
            let mut ctx = self.ctx.borrow_mut();
            ctx.reset_doc(doc);
            ctx.set_mode(if readonly {
                DesignerMode::View
            } else {
                DesignerMode::Edit
            });
        }
        self.interaction.borrow_mut().cancel();
        *self.pan.borrow_mut() = None;
        self.last_pointer.set(None);
        let viewport = (self.layout.get().viewport_w, self.layout.get().viewport_h);
        self.layout.set(CanvasLayout::new(1.0, viewport));
        self.open.set(true);
        // 新文档重新绑定一次回调：全局回调被其他设计器实例覆盖时自动恢复。
        if let Some(weak) = self.self_weak.get().cloned() {
            self.with_global(|global| {
                bind_global(global, weak);
                global.set_canvas_image(Image::default());
                global.set_left_tab(0);
                global.set_right_tab(0);
                self.sync_static(global);
                self.sync_all(global);
            });
        }
        self.request_render();
        self.notify_changed();
    }

    /// 关闭设计器：作废在途渲染、取消手势并清空画布位图；文档与控制器仍可由宿主读取。
    pub fn close(&self) {
        self.open.set(false);
        self.render_token
            .set(self.render_token.get().wrapping_add(1));
        self.interaction.borrow_mut().cancel();
        *self.pan.borrow_mut() = None;
        self.last_pointer.set(None);
        self.with_global(|global| global.set_canvas_image(Image::default()));
    }

    /// 返回当前文档的克隆快照（宿主保存/校验使用）。
    pub fn current_doc(&self) -> DesignerDoc {
        self.ctx.borrow().doc().clone()
    }

    /// 判断当前是否只读（VIEW 模式）。
    pub fn is_readonly(&self) -> bool {
        !self.editable()
    }

    /// 切换只读/编辑模式并同步界面可用态；切换时取消进行中的画布手势。
    ///
    /// 形参 `readonly`：true 进入 VIEW 只读模式。
    pub fn set_readonly(&self, readonly: bool) {
        self.ctx.borrow_mut().set_mode(if readonly {
            DesignerMode::View
        } else {
            DesignerMode::Edit
        });
        self.interaction.borrow_mut().cancel();
        *self.pan.borrow_mut() = None;
        self.with_global(|global| {
            global.set_editable(!readonly);
            self.sync_overlay(global);
        });
    }

    /// 判断文档是否存在未保存改动。
    pub fn is_dirty(&self) -> bool {
        self.ctx.borrow().is_dirty()
    }

    /// 标记当前内容已保存（清除未保存标记）。
    pub fn mark_saved(&self) {
        self.ctx.borrow_mut().mark_saved();
    }

    /// 注册文档变更回调（新增/删除/移动/属性/撤销等编辑成功后触发）。
    ///
    /// 形参 `callback`：无参回调；宿主可在其中刷新工具栏保存态。
    pub fn set_on_changed(&self, callback: impl Fn() + 'static) {
        *self.on_changed.borrow_mut() = Some(Rc::new(callback));
    }

    /// 外部（属性/数据面板等）直接修改上下文后调用：刷新全部视图并请求重渲染。
    pub fn sync_external_change(&self) {
        self.after_document_change();
    }

    /// 当前毫秒时钟（以控制器创建时刻为 0，供参考线过期判定）。
    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// 在窗口存活时访问设计器 Slint 全局状态；窗口已释放时跳过。
    ///
    /// 形参 `f`：接收全局状态引用的闭包（全局句柄借用窗口，不能跨帧保存）。
    fn with_global<R>(&self, f: impl FnOnce(&DesignerPaneState) -> R) -> Option<R> {
        let host = self.host.upgrade()?;
        let window: AppWindow = host.window.upgrade()?;
        let global = window.global::<DesignerPaneState>();
        Some(f(&global))
    }

    /// 是否处于编辑模式（只读模式拒绝全部编辑与快捷键）。
    fn editable(&self) -> bool {
        self.ctx.borrow().mode() == DesignerMode::Edit
    }

    /// 触发宿主的文档变更回调；回调可在内部再次访问控制器（先克隆 Rc 再调用）。
    fn notify_changed(&self) {
        let callback = self.on_changed.borrow().as_ref().cloned();
        if let Some(callback) = callback {
            callback();
        }
    }

    /// 在通知栏展示业务/内部错误。
    ///
    /// 形参 `error`：错误对象。
    fn toast_error(&self, error: AppError) {
        if let Some(host) = self.host.upgrade() {
            host.toast(ToastKind::Error, error.to_string());
        }
    }

    /// 参考线过期轮询：清除超过 1s 的吸附参考线并刷新叠层。
    fn tick(&self) {
        if !self.open.get() {
            return;
        }
        let now = self.now_ms();
        let effects = self.interaction.borrow_mut().tick(now);
        if !effects.is_empty() {
            self.sync_overlay_ui();
        }
    }

    // ==================== 画布事件 ====================

    /// 画布按下：命中目标 → 状态机（选中/手势/平移起点）。
    ///
    /// 形参 `x`：视口 x（逻辑像素）；
    /// 形参 `y`：视口 y（逻辑像素）；
    /// 形参 `ctrl`：Ctrl 是否按下（切换选中/禁用吸附）；
    /// 形参 `shift`：Shift 是否按下（切换选中）。
    fn canvas_pressed(&self, x: f32, y: f32, ctrl: bool, shift: bool) {
        if !self.editable() {
            return;
        }
        let layout = self.layout.get();
        let (target, had_selection) = {
            let ctx = self.ctx.borrow();
            (
                view::target_at_screen(ctx.doc(), ctx.selection(), &layout, x, y),
                !ctx.selection().is_empty(),
            )
        };
        let (workspace_x, workspace_y) = layout.screen_to_workspace(x, y);
        let effects = {
            let mut ctx = self.ctx.borrow_mut();
            let mut interaction = self.interaction.borrow_mut();
            interaction.handle(
                &mut ctx,
                layout.canvas_view(),
                CanvasEvent::Press {
                    x: workspace_x,
                    y: workspace_y,
                    target,
                    modifiers: Modifiers { ctrl, shift },
                },
            )
        };
        let effects = match effects {
            Ok(effects) => effects,
            Err(error) => {
                self.toast_error(error);
                Vec::new()
            }
        };
        // 源 CL 语义：已有选中时空白首击只取消选中，本次拖动交给滚动容器平移。
        if target == CanvasTarget::Empty && had_selection {
            *self.pan.borrow_mut() = Some(PanGesture {
                start: (x, y),
                scroll: (layout.scroll_x, layout.scroll_y),
            });
        }
        self.apply_effects(&effects);
        self.update_pointer(Some((x, y)));
    }

    /// 画布指针移动：平移 / 拖拽预览 / 仅更新坐标文本。
    ///
    /// 形参 `x`：视口 x（逻辑像素）；
    /// 形参 `y`：视口 y（逻辑像素）；
    /// 形参 `ctrl`：Ctrl 是否按下（拖拽禁用吸附）；
    /// 形参 `pressed`：主键是否保持按下。
    fn canvas_moved(&self, x: f32, y: f32, ctrl: bool, pressed: bool) {
        if !self.editable() {
            return;
        }
        let layout = self.layout.get();
        if let Some(pan) = self.pan.borrow().as_ref() {
            if pressed {
                let mut next = layout;
                next.scroll_x = pan.scroll.0 - (x - pan.start.0);
                next.scroll_y = pan.scroll.1 - (y - pan.start.1);
                self.layout.set(next.clamped());
                self.sync_layout_ui();
                self.sync_overlay_ui();
                self.sync_status_ui();
            }
            self.update_pointer(Some((x, y)));
            return;
        }
        let phase = self.interaction.borrow().phase();
        if pressed && phase != CanvasPhase::Idle {
            // 先记录指针：叠层同步据此绘制吸附游标十字。
            self.last_pointer.set(Some((x, y)));
            let (workspace_x, workspace_y) = layout.screen_to_workspace(x, y);
            let effects = {
                let mut ctx = self.ctx.borrow_mut();
                let mut interaction = self.interaction.borrow_mut();
                interaction.handle(
                    &mut ctx,
                    layout.canvas_view(),
                    CanvasEvent::Drag {
                        x: workspace_x,
                        y: workspace_y,
                        ctrl,
                    },
                )
            };
            if let Ok(effects) = effects {
                self.apply_effects(&effects);
            }
        }
        self.update_pointer(Some((x, y)));
    }

    /// 画布释放：结束平移或提交状态机手势（一次编辑项）。
    ///
    /// 形参 `x`：视口 x（逻辑像素）；
    /// 形参 `y`：视口 y（逻辑像素）。
    fn canvas_released(&self, x: f32, y: f32) {
        if !self.editable() {
            return;
        }
        if self.pan.borrow_mut().take().is_some() {
            self.update_pointer(Some((x, y)));
            return;
        }
        let layout = self.layout.get();
        let phase_before = self.interaction.borrow().phase();
        if phase_before == CanvasPhase::Idle {
            return;
        }
        self.last_pointer.set(Some((x, y)));
        let (workspace_x, workspace_y) = layout.screen_to_workspace(x, y);
        let effects = {
            let mut ctx = self.ctx.borrow_mut();
            let mut interaction = self.interaction.borrow_mut();
            interaction.handle(
                &mut ctx,
                layout.canvas_view(),
                CanvasEvent::Release {
                    x: workspace_x,
                    y: workspace_y,
                    now_ms: self.now_ms(),
                },
            )
        };
        let effects = match effects {
            Ok(effects) => effects,
            Err(error) => {
                self.toast_error(error);
                Vec::new()
            }
        };
        if matches!(
            phase_before,
            CanvasPhase::PaperDragging | CanvasPhase::PaperResizing
        ) {
            self.sync_layout_ui();
        }
        self.apply_effects(&effects);
        self.update_pointer(Some((x, y)));
    }

    /// 画布手势取消（指针取消/窗口失焦）：丢弃预览并清线。
    fn canvas_cancelled(&self) {
        let effects = self.interaction.borrow_mut().cancel();
        *self.pan.borrow_mut() = None;
        self.apply_effects(&effects);
    }

    /// 指针离开画布：清除坐标文本。
    fn canvas_left(&self) {
        self.last_pointer.set(None);
        // 清除坐标文本与吸附游标十字（参考线保留到过期计时）。
        self.sync_overlay_ui();
        self.update_pointer(None);
    }

    /// 滚轮：Ctrl 缩放（1.1/0.9 并钳制），否则平移画布（Shift 横向）。
    ///
    /// 形参 `delta`：Slint delta-y（正=向下滚动）；
    /// 形参 `ctrl`：Ctrl 是否按下；
    /// 形参 `shift`：Shift 是否按下。
    fn canvas_wheel(&self, delta: f32, ctrl: bool, shift: bool) {
        if !self.editable() {
            return;
        }
        if ctrl {
            if let Some(factor) = view::wheel_zoom_factor(delta) {
                let current = self.ctx.borrow().zoom();
                self.set_zoom(current * factor);
            }
            return;
        }
        let mut next = self.layout.get();
        if shift {
            next.scroll_x += delta;
        } else {
            next.scroll_y += delta;
        }
        self.layout.set(next.clamped());
        self.sync_layout_ui();
        self.sync_overlay_ui();
        self.sync_status_ui();
    }

    /// 视口尺寸变化：更新布局并按原滚动比例重算偏移，重算网格/标尺/叠层。
    ///
    /// 形参 `width`：视口宽度（逻辑像素）；
    /// 形参 `height`：视口高度（逻辑像素）。
    fn canvas_resized(&self, width: f32, height: f32) {
        let mut next = self.layout.get();
        next.viewport_w = width.max(0.0);
        next.viewport_h = height.max(0.0);
        self.apply_layout_rescaled(next);
        self.sync_layout_ui();
        self.sync_overlay_ui();
        self.sync_status_ui();
    }

    /// 应用新布局并保持原滚动比例（等价 ScrollPane hvalue/vvalue 语义）。
    ///
    /// 形参 `next`：目标布局（滚动偏移将被按比例覆盖）。
    fn apply_layout_rescaled(&self, mut next: CanvasLayout) {
        let old = self.layout.get();
        let (old_max_x, old_max_y) = old.max_scroll();
        let (new_max_x, new_max_y) = next.max_scroll();
        next.scroll_x = if old_max_x > f32::EPSILON {
            old.scroll_x / old_max_x * new_max_x
        } else {
            0.0
        };
        next.scroll_y = if old_max_y > f32::EPSILON {
            old.scroll_y / old_max_y * new_max_y
        } else {
            0.0
        };
        self.layout.set(next.clamped());
    }

    /// 应用新的缩放倍数：更新上下文、缩小后贴边重吸附、刷新布局并请求重渲染。
    ///
    /// 形参 `zoom`：目标缩放倍数（上下文会钳制到 20%～500%）。
    fn set_zoom(&self, zoom: f32) {
        let old_zoom = self.ctx.borrow().zoom();
        self.ctx.borrow_mut().set_zoom(zoom);
        let new_zoom = self.ctx.borrow().zoom();
        if new_zoom == old_zoom {
            return;
        }
        if new_zoom < old_zoom {
            self.rescrape_paper(old_zoom, new_zoom);
        }
        let mut layout = self.layout.get();
        layout.zoom = new_zoom;
        self.apply_layout_rescaled(layout);
        self.sync_layout_ui();
        self.sync_overlay_ui();
        self.sync_status_ui();
        self.request_render();
    }

    /// 缩小后把原本贴右/下边缘的纸张重新吸附到新边界（源 `rescrapePaperToEdge`）。
    ///
    /// 形参 `old_zoom`：缩放前倍数；
    /// 形参 `new_zoom`：缩放后倍数。
    fn rescrape_paper(&self, old_zoom: f32, new_zoom: f32) {
        let layout = self.layout.get();
        let paper = self.ctx.borrow().doc().paper.clone();
        let Some((left, top)) = view::rescraped_paper(
            &paper,
            (layout.viewport_w, layout.viewport_h),
            old_zoom,
            new_zoom,
        ) else {
            return;
        };
        // 纸张几何不入撤销栈（源实现直接改模型）；等值写入由上下文内部短路。
        let changed = {
            let mut ctx = self.ctx.borrow_mut();
            ctx.set_paper_geometry(left, top, paper.width, paper.height)
        };
        if changed {
            self.notify_changed();
        }
    }

    /// 状态栏缩小按钮。
    fn zoom_out_clicked(&self) {
        if !self.editable() {
            return;
        }
        let zoom = status::zoom_out(self.ctx.borrow().zoom());
        self.set_zoom(zoom);
    }

    /// 状态栏放大按钮。
    fn zoom_in_clicked(&self) {
        if !self.editable() {
            return;
        }
        let zoom = status::zoom_in(self.ctx.borrow().zoom());
        self.set_zoom(zoom);
    }

    /// 状态栏重置按钮（回到 100%）。
    fn zoom_reset_clicked(&self) {
        if !self.editable() {
            return;
        }
        self.set_zoom(status::ZOOM_RESET_VALUE);
    }

    /// 画布键盘事件：映射为设计器快捷键并执行。
    ///
    /// 形参 `code`：Slint 按键编码（见页面 `shortcut-code`）；
    /// 形参 `ctrl`：Ctrl 是否按下；
    /// 形参 `shift`：Shift 是否按下；
    /// 形参 `alt`：Alt 是否按下；
    /// 形参 `text_input_focused`：焦点是否位于文本输入控件。
    ///
    /// 返回是否消费事件；未映射/只读/文本焦点让位时返回 false 继续冒泡。
    fn canvas_key(
        &self,
        code: i32,
        ctrl: bool,
        shift: bool,
        alt: bool,
        text_input_focused: bool,
    ) -> bool {
        if !self.editable() {
            return false;
        }
        let Some(code) = shortcut_key(code) else {
            return false;
        };
        let event = KeyEvent {
            code,
            shortcut: ctrl,
            shift,
            alt,
        };
        let Some(action) = map_shortcut(event, text_input_focused) else {
            return false;
        };
        match action {
            ShortcutAction::Escape => {
                let effects = self.interaction.borrow_mut().cancel();
                *self.pan.borrow_mut() = None;
                self.apply_effects(&effects);
                // 设计器内 Esc 必须消费：源实现用于避免误退出全屏。
                let changed = {
                    let mut ctx = self.ctx.borrow_mut();
                    ctx.clear_selection()
                };
                if changed {
                    self.sync_overlay_ui();
                    self.sync_layers_ui();
                    self.sync_status_ui();
                }
                true
            }
            ShortcutAction::Copy => {
                self.run_command(|ctx| ctx.copy(), false);
                true
            }
            ShortcutAction::Undo => {
                self.run_command(|ctx| ctx.undo(), true);
                true
            }
            ShortcutAction::Redo => {
                self.run_command(|ctx| ctx.redo(), true);
                true
            }
            ShortcutAction::Paste => {
                self.run_command(|ctx| ctx.paste(), true);
                true
            }
            ShortcutAction::Duplicate => {
                self.run_command(|ctx| ctx.duplicate(), true);
                true
            }
            ShortcutAction::Delete => {
                self.run_command(|ctx| ctx.delete(), true);
                true
            }
            ShortcutAction::Nudge(dx, dy) => {
                self.run_command(move |ctx| ctx.nudge(dx, dy), true);
                true
            }
            ShortcutAction::Align(_) | ShortcutAction::ZOrder(_) => false,
        }
    }

    /// 执行一个上下文命令：先取消画布手势，成功且文档变化时刷新全部视图并重渲染。
    ///
    /// 形参 `command`：接收上下文的命令闭包，返回文档是否变化；
    /// 形参 `document_change`：命令是否可能修改文档（复制只改剪贴板，不重渲染）。
    fn run_command<F>(&self, command: F, document_change: bool)
    where
        F: FnOnce(&mut DesignerContext) -> Result<bool, AppError>,
    {
        let cancel_effects = self.interaction.borrow_mut().cancel();
        self.apply_effects(&cancel_effects);
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            command(&mut ctx)
        };
        match result {
            Ok(changed) => {
                if document_change && changed {
                    self.after_document_change();
                }
            }
            Err(error) => self.toast_error(error),
        }
    }

    /// 工具箱条目点击：按源默认值新增并选中（表格唯一性拒绝时提示）。
    ///
    /// 形参 `classify`：工具箱条目 classify。
    fn tool_clicked(&self, classify: &str) {
        if !self.editable() {
            return;
        }
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            view::add_tool_model(&mut ctx, classify)
        };
        match result {
            Ok(view::AddToolOutcome::Added(_)) => self.after_document_change(),
            Ok(view::AddToolOutcome::DuplicateTable) => {
                if let Some(host) = self.host.upgrade() {
                    host.toast(ToastKind::Warning, "模板已存在表格组件，不能重复添加");
                }
            }
            Err(error) => self.toast_error(error),
        }
    }

    /// 图层行点击：选中纸张（-1）或指定组件。
    ///
    /// 形参 `index`：组件下标；-1 表示纸张。
    fn layer_selected(&self, index: i32) {
        if !self.editable() {
            return;
        }
        let changed = if index < 0 {
            self.ctx.borrow_mut().select_paper()
        } else {
            self.ctx.borrow_mut().select_model_only(index as usize)
        };
        if changed {
            self.sync_overlay_ui();
            self.sync_layers_ui();
            self.sync_status_ui();
        }
    }

    /// 文档编辑后的统一刷新：同步全部视图、请求重渲染并通知宿主。
    fn after_document_change(&self) {
        self.with_global(|global| self.sync_all(global));
        self.request_render();
        self.notify_changed();
    }

    // ==================== 效果与应用 ====================

    /// 根据状态机效果刷新叠层/图层/状态栏并在提交后重渲染。
    ///
    /// 形参 `effects`：画布状态机返回的效果列表。
    fn apply_effects(&self, effects: &[CanvasEffect]) {
        let mut need_layout = false;
        let mut need_overlay = false;
        let mut need_layers = false;
        let mut need_status = false;
        let mut need_render = false;
        for effect in effects {
            match effect {
                CanvasEffect::Redraw | CanvasEffect::Guides(_) => need_overlay = true,
                CanvasEffect::SelectionChanged => {
                    need_overlay = true;
                    need_layers = true;
                    need_status = true;
                }
                CanvasEffect::EditCommitted => {
                    need_layout = true;
                    need_overlay = true;
                    need_layers = true;
                    need_status = true;
                    need_render = true;
                }
            }
        }
        if matches!(
            self.interaction.borrow().phase(),
            CanvasPhase::PaperDragging | CanvasPhase::PaperResizing
        ) {
            need_layout = true;
        }
        if need_layout {
            self.sync_layout_ui();
        }
        if need_overlay {
            self.sync_overlay_ui();
        }
        if need_layers {
            self.sync_layers_ui();
        }
        if need_status {
            self.sync_status_ui();
        }
        if need_render {
            self.request_render();
            self.notify_changed();
        }
    }

    // ==================== 全局状态同步 ====================

    /// 写入静态文案、工具箱条目与编辑可用态（打开文档时一次）。
    ///
    /// 形参 `global`：设计器 Slint 全局。
    fn sync_static(&self, global: &DesignerPaneState) {
        global.set_zoom_label(status::ZOOM_LABEL.into());
        global.set_position_label(status::POSITION_LABEL.into());
        global.set_mm_unit(status::MM_UNIT.into());
        global.set_separator(status::SEPARATOR.into());
        global.set_zoom_out_accessible(status::ZOOM_OUT_TOOLTIP.into());
        global.set_zoom_in_accessible(status::ZOOM_IN_TOOLTIP.into());
        global.set_zoom_reset_text(status::ZOOM_RESET_TEXT.into());
        global.set_canvas_accessible_label(view::CANVAS_ACCESSIBLE_LABEL.into());
        global.set_tools(tool_items());
        global.set_editable(self.editable());
    }

    /// 同步全部视图（打开文档与外部编辑后使用）。
    ///
    /// 形参 `global`：设计器 Slint 全局。
    fn sync_all(&self, global: &DesignerPaneState) {
        self.sync_layout(global);
        self.sync_overlay(global);
        self.sync_layers(global);
        self.sync_status(global);
        global.set_editable(self.editable());
    }

    /// 同步布局相关全局（纸张矩形、网格、四条标尺、纸张柄）。
    fn sync_layout_ui(&self) {
        self.with_global(|global| self.sync_layout(global));
    }

    /// 同步叠层相关全局（选中框、手柄、框选、参考线）。
    fn sync_overlay_ui(&self) {
        self.with_global(|global| self.sync_overlay(global));
    }

    /// 同步图层行。
    fn sync_layers_ui(&self) {
        self.with_global(|global| self.sync_layers(global));
    }

    /// 同步状态栏文本（缩放/坐标/选中信息）。
    fn sync_status_ui(&self) {
        self.with_global(|global| self.sync_status(global));
    }

    /// 布局同步实现：纸张矩形/网格线/标尺刻度与纸张缩放柄。
    ///
    /// 形参 `global`：设计器 Slint 全局。
    fn sync_layout(&self, global: &DesignerPaneState) {
        let layout = self.layout.get();
        global.set_viewport_width(layout.viewport_w);
        global.set_viewport_height(layout.viewport_h);
        let (paper, paper_rect) = {
            let ctx = self.ctx.borrow();
            let interaction = self.interaction.borrow();
            let paper = view::effective_paper(ctx.doc(), &interaction);
            let rect = layout.paper_screen_rect(&paper);
            (paper, rect)
        };
        global.set_paper_x(paper_rect.x);
        global.set_paper_y(paper_rect.y);
        global.set_paper_width(paper_rect.width);
        global.set_paper_height(paper_rect.height);
        global.set_paper_selected(self.ctx.borrow().selection().paper());
        let fill = {
            let ctx = self.ctx.borrow();
            view::paper_fill_rgba(&ctx.doc().panel)
        };
        global.set_paper_fill(Color::from_argb_u8(fill[3], fill[0], fill[1], fill[2]));

        let (grid_x, grid_y) = {
            let ctx = self.ctx.borrow();
            view::grid_lines(&ctx.doc().panel, &layout)
        };
        global.set_grid_x_lines(model_from_vec(grid_x));
        global.set_grid_y_lines(model_from_vec(grid_y));

        let horizontal = tick_model(view::ruler_axis_ticks(&layout, true));
        let vertical = tick_model(view::ruler_axis_ticks(&layout, false));
        global.set_top_ticks(ModelRc::clone(&horizontal));
        global.set_bottom_ticks(ModelRc::clone(&horizontal));
        global.set_left_ticks(ModelRc::clone(&vertical));
        global.set_right_ticks(vertical);

        // 纸张柄在纸张选中时可见；尺寸随 zoom 缩放（与 8 向手柄一致）。
        let selected_paper = self.ctx.borrow().selection().paper();
        if selected_paper {
            let handle_x = geometry_handle_x(&paper, &layout);
            let handle_y = geometry_handle_y(&paper, &layout);
            global.set_paper_handle_x(handle_x);
            global.set_paper_handle_y(handle_y);
            global.set_paper_handle_size(8.0 * layout.zoom);
        }
        global.set_paper_handle_visible(selected_paper);
    }

    /// 叠层同步实现：选中框、8 柄、框选与吸附参考线。
    ///
    /// 形参 `global`：设计器 Slint 全局。
    fn sync_overlay(&self, global: &DesignerPaneState) {
        let (scene, paper_selected) = {
            let ctx = self.ctx.borrow();
            let interaction = self.interaction.borrow();
            (
                view::overlay_scene(ctx.doc(), ctx.selection(), &interaction, &self.layout.get()),
                ctx.selection().paper(),
            )
        };
        // 纸张描边随选中态即时切换（选中组件时恢复普通描边）。
        global.set_paper_selected(paper_selected);
        global.set_frames(ModelRc::new(VecModel::from(
            scene
                .frames
                .iter()
                .map(|frame| DesignerFrame {
                    x: frame.x,
                    y: frame.y,
                    width: frame.width,
                    height: frame.height,
                    focused: frame.focused,
                })
                .collect::<Vec<_>>(),
        )));
        global.set_handles(ModelRc::new(VecModel::from(
            scene
                .handles
                .iter()
                .map(|handle| DesignerHandle {
                    x: handle.x,
                    y: handle.y,
                    size: handle.size,
                })
                .collect::<Vec<_>>(),
        )));
        global.set_guide_lines(ModelRc::new(VecModel::from(
            scene
                .guide_lines
                .iter()
                .map(|line| DesignerLine {
                    x: line.x,
                    y: line.y,
                    width: line.width,
                    height: line.height,
                })
                .collect::<Vec<_>>(),
        )));
        // 参考线存在时按最近指针位置绘制红色游标十字（源 SnapGuide.showGuides 口径）。
        let cursor_lines = if scene.guide_lines.is_empty() {
            Vec::new()
        } else if let Some(pointer) = self.last_pointer.get() {
            let paper = {
                let ctx = self.ctx.borrow();
                let interaction = self.interaction.borrow();
                view::effective_paper(ctx.doc(), &interaction)
            };
            view::cursor_cross_lines(&paper, &self.layout.get(), pointer)
        } else {
            Vec::new()
        };
        global.set_cursor_lines(ModelRc::new(VecModel::from(
            cursor_lines
                .into_iter()
                .map(|line| DesignerLine {
                    x: line.x,
                    y: line.y,
                    width: line.width,
                    height: line.height,
                })
                .collect::<Vec<_>>(),
        )));
        match scene.marquee {
            Some(marquee) => {
                global.set_marquee_visible(true);
                global.set_marquee_x(marquee.x);
                global.set_marquee_y(marquee.y);
                global.set_marquee_width(marquee.width);
                global.set_marquee_height(marquee.height);
            }
            None => global.set_marquee_visible(false),
        }
        // 纸张柄位置在叠层同步中仍以布局计算结果为准（纸张预览期间保持同步）。
        if let Some(handle) = scene.paper_handle {
            global.set_paper_handle_visible(true);
            global.set_paper_handle_x(handle.x);
            global.set_paper_handle_y(handle.y);
            global.set_paper_handle_size(handle.size);
        } else {
            global.set_paper_handle_visible(false);
        }
    }

    /// 图层行同步实现。
    ///
    /// 形参 `global`：设计器 Slint 全局。
    fn sync_layers(&self, global: &DesignerPaneState) {
        let rows = {
            let ctx = self.ctx.borrow();
            view::layer_rows(ctx.doc(), ctx.selection())
        };
        global.set_layers(ModelRc::new(VecModel::from(
            rows.into_iter()
                .map(|row| DesignerLayerRow {
                    index: row.index,
                    label: row.label.into(),
                    kind: row.kind.into(),
                    selected: row.selected,
                    focused: row.focused,
                })
                .collect::<Vec<_>>(),
        )));
    }

    /// 状态栏文本同步实现。
    ///
    /// 形参 `global`：设计器 Slint 全局。
    fn sync_status(&self, global: &DesignerPaneState) {
        let ctx = self.ctx.borrow();
        global.set_zoom_text(status::zoom_percent_text(ctx.zoom()).into());
        global.set_selection_text(status::selection_text(ctx.doc(), ctx.selection()).into());
        global.set_position_text(self.position_text(self.last_pointer.get()).into());
    }

    /// 光标坐标文本：视口坐标换算为纸张毫米；指针离开或纸张外显示占位。
    ///
    /// 形参 `screen`：指针视口坐标（逻辑像素）。
    fn position_text(&self, screen: Option<(f32, f32)>) -> String {
        let Some((x, y)) = screen else {
            return status::NO_POSITION.to_owned();
        };
        let paper = {
            let ctx = self.ctx.borrow();
            let interaction = self.interaction.borrow();
            view::effective_paper(ctx.doc(), &interaction)
        };
        let (x_mm, y_mm) = view::paper_mm_at_screen_on_paper(&paper, &self.layout.get(), x, y);
        status::position_text(x_mm, y_mm, paper.width as f32, paper.height as f32)
    }

    /// 更新最近指针位置并刷新坐标文本。
    ///
    /// 形参 `screen`：指针视口坐标（逻辑像素）；`None` 表示离开画布。
    fn update_pointer(&self, screen: Option<(f32, f32)>) {
        self.last_pointer.set(screen);
        self.with_global(|global| global.set_position_text(self.position_text(screen).into()));
    }

    // ==================== 后台渲染 ====================

    /// 请求一次画布渲染：递增令牌并合并请求；在途时只标记待渲染。
    fn request_render(&self) {
        self.render_token
            .set(self.render_token.get().wrapping_add(1));
        self.render_pending.set(true);
        self.start_render_if_idle();
    }

    /// 在无渲染在途且存在待渲染标记时启动后台渲染。
    fn start_render_if_idle(&self) {
        if self.render_in_flight.get() || !self.render_pending.get() || !self.open.get() {
            return;
        }
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let token = self.render_token.get();
        let (panel, paper_w, paper_h, zoom) = {
            let ctx = self.ctx.borrow();
            let paper = &ctx.doc().paper;
            (
                view::render_panel(ctx.doc()),
                paper.width as f32,
                paper.height as f32,
                ctx.zoom(),
            )
        };
        // 像素上限内等于 96×zoom；大纸张高倍率按比例降 DPI 后由画布拉伸显示。
        let dpi = view::render_dpi_for_paper(paper_w, paper_h, zoom);
        let background = view::paper_fill_rgba(&panel);
        let fonts = host
            .context
            .print_services
            .get()
            .map(|services| Arc::clone(&services.fonts));
        let fallback = Arc::clone(&self.fallback_fonts);
        self.render_in_flight.set(true);
        self.render_pending.set(false);
        let Some(weak) = self.self_weak.get().cloned() else {
            self.render_in_flight.set(false);
            return;
        };
        host.spawn_task(
            move || -> Result<SharedPixelBuffer<Rgba8Pixel>, AppError> {
                let fonts =
                    match fonts {
                        Some(fonts) => fonts,
                        // 打印服务尚未装配（测试/启动早期）：后台扫描一次默认字体目录兜底。
                        None => Arc::clone(fallback.get_or_init(|| {
                            Arc::new(FontRegistry::discover(&FontConfig::default()))
                        })),
                    };
                let context = PdfPrintContext::create_default();
                let image = render_preview_with_background(
                    &panel,
                    &[],
                    &context,
                    &fonts,
                    true,
                    dpi,
                    background,
                )?;
                let (width, height) = image.dimensions();
                let rgba = image.into_raw();
                // 在后台线程完成 Vec→Slint 像素缓冲复制，界面线程只做展示转换。
                Ok(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                    &rgba, width, height,
                ))
            },
            move |_controller, result| {
                if let Some(controller) = weak.upgrade() {
                    controller.finish_render(token, result);
                }
            },
        );
    }

    /// 渲染完成：令牌仍为最新且设计器打开时写回位图；随后处理挂起的下一次请求。
    ///
    /// 形参 `token`：发起渲染时的请求令牌；
    /// 形参 `result`：后台渲染结果。
    fn finish_render(&self, token: u64, result: Result<SharedPixelBuffer<Rgba8Pixel>, AppError>) {
        self.render_in_flight.set(false);
        if self.open.get() && token == self.render_token.get() {
            match result {
                Ok(buffer) => {
                    self.with_global(|global| {
                        global.set_canvas_image(Image::from_rgba8(buffer));
                    });
                }
                Err(error) => warn!("设计器画布预览渲染失败：{error}"),
            }
        }
        self.start_render_if_idle();
    }
}

/// 把 Slint 按键编码还原为快捷键物理键；0/未知返回 `None`。
///
/// 形参 `code`：页面 `shortcut-code` 输出（1 Z、2 Y、3 C、4 V、5 D、6 Delete、
/// 7 Escape、8 左、9 右、10 上、11 下）。
fn shortcut_key(code: i32) -> Option<ShortcutKey> {
    match code {
        1 => Some(ShortcutKey::Z),
        2 => Some(ShortcutKey::Y),
        3 => Some(ShortcutKey::C),
        4 => Some(ShortcutKey::V),
        5 => Some(ShortcutKey::D),
        6 => Some(ShortcutKey::Delete),
        7 => Some(ShortcutKey::Escape),
        8 => Some(ShortcutKey::Left),
        9 => Some(ShortcutKey::Right),
        10 => Some(ShortcutKey::Up),
        11 => Some(ShortcutKey::Down),
        _ => None,
    }
}

/// 绑定设计器全局回调到控制器弱引用（重复调用会替换旧回调）。
///
/// 形参 `global`：设计器 Slint 全局；
/// 形参 `weak`：控制器弱引用。
fn bind_global(global: &DesignerPaneState, weak: Weak<DesignerController>) {
    {
        let weak = weak.clone();
        global.on_tool_clicked(move |classify| {
            if let Some(controller) = weak.upgrade() {
                controller.tool_clicked(classify.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_layer_selected(move |index| {
            if let Some(controller) = weak.upgrade() {
                controller.layer_selected(index);
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_canvas_pressed(move |x, y, ctrl, shift| {
            if let Some(controller) = weak.upgrade() {
                controller.canvas_pressed(x, y, ctrl, shift);
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_canvas_moved(move |x, y, ctrl, pressed| {
            if let Some(controller) = weak.upgrade() {
                controller.canvas_moved(x, y, ctrl, pressed);
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_canvas_released(move |x, y| {
            if let Some(controller) = weak.upgrade() {
                controller.canvas_released(x, y);
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_canvas_cancelled(move || {
            if let Some(controller) = weak.upgrade() {
                controller.canvas_cancelled();
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_canvas_left(move || {
            if let Some(controller) = weak.upgrade() {
                controller.canvas_left();
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_canvas_wheel(move |delta, ctrl, shift| {
            if let Some(controller) = weak.upgrade() {
                controller.canvas_wheel(delta, ctrl, shift);
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_canvas_resized(move |width, height| {
            if let Some(controller) = weak.upgrade() {
                controller.canvas_resized(width, height);
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_canvas_key(move |code, ctrl, shift, alt, text_input| {
            weak.upgrade()
                .is_some_and(|controller| controller.canvas_key(code, ctrl, shift, alt, text_input))
        });
    }
    {
        let weak = weak.clone();
        global.on_zoom_in_clicked(move || {
            if let Some(controller) = weak.upgrade() {
                controller.zoom_in_clicked();
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_zoom_out_clicked(move || {
            if let Some(controller) = weak.upgrade() {
                controller.zoom_out_clicked();
            }
        });
    }
    {
        let weak = weak.clone();
        global.on_zoom_reset_clicked(move || {
            if let Some(controller) = weak.upgrade() {
                controller.zoom_reset_clicked();
            }
        });
    }
    // 未绑定行为：源画布无双击/右键动作，保留事件入口便于后续扩展。
    global.on_canvas_double_clicked(move |_x, _y| {});
    global.on_canvas_context_menu(move |_x, _y| {});
}

/// 工具箱条目模型。
fn tool_items() -> ModelRc<DesignerToolItem> {
    ModelRc::new(VecModel::from(
        view::TOOLBOX_ENTRIES
            .iter()
            .map(|entry| DesignerToolItem {
                classify: entry.classify.into(),
                label: entry.label.into(),
                glyph: entry.glyph.into(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// 标尺刻度模型：大刻度带整数毫米标签。
///
/// 形参 `ticks`：可见刻度列表（视口位置与级别）。
fn tick_model(ticks: Vec<view::AxisTick>) -> ModelRc<DesignerTick> {
    ModelRc::new(VecModel::from(
        ticks
            .into_iter()
            .map(|tick| {
                let major = tick.kind == RulerTickType::Major;
                let medium = tick.kind == RulerTickType::Medium;
                DesignerTick {
                    pos: tick.screen,
                    major,
                    medium,
                    label: if major {
                        tick.mm.to_string().into()
                    } else {
                        Default::default()
                    },
                }
            })
            .collect::<Vec<_>>(),
    ))
}

/// `Vec<f32>` → Slint length 模型。
///
/// 形参 `values`：像素位置列表。
fn model_from_vec(values: Vec<f32>) -> ModelRc<f32> {
    ModelRc::new(VecModel::from(values))
}

/// 纸张柄屏幕 x：纸张左上 + 纸张右下角内缩半个柄（按 zoom 缩放并叠加滚动）。
///
/// 形参 `paper`：有效纸张模型；
/// 形参 `layout`：画布布局。
fn geometry_handle_x(paper: &PrintModel, layout: &CanvasLayout) -> f32 {
    let rect = layout.paper_screen_rect(paper);
    rect.x + rect.width - HANDLE_MARGIN_PX * layout.zoom
}

/// 纸张柄屏幕 y（口径同 [`geometry_handle_x`]）。
///
/// 形参 `paper`：有效纸张模型；
/// 形参 `layout`：画布布局。
fn geometry_handle_y(paper: &PrintModel, layout: &CanvasLayout) -> f32 {
    let rect = layout.paper_screen_rect(paper);
    rect.y + rect.height - HANDLE_MARGIN_PX * layout.zoom
}

#[cfg(test)]
mod tests {
    use ol_core::model::{PrinterTpl, PrtToolType};

    use super::{load_designer_doc, shortcut_key};
    use crate::designer::model::{DEFAULT_PAPER_HEIGHT, DEFAULT_PAPER_WIDTH, LOAD_ERROR_PREFIX};
    use crate::designer::shortcuts::ShortcutKey;

    /// 构造打印模板。
    ///
    /// 形参 `content`：模板内容；
    /// 形参 `paper_width`：纸张宽度（毫米）；
    /// 形参 `paper_height`：纸张高度（毫米）。
    fn template(
        content: Option<&str>,
        paper_width: Option<i32>,
        paper_height: Option<i32>,
    ) -> PrinterTpl {
        PrinterTpl {
            id: 1,
            name: "模板A".to_owned(),
            engine_type: Some(PrtToolType::OptiLabel),
            paper_width,
            paper_height,
            template_content: content.map(str::to_owned),
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn should_load_blank_designer_doc_with_template_paper() {
        let doc = load_designer_doc(&template(None, Some(80), Some(60))).expect("空白模板应加载");
        assert_eq!((doc.paper.width, doc.paper.height), (80, 60));
        assert!(doc.models.is_empty());
        let doc = load_designer_doc(&template(Some("   "), None, None)).expect("空白文本应加载");
        assert_eq!(
            (doc.paper.width, doc.paper.height),
            (DEFAULT_PAPER_WIDTH, DEFAULT_PAPER_HEIGHT)
        );
    }

    #[test]
    fn should_load_designer_doc_from_template_json() {
        let content = r#"{"modelList":[{"classify":"paper","width":60,"height":50},{"classify":"text","left":1,"top":2,"width":3,"height":4,"title":"A"}]}"#;
        let doc =
            load_designer_doc(&template(Some(content), Some(60), Some(50))).expect("模板应解析");
        assert_eq!(doc.models.len(), 1);
        assert_eq!(doc.models[0].title.as_deref(), Some("A"));
        assert_eq!((doc.paper.width, doc.paper.height), (60, 50));
    }

    #[test]
    fn should_report_template_parse_error() {
        let error =
            load_designer_doc(&template(Some("{broken"), None, None)).expect_err("损坏模板应报错");
        assert!(
            error.to_string().contains(LOAD_ERROR_PREFIX),
            "错误应带解析前缀：{error}"
        );
    }

    #[test]
    fn should_map_slint_key_codes_to_shortcut_keys() {
        let cases = [
            (1, ShortcutKey::Z),
            (2, ShortcutKey::Y),
            (3, ShortcutKey::C),
            (4, ShortcutKey::V),
            (5, ShortcutKey::D),
            (6, ShortcutKey::Delete),
            (7, ShortcutKey::Escape),
            (8, ShortcutKey::Left),
            (9, ShortcutKey::Right),
            (10, ShortcutKey::Up),
            (11, ShortcutKey::Down),
        ];
        for (code, expected) in cases {
            assert_eq!(shortcut_key(code), Some(expected), "code={code}");
        }
        assert_eq!(shortcut_key(0), None);
        assert_eq!(shortcut_key(12), None);
        assert_eq!(shortcut_key(-1), None);
    }
}
