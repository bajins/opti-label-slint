//! 数据库查询页：表清单与字段详情的纯逻辑与页面控制器。
//!
//! 核心逻辑：纯函数负责表项显示文案、六列表头、表名与单元格复制文本映射，
//! 均可在无界面环境下单测；[`DatabaseQueryPage`] 持有表清单、选中表、字段详情、
//! 选中单元格与右键菜单状态。表清单与字段查询经后台任务执行，结果回到界面线程后
//! 只更新 Slint 全局 `DatabaseQueryState` 与通知；所有异步结果用进程级递增令牌校验，
//! 避免页面销毁重建后旧结果误投递到新实例。
//!
//! 交互约定：右键表项或单元格时由 Slint 记录指针相对页面根的坐标并转发回调，
//! 页面用 `context_menu::ContextMenuState` 打开单项菜单并同步菜单项、选中项与可见性；
//! 弹出菜单由 `PopupMenu` 渲染，键盘上下移动、回车激活与 Esc 关闭均经状态机驱动。
//! 复制使用系统剪贴板，成功统一提示 `已复制到剪贴板`（空字符串同样复制并提示）。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use ol_core::error::AppError;
use ol_core::javacompat::str::java_is_blank;
use ol_core::service::database_query::{ColumnInfo, DatabaseQueryService, TableInfo};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tracing::warn;

use crate::app::{AppWindow, ColumnRow, DatabaseQueryState, MenuItem as SlintMenuItem, TableItem};
use crate::context_menu::{ContextMenuState, MenuItem};
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::shell::with_current_page;
use crate::toast::ToastKind;

/// 复制成功通知文案（源行为：空字符串也触发复制并提示）。
pub const COPIED_TOAST: &str = "已复制到剪贴板";
/// 数据表右键菜单「复制表名」项文案。
pub const COPY_TABLE_MENU: &str = "复制表名";
/// 字段详情单元格右键菜单「复制」项文案。
pub const COPY_CELL_MENU: &str = "复制";
/// 字段列宽上限（源 `MAX_COLUMN_WIDTH`）：超出后由单元格内折行展示。
pub const FIELD_COLUMN_MAX_WIDTH: i32 = 320;

/// 字段详情表格列数（与表头、列宽模型一致）。
pub const FIELD_COLUMN_COUNT: usize = 6;

/// 单元格左右内边距与边框余量（源 `CELL_PADDING`）。
const FIELD_CELL_PADDING: i32 = 30;
/// 表头额外余量：按 Slint 表头布局调整（左右内边距 14px + 排序图标 20px），保证排序列标题不被省略。
const FIELD_HEADER_EXTRA: i32 = 34;
/// 14px 字号下宽字符（中日韩等）的估算像素宽。
const WIDE_CHAR_WIDTH: i32 = 14;
/// 14px 字号下窄字符（ASCII 等）的估算像素宽。
const NARROW_CHAR_WIDTH: i32 = 7;

/// 字段详情表格列定义：标题与水平对齐（0 左、1 中）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldColumnDef {
    /// 列头标题。
    pub title: &'static str,
    /// 水平对齐：0 左、1 中。
    pub align: i32,
}

/// 字段详情六列定义，顺序与源 `DatabaseQueryView.buildColumnTable` 一致。
pub const FIELD_COLUMNS: [FieldColumnDef; FIELD_COLUMN_COUNT] = [
    FieldColumnDef {
        title: "字段名",
        align: 0,
    },
    FieldColumnDef {
        title: "数据类型",
        align: 0,
    },
    FieldColumnDef {
        title: "可空",
        align: 1,
    },
    FieldColumnDef {
        title: "主键",
        align: 1,
    },
    FieldColumnDef {
        title: "默认值",
        align: 0,
    },
    FieldColumnDef {
        title: "备注",
        align: 0,
    },
];

/// 源 `isTypeWithoutSize` 名单：这些类型即使声明带长度也不展示长度。
const SIZE_LESS_TYPES: [&str; 12] = [
    "INTEGER",
    "BIGINT",
    "SMALLINT",
    "TINYINT",
    "BOOLEAN",
    "BIT",
    "DATE",
    "TIMESTAMP",
    "TIME",
    "BLOB",
    "CLOB",
    "OTHER",
];

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ
        .fetch_add(1, AtomicOrdering::Relaxed)
        .wrapping_add(1)
}

/// 右键菜单来源：无、数据表列表项与字段详情单元格。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupKind {
    /// 无菜单。
    None,
    /// 数据表列表项菜单（复制表名）。
    Table,
    /// 字段详情单元格菜单（复制单元格文本）。
    Cell,
}

impl PopupKind {
    /// 返回传给 Slint `DatabaseQueryState.popup-kind` 的来源下标：0 无、1 表、2 单元格。
    ///
    /// 形参 `self`：菜单来源。
    fn index(self) -> i32 {
        match self {
            PopupKind::None => 0,
            PopupKind::Table => 1,
            PopupKind::Cell => 2,
        }
    }
}

/// 返回数据表列表项显示文案：备注为 Java 空白语义时仅显示表名，否则显示 `表名 - 备注`。
///
/// 形参 `table`：数据表元信息（表名与备注）。
pub fn table_label(table: &TableInfo) -> String {
    if java_is_blank(&table.remark) {
        table.name.clone()
    } else {
        format!("{} - {}", table.name, table.remark)
    }
}

/// 返回字段详情表格的六列表头。
pub fn columns_header() -> [&'static str; FIELD_COLUMN_COUNT] {
    FIELD_COLUMNS.map(|column| column.title)
}

/// 返回数据类型的展示文本。
///
/// 形参 `data_type`：`PRAGMA table_info.type` 返回的声明类型。
///
/// SQLite 声明类型本身可能已带长度（如 `VARCHAR(50)`），此时原样展示，等价于源 JDBC
/// 元数据 `TYPE_NAME + "(" + size + ")"`；源 `isTypeWithoutSize` 名单内的类型
/// （INTEGER/BIGINT/BOOLEAN/DATE 等）即使声明带长度也只展示基础类型；未声明长度时
/// 无法从 SQLite 元数据获知长度，保持原样而不虚构。
pub fn display_type(data_type: &str) -> &str {
    let base = data_type.split('(').next().unwrap_or(data_type).trim();
    if data_type.contains('(')
        && SIZE_LESS_TYPES
            .iter()
            .any(|known| base.eq_ignore_ascii_case(known))
    {
        base
    } else {
        data_type
    }
}

/// 返回字段详情指定列的展示文本；列下标越界返回 `None`。
///
/// 形参 `column`：列元信息；
/// 形参 `col`：列下标（0 字段名、1 数据类型、2 可空、3 主键、4 默认值、5 备注）。
///
/// 展示文本与复制、排序、列宽估算共用同一来源，保证排序键和界面所见一致。
pub fn column_text(column: &ColumnInfo, col: usize) -> Option<&str> {
    match col {
        0 => Some(column.name.as_str()),
        1 => Some(display_type(&column.data_type)),
        2 => Some(column.nullable.as_str()),
        3 => Some(column.primary_key.as_str()),
        4 => Some(column.default_value.as_str()),
        5 => Some(column.remark.as_str()),
        _ => None,
    }
}

/// 估算文本在 14px 字号下的像素宽：宽字符 14px、窄字符 7px。
///
/// 形参 `text`：待估算文本。
fn estimate_text_width(text: &str) -> i32 {
    text.chars()
        .map(|ch| {
            if ch as u32 >= 0x2E80 {
                WIDE_CHAR_WIDTH
            } else {
                NARROW_CHAR_WIDTH
            }
        })
        .sum()
}

/// 按源列宽策略计算字段详情六列的像素宽度。
///
/// 形参 `columns`：当前表全部列元信息。
///
/// 每列宽度取表头宽度（文本估算 + 34px）与所有内容宽度（文本估算 + 30px）的较大者，
/// 上限 [`FIELD_COLUMN_MAX_WIDTH`]；表头宽度优先于上限（与源 `autoResizeColumns` 一致）。
pub fn column_widths(columns: &[ColumnInfo]) -> [i32; FIELD_COLUMN_COUNT] {
    let mut widths = [0; FIELD_COLUMN_COUNT];
    for (col, width) in widths.iter_mut().enumerate() {
        let header = estimate_text_width(FIELD_COLUMNS[col].title) + FIELD_HEADER_EXTRA;
        let content = columns
            .iter()
            .filter_map(|column| column_text(column, col))
            .map(|text| estimate_text_width(text) + FIELD_CELL_PADDING)
            .max()
            .unwrap_or(0);
        *width = content.min(FIELD_COLUMN_MAX_WIDTH).max(header);
    }
    widths
}

/// 按 Java `String.compareTo` 语义比较两个字符串（UTF-16 码元字典序）。
///
/// 形参 `left`：左侧字符串；
/// 形参 `right`：右侧字符串。
pub fn java_string_compare(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// 按指定列对字段详情行做稳定排序。
///
/// 形参 `columns`：字段行列表；
/// 形参 `key`：排序列下标；
/// 形参 `ascending`：是否升序。
///
/// 排序键取 [`column_text`] 的展示文本（与源 TableView 单元格值一致）；列下标越界不排序。
pub fn sort_columns(columns: &mut [ColumnInfo], key: usize, ascending: bool) {
    if key >= FIELD_COLUMN_COUNT {
        return;
    }
    columns.sort_by(|left, right| {
        let order = java_string_compare(
            column_text(left, key).unwrap_or(""),
            column_text(right, key).unwrap_or(""),
        );
        if ascending { order } else { order.reverse() }
    });
}

/// 计算点击列头后的排序状态：同列切换升降序，新列从升序开始。
///
/// 形参 `current`：当前排序状态（列下标、是否升序），未排序为 `None`；
/// 形参 `column`：点击的列下标。非法下标保持当前状态。
pub fn next_sort(current: Option<(usize, bool)>, column: usize) -> Option<(usize, bool)> {
    if column >= FIELD_COLUMN_COUNT {
        return current;
    }
    match current {
        Some((key, ascending)) if key == column => Some((column, !ascending)),
        _ => Some((column, true)),
    }
}

/// 返回右键菜单项的稳定图标 id：表项 `copy-table`、单元格 `copy`，无菜单为空串。
///
/// 形参 `kind`：菜单来源。
fn menu_icon_id(kind: PopupKind) -> &'static str {
    match kind {
        PopupKind::Table => "copy-table",
        PopupKind::Cell => "copy",
        PopupKind::None => "",
    }
}

/// 返回复制数据表名称时的文本。
///
/// 形参 `table`：数据表元信息（表名与备注）。
pub fn copy_text_for_table(table: &TableInfo) -> String {
    table.name.clone()
}

/// 返回字段详情表格指定行列单元格的复制文本；越界返回 `None`。
///
/// 形参 `columns`：当前表的列元信息列表；
/// 形参 `row`：行下标（从 0 开始）；
/// 形参 `col`：列下标（0 字段名、1 数据类型、2 可空、3 主键、4 默认值、5 备注）。
pub fn copy_text_for_cell(columns: &[ColumnInfo], row: usize, col: usize) -> Option<String> {
    column_text(columns.get(row)?, col).map(str::to_owned)
}

/// 按菜单来源构造右键菜单项列表；无菜单来源返回空列表。
///
/// 形参 `kind`：菜单来源。
fn menu_items(kind: PopupKind) -> Vec<MenuItem> {
    let label = match kind {
        PopupKind::Table => COPY_TABLE_MENU,
        PopupKind::Cell => COPY_CELL_MENU,
        PopupKind::None => return Vec::new(),
    };
    vec![MenuItem {
        label: label.to_owned(),
        enabled: true,
    }]
}

/// 数据库查询页控制器：持有表清单、字段详情、选中项与右键菜单状态。
pub struct DatabaseQueryPage {
    /// 启动流控制器弱引用，避免控制器与页面实例形成引用环。
    controller: Weak<StartupController>,
    /// 当前表清单（含表备注，用于复制与文案计算）。
    tables: RefCell<Vec<TableInfo>>,
    /// 当前选中表名；未选中时为 `None`。
    selected_table: RefCell<Option<String>>,
    /// 当前选中表的字段元信息。
    columns: RefCell<Vec<ColumnInfo>>,
    /// 字段详情排序状态：排序列下标与是否升序；`None` 表示源顺序。
    sort: Cell<Option<(usize, bool)>>,
    /// 当前选中单元格（行、列下标）；未选中时为 `None`。
    selected_cell: Cell<Option<(usize, usize)>>,
    /// 右键菜单状态机（打开、选中项、位置与键盘导航）。
    menu: RefCell<ContextMenuState>,
    /// 当前右键菜单来源。
    menu_kind: Cell<PopupKind>,
    /// 是否已在本次页面实例内触发过首次加载。
    loaded: Cell<bool>,
    /// 表清单查询请求令牌，用于丢弃乱序或跨实例的旧结果。
    tables_token: Cell<u64>,
    /// 字段详情查询请求令牌，用于丢弃乱序或跨实例的旧结果。
    columns_token: Cell<u64>,
}

impl DatabaseQueryPage {
    /// 在后台重新加载数据表清单；成功时替换列表并清空选中表、字段详情与菜单。
    ///
    /// 形参 `controller`：启动流控制器，提供数据库查询服务与后台任务入口。
    fn reload_tables(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let Some(service) = database_query_service(controller) else {
            window.global::<DatabaseQueryState>().set_loading(false);
            return;
        };
        let token = next_request_token();
        self.tables_token.set(token);
        window.global::<DatabaseQueryState>().set_loading(true);
        controller.spawn_task(
            move || service.list_tables(),
            move |controller, result| deliver_tables_result(controller, token, result),
        );
    }

    /// 选中指定数据表并在后台加载其字段详情；重复选中同一表时忽略。
    ///
    /// 形参 `controller`：启动流控制器，提供数据库查询服务与后台任务入口；
    /// 形参 `name`：目标表名。
    ///
    /// 切换表时立即清空右表、选中单元格与加载态；字段查询失败时清空右表并提示错误。
    fn select_table(&self, controller: &Rc<StartupController>, name: &str) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        if self.selected_table.borrow().as_deref() == Some(name) {
            return;
        }
        *self.selected_table.borrow_mut() = Some(name.to_owned());
        self.columns.borrow_mut().clear();
        self.selected_cell.set(None);
        let global = window.global::<DatabaseQueryState>();
        global.set_selected_table(name.into());
        let table_index = self
            .tables
            .borrow()
            .iter()
            .position(|table| table.name == name)
            .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX));
        global.set_selected_table_index(table_index);
        sync_columns(&window, &[]);
        sync_cell_selection(&window, None);
        let Some(service) = database_query_service(controller) else {
            global.set_loading(false);
            return;
        };
        let token = next_request_token();
        self.columns_token.set(token);
        global.set_loading(true);
        let table = name.to_owned();
        controller.spawn_task(
            move || service.list_columns(&table),
            move |controller, result| deliver_columns_result(controller, token, result),
        );
    }
}

impl PageController for DatabaseQueryPage {
    /// 首次激活时写入六列表头、像素列宽与排序状态并加载表清单；再次激活复用已加载状态。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let global = window.global::<DatabaseQueryState>();
        global.set_headers(headers_model());
        global.set_column_widths(widths_model(&self.columns.borrow()));
        sync_sort(&window, self);
        // 页面为非缓存页，离开即销毁；重新进入时复位可能残留的全局右键菜单状态。
        close_popup_state(self);
        sync_popup(&window, self);
        if self.loaded.replace(true) {
            return;
        }
        self.reload_tables(&controller);
    }

    /// 以 `&dyn Any` 暴露自身，供当前页下转型访问。
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 创建数据库查询页控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<DatabaseQueryPage> {
    Rc::new(DatabaseQueryPage {
        controller: Rc::downgrade(controller),
        tables: RefCell::new(Vec::new()),
        selected_table: RefCell::new(None),
        columns: RefCell::new(Vec::new()),
        sort: Cell::new(None),
        selected_cell: Cell::new(None),
        menu: RefCell::new(ContextMenuState::closed()),
        menu_kind: Cell::new(PopupKind::None),
        loaded: Cell::new(false),
        tables_token: Cell::new(0),
        columns_token: Cell::new(0),
    })
}

/// 绑定数据库查询页的全部 Slint 全局回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let global = window.global::<DatabaseQueryState>();
    global.set_headers(headers_model());
    global.set_column_widths(widths_model(&[]));
    global.set_sort_column(-1);
    global.set_sort_asc(true);

    {
        let controller = Rc::clone(controller);
        global.on_refresh_clicked(move || refresh_clicked(&controller));
    }

    {
        let controller = Rc::clone(controller);
        global.on_table_selected(move |name| table_selected(&controller, name));
    }

    {
        let controller = Rc::clone(controller);
        global.on_cell_selected(move |row, col| cell_selected(&controller, row, col));
    }

    {
        let controller = Rc::clone(controller);
        global.on_sort_requested(move |column| request_sort(&controller, column));
    }

    {
        let controller = Rc::clone(controller);
        global.on_copy_table_requested(move || copy_table_requested(&controller));
    }

    {
        let controller = Rc::clone(controller);
        global.on_copy_cell_requested(move |row, col| copy_cell_requested(&controller, row, col));
    }

    {
        let controller = Rc::clone(controller);
        global.on_popup_select(move |index| popup_select(&controller, index));
    }

    {
        let controller = Rc::clone(controller);
        global.on_popup_move(move |delta| popup_move(&controller, delta));
    }

    {
        let controller = Rc::clone(controller);
        global.on_popup_close(move || popup_close(&controller));
    }

    {
        let controller = Rc::clone(controller);
        global.on_key_copy(move || key_copy(&controller));
    }
}

/// 重置数据库查询页全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例，用于同步 `DatabaseQueryState`。
pub fn reset_page_globals(window: &AppWindow) {
    let global = window.global::<DatabaseQueryState>();
    global.set_tables(ModelRc::new(VecModel::from(Vec::<TableItem>::new())));
    global.set_selected_table("".into());
    global.set_selected_table_index(-1);
    global.set_columns(ModelRc::new(VecModel::from(Vec::<ColumnRow>::new())));
    global.set_headers(headers_model());
    global.set_column_widths(widths_model(&[]));
    global.set_sort_column(-1);
    global.set_sort_asc(true);
    global.set_selected_row(-1);
    global.set_selected_col(-1);
    global.set_loading(false);
    global.set_focus_zone(0);
    global.set_popup_open(false);
    global.set_popup_kind(0);
    global.set_popup_items(ModelRc::new(VecModel::from(Vec::<SlintMenuItem>::new())));
    global.set_popup_x(0.0);
    global.set_popup_y(0.0);
    global.set_popup_selected(-1);
}

/// 取得数据库查询服务；配置服务尚未就绪时提示错误通知并返回 `None`。
///
/// 形参 `controller`：启动流控制器。
fn database_query_service(controller: &Rc<StartupController>) -> Option<Arc<DatabaseQueryService>> {
    let service = controller
        .context
        .config_services
        .get()
        .map(|services| Arc::clone(&services.database_query));
    if service.is_none() {
        controller.toast(ToastKind::Error, "配置服务尚未就绪");
    }
    service
}

/// 以错误通知提示服务错误；不可预期的内部故障额外记录告警日志。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `action`：失败动作描述（用于日志上下文）；
/// 形参 `error`：服务返回的错误。
fn notify_service_error(controller: &Rc<StartupController>, action: &str, error: &AppError) {
    if matches!(error, AppError::Internal(_)) {
        warn!("{action}失败：{error}");
    }
    controller.toast(ToastKind::Error, error.to_string());
}

/// 把文本写入系统剪贴板并提示结果；空字符串同样执行复制并提示成功。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `text`：待复制文本。
fn copy_text(controller: &StartupController, text: &str) {
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text.to_owned())) {
        Ok(()) => controller.toast(ToastKind::Success, COPIED_TOAST),
        Err(error) => controller.toast(ToastKind::Error, format!("复制到剪贴板失败: {error}")),
    }
}

/// 把表清单转换为 Slint 表项模型。
///
/// 形参 `window`：主窗口实例；
/// 形参 `tables`：表元信息列表。
fn sync_tables(window: &AppWindow, tables: &[TableInfo]) {
    let items: Vec<TableItem> = tables
        .iter()
        .map(|table| TableItem {
            name: table.name.clone().into(),
            label: table_label(table).into(),
        })
        .collect();
    window
        .global::<DatabaseQueryState>()
        .set_tables(ModelRc::new(VecModel::from(items)));
}

/// 把列元信息转换为 Slint 字段行模型并写入全局。
///
/// 形参 `window`：主窗口实例；
/// 形参 `columns`：列元信息列表。
fn sync_columns(window: &AppWindow, columns: &[ColumnInfo]) {
    let rows: Vec<ColumnRow> = columns
        .iter()
        .map(|column| ColumnRow {
            name: column.name.clone().into(),
            data_type: display_type(&column.data_type).into(),
            nullable: column.nullable.clone().into(),
            primary_key: column.primary_key.clone().into(),
            default_value: column.default_value.clone().into(),
            remark: column.remark.clone().into(),
        })
        .collect();
    let global = window.global::<DatabaseQueryState>();
    global.set_columns(ModelRc::new(VecModel::from(rows)));
    global.set_column_widths(widths_model(columns));
}

/// 把选中单元格同步到 Slint 全局；未选中时行列为 -1。
///
/// 形参 `window`：主窗口实例；
/// 形参 `selected`：选中单元格行列下标。
fn sync_cell_selection(window: &AppWindow, selected: Option<(usize, usize)>) {
    let (row, col) = selected.map_or((-1, -1), |(row, col)| {
        (
            i32::try_from(row).unwrap_or(i32::MAX),
            i32::try_from(col).unwrap_or(i32::MAX),
        )
    });
    let global = window.global::<DatabaseQueryState>();
    global.set_selected_row(row);
    global.set_selected_col(col);
}

/// 把字段详情排序状态同步到 Slint 全局。
///
/// 形参 `window`：主窗口实例；
/// 形参 `page`：数据库查询页控制器。
fn sync_sort(window: &AppWindow, page: &DatabaseQueryPage) {
    let global = window.global::<DatabaseQueryState>();
    match page.sort.get() {
        Some((column, ascending)) => {
            global.set_sort_column(i32::try_from(column).unwrap_or(i32::MAX));
            global.set_sort_asc(ascending);
        }
        None => {
            global.set_sort_column(-1);
            global.set_sort_asc(true);
        }
    }
}

/// 按当前排序状态对字段行做稳定排序，并清除旧的单元格选中坐标。
///
/// 排序后行顺序变化，原选中坐标已指向另一条记录，继续保留高亮/复制目标会误导用户，
/// 因此与刷新结果一致地清空选中单元格（对齐源 TableView 重排后清除选择的行为）。
///
/// 形参 `columns`：字段行列表；
/// 形参 `sort`：当前排序状态（列下标与是否升序）；
/// 形参 `selected`：选中单元格坐标单元。
fn sort_and_clear_selection(
    columns: &mut [ColumnInfo],
    sort: Option<(usize, bool)>,
    selected: &Cell<Option<(usize, usize)>>,
) {
    if let Some((column, ascending)) = sort {
        sort_columns(columns, column, ascending);
    }
    selected.set(None);
}

/// 构造字段列像素宽度的 Slint 模型。
///
/// 形参 `columns`：字段行列表，用于按内容估算列宽。
fn widths_model(columns: &[ColumnInfo]) -> ModelRc<i32> {
    ModelRc::new(VecModel::from(column_widths(columns).to_vec()))
}

/// 构造六列表头的 Slint 字符串模型。
fn headers_model() -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        columns_header()
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}

/// 校验 Slint 回传的单元格行列是否落在当前字段详情范围内。
///
/// 形参 `page`：数据库查询页控制器；
/// 形参 `row`：Slint 回传的行下标；
/// 形参 `col`：Slint 回传的列下标。
fn valid_cell(page: &DatabaseQueryPage, row: i32, col: i32) -> Option<(usize, usize)> {
    let row = usize::try_from(row).ok()?;
    let col = usize::try_from(col).ok()?;
    if row < page.columns.borrow().len() && col < FIELD_COLUMN_COUNT {
        Some((row, col))
    } else {
        None
    }
}

/// 关闭右键菜单状态并复位来源标记。
///
/// 形参 `page`：数据库查询页控制器。
fn close_popup_state(page: &DatabaseQueryPage) {
    page.menu.borrow_mut().close();
    page.menu_kind.set(PopupKind::None);
}

/// 把页面内右键菜单状态快照同步到 Slint 全局 `DatabaseQueryState`。
///
/// 形参 `window`：主窗口实例；
/// 形参 `page`：数据库查询页控制器。
fn sync_popup(window: &AppWindow, page: &DatabaseQueryPage) {
    let global = window.global::<DatabaseQueryState>();
    let menu = page.menu.borrow();
    let items: Vec<SlintMenuItem> = menu
        .items
        .iter()
        .map(|item| SlintMenuItem {
            label: item.label.clone().into(),
            enabled: item.enabled,
            // 菜单图标为稳定 id，由 Slint PopupMenu 映射为 Feather 字形；Rust 不写字体码点。
            icon: menu_icon_id(page.menu_kind.get()).into(),
        })
        .collect();
    global.set_popup_items(ModelRc::new(VecModel::from(items)));
    global.set_popup_selected(
        menu.selected
            .map_or(-1, |index| i32::try_from(index).unwrap_or(i32::MAX)),
    );
    global.set_popup_x(menu.x);
    global.set_popup_y(menu.y);
    global.set_popup_kind(page.menu_kind.get().index());
    global.set_popup_open(menu.open);
}

/// 以 Slint 记录的右键菜单位置打开指定来源的右键菜单并同步全局。
///
/// 形参 `window`：主窗口实例；
/// 形参 `page`：数据库查询页控制器；
/// 形参 `kind`：菜单来源（表或单元格）。
fn open_menu(window: &AppWindow, page: &DatabaseQueryPage, kind: PopupKind) {
    let global = window.global::<DatabaseQueryState>();
    let x = global.get_popup_x();
    let y = global.get_popup_y();
    *page.menu.borrow_mut() = ContextMenuState::open(menu_items(kind), x, y);
    page.menu_kind.set(kind);
    sync_popup(window, page);
}

/// 返回当前选中表的复制文本；无选中表或表已不在清单中时返回 `None`。
///
/// 形参 `page`：数据库查询页控制器。
fn copy_selected_table(page: &DatabaseQueryPage) -> Option<String> {
    let selected = page.selected_table.borrow();
    let name = selected.as_deref()?;
    let tables = page.tables.borrow();
    let table = tables.iter().find(|table| table.name == name)?;
    Some(copy_text_for_table(table))
}

/// 返回当前选中单元格的复制文本；无选中或已越界时返回 `None`。
///
/// 形参 `page`：数据库查询页控制器。
fn copy_selected_cell(page: &DatabaseQueryPage) -> Option<String> {
    let (row, col) = page.selected_cell.get()?;
    let columns = page.columns.borrow();
    copy_text_for_cell(&columns, row, col)
}

/// 处理工具栏「刷新」：重新加载数据表清单。
///
/// 形参 `controller`：启动流控制器。
fn refresh_clicked(controller: &Rc<StartupController>) {
    let _ = with_current_page(controller, |page: &DatabaseQueryPage| {
        page.reload_tables(controller);
    });
}

/// 处理数据表列表选择：切换选中表并加载字段详情。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `name`：界面回传的表名。
fn table_selected(controller: &Rc<StartupController>, name: SharedString) {
    let _ = with_current_page(controller, |page: &DatabaseQueryPage| {
        page.select_table(controller, name.as_str());
    });
}

/// 处理字段详情单元格点击：记录并高亮选中单元格。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row`：界面回传的行下标；
/// 形参 `col`：界面回传的列下标。
fn cell_selected(controller: &Rc<StartupController>, row: i32, col: i32) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, |page: &DatabaseQueryPage| {
        let cell = valid_cell(page, row, col);
        page.selected_cell.set(cell);
        sync_cell_selection(&window, cell);
    });
}

/// 处理字段详情列头点击：同列切换升降序、新列从升序开始，并按展示文本稳定排序。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `column`：界面回传的列下标（0..5）。
fn request_sort(controller: &Rc<StartupController>, column: i32) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let Ok(column) = usize::try_from(column) else {
        return;
    };
    let _ = with_current_page(controller, |page: &DatabaseQueryPage| {
        let next = next_sort(page.sort.get(), column);
        if next == page.sort.get() {
            return;
        }
        page.sort.set(next);
        sort_and_clear_selection(
            &mut page.columns.borrow_mut(),
            page.sort.get(),
            &page.selected_cell,
        );
        sync_columns(&window, &page.columns.borrow());
        sync_cell_selection(&window, None);
        sync_sort(&window, page);
    });
}

/// 处理数据表右键：在记录坐标处打开「复制表名」菜单。
///
/// 形参 `controller`：启动流控制器。
fn copy_table_requested(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, |page: &DatabaseQueryPage| {
        if page.selected_table.borrow().is_none() {
            return;
        }
        open_menu(&window, page, PopupKind::Table);
    });
}

/// 处理单元格右键：选中目标单元格并在记录坐标处打开「复制」菜单。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row`：右键命中的行下标；
/// 形参 `col`：右键命中的列下标。
fn copy_cell_requested(controller: &Rc<StartupController>, row: i32, col: i32) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, |page: &DatabaseQueryPage| {
        let Some(cell) = valid_cell(page, row, col) else {
            return;
        };
        page.selected_cell.set(Some(cell));
        sync_cell_selection(&window, Some(cell));
        open_menu(&window, page, PopupKind::Cell);
    });
}

/// 激活右键菜单指定下标项并复制对应文本，随后关闭菜单。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：弹出菜单激活项下标。
fn popup_select(controller: &Rc<StartupController>, index: i32) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let text = with_current_page(controller, |page: &DatabaseQueryPage| {
        if !page.menu.borrow().open {
            return None;
        }
        let Ok(index) = usize::try_from(index) else {
            close_popup_state(page);
            sync_popup(&window, page);
            return None;
        };
        let kind = {
            let mut menu = page.menu.borrow_mut();
            if index >= menu.items.len() {
                menu.close();
                PopupKind::None
            } else {
                // 以弹出菜单激活下标对齐状态机选中项，再经状态机激活并关闭菜单。
                menu.selected = Some(index);
                if menu.activate().is_some() {
                    page.menu_kind.get()
                } else {
                    PopupKind::None
                }
            }
        };
        page.menu_kind.set(PopupKind::None);
        sync_popup(&window, page);
        match kind {
            PopupKind::Table => copy_selected_table(page),
            PopupKind::Cell => copy_selected_cell(page),
            PopupKind::None => None,
        }
    });
    if let Some(Some(text)) = text {
        copy_text(controller, &text);
    }
}

/// 处理右键菜单键盘上下移动：经状态机移动选中项并同步高亮。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `delta`：移动步数，正数向下、负数向上。
fn popup_move(controller: &Rc<StartupController>, delta: i32) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, |page: &DatabaseQueryPage| {
        {
            let mut menu = page.menu.borrow_mut();
            if !menu.open {
                return;
            }
            menu.move_selection(delta);
        }
        sync_popup(&window, page);
    });
}

/// 关闭右键菜单并同步隐藏浮层（点击遮罩或按 Esc 触发）。
///
/// 形参 `controller`：启动流控制器。
fn popup_close(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, |page: &DatabaseQueryPage| {
        close_popup_state(page);
        sync_popup(&window, page);
    });
}

/// 处理列表/表格焦点域的 Ctrl+C：按焦点区域复制选中表名或选中单元格。
///
/// 形参 `controller`：启动流控制器。
fn key_copy(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let zone = window.global::<DatabaseQueryState>().get_focus_zone();
    let text = with_current_page(controller, |page: &DatabaseQueryPage| match zone {
        // 1 数据表列表；2 字段详情表。
        1 => copy_selected_table(page),
        2 => copy_selected_cell(page),
        _ => None,
    });
    if let Some(Some(text)) = text {
        copy_text(controller, &text);
    }
}

/// 把表清单查询结果投递到当前数据库查询页；令牌不匹配或页面已切换时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起查询时的请求令牌；
/// 形参 `result`：后台查询结果。
fn deliver_tables_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<Vec<TableInfo>, AppError>,
) {
    let _ = with_current_page(controller, |page: &DatabaseQueryPage| {
        if page.tables_token.get() != token {
            return;
        }
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let global = window.global::<DatabaseQueryState>();
        match result {
            Ok(tables) => {
                *page.tables.borrow_mut() = tables;
                page.selected_table.borrow_mut().take();
                page.columns.borrow_mut().clear();
                page.selected_cell.set(None);
                // 使在途字段查询作废，避免旧表列信息覆盖刷新后的空状态。
                page.columns_token.set(next_request_token());
                close_popup_state(page);
                sync_popup(&window, page);
                sync_tables(&window, &page.tables.borrow());
                sync_columns(&window, &page.columns.borrow());
                sync_cell_selection(&window, None);
                global.set_selected_table("".into());
                global.set_selected_table_index(-1);
                global.set_loading(false);
            }
            Err(error) => {
                global.set_loading(false);
                notify_service_error(controller, "加载数据表", &error);
            }
        }
    });
}

/// 把字段详情查询结果投递到当前数据库查询页；令牌不匹配或页面已切换时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起查询时的请求令牌；
/// 形参 `result`：后台查询结果。
fn deliver_columns_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<Vec<ColumnInfo>, AppError>,
) {
    let _ = with_current_page(controller, |page: &DatabaseQueryPage| {
        if page.columns_token.get() != token {
            return;
        }
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let global = window.global::<DatabaseQueryState>();
        match result {
            Ok(columns) => {
                *page.columns.borrow_mut() = columns;
                // 源 TableView 的列排序在数据刷新后保持生效：按当前排序键重排新结果。
                sort_and_clear_selection(
                    &mut page.columns.borrow_mut(),
                    page.sort.get(),
                    &page.selected_cell,
                );
                sync_columns(&window, &page.columns.borrow());
                sync_cell_selection(&window, None);
                global.set_loading(false);
            }
            Err(error) => {
                page.columns.borrow_mut().clear();
                page.selected_cell.set(None);
                sync_columns(&window, &page.columns.borrow());
                sync_cell_selection(&window, None);
                global.set_loading(false);
                notify_service_error(controller, "加载字段信息", &error);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use ol_core::service::database_query::{ColumnInfo, TableInfo};

    use super::{
        COPIED_TOAST, COPY_CELL_MENU, COPY_TABLE_MENU, FIELD_COLUMN_MAX_WIDTH, PopupKind,
        column_text, column_widths, columns_header, copy_text_for_cell, copy_text_for_table,
        display_type, java_string_compare, menu_icon_id, menu_items, next_sort,
        sort_and_clear_selection, sort_columns, table_label,
    };
    use crate::context_menu::{ContextMenuState, MenuItem};
    use std::cell::Cell;
    use std::cmp::Ordering;

    /// 构造带指定备注的数据表元信息。
    fn table(remark: &str) -> TableInfo {
        TableInfo {
            name: "users".to_owned(),
            remark: remark.to_owned(),
        }
    }

    /// 构造覆盖全部六列展示字段的列元信息。
    fn sample_column() -> ColumnInfo {
        ColumnInfo {
            name: "username".to_owned(),
            data_type: "VARCHAR(50)".to_owned(),
            nullable: "NOT NULL".to_owned(),
            primary_key: "PK".to_owned(),
            default_value: "'alice'".to_owned(),
            remark: "用户名".to_owned(),
        }
    }

    #[test]
    fn should_format_table_label_with_or_without_remark() {
        // 空串与 Java 空白字符（半角空格、制表符、全角空格）均只显示表名。
        for blank in ["", "   ", "\t", "\u{3000}"] {
            assert_eq!(table_label(&table(blank)), "users");
        }
        // NBSP 不属于 Java 空白，按非空备注拼接。
        assert_eq!(table_label(&table("\u{00A0}")), "users - \u{00A0}");
        assert_eq!(table_label(&table("用户表")), "users - 用户表");
    }

    #[test]
    fn should_expose_column_headers_in_order() {
        assert_eq!(
            columns_header(),
            ["字段名", "数据类型", "可空", "主键", "默认值", "备注"]
        );
        assert_eq!(columns_header().len(), 6);
    }

    #[test]
    fn should_pick_copy_text_for_table_and_cell() {
        let t = table("用户表");
        assert_eq!(copy_text_for_table(&t), "users");

        let columns = vec![
            sample_column(),
            ColumnInfo {
                name: "remark".to_owned(),
                data_type: "TEXT".to_owned(),
                nullable: "NULL".to_owned(),
                primary_key: String::new(),
                default_value: String::new(),
                remark: String::new(),
            },
        ];
        let expected = [
            "username",
            "VARCHAR(50)",
            "NOT NULL",
            "PK",
            "'alice'",
            "用户名",
        ];
        for (col, text) in expected.iter().enumerate() {
            assert_eq!(copy_text_for_cell(&columns, 0, col).as_deref(), Some(*text));
        }
        // 有效单元格的空字段也返回空串而非 None。
        assert_eq!(copy_text_for_cell(&columns, 1, 3).as_deref(), Some(""));
        assert_eq!(copy_text_for_cell(&columns, 1, 4).as_deref(), Some(""));
        // 行越界、列越界返回 None。
        assert_eq!(copy_text_for_cell(&columns, 2, 0), None);
        assert_eq!(copy_text_for_cell(&columns, 0, 6), None);
        assert_eq!(copy_text_for_cell(&[], 0, 0), None);
    }

    #[test]
    fn should_build_copy_menu_items_and_kind_indices() {
        assert_eq!(COPIED_TOAST, "已复制到剪贴板");
        assert_eq!(COPY_TABLE_MENU, "复制表名");
        assert_eq!(COPY_CELL_MENU, "复制");
        assert_eq!(PopupKind::None.index(), 0);
        assert_eq!(PopupKind::Table.index(), 1);
        assert_eq!(PopupKind::Cell.index(), 2);

        let table_items = menu_items(PopupKind::Table);
        assert_eq!(
            table_items,
            vec![MenuItem {
                label: "复制表名".to_owned(),
                enabled: true,
            }]
        );
        let cell_items = menu_items(PopupKind::Cell);
        assert_eq!(
            cell_items,
            vec![MenuItem {
                label: "复制".to_owned(),
                enabled: true,
            }]
        );
        assert!(menu_items(PopupKind::None).is_empty());

        // 状态机按同一菜单项打开、跳过禁用项/循环移动、激活后关闭。
        let mut state = ContextMenuState::open(table_items, 12.0, 34.0);
        assert!(state.open);
        assert_eq!(state.selected, Some(0));
        state.move_selection(1);
        assert_eq!(state.selected, Some(0));
        assert_eq!(state.activate(), Some(0));
        assert!(!state.open);
    }

    #[test]
    fn should_display_declared_type_with_length_and_source_size_rules() {
        // SQLite 声明类型已带长度时原样展示（源 JDBC 元数据拼 size 的等价结果）。
        assert_eq!(display_type("VARCHAR(50)"), "VARCHAR(50)");
        assert_eq!(display_type("DECIMAL(10,2)"), "DECIMAL(10,2)");
        assert_eq!(display_type("TEXT"), "TEXT");
        assert_eq!(display_type("INTEGER"), "INTEGER");
        // 源 isTypeWithoutSize 对无长度语义的类型即使声明带长度也不展示长度。
        assert_eq!(display_type("INTEGER(8)"), "INTEGER");
        assert_eq!(display_type("bigint(20)"), "bigint");
        // 未声明长度且无法从 SQLite 元数据获知时保持原样，不虚构长度。
        assert_eq!(display_type("VARCHAR"), "VARCHAR");
        assert_eq!(display_type(""), "");
    }

    #[test]
    fn should_compute_pixel_column_widths_from_header_and_content() {
        // 空表按六列表头文字估算宽度（14px 宽字符 14、窄字符 7，表头额外 34）。
        assert_eq!(column_widths(&[]), [76, 90, 62, 62, 76, 62]);

        // 有数据时取表头与内容（单元格 padding 30）的较大者。
        let columns = vec![sample_column()];
        assert_eq!(column_widths(&columns), [86, 107, 86, 62, 79, 72]);

        // 长文本封顶 320px 触发单元格内折行。
        let long = ColumnInfo {
            name: "x".repeat(100),
            data_type: "VARCHAR(50)".to_owned(),
            nullable: "NOT NULL".to_owned(),
            primary_key: String::new(),
            default_value: String::new(),
            remark: String::new(),
        };
        let widths = column_widths(&[long]);
        assert_eq!(widths[0], FIELD_COLUMN_MAX_WIDTH);
        assert!(widths.iter().all(|width| *width <= FIELD_COLUMN_MAX_WIDTH));
        assert_eq!(widths[1], 107);
    }

    #[test]
    fn should_sort_field_columns_in_java_string_order() {
        // Java String.compareTo 按 UTF-16 码元排序：大写在小写前、前缀在扩展串前。
        assert_eq!(java_string_compare("A", "a"), Ordering::Less);
        assert_eq!(java_string_compare("a", "aa"), Ordering::Less);
        assert_eq!(java_string_compare("用户", "用户表"), Ordering::Less);
        assert_eq!(java_string_compare("same", "same"), Ordering::Equal);
        // 补充平面字符的代理项 D83D < FFFD：Java 中 emoji 排在 U+FFFD 之前（Rust 字符序相反）。
        assert_eq!(java_string_compare("\u{1F600}", "\u{FFFD}"), Ordering::Less);

        let column = |name: &str, data_type: &str| ColumnInfo {
            name: name.to_owned(),
            data_type: data_type.to_owned(),
            nullable: String::new(),
            primary_key: String::new(),
            default_value: String::new(),
            remark: String::new(),
        };
        let mut columns = vec![
            column("b", "z"),
            column("A", "y"),
            column("a", "x"),
            column("aa", "w"),
        ];
        sort_columns(&mut columns, 0, true);
        let names: Vec<&str> = columns.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["A", "a", "aa", "b"]);
        sort_columns(&mut columns, 0, false);
        let names: Vec<&str> = columns.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["b", "aa", "a", "A"]);

        // 按显示后的类型列排序，且同键保持原顺序（稳定排序）。
        let mut rows = vec![
            column("one", "INTEGER"),
            column("two", "TEXT"),
            column("three", "INTEGER(8)"),
        ];
        sort_columns(&mut rows, 1, true);
        let names: Vec<&str> = rows.iter().map(|item| item.name.as_str()).collect();
        // 展示值：INTEGER、INTEGER、TEXT；前两行保持源顺序。
        assert_eq!(names, ["one", "three", "two"]);
        assert_eq!(column_text(&rows[2], 1), Some("TEXT"));
        assert_eq!(column_text(&rows[0], 1), Some("INTEGER"));
        assert_eq!(column_text(&rows[0], 6), None);

        // 越界排序键不改变顺序。
        let before: Vec<String> = rows.iter().map(|item| item.name.clone()).collect();
        sort_columns(&mut rows, 6, true);
        let after: Vec<String> = rows.iter().map(|item| item.name.clone()).collect();
        assert_eq!(after, before);
    }

    #[test]
    fn should_cycle_field_sort_direction_and_reset_on_new_column() {
        assert_eq!(next_sort(None, 0), Some((0, true)));
        assert_eq!(next_sort(None, 9), None);
        assert_eq!(next_sort(Some((0, true)), 0), Some((0, false)));
        assert_eq!(next_sort(Some((0, false)), 0), Some((0, true)));
        // 切换到新列回到升序；非法列保持当前状态。
        assert_eq!(next_sort(Some((0, false)), 5), Some((5, true)));
        assert_eq!(next_sort(Some((0, false)), 9), Some((0, false)));
    }

    /// 排序改变行顺序后必须清除旧单元格选中坐标，避免高亮/复制指向另一条记录。
    #[test]
    fn should_clear_cell_selection_when_field_rows_are_sorted() {
        let column = |name: &str, data_type: &str| ColumnInfo {
            name: name.to_owned(),
            data_type: data_type.to_owned(),
            nullable: String::new(),
            primary_key: String::new(),
            default_value: String::new(),
            remark: String::new(),
        };
        let selected = Cell::new(Some((1, 2)));
        let mut rows = vec![column("beta", "TEXT"), column("alpha", "TEXT")];
        sort_and_clear_selection(&mut rows, Some((0, true)), &selected);
        assert_eq!(selected.get(), None);
        let names: Vec<&str> = rows.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);

        // 未排序（None）也清除选中，且保持服务返回顺序。
        selected.set(Some((0, 0)));
        let mut rows = vec![column("beta", "TEXT"), column("alpha", "TEXT")];
        sort_and_clear_selection(&mut rows, None, &selected);
        assert_eq!(selected.get(), None);
        let names: Vec<&str> = rows.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["beta", "alpha"]);
    }

    #[test]
    fn should_pass_stable_copy_icon_ids_for_context_menu() {
        // 菜单项图标为稳定 id，由 Slint PopupMenu 映射为 Feather 字形。
        assert_eq!(menu_icon_id(PopupKind::Table), "copy-table");
        assert_eq!(menu_icon_id(PopupKind::Cell), "copy");
        assert_eq!(menu_icon_id(PopupKind::None), "");
    }

    #[test]
    fn should_keep_database_query_visual_contract() {
        let source = include_str!("../../ui/pages/database_query.slint").replace("\r\n", "\n");
        for needle in [
            "PageContainer {",
            "ListToolbar {",
            "FeatherIcons.refresh_cw",
            "FieldHeaderCell {",
            "FieldCell {",
            "column-widths",
            "out property <bool> hovered: cell-touch.has-hover;",
            "property <bool> row-hovered: c0.hovered",
            "Theme.primary.with-alpha(0.08)",
            "sort-requested",
            "wrap: word-wrap",
            "TableScrollBar {",
            "height: Theme.table-header-height",
            "height: Theme.table-row-height",
            "表中无内容",
        ] {
            assert!(
                source.contains(needle),
                "数据库查询页缺少视觉契约：{needle}"
            );
        }
        assert!(
            !source.contains("component HeaderCell inherits"),
            "字段表表头应改为可排序的 FieldHeaderCell"
        );
        assert!(
            !source.contains("weight: 3") && !source.contains("weight: 2"),
            "字段表列宽应改用像素宽度模型"
        );
        // 行悬浮按单元格 OR 汇总为整行；旧的行级 TouchArea 永远收不到 hover。
        assert!(
            !source.contains("field-row-touch"),
            "字段表应使用单元格 hovered OR 汇总整行悬浮，删除死代码行级 TouchArea"
        );
        assert!(
            !source.contains("cell-touch.has-hover ? Theme.neutral-muted"),
            "单元格不再单独绘制 hover 背景，统一由整行高亮"
        );
        // 表头六列均提供排序回调（含排序列与升降序指示）。
        assert_eq!(source.matches("sort-requested(column-index) =>").count(), 6);
    }
}
