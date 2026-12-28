//! 发现服务编排：聚合 UDP/mDNS/Gossip Provider、对端注册表、事件广播与过期清理。
//!
//! 核心逻辑逐分支对齐源 `DiscoveryServiceImpl`（Spring `SmartLifecycle`）：
//! * `start`：按 `discovery.enabled` 总开关与各子开关启动 Provider（顺序 UDP → mDNS →
//!   Gossip）；单个 Provider 启动失败仅记录日志并回滚自身资源，其余 Provider 继续；
//!   `activeProviders` 与源一致按「已启用的配置类型」列出（启动失败的启用类型同样出现）；
//! * 回调：`peer_discovered` 首次注册发布 `ONLINE`、重复注册发布 `UPDATE`；
//!   `peer_lost` 移除成功发布 `OFFLINE`；
//! * 过期清理：每 `evictInterval` 调用注册表 `evict_expired`（注入时钟），逐个发布
//!   `OFFLINE`；
//! * `shutdown`：先停 Provider（UDP/Gossip 释放端口、Gossip 发送 LEAVE、mDNS 注销并
//!   发送 goodbye），再取消过期清理任务，最后清空注册表；重复调用幂等；
//! * 生命周期：停止后再次 `start` 可重建 Provider 与注册表；事件发布器关闭后不恢复
//!   （源分发器同样不可重启），重启后不再分发事件；
//! * `status`：源 `DiscoveryStatusResult` 三字段（`enabled`/`peerCount`/`activeProviders`）。
//!
//! 设计意图：Provider 以 trait 对象隔离（异步心跳/关闭用装箱 Future 保持对象安全），
//! 测试注入假 Provider、假时钟与假本机 IP，无需真实网络；Provider 装配经可替换的
//! [`ProviderBuilder`] 完成，生产使用 [`default_provider_builder`]。事件经
//! `tokio::sync::broadcast`（容量 128）分发——源以单线程分发器串行调用监听器，广播
//! 通道在无订阅者时静默丢弃，二者对「停止后不再分发」的语义一致（关闭标志）。

use std::future::Future;
use std::net::{Ipv4Addr, UdpSocket as StdUdpSocket};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use network_interface::{Addr, NetworkInterface as NetworkInterfaceInfo, NetworkInterfaceConfig};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::{debug, error, info, warn};

use crate::discovery::gossip::GossipProvider;
use crate::discovery::mdns::MdnsProvider;
use crate::discovery::model::{
    DiscoveryEvent, DiscoveryEventType, DiscoveryStatusResult, PeerInfo,
};
use crate::discovery::registry::{PeerRegistry, RegisterOutcome};
use crate::discovery::udp::UdpMulticastProvider;
use crate::discovery::{
    DiscoveryCallback, DiscoveryError, DiscoveryProperties, NowMsFn, system_now_ms,
    validate_interval,
};

/// 发现事件广播容量：慢订阅者积压超过容量时丢弃最旧事件，与 OCR/打印事件通道一致。
pub const EVENT_CHANNEL_CAPACITY: usize = 128;
/// 过期清理任务停止等待上限（源等待 2 秒后强制中断）。
const EVICT_TASK_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// 装箱且可跨线程的 Future（对象安全的心跳/关闭签名）。
pub type BoxDiscoveryFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// 拥有所有权的装箱 Future（Provider 关闭）。
pub type BoxDiscoveryFutureStatic<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// 已启动的发现 Provider：统一心跳与关闭入口。
pub trait DiscoveryProvider: Send + Sync {
    /// 返回 Provider 类型标识（对齐源 `getProviderType`）。
    fn provider_type(&self) -> &'static str;

    /// 手动触发一次心跳广播（各 Provider 自行吞掉并记录发送错误）。
    fn trigger_heartbeat<'a>(&'a self) -> BoxDiscoveryFuture<'a, ()>;

    /// 停止 Provider 并释放网络资源（UDP/Gossip 端口、Gossip LEAVE、mDNS 注销）。
    fn shutdown(self: Box<Self>) -> BoxDiscoveryFutureStatic<()>;
}

impl DiscoveryProvider for UdpMulticastProvider {
    /// UDP 组播 Provider 类型标识。
    fn provider_type(&self) -> &'static str {
        UdpMulticastProvider::provider_type(self)
    }

    /// 触发一次组播心跳（发送失败仅记录日志）。
    fn trigger_heartbeat<'a>(&'a self) -> BoxDiscoveryFuture<'a, ()> {
        Box::pin(UdpMulticastProvider::trigger_heartbeat(self))
    }

    /// 停止组播任务并释放端口。
    fn shutdown(self: Box<Self>) -> BoxDiscoveryFutureStatic<()> {
        Box::pin(async move { UdpMulticastProvider::shutdown(*self).await })
    }
}

impl DiscoveryProvider for GossipProvider {
    /// Gossip Provider 类型标识。
    fn provider_type(&self) -> &'static str {
        GossipProvider::provider_type(self)
    }

    /// 触发一次 ALIVE 心跳广播。
    fn trigger_heartbeat<'a>(&'a self) -> BoxDiscoveryFuture<'a, ()> {
        Box::pin(GossipProvider::trigger_heartbeat(self))
    }

    /// 向成员发送 LEAVE 并停止任务。
    fn shutdown(self: Box<Self>) -> BoxDiscoveryFutureStatic<()> {
        Box::pin(async move { GossipProvider::shutdown(*self).await })
    }
}

impl DiscoveryProvider for MdnsProvider {
    /// mDNS Provider 类型标识。
    fn provider_type(&self) -> &'static str {
        MdnsProvider::provider_type(self)
    }

    /// 手动续约一次（刷新 TXT `lastSeen` 并重新公告）。
    fn trigger_heartbeat<'a>(&'a self) -> BoxDiscoveryFuture<'a, ()> {
        MdnsProvider::trigger_heartbeat(self);
        Box::pin(async {})
    }

    /// 停止事件线程并注销服务（发送 goodbye）。
    fn shutdown(self: Box<Self>) -> BoxDiscoveryFutureStatic<()> {
        let mut provider = self;
        MdnsProvider::shutdown(&mut provider);
        Box::pin(async {})
    }
}

/// 发现服务读取/动作接口（供 REST/WebSocket 与应用页面以 trait 对象复用）。
pub trait DiscoveryService: Send + Sync {
    /// 返回当前在线对端快照（按 clientId 稳定排序；未启动时为空）。
    fn get_peers(&self) -> Vec<PeerInfo>;

    /// 返回自身客户端信息；未启动时为 `None`（对齐源 `getSelfInfo` 可返回 null）。
    fn get_self_info(&self) -> Option<PeerInfo>;

    /// 手动触发所有活跃 Provider 的一次心跳广播。
    fn trigger_heartbeat<'a>(&'a self) -> BoxDiscoveryFuture<'a, ()>;

    /// 返回模块运行状态（启用标志、对端数量与活跃 Provider 类型）。
    fn status(&self) -> DiscoveryStatusResult;

    /// 订阅发现事件（只收到订阅之后的事件，不回放历史）。
    fn subscribe(&self) -> broadcast::Receiver<DiscoveryEvent>;
}

/// Provider 装配结果：一次启动中创建的全部 Provider。
pub type BuiltProviders = Result<Vec<Box<dyn DiscoveryProvider>>, DiscoveryError>;
/// Provider 装配 Future（拥有参数所有权，便于跨任务）。
pub type ProviderBuildFuture = Pin<Box<dyn Future<Output = BuiltProviders> + Send>>;
/// Provider 装配器：按配置与自身信息创建并启动 Provider（测试可替换为假实现）。
pub type ProviderBuilder = Arc<
    dyn Fn(
            DiscoveryProperties,
            PeerInfo,
            Arc<dyn DiscoveryCallback>,
            NowMsFn,
        ) -> ProviderBuildFuture
        + Send
        + Sync,
>;

/// 生产 Provider 装配器：按总开关后的子开关依次启动 UDP、mDNS、Gossip。
///
/// 形参 `properties`：发现模块属性；
/// 形参 `self_info`：自身对端信息；
/// 形参 `callback`：对端上线/下线回调；
/// 形参 `now_ms`：注入时钟（心跳/续约时间戳）。
///
/// 单个 Provider 的配置或网络失败只记录日志并跳过该 Provider（其类型仍由服务层按
/// 「已启用配置」列出，对齐源启动失败仍加入 activeProviders 的行为）。
pub fn default_provider_builder(
    properties: DiscoveryProperties,
    self_info: PeerInfo,
    callback: Arc<dyn DiscoveryCallback>,
    now_ms: NowMsFn,
) -> ProviderBuildFuture {
    Box::pin(async move {
        let mut providers: Vec<Box<dyn DiscoveryProvider>> = Vec::new();
        if properties.udp.enabled {
            match properties.udp_provider_config() {
                Ok(config) => {
                    match UdpMulticastProvider::start_with_clock(
                        config,
                        self_info.clone(),
                        Arc::clone(&callback),
                        Arc::clone(&now_ms),
                    )
                    .await
                    {
                        Ok(provider) => providers.push(Box::new(provider)),
                        Err(error) => {
                            warn!(%error, "UDP 组播发现 Provider 启动失败，继续使用其余 Provider")
                        }
                    }
                }
                Err(error) => {
                    warn!(%error, "UDP 组播发现配置无效，跳过该 Provider");
                }
            }
        }
        if properties.mdns.enabled {
            let mut provider =
                MdnsProvider::with_clock(properties.mdns.clone(), Arc::clone(&now_ms));
            match provider.start(self_info.clone(), Arc::clone(&callback)) {
                Ok(()) => providers.push(Box::new(provider)),
                Err(error) => warn!(%error, "mDNS 发现 Provider 启动失败，继续使用其余 Provider"),
            }
        }
        if properties.gossip.enabled {
            match GossipProvider::start_with_clock(
                properties.gossip_provider_config(),
                self_info,
                callback,
                now_ms,
            )
            .await
            {
                Ok(provider) => providers.push(Box::new(provider)),
                Err(error) => warn!(%error, "Gossip 发现 Provider 启动失败，继续使用其余 Provider"),
            }
        }
        Ok(providers)
    })
}

/// 对端事件回调：写入注册表并按 ONLINE/UPDATE/OFFLINE 广播。
struct ServiceCallback {
    /// 对端注册表。
    registry: Arc<PeerRegistry>,
    /// 事件广播发送端。
    events: broadcast::Sender<DiscoveryEvent>,
    /// 关闭标志：停止后丢弃迟到事件（对齐源分发器关闭后拒绝提交）。
    closed: Arc<AtomicBool>,
}

impl ServiceCallback {
    /// 广播一条发现事件；发布器关闭或停止后静默丢弃。
    ///
    /// 形参 `kind`：事件类型；
    /// 形参 `peer`：事件对端。
    fn publish(&self, kind: DiscoveryEventType, peer: PeerInfo) {
        publish_event(&self.events, &self.closed, kind, peer);
    }
}

impl DiscoveryCallback for ServiceCallback {
    /// 注册对端：首次发布 ONLINE，已存在发布 UPDATE；空标识被注册表忽略。
    ///
    /// 形参 `peer`：本次发现或更新的对端。
    fn peer_discovered(&self, peer: PeerInfo) {
        match self.registry.register(peer) {
            RegisterOutcome::Online(peer) => {
                info!(
                    client_id = %peer.client_id,
                    client_name = %peer.client_name,
                    ip = %peer.ip,
                    port = peer.port,
                    "发现新对端客户端"
                );
                self.publish(DiscoveryEventType::Online, peer);
            }
            RegisterOutcome::Update(peer) => {
                debug!(
                    client_id = %peer.client_id,
                    client_name = %peer.client_name,
                    "对端客户端心跳更新"
                );
                self.publish(DiscoveryEventType::Update, peer);
            }
            RegisterOutcome::Ignored => {}
        }
    }

    /// 注销对端；存在时发布 OFFLINE。
    ///
    /// 形参 `client_id`：下线对端标识。
    fn peer_lost(&self, client_id: &str) {
        if let Some(peer) = self.registry.unregister(client_id) {
            info!(
                client_id = %peer.client_id,
                client_name = %peer.client_name,
                "对端客户端下线"
            );
            self.publish(DiscoveryEventType::Offline, peer);
        }
    }
}

/// 过期清理任务句柄：停止信号与后台任务。
struct EvictTask {
    /// 停止信号发送端。
    stop: watch::Sender<bool>,
    /// 过期清理任务。
    handle: JoinHandle<()>,
}

/// 启动守卫：`start_with_timeout` 未提交时回滚运行状态与半启动资源。
struct StartGuard<'a> {
    /// 被启动的服务。
    service: &'a DiscoveryServiceImpl,
    /// 是否已提交（提交后 Drop 不再回滚）。
    committed: AtomicBool,
}

impl<'a> StartGuard<'a> {
    /// 创建未提交守卫。
    ///
    /// 形参 `service`：正在启动的服务。
    fn arm(service: &'a DiscoveryServiceImpl) -> Self {
        Self {
            service,
            committed: AtomicBool::new(false),
        }
    }

    /// 标记启动已提交（运行标志与资源保持）。
    fn commit(&self) {
        self.committed.store(true, Ordering::SeqCst);
    }
}

impl Drop for StartGuard<'_> {
    /// 未提交即返回/被取消时回滚，避免 `running=true` 卡死与不可重试。
    fn drop(&mut self) {
        if !self.committed.load(Ordering::SeqCst) {
            self.service.rollback_start();
        }
    }
}

/// 客户端发现服务聚合实现。
pub struct DiscoveryServiceImpl {
    /// 发现模块属性（clientId/clientName/port 已在上层解析）。
    properties: DiscoveryProperties,
    /// 自身打印机名称提供器（源 `PrintDispatcher.getPrintNames`）。
    printers: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// 当前时间提供器（epoch 毫秒）。
    now_ms: NowMsFn,
    /// 本机 IP 解析器（测试注入固定地址）。
    local_ip: Arc<dyn Fn() -> String + Send + Sync>,
    /// Provider 装配器。
    provider_builder: ProviderBuilder,
    /// 对端注册表（注入时钟与 `peerTimeout`）。
    registry: Arc<PeerRegistry>,
    /// 事件广播发送端（容量 [`EVENT_CHANNEL_CAPACITY`]）。
    events: broadcast::Sender<DiscoveryEvent>,
    /// 自身客户端信息；启动后填充（停止后保留，对齐源字段语义）。
    self_info: RwLock<Option<PeerInfo>>,
    /// 运行标志：`start`/`shutdown` 以原子交换保证幂等。
    running: AtomicBool,
    /// 事件发布器关闭标志。
    closed: Arc<AtomicBool>,
    /// 活跃 Provider 类型列表（按源顺序；停止后清空）。
    active_types: Mutex<Vec<String>>,
    /// 已启动 Provider（停止时逐个关闭）。
    providers: tokio::sync::Mutex<Vec<Box<dyn DiscoveryProvider>>>,
    /// 过期清理任务（同步锁仅短暂持有，避免启动收尾与回滚之间出现 await 取消点）。
    evict: Mutex<Option<EvictTask>>,
}

impl DiscoveryServiceImpl {
    /// 使用系统时钟与本机 IP 解析器创建服务。
    ///
    /// 形参 `properties`：发现模块属性；
    /// 形参 `printers`：自身打印机名称提供器。
    pub fn new(
        properties: DiscoveryProperties,
        printers: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    ) -> Self {
        Self::with_parts(
            properties,
            printers,
            Arc::new(system_now_ms),
            Arc::new(resolve_local_ip),
        )
    }

    /// 使用指定时钟创建服务（本机 IP 使用系统解析；测试注入假时钟）。
    ///
    /// 形参 `properties`：发现模块属性；
    /// 形参 `printers`：自身打印机名称提供器；
    /// 形参 `now_ms`：返回当前 epoch 毫秒的函数。
    pub fn with_clock(
        properties: DiscoveryProperties,
        printers: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
        now_ms: NowMsFn,
    ) -> Self {
        Self::with_parts(properties, printers, now_ms, Arc::new(resolve_local_ip))
    }

    /// 以完整注入部件创建服务（测试注入时钟与本机 IP）。
    ///
    /// 形参 `properties`：发现模块属性；
    /// 形参 `printers`：自身打印机名称提供器；
    /// 形参 `now_ms`：返回当前 epoch 毫秒的函数；
    /// 形参 `local_ip`：返回本机 IP 文本的函数。
    pub fn with_parts(
        properties: DiscoveryProperties,
        printers: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
        now_ms: NowMsFn,
        local_ip: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        // `peer_timeout` 已在属性映射期校验（≥1000ms 且不超上限），转 i64 饱和兜底。
        let timeout_ms = i64::try_from(properties.peer_timeout.as_millis()).unwrap_or(i64::MAX);
        let registry = Arc::new(PeerRegistry::with_peer_timeout(
            Arc::clone(&now_ms),
            timeout_ms,
        ));
        let (events, _receiver) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            properties,
            printers,
            now_ms,
            local_ip,
            provider_builder: Arc::new(default_provider_builder),
            registry,
            events,
            self_info: RwLock::new(None),
            running: AtomicBool::new(false),
            closed: Arc::new(AtomicBool::new(false)),
            active_types: Mutex::new(Vec::new()),
            providers: tokio::sync::Mutex::new(Vec::new()),
            evict: Mutex::new(None),
        }
    }

    /// 替换 Provider 装配器（必须在 `start` 之前调用；测试注入假 Provider）。
    ///
    /// 形参 `builder`：Provider 装配器。
    pub fn set_provider_builder(&mut self, builder: ProviderBuilder) {
        self.provider_builder = builder;
    }

    /// 返回发现模块是否在配置中启用。
    pub fn is_enabled(&self) -> bool {
        self.properties.enabled
    }

    /// 返回服务当前是否处于运行状态。
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// 返回活跃 Provider 类型列表（源 `getActiveProviderTypes` 快照）。
    pub fn active_provider_types(&self) -> Vec<String> {
        lock_mutex(&self.active_types).clone()
    }

    /// 启动发现服务：构建自身信息、启动 Provider 并启动过期清理。
    ///
    /// 总开关未启用时为空操作；重复调用幂等。单个 Provider 失败不影响其余 Provider，
    /// 也不阻止服务进入运行状态（对齐源 `AbstractDiscoveryProvider.start` 吞掉异常）。
    /// 不限制 Provider 装配时长；应用层应使用 [`Self::start_with_timeout`] 设置等待上限。
    pub async fn start(&self) {
        if let Err(error) = self.start_with_timeout(None).await {
            warn!(%error, "客户端发现服务启动失败");
        }
    }

    /// 启动发现服务，可限制 Provider 装配时长。
    ///
    /// 形参 `timeout`：Provider 装配（含网络绑定、DNS 解析等）的最长等待时间；`None`
    /// 表示不限制。
    ///
    /// 超时或被取消时回滚运行标志、活跃类型、自身信息与已创建的清理任务，并停止已创建
    /// 的 Provider（未提交的 Provider 随装配 Future 丢弃触发各自停止信号），使服务可再次
    /// `start` 重试；返回 [`DiscoveryError::Startup`] 由调用方记录并降级。
    ///
    /// 提交顺序（写入 Provider → 启动清理任务 → 提交守卫）之间没有 await 取消点，避免
    /// 半提交状态；单个 Provider 启动失败仍按源语义继续运行其余 Provider。
    pub async fn start_with_timeout(
        &self,
        timeout: Option<Duration>,
    ) -> Result<(), DiscoveryError> {
        if !self.properties.enabled {
            debug!("客户端发现服务未启用，跳过启动");
            return Ok(());
        }
        if self.running.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // 守卫在装配未完成而返回/被取消时回滚运行标志与半启动资源，保证可重试。
        let guard = StartGuard::arm(self);
        let self_info = self.build_self_info((self.now_ms)());
        info!(
            client_id = %self_info.client_id,
            client_name = %self_info.client_name,
            ip = %self_info.ip,
            port = self_info.port,
            "客户端发现服务启动"
        );
        *write_lock(&self.self_info) = Some(self_info.clone());
        // 源在 Provider 启动后无条件加入 activeProviders：启用但启动失败的类型同样列出。
        *lock_mutex(&self.active_types) = self.configured_provider_types();
        let callback: Arc<dyn DiscoveryCallback> = Arc::new(ServiceCallback {
            registry: Arc::clone(&self.registry),
            events: self.events.clone(),
            closed: Arc::clone(&self.closed),
        });
        let build = (self.provider_builder)(
            self.properties.clone(),
            self_info,
            callback,
            Arc::clone(&self.now_ms),
        );
        let built = match timeout {
            Some(limit) => match tokio::time::timeout(limit, build).await {
                Ok(result) => result,
                Err(_) => {
                    error!(
                        timeout_ms = limit.as_millis(),
                        "发现 Provider 装配超时，回滚启动状态"
                    );
                    return Err(DiscoveryError::Startup(format!(
                        "发现 Provider 装配超时（{} 毫秒）",
                        limit.as_millis()
                    )));
                }
            },
            None => build.await,
        };
        let providers = match built {
            Ok(providers) => providers,
            Err(error) => {
                error!(%error, "发现 Provider 装配失败");
                Vec::new()
            }
        };
        // 以下为同步提交区：无 await 取消点，取消只可能发生在装配阶段（局部 Provider
        // 随 Future 丢弃停止）。
        {
            let mut slot = match self.providers.try_lock() {
                Ok(slot) => slot,
                Err(_) => {
                    drop(providers);
                    return Err(DiscoveryError::Startup(
                        "发现 Provider 列表被占用，启动中止".to_owned(),
                    ));
                }
            };
            *slot = providers;
        }
        self.spawn_evict_task();
        guard.commit();
        info!(
            active_providers = ?self.active_provider_types(),
            "客户端发现服务已启动"
        );
        Ok(())
    }

    /// 回滚未提交的启动：重置运行标志/活跃类型/自身信息、停止清理任务与已写入的 Provider。
    ///
    /// 仅在启动守卫未提交时调用；Provider 的 `Drop` 负责发出各自停止信号（UDP/Gossip
    /// 停止任务，mDNS 停止事件线程并注销服务）。
    fn rollback_start(&self) {
        self.running.store(false, Ordering::SeqCst);
        *lock_mutex(&self.active_types) = Vec::new();
        *write_lock(&self.self_info) = None;
        // 清理装配期间可能已注册的对端，避免回滚后 `peers` 仍暴露半启动状态。
        self.registry.clear();
        if let Some(task) = lock_mutex(&self.evict).take() {
            let _ = task.stop.send(true);
        }
        if let Ok(mut providers) = self.providers.try_lock() {
            providers.clear();
        }
    }

    /// 停止发现服务：关闭 Provider、取消过期清理并清空注册表。
    ///
    /// 重复调用幂等；事件发布器关闭后不再分发迟到事件。
    pub async fn shutdown(&self) {
        if !self.running.swap(false, Ordering::SeqCst) {
            return;
        }
        let providers: Vec<Box<dyn DiscoveryProvider>> = {
            let mut guard = self.providers.lock().await;
            guard.drain(..).collect()
        };
        for provider in providers {
            let provider_type = provider.provider_type();
            provider.shutdown().await;
            debug!(provider = provider_type, "发现 Provider 已停止");
        }
        // 先在独立语句中取出任务，确保标准互斥锁守卫不跨越下方 await（Future 需 Send）。
        let evict_task = lock_mutex(&self.evict).take();
        if let Some(task) = evict_task {
            let _ = task.stop.send(true);
            if tokio::time::timeout(EVICT_TASK_SHUTDOWN_TIMEOUT, task.handle)
                .await
                .is_err()
            {
                warn!("发现过期清理任务停止超时");
            }
        }
        *lock_mutex(&self.active_types) = Vec::new();
        self.closed.store(true, Ordering::SeqCst);
        self.registry.clear();
        info!("客户端发现服务已停止");
    }

    /// 构建自身对端信息（对齐源 `buildSelfInfo`）。
    ///
    /// 形参 `last_seen`：本次启动的当前时间（epoch 毫秒）。
    fn build_self_info(&self, last_seen: i64) -> PeerInfo {
        let printers = (self.printers)();
        PeerInfo::new(
            self.properties.client_id.clone(),
            self.properties.client_name.clone(),
            (self.local_ip)(),
            self.properties.port,
            printers,
            last_seen,
            Default::default(),
        )
    }

    /// 返回按源顺序（UDP → mDNS → Gossip）的已启用 Provider 类型。
    fn configured_provider_types(&self) -> Vec<String> {
        let mut types = Vec::new();
        if self.properties.udp.enabled {
            types.push("udp-multicast".to_owned());
        }
        if self.properties.mdns.enabled {
            types.push("mdns".to_owned());
        }
        if self.properties.gossip.enabled {
            types.push("gossip".to_owned());
        }
        types
    }

    /// 启动过期清理任务：每 `evictInterval` 清理过期对端并发布 OFFLINE。
    ///
    /// ticker 首个 tick 立即触发，先消耗一次以对齐源 `scheduleAtFixedRate` 的
    /// 「首次延迟一个周期」。
    fn spawn_evict_task(&self) {
        let interval = self.properties.evict_interval;
        // 属性映射期已校验间隔非零且在安全上限内；直接构造参数时的兜底避免
        // `tokio::time::interval` 对 0 间隔 panic。
        if validate_interval("discovery.evictInterval", interval).is_err() {
            error!("发现过期清理间隔非法，跳过定时任务");
            return;
        }
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let registry = Arc::clone(&self.registry);
        let events = self.events.clone();
        let closed = Arc::clone(&self.closed);
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        for peer in registry.evict_expired() {
                            publish_event(
                                &events,
                                &closed,
                                DiscoveryEventType::Offline,
                                peer,
                            );
                        }
                    }
                }
            }
            debug!("发现过期清理任务退出");
        });
        if let Some(previous) = lock_mutex(&self.evict).replace(EvictTask {
            stop: stop_tx,
            handle,
        }) {
            // 正常路径不会重复创建；若出现则停止旧任务，避免两份清理并行。
            let _ = previous.stop.send(true);
            warn!("发现过期清理任务被重复创建，已停止旧任务");
        }
    }
}

impl DiscoveryService for DiscoveryServiceImpl {
    /// 返回在线对端快照（注册表按 clientId 稳定排序）。
    fn get_peers(&self) -> Vec<PeerInfo> {
        self.registry.get_all()
    }

    /// 返回自身客户端信息；未启动时为 `None`。
    fn get_self_info(&self) -> Option<PeerInfo> {
        read_lock(&self.self_info).clone()
    }

    /// 顺序触发全部活跃 Provider 的心跳；Provider 内部错误已各自记录日志。
    fn trigger_heartbeat<'a>(&'a self) -> BoxDiscoveryFuture<'a, ()> {
        Box::pin(async move {
            let providers = self.providers.lock().await;
            for provider in providers.iter() {
                provider.trigger_heartbeat().await;
            }
        })
    }

    /// 返回模块状态：启用标志取配置，对端数量取注册表，类型列表取活跃快照。
    fn status(&self) -> DiscoveryStatusResult {
        DiscoveryStatusResult {
            enabled: self.properties.enabled,
            peer_count: self.registry.size(),
            active_providers: self.active_provider_types(),
        }
    }

    /// 订阅发现事件；未启动/停止后仍可订阅（停止后不再有事件）。
    fn subscribe(&self) -> broadcast::Receiver<DiscoveryEvent> {
        self.events.subscribe()
    }
}

/// 广播发现事件；发布器关闭或停止后静默丢弃。
///
/// 形参 `events`：事件发送端；
/// 形参 `closed`：发布器关闭标志；
/// 形参 `kind`：事件类型；
/// 形参 `peer`：事件对端。
fn publish_event(
    events: &broadcast::Sender<DiscoveryEvent>,
    closed: &AtomicBool,
    kind: DiscoveryEventType,
    peer: PeerInfo,
) {
    if closed.load(Ordering::SeqCst) {
        debug!(
            client_id = %peer.client_id,
            "发现事件发布器已关闭，丢弃事件"
        );
        return;
    }
    // 无订阅者时 send 返回 Err（没有客户端在线），属正常情况。
    let _ = events.send(DiscoveryEvent::new(kind, peer));
}

/// 解析本机 IP：优先 UDP 连接公网地址取得出口地址（不发送数据），失败时回退首个
/// 非回环 IPv4 网卡地址，最后回退 `127.0.0.1`（对齐源 `resolveLocalIp`）。
fn resolve_local_ip() -> String {
    if let Ok(socket) = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        && socket.connect("8.8.8.8:53").is_ok()
        && let Ok(local) = socket.local_addr()
        && !local.ip().is_unspecified()
    {
        return local.ip().to_string();
    }
    if let Ok(interfaces) = <NetworkInterfaceInfo as NetworkInterfaceConfig>::show() {
        for interface in &interfaces {
            if interface.internal {
                continue;
            }
            for addr in &interface.addr {
                if let Addr::V4(v4) = addr
                    && !v4.ip.is_loopback()
                {
                    return v4.ip.to_string();
                }
            }
        }
    }
    "127.0.0.1".to_owned()
}

/// 获取 std 互斥锁；锁中毒时取回内部数据（回调路径不 panic）。
///
/// 形参 `mutex`：目标互斥锁。
fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 获取读锁；锁中毒时取回内部数据。
///
/// 形参 `lock`：目标读写锁。
fn read_lock<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

/// 获取写锁；锁中毒时取回内部数据。
///
/// 形参 `lock`：目标读写锁。
fn write_lock<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use tokio::sync::broadcast::error::TryRecvError;

    use super::{
        BoxDiscoveryFuture, BoxDiscoveryFutureStatic, DiscoveryProvider, DiscoveryService,
        DiscoveryServiceImpl, ProviderBuilder,
    };
    use crate::discovery::mdns::MdnsProvider;
    use crate::discovery::model::{DiscoveryEventType, PeerInfo};
    use crate::discovery::{
        DiscoveryCallback, DiscoveryProperties, GossipProperties, MdnsProperties, NowMsFn,
        UdpProperties,
    };

    /// 构造缺省属性：启用总开关、全部子 Provider 关闭、5 秒清理间隔与 15 秒超时。
    fn base_properties() -> DiscoveryProperties {
        DiscoveryProperties {
            enabled: true,
            client_id: "self-1".to_owned(),
            client_name: "本机".to_owned(),
            port: 8080,
            peer_timeout: Duration::from_millis(15_000),
            evict_interval: Duration::from_millis(5_000),
            udp: UdpProperties {
                enabled: false,
                multicast_group: "239.255.255.250".to_owned(),
                multicast_port: 54321,
                heartbeat_interval: Duration::from_secs(5),
                ttl: 1,
                network_interface: None,
            },
            mdns: MdnsProperties {
                enabled: false,
                service_type: "_print-discovery._tcp.local.".to_owned(),
                renew_interval: Duration::from_secs(10),
            },
            gossip: GossipProperties {
                enabled: false,
                tcp_port: 54322,
                udp_port: 54323,
                seed_nodes: Vec::new(),
                protocol_period: Duration::from_secs(1),
                indirect_probes: 3,
                suspect_timeout: Duration::from_secs(5),
            },
        }
    }

    /// 可变假时钟：返回原子毫秒值。
    fn fake_clock(start: i64) -> (Arc<AtomicI64>, NowMsFn) {
        let value = Arc::new(AtomicI64::new(start));
        let handle = Arc::clone(&value);
        let clock: NowMsFn = Arc::new(move || handle.load(Ordering::SeqCst));
        (value, clock)
    }

    /// 固定打印机列表提供器。
    fn printers(names: &[&str]) -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
        let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        Arc::new(move || names.clone())
    }

    /// 固定本机 IP 提供器。
    fn local_ip(ip: &str) -> Arc<dyn Fn() -> String + Send + Sync> {
        let ip = ip.to_owned();
        Arc::new(move || ip.clone())
    }

    /// 记录 Provider 调用次数。
    #[derive(Default)]
    struct ProbeCounters {
        /// 心跳触发次数。
        heartbeats: AtomicUsize,
        /// 关闭次数。
        shutdowns: AtomicUsize,
    }

    /// 假 Provider：按类型标识记录心跳与关闭。
    struct FakeProvider {
        /// 类型标识。
        kind: &'static str,
        /// 共享计数器。
        counters: Arc<ProbeCounters>,
    }

    impl DiscoveryProvider for FakeProvider {
        /// 返回注入的类型标识。
        fn provider_type(&self) -> &'static str {
            self.kind
        }

        /// 记录一次心跳。
        fn trigger_heartbeat<'a>(&'a self) -> BoxDiscoveryFuture<'a, ()> {
            self.counters.heartbeats.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }

        /// 记录一次关闭。
        fn shutdown(self: Box<Self>) -> BoxDiscoveryFutureStatic<()> {
            self.counters.shutdowns.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {})
        }
    }

    /// 假装配器捕获的启动参数。
    #[derive(Default)]
    struct BuilderCapture {
        /// 装配调用次数。
        calls: AtomicUsize,
        /// 收到的自身信息。
        self_info: Mutex<Option<PeerInfo>>,
        /// 收到的回调。
        callback: Mutex<Option<Arc<dyn DiscoveryCallback>>>,
        /// 共享计数器。
        counters: Arc<ProbeCounters>,
    }

    impl BuilderCapture {
        /// 返回装配调用次数。
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        /// 返回捕获的自身信息。
        fn self_info(&self) -> Option<PeerInfo> {
            self.self_info
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        /// 返回捕获的回调。
        fn callback(&self) -> Arc<dyn DiscoveryCallback> {
            self.callback
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .expect("回调应已捕获")
        }
    }

    /// 构造假装配器：按已启用子开关返回对应类型的假 Provider。
    fn fake_builder(capture: Arc<BuilderCapture>) -> ProviderBuilder {
        Arc::new(move |properties, self_info, callback, _now_ms| {
            let capture = Arc::clone(&capture);
            Box::pin(async move {
                capture.calls.fetch_add(1, Ordering::SeqCst);
                *capture
                    .self_info
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(self_info);
                *capture
                    .callback
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(callback);
                let mut providers: Vec<Box<dyn DiscoveryProvider>> = Vec::new();
                for (enabled, kind) in [
                    (properties.udp.enabled, "udp-multicast"),
                    (properties.mdns.enabled, "mdns"),
                    (properties.gossip.enabled, "gossip"),
                ] {
                    if enabled {
                        providers.push(Box::new(FakeProvider {
                            kind,
                            counters: Arc::clone(&capture.counters),
                        }));
                    }
                }
                Ok(providers)
            })
        })
    }

    /// 装配带假 Provider 的服务，返回服务、假时钟与捕获句柄。
    fn fake_service(
        properties: DiscoveryProperties,
        start_ms: i64,
        ip: &str,
        printer_names: &[&str],
    ) -> (
        Arc<DiscoveryServiceImpl>,
        Arc<AtomicI64>,
        Arc<BuilderCapture>,
    ) {
        let (clock_value, clock) = fake_clock(start_ms);
        let mut service = DiscoveryServiceImpl::with_parts(
            properties,
            printers(printer_names),
            clock,
            local_ip(ip),
        );
        let capture = Arc::new(BuilderCapture::default());
        service.set_provider_builder(fake_builder(Arc::clone(&capture)));
        (Arc::new(service), clock_value, capture)
    }

    /// 构造测试对端。
    fn peer(client_id: &str) -> PeerInfo {
        PeerInfo::new(
            client_id,
            "node",
            "192.168.1.20",
            9000,
            vec!["P1".to_owned()],
            0,
            BTreeMap::new(),
        )
    }

    /// 启动后自身信息由属性、打印机提供器、本机 IP 与注入时钟构成。
    #[tokio::test]
    async fn should_build_self_info_from_properties() {
        let mut properties = base_properties();
        properties.client_id = "self-9".to_owned();
        properties.client_name = "工作站".to_owned();
        properties.port = 9000;
        let (service, _, capture) =
            fake_service(properties, 1_700_000_000_000, "10.0.0.5", &["P1"]);
        service.start().await;

        let info = service.get_self_info().expect("启动后应有自身信息");
        assert_eq!(info.client_id, "self-9");
        assert_eq!(info.client_name, "工作站");
        assert_eq!(info.ip, "10.0.0.5");
        assert_eq!(info.port, 9000);
        assert_eq!(info.printers, vec!["P1".to_owned()]);
        assert_eq!(info.last_seen, 1_700_000_000_000);
        assert!(info.metadata.is_empty());
        assert_eq!(capture.self_info(), Some(info));
        service.shutdown().await;
    }

    /// 总开关关闭时 start 为空操作：不装配 Provider、不运行、状态为未启用。
    #[tokio::test]
    async fn should_skip_start_when_disabled() {
        let mut properties = base_properties();
        properties.enabled = false;
        properties.udp.enabled = true;
        let (service, _, capture) = fake_service(properties, 1_000, "10.0.0.5", &[]);
        service.start().await;

        assert!(!service.is_running());
        assert_eq!(capture.calls(), 0);
        assert!(service.get_self_info().is_none());
        let status = service.status();
        assert!(!status.enabled);
        assert_eq!(status.peer_count, 0);
        assert!(status.active_providers.is_empty());
        service.shutdown().await;
    }

    /// 启用三个子 Provider 时按源顺序列出类型，心跳与关闭作用于全部 Provider。
    #[tokio::test]
    async fn should_start_all_enabled_providers_in_source_order() {
        let mut properties = base_properties();
        properties.udp.enabled = true;
        properties.mdns.enabled = true;
        properties.gossip.enabled = true;
        let (service, _, capture) = fake_service(properties, 1_000, "10.0.0.5", &[]);
        service.start().await;

        assert!(service.is_running());
        let status = service.status();
        assert!(status.enabled);
        assert_eq!(
            status.active_providers,
            vec![
                "udp-multicast".to_owned(),
                "mdns".to_owned(),
                "gossip".to_owned()
            ]
        );

        service.trigger_heartbeat().await;
        assert_eq!(capture.counters.heartbeats.load(Ordering::SeqCst), 3);
        service.shutdown().await;
        assert_eq!(capture.counters.shutdowns.load(Ordering::SeqCst), 3);
        assert!(service.active_provider_types().is_empty());
    }

    /// Provider 启动失败（配置非法）仍按源语义保留在 activeProviders 中，服务继续运行。
    #[tokio::test]
    async fn should_keep_configured_types_when_provider_start_fails() {
        let mut properties = base_properties();
        properties.udp.enabled = true;
        // 非组播地址：UdpProviderConfig 校验失败，绑定前返回错误。
        properties.udp.multicast_group = "192.168.1.1".to_owned();
        let (clock_value, clock) = fake_clock(1_000);
        let service = DiscoveryServiceImpl::with_parts(
            properties,
            printers(&[]),
            clock,
            local_ip("10.0.0.5"),
        );
        service.start().await;
        clock_value.store(2_000, Ordering::SeqCst);

        assert!(service.is_running());
        assert_eq!(
            service.active_provider_types(),
            vec!["udp-multicast".to_owned()]
        );
        assert!(service.get_peers().is_empty());
        service.shutdown().await;
    }

    /// 回调注册/更新/下线分别广播 ONLINE/UPDATE/OFFLINE，并同步注册表快照。
    #[tokio::test]
    async fn should_publish_online_update_offline_events() {
        let (service, clock_value, capture) =
            fake_service(base_properties(), 1_000, "10.0.0.5", &[]);
        let mut events = service.subscribe();
        service.start().await;
        let callback = capture.callback();

        clock_value.store(1_100, Ordering::SeqCst);
        callback.peer_discovered(peer("c1"));
        assert_eq!(service.get_peers().len(), 1);
        let event = events.recv().await.expect("应收到 ONLINE");
        assert_eq!(event.kind, DiscoveryEventType::Online);
        assert_eq!(event.peer_info.client_id, "c1");
        assert_eq!(event.peer_info.last_seen, 1_100);

        clock_value.store(1_200, Ordering::SeqCst);
        callback.peer_discovered(peer("c1"));
        let event = events.recv().await.expect("应收到 UPDATE");
        assert_eq!(event.kind, DiscoveryEventType::Update);
        assert_eq!(event.peer_info.last_seen, 1_200);

        callback.peer_lost("c1");
        let event = events.recv().await.expect("应收到 OFFLINE");
        assert_eq!(event.kind, DiscoveryEventType::Offline);
        assert_eq!(event.peer_info.client_id, "c1");
        assert!(service.get_peers().is_empty());

        // 未注册的对端下线不产生事件。
        callback.peer_lost("missing");
        assert!(service.subscribe().try_recv().is_err());
        service.shutdown().await;
    }

    /// 过期清理任务按 `evictInterval` 触发，使用注入时钟判定并广播 OFFLINE。
    #[tokio::test]
    async fn should_evict_expired_peers_and_publish_offline() {
        let mut properties = base_properties();
        properties.peer_timeout = Duration::from_millis(1_000);
        properties.evict_interval = Duration::from_millis(1_000);
        let (service, clock_value, capture) = fake_service(properties, 10_000, "10.0.0.5", &[]);
        let mut events = service.subscribe();
        service.start().await;
        let callback = capture.callback();
        callback.peer_discovered(peer("c1"));
        // 先消费 ONLINE。
        let first = events.recv().await.expect("应收到 ONLINE");
        assert_eq!(first.kind, DiscoveryEventType::Online);

        // 推进假时钟超过超时阈值；等待下一次清理 tick（最多 3 秒）。
        clock_value.store(12_000, Ordering::SeqCst);
        let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .expect("过期清理应在约定时间内触发")
            .expect("应收到 OFFLINE");
        assert_eq!(event.kind, DiscoveryEventType::Offline);
        assert_eq!(event.peer_info.client_id, "c1");
        assert!(service.get_peers().is_empty());
        service.shutdown().await;
    }

    /// 无活跃 Provider 时手动心跳安全返回（对齐源 DiscoveryServiceImplTest）。
    #[tokio::test]
    async fn should_ignore_heartbeat_without_providers() {
        let (service, _, _) = fake_service(base_properties(), 1_000, "10.0.0.5", &[]);
        service.start().await;
        service.trigger_heartbeat().await;
        assert!(service.is_running());
        service.shutdown().await;
    }

    /// 停止服务关闭全部 Provider、清空注册表与类型列表；重复调用幂等。
    #[tokio::test]
    async fn should_stop_providers_and_be_idempotent() {
        let mut properties = base_properties();
        properties.udp.enabled = true;
        properties.mdns.enabled = true;
        let (service, _, capture) = fake_service(properties, 1_000, "10.0.0.5", &[]);
        service.start().await;
        let callback = capture.callback();
        callback.peer_discovered(peer("c1"));
        assert_eq!(service.get_peers().len(), 1);

        service.shutdown().await;
        assert!(!service.is_running());
        assert_eq!(capture.counters.shutdowns.load(Ordering::SeqCst), 2);
        assert!(service.get_peers().is_empty());
        assert!(service.active_provider_types().is_empty());

        // 幂等：第二次不重复关闭 Provider。
        service.shutdown().await;
        assert_eq!(capture.counters.shutdowns.load(Ordering::SeqCst), 2);
    }

    /// 停止后事件发布器关闭：迟到回调注册对端但不再分发事件。
    #[tokio::test]
    async fn should_drop_events_after_shutdown() {
        let (service, _, capture) = fake_service(base_properties(), 1_000, "10.0.0.5", &[]);
        let mut events = service.subscribe();
        service.start().await;
        let callback = capture.callback();
        service.shutdown().await;

        callback.peer_discovered(peer("late"));
        assert_eq!(events.try_recv().unwrap_err(), TryRecvError::Empty);
    }

    /// 停止后再次启动允许重建 Provider 与注册表；事件发布器保持关闭（源分发器同样
    /// 不可重启），重启后不再分发事件。
    #[tokio::test]
    async fn should_rebuild_providers_after_shutdown_without_reopening_events() {
        let (service, _, capture) = fake_service(base_properties(), 1_000, "10.0.0.5", &[]);
        service.start().await;
        service.shutdown().await;
        let mut events = service.subscribe();
        service.start().await;
        assert!(service.is_running());
        assert_eq!(capture.calls(), 2);
        let callback = capture.callback();
        callback.peer_discovered(peer("after-restart"));
        assert!(
            matches!(events.try_recv(), Err(TryRecvError::Empty)),
            "停止后事件发布器不恢复（源同）"
        );
        service.shutdown().await;
    }

    /// Provider 装配超时时回滚运行状态并停止半启动资源，随后可重试启动。
    #[tokio::test]
    async fn should_rollback_and_retry_when_provider_build_times_out() {
        /// 装配期间持有、被丢弃即代表回滚的探针。
        struct DropProbe(Arc<AtomicUsize>);

        impl Drop for DropProbe {
            /// 记录一次丢弃（半启动资源已随 Future 取消而停止）。
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let delay = Arc::new(AtomicU64::new(200));
        let probe = Arc::new(AtomicUsize::new(0));
        let counters = Arc::new(ProbeCounters::default());
        let builder: ProviderBuilder = {
            let delay = Arc::clone(&delay);
            let probe = Arc::clone(&probe);
            let counters = Arc::clone(&counters);
            Arc::new(move |_properties, _self_info, _callback, _now_ms| {
                let delay = Arc::clone(&delay);
                let probe = Arc::clone(&probe);
                let counters = Arc::clone(&counters);
                Box::pin(async move {
                    let _probe = DropProbe(Arc::clone(&probe));
                    let millis = delay.load(Ordering::SeqCst);
                    if millis > 0 {
                        tokio::time::sleep(Duration::from_millis(millis)).await;
                    }
                    let provider: Box<dyn DiscoveryProvider> = Box::new(FakeProvider {
                        kind: "mdns",
                        counters,
                    });
                    Ok(vec![provider])
                })
            })
        };
        let (_, clock) = fake_clock(1_000);
        let mut service = DiscoveryServiceImpl::with_parts(
            base_properties(),
            printers(&[]),
            clock,
            local_ip("10.0.0.5"),
        );
        service.set_provider_builder(builder);
        let service = Arc::new(service);

        // 第一次：装配超过 50ms，超时回滚且半启动资源被停止。
        let error = service
            .start_with_timeout(Some(Duration::from_millis(50)))
            .await
            .expect_err("慢装配应超时");
        assert!(error.to_string().contains("超时"), "实际：{error}");
        assert!(!service.is_running());
        assert!(service.active_provider_types().is_empty());
        assert!(service.get_self_info().is_none());
        assert!(service.get_peers().is_empty());
        assert_eq!(
            probe.load(Ordering::SeqCst),
            1,
            "装配 Future 丢弃应触发半启动资源清理"
        );

        // 第二次：装配立即完成，可重试启动。
        delay.store(0, Ordering::SeqCst);
        service
            .start_with_timeout(Some(Duration::from_millis(500)))
            .await
            .expect("回滚后应可重试启动");
        assert!(service.is_running());
        service.trigger_heartbeat().await;
        assert_eq!(counters.heartbeats.load(Ordering::SeqCst), 1);
        service.shutdown().await;
        assert!(!service.is_running());
    }

    /// 状态查询在启动前为启用但无对端/无 Provider。
    #[tokio::test]
    async fn should_report_status_before_start() {
        let (service, _, _) = fake_service(base_properties(), 1_000, "10.0.0.5", &[]);
        let status = service.status();
        assert!(status.enabled);
        assert_eq!(status.peer_count, 0);
        assert!(status.active_providers.is_empty());
        assert!(service.get_peers().is_empty());
        assert!(service.get_self_info().is_none());
    }

    /// 未启动的 mDNS Provider 经 trait 心跳/关闭安全返回（源 triggerHeartbeat 语义）。
    #[tokio::test]
    async fn should_trigger_and_shutdown_inactive_mdns_provider_via_trait() {
        let properties = base_properties();
        let now_ms: NowMsFn = Arc::new(|| 0);
        let provider = MdnsProvider::with_clock(properties.mdns, now_ms);
        let boxed: Box<dyn DiscoveryProvider> = Box::new(provider);
        boxed.trigger_heartbeat().await;
        boxed.shutdown().await;
    }
}
