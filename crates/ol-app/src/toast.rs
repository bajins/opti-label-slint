//! 通知队列：按类型与文案长度计算展示时长，支持悬停暂停与到期移除。
//!
//! 时间完全由调用方传入的 `Instant` 驱动，便于单元测试注入假时间；队列内部
//! 按插入顺序保存条目，`expire` 负责清理到期项并返回是否有条目被移除。

use std::time::{Duration, Instant};

/// 通知类型，对应 Slint 侧的 `kind` 下标。
// 生产路径当前仅构造 Error；Info/Success/Warning 由任务 13–20 的页面提示接入，接入完成后移除本临时 allow。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// 普通信息。
    Info,
    /// 成功提示。
    Success,
    /// 警告提示。
    Warning,
    /// 错误提示。
    Error,
}

impl ToastKind {
    /// 返回该类型通知的基线展示时长（毫秒）。
    pub fn baseline_ms(self) -> u64 {
        match self {
            ToastKind::Info => 3000,
            ToastKind::Success => 3000,
            ToastKind::Warning => 6000,
            ToastKind::Error => 8000,
        }
    }

    /// 返回传给 Slint 的类型下标（0..=3）。
    pub fn index(self) -> i32 {
        match self {
            ToastKind::Info => 0,
            ToastKind::Success => 1,
            ToastKind::Warning => 2,
            ToastKind::Error => 3,
        }
    }
}

/// 按通知类型与文案长度计算展示时长（毫秒）。
///
/// 长文案按每秒 8 个 UTF-16 码元（对齐 Java `String.length()`）加 1 秒基础阅读时间
/// 延长，再夹在类型基线时长与 15 秒上限之间。
///
/// 形参 `kind`：通知类型；
/// 形参 `message`：通知文案。
pub fn toast_duration_ms(kind: ToastKind, message: &str) -> u64 {
    let chars = message.encode_utf16().count();
    let reading = chars.div_ceil(8) as u64 * 1000 + 1000;
    reading.clamp(kind.baseline_ms(), 15000)
}

/// 通知条目快照，按插入顺序返回给界面。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastItem {
    /// 自增通知编号，从 1 开始。
    pub id: u64,
    /// 通知类型。
    pub kind: ToastKind,
    /// 通知文案。
    pub message: String,
}

/// 队列内部条目：在展示信息之外记录到期时刻与暂停时冻结的剩余时长。
struct Entry {
    /// 对外展示的通知信息。
    item: ToastItem,
    /// 未暂停时的到期时刻。
    expires_at: Instant,
    /// 暂停时冻结的剩余时长；`None` 表示未暂停。
    paused_remaining: Option<Duration>,
}

/// 通知队列：维护条目、到期时间与暂停状态。
pub struct ToastQueue {
    /// 下一条通知的编号。
    next_id: u64,
    /// 按插入顺序保存的通知条目。
    entries: Vec<Entry>,
}

impl Default for ToastQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl ToastQueue {
    /// 创建空队列，编号从 1 开始分配。
    pub fn new() -> Self {
        Self {
            next_id: 1,
            entries: Vec::new(),
        }
    }

    /// 推入一条通知并返回其编号。
    ///
    /// 形参 `now`：当前时刻；
    /// 形参 `kind`：通知类型；
    /// 形参 `message`：通知文案。
    pub fn push(&mut self, now: Instant, kind: ToastKind, message: impl Into<String>) -> u64 {
        let message = message.into();
        let duration = Duration::from_millis(toast_duration_ms(kind, &message));
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push(Entry {
            item: ToastItem { id, kind, message },
            // 极端情况下时刻溢出时退化为当前时刻，避免 panic。
            expires_at: now.checked_add(duration).unwrap_or(now),
            paused_remaining: None,
        });
        id
    }

    /// 手动关闭指定通知。
    ///
    /// 形参 `id`：通知编号。
    pub fn dismiss(&mut self, id: u64) {
        self.entries.retain(|entry| entry.item.id != id);
    }

    /// 暂停指定通知的倒计时；已暂停的条目再次暂停不改变剩余时长。
    ///
    /// 形参 `id`：通知编号；
    /// 形参 `now`：当前时刻。
    pub fn pause(&mut self, id: u64, now: Instant) {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.item.id == id) else {
            return;
        };
        if entry.paused_remaining.is_none() {
            entry.paused_remaining = Some(entry.expires_at.saturating_duration_since(now));
        }
    }

    /// 恢复指定通知的倒计时；未暂停或已移除的条目不受影响。
    ///
    /// 形参 `id`：通知编号；
    /// 形参 `now`：当前时刻。
    pub fn resume(&mut self, id: u64, now: Instant) {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.item.id == id) else {
            return;
        };
        if let Some(remaining) = entry.paused_remaining.take() {
            entry.expires_at = now.checked_add(remaining).unwrap_or(now);
        }
    }

    /// 移除所有已到期且未暂停的通知；返回是否有条目被移除。
    ///
    /// 形参 `now`：当前时刻。
    pub fn expire(&mut self, now: Instant) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|entry| entry.paused_remaining.is_some() || entry.expires_at > now);
        self.entries.len() != before
    }

    /// 返回按插入顺序排列的通知快照。
    pub fn items(&self) -> Vec<ToastItem> {
        self.entries
            .iter()
            .map(|entry| entry.item.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{ToastKind, ToastQueue, toast_duration_ms};

    #[test]
    fn should_compute_toast_duration_by_kind_and_message_length() {
        assert_eq!(toast_duration_ms(ToastKind::Info, "短"), 3000);
        assert_eq!(toast_duration_ms(ToastKind::Success, "ok"), 3000);
        assert_eq!(toast_duration_ms(ToastKind::Warning, "短"), 6000);
        assert_eq!(toast_duration_ms(ToastKind::Error, "短"), 8000);

        let ascii_40 = "a".repeat(40);
        assert_eq!(toast_duration_ms(ToastKind::Info, &ascii_40), 6000);
        assert_eq!(toast_duration_ms(ToastKind::Info, "12345678"), 3000);

        let ascii_200 = "b".repeat(200);
        assert_eq!(toast_duration_ms(ToastKind::Error, &ascii_200), 15000);

        let chinese_40 = "中".repeat(40);
        assert_eq!(toast_duration_ms(ToastKind::Info, &chinese_40), 6000);
    }

    #[test]
    fn should_pause_and_resume_toast_countdown() {
        let t0 = Instant::now();
        let mut queue = ToastQueue::new();
        let id = queue.push(t0, ToastKind::Info, "短");
        assert_eq!(id, 1);

        queue.pause(id, t0 + Duration::from_secs(1));
        assert!(!queue.expire(t0 + Duration::from_secs(5)));
        assert_eq!(queue.items().len(), 1);

        queue.resume(id, t0 + Duration::from_secs(5));
        assert!(!queue.expire(t0 + Duration::from_secs(6)));

        let after_deadline = t0 + Duration::from_secs(7) + Duration::from_millis(1);
        assert!(queue.expire(after_deadline));
        assert!(queue.items().is_empty());

        // 已移除的条目恢复操作不应使其复活。
        queue.resume(id, after_deadline);
        assert!(queue.items().is_empty());
    }

    #[test]
    fn should_dismiss_toast_by_id() {
        let now = Instant::now();
        let mut queue = ToastQueue::new();
        let first = queue.push(now, ToastKind::Info, "一");
        let second = queue.push(now, ToastKind::Warning, "二");
        assert_eq!(first, 1);
        assert_eq!(second, 2);

        queue.dismiss(first);
        let items = queue.items();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, second);
        assert_eq!(items[0].kind, ToastKind::Warning);
        assert_eq!(items[0].message, "二");
    }
}
