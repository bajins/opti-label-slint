//! 客户端发现服务装配：属性映射、打印器列表注入、启停与停机超时。
//!
//! 核心逻辑：把 `ol-core` 的 `discovery.*` 配置映射为 [`DiscoveryProperties`]（含
//! `clientId/clientName/port` 解析与 JSR-303 下界校验）；自身打印机列表取自打印调度器
//! 的名称缓存（源 `PrintDispatcher.getPrintNames`）；发现服务在后台任务运行时上启动/
//! 停止，并设置等待上限，避免异常配置阻塞界面线程。
//!
//! 失败策略：属性映射失败（非法定时器/端口等）只记录告警并返回错误，由装配层降级为
//! 「发现未启用」，不阻止桌面端与 OCR/打印服务（源 Spring 校验失败会终止上下文，差异
//! 见 parity 清单）；Provider 级失败由 `DiscoveryServiceImpl` 内部隔离；Provider 装配
//! 超过等待上限时由服务内部回滚运行状态与半启动资源，可再次重试。
//! 设计意图：本模块只承担应用层装配，发现核心与协议全部位于 `ol-print::discovery`，
//! 页面经 `DiscoveryPeersPort` 读取，REST/WebSocket 经 `ol-server::DiscoveryApiState`。

use std::sync::Arc;
use std::time::Duration;

use ol_core::config::Config;
use ol_core::error::AppError;
use ol_print::discovery::{DiscoveryProperties, DiscoveryServiceImpl};
use tracing::warn;

use crate::print_services::PrintServices;
use crate::tasks::TaskRunner;

/// 发现服务启动等待上限：UDP/Gossip 绑定与 mDNS 守护进程创建均应立即完成。
pub const DISCOVERY_START_TIMEOUT: Duration = Duration::from_secs(5);
/// 发现服务停机等待上限：UDP/Gossip 任务回收、Gossip LEAVE 与 mDNS 注销。
pub const DISCOVERY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// 标准通道等待在服务内超时之外多留的调度余量。
///
/// Provider 超时回滚可能包含 mDNS 守护进程关闭（最多 2 秒）等收尾，故余量设为 3 秒；
/// 仅在装配超时的异常路径上增加等待，正常启动立即返回。
const WAIT_MARGIN: Duration = Duration::from_secs(3);

/// 客户端发现服务集合：共享发现服务句柄。
pub struct DiscoveryServices {
    /// 发现服务（启用时已启动；未启用时保持禁用状态供状态查询）。
    pub service: Arc<DiscoveryServiceImpl>,
}

impl DiscoveryServices {
    /// 由配置与打印服务装配发现服务（不启动）。
    ///
    /// 形参 `config`：已合并的应用配置；
    /// 形参 `print_services`：已装配的打印服务（提供自身打印机名称列表）。
    ///
    /// 返回错误表示发现配置非法（定时器/端口超出源约束）；调用方应记录告警并按
    /// 「发现未启用」降级。
    pub fn build(config: &Config, print_services: &PrintServices) -> Result<Arc<Self>, AppError> {
        let properties = DiscoveryProperties::from_config(config)
            .map_err(|error| AppError::internal(error.to_string()))?;
        let dispatcher = Arc::clone(&print_services.dispatcher);
        let runtime = print_services.runtime.clone();
        let printers: Arc<dyn Fn() -> Vec<String> + Send + Sync> =
            Arc::new(move || dispatcher.get_print_names(&runtime));
        Ok(Arc::new(Self {
            service: Arc::new(DiscoveryServiceImpl::new(properties, printers)),
        }))
    }

    /// 返回发现模块是否在配置中启用。
    pub fn enabled(&self) -> bool {
        self.service.is_enabled()
    }

    /// 启动发现服务；未启用时为空操作。
    ///
    /// 形参 `tasks`：后台任务执行器，提供共享运行时。
    ///
    /// 返回错误表示 Provider 装配超时（服务已回滚且可重试）或启动任务无响应；调用方
    /// 记录告警并按「远程发现不可用」降级，不影响桌面端与 OCR/打印。
    pub fn start(&self, tasks: &TaskRunner) -> Result<(), AppError> {
        self.start_with_timeout(DISCOVERY_START_TIMEOUT, tasks)
    }

    /// 以指定装配等待上限启动发现服务（测试注入短超时）。
    ///
    /// 形参 `timeout`：Provider 装配最长等待时间；
    /// 形参 `tasks`：后台任务执行器，提供共享运行时。
    ///
    /// 服务在运行时上异步启动，本方法以标准通道等待完成信号，不嵌套 `block_on`；内层
    /// 超时由 [`DiscoveryServiceImpl::start_with_timeout`] 处理并回滚运行状态，因此不会
    /// 因等待超时而丢弃处于半启动状态的服务 Future。
    pub fn start_with_timeout(
        &self,
        timeout: Duration,
        tasks: &TaskRunner,
    ) -> Result<(), AppError> {
        if !self.enabled() {
            return Ok(());
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let service = Arc::clone(&self.service);
        tasks.spawn_detached(async move {
            let _ = sender.send(service.start_with_timeout(Some(timeout)).await);
        });
        match receiver.recv_timeout(timeout + WAIT_MARGIN) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(AppError::internal(error.to_string())),
            Err(_) => Err(AppError::internal("客户端发现服务启动任务无响应")),
        }
    }

    /// 停止发现服务；未运行（含未启用）时为空操作。
    ///
    /// 形参 `tasks`：后台任务执行器，提供共享运行时。
    ///
    /// 停机顺序对齐源最高生命周期相位：先停止 Provider（UDP/Gossip 释放端口、Gossip
    /// 发送 LEAVE、mDNS 注销并发送 goodbye），再取消过期清理并清空注册表；等待上限
    /// [`DISCOVERY_SHUTDOWN_TIMEOUT`]，超时仅告警（进程退出会终止剩余任务）。
    pub fn shutdown(&self, tasks: &TaskRunner) {
        if !self.service.is_running() {
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let service = Arc::clone(&self.service);
        tasks.spawn_detached(async move {
            let _ = sender
                .send(tokio::time::timeout(DISCOVERY_SHUTDOWN_TIMEOUT, service.shutdown()).await);
        });
        match receiver.recv_timeout(DISCOVERY_SHUTDOWN_TIMEOUT + WAIT_MARGIN) {
            Ok(Ok(())) => {}
            Ok(Err(_)) => warn!("客户端发现服务停机超时"),
            Err(_) => warn!("客户端发现服务停机任务无响应"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Duration;

    use ol_core::config;
    use ol_print::discovery::{
        DiscoveryProperties, DiscoveryService, DiscoveryServiceImpl, ProviderBuilder,
    };

    use super::{DISCOVERY_SHUTDOWN_TIMEOUT, DISCOVERY_START_TIMEOUT, DiscoveryServices};
    use crate::context::build_context;
    use crate::print_services::{PrintPorts, PrintServices};
    use crate::tasks::TaskRunner;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 创建本测试独占的临时目录。
    fn temp_dir() -> PathBuf {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-app-discovery-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 删除测试临时目录；文件句柄可能延迟释放，短间隔重试。
    fn remove_temp_dir(dir: &Path) {
        for _ in 0..100 {
            if fs::remove_dir_all(dir).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// 记录调用的假 RAW 后端。
    struct FakeRaw;

    impl ol_core::print::dispatch::RawPrinterBackend for FakeRaw {
        /// 空操作，总是成功。
        ///
        /// 形参 `_printer_name`：打印机名（忽略）；
        /// 形参 `_data`：指令字节（忽略）。
        fn send_raw(
            &self,
            _printer_name: &str,
            _data: &[u8],
        ) -> Result<(), ol_core::error::AppError> {
            Ok(())
        }
    }

    /// 假文档投递后端。
    struct FakeDoc;

    impl ol_print::engine::DocPrinterBackend for FakeDoc {
        /// 空操作，总是成功。
        ///
        /// 形参 `_printer`：打印机名（忽略）；
        /// 形参 `_datatype`：数据类型（忽略）；
        /// 形参 `_bytes`：文档字节（忽略）。
        fn send_document(
            &self,
            _printer: &str,
            _datatype: &str,
            _bytes: &[u8],
        ) -> Result<(), ol_print::engine::PrintError> {
            Ok(())
        }
    }

    /// 假位图后端。
    struct FakeBitmap;

    impl ol_print::engine::BitmapPrinterBackend for FakeBitmap {
        /// 空操作。
        ///
        /// 形参 `_printer`：打印机名（忽略）；
        /// 形参 `_pages`：位图页（忽略）；
        /// 形参 `_copies`：份数（忽略）。
        fn print_pages(
            &self,
            _printer: &str,
            _pages: &[ol_print::engine::PrintPage],
            _copies: u32,
        ) -> Result<(), ol_print::engine::PrintError> {
            Ok(())
        }

        /// 固定返回无 DPI 信息。
        ///
        /// 形参 `_printer`：打印机名（忽略）。
        fn printer_dpi(&self, _printer: &str) -> Option<u32> {
            None
        }
    }

    /// 假 HTML 渲染器。
    struct FakeHtml;

    impl ol_print::engine::HtmlRenderer for FakeHtml {
        /// 返回固定 PDF 字节。
        ///
        /// 形参 `_html`：HTML 字节（忽略）。
        fn render_pdf(&self, _html: &[u8]) -> Result<Vec<u8>, ol_print::engine::PrintError> {
            Ok(Vec::new())
        }

        /// 返回白底页面。
        ///
        /// 形参 `_html`：HTML 字节（忽略）；
        /// 形参 `width`：目标像素宽度；
        /// 形参 `height`：目标像素高度。
        fn rasterize_html(
            &self,
            _html: &[u8],
            width: u32,
            height: u32,
        ) -> Result<ol_print::engine::PrintPage, ol_print::engine::PrintError> {
            ol_print::engine::PrintPage::white(width, height)
        }
    }

    /// 固定名称列表的假打印机目录。
    struct FakeCatalog;

    impl ol_print::engine::PrinterCatalog for FakeCatalog {
        /// 返回固定名称。
        fn list_printer_names(&self) -> Vec<String> {
            vec!["Printer-A".to_owned()]
        }
    }

    /// 假识别日志回写端口。
    struct NoopMarker;

    impl ol_server::PrintedMarker for NoopMarker {
        /// 空操作。
        ///
        /// 形参 `_ocr_no`：识别号（忽略）。
        fn mark_printed(&self, _ocr_no: &str) {}
    }

    /// 以假端口构造打印服务。
    fn print_services(context: &crate::context::AppContext) -> Arc<PrintServices> {
        let ports = PrintPorts {
            raw: Arc::new(FakeRaw),
            doc: Arc::new(FakeDoc),
            bitmap: Arc::new(FakeBitmap),
            html: Arc::new(FakeHtml),
            catalog: Arc::new(FakeCatalog),
            marker: Arc::new(NoopMarker),
        };
        PrintServices::build_with_ports(context, &config::defaults().print, ports).unwrap()
    }

    #[test]
    fn should_build_disabled_service_and_ignore_lifecycle() {
        let dir = temp_dir();
        let app_config = config::defaults();
        let context = build_context(app_config.clone(), dir.clone(), "test-fp".to_owned()).unwrap();
        let print = print_services(&context);
        let services = DiscoveryServices::build(&app_config, &print).unwrap();
        assert!(!services.enabled());
        let tasks = TaskRunner::new().unwrap();
        services.start(&tasks).expect("禁用发现启动应为空操作");
        assert!(!services.service.is_running());
        services.shutdown(&tasks);
        drop(tasks);
        drop(print);
        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_start_and_stop_enabled_service_without_providers() {
        let dir = temp_dir();
        let mut app_config = config::defaults();
        app_config.discovery.enabled = true;
        let context = build_context(app_config.clone(), dir.clone(), "test-fp".to_owned()).unwrap();
        let print = print_services(&context);
        let services = DiscoveryServices::build(&app_config, &print).unwrap();
        let tasks = TaskRunner::new().unwrap();

        services.start(&tasks).expect("无子 Provider 时应能启动");
        assert!(services.service.is_running());
        assert!(services.service.get_peers().is_empty());
        // 自身打印机来自打印调度器（假目录返回 Printer-A）。
        assert_eq!(
            services
                .service
                .get_self_info()
                .expect("启动后应有自身信息")
                .printers,
            vec!["Printer-A".to_owned()]
        );

        services.shutdown(&tasks);
        assert!(!services.service.is_running());
        // 幂等（运行时仍在，第二次为空操作）。
        services.shutdown(&tasks);
        assert!(DISCOVERY_START_TIMEOUT >= Duration::from_secs(1));
        assert!(DISCOVERY_SHUTDOWN_TIMEOUT >= Duration::from_secs(1));

        drop(tasks);
        drop(print);
        drop(context);
        remove_temp_dir(&dir);
    }

    #[test]
    fn should_rollback_and_retry_after_start_timeout() {
        let mut app_config = config::defaults();
        app_config.discovery.enabled = true;
        let properties = DiscoveryProperties::from_config(&app_config).expect("启用配置");
        let delay = Arc::new(AtomicU64::new(200));
        let builder: ProviderBuilder = {
            let delay = Arc::clone(&delay);
            Arc::new(move |_properties, _self_info, _callback, _now_ms| {
                let delay = Arc::clone(&delay);
                Box::pin(async move {
                    let millis = delay.load(Ordering::SeqCst);
                    if millis > 0 {
                        tokio::time::sleep(Duration::from_millis(millis)).await;
                    }
                    Ok(Vec::new())
                })
            })
        };
        let printers: Arc<dyn Fn() -> Vec<String> + Send + Sync> = Arc::new(Vec::new);
        let now_ms: ol_print::discovery::NowMsFn = Arc::new(|| 1_000);
        let mut service = DiscoveryServiceImpl::with_clock(properties, printers, now_ms);
        service.set_provider_builder(builder);
        let services = DiscoveryServices {
            service: Arc::new(service),
        };
        let tasks = TaskRunner::new().unwrap();

        // 装配超过等待上限：服务内部回滚，应用层收到错误。
        let error = services
            .start_with_timeout(Duration::from_millis(50), &tasks)
            .expect_err("慢装配应超时");
        assert!(error.to_string().contains("超时"), "实际：{error}");
        assert!(!services.service.is_running());
        assert!(services.service.active_provider_types().is_empty());
        assert!(services.service.get_self_info().is_none());

        // 回滚后可重试成功。
        delay.store(0, Ordering::SeqCst);
        services
            .start_with_timeout(Duration::from_millis(500), &tasks)
            .expect("回滚后应可重试启动");
        assert!(services.service.is_running());
        services.shutdown(&tasks);
        assert!(!services.service.is_running());

        drop(tasks);
    }

    #[test]
    fn should_reject_invalid_properties() {
        let dir = temp_dir();
        let mut app_config = config::defaults();
        app_config.discovery.peer_timeout = 999;
        let context = build_context(app_config.clone(), dir.clone(), "test-fp".to_owned()).unwrap();
        let print = print_services(&context);
        assert!(DiscoveryServices::build(&app_config, &print).is_err());
        drop(print);
        drop(context);
        remove_temp_dir(&dir);
    }
}
