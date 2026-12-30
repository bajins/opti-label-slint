//! 识别日志页：筛选条件、分页表格、只读详情与批量删除。
//!
//! 核心逻辑：纯函数负责筛选键构造（识别号匹配方式/关键字/状态）、详情行文案（二维码结果与
//! 匹配数据在显示层转义控制字符）、删除确认弹窗规格与状态列中文文案；[`OcrLogPage`]
//! 作为页面控制器持有分页表格状态与当前页日志列表。列表查询与批量删除均经后台任务执行，
//! 结果回到界面线程后只更新 Slint 全局状态、通知与弹窗。
//!
//! 交互约定：日志由 OCR 识别管线自动写入，本页不提供新增/编辑；匹配方式切换仅联动输入框
//! 可用性（「全部」时清空并禁用），所有筛选条件统一由「查询」按钮应用；双击行打开只读
//! 详情弹窗，右键无编辑/复制动作；删除确认后按勾选主键批量删除并刷新当前查询。页面不可
//! 缓存：每次进入重建实例并按默认条件加载首页，异步结果用进程级递增令牌校验。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ol_core::error::AppError;
use ol_core::javacompat::str::{java_is_blank, java_trim};
use ol_core::model::ocr::{LogStatus, OcrLog, OcrNoMatchMode, StatusFilter};
use ol_core::paging::PageResult;
use ol_core::qrtext::escape_control_for_display;
use ol_core::service::ocr_log::OcrLogService;
use slint::{ComponentHandle, ModelRc, VecModel};
use tracing::warn;

use crate::app::{
    AppWindow, ComboItem as SlintComboItem, OcrLogDetailState, OcrLogState, TableCell, TableColumn,
    TableRow,
};
use crate::dialog::{DialogLayer, MessageSpec};
use crate::nav::PageId;
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::shell::{
    close_top_dialog, open_layer, open_message, with_cached_page, with_current_page,
};
use crate::slint_ids::{from_slint_id, to_slint_id};
use crate::table::{CellAlign, CellKind, PagedTableState, SelectionState};
use crate::toast::ToastKind;

/// 详情弹窗标题。
pub const OCR_LOG_DETAIL_TITLE: &str = "识别日志详情";

/// 识别号匹配方式下标顺序：与 Slint 下拉选项顺序一致。
const OCR_NO_MODE_ORDER: [OcrNoMatchMode; 5] = [
    OcrNoMatchMode::All,
    OcrNoMatchMode::Exact,
    OcrNoMatchMode::Contains,
    OcrNoMatchMode::StartsWith,
    OcrNoMatchMode::Multiple,
];

/// 状态筛选下标顺序：与 Slint 下拉选项顺序一致。
const STATUS_ORDER: [StatusFilter; 3] = [
    StatusFilter::All,
    StatusFilter::Success,
    StatusFilter::Failed,
];

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 汇总工具栏筛选条件为分页查询筛选键值。
///
/// 形参 `mode`：识别号匹配方式；
/// 形参 `keyword`：识别号关键字原始输入；
/// 形参 `status`：状态筛选。
///
/// 对齐源实现 `applyCurrentFilters`：匹配方式为「全部」或关键字按 Java 空白语义为空时
/// 不按识别号过滤；否则写入枚举名 `ocrNoMode` 与 `java_trim` 后的 `ocrNo`。状态筛选非
/// 「全部」时写入 `status`（`SUCCESS`/`FAILED`）。空条件不产生任何键。
pub fn filters_from_state(
    mode: OcrNoMatchMode,
    keyword: &str,
    status: StatusFilter,
) -> BTreeMap<String, String> {
    let mut filters = BTreeMap::new();
    if mode != OcrNoMatchMode::All && !java_is_blank(keyword) {
        filters.insert("ocrNoMode".to_owned(), mode.as_key().to_owned());
        filters.insert("ocrNo".to_owned(), java_trim(keyword).to_owned());
    }
    if let Some(status) = status.status() {
        filters.insert("status".to_owned(), status.as_str().to_owned());
    }
    filters
}

/// 返回日志状态的中文展示文案：成功/失败。
///
/// 形参 `status`：日志状态。
pub fn row_status_text(status: LogStatus) -> &'static str {
    match status {
        LogStatus::Success => "成功",
        LogStatus::Failed => "失败",
    }
}

/// 构造只读详情弹窗的字段行（标签, 展示值）。
///
/// 形参 `log`：识别日志。
///
/// 依次为识别号、图像路径、状态、OCR 结果（原文）、二维码结果与匹配数据（显示层转义
/// 控制字符）、打印时间与审计四列；可空字段以空串展示。
pub fn detail_rows(log: &OcrLog) -> Vec<(String, String)> {
    vec![
        ("识别号".to_owned(), log.ocr_no.clone().unwrap_or_default()),
        (
            "图像路径".to_owned(),
            log.image_path.clone().unwrap_or_default(),
        ),
        ("状态".to_owned(), row_status_text(log.status).to_owned()),
        (
            "OCR 结果".to_owned(),
            log.ocr_result.clone().unwrap_or_default(),
        ),
        (
            "二维码结果".to_owned(),
            escape_control_for_display(log.qrcode_result.as_deref()),
        ),
        (
            "匹配数据".to_owned(),
            escape_control_for_display(log.matched_data.as_deref()),
        ),
        (
            "打印时间".to_owned(),
            log.printed_at.clone().unwrap_or_default(),
        ),
        ("创建人".to_owned(), log.created_by.clone()),
        ("创建时间".to_owned(), log.created_at.clone()),
        ("更新人".to_owned(), log.updated_by.clone()),
        ("更新时间".to_owned(), log.updated_at.clone()),
    ]
}

/// 删除确认弹窗规格：危险确认、红色「删除」按钮与不可恢复横幅。
///
/// 形参 `count`：待删除的识别日志数量。
pub fn delete_confirm_spec(count: usize) -> MessageSpec {
    MessageSpec::danger_confirm(
        "删除确认",
        format!("确定要删除选中的 {count} 条识别日志吗？"),
        "删除",
        "此操作不可恢复",
    )
}

/// 删除成功通知文案。
///
/// 形参 `count`：已删除数量（删除前捕获）。
fn deleted_toast(count: usize) -> String {
    format!("已删除 {count} 条识别日志")
}

/// 构建单元格模型。
///
/// 形参 `text`：单元格文本；
/// 形参 `kind`：单元格渲染类型。
fn table_cell(text: String, kind: CellKind) -> TableCell {
    TableCell {
        text: text.into(),
        kind: kind.index(),
    }
}

/// 构建识别日志表格列定义（不含表格内置的勾选列）。
///
/// 列顺序为识别号、图像路径、状态、OCR结果、二维码结果、匹配数据、打印时间与四列审计；
/// 全部列可排序（对齐源 `OcrLogView` 的状态/审计 sortKey 与默认可排序业务列），排序键与
/// 仓储白名单一致。最小宽取源 `TableUtils` 像素值（字符数 × 15 + 40；时间列 170、审计人列
/// 110），状态与审计列居中。
fn table_columns() -> Vec<TableColumn> {
    let text_column = |key: &str, title: &str, min_width: i32| TableColumn {
        key: key.into(),
        title: title.into(),
        min_width,
        // 源 TableUtils.redistributeColumns 按 minWidth 比例平铺剩余宽度。
        stretch: min_width,
        align: CellAlign::Left.index(),
        kind: CellKind::Text.index(),
        sortable: true,
    };
    let center_column = |key: &str, title: &str, min_width: i32, kind: CellKind| TableColumn {
        key: key.into(),
        title: title.into(),
        min_width,
        stretch: min_width,
        align: CellAlign::Center.index(),
        kind: kind.index(),
        sortable: true,
    };
    vec![
        text_column("ocr_no", "识别号", 130),
        text_column("image_path", "图像路径", 160),
        center_column("status", "状态", 85, CellKind::Status),
        text_column("ocr_result", "OCR结果", 130),
        text_column("qrcode_result", "二维码结果", 130),
        text_column("matched_data", "匹配数据", 130),
        center_column("printed_at", "打印时间", 170, CellKind::DateTime),
        center_column("created_by", "创建人", 110, CellKind::Text),
        center_column("created_at", "创建时间", 170, CellKind::DateTime),
        center_column("updated_by", "更新人", 110, CellKind::Text),
        center_column("updated_at", "更新时间", 170, CellKind::DateTime),
    ]
}

/// 把识别日志实体转换为表格行模型。
///
/// 形参 `item`：识别日志实体；
/// 形参 `selected`：该行是否已勾选。
fn table_row(item: &OcrLog, selected: bool) -> TableRow {
    let cells = vec![
        table_cell(item.ocr_no.clone().unwrap_or_default(), CellKind::Text),
        table_cell(item.image_path.clone().unwrap_or_default(), CellKind::Text),
        table_cell(row_status_text(item.status).to_owned(), CellKind::Status),
        table_cell(item.ocr_result.clone().unwrap_or_default(), CellKind::Text),
        table_cell(
            item.qrcode_result.clone().unwrap_or_default(),
            CellKind::Text,
        ),
        table_cell(
            item.matched_data.clone().unwrap_or_default(),
            CellKind::Text,
        ),
        table_cell(
            item.printed_at.clone().unwrap_or_default(),
            CellKind::DateTime,
        ),
        table_cell(item.created_by.clone(), CellKind::Text),
        table_cell(item.created_at.clone(), CellKind::DateTime),
        table_cell(item.updated_by.clone(), CellKind::Text),
        table_cell(item.updated_at.clone(), CellKind::DateTime),
    ];
    TableRow {
        id: to_slint_id(item.id),
        selected,
        cells: ModelRc::new(VecModel::from(cells)),
    }
}

/// 把当前页列表项与勾选集合转换为行模型列表。
///
/// 形参 `items`：当前页列表项；
/// 形参 `table`：分页表格状态（提供当前页勾选行编号）。
fn rows_from_items(items: &[OcrLog], table: &PagedTableState) -> Vec<TableRow> {
    let selected = table.selected_ids();
    items
        .iter()
        .map(|item| table_row(item, selected.contains(&item.id)))
        .collect()
}

/// 按匹配方式下标解析枚举；非法下标回退「全部」。
///
/// 形参 `index`：界面回传的下标。
fn mode_from_index(index: i32) -> OcrNoMatchMode {
    usize::try_from(index)
        .ok()
        .and_then(|index| OCR_NO_MODE_ORDER.get(index).copied())
        .unwrap_or_default()
}

/// 返回匹配方式在 Slint 下拉中的下标。
///
/// 形参 `mode`：匹配方式。
fn mode_index(mode: OcrNoMatchMode) -> i32 {
    OCR_NO_MODE_ORDER
        .iter()
        .position(|item| *item == mode)
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(0)
}

/// 按状态筛选下标解析枚举；非法下标回退「全部」。
///
/// 形参 `index`：界面回传的下标。
fn status_from_index(index: i32) -> StatusFilter {
    usize::try_from(index)
        .ok()
        .and_then(|index| STATUS_ORDER.get(index).copied())
        .unwrap_or_default()
}

/// 返回状态筛选在 Slint 下拉中的下标。
///
/// 形参 `status`：状态筛选。
fn status_index(status: StatusFilter) -> i32 {
    STATUS_ORDER
        .iter()
        .position(|item| *item == status)
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(0)
}

/// 构建识别号匹配方式下拉选项：值取枚举名、标签取中文展示名。
fn mode_options() -> ModelRc<SlintComboItem> {
    let items: Vec<SlintComboItem> = OCR_NO_MODE_ORDER
        .iter()
        .map(|mode| SlintComboItem {
            value: mode.as_key().into(),
            label: mode.display_name().into(),
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

/// 构建状态筛选下拉选项：值取状态枚举名（全部为 `ALL`）、标签取中文展示名。
fn status_options() -> ModelRc<SlintComboItem> {
    let items: Vec<SlintComboItem> = STATUS_ORDER
        .iter()
        .map(|status| SlintComboItem {
            value: status
                .status()
                .map_or("ALL", |status| status.as_str())
                .into(),
            label: status.display_name().into(),
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

/// 构造空的下拉选项模型。
fn empty_combo_items() -> ModelRc<SlintComboItem> {
    ModelRc::new(VecModel::from(Vec::<SlintComboItem>::new()))
}

/// 识别日志页控制器：持有分页表格与当前页数据。
pub struct OcrLogPage {
    /// 启动流控制器弱引用，避免控制器与页面缓存形成引用环。
    controller: Weak<StartupController>,
    /// 分页表格状态（页码、页大小、排序、筛选与选中集合）。
    table: RefCell<PagedTableState>,
    /// 当前页列表项，用于勾选变化与双击详情回查。
    items: RefCell<Vec<OcrLog>>,
    /// 是否已在本次页面实例内触发过首次加载。
    loaded: Cell<bool>,
    /// 列表查询请求令牌，用于丢弃乱序或跨实例的旧结果。
    load_token: Cell<u64>,
}

impl OcrLogPage {
    /// 发起一次分页查询：在后台线程调用服务，结果回界面线程路由。
    ///
    /// 形参 `controller`：启动流控制器，提供 OCR 服务与后台任务入口。
    fn reload(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        let Some(service) = log_service(controller) else {
            window.global::<OcrLogState>().set_loading(false);
            return;
        };
        let query = self.table.borrow().query();
        let token = next_request_token();
        self.load_token.set(token);
        window.global::<OcrLogState>().set_loading(true);
        controller.spawn_task(
            move || service.page(query),
            move |controller, result| deliver_page_result(controller, token, result),
        );
    }

    /// 处理列表查询结果：应用分页状态、必要时自动回退重查，并同步全局模型。
    ///
    /// 形参 `controller`：启动流控制器；
    /// 形参 `result`：服务返回的当前页结果或错误。
    fn handle_page_result(
        &self,
        controller: &Rc<StartupController>,
        result: Result<PageResult<OcrLog>, AppError>,
    ) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        match result {
            Ok(page) => {
                let ids: Vec<i64> = page.content.iter().map(|item| item.id).collect();
                let fallback = self
                    .table
                    .borrow_mut()
                    .apply_result(ids, page.total_elements);
                self.items.replace(page.content);
                if fallback.is_some() {
                    // 当前页已空且非首页：表格状态已回退一页，保持加载态并按新页码重查。
                    self.reload(controller);
                    return;
                }
                window.global::<OcrLogState>().set_loading(false);
                self.sync_table(&window);
            }
            Err(error) => {
                window.global::<OcrLogState>().set_loading(false);
                self.sync_table(&window);
                notify_service_error(controller, "加载识别日志", &error);
            }
        }
    }

    /// 把分页表格状态与当前页行模型同步到 Slint 全局 `OcrLogState`。
    ///
    /// 形参 `window`：主窗口实例，用于访问 `OcrLogState` 全局。
    fn sync_table(&self, window: &AppWindow) {
        let global = window.global::<OcrLogState>();
        let table = self.table.borrow();
        let items = self.items.borrow();
        let rows = rows_from_items(&items, &table);
        global.set_rows(ModelRc::new(VecModel::from(rows)));
        global.set_total_elements(to_slint_id(table.total_elements()));
        global.set_page_index(count_to_slint(table.page_index()));
        global.set_page_size(count_to_slint(table.page_size()));
        global.set_total_pages(count_to_slint(table.total_pages()));
        global.set_selection_text(table.selection_text().into());
        let selection_state = table.selection_state();
        global.set_select_all_state(selection_state.index());
        global.set_can_delete(selection_state != SelectionState::None);
        match table.sort() {
            Some(sort) => {
                global.set_sort_key(sort.key.clone().into());
                global.set_sort_asc(sort.ascending);
            }
            None => {
                global.set_sort_key("".into());
                global.set_sort_asc(true);
            }
        }
    }
}

impl PageController for OcrLogPage {
    /// 激活页面：首次激活复位表格与筛选显示并按默认条件加载首页；重复激活刷新当前查询。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        {
            let global = window.global::<OcrLogState>();
            global.set_columns(ModelRc::new(VecModel::from(table_columns())));
            global.set_mode_options(mode_options());
            global.set_status_options(status_options());
            if !self.loaded.replace(true) {
                // 页面不可缓存：新实例进入前清掉上一实例遗留的表格与筛选显示。
                reset_table_state(&global);
            }
        }
        self.reload(&controller);
    }

    /// 以 `&dyn Any` 暴露自身，供当前页下转型访问。
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 创建识别日志页控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<OcrLogPage> {
    Rc::new(OcrLogPage {
        controller: Rc::downgrade(controller),
        table: RefCell::new(PagedTableState::new()),
        items: RefCell::new(Vec::new()),
        loaded: Cell::new(false),
        load_token: Cell::new(0),
    })
}

/// 绑定识别日志页与详情弹窗的全部 Slint 全局回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let page_global = window.global::<OcrLogState>();

    {
        let controller = Rc::clone(controller);
        page_global.on_refresh_clicked(move || refresh(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_query_clicked(move || apply_query(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_delete_clicked(move || request_delete(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_select_row(move |row_id| toggle_row(&controller, row_id));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_select_all(move || toggle_all(&controller));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_sort_requested(move |key| request_sort(&controller, &key));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_page_requested(move |page_index| request_page(&controller, page_index));
    }

    {
        let controller = Rc::clone(controller);
        page_global
            .on_page_size_changed(move |page_size| request_page_size(&controller, page_size));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_jump_requested(move |text| request_jump(&controller, &text));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_row_view(move |row_id| open_detail(&controller, row_id));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_mode_changed(move |index| mode_changed(&controller, index));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_status_changed(move |index| status_changed(&controller, index));
    }

    {
        let controller = Rc::clone(controller);
        page_global.on_keyword_changed(move |text| keyword_changed(&controller, &text));
    }

    let detail_global = window.global::<OcrLogDetailState>();
    {
        let controller = Rc::clone(controller);
        detail_global.on_close(move || close_detail(&controller));
    }
}

/// 重置识别日志页与详情弹窗全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例，用于同步 `OcrLogState` 与 `OcrLogDetailState`。
pub fn reset_page_globals(window: &AppWindow) {
    let page = window.global::<OcrLogState>();
    page.set_columns(ModelRc::new(VecModel::from(Vec::<TableColumn>::new())));
    page.set_mode_options(empty_combo_items());
    page.set_status_options(empty_combo_items());
    reset_table_state(&page);
    reset_detail_state(window);
}

/// 复位表格与筛选显示到初始状态：清空行与选中，筛选回到「全部」且关键字禁用。
///
/// 形参 `global`：识别日志页全局状态。
fn reset_table_state(global: &OcrLogState) {
    global.set_rows(ModelRc::new(VecModel::from(Vec::<TableRow>::new())));
    global.set_total_elements(0);
    global.set_page_index(0);
    global.set_page_size(20);
    global.set_total_pages(1);
    global.set_selection_text("未选中".into());
    global.set_select_all_state(0);
    global.set_sort_key("".into());
    global.set_sort_asc(true);
    global.set_loading(false);
    global.set_can_delete(false);
    global.set_mode_index(0);
    global.set_keyword("".into());
    global.set_keyword_enabled(false);
    global.set_status_index(0);
}

/// 复位详情弹窗全局状态：隐藏并清空全部字段。
///
/// 形参 `window`：主窗口实例，用于访问 `OcrLogDetailState` 全局。
fn reset_detail_state(window: &AppWindow) {
    let state = window.global::<OcrLogDetailState>();
    state.set_visible(false);
    state.set_title(OCR_LOG_DETAIL_TITLE.into());
    state.set_ocr_no("".into());
    state.set_image_path("".into());
    state.set_status("".into());
    state.set_ocr_result("".into());
    state.set_qrcode_result("".into());
    state.set_matched_data("".into());
    state.set_printed_at("".into());
    state.set_audit_created_by("".into());
    state.set_audit_created_at("".into());
    state.set_audit_updated_by("".into());
    state.set_audit_updated_at("".into());
}

/// 取得识别日志服务；OCR 服务尚未就绪时提示错误通知并返回 `None`。
///
/// 形参 `controller`：启动流控制器。
fn log_service(controller: &Rc<StartupController>) -> Option<Arc<OcrLogService>> {
    let service = controller
        .context
        .ocr_services
        .get()
        .map(|services| Arc::clone(&services.logs));
    if service.is_none() {
        controller.toast(ToastKind::Error, "OCR 服务尚未就绪");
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

/// 把分页列表查询结果投递到当前识别日志页实例；令牌不匹配或页面已销毁时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起查询时的请求令牌；
/// 形参 `result`：后台查询结果。
fn deliver_page_result(
    controller: &Rc<StartupController>,
    token: u64,
    result: Result<PageResult<OcrLog>, AppError>,
) {
    let _ = with_cached_page(controller, PageId::OcrLog, move |page: &OcrLogPage| {
        // 仅接受最新一次请求的结果，避免连续翻页或重建页面后旧响应覆盖新数据。
        if page.load_token.get() != token {
            return;
        }
        page.handle_page_result(controller, result);
    });
}

/// 刷新当前查询：保留筛选、排序与页码重查。
///
/// 形参 `controller`：启动流控制器。
fn refresh(controller: &Rc<StartupController>) {
    let _ = with_current_page(controller, |page: &OcrLogPage| page.reload(controller));
}

/// 应用工具栏当前筛选条件并回到首页重查；匹配方式/状态/关键字均不单独触发查询。
///
/// 形参 `controller`：启动流控制器。
fn apply_query(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let global = window.global::<OcrLogState>();
    let mode = mode_from_index(global.get_mode_index());
    let status = status_from_index(global.get_status_index());
    let keyword = global.get_keyword().to_string();
    let filters = filters_from_state(mode, &keyword, status);
    let _ = with_current_page(controller, move |page: &OcrLogPage| {
        {
            let mut table = page.table.borrow_mut();
            // 逐键写入（缺失键即清除），每次 set_filter 都会回到首页并清空选中。
            table.set_filter("ocrNoMode", filters.get("ocrNoMode").map(String::as_str));
            table.set_filter("ocrNo", filters.get("ocrNo").map(String::as_str));
            table.set_filter("status", filters.get("status").map(String::as_str));
        }
        page.reload(controller);
    });
}

/// 匹配方式切换：仅联动关键字输入可用性，「全部」时清空关键字；不自动查询。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：界面回传的匹配方式下标。
fn mode_changed(controller: &Rc<StartupController>, index: i32) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let mode = mode_from_index(index);
    let global = window.global::<OcrLogState>();
    global.set_mode_index(mode_index(mode));
    let enabled = mode != OcrNoMatchMode::All;
    global.set_keyword_enabled(enabled);
    if !enabled {
        global.set_keyword("".into());
    }
}

/// 状态筛选切换：仅同步显示下标；不自动查询。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `index`：界面回传的状态下标。
fn status_changed(controller: &Rc<StartupController>, index: i32) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let status = status_from_index(index);
    window
        .global::<OcrLogState>()
        .set_status_index(status_index(status));
}

/// 识别号关键字变化：回写全局关键字，等待「查询」统一应用。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `text`：界面回传的关键字。
fn keyword_changed(controller: &Rc<StartupController>, text: &str) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    window
        .global::<OcrLogState>()
        .set_keyword(text.to_owned().into());
}

/// 把分页或选中状态变化同步到表格全局并检查窗口可用性。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `f`：拿到当前页后执行的状态变更。
fn with_table_page(controller: &Rc<StartupController>, f: impl FnOnce(&OcrLogPage, &AppWindow)) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let _ = with_current_page(controller, move |page: &OcrLogPage| f(page, &window));
}

/// 切换指定行勾选并刷新表格全局。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row_id`：界面回传的行编号。
fn toggle_row(controller: &Rc<StartupController>, row_id: i32) {
    let Some(id) = from_slint_id(row_id) else {
        return;
    };
    with_table_page(controller, move |page, window| {
        page.table.borrow_mut().toggle_row(id);
        page.sync_table(window);
    });
}

/// 切换当前页全选并刷新表格全局。
///
/// 形参 `controller`：启动流控制器。
fn toggle_all(controller: &Rc<StartupController>) {
    with_table_page(controller, |page, window| {
        page.table.borrow_mut().toggle_all();
        page.sync_table(window);
    });
}

/// 点击列头切换排序；排序变化后回到首页重查。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `key`：列排序键。
fn request_sort(controller: &Rc<StartupController>, key: &str) {
    let _ = with_current_page(controller, |page: &OcrLogPage| {
        let changed = page.table.borrow_mut().cycle_sort(key);
        if changed {
            page.reload(controller);
        }
    });
}

/// 请求翻页；页码变化后重查。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page_index`：目标页索引（0 起始）。
fn request_page(controller: &Rc<StartupController>, page_index: i32) {
    let Ok(page_index) = u32::try_from(page_index) else {
        return;
    };
    let _ = with_current_page(controller, |page: &OcrLogPage| {
        let changed = page.table.borrow_mut().request_page(page_index);
        if changed {
            page.reload(controller);
        }
    });
}

/// 请求修改每页条数；变化后重查。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `page_size`：目标每页条数。
fn request_page_size(controller: &Rc<StartupController>, page_size: i32) {
    let Ok(page_size) = u32::try_from(page_size) else {
        return;
    };
    let _ = with_current_page(controller, |page: &OcrLogPage| {
        let changed = page.table.borrow_mut().request_page_size(page_size);
        if changed {
            page.reload(controller);
        }
    });
}

/// 按页码输入框文本跳页；跳转成功时重查。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `text`：界面回传的页码原始文本。
fn request_jump(controller: &Rc<StartupController>, text: &str) {
    let _ = with_current_page(controller, |page: &OcrLogPage| {
        let changed = page.table.borrow_mut().jump_to_page(text);
        if changed {
            page.reload(controller);
        }
    });
}

/// 双击行打开只读详情弹窗：从当前页数据取日志快照并写入全局状态后压栈。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `row_id`：界面回传的行编号。
///
/// 详情层已打开或行编号在当前页数据中缺失时忽略，避免重复压栈与越界访问。
fn open_detail(controller: &Rc<StartupController>, row_id: i32) {
    let Some(id) = from_slint_id(row_id) else {
        return;
    };
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    if controller
        .dialogs
        .borrow()
        .stack
        .contains(DialogLayer::OcrLogDetail)
    {
        return;
    }
    let log = with_current_page(controller, |page: &OcrLogPage| {
        page.items.borrow().iter().find(|log| log.id == id).cloned()
    })
    .flatten();
    let Some(log) = log else {
        return;
    };
    fill_detail_state(&window.global::<OcrLogDetailState>(), &log);
    open_layer(controller, DialogLayer::OcrLogDetail);
}

/// 把日志快照写入详情弹窗全局状态。
///
/// 形参 `global`：识别日志详情全局状态；
/// 形参 `log`：待展示的识别日志。
fn fill_detail_state(global: &OcrLogDetailState, log: &OcrLog) {
    let rows = detail_rows(log);
    let value = |label: &str| {
        rows.iter()
            .find(|(name, _)| name == label)
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    };
    global.set_visible(true);
    global.set_title(OCR_LOG_DETAIL_TITLE.into());
    global.set_ocr_no(value("识别号").into());
    global.set_image_path(value("图像路径").into());
    global.set_status(value("状态").into());
    global.set_ocr_result(value("OCR 结果").into());
    global.set_qrcode_result(value("二维码结果").into());
    global.set_matched_data(value("匹配数据").into());
    global.set_printed_at(value("打印时间").into());
    global.set_audit_created_by(value("创建人").into());
    global.set_audit_created_at(value("创建时间").into());
    global.set_audit_updated_by(value("更新人").into());
    global.set_audit_updated_at(value("更新时间").into());
}

/// 关闭详情弹窗：隐藏全局状态并弹出顶层弹窗。
///
/// 形参 `controller`：启动流控制器。
fn close_detail(controller: &Rc<StartupController>) {
    if let Some(window) = controller.window.upgrade() {
        window.global::<OcrLogDetailState>().set_visible(false);
    }
    close_top_dialog(controller);
}

/// 弹出删除确认；确认后在后台批量删除并提示结果。
///
/// 形参 `controller`：启动流控制器。
fn request_delete(controller: &Rc<StartupController>) {
    let Some(ids) = with_current_page(controller, |page: &OcrLogPage| {
        page.table.borrow().selected_ids()
    }) else {
        return;
    };
    // 空选中时删除按钮已禁用，此处兜底为无操作。
    if ids.is_empty() {
        return;
    }
    let count = ids.len();
    open_message(
        controller,
        delete_confirm_spec(count),
        Some(Box::new(move |controller| {
            delete_logs(controller, &ids, count);
        })),
    );
}

/// 执行批量删除：成功后提示并刷新当前查询，失败提示服务错误。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `ids`：待删除的识别日志主键列表；
/// 形参 `count`：待删除数量（用于成功通知）。
fn delete_logs(controller: &Rc<StartupController>, ids: &[i64], count: usize) {
    let Some(service) = log_service(controller) else {
        return;
    };
    let ids = ids.to_vec();
    controller.spawn_task(
        move || service.delete(&ids),
        move |controller, result| match result {
            Ok(()) => {
                controller.toast(ToastKind::Success, deleted_toast(count));
                let _ = with_cached_page(controller, PageId::OcrLog, |page: &OcrLogPage| {
                    page.table.borrow_mut().clear_selection();
                    if let Some(window) = controller.window.upgrade() {
                        page.sync_table(&window);
                    }
                    page.reload(controller);
                });
            }
            Err(error) => notify_service_error(controller, "删除识别日志", &error),
        },
    );
}

/// 把无符号计数饱和转换为 Slint `int`。
///
/// 形参 `value`：页索引、页大小或总页数等计数。
fn count_to_slint(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use ol_core::model::ocr::{LogStatus, OcrLog, OcrNoMatchMode, StatusFilter};
    use slint::Model;

    use super::{
        delete_confirm_spec, deleted_toast, detail_rows, filters_from_state, mode_from_index,
        row_status_text, rows_from_items, status_from_index, table_columns, table_row,
    };
    use crate::dialog::{MessageSpec, MessageVariant};
    use crate::table::{CellAlign, CellKind, PagedTableState};

    /// 构造含全部字段的识别日志源实体。
    fn sample_log() -> OcrLog {
        OcrLog {
            id: 42,
            ocr_no: Some("OCR-1".to_owned()),
            image_path: Some("C:/img/a.png".to_owned()),
            ocr_result: Some("RAW TEXT".to_owned()),
            qrcode_result: Some(r#"[{"type":"QR_CODE","content":"ABC"}]"#.to_owned()),
            matched_data: Some(r#"{"sup":null,"fields":[]}"#.to_owned()),
            status: LogStatus::Success,
            printed_at: Some("2026-01-02 03:04:05".to_owned()),
            remark: Some("备注".to_owned()),
            created_by: "alice".to_owned(),
            created_at: "2026-01-01 00:00:00".to_owned(),
            updated_by: "bob".to_owned(),
            updated_at: "2026-01-02 03:04:05".to_owned(),
        }
    }

    #[test]
    fn should_build_filters_for_ocr_no_modes_and_status() {
        // 「全部」模式忽略关键字（输入框已清空，此处兜底）。
        assert!(filters_from_state(OcrNoMatchMode::All, "ABC", StatusFilter::All).is_empty());
        assert!(filters_from_state(OcrNoMatchMode::All, "  ", StatusFilter::All).is_empty());

        // 四种匹配方式：传枚举名与 trim 后的关键字。
        for mode in [
            OcrNoMatchMode::Exact,
            OcrNoMatchMode::Contains,
            OcrNoMatchMode::StartsWith,
            OcrNoMatchMode::Multiple,
        ] {
            let filters = filters_from_state(mode, "  OCR-1  ", StatusFilter::All);
            assert_eq!(
                filters.get("ocrNoMode").map(String::as_str),
                Some(mode.as_key())
            );
            assert_eq!(filters.get("ocrNo").map(String::as_str), Some("OCR-1"));
            assert!(!filters.contains_key("status"));
        }

        // 非「全部」模式但关键字为 Java 空白：不按识别号过滤。
        for keyword in ["", "   ", "\t", "\u{3000}"] {
            assert!(
                filters_from_state(OcrNoMatchMode::Exact, keyword, StatusFilter::All).is_empty(),
                "关键字 {keyword:?} 不应产生识别号筛选"
            );
        }

        // NBSP 不属于 Java 空白，保留为有效关键字。
        let nbsp = filters_from_state(OcrNoMatchMode::Exact, "\u{00A0}", StatusFilter::All);
        assert_eq!(nbsp.get("ocrNo").map(String::as_str), Some("\u{00A0}"));

        // 状态筛选：全部不传，成功/失败传枚举名。
        assert!(
            !filters_from_state(OcrNoMatchMode::All, "", StatusFilter::All).contains_key("status")
        );
        let success = filters_from_state(OcrNoMatchMode::All, "", StatusFilter::Success);
        assert_eq!(success.len(), 1);
        assert_eq!(success.get("status").map(String::as_str), Some("SUCCESS"));
        let failed = filters_from_state(OcrNoMatchMode::All, "", StatusFilter::Failed);
        assert_eq!(failed.get("status").map(String::as_str), Some("FAILED"));

        // 组合条件：模式 + 关键字 + 状态。
        let both = filters_from_state(OcrNoMatchMode::Contains, " OCR ", StatusFilter::Failed);
        assert_eq!(both.len(), 3);
        assert_eq!(both.get("ocrNoMode").map(String::as_str), Some("CONTAINS"));
        assert_eq!(both.get("ocrNo").map(String::as_str), Some("OCR"));
        assert_eq!(both.get("status").map(String::as_str), Some("FAILED"));

        // 下拉下标与枚举顺序一致，非法下标回退「全部」。
        let modes = [
            OcrNoMatchMode::All,
            OcrNoMatchMode::Exact,
            OcrNoMatchMode::Contains,
            OcrNoMatchMode::StartsWith,
            OcrNoMatchMode::Multiple,
        ];
        for (index, mode) in modes.into_iter().enumerate() {
            assert_eq!(mode_from_index(i32::try_from(index).unwrap()), mode);
        }
        assert_eq!(mode_from_index(-1), OcrNoMatchMode::All);
        assert_eq!(mode_from_index(5), OcrNoMatchMode::All);
        let statuses = [
            StatusFilter::All,
            StatusFilter::Success,
            StatusFilter::Failed,
        ];
        for (index, status) in statuses.into_iter().enumerate() {
            assert_eq!(status_from_index(i32::try_from(index).unwrap()), status);
        }
        assert_eq!(status_from_index(-1), StatusFilter::All);
        assert_eq!(status_from_index(3), StatusFilter::All);
    }

    #[test]
    fn should_escape_detail_qrcode_and_matched_data() {
        let mut log = sample_log();
        log.qrcode_result = Some("A\u{1C}B".to_owned());
        log.matched_data = Some("{\"x\":\"\u{200B}\"}".to_owned());
        log.ocr_result = Some("RAW\u{1C}".to_owned());

        let rows = detail_rows(&log);
        let labels: Vec<&str> = rows.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "识别号",
                "图像路径",
                "状态",
                "OCR 结果",
                "二维码结果",
                "匹配数据",
                "打印时间",
                "创建人",
                "创建时间",
                "更新人",
                "更新时间",
            ]
        );
        assert_eq!(rows[0].1, "OCR-1");
        assert_eq!(rows[1].1, "C:/img/a.png");
        assert_eq!(rows[2].1, "成功");
        // OCR 结果为原文，不做显示层转义。
        assert_eq!(rows[3].1, "RAW\u{1C}");
        // 二维码结果与匹配数据的不可见控制字符显示为 \x{XX}。
        assert_eq!(rows[4].1, "A\\x{1C}B");
        assert_eq!(rows[5].1, "{\"x\":\"\\x{200B}\"}");
        assert_eq!(rows[6].1, "2026-01-02 03:04:05");
        assert_eq!(rows[7].1, "alice");
        assert_eq!(rows[8].1, "2026-01-01 00:00:00");
        assert_eq!(rows[9].1, "bob");
        assert_eq!(rows[10].1, "2026-01-02 03:04:05");

        // 失败状态与全部可空字段缺失时展示空串。
        let mut blank = sample_log();
        blank.status = LogStatus::Failed;
        blank.ocr_no = None;
        blank.image_path = None;
        blank.ocr_result = None;
        blank.qrcode_result = None;
        blank.matched_data = None;
        blank.printed_at = None;
        let rows = detail_rows(&blank);
        assert_eq!(rows[2].1, "失败");
        for index in [0, 1, 3, 4, 5, 6] {
            assert_eq!(rows[index].1, "");
        }
    }

    #[test]
    fn should_format_status_column() {
        assert_eq!(row_status_text(LogStatus::Success), "成功");
        assert_eq!(row_status_text(LogStatus::Failed), "失败");

        let columns = table_columns();
        let status = &columns[2];
        assert_eq!(status.key, "status");
        assert_eq!(status.title, "状态");
        assert_eq!(status.kind, CellKind::Status.index());
        assert_eq!(status.align, CellAlign::Center.index());
        // 源 OcrLogView 状态列显式声明 sortKey，可排序。
        assert!(status.sortable);

        let row = table_row(&sample_log(), false);
        assert_eq!(row.cells.row_count(), 11);
        let status_cell = row.cells.row_data(2).unwrap();
        assert_eq!(status_cell.text.as_str(), "成功");
        assert_eq!(status_cell.kind, CellKind::Status.index());

        let mut failed = sample_log();
        failed.status = LogStatus::Failed;
        let failed_row = table_row(&failed, false);
        assert_eq!(failed_row.cells.row_data(2).unwrap().text.as_str(), "失败");
    }

    #[test]
    fn should_mark_all_source_columns_sortable() {
        let columns = table_columns();
        let sortable: Vec<&str> = columns
            .iter()
            .filter(|column| column.sortable)
            .map(|column| column.key.as_str())
            .collect();
        assert_eq!(sortable.len(), columns.len());
        for key in [
            "status",
            "created_at",
            "updated_at",
            "created_by",
            "updated_by",
            "ocr_no",
            "image_path",
            "ocr_result",
            "qrcode_result",
            "matched_data",
            "printed_at",
        ] {
            assert!(sortable.contains(&key), "列 {key} 应可排序");
        }
    }

    #[test]
    fn should_keep_ocr_log_detail_scroll_and_field_focus_cycle() {
        let source = include_str!("../../ui/dialogs/ocr_log_detail_dialog.slint");
        // 详情正文独立滚动、footer 固定可见，不再复用固定 360px 正文的通用表单框架。
        assert!(source.contains("body := Flickable"));
        assert!(!source.contains("FormDialogFrame"));
        // Tab 焦点循环覆盖全部只读字段与两个关闭入口（P-51 修复）。
        assert!(source.contains("capture-key-pressed(event)"));
        assert!(source.contains("cycle-focus(event.text == Key.Backtab || event.modifiers.shift)"));
        for name in [
            "ocr-no-input",
            "image-path-input",
            "status-input",
            "ocr-result-input",
            "qrcode-result-input",
            "matched-data-input",
            "printed-at-input",
            "audit-created-by-input",
            "audit-created-at-input",
            "audit-updated-by-input",
            "audit-updated-at-input",
            "close-button",
            "close-x",
        ] {
            assert!(
                source.contains(&format!("{name}.take-focus()")),
                "焦点循环缺少 {name}"
            );
        }
    }

    #[test]
    fn should_build_delete_confirm_text() {
        let spec = delete_confirm_spec(3);
        assert_eq!(
            spec,
            MessageSpec::danger_confirm(
                "删除确认",
                "确定要删除选中的 3 条识别日志吗？",
                "删除",
                "此操作不可恢复",
            )
        );
        assert_eq!(spec.variant, MessageVariant::DangerConfirm);
        assert_eq!(spec.confirm_button_text(), "删除");
        assert_eq!(spec.cancel_button_text(), Some("取消"));
        assert_eq!(spec.banner_text().as_deref(), Some("此操作不可恢复"));
        // 全角问号逐字对齐源文案。
        assert_eq!(
            delete_confirm_spec(1).message,
            "确定要删除选中的 1 条识别日志吗？"
        );
        assert_eq!(deleted_toast(3), "已删除 3 条识别日志");
        assert_eq!(deleted_toast(1), "已删除 1 条识别日志");
    }

    #[test]
    fn should_build_ocr_log_table_columns_and_rows() {
        let columns = table_columns();
        let titles: Vec<&str> = columns.iter().map(|column| column.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "识别号",
                "图像路径",
                "状态",
                "OCR结果",
                "二维码结果",
                "匹配数据",
                "打印时间",
                "创建人",
                "创建时间",
                "更新人",
                "更新时间",
            ]
        );
        let keys: Vec<&str> = columns.iter().map(|column| column.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "ocr_no",
                "image_path",
                "status",
                "ocr_result",
                "qrcode_result",
                "matched_data",
                "printed_at",
                "created_by",
                "created_at",
                "updated_by",
                "updated_at",
            ]
        );
        // 源 OcrLogView 全部业务列默认可排序（状态/审计列显式 sortKey，其余 PropertyValueFactory）；
        // 仓储排序白名单已覆盖全部列键。
        let sortable: Vec<&str> = columns
            .iter()
            .filter(|column| column.sortable)
            .map(|column| column.key.as_str())
            .collect();
        assert_eq!(
            sortable,
            [
                "ocr_no",
                "image_path",
                "status",
                "ocr_result",
                "qrcode_result",
                "matched_data",
                "printed_at",
                "created_by",
                "created_at",
                "updated_by",
                "updated_at",
            ]
        );
        // 最小宽取源 TableUtils 像素值：字符数 × 15 + 40；时间列 170、审计人列 110。
        let widths: Vec<i32> = columns.iter().map(|column| column.min_width).collect();
        assert_eq!(
            widths,
            [130, 160, 85, 130, 130, 130, 170, 110, 170, 110, 170]
        );
        // 宽窗口剩余宽度按 min_width 比例分配（源 TableUtils.redistributeColumns）。
        assert!(
            columns
                .iter()
                .all(|column| column.stretch == column.min_width)
        );
        assert_eq!(columns[6].kind, CellKind::DateTime.index());
        assert_eq!(columns[6].align, CellAlign::Center.index());
        assert_eq!(columns[8].kind, CellKind::DateTime.index());
        assert_eq!(columns[10].kind, CellKind::DateTime.index());
        assert_eq!(columns[0].align, CellAlign::Left.index());

        let item = sample_log();
        let row = table_row(&item, true);
        assert_eq!(row.id, 42);
        assert!(row.selected);
        let cells: Vec<String> = (0..row.cells.row_count())
            .map(|index| row.cells.row_data(index).unwrap().text.to_string())
            .collect();
        assert_eq!(
            cells,
            [
                "OCR-1",
                "C:/img/a.png",
                "成功",
                "RAW TEXT",
                r#"[{"type":"QR_CODE","content":"ABC"}]"#,
                r#"{"sup":null,"fields":[]}"#,
                "2026-01-02 03:04:05",
                "alice",
                "2026-01-01 00:00:00",
                "bob",
                "2026-01-02 03:04:05",
            ]
        );

        // rows_from_items 按表格状态标记勾选；缺失识别号展示空串。
        let mut second = sample_log();
        second.id = 7;
        second.ocr_no = None;
        let items = vec![item, second];
        let mut table = PagedTableState::new();
        table.apply_result(vec![42, 7], 2);
        table.toggle_row(7);
        let rows = rows_from_items(&items, &table);
        assert_eq!(rows.len(), 2);
        assert!(!rows[0].selected);
        assert!(rows[1].selected);
        assert_eq!(rows[1].cells.row_data(0).unwrap().text.as_str(), "");
    }
}
