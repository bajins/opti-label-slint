//! 线程安全的对端注册表：注册/更新/注销、快照查询与过期清理。
//!
//! 源实现以 `ConcurrentHashMap` + `compute` 完成原子「检查-删除」；Rust 以 `Mutex`
//! 保护 `BTreeMap`（读取顺序按 clientId 稳定排序），过期清理在同一临界区内完成，
//! 等价于源「原子判定并移除后返回完整 PeerInfo」。时钟通过 [`NowMsFn`] 注入，测试
//! 无需真实等待 15 秒；`peer_timeout` 默认 15000ms，对齐源 `discovery.peerTimeout`。
//!
//! 注册语义对齐源：每次注册都把 `last_seen` 覆写为当前时间；首次注册返回
//! [`RegisterOutcome::Online`]（源 `register==true`），已存在返回
//! [`RegisterOutcome::Update`]（源 `register==false`）；空 clientId 被忽略（源仅拒绝
//! `null`，空串会被登记，Rust 按解码校验统一拒绝）。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::discovery::model::{DiscoveryEventType, PeerInfo};
use crate::discovery::{DEFAULT_PEER_TIMEOUT_MS, NowMsFn, system_now_ms};

/// 注册结果：区分首次上线、心跳更新与无效入参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterOutcome {
    /// 首次注册（对应源 `register` 返回 `true`，聚合层发布 ONLINE）。
    Online(PeerInfo),
    /// 已存在并刷新心跳（对应源 `register` 返回 `false`，聚合层发布 UPDATE）。
    Update(PeerInfo),
    /// clientId 为空，未登记。
    Ignored,
}

impl RegisterOutcome {
    /// 返回本次登记（或更新）的对端快照；被忽略时返回 `None`。
    pub fn peer(&self) -> Option<&PeerInfo> {
        match self {
            Self::Online(peer) | Self::Update(peer) => Some(peer),
            Self::Ignored => None,
        }
    }

    /// 返回对应的事件类型：首次 ONLINE、更新 UPDATE；被忽略时为 `None`。
    pub fn event_type(&self) -> Option<DiscoveryEventType> {
        match self {
            Self::Online(_) => Some(DiscoveryEventType::Online),
            Self::Update(_) => Some(DiscoveryEventType::Update),
            Self::Ignored => None,
        }
    }
}

/// 对端注册表：clientId → PeerInfo，所有操作线程安全。
pub struct PeerRegistry {
    /// 对端映射；互斥锁保护读写与过期清理的原子性。
    peers: Mutex<BTreeMap<String, PeerInfo>>,
    /// 当前时间提供器（epoch 毫秒）。
    now_ms: NowMsFn,
    /// 过期阈值（毫秒）。
    peer_timeout_ms: i64,
}

impl PeerRegistry {
    /// 使用系统时钟与默认超时（15000ms）创建注册表。
    pub fn new() -> Self {
        Self::with_clock(Arc::new(system_now_ms))
    }

    /// 使用指定时钟与默认超时创建注册表（测试注入假时钟）。
    ///
    /// 形参 `now_ms`：返回当前 epoch 毫秒的函数。
    pub fn with_clock(now_ms: NowMsFn) -> Self {
        Self::with_peer_timeout(now_ms, DEFAULT_PEER_TIMEOUT_MS)
    }

    /// 使用指定时钟与超时创建注册表。
    ///
    /// 形参 `now_ms`：返回当前 epoch 毫秒的函数；
    /// 形参 `peer_timeout_ms`：对端过期阈值（毫秒）。
    pub fn with_peer_timeout(now_ms: NowMsFn, peer_timeout_ms: i64) -> Self {
        Self {
            peers: Mutex::new(BTreeMap::new()),
            now_ms,
            peer_timeout_ms,
        }
    }

    /// 注册或刷新对端：覆写 `last_seen` 为当前时钟并返回增减结果。
    ///
    /// 形参 `peer`：对端信息；空 `client_id` 时忽略并返回
    /// [`RegisterOutcome::Ignored`]。
    pub fn register(&self, peer: PeerInfo) -> RegisterOutcome {
        if peer.client_id.trim().is_empty() {
            return RegisterOutcome::Ignored;
        }
        let mut stored = peer;
        stored.last_seen = (self.now_ms)();
        let mut peers = self.lock();
        if peers
            .insert(stored.client_id.clone(), stored.clone())
            .is_none()
        {
            RegisterOutcome::Online(stored)
        } else {
            RegisterOutcome::Update(stored)
        }
    }

    /// 注销对端并返回被移除的完整信息；不存在或空标识返回 `None`。
    ///
    /// 形参 `client_id`：客户端唯一标识。
    pub fn unregister(&self, client_id: &str) -> Option<PeerInfo> {
        if client_id.is_empty() {
            return None;
        }
        self.lock().remove(client_id)
    }

    /// 按 clientId 查询对端快照。
    ///
    /// 形参 `client_id`：客户端唯一标识。
    pub fn get(&self, client_id: &str) -> Option<PeerInfo> {
        if client_id.is_empty() {
            return None;
        }
        self.lock().get(client_id).cloned()
    }

    /// 返回按 clientId 排序的全部对端快照。
    pub fn get_all(&self) -> Vec<PeerInfo> {
        self.lock().values().cloned().collect()
    }

    /// 返回当前在线对端数量。
    pub fn size(&self) -> usize {
        self.lock().len()
    }

    /// 判断指定 clientId 是否已注册。
    ///
    /// 形参 `client_id`：客户端唯一标识。
    pub fn contains(&self, client_id: &str) -> bool {
        if client_id.is_empty() {
            return false;
        }
        self.lock().contains_key(client_id)
    }

    /// 使用注册表时钟清理超时对端（`now - last_seen > peer_timeout`）。
    ///
    /// 返回值：被清理的完整对端列表（供聚合层发布 OFFLINE）。
    pub fn evict_expired(&self) -> Vec<PeerInfo> {
        self.evict_expired_at((self.now_ms)())
    }

    /// 使用指定当前时间清理超时对端（确定性测试入口）。
    ///
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    pub fn evict_expired_at(&self, now_ms: i64) -> Vec<PeerInfo> {
        let mut peers = self.lock();
        let mut evicted = Vec::new();
        peers.retain(|client_id, peer| {
            let expired = peer.is_expired_at(now_ms, self.peer_timeout_ms);
            if expired {
                tracing::info!(
                    client_id = %client_id,
                    client_name = %peer.client_name,
                    idle_ms = now_ms.saturating_sub(peer.last_seen),
                    "对端客户端过期下线"
                );
                evicted.push(peer.clone());
            }
            !expired
        });
        evicted
    }

    /// 清空全部注册信息。
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// 当前过期阈值（毫秒）。
    pub fn peer_timeout_ms(&self) -> i64 {
        self.peer_timeout_ms
    }

    /// 获取内部映射锁；锁中毒时取回内部数据（清理逻辑不会 panic）。
    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, PeerInfo>> {
        self.peers.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for PeerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::{PeerRegistry, RegisterOutcome};
    use crate::discovery::model::{DiscoveryEventType, PeerInfo};

    /// 构造测试对端（clientId/名称/固定字段）。
    fn peer(client_id: &str, name: &str) -> PeerInfo {
        PeerInfo::new(
            client_id,
            name,
            "192.168.1.10",
            9000,
            vec!["HP-LaserJet".to_owned()],
            1000,
            Default::default(),
        )
    }

    /// 可变假时钟：返回原子毫秒值，测试可自由推进。
    fn fake_clock(start: i64) -> (Arc<AtomicI64>, Arc<dyn Fn() -> i64 + Send + Sync>) {
        let value = Arc::new(AtomicI64::new(start));
        let handle = Arc::clone(&value);
        let clock: Arc<dyn Fn() -> i64 + Send + Sync> =
            Arc::new(move || handle.load(Ordering::SeqCst));
        (value, clock)
    }

    /// 首次注册返回 Online，size 增至 1，get/contains 命中。
    #[test]
    fn should_return_online_and_store_peer_when_register_new() {
        let (_, clock) = fake_clock(1_000);
        let registry = PeerRegistry::with_clock(clock);
        let outcome = registry.register(peer("c1", "node-1"));
        match &outcome {
            RegisterOutcome::Online(stored) => {
                assert_eq!(stored.client_id, "c1");
                assert_eq!(stored.last_seen, 1_000, "注册应覆写 lastSeen 为当前时钟");
            }
            other => panic!("期望 Online，实际 {other:?}"),
        }
        assert_eq!(outcome.event_type(), Some(DiscoveryEventType::Online));
        assert_eq!(registry.size(), 1);
        assert_eq!(
            registry.get("c1").map(|p| p.client_name),
            Some("node-1".to_owned())
        );
        assert!(registry.contains("c1"));
    }

    /// 重复注册返回 Update，size 不变且 lastSeen 刷新为新时钟。
    #[test]
    fn should_return_update_and_refresh_when_register_existing() {
        let (clock_value, clock) = fake_clock(1_000);
        let registry = PeerRegistry::with_clock(clock);
        registry.register(peer("c1", "node-1"));
        clock_value.store(2_000, Ordering::SeqCst);
        let outcome = registry.register(peer("c1", "node-2"));
        match &outcome {
            RegisterOutcome::Update(stored) => {
                assert_eq!(stored.client_name, "node-2");
                assert_eq!(stored.last_seen, 2_000);
            }
            other => panic!("期望 Update，实际 {other:?}"),
        }
        assert_eq!(outcome.event_type(), Some(DiscoveryEventType::Update));
        assert_eq!(registry.size(), 1);
        assert_eq!(
            registry.get("c1").map(|p| p.client_name),
            Some("node-2".to_owned())
        );
    }

    /// 空 clientId 应忽略且不登记（Rust 统一按解码校验拒绝空标识）。
    #[test]
    fn should_ignore_blank_client_id() {
        let registry = PeerRegistry::new();
        assert_eq!(
            registry.register(peer("", "node")),
            RegisterOutcome::Ignored
        );
        assert_eq!(
            registry.register(peer("   ", "node")),
            RegisterOutcome::Ignored
        );
        assert_eq!(registry.size(), 0);
        assert_eq!(registry.get(""), None);
        assert!(!registry.contains(""));
        assert_eq!(registry.unregister(""), None);
    }

    /// getAll 返回快照：顺序稳定且修改返回值不影响内部状态。
    #[test]
    fn should_return_sorted_snapshot_when_get_all() {
        let registry = PeerRegistry::new();
        registry.register(peer("c2", "node-2"));
        registry.register(peer("c1", "node-1"));
        let mut snapshot = registry.get_all();
        assert_eq!(
            snapshot
                .iter()
                .map(|p| p.client_id.as_str())
                .collect::<Vec<_>>(),
            vec!["c1", "c2"]
        );
        snapshot.clear();
        assert_eq!(registry.size(), 2);
    }

    /// 空注册表 getAll 为空列表。
    #[test]
    fn should_return_empty_snapshot_when_registry_empty() {
        assert!(PeerRegistry::new().get_all().is_empty());
    }

    /// 注销已存在返回完整 PeerInfo 并移除；不存在返回 None。
    #[test]
    fn should_remove_and_return_peer_when_unregister() {
        let registry = PeerRegistry::new();
        registry.register(peer("c1", "node-1"));
        let removed = registry.unregister("c1").expect("应返回被移除的对端");
        assert_eq!(removed.client_id, "c1");
        assert_eq!(removed.client_name, "node-1");
        assert_eq!(registry.size(), 0);
        assert_eq!(registry.unregister("c1"), None);
        assert_eq!(registry.unregister("missing"), None);
    }

    /// 过期清理：严格大于阈值才移除，返回完整 PeerInfo；返回顺序按 clientId。
    #[test]
    fn should_evict_only_expired_peers() {
        let registry = PeerRegistry::with_peer_timeout(Arc::new(|| 0), 5_000);
        registry.register(peer("c1", "node-1"));
        registry.register(peer("c2", "node-2"));
        assert!(
            registry.evict_expired_at(5_000).is_empty(),
            "now - lastSeen == timeout 不清理（严格大于）"
        );
        let evicted = registry.evict_expired_at(5_001);
        assert_eq!(evicted.len(), 2);
        assert_eq!(evicted[0].client_id, "c1");
        assert_eq!(evicted[1].client_id, "c2");
        assert_eq!(registry.size(), 0);
    }

    /// 未来时间/阈值内不清理；负超时清理全部。
    #[test]
    fn should_not_evict_future_or_fresh_and_evict_all_when_negative_timeout() {
        let clock: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(|| 10_000);
        let registry = PeerRegistry::with_peer_timeout(clock, 5_000);
        registry.register(peer("c1", "node-1"));
        assert!(registry.evict_expired_at(10_000).is_empty());
        assert!(
            registry.evict_expired_at(2_000).is_empty(),
            "未来时间应保留"
        );

        let registry = PeerRegistry::with_peer_timeout(Arc::new(|| 10_000), -1);
        registry.register(peer("c1", "node-1"));
        registry.register(peer("c2", "node-2"));
        let evicted = registry.evict_expired_at(10_000);
        assert_eq!(evicted.len(), 2);
        assert_eq!(registry.size(), 0);
    }

    /// 过期清理使用注册表注入时钟：evict_expired 无参入口。
    #[test]
    fn should_use_injected_clock_when_evict_expired() {
        let (clock_value, clock) = fake_clock(1_000);
        let registry = PeerRegistry::with_peer_timeout(clock, 5_000);
        registry.register(peer("c1", "node-1"));
        assert!(registry.evict_expired().is_empty());
        clock_value.store(6_001, Ordering::SeqCst);
        let evicted = registry.evict_expired();
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].client_id, "c1");
    }

    /// clear 清空全部条目。
    #[test]
    fn should_clear_all_entries() {
        let registry = PeerRegistry::new();
        registry.register(peer("c1", "node-1"));
        registry.register(peer("c2", "node-2"));
        registry.clear();
        assert_eq!(registry.size(), 0);
        assert!(registry.get_all().is_empty());
        assert!(!registry.contains("c1"));
    }

    /// 并发注册不同 clientId 最终应全部登记。
    #[test]
    fn should_be_thread_safe_when_register_distinct_ids() {
        let registry = Arc::new(PeerRegistry::new());
        let thread_count = 100;
        let barrier = Arc::new(Barrier::new(thread_count));
        let mut handles = Vec::new();
        for index in 0..thread_count {
            let registry = Arc::clone(&registry);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                let client_id = format!("c{index}");
                assert!(matches!(
                    registry.register(peer(&client_id, "node")),
                    RegisterOutcome::Online(_)
                ));
            }));
        }
        for handle in handles {
            handle.join().expect("线程不应 panic");
        }
        assert_eq!(registry.size(), thread_count);
        for index in 0..thread_count {
            assert!(registry.contains(&format!("c{index}")));
        }
    }

    /// 并发注册相同 clientId 仅一次 Online，其余为 Update。
    #[test]
    fn should_have_single_online_when_concurrent_same_id() {
        let registry = Arc::new(PeerRegistry::new());
        let thread_count = 50;
        let barrier = Arc::new(Barrier::new(thread_count));
        let online = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..thread_count {
            let registry = Arc::clone(&registry);
            let barrier = Arc::clone(&barrier);
            let online = Arc::clone(&online);
            handles.push(thread::spawn(move || {
                barrier.wait();
                if matches!(
                    registry.register(peer("same-id", "node")),
                    RegisterOutcome::Online(_)
                ) {
                    online.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for handle in handles {
            handle.join().expect("线程不应 panic");
        }
        assert_eq!(online.load(Ordering::SeqCst), 1);
        assert_eq!(registry.size(), 1);
    }

    /// 并发注册与过期清理不应 panic，最终快照与 size 一致。
    #[test]
    fn should_not_panic_when_concurrent_register_and_evict() {
        let registry = Arc::new(PeerRegistry::new());
        let thread_count = 20;
        let barrier = Arc::new(Barrier::new(thread_count * 2));
        let mut handles = Vec::new();
        for index in 0..thread_count {
            let registry_for_register = Arc::clone(&registry);
            let barrier_for_register = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier_for_register.wait();
                registry_for_register.register(peer(&format!("c{index}"), "node"));
            }));
            let registry_for_evict = Arc::clone(&registry);
            let barrier_for_evict = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier_for_evict.wait();
                let _ = registry_for_evict.evict_expired_at(0);
            }));
        }
        for handle in handles {
            handle.join().expect("线程不应 panic");
        }
        assert_eq!(registry.size(), registry.get_all().len());
    }

    /// 已过期条目被清理后不应再次返回。
    #[test]
    fn should_not_return_evicted_peers_again() {
        let registry = PeerRegistry::with_peer_timeout(Arc::new(|| 10_000), 1_000);
        registry.register(peer("c1", "node-1"));
        let first = registry.evict_expired_at(20_000);
        assert_eq!(first.len(), 1);
        assert!(registry.evict_expired_at(20_000).is_empty());
    }
}
