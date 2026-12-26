//! 后台任务执行器：把阻塞型 I/O 与认证/初始化任务投递到 tokio 阻塞线程池，
//! 由界面线程的轮询统一回收结果，并用会话代际隔离跨会话残留结果。
//!
//! 结果以类型擦除的 `Box<dyn Any + Send>` 回传，由处理器按原始 `T` 还原为
//! `Result<T, AppError>`；任务 panic 或运行时取消统一映射为内部错误，避免界面线程崩溃。

use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ol_core::error::AppError;
use tokio::runtime::{Handle, Runtime};

use crate::pages::PAGE_LOGIN;

/// 后台任务 panic 或被运行时取消时返回给界面层的统一错误文案。
const TASK_FAILURE_MESSAGE: &str = "后台任务执行失败";

/// 已完成待回收的后台任务结果。
pub struct TaskResult {
    /// 提交任务时分配的请求编号。
    pub request_id: u64,
    /// 提交任务时的会话代际。
    pub session_generation: u64,
    /// 类型擦除后的 `Result<T, AppError>`。
    pub outcome: Box<dyn Any + Send + 'static>,
}

/// 任务结果处理器：在界面线程消费后台任务的类型擦除结果。
pub type TaskHandler = Box<dyn FnOnce(Box<dyn Any + Send>)>;

/// 后台任务执行器：持有 tokio 运行时与完成队列，可跨线程共享。
pub struct TaskRunner {
    /// 运行时共享句柄：运行时停机后句柄仍可投递（任务不会执行），避免各处调用点改签名。
    handle: Handle,
    /// tokio 运行时本体；停机时取出并以 [`Runtime::shutdown_timeout`] 消费。
    runtime: Mutex<Option<Runtime>>,
    /// 请求编号计数器，从 0 起自增，首个分配值为 1。
    next_request_id: AtomicU64,
    /// 已完成任务的结果队列：工作线程写入，界面线程 `drain_completed` 取出。
    completed: Arc<Mutex<VecDeque<TaskResult>>>,
}

impl TaskRunner {
    /// 创建使用运行时默认工作线程数的后台任务执行器。
    pub fn new() -> Result<Self, AppError> {
        Self::new_with_threads(0)
    }

    /// 创建指定异步工作线程数的后台任务执行器。
    ///
    /// 形参 `worker_threads`：异步工作线程数；为 `0` 时使用运行时默认值。
    pub fn new_with_threads(worker_threads: usize) -> Result<Self, AppError> {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        // 事件桥、HTTP 服务与端口连接需要 I/O 驱动与定时器，二者一起启用。
        builder.enable_time().enable_io();
        if worker_threads > 0 {
            builder.worker_threads(worker_threads);
        }
        let runtime = builder
            .build()
            .map_err(|error| AppError::internal(format!("创建后台任务运行时失败：{error}")))?;
        let handle = runtime.handle().clone();
        Ok(Self {
            handle,
            runtime: Mutex::new(Some(runtime)),
            next_request_id: AtomicU64::new(0),
            completed: Arc::new(Mutex::new(VecDeque::new())),
        })
    }

    /// 分配全局唯一的请求编号，首个值为 1。
    pub fn allocate_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 在阻塞线程池执行任务，等待结束后把结果写入完成队列。
    ///
    /// 形参 `request_id`：请求编号，原样随结果回传；
    /// 形参 `session_generation`：提交时的会话代际，供界面线程过滤旧会话结果；
    /// 形参 `job`：在阻塞线程池执行的闭包，返回 `Result<T, AppError>`。
    ///
    /// 任务 panic 或被取消时按泛型 `T` 产出内部错误 `后台任务执行失败`。
    pub fn spawn_blocking<T, F>(&self, request_id: u64, session_generation: u64, job: F)
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, AppError> + Send + 'static,
    {
        let completed = Arc::clone(&self.completed);
        let runtime = self.handle.clone();
        let handle = runtime.spawn_blocking(job);
        runtime.spawn(async move {
            // JoinError 覆盖任务 panic 与运行时取消，统一折算为内部错误。
            let result: Result<T, AppError> = match handle.await {
                Ok(result) => result,
                Err(_) => Err(AppError::internal(TASK_FAILURE_MESSAGE)),
            };
            // 完成队列锁中毒说明先前写入线程异常退出；丢弃本条结果即可，界面轮询仍可继续。
            if let Ok(mut queue) = completed.lock() {
                queue.push_back(TaskResult {
                    request_id,
                    session_generation,
                    outcome: Box::new(result),
                });
            }
        });
    }

    /// 返回运行时的共享句柄，供需要直接启动异步任务的调用方（HTTP 服务、事件桥）使用。
    pub fn runtime_handle(&self) -> Handle {
        self.handle.clone()
    }

    /// 关闭后台运行时：停止接收新任务，等待阻塞任务结束（最多 `timeout`）后丢弃运行时。
    ///
    /// 形参 `timeout`：等待阻塞任务完成的最长时间；超时任务被泄漏并随进程退出终止。
    ///
    /// 可重复调用，运行时已关闭时为空操作。只能在非 tokio 运行时线程（界面线程或退出
    /// 路径）调用：内部消费运行时并阻塞等待，从运行时任务内调用会 panic。
    pub fn shutdown_timeout(&self, timeout: Duration) {
        // 先取出运行时再停机：不持有互斥锁执行阻塞等待，避免并发投递被长时间挡住。
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(runtime) = runtime {
            runtime.shutdown_timeout(timeout);
        }
    }

    /// 在共享运行时上后台执行一个不回收结果的异步任务。
    ///
    /// 形参 `future`：待执行的异步任务；任务 panic 或运行时关闭时由 tokio 自行记录，
    /// 不进入界面完成队列。
    pub fn spawn_detached<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        // 显式丢弃句柄即分离任务：结果只经注入通道回传，不进入界面完成队列。
        drop(self.handle.spawn(future));
    }

    /// 取出全部已完成的任务结果；锁中毒时返回空列表。
    pub fn drain_completed(&self) -> Vec<TaskResult> {
        let Ok(mut queue) = self.completed.lock() else {
            return Vec::new();
        };
        queue.drain(..).collect()
    }
}

/// 把类型擦除结果还原为 `Result<T, AppError>`；类型不匹配时回落为内部错误。
///
/// 形参 `outcome`：后台任务产出的类型擦除结果。
pub fn decode_task_outcome<T: 'static>(outcome: Box<dyn Any + Send>) -> Result<T, AppError> {
    match outcome.downcast::<Result<T, AppError>>() {
        Ok(result) => *result,
        Err(_) => Err(AppError::internal(TASK_FAILURE_MESSAGE)),
    }
}

/// 解码后台任务结果并始终调用 `on_done`；类型不匹配时以内部错误回落。
///
/// 形参 `outcome`：后台任务产出的类型擦除结果；
/// 形参 `on_done`：结果回调。
pub fn deliver_task_outcome<T: 'static>(
    outcome: Box<dyn Any + Send>,
    on_done: impl FnOnce(Result<T, AppError>),
) {
    on_done(decode_task_outcome::<T>(outcome));
}

/// 待回收任务处理器表，按会话代际隔离。
pub struct PendingTasks {
    /// 当前会话代际；与结果代际不一致的处理器不会被取出执行。
    session_generation: u64,
    /// 请求编号到结果处理器的映射。
    handlers: HashMap<u64, TaskHandler>,
}

impl PendingTasks {
    /// 创建指定初始代际的处理器表。
    ///
    /// 形参 `session_generation`：初始会话代际。
    pub fn new(session_generation: u64) -> Self {
        Self {
            session_generation,
            handlers: HashMap::new(),
        }
    }

    /// 注册任务处理器；注册代际与当前不一致时忽略并丢弃处理器。
    ///
    /// 形参 `request_id`：请求编号；
    /// 形参 `session_generation`：任务提交时的会话代际；
    /// 形参 `handler`：结果处理器。
    pub fn register(&mut self, request_id: u64, session_generation: u64, handler: TaskHandler) {
        if session_generation != self.session_generation {
            return;
        }
        self.handlers.insert(request_id, handler);
    }

    /// 取出任务结果对应的处理器。
    ///
    /// 形参 `result`：已完成的任务结果。
    ///
    /// 结果代际与当前不一致或请求编号未知时返回 `None`；表中对应的处理器（若有）
    /// 会被移除并丢弃，不再执行。
    pub fn take_handler(&mut self, result: &TaskResult) -> Option<TaskHandler> {
        let handler = self.handlers.remove(&result.request_id)?;
        if result.session_generation != self.session_generation {
            return None;
        }
        Some(handler)
    }

    /// 清空全部处理器并切换到新代际。
    ///
    /// 形参 `new_generation`：新的会话代际。
    pub fn reset(&mut self, new_generation: u64) {
        self.handlers.clear();
        self.session_generation = new_generation;
    }
}

/// 会话代际号：共享句柄共同观察同一原子计数，初始为 0。
#[derive(Clone)]
pub struct SessionEpoch(Arc<AtomicU64>);

impl Default for SessionEpoch {
    /// 创建初始为 0 的会话代际号。
    fn default() -> Self {
        Self::new()
    }
}

impl SessionEpoch {
    /// 创建初始为 0 的会话代际号。
    pub fn new() -> Self {
        Self(Arc::new(AtomicU64::new(0)))
    }

    /// 返回当前会话代际。
    pub fn current(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    /// 推进会话代际并返回新值。
    pub fn bump(&self) -> u64 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// 判断登录结果是否仍属于当前登录页上的最新请求。
///
/// 形参 `page`：当前页面编号；
/// 形参 `request_token`：发起请求时记录的令牌；
/// 形参 `current_token`：当前登录请求令牌。
pub fn is_current_login_request(page: i32, request_token: u64, current_token: u64) -> bool {
    page == PAGE_LOGIN && request_token == current_token
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use ol_core::error::AppError;

    use super::{
        PendingTasks, SessionEpoch, TaskHandler, TaskResult, TaskRunner, decode_task_outcome,
        deliver_task_outcome, is_current_login_request,
    };
    use crate::pages::{PAGE_LICENSE, PAGE_LOGIN};

    /// 反复轮询直至取得一条任务结果；超过 2 秒返回 `None`。
    fn wait_for_result(runner: &TaskRunner) -> Option<TaskResult> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(result) = runner.drain_completed().into_iter().next() {
                return Some(result);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// 构造记录收到文本载荷的处理器及共享记录槽。
    fn recording_handler() -> (TaskHandler, Arc<Mutex<Option<String>>>) {
        let received = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&received);
        let handler: TaskHandler = Box::new(move |outcome: Box<dyn Any + Send>| {
            let text = outcome
                .downcast::<String>()
                .map(|boxed| *boxed)
                .unwrap_or_else(|_| "<非字符串>".to_owned());
            *slot.lock().unwrap() = Some(text);
        });
        (handler, received)
    }

    /// 构造带文本载荷的任务结果。
    fn task_result(request_id: u64, session_generation: u64, text: &str) -> TaskResult {
        TaskResult {
            request_id,
            session_generation,
            outcome: Box::new(text.to_owned()),
        }
    }

    #[test]
    fn should_run_job_off_ui_thread_and_collect_result() {
        let runner = TaskRunner::new_with_threads(1).unwrap();
        let caller_thread = thread::current().id();
        let job_thread = Arc::new(Mutex::new(None));
        let recorder = Arc::clone(&job_thread);
        let request_id = runner.allocate_request_id();
        runner.spawn_blocking(request_id, 7, move || {
            *recorder.lock().unwrap() = Some(thread::current().id());
            Ok(42_i32)
        });

        let result = wait_for_result(&runner).expect("任务应在 2 秒内完成");
        assert_eq!(result.request_id, request_id);
        assert_eq!(result.session_generation, 7);
        assert_ne!(job_thread.lock().unwrap().as_ref(), Some(&caller_thread));
        assert_eq!(decode_task_outcome::<i32>(result.outcome), Ok(42));
    }

    #[test]
    fn should_map_job_panic_to_internal_error_for_non_unit_t() {
        let runner = TaskRunner::new_with_threads(1).unwrap();
        let request_id = runner.allocate_request_id();
        runner.spawn_blocking(request_id, 0, || -> Result<i32, AppError> {
            panic!("boom");
        });

        let result = wait_for_result(&runner).expect("panic 任务也应产出结果");
        let mut calls = 0;
        let mut received: Option<Result<i32, AppError>> = None;
        deliver_task_outcome::<i32>(result.outcome, |outcome| {
            calls += 1;
            received = Some(outcome);
        });
        assert_eq!(calls, 1);
        match received {
            Some(Err(AppError::Internal(message))) => {
                assert!(message.contains("后台任务执行失败"), "实际：{message}");
            }
            other => panic!("应收到内部错误，实际：{other:?}"),
        }
    }

    #[test]
    fn should_fallback_decode_bad_outcome_to_internal_error() {
        let mut called = false;
        let mut received: Option<Result<i32, AppError>> = None;
        deliver_task_outcome::<i32>(Box::new("wrong".to_owned()), |outcome| {
            called = true;
            received = Some(outcome);
        });
        assert!(called, "downcast 失败也必须调用回调");
        assert!(
            matches!(&received, Some(Err(AppError::Internal(message))) if message.contains("后台任务执行失败")),
            "应回落为内部错误：{received:?}"
        );

        let direct = decode_task_outcome::<i32>(Box::new("wrong".to_owned()));
        assert!(
            matches!(&direct, Err(AppError::Internal(message)) if message.contains("后台任务执行失败")),
            "直接解码应回落为内部错误：{direct:?}"
        );
    }

    #[test]
    fn should_drop_stale_session_results_in_pending_tasks() {
        let mut pending = PendingTasks::new(1);
        let (stale_handler, stale_received) = recording_handler();
        pending.register(1, 1, stale_handler);
        pending.reset(2);

        // reset 前注册的处理器被清空，旧代际结果不得再触发它。
        assert!(pending.take_handler(&task_result(1, 1, "旧结果")).is_none());
        assert!(stale_received.lock().unwrap().is_none());

        let (current_handler, current_received) = recording_handler();
        pending.register(2, 2, current_handler);
        let handler = pending
            .take_handler(&task_result(2, 2, "新结果"))
            .expect("同代际处理器应可取回");
        handler(Box::new("新结果".to_owned()));
        assert_eq!(current_received.lock().unwrap().as_deref(), Some("新结果"));

        // 代际不匹配但 handler 仍在表内：返回 None 并移除该 handler。
        let (mismatch_handler, mismatch_received) = recording_handler();
        pending.register(3, 2, mismatch_handler);
        assert!(pending.take_handler(&task_result(3, 1, "错代际")).is_none());
        assert!(
            pending
                .take_handler(&task_result(3, 2, "已被移除"))
                .is_none()
        );
        assert!(mismatch_received.lock().unwrap().is_none());

        // 注册时代际已不一致的处理器应被忽略。
        let (ignored_handler, ignored_received) = recording_handler();
        pending.register(4, 1, ignored_handler);
        assert!(pending.take_handler(&task_result(4, 2, "忽略")).is_none());
        assert!(ignored_received.lock().unwrap().is_none());
    }

    #[test]
    fn should_ignore_result_without_handler() {
        let mut pending = PendingTasks::new(1);
        assert!(pending.take_handler(&task_result(99, 1, "未知")).is_none());
    }

    #[test]
    fn should_discard_stale_login_request() {
        assert!(is_current_login_request(PAGE_LOGIN, 2, 2));
        assert!(!is_current_login_request(PAGE_LOGIN, 1, 2));
        assert!(!is_current_login_request(PAGE_LICENSE, 2, 2));
    }

    #[test]
    fn should_run_detached_future_with_io_driver() {
        let runner = TaskRunner::new_with_threads(1).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        runner.spawn_detached(async move {
            // 绑定本地端口依赖 I/O 驱动：未启用 enable_io 时会直接 panic。
            let bound = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .map(|listener| listener.local_addr().map(|addr| addr.port()));
            let _ = sender.send(bound);
        });

        let bound = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("分离任务应在 2 秒内执行");
        let port = bound
            .expect("I/O 驱动应可用")
            .expect("应取得内核分配的本地端口");
        assert_ne!(port, 0);
    }

    #[test]
    fn should_spawn_via_runtime_handle() {
        let runner = TaskRunner::new_with_threads(1).unwrap();
        let handle = runner.runtime_handle();
        let (sender, receiver) = std::sync::mpsc::channel();
        handle.spawn(async move {
            let _ = sender.send(7_u8);
        });

        assert_eq!(receiver.recv_timeout(Duration::from_secs(2)), Ok(7));
    }

    #[test]
    fn should_shutdown_runtime_once_without_blocking() {
        let runner = TaskRunner::new_with_threads(1).unwrap();
        let started = Instant::now();
        // 首次取出运行时并停机；第二次发现运行时已取走，按无操作直接返回。
        runner.shutdown_timeout(Duration::from_secs(1));
        runner.shutdown_timeout(Duration::from_secs(1));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "运行时停机不应阻塞退出路径"
        );
    }

    #[test]
    fn should_bump_session_epoch() {
        let epoch = SessionEpoch::new();
        assert_eq!(epoch.current(), 0);
        assert_eq!(epoch.bump(), 1);
        let shared = epoch.clone();
        assert_eq!(shared.current(), 1);
        assert_eq!(shared.bump(), 2);
        assert_eq!(epoch.current(), 2);
    }
}
