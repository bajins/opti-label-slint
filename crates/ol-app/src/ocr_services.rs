//! OCR 应用服务装配：识别管线、引擎池、监控、事件会话隔离与 HTTP 服务生命周期。
//!
//! 核心逻辑：以数据库连接池与系统配置装配 `OcrPipeline` 的全部端口（模板池、物料反查、
//! 识别日志、配置、引擎路由、条码扫描、事件）；`SessionScopedEventSink` 在识别开始时刻
//! 登记会话代际，把完成事件按开始时的代际写入有界 UI 队列（容量
//! [`UI_EVENT_QUEUE_CAPACITY`]，满时丢弃最旧事件），由界面轮询消费；同时始终把事件转发
//! 给 WebSocket 广播。文件夹监控经三个窄适配器复用归档、去重与识别能力。
//! 设计意图：引擎池只保存数据目录、构造不加载模型，服务装配不会因缺模型失败；HTTP 服务
//! 以共享 tokio 运行时启动并经标准通道等待绑定结果，绑定失败只返回错误由调用方降级，
//! 不影响桌面端其他功能。

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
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
use ol_server::{
    BroadcastOcrEventSink, DiscoveryApiState, OcrApiState, OcrServerHandle, PrintApiState,
    new_channel, start as start_ocr_server, start_with_print, start_with_print_and_discovery,
};
use tokio::runtime::Handle;
use tokio::sync::broadcast;
use tracing::{info, warn};

use crate::context::{AppContext, ConfigServices};
use crate::tasks::{SessionEpoch, TaskRunner};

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

/// 界面待消费的识别完成事件条目：会话代际 + 识别完成事件。
type UiEventEntry = (u64, OcrDoneEvent);

/// 加锁并吞掉中毒错误：事件队列不维护跨线程不变式，毒化后仍可继续投递与清空。
///
/// 形参 `queue`：界面事件队列互斥量。
fn lock_queue(queue: &Mutex<VecDeque<UiEventEntry>>) -> MutexGuard<'_, VecDeque<UiEventEntry>> {
    queue
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 追加一条界面事件；队列已满时先丢弃最旧事件。
///
/// 形参 `queue`：界面事件队列；
/// 形参 `tag`：该事件所属的会话代际；
/// 形参 `event`：待追加的识别完成事件。
fn push_ui_event(queue: &Mutex<VecDeque<UiEventEntry>>, tag: u64, event: OcrDoneEvent) {
    let mut guard = lock_queue(queue);
    if guard.len() >= UI_EVENT_QUEUE_CAPACITY {
        guard.pop_front();
    }
    guard.push_back((tag, event));
}

/// 取出当前会话代际的全部界面事件，保持投递顺序；陈旧代际条目直接丢弃。
///
/// 形参 `queue`：界面事件队列；
/// 形参 `current_epoch`：当前会话代际，只有同代际事件会返回。
fn drain_ui_events(queue: &Mutex<VecDeque<UiEventEntry>>, current_epoch: u64) -> Vec<OcrDoneEvent> {
    lock_queue(queue)
        .drain(..)
        .filter(|(tag, _)| *tag == current_epoch)
        .map(|(_, event)| event)
        .collect()
}

/// 清空界面事件队列，供会话切换/结束时丢弃旧会话事件。
///
/// 形参 `queue`：界面事件队列。
fn clear_ui_events(queue: &Mutex<VecDeque<UiEventEntry>>) {
    lock_queue(queue).clear();
}

/// 会话作用域事件端口：按识别开始时登记的会话代际投递 UI 事件，并始终转发 WebSocket 广播。
///
/// 识别开始（[`OcrEventSink::begin_recognition`]）时若会话活跃则登记当前代际，否则登记
/// 「不属于任何会话」；发布时取出登记：登记了代际的事件按该代际入队，登记为空或未登记的
/// 事件不进入下一次登录的 UI 队列（未登记的外部兜底失败在当前会话活跃时按当前代际入队）。
struct SessionScopedEventSink {
    /// WebSocket 广播发送端适配器；所有事件无论会话状态都原样转发。
    inner: BroadcastOcrEventSink,
    /// 当前会话代际号。
    epoch: SessionEpoch,
    /// 当前是否存在已登录会话。
    session_active: Arc<AtomicBool>,
    /// 识别号到开始时会话代际的登记表；`Some(epoch)` 表示属于该会话，`None` 表示无会话。
    tracked: Mutex<HashMap<String, Option<u64>>>,
    /// 界面待消费的有界事件队列。
    queue: Arc<Mutex<VecDeque<UiEventEntry>>>,
}

impl SessionScopedEventSink {
    /// 加锁并吞掉中毒错误：登记表无需跨线程不变式，毒化后仍可继续服务。
    fn lock_tracked(&self) -> MutexGuard<'_, HashMap<String, Option<u64>>> {
        self.tracked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl OcrEventSink for SessionScopedEventSink {
    /// 识别开始：会话活跃时登记当前代际，否则登记为无会话归属。
    ///
    /// 形参 `ocr_no`：本次识别号。
    fn begin_recognition(&self, ocr_no: &str) {
        let tag = self
            .session_active
            .load(Ordering::SeqCst)
            .then(|| self.epoch.current());
        self.lock_tracked().insert(ocr_no.to_owned(), tag);
    }

    /// 撤销识别登记；本次识别确定不会发布事件时调用。
    ///
    /// 形参 `ocr_no`：本次识别号。
    fn end_recognition(&self, ocr_no: &str) {
        self.lock_tracked().remove(ocr_no);
    }

    /// 发布识别完成事件：按登记代际写入 UI 队列，并始终转发 WebSocket 广播。
    ///
    /// 形参 `event`：识别完成事件。
    fn publish(&self, event: OcrDoneEvent) {
        let tag = self
            .lock_tracked()
            .remove(&event.result.ocr_no)
            .unwrap_or_else(|| {
                // 未登记（如 JoinError 兜底失败）：会话活跃时归到当前代际，否则不入队。
                self.session_active
                    .load(Ordering::SeqCst)
                    .then(|| self.epoch.current())
            });
        if let Some(tag) = tag {
            push_ui_event(&self.queue, tag, event.clone());
        }
        // WebSocket 广播与登录态无关：与源服务端一致，订阅者始终能收到识别事件。
        self.inner.publish(event);
    }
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
    /// 识别完成事件广播发送端（WebSocket 使用）。
    pub events: broadcast::Sender<OcrDoneEvent>,
    /// 已登记会话代际的界面待消费事件队列。
    ui_events: Arc<Mutex<VecDeque<UiEventEntry>>>,
    /// 当前会话代际号，用于过滤陈旧 UI 事件。
    session_epoch: SessionEpoch,
    /// 当前是否存在已登录会话，控制识别事件的会话归属。
    session_active: Arc<AtomicBool>,
    /// 已启动的 HTTP 服务句柄；未启动时为 `None`。
    pub server: Mutex<Option<OcrServerHandle>>,
    /// 后台任务执行器，提供共享运行时。
    tasks: Arc<TaskRunner>,
}

impl OcrServices {
    /// 启动 OCR（可选附带打印与发现）HTTP 服务；已启动时为空操作。
    ///
    /// 形参 `port`：监听端口，`0` 表示由内核分配临时端口；
    /// 形参 `print_state`：打印服务共享状态；`Some` 时经合并路由同时提供打印 REST 与
    /// `/ws/print`，`None` 保持仅 OCR 路由（未装配打印服务的调用方语义不变）；
    /// 形参 `discovery_state`：发现服务共享状态；`Some` 时在同一监听合并发现 REST 与
    /// `/ws/discovery`（仅发现启用时由装配层传入），需要同时装配打印状态。
    ///
    /// 服务在共享运行时上启动并经标准通道回传绑定结果；绑定失败返回错误，由调用方
    /// 记录并保持桌面端运行。等待期间持有服务句柄锁，避免并发重复启动。
    pub fn start_server(
        &self,
        port: u16,
        print_state: Option<Arc<PrintApiState>>,
        discovery_state: Option<Arc<DiscoveryApiState>>,
    ) -> Result<(), AppError> {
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
            let outcome = match (print_state, discovery_state) {
                (Some(print_state), Some(discovery_state)) => {
                    start_with_print_and_discovery(port, state, print_state, discovery_state).await
                }
                (Some(print_state), None) => start_with_print(port, state, print_state).await,
                (None, None) => start_ocr_server(port, state).await,
                (None, Some(_)) => {
                    // 应用装配不会产生该组合（发现仅在打印装配成功后启用）；保留 OCR
                    // 独立监听并记录告警，避免无打印状态的合并入口缺失。
                    warn!("发现服务已启用但未装配打印服务，保持仅 OCR 监听");
                    start_ocr_server(port, state).await
                }
            };
            let _ = sender.send(outcome);
        });
        match receiver.recv_timeout(SERVER_START_TIMEOUT) {
            Ok(Ok(handle)) => {
                info!("OCR/打印 HTTP 服务已启动: {}", handle.addr);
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

    /// 停止 OCR HTTP 服务并等待其优雅关闭；未启动时为空操作。
    ///
    /// 只能在界面线程等非 tokio 运行时线程调用：内部通过运行时句柄阻塞等待服务任务
    /// 结束（最多 5 秒），从 tokio 工作线程调用会触发嵌套运行时 panic。
    pub fn shutdown_server(&self) {
        let handle = self
            .server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some(handle) = handle else {
            return;
        };
        self.tasks.runtime_handle().block_on(handle.shutdown());
        info!("OCR HTTP 服务已停止");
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

    /// 取出当前会话代际的全部界面事件，保持投递顺序；陈旧代际条目直接丢弃。
    ///
    /// 由识别中心页面经根轮询消费，未消费事件按队列容量丢弃最旧条目。
    pub fn drain_ui_events(&self) -> Vec<OcrDoneEvent> {
        drain_ui_events(&self.ui_events, self.session_epoch.current())
    }

    /// 清空界面事件队列，供会话切换/结束时丢弃旧会话事件。
    pub fn clear_ui_events(&self) {
        clear_ui_events(&self.ui_events);
    }

    /// 设置当前会话是否活跃：登录成功后置 `true`，登出/到期前置 `false`。
    ///
    /// 后续识别的会话归属取决于此标志：不活跃时开始的识别不会进入下一次登录的 UI 队列。
    ///
    /// 形参 `active`：是否存在已登录会话。
    pub fn set_session_active(&self, active: bool) {
        self.session_active.store(active, Ordering::SeqCst);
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
/// 返回错误当前仅来自未来可失败的装配步骤；事件推送与监控线程在返回后异步运行。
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
    let session_active = Arc::new(AtomicBool::new(false));

    // 各端口以 trait 对象注入管线，具体服务只在本函数内装配。
    let templates: Arc<dyn TemplateCatalog> = config_services.tpl.clone();
    let mtrl: Arc<dyn MtrlLookup> = config_services.sup_mtrl.clone();
    let log_store: Arc<dyn OcrLogStore> = logs.clone();
    let engine: Arc<dyn OcrEngineRouter> = Arc::new(DefaultEngineRouter::new(paddle, oneocr));
    let barcode: Arc<dyn BarcodeScannerBackend> = Arc::new(RxingScanner::new());
    // 事件端口在识别开始登记会话代际，完成后按代际入 UI 队列并转发 WebSocket 广播。
    let event_sink: Arc<dyn OcrEventSink> = Arc::new(SessionScopedEventSink {
        inner: sink,
        epoch: context.session_epoch.clone(),
        session_active: Arc::clone(&session_active),
        tracked: Mutex::new(HashMap::new()),
        queue: Arc::clone(&ui_events),
    });
    // OCR 服务在登录前装配并常驻：审计人提供者按落库时刻读取当前会话用户，
    // 未登录或状态锁中毒时回退系统操作人。
    let actor_state = Arc::clone(&context.ocr_actor);
    let actor: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(move || {
        actor_state
            .read()
            .map(|value| value.clone())
            .unwrap_or_else(|_| SYSTEM_ACTOR.to_owned())
    });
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
        // 每次识别读取系统当前偏移：跨夏令时或运行期修改系统时区后立即生效。
        tz: Arc::new(|| JavaTz {
            offset_seconds: chrono::Local::now().offset().local_minus_utc(),
        }),
        actor,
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
        session_epoch: context.session_epoch.clone(),
        session_active,
        server: Mutex::new(None),
        tasks,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use ol_core::model::ocr::OcrResult;
    use ol_ocr::events::{OcrDoneEvent, OcrEventSink};
    use ol_server::new_channel;
    use tokio::sync::broadcast;

    use super::{
        SessionScopedEventSink, UI_EVENT_QUEUE_CAPACITY, UiEventEntry, clear_ui_events,
        drain_ui_events, push_ui_event, run_on_fresh_thread,
    };
    use crate::tasks::{SessionEpoch, TaskRunner};

    /// 构造携带指定识别号的失败事件。
    ///
    /// 形参 `ocr_no`：识别号。
    fn event(ocr_no: &str) -> OcrDoneEvent {
        OcrDoneEvent {
            log: None,
            result: OcrResult::failed(ocr_no, None, None, "测试失败"),
        }
    }

    /// 构造会话作用域事件端口及 WebSocket 广播接收端。
    ///
    /// 形参 `epoch`：共享会话代际号；
    /// 形参 `active`：共享会话活跃标志；
    /// 形参 `queue`：共享 UI 事件队列。
    fn scoped_sink(
        epoch: &SessionEpoch,
        active: &Arc<AtomicBool>,
        queue: &Arc<Mutex<VecDeque<UiEventEntry>>>,
    ) -> (SessionScopedEventSink, broadcast::Receiver<OcrDoneEvent>) {
        let (events, inner) = new_channel();
        let receiver = events.subscribe();
        let sink = SessionScopedEventSink {
            inner,
            epoch: epoch.clone(),
            session_active: Arc::clone(active),
            tracked: Mutex::new(HashMap::new()),
            queue: Arc::clone(queue),
        };
        (sink, receiver)
    }

    /// 构造空 UI 队列。
    fn empty_queue() -> Arc<Mutex<VecDeque<UiEventEntry>>> {
        Arc::new(Mutex::new(VecDeque::new()))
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
    fn should_enqueue_current_session_events_in_order_and_forward_broadcast() {
        let epoch = SessionEpoch::new();
        let active = Arc::new(AtomicBool::new(true));
        let queue = empty_queue();
        let (sink, mut receiver) = scoped_sink(&epoch, &active, &queue);

        // 当前会话内连续两次识别：事件按投递顺序入队。
        sink.begin_recognition("OCR-1");
        sink.publish(event("OCR-1"));
        sink.begin_recognition("OCR-2");
        sink.publish(event("OCR-2"));

        let events = drain_ui_events(&queue, epoch.current());
        let numbers: Vec<&str> = events
            .iter()
            .map(|event| event.result.ocr_no.as_str())
            .collect();
        assert_eq!(numbers, vec!["OCR-1", "OCR-2"]);
        assert!(
            drain_ui_events(&queue, epoch.current()).is_empty(),
            "取出后队列应为空"
        );

        // 发布始终转发 WebSocket 广播，与登录态无关。
        assert_eq!(
            receiver.try_recv().expect("第一条广播").result.ocr_no,
            "OCR-1"
        );
        assert_eq!(
            receiver.try_recv().expect("第二条广播").result.ocr_no,
            "OCR-2"
        );
    }

    #[test]
    fn should_drop_event_when_session_bumped_between_begin_and_publish() {
        let epoch = SessionEpoch::new();
        let active = Arc::new(AtomicBool::new(true));
        let queue = empty_queue();
        let (sink, mut receiver) = scoped_sink(&epoch, &active, &queue);

        // 旧会话开始识别后登出（代际推进），完成事件不得进入新会话队列。
        sink.begin_recognition("OCR-OLD");
        let new_epoch = epoch.bump();
        sink.publish(event("OCR-OLD"));

        assert!(
            drain_ui_events(&queue, new_epoch).is_empty(),
            "旧会话在途事件不应进入新代际队列"
        );
        assert_eq!(
            receiver.try_recv().expect("广播仍应转发").result.ocr_no,
            "OCR-OLD"
        );
    }

    #[test]
    fn should_not_enqueue_event_started_when_session_inactive() {
        let epoch = SessionEpoch::new();
        let active = Arc::new(AtomicBool::new(false));
        let queue = empty_queue();
        let (sink, mut receiver) = scoped_sink(&epoch, &active, &queue);

        // 无会话时开始识别，之后登录：该事件不属于任何会话，不入 UI 队列。
        sink.begin_recognition("OCR-ANON");
        active.store(true, Ordering::SeqCst);
        sink.publish(event("OCR-ANON"));

        assert!(
            drain_ui_events(&queue, epoch.current()).is_empty(),
            "无会话归属的事件不应进入登录后的队列"
        );
        assert_eq!(
            receiver.try_recv().expect("广播仍应转发").result.ocr_no,
            "OCR-ANON"
        );
    }

    #[test]
    fn should_end_recognition_without_event() {
        let epoch = SessionEpoch::new();
        let active = Arc::new(AtomicBool::new(true));
        let queue = empty_queue();
        let (sink, _receiver) = scoped_sink(&epoch, &active, &queue);

        // 手工扫码未产生事件：撤销登记后即使后续有同号事件也按未登记兜底处理。
        sink.begin_recognition("OCR-NOOP");
        sink.end_recognition("OCR-NOOP");
        assert!(sink.lock_tracked().is_empty(), "撤销后不应残留登记");
        sink.publish(event("OCR-NOOP"));
        assert_eq!(
            drain_ui_events(&queue, epoch.current()).len(),
            1,
            "会话活跃时未登记事件按当前代际兜底入队"
        );
    }

    #[test]
    fn should_drop_oldest_ui_event_when_queue_full_and_clear_on_session_reset() {
        let queue = Mutex::new(VecDeque::new());
        for index in 0..UI_EVENT_QUEUE_CAPACITY {
            push_ui_event(&queue, 1, event(&format!("OCR-{index}")));
        }
        assert_eq!(super::lock_queue(&queue).len(), UI_EVENT_QUEUE_CAPACITY);

        // 队列满后再投递：最旧事件被丢弃，新事件追加到尾部。
        push_ui_event(&queue, 1, event("OCR-OVERFLOW"));
        let events = drain_ui_events(&queue, 1);
        assert_eq!(events.len(), UI_EVENT_QUEUE_CAPACITY);
        assert_eq!(events[0].result.ocr_no, "OCR-1");
        assert_eq!(
            events[UI_EVENT_QUEUE_CAPACITY - 1].result.ocr_no,
            "OCR-OVERFLOW"
        );

        // 会话清理丢弃全部未消费事件。
        push_ui_event(&queue, 1, event("OCR-A"));
        push_ui_event(&queue, 2, event("OCR-B"));
        clear_ui_events(&queue);
        assert!(drain_ui_events(&queue, 1).is_empty());
    }
}
