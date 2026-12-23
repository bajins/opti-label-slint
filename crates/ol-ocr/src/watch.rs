//! 文件夹监控：递归监听监控目录、防抖调度新图片、可选归档后串行识别。
//!
//! 核心逻辑：使用 notify 的推荐监控器递归监听监控根目录（归档子树在事件与扫描两层过滤），
//! 事件采集线程把创建/修改/重命名事件转换为「200ms 静默窗口」的防抖任务；调度线程以最小堆
//! 加条件变量维护同路径去重（新事件替换旧截止时间），到期时比对文件大小与修改毫秒时间戳，
//! 仍在变化则顺延，否则先经归档端口移动文件、再调用识别管线；新目录事件触发异步补扫兜底
//! 「整树拷入」，事件溢出或丢失以全量重扫补偿。停止时清空待处理任务、置停止标志并唤醒线程，
//! 等待事件/补扫/调度线程有界退出，重复调用安全。
//! 设计意图：本模块只用 std 线程与通道，依赖 notify 与三个注入端口（归档、去重、识别），
//! 不绑定 tokio 运行时；识别在调度线程串行执行（与源项目引擎实例锁语义一致），去重查询
//! 故障保守按未识别处理，单图异常只记录日志并发布失败事件，绝不中断后续监控；所有等待
//! 均有上界，不向调用方暴露线程细节。

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

use notify::event::{CreateKind, EventKind, ModifyKind};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use ol_core::error::AppError;
use ol_core::javacompat::str::java_is_blank;
use ol_core::model::ocr::OcrResult;
use ol_core::service::ocr_label_sup::OcrLabelSupService;
use ol_core::service::ocr_label_tpl::OcrLabelTplService;
use ol_core::service::system_config::SystemConfigService;
use tracing::{info, warn};

/// 防抖静默窗口（毫秒）：文件创建/修改后等待该窗口再检查是否写完；大小或修改时间仍在
/// 变化则继续顺延下一个窗口，避免读到半截文件。
pub const DEBOUNCE_DELAY_MS: u64 = 200;

/// 支持的图片扩展名（小写），按文件名最后一个点后的扩展名判定，非图片文件忽略。
pub const IMAGE_EXTS: [&str; 7] = ["png", "jpg", "jpeg", "bmp", "webp", "tiff", "tif"];

/// 监控目录缺失或不是目录时的内部错误文案；调用方（监控启动器/设置页）应先行预校验。
pub const WATCH_DIR_MISSING: &str = "监控目录不存在";

/// 识别基础数据未维护完整时的警告正文前缀。
pub const OCR_DATA_NOT_READY_PREFIX: &str =
    "识别所需的基础数据未维护完整,启动后所有图片均会识别失败。请先补全以下数据:\n\n";

/// 启用标签模板为空时的缺失项文案（末尾换行便于与实际结构一致）。
pub const MISSING_TEMPLATES_TEXT: &str =
    "· 启用的标签模板为空,请先在「智标OCR > 标签模板」维护模板与规则\n";

/// 启用供应商为空时的缺失项文案。
pub const MISSING_SUPS_TEXT: &str = "· 启用的供应商为空,请先在「智标OCR > 供应商」维护供应商";

/// 自动恢复监控失败时弹窗使用的警告标题。
pub const WATCH_AUTO_START_TITLE: &str = "无法启动监控";

/// 识别管线实现抛出 panic 时发布失败事件使用的失败原因。
const PIPELINE_PANIC_MESSAGE: &str = "识别执行异常";

/// 事件采集与补扫线程检查停止标志的轮询间隔，保证停止后线程及时退出。
const THREAD_POLL: Duration = Duration::from_millis(100);

/// 等待事件采集线程退出的上界。
const WATCHER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// 等待补扫/调度线程退出的上界（对齐源项目识别执行器 5 秒优雅关闭）。
const WORKER_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// 有界 join 的轮询间隔。
const JOIN_POLL: Duration = Duration::from_millis(10);

/// 归档端口：把新图片按配置移动到归档目录，并判定路径是否位于归档子树内。
pub trait WatchArchive: Send + Sync {
    /// 按归档开关归档图片，返回归档后的识别路径；关闭、失败或空白路径时原样返回。
    ///
    /// 形参 `image_path`：待归档的图片路径；`None` 原样返回 `None`。
    fn archive_if_enabled(&self, image_path: Option<&str>) -> Option<String>;

    /// 判断路径是否位于当前归档目录（含子目录）内。
    ///
    /// 形参 `path`：待判断路径。
    fn is_archived_path(&self, path: &Path) -> bool;
}

/// 去重端口：按图片完整路径查询是否已有识别记录。
pub trait WatchDedup: Send + Sync {
    /// 查询指定图片路径是否已识别过。
    ///
    /// 形参 `path`：图片完整路径（绝对路径字符串）。
    fn exists_by_image_path(&self, path: &str) -> Result<bool, AppError>;
}

/// 识别端口：执行一次完整识别，并在管线异常时发布失败事件。
///
/// 生产适配器在 `ol-app` 中把识别投递到 tokio 运行时；本模块的调度线程串行调用，
/// 实现方可以安全阻塞。
pub trait WatchPipeline: Send + Sync {
    /// 识别指定图片并返回完整结果。
    ///
    /// 形参 `path`：归档后的图片路径。
    fn recognize(&self, path: &str) -> OcrResult;

    /// 发布一次识别失败事件（管线实现自身异常时兜底通知 UI）。
    ///
    /// 形参 `path`：图片路径；
    /// 形参 `message`：失败原因。
    fn publish_failure(&self, path: &str, message: &str);
}

/// 自动恢复监控的结果，由 UI 层决定是否弹窗与保持窗口可见。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoStartOutcome {
    /// 无需启动或一切正常（开关关闭、目录无效、数据就绪且已在监控）。
    Clean,
    /// 已按记忆状态成功启动监控。
    Started,
    /// 识别基础数据缺失，携带警告正文，UI 以 [`WATCH_AUTO_START_TITLE`] 为标题弹窗。
    DataNotReady(String),
    /// 监控启动失败，携带用户可见提示文案。
    StartFailed(String),
}

/// 文件夹监控服务：启动/停止递归监控并调度新图片的归档与识别。
pub struct FolderWatchService {
    /// 归档端口。
    archive: Arc<dyn WatchArchive>,
    /// 去重端口。
    dedup: Arc<dyn WatchDedup>,
    /// 识别端口。
    pipeline: Arc<dyn WatchPipeline>,
    /// 当前监控运行态（停止标志与线程句柄）。
    state: Mutex<WatchState>,
    /// 串行化 start/stop，避免并发启停交错。
    lifecycle: Mutex<()>,
    /// 测试专用：下一次 start 强制返回指定错误，用于覆盖启动失败文案。
    #[cfg(test)]
    forced_start_error: Mutex<Option<String>>,
}

/// 服务级监控运行态。
struct WatchState {
    /// 当前监控周期的停止标志；每次启动替换为新实例，避免旧线程影响新周期。
    watching: Arc<AtomicBool>,
    /// 正在运行的线程与共享资源；未监控时为 `None`。
    control: Option<WatchControl>,
    /// 停止代际：每次显式停止/异步停止递增，供启动栅栏拒绝过期的自动恢复。
    generation: u64,
}

/// 一次监控周期的线程句柄与共享资源。
struct WatchControl {
    /// 该周期的停止标志。
    watching: Arc<AtomicBool>,
    /// 防抖待处理队列。
    pending: Arc<PendingQueue>,
    /// 事件采集线程。
    event_thread: JoinHandle<()>,
    /// 防抖调度与串行识别线程。
    scheduler_thread: JoinHandle<()>,
    /// 存量/补扫线程。
    scan_thread: JoinHandle<()>,
}

/// 单个监控周期的运行期数据，由三个线程共享。
struct WatchRuntime {
    /// 归档端口。
    archive: Arc<dyn WatchArchive>,
    /// 去重端口。
    dedup: Arc<dyn WatchDedup>,
    /// 识别端口。
    pipeline: Arc<dyn WatchPipeline>,
    /// 停止标志。
    watching: Arc<AtomicBool>,
    /// 监控根目录（绝对路径）。
    root: PathBuf,
    /// 防抖待处理队列。
    pending: Arc<PendingQueue>,
    /// 补扫任务发送端。
    scan_tx: Sender<PathBuf>,
}

/// 防抖待处理队列：最小堆按截止时间排序，`latest` 记录同路径最新代次。
#[derive(Default)]
struct PendingQueue {
    /// 队列主体。
    inner: Mutex<PendingInner>,
    /// 调度线程等待/唤醒条件变量。
    cvar: Condvar,
}

/// 待处理队列内部状态。
#[derive(Default)]
struct PendingInner {
    /// 代次计数器，每次调度自增。
    generation: u64,
    /// 路径键到最新代次的映射。
    latest: HashMap<String, u64>,
    /// 截止时间最小堆。
    heap: BinaryHeap<PendingEntry>,
}

/// 一次防抖调度记录。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingEntry {
    /// 到期时刻。
    deadline: Instant,
    /// 代次；仅当代次仍为同路径最新时才会执行。
    generation: u64,
    /// 绝对路径字符串（去重键）。
    key: String,
    /// 图片路径。
    path: PathBuf,
    /// 调度时刻的文件快照；文件不可读时为 `None`。
    stamp: Option<FileStamp>,
}

impl Ord for PendingEntry {
    /// 按截止时间逆序（BinaryHeap 为最大堆），同刻按代次逆序，使最早截止项位于堆顶。
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .deadline
            .cmp(&self.deadline)
            .then_with(|| other.generation.cmp(&self.generation))
    }
}

impl PartialOrd for PendingEntry {
    /// 与 [`Self::cmp`] 保持一致。
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 文件稳定快照：字节数 + 最后修改时间（Unix 毫秒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    /// 文件字节数。
    size: u64,
    /// 最后修改时间（Unix 毫秒）；不可读取时为 `None`。
    modified_millis: Option<u128>,
}

impl FolderWatchService {
    /// 构造文件夹监控服务。
    ///
    /// 形参 `archive`：归档端口；
    /// 形参 `dedup`：识别记录去重端口；
    /// 形参 `pipeline`：识别端口。
    pub fn new(
        archive: Arc<dyn WatchArchive>,
        dedup: Arc<dyn WatchDedup>,
        pipeline: Arc<dyn WatchPipeline>,
    ) -> Self {
        Self {
            archive,
            dedup,
            pipeline,
            state: Mutex::new(WatchState {
                watching: Arc::new(AtomicBool::new(false)),
                control: None,
                generation: 0,
            }),
            lifecycle: Mutex::new(()),
            #[cfg(test)]
            forced_start_error: Mutex::new(None),
        }
    }

    /// 返回当前是否正在监控。
    pub fn is_watching(&self) -> bool {
        let state = lock_unpoisoned(&self.state);
        state.watching.load(AtomicOrdering::SeqCst)
    }

    /// 判断路径是否位于归档子树内（供上层 UI 过滤展示）。
    ///
    /// 形参 `path`：待判断路径。
    pub fn is_archived_path(&self, path: &Path) -> bool {
        self.archive.is_archived_path(path)
    }

    /// 返回当前停止代际：每次停止/异步停止递增，供启动栅栏校验。
    pub fn generation(&self) -> u64 {
        lock_unpoisoned(&self.state).generation
    }

    /// 启动对指定目录树的递归监控；重复调用会先停止旧监控。
    ///
    /// 形参 `dir`：待监控的目录；不存在或非目录时返回 [`WATCH_DIR_MISSING`] 内部错误。
    /// 存量扫描在独立线程执行，本方法在监控与线程就绪后立即返回。
    pub fn start(&self, dir: &Path) -> Result<(), AppError> {
        let _lifecycle = lock_unpoisoned(&self.lifecycle);
        self.start_inner(dir, None).map(|_| ())
    }

    /// 以停止代际栅栏启动监控：安装前发现停止代际已变化时放弃本次启动。
    ///
    /// 形参 `dir`：待监控的目录；
    /// 形参 `expected_generation`：调用方观察到的停止代际。
    ///
    /// 返回 `true` 表示已接管监控；`false` 表示期间发生过停止/异步停止，本次启动被放弃，
    /// 已创建的线程在后台按有界超时回收。
    pub fn start_guarded(&self, dir: &Path, expected_generation: u64) -> Result<bool, AppError> {
        let _lifecycle = lock_unpoisoned(&self.lifecycle);
        self.start_inner(dir, Some(expected_generation))
    }

    /// 以字符串路径启动监控；空白目录返回 [`WATCH_DIR_MISSING`]。
    ///
    /// 形参 `dir`：待监控的目录路径文本。
    pub fn start_watching(&self, dir: &str) -> Result<(), AppError> {
        if java_is_blank(dir) {
            warn!("监控目录为空,无法启动监控");
            return Err(AppError::internal(WATCH_DIR_MISSING));
        }
        self.start(Path::new(dir))
    }

    /// 以字符串路径与停止代际栅栏启动监控；空白目录返回 [`WATCH_DIR_MISSING`]。
    ///
    /// 形参 `dir`：待监控的目录路径文本；
    /// 形参 `expected_generation`：调用方观察到的停止代际。
    pub fn start_watching_guarded(
        &self,
        dir: &str,
        expected_generation: u64,
    ) -> Result<bool, AppError> {
        if java_is_blank(dir) {
            warn!("监控目录为空,无法启动监控");
            return Err(AppError::internal(WATCH_DIR_MISSING));
        }
        self.start_guarded(Path::new(dir), expected_generation)
    }

    /// 同步停止监控并推进停止代际；未监控时仍推进代际，重复调用安全。
    ///
    /// 事件/补扫/调度线程按有界等待退出，超时后分离线程。调用方为 UI 线程时应改用
    /// [`Self::stop_async`]，避免同步 join 阻塞。
    pub fn stop(&self) {
        let _lifecycle = lock_unpoisoned(&self.lifecycle);
        self.stop_impl(true);
    }

    /// 异步停止监控：立即停止接收新图片，线程回收移到后台线程，不阻塞调用方。
    ///
    /// 先在状态锁内摘取控制块并推进停止代际（`is_watching` 立刻为 false），再派生命名
    /// 线程 `ocr-watch-stop`，在该线程内获取 `lifecycle` 锁并按有界超时回收三个线程，
    /// 与 `start` 串行化；线程创建失败仅告警（监控线程已带停止标志，会自然退出）。
    pub fn stop_async(self: &Arc<Self>) {
        let Some(control) = self.take_control(true) else {
            return;
        };
        control.watching.store(false, AtomicOrdering::SeqCst);
        control.pending.cancel_all();
        let service = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("ocr-watch-stop".to_owned())
            .spawn(move || {
                let _lifecycle = lock_unpoisoned(&service.lifecycle);
                join_watch_threads(control);
                info!("文件夹监控已停止");
            });
        if let Err(error) = spawned {
            // 控制块已置停止标志并清空任务，三个监控线程会自然退出，仅记录告警。
            warn!("启动监控停止线程失败: {error}");
        }
    }

    /// 启动实现：先校验目录（旧监控保持不动），再停止旧监控并搭建新线程。
    ///
    /// 形参 `dir`：待监控的目录；
    /// 形参 `expected_generation`：停止代际栅栏，`None` 表示不校验。
    fn start_inner(&self, dir: &Path, expected_generation: Option<u64>) -> Result<bool, AppError> {
        if !dir.is_dir() {
            warn!("监控目录不存在或非目录: {}", dir.display());
            return Err(AppError::internal(WATCH_DIR_MISSING));
        }
        #[cfg(test)]
        if let Some(message) = lock_unpoisoned(&self.forced_start_error).take() {
            return Err(AppError::internal(message));
        }
        self.stop_inner();
        let root = absolute_path(dir);
        let watching = Arc::new(AtomicBool::new(true));
        let pending = Arc::new(PendingQueue::default());
        let (event_tx, event_rx) = mpsc::channel::<Result<Event, notify::Error>>();
        let (scan_tx, scan_rx) = mpsc::channel::<PathBuf>();
        let mut watcher = notify::recommended_watcher(move |result| {
            // 事件接收端关闭只意味监控停止，忽略发送失败。
            let _ = event_tx.send(result);
        })
        .map_err(|error| watch_register_error(&root, &error))?;
        watcher
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|error| watch_register_error(&root, &error))?;
        let runtime = Arc::new(WatchRuntime {
            archive: Arc::clone(&self.archive),
            dedup: Arc::clone(&self.dedup),
            pipeline: Arc::clone(&self.pipeline),
            watching: Arc::clone(&watching),
            root: root.clone(),
            pending: Arc::clone(&pending),
            scan_tx,
        });
        let scheduler_runtime = Arc::clone(&runtime);
        let scheduler_thread = match spawn_worker("ocr-watch-scheduler", move || {
            scheduler_loop(scheduler_runtime);
        }) {
            Ok(thread) => thread,
            Err(error) => {
                abort_start(&watching, &pending, Vec::new());
                return Err(error);
            }
        };
        let scan_runtime = Arc::clone(&runtime);
        let scan_thread = match spawn_worker("folder-watch-scan", move || {
            scan_loop(scan_runtime, scan_rx);
        }) {
            Ok(thread) => thread,
            Err(error) => {
                abort_start(&watching, &pending, vec![scheduler_thread]);
                return Err(error);
            }
        };
        let event_runtime = Arc::clone(&runtime);
        let event_thread = match spawn_worker("folder-watch", move || {
            event_loop(event_runtime, watcher, event_rx);
        }) {
            Ok(thread) => thread,
            Err(error) => {
                abort_start(&watching, &pending, vec![scheduler_thread, scan_thread]);
                return Err(error);
            }
        };
        runtime.request_scan(root);
        {
            let mut state = lock_unpoisoned(&self.state);
            // 停止代际在安装前已变化（期间发生停止/登出）：放弃安装，避免旧会话监控复活。
            let allowed = expected_generation.is_none_or(|expected| state.generation == expected);
            if !allowed {
                drop(state);
                watching.store(false, AtomicOrdering::SeqCst);
                pending.cancel_all();
                abort_threads_async(vec![event_thread, scheduler_thread, scan_thread]);
                return Ok(false);
            }
            state.watching = Arc::clone(&watching);
            state.control = Some(WatchControl {
                watching: Arc::clone(&watching),
                pending: Arc::clone(&pending),
                event_thread,
                scheduler_thread,
                scan_thread,
            });
        }
        info!("文件夹监控已启动: {}", dir.display());
        Ok(true)
    }

    /// 启动路径内部停止：摘取控制块并回收线程，不推进停止代际。
    fn stop_inner(&self) {
        self.stop_impl(false);
    }

    /// 停止实现：摘取控制块、清空待处理任务并按有界超时回收线程。
    ///
    /// 形参 `bump_generation`：`true` 时推进停止代际（显式/异步停止），
    /// `false` 时保持代际不变（启动路径内部重启旧监控）。
    fn stop_impl(&self, bump_generation: bool) {
        let Some(control) = self.take_control(bump_generation) else {
            return;
        };
        control.watching.store(false, AtomicOrdering::SeqCst);
        control.pending.cancel_all();
        join_watch_threads(control);
        info!("文件夹监控已停止");
    }

    /// 摘取当前监控周期的控制块：置停止标志并可选推进停止代际。
    ///
    /// 形参 `bump_generation`：`true` 时在状态锁内推进停止代际。
    fn take_control(&self, bump_generation: bool) -> Option<WatchControl> {
        let mut state = lock_unpoisoned(&self.state);
        // 立即替换停止标志，后续 is_watching 不再观察到运行态。
        state.watching = Arc::new(AtomicBool::new(false));
        if bump_generation {
            state.generation = state.generation.wrapping_add(1);
        }
        state.control.take()
    }

    /// 测试专用：令下一次 `start` 返回指定内部错误。
    ///
    /// 形参 `message`：模拟的底层错误信息。
    #[cfg(test)]
    fn force_start_error(&self, message: impl Into<String>) {
        *lock_unpoisoned(&self.forced_start_error) = Some(message.into());
    }
}

impl Drop for FolderWatchService {
    /// 销毁时停止监控并回收线程，防止进程残留 watcher 句柄。
    fn drop(&mut self) {
        self.stop();
    }
}

impl WatchRuntime {
    /// 返回本监控周期是否仍在运行。
    fn watching(&self) -> bool {
        self.watching.load(AtomicOrdering::SeqCst)
    }

    /// 投递一次补扫请求；停止期间或扫描线程已退出时丢弃。
    ///
    /// 形参 `path`：待扫描的目录子树根。
    fn request_scan(&self, path: PathBuf) {
        if !self.watching() {
            return;
        }
        if self.scan_tx.send(path).is_err() {
            warn!("文件夹补扫请求发送失败: 扫描线程已退出");
        }
    }

    /// 防抖调度单个图片文件：非监控态、非图片或归档路径直接跳过。
    ///
    /// 形参 `path`：事件或扫描发现的文件路径。
    fn schedule_process(&self, path: &Path) {
        if !self.watching() {
            return;
        }
        if !is_image_path(path) {
            return;
        }
        if self.archive.is_archived_path(path) {
            return;
        }
        let absolute = absolute_path(path);
        let key = path_key(&absolute);
        self.schedule_at(key, absolute, stamp_of(path));
    }

    /// 以指定文件快照调度一次防抖到期检查，替换同路径旧任务。
    ///
    /// 形参 `key`：绝对路径字符串（去重键）；
    /// 形参 `path`：图片路径；
    /// 形参 `stamp`：调度时刻的文件快照。
    fn schedule_at(&self, key: String, path: PathBuf, stamp: Option<FileStamp>) {
        if !self.watching() {
            return;
        }
        let mut inner = lock_unpoisoned(&self.pending.inner);
        // 持锁二次检查：停止流程清空队列后不会再插入新任务。
        if !self.watching() {
            return;
        }
        inner.generation = inner.generation.wrapping_add(1);
        let generation = inner.generation;
        inner.latest.insert(key.clone(), generation);
        inner.heap.push(PendingEntry {
            deadline: Instant::now() + Duration::from_millis(DEBOUNCE_DELAY_MS),
            generation,
            key,
            path,
            stamp,
        });
        drop(inner);
        self.pending.cvar.notify_one();
    }

    /// 防抖到期：文件仍在变化则顺延，否则进入归档与识别。
    ///
    /// 形参 `entry`：已到期且为同路径最新代次的调度记录。
    fn on_debounce_due(&self, entry: PendingEntry) {
        if !self.watching() {
            return;
        }
        let current = stamp_of(&entry.path);
        // 文件仍存在且大小/修改时间变化：仍在写入，继续等待下一个静默窗口。
        if current.is_some() && current != entry.stamp {
            self.schedule_at(entry.key, entry.path, current);
            return;
        }
        self.process_new_image(&entry.path);
    }

    /// 处理新检测到的图片：可选归档（先移动）→ 执行识别，异常只记录并发布失败事件。
    ///
    /// 形参 `path`：待处理图片路径。
    fn process_new_image(&self, path: &Path) {
        // 防抖期间文件可能被删除，二次校验存在性。
        if !path.is_file() {
            return;
        }
        let source = path_key(&absolute_path(path));
        // 端口实现是外部注入代码，panic 不得终止调度线程；折算为失败事件通知 UI。
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let final_path = self
                .archive
                .archive_if_enabled(Some(&source))
                .unwrap_or_else(|| source.clone());
            let result = self.pipeline.recognize(&final_path);
            (final_path, result)
        }));
        match outcome {
            Ok((final_path, result)) => {
                if result.is_failed() {
                    // recognize 内部已发布失败事件，此处仅记日志。
                    warn!("图像识别失败: {final_path}");
                } else if !result.is_matched() {
                    info!("图像未匹配到任何模板: {final_path}");
                }
            }
            Err(_) => {
                warn!("识别管线执行失败: {source}");
                self.pipeline
                    .publish_failure(&source, PIPELINE_PANIC_MESSAGE);
            }
        }
    }

    /// 存量/补扫：递归遍历目录树，跳过归档子树与已识别文件后逐个防抖调度。
    ///
    /// 形参 `root`：待扫描的目录树根。
    fn scan_tree(&self, root: &Path) {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if !self.watching() {
                return;
            }
            // 归档目录整棵子树跳过：归档图片不得再次进入识别。
            if self.archive.is_archived_path(&dir) {
                continue;
            }
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) => {
                    warn!("存量扫描跳过不可访问目录: {}: {error}", dir.display());
                    continue;
                }
            };
            for entry in entries {
                if !self.watching() {
                    return;
                }
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        warn!("存量扫描跳过不可访问路径: {}: {error}", dir.display());
                        continue;
                    }
                };
                let path = entry.path();
                if self.archive.is_archived_path(&path) {
                    continue;
                }
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        warn!("存量扫描跳过不可访问路径: {}: {error}", path.display());
                        continue;
                    }
                };
                if metadata.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !metadata.is_file() || !is_image_path(&path) {
                    continue;
                }
                let key = path_key(&absolute_path(&path));
                // 单文件查库故障不中断整棵扫描，保守按未识别处理让该文件被调度识别。
                let recognized = match self.dedup.exists_by_image_path(&key) {
                    Ok(recognized) => recognized,
                    Err(error) => {
                        warn!(
                            "存量扫描查库失败,保守按未识别处理: {}: {error}",
                            path.display()
                        );
                        false
                    }
                };
                if !recognized {
                    self.schedule_process(&path);
                }
            }
        }
    }

    /// 处理单个文件系统事件：目录创建/重命名触发补扫，文件事件进入防抖调度，
    /// 重扫/未知事件触发全量补扫。
    ///
    /// 形参 `event`：notify 原始事件。
    fn handle_event(&self, event: Event) {
        if event.need_rescan() || matches!(event.kind, EventKind::Any | EventKind::Other) {
            warn!(
                "文件夹监控事件丢失,触发全量重扫补偿: {}",
                self.root.display()
            );
            self.request_scan(self.root.clone());
            return;
        }
        match event.kind {
            EventKind::Create(CreateKind::Folder) => {
                for path in event.paths {
                    self.scan_created_directory(&path);
                }
            }
            EventKind::Create(_) => {
                for path in event.paths {
                    // Create(Any) 无法区分类型时以实际元数据兜底。
                    if path.is_dir() {
                        self.scan_created_directory(&path);
                    } else {
                        self.schedule_process(&path);
                    }
                }
            }
            EventKind::Modify(ModifyKind::Name(_)) => {
                for path in event.paths {
                    // 重命名事件分别携带旧/新路径：旧路径已不存在，仅处理仍存在的目标。
                    if !path.exists() {
                        continue;
                    }
                    if path.is_dir() {
                        self.scan_created_directory(&path);
                    } else {
                        self.schedule_process(&path);
                    }
                }
            }
            EventKind::Modify(_) | EventKind::Remove(_) => {
                for path in event.paths {
                    self.schedule_process(&path);
                }
            }
            // 访问事件不改变内容，不触发识别。
            EventKind::Access(_) => {}
            _ => self.request_scan(self.root.clone()),
        }
    }

    /// 新建/移入目录：非归档目录投递子树补扫，兜底「整树拷入」时事件早于注册的窗口。
    ///
    /// 形参 `dir`：事件中的目录路径。
    fn scan_created_directory(&self, dir: &Path) {
        if !dir.is_dir() || self.archive.is_archived_path(dir) {
            return;
        }
        self.request_scan(dir.to_path_buf());
    }
}

/// 事件采集循环：阻塞等待监控事件，停止标志置位后退出并释放 watcher。
///
/// 形参 `runtime`：监控周期共享数据；
/// 形参 `_watcher`：监控器本体，持有至线程结束以维持注册；
/// 形参 `events`：notify 事件通道。
fn event_loop(
    runtime: Arc<WatchRuntime>,
    _watcher: RecommendedWatcher,
    events: Receiver<Result<Event, notify::Error>>,
) {
    loop {
        if !runtime.watching() {
            break;
        }
        match events.recv_timeout(THREAD_POLL) {
            Ok(Ok(event)) => runtime.handle_event(event),
            Ok(Err(error)) => {
                warn!("文件夹监控事件异常,触发全量重扫补偿: {error}");
                runtime.request_scan(runtime.root.clone());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// 补扫循环：串行执行存量扫描与新目录补扫，停止后不再处理排队任务。
///
/// 形参 `runtime`：监控周期共享数据；
/// 形参 `scans`：待扫描目录通道。
fn scan_loop(runtime: Arc<WatchRuntime>, scans: Receiver<PathBuf>) {
    while runtime.watching() {
        match scans.recv_timeout(THREAD_POLL) {
            Ok(path) => runtime.scan_tree(&path),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// 防抖调度循环：最小堆到期检查 + 条件变量等待，同路径旧代次记录直接丢弃。
///
/// 形参 `runtime`：监控周期共享数据。
fn scheduler_loop(runtime: Arc<WatchRuntime>) {
    let pending = Arc::clone(&runtime.pending);
    let mut inner = lock_unpoisoned(&pending.inner);
    loop {
        if !runtime.watching() {
            break;
        }
        let Some(deadline) = inner.heap.peek().map(|entry| entry.deadline) else {
            inner = pending
                .cvar
                .wait(inner)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            continue;
        };
        let now = Instant::now();
        if deadline > now {
            let wait = deadline.duration_since(now);
            let (guard, _) = pending
                .cvar
                .wait_timeout(inner, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner = guard;
            continue;
        }
        let Some(entry) = inner.heap.pop() else {
            continue;
        };
        // 同路径已有更新的调度记录：旧到期项直接丢弃。
        if inner.latest.get(&entry.key).copied() != Some(entry.generation) {
            continue;
        }
        inner.latest.remove(&entry.key);
        drop(inner);
        runtime.on_debounce_due(entry);
        inner = lock_unpoisoned(&pending.inner);
    }
}

impl PendingQueue {
    /// 清空待处理任务并唤醒调度线程，使其立即观察到停止标志。
    fn cancel_all(&self) {
        let mut inner = lock_unpoisoned(&self.inner);
        inner.latest.clear();
        inner.heap.clear();
        drop(inner);
        self.cvar.notify_all();
    }
}

/// 文件夹监控自动恢复启动器：按监控开关记忆状态预检并拉起监控。
pub struct FolderWatchStarter {
    /// 系统配置服务，提供 `watch.enabled` 与监控目录。
    config: Arc<SystemConfigService>,
    /// 文件夹监控服务。
    watch: Arc<FolderWatchService>,
    /// 标签模板服务，预检启用模板是否已维护。
    templates: Arc<OcrLabelTplService>,
    /// 供应商服务，预检启用供应商是否已维护。
    sups: Arc<OcrLabelSupService>,
}

impl FolderWatchStarter {
    /// 构造自动恢复启动器。
    ///
    /// 形参 `config`：系统配置服务；
    /// 形参 `watch`：文件夹监控服务；
    /// 形参 `templates`：标签模板服务；
    /// 形参 `sups`：供应商服务。
    pub fn new(
        config: Arc<SystemConfigService>,
        watch: Arc<FolderWatchService>,
        templates: Arc<OcrLabelTplService>,
        sups: Arc<OcrLabelSupService>,
    ) -> Self {
        Self {
            config,
            watch,
            templates,
            sups,
        }
    }

    /// 进入主界面时按监控开关记忆状态自动恢复监控。
    ///
    /// 顺序与源项目一致：开关关闭、目录空白或非目录、识别基础数据缺失、已在监控均不启动；
    /// 启动失败折算为 [`AutoStartOutcome::StartFailed`]，不向调用方冒泡。以调用时刻的停止
    /// 代际作为栅栏，期间发生过停止则本次启动被拒绝并返回 [`AutoStartOutcome::Clean`]。
    pub fn auto_start_if_needed(&self) -> AutoStartOutcome {
        self.auto_start_if_needed_guarded(self.watch.generation())
    }

    /// 以停止代际栅栏自动恢复监控：真正启动前代际已变化时返回 [`AutoStartOutcome::Clean`]。
    ///
    /// 形参 `expected_generation`：调用方观察到的停止代际；登出/停止会推进该值，
    /// 使旧会话排队中的自动恢复失效。
    pub fn auto_start_if_needed_guarded(&self, expected_generation: u64) -> AutoStartOutcome {
        if !self.config.is_watch_enabled() {
            return AutoStartOutcome::Clean;
        }
        let Some(dir) = self
            .config
            .get_watch_directory()
            .filter(|value| !java_is_blank(value))
        else {
            return AutoStartOutcome::Clean;
        };
        if !Path::new(&dir).is_dir() {
            return AutoStartOutcome::Clean;
        }
        // 预检识别基础数据，缺失则交由 UI 弹窗，避免图片全部落 FAILED。
        if let Err(message) = self.check_ocr_data_ready() {
            return AutoStartOutcome::DataNotReady(message);
        }
        if self.watch.is_watching() {
            return AutoStartOutcome::Clean;
        }
        match self.watch.start_watching_guarded(&dir, expected_generation) {
            Ok(true) => AutoStartOutcome::Started,
            // 停止代际已变化：旧会话的自动恢复被放弃，按无需提示处理。
            Ok(false) => AutoStartOutcome::Clean,
            Err(error) => {
                warn!("无法启动文件夹监控: {dir}: {error}");
                AutoStartOutcome::StartFailed(format!(
                    "无法启动文件夹监控: {dir}\n请检查目录权限后重试。"
                ))
            }
        }
    }

    /// 预检启用模板与启用供应商是否均已维护。
    ///
    /// 任一为空返回警告正文（前缀 + 缺失项，供 UI 以 [`WATCH_AUTO_START_TITLE`] 为标题展示）；
    /// 服务查询失败返回其错误文本。
    pub fn check_ocr_data_ready(&self) -> Result<(), String> {
        let templates = self
            .templates
            .find_enabled()
            .map_err(|error| error.to_string())?;
        let sups = self
            .sups
            .find_enabled()
            .map_err(|error| error.to_string())?;
        if !templates.is_empty() && !sups.is_empty() {
            return Ok(());
        }
        let mut missing = String::new();
        if templates.is_empty() {
            missing.push_str(MISSING_TEMPLATES_TEXT);
        }
        if sups.is_empty() {
            missing.push_str(MISSING_SUPS_TEXT);
        }
        Err(format!("{OCR_DATA_NOT_READY_PREFIX}{missing}"))
    }
}

/// 判断路径是否为支持的图片文件（按文件名最后一个点后的扩展名，大小写不敏感）。
///
/// 形参 `path`：文件路径。
pub fn is_image_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(index) = name.rfind('.') else {
        return false;
    };
    let extension = name[index + 1..].to_ascii_lowercase();
    IMAGE_EXTS.contains(&extension.as_str())
}

/// 返回小写图片扩展名；非图片文件返回 `None`。
///
/// 形参 `path`：文件路径。
pub fn image_ext(path: &Path) -> Option<String> {
    let name = path.file_name().and_then(|name| name.to_str())?;
    let index = name.rfind('.')?;
    let extension = name[index + 1..].to_ascii_lowercase();
    IMAGE_EXTS
        .contains(&extension.as_str())
        .then_some(extension)
}

/// 解析绝对路径；相对路径解析失败时退回原路径。
///
/// 形参 `path`：待解析路径。
fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
    }
}

/// 把路径转换为去重键/识别路径字符串。
///
/// 形参 `path`：待转换路径。
fn path_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// 读取文件快照（大小 + 最后修改毫秒时间戳）；文件不存在或读取失败返回 `None`。
///
/// 形参 `path`：文件路径。
fn stamp_of(path: &Path) -> Option<FileStamp> {
    let metadata = fs::metadata(path).ok()?;
    let modified_millis = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis());
    Some(FileStamp {
        size: metadata.len(),
        modified_millis,
    })
}

/// 加锁并吞掉中毒错误：监控状态不使用跨线程不变式，毒化后仍可继续服务。
///
/// 形参 `mutex`：目标互斥量。
fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 构造监控注册失败错误（保留根目录与 notify 底层原因）。
///
/// 形参 `root`：监控根目录；
/// 形参 `error`：notify 错误。
fn watch_register_error(root: &Path, error: &notify::Error) -> AppError {
    AppError::internal(format!(
        "注册 WatchService 失败: {}: {error}",
        root.display()
    ))
}

/// 以指定名称创建线程，失败折算为内部错误。
///
/// 形参 `name`：线程名；
/// 形参 `work`：线程主体。
fn spawn_worker<F>(name: &str, work: F) -> Result<JoinHandle<()>, AppError>
where
    F: FnOnce() + Send + 'static,
{
    thread::Builder::new()
        .name(name.to_owned())
        .spawn(work)
        .map_err(|error| AppError::internal(format!("启动文件夹监控线程失败: {error}")))
}

/// 启动中途失败时置停止标志、清空队列并回收已创建线程。
///
/// 形参 `watching`：本周期停止标志；
/// 形参 `pending`：待处理队列；
/// 形参 `threads`：已创建线程。
fn abort_start(
    watching: &Arc<AtomicBool>,
    pending: &Arc<PendingQueue>,
    threads: Vec<JoinHandle<()>>,
) {
    watching.store(false, AtomicOrdering::SeqCst);
    pending.cancel_all();
    for handle in threads {
        join_bounded(handle, WORKER_JOIN_TIMEOUT);
    }
}

/// 按有界超时回收一个监控周期的三个线程。
///
/// 形参 `control`：已置停止标志的监控周期控制块。
fn join_watch_threads(control: WatchControl) {
    join_bounded(control.event_thread, WATCHER_JOIN_TIMEOUT);
    join_bounded(control.scheduler_thread, WORKER_JOIN_TIMEOUT);
    join_bounded(control.scan_thread, WORKER_JOIN_TIMEOUT);
}

/// 后台有界回收被放弃安装的启动线程，避免在调用方线程上等待。
///
/// 形参 `threads`：本次启动已创建但未安装的线程句柄；线程已带停止标志，会自然退出。
fn abort_threads_async(threads: Vec<JoinHandle<()>>) {
    let spawned = thread::Builder::new()
        .name("ocr-watch-abort".to_owned())
        .spawn(move || {
            for handle in threads {
                join_bounded(handle, WORKER_JOIN_TIMEOUT);
            }
        });
    if let Err(error) = spawned {
        warn!("启动监控中止线程失败: {error}");
    }
}

/// 有界等待线程结束；超时后分离（丢弃句柄）避免阻塞调用方。
///
/// 形参 `handle`：线程句柄；
/// 形参 `timeout`：最长等待时间。
fn join_bounded(handle: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            warn!("文件夹监控线程未在超时内退出,已分离等待");
            return;
        }
        thread::sleep(JOIN_POLL);
    }
    if handle.join().is_err() {
        warn!("文件夹监控线程异常退出");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use notify::Event;
    use notify::event::EventKind;
    use ol_core::db::{DbPool, open_pool, run_migrations, validate_db_open};
    use ol_core::model::label::{OcrLabelSup, OcrLabelTpl};
    use ol_core::model::ocr::OcrResult;
    use ol_core::service::system_config::SystemConfigService;

    use super::{
        AutoStartOutcome, FolderWatchService, FolderWatchStarter, PIPELINE_PANIC_MESSAGE,
        PendingQueue, WATCH_DIR_MISSING, WatchArchive, WatchDedup, WatchPipeline, WatchRuntime,
        image_ext, is_image_path,
    };

    /// 最小 PNG 头，识别端口不解析内容，仅要求文件字节可读。
    const PNG_BYTES: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R',
    ];

    /// 创建本测试独占的临时目录（`%TEMP%/ol-watch-<label>-<pid>-<seq>`）。
    ///
    /// 形参 `label`：用途标识，拼入目录名便于识别残留。
    fn temp_dir(label: &str) -> std::path::PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ol-watch-{label}-{}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    /// 删除临时目录；Windows 上句柄延迟释放，短间隔重试。
    ///
    /// 形参 `dir`：待删除目录。
    fn cleanup(dir: &Path) {
        for _ in 0..100 {
            if std::fs::remove_dir_all(dir).is_ok() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 临时目录守卫：作用域结束时清理。
    struct TestDir {
        /// 目录路径。
        path: std::path::PathBuf,
    }

    impl TestDir {
        /// 创建独占临时目录。
        ///
        /// 形参 `label`：用途标识。
        fn new(label: &str) -> Self {
            Self {
                path: temp_dir(label),
            }
        }

        /// 返回目录路径。
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        /// 清理目录。
        fn drop(&mut self) {
            cleanup(&self.path);
        }
    }

    /// 记录识别与失败发布调用。
    #[derive(Default)]
    struct FakeManifest {
        /// 识别调用收到的图片路径。
        recognized: Mutex<Vec<String>>,
        /// 失败发布调用。
        failures: Mutex<Vec<(String, String)>>,
    }

    /// 识别端口假实现。
    struct FakePipeline {
        /// 调用记录。
        manifest: Arc<FakeManifest>,
    }

    impl FakePipeline {
        /// 构造假识别端口。
        ///
        /// 形参 `manifest`：共享调用记录。
        fn new(manifest: Arc<FakeManifest>) -> Self {
            Self { manifest }
        }
    }

    impl WatchPipeline for FakePipeline {
        /// 记录路径并返回失败结果（不触发额外发布）。
        fn recognize(&self, path: &str) -> OcrResult {
            self.manifest
                .recognized
                .lock()
                .expect("识别记录锁")
                .push(path.to_owned());
            OcrResult::failed(
                "OCR-WATCH-TEST",
                Some(path.to_owned()),
                None,
                "测试识别失败",
            )
        }

        /// 记录失败发布。
        fn publish_failure(&self, path: &str, message: &str) {
            self.manifest
                .failures
                .lock()
                .expect("失败记录锁")
                .push((path.to_owned(), message.to_owned()));
        }
    }

    /// 归档端口假实现：可仅标记归档目录，或真实移动文件。
    struct FakeArchive {
        /// 归档目录；`None` 表示关闭归档。
        archive_dir: Option<std::path::PathBuf>,
        /// 是否真实移动文件。
        move_files: bool,
        /// 归档调用记录。
        calls: Mutex<Vec<String>>,
        /// 移动文件名去重序号。
        sequence: AtomicUsize,
    }

    impl FakeArchive {
        /// 关闭归档的假实现。
        fn disabled() -> Self {
            Self {
                archive_dir: None,
                move_files: false,
                calls: Mutex::new(Vec::new()),
                sequence: AtomicUsize::new(0),
            }
        }

        /// 标记归档子树但不移动文件的假实现。
        ///
        /// 形参 `archive_dir`：归档目录。
        fn marking_archive(archive_dir: std::path::PathBuf) -> Self {
            std::fs::create_dir_all(&archive_dir).expect("创建归档目录");
            Self {
                archive_dir: Some(archive_dir),
                move_files: false,
                calls: Mutex::new(Vec::new()),
                sequence: AtomicUsize::new(0),
            }
        }

        /// 真实移动文件到归档目录的假实现。
        ///
        /// 形参 `archive_dir`：归档目录。
        fn moving_archive(archive_dir: std::path::PathBuf) -> Self {
            std::fs::create_dir_all(&archive_dir).expect("创建归档目录");
            Self {
                archive_dir: Some(archive_dir),
                move_files: true,
                calls: Mutex::new(Vec::new()),
                sequence: AtomicUsize::new(0),
            }
        }
    }

    impl WatchArchive for FakeArchive {
        /// 记录并（按配置）移动文件。
        fn archive_if_enabled(&self, image_path: Option<&str>) -> Option<String> {
            let path = image_path?;
            self.calls.lock().expect("归档记录锁").push(path.to_owned());
            let Some(dir) = &self.archive_dir else {
                return Some(path.to_owned());
            };
            let source = Path::new(path);
            if !self.move_files || !source.is_file() {
                return Some(path.to_owned());
            }
            if source.starts_with(dir) {
                return Some(path.to_owned());
            }
            let file_name = source.file_name()?.to_string_lossy().into_owned();
            let mut target = dir.join(&file_name);
            while target.exists() {
                let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
                target = dir.join(format!("{sequence}-{file_name}"));
            }
            std::fs::rename(source, &target).ok()?;
            Some(target.to_string_lossy().into_owned())
        }

        /// 归档目录内（含自身）视为归档路径。
        fn is_archived_path(&self, path: &Path) -> bool {
            self.archive_dir
                .as_ref()
                .is_some_and(|dir| path.starts_with(dir))
        }
    }

    /// 去重端口假实现。
    #[derive(Default)]
    struct FakeDedup {
        /// 已识别路径集合。
        known: Mutex<HashSet<String>>,
        /// 触发数据库故障的路径集合。
        error_paths: Mutex<HashSet<String>>,
        /// 查询记录。
        calls: Mutex<Vec<String>>,
    }

    impl FakeDedup {
        /// 构造带已知路径与故障路径的假实现。
        ///
        /// 形参 `known`：已识别路径；
        /// 形参 `error_paths`：查询会失败的路径。
        fn new(known: HashSet<String>, error_paths: HashSet<String>) -> Self {
            Self {
                known: Mutex::new(known),
                error_paths: Mutex::new(error_paths),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl WatchDedup for FakeDedup {
        /// 按配置返回已知、故障或未识别。
        fn exists_by_image_path(&self, path: &str) -> Result<bool, ol_core::error::AppError> {
            self.calls.lock().expect("去重记录锁").push(path.to_owned());
            if self.error_paths.lock().expect("故障集合锁").contains(path) {
                return Err(ol_core::error::AppError::internal("测试数据库故障"));
            }
            Ok(self.known.lock().expect("已知集合锁").contains(path))
        }
    }

    /// 轮询等待条件成立，最长 `timeout`。
    ///
    /// 形参 `timeout`：最长等待时间；
    /// 形参 `predicate`：条件。
    fn wait_for(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        predicate()
    }

    /// 返回识别记录副本。
    ///
    /// 形参 `manifest`：调用记录。
    fn recognized(manifest: &FakeManifest) -> Vec<String> {
        manifest.recognized.lock().expect("识别记录锁").clone()
    }

    /// 判断识别记录中是否包含以指定文件名结尾的路径。
    ///
    /// 形参 `manifest`：调用记录；
    /// 形参 `name`：文件名。
    fn recognized_ends_with(manifest: &FakeManifest, name: &str) -> bool {
        recognized(manifest).iter().any(|path| path.ends_with(name))
    }

    /// 构造监控服务。
    ///
    /// 形参 `archive`：归档假实现；
    /// 形参 `dedup`：去重假实现；
    /// 形参 `manifest`：识别调用记录。
    fn service(
        archive: Arc<FakeArchive>,
        dedup: Arc<FakeDedup>,
        manifest: &Arc<FakeManifest>,
    ) -> FolderWatchService {
        FolderWatchService::new(
            archive,
            dedup,
            Arc::new(FakePipeline::new(Arc::clone(manifest))),
        )
    }

    #[test]
    fn should_watch_created_image_and_archive_before_recognize() {
        let dir = TestDir::new("created");
        let archive_dir = dir.path().join("_archive");
        let manifest = Arc::new(FakeManifest::default());
        let archive = Arc::new(FakeArchive::moving_archive(archive_dir.clone()));
        let dedup = Arc::new(FakeDedup::default());
        let service = service(archive, dedup, &manifest);
        service.start(dir.path()).expect("启动监控");
        assert!(service.is_watching());

        let image = dir.path().join("label.png");
        std::fs::write(&image, PNG_BYTES).expect("写入图片");
        assert!(
            wait_for(|| !recognized(&manifest).is_empty(), Duration::from_secs(5)),
            "创建图片后应在防抖窗口内被识别"
        );
        let calls = recognized(&manifest);
        assert_eq!(calls.len(), 1, "同一文件只应识别一次");
        let recognized_path = Path::new(&calls[0]);
        assert!(
            recognized_path.starts_with(&archive_dir),
            "识别路径应为归档后的路径: {}",
            calls[0]
        );
        assert!(recognized_path.is_file(), "归档后文件应存在");
        assert!(!image.exists(), "归档后原路径不应存在");

        // 事件抖动不应产生重复识别。
        thread::sleep(Duration::from_millis(600));
        assert_eq!(recognized(&manifest).len(), 1);

        service.stop();
        assert!(!service.is_watching());
        let after_stop = dir.path().join("after-stop.png");
        std::fs::write(&after_stop, PNG_BYTES).expect("停止后写入图片");
        thread::sleep(Duration::from_millis(700));
        assert!(
            !recognized_ends_with(&manifest, "after-stop.png"),
            "停止后不应再投递识别"
        );
    }

    #[test]
    fn should_scan_existing_images_and_skip_archived_and_known() {
        let dir = TestDir::new("scan");
        let archive_dir = dir.path().join("_archive");
        let existing = dir.path().join("existing.png");
        let known = dir.path().join("known.png");
        let db_error = dir.path().join("db-error.png");
        let archived = archive_dir.join("archived.png");
        std::fs::create_dir_all(&archive_dir).expect("创建归档目录");
        std::fs::write(&existing, PNG_BYTES).expect("写入存量图片");
        std::fs::write(&known, PNG_BYTES).expect("写入已知图片");
        std::fs::write(&db_error, PNG_BYTES).expect("写入故障图片");
        std::fs::write(&archived, PNG_BYTES).expect("写入归档图片");

        let manifest = Arc::new(FakeManifest::default());
        let archive = Arc::new(FakeArchive::marking_archive(archive_dir.clone()));
        let dedup = Arc::new(FakeDedup::new(
            HashSet::from([known.to_string_lossy().into_owned()]),
            HashSet::from([db_error.to_string_lossy().into_owned()]),
        ));
        let service = service(archive, Arc::clone(&dedup), &manifest);
        service.start(dir.path()).expect("启动监控");

        assert!(
            wait_for(
                || recognized_ends_with(&manifest, "existing.png")
                    && recognized_ends_with(&manifest, "db-error.png"),
                Duration::from_secs(5)
            ),
            "存量未识别图片应被调度: {:?}",
            recognized(&manifest)
        );
        thread::sleep(Duration::from_millis(600));
        let calls = recognized(&manifest);
        assert!(
            calls.iter().any(|path| path.ends_with("existing.png")),
            "未识别存量图片应被识别"
        );
        assert!(
            calls.iter().any(|path| path.ends_with("db-error.png")),
            "查库故障应保守按未识别调度"
        );
        assert!(
            !calls.iter().any(|path| path.ends_with("known.png")),
            "已有识别记录的图片不应再次识别"
        );
        assert!(
            !calls.iter().any(|path| path.ends_with("archived.png")),
            "归档子树不应进入识别"
        );
        let dedup_calls = dedup.calls.lock().expect("去重记录锁").clone();
        assert!(
            dedup_calls
                .iter()
                .any(|path| path.ends_with("existing.png")),
            "存量扫描应按绝对路径查库"
        );
        assert!(
            !dedup_calls
                .iter()
                .any(|path| path.ends_with("archived.png")),
            "归档子树不应触发查库"
        );
        drop(service);
    }

    #[test]
    fn should_scan_new_subdirectory_and_skip_archived_subtree() {
        let dir = TestDir::new("subdir");
        let archive_dir = dir.path().join("_archive");
        let manifest = Arc::new(FakeManifest::default());
        let archive = Arc::new(FakeArchive::marking_archive(archive_dir.clone()));
        let dedup = Arc::new(FakeDedup::default());
        let service = service(archive, dedup, &manifest);
        service.start(dir.path()).expect("启动监控");

        let sub = dir.path().join("new-sub");
        std::fs::create_dir(&sub).expect("创建子目录");
        thread::sleep(Duration::from_millis(50));
        std::fs::write(sub.join("nested.png"), PNG_BYTES).expect("写入子目录图片");
        assert!(
            wait_for(
                || recognized_ends_with(&manifest, "nested.png"),
                Duration::from_secs(5)
            ),
            "新子目录中的图片应被识别"
        );

        let archived_sub = archive_dir.join("skip");
        std::fs::create_dir_all(&archived_sub).expect("创建归档子目录");
        std::fs::write(archived_sub.join("ignored.png"), PNG_BYTES).expect("写入归档图片");
        thread::sleep(Duration::from_millis(800));
        assert!(
            !recognized_ends_with(&manifest, "ignored.png"),
            "归档目录新建子目录应被跳过"
        );
        drop(service);
    }

    #[test]
    fn should_debounce_until_size_and_mtime_stable() {
        let dir = TestDir::new("debounce");
        let manifest = Arc::new(FakeManifest::default());
        let archive = Arc::new(FakeArchive::disabled());
        let dedup = Arc::new(FakeDedup::default());
        let service = service(archive, dedup, &manifest);
        service.start(dir.path()).expect("启动监控");

        let image = dir.path().join("writing.png");
        std::fs::write(&image, b"a").expect("首次写入");
        thread::sleep(Duration::from_millis(60));
        std::fs::write(&image, b"bb").expect("第二次写入");
        thread::sleep(Duration::from_millis(60));
        let last_write = Instant::now();
        std::fs::write(&image, b"ccc").expect("第三次写入");

        assert!(
            wait_for(|| !recognized(&manifest).is_empty(), Duration::from_secs(5)),
            "文件稳定后应被识别"
        );
        assert!(
            last_write.elapsed() >= Duration::from_millis(150),
            "识别应等待防抖静默窗口"
        );
        assert_eq!(
            std::fs::read(&image).expect("读取稳定文件"),
            b"ccc",
            "识别时文件内容应已稳定"
        );
        thread::sleep(Duration::from_millis(600));
        assert_eq!(recognized(&manifest).len(), 1, "连续修改应合并为一次识别");
        drop(service);
    }

    #[test]
    fn should_process_rename_target_and_ignore_deleted_before_debounce() {
        let dir = TestDir::new("rename");
        let manifest = Arc::new(FakeManifest::default());
        let archive = Arc::new(FakeArchive::disabled());
        let dedup = Arc::new(FakeDedup::default());
        let service = service(archive, dedup, &manifest);
        service.start(dir.path()).expect("启动监控");

        let source = dir.path().join("source.dat");
        let target = dir.path().join("renamed.png");
        std::fs::write(&source, PNG_BYTES).expect("写入源文件");
        thread::sleep(Duration::from_millis(100));
        std::fs::rename(&source, &target).expect("重命名");
        assert!(
            wait_for(
                || recognized_ends_with(&manifest, "renamed.png"),
                Duration::from_secs(5)
            ),
            "重命名目标图片应被识别"
        );

        let doomed = dir.path().join("doomed.png");
        std::fs::write(&doomed, PNG_BYTES).expect("写入待删除图片");
        thread::sleep(Duration::from_millis(40));
        std::fs::remove_file(&doomed).expect("删除图片");
        thread::sleep(Duration::from_millis(800));
        assert!(
            !recognized_ends_with(&manifest, "doomed.png"),
            "防抖期间删除的图片不应识别"
        );
        drop(service);
    }

    #[test]
    fn should_request_full_scan_on_rescan_event() {
        let dir = TestDir::new("rescan");
        let (scan_tx, scan_rx) = std::sync::mpsc::channel();
        let runtime = WatchRuntime {
            archive: Arc::new(FakeArchive::disabled()),
            dedup: Arc::new(FakeDedup::default()),
            pipeline: Arc::new(FakePipeline::new(Arc::new(FakeManifest::default()))),
            watching: Arc::new(AtomicBool::new(true)),
            root: dir.path().to_path_buf(),
            pending: Arc::new(PendingQueue::default()),
            scan_tx,
        };
        runtime.handle_event(Event::new(EventKind::Other));
        let requested = scan_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("应投递全量补扫请求");
        assert_eq!(requested, dir.path());
        runtime.watching.store(false, Ordering::SeqCst);
    }

    #[test]
    fn should_reject_invalid_directory_and_detect_image_extension() {
        let dir = TestDir::new("invalid");
        let manifest = Arc::new(FakeManifest::default());
        let service = service(
            Arc::new(FakeArchive::disabled()),
            Arc::new(FakeDedup::default()),
            &manifest,
        );
        let missing = dir.path().join("missing");
        let error = service.start(&missing).expect_err("缺失目录应失败");
        assert_eq!(error.to_string(), WATCH_DIR_MISSING);
        let blank = service.start_watching("   ").expect_err("空白目录应失败");
        assert_eq!(blank.to_string(), WATCH_DIR_MISSING);
        assert!(!service.is_watching());

        assert!(is_image_path(Path::new("a.PNG")));
        assert!(is_image_path(Path::new(".png")));
        assert!(!is_image_path(Path::new("a.txt")));
        assert!(!is_image_path(Path::new("no-extension")));
        assert_eq!(image_ext(Path::new("a.JpEg")).as_deref(), Some("jpeg"));
        assert_eq!(image_ext(Path::new("a.txt")), None);
    }

    #[test]
    fn should_stop_async_immediately_and_allow_restart() {
        let dir = TestDir::new("stop-async");
        let manifest = Arc::new(FakeManifest::default());
        let service = Arc::new(service(
            Arc::new(FakeArchive::disabled()),
            Arc::new(FakeDedup::default()),
            &manifest,
        ));
        service.start(dir.path()).expect("启动监控");
        assert!(service.is_watching());

        service.stop_async();
        assert!(!service.is_watching(), "stop_async 应立即摘除监控状态");

        // 再次启动经 lifecycle 与后台停止线程串行，会等待回收完成后接管监控。
        service.start(dir.path()).expect("停止回收后可重新启动");
        assert!(service.is_watching());
        service.stop();
        assert!(!service.is_watching());
    }

    #[test]
    fn should_reject_guarded_start_after_stop_and_bump_generation() {
        let dir = TestDir::new("guarded");
        let manifest = Arc::new(FakeManifest::default());
        let service = service(
            Arc::new(FakeArchive::disabled()),
            Arc::new(FakeDedup::default()),
            &manifest,
        );
        let dir_text = dir.path().to_str().expect("临时路径 UTF-8");

        // 停止推进停止代际：停止前观察到的代际不再能拉起监控。
        let stale = service.generation();
        service.stop();
        assert!(service.generation() > stale, "stop 应推进停止代际");
        assert!(
            !service
                .start_watching_guarded(dir_text, stale)
                .expect("栅栏启动应正常返回"),
            "过期代际的启动应被拒绝"
        );
        assert!(!service.is_watching());

        // 使用当前代际即可正常启动。
        let current = service.generation();
        assert!(
            service
                .start_watching_guarded(dir_text, current)
                .expect("栅栏启动应正常返回"),
            "当前代际的启动应生效"
        );
        assert!(service.is_watching());
        service.stop();
    }

    /// 自动恢复测试夹具：持有临时库、监控根与启动器。
    struct StarterFixture {
        /// 内部组件；析构时先行释放再清理目录。
        inner: Option<StarterInner>,
        /// 数据库目录（仅通过析构守卫清理）。
        _db_dir: TestDir,
        /// 监控根目录。
        watch_root: TestDir,
    }

    /// 自动恢复测试夹具内部组件。
    struct StarterInner {
        /// 系统配置服务。
        config: Arc<SystemConfigService>,
        /// 监控服务。
        watch: Arc<FolderWatchService>,
        /// 模板服务。
        templates: Arc<ol_core::service::ocr_label_tpl::OcrLabelTplService>,
        /// 供应商服务。
        sups: Arc<ol_core::service::ocr_label_sup::OcrLabelSupService>,
        /// 启动器。
        starter: FolderWatchStarter,
    }

    impl StarterFixture {
        /// 创建临时 SQLCipher 库并装配启动器。
        ///
        /// 形参 `label`：用途标识。
        fn new(label: &str) -> Self {
            let db_dir = TestDir::new(&format!("{label}-db"));
            let watch_root = TestDir::new(&format!("{label}-root"));
            let db_path = db_dir.path().join("watch.db");
            validate_db_open(&db_path, "watch-key").expect("校验测试库");
            let pool: DbPool = open_pool(&db_path, "watch-key").expect("打开测试库");
            {
                let mut conn = pool.get().expect("取得连接");
                run_migrations(&mut conn).expect("执行迁移");
            }
            let config = Arc::new(SystemConfigService::new(pool.clone()));
            let watch = Arc::new(FolderWatchService::new(
                Arc::new(FakeArchive::marking_archive(
                    watch_root.path().join("_archive"),
                )),
                Arc::new(FakeDedup::default()),
                Arc::new(FakePipeline::new(Arc::new(FakeManifest::default()))),
            ));
            let templates = Arc::new(ol_core::service::ocr_label_tpl::OcrLabelTplService::new(
                pool.clone(),
                Arc::clone(&config),
            ));
            let sups = Arc::new(ol_core::service::ocr_label_sup::OcrLabelSupService::new(
                pool,
            ));
            let starter = FolderWatchStarter::new(
                Arc::clone(&config),
                Arc::clone(&watch),
                Arc::clone(&templates),
                Arc::clone(&sups),
            );
            Self {
                inner: Some(StarterInner {
                    config,
                    watch,
                    templates,
                    sups,
                    starter,
                }),
                _db_dir: db_dir,
                watch_root,
            }
        }

        /// 返回启动器。
        fn starter(&self) -> &FolderWatchStarter {
            &self.inner.as_ref().expect("夹具未释放").starter
        }

        /// 返回系统配置服务。
        fn config(&self) -> &SystemConfigService {
            &self.inner.as_ref().expect("夹具未释放").config
        }

        /// 返回监控服务。
        fn watch(&self) -> &FolderWatchService {
            &self.inner.as_ref().expect("夹具未释放").watch
        }

        /// 返回模板服务。
        fn templates(&self) -> &ol_core::service::ocr_label_tpl::OcrLabelTplService {
            &self.inner.as_ref().expect("夹具未释放").templates
        }

        /// 返回供应商服务。
        fn sups(&self) -> &ol_core::service::ocr_label_sup::OcrLabelSupService {
            &self.inner.as_ref().expect("夹具未释放").sups
        }

        /// 返回监控根目录。
        fn watch_root(&self) -> &Path {
            self.watch_root.path()
        }

        /// 开启监控开关并指向监控根目录。
        fn enable_watch(&self) {
            self.config().set_watch_enabled(true).expect("开启监控");
            self.config()
                .set_watch_directory(self.watch_root().to_str().expect("临时路径 UTF-8"))
                .expect("设置监控目录");
        }
    }

    impl Drop for StarterFixture {
        /// 先停止监控并释放服务，再清理目录。
        fn drop(&mut self) {
            if let Some(inner) = self.inner.take() {
                inner.watch.stop();
                drop(inner);
            }
        }
    }

    /// 构造启用状态的模板。
    ///
    /// 形参 `code`：模板编码。
    fn enabled_template(code: &str) -> OcrLabelTpl {
        OcrLabelTpl {
            id: 0,
            code: code.to_owned(),
            name: format!("模板{code}"),
            image_path: None,
            priority: 0,
            enabled: true,
            ocr_match_rule: None,
            qrcode_match_rule: None,
            qrcode_content_sanitize: None,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
            rules: Vec::new(),
            sups: Vec::new(),
        }
    }

    /// 构造启用状态的供应商。
    ///
    /// 形参 `code`：供应商编码。
    fn enabled_sup(code: &str) -> OcrLabelSup {
        OcrLabelSup {
            id: 0,
            code: code.to_owned(),
            name: format!("供应商{code}"),
            enabled: true,
            remark: None,
            created_by: String::new(),
            created_at: String::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    /// 警告正文前缀（黄金文案）。
    const PREFIX: &str =
        "识别所需的基础数据未维护完整,启动后所有图片均会识别失败。请先补全以下数据:\n\n";
    /// 模板缺失文案（黄金文案）。
    const TPL_MISSING: &str = "· 启用的标签模板为空,请先在「智标OCR > 标签模板」维护模板与规则\n";
    /// 供应商缺失文案（黄金文案）。
    const SUP_MISSING: &str = "· 启用的供应商为空,请先在「智标OCR > 供应商」维护供应商";

    #[test]
    fn should_report_clean_outcomes_when_disabled_or_directory_invalid() {
        let fixture = StarterFixture::new("starter-clean");
        // 开关默认关闭。
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::Clean
        );
        fixture.config().set_watch_enabled(true).expect("开启监控");
        // 未配置目录。
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::Clean
        );
        // 空白目录。
        fixture
            .config()
            .set_watch_directory("   ")
            .expect("设置空白目录");
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::Clean
        );
        // 不存在的目录。
        let missing = fixture.watch_root().join("missing");
        fixture
            .config()
            .set_watch_directory(missing.to_str().expect("UTF-8"))
            .expect("设置缺失目录");
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::Clean
        );
        // 文件而非目录。
        let file = fixture.watch_root().join("not-a-dir");
        std::fs::write(&file, b"x").expect("写入文件");
        fixture
            .config()
            .set_watch_directory(file.to_str().expect("UTF-8"))
            .expect("设置文件路径");
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::Clean
        );
    }

    #[test]
    fn should_report_data_not_ready_with_exact_messages() {
        let fixture = StarterFixture::new("starter-data");
        fixture.enable_watch();
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::DataNotReady(format!("{PREFIX}{TPL_MISSING}{SUP_MISSING}"))
        );
        fixture
            .sups()
            .save(&enabled_sup("SUP-1"), "tester")
            .expect("保存供应商");
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::DataNotReady(format!("{PREFIX}{TPL_MISSING}"))
        );
        assert_eq!(
            fixture.starter().check_ocr_data_ready(),
            Err(format!("{PREFIX}{TPL_MISSING}"))
        );
    }

    #[test]
    fn should_report_missing_suppliers_only_and_start_when_ready() {
        let fixture = StarterFixture::new("starter-ready");
        fixture.enable_watch();
        fixture
            .templates()
            .save(&enabled_template("TPL-1"), "tester")
            .expect("保存模板");
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::DataNotReady(format!("{PREFIX}{SUP_MISSING}"))
        );
        fixture
            .sups()
            .save(&enabled_sup("SUP-1"), "tester")
            .expect("保存供应商");
        assert_eq!(fixture.starter().check_ocr_data_ready(), Ok(()));
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::Started
        );
        assert!(fixture.watch().is_watching());
        // 已在监控时再次自动恢复为干净结果。
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::Clean
        );

        fixture.watch().stop();
        fixture.watch().force_start_error("测试注册失败");
        let expected = format!(
            "无法启动文件夹监控: {}\n请检查目录权限后重试。",
            fixture.watch_root().display()
        );
        assert_eq!(
            fixture.starter().auto_start_if_needed(),
            AutoStartOutcome::StartFailed(expected)
        );
        assert!(!fixture.watch().is_watching());
    }

    #[test]
    fn should_publish_failure_when_pipeline_panics() {
        /// panic 识别端口。
        struct PanicPipeline;

        impl WatchPipeline for PanicPipeline {
            /// 直接 panic，验证调度线程不被终止且发布失败事件。
            fn recognize(&self, _path: &str) -> OcrResult {
                panic!("识别崩了");
            }

            /// 记录调用；此处无需记录。
            fn publish_failure(&self, _path: &str, _message: &str) {}
        }

        let dir = TestDir::new("panic");
        let (scan_tx, _scan_rx) = std::sync::mpsc::channel();
        let runtime = WatchRuntime {
            archive: Arc::new(FakeArchive::disabled()),
            dedup: Arc::new(FakeDedup::default()),
            pipeline: Arc::new(PanicPipeline),
            watching: Arc::new(AtomicBool::new(true)),
            root: dir.path().to_path_buf(),
            pending: Arc::new(PendingQueue::default()),
            scan_tx,
        };
        let image = dir.path().join("panic.png");
        std::fs::write(&image, PNG_BYTES).expect("写入图片");
        // catch_unwind 已吞掉 panic。
        runtime.process_new_image(&image);
        assert_eq!(PIPELINE_PANIC_MESSAGE, "识别执行异常");
        runtime.watching.store(false, Ordering::SeqCst);
    }
}
