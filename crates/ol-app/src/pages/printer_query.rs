//! 打印机查询页：刷新工具栏、本机打印机表与远程打印机表。
//!
//! 核心逻辑：本机打印机经 [`PrinterLister`] 枚举后按名称排序；远程打印机经
//! [`DiscoveryPeersPort`] 获取（P5 Task 5 起由真实发现服务映射 `PeerInfo`），端口返回
//! `None` 表示发现模块未启用或配置非法。枚举与发现调用在后台任务执行，避免阻塞界面
//! 线程；结果回到界面线程后写入 Slint 全局 `PrinterQueryState` 并提示刷新摘要。
//!
//! 刷新摘要：发现未启用时为 info 通知 `已刷新:本机 N 台(远程发现未启用)`；发现可用时为
//! success 通知 `已刷新:本机 N 台,远程 M 台`。远程表在未启用或未发现对端时显示占位文案；
//! 首次进入页面加载一次，工具栏「刷新」可重复发起，加载期间按钮禁用并丢弃迟到结果。

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use ol_core::error::AppError;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tracing::warn;

use crate::app::{AppWindow, PrinterQueryRemoteRow, PrinterQueryState};
use crate::page_host::PageController;
use crate::pages::StartupController;
use crate::ports::{DiscoveryPeersPort, PrinterLister, RemotePrinterRow};
use crate::shell::with_current_page;
use crate::toast::ToastKind;

/// 本机表列标题。
pub const LOCAL_COLUMN_TITLE: &str = "本机打印机名称";
/// 本机表空态文案。
pub const LOCAL_EMPTY_TEXT: &str = "未发现本机打印机";
/// 远程表四列标题，顺序与展示列一致。
pub const REMOTE_HEADERS: [&str; 4] = ["客户端名称", "IP 地址", "端口", "打印机列表"];
/// 远程表空态文案（发现未启用或无对端共用）。
pub const REMOTE_EMPTY_TEXT: &str = "发现模块未启用或无远程打印机";

/// 进程级请求令牌序列：跨页面实例唯一，避免重建页面后新旧请求令牌碰撞。
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// 分配下一个非零请求令牌。
fn next_request_token() -> u64 {
    REQUEST_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// 本机打印机名称按字典序排序（对齐源 `sorted()`）。
///
/// 形参 `names`：打印机枚举结果。
///
/// 使用 Rust 字符串序（非 BMP 名称与 Java UTF-16 码元序存在差异，见 parity 记录）；
/// 不额外去重，源 `sorted()` 同样保留重复名称。
pub fn sort_local_printers(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names
}

/// 把远程客户端的打印机名称列表格式化为展示文本。
///
/// 形参 `printers`：对端可用打印机名称列表。
///
/// 采用 Java `List.toString()` 形式（`[A, B]`，空列表为 `[]`），与源表格单元格一致；
/// 名称内容原样保留，不做裁剪。
pub fn display_printers(printers: &[String]) -> String {
    format!("[{}]", printers.join(", "))
}

/// 构造刷新完成后的通知类型与文案（与源 `PrinterQueryView` 逐字一致）。
///
/// 形参 `local_count`：本机打印机数量；
/// 形参 `remote`：远程打印机数量；`None` 表示发现模块未启用。
pub fn build_refresh_summary(local_count: usize, remote: Option<usize>) -> (ToastKind, String) {
    match remote {
        Some(remote_count) => (
            ToastKind::Success,
            format!("已刷新:本机 {local_count} 台,远程 {remote_count} 台"),
        ),
        None => (
            ToastKind::Info,
            format!("已刷新:本机 {local_count} 台(远程发现未启用)"),
        ),
    }
}

/// 一次刷新的纯逻辑视图：已排序的本机名称、远程行与提示摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RefreshView {
    /// 已按名称排序的本机打印机名称；空列表显示本机空态。
    local: Vec<String>,
    /// 远程打印机行；`None` 表示发现未启用，空列表显示远程空态。
    remote: Option<Vec<RemotePrinterRow>>,
    /// 刷新通知类型与文案。
    summary: (ToastKind, String),
}

/// 由原始枚举结果构造刷新视图：排序本机名称并按远程状态生成摘要。
///
/// 形参 `local`：本机打印机枚举结果（未排序）；
/// 形参 `remote`：远程打印机行；`None` 表示发现模块未启用。
fn build_refresh_view(local: Vec<String>, remote: Option<Vec<RemotePrinterRow>>) -> RefreshView {
    let local = sort_local_printers(local);
    let summary = build_refresh_summary(local.len(), remote.as_ref().map(Vec::len));
    RefreshView {
        local,
        remote,
        summary,
    }
}

/// 把最小远程行模型转换为 Slint 表格行。
///
/// 形参 `row`：发现服务返回的远程打印机行。
fn slint_remote_row(row: &RemotePrinterRow) -> PrinterQueryRemoteRow {
    PrinterQueryRemoteRow {
        client_name: row.client_name.clone().into(),
        ip: row.ip.clone().into(),
        port: row.port,
        printers: display_printers(&row.printers).into(),
    }
}

/// 把本机打印机名称列表转换为 Slint 字符串模型。
///
/// 形参 `names`：已排序的本机打印机名称。
fn local_names_model(names: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        names
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}

/// 把远程行列表转换为 Slint 结构模型。
///
/// 形参 `rows`：发现服务返回的远程打印机行。
fn remote_rows_model(rows: &[RemotePrinterRow]) -> ModelRc<PrinterQueryRemoteRow> {
    ModelRc::new(VecModel::from(
        rows.iter().map(slint_remote_row).collect::<Vec<_>>(),
    ))
}

/// 构造空的远程行模型。
fn empty_remote_rows() -> ModelRc<PrinterQueryRemoteRow> {
    ModelRc::new(VecModel::from(Vec::<PrinterQueryRemoteRow>::new()))
}

/// 构造远程表四列表头的 Slint 字符串模型。
fn remote_headers_model() -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        REMOTE_HEADERS
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}

/// 把表格列标题与空态文案写入 Slint 全局。
///
/// 形参 `global`：打印机查询页全局状态（绑定、激活与复位共用同一文案来源）。
fn apply_table_texts(global: &PrinterQueryState) {
    global.set_local_column_title(LOCAL_COLUMN_TITLE.into());
    global.set_local_empty_text(LOCAL_EMPTY_TEXT.into());
    global.set_remote_headers(remote_headers_model());
    global.set_remote_empty_text(REMOTE_EMPTY_TEXT.into());
}

/// 打印机查询页控制器：持有首次加载标记、刷新请求令牌与表格排序/选择状态。
pub struct PrinterQueryPage {
    /// 启动流控制器弱引用，避免控制器与页面缓存形成引用环。
    controller: Weak<StartupController>,
    /// 是否已在本次页面实例内触发过首次加载。
    loaded: Cell<bool>,
    /// 最近一次刷新请求令牌，用于丢弃过期结果。
    request: Cell<u64>,
    /// 刷新是否在途，避免重复点击叠加后台任务。
    refreshing: Cell<bool>,
    /// 最近一次刷新视图（用于重新排序渲染）。
    view: RefCell<Option<RefreshView>>,
    /// 本机表排序方向：`None` 默认升序、`Some(true)` 升序、`Some(false)` 降序。
    local_sort: Cell<Option<bool>>,
    /// 远程表排序列与方向：`None` 未排序。
    remote_sort: RefCell<Option<(usize, bool)>>,
}

/// 按本机排序状态返回排序后的名称列表（默认升序与源枚举结果一致）。
///
/// 形参 `local`：刷新时的本机名称列表（已升序）；
/// 形参 `sort`：排序状态。
fn sort_local_view(local: &[String], sort: Option<bool>) -> Vec<String> {
    let mut names = local.to_vec();
    if matches!(sort, Some(false)) {
        names.reverse();
    }
    names
}

/// 按远程排序状态返回排序后的远程行（数值列按整数比较，其余按展示文本）。
///
/// 形参 `rows`：远程行列表；
/// 形参 `sort`：排序列与方向；`None` 保持原始顺序。
fn sort_remote_view(
    rows: &[RemotePrinterRow],
    sort: Option<(usize, bool)>,
) -> Vec<RemotePrinterRow> {
    let mut out = rows.to_vec();
    if let Some((column, ascending)) = sort {
        out.sort_by(|a, b| {
            let ord = match column {
                0 => a.client_name.cmp(&b.client_name),
                1 => a.ip.cmp(&b.ip),
                2 => a.port.cmp(&b.port),
                3 => display_printers(&a.printers).cmp(&display_printers(&b.printers)),
                _ => std::cmp::Ordering::Equal,
            };
            if ascending { ord } else { ord.reverse() }
        });
    }
    out
}

impl PrinterQueryPage {
    /// 发起一次刷新：在后台枚举本机打印机并查询远程发现端口，结果回界面线程路由。
    ///
    /// 形参 `controller`：启动流控制器，提供端口与后台任务入口。
    ///
    /// 已有刷新在途时直接忽略；Winspool 枚举失败由端口内部记录并退化为空列表，
    /// 任务层异常仅记录日志并恢复加载态，均不阻断页面。
    fn refresh(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        if self.refreshing.replace(true) {
            return;
        }
        let token = next_request_token();
        self.request.set(token);
        window.global::<PrinterQueryState>().set_loading(true);
        let lister: Arc<dyn PrinterLister> = Arc::clone(&controller.context.printer_lister);
        let discovery: Arc<dyn DiscoveryPeersPort> =
            Arc::clone(&controller.context.discovery_peers);
        controller.spawn_task(
            move || -> Result<RefreshView, AppError> {
                // 两个端口均以返回值表达结果（发现未启用时为 None），闭包恒返回 Ok。
                let local = lister.list_printer_names();
                let remote = discovery.discover_peers();
                Ok(build_refresh_view(local, remote))
            },
            move |controller, result| match result {
                Ok(view) => deliver_refresh(controller, token, view),
                Err(error) => {
                    // 端口调用不产生错误；此分支仅为任务签名完备性保留，出现时按刷新
                    // 失败处理：记录日志并恢复加载态，不改写表格与刷新摘要。
                    warn!("打印机查询刷新任务异常：{error}");
                    finish_refresh_failure(controller, token);
                }
            },
        );
    }

    /// 把表格标题与空态文案写入 Slint 全局；首次进入时发起加载。
    ///
    /// 形参 `controller`：启动流控制器。
    fn prepare(&self, controller: &Rc<StartupController>) {
        let Some(window) = controller.window.upgrade() else {
            return;
        };
        apply_table_texts(&window.global::<PrinterQueryState>());
        if self.loaded.replace(true) {
            return;
        }
        self.refresh(controller);
    }

    /// 按当前排序/选择状态把刷新视图写回 Slint 全局。
    ///
    /// 形参 `global`：打印机查询页全局状态。
    fn apply_current_view(&self, global: &PrinterQueryState) {
        let view = self.view.borrow();
        let Some(view) = view.as_ref() else {
            global.set_local_printers(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            global.set_remote_rows(empty_remote_rows());
            return;
        };
        let local_sort = self.local_sort.get();
        global.set_local_printers(local_names_model(sort_local_view(&view.local, local_sort)));
        global.set_local_sort_state(match local_sort {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        });
        match &view.remote {
            Some(rows) => {
                let remote_sort = *self.remote_sort.borrow();
                global.set_remote_rows(remote_rows_model(&sort_remote_view(rows, remote_sort)));
                match remote_sort {
                    Some((column, ascending)) => {
                        global.set_remote_sort_column(i32::try_from(column).unwrap_or(3));
                        global.set_remote_sort_asc(ascending);
                    }
                    None => {
                        global.set_remote_sort_column(-1);
                        global.set_remote_sort_asc(true);
                    }
                }
            }
            None => {
                global.set_remote_rows(empty_remote_rows());
                global.set_remote_sort_column(-1);
                global.set_remote_sort_asc(true);
            }
        }
    }
}

impl PageController for PrinterQueryPage {
    /// 首次激活时写入表格文案并加载；再次激活复用已加载状态。
    fn activate(&self) {
        let Some(controller) = self.controller.upgrade() else {
            return;
        };
        self.prepare(&controller);
    }

    /// 以 `&dyn Any` 暴露自身，供当前页下转型访问。
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// 创建打印机查询页控制器。
///
/// 形参 `controller`：启动流控制器，提供上下文与窗口弱引用。
pub fn create(controller: &Rc<StartupController>) -> Rc<PrinterQueryPage> {
    Rc::new(PrinterQueryPage {
        controller: Rc::downgrade(controller),
        loaded: Cell::new(false),
        request: Cell::new(0),
        refreshing: Cell::new(false),
        view: RefCell::new(None),
        local_sort: Cell::new(None),
        remote_sort: RefCell::new(None),
    })
}

/// 绑定打印机查询页的全部 Slint 全局回调。
///
/// 形参 `controller`：启动流控制器。
pub fn bind(controller: &Rc<StartupController>) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let global = window.global::<PrinterQueryState>();
    apply_table_texts(&global);

    {
        let controller = Rc::clone(controller);
        global.on_refresh_clicked(move || {
            let _ = with_current_page(&controller, |page: &PrinterQueryPage| {
                page.refresh(&controller);
            });
        });
    }
    {
        let controller = Rc::clone(controller);
        global.on_local_sort_clicked(move || {
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            let global = window.global::<PrinterQueryState>();
            let _ = with_current_page(&controller, |page: &PrinterQueryPage| {
                page.local_sort.set(match page.local_sort.get() {
                    None => Some(true),
                    Some(true) => Some(false),
                    Some(false) => Some(true),
                });
                page.apply_current_view(&global);
            });
            global.set_local_selected(-1);
        });
    }
    {
        let controller = Rc::clone(controller);
        global.on_remote_sort_clicked(move |column| {
            let Ok(column) = usize::try_from(column) else {
                return;
            };
            if column > 3 {
                return;
            }
            let Some(window) = controller.window.upgrade() else {
                return;
            };
            let global = window.global::<PrinterQueryState>();
            let _ = with_current_page(&controller, |page: &PrinterQueryPage| {
                let next = match *page.remote_sort.borrow() {
                    Some((current, ascending)) if current == column => Some((column, !ascending)),
                    _ => Some((column, true)),
                };
                *page.remote_sort.borrow_mut() = next;
                page.apply_current_view(&global);
            });
            global.set_remote_selected(-1);
        });
    }
    {
        let controller = Rc::clone(controller);
        global.on_local_row_clicked(move |index| {
            if let Some(window) = controller.window.upgrade() {
                window
                    .global::<PrinterQueryState>()
                    .set_local_selected(index);
            }
        });
    }
    {
        let controller = Rc::clone(controller);
        global.on_remote_row_clicked(move |index| {
            if let Some(window) = controller.window.upgrade() {
                window
                    .global::<PrinterQueryState>()
                    .set_remote_selected(index);
            }
        });
    }
}

/// 把刷新视图回投到当前页面实例；令牌不匹配或页面已切换时丢弃。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起刷新时的请求令牌；
/// 形参 `view`：已排序本机名称、远程行与刷新摘要。
fn deliver_refresh(controller: &Rc<StartupController>, token: u64, view: RefreshView) {
    let Some(window) = controller.window.upgrade() else {
        return;
    };
    let global = window.global::<PrinterQueryState>();
    let accepted = with_current_page(controller, |page: &PrinterQueryPage| {
        if page.request.get() != token {
            return false;
        }
        page.refreshing.set(false);
        page.view.replace(Some(view.clone()));
        page.apply_current_view(&global);
        true
    });
    if accepted != Some(true) {
        return;
    }
    global.set_loading(false);
    global.set_local_selected(-1);
    global.set_remote_selected(-1);
    let (kind, message) = view.summary;
    controller.toast(kind, message);
}

/// 刷新任务异常时恢复当前页面实例的加载态，不改写表格与刷新摘要。
///
/// 形参 `controller`：启动流控制器；
/// 形参 `token`：发起刷新时的请求令牌。
fn finish_refresh_failure(controller: &Rc<StartupController>, token: u64) {
    let accepted = with_current_page(controller, |page: &PrinterQueryPage| {
        if page.request.get() != token {
            return false;
        }
        page.refreshing.set(false);
        true
    });
    if accepted == Some(true)
        && let Some(window) = controller.window.upgrade()
    {
        window.global::<PrinterQueryState>().set_loading(false);
    }
}

/// 重置打印机查询页全局状态，供会话结束/切换时清理旧会话数据。
///
/// 形参 `window`：主窗口实例，用于同步 `PrinterQueryState`。
pub fn reset_page_globals(window: &AppWindow) {
    let global = window.global::<PrinterQueryState>();
    global.set_local_printers(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    global.set_remote_rows(empty_remote_rows());
    apply_table_texts(&global);
    global.set_loading(false);
    global.set_local_sort_state(0);
    global.set_remote_sort_column(-1);
    global.set_remote_sort_asc(true);
    global.set_local_selected(-1);
    global.set_remote_selected(-1);
}

#[cfg(test)]
mod tests {
    use super::{
        LOCAL_COLUMN_TITLE, LOCAL_EMPTY_TEXT, REMOTE_EMPTY_TEXT, REMOTE_HEADERS, RemotePrinterRow,
        build_refresh_summary, build_refresh_view, display_printers, slint_remote_row,
        sort_local_printers, sort_local_view, sort_remote_view,
    };
    use crate::toast::ToastKind;

    #[test]
    fn should_sort_local_printers_by_name() {
        assert_eq!(
            sort_local_printers(vec![
                "Zebra 2".to_owned(),
                "Alpha".to_owned(),
                "zebra".to_owned()
            ]),
            vec!["Alpha".to_owned(), "Zebra 2".to_owned(), "zebra".to_owned()]
        );
        assert_eq!(sort_local_printers(Vec::new()), Vec::<String>::new());
        // 源 `sorted()` 不额外去重：同名打印机保持并相邻。
        assert_eq!(
            sort_local_printers(vec!["B".to_owned(), "A".to_owned(), "B".to_owned()]),
            vec!["A".to_owned(), "B".to_owned(), "B".to_owned()]
        );
        // 中文名称按码点排列（数字后缀保持自然顺序）。
        assert_eq!(
            sort_local_printers(vec!["打印机2".to_owned(), "打印机1".to_owned()]),
            vec!["打印机1".to_owned(), "打印机2".to_owned()]
        );
    }

    #[test]
    fn should_sort_table_views_from_header_toggles() {
        let local = vec!["A".to_owned(), "B".to_owned(), "C".to_owned()];
        assert_eq!(sort_local_view(&local, None), local);
        assert_eq!(
            sort_local_view(&local, Some(false)),
            vec!["C".to_owned(), "B".to_owned(), "A".to_owned()]
        );

        let rows = vec![
            RemotePrinterRow {
                client_name: "b".to_owned(),
                ip: "10.0.0.2".to_owned(),
                port: 20,
                printers: vec!["P2".to_owned()],
            },
            RemotePrinterRow {
                client_name: "a".to_owned(),
                ip: "10.0.0.1".to_owned(),
                port: 100,
                printers: vec!["P1".to_owned()],
            },
        ];
        // 未排序保持原序；名称/端口/方向切换均按期望顺序。
        assert_eq!(sort_remote_view(&rows, None), rows);
        let by_name = sort_remote_view(&rows, Some((0, true)));
        assert_eq!(by_name[0].client_name, "a");
        let by_name_desc = sort_remote_view(&rows, Some((0, false)));
        assert_eq!(by_name_desc[0].client_name, "b");
        let by_port = sort_remote_view(&rows, Some((2, true)));
        assert_eq!(by_port[0].port, 20, "端口列按整数比较而非字典序");
        let by_port_desc = sort_remote_view(&rows, Some((2, false)));
        assert_eq!(by_port_desc[0].port, 100);
    }

    #[test]
    fn should_build_refresh_summary_for_enabled_and_disabled_discovery() {
        assert_eq!(
            build_refresh_summary(3, None),
            (
                ToastKind::Info,
                "已刷新:本机 3 台(远程发现未启用)".to_owned()
            )
        );
        assert_eq!(
            build_refresh_summary(0, None),
            (
                ToastKind::Info,
                "已刷新:本机 0 台(远程发现未启用)".to_owned()
            )
        );
        assert_eq!(
            build_refresh_summary(2, Some(1)),
            (ToastKind::Success, "已刷新:本机 2 台,远程 1 台".to_owned())
        );
        assert_eq!(
            build_refresh_summary(0, Some(0)),
            (ToastKind::Success, "已刷新:本机 0 台,远程 0 台".to_owned())
        );
    }

    #[test]
    fn should_report_empty_states_in_refresh_view() {
        // 发现未启用且本机无打印机：本机空列表、远程 `None`，两者都显示空态占位。
        let view = build_refresh_view(Vec::new(), None);
        assert!(view.local.is_empty());
        assert_eq!(view.remote, None);
        assert_eq!(
            view.summary,
            (
                ToastKind::Info,
                "已刷新:本机 0 台(远程发现未启用)".to_owned()
            )
        );

        // 发现已启用但没有远程对端：远程为空列表（显示远程空态），摘要仍为成功。
        let view = build_refresh_view(vec!["Zebra".to_owned()], Some(Vec::new()));
        assert_eq!(view.local, vec!["Zebra".to_owned()]);
        assert_eq!(view.remote, Some(Vec::new()));
        assert_eq!(
            view.summary,
            (ToastKind::Success, "已刷新:本机 1 台,远程 0 台".to_owned())
        );

        // 本机名称在视图构造时完成排序，远程行原样保留。
        let remote = vec![RemotePrinterRow {
            client_name: "PC-01".to_owned(),
            ip: "192.168.1.20".to_owned(),
            port: 8080,
            printers: vec!["Zebra".to_owned()],
        }];
        let view = build_refresh_view(vec!["B".to_owned(), "A".to_owned()], Some(remote.clone()));
        assert_eq!(view.local, vec!["A".to_owned(), "B".to_owned()]);
        assert_eq!(view.remote, Some(remote));
        assert_eq!(
            view.summary,
            (ToastKind::Success, "已刷新:本机 2 台,远程 1 台".to_owned())
        );
    }

    #[test]
    fn should_display_remote_printers_like_java_list() {
        assert_eq!(display_printers(&[]), "[]");
        assert_eq!(
            display_printers(&["HP LaserJet".to_owned(), "PDF".to_owned()]),
            "[HP LaserJet, PDF]"
        );
        // 原样保留名称中的空白，不做额外裁剪。
        assert_eq!(display_printers(&["  ".to_owned()]), "[  ]");
    }

    #[test]
    fn should_build_remote_row_for_slint_model() {
        let row = RemotePrinterRow {
            client_name: "PC-01".to_owned(),
            ip: "192.168.1.20".to_owned(),
            port: 8080,
            printers: vec!["Zebra".to_owned(), "PDF".to_owned()],
        };
        let slint = slint_remote_row(&row);
        assert_eq!(slint.client_name.as_str(), "PC-01");
        assert_eq!(slint.ip.as_str(), "192.168.1.20");
        assert_eq!(slint.port, 8080);
        assert_eq!(slint.printers.as_str(), "[Zebra, PDF]");

        // 无可用打印机时仍展示 `[]`，客户端信息原样保留。
        let bare = RemotePrinterRow {
            client_name: String::new(),
            ip: String::new(),
            port: 0,
            printers: Vec::new(),
        };
        let slint = slint_remote_row(&bare);
        assert_eq!(slint.client_name.as_str(), "");
        assert_eq!(slint.ip.as_str(), "");
        assert_eq!(slint.port, 0);
        assert_eq!(slint.printers.as_str(), "[]");
    }

    #[test]
    fn should_use_exact_table_texts() {
        assert_eq!(LOCAL_COLUMN_TITLE, "本机打印机名称");
        assert_eq!(LOCAL_EMPTY_TEXT, "未发现本机打印机");
        assert_eq!(
            REMOTE_HEADERS,
            ["客户端名称", "IP 地址", "端口", "打印机列表"]
        );
        assert_eq!(REMOTE_EMPTY_TEXT, "发现模块未启用或无远程打印机");
    }

    #[test]
    fn should_keep_printer_query_table_style_contract() {
        // Slint 源文件在 Windows 检出为 CRLF；归一化后按多行片段核对。
        let source = include_str!("../../ui/pages/printer_query.slint").replace("\r\n", "\n");
        for needle in [
            "PageContainer {",
            "ListToolbar {",
            "FeatherIcons.refresh_cw",
            "font-size: Theme.font-title-4",
            "height: Theme.table-header-height",
            "height: Theme.table-row-height",
            "Theme.table-row-selected",
            "Theme.neutral-muted",
            "TableScrollBar {",
            "本机打印机滚动条",
            "远程打印机滚动条",
            "weight: 700",
        ] {
            assert!(
                source.contains(needle),
                "打印机查询页缺少视觉契约：{needle}"
            );
        }
        assert!(
            !source.contains("Theme.primary.with-alpha(0.12)"),
            "行选中应使用 table-row-selected 中性底而非主色透明底"
        );
        assert!(
            !source.contains("height: Theme.row-height"),
            "表格行高应改用 table-row-height（42px）"
        );
        assert_eq!(
            source.matches("accessible-role: list-item;").count(),
            2,
            "每行只保留一个可访问 list-item 节点（本地/远程各一行模板）"
        );
        // 行节点承载读屏动作；TouchArea 只处理鼠标点击，不重复暴露 list-item。
        assert!(source.contains("accessible-action-default => {\n                                            PrinterQueryState.local-row-clicked(index);"));
        assert!(source.contains("accessible-action-default => {\n                                            PrinterQueryState.remote-row-clicked(index);"));
    }
}
