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
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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

/// 字段详情表格六列表头（按展示顺序）。
const COLUMN_HEADERS: [&str; 6] = ["字段名", "数据类型", "可空", "主键", "默认值", "备注"];

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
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
pub fn columns_header() -> [&'static str; 6] {
    COLUMN_HEADERS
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
    let column = columns.get(row)?;
    let text = match col {
        0 => &column.name,
        1 => &column.data_type,
        2 => &column.nullable,
        3 => &column.primary_key,
        4 => &column.default_value,
        5 => &column.remark,
        _ => return None,
    };
    Some(text.clone())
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
    /// 首次激活时写入六列表头并加载表清单；再次激活复用已加载状态。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        window
            .global::<DatabaseQueryState>()
            .set_headers(headers_model());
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
            data_type: column.data_type.clone().into(),
            nullable: column.nullable.clone().into(),
            primary_key: column.primary_key.clone().into(),
            default_value: column.default_value.clone().into(),
            remark: column.remark.clone().into(),
        })
        .collect();
    window
        .global::<DatabaseQueryState>()
        .set_columns(ModelRc::new(VecModel::from(rows)));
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
    if row < page.columns.borrow().len() && col < COLUMN_HEADERS.len() {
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
            // 菜单图标为稳定 id，由 Slint 侧映射为字形（Task 13 填充）；Rust 不写字体码点。
            icon: "".into(),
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
                page.selected_cell.set(None);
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
        COPIED_TOAST, COPY_CELL_MENU, COPY_TABLE_MENU, PopupKind, columns_header,
        copy_text_for_cell, copy_text_for_table, menu_items, table_label,
    };
    use crate::context_menu::{ContextMenuState, MenuItem};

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
}
