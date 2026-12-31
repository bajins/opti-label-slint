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
use std::collections::HashSet;
use std::fs;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::Local;
use ol_core::error::AppError;
use ol_core::javacompat::str::java_is_blank;
use ol_core::model::PrinterTpl;
use ol_core::perf;
use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::model::{PanelDataset, PrintAttribute, PrintModel, PrintPanel};
use ol_core::print::validate::{ValidationError, validate_save};
use ol_print::engine::{PrintTaskResult, PrintTaskStatus};
use ol_print::fonts::{FontConfig, FontRegistry};
use ol_print::preview::{render_preview_with_background, render_preview_with_env};
use slint::{
    Color, ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString,
    Timer, TimerMode, VecModel,
};
use tracing::{error, warn};

use crate::app::{
    AppWindow, ComboItem, DesignerDataGroupRow, DesignerDataRow, DesignerDataState,
    DesignerDatasetDialogState, DesignerDraftFieldRow, DesignerFieldDialogState, DesignerFrame,
    DesignerFxRow, DesignerFxState, DesignerGhostText, DesignerHandle, DesignerImportDialogState,
    DesignerLayerItem, DesignerLayerState, DesignerLine, DesignerPaneState, DesignerPlaceholder,
    DesignerPropertyGroup, DesignerPropertyOption, DesignerPropertyRow, DesignerPropertyState,
    DesignerQueryParamDialogState, DesignerSourceDialogState, DesignerTick, DesignerToolItem,
    DesignerToolbarState, DesignerVariableDialogState, PrintInputRow, PrinterPrintDialogState,
};

use crate::designer::canvas::{
    CanvasEffect, CanvasEvent, CanvasInteraction, CanvasPhase, CanvasTarget, HANDLE_MARGIN_PX,
    Modifiers, pick_target,
};
use crate::designer::context::{DesignerContext, DesignerMode};
use crate::designer::data::{self, DataGroup, ImportResult};
use crate::designer::dataset_fetch::DefaultDatasetFetcher;
use crate::designer::datasource::{
    self, DataSourceForm, DatasetForm, FieldForm, QueryParamForm, VariableForm,
};
use crate::designer::geometry::{Handle, RulerTickType};
use crate::designer::model::{self, DesignerDoc};
use crate::designer::panes;
use crate::designer::print_dialog::{
    self, PREVIEW_FAILED_PREFIX, PREVIEW_RENDER_FAILED_MESSAGE, PRINT_FAILED_MESSAGE,
    PRINT_SUBMITTED_MESSAGE, PrintDebounce, PrintDialogModel, PrintInput,
};
use crate::designer::property::{self, BatchAction};
use crate::designer::shortcuts::{KeyEvent, ShortcutAction, ShortcutKey, map_shortcut};
use crate::designer::status;
use crate::designer::toolbar;
use crate::designer::view::{self, CanvasLayout};
use crate::dialog::MessageSpec;
use crate::pages::StartupController;
use crate::print_services::map_print_error;
use crate::shell;
use crate::toast::ToastKind;

/// 属性搜索防抖时长（对齐源 `DesignerPropertyPane.SEARCH_DEBOUNCE_MS`）。
const PROPERTY_SEARCH_DEBOUNCE: Duration = Duration::from_millis(400);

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

/// 对设计器文档执行保存前结构校验（纸张宽高、动态表格唯一、表格内组件边界）。
///
/// 形参 `doc`：待校验的设计器文档。
///
/// 错误目标下标对应 `doc.models`（不含纸张），与源设计器上下文一致；纸张级错误使用
/// [`ValidationTarget::Paper`]。
pub fn validate_designer_doc(doc: &DesignerDoc) -> Vec<ValidationError> {
    validate_save(
        Some(&doc.panel),
        Some(&doc.paper),
        &doc.models,
        doc.paper.width as f32,
        doc.paper.height as f32,
    )
}

/// 字段类型在某词表中的显示下标；未知类型显示为 0（源 ComboBox 仍保留原值，由会话记录回写）。
///
/// 形参 `form`：字段表单。
fn field_type_index(form: &FieldForm) -> i32 {
    form.field_type
        .as_deref()
        .and_then(|current| {
            datasource::FIELD_TYPES
                .iter()
                .position(|candidate| *candidate == current)
        })
        .unwrap_or(0) as i32
}

/// 空白首击平移手势：按下点与按下时的滚动偏移（视口像素）。
struct PanGesture {
    /// 按下点（视口像素）。
    start: (f32, f32),
    /// 按下时的滚动偏移（场景像素）。
    scroll: (f32, f32),
}

/// 数据源弹窗会话：编辑目标、数据集草稿与连接测试令牌/看门狗截止时刻。
struct SourceSession {
    /// 既有数据源下标（`None` 表示新增）。
    target: Option<usize>,
    /// 既有数据源 ID（新增时为 `None`，提交时由表单生成）。
    id: Option<String>,
    /// 打开时的类型原值（未知枚举在未改选时原样回写）。
    source_type: Option<String>,
    /// 打开时类型下拉的显示下标。
    type_index: i32,
    /// 数据集草稿（弹窗不编辑，原样带回）。
    datasets: Vec<PanelDataset>,
    /// 连接测试结果令牌：超时后自增使迟到结果失效。
    test_token: u64,
    /// 连接测试看门狗截止时刻。
    test_deadline: Option<Instant>,
}

/// 数据集弹窗会话：所属数据源、编辑目标与字段草稿。
struct DatasetSession {
    /// 所属数据源下标。
    source: usize,
    /// 既有数据集下标（`None` 表示新增）。
    target: Option<usize>,
    /// 表单草稿（名称/查询/字段在提交或字段动作前与界面同步）。
    draft: DatasetForm,
}

/// 字段弹窗应用目标。
enum FieldTarget {
    /// 数据集弹窗内的草稿列表。
    Draft {
        /// 是否计算字段。
        calc: bool,
        /// 既有草稿字段下标（`None` 表示新增）。
        index: Option<usize>,
    },
    /// 文档内数据集（数据面板「＋ 字段」直达）。
    Document {
        /// 数据源下标。
        source: usize,
        /// 数据集下标。
        dataset: usize,
        /// 是否计算字段。
        calc: bool,
        /// 既有字段下标（`None` 表示新增）。
        index: Option<usize>,
    },
}

/// 字段弹窗会话。
struct FieldSession {
    /// 应用目标。
    target: FieldTarget,
    /// 打开时的字段类型原值（未知枚举在未改选时原样回写）。
    field_type: Option<String>,
    /// 打开时类型下拉的显示下标。
    type_index: i32,
}

/// 自定义变量弹窗会话：编辑目标与两个下拉的原值/显示下标。
struct VariableSession {
    /// 既有变量下标（`None` 表示新增）。
    target: Option<usize>,
    /// 打开时的自动递增原值。
    auto_add: Option<String>,
    /// 打开时的自动递增显示下标。
    auto_add_index: i32,
    /// 打开时的重置周期原值。
    auto_reset: Option<String>,
    /// 打开时的重置周期显示下标。
    auto_reset_index: i32,
}

/// 设计器对话框会话集合。
#[derive(Default)]
struct DialogSessions {
    /// 数据源弹窗。
    source: Option<SourceSession>,
    /// 数据集弹窗。
    dataset: Option<DatasetSession>,
    /// 字段弹窗。
    field: Option<FieldSession>,
    /// 查询参数弹窗是否打开（源数据页仅新增入口，不编辑既有参数）。
    query_param: bool,
    /// 自定义变量弹窗会话（外层 `None` 表示未打开）。
    variable: Option<VariableSession>,
    /// 批量导入弹窗。
    import: bool,
}

/// 打印弹窗会话：渲染副本、表单草稿、取值、防抖与异步令牌。
struct PrintDialogSession {
    /// 会话令牌：预览/打印异步结果只回投仍匹配的会话。
    token: u64,
    /// 预览请求令牌：每次刷新自增，迟到结果丢弃。
    preview_token: u64,
    /// 弹窗模型（面板副本、草稿、取值与打印机选择）。
    model: PrintDialogModel,
    /// 参数与取值改动防抖。
    debounce: PrintDebounce,
    /// 打印提交是否在途（按钮禁用防重复点击）。
    printing: bool,
    /// 后台等待打印终态的取消标记（弹窗关闭/会话释放时置 true，任务继续执行）。
    wait_cancel: Arc<AtomicBool>,
}

impl Drop for PrintDialogSession {
    /// 会话释放时让后台终态等待放弃（已入队任务不受影响）。
    fn drop(&mut self) {
        self.wait_cancel.store(true, Ordering::Relaxed);
    }
}

/// 打印确认快照：取数成功后据此组装请求并提交队列。
struct PrintSubmission {
    /// 会话令牌。
    token: u64,
    /// 目标打印机名称。
    printer: String,
    /// 确认时刻的会话打印属性。
    attribute: PrintAttribute,
    /// 是否回写模板（VIEW 只读会话为 false）。
    commit: bool,
    /// 预览/打印用渲染面板副本（会话属性在提交前写入）。
    panel: PrintPanel,
    /// 确认时刻的取值输入快照。
    inputs: Vec<PrintInput>,
}

/// 后台预览结果：成功图像或取数/渲染失败。
enum PrintPreviewOutcome {
    /// 首页 RGBA 图像。
    Image(SharedPixelBuffer<Rgba8Pixel>),
    /// 取数失败的用户可读消息（前缀由控制器添加）。
    FetchFailed(String),
    /// 渲染失败（仅记录日志，界面展示脱敏文案）。
    RenderFailed(String),
}

/// fx 浮层插入目标：属性键与光标字节位置。
struct FxTarget {
    /// 属性键。
    key: String,
    /// 光标字节位置。
    caret: usize,
}

/// 设计器控制器：单一设计器实例的 UI 桥与后台渲染调度。
#[allow(
    dead_code,
    reason = "设计器宿主接口供详情页与后续打印任务使用，部分入口暂未消费"
)]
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
    /// 图层面板折叠状态。
    layer_collapsed: Cell<bool>,
    /// 图层面板行模型缓存：选中变化时原位更新，保留行组件以支持双击改名与拖拽。
    layer_model: RefCell<Option<Rc<VecModel<DesignerLayerItem>>>>,
    /// 属性搜索关键字。
    property_search: RefCell<String>,
    /// 属性搜索防抖期间的最新输入（400ms 到期后应用）。
    property_search_pending: RefCell<String>,
    /// 属性面板排列模式（分类/字母）。
    property_mode: Cell<property::PropertyMode>,
    /// 属性搜索防抖定时器（单次 400ms，每次输入重置）。
    property_search_timer: Timer,
    /// 属性展开分类（空串表示全部收起）。
    property_expanded: RefCell<Option<String>>,
    /// 属性分类模型缓存（值提交时原位更新，保留行组件与输入焦点）。
    property_groups_model: RefCell<Option<Rc<VecModel<DesignerPropertyGroup>>>>,
    /// 属性行模型缓存。
    property_rows_model: RefCell<Option<Rc<VecModel<DesignerPropertyRow>>>>,
    /// 属性下拉选项模型缓存。
    property_options_model: RefCell<Option<Rc<VecModel<DesignerPropertyOption>>>>,
    /// 已折叠的数据分组。
    collapsed_groups: RefCell<HashSet<DataGroup>>,
    /// fx 浮层插入目标。
    fx_target: RefCell<Option<FxTarget>>,
    /// 对话框会话集合。
    dialogs: RefCell<DialogSessions>,
    /// 打印弹窗会话；未打开时为 `None`。
    print: RefCell<Option<PrintDialogSession>>,
    /// 打印防抖检查定时器（30ms 轮询纯计时器状态；弹窗关闭时停止）。
    print_timer: Timer,
    /// 对话框异步结果令牌发号器。
    dialog_token: Cell<u64>,
    /// 设计器内获得焦点的文本/下拉输入计数（>0 时快捷键整体让位）。
    text_focus: RefCell<panes::TextFocusCounter>,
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

#[allow(
    dead_code,
    reason = "设计器宿主接口供详情页与后续打印任务使用，部分入口暂未消费"
)]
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
            layer_collapsed: Cell::new(false),
            layer_model: RefCell::new(None),
            property_search: RefCell::new(String::new()),
            property_search_pending: RefCell::new(String::new()),
            property_mode: Cell::new(property::PropertyMode::Category),
            property_search_timer: Timer::default(),
            property_expanded: RefCell::new(None),
            property_groups_model: RefCell::new(None),
            property_rows_model: RefCell::new(None),
            property_options_model: RefCell::new(None),
            collapsed_groups: RefCell::new(HashSet::new()),
            fx_target: RefCell::new(None),
            dialogs: RefCell::new(DialogSessions::default()),
            print: RefCell::new(None),
            print_timer: Timer::default(),
            dialog_token: Cell::new(0),
            text_focus: RefCell::new(panes::TextFocusCounter::new()),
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
        let weak = Rc::downgrade(&controller);
        controller.with_window(|window| bind_pane_globals(window, weak));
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
        self.layer_collapsed.set(false);
        *self.layer_model.borrow_mut() = None;
        self.property_search.borrow_mut().clear();
        self.property_search_pending.borrow_mut().clear();
        self.property_search_timer.stop();
        self.property_mode.set(property::PropertyMode::Category);
        *self.property_expanded.borrow_mut() = None;
        *self.property_groups_model.borrow_mut() = None;
        *self.property_rows_model.borrow_mut() = None;
        *self.property_options_model.borrow_mut() = None;
        self.collapsed_groups.borrow_mut().clear();
        *self.fx_target.borrow_mut() = None;
        *self.dialogs.borrow_mut() = DialogSessions::default();
        *self.print.borrow_mut() = None;
        self.print_timer.stop();
        self.reset_text_focus();
        self.with_global(|global| global.set_property_scroll_y(0.0));
        self.hide_overlays();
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
            self.with_window(|window| {
                let property = window.global::<DesignerPropertyState>();
                property.set_search("".into());
                property.set_mode(0);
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
        *self.print.borrow_mut() = None;
        self.print_timer.stop();
        self.interaction.borrow_mut().cancel();
        *self.pan.borrow_mut() = None;
        self.last_pointer.set(None);
        self.hide_overlays();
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
        self.sync_panels();
    }

    /// 判断文档是否存在未保存改动。
    pub fn is_dirty(&self) -> bool {
        self.ctx.borrow().is_dirty()
    }

    /// 标记当前内容已保存（清除未保存标记）。
    pub fn mark_saved(&self) {
        self.ctx.borrow_mut().mark_saved();
    }

    /// 请求设计器根 FocusScope 取得键盘焦点（模式切换/对话框关闭后调用）。
    pub fn request_focus(&self) {
        self.request_designer_focus();
    }

    /// 执行保存前结构校验；失败时把首个出错目标设为选中集唯一项并同步各视图。
    ///
    /// 返回全部错误供宿主展示「模板校验失败」；纸张级错误选中纸张，组件级错误选中
    /// `doc.models`（不含纸张）对应下标，画布高亮/图层/属性面板随之定位。
    pub fn validate_for_save(&self) -> Vec<ValidationError> {
        let (errors, first) = {
            let ctx = self.ctx.borrow();
            let doc = ctx.doc();
            let errors = validate_designer_doc(doc);
            let first = errors.first().map(|error| error.target);
            (errors, first)
        };
        if let Some(target) = first {
            let changed = {
                let mut ctx = self.ctx.borrow_mut();
                ctx.select_validation_target(target)
            };
            if changed {
                self.sync_overlay_ui();
                self.sync_layers_ui();
                self.sync_status_ui();
                self.sync_property_pane();
            }
        }
        errors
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

    /// 文本/下拉输入焦点计数：获得 +1、失去 -1，>0 时设计器快捷键整体让位。
    ///
    /// 形参 `focused`：true 获得焦点、false 失去焦点。
    fn note_text_focus(&self, focused: bool) {
        let active = self.text_focus.borrow_mut().apply(focused);
        self.with_global(|global| global.set_text_input_focused(active));
    }

    /// 重置文本/下拉输入焦点计数（选中变化/文档切换/弹窗打开后清理）。
    fn reset_text_focus(&self) {
        self.text_focus.borrow_mut().reset();
        self.with_global(|global| global.set_text_input_focused(false));
    }

    /// 请求设计器根 FocusScope 归还焦点（对话框关闭后递增 `focus-request`）。
    fn request_designer_focus(&self) {
        self.with_global(|global| {
            global.set_focus_request(global.get_focus_request().wrapping_add(1));
        });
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
        self.check_connection_timeout();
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
            self.sync_layer_pane();
            self.sync_property_pane();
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
        if !self.editable() || self.dialogs_open() {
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
                } else {
                    // 复制/无变化的命令仍需刷新撤销/剪贴板可用态。
                    self.sync_toolbar();
                }
            }
            Err(error) => self.toast_error(error),
        }
    }

    /// 设计器工具栏：撤销/重做（文档变化后全量刷新）。
    ///
    /// 形参 `redo`：true 重做，false 撤销。
    fn toolbar_history(&self, redo: bool) {
        if !self.editable() {
            return;
        }
        if redo {
            self.run_command(|ctx| ctx.redo(), true);
        } else {
            self.run_command(|ctx| ctx.undo(), true);
        }
    }

    /// 设计器工具栏：复制（只改剪贴板）、粘贴与删除。
    ///
    /// 形参 `action`：0 复制、1 粘贴、2 删除。
    fn toolbar_edit(&self, action: i32) {
        if !self.editable() {
            return;
        }
        match action {
            0 => self.run_command(|ctx| ctx.copy(), false),
            1 => self.run_command(|ctx| ctx.paste(), true),
            2 => self.run_command(|ctx| ctx.delete(), true),
            _ => {}
        }
    }

    /// 设计器工具栏：对齐 8 项（一次撤销项）。
    ///
    /// 形参 `code`：0 左、1 中、2 右、3 顶、4 垂中、5 底、6 等宽、7 等高。
    fn toolbar_align(&self, code: i32) {
        if !self.editable() {
            return;
        }
        let Some(action) = toolbar::align_action(code) else {
            return;
        };
        self.run_command(move |ctx| ctx.align(action), true);
    }

    /// 设计器工具栏：层级 4 项（一次撤销项）。
    ///
    /// 形参 `code`：0 置顶、1 上移、2 下移、3 置底。
    fn toolbar_z_order(&self, code: i32) {
        if !self.editable() {
            return;
        }
        let Some(action) = toolbar::z_order_action(code) else {
            return;
        };
        self.run_command(move |ctx| ctx.z_order(action), true);
    }

    /// 设计器工具栏：文本组切换/属性写入（一次撤销项，仅焦点文本组件）。
    ///
    /// 形参 `change`：文本组动作。
    fn toolbar_text_change(&self, change: toolbar::TextStyleChange) {
        if !self.editable() {
            return;
        }
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            toolbar::apply_text_style(&mut ctx, change)
        };
        match result {
            Ok(true) => self.after_document_change(),
            Ok(false) => self.sync_panels(),
            Err(error) => {
                self.toast_error(error);
                self.sync_panels();
            }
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
            self.sync_toolbar();
            self.sync_overlay_ui();
            self.sync_layers_ui();
            self.sync_status_ui();
            self.sync_property_pane();
        }
    }

    /// 文档编辑后的统一刷新：同步全部视图、请求重渲染并通知宿主。
    fn after_document_change(&self) {
        self.with_global(|global| self.sync_all(global));
        self.request_render();
        self.notify_changed();
    }

    // ==================== 面板与对话框 ====================

    /// 在窗口存活时访问任意 Slint 全局；窗口已释放时跳过。
    ///
    /// 形参 `f`：接收窗口引用的闭包（全局句柄借用窗口，不能跨帧保存）。
    fn with_window<R>(&self, f: impl FnOnce(&AppWindow) -> R) -> Option<R> {
        let host = self.host.upgrade()?;
        let window: AppWindow = host.window.upgrade()?;
        Some(f(&window))
    }

    /// 同步三个设计器面板（图层/属性/数据）。
    fn sync_panels(&self) {
        self.sync_toolbar();
        self.sync_layer_pane();
        self.sync_property_pane();
        self.sync_data_pane();
    }

    /// 同步设计器内部工具栏可用态与文本组当前值。
    ///
    /// 字体/字号候选按源词表生成并保证当前值可见；颜色色块取归一化颜色，非法时透明。
    fn sync_toolbar(&self) {
        let state = {
            let ctx = self.ctx.borrow();
            toolbar::toolbar_state(&ctx)
        };
        let family_items = toolbar::font_family_items(&state.font_family);
        let family_index = family_items
            .iter()
            .position(|item| item == &state.font_family)
            .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX));
        let size_items = toolbar::font_size_items(state.font_size);
        let size_index = size_items
            .iter()
            .position(|item| *item == state.font_size)
            .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX));
        let [r, g, b, a] = view::parse_color_rgba(&state.font_color).unwrap_or([0, 0, 0, 0]);
        let family_model: Vec<ComboItem> = family_items
            .iter()
            .map(|name| ComboItem {
                value: name.as_str().into(),
                label: name.as_str().into(),
            })
            .collect();
        let size_model: Vec<ComboItem> = size_items
            .iter()
            .map(|size| ComboItem {
                value: size.to_string().into(),
                label: size.to_string().into(),
            })
            .collect();
        self.with_window(|window| {
            let global = window.global::<DesignerToolbarState>();
            global.set_undo_enabled(state.undo_enabled);
            global.set_redo_enabled(state.redo_enabled);
            global.set_copy_enabled(state.copy_enabled);
            global.set_paste_enabled(state.paste_enabled);
            global.set_delete_enabled(state.delete_enabled);
            global.set_align_enabled(state.align_enabled);
            global.set_layer_enabled(state.layer_enabled);
            global.set_text_enabled(state.text_enabled);
            global.set_bold(state.bold);
            global.set_italic(state.italic);
            global.set_underline(state.underline);
            global.set_font_family(state.font_family.as_str().into());
            global.set_font_family_items(ModelRc::new(VecModel::from(family_model)));
            global.set_font_family_index(family_index);
            global.set_font_size(state.font_size);
            global.set_font_size_items(ModelRc::new(VecModel::from(size_model)));
            global.set_font_size_index(size_index);
            global.set_font_color(state.font_color.as_str().into());
            global.set_font_color_swatch(Color::from_argb_u8(a, r, g, b));
            global.set_font_align(state.font_align);
            global.set_font_valign(state.font_v_align);
        });
    }

    /// 同步图层面板行与纸张头文本。
    ///
    /// 行数与组件下标未变时原位更新行数据（保留 Slint 行组件），避免单击选中后重建
    /// 打断双击改名；结构变化（增删/重排）时替换模型。
    fn sync_layer_pane(&self) {
        let (title, items) = {
            let ctx = self.ctx.borrow();
            (
                panes::paper_title(ctx.doc()),
                panes::layer_items(ctx.doc(), ctx.selection()),
            )
        };
        let data: Vec<DesignerLayerItem> = items
            .into_iter()
            .map(|item| DesignerLayerItem {
                index: item.index as i32,
                label: item.label.into(),
                title: item.title.into(),
                kind: item.kind.into(),
                icon: item.icon.into(),
                printable: item.printable,
                selected: item.selected,
                focused: item.focused,
            })
            .collect();
        self.with_window(|window| {
            let state = window.global::<DesignerLayerState>();
            state.set_paper_title(title.into());
            state.set_collapsed(self.layer_collapsed.get());
            let mut cache = self.layer_model.borrow_mut();
            let reusable = cache.as_ref().is_some_and(|model| {
                model.row_count() == data.len()
                    && model
                        .iter()
                        .zip(data.iter())
                        .all(|(old, next)| old.index == next.index)
            });
            if reusable {
                if let Some(model) = cache.as_ref() {
                    for (index, row) in data.into_iter().enumerate() {
                        model.set_row_data(index, row);
                    }
                }
            } else {
                let model = Rc::new(VecModel::from(data));
                state.set_items(ModelRc::new(model.clone()));
                *cache = Some(model);
            }
        });
    }

    /// 同步属性面板行/分类/下拉选项。
    fn sync_property_pane(&self) {
        let keyword = self.property_search.borrow().clone();
        let expanded = self.property_expanded.borrow().clone();
        let mode = self.property_mode.get();
        let model = {
            let ctx = self.ctx.borrow();
            let mut groups = property::items_for(ctx.doc(), ctx.selection());
            match mode {
                property::PropertyMode::Category => {
                    // 分类模式：逐组保留源顺序；展开分组与滚动位置由下方状态保持。
                    for group in &mut groups {
                        let items = std::mem::take(&mut group.items);
                        group.items = property::arrange_items(items, mode);
                    }
                    panes::build_property_model(&groups, &keyword, expanded.as_deref())
                }
                property::PropertyMode::Name => {
                    // 字母模式对齐 ControlsFX PropertySheet.Mode.NAME：按 items_for 插入
                    // 顺序展平为无分类头的扁平列表，不排序。
                    let flat = groups
                        .into_iter()
                        .flat_map(|group| group.items)
                        .collect::<Vec<_>>();
                    let flat = property::arrange_items(flat, mode);
                    panes::build_flat_property_model(flat, &keyword)
                }
            }
        };
        // 记录解析后的展开分类，供下次重建按名恢复；显式全部收起（空串）不被 None 覆盖。
        // 字母模式没有分组，不得用空分组清空分类模式记住的展开项。
        if mode == property::PropertyMode::Category {
            let mut stored = self.property_expanded.borrow_mut();
            if model.groups.is_empty() {
                *stored = None;
            } else if let Some(resolved) = &model.expanded
                && *stored != Some(resolved.clone())
            {
                *stored = Some(resolved.clone());
            }
        }
        let readonly = !self.editable();
        let mode_code = match mode {
            property::PropertyMode::Category => 0,
            property::PropertyMode::Name => 1,
        };
        let groups: Vec<DesignerPropertyGroup> = model
            .groups
            .iter()
            .map(|group| DesignerPropertyGroup {
                title: group.title.clone().into(),
                count: group.count as i32,
                expanded: group.expanded,
            })
            .collect();
        let rows: Vec<DesignerPropertyRow> = model
            .rows
            .iter()
            .map(|row| {
                let [r, g, b, a] = panes::parse_swatch(row.swatch.as_deref());
                DesignerPropertyRow {
                    group: row.group.clone().into(),
                    key: row.key.clone().into(),
                    label: row.label.clone().into(),
                    editor: row.editor.code(),
                    value: row.value.clone().into(),
                    checked: row.checked,
                    editable: row.editable,
                    combo_editable: row.combo_editable,
                    description: row.description.clone().into(),
                    expression: row.expression,
                    image_file: row.image_file,
                    swatch: Color::from_argb_u8(a, r, g, b),
                }
            })
            .collect();
        let options: Vec<DesignerPropertyOption> = model
            .options
            .iter()
            .map(|option| DesignerPropertyOption {
                row: option.row as i32,
                value: option.value.clone().into(),
                label: option.label.clone().into(),
            })
            .collect();
        self.with_window(|window| {
            let state = window.global::<DesignerPropertyState>();
            state.set_view_mode(readonly);
            state.set_mode(mode_code);
            // 搜索框文本由用户输入持有（双向绑定），不在此回写：避免防抖到期前
            // 其他面板同步把已输入文本恢复成上次应用的关键字。
            // 分类/行/选项结构未变时原位更新，保留编辑器组件与键盘焦点；
            // 结构变化（选中集切换/搜索过滤）时替换模型。
            sync_model_cache(
                &state,
                &self.property_groups_model,
                groups,
                |global, model| {
                    global.set_groups(ModelRc::new(model));
                },
                |old, next| old.title == next.title,
            );
            sync_model_cache(
                &state,
                &self.property_rows_model,
                rows,
                |global, model| {
                    global.set_rows(ModelRc::new(model));
                },
                |old, next| old.group == next.group && old.key == next.key,
            );
            sync_model_cache(
                &state,
                &self.property_options_model,
                options,
                |global, model| {
                    global.set_options(ModelRc::new(model));
                },
                |old, next| old.row == next.row && old.value == next.value,
            );
        });
    }

    /// 属性面板分类展开/收起（同一时间最多一组展开；空串为全部收起）。
    ///
    /// 形参 `title`：被点击的分类显示名。
    fn property_toggle_group(&self, title: &str) {
        let current = self.property_expanded.borrow().clone();
        let next = if current.as_deref() == Some(title) {
            Some(String::new())
        } else {
            Some(title.to_owned())
        };
        *self.property_expanded.borrow_mut() = next;
        self.sync_property_pane();
    }

    /// 属性面板排列模式切换后重建行模型。
    ///
    /// 形参 `index`：模式编码（0 分类、1 字母）。
    fn property_mode_changed(&self, index: i32) {
        let mode = if index == 1 {
            property::PropertyMode::Name
        } else {
            property::PropertyMode::Category
        };
        if self.property_mode.get() == mode {
            return;
        }
        self.property_mode.set(mode);
        self.sync_property_pane();
    }

    /// 属性搜索输入变化：记录待应用关键字并重置 400ms 防抖。
    ///
    /// 形参 `keyword`：用户输入的关键字。
    fn property_search_edited(&self, keyword: &str) {
        *self.property_search_pending.borrow_mut() = keyword.to_owned();
        let Some(weak) = self.self_weak.get().cloned() else {
            return;
        };
        self.property_search_timer.start(
            TimerMode::SingleShot,
            PROPERTY_SEARCH_DEBOUNCE,
            move || {
                if let Some(controller) = weak.upgrade() {
                    controller.flush_property_search();
                }
            },
        );
    }

    /// 应用防抖期间最后一次输入的关键字并重建属性行模型。
    fn flush_property_search(&self) {
        if !self.open.get() {
            // 设计器已关闭（切回列表）：丢弃迟到的防抖结果，避免隐藏面板重建。
            return;
        }
        let pending = self.property_search_pending.borrow().clone();
        if *self.property_search.borrow() == pending {
            return;
        }
        *self.property_search.borrow_mut() = pending;
        self.sync_property_pane();
    }

    /// 属性搜索关键字立即生效（回车/失焦），同时取消未触发的防抖。
    ///
    /// 形参 `keyword`：搜索关键字。
    fn property_search_changed(&self, keyword: &str) {
        self.property_search_timer.stop();
        *self.property_search_pending.borrow_mut() = keyword.to_owned();
        if *self.property_search.borrow() == keyword {
            return;
        }
        *self.property_search.borrow_mut() = keyword.to_owned();
        self.sync_property_pane();
    }

    /// 属性文本提交：成功且有变化时全量刷新；失败 toast 并回填原值。
    ///
    /// 形参 `key`：属性键；
    /// 形参 `text`：输入文本。
    fn property_commit_text(&self, key: &str, text: &str) {
        self.commit_property(|ctx| panes::apply_text(ctx, key, text));
    }

    /// 属性布尔提交。
    ///
    /// 形参 `key`：属性键；
    /// 形参 `checked`：勾选状态。
    fn property_commit_bool(&self, key: &str, checked: bool) {
        self.commit_property(|ctx| panes::apply_bool(ctx, key, checked));
    }

    /// 属性下拉提交（序列化值）。
    ///
    /// 形参 `key`：属性键；
    /// 形参 `value`：序列化值。
    fn property_commit_combo(&self, key: &str, value: &str) {
        self.commit_property(|ctx| panes::apply_text(ctx, key, value));
    }

    /// 以一次属性事务提交并刷新面板。
    ///
    /// 形参 `action`：接收上下文并返回文档是否变化的动作。
    fn commit_property<F>(&self, action: F)
    where
        F: FnOnce(&mut DesignerContext) -> Result<bool, AppError>,
    {
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            action(&mut ctx)
        };
        match result {
            Ok(true) => self.after_document_change(),
            Ok(false) => self.sync_panels(),
            Err(error) => {
                self.toast_error(error);
                // 失败提交保持模型原值：重建行模型回填编辑器显示。
                self.sync_panels();
            }
        }
    }

    /// 属性批量动作：对齐/等尺寸直接执行；批量删除经危险确认。
    ///
    /// 形参 `key`：动作属性键。
    fn property_run_action(&self, key: &str) {
        let action = {
            let ctx = self.ctx.borrow();
            let groups = property::items_for(ctx.doc(), ctx.selection());
            panes::batch_action_for(&groups, key)
        };
        let Some(action) = action else {
            return;
        };
        if action == BatchAction::DeleteSelected {
            let count = self.ctx.borrow().selection().models().len();
            self.confirm_danger(
                MessageSpec::danger_confirm(
                    "批量删除",
                    format!("确定要删除选中的 {count} 个组件吗？"),
                    "删除",
                    "此操作不可恢复",
                ),
                |ctx| ctx.delete(),
            );
            return;
        }
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::apply_batch_action(&mut ctx, action)
        };
        match result {
            Ok(true) => self.after_document_change(),
            Ok(false) => self.sync_panels(),
            Err(error) => self.toast_error(error),
        }
    }

    /// 打开图片选择并在一次事务内写回 base64 与文件名。
    ///
    /// 形参 `key`：图片数据属性键。
    fn property_pick_image(&self, _key: &str) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("选择图片")
            .add_filter("图片", &["png", "jpg", "jpeg", "bmp", "gif"])
            .pick_file()
        else {
            return;
        };
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.toast_warning(format!("图片读取失败：{error}"));
                return;
            }
        };
        let base64 = BASE64_STANDARD.encode(bytes);
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            ctx.apply_image_pick(&base64, &file_name)
        };
        match result {
            Ok(true) => self.after_document_change(),
            Ok(false) => self.sync_panels(),
            Err(error) => self.toast_error(error),
        }
    }

    /// 打开 fx 字段浮层并记录插入目标。
    ///
    /// 形参 `key`：表达式属性键；
    /// 形参 `caret`：编辑器光标字节位置。
    fn open_fx(&self, key: &str, caret: i32) {
        let keyword = String::new();
        let rows = {
            let ctx = self.ctx.borrow();
            panes::fx_rows(ctx.doc(), &keyword)
        };
        let titles = {
            let ctx = self.ctx.borrow();
            panes::fx_group_titles(ctx.doc())
        };
        *self.fx_target.borrow_mut() = Some(FxTarget {
            key: key.to_owned(),
            caret: caret.max(0) as usize,
        });
        let active = panes::fx_active_groups(titles.len(), &rows);
        self.with_window(|window| {
            let state = window.global::<DesignerFxState>();
            state.set_visible(true);
            state.set_return_key(key.into());
            state.set_search(String::new().into());
            state.set_groups(ModelRc::new(VecModel::from(
                titles
                    .into_iter()
                    .map(Into::into)
                    .collect::<Vec<SharedString>>(),
            )));
            state.set_group_active(ModelRc::new(VecModel::from(active)));
            state.set_rows(ModelRc::new(VecModel::from(
                rows.into_iter()
                    .map(|row| DesignerFxRow {
                        group: row.group as i32,
                        id: row.id.into(),
                        name: row.name.into(),
                    })
                    .collect::<Vec<_>>(),
            )));
        });
    }

    /// fx 浮层搜索：按关键字过滤字段行。
    ///
    /// 形参 `keyword`：搜索关键字。
    fn fx_search_changed(&self, keyword: &str) {
        let (group_count, rows) = {
            let ctx = self.ctx.borrow();
            let titles = panes::fx_group_titles(ctx.doc());
            let rows = panes::fx_rows(ctx.doc(), keyword);
            (titles.len(), rows)
        };
        let active = panes::fx_active_groups(group_count, &rows);
        self.with_window(|window| {
            let state = window.global::<DesignerFxState>();
            state.set_search(keyword.into());
            state.set_group_active(ModelRc::new(VecModel::from(active)));
            state.set_rows(ModelRc::new(VecModel::from(
                rows.into_iter()
                    .map(|row| DesignerFxRow {
                        group: row.group as i32,
                        id: row.id.into(),
                        name: row.name.into(),
                    })
                    .collect::<Vec<_>>(),
            )));
        });
    }

    /// fx 浮层选中字段：在属性光标处插入并立即写回，关闭浮层。
    ///
    /// 形参 `id`：字段/变量标识。
    fn fx_picked(&self, id: &str) {
        self.close_fx();
        let target = self.fx_target.borrow_mut().take();
        self.reset_text_focus();
        let Some(target) = target else {
            return;
        };
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::insert_fx_into_property(&mut ctx, &target.key, target.caret, id)
        };
        match result {
            Ok(true) => self.after_document_change(),
            Ok(false) => self.sync_panels(),
            Err(error) => self.toast_error(error),
        }
    }

    /// 关闭 fx 浮层：隐藏并把键盘焦点归还触发该浮层的 fx 按钮（源 Popover 关闭后焦点回到 owner）。
    fn close_fx(&self) {
        let return_key = self
            .fx_target
            .borrow()
            .as_ref()
            .map(|target| target.key.clone());
        self.with_window(|window| {
            let state = window.global::<DesignerFxState>();
            state.set_visible(false);
            if let Some(key) = return_key {
                state.set_return_key(key.as_str().into());
                state.set_focus_request(state.get_focus_request().wrapping_add(1));
            }
        });
    }

    /// 危险确认后执行一次数据/文档动作。
    ///
    /// 形参 `spec`：确认弹窗规格；
    /// 形参 `action`：确认后接收上下文并返回文档是否变化的动作。
    fn confirm_danger<F>(&self, spec: MessageSpec, action: F)
    where
        F: FnOnce(&mut DesignerContext) -> Result<bool, AppError> + 'static,
    {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let Some(weak) = self.self_weak.get().cloned() else {
            return;
        };
        shell::open_message(
            &host,
            spec,
            Some(Box::new(move |_controller| {
                let Some(designer) = weak.upgrade() else {
                    return;
                };
                let result = {
                    let mut ctx = designer.ctx.borrow_mut();
                    action(&mut ctx)
                };
                match result {
                    Ok(true) => designer.after_document_change(),
                    Ok(false) => designer.sync_panels(),
                    Err(error) => designer.toast_error(error),
                }
            })),
        );
    }

    /// 在通知栏展示警告（业务性拒绝优先使用警告样式）。
    ///
    /// 形参 `message`：提示文案。
    fn toast_warning(&self, message: impl Into<String>) {
        if let Some(host) = self.host.upgrade() {
            host.toast(ToastKind::Warning, message);
        }
    }

    /// 判断是否有设计器对话框或 fx 浮层打开（打开时快捷键整体让位）。
    fn dialogs_open(&self) -> bool {
        if self.fx_target.borrow().is_some() || self.print.borrow().is_some() {
            return true;
        }
        let dialogs = self.dialogs.borrow();
        dialogs.source.is_some()
            || dialogs.dataset.is_some()
            || dialogs.field.is_some()
            || dialogs.query_param
            || dialogs.variable.is_some()
            || dialogs.import
    }

    /// 隐藏全部设计器浮层与对话框（不清理会话，供文档重置/关闭复用）。
    fn hide_overlays(&self) {
        self.with_window(|window| {
            window.global::<DesignerFxState>().set_visible(false);
            window
                .global::<DesignerSourceDialogState>()
                .set_visible(false);
            window
                .global::<DesignerDatasetDialogState>()
                .set_visible(false);
            window
                .global::<DesignerFieldDialogState>()
                .set_visible(false);
            window
                .global::<DesignerQueryParamDialogState>()
                .set_visible(false);
            window
                .global::<DesignerVariableDialogState>()
                .set_visible(false);
            window
                .global::<DesignerImportDialogState>()
                .set_visible(false);
            window
                .global::<PrinterPrintDialogState>()
                .set_visible(false);
        });
    }

    // ==================== 数据面板 ====================

    /// 同步数据面板分组头与可见行。
    fn sync_data_pane(&self) {
        let model = {
            let ctx = self.ctx.borrow();
            panes::build_data_model(ctx.doc(), &self.collapsed_groups.borrow())
        };
        let readonly = !self.editable();
        self.with_window(|window| {
            let state = window.global::<DesignerDataState>();
            state.set_view_mode(readonly);
            state.set_groups(ModelRc::new(VecModel::from(
                model
                    .groups
                    .iter()
                    .map(|group| DesignerDataGroupRow {
                        title: group.title.clone().into(),
                        count: group.count as i32,
                        expanded: group.expanded,
                    })
                    .collect::<Vec<_>>(),
            )));
            state.set_rows(ModelRc::new(VecModel::from(
                model
                    .rows
                    .iter()
                    .map(|row| DesignerDataRow {
                        group: row.group as i32,
                        kind: row.kind.code(),
                        source: row.source,
                        dataset: row.dataset,
                        index: row.index,
                        calc: row.calc,
                        id: row.id.clone().into(),
                        name: row.name.clone().into(),
                        badge: row.badge.clone().into(),
                        first: row.first,
                        last: row.last,
                        insertable: row.insertable,
                    })
                    .collect::<Vec<_>>(),
            )));
        });
    }

    /// 折叠/展开数据分组。
    ///
    /// 形参 `index`：分组下标（[`DataGroup::ORDER`] 序）。
    fn data_group_toggled(&self, index: i32) {
        let Some(group) = DataGroup::ORDER.get(index.max(0) as usize) else {
            return;
        };
        let mut collapsed = self.collapsed_groups.borrow_mut();
        if collapsed.contains(group) {
            collapsed.remove(group);
        } else {
            collapsed.insert(*group);
        }
        drop(collapsed);
        self.sync_data_pane();
    }

    /// 数据行内动作分派。
    ///
    /// 形参 `kind`：行种类编码；
    /// 形参 `source`：数据源下标（无关为 -1）；
    /// 形参 `dataset`：数据集下标（无关为 -1）；
    /// 形参 `index`：字段/参数/变量下标（无关为 -1）；
    /// 形参 `action`：动作编码（打开/删除/上移/下移/新增/插入/导入）。
    fn data_row_action(&self, kind: i32, source: i32, dataset: i32, index: i32, action: i32) {
        if !self.editable() {
            return;
        }
        let kind = kind.max(0);
        if action == panes::DATA_ACTION_OPEN {
            match kind {
                k if k == panes::DataRowKind::Source.code() => {
                    self.open_source_dialog(Some(source.max(0) as usize));
                }
                k if k == panes::DataRowKind::Dataset.code() => {
                    self.open_dataset_dialog(source.max(0) as usize, Some(dataset.max(0) as usize));
                }
                k if k == panes::DataRowKind::Variable.code() => {
                    self.open_variable_dialog(Some(index.max(0) as usize));
                }
                _ => {}
            }
            return;
        }
        if action == panes::DATA_ACTION_DELETE {
            match kind {
                k if k == panes::DataRowKind::Source.code() => {
                    self.confirm_delete_source(source.max(0) as usize);
                }
                k if k == panes::DataRowKind::Dataset.code() => {
                    self.confirm_delete_dataset(source.max(0) as usize, dataset.max(0) as usize);
                }
                k if k == panes::DataRowKind::QueryParam.code() => {
                    self.confirm_delete_query_param(index.max(0) as usize);
                }
                k if k == panes::DataRowKind::Variable.code() => {
                    self.confirm_delete_variable(index.max(0) as usize);
                }
                _ => {}
            }
            return;
        }
        if action == panes::DATA_ACTION_UP || action == panes::DATA_ACTION_DOWN {
            let delta = if action == panes::DATA_ACTION_UP {
                -1
            } else {
                1
            };
            let result = {
                let mut ctx = self.ctx.borrow_mut();
                panes::move_query_param_action(&mut ctx, index.max(0) as usize, delta)
            };
            match result {
                Ok(true) => self.after_document_change(),
                Ok(false) => self.sync_panels(),
                Err(error) => self.toast_error(error),
            }
            return;
        }
        if action == panes::DATA_ACTION_ADD {
            match kind {
                k if k == panes::DataRowKind::SourceCaption.code() => {
                    self.open_dataset_dialog(source.max(0) as usize, None);
                }
                k if k == panes::DataRowKind::AddSource.code() => {
                    self.open_source_dialog(None);
                }
                k if k == panes::DataRowKind::AddQueryParam.code() => {
                    self.open_query_param_dialog();
                }
                k if k == panes::DataRowKind::AddVariable.code() => {
                    self.open_variable_dialog(None);
                }
                _ => {}
            }
            return;
        }
        if action == panes::DATA_ACTION_IMPORT {
            self.open_import_dialog();
        }
    }

    /// 数据面板字段新增链接：按显式 calc 打开普通/计算字段弹窗。
    ///
    /// 形参 `source`：数据源下标（Slint int）；
    /// 形参 `dataset`：数据集下标（Slint int）；
    /// 形参 `calc`：是否计算字段。
    fn data_add_field(&self, source: i32, dataset: i32, calc: bool) {
        if !self.editable() {
            return;
        }
        let Some(request) = panes::field_add_request(source, dataset, calc) else {
            return;
        };
        self.open_field_dialog_document(request.source, request.dataset, request.calc, None);
    }

    /// 双击数据行插入字段引用。
    ///
    /// 形参 `kind`：行种类编码；
    /// 形参 `source`：数据源下标；
    /// 形参 `dataset`：数据集下标；
    /// 形参 `index`：字段/参数/变量下标；
    /// 形参 `calc`：是否计算字段。
    fn data_row_activated(&self, kind: i32, source: i32, dataset: i32, index: i32, calc: bool) {
        if !self.editable() {
            return;
        }
        let id = {
            let ctx = self.ctx.borrow();
            match kind.max(0) {
                k if k == panes::DataRowKind::Field.code() => ctx
                    .doc()
                    .panel
                    .datasource_list
                    .as_deref()
                    .and_then(|sources| sources.get(source.max(0) as usize))
                    .and_then(|source| source.datasets.get(dataset.max(0) as usize))
                    .and_then(|dataset| {
                        let list = if calc {
                            &dataset.calc_fields
                        } else {
                            &dataset.fields
                        };
                        list.get(index.max(0) as usize)
                    })
                    .and_then(|field| field.id.clone()),
                k if k == panes::DataRowKind::Variable.code() => ctx
                    .doc()
                    .panel
                    .model_parameter_list
                    .as_deref()
                    .and_then(|variables| variables.get(index.max(0) as usize))
                    .and_then(|variable| variable.id.clone()),
                k if k == panes::DataRowKind::System.code() => data::SYSTEM_VARIABLES
                    .get(index.max(0) as usize)
                    .map(|(id, _)| (*id).to_owned()),
                _ => None,
            }
        };
        let Some(id) = id else {
            return;
        };
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::insert_field_reference_action(&mut ctx, &id)
        };
        match result {
            Ok(true) => self.after_document_change(),
            Ok(false) => self.sync_panels(),
            Err(error) => self.toast_warning(error.to_string()),
        }
    }

    /// 删除数据源确认（其下数据集与字段一并删除）。
    ///
    /// 形参 `index`：数据源下标。
    fn confirm_delete_source(&self, index: usize) {
        let Some(name) = self
            .ctx
            .borrow()
            .doc()
            .panel
            .datasource_list
            .as_deref()
            .and_then(|sources| sources.get(index))
            .map(|source| {
                if java_is_blank(source.name.as_deref().unwrap_or_default()) {
                    data::UNNAMED_SOURCE.to_owned()
                } else {
                    source.name.clone().unwrap_or_default()
                }
            })
        else {
            return;
        };
        self.confirm_danger(
            MessageSpec::danger_confirm(
                "删除数据源",
                format!("确定删除数据源「{name}」？其下数据集与字段将一并删除。"),
                "删除",
                "此操作不可恢复",
            ),
            move |ctx| panes::delete_source(ctx, index),
        );
    }

    /// 删除数据集确认。
    ///
    /// 形参 `source`：数据源下标；
    /// 形参 `dataset`：数据集下标。
    fn confirm_delete_dataset(&self, source: usize, dataset: usize) {
        let Some(name) = self
            .ctx
            .borrow()
            .doc()
            .panel
            .datasource_list
            .as_deref()
            .and_then(|sources| sources.get(source))
            .and_then(|source| source.datasets.get(dataset))
            .map(|dataset| {
                if java_is_blank(dataset.name.as_deref().unwrap_or_default()) {
                    data::UNNAMED_DATASET.to_owned()
                } else {
                    dataset.name.clone().unwrap_or_default()
                }
            })
        else {
            return;
        };
        self.confirm_danger(
            MessageSpec::danger_confirm(
                "删除数据集",
                format!("确定删除数据集「{name}」？其字段配置将一并删除。"),
                "删除",
                "此操作不可恢复",
            ),
            move |ctx| panes::delete_dataset(ctx, source, dataset),
        );
    }

    /// 删除查询参数确认。
    ///
    /// 形参 `index`：参数下标。
    fn confirm_delete_query_param(&self, index: usize) {
        let Some(id) = self
            .ctx
            .borrow()
            .doc()
            .panel
            .query_param_list
            .as_deref()
            .and_then(|params| params.get(index))
            .and_then(|param| param.id.clone())
        else {
            return;
        };
        self.confirm_danger(
            MessageSpec::danger_confirm(
                "删除查询参数",
                format!("确定删除查询参数「:{id}」？"),
                "删除",
                "此操作不可恢复",
            ),
            move |ctx| panes::delete_query_param(ctx, index),
        );
    }

    /// 删除自定义变量确认。
    ///
    /// 形参 `index`：变量下标。
    fn confirm_delete_variable(&self, index: usize) {
        let Some(id) = self
            .ctx
            .borrow()
            .doc()
            .panel
            .model_parameter_list
            .as_deref()
            .and_then(|variables| variables.get(index))
            .and_then(|variable| variable.id.clone())
        else {
            return;
        };
        self.confirm_danger(
            MessageSpec::danger_confirm(
                "删除自定义变量",
                format!("确定删除自定义变量「{id}」？"),
                "删除",
                "此操作不可恢复",
            ),
            move |ctx| panes::delete_variable(ctx, index),
        );
    }

    // ==================== 对话框：数据源 ====================

    /// 打开数据源弹窗（`None` 为新增，`Some` 为编辑回填）。
    ///
    /// 形参 `target`：既有数据源下标。
    fn open_source_dialog(&self, target: Option<usize>) {
        self.reset_text_focus();
        let existing = {
            let ctx = self.ctx.borrow();
            target.and_then(|index| {
                ctx.doc()
                    .panel
                    .datasource_list
                    .as_deref()
                    .and_then(|sources| sources.get(index))
                    .cloned()
            })
        };
        let form = existing
            .as_ref()
            .map(DataSourceForm::from_source)
            .unwrap_or_default();
        let type_index = form
            .source_type
            .as_deref()
            .and_then(|current| {
                datasource::DATASOURCE_TYPES
                    .iter()
                    .position(|candidate| *candidate == current)
            })
            .unwrap_or(0) as i32;
        let title = if existing.is_some() {
            "编辑数据源"
        } else {
            "新增数据源"
        };
        self.with_window(|window| {
            let state = window.global::<DesignerSourceDialogState>();
            state.set_visible(true);
            state.set_title(title.into());
            state.set_name(form.name.clone().into());
            state.set_type_index(type_index);
            state.set_jdbc_url(form.jdbc_url.clone().into());
            state.set_username(form.username.clone().into());
            state.set_password(form.password.clone().into());
            state.set_excel_path(form.excel_path.clone().into());
            state.set_json_url(form.json_url.clone().into());
            state.set_test_state(0);
            state.set_test_text(String::new().into());
            state.set_testing(false);
            state.set_error_text(String::new().into());
        });
        self.dialogs.borrow_mut().source = Some(SourceSession {
            target,
            id: form.id.clone(),
            source_type: form.source_type.clone(),
            type_index,
            datasets: form.datasets.clone(),
            test_token: 0,
            test_deadline: None,
        });
    }

    /// 关闭数据源弹窗并清空会话。
    fn close_source_dialog(&self) {
        self.with_window(|window| {
            window
                .global::<DesignerSourceDialogState>()
                .set_visible(false);
        });
        self.dialogs.borrow_mut().source = None;
        self.request_designer_focus();
    }

    /// 由当前会话与弹窗控件读出数据源表单。
    fn current_source_form(&self) -> Option<DataSourceForm> {
        let (id, datasets, original_type, shown_index) = {
            let dialogs = self.dialogs.borrow();
            let session = dialogs.source.as_ref()?;
            (
                session.id.clone(),
                session.datasets.clone(),
                session.source_type.clone(),
                session.type_index,
            )
        };
        self.with_window(|window| {
            let state = window.global::<DesignerSourceDialogState>();
            let type_index = state.get_type_index().clamp(0, 2);
            DataSourceForm {
                id: id.clone(),
                name: state.get_name().to_string(),
                // 未改选时保留未知类型原值；改选后取词表值（源 ComboBox 原样回写未知值）。
                source_type: datasource::keep_or_select(
                    original_type.as_deref(),
                    shown_index,
                    type_index,
                    &datasource::DATASOURCE_TYPES,
                ),
                jdbc_url: state.get_jdbc_url().to_string(),
                username: state.get_username().to_string(),
                password: state.get_password().to_string(),
                excel_path: state.get_excel_path().to_string(),
                json_url: state.get_json_url().to_string(),
                datasets: datasets.clone(),
            }
        })
    }

    /// 设置数据源弹窗错误文本。
    ///
    /// 形参 `text`：错误文本。
    fn set_source_error(&self, text: &str) {
        self.with_window(|window| {
            window
                .global::<DesignerSourceDialogState>()
                .set_error_text(text.into());
        });
    }

    /// 提交数据源表单：校验通过后新增/替换并关闭弹窗。
    fn source_submit(&self) {
        let Some(form) = self.current_source_form() else {
            return;
        };
        let errors = form.validate();
        if !errors.is_empty() {
            self.set_source_error(&errors.join("；"));
            return;
        }
        let target = self
            .dialogs
            .borrow()
            .source
            .as_ref()
            .and_then(|session| session.target);
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::apply_source_form(&mut ctx, target, &form)
        };
        match result {
            Ok(changed) => {
                self.close_source_dialog();
                if changed {
                    self.after_document_change();
                } else {
                    self.sync_panels();
                }
            }
            Err(error) => self.set_source_error(&error.to_string()),
        }
    }

    /// 后台测试数据源连接（界面级 10s 看门狗，迟到结果丢弃）。
    fn source_test_connection(&self) {
        let Some(form) = self.current_source_form() else {
            return;
        };
        let token = self.next_dialog_token();
        {
            let mut dialogs = self.dialogs.borrow_mut();
            let Some(session) = dialogs.source.as_mut() else {
                return;
            };
            session.test_token = token;
            session.test_deadline = Some(Instant::now() + datasource::CONNECTION_TEST_TIMEOUT);
        }
        self.with_window(|window| {
            let state = window.global::<DesignerSourceDialogState>();
            state.set_testing(true);
            state.set_test_state(1);
            state.set_test_text("测试中…".into());
        });
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let Some(weak) = self.self_weak.get().cloned() else {
            return;
        };
        host.spawn_task(
            move || Ok(form.test_connection()),
            move |_controller, result| {
                if let Some(designer) = weak.upgrade() {
                    designer.finish_source_test(token, result);
                }
            },
        );
    }

    /// 连接测试完成：令牌仍匹配时回填成功/失败文案。
    ///
    /// 形参 `token`：发起测试时的令牌；
    /// 形参 `result`：后台测试结果（内层为业务成功/失败提示）。
    fn finish_source_test(&self, token: u64, result: Result<Result<String, String>, AppError>) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            let Some(session) = dialogs.source.as_mut() else {
                return;
            };
            if session.test_token != token {
                return;
            }
            session.test_deadline = None;
        }
        let (test_state, text) = match result {
            Ok(Ok(message)) => (2, message),
            Ok(Err(message)) => (3, message),
            Err(error) => (3, format!("测试失败：{error}")),
        };
        self.with_window(|window| {
            let state = window.global::<DesignerSourceDialogState>();
            state.set_testing(false);
            state.set_test_state(test_state);
            state.set_test_text(text.into());
        });
    }

    /// 连接测试看门狗：超时后立即恢复按钮并提示，后台任务结果因令牌失效被丢弃。
    fn check_connection_timeout(&self) {
        let timed_out = {
            let mut dialogs = self.dialogs.borrow_mut();
            let Some(session) = dialogs.source.as_mut() else {
                return;
            };
            let Some(deadline) = session.test_deadline else {
                return;
            };
            if Instant::now() < deadline {
                return;
            }
            session.test_deadline = None;
            let token = self.dialog_token.get().wrapping_add(1);
            self.dialog_token.set(token);
            session.test_token = token;
            true
        };
        if timed_out {
            self.with_window(|window| {
                let state = window.global::<DesignerSourceDialogState>();
                state.set_testing(false);
                state.set_test_state(3);
                state.set_test_text(datasource::CONNECTION_TEST_TIMEOUT_MESSAGE.into());
            });
        }
    }

    /// 浏览并回填 Excel 文件绝对路径。
    fn browse_excel(&self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("选择 Excel 文件")
            .add_filter("Excel 文件", &["xlsx", "xls", "xlsm"])
            .pick_file()
        else {
            return;
        };
        self.with_window(|window| {
            window
                .global::<DesignerSourceDialogState>()
                .set_excel_path(path.display().to_string().into());
        });
    }

    // ==================== 对话框：数据集 ====================

    /// 打开数据集弹窗（`target` 为既有数据集下标）。
    ///
    /// 形参 `source_index`：所属数据源下标；
    /// 形参 `target`：既有数据集下标（`None` 为新增）。
    fn open_dataset_dialog(&self, source_index: usize, target: Option<usize>) {
        self.reset_text_focus();
        let (draft, query_label, query_prompt) = {
            let ctx = self.ctx.borrow();
            let Some(source) = ctx
                .doc()
                .panel
                .datasource_list
                .as_deref()
                .and_then(|sources| sources.get(source_index))
            else {
                return;
            };
            let draft =
                DatasetForm::new(source, target.and_then(|index| source.datasets.get(index)));
            (
                draft,
                datasource::query_field_label(source.r#type.as_deref()).to_owned(),
                datasource::query_field_prompt(source.r#type.as_deref()).to_owned(),
            )
        };
        let title = if target.is_some() {
            "编辑数据集"
        } else {
            "新增数据集"
        };
        self.with_window(|window| {
            let state = window.global::<DesignerDatasetDialogState>();
            state.set_visible(true);
            state.set_title(title.into());
            state.set_name(draft.name.clone().into());
            state.set_query(draft.query.clone().into());
            state.set_query_label(query_label.into());
            state.set_query_prompt(query_prompt.into());
            state.set_error_text(String::new().into());
        });
        let mut dialogs = self.dialogs.borrow_mut();
        dialogs.dataset = Some(DatasetSession {
            source: source_index,
            target,
            draft,
        });
        if let Some(session) = dialogs.dataset.as_ref() {
            self.sync_dataset_dialog_rows(session);
        }
    }

    /// 关闭数据集弹窗（同时关闭其上的字段弹窗）。
    fn close_dataset_dialog(&self) {
        self.with_window(|window| {
            window
                .global::<DesignerDatasetDialogState>()
                .set_visible(false);
            window
                .global::<DesignerFieldDialogState>()
                .set_visible(false);
        });
        let mut dialogs = self.dialogs.borrow_mut();
        dialogs.dataset = None;
        dialogs.field = None;
        drop(dialogs);
        self.request_designer_focus();
    }

    /// 把数据集草稿字段同步到弹窗行模型。
    ///
    /// 形参 `session`：数据集会话。
    fn sync_dataset_dialog_rows(&self, session: &DatasetSession) {
        let mut rows =
            Vec::with_capacity(session.draft.fields.len() + session.draft.calc_fields.len());
        for (index, field) in session.draft.fields.iter().enumerate() {
            rows.push(DesignerDraftFieldRow {
                index: index as i32,
                calc: false,
                id: field.id.clone().unwrap_or_default().into(),
                name: field.name.clone().unwrap_or_default().into(),
            });
        }
        for (index, field) in session.draft.calc_fields.iter().enumerate() {
            rows.push(DesignerDraftFieldRow {
                index: index as i32,
                calc: true,
                id: field.id.clone().unwrap_or_default().into(),
                name: field.name.clone().unwrap_or_default().into(),
            });
        }
        self.with_window(|window| {
            window
                .global::<DesignerDatasetDialogState>()
                .set_rows(ModelRc::new(VecModel::from(rows)));
        });
    }

    /// 从弹窗读回名称/查询，避免字段动作丢失未提交输入。
    ///
    /// 形参 `session`：数据集会话。
    fn sync_dataset_draft_from_ui(&self, session: &mut DatasetSession) {
        let Some((name, query)) = self.with_window(|window| {
            let state = window.global::<DesignerDatasetDialogState>();
            (state.get_name().to_string(), state.get_query().to_string())
        }) else {
            return;
        };
        session.draft.name = name;
        session.draft.query = query;
    }

    /// 设置数据集弹窗错误文本。
    ///
    /// 形参 `text`：错误文本。
    fn set_dataset_error(&self, text: &str) {
        self.with_window(|window| {
            window
                .global::<DesignerDatasetDialogState>()
                .set_error_text(text.into());
        });
    }

    /// 数据集弹窗新增字段：打开字段弹窗（草稿目标）。
    ///
    /// 形参 `calc`：是否计算字段。
    fn dataset_add_field(&self, calc: bool) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            let Some(session) = dialogs.dataset.as_mut() else {
                return;
            };
            self.sync_dataset_draft_from_ui(session);
        }
        self.open_field_dialog_draft(calc, None);
    }

    /// 数据集弹窗编辑草稿字段。
    ///
    /// 形参 `index`：草稿字段下标；
    /// 形参 `calc`：是否计算字段。
    fn dataset_edit_field(&self, index: usize, calc: bool) {
        {
            let mut dialogs = self.dialogs.borrow_mut();
            let Some(session) = dialogs.dataset.as_mut() else {
                return;
            };
            self.sync_dataset_draft_from_ui(session);
        }
        self.open_field_dialog_draft(calc, Some(index));
    }

    /// 数据集弹窗删除草稿字段。
    ///
    /// 形参 `index`：草稿字段下标；
    /// 形参 `calc`：是否计算字段。
    fn dataset_delete_field(&self, index: usize, calc: bool) {
        let mut dialogs = self.dialogs.borrow_mut();
        let Some(session) = dialogs.dataset.as_mut() else {
            return;
        };
        self.sync_dataset_draft_from_ui(session);
        let list = if calc {
            &mut session.draft.calc_fields
        } else {
            &mut session.draft.fields
        };
        if index < list.len() {
            list.remove(index);
        }
        self.sync_dataset_dialog_rows(session);
    }

    /// 提交数据集表单：校验通过后新增/替换并关闭弹窗。
    fn dataset_submit(&self) {
        let (draft, source, target) = {
            let mut dialogs = self.dialogs.borrow_mut();
            let Some(session) = dialogs.dataset.as_mut() else {
                return;
            };
            self.sync_dataset_draft_from_ui(session);
            let errors = session.draft.validate();
            if !errors.is_empty() {
                let message = errors.join("；");
                drop(dialogs);
                self.set_dataset_error(&message);
                return;
            }
            (session.draft.clone(), session.source, session.target)
        };
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::apply_dataset_form(&mut ctx, source, target, &draft)
        };
        match result {
            Ok(changed) => {
                self.close_dataset_dialog();
                if changed {
                    self.after_document_change();
                } else {
                    self.sync_panels();
                }
            }
            Err(error) => self.set_dataset_error(&error.to_string()),
        }
    }

    // ==================== 对话框：字段 ====================

    /// 打开数据集草稿字段弹窗。
    ///
    /// 形参 `calc`：是否计算字段；
    /// 形参 `index`：既有草稿字段下标（`None` 为新增）。
    fn open_field_dialog_draft(&self, calc: bool, index: Option<usize>) {
        self.reset_text_focus();
        let (form, title) = {
            let dialogs = self.dialogs.borrow();
            let Some(session) = dialogs.dataset.as_ref() else {
                return;
            };
            let list = if calc {
                &session.draft.calc_fields
            } else {
                &session.draft.fields
            };
            let existing = index.and_then(|index| list.get(index));
            let form = existing
                .map(|field| FieldForm::from_field(calc, field))
                .unwrap_or_else(|| FieldForm::new(calc));
            let title = format!(
                "{}{}",
                if index.is_some() { "编辑" } else { "新增" },
                if calc { "计算字段" } else { "字段" }
            );
            (form, title)
        };
        let type_index = field_type_index(&form);
        self.dialogs.borrow_mut().field = Some(FieldSession {
            target: FieldTarget::Draft { calc, index },
            field_type: form.field_type.clone(),
            type_index,
        });
        self.write_field_dialog(&form, &title);
    }

    /// 打开文档数据集字段弹窗（数据面板「＋ 字段」直达）。
    ///
    /// 形参 `source`：数据源下标；
    /// 形参 `dataset`：数据集下标；
    /// 形参 `calc`：是否计算字段；
    /// 形参 `index`：既有字段下标（`None` 为新增）。
    fn open_field_dialog_document(
        &self,
        source: usize,
        dataset: usize,
        calc: bool,
        index: Option<usize>,
    ) {
        self.reset_text_focus();
        let existing = {
            let ctx = self.ctx.borrow();
            ctx.doc()
                .panel
                .datasource_list
                .as_deref()
                .and_then(|sources| sources.get(source))
                .and_then(|source| source.datasets.get(dataset))
                .and_then(|dataset| {
                    let list = if calc {
                        &dataset.calc_fields
                    } else {
                        &dataset.fields
                    };
                    index.and_then(|index| list.get(index)).cloned()
                })
        };
        if existing.is_none() && index.is_some() {
            return;
        }
        let form = existing
            .as_ref()
            .map(|field| FieldForm::from_field(calc, field))
            .unwrap_or_else(|| FieldForm::new(calc));
        let title = format!(
            "{}{}",
            if index.is_some() { "编辑" } else { "新增" },
            if calc { "计算字段" } else { "字段" }
        );
        let type_index = field_type_index(&form);
        self.dialogs.borrow_mut().field = Some(FieldSession {
            target: FieldTarget::Document {
                source,
                dataset,
                calc,
                index,
            },
            field_type: form.field_type.clone(),
            type_index,
        });
        self.write_field_dialog(&form, &title);
    }

    /// 由字段表单回填字段弹窗并显示。
    ///
    /// 形参 `form`：字段表单；
    /// 形参 `title`：弹窗标题。
    fn write_field_dialog(&self, form: &FieldForm, title: &str) {
        let type_index = field_type_index(form);
        self.with_window(|window| {
            let state = window.global::<DesignerFieldDialogState>();
            state.set_visible(true);
            state.set_title(title.into());
            state.set_calc(form.calc);
            state.set_field_id(form.id.clone().into());
            state.set_name(form.name.clone().into());
            state.set_type_index(type_index);
            state.set_format(form.format.clone().into());
            state.set_formula(form.formula.clone().into());
            state.set_error_text(String::new().into());
        });
    }

    /// 设置字段弹窗错误文本。
    ///
    /// 形参 `text`：错误文本。
    fn set_field_error(&self, text: &str) {
        self.with_window(|window| {
            window
                .global::<DesignerFieldDialogState>()
                .set_error_text(text.into());
        });
    }

    /// 由弹窗读出字段表单。
    ///
    /// 形参 `original_type`：打开时的字段类型原值（未知枚举未改选时原样回写）；
    /// 形参 `shown_index`：打开时的类型下拉显示下标。
    fn read_field_form(&self, original_type: Option<&str>, shown_index: i32) -> FieldForm {
        self.with_window(|window| {
            let state = window.global::<DesignerFieldDialogState>();
            let type_index = state.get_type_index().clamp(0, 4);
            FieldForm {
                calc: state.get_calc(),
                id: state.get_field_id().to_string(),
                name: state.get_name().to_string(),
                field_type: datasource::keep_or_select(
                    original_type,
                    shown_index,
                    type_index,
                    &datasource::FIELD_TYPES,
                ),
                format: state.get_format().to_string(),
                formula: state.get_formula().to_string(),
            }
        })
        .unwrap_or_else(|| FieldForm::new(false))
    }

    /// 提交字段表单：按目标写入数据集草稿或文档。
    fn field_submit(&self) {
        let Some(session) = self.dialogs.borrow_mut().field.take() else {
            return;
        };
        let form = self.read_field_form(session.field_type.as_deref(), session.type_index);
        let existing = match &session.target {
            FieldTarget::Draft { calc, index } => {
                let dialogs = self.dialogs.borrow();
                let Some(dataset) = dialogs.dataset.as_ref() else {
                    return;
                };
                panes::collect_field_ids(
                    &dataset.draft.fields,
                    &dataset.draft.calc_fields,
                    index.map(|index| (*calc, index)),
                )
            }
            FieldTarget::Document {
                source,
                dataset,
                calc,
                index,
            } => {
                let ctx = self.ctx.borrow();
                let Some(dataset) = ctx
                    .doc()
                    .panel
                    .datasource_list
                    .as_deref()
                    .and_then(|sources| sources.get(*source))
                    .and_then(|source| source.datasets.get(*dataset))
                else {
                    return;
                };
                panes::collect_field_ids(
                    &dataset.fields,
                    &dataset.calc_fields,
                    index.map(|index| (*calc, index)),
                )
            }
        };
        let errors = form.validate(Some(&existing));
        if !errors.is_empty() {
            self.dialogs.borrow_mut().field = Some(session);
            self.set_field_error(&errors.join("；"));
            return;
        }
        let field = form.to_field();
        match session.target {
            FieldTarget::Draft { calc, index } => {
                let mut dialogs = self.dialogs.borrow_mut();
                if let Some(dataset) = dialogs.dataset.as_mut() {
                    let list = if calc {
                        &mut dataset.draft.calc_fields
                    } else {
                        &mut dataset.draft.fields
                    };
                    panes::upsert_field(list, index, field);
                    self.sync_dataset_dialog_rows(dataset);
                }
                dialogs.field = None;
                drop(dialogs);
                self.close_field_dialog_visible();
            }
            FieldTarget::Document {
                source,
                dataset,
                calc,
                index,
            } => {
                self.close_field_dialog_visible();
                self.request_designer_focus();
                let result = {
                    let mut ctx = self.ctx.borrow_mut();
                    panes::apply_field_form(&mut ctx, source, dataset, index, calc, field)
                };
                match result {
                    Ok(true) => self.after_document_change(),
                    Ok(false) => self.sync_panels(),
                    Err(error) => self.toast_error(error),
                }
            }
        }
    }

    /// 仅隐藏字段弹窗控件（保留已清理的会话）。
    fn close_field_dialog_visible(&self) {
        self.with_window(|window| {
            window
                .global::<DesignerFieldDialogState>()
                .set_visible(false);
        });
    }

    // ==================== 对话框：查询参数 ====================

    /// 打开查询参数弹窗（源数据页仅新增入口）。
    fn open_query_param_dialog(&self) {
        self.reset_text_focus();
        let form = QueryParamForm::default();
        let type_index = form
            .param_type
            .as_deref()
            .and_then(|current| {
                datasource::QUERY_PARAM_TYPES
                    .iter()
                    .position(|candidate| *candidate == current)
            })
            .unwrap_or(0) as i32;
        self.with_window(|window| {
            let state = window.global::<DesignerQueryParamDialogState>();
            state.set_visible(true);
            state.set_title("新增查询参数".into());
            state.set_param_id(form.id.clone().into());
            state.set_name(form.name.clone().into());
            state.set_type_index(type_index);
            state.set_default_value(form.default_value.clone().into());
            state.set_error_text(String::new().into());
        });
        self.dialogs.borrow_mut().query_param = true;
    }

    /// 提交查询参数表单。
    fn query_param_submit(&self) {
        if !self.dialogs.borrow_mut().query_param {
            return;
        }
        let form = self
            .with_window(|window| {
                let state = window.global::<DesignerQueryParamDialogState>();
                let type_index = state.get_type_index().clamp(0, 5) as usize;
                QueryParamForm {
                    id: state.get_param_id().to_string(),
                    name: state.get_name().to_string(),
                    param_type: Some(datasource::QUERY_PARAM_TYPES[type_index].to_owned()),
                    default_value: state.get_default_value().to_string(),
                }
            })
            .unwrap_or_default();
        let existing: HashSet<String> = {
            let ctx = self.ctx.borrow();
            ctx.doc()
                .panel
                .query_param_list
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter_map(|param| param.id.clone())
                .collect()
        };
        let errors = form.validate(Some(&existing));
        if !errors.is_empty() {
            self.set_query_param_error(&errors.join("；"));
            return;
        }
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::apply_query_param_form(&mut ctx, None, &form)
        };
        match result {
            Ok(changed) => {
                self.dialogs.borrow_mut().query_param = false;
                self.close_query_param_dialog_visible();
                self.request_designer_focus();
                if changed {
                    self.after_document_change();
                } else {
                    self.sync_panels();
                }
            }
            Err(error) => self.set_query_param_error(&error.to_string()),
        }
    }

    /// 设置查询参数弹窗错误文本。
    ///
    /// 形参 `text`：错误文本。
    fn set_query_param_error(&self, text: &str) {
        self.with_window(|window| {
            window
                .global::<DesignerQueryParamDialogState>()
                .set_error_text(text.into());
        });
    }

    /// 关闭查询参数弹窗。
    fn close_query_param_dialog_visible(&self) {
        self.with_window(|window| {
            window
                .global::<DesignerQueryParamDialogState>()
                .set_visible(false);
        });
    }

    // ==================== 对话框：自定义变量 ====================

    /// 打开自定义变量弹窗。
    ///
    /// 形参 `target`：既有变量下标（`None` 为新增）。
    fn open_variable_dialog(&self, target: Option<usize>) {
        self.reset_text_focus();
        let form = {
            let ctx = self.ctx.borrow();
            target
                .and_then(|index| {
                    ctx.doc()
                        .panel
                        .model_parameter_list
                        .as_deref()
                        .and_then(|variables| variables.get(index))
                })
                .map(VariableForm::from_parameter)
                .unwrap_or_default()
        };
        let auto_add_index = form
            .auto_add
            .as_deref()
            .and_then(|current| {
                datasource::AUTO_ADD_VALUES
                    .iter()
                    .position(|candidate| *candidate == current)
            })
            .unwrap_or(1) as i32;
        let auto_reset_index = form
            .auto_reset
            .as_deref()
            .and_then(|current| {
                datasource::AUTO_RESET_VALUES
                    .iter()
                    .position(|candidate| *candidate == current)
            })
            .unwrap_or(3) as i32;
        let title = if target.is_some() {
            "编辑自定义变量"
        } else {
            "新增自定义变量"
        };
        self.with_window(|window| {
            let state = window.global::<DesignerVariableDialogState>();
            state.set_visible(true);
            state.set_title(title.into());
            state.set_variable_id(form.id.clone().into());
            state.set_name(form.name.clone().into());
            state.set_value(form.value.clone().into());
            state.set_pre_value(form.pre_value.clone().into());
            state.set_icon(form.icon.clone().into());
            state.set_parent_id(form.parent_id.clone().into());
            state.set_auto_add_index(auto_add_index);
            state.set_add_number(form.add_number.clone().into());
            state.set_auto_reset_index(auto_reset_index);
            state.set_reset_value(form.reset_value.clone().into());
            state.set_reset_date(form.reset_date.clone().into());
            state.set_time_format(form.time_format.clone().into());
            state.set_fx(form.fx.clone().into());
            state.set_layer(form.layer.clone().into());
            state.set_error_text(String::new().into());
        });
        self.dialogs.borrow_mut().variable = Some(VariableSession {
            target,
            auto_add: form.auto_add.clone(),
            auto_add_index,
            auto_reset: form.auto_reset.clone(),
            auto_reset_index,
        });
    }

    /// 提交自定义变量表单。
    fn variable_submit(&self) {
        let Some(session) = self.dialogs.borrow_mut().variable.take() else {
            return;
        };
        let target = session.target;
        let form = self
            .with_window(|window| {
                let state = window.global::<DesignerVariableDialogState>();
                let auto_add_index = state.get_auto_add_index().clamp(0, 1);
                let auto_reset_index = state.get_auto_reset_index().clamp(0, 3);
                VariableForm {
                    id: state.get_variable_id().to_string(),
                    name: state.get_name().to_string(),
                    value: state.get_value().to_string(),
                    pre_value: state.get_pre_value().to_string(),
                    icon: state.get_icon().to_string(),
                    parent_id: state.get_parent_id().to_string(),
                    // 未改选时保留未知枚举原值（源 ComboBox 原样回写）。
                    auto_add: datasource::keep_or_select(
                        session.auto_add.as_deref(),
                        session.auto_add_index,
                        auto_add_index,
                        &datasource::AUTO_ADD_VALUES,
                    ),
                    add_number: state.get_add_number().to_string(),
                    auto_reset: datasource::keep_or_select(
                        session.auto_reset.as_deref(),
                        session.auto_reset_index,
                        auto_reset_index,
                        &datasource::AUTO_RESET_VALUES,
                    ),
                    reset_value: state.get_reset_value().to_string(),
                    reset_date: state.get_reset_date().to_string(),
                    time_format: state.get_time_format().to_string(),
                    fx: state.get_fx().to_string(),
                    layer: state.get_layer().to_string(),
                }
            })
            .unwrap_or_default();
        let existing: HashSet<String> = {
            let ctx = self.ctx.borrow();
            ctx.doc()
                .panel
                .model_parameter_list
                .as_deref()
                .unwrap_or_default()
                .iter()
                .enumerate()
                .filter(|(index, _)| Some(*index) != target)
                .filter_map(|(_, variable)| variable.id.clone())
                .collect()
        };
        let errors = form.validate(Some(&existing));
        if !errors.is_empty() {
            self.dialogs.borrow_mut().variable = Some(session);
            self.set_variable_error(&errors.join("；"));
            return;
        }
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::apply_variable_form(&mut ctx, target, &form)
        };
        match result {
            Ok(changed) => {
                self.close_variable_dialog_visible();
                self.request_designer_focus();
                if changed {
                    self.after_document_change();
                } else {
                    self.sync_panels();
                }
            }
            Err(error) => {
                self.dialogs.borrow_mut().variable = Some(session);
                self.set_variable_error(&error.to_string());
            }
        }
    }

    /// 设置自定义变量弹窗错误文本。
    ///
    /// 形参 `text`：错误文本。
    fn set_variable_error(&self, text: &str) {
        self.with_window(|window| {
            window
                .global::<DesignerVariableDialogState>()
                .set_error_text(text.into());
        });
    }

    /// 关闭自定义变量弹窗。
    fn close_variable_dialog_visible(&self) {
        self.with_window(|window| {
            window
                .global::<DesignerVariableDialogState>()
                .set_visible(false);
        });
    }

    // ==================== 对话框：批量导入 ====================

    /// 打开批量导入变量弹窗。
    fn open_import_dialog(&self) {
        self.reset_text_focus();
        self.with_window(|window| {
            let state = window.global::<DesignerImportDialogState>();
            state.set_visible(true);
            state.set_title("批量导入变量".into());
            state.set_text(String::new().into());
            state.set_error_text(String::new().into());
        });
        self.dialogs.borrow_mut().import = true;
    }

    /// 提交批量导入：合法行一次入栈并按结果提示。
    fn import_submit(&self) {
        let Some(text) = self.with_window(|window| {
            window
                .global::<DesignerImportDialogState>()
                .get_text()
                .to_string()
        }) else {
            return;
        };
        if java_is_blank(&text) {
            return;
        }
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::import_variables_action(&mut ctx, &text)
        };
        match result {
            Ok(ImportResult { accepted, rejected }) => {
                let mut message = format!("导入 {} 个变量", accepted.len());
                if !rejected.is_empty() {
                    message.push_str(&format!("，拒绝 {} 行（非法或重名）", rejected.len()));
                }
                if let Some(host) = self.host.upgrade() {
                    host.toast(
                        if rejected.is_empty() {
                            ToastKind::Success
                        } else {
                            ToastKind::Warning
                        },
                        message,
                    );
                }
                self.close_import_dialog_visible();
                self.request_designer_focus();
                if accepted.is_empty() {
                    self.sync_panels();
                } else {
                    self.after_document_change();
                }
            }
            Err(error) => {
                self.with_window(|window| {
                    window
                        .global::<DesignerImportDialogState>()
                        .set_error_text(error.to_string().into());
                });
            }
        }
    }

    /// 关闭批量导入弹窗。
    fn close_import_dialog_visible(&self) {
        self.with_window(|window| {
            window
                .global::<DesignerImportDialogState>()
                .set_visible(false);
        });
        self.dialogs.borrow_mut().import = false;
    }

    /// 关闭查询参数弹窗并清空会话。
    fn close_query_param_dialog(&self) {
        self.close_query_param_dialog_visible();
        self.dialogs.borrow_mut().query_param = false;
        self.request_designer_focus();
    }

    /// 关闭自定义变量弹窗并清空会话。
    fn close_variable_dialog(&self) {
        self.close_variable_dialog_visible();
        self.dialogs.borrow_mut().variable = None;
        self.request_designer_focus();
    }

    /// 关闭批量导入弹窗并清空会话。
    fn close_import_dialog(&self) {
        self.close_import_dialog_visible();
        self.request_designer_focus();
    }

    /// 关闭字段弹窗（取消）：清空会话并隐藏控件；数据集弹窗仍在时由其归还触发按钮焦点。
    fn field_cancel(&self) {
        let dataset_open = self.dialogs.borrow().dataset.is_some();
        self.dialogs.borrow_mut().field = None;
        self.close_field_dialog_visible();
        if !dataset_open {
            self.request_designer_focus();
        }
    }

    /// 设计器级对话框令牌发号（连接测试超时使迟到结果失效）。
    fn next_dialog_token(&self) -> u64 {
        let token = self.dialog_token.get().wrapping_add(1);
        self.dialog_token.set(token);
        token
    }

    // ==================== 打印弹窗 ====================

    /// 打开设计器打印弹窗并立即触发首次预览。
    ///
    /// 打印服务未装配时不打开弹窗并提示；打印机名称与系统默认打印机同步读取一次
    /// （对齐源构造期填充下拉）。会话参数只写入渲染副本，VIEW 模式 `commit=false`
    /// 时打印确认不回写模板。
    ///
    /// 形参 `commit`：打印确认后是否回写打印属性（`false` 为 VIEW 只读会话打印）。
    pub fn open_print_dialog(&self, commit: bool) {
        if self.print.borrow().is_some() || !self.open.get() {
            return;
        }
        let Some(host) = self.host.upgrade() else {
            return;
        };
        if host.context.print_services.get().is_none() {
            host.toast(ToastKind::Error, "打印服务尚未就绪");
            return;
        }
        let lister = Arc::clone(&host.context.printer_lister);
        let printer_names = print_dialog::sort_printer_names(lister.list_printer_names());
        let default_printer = lister.default_printer_name();
        let doc = self.ctx.borrow().doc().clone();
        let model = PrintDialogModel::new(&doc, commit, printer_names, default_printer.as_deref());
        self.reset_text_focus();
        if !self.write_print_dialog(&model) {
            return;
        }
        let token = self.next_dialog_token();
        *self.print.borrow_mut() = Some(PrintDialogSession {
            token,
            preview_token: 0,
            model,
            debounce: PrintDebounce::new(),
            printing: false,
            wait_cancel: Arc::new(AtomicBool::new(false)),
        });
        self.start_print_timer();
        // 源 `show` 后以 runLater 立即应用一次会话参数并渲染；这里同步发起首次预览。
        self.apply_print_settings();
    }

    /// 把打印弹窗模型写入 Slint 全局并显示弹窗。
    ///
    /// 形参 `model`：打印弹窗模型。
    ///
    /// 返回窗口是否可用；窗口已释放时调用方应放弃打开。
    fn write_print_dialog(&self, model: &PrintDialogModel) -> bool {
        let printer_items: Vec<ComboItem> = model
            .printer_names
            .iter()
            .map(|name| ComboItem {
                value: name.as_str().into(),
                label: name.as_str().into(),
            })
            .collect();
        let inputs: Vec<PrintInputRow> = model
            .inputs
            .iter()
            .map(|input| PrintInputRow {
                label: input.id.as_str().into(),
                value: input.value.as_str().into(),
            })
            .collect();
        let draft = &model.draft;
        self.with_window(|window| {
            let state = window.global::<PrinterPrintDialogState>();
            state.set_visible(true);
            state.set_title(print_dialog::PRINT_DIALOG_TITLE.into());
            state.set_printer_items(ModelRc::new(VecModel::from(printer_items)));
            state.set_printer_index(
                model
                    .printer_index
                    .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX)),
            );
            state.set_copy_num(draft.copy_num.as_str().into());
            state.set_paper_width(draft.paper_width.as_str().into());
            state.set_paper_height(draft.paper_height.as_str().into());
            state.set_left_margin(draft.left_margin.as_str().into());
            state.set_right_margin(draft.right_margin.as_str().into());
            state.set_top_margin(draft.top_margin.as_str().into());
            state.set_bottom_margin(draft.bottom_margin.as_str().into());
            state.set_col_num(draft.col_num.as_str().into());
            state.set_row_num(draft.row_num.as_str().into());
            state.set_col_margin(draft.col_margin.as_str().into());
            state.set_row_margin(draft.row_margin.as_str().into());
            state.set_orientation_index(print_dialog::orientation_index(Some(
                draft.orientation.as_str(),
            )));
            state.set_inputs(ModelRc::new(VecModel::from(inputs)));
            state.set_preview_image(Image::default());
            // 首次预览在 `apply_print_settings` 真正发起时才显示进度：校验失败会保留
            // 上次合法预览并立即隐藏进度（源校验在渲染前，进度不转）。
            state.set_preview_progress(false);
            state.set_form_error("".into());
            state.set_preview_error("".into());
            state.set_print_busy(false);
        })
        .is_some()
    }

    /// 启动打印防抖轮询定时器（30ms 检查纯计时器状态）。
    fn start_print_timer(&self) {
        let Some(weak) = self.self_weak.get().cloned() else {
            return;
        };
        self.print_timer
            .start(TimerMode::Repeated, Duration::from_millis(30), move || {
                if let Some(controller) = weak.upgrade() {
                    controller.tick_print_debounce();
                }
            });
    }

    /// 防抖到期时应用会话参数并刷新预览；弹窗关闭后停止轮询。
    fn tick_print_debounce(&self) {
        let now = self.now_ms();
        let (open, due) = {
            let mut print = self.print.borrow_mut();
            match print.as_mut() {
                Some(session) => (true, session.debounce.take_due(now)),
                None => (false, false),
            }
        };
        if !open {
            self.print_timer.stop();
            return;
        }
        if due {
            self.apply_print_settings();
        }
    }

    /// 校验并把当前草稿写入渲染副本后发起后台预览。
    ///
    /// 校验失败只更新表单错误并保留上次合法预览（源防抖行为）；校验通过时清空错误、
    /// 写入会话打印属性并递增预览令牌，迟到结果按令牌丢弃。
    fn apply_print_settings(&self) {
        let (errors, snapshot) = {
            let mut print = self.print.borrow_mut();
            let Some(session) = print.as_mut() else {
                return;
            };
            match session.model.apply_attribute() {
                Ok(_) => {
                    session.preview_token = session.preview_token.wrapping_add(1);
                    (
                        None,
                        Some((
                            session.token,
                            session.preview_token,
                            session.model.panel.clone(),
                            session.model.inputs.clone(),
                        )),
                    )
                }
                Err(errors) => (Some(errors), None),
            }
        };
        let decision = print_dialog::preview_decision(
            errors.as_deref().unwrap_or_default(),
            snapshot.is_some(),
        );
        if decision == print_dialog::PreviewDecision::ShowErrors {
            let errors = errors.unwrap_or_default();
            self.set_print_form_error(&errors.join("；"));
            // 参数非法不渲染（源保留上次合法预览）：不得留下永不结束的预览进度。
            self.with_window(|window| {
                window
                    .global::<PrinterPrintDialogState>()
                    .set_preview_progress(false);
            });
            return;
        }
        let Some((token, preview_token, panel, inputs)) = snapshot else {
            return;
        };
        self.with_window(|window| {
            let state = window.global::<PrinterPrintDialogState>();
            state.set_form_error("".into());
            state.set_preview_error("".into());
            state.set_preview_progress(true);
        });
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let fonts = host
            .context
            .print_services
            .get()
            .map(|services| Arc::clone(&services.fonts));
        let fallback = Arc::clone(&self.fallback_fonts);
        let now = Local::now();
        let env = print_dialog::preview_env(now.naive_local(), now.offset().local_minus_utc());
        let Some(weak) = self.self_weak.get().cloned() else {
            return;
        };
        host.spawn_task(
            move || -> Result<PrintPreviewOutcome, AppError> {
                let _perf = perf::scope("designer.print_preview_job");
                let fonts =
                    match fonts {
                        Some(fonts) => fonts,
                        None => Arc::clone(fallback.get_or_init(|| {
                            Arc::new(FontRegistry::discover(&FontConfig::default()))
                        })),
                    };
                let datas =
                    match print_dialog::build_datas(&panel, &inputs, &DefaultDatasetFetcher::new())
                    {
                        Ok(datas) => datas,
                        Err(message) => return Ok(PrintPreviewOutcome::FetchFailed(message)),
                    };
                let context = PdfPrintContext::create_default();
                match render_preview_with_env(
                    &panel,
                    &datas,
                    &context,
                    &fonts,
                    true,
                    print_dialog::PREVIEW_DPI,
                    &env,
                ) {
                    Ok(image) => {
                        let (width, height) = image.dimensions();
                        let rgba = image.into_raw();
                        // 在后台线程完成 Vec→Slint 像素缓冲复制，界面线程只做展示转换。
                        Ok(PrintPreviewOutcome::Image(
                            SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, width, height),
                        ))
                    }
                    Err(error) => Ok(PrintPreviewOutcome::RenderFailed(error.to_string())),
                }
            },
            move |_controller, result| {
                if let Some(controller) = weak.upgrade() {
                    controller.finish_print_preview(token, preview_token, result);
                }
            },
        );
    }

    /// 预览任务完成：令牌仍为最新时写回图像或错误文案。
    ///
    /// 形参 `token`：弹窗会话令牌；
    /// 形参 `preview_token`：本次预览请求令牌；
    /// 形参 `result`：后台取数与渲染结果。
    fn finish_print_preview(
        &self,
        token: u64,
        preview_token: u64,
        result: Result<PrintPreviewOutcome, AppError>,
    ) {
        let active = self.print.borrow().as_ref().is_some_and(|session| {
            session.token == token && session.preview_token == preview_token
        });
        if !active {
            return;
        }
        self.with_window(|window| {
            let state = window.global::<PrinterPrintDialogState>();
            state.set_preview_progress(false);
            match result {
                Ok(PrintPreviewOutcome::Image(buffer)) => {
                    state.set_preview_image(Image::from_rgba8(buffer));
                    state.set_preview_error("".into());
                }
                Ok(PrintPreviewOutcome::FetchFailed(message)) => {
                    state.set_preview_error(format!("{PREVIEW_FAILED_PREFIX}{message}").into());
                }
                Ok(PrintPreviewOutcome::RenderFailed(detail)) => {
                    error!("打印预览渲染失败：{detail}");
                    state.set_preview_error(PREVIEW_RENDER_FAILED_MESSAGE.into());
                }
                Err(error) => {
                    error!("打印预览任务失败：{error}");
                    state.set_preview_error(PREVIEW_RENDER_FAILED_MESSAGE.into());
                }
            }
        });
    }

    /// 关闭打印弹窗并丢弃会话：停止防抖、使迟到预览/打印结果失效并归还设计器焦点。
    fn close_print_dialog(&self) {
        let was_open = self.print.borrow_mut().take().is_some();
        self.print_timer.stop();
        self.with_window(|window| {
            let state = window.global::<PrinterPrintDialogState>();
            state.set_visible(false);
            state.set_preview_progress(false);
            state.set_print_busy(false);
            state.set_preview_image(Image::default());
        });
        if was_open {
            self.reset_text_focus();
            self.request_designer_focus();
        }
    }

    /// 设置表单校验错误文本。
    ///
    /// 形参 `text`：错误文本（多组以「；」连接）。
    fn set_print_form_error(&self, text: &str) {
        self.with_window(|window| {
            window
                .global::<PrinterPrintDialogState>()
                .set_form_error(text.into());
        });
    }

    /// 打印设置字段变化：写入草稿并重启 300ms 防抖。
    ///
    /// 形参 `field`：字段编码（见 `print_dialog::SETTING_*`）；
    /// 形参 `text`：输入文本。
    fn print_dialog_setting_changed(&self, field: i32, text: &str) {
        let now = self.now_ms();
        let mut print = self.print.borrow_mut();
        let Some(session) = print.as_mut() else {
            return;
        };
        session.model.draft.set_field(field, text);
        session.debounce.restart(now);
    }

    /// 取值输入变化：写入会话并重启 300ms 防抖。
    ///
    /// 形参 `index`：取值行下标；
    /// 形参 `text`：输入文本。
    fn print_dialog_input_changed(&self, index: usize, text: &str) {
        let now = self.now_ms();
        let mut print = self.print.borrow_mut();
        let Some(session) = print.as_mut() else {
            return;
        };
        session.model.set_input_value(index, text);
        session.debounce.restart(now);
    }

    /// 打印方向变化：写入引擎词表值（旧 `portrait` 重选「横向」归一为 `landscape`）。
    ///
    /// 形参 `index`：下拉下标（0 纵向、1 横向）。
    fn print_dialog_orientation_changed(&self, index: i32) {
        let now = self.now_ms();
        let mut print = self.print.borrow_mut();
        let Some(session) = print.as_mut() else {
            return;
        };
        if print_dialog::select_orientation(&mut session.model.draft, index) {
            session.debounce.restart(now);
        }
    }

    /// 打印机下拉变化：仅更新会话选择（不改预览）。
    ///
    /// 形参 `index`：打印机下标。
    fn print_dialog_printer_changed(&self, index: i32) {
        if let Some(session) = self.print.borrow_mut().as_mut() {
            session.model.set_printer_index(index);
        }
    }

    /// 「打印」动作：校验打印机与参数 → 后台取数 → 回写打印属性 → 直调队列提交。
    fn print_dialog_confirm(&self) {
        let prepared = {
            let mut print = self.print.borrow_mut();
            let Some(session) = print.as_mut() else {
                return;
            };
            if session.printing {
                return;
            }
            let Some(printer) = session.model.selected_printer().map(str::to_owned) else {
                return self.set_print_form_error(print_dialog::NO_PRINTER_MESSAGE);
            };
            let errors = session.model.validate();
            if !errors.is_empty() {
                return self.set_print_form_error(&errors.join("；"));
            }
            let attribute = match session.model.apply_attribute() {
                Ok(attribute) => attribute,
                Err(errors) => return self.set_print_form_error(&errors.join("；")),
            };
            session.debounce.cancel();
            session.printing = true;
            PrintSubmission {
                token: session.token,
                printer,
                attribute,
                commit: session.model.commit,
                panel: session.model.panel.clone(),
                inputs: session.model.inputs.clone(),
            }
        };
        self.with_window(|window| {
            let state = window.global::<PrinterPrintDialogState>();
            state.set_form_error("".into());
            state.set_print_busy(true);
        });
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let fetch_submission = PrintSubmission {
            token: prepared.token,
            printer: prepared.printer.clone(),
            attribute: prepared.attribute.clone(),
            commit: prepared.commit,
            panel: prepared.panel.clone(),
            inputs: prepared.inputs.clone(),
        };
        let Some(weak) = self.self_weak.get().cloned() else {
            return;
        };
        host.spawn_task(
            move || {
                let datas = print_dialog::build_datas(
                    &fetch_submission.panel,
                    &fetch_submission.inputs,
                    &DefaultDatasetFetcher::new(),
                );
                Ok(datas)
            },
            move |_controller, result| {
                if let Some(controller) = weak.upgrade() {
                    controller.finish_print_fetch(prepared, result);
                }
            },
        );
    }

    /// 取数完成：失败回填预览内联错误；成功回写属性并后台提交打印队列。
    ///
    /// 形参 `submission`：确认时刻的打印快照；
    /// 形参 `result`：后台取数结果（内层为取数错误文案）。
    fn finish_print_fetch(
        &self,
        submission: PrintSubmission,
        result: Result<Result<Vec<PrintData>, String>, AppError>,
    ) {
        let active = self
            .print
            .borrow()
            .as_ref()
            .is_some_and(|session| session.token == submission.token && session.printing);
        if !active {
            return;
        }
        let datas = match result {
            Err(error) => {
                error!("打印取数任务失败：{error}");
                self.finish_print_submit(submission.token, Err(error));
                return;
            }
            Ok(Err(message)) => {
                self.with_window(|window| {
                    window
                        .global::<PrinterPrintDialogState>()
                        .set_preview_error(format!("{PREVIEW_FAILED_PREFIX}{message}").into());
                });
                self.reset_print_busy(submission.token);
                return;
            }
            Ok(Ok(datas)) => datas,
        };
        // 源取数成功后清掉上一次预览取数失败的残留提示，避免提交期间误导用户。
        self.with_window(|window| {
            window
                .global::<PrinterPrintDialogState>()
                .set_preview_error("".into());
        });
        if submission.commit {
            let attribute = submission.attribute.clone();
            let result = {
                let mut ctx = self.ctx.borrow_mut();
                ctx.run_data_edit(move |doc, _| {
                    doc.panel.print_attribute = Some(attribute);
                    Ok(())
                })
            };
            match result {
                Ok(changed) => {
                    if changed {
                        self.after_document_change();
                    }
                }
                Err(error) => {
                    error!("打印属性回写失败：{error}");
                    self.finish_print_submit(submission.token, Err(error));
                    return;
                }
            }
        }
        if let Some(session) = self.print.borrow_mut().as_mut() {
            session.model.panel.print_attribute = Some(submission.attribute.clone());
        }
        let token = submission.token;
        // 模板序列化由界面线程完成（与源 JavaFX 线程序列化同口径），仅提交与等待在后台。
        let request = match print_dialog::print_request_from_panel(
            &submission.panel,
            submission.attribute,
            &submission.printer,
            datas,
        ) {
            Ok(request) => request,
            Err(error) => {
                error!("打印模板序列化失败：{error}");
                self.finish_print_submit(
                    token,
                    Err(AppError::Internal("打印模板序列化失败".to_owned())),
                );
                return;
            }
        };
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let Some(services) = host.context.print_services.get().map(Arc::clone) else {
            self.finish_print_submit(
                token,
                Err(AppError::Internal("打印服务尚未就绪".to_owned())),
            );
            return;
        };
        let Some(wait_cancel) = self
            .print
            .borrow()
            .as_ref()
            .map(|session| Arc::clone(&session.wait_cancel))
        else {
            return;
        };
        let Some(weak) = self.self_weak.get().cloned() else {
            return;
        };
        host.spawn_task(
            move || {
                let handle =
                    print_dialog::submit_direct(&services.queue, &services.tasks, &request)
                        .map_err(map_print_error)?;
                // 后台无总体超时地等待打印终态（源 `PrintDialog` 在 future 完成后提示成功/失败）；
                // 弹窗关闭后放弃等待，已入队任务继续执行。
                handle
                    .wait_result_until_cancelled(Duration::from_millis(100), || {
                        wait_cancel.load(Ordering::Relaxed)
                    })
                    .map_err(map_print_error)
            },
            move |_controller, result| {
                if let Some(controller) = weak.upgrade() {
                    controller.finish_print_submit(token, result);
                }
            },
        );
    }

    /// 解除打印在途状态并恢复按钮（仅会话令牌仍匹配时生效）。
    ///
    /// 形参 `token`：发起打印时的会话令牌。
    fn reset_print_busy(&self, token: u64) {
        let matched = {
            let mut print = self.print.borrow_mut();
            match print.as_mut() {
                Some(session) if session.token == token => {
                    session.printing = false;
                    true
                }
                _ => false,
            }
        };
        if matched {
            self.with_window(|window| {
                window
                    .global::<PrinterPrintDialogState>()
                    .set_print_busy(false);
            });
        }
    }

    /// 打印任务终态：成功提示并关闭；失败提示且保留弹窗供重试。
    ///
    /// 形参 `token`：发起打印时的会话令牌；
    /// 形参 `result`：队列等待结果（`None` 表示弹窗关闭后放弃等待）。
    fn finish_print_submit(&self, token: u64, result: Result<Option<PrintTaskResult>, AppError>) {
        let active = self
            .print
            .borrow()
            .as_ref()
            .is_some_and(|session| session.token == token && session.printing);
        if !active {
            return;
        }
        let failed = match &result {
            Err(error) => {
                error!("打印任务失败：{error}");
                true
            }
            // 弹窗关闭后放弃等待：不再提示或恢复按钮，任务继续在队列执行。
            Ok(None) => return,
            Ok(Some(task)) if task.status == PrintTaskStatus::Fail => {
                error!(
                    task_id = task.task_id.as_deref().unwrap_or_default(),
                    result_msg = task.result_msg.as_deref().unwrap_or_default(),
                    "打印任务失败"
                );
                true
            }
            Ok(Some(_)) => false,
        };
        self.reset_print_busy(token);
        let Some(host) = self.host.upgrade() else {
            return;
        };
        if failed {
            host.toast(ToastKind::Error, PRINT_FAILED_MESSAGE);
            return;
        }
        host.toast(ToastKind::Success, PRINT_SUBMITTED_MESSAGE);
        self.close_print_dialog();
    }

    /// 打印弹窗取消/关闭。
    fn print_dialog_cancel(&self) {
        self.close_print_dialog();
    }

    /// 图层面板纸张头折叠/展开。
    fn layer_toggle_collapsed(&self) {
        self.layer_collapsed.set(!self.layer_collapsed.get());
        self.sync_layer_pane();
    }

    /// 图层眼睛切换 needPrint（一次切换 = 一个撤销项）。
    ///
    /// 形参 `index`：组件下标。
    fn layer_eye_toggled(&self, index: i32) {
        if !self.editable() || index < 0 {
            return;
        }
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::toggle_print(&mut ctx, index as usize)
        };
        match result {
            Ok(true) => self.after_document_change(),
            Ok(false) => self.sync_panels(),
            Err(error) => self.toast_error(error),
        }
    }

    /// 图层行内改名提交（空标题由 Rust 回退类型名）。
    ///
    /// 形参 `index`：组件下标；
    /// 形参 `text`：新标题。
    fn layer_renamed(&self, index: i32, text: &str) {
        if !self.editable() || index < 0 {
            return;
        }
        self.reset_text_focus();
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::rename_item(&mut ctx, index as usize, text)
        };
        match result {
            Ok(true) => self.after_document_change(),
            // 同名/空名未变化时也重建行，恢复编辑器显示（回退类型名由模型同步）。
            Ok(false) => {
                self.sync_layer_pane();
                self.sync_property_pane();
            }
            Err(error) => self.toast_error(error),
        }
    }

    /// 图层拖拽重排落位（一次拖拽 = 一个撤销项）。
    ///
    /// 形参 `source`：源倒序位次；
    /// 形参 `target`：目标倒序位次；
    /// 形参 `below`：是否落在目标行下沿。
    fn layer_reordered(&self, source: i32, target: i32, below: bool) {
        if !self.editable() || source < 0 || target < 0 {
            return;
        }
        let result = {
            let mut ctx = self.ctx.borrow_mut();
            panes::reorder_components(&mut ctx, source as usize, target as usize, below)
        };
        match result {
            Ok(true) => self.after_document_change(),
            Ok(false) => {
                self.sync_layer_pane();
                self.sync_overlay_ui();
            }
            Err(error) => self.toast_error(error),
        }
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
        let mut selection_changed = false;
        for effect in effects {
            match effect {
                CanvasEffect::Redraw | CanvasEffect::Guides(_) => need_overlay = true,
                CanvasEffect::SelectionChanged => {
                    need_overlay = true;
                    need_layers = true;
                    need_status = true;
                    selection_changed = true;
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
        if selection_changed {
            self.reset_text_focus();
        }
        if need_layout {
            self.sync_layout_ui();
        }
        if need_overlay {
            self.sync_overlay_ui();
        }
        if need_layers {
            self.sync_toolbar();
            self.sync_layers_ui();
            self.sync_property_pane();
            self.sync_data_pane();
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
        self.sync_status(global);
        global.set_editable(self.editable());
        self.sync_panels();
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
        self.sync_layer_pane();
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

    /// 叠层同步实现：选中框、8 柄、框选、吸附参考线与内容叠层。
    ///
    /// 形参 `global`：设计器 Slint 全局。
    fn sync_overlay(&self, global: &DesignerPaneState) {
        let (scene, annotations, paper_selected) = {
            let ctx = self.ctx.borrow();
            let interaction = self.interaction.borrow();
            (
                view::overlay_scene(ctx.doc(), ctx.selection(), &interaction, &self.layout.get()),
                view::canvas_annotations(ctx.doc(), &interaction, &self.layout.get()),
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
        // 位图无法呈现的内容：报表类占位框与变量原文（源画布始终可见）。
        global.set_placeholders(ModelRc::new(VecModel::from(
            annotations
                .placeholders
                .iter()
                .map(|placeholder| DesignerPlaceholder {
                    x: placeholder.x,
                    y: placeholder.y,
                    width: placeholder.width,
                    height: placeholder.height,
                    type_name: placeholder.type_name.clone().into(),
                    title: placeholder.title.clone().into(),
                })
                .collect::<Vec<_>>(),
        )));
        global.set_ghost_texts(ModelRc::new(VecModel::from(
            annotations
                .ghosts
                .iter()
                .map(|ghost| {
                    let [r, g, b, a] = ghost.color;
                    DesignerGhostText {
                        x: ghost.x,
                        y: ghost.y,
                        width: ghost.width,
                        height: ghost.height,
                        text: ghost.text.clone().into(),
                        font_family: ghost.font_family.clone().into(),
                        font_size: ghost.font_size,
                        color: Color::from_argb_u8(a, r, g, b),
                        bold: ghost.bold,
                        italic: ghost.italic,
                        underline: ghost.underline,
                        h_align: ghost.h_align,
                        v_align: ghost.v_align,
                        code: ghost.code,
                    }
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
        let cursor_kind = self.cursor_kind(screen);
        self.with_global(|global| {
            global.set_position_text(self.position_text(screen).into());
            global.set_cursor_kind(cursor_kind);
        });
    }

    /// 返回当前指针位置应显示的缩放光标类别。
    ///
    /// 形参 `screen`：视口坐标（逻辑像素）；`None` 复位为默认光标。
    fn cursor_kind(&self, screen: Option<(f32, f32)>) -> i32 {
        let Some((x, y)) = screen else {
            return 0;
        };
        if !self.editable() {
            return 0;
        }
        let layout = self.layout.get();
        let (workspace_x, workspace_y) = layout.screen_to_workspace(x, y);
        let target = {
            let ctx = self.ctx.borrow();
            pick_target(ctx.doc(), ctx.selection(), workspace_x, workspace_y)
        };
        match target {
            CanvasTarget::ModelHandle(handle) => match handle {
                Handle::E | Handle::W => 1,
                Handle::N | Handle::S => 2,
                Handle::NE | Handle::SW => 3,
                Handle::NW | Handle::SE => 4,
            },
            CanvasTarget::PaperResize => 4,
            _ => 0,
        }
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
                let _perf = perf::scope("designer.canvas_render_job");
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
        global.on_text_focus_changed(move |focused| {
            if let Some(controller) = weak.upgrade() {
                controller.note_text_focus(focused);
            }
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

/// 绑定图层面板、属性面板、数据面板、fx 浮层与数据对话框的全局回调。
///
/// 各面板只回发动作参数；校验、撤销事务与模型改动由控制器执行。
///
/// 形参 `window`：应用窗口（提供全部设计器全局）；
/// 形参 `weak`：控制器弱引用。
fn bind_pane_globals(window: &AppWindow, weak: Weak<DesignerController>) {
    let layer = window.global::<DesignerLayerState>();
    {
        let weak = weak.clone();
        layer.on_toggle_collapsed(move || {
            if let Some(controller) = weak.upgrade() {
                controller.layer_toggle_collapsed();
            }
        });
    }
    {
        let weak = weak.clone();
        layer.on_layer_selected(move |index| {
            if let Some(controller) = weak.upgrade() {
                controller.layer_selected(index);
            }
        });
    }
    {
        let weak = weak.clone();
        layer.on_layer_eye_toggled(move |index| {
            if let Some(controller) = weak.upgrade() {
                controller.layer_eye_toggled(index);
            }
        });
    }
    {
        let weak = weak.clone();
        layer.on_layer_renamed(move |index, text| {
            if let Some(controller) = weak.upgrade() {
                controller.layer_renamed(index, text.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        layer.on_layer_reordered(move |source, target, below| {
            if let Some(controller) = weak.upgrade() {
                controller.layer_reordered(source, target, below);
            }
        });
    }

    let property = window.global::<DesignerPropertyState>();
    {
        let weak = weak.clone();
        property.on_toggle_group(move |title| {
            if let Some(controller) = weak.upgrade() {
                controller.property_toggle_group(title.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        property.on_mode_changed(move |mode| {
            if let Some(controller) = weak.upgrade() {
                controller.property_mode_changed(mode);
            }
        });
    }
    {
        let weak = weak.clone();
        property.on_search_edited(move |keyword| {
            if let Some(controller) = weak.upgrade() {
                controller.property_search_edited(keyword.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        property.on_search_changed(move |keyword| {
            if let Some(controller) = weak.upgrade() {
                controller.property_search_changed(keyword.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        property.on_commit_text(move |key, text| {
            if let Some(controller) = weak.upgrade() {
                controller.property_commit_text(key.as_str(), text.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        property.on_commit_bool(move |key, checked| {
            if let Some(controller) = weak.upgrade() {
                controller.property_commit_bool(key.as_str(), checked);
            }
        });
    }
    {
        let weak = weak.clone();
        property.on_commit_combo(move |key, value| {
            if let Some(controller) = weak.upgrade() {
                controller.property_commit_combo(key.as_str(), value.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        property.on_open_fx(move |key, caret| {
            if let Some(controller) = weak.upgrade() {
                controller.open_fx(key.as_str(), caret);
            }
        });
    }
    {
        let weak = weak.clone();
        property.on_pick_image(move |key| {
            if let Some(controller) = weak.upgrade() {
                controller.property_pick_image(key.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        property.on_run_action(move |key| {
            if let Some(controller) = weak.upgrade() {
                controller.property_run_action(key.as_str());
            }
        });
    }

    let data_state = window.global::<DesignerDataState>();
    {
        let weak = weak.clone();
        data_state.on_toggle_group(move |index| {
            if let Some(controller) = weak.upgrade() {
                controller.data_group_toggled(index);
            }
        });
    }
    {
        let weak = weak.clone();
        data_state.on_row_action(move |kind, source, dataset, index, action| {
            if let Some(controller) = weak.upgrade() {
                controller.data_row_action(kind, source, dataset, index, action);
            }
        });
    }
    {
        let weak = weak.clone();
        data_state.on_row_activated(move |kind, source, dataset, index, calc| {
            if let Some(controller) = weak.upgrade() {
                controller.data_row_activated(kind, source, dataset, index, calc);
            }
        });
    }
    {
        let weak = weak.clone();
        data_state.on_add_field(move |source, dataset, calc| {
            if let Some(controller) = weak.upgrade() {
                controller.data_add_field(source, dataset, calc);
            }
        });
    }

    let fx = window.global::<DesignerFxState>();
    {
        let weak = weak.clone();
        fx.on_search_changed(move |keyword| {
            if let Some(controller) = weak.upgrade() {
                controller.fx_search_changed(keyword.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        fx.on_picked(move |id| {
            if let Some(controller) = weak.upgrade() {
                controller.fx_picked(id.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        fx.on_closed(move || {
            if let Some(controller) = weak.upgrade() {
                controller.close_fx();
                *controller.fx_target.borrow_mut() = None;
                controller.reset_text_focus();
            }
        });
    }

    let source = window.global::<DesignerSourceDialogState>();
    {
        let weak = weak.clone();
        source.on_browse_excel(move || {
            if let Some(controller) = weak.upgrade() {
                controller.browse_excel();
            }
        });
    }
    {
        let weak = weak.clone();
        source.on_test_connection(move || {
            if let Some(controller) = weak.upgrade() {
                controller.source_test_connection();
            }
        });
    }
    {
        let weak = weak.clone();
        source.on_submit(move || {
            if let Some(controller) = weak.upgrade() {
                controller.source_submit();
            }
        });
    }
    {
        let weak = weak.clone();
        source.on_cancel(move || {
            if let Some(controller) = weak.upgrade() {
                controller.close_source_dialog();
            }
        });
    }

    let dataset = window.global::<DesignerDatasetDialogState>();
    {
        let weak = weak.clone();
        dataset.on_add_field(move |calc| {
            if let Some(controller) = weak.upgrade() {
                controller.dataset_add_field(calc);
            }
        });
    }
    {
        let weak = weak.clone();
        dataset.on_edit_field(move |index, calc| {
            if let Some(controller) = weak.upgrade() {
                controller.dataset_edit_field(index.max(0) as usize, calc);
            }
        });
    }
    {
        let weak = weak.clone();
        dataset.on_delete_field(move |index, calc| {
            if let Some(controller) = weak.upgrade() {
                controller.dataset_delete_field(index.max(0) as usize, calc);
            }
        });
    }
    {
        let weak = weak.clone();
        dataset.on_submit(move || {
            if let Some(controller) = weak.upgrade() {
                controller.dataset_submit();
            }
        });
    }
    {
        let weak = weak.clone();
        dataset.on_cancel(move || {
            if let Some(controller) = weak.upgrade() {
                controller.close_dataset_dialog();
            }
        });
    }

    let field = window.global::<DesignerFieldDialogState>();
    {
        let weak = weak.clone();
        field.on_submit(move || {
            if let Some(controller) = weak.upgrade() {
                controller.field_submit();
            }
        });
    }
    {
        let weak = weak.clone();
        field.on_cancel(move || {
            if let Some(controller) = weak.upgrade() {
                controller.field_cancel();
            }
        });
    }

    let query = window.global::<DesignerQueryParamDialogState>();
    {
        let weak = weak.clone();
        query.on_submit(move || {
            if let Some(controller) = weak.upgrade() {
                controller.query_param_submit();
            }
        });
    }
    {
        let weak = weak.clone();
        query.on_cancel(move || {
            if let Some(controller) = weak.upgrade() {
                controller.close_query_param_dialog();
            }
        });
    }

    let variable = window.global::<DesignerVariableDialogState>();
    {
        let weak = weak.clone();
        variable.on_submit(move || {
            if let Some(controller) = weak.upgrade() {
                controller.variable_submit();
            }
        });
    }
    {
        let weak = weak.clone();
        variable.on_cancel(move || {
            if let Some(controller) = weak.upgrade() {
                controller.close_variable_dialog();
            }
        });
    }

    let import = window.global::<DesignerImportDialogState>();
    {
        let weak = weak.clone();
        import.on_submit(move || {
            if let Some(controller) = weak.upgrade() {
                controller.import_submit();
            }
        });
    }
    {
        let weak = weak.clone();
        import.on_cancel(move || {
            if let Some(controller) = weak.upgrade() {
                controller.close_import_dialog();
            }
        });
    }

    let print = window.global::<PrinterPrintDialogState>();
    {
        let weak = weak.clone();
        print.on_printer_changed(move |index| {
            if let Some(controller) = weak.upgrade() {
                controller.print_dialog_printer_changed(index);
            }
        });
    }
    {
        let weak = weak.clone();
        print.on_setting_changed(move |field, text| {
            if let Some(controller) = weak.upgrade() {
                controller.print_dialog_setting_changed(field, text.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        print.on_orientation_changed(move |index| {
            if let Some(controller) = weak.upgrade() {
                controller.print_dialog_orientation_changed(index);
            }
        });
    }
    {
        let weak = weak.clone();
        print.on_input_changed(move |index, text| {
            if let Some(controller) = weak.upgrade() {
                controller.print_dialog_input_changed(index.max(0) as usize, text.as_str());
            }
        });
    }
    {
        let weak = weak.clone();
        print.on_confirm(move || {
            if let Some(controller) = weak.upgrade() {
                controller.print_dialog_confirm();
            }
        });
    }
    {
        let weak = weak.clone();
        print.on_cancel(move || {
            if let Some(controller) = weak.upgrade() {
                controller.print_dialog_cancel();
            }
        });
    }

    let toolbar_global = window.global::<DesignerToolbarState>();
    {
        let weak = weak.clone();
        toolbar_global.on_undo(move || {
            if let Some(controller) = weak.upgrade() {
                controller.toolbar_history(false);
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_redo(move || {
            if let Some(controller) = weak.upgrade() {
                controller.toolbar_history(true);
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_copy(move || {
            if let Some(controller) = weak.upgrade() {
                controller.toolbar_edit(0);
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_paste(move || {
            if let Some(controller) = weak.upgrade() {
                controller.toolbar_edit(1);
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_delete_selection(move || {
            if let Some(controller) = weak.upgrade() {
                controller.toolbar_edit(2);
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_align(move |code| {
            if let Some(controller) = weak.upgrade() {
                controller.toolbar_align(code);
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_z_order(move |code| {
            if let Some(controller) = weak.upgrade() {
                controller.toolbar_z_order(code);
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_text_toggle(move |code, value| {
            if let Some(controller) = weak.upgrade()
                && let Some(toggle) = toolbar::TextToggle::from_code(code)
            {
                controller.toolbar_text_change(toolbar::TextStyleChange::Toggle(toggle, value));
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_font_family_changed(move |value| {
            if let Some(controller) = weak.upgrade() {
                controller
                    .toolbar_text_change(toolbar::TextStyleChange::FontFamily(value.to_string()));
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_font_size_changed(move |value| {
            if let Some(controller) = weak.upgrade()
                && let Ok(size) = value.trim().parse::<i32>()
            {
                controller.toolbar_text_change(toolbar::TextStyleChange::FontSize(size));
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_font_color_changed(move |value| {
            if let Some(controller) = weak.upgrade() {
                match toolbar::normalize_color_input(value.as_str()) {
                    Ok(color) => {
                        controller.toolbar_text_change(toolbar::TextStyleChange::Color(color));
                    }
                    Err(error) => {
                        controller.toast_error(error);
                        // 回填模型原值，避免输入框保留非法文本。
                        controller.sync_toolbar();
                    }
                }
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_text_align_changed(move |code| {
            if let Some(controller) = weak.upgrade()
                && let Some(align) = toolbar::text_align(code)
            {
                controller.toolbar_text_change(toolbar::TextStyleChange::Align(align));
            }
        });
    }
    {
        let weak = weak.clone();
        toolbar_global.on_text_valign_changed(move |code| {
            if let Some(controller) = weak.upgrade()
                && let Some(align) = toolbar::text_v_align(code)
            {
                controller.toolbar_text_change(toolbar::TextStyleChange::VAlign(align));
            }
        });
    }
}

/// 同步 Slint 列表模型：结构未变时原位更新行数据，否则替换模型。
///
/// 形参 `state`：持有模型的 Slint 全局；
/// 形参 `cache`：模型缓存；
/// 形参 `data`：新行数据；
/// 形参 `replace`：以新模型写回全局；
/// 形参 `same_key`：判断新旧行是否为同一逻辑行（保持组件实例）。
fn sync_model_cache<T, G>(
    state: &G,
    cache: &RefCell<Option<Rc<VecModel<T>>>>,
    data: Vec<T>,
    replace: impl FnOnce(&G, ModelRc<T>),
    same_key: impl Fn(&T, &T) -> bool,
) where
    T: Clone + PartialEq + 'static,
{
    let mut cache = cache.borrow_mut();
    let reusable = cache.as_ref().is_some_and(|model| {
        model.row_count() == data.len()
            && model
                .iter()
                .zip(data.iter())
                .all(|(old, next)| same_key(&old, next))
    });
    if reusable {
        if let Some(model) = cache.as_ref() {
            for (index, row) in data.into_iter().enumerate() {
                model.set_row_data(index, row);
            }
        }
    } else {
        let model = Rc::new(VecModel::from(data));
        replace(state, ModelRc::new(model.clone()));
        *cache = Some(model);
    }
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
                icon: entry.icon.into(),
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

/// 复位全部设计器全局状态（会话结束/登出）。
///
/// 画布位图、叠层几何、面板行模型（含属性图片 base64）、fx 浮层与工具栏均回到初始值，
/// 避免重新登录时短暂显示上一会话的模板内容；设计器控制器持有的上下文随页面缓存清空。
///
/// 形参 `window`：主窗口实例（提供全部设计器全局）。
pub fn reset_page_globals(window: &AppWindow) {
    let pane = window.global::<DesignerPaneState>();
    pane.set_tools(ModelRc::new(VecModel::from(Vec::<DesignerToolItem>::new())));
    pane.set_left_tab(0);
    pane.set_right_tab(0);
    pane.set_editable(true);
    pane.set_text_input_focused(false);
    pane.set_focus_request(0);
    pane.set_canvas_image(Image::default());
    pane.set_paper_fill(Color::from_argb_u8(255, 255, 255, 255));
    pane.set_paper_x(0.0);
    pane.set_paper_y(0.0);
    pane.set_paper_width(0.0);
    pane.set_paper_height(0.0);
    pane.set_paper_selected(false);
    pane.set_paper_handle_visible(false);
    pane.set_frames(ModelRc::new(VecModel::from(Vec::<DesignerFrame>::new())));
    pane.set_handles(ModelRc::new(VecModel::from(Vec::<DesignerHandle>::new())));
    pane.set_guide_lines(ModelRc::new(VecModel::from(Vec::<DesignerLine>::new())));
    pane.set_placeholders(ModelRc::new(VecModel::from(
        Vec::<DesignerPlaceholder>::new(),
    )));
    pane.set_ghost_texts(ModelRc::new(
        VecModel::from(Vec::<DesignerGhostText>::new()),
    ));
    pane.set_cursor_lines(ModelRc::new(VecModel::from(Vec::<DesignerLine>::new())));
    pane.set_marquee_visible(false);
    pane.set_grid_x_lines(ModelRc::new(VecModel::from(Vec::<f32>::new())));
    pane.set_grid_y_lines(ModelRc::new(VecModel::from(Vec::<f32>::new())));
    pane.set_top_ticks(ModelRc::new(VecModel::from(Vec::<DesignerTick>::new())));
    pane.set_bottom_ticks(ModelRc::new(VecModel::from(Vec::<DesignerTick>::new())));
    pane.set_left_ticks(ModelRc::new(VecModel::from(Vec::<DesignerTick>::new())));
    pane.set_right_ticks(ModelRc::new(VecModel::from(Vec::<DesignerTick>::new())));
    pane.set_zoom_text("100%".into());
    pane.set_position_text("--, --".into());
    pane.set_selection_text("未选中".into());

    let layer = window.global::<DesignerLayerState>();
    layer.set_paper_title("".into());
    layer.set_collapsed(false);
    layer.set_items(ModelRc::new(
        VecModel::from(Vec::<DesignerLayerItem>::new()),
    ));

    let property = window.global::<DesignerPropertyState>();
    property.set_view_mode(false);
    property.set_search("".into());
    property.set_mode(0);
    property.set_groups(ModelRc::new(VecModel::from(
        Vec::<DesignerPropertyGroup>::new(),
    )));
    property.set_rows(ModelRc::new(VecModel::from(
        Vec::<DesignerPropertyRow>::new(),
    )));
    property.set_options(ModelRc::new(VecModel::from(
        Vec::<DesignerPropertyOption>::new(),
    )));

    let data_state = window.global::<DesignerDataState>();
    data_state.set_view_mode(false);
    data_state.set_groups(ModelRc::new(VecModel::from(
        Vec::<DesignerDataGroupRow>::new(),
    )));
    data_state.set_rows(ModelRc::new(VecModel::from(Vec::<DesignerDataRow>::new())));

    let fx = window.global::<DesignerFxState>();
    fx.set_visible(false);
    fx.set_search("".into());
    fx.set_groups(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    fx.set_group_active(ModelRc::new(VecModel::from(Vec::<bool>::new())));
    fx.set_rows(ModelRc::new(VecModel::from(Vec::<DesignerFxRow>::new())));
    fx.set_return_key("".into());
    fx.set_focus_request(0);

    let toolbar_state = window.global::<DesignerToolbarState>();
    toolbar_state.set_undo_enabled(false);
    toolbar_state.set_redo_enabled(false);
    toolbar_state.set_copy_enabled(false);
    toolbar_state.set_paste_enabled(false);
    toolbar_state.set_delete_enabled(false);
    toolbar_state.set_align_enabled(false);
    toolbar_state.set_layer_enabled(false);
    toolbar_state.set_text_enabled(false);
    toolbar_state.set_bold(false);
    toolbar_state.set_italic(false);
    toolbar_state.set_underline(false);
    toolbar_state.set_font_family("".into());
    toolbar_state.set_font_family_items(ModelRc::new(VecModel::from(Vec::<ComboItem>::new())));
    toolbar_state.set_font_family_index(-1);
    toolbar_state.set_font_size(0);
    toolbar_state.set_font_size_items(ModelRc::new(VecModel::from(Vec::<ComboItem>::new())));
    toolbar_state.set_font_size_index(-1);
    toolbar_state.set_font_color("".into());
    toolbar_state.set_font_color_swatch(Color::from_argb_u8(0, 0, 0, 0));
    toolbar_state.set_font_align(0);
    toolbar_state.set_font_valign(0);
}

#[cfg(test)]
mod tests {
    use std::rc::Weak;
    use std::time::Duration;

    use ol_core::model::{PrinterTpl, PrtToolType};
    use ol_core::print::model::PrintModel;
    use ol_core::print::validate::ValidationTarget;

    use super::{PROPERTY_SEARCH_DEBOUNCE, load_designer_doc, shortcut_key, validate_designer_doc};
    use crate::designer::model::{
        DEFAULT_PAPER_HEIGHT, DEFAULT_PAPER_WIDTH, DesignerDoc, LOAD_ERROR_PREFIX,
    };
    use crate::designer::property::{
        PropertyCategory, PropertyItem, PropertyMode, PropertyValue, PropertyValueType,
        arrange_items,
    };
    use crate::designer::shortcuts::ShortcutKey;

    /// 构造最小属性项夹具（文本编辑器、基础分类、无可选项）。
    ///
    /// 形参 `label`：属性显示名（同时充当稳定键）。
    fn sample_property_item(label: &str) -> PropertyItem {
        PropertyItem {
            key: label.to_owned(),
            label: label.to_owned(),
            category: PropertyCategory::Basic,
            value_type: PropertyValueType::Text,
            number_kind: None,
            value: PropertyValue::Text(String::new()),
            options: Vec::new(),
            combo_editable: false,
            readonly: false,
            description: String::new(),
            expression: false,
            image_file: false,
            action: None,
        }
    }

    #[test]
    fn should_keep_property_items_in_insertion_order_in_name_mode() {
        // NAME 模式对齐 ControlsFX PropertySheet：扁平列表按插入顺序，不按 label/key 排序。
        // 输入顺序刻意取 label 字典序倒序，且 key 与 label 不同、key 序同样倒序；
        // 若按 label 或 key 排序，下面的断言都会失败。
        let items = vec![
            PropertyItem {
                key: "z".into(),
                label: "边框".into(),
                ..sample_property_item("边框")
            },
            PropertyItem {
                key: "m".into(),
                label: "布局".into(),
                ..sample_property_item("布局")
            },
            PropertyItem {
                key: "a".into(),
                label: "字体".into(),
                ..sample_property_item("字体")
            },
        ];
        let arranged = arrange_items(items, PropertyMode::Name);
        let labels: Vec<_> = arranged.iter().map(|item| item.label.as_str()).collect();
        let keys: Vec<_> = arranged.iter().map(|item| item.key.as_str()).collect();
        assert_eq!(labels, vec!["边框", "布局", "字体"]);
        assert_eq!(keys, vec!["z", "m", "a"]);
        assert_ne!(labels.first().copied(), Some("字体"), "不得按 label 排序");
        assert_ne!(keys.first().copied(), Some("a"), "不得按 key 排序");
    }

    #[test]
    fn should_keep_category_mode_input_order_without_groups_change() {
        let labels = ["宽", "高", "X"];
        let items = labels
            .iter()
            .map(|label| sample_property_item(label))
            .collect::<Vec<_>>();
        let arranged = arrange_items(items, PropertyMode::Category);
        let arranged_labels: Vec<_> = arranged.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(arranged_labels, labels);
    }

    #[test]
    fn should_keep_property_pane_title_mode_and_search_debounce_contract() {
        let pane = include_str!("../../ui/widgets/designer_property_pane.slint");
        for needle in [
            "text: \"属性\"",
            "text: \"分类\"",
            "text: \"字母\"",
            "mode-changed(0)",
            "mode-changed(1)",
            "search-edited(text)",
            "in-out property <int> mode: 0",
            "content-y <=> DesignerPaneState.property-scroll-y",
            "font-size: Theme.font-small",
            "DesignerPropertyRowList",
            "if DesignerPropertyState.mode == 0",
            "if DesignerPropertyState.mode != 0",
        ] {
            assert!(pane.contains(needle), "属性面板缺少视觉契约：{needle}");
        }
        assert_eq!(PROPERTY_SEARCH_DEBOUNCE, Duration::from_millis(400));
        let controller = include_str!("printer_designer.rs");
        assert!(
            controller.contains("property::arrange_items(items, mode)"),
            "分类模式应按分组逐组保留源顺序"
        );
        assert!(
            controller.contains("build_flat_property_model"),
            "字母模式应使用无分类头的扁平行模型"
        );
        assert!(
            controller.contains("TimerMode::SingleShot"),
            "搜索过滤应由 Rust 单次定时器防抖触发"
        );
        assert!(
            pane.contains("DesignerPropertyState.search-changed(search-input.text);"),
            "回车/失焦应立即应用搜索关键字"
        );
    }

    #[test]
    fn should_use_feather_icons_in_designer_toolbox_toolbar_and_status_bar() {
        let toolbox = include_str!("../../ui/widgets/designer_toolbox.slint");
        for icon in [
            "type",
            "file_text",
            "minus",
            "activity",
            "arrow_right",
            "square",
            "check_square",
            "bar_chart",
            "grid",
            "image",
            "tablet",
            "columns",
            "list",
            "layout",
            "box",
            "pie_chart",
            "sliders",
            "trending_up",
            "book",
        ] {
            let needle = format!("if (icon == \"{icon}\")");
            assert!(toolbox.contains(&needle), "工具箱缺少图标映射：{icon}");
        }
        assert!(
            toolbox.contains("FeatherIcon {"),
            "工具箱条目应渲染 Feather 图标"
        );
        assert!(
            !toolbox.contains("in property <string> glyph"),
            "工具箱条目不应再以单字字形作为图标"
        );
        let toolbar = include_str!("../../ui/widgets/designer_toolbar.slint");
        for needle in [
            "FeatherIcons.rotate_ccw",
            "FeatherIcons.refresh_cw",
            "FeatherIcons.copy",
            "FeatherIcons.download",
            "FeatherIcons.trash",
            "FeatherIcons.bold",
            "FeatherIcons.italic",
            "FeatherIcons.underline",
            "FeatherIcons.align_left",
            "FeatherIcons.align_center",
            "FeatherIcons.align_right",
            "MaterialIcons.vertical_align_top",
            "MaterialIcons.vertical_align_center",
            "MaterialIcons.vertical_align_bottom",
        ] {
            assert!(toolbar.contains(needle), "设计器工具栏缺少图标：{needle}");
        }
        let canvas = include_str!("../../ui/widgets/designer_canvas.slint");
        assert!(
            canvas.contains("FeatherIcons.minus") && canvas.contains("FeatherIcons.plus"),
            "状态栏缩放按钮应使用 Feather 减号/加号图标"
        );
    }

    #[test]
    fn should_map_every_toolbox_icon_to_feather_glyph_with_fallback() {
        let toolbox = include_str!("../../ui/widgets/designer_toolbox.slint");
        for entry in crate::designer::view::TOOLBOX_ENTRIES.iter() {
            assert!(
                !entry.icon.is_empty(),
                "工具箱条目 {} 缺少稳定图标标识",
                entry.label
            );
            let needle = format!("if (icon == \"{}\")", entry.icon);
            assert!(
                toolbox.contains(&needle),
                "工具箱映射缺少 {} → Feather 分支",
                entry.icon
            );
        }
        // 未知标识必须有回退分支，避免运行期空图标。
        assert!(
            toolbox.contains("return FeatherIcons.square;"),
            "未知图标标识应回退方形图标"
        );
        // 19 个标识不得重复（重复会让后一个条目借用同一图标而产生歧义）。
        let mut icons: Vec<&str> = crate::designer::view::TOOLBOX_ENTRIES
            .iter()
            .map(|entry| entry.icon)
            .collect();
        icons.sort_unstable();
        let unique = icons.len();
        icons.dedup();
        assert_eq!(icons.len(), unique, "工具箱图标标识不得重复");
    }

    #[test]
    fn should_use_form_row_in_designer_and_printer_dialogs() {
        let dialogs = [
            (
                "新建模板",
                include_str!("../../ui/dialogs/printer_tpl_create_dialog.slint"),
            ),
            (
                "模板文件",
                include_str!("../../ui/dialogs/printer_tpl_file_dialog.slint"),
            ),
            (
                "测试打印",
                include_str!("../../ui/dialogs/printer_tpl_print_dialog.slint"),
            ),
            (
                "打印",
                include_str!("../../ui/dialogs/printer_print_dialog.slint"),
            ),
            (
                "数据源",
                include_str!("../../ui/dialogs/designer_source_dialog.slint"),
            ),
            (
                "数据集",
                include_str!("../../ui/dialogs/designer_dataset_dialog.slint"),
            ),
            (
                "字段",
                include_str!("../../ui/dialogs/designer_field_dialog.slint"),
            ),
            (
                "查询参数",
                include_str!("../../ui/dialogs/designer_query_param_dialog.slint"),
            ),
            (
                "变量",
                include_str!("../../ui/dialogs/designer_variable_dialog.slint"),
            ),
        ];
        for (name, source) in dialogs {
            assert!(
                source.contains("import { FormRow }"),
                "{name}弹窗应导入 FormRow"
            );
            assert!(
                source.matches("FormRow {").count() >= 2,
                "{name}弹窗表单行应使用 FormRow 130px 标签"
            );
        }
        // 批量导入弹窗源使用自由 TextArea（无 formRow），保持现状。
        let import = include_str!("../../ui/dialogs/designer_import_dialog.slint");
        assert!(
            !import.contains("FormRow {"),
            "批量导入弹窗源无 formRow，不应强行改造"
        );
    }

    #[test]
    fn should_align_print_dialog_header_footer_and_icons() {
        let dialog = include_str!("../../ui/dialogs/printer_print_dialog.slint");
        for needle in [
            "Theme.font-title-4",
            "FeatherIcons.printer",
            "close-x := IconButton",
            "FeatherIcons.x",
            "drop-shadow-blur: Theme.shadow-blur-3",
            "Theme.scrim.with-alpha(0.35)",
            "height: Theme.control-height-sm",
        ] {
            assert!(dialog.contains(needle), "打印弹窗缺少视觉契约：{needle}");
        }
        assert!(
            !dialog.contains("Colors.black"),
            "打印弹窗遮罩应使用主题 scrim 令牌"
        );
        assert!(
            !dialog.contains("font-size: 18px"),
            "打印弹窗标题应使用 17.5px 标题令牌"
        );
        assert_eq!(
            dialog.matches("FeatherIcons.printer").count(),
            1,
            "printer 图标仅用于标题，footer「打印」按钮为源纯文字"
        );
        let dataset = include_str!("../../ui/dialogs/designer_dataset_dialog.slint");
        for needle in [
            "FeatherIcons.plus",
            "FeatherIcons.edit",
            "FeatherIcons.trash",
            "FeatherIcon {",
        ] {
            assert!(dataset.contains(needle), "数据集弹窗缺少图标：{needle}");
        }
        assert!(
            !dataset.contains("\"✎\"") && !dataset.contains("\"✕\""),
            "数据集弹窗不应保留字符字形占位"
        );
        let source = include_str!("../../ui/dialogs/designer_source_dialog.slint");
        assert!(
            source.contains("FeatherIcons.folder") && source.contains("FeatherIcons.play"),
            "数据源弹窗浏览/测试连接应带图标"
        );
    }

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

    /// 构造指定分类与几何的组件。
    ///
    /// 形参 `classify`：组件分类；
    /// 形参 `left`：左边距（毫米）；
    /// 形参 `top`：上边距（毫米）；
    /// 形参 `width`：宽度（毫米）；
    /// 形参 `height`：高度（毫米）。
    fn model(classify: &str, left: i32, top: i32, width: i32, height: i32) -> PrintModel {
        PrintModel {
            classify: Some(classify.to_owned()),
            title: Some(classify.to_owned()),
            left,
            top,
            width,
            height,
            ..PrintModel::default()
        }
    }

    #[test]
    fn should_report_structured_validation_errors_with_model_indices() {
        // 两个动态表格：第二个表格（models 下标 1）报错并定位。
        let doc = DesignerDoc {
            panel: Default::default(),
            paper: PrintModel {
                classify: Some("paper".to_owned()),
                width: 60,
                height: 40,
                ..PrintModel::default()
            },
            models: vec![model("table", 0, 0, 20, 10), model("table", 0, 20, 20, 10)],
        };
        let errors = validate_designer_doc(&doc);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].target, ValidationTarget::Model(1));
        assert_eq!(errors[0].message, "模板只允许一个动态表格");

        // 非正纸张宽高：纸张级错误优先（orders 首位）。
        let doc = DesignerDoc {
            panel: Default::default(),
            paper: PrintModel {
                classify: Some("paper".to_owned()),
                width: 0,
                height: 0,
                ..PrintModel::default()
            },
            models: vec![model("table", 0, 0, 20, 10), model("table", 0, 20, 20, 10)],
        };
        let errors = validate_designer_doc(&doc);
        assert_eq!(errors[0].target, ValidationTarget::Paper);
        assert!(
            errors[0].message.starts_with("纸张宽高必须大于 0"),
            "error={:?}",
            errors[0]
        );
    }

    #[test]
    fn should_select_first_error_component_when_validate_for_save() {
        let controller = super::DesignerController::create(Weak::new());
        let doc = DesignerDoc {
            panel: Default::default(),
            paper: PrintModel {
                classify: Some("paper".to_owned()),
                width: 60,
                height: 40,
                ..PrintModel::default()
            },
            models: vec![model("table", 0, 0, 20, 10), model("table", 0, 20, 20, 10)],
        };
        controller.open_doc(doc, false);
        let errors = controller.validate_for_save();
        assert!(!errors.is_empty());
        assert_eq!(errors[0].target, ValidationTarget::Model(1));
        let ctx = controller.ctx.borrow();
        assert_eq!(
            ctx.selection().models().indices(),
            &[1],
            "首个出错组件应成为唯一选中项"
        );
        assert!(!ctx.selection().paper());
    }
}
