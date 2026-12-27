//! 外部能力端口：文件夹监控、打印机枚举与远程打印机发现的显式抽象。
//!
//! 通过端口让系统配置页面向稳定接口编程：文件夹监控由 [`SwappableFolderWatch`] 在服务
//! 装配完成后绑定真实监控服务，未就绪期间明确返回未接入错误；打印机枚举在 P3a 起由
//! `crate::winspool::WinPrinterLister` 提供真实 Winspool 实现，[`EmptyPrinterLister`]
//! 仅保留给测试注入与未装配场景，避免启动早期误报能力已完成；远程打印机发现由
//! [`SwappableDiscoveryPeers`] 在发现服务装配完成后绑定真实服务，[`DisabledDiscovery`]
//! 明确返回未启用（测试注入与未装配场景）。

use std::path::Path;
use std::sync::{Arc, OnceLock};

use ol_core::error::AppError;
use ol_ocr::watch::FolderWatchService;
use ol_print::discovery::model::PeerInfo;
use ol_print::discovery::{DiscoveryService, DiscoveryServiceImpl};

/// 文件夹监控端口：启动/停止对指定目录树的递归监控。
pub trait FolderWatchPort: Send + Sync {
    /// 返回当前是否正在监控。
    fn is_watching(&self) -> bool;

    /// 启动对指定目录树的监控。
    ///
    /// 形参 `dir`：待监控的根目录。
    fn start(&self, dir: &Path) -> Result<(), AppError>;

    /// 停止当前监控；未在监控时为空操作。
    fn stop(&self);

    /// 异步停止当前监控：立即停止接收新图片，线程回收在后台完成；未在监控时为空操作。
    ///
    /// 默认实现退化为同步 [`Self::stop`]，供不支持异步回收的端口复用。
    fn stop_async(&self) {
        self.stop();
    }
}

/// 尚未接入文件夹监控模块时的占位端口：启动总是返回内部错误。
// P1 测试与未装配场景使用；生产启动改由 `SwappableFolderWatch` 绑定真实服务。
#[cfg_attr(not(test), expect(dead_code, reason = "P1 测试保留未接入占位端口"))]
pub struct UnavailableFolderWatch;

impl FolderWatchPort for UnavailableFolderWatch {
    /// 占位端口永远不处于监控状态。
    fn is_watching(&self) -> bool {
        false
    }

    /// 占位端口拒绝启动并返回未接入错误。
    ///
    /// 形参 `_dir`：待监控的根目录（占位实现忽略）。
    fn start(&self, _dir: &Path) -> Result<(), AppError> {
        Err(AppError::internal("文件夹监控模块尚未接入"))
    }

    /// 停止操作无状态可清理。
    fn stop(&self) {}
}

/// 可延迟绑定的文件夹监控端口：服务装配完成后经 [`Self::set_service`] 注入真实实现。
///
/// 启动早期（数据库与服务尚未就绪）端口保持未接入语义；注入后所有调用透传给
/// [`FolderWatchService`]，从而让系统配置页与登录自动恢复共用同一监控实例。
pub struct SwappableFolderWatch {
    /// 真实监控服务；服务装配完成前为空。
    inner: OnceLock<Arc<FolderWatchService>>,
}

impl SwappableFolderWatch {
    /// 创建尚未绑定真实服务的监控端口。
    pub fn new() -> Self {
        Self {
            inner: OnceLock::new(),
        }
    }

    /// 绑定真实监控服务；重复绑定被忽略并保留首次注入的实例。
    ///
    /// 形参 `service`：已装配完成的文件夹监控服务。
    pub fn set_service(&self, service: Arc<FolderWatchService>) {
        let _ = self.inner.set(service);
    }
}

impl Default for SwappableFolderWatch {
    /// 创建与 [`Self::new`] 等价的空端口。
    fn default() -> Self {
        Self::new()
    }
}

impl FolderWatchPort for SwappableFolderWatch {
    /// 未绑定时视为未监控；绑定后透传真实服务状态。
    fn is_watching(&self) -> bool {
        self.inner
            .get()
            .is_some_and(|service| service.is_watching())
    }

    /// 未绑定时返回与 P1 一致的未接入错误；绑定后启动真实监控。
    ///
    /// 形参 `dir`：待监控的根目录。
    fn start(&self, dir: &Path) -> Result<(), AppError> {
        match self.inner.get() {
            Some(service) => service.start(dir),
            None => Err(AppError::internal("文件夹监控模块尚未接入")),
        }
    }

    /// 未绑定时为空操作；绑定后停止真实监控。
    fn stop(&self) {
        if let Some(service) = self.inner.get() {
            service.stop();
        }
    }

    /// 未绑定时为空操作；绑定后异步停止真实监控，不在 UI 线程等待线程回收。
    fn stop_async(&self) {
        if let Some(service) = self.inner.get() {
            service.stop_async();
        }
    }
}

/// 打印机枚举端口：列出系统可用打印机名称。
pub trait PrinterLister: Send + Sync {
    /// 返回系统可用打印机名称列表。
    fn list_printer_names(&self) -> Vec<String>;

    /// 返回系统默认打印机名称；缺失或平台不支持时返回 `None`。
    ///
    /// 默认实现返回 `None`，仅供不关心默认打印机的测试/占位端口使用。
    fn default_printer_name(&self) -> Option<String> {
        None
    }
}

/// 不返回任何打印机的空端口：供测试注入与未装配场景使用。
///
/// 生产装配使用 `crate::winspool::WinPrinterLister`；保留本类型便于测试断言空列表
/// 与构造不依赖系统打印机状态的上下文。
#[cfg_attr(not(test), expect(dead_code, reason = "测试注入保留的空打印机端口"))]
pub struct EmptyPrinterLister;

impl PrinterLister for EmptyPrinterLister {
    /// 空端口不返回任何打印机。
    fn list_printer_names(&self) -> Vec<String> {
        Vec::new()
    }
}

/// 远程打印机行：局域网发现服务返回的对端客户端及其可用打印机。
///
/// 发现服务以源 `PeerInfo` 表达对端；本结构只保留页面展示所需字段，打印机查询页无需
/// 感知发现模块的模型与网络细节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePrinterRow {
    /// 客户端名称。
    pub client_name: String,
    /// 客户端 IP 地址。
    pub ip: String,
    /// 客户端服务端口。
    pub port: i32,
    /// 客户端可用打印机名称列表。
    pub printers: Vec<String>,
}

impl RemotePrinterRow {
    /// 从发现服务的对端信息构造远程行（字段原样保留，列表顺序不变）。
    ///
    /// 形参 `peer`：发现服务返回的对端信息。
    pub fn from_peer(peer: &PeerInfo) -> Self {
        Self {
            client_name: peer.client_name.clone(),
            ip: peer.ip.clone(),
            port: i32::from(peer.port),
            printers: peer.printers.clone(),
        }
    }
}

/// 远程打印机发现端口：返回局域网内发现服务收集的对端打印机列表。
pub trait DiscoveryPeersPort: Send + Sync {
    /// 返回远程打印机行列表；`None` 表示发现模块未启用。
    fn discover_peers(&self) -> Option<Vec<RemotePrinterRow>>;
}

/// 可延迟绑定的远程打印机发现端口：服务装配完成后经 [`Self::bind`] 注入真实实现。
///
/// 装配早期（数据库与打印服务尚未就绪）端口保持未启用语义；绑定后所有调用透传给
/// [`DiscoveryServiceImpl`] 的在线对端快照。发现模块未启用时仍返回 `None`（源
/// `getBean(DiscoveryService.class)` 在 Bean 缺失时抛异常的等价语义）。
pub struct SwappableDiscoveryPeers {
    /// 真实发现服务；服务装配完成前为空。
    inner: OnceLock<Arc<DiscoveryServiceImpl>>,
}

impl SwappableDiscoveryPeers {
    /// 创建尚未绑定真实服务的发现端口。
    pub fn new() -> Self {
        Self {
            inner: OnceLock::new(),
        }
    }

    /// 绑定真实发现服务；重复绑定被忽略并保留首次注入的实例。
    ///
    /// 形参 `service`：已装配完成的发现服务。
    pub fn bind(&self, service: Arc<DiscoveryServiceImpl>) {
        let _ = self.inner.set(service);
    }
}

impl Default for SwappableDiscoveryPeers {
    /// 创建与 [`Self::new`] 等价的空端口。
    fn default() -> Self {
        Self::new()
    }
}

impl DiscoveryPeersPort for SwappableDiscoveryPeers {
    /// 未绑定、发现未启用或服务未运行（启动超时/已停机）时返回 `None`；否则把
    /// `PeerInfo` 快照映射为远程行。
    fn discover_peers(&self) -> Option<Vec<RemotePrinterRow>> {
        let service = self.inner.get()?;
        if !service.is_enabled() || !service.is_running() {
            return None;
        }
        Some(
            service
                .get_peers()
                .iter()
                .map(RemotePrinterRow::from_peer)
                .collect(),
        )
    }
}

/// 发现模块未启用时的默认端口：恒返回 `None`。
///
/// 生产装配使用 [`SwappableDiscoveryPeers`]；保留本类型便于测试断言未启用语义与构造
/// 不依赖发现服务的上下文。
#[cfg_attr(not(test), expect(dead_code, reason = "测试注入保留的未启用发现端口"))]
pub struct DisabledDiscovery;

impl DiscoveryPeersPort for DisabledDiscovery {
    /// 发现模块未启用：返回 `None`。
    fn discover_peers(&self) -> Option<Vec<RemotePrinterRow>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use ol_core::error::AppError;
    use ol_core::model::ocr::OcrResult;
    use ol_ocr::watch::{FolderWatchService, WatchArchive, WatchDedup, WatchPipeline};
    use ol_print::discovery::model::PeerInfo;
    use ol_print::discovery::{DiscoveryProperties, DiscoveryServiceImpl};

    use super::{
        DisabledDiscovery, DiscoveryPeersPort, EmptyPrinterLister, FolderWatchPort, PrinterLister,
        RemotePrinterRow, SwappableDiscoveryPeers, SwappableFolderWatch, UnavailableFolderWatch,
    };

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ol-app-ports-{}-{sequence}", std::process::id()));
        fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    /// 删除测试临时目录；notify 句柄可能延迟释放，短间隔重试。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).expect("清理临时目录");
    }

    /// 构造不触碰磁盘的真实监控服务：归档原样返回、无已知记录、识别恒失败。
    fn watch_service() -> Arc<FolderWatchService> {
        /// 归档端口桩：保留原路径。
        struct PassthroughArchive;

        impl WatchArchive for PassthroughArchive {
            /// 原样返回输入路径。
            fn archive_if_enabled(&self, image_path: Option<&str>) -> Option<String> {
                image_path.map(str::to_owned)
            }

            /// 不存在归档子树。
            fn is_archived_path(&self, _path: &Path) -> bool {
                false
            }
        }

        /// 去重端口桩：始终视为未识别。
        struct NeverSeen;

        impl WatchDedup for NeverSeen {
            /// 始终返回未识别。
            fn exists_by_image_path(&self, _path: &str) -> Result<bool, AppError> {
                Ok(false)
            }
        }

        /// 识别端口桩：返回固定失败结果且不发布事件。
        struct FailingPipeline;

        impl WatchPipeline for FailingPipeline {
            /// 返回失败结果。
            fn recognize(&self, path: &str) -> OcrResult {
                OcrResult::failed(
                    "OCR-PORTS-TEST",
                    Some(path.to_owned()),
                    None,
                    "测试识别失败",
                )
            }

            /// 无需额外发布。
            fn publish_failure(&self, _path: &str, _message: &str) {}
        }

        Arc::new(FolderWatchService::new(
            Arc::new(PassthroughArchive),
            Arc::new(NeverSeen),
            Arc::new(FailingPipeline),
        ))
    }

    #[test]
    fn should_report_unavailable_folder_watch() {
        let port = UnavailableFolderWatch;
        assert!(!port.is_watching());
        match port.start(Path::new("C:/watch")) {
            Err(AppError::Internal(message)) => {
                assert!(
                    message.contains("文件夹监控模块尚未接入"),
                    "实际：{message}"
                );
            }
            other => panic!("应返回未接入内部错误，实际：{other:?}"),
        }
        // 停止操作为空操作，不改变状态也不 panic。
        port.stop();
        assert!(!port.is_watching());
    }

    #[test]
    fn should_swap_folder_watch_service_after_assembly() {
        let port = SwappableFolderWatch::new();
        // 未绑定：保持 P1 未接入语义。
        assert!(!port.is_watching());
        match port.start(Path::new("C:/watch")) {
            Err(AppError::Internal(message)) => {
                assert!(
                    message.contains("文件夹监控模块尚未接入"),
                    "实际：{message}"
                );
            }
            other => panic!("应返回未接入内部错误，实际：{other:?}"),
        }
        port.stop();
        assert!(!port.is_watching());

        // 绑定后透传真实服务：启动、状态与停止均由监控服务处理。
        let dir = temp_dir();
        let service = watch_service();
        port.set_service(Arc::clone(&service));
        port.start(&dir).expect("绑定后应能启动监控");
        assert!(port.is_watching());
        port.stop();
        assert!(!port.is_watching());

        drop(service);
        drop(port);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_return_empty_printer_list() {
        let lister = EmptyPrinterLister;
        assert!(lister.list_printer_names().is_empty());
    }

    #[test]
    fn should_report_discovery_disabled_by_default() {
        // 发现模块未启用：端口恒返回 `None`，页面按「远程发现未启用」提示。
        assert_eq!(DisabledDiscovery.discover_peers(), None);
    }

    #[test]
    fn should_map_peer_info_to_remote_row() {
        let peer = PeerInfo::new(
            "client-1",
            "PC-01",
            "192.168.1.20",
            8080,
            vec!["Zebra".to_owned(), "PDF".to_owned()],
            1_700_000_000_000,
            Default::default(),
        );
        assert_eq!(
            RemotePrinterRow::from_peer(&peer),
            RemotePrinterRow {
                client_name: "PC-01".to_owned(),
                ip: "192.168.1.20".to_owned(),
                port: 8080,
                printers: vec!["Zebra".to_owned(), "PDF".to_owned()],
            }
        );
        // 空打印机列表与零端口原样保留。
        let bare = PeerInfo::default();
        assert_eq!(
            RemotePrinterRow::from_peer(&bare),
            RemotePrinterRow {
                client_name: String::new(),
                ip: String::new(),
                port: 0,
                printers: Vec::new(),
            }
        );
    }

    #[test]
    fn should_report_peers_after_binding_enabled_discovery() {
        let port = SwappableDiscoveryPeers::new();
        // 未绑定：保持未启用语义。
        assert_eq!(port.discover_peers(), None);

        // 未启用发现服务：绑定后仍返回 None。
        let properties =
            DiscoveryProperties::from_config(&ol_core::config::defaults()).expect("默认配置");
        let no_printers: Arc<dyn Fn() -> Vec<String> + Send + Sync> = Arc::new(Vec::new);
        let disabled = Arc::new(DiscoveryServiceImpl::new(properties, no_printers));
        port.bind(Arc::clone(&disabled));
        assert_eq!(port.discover_peers(), None);

        // 启用但未运行（未启动/启动超时回滚/已停机）：按未启用处理。
        let port = SwappableDiscoveryPeers::new();
        let mut config = ol_core::config::defaults();
        config.discovery.enabled = true;
        let properties = DiscoveryProperties::from_config(&config).expect("启用配置");
        let no_printers: Arc<dyn Fn() -> Vec<String> + Send + Sync> = Arc::new(Vec::new);
        let enabled = Arc::new(DiscoveryServiceImpl::new(properties, no_printers));
        port.bind(Arc::clone(&enabled));
        assert_eq!(port.discover_peers(), None);

        // 启动后（无对端）返回空列表（页面按成功摘要展示 0 台远程）；停机后恢复未启用。
        let tasks = crate::tasks::TaskRunner::new().expect("后台运行时");
        tasks
            .runtime_handle()
            .block_on(enabled.start_with_timeout(Some(std::time::Duration::from_millis(500))))
            .expect("无子 Provider 时应能启动");
        assert_eq!(port.discover_peers(), Some(Vec::new()));
        tasks.runtime_handle().block_on(enabled.shutdown());
        assert_eq!(port.discover_peers(), None);
        drop(tasks);
    }
}
