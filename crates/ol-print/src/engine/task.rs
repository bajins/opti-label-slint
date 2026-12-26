//! 打印任务管理器：内存任务表、状态事件广播与容量/过期治理。
//!
//! 核心逻辑对齐源 `PrintTaskManager`：
//! - 提交任务生成 32 位小写十六进制 taskId，初始状态 `PENDING`、`createTime=now`、
//!   `finishTime=0`、`resultMsg=None`；
//! - 任务表最多保留 [`MAX_TASKS`] 条，超限时先惰性清理过期条目，再淘汰最早写入的条目；
//! - 条目自写入（`submit`）起 [`TASK_TTL_MS`]（2 小时）后过期，`update` 不延长过期；
//! - `update` 原地更新状态、结果消息与完成时间，并向 [`PrintTaskManager::subscribe`]
//!   的订阅者广播最新 [`PrintTaskResult`] 快照（对应源 `PrintTaskStatusEvent` 发布）。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::broadcast;

use crate::engine::task_types::{PrintTaskResult, PrintTaskStatus};

/// 任务表最大容量（对齐源 Caffeine `maximumSize(10000)`）。
pub const MAX_TASKS: usize = 10_000;

/// 任务过期时长：自写入起 2 小时（毫秒，对齐源 Caffeine `expireAfterWrite(2, HOURS)`）。
pub const TASK_TTL_MS: i64 = 7_200_000;

/// 状态事件广播通道容量：订阅者积压超过该条数时由 tokio 标记 `Lagged`。
const EVENT_CHANNEL_CAPACITY: usize = 128;

/// 当前时间提供器类型（epoch 毫秒）；生产使用系统时钟，测试可注入假时钟。
type NowMsFn = Arc<dyn Fn() -> i64 + Send + Sync>;

/// 任务表内部状态：哈希表 + 按写入顺序排列的 taskId 队列。
struct TaskState {
    /// taskId 到任务结果快照的映射。
    tasks: HashMap<String, PrintTaskResult>,
    /// 按 `submit` 写入顺序排列的 taskId；过期清理与容量淘汰从队首进行。
    order: VecDeque<String>,
}

/// 打印任务管理器：内部互斥保护，可 `Arc` 共享给多个打印/接口任务。
pub struct PrintTaskManager {
    /// 当前时间提供器（epoch 毫秒）。
    now_ms: NowMsFn,
    /// 任务表与写入顺序。
    state: Mutex<TaskState>,
    /// 状态变更事件广播发送端。
    events: broadcast::Sender<PrintTaskResult>,
}

impl PrintTaskManager {
    /// 创建使用系统时钟的打印任务管理器。
    pub fn new() -> Self {
        Self::with_clock(Arc::new(system_now_ms))
    }

    /// 使用自定义时钟创建打印任务管理器，测试可注入假时钟。
    ///
    /// 形参 `now_ms`：返回当前 epoch 毫秒的函数。
    pub fn with_clock(now_ms: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            now_ms,
            state: Mutex::new(TaskState {
                tasks: HashMap::new(),
                order: VecDeque::new(),
            }),
            events,
        }
    }

    /// 提交新任务并返回 32 位小写十六进制 taskId。
    ///
    /// 新任务初始为 `PENDING`、`createTime=now`、`finishTime=0`、`resultMsg=None`；
    /// 插入前先清理过期条目，容量已满时淘汰最早写入的条目。
    pub fn submit(&self) -> String {
        let now = (self.now_ms)();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        purge_expired(&mut state, now);
        if state.tasks.len() >= MAX_TASKS {
            // 队列按写入顺序排列，队首即最早写入的条目。
            if let Some(oldest) = state.order.pop_front() {
                state.tasks.remove(&oldest);
            }
        }
        // 极低概率生成重复 ID 时重试，保证每个 taskId 在任务表内唯一。
        let task_id = loop {
            let candidate = generate_task_id();
            if !state.tasks.contains_key(&candidate) {
                break candidate;
            }
        };
        let result = PrintTaskResult {
            task_id: Some(task_id.clone()),
            status: PrintTaskStatus::Pending,
            result_msg: None,
            create_time: now,
            finish_time: 0,
        };
        state.order.push_back(task_id.clone());
        state.tasks.insert(task_id.clone(), result);
        task_id
    }

    /// 原地更新任务状态、结果消息与完成时间，并广播最新任务快照。
    ///
    /// taskId 为空、任务不存在或已过期时静默忽略；过期时间不因 `update` 延长。
    /// 形参 `task_id`：任务 ID；
    /// 形参 `status`：目标状态；
    /// 形参 `result_msg`：结果消息，`None` 表示无结果消息。
    pub fn update(&self, task_id: &str, status: PrintTaskStatus, result_msg: Option<&str>) {
        if task_id.is_empty() {
            return;
        }
        let now = (self.now_ms)();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let snapshot = {
            let Some(result) = state.tasks.get_mut(task_id) else {
                return;
            };
            if is_expired(result, now) {
                None
            } else {
                result.status = status;
                result.result_msg = result_msg.map(str::to_owned);
                result.finish_time = now;
                Some(result.clone())
            }
        };
        let Some(snapshot) = snapshot else {
            // 过期任务按不存在处理，惰性移除后忽略本次更新。
            state.tasks.remove(task_id);
            return;
        };
        // 广播更新后的最新快照；无订阅者时 send 返回错误，按源事件总线语义忽略。
        let _ = self.events.send(snapshot);
    }

    /// 查询任务结果快照。
    ///
    /// 返回最新状态副本；taskId 为空、任务不存在或已过期时返回 `None`，
    /// 过期条目在查询时惰性移除。形参 `task_id`：任务 ID。
    pub fn query(&self, task_id: &str) -> Option<PrintTaskResult> {
        if task_id.is_empty() {
            return None;
        }
        let now = (self.now_ms)();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let result = state.tasks.get(task_id)?.clone();
        if is_expired(&result, now) {
            state.tasks.remove(task_id);
            return None;
        }
        Some(result)
    }

    /// 订阅任务状态变更事件。
    ///
    /// 每次 `update` 成功都会向当前所有订阅者广播最新 [`PrintTaskResult`] 快照；
    /// 订阅者消费过慢导致积压超过通道容量时会收到 `Lagged` 错误。
    pub fn subscribe(&self) -> broadcast::Receiver<PrintTaskResult> {
        self.events.subscribe()
    }
}

impl Default for PrintTaskManager {
    fn default() -> Self {
        Self::new()
    }
}

/// 判断任务在 `now` 时刻是否已过期：自写入起满 [`TASK_TTL_MS`] 即过期。
///
/// 形参 `result`：待判断的任务结果快照（读取 `create_time` 作为写入时间）；
/// 形参 `now`：当前 epoch 毫秒。
fn is_expired(result: &PrintTaskResult, now: i64) -> bool {
    now.saturating_sub(result.create_time) >= TASK_TTL_MS
}

/// 清理队首连续过期（或已被惰性移除）的条目。
///
/// 形参 `state`：任务表内部状态；
/// 形参 `now`：当前 epoch 毫秒。
fn purge_expired(state: &mut TaskState, now: i64) {
    while let Some(front) = state.order.front() {
        let remove = match state.tasks.get(front) {
            Some(result) => is_expired(result, now),
            // query 已移除过期条目时，队列中残留的 taskId 直接丢弃。
            None => true,
        };
        if !remove {
            break;
        }
        if let Some(key) = state.order.pop_front() {
            state.tasks.remove(&key);
        }
    }
}

/// 生成 32 位小写十六进制 taskId（16 随机字节，对齐源 UUID 去横线后的形态）。
fn generate_task_id() -> String {
    const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
    let bytes = rand::random::<[u8; 16]>();
    let mut id = String::with_capacity(32);
    for byte in bytes {
        id.push(HEX_DIGITS[usize::from(byte >> 4)] as char);
        id.push(HEX_DIGITS[usize::from(byte & 0x0f)] as char);
    }
    id
}

/// 返回系统当前 epoch 毫秒时间。
fn system_now_ms() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, Ordering};

    use tokio::sync::broadcast::error::TryRecvError;

    use super::{MAX_TASKS, PrintTaskManager, TASK_TTL_MS, system_now_ms};
    use crate::engine::task_types::{PrintTaskResult, PrintTaskStatus};

    /// 构造带假时钟的任务管理器：返回管理器与可外部推进的毫秒时钟。
    fn manager_with_fake_clock(start_ms: i64) -> (PrintTaskManager, Arc<AtomicI64>) {
        let clock = Arc::new(AtomicI64::new(start_ms));
        let clock_handle = Arc::clone(&clock);
        let manager =
            PrintTaskManager::with_clock(Arc::new(move || clock_handle.load(Ordering::SeqCst)));
        (manager, clock)
    }

    #[test]
    fn should_submit_update_query_and_emit_event() {
        let start = 1_700_000_000_000_i64;
        let (manager, clock) = manager_with_fake_clock(start);
        let mut events = manager.subscribe();
        let mut second_events = manager.subscribe();

        let task_id = manager.submit();
        let created = manager.query(&task_id).expect("新提交任务应可查询");
        assert_eq!(
            created,
            PrintTaskResult {
                task_id: Some(task_id.clone()),
                status: PrintTaskStatus::Pending,
                result_msg: None,
                create_time: start,
                finish_time: 0,
            }
        );
        // submit 本身不广播，只有 update 产生状态事件。
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));

        clock.store(start + 1_500, Ordering::SeqCst);
        manager.update(&task_id, PrintTaskStatus::Running, None);
        let running = manager.query(&task_id).expect("任务仍应存在");
        assert_eq!(running.status, PrintTaskStatus::Running);
        assert_eq!(running.result_msg, None);
        assert_eq!(running.create_time, start);
        assert_eq!(running.finish_time, start + 1_500);
        let running_event = events.try_recv().expect("update 应广播状态事件");
        assert_eq!(running_event, running);
        assert_eq!(
            second_events.try_recv().expect("每个订阅者都应收到事件"),
            running
        );

        clock.store(start + 2_000, Ordering::SeqCst);
        manager.update(&task_id, PrintTaskStatus::Success, Some("打印成功"));
        let finished = manager.query(&task_id).expect("任务仍应存在");
        assert_eq!(finished.status, PrintTaskStatus::Success);
        assert_eq!(finished.result_msg.as_deref(), Some("打印成功"));
        assert_eq!(finished.finish_time, start + 2_000);
        let finished_event = events.try_recv().expect("终态更新应广播事件");
        assert_eq!(finished_event, finished);
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
        // 先前查询拿到的快照不应被后续 update 原地改写。
        assert_eq!(created.status, PrintTaskStatus::Pending);
        assert_eq!(created.finish_time, 0);
    }

    #[test]
    fn should_ignore_unknown_or_blank_task() {
        let (manager, _clock) = manager_with_fake_clock(10_000);
        let mut events = manager.subscribe();
        let existing = manager.submit();

        manager.update("", PrintTaskStatus::Success, Some("不应生效"));
        manager.update("not-exists", PrintTaskStatus::Fail, Some("不应生效"));
        assert!(manager.query("").is_none());
        assert!(manager.query("not-exists").is_none());
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(
            manager.query(&existing).expect("既有任务不受影响").status,
            PrintTaskStatus::Pending
        );
    }

    #[test]
    fn should_evict_oldest_and_expire_after_two_hours() {
        // 过期按写入（submit）时间起算 2 小时，update 不延长过期。
        let start = 5_000_000_i64;
        let (manager, clock) = manager_with_fake_clock(start);
        let task_id = manager.submit();
        clock.store(start + 3_600_000, Ordering::SeqCst);
        manager.update(&task_id, PrintTaskStatus::Running, None);
        clock.store(start + TASK_TTL_MS - 1, Ordering::SeqCst);
        assert_eq!(
            manager.query(&task_id).expect("TTL 前 1ms 仍有效").status,
            PrintTaskStatus::Running
        );
        clock.store(start + TASK_TTL_MS, Ordering::SeqCst);
        assert!(manager.query(&task_id).is_none(), "写入满 2 小时即过期");
        let mut events = manager.subscribe();
        manager.update(&task_id, PrintTaskStatus::Success, Some("过期后忽略"));
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));

        // 写入顺序决定淘汰：超过 1 万条时先清过期，再淘汰最早写入的条目。
        let (capacity_manager, _clock) = manager_with_fake_clock(start);
        let first = capacity_manager.submit();
        let mut last = String::new();
        for _ in 1..MAX_TASKS {
            last = capacity_manager.submit();
        }
        assert!(
            capacity_manager.query(&first).is_some(),
            "容量恰好满时最早条目仍在"
        );
        let extra = capacity_manager.submit();
        assert!(
            capacity_manager.query(&first).is_none(),
            "超容量应淘汰最早写入的条目"
        );
        assert!(capacity_manager.query(&last).is_some());
        assert!(capacity_manager.query(&extra).is_some());

        // 过期条目在提交前清理，fresh 提交后旧条目不可再查询。
        let (expire_manager, expire_clock) = manager_with_fake_clock(start);
        let old = expire_manager.submit();
        expire_clock.store(start + TASK_TTL_MS, Ordering::SeqCst);
        let fresh = expire_manager.submit();
        assert!(expire_manager.query(&old).is_none());
        assert!(expire_manager.query(&fresh).is_some());
    }

    #[test]
    fn should_format_task_id_as_32_lowercase_hex() {
        let (manager, _clock) = manager_with_fake_clock(1);
        let mut ids = HashSet::new();
        for _ in 0..128 {
            let id = manager.submit();
            assert_eq!(id.len(), 32, "taskId 长度应为 32: {id}");
            assert!(
                id.bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                "taskId 应为小写十六进制: {id}"
            );
            assert!(ids.insert(id), "taskId 不应重复");
        }
    }

    #[test]
    fn should_use_system_clock_by_default() {
        let before = system_now_ms();
        let manager = PrintTaskManager::new();
        let task_id = manager.submit();
        let after = system_now_ms();
        let created = manager.query(&task_id).expect("默认管理器应可查询任务");
        assert!(created.create_time >= before && created.create_time <= after);
        assert_eq!(created.finish_time, 0);
    }
}
