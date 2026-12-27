//! 打印队列服务：per-printer FIFO 工作线程、同步等待句柄与 PDF 自绘重试。
//!
//! 核心逻辑对齐源 `PrintQueue`/`PrintThreadFactory`/`OptiLabelPrintUtils` 的可观察语义：
//! - 每个物理打印机一条 FIFO 队列与一个工作线程：同一打印机串行执行，不同打印机并行；
//! - 每队列容量 [`QUEUE_CAPACITY`] 条，满时入队线程阻塞形成背压；最多
//!   [`MAX_PRINTER_QUEUES`] 个打印机队列，空闲 [`QUEUE_IDLE_TIMEOUT`] 后回收；
//! - 任务执行前置 `RUNNING`，结束后按结果置 `SUCCESS("打印成功")`/`FAIL(消息)`，
//!   先更新任务表，再完成同步等待者，最后按 `callbackUrl` 异步回调；
//! - `TemplateToPdf` 载荷交由 `print_by_template` 分批生成 PDF 并打印，失败条数换算为
//!   `"{n}条数据打印失败"`；其余载荷按内容来源/渲染模式分流到渲染策略，策略异常换算为
//!   `"打印失败: {message}"`；
//! - 成品 PDF 与 HTML 转 PDF 的自绘式路径使用 [`execute_with_retry`]（3 次尝试、指数退避），
//!   文档投递与模板批次不重试。
//!
//! 与源实现的差异：源以 `ThreadPoolExecutor(10,15,60s)` + 每打印机锁实现并发；Rust 改为
//! 每打印机独立工作线程（同打印机串行、跨打印机并行，最多 100 个队列），队列满时阻塞
//! 入队；差异登记 `docs/parity/README.md`。单次尝试 60s 超时未实现（无法在不泄漏线程的
//! 前提下中止阻塞调用），仅保留尝试次数与退避，见 parity。
//!
//! 锁顺序：注册表锁 → 打印机队列锁；工作线程执行打印期间不持任何队列锁，等待同步结果
//! 不持锁，避免死锁。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ol_core::print::context::PdfPrintContext;
use ol_core::print::data::PrintData;
use ol_core::print::model::PrintPanel;
use tracing::{debug, warn};

use crate::engine::backend::PrinterCatalog;
use crate::engine::callback::PrintCallbackExecutor;
use crate::engine::error::{CODE_UNKNOWN, PrintError};
use crate::engine::optilabel_utils::decode_template;
use crate::engine::optilabel_utils::print_by_template;
use crate::engine::request::{ContentSource, RenderMode};
use crate::engine::settings::PrintSettings;
use crate::engine::strategy::{RenderBackends, RenderContent, RenderRequest, resolve_strategy};
use crate::engine::task::PrintTaskManager;
use crate::engine::task_types::{PrintTaskResult, PrintTaskStatus};
use crate::fonts::FontRegistry;

/// 单个打印机队列的待打印任务容量（对齐源 `PrintQueue.QUEUE_CAPACITY`）。
pub const QUEUE_CAPACITY: usize = 200;

/// 打印机队列数量上限（对齐源 Caffeine `maximumSize(100)`）。
pub const MAX_PRINTER_QUEUES: usize = 100;

/// 打印机队列空闲回收时长（对齐源 Caffeine `expireAfterAccess(1, HOURS)`）。
pub const QUEUE_IDLE_TIMEOUT: Duration = Duration::from_secs(3600);

/// 同步等待打印结果的默认超时（对齐源 Provider 的 60s 同步等待）。
pub const SYNC_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// PDF 自绘路径的默认尝试次数（含首次，对齐源 `PrintQueue.PRINT_RETRY`）。
pub const PRINT_RETRY_ATTEMPTS: usize = 3;

/// PDF 自绘路径的默认重试退避基数（对齐源 `PrintQueue.PRINT_BACKOFF_MS`）。
pub const PRINT_RETRY_BACKOFF: Duration = Duration::from_millis(200);

/// PDF 自绘路径的单次尝试超时（对齐源 `PrintQueue.PRINT_TIMEOUT_MS`）。
///
/// 当前实现不强制单次尝试超时：Rust 无法在不泄漏阻塞线程的前提下中止渲染/打印调用，
/// 而泄漏线程会破坏同打印机串行语义；该常量保留给调用方感知与后续实现，差异登记
/// `docs/parity/README.md`。
pub const PRINT_RETRY_TIMEOUT: Duration = Duration::from_secs(60);

/// 自有渲染内容：策略渲染所需的字节或已解码模板面板。
#[derive(Debug, Clone)]
pub enum RenderContentOwned {
    /// 原始字节内容（PDF/HTML/TEXT/IMAGE/SVG 或模板原字节）。
    Bytes(Vec<u8>),
    /// 已解码的打印模板面板。
    Panel(Box<PrintPanel>),
}

/// 打印任务载荷。
#[derive(Debug, Clone)]
pub enum PrintPayload {
    /// TEMPLATE + contentToPdf=true：按批生成 PDF 并打印。
    TemplateToPdf {
        /// 模板原始字节。
        panel_bytes: Vec<u8>,
        /// 模板格式（xml/json/yaml）；未注册或缺失时回退 XML 解码。
        template_format: Option<String>,
        /// 待打印数据行（按模板行列数分批）。
        datas: Vec<PrintData>,
    },
    /// 其余路径：由策略渲染/投递。
    Render(RenderContentOwned),
}

/// 同步等待结果。
#[derive(Debug)]
pub enum SyncOutcome {
    /// 已完成：`None` 表示任务不存在或结果为空（对齐源 `CompletableFuture` 完成 null）。
    Completed(Option<PrintTaskResult>),
    /// 等待超时。
    TimedOut,
}

/// 任务结果等待通道：完成时写入结果并唤醒全部等待者。
#[derive(Debug, Clone, Default)]
pub struct SyncReply {
    /// 完成状态与结果。
    inner: Arc<(Mutex<ReplyState>, Condvar)>,
}

/// 等待通道内部状态。
#[derive(Debug, Default)]
struct ReplyState {
    /// 是否已完成（首次 complete 生效）。
    completed: bool,
    /// 完成结果；`None` 表示完成 null。
    result: Option<PrintTaskResult>,
}

impl SyncReply {
    /// 创建未完成的等待通道。
    pub fn new() -> Self {
        Self::default()
    }

    /// 完成等待通道；重复调用只保留首次结果。
    ///
    /// 形参 `result`：任务结果，`None` 表示完成 null（任务不存在）。
    pub fn complete(&self, result: Option<PrintTaskResult>) {
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if state.completed {
            return;
        }
        state.completed = true;
        state.result = result;
        cv.notify_all();
    }

    /// 等待完成或超时。
    ///
    /// 形参 `timeout`：最长等待时间；`Duration::ZERO` 只检查当前状态。
    pub fn wait(&self, timeout: Duration) -> SyncOutcome {
        let deadline = Instant::now().checked_add(timeout);
        let (lock, cv) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.completed {
            let Some(deadline) = deadline else {
                state = cv.wait(state).unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return SyncOutcome::TimedOut;
            }
            let (next, wait) = cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            if !state.completed && wait.timed_out() {
                return SyncOutcome::TimedOut;
            }
        }
        SyncOutcome::Completed(state.result.clone())
    }
}

/// 打印任务句柄：任务 ID 与可等待的结果通道。
#[derive(Debug, Clone)]
pub struct PrintQueueHandle {
    /// 任务 ID。
    task_id: String,
    /// 结果等待通道。
    reply: SyncReply,
}

impl PrintQueueHandle {
    /// 由任务 ID 与等待通道构造句柄。
    ///
    /// 形参 `task_id`：任务管理器中的任务 ID；
    /// 形参 `reply`：任务结束时的结果通道。
    pub fn new(task_id: String, reply: SyncReply) -> Self {
        Self { task_id, reply }
    }

    /// 返回任务 ID。
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// 等待任务完成。
    ///
    /// 返回 `Ok(result)` 表示任务已完成（成功或失败由调用方检查 `status`）；
    /// 超时返回业务错误「打印超时」，任务继续执行；完成但结果为空（任务不存在）时
    /// 返回业务错误「打印失败」（对齐源同步等待 null 结果的分支）。
    ///
    /// 形参 `timeout`：最长等待时间。
    pub fn wait_result(&self, timeout: Duration) -> Result<PrintTaskResult, PrintError> {
        match self.reply.wait(timeout) {
            SyncOutcome::Completed(Some(result)) => Ok(result),
            SyncOutcome::Completed(None) => Err(PrintError::business(CODE_UNKNOWN, "打印失败")),
            SyncOutcome::TimedOut => Err(PrintError::business(CODE_UNKNOWN, "打印超时")),
        }
    }

    /// 无总体超时地等待任务完成，并按轮询间隔检查外部取消。
    ///
    /// 返回 `Ok(Some(result))` 表示任务已完成（成功或失败由调用方检查 `status`）；
    /// `Ok(None)` 表示 `should_cancel` 返回 true 后放弃等待，已入队任务继续执行；
    /// 完成但结果为空（任务不存在）返回业务错误「打印失败」。轮询间隔为零按 1ms 处理。
    ///
    /// 形参 `poll_interval`：每次等待切片时长（每次切片后检查取消）；
    /// 形参 `should_cancel`：取消判定闭包，true 表示放弃等待。
    pub fn wait_result_until_cancelled(
        &self,
        poll_interval: Duration,
        mut should_cancel: impl FnMut() -> bool,
    ) -> Result<Option<PrintTaskResult>, PrintError> {
        let slice = if poll_interval.is_zero() {
            Duration::from_millis(1)
        } else {
            poll_interval
        };
        loop {
            if should_cancel() {
                return Ok(None);
            }
            match self.reply.wait(slice) {
                SyncOutcome::Completed(Some(result)) => return Ok(Some(result)),
                SyncOutcome::Completed(None) => {
                    return Err(PrintError::business(CODE_UNKNOWN, "打印失败"));
                }
                SyncOutcome::TimedOut => continue,
            }
        }
    }
}

/// 打印任务：队列调度的最小单元。
#[derive(Debug)]
pub struct PrintJob {
    /// 任务 ID（任务管理器追踪与回调标识）。
    pub task_id: String,
    /// 物理打印机名。
    pub printer: String,
    /// 任务载荷。
    pub payload: PrintPayload,
    /// 内容来源。
    pub source: ContentSource,
    /// 渲染模式。
    pub render_mode: RenderMode,
    /// 是否先将内容转为 PDF。
    pub content_to_pdf: bool,
    /// 模板格式（xml/json/yaml）。
    pub template_format: Option<String>,
    /// 打印渲染上下文（DPI/方向/份数等）。
    pub ctx: PdfPrintContext,
    /// 批次 PDF 输出路径（`user_dir/pdf/yyyy-MM-dd/{AR?}{timestamp}-{uuid8}.pdf`）。
    pub pdf_path: PathBuf,
    /// 回调地址；非空且任务存在结果时异步回调。
    pub callback_url: Option<String>,
    /// 同步等待通道；`None` 表示调用方不等待。
    pub reply: Option<SyncReply>,
}

/// 自绘式 PDF 渲染的重试参数。
#[derive(Debug, Clone)]
pub struct RetryConfig {
    /// 最大尝试次数（含首次，至少按 1 次执行）。
    pub max_attempts: usize,
    /// 首次退避基数，按指数增长（200ms → 400ms → 800ms）。
    pub initial_backoff: Duration,
    /// 单次尝试超时；当前实现不强制，保留用于诊断与后续实现。
    pub attempt_timeout: Duration,
}

impl Default for RetryConfig {
    /// 使用与源 `PrintQueue` 一致的默认重试参数。
    fn default() -> Self {
        Self {
            max_attempts: PRINT_RETRY_ATTEMPTS,
            initial_backoff: PRINT_RETRY_BACKOFF,
            attempt_timeout: PRINT_RETRY_TIMEOUT,
        }
    }
}

/// 计算第 `attempt` 次失败后的退避时长：`initial × 2^(attempt-1)`，饱和不溢出。
///
/// 形参 `initial`：首次退避基数；
/// 形参 `attempt`：当前已失败次数（从 1 开始）。
fn backoff_delay(initial: Duration, attempt: usize) -> Duration {
    let shift = u32::try_from(attempt.saturating_sub(1)).unwrap_or(u32::MAX);
    // 指数超过 u32 可表达范围时按最大倍数饱和，避免移位溢出。
    let factor = 1_u32.checked_shl(shift).unwrap_or(u32::MAX);
    initial.saturating_mul(factor)
}

/// 判断错误是否可重试：业务异常（可预期逻辑错误）不重试，系统异常视为瞬时故障。
///
/// 形参 `error`：待判定的错误。
fn is_retryable(error: &PrintError) -> bool {
    !matches!(error, PrintError::Business { .. })
}

/// 按尝试次数与指数退避执行动作。
///
/// 语义对齐源 `RetryUtil.executeWithRetry` 的尝试次数与退避序列；业务错误立即返回且不
/// 重试，系统错误在尝试耗尽后返回最后一次错误。单次尝试超时不在本函数内强制（见
/// [`PRINT_RETRY_TIMEOUT`] 说明与 `docs/parity/README.md`）。
///
/// 形参 `config`：重试参数；
/// 形参 `action`：每次尝试执行的闭包。
pub fn execute_with_retry<F>(config: &RetryConfig, mut action: F) -> Result<(), PrintError>
where
    F: FnMut() -> Result<(), PrintError>,
{
    let max_attempts = config.max_attempts.max(1);
    let mut last_error: Option<PrintError> = None;
    for attempt in 1..=max_attempts {
        match action() {
            Ok(()) => return Ok(()),
            Err(error) => {
                if !is_retryable(&error) {
                    return Err(error);
                }
                // 最后一次尝试没有后续退避，按「重试耗尽」记录，避免误导日志。
                if attempt < max_attempts {
                    warn!(
                        attempt,
                        max_attempts,
                        error = %error,
                        "打印调用失败，退避后重试"
                    );
                    thread::sleep(backoff_delay(config.initial_backoff, attempt));
                } else {
                    warn!(
                        attempt,
                        max_attempts,
                        error = %error,
                        "打印调用失败，重试耗尽"
                    );
                }
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| PrintError::system("外部调用重试耗尽失败")))
}

/// 队列内部可注入参数（测试缩短容量、空闲回收与退避）。
#[derive(Debug, Clone)]
struct QueueOptions {
    /// 单队列容量。
    capacity: usize,
    /// 打印机队列数量上限。
    max_printers: usize,
    /// 空闲回收时长。
    idle_timeout: Duration,
    /// 重试参数。
    retry: RetryConfig,
}

impl Default for QueueOptions {
    /// 使用对外常量默认值。
    fn default() -> Self {
        Self {
            capacity: QUEUE_CAPACITY,
            max_printers: MAX_PRINTER_QUEUES,
            idle_timeout: QUEUE_IDLE_TIMEOUT,
            retry: RetryConfig::default(),
        }
    }
}

/// 打印机队列条目：队列与最近使用时间（用于超限时淘汰最久未用）。
struct QueueEntry {
    /// 打印机工作队列。
    queue: Arc<PrinterQueue>,
    /// 最近入队/完成任务时间。
    last_used: Instant,
}

/// 队列注册表状态。
struct RegistryState {
    /// 打印机名 → 队列条目。
    queues: HashMap<String, QueueEntry>,
    /// 是否已停止接收新任务。
    shutting_down: bool,
    /// 在途任务数（已入队未执行完成）。
    inflight: usize,
}

/// 单打印机队列：FIFO 任务与工作线程的等待/关闭信号。
struct PrinterQueue {
    /// 队列内部状态。
    state: Mutex<QueueState>,
    /// 状态变化通知（入队、出队、关闭）。
    cv: Condvar,
}

/// 单打印机队列内部状态。
struct QueueState {
    /// 待执行任务（FIFO）。
    jobs: VecDeque<PrintJob>,
    /// 是否已关闭：工作线程排空后退出，入队返回「打印队列已停止」。
    closed: bool,
    /// 工作线程是否正在执行任务。
    active: bool,
}

impl PrinterQueue {
    /// 创建空队列。
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                jobs: VecDeque::new(),
                closed: false,
                active: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// 标记队列关闭并唤醒工作线程与阻塞的入队线程。
    fn mark_closed(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        self.cv.notify_all();
    }

    /// 空闲时关闭队列；非空闲返回 `false`（不改变状态）。
    fn close_if_idle(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !is_idle_state(&state) {
            return false;
        }
        state.closed = true;
        self.cv.notify_all();
        true
    }

    /// 判断队列是否空闲（无待执行任务、无执行中任务、未关闭）。
    #[cfg(test)]
    fn is_idle(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        is_idle_state(&state)
    }
}

/// 判断队列状态是否空闲。
///
/// 形参 `state`：队列内部状态。
fn is_idle_state(state: &QueueState) -> bool {
    state.jobs.is_empty() && !state.active && !state.closed
}

/// 队列共享上下文：后端、任务表、回调、打印机目录、注册表与关闭通知。
struct ServiceShared {
    /// 渲染后端与资源。
    backends: RenderBackends,
    /// 任务管理器。
    tasks: Arc<PrintTaskManager>,
    /// 回调执行器。
    callback: Arc<PrintCallbackExecutor>,
    /// 运行期打印设置。
    settings: Arc<PrintSettings>,
    /// 系统打印机枚举端口（精确同名匹配）。
    catalog: Arc<dyn PrinterCatalog>,
    /// PDF 自绘重试参数。
    retry: RetryConfig,
    /// 队列注册表。
    registry: Mutex<RegistryState>,
    /// 关闭等待通知（在途任务归零）。
    registry_cv: Condvar,
}

/// 打印队列服务：持有打印机队列注册表，可 `Arc` 共享给多个请求线程。
pub struct PrintQueueService {
    /// 共享上下文（工作线程同样持有）。
    shared: Arc<ServiceShared>,
    /// 队列参数。
    options: QueueOptions,
}

impl PrintQueueService {
    /// 创建打印队列服务。
    ///
    /// 形参 `backends`：渲染后端集合；
    /// 形参 `tasks`：任务管理器；
    /// 形参 `callback`：回调执行器；
    /// 形参 `settings`：运行期打印设置；
    /// 形参 `fonts`：字体注册表（覆盖 `backends.fonts`，保持与 Pdf 输出/自绘一致）；
    /// 形参 `pdfium_dir`：pdfium 目录（覆盖 `backends.pdfium_dir`）；
    /// 形参 `catalog`：系统打印机枚举端口，用于精确同名解析。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        backends: RenderBackends,
        tasks: Arc<PrintTaskManager>,
        callback: Arc<PrintCallbackExecutor>,
        settings: Arc<PrintSettings>,
        fonts: Arc<FontRegistry>,
        pdfium_dir: Option<PathBuf>,
        catalog: Arc<dyn PrinterCatalog>,
    ) -> Self {
        Self::with_options(
            backends,
            tasks,
            callback,
            settings,
            fonts,
            pdfium_dir,
            catalog,
            QueueOptions::default(),
        )
    }

    /// 使用可注入队列参数创建服务（测试缩短容量、空闲回收与退避）。
    ///
    /// 形参 `backends`：渲染后端集合；
    /// 形参 `tasks`：任务管理器；
    /// 形参 `callback`：回调执行器；
    /// 形参 `settings`：运行期打印设置；
    /// 形参 `fonts`：字体注册表；
    /// 形参 `pdfium_dir`：pdfium 目录；
    /// 形参 `catalog`：打印机目录端口；
    /// 形参 `options`：队列参数。
    #[allow(clippy::too_many_arguments)]
    fn with_options(
        backends: RenderBackends,
        tasks: Arc<PrintTaskManager>,
        callback: Arc<PrintCallbackExecutor>,
        settings: Arc<PrintSettings>,
        fonts: Arc<FontRegistry>,
        pdfium_dir: Option<PathBuf>,
        catalog: Arc<dyn PrinterCatalog>,
        options: QueueOptions,
    ) -> Self {
        let backends = RenderBackends {
            fonts,
            pdfium_dir,
            ..backends
        };
        let retry = options.retry.clone();
        Self {
            shared: Arc::new(ServiceShared {
                backends,
                tasks,
                callback,
                settings,
                catalog,
                retry,
                registry: Mutex::new(RegistryState {
                    queues: HashMap::new(),
                    shutting_down: false,
                    inflight: 0,
                }),
                registry_cv: Condvar::new(),
            }),
            options,
        }
    }

    /// 返回运行期打印设置。
    pub fn settings(&self) -> &PrintSettings {
        &self.shared.settings
    }

    /// 按名称精确匹配系统打印机（对齐源 `PrintServiceUtil.getUsedPrintService` 的 `equals`）。
    ///
    /// 形参 `printer_name`：打印机名称；空串或不匹配时返回系统错误
    /// `打印机服务不存在: {name}`（对齐源 `PrintSystemException`）。
    pub fn resolve_printer(&self, printer_name: &str) -> Result<String, PrintError> {
        let matched = !printer_name.is_empty()
            && self
                .shared
                .catalog
                .list_printer_names()
                .iter()
                .any(|name| name == printer_name);
        if matched {
            Ok(printer_name.to_owned())
        } else {
            Err(PrintError::system(format!(
                "打印机服务不存在: {printer_name}"
            )))
        }
    }

    /// 提交打印任务：按打印机取/建 FIFO 队列，队列满时阻塞形成背压。
    ///
    /// 服务已停止时返回系统错误「打印队列已停止」。任务在返回前已写入目标队列，
    /// 工作线程随后串行执行；返回的句柄可调用 [`PrintQueueHandle::wait_result`] 等待结果。
    /// 任务自带 [`SyncReply`]（`job.reply`）时复用该通道，否则新建通道并写回任务。
    ///
    /// 形参 `job`：待执行的打印任务。
    pub fn enqueue(&self, mut job: PrintJob) -> Result<PrintQueueHandle, PrintError> {
        let reply = match job.reply.take() {
            Some(reply) => reply,
            None => SyncReply::new(),
        };
        job.reply = Some(reply.clone());
        let task_id = job.task_id.clone();
        let printer = job.printer.clone();
        let capacity = self.options.capacity.max(1);
        loop {
            let queue = {
                let mut registry = self
                    .shared
                    .registry
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if registry.shutting_down {
                    return Err(PrintError::system("打印队列已停止"));
                }
                let queue = match registry.queues.get(&printer) {
                    Some(entry) => Arc::clone(&entry.queue),
                    None => {
                        if registry.queues.len() >= self.options.max_printers
                            && !self.evict_idle_locked(&mut registry)
                        {
                            return Err(PrintError::system(format!(
                                "打印队列数量已达上限: {}",
                                self.options.max_printers
                            )));
                        }
                        let queue = self.spawn_worker(&printer)?;
                        registry.queues.insert(
                            printer.clone(),
                            QueueEntry {
                                queue: Arc::clone(&queue),
                                last_used: Instant::now(),
                            },
                        );
                        queue
                    }
                };
                // 快路径：持注册表锁直接入队，保证与淘汰/关闭/在途计数一致。
                {
                    let mut state = queue.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if state.closed {
                        drop(state);
                        drop(registry);
                        continue;
                    }
                    if state.jobs.len() < capacity {
                        state.jobs.push_back(job);
                        registry.inflight += 1;
                        if let Some(entry) = registry.queues.get_mut(&printer) {
                            entry.last_used = Instant::now();
                        }
                        queue.cv.notify_all();
                        return Ok(PrintQueueHandle::new(task_id, reply));
                    }
                }
                queue
            };
            // 慢路径：队列已满，不持任何锁等待空位形成背压。
            let mut state = queue.state.lock().unwrap_or_else(PoisonError::into_inner);
            while state.jobs.len() >= capacity && !state.closed {
                state = queue.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            let closed = state.closed;
            drop(state);
            if closed {
                // 关闭时下一轮循环返回「打印队列已停止」；空闲回收（不应发生）则重建队列。
                continue;
            }
            // 出现空位后重新进入快路径（期间可能有其他生产者抢先占满）。
        }
    }

    /// 优雅关闭：停止接收新任务，等待在途任务（含排队）至超时，唤醒空闲工作线程。
    ///
    /// 可重复调用；超时后仍有在途任务时记录警告，任务继续执行直至完成（工作线程排空
    /// 后退出）。已入队任务不会被丢弃。
    ///
    /// 形参 `timeout`：等待在途任务完成的最长时间。
    pub fn shutdown(&self, timeout: Duration) {
        let queues = self.begin_shutdown();
        for queue in &queues {
            queue.mark_closed();
        }
        let deadline = Instant::now().checked_add(timeout);
        let mut registry = self
            .shared
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while registry.inflight > 0 {
            let Some(deadline) = deadline else {
                registry = self
                    .shared
                    .registry_cv
                    .wait(registry)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next, _) = self
                .shared
                .registry_cv
                .wait_timeout(registry, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            registry = next;
        }
        if registry.inflight > 0 {
            warn!(
                inflight = registry.inflight,
                "打印队列关闭超时，仍有任务在途"
            );
        } else {
            // 在途任务全部完成：释放注册表条目（工作线程持 Arc 自行退出）。
            registry.queues.clear();
        }
    }

    /// 标记服务停止接收任务并返回当前队列快照。
    fn begin_shutdown(&self) -> Vec<Arc<PrinterQueue>> {
        let mut registry = self
            .shared
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        registry.shutting_down = true;
        registry
            .queues
            .values()
            .map(|entry| Arc::clone(&entry.queue))
            .collect()
    }

    /// 在达到打印机队列上限时淘汰一个最久未用的空闲队列。
    ///
    /// 形参 `registry`：已加锁的注册表；仅移除空闲（无任务、无执行中）队列，全部忙碌
    /// 时返回 `false` 由调用方报上限错误。
    fn evict_idle_locked(&self, registry: &mut RegistryState) -> bool {
        let mut candidates: Vec<(String, Arc<PrinterQueue>, Instant)> = registry
            .queues
            .iter()
            .map(|(printer, entry)| (printer.clone(), Arc::clone(&entry.queue), entry.last_used))
            .collect();
        candidates.sort_by_key(|(_, _, last_used)| *last_used);
        for (printer, queue, _) in candidates {
            if queue.close_if_idle() {
                registry.queues.remove(&printer);
                return true;
            }
        }
        false
    }

    /// 为指定打印机创建队列并启动工作线程。
    ///
    /// 形参 `printer`：物理打印机名。
    fn spawn_worker(&self, printer: &str) -> Result<Arc<PrinterQueue>, PrintError> {
        let queue = Arc::new(PrinterQueue::new());
        let shared = Arc::clone(&self.shared);
        let printer_name = printer.to_owned();
        let worker_queue = Arc::clone(&queue);
        let idle_timeout = self.options.idle_timeout;
        thread::Builder::new()
            .name(format!("print-queue-{printer}"))
            .spawn(move || worker_loop(shared, printer_name, worker_queue, idle_timeout))
            .map_err(|error| PrintError::system(format!("启动打印线程失败: {error}")))?;
        Ok(queue)
    }

    /// 返回当前打印机队列数量（仅测试用于观察回收与上限）。
    #[cfg(test)]
    fn queue_count(&self) -> usize {
        self.shared
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .queues
            .len()
    }

    /// 返回当前空闲队列数量（仅测试用于等待工作线程进入空闲等待）。
    #[cfg(test)]
    fn idle_queue_count(&self) -> usize {
        let registry = self
            .shared
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        registry
            .queues
            .values()
            .filter(|entry| entry.queue.is_idle())
            .count()
    }
}

impl Drop for PrintQueueService {
    /// 服务销毁时停止接收并唤醒工作线程：已入队任务照常排空后线程退出。
    fn drop(&mut self) {
        for queue in self.begin_shutdown() {
            queue.mark_closed();
        }
    }
}

/// 打印机工作线程循环：FIFO 取任务、串行执行、空闲超时回收。
///
/// 形参 `shared`：队列共享上下文；
/// 形参 `printer`：物理打印机名；
/// 形参 `queue`：队列；
/// 形参 `idle_timeout`：空闲回收时长。
fn worker_loop(
    shared: Arc<ServiceShared>,
    printer: String,
    queue: Arc<PrinterQueue>,
    idle_timeout: Duration,
) {
    let mut last_active = Instant::now();
    loop {
        let job = {
            let mut state = queue.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if state.closed && state.jobs.is_empty() && !state.active {
                    return;
                }
                if let Some(job) = state.jobs.pop_front() {
                    state.active = true;
                    queue.cv.notify_all();
                    break Some(job);
                }
                // 空队列：等待任务、关闭信号或空闲超时。
                let idle = Instant::now().saturating_duration_since(last_active);
                if idle >= idle_timeout {
                    break None;
                }
                let (next, _) = queue
                    .cv
                    .wait_timeout(state, idle_timeout - idle)
                    .unwrap_or_else(PoisonError::into_inner);
                state = next;
            }
        };
        let Some(job) = job else {
            // 空闲超时：在注册表中确认队列未被替换后移除并退出。
            if shared.reclaim_idle_queue(&printer, &queue) {
                return;
            }
            last_active = Instant::now();
            continue;
        };
        shared.execute_job(job);
        shared.finish_job(&printer);
        let mut state = queue.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.active = false;
        queue.cv.notify_all();
        drop(state);
        last_active = Instant::now();
    }
}

/// dispatch 结果：失败条数或具体错误。
enum DispatchError {
    /// 模板分批打印的失败条数（换算 `"{n}条数据打印失败"`）。
    Count(usize),
    /// 策略/投递/解码错误（换算 `"打印失败: {message}"`）。
    Failure(PrintError),
}

impl From<PrintError> for DispatchError {
    /// 将策略错误转换为失败分支。
    fn from(error: PrintError) -> Self {
        Self::Failure(error)
    }
}

impl ServiceShared {
    /// 执行单个任务：更新状态、完成等待者、触发回调。
    ///
    /// 形参 `job`：待执行任务。
    fn execute_job(&self, job: PrintJob) {
        self.tasks
            .update(&job.task_id, PrintTaskStatus::Running, None);
        let (status, message) = match self.dispatch(&job) {
            Ok(()) => (PrintTaskStatus::Success, "打印成功".to_owned()),
            Err(message) => (PrintTaskStatus::Fail, message),
        };
        self.tasks
            .update(&job.task_id, status, Some(message.as_str()));
        let result = self.tasks.query(&job.task_id);
        if let Some(reply) = &job.reply {
            reply.complete(result.clone());
        }
        self.callback
            .callback(job.callback_url.as_deref(), result.as_ref());
    }

    /// 任务在途计数减一，并通知关闭等待者。
    ///
    /// 形参 `printer`：任务目标打印机（刷新最近使用时间）。
    fn finish_job(&self, printer: &str) {
        let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        registry.inflight = registry.inflight.saturating_sub(1);
        if let Some(entry) = registry.queues.get_mut(printer) {
            entry.last_used = Instant::now();
        }
        self.registry_cv.notify_all();
    }

    /// 注册表确认队列仍是当前条目且空闲后移除并关闭。
    ///
    /// 形参 `printer`：物理打印机名；
    /// 形参 `queue`：工作线程持有的队列；仅当注册表仍指向同一实例时移除。
    fn reclaim_idle_queue(&self, printer: &str, queue: &Arc<PrinterQueue>) -> bool {
        let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = registry.queues.get(printer) else {
            return false;
        };
        if !Arc::ptr_eq(&entry.queue, queue) {
            return false;
        }
        if !queue.close_if_idle() {
            return false;
        }
        registry.queues.remove(printer);
        true
    }

    /// 按载荷分流并返回最终失败消息（`Ok` 表示成功）。
    ///
    /// 形参 `job`：待执行任务。
    fn dispatch(&self, job: &PrintJob) -> Result<(), String> {
        match self.dispatch_inner(job) {
            Ok(()) => Ok(()),
            Err(DispatchError::Count(count)) => Err(format!("{count}条数据打印失败")),
            Err(DispatchError::Failure(error)) => Err(format!("打印失败: {}", error.message())),
        }
    }

    /// 按内容来源与载荷执行渲染/投递。
    ///
    /// 形参 `job`：待执行任务。
    fn dispatch_inner(&self, job: &PrintJob) -> Result<(), DispatchError> {
        match &job.payload {
            PrintPayload::TemplateToPdf {
                panel_bytes,
                template_format,
                datas,
            } => {
                let format = template_format
                    .as_deref()
                    .or(job.template_format.as_deref());
                let failed = print_by_template(
                    &self.backends,
                    panel_bytes,
                    format,
                    datas,
                    &job.pdf_path,
                    &job.printer,
                    &job.ctx,
                );
                if failed > 0 {
                    Err(DispatchError::Count(failed))
                } else {
                    Ok(())
                }
            }
            PrintPayload::Render(content) => match job.source {
                ContentSource::Template => self.dispatch_template(job, content),
                ContentSource::Pdf => {
                    let RenderContentOwned::Bytes(bytes) = content else {
                        return Err(DispatchError::Failure(PrintError::system(
                            "PDF 来源需要字节内容",
                        )));
                    };
                    debug!(path = %job.pdf_path.display(), "成品PDF文件路径");
                    self.render_pdf_bytes(job, bytes, ContentSource::Pdf, false)
                }
                ContentSource::Html => {
                    let RenderContentOwned::Bytes(bytes) = content else {
                        return Err(DispatchError::Failure(PrintError::system(
                            "HTML 来源需要字节内容",
                        )));
                    };
                    if job.content_to_pdf {
                        // HTML 转 PDF：先渲染为 PDF 字节，再复用 PDF 渲染路径。
                        let pdf_bytes = self.backends.html.render_pdf(bytes)?;
                        self.render_pdf_bytes(job, &pdf_bytes, ContentSource::Html, true)
                    } else {
                        self.render_via_strategy(
                            job,
                            ContentSource::Html,
                            job.render_mode,
                            false,
                            RenderContent::Bytes(bytes),
                        )
                    }
                }
                source => {
                    let RenderContentOwned::Bytes(bytes) = content else {
                        return Err(DispatchError::Failure(PrintError::system(format!(
                            "{source} 来源需要字节内容"
                        ))));
                    };
                    self.render_via_strategy(
                        job,
                        source,
                        job.render_mode,
                        false,
                        RenderContent::Bytes(bytes),
                    )
                }
            },
        }
    }

    /// TEMPLATE 来源分流：转 PDF 走分批打印，不转 PDF 解码后按自绘/文档投递路由。
    ///
    /// 形参 `job`：待执行任务；
    /// 形参 `content`：模板字节或已解码面板。
    fn dispatch_template(
        &self,
        job: &PrintJob,
        content: &RenderContentOwned,
    ) -> Result<(), DispatchError> {
        if job.content_to_pdf {
            return match content {
                RenderContentOwned::Bytes(bytes) => {
                    let failed = print_by_template(
                        &self.backends,
                        bytes,
                        job.template_format.as_deref(),
                        &[],
                        &job.pdf_path,
                        &job.printer,
                        &job.ctx,
                    );
                    if failed > 0 {
                        Err(DispatchError::Count(failed))
                    } else {
                        Ok(())
                    }
                }
                RenderContentOwned::Panel(_) => Err(DispatchError::Failure(PrintError::system(
                    "模板转 PDF 渲染需要模板字节内容",
                ))),
            };
        }
        match content {
            RenderContentOwned::Bytes(bytes) => {
                let panel =
                    decode_template(bytes, job.template_format.as_deref()).ok_or_else(|| {
                        let format = job.template_format.as_deref().unwrap_or("null");
                        PrintError::system(format!(
                            "模板解析失败, format={format}, taskId={}",
                            job.task_id
                        ))
                    })?;
                if job.render_mode.is_self_drawn() {
                    self.render_via_strategy(
                        job,
                        ContentSource::Template,
                        job.render_mode,
                        false,
                        RenderContent::Panel(&panel),
                    )
                } else {
                    // 文档投递式：以模板原字节投递（源 renderTemplateDirect）。
                    self.render_via_strategy(
                        job,
                        ContentSource::Template,
                        job.render_mode,
                        false,
                        RenderContent::Bytes(bytes),
                    )
                }
            }
            RenderContentOwned::Panel(panel) => self.render_via_strategy(
                job,
                ContentSource::Template,
                job.render_mode,
                false,
                RenderContent::Panel(panel),
            ),
        }
    }

    /// 渲染 PDF 字节：自绘式带重试，文档投递式直接执行。
    ///
    /// 形参 `job`：待执行任务；
    /// 形参 `pdf_bytes`：成品或转换得到的 PDF 字节；
    /// 形参 `source`：内容来源（PDF 或 HTML 转）；
    /// 形参 `content_to_pdf`：是否转 PDF。
    fn render_pdf_bytes(
        &self,
        job: &PrintJob,
        pdf_bytes: &[u8],
        source: ContentSource,
        content_to_pdf: bool,
    ) -> Result<(), DispatchError> {
        let strategy = resolve_strategy(source, job.render_mode, content_to_pdf)?;
        let request = RenderRequest {
            source,
            mode: job.render_mode,
            content_to_pdf,
            content: RenderContent::Bytes(pdf_bytes),
            ctx: &job.ctx,
        };
        if job.render_mode.is_self_drawn() {
            execute_with_retry(&self.retry, || {
                strategy.render(&request, &job.printer, &self.backends)
            })?;
        } else {
            strategy.render(&request, &job.printer, &self.backends)?;
        }
        Ok(())
    }

    /// 解析并执行指定来源/模式的策略（无重试）。
    ///
    /// 形参 `job`：待执行任务；
    /// 形参 `source`：内容来源；
    /// 形参 `mode`：渲染模式；
    /// 形参 `content_to_pdf`：是否转 PDF；
    /// 形参 `content`：具体内容。
    fn render_via_strategy(
        &self,
        job: &PrintJob,
        source: ContentSource,
        mode: RenderMode,
        content_to_pdf: bool,
        content: RenderContent<'_>,
    ) -> Result<(), DispatchError> {
        let strategy = resolve_strategy(source, mode, content_to_pdf)?;
        let request = RenderRequest {
            source,
            mode,
            content_to_pdf,
            content,
            ctx: &job.ctx,
        };
        strategy.render(&request, &job.printer, &self.backends)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::Condvar;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use ol_core::print::context::PdfPrintContext;

    use super::{
        MAX_PRINTER_QUEUES, PRINT_RETRY_ATTEMPTS, PRINT_RETRY_BACKOFF, PRINT_RETRY_TIMEOUT,
        PrintJob, PrintPayload, PrintQueueHandle, PrintQueueService, QUEUE_CAPACITY,
        QUEUE_IDLE_TIMEOUT, QueueOptions, RenderContentOwned, RetryConfig, SYNC_WAIT_TIMEOUT,
        SyncOutcome, SyncReply, backoff_delay, execute_with_retry,
    };
    use crate::engine::backend::DocPrinterBackend;
    use crate::engine::backend::PrinterCatalog;
    use crate::engine::callback::PrintCallbackExecutor;
    use crate::engine::error::PrintError;
    use crate::engine::request::{ContentSource, RenderMode};
    use crate::engine::settings::PrintSettings;
    use crate::engine::strategy::RenderBackends;
    use crate::engine::strategy::test_support::{
        FakeBitmap, FakeDoc, FakeHtml, NoopRaw, empty_fonts,
    };
    use crate::engine::task::PrintTaskManager;
    use crate::engine::task_types::{PrintTaskResult, PrintTaskStatus};
    use crate::fonts::FontRegistry;

    /// 固定返回名称列表的假打印机目录。
    struct StaticCatalog {
        /// `list_printer_names` 的返回值。
        names: Vec<String>,
    }

    impl PrinterCatalog for StaticCatalog {
        /// 返回构造时给定的打印机名列表。
        fn list_printer_names(&self) -> Vec<String> {
            self.names.clone()
        }
    }

    /// 收集调用并阻塞发送的门控文档后端（测试队列串行、并行、容量与关闭）。
    struct GateDoc {
        /// 门控状态。
        state: Mutex<GateState>,
        /// 状态变化通知。
        cv: Condvar,
    }

    /// 门控状态。
    struct GateState {
        /// 已进入 `send_document` 的次数。
        started: usize,
        /// 是否放行。
        released: bool,
    }

    impl GateDoc {
        /// 创建未放行的门控后端。
        fn new() -> Self {
            Self {
                state: Mutex::new(GateState {
                    started: 0,
                    released: false,
                }),
                cv: Condvar::new(),
            }
        }

        /// 等待至少 `count` 个调用进入 `send_document`。
        ///
        /// 形参 `count`：期望进入次数。
        fn wait_started(&self, count: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut state = self.state.lock().expect("测试锁不应毒化");
            while state.started < count {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "等待调用进入超时");
                let (next, _) = self
                    .cv
                    .wait_timeout(state, remaining)
                    .expect("测试等待不应毒化");
                state = next;
            }
        }

        /// 放行全部阻塞调用。
        fn release(&self) {
            let mut state = self.state.lock().expect("测试锁不应毒化");
            state.released = true;
            self.cv.notify_all();
        }
    }

    impl DocPrinterBackend for GateDoc {
        /// 记录进入次数后等待放行，返回成功。
        fn send_document(
            &self,
            _printer: &str,
            _datatype: &str,
            _bytes: &[u8],
        ) -> Result<(), PrintError> {
            let mut state = self.state.lock().expect("测试锁不应毒化");
            state.started += 1;
            self.cv.notify_all();
            while !state.released {
                state = self.cv.wait(state).expect("测试等待不应毒化");
            }
            Ok(())
        }
    }

    /// 构造空字体注册表（关闭系统回退）。
    ///
    /// 形参 `label`：临时目录标签。
    fn fonts(label: &str) -> Arc<FontRegistry> {
        Arc::new(empty_fonts(label))
    }

    /// 构造带假后端的队列服务与任务管理器。
    ///
    /// 形参 `options`：队列可注入配置。
    fn build_service(
        options: QueueOptions,
    ) -> (
        Arc<PrintQueueService>,
        Arc<PrintTaskManager>,
        Arc<FakeBitmap>,
        Arc<FakeDoc>,
    ) {
        let bitmap = Arc::new(FakeBitmap::new(Some(300)));
        let doc = Arc::new(FakeDoc::new());
        let html = Arc::new(FakeHtml::new());
        let font_registry = fonts("queue");
        let backends = RenderBackends::new(
            Arc::new(NoopRaw),
            doc.clone(),
            bitmap.clone(),
            html,
            Arc::clone(&font_registry),
            None,
        );
        let tasks = Arc::new(PrintTaskManager::new());
        let callback = Arc::new(PrintCallbackExecutor::new());
        let settings = Arc::new(PrintSettings::default());
        let catalog = Arc::new(StaticCatalog {
            names: vec!["Printer-A".to_owned(), "Printer-B".to_owned()],
        });
        let service = PrintQueueService::with_options(
            backends,
            Arc::clone(&tasks),
            callback,
            settings,
            font_registry,
            None,
            catalog,
            options,
        );
        (Arc::new(service), tasks, bitmap, doc)
    }

    /// 构造使用门控文档后端的队列服务。
    ///
    /// 形参 `options`：队列可注入配置；
    /// 形参 `doc`：门控文档后端。
    fn service_with_doc(
        options: QueueOptions,
        doc: Arc<dyn DocPrinterBackend>,
    ) -> (Arc<PrintQueueService>, Arc<PrintTaskManager>) {
        let bitmap = Arc::new(FakeBitmap::new(None));
        let html = Arc::new(FakeHtml::new());
        let font_registry = fonts("queue-gate");
        let backends = RenderBackends::new(
            Arc::new(NoopRaw),
            doc,
            bitmap,
            html,
            Arc::clone(&font_registry),
            None,
        );
        let tasks = Arc::new(PrintTaskManager::new());
        let callback = Arc::new(PrintCallbackExecutor::new());
        let settings = Arc::new(PrintSettings::default());
        let catalog = Arc::new(StaticCatalog { names: Vec::new() });
        let service = PrintQueueService::with_options(
            backends,
            Arc::clone(&tasks),
            callback,
            settings,
            font_registry,
            None,
            catalog,
            options,
        );
        (Arc::new(service), tasks)
    }

    /// 构造文档投递任务与同步等待句柄。
    ///
    /// 形参 `tasks`：任务管理器；
    /// 形参 `printer`：目标打印机名；
    /// 形参 `bytes`：投递字节；
    /// 形参 `mode`：渲染模式。
    fn doc_job(
        tasks: &PrintTaskManager,
        printer: &str,
        bytes: &[u8],
        mode: RenderMode,
    ) -> (PrintJob, PrintQueueHandle) {
        let task_id = tasks.submit();
        let reply = SyncReply::new();
        let job = PrintJob {
            task_id: task_id.clone(),
            printer: printer.to_owned(),
            payload: PrintPayload::Render(RenderContentOwned::Bytes(bytes.to_vec())),
            source: ContentSource::Pdf,
            render_mode: mode,
            content_to_pdf: false,
            template_format: None,
            ctx: PdfPrintContext::create_default(),
            pdf_path: PathBuf::from("unused.pdf"),
            callback_url: None,
            reply: Some(reply.clone()),
        };
        (job, PrintQueueHandle::new(task_id, reply))
    }

    #[test]
    fn should_expose_queue_constants_and_compute_backoff() {
        assert_eq!(QUEUE_CAPACITY, 200);
        assert_eq!(MAX_PRINTER_QUEUES, 100);
        assert_eq!(QUEUE_IDLE_TIMEOUT, Duration::from_secs(3600));
        assert_eq!(SYNC_WAIT_TIMEOUT, Duration::from_secs(60));
        assert_eq!(PRINT_RETRY_ATTEMPTS, 3);
        assert_eq!(PRINT_RETRY_BACKOFF, Duration::from_millis(200));
        assert_eq!(PRINT_RETRY_TIMEOUT, Duration::from_secs(60));
        let retry = RetryConfig::default();
        assert_eq!(retry.max_attempts, 3);
        assert_eq!(retry.initial_backoff, Duration::from_millis(200));
        assert_eq!(retry.attempt_timeout, Duration::from_secs(60));
        assert_eq!(
            backoff_delay(retry.initial_backoff, 1),
            Duration::from_millis(200)
        );
        assert_eq!(
            backoff_delay(retry.initial_backoff, 2),
            Duration::from_millis(400)
        );
        assert_eq!(
            backoff_delay(retry.initial_backoff, 3),
            Duration::from_millis(800)
        );
        // 极大指数按饱和处理，不溢出且不 panic。
        assert!(backoff_delay(Duration::from_millis(200), 64) > Duration::from_millis(800));
    }

    #[test]
    fn should_retry_system_errors_until_success_and_not_business() {
        let config = RetryConfig {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(1),
            attempt_timeout: Duration::from_secs(1),
        };
        let calls = AtomicUsize::new(0);
        let outcome = execute_with_retry(&config, || {
            let attempt = calls.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt < 3 {
                Err(PrintError::system(format!("瞬时失败{attempt}")))
            } else {
                Ok(())
            }
        });
        assert_eq!(outcome, Ok(()));
        assert_eq!(calls.load(Ordering::SeqCst), 3, "前两次失败第三次成功");

        let business_calls = AtomicUsize::new(0);
        let error = execute_with_retry(&config, || {
            business_calls.fetch_add(1, Ordering::SeqCst);
            Err(PrintError::business(2462, "不支持"))
        })
        .expect_err("业务错误不应重试");
        assert_eq!(error, PrintError::business(2462, "不支持"));
        assert_eq!(business_calls.load(Ordering::SeqCst), 1);

        let exhausted_calls = AtomicUsize::new(0);
        let error = execute_with_retry(&config, || {
            let attempt = exhausted_calls.fetch_add(1, Ordering::SeqCst) + 1;
            Err(PrintError::system(format!("第{attempt}次")))
        })
        .expect_err("重试耗尽应返回最后一次错误");
        assert_eq!(error, PrintError::system("第3次"));
        assert_eq!(exhausted_calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn should_wait_backoff_between_attempts() {
        let config = RetryConfig {
            max_attempts: 2,
            initial_backoff: Duration::from_millis(30),
            attempt_timeout: Duration::from_secs(1),
        };
        let started = Instant::now();
        let error = execute_with_retry(&config, || Err(PrintError::system("失败")))
            .expect_err("全部失败应返回错误");
        assert_eq!(error, PrintError::system("失败"));
        assert!(
            started.elapsed() >= Duration::from_millis(20),
            "首次重试前应等待退避，实际 {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn should_wait_sync_result_timeout_and_complete_with_null() {
        let reply = SyncReply::new();
        assert!(matches!(reply.wait(Duration::ZERO), SyncOutcome::TimedOut));

        let result = PrintTaskResult {
            task_id: Some("t1".to_owned()),
            status: PrintTaskStatus::Success,
            result_msg: Some("打印成功".to_owned()),
            create_time: 1,
            finish_time: 2,
        };
        let expected = result.clone();
        let reply_for_thread = reply.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            reply_for_thread.complete(Some(expected));
        });
        assert!(matches!(
            reply.wait(Duration::from_millis(5)),
            SyncOutcome::TimedOut
        ));
        match reply.wait(Duration::from_secs(5)) {
            SyncOutcome::Completed(Some(actual)) => assert_eq!(actual, result),
            SyncOutcome::Completed(None) => panic!("完成结果不应为空"),
            SyncOutcome::TimedOut => panic!("结果应已完成"),
        }
        // 重复 complete 不覆盖首次结果。
        reply.complete(Some(PrintTaskResult {
            task_id: Some("other".to_owned()),
            status: PrintTaskStatus::Fail,
            result_msg: None,
            create_time: 0,
            finish_time: 0,
        }));
        match reply.wait(Duration::ZERO) {
            SyncOutcome::Completed(Some(actual)) => assert_eq!(actual, result),
            other => panic!("已完成结果应保持首次值: {other:?}"),
        }
        handle.join().expect("等待线程应正常结束");

        let pending = PrintQueueHandle::new("pending".to_owned(), SyncReply::new());
        assert_eq!(
            pending
                .wait_result(Duration::from_millis(1))
                .expect_err("未完成任务应超时"),
            PrintError::business(5000, "打印超时")
        );
        assert_eq!(pending.task_id(), "pending");

        let null_reply = SyncReply::new();
        null_reply.complete(None);
        let null_handle = PrintQueueHandle::new("null".to_owned(), null_reply);
        assert_eq!(
            null_handle
                .wait_result(Duration::ZERO)
                .expect_err("null 结果应返回打印失败"),
            PrintError::business(5000, "打印失败")
        );
    }

    #[test]
    fn should_wait_until_cancelled_without_overall_timeout() {
        // 取消后立即放弃等待，任务通道保持未完成。
        let cancelled = PrintQueueHandle::new("cancelled".to_owned(), SyncReply::new());
        let mut checks = 0;
        let abandoned = cancelled
            .wait_result_until_cancelled(Duration::from_millis(1), || {
                checks += 1;
                checks >= 2
            })
            .expect("取消等待不应返回错误");
        assert!(abandoned.is_none());
        assert_eq!(checks, 2);

        // 多次轮询切片后到达的结果仍返回终态（无总体超时）。
        let reply = SyncReply::new();
        let handle = PrintQueueHandle::new("slow".to_owned(), reply.clone());
        let result = PrintTaskResult {
            task_id: Some("slow".to_owned()),
            status: PrintTaskStatus::Success,
            result_msg: Some("打印成功".to_owned()),
            create_time: 1,
            finish_time: 2,
        };
        let expected = result.clone();
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            reply.complete(Some(expected));
        });
        let actual = handle
            .wait_result_until_cancelled(Duration::from_millis(5), || false)
            .expect("等待应成功")
            .expect("任务应完成而非取消");
        assert_eq!(actual, result);
        worker.join().expect("完成线程应正常结束");

        // 完成 null 与 wait_result 同口径返回「打印失败」。
        let null_reply = SyncReply::new();
        null_reply.complete(None);
        let null_handle = PrintQueueHandle::new("null".to_owned(), null_reply);
        assert_eq!(
            null_handle
                .wait_result_until_cancelled(Duration::from_millis(1), || false)
                .expect_err("null 结果应返回打印失败"),
            PrintError::business(5000, "打印失败")
        );
    }

    #[test]
    fn should_resolve_printer_exactly_from_catalog() {
        let (service, _tasks, _bitmap, _doc) = build_service(QueueOptions::default());
        assert_eq!(
            service
                .resolve_printer("Printer-A")
                .expect("精确同名应命中"),
            "Printer-A"
        );
        for missing in ["printer-a", "", "不存在"] {
            let error = service
                .resolve_printer(missing)
                .expect_err("不匹配应返回系统错误");
            assert_eq!(
                error,
                PrintError::system(format!("打印机服务不存在: {missing}"))
            );
        }
    }

    #[test]
    fn should_reject_enqueue_after_shutdown_and_allow_repeat_shutdown() {
        let (service, tasks, _bitmap, _doc) = build_service(QueueOptions::default());
        service.shutdown(Duration::from_millis(10));
        let (job, _handle) = doc_job(&tasks, "Printer-A", b"%PDF", RenderMode::Raw);
        assert_eq!(
            service.enqueue(job).expect_err("停止后应拒绝入队"),
            PrintError::system("打印队列已停止")
        );
        // 可重复调用且无在途任务时立即返回。
        let started = Instant::now();
        service.shutdown(Duration::from_millis(10));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn should_render_template_direct_and_report_decode_failure() {
        let (service, tasks, bitmap, _doc) = build_service(QueueOptions::default());

        // 未注册/缺失格式回退 XML 解码，PrintPanel 交 Graphics 自绘策略。
        let (mut job, handle) = doc_job(&tasks, "Printer-A", b"<model/>", RenderMode::Vector);
        job.source = ContentSource::Template;
        job.payload = PrintPayload::Render(RenderContentOwned::Bytes(b"<model/>".to_vec()));
        job.ctx = PdfPrintContext {
            dpi: 72.0,
            ..PdfPrintContext::create_default()
        };
        service.enqueue(job).expect("入队应成功");
        let result = handle
            .wait_result(Duration::from_secs(5))
            .expect("任务应完成");
        assert_eq!(result.status, PrintTaskStatus::Success);
        assert_eq!(result.result_msg.as_deref(), Some("打印成功"));
        let records = bitmap.records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].printer, "Printer-A");
        assert_eq!(records[0].pages.len(), 1);

        // 已注册格式解码失败：系统错误包装为「打印失败: 模板解析失败, ...」。
        let (mut job, handle) = doc_job(&tasks, "Printer-A", b"<model", RenderMode::Vector);
        job.source = ContentSource::Template;
        job.template_format = Some("xml".to_owned());
        job.payload = PrintPayload::Render(RenderContentOwned::Bytes(b"<model".to_vec()));
        let task_id = job.task_id.clone();
        let expected_msg = format!("打印失败: 模板解析失败, format=xml, taskId={task_id}");
        service.enqueue(job).expect("入队应成功");
        let result = handle
            .wait_result(Duration::from_secs(5))
            .expect("任务应完成");
        assert_eq!(result.status, PrintTaskStatus::Fail);
        assert_eq!(result.result_msg.as_deref(), Some(expected_msg.as_str()));
        let stored = tasks.query(&task_id);
        assert_eq!(stored.and_then(|item| item.result_msg), Some(expected_msg));
    }

    #[test]
    fn should_route_pdf_html_and_text_strategies() {
        let (service, tasks, _bitmap, doc) = build_service(QueueOptions::default());

        let (mut job, handle) = doc_job(&tasks, "Printer-A", b"%PDF-1.4", RenderMode::Raw);
        job.source = ContentSource::Pdf;
        service.enqueue(job).expect("PDF 入队应成功");
        assert_eq!(
            handle
                .wait_result(Duration::from_secs(5))
                .expect("应成功")
                .status,
            PrintTaskStatus::Success
        );

        let (mut job, handle) = doc_job(&tasks, "Printer-A", b"<p>x</p>", RenderMode::TextHtml);
        job.source = ContentSource::Html;
        service.enqueue(job).expect("HTML 入队应成功");
        assert_eq!(
            handle
                .wait_result(Duration::from_secs(5))
                .expect("应成功")
                .status,
            PrintTaskStatus::Success
        );

        // HTML contentToPdf=true：先经 HtmlRenderer 转 PDF，再走文档投递策略。
        let (mut job, handle) = doc_job(&tasks, "Printer-A", b"<p>x</p>", RenderMode::Raw);
        job.source = ContentSource::Html;
        job.content_to_pdf = true;
        service.enqueue(job).expect("HTML 转 PDF 入队应成功");
        assert_eq!(
            handle
                .wait_result(Duration::from_secs(5))
                .expect("应成功")
                .status,
            PrintTaskStatus::Success
        );

        let (mut job, handle) = doc_job(&tasks, "Printer-A", b"plain", RenderMode::TextPlain);
        job.source = ContentSource::Text;
        service.enqueue(job).expect("TEXT 入队应成功");
        assert_eq!(
            handle
                .wait_result(Duration::from_secs(5))
                .expect("应成功")
                .status,
            PrintTaskStatus::Success
        );

        let records = doc.records();
        assert_eq!(records.len(), 4);
        assert_eq!(records[0].datatype, "RAW");
        assert_eq!(records[0].bytes, b"%PDF-1.4");
        assert_eq!(records[1].datatype, "HTML");
        assert_eq!(records[1].bytes, b"<p>x</p>");
        assert_eq!(records[2].datatype, "RAW");
        assert_eq!(records[2].bytes, b"%PDF-1.4");
        assert_eq!(records[3].datatype, "TEXT");
        assert_eq!(records[3].bytes, b"plain");
    }

    #[test]
    fn should_cap_printer_queues_and_evict_idle_when_full() {
        let doc = Arc::new(GateDoc::new());
        let options = QueueOptions {
            max_printers: 2,
            idle_timeout: Duration::from_secs(3600),
            ..QueueOptions::default()
        };
        let (service, tasks) = service_with_doc(options, Arc::clone(&doc) as _);
        let (job_a, handle_a) = doc_job(&tasks, "A", b"a", RenderMode::Raw);
        service.enqueue(job_a).expect("A 入队应成功");
        let (job_b, handle_b) = doc_job(&tasks, "B", b"b", RenderMode::Raw);
        service.enqueue(job_b).expect("B 入队应成功");
        doc.wait_started(2);
        assert_eq!(service.queue_count(), 2);

        // 两个队列均有在途任务且已达上限 → 拒绝新打印机。
        let (job_c, _handle_c) = doc_job(&tasks, "C", b"c", RenderMode::Raw);
        let error = service.enqueue(job_c).expect_err("上限且均忙碌应拒绝");
        assert!(matches!(error, PrintError::System(_)));
        assert!(
            error.message().contains("打印队列数量已达上限"),
            "错误文案: {}",
            error.message()
        );

        doc.release();
        assert_eq!(
            handle_a
                .wait_result(Duration::from_secs(5))
                .expect("A 应完成")
                .status,
            PrintTaskStatus::Success
        );
        assert_eq!(
            handle_b
                .wait_result(Duration::from_secs(5))
                .expect("B 应完成")
                .status,
            PrintTaskStatus::Success
        );
        // 等待两个工作线程回到空闲等待状态。
        let deadline = Instant::now() + Duration::from_secs(5);
        while service.idle_queue_count() < 2 {
            assert!(Instant::now() < deadline, "队列应回到空闲");
            thread::sleep(Duration::from_millis(5));
        }

        // 空闲队列可被淘汰：新打印机 C 入队成功且队列数保持上限。
        let (job_c, handle_c) = doc_job(&tasks, "C", b"c", RenderMode::Raw);
        service.enqueue(job_c).expect("淘汰空闲队列后入队应成功");
        assert_eq!(service.queue_count(), 2);
        assert_eq!(
            handle_c
                .wait_result(Duration::from_secs(5))
                .expect("C 应完成")
                .status,
            PrintTaskStatus::Success
        );
    }

    #[test]
    fn should_reclaim_idle_queue_after_idle_timeout() {
        let doc = Arc::new(GateDoc::new());
        doc.release();
        let options = QueueOptions {
            idle_timeout: Duration::from_millis(50),
            ..QueueOptions::default()
        };
        let (service, tasks) = service_with_doc(options, Arc::clone(&doc) as _);
        let (job, handle) = doc_job(&tasks, "A", b"a", RenderMode::Raw);
        service.enqueue(job).expect("入队应成功");
        assert_eq!(
            handle
                .wait_result(Duration::from_secs(5))
                .expect("应完成")
                .status,
            PrintTaskStatus::Success
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while service.queue_count() != 0 {
            assert!(Instant::now() < deadline, "空闲超时后队列应被回收");
            thread::sleep(Duration::from_millis(5));
        }
        // 回收后可重新创建同名打印机的队列。
        let (job, handle) = doc_job(&tasks, "A", b"a2", RenderMode::Raw);
        service.enqueue(job).expect("重建队列入队应成功");
        assert_eq!(
            handle
                .wait_result(Duration::from_secs(5))
                .expect("应完成")
                .status,
            PrintTaskStatus::Success
        );
    }

    #[test]
    fn should_block_enqueue_when_queue_is_full() {
        let doc = Arc::new(GateDoc::new());
        let options = QueueOptions {
            capacity: 2,
            ..QueueOptions::default()
        };
        let (service, tasks) = service_with_doc(options, Arc::clone(&doc) as _);
        let (job1, handle1) = doc_job(&tasks, "A", b"1", RenderMode::Raw);
        service.enqueue(job1).expect("首个任务入队应成功");
        doc.wait_started(1);
        let (job2, handle2) = doc_job(&tasks, "A", b"2", RenderMode::Raw);
        let (job3, handle3) = doc_job(&tasks, "A", b"3", RenderMode::Raw);
        service.enqueue(job2).expect("第二个任务入队应成功");
        service.enqueue(job3).expect("第三个任务入队应成功");

        let (job4, handle4) = doc_job(&tasks, "A", b"4", RenderMode::Raw);
        let enqueue_service = Arc::clone(&service);
        let (done_tx, done_rx) = mpsc::channel::<bool>();
        let submitter = thread::spawn(move || {
            let _ = done_tx.send(enqueue_service.enqueue(job4).is_ok());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(80)).is_err(),
            "队列满时入队应阻塞形成背压"
        );
        doc.release();
        assert!(done_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        submitter.join().expect("入队线程应结束");
        for handle in [handle1, handle2, handle3, handle4] {
            assert_eq!(
                handle
                    .wait_result(Duration::from_secs(5))
                    .expect("任务应完成")
                    .status,
                PrintTaskStatus::Success
            );
        }
    }
}
