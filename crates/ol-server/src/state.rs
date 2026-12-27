//! OCR 与打印服务装配状态与生命周期。
//!
//! 核心逻辑：以窄端口（识别、日志读取、图片归档/读取；打印执行、任务状态、打印时间回写）
//! 隔离具体服务，生产环境由 [`OcrApiState::from_services`] 与打印端口适配器装配，
//! 测试环境注入轻量假实现，无需数据库与真实引擎；识别完成事件经 `tokio::sync::broadcast`
//! 扇出给所有 WebSocket 连接，容量 128 时慢消费者收到 `Lagged` 并跳过最旧事件，
//! 与源项目「有界推送队列满丢最旧」语义一致。打印任务状态同样经广播通道分发给每个
//! `/ws/print` 连接。
//! 设计意图：`ol-server` 只依赖端口，不持有 Slint 与全局单例；服务生命周期收敛在
//! [`OcrServerHandle`]，监听失败、关闭超时均可观测，测试统一用端口 0 避免端口冲突。
//! OCR 专用 [`router`]/[`start`] 与合并 [`router_with_print`]/[`start_with_print`] 并存，
//! 未装配打印服务的调用方保持原有行为。
//!
//! 生产装配示例：
//! ```ignore
//! let (events, sink) = ol_server::state::new_channel();
//! let state = Arc::new(OcrApiState::from_services(pipeline, logs, images, events));
//! let handle = ol_server::state::start(8080, state).await?;
//! ```

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use ol_core::error::AppError;
use ol_core::model::ocr::{OcrLog, OcrResult};
use ol_core::service::ocr_image::{LoadedImage, OcrImageService};
use ol_core::service::ocr_log::OcrLogService;
use ol_ocr::events::{OcrDoneEvent, OcrEventSink};
use ol_ocr::pipeline::{OcrPipeline, RecognizeRun};
use ol_print::discovery::service::DiscoveryService;
use ol_print::engine::{PrintError, PrintRequest, PrintTaskResult};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;
use tracing::{error, warn};

use crate::discovery;
use crate::ocr;
use crate::print;
use crate::ws_discovery;
use crate::ws_ocr;
use crate::ws_print;

/// 识别完成事件广播通道容量；慢连接积压超过容量时丢弃最旧事件。
pub const EVENT_CHANNEL_CAPACITY: usize = 128;

/// 服务关闭等待上限：超时后放弃等待并记录警告，不阻塞调用方。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 识别执行端口：把图片路径送入识别管线并返回完整结果。
///
/// 引擎故障、落库失败等普通识别失败已折算为失败结果（`Ok`）；模板池读取异常以 `Err`
/// 上浮，由传输层映射 500（物料反查异常在管线内告警并按空结果继续）。
pub trait OcrRecognizer: Send + Sync {
    /// 执行一次识别。
    ///
    /// 形参 `image_path`：待识别图片路径；`None` 表示无路径。
    fn recognize<'a>(
        &'a self,
        image_path: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>>;
}

/// 识别日志读取端口。
pub trait OcrLogPort: Send + Sync {
    /// 查询最新一条识别日志；无记录时返回 `None`。
    fn find_latest(&self) -> Result<Option<OcrLog>, AppError>;

    /// 按识别号查询识别日志；不存在时返回 `None`。
    ///
    /// 形参 `ocr_no`：识别号。
    fn find_by_ocr_no(&self, ocr_no: &str) -> Result<Option<OcrLog>, AppError>;
}

/// 图片归档与读取端口。
pub trait OcrImagePort: Send + Sync {
    /// 按归档开关归档源文件，返回识别使用的最终路径。
    ///
    /// 形参 `image_path`：待归档图片路径，可为 `None`。
    fn archive_if_enabled(&self, image_path: Option<&str>) -> Option<String>;

    /// 按识别号加载图片原始字节与媒体类型。
    ///
    /// 形参 `ocr_no`：识别号，可为 `None`。
    fn load_by_ocr_no(&self, ocr_no: Option<&str>) -> Result<LoadedImage, AppError>;
}

/// 生产识别器：持有 `OcrPipeline` 的 `Arc` 以调用其 `Arc` 接收者方法。
pub struct PipelineRecognizer {
    /// 识别管线。
    pipeline: Arc<OcrPipeline>,
}

impl PipelineRecognizer {
    /// 构造生产识别器。
    ///
    /// 形参 `pipeline`：识别管线。
    pub fn new(pipeline: Arc<OcrPipeline>) -> Self {
        Self { pipeline }
    }
}

impl OcrRecognizer for PipelineRecognizer {
    /// 委托识别管线执行一次异步识别，内部异常转为 `Err` 上浮。
    ///
    /// 形参 `image_path`：待识别图片路径。
    fn recognize<'a>(
        &'a self,
        image_path: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<OcrResult, AppError>> + Send + 'a>> {
        Box::pin(async move {
            match self.pipeline.recognize_run(image_path).await {
                RecognizeRun::Completed(result) => Ok(result),
                RecognizeRun::Internal { error, .. } => Err(error),
            }
        })
    }
}

/// 生产日志端口：委托 [`OcrLogService`]。
pub struct LogStorePort {
    /// 识别日志服务。
    service: Arc<OcrLogService>,
}

impl LogStorePort {
    /// 构造生产日志端口。
    ///
    /// 形参 `service`：识别日志服务。
    pub fn new(service: Arc<OcrLogService>) -> Self {
        Self { service }
    }
}

impl OcrLogPort for LogStorePort {
    /// 委托识别日志服务查询最新日志。
    fn find_latest(&self) -> Result<Option<OcrLog>, AppError> {
        self.service.find_latest()
    }

    /// 委托识别日志服务按识别号查询。
    ///
    /// 形参 `ocr_no`：识别号。
    fn find_by_ocr_no(&self, ocr_no: &str) -> Result<Option<OcrLog>, AppError> {
        self.service.find_by_ocr_no(ocr_no)
    }
}

/// 生产图片端口：委托 [`OcrImageService`]。
pub struct ImageStorePort {
    /// OCR 图片服务。
    service: Arc<OcrImageService>,
}

impl ImageStorePort {
    /// 构造生产图片端口。
    ///
    /// 形参 `service`：OCR 图片服务。
    pub fn new(service: Arc<OcrImageService>) -> Self {
        Self { service }
    }
}

impl OcrImagePort for ImageStorePort {
    /// 委托图片服务归档源文件。
    ///
    /// 形参 `image_path`：待归档图片路径。
    fn archive_if_enabled(&self, image_path: Option<&str>) -> Option<String> {
        self.service.archive_if_enabled(image_path)
    }

    /// 委托图片服务按识别号加载图片。
    ///
    /// 形参 `ocr_no`：识别号。
    fn load_by_ocr_no(&self, ocr_no: Option<&str>) -> Result<LoadedImage, AppError> {
        self.service.load_by_ocr_no(ocr_no)
    }
}

/// OCR 服务共享状态。
#[derive(Clone)]
pub struct OcrApiState {
    /// 识别执行端口。
    pub recognizer: Arc<dyn OcrRecognizer>,
    /// 识别日志读取端口。
    pub logs: Arc<dyn OcrLogPort>,
    /// 图片归档与读取端口。
    pub images: Arc<dyn OcrImagePort>,
    /// 识别完成事件发送端，供 WebSocket 连接订阅。
    pub events: broadcast::Sender<OcrDoneEvent>,
}

impl OcrApiState {
    /// 以端口实现装配状态。
    ///
    /// 形参 `recognizer`：识别执行端口；
    /// 形参 `logs`：日志读取端口；
    /// 形参 `images`：图片归档与读取端口；
    /// 形参 `events`：识别完成事件发送端。
    pub fn new(
        recognizer: Arc<dyn OcrRecognizer>,
        logs: Arc<dyn OcrLogPort>,
        images: Arc<dyn OcrImagePort>,
        events: broadcast::Sender<OcrDoneEvent>,
    ) -> Self {
        Self {
            recognizer,
            logs,
            images,
            events,
        }
    }

    /// 以生产服务装配状态。
    ///
    /// 形参 `pipeline`：识别管线；
    /// 形参 `logs`：识别日志服务；
    /// 形参 `images`：OCR 图片服务；
    /// 形参 `events`：识别完成事件发送端（与管线事件接收端共用）。
    pub fn from_services(
        pipeline: Arc<OcrPipeline>,
        logs: Arc<OcrLogService>,
        images: Arc<OcrImageService>,
        events: broadcast::Sender<OcrDoneEvent>,
    ) -> Self {
        Self::new(
            Arc::new(PipelineRecognizer::new(pipeline)),
            Arc::new(LogStorePort::new(logs)),
            Arc::new(ImageStorePort::new(images)),
            events,
        )
    }
}

/// 打印执行端口：执行一次打印并查询系统打印机列表。
pub trait PrintExecutor: Send + Sync {
    /// 执行一次打印调度。
    ///
    /// 形参 `request`：已解析的打印请求，由执行端口消费；
    /// 成功返回结果消息（成功提示或 taskId）。
    fn execute(&self, request: PrintRequest) -> Result<String, PrintError>;

    /// 查询系统打印机名称列表。
    fn printer_names(&self) -> Vec<String>;
}

/// 打印任务状态端口：查询任务快照并订阅状态变更。
pub trait PrintTaskPort: Send + Sync {
    /// 查询任务状态快照；任务不存在或已过期时返回 `None`。
    ///
    /// 形参 `task_id`：任务 ID。
    fn query(&self, task_id: &str) -> Option<PrintTaskResult>;

    /// 订阅任务状态变更事件；订阅者只收到订阅之后的更新，不回放历史。
    fn subscribe(&self) -> broadcast::Receiver<PrintTaskResult>;
}

/// 识别日志打印时间回写端口。
pub trait PrintedMarker: Send + Sync {
    /// 按识别号回写打印时间；实现须自行吞掉并记录警告，不得影响打印响应。
    ///
    /// 形参 `ocr_no`：打印请求携带的非空识别号。
    fn mark_printed(&self, ocr_no: &str);
}

/// 打印服务共享状态。
#[derive(Clone)]
pub struct PrintApiState {
    /// 打印执行端口。
    pub executor: Arc<dyn PrintExecutor>,
    /// 任务状态端口。
    pub tasks: Arc<dyn PrintTaskPort>,
    /// 识别日志打印时间回写端口。
    pub marker: Arc<dyn PrintedMarker>,
    /// 服务器当前时间提供器，输出源 Jackson `Date` 序列化文本（REST 与 WebSocket 共用）。
    pub now: Arc<dyn Fn() -> String + Send + Sync>,
}

impl PrintApiState {
    /// 以端口实现装配打印状态。
    ///
    /// 形参 `executor`：打印执行端口；
    /// 形参 `tasks`：任务状态端口；
    /// 形参 `marker`：识别日志打印时间回写端口；
    /// 形参 `now`：当前时间提供器（返回 Jackson `Date` 文本，如 `2026-01-02T03:04:05.000Z`）。
    pub fn new(
        executor: Arc<dyn PrintExecutor>,
        tasks: Arc<dyn PrintTaskPort>,
        marker: Arc<dyn PrintedMarker>,
        now: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        Self {
            executor,
            tasks,
            marker,
            now,
        }
    }
}

/// 发现服务共享状态：以窄接口 [`DiscoveryService`] 提供四个查询/动作能力。
#[derive(Clone)]
pub struct DiscoveryApiState {
    /// 发现服务（生产为 `ol_print::discovery::DiscoveryServiceImpl`，测试注入假实现）。
    pub service: Arc<dyn DiscoveryService>,
}

impl DiscoveryApiState {
    /// 以发现服务装配状态。
    ///
    /// 形参 `service`：发现服务读取/动作接口。
    pub fn new(service: Arc<dyn DiscoveryService>) -> Self {
        Self { service }
    }
}

/// 事件广播接收端适配器：把识别完成事件写入 `broadcast` 通道。
#[derive(Clone)]
pub struct BroadcastOcrEventSink {
    /// 事件发送端。
    sender: broadcast::Sender<OcrDoneEvent>,
}

impl BroadcastOcrEventSink {
    /// 以既有发送端构造广播接收端。
    ///
    /// 形参 `sender`：识别完成事件发送端。
    pub fn new(sender: broadcast::Sender<OcrDoneEvent>) -> Self {
        Self { sender }
    }
}

impl OcrEventSink for BroadcastOcrEventSink {
    /// 广播一次识别完成事件；当前无 WebSocket 订阅者时静默丢弃。
    ///
    /// 形参 `event`：识别完成事件。
    fn publish(&self, event: OcrDoneEvent) {
        // 无订阅者时 send 返回 Err，属正常情况（没有客户端在线），忽略即可。
        let _ = self.sender.send(event);
    }
}

/// 创建容量 [`EVENT_CHANNEL_CAPACITY`] 的事件通道，返回发送端与管线事件接收端。
pub fn new_channel() -> (broadcast::Sender<OcrDoneEvent>, BroadcastOcrEventSink) {
    let (sender, _receiver) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
    (sender.clone(), BroadcastOcrEventSink::new(sender))
}

/// 组合 OCR REST 与 WebSocket 路由。
///
/// 形参 `state`：OCR 服务共享状态。
pub fn router(state: Arc<OcrApiState>) -> Router {
    ocr::routes().merge(ws_ocr::routes()).with_state(state)
}

/// 组合 OCR 与打印的 REST/WebSocket 路由。
///
/// 形参 `ocr_state`：OCR 服务共享状态；
/// 形参 `print_state`：打印服务共享状态。
pub fn router_with_print(ocr_state: Arc<OcrApiState>, print_state: Arc<PrintApiState>) -> Router {
    let ocr_router = ocr::routes().merge(ws_ocr::routes()).with_state(ocr_state);
    let print_router = print::routes()
        .merge(ws_print::routes())
        .with_state(print_state);
    ocr_router.merge(print_router)
}

/// 组合 OCR、打印与发现的 REST/WebSocket 路由。
///
/// 形参 `ocr_state`：OCR 服务共享状态；
/// 形参 `print_state`：打印服务共享状态；
/// 形参 `discovery_state`：发现服务共享状态（仅在 `discovery.enabled=true` 时由装配层
/// 传入；未启用时使用 [`router_with_print`]，源 `@ConditionalOnProperty` 下端点不存在）。
pub fn router_with_print_and_discovery(
    ocr_state: Arc<OcrApiState>,
    print_state: Arc<PrintApiState>,
    discovery_state: Arc<DiscoveryApiState>,
) -> Router {
    let discovery_router = discovery::routes()
        .merge(ws_discovery::routes())
        .with_state(discovery_state);
    router_with_print(ocr_state, print_state).merge(discovery_router)
}

/// 已启动的服务句柄（OCR 专用或 OCR+打印合并监听共用）。
pub struct OcrServerHandle {
    /// 实际监听地址；端口 0 启动时为内核分配的端口。
    pub addr: SocketAddr,
    /// 关闭信号发送端。
    shutdown: oneshot::Sender<()>,
    /// 服务任务句柄。
    join: JoinHandle<()>,
}

impl OcrServerHandle {
    /// 触发优雅关闭并等待服务任务结束（最多 [`SHUTDOWN_TIMEOUT`]）。
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(());
        match tokio::time::timeout(SHUTDOWN_TIMEOUT, self.join).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!("服务任务异常结束: {error}"),
            Err(_) => warn!("服务关闭超时"),
        }
    }
}

/// 在 `0.0.0.0:port` 启动 OCR 服务。
///
/// 形参 `port`：监听端口，0 表示由内核分配临时端口；
/// 形参 `state`：OCR 服务共享状态。
pub async fn start(port: u16, state: Arc<OcrApiState>) -> Result<OcrServerHandle, AppError> {
    start_router(port, router(state)).await
}

/// 在 `0.0.0.0:port` 启动 OCR 与打印合并服务。
///
/// 形参 `port`：监听端口，0 表示由内核分配临时端口；
/// 形参 `ocr_state`：OCR 服务共享状态；
/// 形参 `print_state`：打印服务共享状态。
pub async fn start_with_print(
    port: u16,
    ocr_state: Arc<OcrApiState>,
    print_state: Arc<PrintApiState>,
) -> Result<OcrServerHandle, AppError> {
    start_router(port, router_with_print(ocr_state, print_state)).await
}

/// 在 `0.0.0.0:port` 启动 OCR、打印与发现合并服务。
///
/// 形参 `port`：监听端口，0 表示由内核分配临时端口；
/// 形参 `ocr_state`：OCR 服务共享状态；
/// 形参 `print_state`：打印服务共享状态；
/// 形参 `discovery_state`：发现服务共享状态（发现启用时传入，路由与 `/ws/discovery`
/// 在同一监听上合并；未启用时调用 [`start_with_print`]）。
pub async fn start_with_print_and_discovery(
    port: u16,
    ocr_state: Arc<OcrApiState>,
    print_state: Arc<PrintApiState>,
    discovery_state: Arc<DiscoveryApiState>,
) -> Result<OcrServerHandle, AppError> {
    start_router(
        port,
        router_with_print_and_discovery(ocr_state, print_state, discovery_state),
    )
    .await
}

/// 以给定路由在 `0.0.0.0:port` 启动服务并返回生命周期句柄。
///
/// 形参 `port`：监听端口，0 表示由内核分配临时端口；
/// 形参 `application`：完整路由。
async fn start_router(port: u16, application: Router) -> Result<OcrServerHandle, AppError> {
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(|error| AppError::internal(format!("服务监听失败: {error}")))?;
    let addr = listener
        .local_addr()
        .map_err(|error| AppError::internal(format!("服务地址读取失败: {error}")))?;
    let (shutdown, shutdown_signal) = oneshot::channel();
    let join = tokio::spawn(async move {
        let result = axum::serve(listener, application)
            .with_graceful_shutdown(async move {
                let _ = shutdown_signal.await;
            })
            .await;
        if let Err(error) = result {
            error!("服务异常退出: {error}");
        }
    });
    Ok(OcrServerHandle {
        addr,
        shutdown,
        join,
    })
}

/// 在阻塞线程池执行同步端口调用，避免占用 tokio 工作线程。
///
/// 形参 `task`：同步调用闭包，返回领域错误或结果。
pub(crate) async fn run_blocking<T, F>(task: F) -> Result<T, AppError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, AppError> + Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| AppError::internal(format!("阻塞任务异常结束: {error}")))?
}
