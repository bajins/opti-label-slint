//! 分页表格视图模型与右键菜单桥接。
//!
//! 核心逻辑：`PagedTableState` 维护服务端分页所需的状态（页码、页大小、单列排序、
//! 筛选、当前页行编号与选中集合），对齐源实现的分页语义：翻页/改页大小/排序/
//! 筛选/每次重载都会清空选中，当前页删空且非首页时自动回退并交由调用方重查。
//! `PagedTableState` 只依赖 `ol_core::paging` 的查询契约，不接触界面。
//!
//! 右键菜单：表格组件通过 Slint 全局 `TableMenuState` 转发右键与键盘事件，
//! 本模块的 `bind_menu` 用 `context_menu::ContextMenuState` 状态机驱动菜单项、
//! 选中项与激活结果，Slint 侧只负责渲染与回调转发。

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::paging::{DEFAULT_PAGE_SIZE, PAGE_SIZE_OPTIONS, PageQuery, SortSpec};
use slint::{ComponentHandle, ModelRc, VecModel, Weak};

use crate::app::{AppWindow, MenuItem as SlintMenuItem, TableMenuState};
use crate::context_menu::{ContextMenuState, MenuItem};
use crate::slint_ids::{from_slint_id, to_slint_id};

/// 单元格水平对齐方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellAlign {
    /// 左对齐。
    Left,
    /// 居中。
    Center,
    /// 右对齐。
    #[cfg_attr(not(test), expect(dead_code, reason = "P1 公开契约，供后续阶段使用"))]
    Right,
}

impl CellAlign {
    /// 返回传给 Slint `TableColumn.align` 的对齐下标：左 0、中 1、右 2。
    pub fn index(self) -> i32 {
        match self {
            CellAlign::Left => 0,
            CellAlign::Center => 1,
            CellAlign::Right => 2,
        }
    }
}

/// 单元格渲染类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    /// 普通文本。
    Text,
    /// 启用状态（`已启用`/`已禁用`）。
    Enabled,
    /// 日期时间文本。
    DateTime,
    /// 数字（居中显示）。
    Number,
    /// 状态（成功绿/失败红居中）。
    Status,
    /// 可点击链接（主色文字）。
    Link,
}

impl CellKind {
    /// 返回传给 Slint `TableColumn.kind`/`TableCell.kind` 的单元格类型下标。
    pub fn index(self) -> i32 {
        match self {
            CellKind::Text => 0,
            CellKind::Enabled => 1,
            CellKind::DateTime => 2,
            CellKind::Number => 3,
            CellKind::Status => 4,
            CellKind::Link => 5,
        }
    }
}

/// 表格列定义：排序键、标题、最小像素宽度与伸展权重、对齐、单元格类型与是否可排序。
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "对齐设计契约的列定义，供后续阶段使用")
)]
pub struct TableColumnSpec {
    /// 排序键（由各仓储白名单解释）。
    pub key: String,
    /// 列头展示标题。
    pub title: String,
    /// 列宽像素下限；视口不足时按该宽度横向滚动，不再压缩。
    pub min_width: u32,
    /// 伸展权重：0 表示固定宽度，大于 0 时按权重分配视口剩余宽度。
    pub stretch: u32,
    /// 单元格水平对齐方式。
    pub align: CellAlign,
    /// 单元格渲染类型。
    pub kind: CellKind,
    /// 是否允许点击列头排序。
    pub sortable: bool,
}

/// 当前页勾选状态：未选中、部分选中（含当前页选中行数）或全选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionState {
    /// 未选中任何行。
    None,
    /// 当前页已选中 `n` 行。
    Partial(usize),
    /// 当前页全部选中。
    All,
}

impl SelectionState {
    /// 返回传给 Slint `select-all-state` 的三态下标：未选 0、部分 1、全选 2。
    pub fn index(self) -> i32 {
        match self {
            SelectionState::None => 0,
            SelectionState::Partial(_) => 1,
            SelectionState::All => 2,
        }
    }
}

/// 分页表格状态机：分页查询参数、当前页结果与勾选集合。
#[derive(Debug, Clone)]
pub struct PagedTableState {
    /// 每页条数。
    page_size: u32,
    /// 当前页索引（0 起始）。
    page_index: u32,
    /// 总页数，至少为 1。
    total_pages: u32,
    /// 总记录数。
    total_elements: i64,
    /// 当前页行编号。
    page_ids: Vec<i64>,
    /// 当前页已勾选行编号（有序集合保证输出稳定）。
    selected: BTreeSet<i64>,
    /// 单列排序；`None` 使用仓储默认排序。
    sort: Option<SortSpec>,
    /// 动态筛选键值。
    filters: BTreeMap<String, String>,
}

impl Default for PagedTableState {
    /// 默认表格状态：第 0 页、默认页大小、无排序、无筛选。
    fn default() -> Self {
        Self::new()
    }
}

impl PagedTableState {
    /// 创建默认表格状态：第 0 页、每页 20 条、无排序、无筛选、空选中。
    pub fn new() -> Self {
        Self {
            page_size: DEFAULT_PAGE_SIZE,
            page_index: 0,
            total_pages: 1,
            total_elements: 0,
            page_ids: Vec::new(),
            selected: BTreeSet::new(),
            sort: None,
            filters: BTreeMap::new(),
        }
    }

    /// 设置或清除筛选条件；空值（`None` 或 Java 语义空白）视为清除。
    ///
    /// 形参 `key`：筛选键名；
    /// 形参 `value`：筛选值，`None` 或空白表示移除该筛选。
    pub fn set_filter(&mut self, key: &str, value: Option<&str>) {
        match value {
            // 对齐源实现：空白值视为清除，非空白值按 Java trim 语义去除首尾控制/空格后保存。
            Some(value) if !java_is_blank(value) => {
                self.filters
                    .insert(key.to_owned(), java_trim(value).to_owned());
            }
            _ => {
                self.filters.remove(key);
            }
        }
        // 对齐源实现 applyFilters：筛选变化总是回到首页并清空跨页选择。
        self.page_index = 0;
        self.selected.clear();
    }

    /// 构造当前分页查询参数（克隆排序与筛选）。
    pub fn query(&self) -> PageQuery {
        PageQuery::new(
            self.page_index,
            self.page_size,
            self.sort.clone(),
            self.filters.clone(),
        )
    }

    /// 请求翻到指定页（0 起始）；越界或与当前页相同则忽略。
    ///
    /// 形参 `page_index`：目标页索引；
    /// 返回 `true` 表示页索引发生变化且选中已清空，调用方应重查。
    pub fn request_page(&mut self, page_index: u32) -> bool {
        if page_index >= self.total_pages || page_index == self.page_index {
            return false;
        }
        self.page_index = page_index;
        self.selected.clear();
        true
    }

    /// 请求修改每页条数；仅接受 10/20/50/100，变化时回到首页并清空选中。
    ///
    /// 形参 `page_size`：目标每页条数；
    /// 返回 `true` 表示页大小发生变化，调用方应重查。
    pub fn request_page_size(&mut self, page_size: u32) -> bool {
        if !PAGE_SIZE_OPTIONS.contains(&page_size) || page_size == self.page_size {
            return false;
        }
        self.page_size = page_size;
        self.page_index = 0;
        self.selected.clear();
        true
    }

    /// 点击列头切换排序：无排序或其他列 → 升序 → 降序 → 无排序，并回到首页清空选中。
    ///
    /// 形参 `key`：被点击列的排序键；
    /// 返回 `true` 表示排序已变化，调用方应重查。
    pub fn cycle_sort(&mut self, key: &str) -> bool {
        // 空排序键无意义，视为无效点击且不改变分页、选中或排序。
        if key.is_empty() {
            return false;
        }
        self.sort = match &self.sort {
            Some(spec) if spec.key == key && spec.ascending => Some(SortSpec {
                key: key.to_owned(),
                ascending: false,
            }),
            Some(spec) if spec.key == key => None,
            _ => Some(SortSpec {
                key: key.to_owned(),
                ascending: true,
            }),
        };
        // 对齐源实现 reload：排序变化回到首页并清空选中。
        self.page_index = 0;
        self.selected.clear();
        true
    }

    /// 应用一页查询结果并清空选中；当前页变空且非首页时回退一页并返回新页码。
    ///
    /// 形参 `page_ids`：当前页行主键列表；
    /// 形参 `total_elements`：满足条件的总记录数；
    /// 返回 `Some(page)` 表示当前页已空并回退到 `page`，调用方应针对该页重查。
    pub fn apply_result(&mut self, page_ids: Vec<i64>, total_elements: i64) -> Option<u32> {
        let size = i64::from(self.page_size.max(1));
        let pages = if total_elements <= 0 {
            0
        } else {
            // 向上取整；saturating_add 避免极大总数下的整数溢出。
            total_elements.saturating_add(size - 1) / size
        };
        self.total_pages = pages.clamp(1, i64::from(u32::MAX)) as u32;
        self.total_elements = total_elements;
        self.page_ids = page_ids;
        // 对齐源实现 loadCurrentPage：每次重载都清空跨页选择，避免歧义。
        self.selected.clear();
        if self.page_ids.is_empty() && self.page_index > 0 {
            let fallback = self
                .total_pages
                .saturating_sub(1)
                .min(self.page_index.saturating_sub(1));
            self.page_index = fallback;
            return Some(fallback);
        }
        None
    }

    /// 解析跳转输入（1 起始页码）并跳到目标页；非法、非正、越界或与当前页相同则忽略。
    ///
    /// 形参 `input`：页码输入框文本；
    /// 返回 `true` 表示跳转成功，调用方应重查。
    pub fn jump_to_page(&mut self, input: &str) -> bool {
        // 对齐源实现 Integer.parseInt(text.trim()) - 1：trim 采用 Java 语义。
        let Ok(target) = java_trim(input).parse::<i64>() else {
            return false;
        };
        if target <= 0 {
            return false;
        }
        let Ok(page_index) = u32::try_from(target - 1) else {
            return false;
        };
        self.request_page(page_index)
    }

    /// 切换指定行的勾选状态；仅接受当前页 `page_ids` 中的行编号，页外编号忽略。
    ///
    /// 形参 `id`：行主键。
    pub fn toggle_row(&mut self, id: i64) {
        if !self.page_ids.contains(&id) {
            return;
        }
        if !self.selected.remove(&id) {
            self.selected.insert(id);
        }
    }

    /// 切换当前页全选：已全选时移除当前页全部行，否则选中当前页全部行。
    pub fn toggle_all(&mut self) {
        if self.selection_state() == SelectionState::All {
            for id in &self.page_ids {
                self.selected.remove(id);
            }
        } else {
            for id in &self.page_ids {
                self.selected.insert(*id);
            }
        }
    }

    /// 返回当前页勾选三态。
    pub fn selection_state(&self) -> SelectionState {
        if self.selected.is_empty() {
            SelectionState::None
        } else if !self.page_ids.is_empty()
            && self.selected.len() == self.page_ids.len()
            && self.page_ids.iter().all(|id| self.selected.contains(id))
        {
            SelectionState::All
        } else {
            SelectionState::Partial(self.selected.len())
        }
    }

    /// 返回底栏左侧选中文案：`未选中` 或 `已选中 N 项`。
    pub fn selection_text(&self) -> String {
        if self.selected.is_empty() {
            "未选中".to_owned()
        } else {
            format!("已选中 {} 项", self.selected.len())
        }
    }

    /// 返回按行主键升序排列的已选中行编号。
    pub fn selected_ids(&self) -> Vec<i64> {
        self.selected.iter().copied().collect()
    }

    /// 清空全部勾选。
    pub fn clear_selection(&mut self) {
        self.selected.clear();
    }

    /// 返回当前页索引（0 起始）。
    pub fn page_index(&self) -> u32 {
        self.page_index
    }

    /// 返回当前每页条数。
    pub fn page_size(&self) -> u32 {
        self.page_size
    }

    /// 返回当前总页数（至少 1）。
    pub fn total_pages(&self) -> u32 {
        self.total_pages
    }

    /// 返回当前总记录数。
    pub fn total_elements(&self) -> i64 {
        self.total_elements
    }

    /// 返回当前单列排序规则。
    pub fn sort(&self) -> Option<&SortSpec> {
        self.sort.as_ref()
    }

    /// 返回当前页行主键列表。
    #[cfg_attr(not(test), expect(dead_code, reason = "P1 公开契约，供后续阶段使用"))]
    pub fn page_ids(&self) -> &[i64] {
        &self.page_ids
    }
}

/// 把布尔启用状态格式化为界面文案：`已启用`/`已禁用`。
///
/// 形参 `enabled`：是否启用。
pub fn format_enabled(enabled: bool) -> &'static str {
    if enabled { "已启用" } else { "已禁用" }
}

/// 右键菜单动作：编辑或复制当前行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowMenuAction {
    /// 编辑当前行。
    Edit,
    /// 复制当前行。
    Copy,
}

impl RowMenuAction {
    /// 返回传给 Slint `TableMenuState.action` 的动作下标：0 编辑、1 复制。
    fn index(self) -> i32 {
        match self {
            RowMenuAction::Edit => 0,
            RowMenuAction::Copy => 1,
        }
    }

    /// 返回菜单项的稳定图标 id；由 Slint 侧映射为 Feather 字形，Rust 不写字体码点。
    fn icon_id(self) -> &'static str {
        match self {
            RowMenuAction::Edit => "edit",
            RowMenuAction::Copy => "copy",
        }
    }
}

/// 菜单激活结果：动作、目标行主键与触发激活的拥有者实例编号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowMenuActivation {
    /// 编辑或复制动作。
    action: RowMenuAction,
    /// 目标行主键。
    row_id: i64,
    /// 激活该菜单的拥有者实例编号。
    owner_id: i32,
}

/// 表格右键菜单状态：包装 `ContextMenuState` 并记录菜单项对应的动作、目标行与拥有者实例。
struct RowMenuModel {
    /// 菜单状态机（打开、选中项、位置与键盘导航）。
    state: ContextMenuState,
    /// 与菜单项同下标的动作列表。
    actions: Vec<RowMenuAction>,
    /// 当前菜单关联的行主键。
    row_id: i64,
    /// 当前菜单拥有者实例编号；`-1` 表示无打开菜单。
    owner_id: i32,
}

/// 打开右键菜单的请求参数：由 Slint 全局回调或测试构造后交给菜单模型。
struct RowMenuRequest<'a> {
    /// 发起请求的实例编号。
    instance_id: i32,
    /// 目标行主键。
    row_id: i64,
    /// 打开位置横坐标。
    x: f32,
    /// 打开位置纵坐标。
    y: f32,
    /// 是否允许编辑。
    allow_edit: bool,
    /// 是否允许复制。
    allow_copy: bool,
    /// 编辑菜单项文案。
    edit_label: &'a str,
    /// 复制菜单项文案。
    copy_label: &'a str,
}

/// 菜单状态快照：在释放模型借用后再写入 Slint 全局属性，避免重入借用冲突。
struct RowMenuSnapshot {
    /// 菜单是否打开。
    open: bool,
    /// 菜单项列表。
    items: Vec<MenuItem>,
    /// 与菜单项同下标的稳定图标 id。
    icons: Vec<&'static str>,
    /// 当前选中项下标。
    selected: Option<usize>,
    /// 打开位置横坐标。
    x: f32,
    /// 打开位置纵坐标。
    y: f32,
    /// 菜单拥有者实例编号。
    owner_id: i32,
}

impl RowMenuModel {
    /// 创建关闭状态的菜单模型。
    fn new() -> Self {
        Self {
            state: ContextMenuState::closed(),
            actions: Vec::new(),
            row_id: -1,
            owner_id: -1,
        }
    }

    /// 当前菜单是否由指定实例打开且处于打开状态。
    ///
    /// 形参 `owner_id`：请求方实例编号。
    fn is_open_for(&self, owner_id: i32) -> bool {
        self.state.open && self.owner_id == owner_id
    }

    /// 按请求中允许的操作生成菜单项并用 `ContextMenuState::open` 打开菜单；无可用项时保持关闭。
    ///
    /// 形参 `request`：菜单打开请求参数（拥有者实例、目标行、位置、允许操作与文案）。
    fn open(&mut self, request: &RowMenuRequest<'_>) {
        if request.instance_id <= 0 {
            self.force_close();
            return;
        }
        let mut items = Vec::new();
        let mut actions = Vec::new();
        if request.allow_edit {
            items.push(MenuItem {
                label: request.edit_label.to_owned(),
                enabled: true,
            });
            actions.push(RowMenuAction::Edit);
        }
        if request.allow_copy {
            items.push(MenuItem {
                label: request.copy_label.to_owned(),
                enabled: true,
            });
            actions.push(RowMenuAction::Copy);
        }
        if items.is_empty() {
            self.force_close();
            return;
        }
        self.actions = actions;
        self.row_id = request.row_id;
        self.owner_id = request.instance_id;
        self.state = ContextMenuState::open(items, request.x, request.y);
    }

    /// 按方向移动菜单选中项；非拥有者实例请求忽略。
    ///
    /// 形参 `owner_id`：请求方实例编号；
    /// 形参 `delta`：移动步数，正数向下、负数向上。
    fn move_selection(&mut self, owner_id: i32, delta: i32) {
        if self.is_open_for(owner_id) {
            self.state.move_selection(delta);
        }
    }

    /// 选中指定菜单项下标；非拥有者请求或已关闭菜单忽略，下标非法时关闭菜单。
    ///
    /// 形参 `owner_id`：请求方实例编号；
    /// 形参 `index`：菜单项下标。
    fn select(&mut self, owner_id: i32, index: i32) {
        if !self.is_open_for(owner_id) {
            return;
        }
        if index < 0 || index as usize >= self.state.items.len() {
            self.force_close();
            return;
        }
        self.state.selected = Some(index as usize);
    }

    /// 激活当前选中项并返回动作、目标行主键与拥有者实例；非拥有者请求忽略。
    ///
    /// 形参 `owner_id`：请求方实例编号。
    fn activate(&mut self, owner_id: i32) -> Option<RowMenuActivation> {
        if !self.is_open_for(owner_id) {
            return None;
        }
        let index = self.state.activate()?;
        let Some(action) = self.actions.get(index).copied() else {
            self.force_close();
            return None;
        };
        let activation = RowMenuActivation {
            action,
            row_id: self.row_id,
            owner_id,
        };
        self.actions.clear();
        self.row_id = -1;
        self.owner_id = -1;
        Some(activation)
    }

    /// 仅当请求方为当前拥有者时关闭菜单。
    ///
    /// 形参 `owner_id`：请求方实例编号。
    fn close_by_owner(&mut self, owner_id: i32) {
        if self.is_open_for(owner_id) {
            self.force_close();
        }
    }

    /// 无视拥有者强制关闭菜单并清空动作、目标行与拥有者。
    fn force_close(&mut self) {
        self.state.close();
        self.actions.clear();
        self.row_id = -1;
        self.owner_id = -1;
    }

    /// 生成当前菜单状态快照。
    fn snapshot(&self) -> RowMenuSnapshot {
        RowMenuSnapshot {
            open: self.state.open,
            items: self.state.items.clone(),
            icons: self.actions.iter().map(|action| action.icon_id()).collect(),
            selected: self.state.selected,
            x: self.state.x,
            y: self.state.y,
            owner_id: self.owner_id,
        }
    }
}

thread_local! {
    /// 表格右键菜单共享模型：Slint 全局回调与外部关闭/复位入口共用同一状态。
    static MENU_MODEL: RefCell<Option<Rc<RefCell<RowMenuModel>>>> = const { RefCell::new(None) };
}

/// 取得（必要时创建）当前线程的表格右键菜单共享模型。
fn menu_model() -> Rc<RefCell<RowMenuModel>> {
    MENU_MODEL.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(model) = slot.as_ref() {
            Rc::clone(model)
        } else {
            let model = Rc::new(RefCell::new(RowMenuModel::new()));
            *slot = Some(Rc::clone(&model));
            model
        }
    })
}

/// 把菜单快照写入 Slint 全局 `TableMenuState`，驱动 `PopupMenu` 的可见性、归属与选中项。
///
/// 形参 `window`：主窗口实例，用于访问 `TableMenuState` 全局；
/// 形参 `snapshot`：要同步的菜单状态快照。
fn sync_menu_state(window: &AppWindow, snapshot: &RowMenuSnapshot) {
    let global = window.global::<TableMenuState>();
    let items: Vec<SlintMenuItem> = snapshot
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| SlintMenuItem {
            label: item.label.clone().into(),
            enabled: item.enabled,
            // 菜单图标为稳定 id，由 Slint 侧映射为字形；Rust 不写字体码点。
            icon: snapshot.icons.get(index).copied().unwrap_or("").into(),
        })
        .collect();
    // 先写入菜单项、选中态与归属，最后切换可见性，避免浮层闪现旧内容。
    global.set_items(ModelRc::new(VecModel::from(items)));
    global.set_selected(
        snapshot
            .selected
            .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX)),
    );
    global.set_x(snapshot.x);
    global.set_y(snapshot.y);
    global.set_owner_id(snapshot.owner_id);
    global.set_open(snapshot.open);
}

/// 递增全局打开请求序号，通知扫描组件刷新显示本次菜单请求。
///
/// 形参 `window`：主窗口实例，用于访问 `TableMenuState` 全局。
fn publish_open_request(window: &AppWindow) {
    let global = window.global::<TableMenuState>();
    global.set_request_seq(global.get_request_seq().saturating_add(1));
}

/// 把菜单激活结果回传给拥有者表格实例：写入动作、行编号与动作归属并递增动作序号。
///
/// 形参 `window`：主窗口实例，用于访问 `TableMenuState` 全局；
/// 形参 `activated`：激活得到的动作、目标行主键与拥有者实例；`None` 表示仅关闭不触发动作。
fn publish_activation(window: &AppWindow, activated: Option<RowMenuActivation>) {
    let Some(activation) = activated else {
        return;
    };
    let global = window.global::<TableMenuState>();
    global.set_action(activation.action.index());
    global.set_row_id(to_slint_id(activation.row_id));
    global.set_action_owner_id(activation.owner_id);
    global.set_action_seq(global.get_action_seq().saturating_add(1));
}

/// 关闭当前打开的表格右键菜单并同步隐藏全部实例浮层（供页面切换调用）。
///
/// 形参 `window`：主窗口实例，用于同步 Slint 全局 `TableMenuState`。
pub fn close_menu(window: &AppWindow) {
    let model = menu_model();
    let snapshot = {
        let mut menu = model.borrow_mut();
        menu.force_close();
        menu.snapshot()
    };
    sync_menu_state(window, &snapshot);
}

/// 复位表格右键菜单全部状态（含动作归属、序号与打开请求序号），供会话切换/结束调用。
///
/// 形参 `window`：主窗口实例，用于同步 Slint 全局 `TableMenuState`。
pub fn reset_menu(window: &AppWindow) {
    let model = menu_model();
    let snapshot = {
        let mut menu = model.borrow_mut();
        *menu = RowMenuModel::new();
        menu.snapshot()
    };
    sync_menu_state(window, &snapshot);
    let global = window.global::<TableMenuState>();
    global.set_action(-1);
    global.set_row_id(-1);
    global.set_action_owner_id(-1);
    global.set_action_seq(0);
    global.set_request_seq(0);
}

/// 把表格右键菜单全局桥接到 Rust `ContextMenuState` 状态机。
///
/// 形参 `window`：主窗口弱引用，用于读写 Slint 全局 `TableMenuState`。
pub fn bind_menu(window: Weak<AppWindow>) {
    let model = menu_model();
    let Some(app) = window.upgrade() else {
        return;
    };
    // 重新绑定窗口时先清空旧窗口残留的菜单状态并同步关闭态。
    let initial_snapshot = {
        let mut menu = model.borrow_mut();
        menu.force_close();
        menu.snapshot()
    };
    sync_menu_state(&app, &initial_snapshot);
    let global = app.global::<TableMenuState>();

    {
        let model = Rc::clone(&model);
        let weak = window.clone();
        global.on_open_requested(
            move |instance_id, row_id, x, y, allow_edit, allow_copy, edit_label, copy_label| {
                // 行编号经 slint_ids 往返转换：负数等非法编号直接忽略。
                let Some(row_id) = from_slint_id(row_id) else {
                    return;
                };
                let snapshot = {
                    let mut menu = model.borrow_mut();
                    menu.open(&RowMenuRequest {
                        instance_id,
                        row_id,
                        x,
                        y,
                        allow_edit,
                        allow_copy,
                        edit_label: edit_label.as_str(),
                        copy_label: copy_label.as_str(),
                    });
                    menu.snapshot()
                };
                if let Some(window) = weak.upgrade() {
                    sync_menu_state(&window, &snapshot);
                    publish_open_request(&window);
                }
            },
        );
    }

    {
        let model = Rc::clone(&model);
        let weak = window.clone();
        global.on_key_requested(move |instance_id, code| {
            // 键盘请求编码：0 上、1 下、2 激活、3 关闭。
            let (snapshot, activated) = {
                let mut menu = model.borrow_mut();
                if !menu.is_open_for(instance_id) {
                    return;
                }
                let activated = match code {
                    0 => {
                        menu.move_selection(instance_id, -1);
                        None
                    }
                    1 => {
                        menu.move_selection(instance_id, 1);
                        None
                    }
                    2 => menu.activate(instance_id),
                    3 => {
                        menu.close_by_owner(instance_id);
                        None
                    }
                    _ => return,
                };
                (menu.snapshot(), activated)
            };
            if let Some(window) = weak.upgrade() {
                sync_menu_state(&window, &snapshot);
                publish_activation(&window, activated);
            }
        });
    }

    {
        let model = Rc::clone(&model);
        let weak = window.clone();
        global.on_select_requested(move |instance_id, index| {
            let (snapshot, activated) = {
                let mut menu = model.borrow_mut();
                if !menu.is_open_for(instance_id) {
                    return;
                }
                menu.select(instance_id, index);
                let activated = menu.activate(instance_id);
                (menu.snapshot(), activated)
            };
            if let Some(window) = weak.upgrade() {
                sync_menu_state(&window, &snapshot);
                publish_activation(&window, activated);
            }
        });
    }

    {
        let model = Rc::clone(&model);
        let weak = window.clone();
        global.on_close_requested(move |instance_id| {
            let snapshot = {
                let mut menu = model.borrow_mut();
                if !menu.is_open_for(instance_id) {
                    return;
                }
                menu.close_by_owner(instance_id);
                menu.snapshot()
            };
            if let Some(window) = weak.upgrade() {
                sync_menu_state(&window, &snapshot);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CellAlign, CellKind, PagedTableState, RowMenuAction, RowMenuActivation, RowMenuModel,
        RowMenuRequest, SelectionState, TableColumnSpec, format_enabled,
    };
    use crate::app::TableColumn;
    use ol_core::paging::{DEFAULT_PAGE_SIZE, PageQuery, SortSpec};

    fn sort_spec(key: &str, ascending: bool) -> SortSpec {
        SortSpec {
            key: key.to_owned(),
            ascending,
        }
    }

    #[test]
    fn should_keep_min_width_and_stretch_separate() {
        let column = TableColumn {
            key: "name".into(),
            title: "名称".into(),
            min_width: 120,
            stretch: 1,
            align: 0,
            kind: 0,
            sortable: true,
        };
        assert_eq!(column.min_width, 120);
        assert_eq!(column.stretch, 1);

        let spec = TableColumnSpec {
            key: "name".to_owned(),
            title: "名称".to_owned(),
            min_width: 120,
            stretch: 1,
            align: CellAlign::Left,
            kind: CellKind::Text,
            sortable: true,
        };
        assert_eq!(spec.min_width, 120);
        assert_eq!(spec.stretch, 1);
    }

    fn menu_request(
        instance_id: i32,
        row_id: i64,
        x: f32,
        y: f32,
        allow_edit: bool,
        allow_copy: bool,
    ) -> RowMenuRequest<'static> {
        RowMenuRequest {
            instance_id,
            row_id,
            x,
            y,
            allow_edit,
            allow_copy,
            edit_label: "编辑",
            copy_label: "复制",
        }
    }

    #[test]
    fn should_default_to_first_page_and_twenty_items() {
        let state = PagedTableState::new();
        let query = state.query();
        assert_eq!(query.page_index, 0);
        assert_eq!(query.page_size, DEFAULT_PAGE_SIZE);
        assert_eq!(query.page_size, 20);
        assert_eq!(query.sort, None);
        assert!(query.filters.is_empty());
        assert_eq!(state.page_index(), 0);
        assert_eq!(state.page_size(), 20);
        assert_eq!(state.total_pages(), 1);
        assert_eq!(state.total_elements(), 0);
        assert!(state.page_ids().is_empty());
        assert_eq!(state.selection_state(), SelectionState::None);
        assert_eq!(state.selection_text(), "未选中");
        assert!(state.selected_ids().is_empty());
        assert_eq!(state.sort(), None);
        // 未取得结果前总页数为 1，请求第 2 页应被忽略。
        let mut fresh = PagedTableState::new();
        assert!(!fresh.request_page(1));
        assert_eq!(fresh.query(), PageQuery::default());
    }

    #[test]
    fn should_cycle_sort_asc_desc_none_and_reset_page_and_selection() {
        let mut fresh = PagedTableState::new();
        assert!(!fresh.cycle_sort(""));
        assert_eq!(fresh.sort(), None);

        let mut state = PagedTableState::new();
        state.apply_result((1..=20).collect(), 41);
        assert!(state.request_page(1));
        state.apply_result((21..=40).collect(), 41);
        state.toggle_row(21);
        assert_eq!(state.page_index(), 1);
        assert_eq!(state.selection_state(), SelectionState::Partial(1));

        // 第一次点击：该列升序，回到首页并清空选中。
        assert!(state.cycle_sort("code"));
        assert_eq!(state.sort(), Some(&sort_spec("code", true)));
        assert_eq!(state.query().sort, Some(sort_spec("code", true)));
        assert_eq!(state.page_index(), 0);
        assert_eq!(state.selection_state(), SelectionState::None);

        // 空排序键忽略：不改变排序、页码与选中。
        state.apply_result((1..=20).collect(), 41);
        assert!(state.request_page(1));
        state.apply_result((21..=40).collect(), 41);
        state.toggle_row(21);
        assert_eq!(state.selection_state(), SelectionState::Partial(1));
        assert!(!state.cycle_sort(""));
        assert_eq!(state.sort(), Some(&sort_spec("code", true)));
        assert_eq!(state.query().sort, Some(sort_spec("code", true)));
        assert_eq!(state.page_index(), 1);
        assert_eq!(state.selection_state(), SelectionState::Partial(1));

        // 第二次点击：同列降序，同样回到首页并清空选中。
        assert!(state.cycle_sort("code"));
        assert_eq!(state.sort(), Some(&sort_spec("code", false)));
        assert_eq!(state.page_index(), 0);
        assert_eq!(state.selection_state(), SelectionState::None);

        // 第三次点击：取消排序，恢复默认排序。
        assert!(state.request_page(2));
        state.apply_result(vec![41], 41);
        state.toggle_row(41);
        assert_eq!(state.selection_state(), SelectionState::All);
        assert!(state.cycle_sort("code"));
        assert_eq!(state.sort(), None);
        assert_eq!(state.page_index(), 0);
        assert_eq!(state.selection_state(), SelectionState::None);

        // 切换到另一列立即升序。
        assert!(state.cycle_sort("name"));
        assert_eq!(state.sort(), Some(&sort_spec("name", true)));
        assert!(state.cycle_sort("code"));
        assert_eq!(state.sort(), Some(&sort_spec("code", true)));
    }

    #[test]
    fn should_clear_selection_on_page_and_page_size_change() {
        let mut state = PagedTableState::new();
        state.apply_result((1..=20).collect(), 41);
        assert_eq!(state.total_pages(), 3);
        assert!(state.request_page(1));
        state.apply_result((21..=40).collect(), 41);
        state.toggle_row(21);
        assert_eq!(state.selection_state(), SelectionState::Partial(1));

        // 修改页大小：仅接受 10/20/50/100，变化时回到首页并清空选中。
        assert!(state.request_page_size(50));
        assert_eq!(state.page_size(), 50);
        assert_eq!(state.page_index(), 0);
        assert_eq!(state.selection_state(), SelectionState::None);
        assert!(!state.request_page_size(50));
        assert!(!state.request_page_size(30));
        assert_eq!(state.page_size(), 50);

        // 重建第 0 页 3 页结果后验证翻页边界。
        assert!(state.request_page_size(20));
        assert_eq!(state.page_size(), 20);
        state.apply_result((1..=20).collect(), 41);
        assert_eq!(state.total_pages(), 3);
        assert!(state.request_page(2));
        state.apply_result(vec![41], 41);
        state.toggle_row(41);
        assert_eq!(state.selection_state(), SelectionState::All);
        assert!(state.request_page(1));
        assert_eq!(state.page_index(), 1);
        assert_eq!(state.selection_state(), SelectionState::None);

        // 越界页码与当前页请求均忽略且不改变页码。
        assert!(!state.request_page(3));
        assert!(!state.request_page(1));
        assert_eq!(state.page_index(), 1);
    }

    #[test]
    fn should_clear_selection_on_every_reload_and_fallback_when_page_emptied() {
        let mut state = PagedTableState::new();
        assert_eq!(state.apply_result((1..=20).collect(), 41), None);
        assert_eq!(state.total_pages(), 3);
        assert_eq!(state.page_index(), 0);
        assert_eq!(state.page_ids().len(), 20);

        // 第 3 页仅剩 1 条：应用该页结果后选中页内唯一行；正常重载清空选中且不触发回退。
        assert!(state.request_page(2));
        assert_eq!(state.apply_result(vec![41], 41), None);
        assert_eq!(state.page_index(), 2);
        assert_eq!(state.page_ids(), &[41]);
        state.toggle_row(41);
        assert_eq!(state.selection_state(), SelectionState::All);
        assert_eq!(state.apply_result(vec![41], 41), None);
        assert_eq!(state.page_index(), 2);
        assert_eq!(state.selection_state(), SelectionState::None);
        assert_eq!(state.page_ids(), &[41]);

        // 第 3 页唯一行被选中即构成当前页全选；删空后剩 40 条 → 2 页：回退到第 2 页并提示重查。
        state.toggle_row(41);
        assert_eq!(state.selection_state(), SelectionState::All);
        assert_eq!(state.apply_result(vec![], 40), Some(1));
        assert_eq!(state.page_index(), 1);
        assert_eq!(state.total_pages(), 2);
        assert_eq!(state.total_elements(), 40);
        assert_eq!(state.selection_state(), SelectionState::None);
        assert!(state.page_ids().is_empty());

        // 回退后的正常重载同样清空选中。
        assert_eq!(state.apply_result((1..=20).collect(), 40), None);
        assert_eq!(state.page_index(), 1);
        assert_eq!(state.selection_state(), SelectionState::None);
        assert_eq!(state.page_ids(), &(1..=20).collect::<Vec<i64>>()[..]);

        // 总数清零时从末页回退到第 0 页。
        let mut state = PagedTableState::new();
        assert_eq!(state.apply_result(vec![1], 41), None);
        assert_eq!(state.total_pages(), 3);
        assert!(state.request_page(2));
        assert_eq!(state.apply_result(vec![], 0), Some(0));
        assert_eq!(state.page_index(), 0);
        assert_eq!(state.total_pages(), 1);
        assert_eq!(state.total_elements(), 0);
        assert_eq!(state.selection_state(), SelectionState::None);

        // 首页空结果不触发回退。
        let mut state = PagedTableState::new();
        assert_eq!(state.apply_result(vec![], 0), None);
        assert_eq!(state.page_index(), 0);
        assert_eq!(state.total_pages(), 1);

        // 首页正常重载也清空选中。
        let mut state = PagedTableState::new();
        state.apply_result(vec![1, 2], 2);
        state.toggle_row(1);
        assert_eq!(state.selection_state(), SelectionState::Partial(1));
        assert_eq!(state.apply_result(vec![1, 2], 2), None);
        assert_eq!(state.selection_state(), SelectionState::None);
    }

    #[test]
    fn should_jump_to_page_with_one_based_input() {
        let mut state = PagedTableState::new();
        state.apply_result((1..=20).collect(), 41);
        assert_eq!(state.total_pages(), 3);

        assert!(state.jump_to_page("2"));
        assert_eq!(state.page_index(), 1);
        assert!(state.jump_to_page(" 3 "));
        assert_eq!(state.page_index(), 2);

        // 非法、非正、越界输入全部忽略且页码不变。
        for input in ["0", "-1", "abc", "", "4", "2.0"] {
            assert!(!state.jump_to_page(input), "输入 {input:?} 应被忽略");
            assert_eq!(state.page_index(), 2);
        }

        // 跳当前页返回 false。
        assert!(!state.jump_to_page("3"));
        assert_eq!(state.page_index(), 2);

        // 有效跳转清空选中：先应用第 3 页数据再选中页内行。
        assert_eq!(state.apply_result(vec![41], 41), None);
        state.toggle_row(41);
        assert_eq!(state.selection_state(), SelectionState::All);
        assert!(state.jump_to_page("1"));
        assert_eq!(state.page_index(), 0);
        assert_eq!(state.selection_state(), SelectionState::None);
    }

    #[test]
    fn should_track_tri_state_selection_and_text() {
        let mut state = PagedTableState::new();
        state.apply_result(vec![31, 12, 23], 3);
        assert_eq!(state.selection_state(), SelectionState::None);
        assert_eq!(state.selection_text(), "未选中");

        state.toggle_row(12);
        assert_eq!(state.selection_state(), SelectionState::Partial(1));
        assert_eq!(state.selection_text(), "已选中 1 项");
        assert_eq!(state.selected_ids(), vec![12]);

        // 页外行编号忽略，不产生选中。
        state.toggle_row(99);
        assert_eq!(state.selected_ids(), vec![12]);
        assert_eq!(state.selection_state(), SelectionState::Partial(1));

        // 取消勾选恢复未选中。
        state.toggle_row(12);
        assert_eq!(state.selection_state(), SelectionState::None);
        state.toggle_row(12);

        // 选中编号输出按主键升序稳定。
        state.toggle_row(31);
        state.toggle_row(23);
        assert_eq!(state.selected_ids(), vec![12, 23, 31]);
        assert_eq!(state.selection_state(), SelectionState::All);
        assert_eq!(state.selection_text(), "已选中 3 项");

        // 全选态再次切换会取消当前页全部选中。
        state.toggle_all();
        assert_eq!(state.selection_state(), SelectionState::None);
        assert_eq!(state.selection_text(), "未选中");
        assert!(state.selected_ids().is_empty());

        // 部分选中时切换全选会选中当前页全部行。
        state.toggle_row(31);
        assert_eq!(state.selection_state(), SelectionState::Partial(1));
        state.toggle_all();
        assert_eq!(state.selection_state(), SelectionState::All);
        assert_eq!(state.selected_ids(), vec![12, 23, 31]);

        // 显式清空选中。
        state.clear_selection();
        assert_eq!(state.selection_state(), SelectionState::None);

        // 筛选变化：清空选中并重置到首页。
        let mut state = PagedTableState::new();
        state.apply_result((1..=20).collect(), 41);
        assert!(state.request_page(1));
        state.apply_result((21..=40).collect(), 41);
        state.toggle_row(21);
        assert_eq!(state.selection_state(), SelectionState::Partial(1));
        state.set_filter("keyword", Some("abc"));
        assert_eq!(state.page_index(), 0);
        assert_eq!(state.selection_state(), SelectionState::None);
        assert_eq!(
            state.query().filters.get("keyword").map(String::as_str),
            Some("abc")
        );
        state.set_filter("keyword", Some(" abc "));
        assert_eq!(
            state.query().filters.get("keyword").map(String::as_str),
            Some("abc")
        );
        // None、空白字符串与全角空格等价清除筛选。
        state.set_filter("keyword", Some("   "));
        assert!(!state.query().filters.contains_key("keyword"));
        state.set_filter("keyword", Some("x"));
        state.set_filter("keyword", None);
        assert!(state.query().filters.is_empty());
        state.set_filter("keyword", Some("y"));
        state.set_filter("keyword", Some("\u{3000}"));
        assert!(state.query().filters.is_empty());
    }

    #[test]
    fn should_format_enabled_cell() {
        assert_eq!(format_enabled(true), "已启用");
        assert_eq!(format_enabled(false), "已禁用");
    }

    #[test]
    fn should_map_cell_and_selection_indices_for_slint() {
        assert_eq!(CellAlign::Left.index(), 0);
        assert_eq!(CellAlign::Center.index(), 1);
        assert_eq!(CellAlign::Right.index(), 2);
        assert_eq!(CellKind::Text.index(), 0);
        assert_eq!(CellKind::Enabled.index(), 1);
        assert_eq!(CellKind::DateTime.index(), 2);
        assert_eq!(CellKind::Number.index(), 3);
        assert_eq!(CellKind::Status.index(), 4);
        assert_eq!(CellKind::Link.index(), 5);
        assert_eq!(SelectionState::None.index(), 0);
        assert_eq!(SelectionState::Partial(2).index(), 1);
        assert_eq!(SelectionState::All.index(), 2);
    }

    #[test]
    fn should_build_row_menu_from_allowed_actions() {
        let mut menu = RowMenuModel::new();
        menu.open(&menu_request(1, 7, 12.0, 34.0, true, true));
        assert!(menu.state.open);
        assert_eq!(menu.owner_id, 1);
        assert_eq!(menu.snapshot().owner_id, 1);
        assert_eq!(menu.state.items.len(), 2);
        assert_eq!(menu.state.items[0].label, "编辑");
        assert_eq!(menu.state.items[1].label, "复制");
        assert_eq!(menu.state.selected, Some(0));
        assert_eq!(menu.state.x, 12.0);
        assert_eq!(menu.state.y, 34.0);
        assert_eq!(
            menu.activate(1),
            Some(RowMenuActivation {
                action: RowMenuAction::Edit,
                row_id: 7,
                owner_id: 1,
            })
        );
        assert!(!menu.state.open);
        assert_eq!(menu.owner_id, -1);

        // 仅允许复制时只有复制项，激活返回复制动作。
        menu.open(&menu_request(2, 9, 0.0, 0.0, false, true));
        assert_eq!(menu.owner_id, 2);
        assert_eq!(menu.state.items.len(), 1);
        assert_eq!(menu.state.items[0].label, "复制");
        assert_eq!(
            menu.activate(2),
            Some(RowMenuActivation {
                action: RowMenuAction::Copy,
                row_id: 9,
                owner_id: 2,
            })
        );

        // 无可用项时不弹出。
        menu.open(&menu_request(3, 11, 0.0, 0.0, false, false));
        assert!(!menu.state.open);
        assert_eq!(menu.owner_id, -1);
        assert!(menu.state.items.is_empty());
        assert_eq!(menu.activate(3), None);
    }

    #[test]
    fn should_keep_table_accessibility_padding_and_scroll_contract() {
        let table = include_str!("../ui/widgets/paginated_table.slint");
        // 表头：非排序列暴露 text 语义与标题标签，可排序列仍由按钮承载语义；标题始终带截断提示。
        assert!(table.contains("accessible-role: text;"));
        assert!(table.contains("accessible-label: root.column.title;"));
        assert!(table.contains("Tooltip {"));
        // 单元格水平 padding 使用主题令牌（7px），表头与数据单元格一致。
        assert!(table.contains("Theme.table-cell-padding"));
        // 排序键与升降序变化都清除当前行；键盘行导航保留横向滚动。
        assert!(table.contains("changed sort-asc"));
        assert!(table.contains("x: -flick.content-x"));

        let theme = include_str!("../ui/theme.slint");
        assert!(theme.contains("table-cell-padding: 7px"));
    }

    /// 滚动条滑块拖动必须按绝对指针坐标计算位移：滑块随拖动移动，若用 thumb-local 的
    /// mouse-x/y 差分，滑块位移会抵消指针位移导致拖不动。横向与纵向共用同一表达式。
    #[test]
    fn should_drag_table_scrollbar_thumb_with_absolute_pointer_coordinates() {
        let table = include_str!("../ui/widgets/paginated_table.slint");
        let thumb_start = table
            .find("thumb-touch := TouchArea")
            .expect("滑块 TouchArea");
        let thumb_end = table[thumb_start..]
            .find("focus-scope := FocusScope")
            .map(|offset| thumb_start + offset)
            .expect("滑块焦点域边界");
        let thumb = &table[thumb_start..thumb_end];
        // 按下与移动两处都取 absolute-position + mouse 的绝对坐标。
        assert_eq!(
            thumb
                .matches("self.absolute-position.y + self.mouse-y")
                .count(),
            2,
            "纵向拖动应以绝对 y 坐标计算"
        );
        assert_eq!(
            thumb
                .matches("self.absolute-position.x + self.mouse-x")
                .count(),
            2,
            "横向拖动应以绝对 x 坐标计算"
        );
        assert!(
            !thumb.contains(
                "self.last-pointer = root.vertical ? self.mouse-y / 1px : self.mouse-x / 1px"
            ),
            "不得使用会随滑块移动漂移的局部坐标"
        );
        // 拖动位移换算：delta * max_scroll / (track - thumb) 并夹在 [0, max_scroll]。
        assert!(thumb.contains("let range = Math.max(root.track-px - root.thumb-length, 1.0);"));
        assert!(
            thumb.contains(
                "root.scroll-to-clamped(root.position + delta * root.max-scroll / range);"
            )
        );
    }

    /// 纯函数校验拖动换算公式：纵向/横向按同一比例换算并将结果夹在有效滚动范围。
    #[test]
    fn should_convert_drag_delta_with_scrollbar_ratio() {
        /// 模拟一帧拖动：返回 (新位置, 新滑块起点)。
        fn drag_frame(
            position: f64,
            last_abs: f64,
            next_abs: f64,
            viewport: f64,
            content: f64,
            track: f64,
        ) -> (f64, f64) {
            let max_scroll = (content - viewport).max(0.0);
            let thumb = if max_scroll > 0.0 {
                (track * viewport / content.max(1.0)).max(24.0)
            } else {
                0.0
            };
            let range = (track - thumb).max(1.0);
            let delta = next_abs - last_abs;
            let next = (position + delta * max_scroll / range).clamp(0.0, max_scroll);
            let offset = if max_scroll > 0.0 {
                (next / max_scroll) * (track - thumb).max(0.0)
            } else {
                0.0
            };
            (next, offset)
        }

        // 纵向：轨道 200、视口 100、内容 300 → max=200、thumb=66.67、range=133.33。
        let (pos, offset) = drag_frame(0.0, 50.0, 80.0, 100.0, 300.0, 200.0);
        assert!((pos - 44.999_999).abs() < 1e-4, "pos={pos}");
        // 拖动后滑块起点随位置前移；若用局部坐标则此处仍为 0。
        assert!(offset > 0.0);
        // 继续下一帧：绝对坐标增量按同一比例累加。
        let (pos2, _) = drag_frame(pos, 80.0, 110.0, 100.0, 300.0, 200.0);
        assert!((pos2 - 90.0).abs() < 1e-3, "pos2={pos2}");
        // 到达上限后夹在 max_scroll。
        let (clamped, _) = drag_frame(pos2, 80.0, 500.0, 100.0, 300.0, 200.0);
        assert_eq!(clamped, 200.0);
        // 横向：轨道 400、视口 200、内容 600 → max=400、thumb=133.33，拖动 100px 绝对位移 → 150。
        let (horizontal, _) = drag_frame(0.0, 10.0, 110.0, 200.0, 600.0, 400.0);
        assert!((horizontal - 150.0).abs() < 1e-9);
        // 负向拖动回到 0 且不越界。
        let (back, _) = drag_frame(horizontal, 110.0, 0.0, 200.0, 600.0, 400.0);
        assert_eq!(back, 0.0);
        // 无溢出时位置恒为 0、不发生除零。
        assert_eq!(drag_frame(0.0, 0.0, 50.0, 100.0, 80.0, 200.0), (0.0, 0.0));
    }

    #[test]
    fn should_map_row_menu_icons_to_stable_ids() {
        let mut menu = RowMenuModel::new();
        menu.open(&menu_request(1, 7, 0.0, 0.0, true, true));
        assert_eq!(menu.snapshot().icons, ["edit", "copy"]);

        // 仅允许复制时图标 id 随菜单项收敛。
        menu.open(&menu_request(1, 7, 0.0, 0.0, false, true));
        assert_eq!(menu.snapshot().icons, ["copy"]);
    }

    #[test]
    fn should_navigate_row_menu_and_select_item() {
        let mut menu = RowMenuModel::new();
        menu.open(&menu_request(1, 5, 0.0, 0.0, true, true));
        menu.move_selection(1, 1);
        assert_eq!(menu.state.selected, Some(1));
        menu.move_selection(1, 1);
        assert_eq!(menu.state.selected, Some(0));
        menu.select(1, 1);
        assert_eq!(
            menu.activate(1),
            Some(RowMenuActivation {
                action: RowMenuAction::Copy,
                row_id: 5,
                owner_id: 1,
            })
        );

        // 非法下标选择会关闭菜单。
        menu.open(&menu_request(2, 6, 0.0, 0.0, true, false));
        menu.select(2, 3);
        assert!(!menu.state.open);
        assert_eq!(menu.activate(2), None);

        // 主动关闭清空动作、拥有者与菜单状态；非拥有者不能关闭。
        menu.open(&menu_request(1, 8, 1.0, 2.0, true, true));
        menu.close_by_owner(2);
        assert!(menu.state.open);
        menu.close_by_owner(1);
        assert!(!menu.state.open);
        assert!(menu.state.items.is_empty());
        assert_eq!(menu.owner_id, -1);
    }

    #[test]
    fn should_isolate_row_menu_owner_and_reject_non_owner_requests() {
        let mut menu = RowMenuModel::new();
        menu.open(&menu_request(1, 7, 10.0, 20.0, true, true));
        assert!(menu.is_open_for(1));
        assert!(!menu.is_open_for(2));

        // 非拥有者的移动/选择/激活/关闭请求全部忽略。
        menu.move_selection(2, 1);
        assert_eq!(menu.state.selected, Some(0));
        menu.select(2, 1);
        assert_eq!(menu.state.selected, Some(0));
        assert_eq!(menu.activate(2), None);
        assert!(menu.state.open);
        menu.close_by_owner(2);
        assert!(menu.state.open);

        // 拥有者正常操作。
        menu.move_selection(1, 1);
        assert_eq!(menu.state.selected, Some(1));

        // 另一实例打开会接管拥有权，原拥有者不能再激活或关闭。
        menu.open(&menu_request(2, 9, 0.0, 0.0, false, true));
        assert_eq!(menu.snapshot().owner_id, 2);
        assert!(!menu.is_open_for(1));
        assert!(menu.is_open_for(2));
        assert_eq!(menu.activate(1), None);
        assert!(menu.state.open);
        assert_eq!(
            menu.activate(2),
            Some(RowMenuActivation {
                action: RowMenuAction::Copy,
                row_id: 9,
                owner_id: 2,
            })
        );
        assert!(!menu.state.open);
        assert_eq!(menu.owner_id, -1);

        // force_close 无视拥有者并清空全部状态（对应 close_menu/reset_menu 底层操作）。
        menu.open(&menu_request(3, 11, 5.0, 6.0, true, true));
        menu.force_close();
        assert!(!menu.state.open);
        assert!(menu.state.items.is_empty());
        assert_eq!(menu.owner_id, -1);
        assert_eq!(menu.row_id, -1);
        assert_eq!(menu.snapshot().owner_id, -1);
        assert!(menu.snapshot().items.is_empty());

        // 非法实例编号不会打开菜单。
        menu.open(&menu_request(0, 12, 0.0, 0.0, true, true));
        assert!(!menu.state.open);
        assert_eq!(menu.owner_id, -1);
    }
}
