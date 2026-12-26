//! 设计器编辑命令：选中集、剪贴板、复制/粘贴/原位复制、删除、微移、拖拽落位、
//! 层级调整、批量对齐与缩放/旋转编辑。
//!
//! 核心逻辑：所有命令只操作 [`DesignerDoc`] 与 [`Selection`]，不依赖任何界面框架；
//! 会修改文档的命令统一经 [`crate::designer::history::run_edit`] 提交为一次撤销事务，
//! 命令在修改前完成全部可失败步骤（深拷贝、参数校验），失败时文档保持不变且不压栈。
//! 复制/粘贴与源设计器一致使用 JSON 深拷贝，剪贴板持有与文档完全独立的模型副本。
//!
//! 设计意图：命令返回 `Result<bool, AppError>`，`bool` 表示文档是否实际变化并产生
//! 撤销项；界面层据此决定是否重绘，测试据此锁定无操作语义（纸张不参与、空选中不压栈）。

use std::mem::take;

use ol_core::error::AppError;
use ol_core::javacompat::floatdec::java_round;
use ol_core::print::model::PrintModel;

use super::geometry::{self, Handle};
use super::history::{UndoStack, run_edit};
use super::model::DesignerDoc;

/// 粘贴与原位复制的固定偏移（毫米）：保证副本可预测地落在原件右下方。
pub const PASTE_OFFSET_MM: i32 = 2;

/// 复制副本的标题后缀。
pub const COPY_SUFFIX: &str = "_副本";

/// 纸张组件的分类词汇：不参与复制/删除/层级/对齐等编辑命令。
const PAPER_CLASSIFY: &str = "paper";

/// 剪贴板深拷贝失败提示前缀（内部诊断，不直接展示）。
const CLIPBOARD_ERROR_PREFIX: &str = "剪贴板复制失败：";

/// 有序选中集：组件在模型列表中的下标，顺序即选择先后，末位为焦点。
///
/// 纸张不在选中集内（纸张属性由独立状态承接）；所有写入方法都校验下标范围并去重，
/// 保证命令与撤销快照看到的选中项始终有效。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    /// 选中的组件下标（按选择顺序，不含重复）。
    indices: Vec<usize>,
}

impl Selection {
    /// 创建空选中集。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回选中下标切片（按选择顺序）。
    pub fn indices(&self) -> &[usize] {
        &self.indices
    }

    /// 返回焦点组件下标（选中集末位）；空选中返回 `None`。
    pub fn focus(&self) -> Option<usize> {
        self.indices.last().copied()
    }

    /// 返回选中组件数量。
    pub fn len(&self) -> usize {
        self.indices.len()
    }

    /// 判断选中集是否为空。
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    /// 判断指定下标是否已选中。
    ///
    /// 形参 `index`：组件在模型列表中的下标。
    pub fn contains(&self, index: usize) -> bool {
        self.indices.contains(&index)
    }

    /// 清空选中集。
    pub fn clear(&mut self) {
        self.indices.clear();
    }

    /// 单选指定组件；下标越界时清空选中。
    ///
    /// 形参 `index`：组件在模型列表中的下标；
    /// 形参 `model_count`：当前模型总数（用于越界过滤）。
    pub fn select_only(&mut self, index: usize, model_count: usize) {
        self.indices.clear();
        if index < model_count {
            self.indices.push(index);
        }
    }

    /// 切换指定组件的选中状态：已选中移出，未选中追加为末位焦点。
    ///
    /// 形参 `index`：组件在模型列表中的下标；
    /// 形参 `model_count`：当前模型总数（越界下标忽略）。
    pub fn toggle(&mut self, index: usize, model_count: usize) {
        if index >= model_count {
            return;
        }
        if let Some(position) = self.indices.iter().position(|&current| current == index) {
            self.indices.remove(position);
        } else {
            self.indices.push(index);
        }
    }

    /// 整体替换选中集：过滤越界下标并去重，保持传入顺序。
    ///
    /// 形参 `indices`：新的选中下标序列（按选择顺序）；
    /// 形参 `model_count`：当前模型总数（用于越界过滤）。
    pub fn set<I>(&mut self, indices: I, model_count: usize)
    where
        I: IntoIterator<Item = usize>,
    {
        self.indices.clear();
        for index in indices {
            if index < model_count && !self.indices.contains(&index) {
                self.indices.push(index);
            }
        }
    }
}

/// 剪贴板：与文档完全独立的组件深拷贝列表（不含纸张）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Clipboard {
    /// 剪贴板组件（JSON 深拷贝，标题已固化副本后缀）。
    models: Vec<PrintModel>,
}

impl Clipboard {
    /// 用给定组件创建剪贴板。
    ///
    /// 形参 `models`：剪贴板组件（调用方负责与文档解除引用，通常来自复制命令）。
    pub fn new(models: Vec<PrintModel>) -> Self {
        Self { models }
    }

    /// 返回剪贴板组件切片。
    pub fn models(&self) -> &[PrintModel] {
        &self.models
    }

    /// 判断剪贴板是否为空。
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    /// 深拷贝剪贴板组件，供粘贴时生成与剪贴板独立的副本。
    fn deep_copy(&self) -> Result<Vec<PrintModel>, AppError> {
        deep_copy_models(&self.models)
    }
}

/// 层级调整动作：置顶、上移一层、下移一层、置底。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZOrderAction {
    /// 焦点组件移到最顶层。
    Top,
    /// 焦点组件上移一层。
    Up,
    /// 焦点组件下移一层。
    Down,
    /// 焦点组件移到最底层。
    Bottom,
}

/// 批量对齐/等尺寸动作：以选中集末位（焦点）为基准。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignAction {
    /// 左缘对齐到焦点左缘。
    Left,
    /// 水平中心对齐到焦点中心。
    HCenter,
    /// 右缘对齐到焦点右缘。
    Right,
    /// 上缘对齐到焦点上缘。
    Top,
    /// 垂直中心对齐到焦点中心。
    VMiddle,
    /// 下缘对齐到焦点下缘。
    Bottom,
    /// 宽度统一为焦点宽度。
    EqualWidth,
    /// 高度统一为焦点高度。
    EqualHeight,
}

/// 复制选中组件到剪贴板：JSON 深拷贝并固化 `_副本` 标题后缀，不入撤销栈。
///
/// 空选中或仅包含纸张/越界下标时返回 `None`，调用方据此保留旧剪贴板内容。
///
/// 形参 `doc`：设计器文档（只读）；
/// 形参 `selection`：当前选中集（按选择顺序复制）。
pub fn copy_selection(
    doc: &DesignerDoc,
    selection: &Selection,
) -> Result<Option<Clipboard>, AppError> {
    let indices = selectable_indices(doc, selection);
    if indices.is_empty() {
        return Ok(None);
    }
    let models: Vec<PrintModel> = indices
        .iter()
        .filter_map(|&index| doc.models.get(index))
        .cloned()
        .collect();
    let copies = deep_copy_with_suffix(&models)?;
    Ok(Some(Clipboard::new(copies)))
}

/// 粘贴剪贴板内容：副本整体 +2mm 后按组视觉包围盒钳制在纸张内，追加到顶层并选中新组件。
///
/// 剪贴板只读，粘贴不会改写其中内容；空剪贴板为无操作。
///
/// 形参 `doc`：设计器文档（写入模型列表）；
/// 形参 `selection`：当前选中集（粘贴后替换为新组件下标）；
/// 形参 `stack`：撤销栈（一次粘贴提交一个撤销项）；
/// 形参 `clipboard`：剪贴板组件（保持不变）。
pub fn paste_clipboard(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    clipboard: &Clipboard,
) -> Result<bool, AppError> {
    if clipboard.is_empty() {
        return Ok(false);
    }
    let copies = clipboard.deep_copy()?;
    paste_models(doc, selection, stack, copies)
}

/// 原位复制选中组件（Ctrl+D）：效果等同「复制 + 粘贴」，但不改动剪贴板。
///
/// 形参 `doc`：设计器文档（写入模型列表）；
/// 形参 `selection`：当前选中集（复制源，完成后替换为新组件下标）；
/// 形参 `stack`：撤销栈（一次原位复制提交一个撤销项）。
pub fn duplicate_in_place(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
) -> Result<bool, AppError> {
    let indices = selectable_indices(doc, selection);
    if indices.is_empty() {
        return Ok(false);
    }
    let models: Vec<PrintModel> = indices
        .iter()
        .filter_map(|&index| doc.models.get(index))
        .cloned()
        .collect();
    let copies = deep_copy_with_suffix(&models)?;
    paste_models(doc, selection, stack, copies)
}

/// 删除选中组件（纸张不参与），整批删除作为一次撤销事务。
///
/// 形参 `doc`：设计器文档（移除组件）；
/// 形参 `selection`：当前选中集（删除后移除对应下标并按剩余模型重映射）；
/// 形参 `stack`：撤销栈（一次删除提交一个撤销项）。
pub fn delete_selection(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
) -> Result<bool, AppError> {
    let removed = selectable_indices(doc, selection);
    if removed.is_empty() {
        return Ok(false);
    }
    run_edit(doc, selection, stack, move |doc, selection| {
        let mut kept = Vec::with_capacity(doc.models.len());
        for (index, model) in take(&mut doc.models).into_iter().enumerate() {
            if !removed.contains(&index) {
                kept.push(model);
            }
        }
        doc.models = kept;
        let remaining = remap_after_removal(selection.indices(), &removed);
        selection.set(remaining, doc.models.len());
        Ok(())
    })
}

/// 按毫米增量微移选中组件：逐组件按视觉盒钳制在纸张内。
///
/// 与源设计器一致，每个组件独立钳制（不是组包围盒），旋转组件按枢轴偏移反解整数坐标。
///
/// 形参 `doc`：设计器文档（写入组件坐标）；
/// 形参 `selection`：当前选中集；
/// 形参 `stack`：撤销栈（一次微移提交一个撤销项）；
/// 形参 `dx`：水平增量（毫米，正右负左）；
/// 形参 `dy`：垂直增量（毫米，正下负上）。
pub fn nudge_selection(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    dx: i32,
    dy: i32,
) -> Result<bool, AppError> {
    let indices = selectable_indices(doc, selection);
    if indices.is_empty() {
        return Ok(false);
    }
    let paper_w = doc.paper.width as f32;
    let paper_h = doc.paper.height as f32;
    run_edit(doc, selection, stack, move |doc, _| {
        for index in indices {
            if let Some(model) = doc.models.get_mut(index) {
                model.left = model.left.saturating_add(dx);
                model.top = model.top.saturating_add(dy);
                geometry::clamp_to_paper(model, paper_w, paper_h);
            }
        }
        Ok(())
    })
}

/// 按毫米增量整体移动选中组件（拖拽落位）：按组视觉包围盒钳制后对每个成员施加同一整数步进。
///
/// 调用方应在拖拽结束时以「相对当前位置的剩余位移」调用一次，保证一次拖拽只产生一个撤销项。
///
/// 形参 `doc`：设计器文档（写入组件坐标）；
/// 形参 `selection`：当前选中集；
/// 形参 `stack`：撤销栈（一次拖拽提交一个撤销项）；
/// 形参 `dx`：期望水平步进（毫米）；
/// 形参 `dy`：期望垂直步进（毫米）。
pub fn move_selection(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    dx: i32,
    dy: i32,
) -> Result<bool, AppError> {
    let indices = selectable_indices(doc, selection);
    if indices.is_empty() {
        return Ok(false);
    }
    let paper_w = doc.paper.width as f32;
    let paper_h = doc.paper.height as f32;
    run_edit(doc, selection, stack, move |doc, _| {
        geometry::move_models(&mut doc.models, &indices, dx, dy, paper_w, paper_h);
        Ok(())
    })
}

/// 调整焦点组件的绘制层级：置顶/上移/下移/置底，只移动选中集末位组件。
///
/// 与源设计器一致，多选时只有焦点组件换层，其余选中项随列表重映射保持选中；
/// 已处于边界或到达目标位次时不产生撤销项。
///
/// 形参 `doc`：设计器文档（重排组件列表）；
/// 形参 `selection`：当前选中集（焦点层位变化后按下标重映射）；
/// 形参 `stack`：撤销栈（一次层级调整提交一个撤销项）；
/// 形参 `action`：层级调整动作。
pub fn z_order(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    action: ZOrderAction,
) -> Result<bool, AppError> {
    let Some(focus) = selection.focus() else {
        return Ok(false);
    };
    let Some(model) = doc.models.get(focus) else {
        return Ok(false);
    };
    if is_paper(model) {
        return Ok(false);
    }
    let to = match action {
        ZOrderAction::Top => doc.models.len() - 1,
        ZOrderAction::Up => focus.saturating_add(1),
        ZOrderAction::Down => match focus.checked_sub(1) {
            Some(value) => value,
            None => return Ok(false),
        },
        ZOrderAction::Bottom => 0,
    };
    // 源 moveModel 的位次守卫：目标越界或与原位次相同均为无操作。
    if to >= doc.models.len() || to == focus {
        return Ok(false);
    }
    run_edit(doc, selection, stack, move |doc, selection| {
        let moved = doc.models.remove(focus);
        doc.models.insert(to, moved);
        let remapped = selection
            .indices()
            .iter()
            .copied()
            .map(|index| remap_moved_index(index, focus, to))
            .collect::<Vec<_>>();
        selection.set(remapped, doc.models.len());
        Ok(())
    })
}

/// 批量对齐或统一尺寸：以选中集末位（焦点）为基准，纸张不参与，可对齐组件不足两个时不操作。
///
/// 坐标按 Java `Math.round` 取整；等宽/等高直接取焦点尺寸（源实现无最小尺寸钳制）。
///
/// 形参 `doc`：设计器文档（写入选中组件几何）；
/// 形参 `selection`：当前选中集（末位为焦点）；
/// 形参 `stack`：撤销栈（一次对齐提交一个撤销项）；
/// 形参 `action`：对齐/等尺寸动作。
pub fn align(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    action: AlignAction,
) -> Result<bool, AppError> {
    let targets = selectable_indices(doc, selection);
    if targets.len() < 2 {
        return Ok(false);
    }
    let Some(&focus) = targets.last() else {
        return Ok(false);
    };
    run_edit(doc, selection, stack, move |doc, _| {
        let Some(focal) = doc.models.get(focus) else {
            return Ok(());
        };
        let focal_left = focal.left;
        let focal_top = focal.top;
        let focal_width = focal.width;
        let focal_height = focal.height;
        for index in targets {
            let Some(target) = doc.models.get_mut(index) else {
                continue;
            };
            match action {
                AlignAction::Left => target.left = focal_left,
                AlignAction::HCenter => {
                    let offset =
                        java_round((i64::from(focal_width) - i64::from(target.width)) as f32 / 2.0);
                    target.left = focal_left.saturating_add(offset);
                }
                AlignAction::Right => {
                    target.left = focal_left
                        .saturating_add(focal_width)
                        .saturating_sub(target.width);
                }
                AlignAction::Top => target.top = focal_top,
                AlignAction::VMiddle => {
                    let offset = java_round(
                        (i64::from(focal_height) - i64::from(target.height)) as f32 / 2.0,
                    );
                    target.top = focal_top.saturating_add(offset);
                }
                AlignAction::Bottom => {
                    target.top = focal_top
                        .saturating_add(focal_height)
                        .saturating_sub(target.height);
                }
                AlignAction::EqualWidth => target.width = focal_width,
                AlignAction::EqualHeight => target.height = focal_height,
            }
        }
        Ok(())
    })
}

/// 缩放焦点组件：按拖拽起点几何快照与累计位移计算新盒并写回文档。
///
/// 与源缩放柄一致，只作用于焦点组件（缩放柄按组件绘制）；一次拖拽结束调用一次，
/// 提交一个撤销项。`start` 必须是按下时的几何快照，否则半毫米取整与对侧锚定会漂移。
/// 画布手势应改用 [`resize_model_at`] 传入按下时捕获的组件下标，避免手势过程中焦点变化。
///
/// 形参 `doc`：设计器文档（写入焦点组件几何）；
/// 形参 `selection`：当前选中集（末位为被缩放组件）；
/// 形参 `stack`：撤销栈（一次缩放提交一个撤销项）；
/// 形参 `start`：按下时的组件几何快照；
/// 形参 `handle`：被拖拽的缩放柄方位；
/// 形参 `dx_mm`：指针水平累计位移（毫米）；
/// 形参 `dy_mm`：指针垂直累计位移（毫米）。
pub fn resize_selection(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    start: &PrintModel,
    handle: Handle,
    dx_mm: f32,
    dy_mm: f32,
) -> Result<bool, AppError> {
    let Some(focus) = selection.focus() else {
        return Ok(false);
    };
    resize_model_at(doc, selection, stack, focus, start, handle, dx_mm, dy_mm)
}

/// 缩放指定下标组件：与 [`resize_selection`] 同一几何算法，但不依赖当前焦点。
///
/// 画布缩放手柄在按下时绑定组件对象（源 `SelectionOverlay` 闭包捕获模型），
/// 手势期间即使选中集被其他视图改动，释放时仍应写回按下时的组件。
///
/// 形参 `doc`：设计器文档（写入目标组件几何）；
/// 形参 `selection`：当前选中集（仅用于撤销快照，不决定目标）；
/// 形参 `stack`：撤销栈（一次缩放提交一个撤销项）；
/// 形参 `index`：目标组件在 `doc.models` 中的下标；
/// 形参 `start`：按下时的组件几何快照；
/// 形参 `handle`：被拖拽的缩放柄方位；
/// 形参 `dx_mm`：指针水平累计位移（毫米）；
/// 形参 `dy_mm`：指针垂直累计位移（毫米）。
// 参数与 resize_selection 对齐并额外传入目标下标；再拆结构体只会把复杂度转嫁给调用方。
#[allow(clippy::too_many_arguments)]
pub fn resize_model_at(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    index: usize,
    start: &PrintModel,
    handle: Handle,
    dx_mm: f32,
    dy_mm: f32,
) -> Result<bool, AppError> {
    if doc.models.get(index).is_none() {
        return Ok(false);
    }
    let paper_w = doc.paper.width as f32;
    let paper_h = doc.paper.height as f32;
    let mut resized = start.clone();
    geometry::resize_model(&mut resized, handle, dx_mm, dy_mm, paper_w, paper_h);
    run_edit(doc, selection, stack, move |doc, _| {
        if let Some(model) = doc.models.get_mut(index) {
            model.left = resized.left;
            model.top = resized.top;
            model.width = resized.width;
            model.height = resized.height;
            model.rotate = resized.rotate;
        }
        Ok(())
    })
}

/// 旋转焦点组件：只改写 `rotate`，保持 left/top 不变（与源属性面板的旋转语义一致）。
///
/// 形参 `doc`：设计器文档（写入焦点组件旋转角）；
/// 形参 `selection`：当前选中集（末位为被旋转组件）；
/// 形参 `stack`：撤销栈（一次旋转提交一个撤销项）；
/// 形参 `new_rotate`：新的旋转角（度）。
pub fn rotate_selection(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    new_rotate: i32,
) -> Result<bool, AppError> {
    let Some(focus) = selection.focus() else {
        return Ok(false);
    };
    if doc.models.get(focus).is_none() {
        return Ok(false);
    }
    run_edit(doc, selection, stack, move |doc, _| {
        if let Some(model) = doc.models.get_mut(focus) {
            model.rotate = new_rotate;
        }
        Ok(())
    })
}

/// 把已深拷贝的组件粘贴进文档：整体 +2mm、组包围盒钳制、追加到顶层并选中新组件。
///
/// 形参 `doc`：设计器文档（追加组件）；
/// 形参 `selection`：当前选中集（替换为新组件下标）；
/// 形参 `stack`：撤销栈（一次粘贴提交一个撤销项）；
/// 形参 `copies`：与剪贴板/原组件完全独立的待粘贴副本。
fn paste_models(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    mut copies: Vec<PrintModel>,
) -> Result<bool, AppError> {
    let count = copies.len();
    if count == 0 {
        return Ok(false);
    }
    for copy in &mut copies {
        copy.left = copy.left.saturating_add(PASTE_OFFSET_MM);
        copy.top = copy.top.saturating_add(PASTE_OFFSET_MM);
    }
    // 组视觉包围盒整体平移回纸张：多选粘贴保持相对位置，旋转由视觉盒自动处理。
    clamp_pasted_group(&mut copies, doc.paper.width, doc.paper.height);
    let start = doc.models.len();
    run_edit(doc, selection, stack, move |doc, selection| {
        doc.models.extend(copies);
        selection.set(start..start + count, doc.models.len());
        Ok(())
    })
}

/// 按组视觉包围盒把粘贴副本整体平移进纸张。
///
/// 与源 `DesignerCommands.clampGroup` 逐行一致：超右/下界时左移/上移、超左/上界时右移/
/// 下移；组比纸张还大时贴左上。所有组件共享同一整数位移，旋转由视觉盒自动处理。
///
/// 形参 `models`：参与钳制的粘贴副本（已应用粘贴偏移）；
/// 形参 `paper_w`：纸张宽度（毫米）；
/// 形参 `paper_h`：纸张高度（毫米）。
fn clamp_pasted_group(models: &mut [PrintModel], paper_w: i32, paper_h: i32) {
    let members: Vec<usize> = (0..models.len()).collect();
    let Some(bounds) = geometry::group_bounds(models, &members) else {
        return;
    };
    let dx = group_shift_mm(bounds.left, bounds.right(), paper_w);
    let dy = group_shift_mm(bounds.top, bounds.bottom(), paper_h);
    if dx == 0 && dy == 0 {
        return;
    }
    for model in models {
        model.left = model.left.saturating_add(dx);
        model.top = model.top.saturating_add(dy);
    }
}

/// 计算组整体平移量（毫米）：优先保证视觉盒不越出纸张边界。
///
/// 与源 `groupShiftMm` 一致：组比纸张还大或已越出左/上界时贴左上，避免把组推向另一侧。
///
/// 形参 `min_edge`：组视觉盒最小边（左或上，毫米）；
/// 形参 `max_edge`：组视觉盒最大边（右或下，毫米）；
/// 形参 `bound`：纸张宽或高（毫米）。
fn group_shift_mm(min_edge: f32, max_edge: f32, bound: i32) -> i32 {
    let bound_mm = bound as f32;
    if max_edge - min_edge > bound_mm || min_edge < 0.0 {
        return round_shift(-min_edge);
    }
    if max_edge > bound_mm {
        return round_shift(bound_mm - max_edge);
    }
    0
}

/// 组位移取整：负向（左/上修正）向下取整、正向（右/下修正）向上取整，
/// 保证四分之一转产生的半毫米视觉偏移不会越出纸张。
///
/// 形参 `delta`：期望平移量（毫米）。
fn round_shift(delta: f32) -> i32 {
    if delta < 0.0 {
        delta.floor() as i32
    } else {
        delta.ceil() as i32
    }
}

/// 深拷贝组件列表：JSON round-trip 生成完全独立的模型（`extProps` 映射不共享引用）。
///
/// 形参 `models`：待复制组件。
fn deep_copy_models(models: &[PrintModel]) -> Result<Vec<PrintModel>, AppError> {
    if models.is_empty() {
        return Ok(Vec::new());
    }
    let json = serde_json::to_string(models)
        .map_err(|error| AppError::internal(format!("{CLIPBOARD_ERROR_PREFIX}{error}")))?;
    serde_json::from_str(&json)
        .map_err(|error| AppError::internal(format!("{CLIPBOARD_ERROR_PREFIX}{error}")))
}

/// 深拷贝组件并固化副本标题：原名 + `_副本`，原名为 null 时仅用后缀。
///
/// 形参 `models`：待复制组件。
fn deep_copy_with_suffix(models: &[PrintModel]) -> Result<Vec<PrintModel>, AppError> {
    let mut copies = deep_copy_models(models)?;
    for copy in &mut copies {
        copy.title = Some(match copy.title.take() {
            Some(title) => format!("{title}{COPY_SUFFIX}"),
            None => COPY_SUFFIX.to_owned(),
        });
    }
    Ok(copies)
}

/// 过滤可参与编辑命令的选中项：剔除越界下标与纸张组件，保持选择顺序。
///
/// 形参 `doc`：设计器文档；
/// 形参 `selection`：当前选中集。
fn selectable_indices(doc: &DesignerDoc, selection: &Selection) -> Vec<usize> {
    selection
        .indices()
        .iter()
        .copied()
        .filter(|&index| doc.models.get(index).is_some_and(|model| !is_paper(model)))
        .collect()
}

/// 判断组件是否为纸张：按 classify 标记识别。
///
/// 形参 `model`：待判断组件。
fn is_paper(model: &PrintModel) -> bool {
    model.classify.as_deref() == Some(PAPER_CLASSIFY)
}

/// 计算组件从 `from` 位次移动到 `to` 位次后的新下标。
///
/// `from < to` 时区间 `(from, to]` 的下标前移一位；`from > to` 时区间 `[to, from)`
/// 的下标后移一位；其他下标不变。用于层级调整后保持选中集指向同一批组件。
///
/// 形参 `index`：待重映射的旧下标；
/// 形参 `from`：被移动组件的旧位次；
/// 形参 `to`：被移动组件的新位次。
fn remap_moved_index(index: usize, from: usize, to: usize) -> usize {
    if index == from {
        to
    } else if from < to && index > from && index <= to {
        index - 1
    } else if from > to && index >= to && index < from {
        index + 1
    } else {
        index
    }
}

/// 计算删除若干组件后剩余选中项的新下标（保持选择顺序）。
///
/// 形参 `indices`：原选中下标；
/// 形参 `removed`：被删除的组件下标。
fn remap_after_removal(indices: &[usize], removed: &[usize]) -> Vec<usize> {
    indices
        .iter()
        .filter(|index| !removed.contains(index))
        .map(|&index| index - removed.iter().filter(|&&removed| removed < index).count())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ol_core::print::model::{PrintModel, PrintPanel};

    use super::{
        AlignAction, Clipboard, Selection, ZOrderAction, align, copy_selection, delete_selection,
        duplicate_in_place, move_selection, nudge_selection, paste_clipboard, resize_selection,
        rotate_selection, z_order,
    };
    use crate::designer::geometry::{Handle, visual_bounds};
    use crate::designer::history::UndoStack;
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

    /// 构造选中集（过滤越界并去重）。
    ///
    /// 形参 `indices`：选中的组件下标（按选择顺序）；
    /// 形参 `model_count`：组件总数。
    fn select(indices: &[usize], model_count: usize) -> Selection {
        let mut selection = Selection::new();
        selection.set(indices.iter().copied(), model_count);
        selection
    }

    /// 列表标题视图，便于断言层级与选中身份。
    ///
    /// 形参 `doc`：设计器文档。
    fn titles(doc: &DesignerDoc) -> Vec<&str> {
        doc.models
            .iter()
            .map(|model| model.title.as_deref().unwrap_or_default())
            .collect()
    }

    /// 执行一次批量对齐并返回三个组件（a、b、焦点）的最终状态。
    ///
    /// 形参 `action`：对齐动作；
    /// 形参 `a`：组件 a；
    /// 形参 `b`：组件 b；
    /// 形参 `focal`：焦点组件（选中列表末位）。
    fn align_three(
        action: AlignAction,
        a: PrintModel,
        b: PrintModel,
        focal: PrintModel,
    ) -> (PrintModel, PrintModel, PrintModel) {
        let mut doc = doc_with(vec![a, b, focal], 60, 40);
        let mut selection = select(&[0, 1, 2], 3);
        let mut stack = UndoStack::new();
        align(&mut doc, &mut selection, &mut stack, action).expect("对齐应成功");
        let mut models = doc.models.into_iter();
        (
            models.next().expect("组件 a"),
            models.next().expect("组件 b"),
            models.next().expect("焦点组件"),
        )
    }

    #[test]
    fn should_manage_ordered_selection_and_focus() {
        let mut selection = Selection::new();
        assert!(selection.is_empty());
        assert_eq!(selection.focus(), None);

        selection.toggle(1, 3);
        selection.toggle(0, 3);
        assert_eq!(selection.indices().to_vec(), vec![1, 0]);
        assert_eq!(selection.focus(), Some(0), "末位选中为焦点");
        assert!(selection.contains(0));

        selection.toggle(1, 3);
        assert_eq!(selection.indices().to_vec(), vec![0], "再次切换移出选中集");

        selection.toggle(5, 3);
        assert_eq!(
            selection.indices().to_vec(),
            vec![0],
            "越界下标不进入选中集"
        );

        selection.select_only(2, 3);
        assert_eq!(selection.indices().to_vec(), vec![2]);
        selection.select_only(9, 3);
        assert!(selection.is_empty(), "越界单选清空选中");

        selection.set([2, 0, 2, 7], 3);
        assert_eq!(
            selection.indices().to_vec(),
            vec![2, 0],
            "set 去重并过滤越界，保持选择顺序"
        );
        selection.clear();
        assert_eq!(selection.focus(), None);
    }

    #[test]
    fn should_deep_copy_selection_with_suffix_and_keep_selection_order() {
        let mut a = sized("A", 1, 2, 10, 10);
        a.ext_props = Some(BTreeMap::from([("k".to_owned(), "v".to_owned())]));
        let b = text("B");
        let mut doc = doc_with(vec![a, b], 60, 40);
        let selection = select(&[1, 0], 2);

        let clipboard = copy_selection(&doc, &selection)
            .expect("复制应成功")
            .expect("应有可复制组件");
        assert_eq!(clipboard.models().len(), 2);
        assert_eq!(clipboard.models()[0].title.as_deref(), Some("B_副本"));
        assert_eq!(clipboard.models()[1].title.as_deref(), Some("A_副本"));

        // JSON 深拷贝：修改原组件（含 extProps 映射）不得串改剪贴板。
        doc.models[0].title = Some("changed".to_owned());
        doc.models[0].ext_props = None;
        assert_eq!(clipboard.models()[1].title.as_deref(), Some("A_副本"));
        assert_eq!(
            clipboard.models()[1]
                .ext_props
                .as_ref()
                .and_then(|props| props.get("k"))
                .map(String::as_str),
            Some("v")
        );
    }

    #[test]
    fn should_return_no_clipboard_when_nothing_copyable() {
        let paper_classified = PrintModel {
            classify: Some("paper".to_owned()),
            ..PrintModel::default()
        };
        let doc = doc_with(vec![paper_classified, text("A")], 60, 40);

        assert!(
            copy_selection(&doc, &Selection::new())
                .expect("空选中复制应成功")
                .is_none()
        );
        assert!(
            copy_selection(&doc, &select(&[0], 2))
                .expect("仅纸张复制应成功")
                .is_none(),
            "纸张不参与复制"
        );
        assert!(
            copy_selection(&doc, &select(&[9], 2))
                .expect("越界选中复制应成功")
                .is_none(),
            "越界下标被过滤"
        );
    }

    #[test]
    fn should_use_suffix_only_when_copying_null_title() {
        let mut model = text("ignored");
        model.title = None;
        let doc = doc_with(vec![model], 60, 40);
        let clipboard = copy_selection(&doc, &select(&[0], 1))
            .expect("复制应成功")
            .expect("应有可复制组件");
        assert_eq!(clipboard.models()[0].title.as_deref(), Some("_副本"));
    }

    #[test]
    fn should_paste_with_offset_clamp_and_select_new_models() {
        let mut doc = doc_with(vec![sized("A", 15, 15, 10, 10)], 20, 20);
        let mut selection = select(&[0], 1);
        let clipboard = copy_selection(&doc, &selection)
            .expect("复制应成功")
            .expect("应有可复制组件");
        let mut stack = UndoStack::new();

        let changed =
            paste_clipboard(&mut doc, &mut selection, &mut stack, &clipboard).expect("粘贴应成功");
        assert!(changed);
        assert_eq!(doc.models.len(), 2);
        let pasted = &doc.models[1];
        assert_eq!(
            (pasted.left, pasted.top),
            (10, 10),
            "+2mm 后右/下越界，组包围盒整体钳回纸张"
        );
        assert_eq!(pasted.title.as_deref(), Some("A_副本"));
        assert_eq!(selection.indices().to_vec(), vec![1], "粘贴后选中新组件");
        assert!(stack.can_undo());

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!(doc.models.len(), 1);
        assert_eq!(selection.indices().to_vec(), vec![0], "撤销恢复粘贴前选中");
        stack.redo(&mut doc, &mut selection).expect("重做应成功");
        assert_eq!(doc.models.len(), 2);
        assert_eq!(selection.indices().to_vec(), vec![1]);
    }

    #[test]
    fn should_preserve_relative_positions_when_clamping_pasted_group() {
        let mut doc = doc_with(
            vec![sized("A", 50, 30, 10, 10), sized("B", 5, 5, 10, 10)],
            60,
            40,
        );
        let mut selection = select(&[0, 1], 2);
        let clipboard = copy_selection(&doc, &selection)
            .expect("复制应成功")
            .expect("应有可复制组件");
        let mut stack = UndoStack::new();

        paste_clipboard(&mut doc, &mut selection, &mut stack, &clipboard).expect("粘贴应成功");

        let pasted_a = &doc.models[2];
        let pasted_b = &doc.models[3];
        // +2mm 后组右/下缘越界：整组左移/上移 2mm，相对间距不变。
        assert_eq!((pasted_a.left, pasted_a.top), (50, 30));
        assert_eq!((pasted_b.left, pasted_b.top), (5, 5));
        assert_eq!(pasted_a.left - pasted_b.left, 45);
        assert_eq!(pasted_a.top - pasted_b.top, 25);
        assert_eq!(selection.indices().to_vec(), vec![2, 3]);
    }

    #[test]
    fn should_keep_clipboard_unchanged_when_pasting_twice() {
        let mut doc = doc_with(vec![sized("A", 0, 0, 10, 10)], 60, 40);
        let mut selection = select(&[0], 1);
        let clipboard = copy_selection(&doc, &selection)
            .expect("复制应成功")
            .expect("应有可复制组件");
        let before = clipboard.clone();
        let mut stack = UndoStack::new();

        paste_clipboard(&mut doc, &mut selection, &mut stack, &clipboard).expect("第一次粘贴");
        paste_clipboard(&mut doc, &mut selection, &mut stack, &clipboard).expect("第二次粘贴");

        assert_eq!(clipboard, before, "粘贴只读剪贴板，不改写其内容");
        assert_eq!(doc.models.len(), 3);
        assert_eq!(doc.models[1].title.as_deref(), Some("A_副本"));
        assert_eq!(doc.models[2].title.as_deref(), Some("A_副本"));
        assert_eq!((doc.models[1].left, doc.models[1].top), (2, 2));
        assert_eq!((doc.models[2].left, doc.models[2].top), (2, 2));
        assert_eq!(selection.indices().to_vec(), vec![2]);
    }

    #[test]
    fn should_ignore_paste_when_clipboard_empty() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();
        let changed = paste_clipboard(
            &mut doc,
            &mut selection,
            &mut stack,
            &Clipboard::new(Vec::new()),
        )
        .expect("空剪贴板粘贴应成功");
        assert!(!changed);
        assert_eq!(doc.models.len(), 1);
        assert_eq!(selection.indices().to_vec(), vec![0]);
        assert!(!stack.can_undo());
    }

    #[test]
    fn should_clamp_pasted_group_by_visual_bounds() {
        let mut rotated = sized("A", 0, 0, 30, 10);
        rotated.rotate = 90;
        let mut doc = doc_with(vec![rotated], 20, 20);
        let mut selection = select(&[0], 1);
        let clipboard = copy_selection(&doc, &selection)
            .expect("复制应成功")
            .expect("应有可复制组件");
        let mut stack = UndoStack::new();
        paste_clipboard(&mut doc, &mut selection, &mut stack, &clipboard).expect("粘贴应成功");

        let pasted = &doc.models[1];
        // 旋转 90 后视觉盒 10×30：高于纸张时贴顶，+2mm 造成的右缘越界再左移 2mm。
        assert_eq!((pasted.left, pasted.top), (0, 10));
        let bounds = visual_bounds(pasted);
        assert_eq!(bounds.top, 0.0);
        assert_eq!(bounds.right(), 20.0);
    }

    #[test]
    fn should_snap_pasted_group_left_when_already_outside() {
        // 原件已越出纸张左缘：+2mm 后组左缘仍为负，整组右移贴左（源 groupShiftMm 首分支）。
        let mut doc = doc_with(vec![sized("A", -5, 0, 10, 10)], 20, 20);
        let mut selection = select(&[0], 1);
        let clipboard = copy_selection(&doc, &selection)
            .expect("复制应成功")
            .expect("应有可复制组件");
        let mut stack = UndoStack::new();
        paste_clipboard(&mut doc, &mut selection, &mut stack, &clipboard).expect("粘贴应成功");

        assert_eq!((doc.models[1].left, doc.models[1].top), (0, 2));
    }

    #[test]
    fn should_use_source_group_shift_rounding_when_pasting() {
        let mut rotated = sized("A", 0, 0, 21, 10);
        rotated.rotate = 90;
        // 纸张宽 9mm 小于旋转后视觉宽 10mm，且组左缘为半毫米（7.5mm）：
        // 源 groupShiftMm 对负位移向下取整 → floor(-7.5) = -8，模型 left = 2 - 8 = -6。
        let mut doc = doc_with(vec![rotated], 9, 40);
        let mut selection = select(&[0], 1);
        let clipboard = copy_selection(&doc, &selection)
            .expect("复制应成功")
            .expect("应有可复制组件");
        let mut stack = UndoStack::new();
        paste_clipboard(&mut doc, &mut selection, &mut stack, &clipboard).expect("粘贴应成功");

        assert_eq!((doc.models[1].left, doc.models[1].top), (-6, 6));
    }

    #[test]
    fn should_keep_source_z_index_when_pasting() {
        let mut model = text("A");
        model.z_index = 7;
        let mut doc = doc_with(vec![model], 60, 40);
        let mut selection = select(&[0], 1);
        let clipboard = copy_selection(&doc, &selection)
            .expect("复制应成功")
            .expect("应有可复制组件");
        let mut stack = UndoStack::new();
        paste_clipboard(&mut doc, &mut selection, &mut stack, &clipboard).expect("粘贴应成功");
        assert_eq!(
            doc.models[1].z_index, 7,
            "粘贴不改写副本 zIndex，交由保存重排"
        );
    }

    #[test]
    fn should_duplicate_in_place_without_changing_clipboard() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let clipboard = copy_selection(&doc, &selection)
            .expect("复制应成功")
            .expect("应有可复制组件");
        let before = clipboard.clone();
        let mut stack = UndoStack::new();

        let changed =
            duplicate_in_place(&mut doc, &mut selection, &mut stack).expect("原位复制应成功");
        assert!(changed);
        assert_eq!(doc.models.len(), 2);
        assert_eq!(doc.models[1].title.as_deref(), Some("A_副本"));
        assert_eq!((doc.models[1].left, doc.models[1].top), (2, 2));
        assert_eq!(clipboard, before, "原位复制不改剪贴板");
        assert_eq!(selection.indices().to_vec(), vec![1]);
        assert!(stack.can_undo());
    }

    #[test]
    fn should_duplicate_null_title_with_suffix_only() {
        let mut model = text("ignored");
        model.title = None;
        let mut doc = doc_with(vec![model], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();
        duplicate_in_place(&mut doc, &mut selection, &mut stack).expect("原位复制应成功");
        assert_eq!(doc.models[1].title.as_deref(), Some("_副本"));
    }

    #[test]
    fn should_delete_selection_and_restore_with_undo() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let paper_before = doc.paper.clone();
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();

        assert!(delete_selection(&mut doc, &mut selection, &mut stack).expect("删除应成功"));
        assert!(doc.models.is_empty());
        assert!(selection.is_empty());
        assert!(stack.can_undo());
        assert_eq!(doc.paper, paper_before, "删除不触碰纸张");

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!(doc.models.len(), 1);
        assert_eq!(doc.models[0].title.as_deref(), Some("A"));
        assert_eq!(selection.indices().to_vec(), vec![0], "撤销恢复删除前选中");
    }

    #[test]
    fn should_skip_paper_classified_models_when_deleting() {
        let paper_classified = PrintModel {
            classify: Some("paper".to_owned()),
            ..PrintModel::default()
        };
        let mut doc = doc_with(vec![paper_classified, text("A")], 60, 40);
        let mut selection = select(&[0, 1], 2);
        let mut stack = UndoStack::new();

        delete_selection(&mut doc, &mut selection, &mut stack).expect("删除应成功");

        assert_eq!(doc.models.len(), 1);
        assert_eq!(doc.models[0].classify.as_deref(), Some("paper"));
        assert_eq!(
            selection.indices().to_vec(),
            vec![0],
            "未删除的选中项保持选中（下标重映射）"
        );
    }

    #[test]
    fn should_not_delete_when_nothing_selectable() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = Selection::new();
        let mut stack = UndoStack::new();
        assert!(!delete_selection(&mut doc, &mut selection, &mut stack).expect("删除应成功"));
        assert_eq!(doc.models.len(), 1);
        assert!(!stack.can_undo(), "无操作不入撤销栈");
    }

    #[test]
    fn should_nudge_and_clamp_within_paper() {
        let mut doc = doc_with(vec![sized("A", 0, 18, 10, 10)], 20, 20);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();

        assert!(nudge_selection(&mut doc, &mut selection, &mut stack, -1, 5).expect("微移应成功"));
        assert_eq!((doc.models[0].left, doc.models[0].top), (0, 10));
        assert!(stack.can_undo());

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!((doc.models[0].left, doc.models[0].top), (0, 18));
    }

    #[test]
    fn should_nudge_each_selected_component_independently() {
        let mut doc = doc_with(
            vec![sized("A", 15, 0, 10, 10), sized("B", 0, 0, 10, 10)],
            20,
            20,
        );
        let mut selection = select(&[0, 1], 2);
        let mut stack = UndoStack::new();

        nudge_selection(&mut doc, &mut selection, &mut stack, -5, 0).expect("微移应成功");

        assert_eq!(doc.models[0].left, 10, "组件 A 独立左移 5mm");
        assert_eq!(doc.models[1].left, 0, "组件 B 独立钳制在纸张左缘");
    }

    #[test]
    fn should_clamp_nudge_by_visual_box_for_rotated_component() {
        let mut rotated = sized("A", 10, 10, 30, 10);
        rotated.rotate = 90;
        let mut doc = doc_with(vec![rotated], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();

        nudge_selection(&mut doc, &mut selection, &mut stack, -100, -100).expect("微移应成功");

        assert_eq!((doc.models[0].left, doc.models[0].top), (-10, 10));
        let bounds = visual_bounds(&doc.models[0]);
        assert_eq!((bounds.left, bounds.top), (0.0, 0.0), "视觉盒贴纸张左上");
    }

    #[test]
    fn should_not_push_when_nudge_is_fully_clamped() {
        let mut doc = doc_with(vec![sized("A", 0, 0, 10, 10)], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();
        assert!(
            !nudge_selection(&mut doc, &mut selection, &mut stack, -1, -1).expect("微移应成功")
        );
        assert!(!stack.can_undo(), "位移被完全钳制时不产生撤销项");
    }

    #[test]
    fn should_move_selection_as_group_and_clamp_to_paper() {
        let mut doc = doc_with(
            vec![sized("A", 5, 5, 10, 10), sized("B", 20, 5, 10, 10)],
            60,
            40,
        );
        let mut selection = select(&[0, 1], 2);
        let mut stack = UndoStack::new();

        assert!(move_selection(&mut doc, &mut selection, &mut stack, 40, 0).expect("组移动应成功"));
        assert_eq!((doc.models[0].left, doc.models[1].left), (35, 50));
        assert_eq!(
            doc.models[1].left + doc.models[1].width,
            60,
            "右缘贴纸张边界"
        );

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!((doc.models[0].left, doc.models[1].left), (5, 20));
    }

    #[test]
    fn should_not_move_when_selection_empty() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = Selection::new();
        let mut stack = UndoStack::new();
        assert!(!move_selection(&mut doc, &mut selection, &mut stack, 5, 5).expect("组移动应成功"));
        assert!(!stack.can_undo());
    }

    #[test]
    fn should_move_focus_to_top_and_bottom() {
        let mut doc = doc_with(vec![text("A"), text("B"), text("C")], 60, 40);
        let mut selection = select(&[0], 3);
        let mut stack = UndoStack::new();

        assert!(
            z_order(&mut doc, &mut selection, &mut stack, ZOrderAction::Top).expect("置顶应成功")
        );
        assert_eq!(titles(&doc), vec!["B", "C", "A"]);
        assert_eq!(
            selection.indices().to_vec(),
            vec![2],
            "选中下标随焦点重映射"
        );

        assert!(
            z_order(&mut doc, &mut selection, &mut stack, ZOrderAction::Bottom)
                .expect("置底应成功")
        );
        assert_eq!(titles(&doc), vec!["A", "B", "C"]);
        assert_eq!(selection.indices().to_vec(), vec![0]);
    }

    #[test]
    fn should_restore_layer_order_and_selection_when_undo() {
        let mut doc = doc_with(vec![text("A"), text("B"), text("C")], 60, 40);
        let mut selection = select(&[0], 3);
        let mut stack = UndoStack::new();

        z_order(&mut doc, &mut selection, &mut stack, ZOrderAction::Top).expect("置顶应成功");
        assert_eq!(titles(&doc), vec!["B", "C", "A"]);

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!(titles(&doc), vec!["A", "B", "C"]);
        assert_eq!(selection.indices().to_vec(), vec![0], "撤销恢复焦点下标");

        stack.redo(&mut doc, &mut selection).expect("重做应成功");
        assert_eq!(titles(&doc), vec!["B", "C", "A"]);
        assert_eq!(selection.indices().to_vec(), vec![2]);
    }

    #[test]
    fn should_swap_adjacent_layers_when_moving_up_and_down() {
        let mut doc = doc_with(vec![text("A"), text("B")], 60, 40);
        let mut selection = select(&[0], 2);
        let mut stack = UndoStack::new();

        z_order(&mut doc, &mut selection, &mut stack, ZOrderAction::Up).expect("上移应成功");
        assert_eq!(titles(&doc), vec!["B", "A"]);
        assert_eq!(selection.indices().to_vec(), vec![1]);

        z_order(&mut doc, &mut selection, &mut stack, ZOrderAction::Down).expect("下移应成功");
        assert_eq!(titles(&doc), vec!["A", "B"]);
        assert_eq!(selection.indices().to_vec(), vec![0]);
    }

    #[test]
    fn should_not_push_when_layer_move_is_at_edge() {
        let mut doc = doc_with(vec![text("A"), text("B")], 60, 40);
        let mut stack = UndoStack::new();

        let mut top = select(&[1], 2);
        assert!(!z_order(&mut doc, &mut top, &mut stack, ZOrderAction::Top).expect("置顶应成功"));
        assert!(!z_order(&mut doc, &mut top, &mut stack, ZOrderAction::Up).expect("上移应成功"));

        let mut bottom = select(&[0], 2);
        assert!(
            !z_order(&mut doc, &mut bottom, &mut stack, ZOrderAction::Bottom).expect("置底应成功")
        );
        assert!(
            !z_order(&mut doc, &mut bottom, &mut stack, ZOrderAction::Down).expect("下移应成功")
        );
        assert!(!stack.can_undo(), "边界层级调整不入撤销栈");
    }

    #[test]
    fn should_move_only_focus_when_multi_selected() {
        let mut doc = doc_with(vec![text("A"), text("B"), text("C")], 60, 40);
        let mut selection = select(&[0, 2], 3);
        let mut stack = UndoStack::new();

        z_order(&mut doc, &mut selection, &mut stack, ZOrderAction::Down).expect("下移应成功");

        assert_eq!(titles(&doc), vec!["A", "C", "B"], "只有焦点组件移动层级");
        assert_eq!(selection.indices().to_vec(), vec![0, 1]);
        assert_eq!(
            doc.models[selection.focus().unwrap_or_default()]
                .title
                .as_deref(),
            Some("C"),
            "焦点仍是原组件"
        );
    }

    #[test]
    fn should_ignore_paper_focus_when_reordering_layers() {
        let paper_classified = PrintModel {
            classify: Some("paper".to_owned()),
            ..PrintModel::default()
        };
        let mut doc = doc_with(vec![text("A"), paper_classified], 60, 40);
        let mut selection = select(&[1], 2);
        let mut stack = UndoStack::new();

        assert!(
            !z_order(&mut doc, &mut selection, &mut stack, ZOrderAction::Top).expect("置顶应成功")
        );
        assert_eq!(doc.models[0].classify.as_deref(), Some("text"));
        assert!(!stack.can_undo());
    }

    #[test]
    fn should_align_to_focus_for_each_direction() {
        struct Case {
            action: AlignAction,
            a: PrintModel,
            b: PrintModel,
            focal: PrintModel,
            a_expect: i32,
            b_expect: i32,
            focal_expect: i32,
            horizontal: bool,
        }
        let cases = [
            Case {
                action: AlignAction::Left,
                a: sized("a", 0, 0, 30, 10),
                b: sized("b", 20, 0, 10, 10),
                focal: sized("f", 5, 0, 10, 10),
                a_expect: 5,
                b_expect: 5,
                focal_expect: 5,
                horizontal: true,
            },
            Case {
                action: AlignAction::HCenter,
                a: sized("a", 0, 0, 30, 10),
                b: sized("b", 0, 0, 10, 10),
                focal: sized("f", 10, 0, 20, 10),
                a_expect: 5,
                b_expect: 15,
                focal_expect: 10,
                horizontal: true,
            },
            Case {
                action: AlignAction::Right,
                a: sized("a", 0, 0, 30, 10),
                b: sized("b", 0, 0, 10, 10),
                focal: sized("f", 15, 0, 20, 10),
                a_expect: 5,
                b_expect: 25,
                focal_expect: 15,
                horizontal: true,
            },
            Case {
                action: AlignAction::Top,
                a: sized("a", 0, 0, 10, 30),
                b: sized("b", 0, 20, 10, 10),
                focal: sized("f", 0, 8, 10, 10),
                a_expect: 8,
                b_expect: 8,
                focal_expect: 8,
                horizontal: false,
            },
            Case {
                action: AlignAction::VMiddle,
                a: sized("a", 0, 0, 10, 34),
                b: sized("b", 0, 30, 10, 22),
                focal: sized("f", 0, 20, 10, 10),
                a_expect: 8,
                b_expect: 14,
                focal_expect: 20,
                horizontal: false,
            },
            Case {
                action: AlignAction::Bottom,
                a: sized("a", 0, 0, 10, 32),
                b: sized("b", 0, 5, 10, 17),
                focal: sized("f", 0, 30, 10, 10),
                a_expect: 8,
                b_expect: 23,
                focal_expect: 30,
                horizontal: false,
            },
        ];
        for case in cases {
            let (a, b, focal) = align_three(case.action, case.a, case.b, case.focal);
            if case.horizontal {
                assert_eq!(a.left, case.a_expect, "{:?} 后 a 水平坐标", case.action);
                assert_eq!(b.left, case.b_expect, "{:?} 后 b 水平坐标", case.action);
                assert_eq!(
                    focal.left, case.focal_expect,
                    "{:?} 焦点保持基准",
                    case.action
                );
                assert_eq!((a.top, b.top), (0, 0), "{:?} 不改垂直坐标", case.action);
            } else {
                assert_eq!(a.top, case.a_expect, "{:?} 后 a 垂直坐标", case.action);
                assert_eq!(b.top, case.b_expect, "{:?} 后 b 垂直坐标", case.action);
                assert_eq!(
                    focal.top, case.focal_expect,
                    "{:?} 焦点保持基准",
                    case.action
                );
                assert_eq!((a.left, b.left), (0, 0), "{:?} 不改水平坐标", case.action);
            }
        }
    }

    #[test]
    fn should_use_last_selected_as_alignment_focus() {
        let mut doc = doc_with(
            vec![
                sized("A", 0, 0, 10, 10),
                sized("B", 30, 0, 10, 10),
                sized("C", 50, 0, 10, 10),
            ],
            60,
            40,
        );
        // 选择顺序 A→C：焦点是 A（末位），而非列表末尾的 C。
        let mut selection = select(&[2, 0], 3);
        let mut stack = UndoStack::new();

        align(&mut doc, &mut selection, &mut stack, AlignAction::Left).expect("对齐应成功");

        assert_eq!(doc.models[0].left, 0, "焦点 A 保持基准");
        assert_eq!(doc.models[1].left, 30, "未选中的 B 不参与对齐");
        assert_eq!(doc.models[2].left, 0, "C 对齐到焦点 A 的左缘");
    }

    #[test]
    fn should_ignore_alignment_when_fewer_than_two_components() {
        let paper_classified = PrintModel {
            classify: Some("paper".to_owned()),
            left: 7,
            ..PrintModel::default()
        };
        let mut doc = doc_with(vec![paper_classified, sized("A", 3, 4, 5, 6)], 60, 40);
        let mut selection = select(&[0, 1], 2);
        let mut stack = UndoStack::new();

        for action in [
            AlignAction::Left,
            AlignAction::HCenter,
            AlignAction::Right,
            AlignAction::Top,
            AlignAction::VMiddle,
            AlignAction::Bottom,
            AlignAction::EqualWidth,
            AlignAction::EqualHeight,
        ] {
            assert!(
                !align(&mut doc, &mut selection, &mut stack, action).expect("对齐应成功"),
                "{action:?} 在仅一个可对齐组件时不操作"
            );
        }
        assert_eq!(doc.models[0].left, 7, "纸张不被对齐改写");
        assert_eq!(
            (
                doc.models[1].left,
                doc.models[1].top,
                doc.models[1].width,
                doc.models[1].height
            ),
            (3, 4, 5, 6)
        );
        assert!(!stack.can_undo());
    }

    #[test]
    fn should_not_push_when_alignment_changes_nothing() {
        let mut doc = doc_with(
            vec![sized("A", 5, 0, 10, 10), sized("B", 5, 0, 10, 10)],
            60,
            40,
        );
        let mut selection = select(&[0, 1], 2);
        let mut stack = UndoStack::new();

        assert!(
            !align(&mut doc, &mut selection, &mut stack, AlignAction::Left).expect("对齐应成功")
        );
        assert!(!stack.can_undo(), "对齐结果与当前一致时不产生撤销项");
    }

    #[test]
    fn should_equalize_size_to_focus_without_min_clamp() {
        let (a, b, focal) = align_three(
            AlignAction::EqualWidth,
            sized("a", 0, 0, 10, 5),
            sized("b", 0, 0, 30, 20),
            sized("f", 0, 0, 45, 7),
        );
        assert_eq!((a.width, b.width, focal.width), (45, 45, 45));
        assert_eq!((a.height, b.height), (5, 20), "等宽不改高度");

        let (a, _, focal) = align_three(
            AlignAction::EqualHeight,
            sized("a", 0, 0, 10, 5),
            sized("b", 0, 0, 30, 20),
            sized("f", 0, 0, 45, 7),
        );
        assert_eq!(a.height, 7);
        assert_eq!(focal.height, 7);

        // 源 AlignOps 无最小尺寸钳制：焦点尺寸小于 10mm 时仍直接采用。
        let (a, _, focal) = align_three(
            AlignAction::EqualWidth,
            sized("a", 0, 0, 10, 5),
            sized("b", 0, 0, 30, 20),
            sized("f", 0, 0, 1, 7),
        );
        assert_eq!((a.width, focal.width), (1, 1), "等宽不施加最小尺寸下限");
    }

    #[test]
    fn should_round_half_up_when_centering() {
        // 焦点宽 20 左 10，目标宽 15：偏移 (20-15)/2 = 2.5 → Java Math.round 进位 3。
        let (target, _, _) = align_three(
            AlignAction::HCenter,
            sized("a", 0, 0, 15, 10),
            sized("b", 0, 0, 10, 10),
            sized("f", 10, 0, 20, 10),
        );
        assert_eq!(target.left, 13);

        // 焦点宽 10 左 10，目标宽 15：偏移 -2.5 → Java Math.round(-2.5) = -2。
        let (target, _, _) = align_three(
            AlignAction::HCenter,
            sized("a", 0, 0, 15, 10),
            sized("b", 0, 0, 10, 10),
            sized("f", 10, 0, 10, 10),
        );
        assert_eq!(target.left, 8);
    }

    #[test]
    fn should_resize_focus_from_start_snapshot_with_one_undo_entry() {
        let start = sized("A", 10, 10, 10, 10);
        let mut doc = doc_with(vec![start.clone()], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();

        let changed = resize_selection(
            &mut doc,
            &mut selection,
            &mut stack,
            &start,
            Handle::SE,
            5.5,
            3.0,
        )
        .expect("缩放应成功");
        assert!(changed);
        assert_eq!((doc.models[0].width, doc.models[0].height), (16, 13));
        assert_eq!((doc.models[0].left, doc.models[0].top), (10, 10));

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!((doc.models[0].width, doc.models[0].height), (10, 10));
    }

    #[test]
    fn should_rotate_focus_component_only() {
        let mut doc = doc_with(vec![text("A"), sized("B", 20, 0, 10, 10)], 60, 40);
        // 选择顺序 B→A：焦点为 A。
        let mut selection = select(&[1, 0], 2);
        let mut stack = UndoStack::new();

        assert!(rotate_selection(&mut doc, &mut selection, &mut stack, 90).expect("旋转应成功"));
        assert_eq!(doc.models[0].rotate, 90);
        assert_eq!(doc.models[1].rotate, 0, "非焦点组件不旋转");
        assert_eq!(
            (doc.models[0].left, doc.models[0].top),
            (0, 0),
            "旋转命令不改 left/top（源属性面板语义）"
        );

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!(doc.models[0].rotate, 0);
    }

    #[test]
    fn should_ignore_resize_and_rotate_without_focus() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let start = doc.models[0].clone();
        let mut selection = Selection::new();
        let mut stack = UndoStack::new();

        assert!(
            !resize_selection(
                &mut doc,
                &mut selection,
                &mut stack,
                &start,
                Handle::SE,
                1.0,
                1.0
            )
            .expect("缩放应成功")
        );
        assert!(!rotate_selection(&mut doc, &mut selection, &mut stack, 90).expect("旋转应成功"));
        assert!(!stack.can_undo());
    }
}
