//! 设计器撤销/重做历史：文档快照、编辑事务与栈上限。
//!
//! 核心逻辑：一次编辑事务在修改前捕获 [`DesignerDoc`] 的完整快照——面板 JSON
//! （模型列表与组件字段）、纸张 JSON、选中下标与「纸张是否选中」标志；事务结束按
//! 面板/纸张 JSON 是否变化决定是否入栈，纯选中变化不产生撤销项。撤销/重做把当前状态
//! 压入对侧栈并恢复目标快照；撤销栈同时受步数与近似字节数双上限约束，超限淘汰最旧快照。
//!
//! 纸张选中标志由 [`UndoStack::set_paper_selected`] 在每次事务前写入：命令层只持有组件
//! 下标选中集，纸张选中态属于设计器上下文，栈负责在捕获快照时把该标志一并固化，
//! 撤销/重做时通过 [`RestoreOutcome`] 交还调用方（对齐源快照以 -1 哨兵记录纸张）。
//!
//! 设计意图：历史只持有可序列化的文档与选中状态，不保留业务对象引用；恢复时反序列化
//! 出全新模型，撤销后的旧对象不会被继续修改。快照字节数沿用源设计器的 Java
//! `String.length()` 口径（UTF-16 码元数），保证大图模板的淘汰阈值与源一致。

use std::collections::VecDeque;

use ol_core::error::AppError;
use ol_core::print::model::{PrintModel, PrintPanel};

use super::commands::Selection;
use super::model::DesignerDoc;

/// 撤销栈最大步数。
pub const MAX_UNDO_STEPS: usize = 50;

/// 撤销栈近似字节上限：快照 JSON 的 UTF-16 码元总数（对齐源 `String.length()` 口径）。
pub const MAX_UNDO_BYTES: usize = 32 * 1024 * 1024;

/// 编辑快照序列化失败提示前缀（内部诊断，不直接展示）。
const SNAPSHOT_SERIALIZE_PREFIX: &str = "编辑快照序列化失败：";

/// 编辑快照恢复失败提示前缀（内部诊断，不直接展示）。
const SNAPSHOT_RESTORE_PREFIX: &str = "编辑快照恢复失败：";

/// 不可变编辑快照：面板 JSON（含模型列表镜像）、纸张 JSON、选中下标与纸张选中标志。
///
/// 面板 JSON 以 [`DesignerDoc::models`] 重建 `modelList` 后序列化，避免文档内镜像滞后；
/// 纸张单独序列化，恢复时与面板、组件列表一起反序列化为全新对象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// 面板 JSON（`modelList` 为纸张之外的组件列表）。
    panel_json: String,
    /// 纸张 JSON。
    paper_json: String,
    /// 选中组件下标（按选择顺序，仅保留捕获时有效的下标）。
    selection: Vec<usize>,
    /// 捕获时纸张是否处于选中态（对齐源快照的 -1 哨兵记录）。
    paper_selected: bool,
}

impl Snapshot {
    /// 捕获文档与选中集的完整快照（纸张视为未选中）。
    ///
    /// 形参 `doc`：待捕获的设计器文档；
    /// 形参 `selection`：当前选中集（纸张不在其中）。
    pub fn capture(doc: &DesignerDoc, selection: &Selection) -> Result<Self, AppError> {
        Self::capture_with_paper(doc, selection, false)
    }

    /// 捕获文档与选中集的完整快照，并记录纸张选中态。
    ///
    /// 形参 `doc`：待捕获的设计器文档；
    /// 形参 `selection`：当前选中集（纸张不在其中）；
    /// 形参 `paper_selected`：当前是否选中纸张。
    pub fn capture_with_paper(
        doc: &DesignerDoc,
        selection: &Selection,
        paper_selected: bool,
    ) -> Result<Self, AppError> {
        let mut panel = doc.panel.clone();
        // 面板的 modelList 是模型列表镜像：快照以 doc.models 为准重建，避免历史镜像滞后。
        panel.model_list = Some(doc.models.clone());
        let panel_json = serde_json::to_string(&panel)
            .map_err(|error| AppError::internal(format!("{SNAPSHOT_SERIALIZE_PREFIX}{error}")))?;
        let paper_json = serde_json::to_string(&doc.paper)
            .map_err(|error| AppError::internal(format!("{SNAPSHOT_SERIALIZE_PREFIX}{error}")))?;
        let selection = selection
            .indices()
            .iter()
            .copied()
            .filter(|&index| index < doc.models.len())
            .collect();
        Ok(Self {
            panel_json,
            paper_json,
            selection,
            paper_selected,
        })
    }

    /// 返回面板 JSON（测试与诊断用）。
    pub fn panel_json(&self) -> &str {
        &self.panel_json
    }

    /// 返回纸张 JSON（测试与诊断用）。
    pub fn paper_json(&self) -> &str {
        &self.paper_json
    }

    /// 返回捕获的选中下标。
    pub fn selection(&self) -> &[usize] {
        &self.selection
    }

    /// 返回捕获时纸张是否处于选中态。
    pub fn paper_selected(&self) -> bool {
        self.paper_selected
    }

    /// 返回快照近似字节数：两份 JSON 的 UTF-16 码元数之和（源 `String.length()` 口径）。
    pub fn byte_size(&self) -> usize {
        self.panel_json.encode_utf16().count() + self.paper_json.encode_utf16().count()
    }

    /// 判断两份快照的文档状态是否相同（只比较面板与纸张，忽略选中变化）。
    ///
    /// 形参 `other`：对比目标快照。
    fn same_document(&self, other: &Self) -> bool {
        self.panel_json == other.panel_json && self.paper_json == other.paper_json
    }

    /// 把快照恢复为文档与选中集：反序列化出全新面板/纸张/组件，再按下标重建选中。
    ///
    /// 形参 `doc`：恢复目标文档（整体替换内容）；
    /// 形参 `selection`：恢复目标选中集。
    fn restore(&self, doc: &mut DesignerDoc, selection: &mut Selection) -> Result<(), AppError> {
        let mut panel: PrintPanel = serde_json::from_str(&self.panel_json)
            .map_err(|error| AppError::internal(format!("{SNAPSHOT_RESTORE_PREFIX}{error}")))?;
        let paper: PrintModel = serde_json::from_str(&self.paper_json)
            .map_err(|error| AppError::internal(format!("{SNAPSHOT_RESTORE_PREFIX}{error}")))?;
        let models = panel.model_list.take().unwrap_or_default();
        panel.model_list = Some(models.clone());
        doc.panel = panel;
        doc.paper = paper;
        doc.models = models;
        selection.set(self.selection.iter().copied(), doc.models.len());
        Ok(())
    }
}

/// 撤销/重做恢复结果：是否执行 + 恢复快照记录的纸张选中态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreOutcome {
    /// 是否实际执行了撤销/重做（栈为空时为 false）。
    pub changed: bool,
    /// 恢复快照中纸张是否处于选中态。
    pub paper_selected: bool,
}

/// 撤销/重做栈：撤销栈按步数与近似字节双上限淘汰最旧快照，重做栈在编辑后清空。
#[derive(Debug, Clone)]
pub struct UndoStack {
    /// 撤销栈（队首最旧、队尾最近）。
    undo: VecDeque<Snapshot>,
    /// 重做栈（末位最近）。
    redo: Vec<Snapshot>,
    /// 撤销栈快照近似字节数总和。
    bytes: usize,
    /// 撤销栈最大步数。
    max_steps: usize,
    /// 撤销栈最大近似字节数。
    max_bytes: usize,
    /// 下一次事务捕获快照时的纸张选中态（由设计器上下文在每次事务前写入）。
    paper_selected: bool,
}

impl UndoStack {
    /// 创建使用源设计器上限（50 步 / 32MB）的撤销栈。
    pub fn new() -> Self {
        Self::with_limits(MAX_UNDO_STEPS, MAX_UNDO_BYTES)
    }

    /// 创建自定义上限的撤销栈（测试注入小上限用）。
    ///
    /// 形参 `max_steps`：撤销栈最大步数；
    /// 形参 `max_bytes`：撤销栈快照近似字节数上限。
    pub fn with_limits(max_steps: usize, max_bytes: usize) -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            bytes: 0,
            max_steps,
            max_bytes,
            paper_selected: false,
        }
    }

    /// 设置当前纸张选中态：后续编辑事务与撤销/重做压栈的快照都会记录该标志。
    ///
    /// 命令层只持有组件下标选中集，纸张选中态属于设计器上下文；上下文必须在每次
    /// 可能产生快照的操作前调用本方法同步当前值。
    ///
    /// 形参 `paper_selected`：当前是否选中纸张。
    pub fn set_paper_selected(&mut self, paper_selected: bool) {
        self.paper_selected = paper_selected;
    }

    /// 返回最近一次同步的纸张选中态（撤销/重做恢复后更新为快照值）。
    pub fn paper_selected(&self) -> bool {
        self.paper_selected
    }

    /// 判断是否可撤销。
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// 判断是否可重做。
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// 返回撤销栈当前步数。
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// 返回重做栈当前步数。
    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }

    /// 返回撤销栈快照近似字节数总和。
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// 清空撤销与重做栈。
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.bytes = 0;
    }

    /// 压入一份「编辑前」快照并清空重做栈，随后按双上限淘汰最旧快照。
    ///
    /// 形参 `snapshot`：编辑开始前捕获的文档快照。
    pub fn push(&mut self, snapshot: Snapshot) {
        self.bytes = self.bytes.saturating_add(snapshot.byte_size());
        self.undo.push_back(snapshot);
        self.trim();
        self.redo.clear();
    }

    /// 撤销一步：当前状态压入重做栈并恢复撤销栈顶快照。
    ///
    /// 返回是否执行了撤销；快照恢复失败时不改动任何栈，错误向上透传。
    ///
    /// 形参 `doc`：恢复目标文档；
    /// 形参 `selection`：恢复目标选中集。
    pub fn undo(
        &mut self,
        doc: &mut DesignerDoc,
        selection: &mut Selection,
    ) -> Result<bool, AppError> {
        Ok(self.undo_restore(doc, selection)?.changed)
    }

    /// 重做一步：当前状态压入撤销栈并恢复重做栈顶快照。
    ///
    /// 返回是否执行了重做；快照恢复失败时不改动任何栈，错误向上透传。
    ///
    /// 形参 `doc`：恢复目标文档；
    /// 形参 `selection`：恢复目标选中集。
    pub fn redo(
        &mut self,
        doc: &mut DesignerDoc,
        selection: &mut Selection,
    ) -> Result<bool, AppError> {
        Ok(self.redo_restore(doc, selection)?.changed)
    }

    /// 撤销一步并交还恢复快照的纸张选中态。
    ///
    /// 形参 `doc`：恢复目标文档；
    /// 形参 `selection`：恢复目标选中集（组件下标）。
    pub fn undo_restore(
        &mut self,
        doc: &mut DesignerDoc,
        selection: &mut Selection,
    ) -> Result<RestoreOutcome, AppError> {
        let Some(target) = self.undo.back().cloned() else {
            return Ok(RestoreOutcome {
                changed: false,
                paper_selected: self.paper_selected,
            });
        };
        let current = Snapshot::capture_with_paper(doc, selection, self.paper_selected)?;
        target.restore(doc, selection)?;
        if let Some(popped) = self.undo.pop_back() {
            self.bytes = self.bytes.saturating_sub(popped.byte_size());
        }
        self.redo.push(current);
        self.paper_selected = target.paper_selected;
        Ok(RestoreOutcome {
            changed: true,
            paper_selected: target.paper_selected,
        })
    }

    /// 重做一步并交还恢复快照的纸张选中态。
    ///
    /// 形参 `doc`：恢复目标文档；
    /// 形参 `selection`：恢复目标选中集（组件下标）。
    pub fn redo_restore(
        &mut self,
        doc: &mut DesignerDoc,
        selection: &mut Selection,
    ) -> Result<RestoreOutcome, AppError> {
        let Some(target) = self.redo.last().cloned() else {
            return Ok(RestoreOutcome {
                changed: false,
                paper_selected: self.paper_selected,
            });
        };
        let current = Snapshot::capture_with_paper(doc, selection, self.paper_selected)?;
        target.restore(doc, selection)?;
        let _ = self.redo.pop();
        self.bytes = self.bytes.saturating_add(current.byte_size());
        self.undo.push_back(current);
        self.paper_selected = target.paper_selected;
        Ok(RestoreOutcome {
            changed: true,
            paper_selected: target.paper_selected,
        })
    }

    /// 按双上限淘汰最旧快照；单份快照已超限时同样被淘汰。
    fn trim(&mut self) {
        while self.undo.len() > self.max_steps || self.bytes > self.max_bytes {
            let Some(evicted) = self.undo.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(evicted.byte_size());
        }
    }
}

impl Default for UndoStack {
    fn default() -> Self {
        Self::new()
    }
}

/// 在编辑事务中执行动作：先捕获快照，动作成功且文档变化时压入撤销栈并返回 `true`。
///
/// 纯选中变化不产生撤销项；动作返回错误时不压栈、错误向上透传（文档由动作自身负责，
/// 命令层保证所有可失败步骤都在修改之前完成）。快照记录栈上同步的纸张选中态，
/// 调用方需在事务前通过 [`UndoStack::set_paper_selected`] 写入当前值。
///
/// 形参 `doc`：待编辑的设计器文档；
/// 形参 `selection`：待编辑的选中集；
/// 形参 `stack`：撤销栈；
/// 形参 `edit`：修改文档/选中集的动作。
pub fn run_edit<F>(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    edit: F,
) -> Result<bool, AppError>
where
    F: FnOnce(&mut DesignerDoc, &mut Selection) -> Result<(), AppError>,
{
    let before = Snapshot::capture_with_paper(doc, selection, stack.paper_selected)?;
    edit(doc, selection)?;
    // 面板模型列表镜像同步：命令直接改写 models，事务结束时统一回写面板副本。
    doc.panel.model_list = Some(doc.models.clone());
    let after = Snapshot::capture_with_paper(doc, selection, stack.paper_selected)?;
    if before.same_document(&after) {
        return Ok(false);
    }
    stack.push(before);
    Ok(true)
}

/// 在数据编辑事务中执行动作：撤销语义与 [`run_edit`] 相同，调用方在成功后广播数据变更。
///
/// 源设计器的 `runDataEdit` 在提交后额外通知数据监听；纯逻辑层没有监听器，
/// 由上层（设计器上下文）按本函数的成功返回触发刷新。
///
/// 形参 `doc`：待编辑的设计器文档；
/// 形参 `selection`：待编辑的选中集；
/// 形参 `stack`：撤销栈；
/// 形参 `edit`：修改数据列表等文档内容的动作。
pub fn run_data_edit<F>(
    doc: &mut DesignerDoc,
    selection: &mut Selection,
    stack: &mut UndoStack,
    edit: F,
) -> Result<bool, AppError>
where
    F: FnOnce(&mut DesignerDoc, &mut Selection) -> Result<(), AppError>,
{
    run_edit(doc, selection, stack, edit)
}

#[cfg(test)]
mod tests {
    use ol_core::error::AppError;
    use ol_core::print::model::{PanelDataSource, PrintModel, PrintPanel};

    use super::{MAX_UNDO_BYTES, MAX_UNDO_STEPS, Snapshot, UndoStack, run_data_edit, run_edit};
    use crate::designer::commands::Selection;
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

    /// 构造设计器文档。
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

    /// 构造选中集。
    ///
    /// 形参 `indices`：选中的组件下标（按选择顺序）；
    /// 形参 `model_count`：组件总数。
    fn select(indices: &[usize], model_count: usize) -> Selection {
        let mut selection = Selection::new();
        selection.set(indices.iter().copied(), model_count);
        selection
    }

    #[test]
    fn should_expose_source_limits() {
        assert_eq!(MAX_UNDO_STEPS, 50);
        assert_eq!(MAX_UNDO_BYTES, 32 * 1024 * 1024);
    }

    #[test]
    fn should_push_entry_and_restore_geometry_when_run_edit() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();

        let changed = run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
            doc.models[0].left = 10;
            Ok(())
        })
        .expect("编辑应成功");
        assert!(changed);
        assert!(stack.can_undo());
        assert_eq!(doc.models[0].left, 10);

        assert!(stack.undo(&mut doc, &mut selection).expect("撤销应成功"));
        assert_eq!(doc.models[0].left, 0, "撤销恢复编辑前状态");
        assert_eq!(selection.indices().to_vec(), vec![0]);
        assert!(stack.can_redo());
        assert_eq!(stack.undo_len(), 0);

        assert!(stack.redo(&mut doc, &mut selection).expect("重做应成功"));
        assert_eq!(doc.models[0].left, 10, "重做恢复编辑后状态");
    }

    #[test]
    fn should_not_push_when_edit_changes_nothing() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();
        let changed =
            run_edit(&mut doc, &mut selection, &mut stack, |_, _| Ok(())).expect("空编辑应成功");
        assert!(!changed);
        assert!(!stack.can_undo());
    }

    #[test]
    fn should_not_push_when_only_selection_changes() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = Selection::new();
        let mut stack = UndoStack::new();

        let changed = run_edit(&mut doc, &mut selection, &mut stack, |_, selection| {
            selection.select_only(0, 1);
            Ok(())
        })
        .expect("选中编辑应成功");
        assert!(!changed);
        assert_eq!(selection.indices().to_vec(), vec![0]);
        assert!(!stack.can_undo(), "纯选中变化不产生撤销项");
    }

    #[test]
    fn should_not_push_when_edit_returns_error() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let before = doc.clone();
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();

        let result = run_edit(&mut doc, &mut selection, &mut stack, |_, _| {
            Err::<(), AppError>(AppError::internal("模拟失败"))
        });
        assert!(result.is_err(), "失败应向上透传");
        assert_eq!(doc, before, "失败不改变文档");
        assert!(!stack.can_undo(), "失败不压栈");
    }

    #[test]
    fn should_clear_redo_when_new_edit_after_undo() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();

        run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
            doc.models[0].left = 5;
            Ok(())
        })
        .expect("编辑应成功");
        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert!(stack.can_redo());

        run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
            doc.models[0].top = 6;
            Ok(())
        })
        .expect("新编辑应成功");
        assert!(!stack.can_redo(), "撤销后的新编辑清空重做栈");
    }

    #[test]
    fn should_keep_at_most_50_entries_and_release_bytes_on_undo() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();

        for value in 1..=60 {
            run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
                doc.models[0].left = value;
                Ok(())
            })
            .expect("编辑应成功");
        }
        assert_eq!(stack.undo_len(), MAX_UNDO_STEPS);
        assert!(stack.bytes() > 0);

        let mut undo_count = 0;
        while stack.undo(&mut doc, &mut selection).expect("撤销应成功") {
            undo_count += 1;
        }
        assert_eq!(undo_count, 50, "最多保留 50 步撤销");
        assert_eq!(doc.models[0].left, 10, "最旧 10 步被淘汰");
        assert_eq!(stack.bytes(), 0, "撤销出栈后字节计数归零");
        assert_eq!(stack.redo_len(), 50);
    }

    #[test]
    fn should_evict_oldest_when_byte_limit_exceeded() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::with_limits(MAX_UNDO_STEPS, 4 * 1024);

        for round in 0..4 {
            run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
                doc.panel.bg_color = Some(format!("{round}-{}", "x".repeat(1200)));
                Ok(())
            })
            .expect("编辑应成功");
        }
        assert!(stack.bytes() <= 4 * 1024, "快照总字节不超过上限");
        assert!(stack.undo_len() < 4, "超限淘汰最旧快照");
    }

    #[test]
    fn should_drop_single_snapshot_larger_than_byte_limit() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::with_limits(MAX_UNDO_STEPS, 512);

        run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
            doc.panel.bg_color = Some("x".repeat(2048));
            Ok(())
        })
        .expect("编辑应成功");
        assert!(!stack.can_undo(), "单份快照超限时同样被淘汰");
        assert_eq!(stack.bytes(), 0);
    }

    #[test]
    fn should_restore_panel_models_and_selection_when_undo_redo() {
        let mut doc = doc_with(vec![text("A"), text("B")], 60, 40);
        let mut selection = select(&[0, 1], 2);
        let mut stack = UndoStack::new();

        run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
            doc.models.remove(0);
            doc.panel.bg_color = Some("#ffffff".to_owned());
            doc.panel
                .datasource_list
                .get_or_insert_with(Vec::new)
                .push(PanelDataSource::default());
            Ok(())
        })
        .expect("编辑应成功");
        assert_eq!(doc.models.len(), 1);
        assert_eq!(doc.panel.bg_color.as_deref(), Some("#ffffff"));

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!(doc.models.len(), 2);
        assert_eq!(
            doc.models
                .iter()
                .map(|model| model.title.as_deref().unwrap_or_default())
                .collect::<Vec<_>>(),
            vec!["A", "B"]
        );
        assert_eq!(selection.indices().to_vec(), vec![0, 1], "撤销恢复选中集");
        assert_eq!(doc.panel.bg_color, None);
        assert_eq!(doc.panel.datasource_list, None, "数据列表恢复为编辑前空值");
        assert!(stack.can_redo());

        stack.redo(&mut doc, &mut selection).expect("重做应成功");
        assert_eq!(doc.models.len(), 1);
        assert_eq!(doc.models[0].title.as_deref(), Some("B"));
        assert_eq!(doc.panel.bg_color.as_deref(), Some("#ffffff"));
        assert_eq!(doc.panel.datasource_list.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn should_restore_paper_changes_when_undo() {
        let mut doc = doc_with(vec![], 60, 40);
        let mut selection = Selection::new();
        let mut stack = UndoStack::new();

        run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
            doc.paper.width = 80;
            doc.paper.height = 50;
            Ok(())
        })
        .expect("编辑应成功");
        assert_eq!((doc.paper.width, doc.paper.height), (80, 50));

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!((doc.paper.width, doc.paper.height), (60, 40));
        stack.redo(&mut doc, &mut selection).expect("重做应成功");
        assert_eq!((doc.paper.width, doc.paper.height), (80, 50));
    }

    #[test]
    fn should_restore_selection_order_when_undo() {
        let mut doc = doc_with(vec![text("A"), text("B"), text("C")], 60, 40);
        let mut selection = select(&[2, 0], 3);
        let mut stack = UndoStack::new();

        run_edit(&mut doc, &mut selection, &mut stack, |doc, selection| {
            selection.set([1], doc.models.len());
            doc.models[1].left = 9;
            Ok(())
        })
        .expect("编辑应成功");

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!(
            selection.indices().to_vec(),
            vec![2, 0],
            "选中顺序按快照恢复"
        );
        assert_eq!(selection.focus(), Some(0));
    }

    #[test]
    fn should_return_false_when_history_is_empty() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();
        assert!(!stack.undo(&mut doc, &mut selection).expect("空撤销应成功"));
        assert!(!stack.redo(&mut doc, &mut selection).expect("空重做应成功"));
    }

    #[test]
    fn should_capture_and_restore_data_edits() {
        let mut doc = doc_with(vec![], 60, 40);
        let mut selection = Selection::new();
        let mut stack = UndoStack::new();

        let changed = run_data_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
            doc.panel.datasource_list = Some(vec![PanelDataSource::default()]);
            Ok(())
        })
        .expect("数据编辑应成功");
        assert!(changed);
        assert_eq!(doc.panel.datasource_list.as_ref().map(Vec::len), Some(1));

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!(doc.panel.datasource_list, None);
    }

    #[test]
    fn should_count_snapshot_bytes_like_java_string_length() {
        let mut doc = doc_with(vec![text("标签")], 60, 40);
        doc.panel.bg_color = Some("中文背景".to_owned());
        let selection = select(&[0], 1);

        let snapshot = Snapshot::capture(&doc, &selection).expect("快照应成功");
        let expected = snapshot.panel_json().encode_utf16().count()
            + snapshot.paper_json().encode_utf16().count();
        assert_eq!(
            snapshot.byte_size(),
            expected,
            "字节口径为 UTF-16 码元数（Java String.length）"
        );
        assert_eq!(snapshot.selection().to_vec(), vec![0]);
        assert!(snapshot.panel_json().contains("标签"));
    }

    #[test]
    fn should_keep_panel_model_list_mirror_in_sync_through_undo() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();
        doc.panel.model_list = None;

        run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
            doc.models[0].left = 10;
            Ok(())
        })
        .expect("编辑应成功");
        assert_eq!(doc.panel.model_list.as_deref(), Some(&doc.models[..]));

        stack.undo(&mut doc, &mut selection).expect("撤销应成功");
        assert_eq!(doc.models[0].left, 0);
        assert_eq!(
            doc.panel.model_list.as_deref(),
            Some(&doc.models[..]),
            "撤销恢复的面板模型列表与组件列表保持镜像"
        );
    }

    #[test]
    fn should_record_paper_selection_flag_in_snapshot() {
        let doc = doc_with(vec![text("A")], 60, 40);
        let selection = select(&[0], 1);

        let plain = Snapshot::capture(&doc, &selection).expect("快照应成功");
        assert!(!plain.paper_selected(), "默认快照不选中纸张");

        let paper = Snapshot::capture_with_paper(&doc, &selection, true).expect("快照应成功");
        assert!(paper.paper_selected());
        assert_eq!(paper.selection(), &[0]);
    }

    #[test]
    fn should_restore_paper_selection_flag_through_undo_and_redo() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        // 纸张选中时组件选中集为空（设计器选中模型二者互斥）。
        let mut selection = Selection::new();
        let mut stack = UndoStack::new();

        // 编辑开始时纸张处于选中态（源以 -1 哨兵记录）。
        stack.set_paper_selected(true);
        run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
            doc.models[0].left = 5;
            Ok(())
        })
        .expect("编辑应成功");
        assert!(stack.paper_selected());
        assert_eq!(stack.undo_len(), 1);

        // 编辑后用户改选组件：撤销应恢复编辑前的纸张选中态。
        selection.select_only(0, 1);
        stack.set_paper_selected(false);
        let outcome = stack
            .undo_restore(&mut doc, &mut selection)
            .expect("撤销应成功");
        assert!(outcome.changed);
        assert!(outcome.paper_selected, "撤销恢复纸张选中");
        assert!(selection.is_empty(), "纸张选中时组件选中集为空");
        assert!(stack.paper_selected());

        // 重做按撤销时的当前状态（组件[0]选中）压栈，恢复编辑后的组件选中且纸张标志为 false。
        let outcome = stack
            .redo_restore(&mut doc, &mut selection)
            .expect("重做应成功");
        assert!(outcome.changed);
        assert!(!outcome.paper_selected);
        assert_eq!(selection.indices(), &[0]);
        assert!(!stack.paper_selected());
    }

    #[test]
    fn should_keep_default_bool_undo_api_while_reporting_paper_flag() {
        let mut doc = doc_with(vec![text("A")], 60, 40);
        let mut selection = select(&[0], 1);
        let mut stack = UndoStack::new();

        run_edit(&mut doc, &mut selection, &mut stack, |doc, _| {
            doc.models[0].left = 5;
            Ok(())
        })
        .expect("编辑应成功");
        assert!(stack.undo(&mut doc, &mut selection).expect("撤销应成功"));
        assert!(stack.redo(&mut doc, &mut selection).expect("重做应成功"));
        assert!(!stack.paper_selected(), "默认撤销/重做保持未选中纸张");
    }
}
