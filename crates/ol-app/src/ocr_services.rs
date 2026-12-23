//! OCR 应用服务装配：识别管线、引擎池、监控、事件桥与 HTTP 服务生命周期。
//!
//! 核心逻辑：以数据库连接池与系统配置装配 `OcrPipeline` 的全部端口（模板池、物料反查、
//! 识别日志、配置、引擎路由、条码扫描、事件）；`BroadcastOcrEventSink` 把完成事件广播给
//! WebSocket 订阅者，同时由常驻转发任务写入有界 UI 队列（容量 [`UI_EVENT_QUEUE_CAPACITY`]，
//! 满时丢弃最旧事件），由界面轮询消费；文件夹监控经三个窄适配器复用归档、去重与识别能力。
//! 设计意图：引擎池只保存数据目录、构造不加载模型，服务装配不会因缺模型失败；HTTP 服务
//! 以共享 tokio 运行时启动并经标准通道等待绑定结果，绑定失败只返回错误由调用方降级，
//! 不影响桌面端其他功能。

use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use ol_core::db::DbPool;
use ol_core::error::AppError;
use ol_core::javacompat::datetime::JavaTz;
use ol_core::model::SYSTEM_ACTOR;
use ol_core::model::ocr::OcrResult;
use ol_core::service::ocr_image::OcrImageService;
use ol_core::service::ocr_log::OcrLogService;
use ol_core::service::system_config::SystemConfigService;
use ol_ocr::barcode::RxingScanner;
use ol_ocr::engine::{BarcodeScannerBackend, OneOcrPool, PaddlePool};
use ol_ocr::events::{OcrDoneEvent, OcrEventSink};
use ol_ocr::pipeline::{
    DEFAULT_BARCODE_JOIN_TIMEOUT, DefaultEngineRouter, MtrlLookup, OcrDependencies,
    OcrEngineRouter, OcrLogStore, OcrPipeline, SystemConfigPort, TemplateCatalog,
};
use ol_ocr::watch::{
    FolderWatchService, FolderWatchStarter, WatchArchive, WatchDedup, WatchPipeline,
};
use ol_server::{OcrApiState, OcrServerHandle, new_channel, start as start_ocr_server};
use tokio::runtime::Handle;
use tokio::sync::broadcast;
use tracing::{info, warn};

use crate::context::{AppContext, ConfigServices};
use crate::tasks::TaskRunner;

/// 界面待消费的识别完成事件队列容量；满时丢弃最旧事件，避免界面长时间未轮询时无限积压。
pub const UI_EVENT_QUEUE_CAPACITY: usize = 64;

/// HTTP 服务启动等待上限：绑定通常瞬时完成，超时视为启动失败并保持桌面端可用。
const SERVER_START_TIMEOUT: Duration = Duration::from_secs(5);

/// 在新标准线程上阻塞等待异步任务，避免在 tokio 阻塞线程内嵌套 `block_on`。
///
/// 形参 `runtime`：共享运行时句柄；
/// 形参 `future`：待执行的异步任务。
///
/// 线程创建失败或线程异常结束时返回内部错误。
fn run_on_fresh_thread<T, F>(runtime: Handle, future: F) -> Result<T, AppError>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let (sender, receiver) = channel();
    thread::Builder::new()
        .name("ol-ocr-sync".to_owned())
        .spawn(move || {
            let _ = sender.send(runtime.block_on(future));
        })
        .map_err(|error| AppError::internal(format!("启动同步识别线程失败：{error}")))?;
    receiver
        .recv()
        .map_err(|error| AppError::internal(format!("同步识别线程异常结束：{error}")))
}

/// 加锁并吞掉中毒错误：事件队列不维护跨线程不变式，毒化后仍可继续投递与清空。
///
/// 形参 `queue`：界面事件队列互斥量。
fn lock_queue(queue: &Mutex<VecDeque<OcrDoneEvent>>) -> MutexGuard<'_, VecDeque<OcrDoneEvent>> {
    queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 追加一条界面事件；队列已满时先丢弃最旧事件。
///
/// 形参 `queue`：界面事件队列；
/// 形参 `event`：待追加的识别完成事件。
fn push_ui_event(queue: &Mutex<VecDeque<OcrDoneEvent>>, event: OcrDoneEvent) {
    let mut guard = lock_queue(queue);
    if guard.len() >= UI_EVENT_QUEUE_CAPACITY {
        guard.pop_front();
    }
    guard.push_back(event);
}

/// 取出全部界面事件，保持投递顺序。
///
/// 形参 `queue`：界面事件队列。
fn drain_ui_events(queue: &Mutex<VecDeque<OcrDoneEvent>>) -> Vec<OcrDoneEvent> {
    lock_queue(queue).drain(..).collect()
}

/// 清空界面事件队列，供会话切换/结束时丢弃旧会话事件。
///
/// 形参 `queue`：界面事件队列。
fn clear_ui_events(queue: &Mutex<VecDeque<OcrDoneEvent>>) {
    lock_queue(queue).clear();
}

/// 在共享运行时上启动广播到界面队列的常驻转发任务。
///
/// 形参 `receiver`：识别完成事件广播接收端；
/// 形参 `queue`：界面事件队列；
/// 形参 `tasks`：后台任务执行器，提供共享运行时。
///
/// 慢消费者发生 `Lagged` 时只记录并继续接收后续事件；发送端全部释放后任务自然结束。
fn spawn_ui_event_bridge(
    mut receiver: broadcast::Receiver<OcrDoneEvent>,
    queue: Arc<Mutex<VecDeque<OcrDoneEvent>>>,
    tasks: &TaskRunner,
) {
    tasks.spawn_detached(async move {
        loop {
            match receiver.recv().await {
                Ok(event) => push_ui_event(&queue, event),
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!("OCR 界面事件积压，已跳过 {skipped} 条最旧事件");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// 归档端口适配器：归档开关、目标目录与归档子树判定全部委托 [`OcrImageService`]。
struct ArchiveAdapter {
    /// OCR 图片服务。
    images: Arc<OcrImageService>,
}

impl WatchArchive for ArchiveAdapter {
    /// 按归档开关移动源文件并返回识别路径。
    ///
    /// 形参 `image_path`：待归档的图片路径。
    fn archive_if_enabled(&self, image_path: Option<&str>) -> Option<String> {
        self.images.archive_if_enabled(image_path)
    }

    /// 判断路径是否位于归档子树内。
    ///
    /// 形参 `path`：待判断路径。
    fn is_archived_path(&self, path: &Path) -> bool {
        self.images.is_archived_path(Some(path))
    }
}

/// 去重端口适配器：按图片路径查询识别日志是否已存在。
struct DedupAdapter {
    /// 识别日志服务。
    logs: Arc<OcrLogService>,
}

impl WatchDedup for DedupAdapter {
    /// 委托识别日志服务按图片完整路径查重。
    ///
    /// 形参 `path`：图片完整路径。
    fn exists_by_image_path(&self, path: &str) -> Result<bool, AppError> {
        self.logs.exists_by_image_path(path)
    }
}

/// 识别端口适配器：把监控调度线程的同步调用桥接到共享 tokio 运行时上的识别管线。
///
/// 调度线程是普通标准线程，`Handle::block_on` 在此安全；识别管线内部以信号量限制并发，
/// 因此监控串行调度不会绕开引擎容量上限。
struct PipelineWatchAdapter {
    /// 识别管线。
    pipeline: Arc<OcrPipeline>,
    /// 后台任务执行器，提供共享运行时句柄。
    tasks: Arc<TaskRunner>,
}

impl WatchPipeline for PipelineWatchAdapter {
    /// 阻塞等待一次完整识别，返回管线结果。
    ///
    /// 形参 `path`：归档后的图片路径。
    fn recognize(&self, path: &str) -> OcrResult {
        self.tasks
            .runtime_handle()
            .block_on(self.pipeline.recognize(Some(path.to_owned())))
    }

    /// 管线实现自身异常时发布兜底失败事件并落 FAILED 日志。
    ///
    /// 形参 `path`：图片路径；
    /// 形参 `message`：失败原因。
    fn publish_failure(&self, path: &str, message: &str) {
        let _ = self
            .pipeline
            .publish_failure_external(Some(path), "", message);
    }
}

/// OCR 应用服务集合：识别、日志、图片、监控、事件与 HTTP 服务生命周期的共享句柄。
pub struct OcrServices {
    /// 识别管线。
    pub pipeline: Arc<OcrPipeline>,
    /// 识别日志服务。
    pub logs: Arc<OcrLogService>,
    /// OCR 图片服务。
    pub images: Arc<OcrImageService>,
    /// 文件夹监控服务。
    pub watch: Arc<FolderWatchService>,
    /// 文件夹监控自动恢复启动器。
    pub starter: Arc<FolderWatchStarter>,
    /// 识别完成事件广播发送端（WebSocket 与界面桥共用）。
    pub events: broadcast::Sender<OcrDoneEvent>,
    /// 已桥接到界面线程待消费的事件队列。
    ui_events: Arc<Mutex<VecDeque<OcrDoneEvent>>>,
    /// 已启动的 HTTP 服务句柄；未启动时为 `None`。
    pub server: Mutex<Option<OcrServerHandle>>,
    /// 后台任务执行器，提供共享运行时。
    tasks: Arc<TaskRunner>,
}

impl OcrServices {
    /// 启动 OCR HTTP 服务；已启动时为空操作。
    ///
    /// 形参 `port`：监听端口，`0` 表示由内核分配临时端口。
    ///
    /// 服务在共享运行时上启动并经标准通道回传绑定结果；绑定失败返回错误，由调用方
    /// 记录并保持桌面端运行。等待期间持有服务句柄锁，避免并发重复启动。
    pub fn start_server(&self, port: u16) -> Result<(), AppError> {
        let mut guard = self
            .server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_some() {
            return Ok(());
        }
        let state = Arc::new(OcrApiState::from_services(
            Arc::clone(&self.pipeline),
            Arc::clone(&self.logs),
            Arc::clone(&self.images),
            self.events.clone(),
        ));
        let (sender, receiver) = channel();
        self.tasks.spawn_detached(async move {
            let _ = sender.send(start_ocr_server(port, state).await);
        });
        match receiver.recv_timeout(SERVER_START_TIMEOUT) {
            Ok(Ok(handle)) => {
                info!("OCR HTTP 服务已启动: {}", handle.addr);
                *guard = Some(handle);
                Ok(())
            }
            Ok(Err(error)) => Err(error),
            Err(RecvTimeoutError::Timeout) => Err(AppError::internal("OCR 服务启动超时")),
            Err(RecvTimeoutError::Disconnected) => {
                Err(AppError::internal("OCR 服务启动任务异常结束"))
            }
        }
    }

    /// 返回 HTTP 服务是否已启动。
    pub fn is_server_running(&self) -> bool {
        self.server
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }

    /// 同步执行一次识别：在新标准线程上等待异步管线，保留识别并发信号量。
    ///
    /// 形参 `image_path`：待识别图片路径。
    ///
    /// 线程创建失败或异常结束时发布失败事件并返回失败结果，调用方无需区分错误类型。
    pub fn recognize_sync(&self, image_path: Option<String>) -> OcrResult {
        let pipeline = Arc::clone(&self.pipeline);
        let runtime = self.tasks.runtime_handle();
        let fallback_path = image_path.clone();
        match run_on_fresh_thread(runtime, async move { pipeline.recognize(image_path).await }) {
            Ok(result) => result,
            Err(error) => {
                warn!("同步识别线程异常: {error}");
                let message = error.to_string();
                self.pipeline
                    .publish_failure_external(fallback_path.as_deref(), "", &message)
            }
        }
    }

    /// 取出全部已桥接到界面线程的识别完成事件，保持投递顺序。
    ///
    /// 由识别中心页面经根轮询消费，未消费事件按队列容量丢弃最旧条目。
    pub fn drain_ui_events(&self) -> Vec<OcrDoneEvent> {
        drain_ui_events(&self.ui_events)
    }

    /// 清空界面事件队列，供会话切换/结束时丢弃旧会话事件。
    pub fn clear_ui_events(&self) {
        clear_ui_events(&self.ui_events);
    }
}

/// 装配 OCR 应用服务集合。
///
/// 形参 `context`：应用运行期上下文，提供数据目录；
/// 形参 `config_services`：配置域服务集合，提供模板池与供应商物料反查；
/// 形参 `system_config`：系统配置服务；
/// 形参 `pool`：已迁移的 SQLCipher 连接池；
/// 形参 `paddle`：PaddleOCR 引擎池（只保存数据目录，构造不加载模型）；
/// 形参 `oneocr`：OneOCR 引擎池（只保存数据目录，构造不加载模型）；
/// 形参 `tasks`：后台任务执行器，用于事件桥、HTTP 服务与监控识别。
///
/// 返回错误当前仅来自未来可失败的装配步骤；事件桥与监控线程在返回后异步运行。
pub fn build_ocr_services(
    context: &AppContext,
    config_services: &ConfigServices,
    system_config: Arc<SystemConfigService>,
    pool: DbPool,
    paddle: Arc<PaddlePool>,
    oneocr: Arc<OneOcrPool>,
    tasks: Arc<TaskRunner>,
) -> Result<Arc<OcrServices>, AppError> {
    let logs = Arc::new(OcrLogService::new(pool.clone()));
    let images = Arc::new(OcrImageService::new(pool, Arc::clone(&system_config)));
    let (events, sink) = new_channel();
    let ui_events = Arc::new(Mutex::new(VecDeque::new()));
    spawn_ui_event_bridge(events.subscribe(), Arc::clone(&ui_events), tasks.as_ref());

    // 各端口以 trait 对象注入管线，具体服务只在本函数内装配。
    let templates: Arc<dyn TemplateCatalog> = config_services.tpl.clone();
    let mtrl: Arc<dyn MtrlLookup> = config_services.sup_mtrl.clone();
    let log_store: Arc<dyn OcrLogStore> = logs.clone();
    let engine: Arc<dyn OcrEngineRouter> = Arc::new(DefaultEngineRouter::new(paddle, oneocr));
    let barcode: Arc<dyn BarcodeScannerBackend> = Arc::new(RxingScanner::new());
    let event_sink: Arc<dyn OcrEventSink> = Arc::new(sink);
    let pipeline = OcrPipeline::new(OcrDependencies {
        templates,
        mtrl,
        logs: log_store,
        config: Arc::new(SystemConfigPort::new(
            Arc::clone(&system_config),
            context.data_dir.clone(),
        )),
        engine,
        barcode,
        events: event_sink,
        clock: Arc::new(|| chrono::Local::now().naive_local()),
        tz: JavaTz {
            offset_seconds: chrono::Local::now().offset().local_minus_utc(),
        },
        actor: SYSTEM_ACTOR.to_owned(),
        barcode_join_timeout: DEFAULT_BARCODE_JOIN_TIMEOUT,
    });

    let watch = Arc::new(FolderWatchService::new(
        Arc::new(ArchiveAdapter {
            images: Arc::clone(&images),
        }),
        Arc::new(DedupAdapter {
            logs: Arc::clone(&logs),
        }),
        Arc::new(PipelineWatchAdapter {
            pipeline: Arc::clone(&pipeline),
            tasks: Arc::clone(&tasks),
        }),
    ));
    let starter = Arc::new(FolderWatchStarter::new(
        Arc::clone(&system_config),
        Arc::clone(&watch),
        Arc::clone(&config_services.tpl),
        Arc::clone(&config_services.sup),
    ));
    Ok(Arc::new(OcrServices {
        pipeline,
        logs,
        images,
        watch,
        starter,
        events,
        ui_events,
        server: Mutex::new(None),
        tasks,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ol_core::model::ocr::OcrResult;
    use ol_ocr::events::OcrDoneEvent;
    use ol_server::new_channel;

    use super::{
        UI_EVENT_QUEUE_CAPACITY, clear_ui_events, drain_ui_events, push_ui_event,
        run_on_fresh_thread, spawn_ui_event_bridge,
    };
    use crate::tasks::TaskRunner;

    /// 构造携带指定识别号的失败事件。
    ///
    /// 形参 `ocr_no`：识别号。
    fn event(ocr_no: &str) -> OcrDoneEvent {
        OcrDoneEvent {
            log: None,
            result: OcrResult::failed(ocr_no, None, None, "测试失败"),
        }
    }

    /// 轮询等待事件队列满足条件；超时返回 `false`。
    ///
    /// 形参 `predicate`：队列条件；
    /// 形参 `timeout`：最长等待时间。
    fn wait_for(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        predicate()
    }

    #[test]
    fn should_run_async_work_on_fresh_standard_thread() {
        let runner = TaskRunner::new_with_threads(1).expect("创建任务运行时");
        let thread_name = run_on_fresh_thread(runner.runtime_handle(), async {
            std::thread::current().name().map(str::to_owned)
        })
        .expect("同步线程应正常返回");

        // 任务必须在专用的新标准线程上执行，而非 tokio 运行时工作线程。
        assert_eq!(thread_name.as_deref(), Some("ol-ocr-sync"));
    }

    #[test]
    fn should_route_broadcast_events_to_ui_queue() {
        let runner = TaskRunner::new_with_threads(1).expect("创建任务运行时");
        let (sender, _sink) = new_channel();
        let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        spawn_ui_event_bridge(sender.subscribe(), Arc::clone(&queue), &runner);

        sender.send(event("OCR-1")).expect("广播第一条事件");
        sender.send(event("OCR-2")).expect("广播第二条事件");
        assert!(
            wait_for(
                || super::lock_queue(&queue).len() == 2,
                Duration::from_secs(2)
            ),
            "事件应在 2 秒内桥接到界面队列"
        );

        let events = drain_ui_events(&queue);
        let numbers: Vec<&str> = events
            .iter()
            .map(|event| event.result.ocr_no.as_str())
            .collect();
        assert_eq!(numbers, vec!["OCR-1", "OCR-2"]);
        assert!(drain_ui_events(&queue).is_empty(), "取出后队列应为空");
    }

    #[test]
    fn should_drop_oldest_ui_event_when_queue_full_and_clear_on_session_reset() {
        let queue = std::sync::Mutex::new(std::collections::VecDeque::new());
        for index in 0..UI_EVENT_QUEUE_CAPACITY {
            push_ui_event(&queue, event(&format!("OCR-{index}")));
        }
        assert_eq!(super::lock_queue(&queue).len(), UI_EVENT_QUEUE_CAPACITY);

        // 队列满后再投递：最旧事件被丢弃，新事件追加到尾部。
        push_ui_event(&queue, event("OCR-OVERFLOW"));
        let events = drain_ui_events(&queue);
        assert_eq!(events.len(), UI_EVENT_QUEUE_CAPACITY);
        assert_eq!(events[0].result.ocr_no, "OCR-1");
        assert_eq!(
            events[UI_EVENT_QUEUE_CAPACITY - 1].result.ocr_no,
            "OCR-OVERFLOW"
        );

        // 会话清理丢弃全部未消费事件。
        push_ui_event(&queue, event("OCR-A"));
        push_ui_event(&queue, event("OCR-B"));
        clear_ui_events(&queue);
        assert!(drain_ui_events(&queue).is_empty());
    }
}
