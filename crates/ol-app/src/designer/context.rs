//! 设计器状态中枢：单一事实源与变更通知。
//!
//! 核心逻辑：`DesignerState` 持有设计器文档、选中集（组件下标 + 纸张选中标志）、剪贴板、
//! 缩放、撤销栈、编辑模式、属性焦点与未保存标记；`DesignerContext` 包装全部读写操作，
//! 并在选择、模型结构、缩放、剪贴板、撤销可用性、数据与单模型变化时按注册顺序通知各视图。
//! 所有会修改文档的操作统一经撤销栈事务提交（画布交互、属性编辑、命令与数据编辑共用同一条
//! 撤销语义），一次用户手势只产生一个撤销项。
//!
//! 纸张选中标志与组件下标选中集互斥：画布点纸张只选中纸张，点组件/框选只选中组件；撤销
//! 快照通过撤销栈同步的纸张标志恢复选中态（对齐源设计器以 -1 哨兵记录纸张）。
//!
//! 变更通知对齐源监听语义：模型列表结构（增删/层级/粘贴/删除/撤销恢复）只触发
//! `on_models_changed` 全量重建；字段/几何写入（微移/对齐/缩放/旋转/属性/纸张几何）
//! 按实际变化的模型逐项触发 `on_model_updated` 增量刷新；选中、缩放、剪贴板、数据与
//! 撤销可用性各有独立监听。
//!
//! 设计意图：Slint 视图只注册监听并在回调中读取状态，不直接修改文档；监听回调不得反向调用
//! 上下文方法（触发期间监听列表被可变借用），视图应先在回调中记录待刷新标记，随后统一刷新。

use ol_core::error::AppError;
use ol_core::print::model::PrintModel;
use ol_core::print::validate::ValidationTarget;

use super::commands::{self, AlignAction, Clipboard, Selection, ZOrderAction};
use super::geometry::{Handle, ZOOM_MAX, ZOOM_MIN};
use super::history::{self, UndoStack};
use super::model::DesignerDoc;
use super::property::{self, PropertyValue};

/// 选中焦点：某个组件下标或纸张。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionFocus {
    /// 焦点组件在 `doc.models` 中的下标。
    Model(usize),
    /// 焦点为纸张。
    Paper,
}

/// 设计器选中集：有序组件下标 + 纸张选中标志。
///
/// 组件顺序即选择先后，末位为焦点；纸张选中与组件选中互斥。组件下标只保存有效值
/// （由 [`DesignerContext`] 在每次变更后按模型数量过滤越界项）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesignerSelection {
    /// 选中的组件下标（按选择顺序，不含重复）。
    models: Selection,
    /// 纸张是否处于选中态。
    paper: bool,
}

impl DesignerSelection {
    /// 创建空选中集。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回组件选中集（下标与顺序）。
    pub fn models(&self) -> &Selection {
        &self.models
    }

    /// 返回纸张是否处于选中态。
    pub fn paper(&self) -> bool {
        self.paper
    }

    /// 判断是否没有任何选中项（组件与纸张均未选中）。
    pub fn is_empty(&self) -> bool {
        self.models.is_empty() && !self.paper
    }

    /// 返回选中项总数（组件数 + 纸张计 1，对齐源状态栏「N 个组件」口径）。
    pub fn count(&self) -> usize {
        self.models.len() + usize::from(self.paper)
    }

    /// 返回焦点：纸张选中时为纸张，否则为组件选中集末位。
    pub fn focus(&self) -> Option<SelectionFocus> {
        if self.paper {
            return Some(SelectionFocus::Paper);
        }
        self.models.focus().map(SelectionFocus::Model)
    }

    /// 返回焦点组件下标；纸张选中或无选中时返回 `None`。
    pub fn focus_model(&self) -> Option<usize> {
        if self.paper {
            return None;
        }
        self.models.focus()
    }

    /// 判断指定组件下标是否已选中。
    ///
    /// 形参 `index`：组件在 `doc.models` 中的下标。
    pub fn contains_model(&self, index: usize) -> bool {
        self.models.contains(index)
    }

    /// 返回可变的组件选中集（供上下文与历史恢复使用）。
    pub(crate) fn models_mut(&mut self) -> &mut Selection {
        &mut self.models
    }
}

/// 设计器编辑模式：编辑态允许修改，查看态只渲染。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DesignerMode {
    /// 编辑模式。
    #[default]
    Edit,
    /// 只读查看模式。
    View,
}

/// 设计器状态单一事实源。
///
/// 字段对外只读（通过 [`DesignerContext::state`]），修改必须经上下文方法，保证通知与撤销
/// 语义一致。
#[derive(Debug)]
pub struct DesignerState {
    /// 设计器文档（面板、纸张与组件列表）。
    pub doc: DesignerDoc,
    /// 选中集（组件下标 + 纸张选中标志）。
    pub selection: DesignerSelection,
    /// 剪贴板；从未复制过或已重置时为 `None`。
    pub clipboard: Option<Clipboard>,
    /// 画布缩放倍数（0.2～5.0）。
    pub zoom: f32,
    /// 撤销/重做栈。
    pub history: UndoStack,
    /// 编辑模式。
    pub mode: DesignerMode,
    /// 当前聚焦的属性键（属性面板 fx 浮层插入目标等）。
    pub focused_property: Option<String>,
    /// 是否存在未保存改动（成功编辑/撤销/重做置位，保存后清除）。
    pub dirty: bool,
}

/// 设计器状态中枢：状态 + 操作 + 变更通知。
///
/// 监听列表按注册顺序触发；回调内不得反向调用上下文方法（避免重入借用）。
pub struct DesignerContext {
    /// 单一事实源。
    state: DesignerState,
    /// 选中集变化监听。
    on_selection_changed: Vec<Box<dyn FnMut()>>,
    /// 模型结构变化监听（增删/层级/粘贴/删除/撤销恢复）：仅在列表结构变化时触发，
    /// 供画布/图层树全量重建。
    on_models_changed: Vec<Box<dyn FnMut()>>,
    /// 缩放变化监听。
    on_zoom_changed: Vec<Box<dyn FnMut()>>,
    /// 剪贴板变化监听。
    on_clipboard_changed: Vec<Box<dyn FnMut()>>,
    /// 撤销/重做可用性变化监听。
    on_undo_state_changed: Vec<Box<dyn FnMut()>>,
    /// 数据（数据源/变量/查询参数）变化监听。
    on_data_changed: Vec<Box<dyn FnMut()>>,
    /// 单模型变化监听（微移/对齐/缩放/旋转/属性/纸张几何）：按实际变化的模型逐项触发，
    /// 供画布节点、属性面板与状态栏增量刷新。
    on_model_updated: Vec<ModelUpdatedListener>,
}

/// 单模型变化监听器类型：接收发生变化的模型引用。
type ModelUpdatedListener = Box<dyn FnMut(&PrintModel)>;

impl DesignerContext {
    /// 以给定文档创建上下文：空选中、无剪贴板、缩放 1、编辑模式、未改动。
    ///
    /// 形参 `doc`：初始设计器文档。
    pub fn new(doc: DesignerDoc) -> Self {
        Self {
            state: DesignerState {
                doc,
                selection: DesignerSelection::new(),
                clipboard: None,
                zoom: 1.0,
                history: UndoStack::new(),
                mode: DesignerMode::Edit,
                focused_property: None,
                dirty: false,
            },
            on_selection_changed: Vec::new(),
            on_models_changed: Vec::new(),
            on_zoom_changed: Vec::new(),
            on_clipboard_changed: Vec::new(),
            on_undo_state_changed: Vec::new(),
            on_data_changed: Vec::new(),
            on_model_updated: Vec::new(),
        }
    }

    /// 创建空白设计器上下文（默认 60×50mm 纸张）。
    pub fn blank() -> Self {
        Self::new(DesignerDoc::new_blank())
    }

    /// 返回状态只读视图。
    pub fn state(&self) -> &DesignerState {
        &self.state
    }

    /// 返回设计器文档。
    pub fn doc(&self) -> &DesignerDoc {
        &self.state.doc
    }

    /// 返回选中集。
    pub fn selection(&self) -> &DesignerSelection {
        &self.state.selection
    }

    /// 返回剪贴板。
    pub fn clipboard(&self) -> Option<&Clipboard> {
        self.state.clipboard.as_ref()
    }

    /// 返回画布缩放倍数。
    pub fn zoom(&self) -> f32 {
        self.state.zoom
    }

    /// 返回编辑模式。
    pub fn mode(&self) -> DesignerMode {
        self.state.mode
    }

    /// 返回当前聚焦的属性键。
    pub fn focused_property(&self) -> Option<&str> {
        self.state.focused_property.as_deref()
    }

    /// 判断是否存在未保存改动。
    pub fn is_dirty(&self) -> bool {
        self.state.dirty
    }

    /// 判断是否可撤销。
    pub fn can_undo(&self) -> bool {
        self.state.history.can_undo()
    }

    /// 判断是否可重做。
    pub fn can_redo(&self) -> bool {
        self.state.history.can_redo()
    }

    /// 设置编辑模式。
    ///
    /// 形参 `mode`：目标模式。
    pub fn set_mode(&mut self, mode: DesignerMode) {
        self.state.mode = mode;
    }

    /// 设置当前聚焦的属性键（`None` 表示无焦点）。
    ///
    /// 形参 `key`：属性键。
    pub fn set_focused_property(&mut self, key: Option<String>) {
        self.state.focused_property = key;
    }

    /// 标记当前内容已保存（清除未保存标记）。
    pub fn mark_saved(&mut self) {
        self.state.dirty = false;
    }

    // ==================== 缩放 ====================

    /// 设置画布缩放（钳制到 0.2～5.0，非有限值忽略；值变化才通知）。
    ///
    /// 形参 `zoom`：目标缩放倍数。
    pub fn set_zoom(&mut self, zoom: f32) {
        if !zoom.is_finite() {
            return;
        }
        let clamped = zoom.clamp(ZOOM_MIN, ZOOM_MAX);
        if self.state.zoom != clamped {
            self.state.zoom = clamped;
            self.fire_zoom_changed();
        }
    }

    /// 按倍率缩放画布并返回钳制后的当前值。
    ///
    /// 形参 `factor`：缩放倍率（Ctrl+滚轮 1.1/0.9，状态栏按钮 1.2/1÷1.2）。
    pub fn zoom_by(&mut self, factor: f32) -> f32 {
        if factor.is_finite() {
            self.set_zoom(self.state.zoom * factor);
        }
        self.state.zoom
    }

    // ==================== 选中集 ====================

    /// 单选指定组件（清空纸张与其余选中项）；下标越界时选中集为空。
    ///
    /// 返回选中集是否发生变化。
    ///
    /// 形参 `index`：组件在 `doc.models` 中的下标。
    pub fn select_model_only(&mut self, index: usize) -> bool {
        let mut next = DesignerSelection::new();
        next.models.select_only(index, self.state.doc.models.len());
        self.replace_selection(next)
    }

    /// 切换组件选中状态（Ctrl/Shift 点击语义）：已选中移出，未选中追加为末位焦点。
    ///
    /// 切换组件会取消纸张选中；下标越界时忽略。返回选中集是否发生变化。
    ///
    /// 形参 `index`：组件在 `doc.models` 中的下标。
    pub fn toggle_model(&mut self, index: usize) -> bool {
        let mut next = self.state.selection.clone();
        next.paper = false;
        next.models.toggle(index, self.state.doc.models.len());
        self.replace_selection(next)
    }

    /// 以组件选中集替换当前选中（过滤越界与重复，取消纸张选中）。
    ///
    /// 返回选中集是否发生变化。
    ///
    /// 形参 `indices`：新的组件下标序列（按选择顺序）。
    pub fn set_model_selection<I>(&mut self, indices: I) -> bool
    where
        I: IntoIterator<Item = usize>,
    {
        let mut next = DesignerSelection::new();
        next.models.set(indices, self.state.doc.models.len());
        self.replace_selection(next)
    }

    /// 选中纸张（清空组件选中）；已选中时返回 `false`。
    pub fn select_paper(&mut self) -> bool {
        let mut next = DesignerSelection::new();
        next.paper = true;
        self.replace_selection(next)
    }

    /// 按保存校验错误目标设置选中集：纸张级选中纸张，组件级单选该下标。
    ///
    /// 形参 `target`：校验错误目标（组件下标对应当前 `doc.models`，不含纸张）。
    ///
    /// 返回选中集是否发生变化。
    pub fn select_validation_target(&mut self, target: ValidationTarget) -> bool {
        match target {
            ValidationTarget::Paper => self.select_paper(),
            ValidationTarget::Model(index) => self.select_model_only(index),
        }
    }

    /// 清空选中集；返回是否发生变化。
    pub fn clear_selection(&mut self) -> bool {
        self.replace_selection(DesignerSelection::new())
    }

    /// 替换选中集并在变化时通知监听。
    ///
    /// 形参 `next`：目标选中集。
    fn replace_selection(&mut self, next: DesignerSelection) -> bool {
        if self.state.selection == next {
            return false;
        }
        self.state.selection = next;
        self.fire_selection_changed();
        true
    }

    // ==================== 编辑事务 ====================

    /// 以一次编辑事务执行动作（撤销栈只记录文档差异）。
    ///
    /// 通知语义对齐源设计器：闭包使组件数量变化（新增/删除）时广播 `on_models_changed`
    /// 重建视图（同数量重排由命令层显式标记）；同数量下的字段/几何/标题/分类变化对每个
    /// 实际变化的组件广播 `on_model_updated` 增量刷新；纸张模型变化同样广播
    /// `on_model_updated(paper)`。
    ///
    /// 形参 `edit`：修改文档/选中集的闭包；返回错误时不压栈并向上透传。
    pub fn run_edit<F>(&mut self, edit: F) -> Result<bool, AppError>
    where
        F: FnOnce(&mut DesignerDoc, &mut Selection) -> Result<(), AppError>,
    {
        let before_selection = self.state.selection.clone();
        let before_models = self.state.doc.models.clone();
        let before_paper = self.state.doc.paper.clone();
        self.sync_history_paper();
        let changed = history::run_edit(
            &mut self.state.doc,
            self.state.selection.models_mut(),
            &mut self.state.history,
            edit,
        )?;
        self.normalize_selection();
        let structural = models_count_changed(&before_models, &self.state.doc.models);
        self.publish_command_result(&before_selection, &before_models, changed, structural);
        if self.state.doc.paper != before_paper {
            let paper = self.state.doc.paper.clone();
            self.fire_model_updated(&paper);
        }
        Ok(changed)
    }

    /// 以一次数据编辑事务执行动作，成功后额外广播数据变更（对齐源 `runDataEdit`）。
    ///
    /// 形参 `edit`：修改数据源/数据集/变量等数据的闭包。
    pub fn run_data_edit<F>(&mut self, edit: F) -> Result<bool, AppError>
    where
        F: FnOnce(&mut DesignerDoc, &mut Selection) -> Result<(), AppError>,
    {
        let changed = self.run_edit(edit)?;
        self.fire_data_changed();
        Ok(changed)
    }

    /// 写回一个属性值：一次属性提交 = 一个撤销项。
    ///
    /// 以提交时刻的选中集快照调用 [`property::apply_property`]；解析失败返回中文业务错误且
    /// 文档保持原值（不压栈）。文档是否变化由历史快照比较判定，属性层返回的变化标记不再参与。
    /// 组件字段写入经 `on_model_updated` 增量广播；面板级属性（背景色/网格/打印设置/表格
    /// 面板字段）不落在模型上，调用方按返回值自行刷新属性面板与画布。
    ///
    /// 形参 `key`：属性键（属性面板下发）；
    /// 形参 `value`：新值（文本/整型/浮点/布尔/颜色）。
    pub fn apply_property(&mut self, key: &str, value: PropertyValue) -> Result<bool, AppError> {
        let selection = self.state.selection.clone();
        self.run_edit(move |doc, _| {
            property::apply_property(doc, &selection, key, value)?;
            Ok(())
        })
    }

    /// 写回图片选择的复合值：一次提交同步写 base64 与文件名，只产生一个撤销项。
    ///
    /// 形参 `base64`：图片 base64 数据（写入 `preValue`）；
    /// 形参 `file_name`：图片文件名（写入 `codeText`）。
    pub fn apply_image_pick(&mut self, base64: &str, file_name: &str) -> Result<bool, AppError> {
        let selection = self.state.selection.clone();
        self.run_edit(move |doc, _| {
            property::apply_image_pick(doc, &selection, base64, file_name)?;
            Ok(())
        })
    }

    /// 撤销一步；返回是否实际执行。
    pub fn undo(&mut self) -> Result<bool, AppError> {
        self.sync_history_paper();
        let outcome = self
            .state
            .history
            .undo_restore(&mut self.state.doc, self.state.selection.models_mut())?;
        if !outcome.changed {
            return Ok(false);
        }
        self.state.selection.paper = outcome.paper_selected;
        self.normalize_selection();
        self.state.dirty = true;
        let paper = self.state.doc.paper.clone();
        self.fire_models_changed();
        self.fire_model_updated(&paper);
        self.fire_data_changed();
        self.fire_selection_changed();
        self.fire_undo_state_changed();
        Ok(true)
    }

    /// 重做一步；返回是否实际执行。
    pub fn redo(&mut self) -> Result<bool, AppError> {
        self.sync_history_paper();
        let outcome = self
            .state
            .history
            .redo_restore(&mut self.state.doc, self.state.selection.models_mut())?;
        if !outcome.changed {
            return Ok(false);
        }
        self.state.selection.paper = outcome.paper_selected;
        self.normalize_selection();
        self.state.dirty = true;
        let paper = self.state.doc.paper.clone();
        self.fire_models_changed();
        self.fire_model_updated(&paper);
        self.fire_data_changed();
        self.fire_selection_changed();
        self.fire_undo_state_changed();
        Ok(true)
    }

    /// 以新文档重置设计器（加载模板）：清空选中、剪贴板与撤销历史，缩放回到 100%。
    ///
    /// 源设计器每次加载模板都新建画布，缩放初始为 1；编辑模式属于详情页状态机
    /// （Task 9），此处保持不变。
    ///
    /// 形参 `doc`：新的设计器文档。
    pub fn reset_doc(&mut self, doc: DesignerDoc) {
        let had_clipboard = self.state.clipboard.is_some();
        self.state.doc = doc;
        self.state.selection = DesignerSelection::new();
        self.state.clipboard = None;
        self.state.history.clear();
        self.state.dirty = false;
        self.state.focused_property = None;
        let zoom_changed = self.state.zoom != 1.0;
        self.state.zoom = 1.0;
        self.fire_models_changed();
        self.fire_data_changed();
        self.fire_selection_changed();
        if had_clipboard {
            self.fire_clipboard_changed();
        }
        if zoom_changed {
            self.fire_zoom_changed();
        }
        self.fire_undo_state_changed();
    }

    // ==================== 命令桥接 ====================

    /// 复制选中组件到剪贴板（不含纸张）。
    ///
    /// 返回是否更新了剪贴板；无组件可复制时保留旧剪贴板并返回 `false`。
    pub fn copy(&mut self) -> Result<bool, AppError> {
        let Some(clipboard) =
            commands::copy_selection(&self.state.doc, self.state.selection.models())?
        else {
            return Ok(false);
        };
        self.state.clipboard = Some(clipboard);
        self.fire_clipboard_changed();
        Ok(true)
    }

    /// 粘贴剪贴板内容（一次撤销项，选中新组件；追加组件属结构变化）。
    pub fn paste(&mut self) -> Result<bool, AppError> {
        let Some(clipboard) = self.state.clipboard.clone() else {
            return Ok(false);
        };
        self.run_command(true, move |doc, selection, stack| {
            commands::paste_clipboard(doc, selection, stack, &clipboard)
        })
    }

    /// 原位复制选中组件（Ctrl+D，不改剪贴板；追加组件属结构变化）。
    pub fn duplicate(&mut self) -> Result<bool, AppError> {
        self.run_command(true, commands::duplicate_in_place)
    }

    /// 删除选中组件（纸张不参与；删除属结构变化）。
    pub fn delete(&mut self) -> Result<bool, AppError> {
        self.run_command(true, commands::delete_selection)
    }

    /// 按毫米增量微移选中组件（只改几何，逐组件增量刷新）。
    ///
    /// 形参 `dx`：水平增量（毫米）；
    /// 形参 `dy`：垂直增量（毫米）。
    pub fn nudge(&mut self, dx: i32, dy: i32) -> Result<bool, AppError> {
        self.run_command(false, move |doc, selection, stack| {
            commands::nudge_selection(doc, selection, stack, dx, dy)
        })
    }

    /// 按毫米增量整体移动选中组件（按组包围盒钳制；只改几何）。
    ///
    /// 形参 `dx`：水平增量（毫米）；
    /// 形参 `dy`：垂直增量（毫米）。
    pub fn move_by(&mut self, dx: i32, dy: i32) -> Result<bool, AppError> {
        self.run_command(false, move |doc, selection, stack| {
            commands::move_selection(doc, selection, stack, dx, dy)
        })
    }

    /// 调整焦点组件层级（重排列表属结构变化）。
    ///
    /// 形参 `action`：置顶/上移/下移/置底。
    pub fn z_order(&mut self, action: ZOrderAction) -> Result<bool, AppError> {
        self.run_command(true, move |doc, selection, stack| {
            commands::z_order(doc, selection, stack, action)
        })
    }

    /// 批量对齐或统一尺寸（以选中集末位为焦点；只改几何，逐组件增量刷新）。
    ///
    /// 形参 `action`：对齐/等尺寸动作。
    pub fn align(&mut self, action: AlignAction) -> Result<bool, AppError> {
        self.run_command(false, move |doc, selection, stack| {
            commands::align(doc, selection, stack, action)
        })
    }

    /// 缩放焦点组件（一次拖拽一个撤销项；只改几何）。
    ///
    /// 形参 `start`：按下时的组件几何快照；
    /// 形参 `handle`：被拖拽的缩放柄方位；
    /// 形参 `dx_mm`：指针水平累计位移（毫米）；
    /// 形参 `dy_mm`：指针垂直累计位移（毫米）。
    pub fn resize_focus(
        &mut self,
        start: &PrintModel,
        handle: Handle,
        dx_mm: f32,
        dy_mm: f32,
    ) -> Result<bool, AppError> {
        let Some(index) = self.selection().focus_model() else {
            return Ok(false);
        };
        self.resize_at(index, start, handle, dx_mm, dy_mm)
    }

    /// 缩放指定下标组件（画布手势按按下时捕获的索引落位；只改几何）。
    ///
    /// 形参 `index`：按下时捕获的组件下标；
    /// 形参 `start`：按下时的组件几何快照；
    /// 形参 `handle`：被拖拽的缩放柄方位；
    /// 形参 `dx_mm`：指针水平累计位移（毫米）；
    /// 形参 `dy_mm`：指针垂直累计位移（毫米）。
    pub fn resize_at(
        &mut self,
        index: usize,
        start: &PrintModel,
        handle: Handle,
        dx_mm: f32,
        dy_mm: f32,
    ) -> Result<bool, AppError> {
        self.run_command(false, move |doc, selection, stack| {
            commands::resize_model_at(doc, selection, stack, index, start, handle, dx_mm, dy_mm)
        })
    }

    /// 旋转焦点组件（只改写 rotate，保持 left/top；只改几何）。
    ///
    /// 形参 `new_rotate`：新的旋转角（度）。
    pub fn rotate_focus(&mut self, new_rotate: i32) -> Result<bool, AppError> {
        self.run_command(false, move |doc, selection, stack| {
            commands::rotate_selection(doc, selection, stack, new_rotate)
        })
    }

    /// 以交互预览的最终几何一次提交拖拽落位（一次撤销项）。
    ///
    /// 只写左/上坐标；越界下标忽略。返回文档是否发生变化。
    ///
    /// 形参 `placements`：`(组件下标, 预览 left, 预览 top)` 列表。
    pub fn commit_positions(&mut self, placements: &[(usize, i32, i32)]) -> Result<bool, AppError> {
        self.run_edit(|doc, _| {
            for &(index, left, top) in placements {
                if let Some(model) = doc.models.get_mut(index) {
                    model.left = left;
                    model.top = top;
                }
            }
            Ok(())
        })
    }

    /// 直接写入纸张几何（画布纸张拖拽/缩放，源实现不入撤销栈）。
    ///
    /// 同步面板纸张宽高镜像并广播单模型更新；返回是否发生变化。
    ///
    /// 形参 `left`：纸张在工作区中的左边距（毫米）；
    /// 形参 `top`：纸张在工作区中的上边距（毫米）；
    /// 形参 `width`：纸张宽度（毫米）；
    /// 形参 `height`：纸张高度（毫米）。
    pub fn set_paper_geometry(&mut self, left: i32, top: i32, width: i32, height: i32) -> bool {
        let paper = &mut self.state.doc.paper;
        if (paper.left, paper.top, paper.width, paper.height) == (left, top, width, height) {
            return false;
        }
        paper.left = left;
        paper.top = top;
        paper.width = width;
        paper.height = height;
        // 面板宽高是纸模型的读取镜像：画布纸张变化后同步，避免属性/保存读到旧尺寸。
        self.state.doc.panel.paper_width = width as f32;
        self.state.doc.panel.paper_height = height as f32;
        self.state.dirty = true;
        let paper = self.state.doc.paper.clone();
        self.fire_model_updated(&paper);
        true
    }

    /// 以命令事务执行动作：同步纸张标志、过滤越界选中并按结构/增量语义广播。
    ///
    /// 形参 `structural`：命令是否改动模型列表结构（增删/层级/粘贴），结构变化广播
    /// `on_models_changed` 全量重建，否则按前后差异逐组件广播 `on_model_updated`；
    /// 形参 `command`：直接调用设计器命令的闭包（命令自身负责撤销事务）。
    fn run_command<F>(&mut self, structural: bool, command: F) -> Result<bool, AppError>
    where
        F: FnOnce(&mut DesignerDoc, &mut Selection, &mut UndoStack) -> Result<bool, AppError>,
    {
        let before_selection = self.state.selection.clone();
        let before_models = self.state.doc.models.clone();
        self.sync_history_paper();
        let changed = command(
            &mut self.state.doc,
            self.state.selection.models_mut(),
            &mut self.state.history,
        )?;
        self.normalize_selection();
        self.publish_command_result(&before_selection, &before_models, changed, structural);
        Ok(changed)
    }

    /// 把当前纸张选中态同步给撤销栈，供下一次快照捕获。
    fn sync_history_paper(&mut self) {
        self.state
            .history
            .set_paper_selected(self.state.selection.paper);
    }

    /// 过滤越界选中下标；选中组件时取消纸张选中（二者互斥）。
    fn normalize_selection(&mut self) {
        let indices = self.state.selection.models.indices().to_vec();
        let model_count = self.state.doc.models.len();
        self.state.selection.models.set(indices, model_count);
        if !self.state.selection.models.is_empty() {
            self.state.selection.paper = false;
        }
    }

    /// 根据命令结果广播模型/撤销/选中变化。
    ///
    /// 结构变化（增删/层级/粘贴/删除）只广播 `on_models_changed` 让视图整体重建；
    /// 非结构变化按编辑前后模型差异逐项广播 `on_model_updated` 做增量刷新
    /// （对齐源命令层：微移/对齐/缩放/旋转/属性写入后 `fireModelUpdated`）。
    ///
    /// 形参 `before_selection`：命令执行前的选中集；
    /// 形参 `before_models`：命令执行前的组件列表快照（差异比较基准）；
    /// 形参 `changed`：命令是否实际修改了文档并产生撤销项；
    /// 形参 `structural`：是否发生模型列表结构变化。
    fn publish_command_result(
        &mut self,
        before_selection: &DesignerSelection,
        before_models: &[PrintModel],
        changed: bool,
        structural: bool,
    ) {
        if changed {
            self.state.dirty = true;
            if structural {
                self.fire_models_changed();
            } else {
                self.fire_changed_models(before_models);
            }
            self.fire_undo_state_changed();
        }
        if self.state.selection != *before_selection {
            self.fire_selection_changed();
        }
    }

    /// 对编辑前后不一致的组件逐个广播 `on_model_updated`。
    ///
    /// 组件按下标对应（结构变化不走本路径）；拷贝当前模型后触发，避免监听借用状态。
    ///
    /// 形参 `before_models`：编辑前的组件列表快照。
    fn fire_changed_models(&mut self, before_models: &[PrintModel]) {
        let changed = before_models
            .iter()
            .enumerate()
            .filter(|(index, model)| {
                self.state
                    .doc
                    .models
                    .get(*index)
                    .is_some_and(|current| current != *model)
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        for index in changed {
            if let Some(model) = self.state.doc.models.get(index) {
                let snapshot = model.clone();
                self.fire_model_updated(&snapshot);
            }
        }
    }

    // ==================== 监听注册与触发 ====================

    /// 注册选中集变化监听。
    ///
    /// 形参 `listener`：无参回调。
    pub fn add_on_selection_changed(&mut self, listener: impl FnMut() + 'static) {
        self.on_selection_changed.push(Box::new(listener));
    }

    /// 注册模型结构变化监听（仅增删/层级/粘贴/删除/撤销恢复等结构变化触发）。
    ///
    /// 形参 `listener`：无参回调。
    pub fn add_on_models_changed(&mut self, listener: impl FnMut() + 'static) {
        self.on_models_changed.push(Box::new(listener));
    }

    /// 注册缩放变化监听。
    ///
    /// 形参 `listener`：无参回调。
    pub fn add_on_zoom_changed(&mut self, listener: impl FnMut() + 'static) {
        self.on_zoom_changed.push(Box::new(listener));
    }

    /// 注册剪贴板变化监听。
    ///
    /// 形参 `listener`：无参回调。
    pub fn add_on_clipboard_changed(&mut self, listener: impl FnMut() + 'static) {
        self.on_clipboard_changed.push(Box::new(listener));
    }

    /// 注册撤销/重做可用性变化监听。
    ///
    /// 形参 `listener`：无参回调。
    pub fn add_on_undo_state_changed(&mut self, listener: impl FnMut() + 'static) {
        self.on_undo_state_changed.push(Box::new(listener));
    }

    /// 注册数据变化监听。
    ///
    /// 形参 `listener`：无参回调。
    pub fn add_on_data_changed(&mut self, listener: impl FnMut() + 'static) {
        self.on_data_changed.push(Box::new(listener));
    }

    /// 注册单模型变化监听（字段/几何写入后按实际变化的模型逐项触发）。
    ///
    /// 形参 `listener`：接收变化模型的回调。
    pub fn add_on_model_updated(&mut self, listener: impl FnMut(&PrintModel) + 'static) {
        self.on_model_updated.push(Box::new(listener));
    }

    /// 触发全部选中集变化监听。
    pub fn fire_selection_changed(&mut self) {
        for listener in &mut self.on_selection_changed {
            listener();
        }
    }

    /// 触发全部模型结构变化监听。
    pub fn fire_models_changed(&mut self) {
        for listener in &mut self.on_models_changed {
            listener();
        }
    }

    /// 触发全部缩放变化监听。
    pub fn fire_zoom_changed(&mut self) {
        for listener in &mut self.on_zoom_changed {
            listener();
        }
    }

    /// 触发全部剪贴板变化监听。
    pub fn fire_clipboard_changed(&mut self) {
        for listener in &mut self.on_clipboard_changed {
            listener();
        }
    }

    /// 触发全部撤销/重做可用性监听。
    pub fn fire_undo_state_changed(&mut self) {
        for listener in &mut self.on_undo_state_changed {
            listener();
        }
    }

    /// 触发全部数据变化监听。
    pub fn fire_data_changed(&mut self) {
        for listener in &mut self.on_data_changed {
            listener();
        }
    }

    /// 触发全部单模型变化监听。
    ///
    /// 形参 `model`：发生变化的模型。
    pub fn fire_model_updated(&mut self, model: &PrintModel) {
        for listener in &mut self.on_model_updated {
            listener(model);
        }
    }
}

/// 判断组件列表是否发生数量变化（新增/删除）。
///
/// 通用编辑闭包只把数量变化视为结构变化：模型无稳定对象 id，同数量重排不能与批量
/// 字段编辑可靠区分，图层拖拽等重排操作应由命令层以显式结构标记广播；标题/分类等
/// 字段修改按单模型增量刷新（对齐源 `fireModelUpdated`）。
///
/// 形参 `before`：编辑前的组件列表；
/// 形参 `after`：编辑后的组件列表。
fn models_count_changed(before: &[PrintModel], after: &[PrintModel]) -> bool {
    before.len() != after.len()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::iter;
    use std::rc::Rc;

    use ol_core::print::model::{PrintModel, PrintPanel};

    use super::{DesignerContext, DesignerMode, DesignerSelection, SelectionFocus};
    use crate::designer::commands::{AlignAction, ZOrderAction};
    use crate::designer::geometry::{Handle, visual_bounds};
    use crate::designer::model::DesignerDoc;

    /// 构造文本组件（默认 10×10mm）。
    ///
    /// 形参 `title`：组件标题。
    fn text(title: &str) -> PrintModel {
        PrintModel {
            classify: Some("text".to_owned()),
            title: Some(title.to_owned()),
            width: 10,
            height: 10,
            ..PrintModel::default()
        }
    }

    /// 构造指定几何的文本组件。
    ///
    /// 形参 `title`：组件标题；
    /// 形参 `left`：左边距（mm）；
    /// 形参 `top`：上边距（mm）；
    /// 形参 `width`：宽度（mm）；
    /// 形参 `height`：高度（mm）。
    fn sized(title: &str, left: i32, top: i32, width: i32, height: i32) -> PrintModel {
        let mut model = text(title);
        model.left = left;
        model.top = top;
        model.width = width;
        model.height = height;
        model
    }

    /// 构造纸张模型。
    ///
    /// 形参 `width`：纸张宽度（mm）；
    /// 形参 `height`：纸张高度（mm）。
    fn paper(width: i32, height: i32) -> PrintModel {
        PrintModel {
            classify: Some("paper".to_owned()),
            width,
            height,
            ..PrintModel::default()
        }
    }

    /// 构造设计器文档（面板模型列表镜像同步）。
    ///
    /// 形参 `models`：纸张之外的组件；
    /// 形参 `width`：纸张宽度（mm）；
    /// 形参 `height`：纸张高度（mm）。
    fn doc_with(models: Vec<PrintModel>, width: i32, height: i32) -> DesignerDoc {
        let mut panel = PrintPanel {
            paper_width: width as f32,
            paper_height: height as f32,
            ..PrintPanel::default()
        };
        panel.model_list = Some(models.clone());
        DesignerDoc {
            panel,
            paper: paper(width, height),
            models,
        }
    }

    /// 构造带单个文本组件的上下文。
    ///
    /// 形参 `models`：纸张之外的组件。
    fn context_with(models: Vec<PrintModel>) -> DesignerContext {
        DesignerContext::new(doc_with(models, 60, 40))
    }

    /// 组件标题视图，便于断言层级顺序。
    ///
    /// 形参 `ctx`：设计器上下文。
    fn titles(ctx: &DesignerContext) -> Vec<&str> {
        ctx.doc()
            .models
            .iter()
            .map(|model| model.title.as_deref().unwrap_or_default())
            .collect()
    }

    #[test]
    fn should_initialize_blank_state_like_source_context() {
        let ctx = DesignerContext::blank();
        assert!(ctx.doc().models.is_empty());
        assert!(ctx.selection().is_empty());
        assert_eq!(ctx.selection().count(), 0);
        assert!(ctx.clipboard().is_none());
        assert_eq!(ctx.zoom(), 1.0);
        assert_eq!(ctx.mode(), DesignerMode::Edit);
        assert!(!ctx.is_dirty());
        assert_eq!(ctx.focused_property(), None);
        assert!(!ctx.can_undo());
        assert!(!ctx.can_redo());
        assert_eq!(ctx.doc().paper.width, 60);
        assert_eq!(ctx.doc().paper.height, 50);
        assert_eq!(ctx.doc().panel.char_set.as_deref(), Some("UTF-8"));
    }

    #[test]
    fn should_keep_ordered_model_selection_and_focus() {
        let mut ctx = context_with(vec![text("A"), text("B")]);
        assert!(ctx.select_model_only(0));
        assert_eq!(ctx.selection().models().indices(), &[0]);
        assert!(ctx.toggle_model(1));
        assert_eq!(ctx.selection().models().indices(), &[0, 1]);
        assert_eq!(ctx.selection().focus_model(), Some(1));
        assert_eq!(ctx.selection().focus(), Some(SelectionFocus::Model(1)));
        assert_eq!(ctx.selection().count(), 2);
        assert!(ctx.selection().contains_model(0));
        assert!(!ctx.selection().paper());

        assert!(ctx.toggle_model(0));
        assert_eq!(ctx.selection().models().indices(), &[1]);
        assert!(!ctx.toggle_model(9), "越界下标不进入选中集");
        assert!(ctx.select_model_only(0));
        assert!(!ctx.select_model_only(0), "重复单选不产生变化");

        assert!(ctx.clear_selection());
        assert!(ctx.selection().is_empty());
        assert!(!ctx.clear_selection(), "空选中再次清空不产生变化");
    }

    #[test]
    fn should_manage_paper_selection_exclusive_with_models() {
        let mut ctx = context_with(vec![text("A")]);
        ctx.select_model_only(0);

        assert!(ctx.select_paper());
        assert!(ctx.selection().paper());
        assert!(ctx.selection().models().is_empty());
        assert_eq!(ctx.selection().focus(), Some(SelectionFocus::Paper));
        assert_eq!(ctx.selection().count(), 1);
        assert!(!ctx.select_paper(), "纸张已选中时重复选择不产生变化");

        assert!(ctx.set_model_selection([0, 0, 9]));
        assert!(!ctx.selection().paper(), "选中组件会取消纸张选中");
        assert_eq!(ctx.selection().models().indices(), &[0]);

        assert!(ctx.select_paper());
        assert!(
            ctx.set_model_selection(iter::empty()),
            "以空组件选中集替换会取消纸张选中"
        );
        assert!(ctx.selection().is_empty());
    }

    #[test]
    fn should_fire_listeners_only_for_matching_changes() {
        let mut ctx = context_with(vec![text("A")]);
        let selection = Rc::new(Cell::new(0_usize));
        let models = Rc::new(Cell::new(0_usize));
        let zoom = Rc::new(Cell::new(0_usize));
        let clipboard = Rc::new(Cell::new(0_usize));
        let undo = Rc::new(Cell::new(0_usize));
        let data = Rc::new(Cell::new(0_usize));
        let model_updates = Rc::new(Cell::new(0_usize));

        let counter = Rc::clone(&selection);
        ctx.add_on_selection_changed(move || counter.set(counter.get() + 1));
        let counter = Rc::clone(&models);
        ctx.add_on_models_changed(move || counter.set(counter.get() + 1));
        let counter = Rc::clone(&zoom);
        ctx.add_on_zoom_changed(move || counter.set(counter.get() + 1));
        let counter = Rc::clone(&clipboard);
        ctx.add_on_clipboard_changed(move || counter.set(counter.get() + 1));
        let counter = Rc::clone(&undo);
        ctx.add_on_undo_state_changed(move || counter.set(counter.get() + 1));
        let counter = Rc::clone(&data);
        ctx.add_on_data_changed(move || counter.set(counter.get() + 1));
        let counter = Rc::clone(&model_updates);
        ctx.add_on_model_updated(move |_model| counter.set(counter.get() + 1));

        ctx.select_model_only(0);
        assert_eq!(selection.get(), 1);
        ctx.select_model_only(0);
        assert_eq!(selection.get(), 1, "选中未变化不重复通知");

        ctx.set_zoom(2.0);
        ctx.set_zoom(2.0);
        ctx.set_zoom(0.1);
        assert_eq!(zoom.get(), 2, "值未变化不通知，钳制后值变化才通知");
        assert_eq!(ctx.zoom(), 0.2);

        assert!(ctx.copy().expect("复制应成功"));
        assert_eq!(clipboard.get(), 1);
        assert!(
            ctx.copy().expect("再次复制应成功"),
            "剪贴板内容相同仍算复制成功"
        );
        assert_eq!(clipboard.get(), 2, "源每次复制都通知剪贴板变化");

        assert!(ctx.delete().expect("删除应成功"));
        assert_eq!(models.get(), 1);
        assert_eq!(selection.get(), 2);
        assert_eq!(undo.get(), 1);

        assert!(ctx.undo().expect("撤销应成功"));
        assert_eq!(models.get(), 2);
        assert_eq!(selection.get(), 3);
        assert_eq!(undo.get(), 2);
        assert_eq!(data.get(), 1, "快照恢复广播数据变更");
        assert_eq!(model_updates.get(), 1, "快照恢复广播纸张模型更新");

        assert!(!ctx.run_data_edit(|_, _| Ok(())).expect("空数据编辑应成功"));
        assert_eq!(data.get(), 2, "run_data_edit 无论有无变化都广播数据变更");

        let paper = ctx.doc().paper.clone();
        ctx.fire_model_updated(&paper);
        assert_eq!(model_updates.get(), 2);
    }

    #[test]
    fn should_notify_geometry_edits_per_changed_model_without_rebuild() {
        let mut ctx = context_with(vec![sized("A", 0, 0, 10, 10), sized("B", 20, 0, 10, 10)]);
        let models = Rc::new(Cell::new(0_usize));
        let updates = Rc::new(Cell::new(0_usize));
        let counter = Rc::clone(&models);
        ctx.add_on_models_changed(move || counter.set(counter.get() + 1));
        let counter = Rc::clone(&updates);
        ctx.add_on_model_updated(move |_model| counter.set(counter.get() + 1));

        // 源 nudgeSelection：runEdit 后逐选中组件 fireModelUpdated。
        ctx.set_model_selection([0, 1]);
        ctx.nudge(1, 0).expect("微移应成功");
        assert_eq!(models.get(), 0, "微移不重建模型树");
        assert_eq!(updates.get(), 2, "两个组件各广播一次增量更新");

        // 源 DesignerToolbar.align：完成后逐选中组件 fireModelUpdated（仅实际变化者）。
        ctx.align(AlignAction::Left).expect("对齐应成功");
        assert_eq!(models.get(), 0);
        assert_eq!(updates.get(), 3, "仅实际移动的组件广播");

        ctx.nudge(0, 0).expect("无变化微移应成功");
        assert_eq!(updates.get(), 3, "无文档变化不广播");

        let start = ctx.doc().models[1].clone();
        ctx.resize_focus(&start, Handle::SE, 5.0, 3.0)
            .expect("缩放应成功");
        assert_eq!(models.get(), 0);
        assert_eq!(updates.get(), 4);

        ctx.rotate_focus(90).expect("旋转应成功");
        assert_eq!(models.get(), 0);
        assert_eq!(updates.get(), 5);

        ctx.commit_positions(&[(0, 7, 9)]).expect("落位应成功");
        assert_eq!(models.get(), 0);
        assert_eq!(updates.get(), 6, "拖拽落位按实际变化组件增量广播");

        // 纸张属性写入同样走单模型增量（源属性面板 fireModelUpdated）。
        ctx.run_edit(|doc, _| {
            doc.paper.width = 66;
            Ok(())
        })
        .expect("纸张编辑应成功");
        assert_eq!(models.get(), 0);
        assert_eq!(updates.get(), 7, "纸张变化广播单模型更新");
    }

    #[test]
    fn should_rebuild_only_for_structural_model_changes() {
        let mut ctx = context_with(vec![text("A"), text("B")]);
        let models = Rc::new(Cell::new(0_usize));
        let updates = Rc::new(Cell::new(0_usize));
        let counter = Rc::clone(&models);
        ctx.add_on_models_changed(move || counter.set(counter.get() + 1));
        let counter = Rc::clone(&updates);
        ctx.add_on_model_updated(move |_model| counter.set(counter.get() + 1));

        // 粘贴/原位复制/删除/层级调整均属结构变化，只发 models 监听。
        ctx.select_model_only(0);
        ctx.copy().expect("复制应成功");
        ctx.paste().expect("粘贴应成功");
        assert_eq!(models.get(), 1);
        ctx.duplicate().expect("原位复制应成功");
        assert_eq!(models.get(), 2);
        ctx.delete().expect("删除应成功");
        assert_eq!(models.get(), 3);
        ctx.select_model_only(0);
        ctx.z_order(ZOrderAction::Top).expect("置顶应成功");
        assert_eq!(models.get(), 4);

        // 通用编辑闭包新增组件：数量变化识别为结构变化。
        ctx.run_edit(|doc, _| {
            doc.models.push(text("C"));
            Ok(())
        })
        .expect("新增组件应成功");
        assert_eq!(models.get(), 5);

        // 通用编辑闭包只改字段：增量更新，不重建。
        ctx.run_edit(|doc, _| {
            doc.models[0].left = 7;
            Ok(())
        })
        .expect("属性编辑应成功");
        assert_eq!(models.get(), 5);
        assert_eq!(updates.get(), 1, "属性编辑只广播变化模型");

        // 标题改名同属字段写入（源图层重命名走 fireModelUpdated），不触发全量重建。
        ctx.run_edit(|doc, _| {
            doc.models[0].title = Some("改名".to_owned());
            Ok(())
        })
        .expect("改名应成功");
        assert_eq!(models.get(), 5, "同数量改名不视为结构变化");
        assert_eq!(updates.get(), 2);

        assert_eq!(ctx.state().history.undo_len(), 7, "每个操作各一个撤销项");
    }

    #[test]
    fn should_clamp_zoom_to_source_range_and_ignore_non_finite() {
        let mut ctx = DesignerContext::blank();
        ctx.set_zoom(0.01);
        assert_eq!(ctx.zoom(), 0.2);
        ctx.set_zoom(9.0);
        assert_eq!(ctx.zoom(), 5.0);
        ctx.set_zoom(f32::NAN);
        assert_eq!(ctx.zoom(), 5.0, "非有限缩放被忽略");
        assert_eq!(ctx.zoom_by(0.5), 2.5);
        ctx.set_zoom(1.0);
        assert_eq!(ctx.zoom_by(0.9), 0.9);
    }

    #[test]
    fn should_copy_paste_and_select_pasted_models_with_one_undo() {
        let mut ctx = context_with(vec![sized("A", 1, 2, 10, 10)]);
        ctx.select_model_only(0);

        assert!(ctx.copy().expect("复制应成功"));
        let clipboard_before = ctx.clipboard().expect("剪贴板应存在").clone();
        assert_eq!(
            clipboard_before.models()[0].title.as_deref(),
            Some("A_副本")
        );

        assert!(ctx.paste().expect("粘贴应成功"));
        assert_eq!(ctx.doc().models.len(), 2);
        assert_eq!(ctx.selection().models().indices(), &[1], "粘贴后选中新组件");
        assert_eq!(ctx.state().history.undo_len(), 1);
        assert!(ctx.is_dirty());
        assert_eq!(
            ctx.clipboard().expect("剪贴板仍在").models()[0]
                .title
                .as_deref(),
            Some("A_副本"),
            "粘贴只读剪贴板"
        );

        assert!(ctx.undo().expect("撤销应成功"));
        assert_eq!(ctx.doc().models.len(), 1);
        assert_eq!(ctx.selection().models().indices(), &[0]);
        assert!(ctx.redo().expect("重做应成功"));
        assert_eq!(ctx.doc().models.len(), 2);
        assert_eq!(ctx.selection().models().indices(), &[1]);

        ctx.clear_selection();
        assert!(
            !ctx.copy().expect("空选中复制应成功"),
            "无选中时不触碰剪贴板"
        );
        assert_eq!(
            ctx.clipboard().expect("旧剪贴板保留").models()[0]
                .title
                .as_deref(),
            Some("A_副本")
        );

        ctx.reset_doc(DesignerDoc::new_blank());
        assert!(ctx.clipboard().is_none());
        assert!(!ctx.paste().expect("空剪贴板粘贴应成功"));
    }

    #[test]
    fn should_duplicate_in_place_without_changing_clipboard() {
        let mut ctx = context_with(vec![sized("A", 0, 0, 10, 10)]);
        ctx.select_model_only(0);
        ctx.copy().expect("复制应成功");
        let clipboard_before = ctx.clipboard().expect("剪贴板应存在").clone();

        assert!(ctx.duplicate().expect("原位复制应成功"));
        assert_eq!(ctx.doc().models.len(), 2);
        assert_eq!(ctx.selection().models().indices(), &[1]);
        assert_eq!(
            ctx.clipboard(),
            Some(&clipboard_before),
            "原位复制不改剪贴板"
        );
    }

    #[test]
    fn should_restore_paper_selection_through_undo_and_redo() {
        let mut ctx = context_with(vec![text("A")]);
        ctx.select_paper();
        assert!(
            ctx.run_edit(|doc, _| {
                doc.panel.bg_color = Some("#ffffff".to_owned());
                Ok(())
            })
            .expect("面板编辑应成功")
        );
        assert!(ctx.can_undo());

        // 编辑后改选组件，撤销应恢复编辑前纸张选中态。
        ctx.select_model_only(0);
        assert!(ctx.undo().expect("撤销应成功"));
        assert!(ctx.selection().paper());
        assert!(ctx.selection().models().is_empty());
        assert_eq!(ctx.doc().panel.bg_color, None);

        assert!(ctx.redo().expect("重做应成功"));
        assert!(!ctx.selection().paper());
        assert_eq!(ctx.selection().models().indices(), &[0]);
        assert_eq!(ctx.doc().panel.bg_color.as_deref(), Some("#ffffff"));
    }

    #[test]
    fn should_run_edit_once_and_track_dirty_state() {
        let mut ctx = context_with(vec![sized("A", 0, 0, 10, 10)]);
        assert!(
            ctx.run_edit(|doc, _| {
                doc.models[0].left = 5;
                Ok(())
            })
            .expect("编辑应成功")
        );
        assert_eq!(ctx.doc().models[0].left, 5);
        assert_eq!(ctx.state().history.undo_len(), 1);
        assert!(ctx.is_dirty());

        ctx.mark_saved();
        assert!(!ctx.is_dirty());

        assert!(!ctx.run_edit(|_, _| Ok(())).expect("空编辑应成功"));
        assert_eq!(ctx.state().history.undo_len(), 1);
        assert!(!ctx.can_redo());

        assert!(ctx.undo().expect("撤销应成功"));
        assert_eq!(ctx.doc().models[0].left, 0);
        assert!(ctx.is_dirty());
        assert!(ctx.can_redo());
        assert!(ctx.redo().expect("重做应成功"));
        assert_eq!(ctx.doc().models[0].left, 5);
    }

    #[test]
    fn should_commit_positions_as_one_undo_transaction() {
        let mut ctx = context_with(vec![sized("A", 0, 0, 10, 10), sized("B", 20, 0, 10, 10)]);
        ctx.set_model_selection([0, 1]);

        assert!(
            ctx.commit_positions(&[(0, 7, 9), (1, 27, 9)])
                .expect("落位应成功")
        );
        assert_eq!(
            ctx.doc()
                .models
                .iter()
                .map(|model| (model.left, model.top))
                .collect::<Vec<_>>(),
            [(7, 9), (27, 9)]
        );
        assert_eq!(ctx.state().history.undo_len(), 1, "组拖只产生一个撤销项");
        assert_eq!(ctx.selection().models().indices(), &[0, 1]);

        assert!(
            !ctx.commit_positions(&[(9, 1, 1)]).expect("越界落位应成功"),
            "越界下标不产生变化"
        );
        assert_eq!(ctx.state().history.undo_len(), 1);

        assert!(ctx.undo().expect("撤销应成功"));
        assert_eq!(
            ctx.doc()
                .models
                .iter()
                .map(|model| (model.left, model.top))
                .collect::<Vec<_>>(),
            [(0, 0), (20, 0)]
        );
    }

    #[test]
    fn should_bridge_resize_rotate_and_nudge_commands() {
        let start = sized("A", 10, 10, 10, 10);
        let mut ctx = context_with(vec![start.clone()]);
        ctx.select_model_only(0);

        assert!(
            ctx.resize_focus(&start, Handle::SE, 5.5, 3.0)
                .expect("缩放应成功")
        );
        assert_eq!(
            (ctx.doc().models[0].width, ctx.doc().models[0].height),
            (16, 13)
        );
        assert_eq!(ctx.doc().models[0].left, 10);
        assert_eq!(ctx.state().history.undo_len(), 1);

        assert!(ctx.rotate_focus(90).expect("旋转应成功"));
        assert_eq!(ctx.doc().models[0].rotate, 90);

        ctx.undo().expect("撤销旋转应成功");
        assert_eq!(ctx.doc().models[0].rotate, 0);

        assert!(ctx.nudge(1, 2).expect("微移应成功"));
        assert_eq!(
            (ctx.doc().models[0].left, ctx.doc().models[0].top),
            (11, 12)
        );

        for _ in 0..80 {
            ctx.nudge(1, 0).expect("微移应成功");
        }
        let bounds = visual_bounds(&ctx.doc().models[0]);
        assert!(bounds.right() <= 60.0 + f32::EPSILON, "微移钳制在纸张内");
    }

    #[test]
    fn should_bridge_z_order_and_alignment_commands() {
        let mut ctx = context_with(vec![
            sized("A", 0, 0, 10, 10),
            sized("B", 20, 0, 10, 10),
            sized("C", 40, 0, 10, 10),
        ]);
        // 对齐以选中集末位为焦点：先选 B 再选 A，A 为基准左缘。
        ctx.set_model_selection([1, 0]);

        assert!(ctx.align(AlignAction::Left).expect("对齐应成功"));
        assert_eq!(ctx.doc().models[1].left, 0);
        assert!(ctx.undo().expect("撤销应成功"));
        assert_eq!(ctx.doc().models[1].left, 20);

        ctx.select_model_only(0);
        assert!(ctx.z_order(ZOrderAction::Top).expect("置顶应成功"));
        assert_eq!(titles(&ctx), ["B", "C", "A"]);
        assert_eq!(ctx.selection().models().indices(), &[2]);
        assert!(ctx.undo().expect("撤销应成功"));
        assert_eq!(titles(&ctx), ["A", "B", "C"]);
        assert_eq!(ctx.selection().models().indices(), &[0]);

        ctx.set_model_selection([0, 2]);
        assert!(ctx.move_by(1, 0).expect("组移动应成功"));
        assert_eq!(ctx.doc().models[2].left, 41);
    }

    #[test]
    fn should_set_paper_geometry_without_undo_entry() {
        let mut ctx = DesignerContext::blank();
        let fired = Rc::new(Cell::new(0_usize));
        let counter = Rc::clone(&fired);
        ctx.add_on_model_updated(move |_model| counter.set(counter.get() + 1));

        assert!(ctx.set_paper_geometry(5, 6, 70, 80));
        assert_eq!(
            (
                ctx.doc().paper.left,
                ctx.doc().paper.top,
                ctx.doc().paper.width,
                ctx.doc().paper.height
            ),
            (5, 6, 70, 80)
        );
        assert_eq!(
            (ctx.doc().panel.paper_width, ctx.doc().panel.paper_height),
            (70.0, 80.0),
            "面板纸张宽高镜像同步"
        );
        assert_eq!(fired.get(), 1);
        assert!(ctx.is_dirty());
        assert!(!ctx.can_undo(), "源画布纸张拖拽/缩放不入撤销栈");

        assert!(!ctx.set_paper_geometry(5, 6, 70, 80), "无变化不通知");
        assert_eq!(fired.get(), 1);
    }

    #[test]
    fn should_reset_document_and_clear_transient_state() {
        let mut ctx = context_with(vec![text("A")]);
        ctx.select_model_only(0);
        ctx.copy().expect("复制应成功");
        ctx.run_edit(|doc, _| {
            doc.models[0].left = 3;
            Ok(())
        })
        .expect("编辑应成功");
        ctx.set_zoom(2.0);
        ctx.set_mode(DesignerMode::View);
        assert!(ctx.can_undo());
        let zoom_events = Rc::new(Cell::new(0_usize));
        let counter = Rc::clone(&zoom_events);
        ctx.add_on_zoom_changed(move || counter.set(counter.get() + 1));

        ctx.reset_doc(DesignerDoc::new_blank());
        assert!(ctx.doc().models.is_empty());
        assert!(ctx.selection().is_empty());
        assert!(ctx.clipboard().is_none());
        assert!(!ctx.can_undo());
        assert!(!ctx.can_redo());
        assert!(!ctx.is_dirty());
        assert_eq!(ctx.zoom(), 1.0, "源每次新建设计器缩放回到 100%");
        assert_eq!(zoom_events.get(), 1, "重置缩放广播缩放变化");
        assert_eq!(ctx.mode(), DesignerMode::View, "详情页模式由 Task 9 保持");
    }

    #[test]
    fn should_set_mode_and_focused_property() {
        let mut ctx = DesignerContext::blank();
        ctx.set_mode(DesignerMode::View);
        assert_eq!(ctx.mode(), DesignerMode::View);
        ctx.set_focused_property(Some("fontSize".to_owned()));
        assert_eq!(ctx.focused_property(), Some("fontSize"));
        ctx.set_focused_property(None);
        assert_eq!(ctx.focused_property(), None);
    }

    #[test]
    fn should_filter_stale_selection_after_edit_closure() {
        let mut ctx = context_with(vec![text("A"), text("B")]);
        ctx.set_model_selection([0, 1]);
        ctx.run_edit(|doc, _| {
            doc.models.pop();
            Ok(())
        })
        .expect("删除应成功");
        assert_eq!(
            ctx.selection().models().indices(),
            &[0],
            "编辑后越界选中被过滤"
        );
    }

    #[test]
    fn should_expose_selection_focus_helpers() {
        let mut ctx = context_with(vec![text("A"), text("B")]);
        let selection = DesignerSelection::new();
        assert!(selection.is_empty());
        assert_eq!(selection.focus(), None);
        assert_eq!(selection.count(), 0);

        ctx.set_model_selection([1, 0]);
        assert_eq!(ctx.selection().focus(), Some(SelectionFocus::Model(0)));
        assert_eq!(ctx.selection().focus_model(), Some(0));
        assert!(ctx.selection().contains_model(1));
    }

    #[test]
    fn should_select_validation_target_for_paper_and_model() {
        use ol_core::print::validate::ValidationTarget;

        let mut ctx = context_with(vec![text("A"), text("B")]);
        assert!(ctx.select_validation_target(ValidationTarget::Model(1)));
        assert_eq!(ctx.selection().models().indices(), &[1]);
        assert!(!ctx.selection().paper());
        // 同一下标重复选中无变化。
        assert!(!ctx.select_validation_target(ValidationTarget::Model(1)));
        assert!(ctx.select_validation_target(ValidationTarget::Paper));
        assert!(ctx.selection().paper());
        assert!(ctx.selection().models().is_empty());
        // 越界下标清空组件选中（纸张选中同时取消）。
        assert!(ctx.select_validation_target(ValidationTarget::Model(9)));
        assert!(!ctx.selection().paper());
        assert!(ctx.selection().models().is_empty());
    }
}
