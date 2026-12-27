//! Gossip/SWIM Provider：TCP 成员表交换、UDP 状态广播、协议周期与生命周期。
//!
//! 网络职责（状态判定全部在 [`GossipEngine`]）：
//! * TCP 监听 `tcpPort`，接收 JOIN/PING/ACK/PING_REQ/状态推送/LEAVE；每个连接独立任务
//!   读取一个 `int32 大端长度 + JSON` 帧并回写同步应答（REQ_ACK/NACK、ACK）；
//! * UDP 监听 `udpPort`，接收 ALIVE/SUSPECT/DEAD 广播，发送时目标为
//!   `255.255.255.255:udpPort`（`SO_BROADCAST`）；
//! * 每个 `protocolPeriod` 执行协议轮次（PING + 间接探测 + SUSPECT 判定）；
//! * 每个 `suspectTimeout` 扫描 SUSPECT 超时并广播 DEAD；
//! * 启动时向种子节点发送 JOIN（携带成员表并合并 ACK 应答，修正源种子加入不生效）；
//! * `shutdown` 先向已知成员发送 LEAVE，再停止任务并释放端口。
//!
//! 与源的差异：每连接一个异步任务（源在单线程顺序处理，PING_REQ 会阻塞监听线程），
//! shutdown 不等待已派生连接任务；其余协议语义逐分支对齐源 `GossipProvider`。

use std::collections::BTreeMap;
use std::io::{Error as IoError, ErrorKind, Result as IoResult};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::discovery::model::PeerInfo;
use crate::discovery::{
    DiscoveryCallback, DiscoveryError, GossipProperties, NowMsFn, system_now_ms, validate_interval,
};

use super::engine::GossipDirective;
use super::engine::GossipEngine;
use super::engine::GossipEngineConfig;
use super::engine::GossipEvent;
use super::engine::GossipOutcome;
use super::message::GossipMessage;
use super::message::GossipType;
use super::message::decode_tcp_payload;
use super::message::encode_tcp_frame;
use super::message::frame_payload_len;
use super::state::MemberState;

/// TCP 连接/读取超时（对齐源 `TCP_TIMEOUT_MS`）。
pub const TCP_TIMEOUT: Duration = Duration::from_millis(3_000);
/// Gossip UDP 报文最大长度（对齐源 `MAX_UDP_SIZE`）。
pub const MAX_UDP_PACKET_SIZE: usize = 4096;
/// UDP 有限广播地址。
pub const BROADCAST_ADDRESS: Ipv4Addr = Ipv4Addr::BROADCAST;

/// Gossip Provider 配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GossipProviderConfig {
    /// TCP 监听端口（同时用于连接所有成员）。
    pub tcp_port: u16,
    /// UDP 广播/监听端口。
    pub udp_port: u16,
    /// 种子节点原始文本（`host:port`，启动时解析）。
    pub seed_nodes: Vec<String>,
    /// 协议周期。
    pub protocol_period: Duration,
    /// 每轮间接探测的代理数量。
    pub indirect_probes: usize,
    /// SUSPECT 超时。
    pub suspect_timeout: Duration,
    /// TCP 连接与读写超时（各自 3 秒，对齐源 connect + SO_TIMEOUT；测试可缩短）。
    pub tcp_timeout: Duration,
}

impl GossipProviderConfig {
    /// 从配置属性映射 Provider 配置（种子节点保留原始文本，启动时解析）。
    ///
    /// 形参 `props`：`discovery.gossip` 配置属性。
    pub fn from_properties(props: &GossipProperties) -> Self {
        Self {
            tcp_port: props.tcp_port,
            udp_port: props.udp_port,
            seed_nodes: props.seed_nodes.clone(),
            protocol_period: props.protocol_period,
            indirect_probes: props.indirect_probes,
            suspect_timeout: props.suspect_timeout,
            tcp_timeout: TCP_TIMEOUT,
        }
    }

    /// 校验端口与全部定时器间隔，保证 `interval`/`Instant + Duration` 运算安全。
    fn validate(&self) -> Result<(), DiscoveryError> {
        if self.tcp_port == 0 {
            return Err(DiscoveryError::Config(
                "Gossip TCP 端口必须在 1-65535 范围内".to_owned(),
            ));
        }
        if self.udp_port == 0 {
            return Err(DiscoveryError::Config(
                "Gossip UDP 端口必须在 1-65535 范围内".to_owned(),
            ));
        }
        validate_interval("Gossip 协议周期", self.protocol_period)?;
        validate_interval("Gossip SUSPECT 超时", self.suspect_timeout)?;
        validate_interval("Gossip TCP 超时", self.tcp_timeout)?;
        Ok(())
    }
}

/// Gossip/SWIM 发现 Provider。
pub struct GossipProvider {
    /// 共享运行期状态（引擎、回调、UDP 套接字与配置）。
    shared: Arc<GossipShared>,
    /// 自身 clientId（诊断用）。
    self_id: String,
    /// 停止信号发送端。
    stop_tx: watch::Sender<bool>,
    /// 主任务句柄（UDP 接收、TCP 监听、协议轮次、SUSPECT 扫描）。
    tasks: Vec<JoinHandle<()>>,
}

impl GossipProvider {
    /// 使用系统时钟启动 Provider。
    ///
    /// 形参 `config`：Provider 配置；
    /// 形参 `self_info`：自身对端信息（`clientId` 非空）；
    /// 形参 `callback`：对端上线/下线回调。
    pub async fn start(
        config: GossipProviderConfig,
        self_info: PeerInfo,
        callback: Arc<dyn DiscoveryCallback>,
    ) -> Result<Self, DiscoveryError> {
        Self::start_with_clock(config, self_info, callback, Arc::new(system_now_ms)).await
    }

    /// 使用指定时钟启动 Provider（测试注入假时钟）。
    ///
    /// 形参 `config`：Provider 配置；
    /// 形参 `self_info`：自身对端信息（`clientId` 非空）；
    /// 形参 `callback`：对端上线/下线回调；
    /// 形参 `now_ms`：返回当前 epoch 毫秒的函数。
    pub async fn start_with_clock(
        config: GossipProviderConfig,
        self_info: PeerInfo,
        callback: Arc<dyn DiscoveryCallback>,
        now_ms: NowMsFn,
    ) -> Result<Self, DiscoveryError> {
        config.validate()?;
        if self_info.client_id.trim().is_empty() {
            return Err(DiscoveryError::Config("自身 clientId 不能为空".to_owned()));
        }
        let seeds = resolve_seed_nodes(&config.seed_nodes).await;
        let tcp_listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, config.tcp_port)).await?;
        let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, config.udp_port)).await?;
        udp.set_broadcast(true)?;
        let engine_config = GossipEngineConfig {
            tcp_port: config.tcp_port,
            indirect_probes: config.indirect_probes,
            suspect_timeout_ms: duration_millis(config.suspect_timeout),
            rng_seed: rand::random::<u64>(),
        };
        let engine = GossipEngine::new(self_info.clone(), engine_config, (now_ms)());
        let shared = Arc::new(GossipShared {
            config: config.clone(),
            engine: Mutex::new(engine),
            callback,
            now_ms,
            udp,
        });
        let self_id = self_info.client_id.clone();
        let (stop_tx, stop_rx) = watch::channel(false);
        let tasks = vec![
            spawn_udp_receiver(Arc::clone(&shared), stop_rx.clone()),
            spawn_tcp_listener(tcp_listener, Arc::clone(&shared), stop_rx.clone()),
        ];
        info!(
            tcp_port = config.tcp_port,
            udp_port = config.udp_port,
            seeds = seeds.len(),
            "Gossip 发现已启动"
        );
        // 先向种子节点发送 JOIN 并合并应答，再启动协议与 SUSPECT 周期（对齐源启动顺序）。
        shared.join_cluster(seeds).await;
        let mut tasks = tasks;
        tasks.push(spawn_protocol_loop(Arc::clone(&shared), stop_rx.clone()));
        tasks.push(spawn_suspect_loop(Arc::clone(&shared), stop_rx));
        Ok(Self {
            shared,
            self_id,
            stop_tx,
            tasks,
        })
    }

    /// Provider 类型标识（对齐源 `"gossip"`）。
    pub fn provider_type(&self) -> &'static str {
        "gossip"
    }

    /// 自身 clientId（诊断用）。
    pub fn self_client_id(&self) -> &str {
        &self.self_id
    }

    /// 成员状态快照（诊断/测试用）。
    pub fn members(&self) -> BTreeMap<String, MemberState> {
        self.shared.lock_engine().members()
    }

    /// 手动触发一次 ALIVE 心跳广播（调试/强制刷新），失败仅记录日志。
    pub async fn trigger_heartbeat(&self) {
        let message = self.shared.lock_engine().alive_self_message();
        self.shared.broadcast_udp(&message).await;
    }

    /// 停止 Provider：向已知成员发送 LEAVE，通知任务退出并等待结束。
    pub async fn shutdown(mut self) {
        self.send_leave().await;
        let _ = self.stop_tx.send(true);
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
        info!("Gossip 发现已停止");
    }

    /// 立即中止 Provider（不发送 LEAVE，用于进程退出兜底与测试崩溃模拟）。
    pub fn abort(mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }

    /// 向已知成员逐个发送 LEAVE（源在停止前同步发送，失败忽略）。
    async fn send_leave(&self) {
        let (leave, members, tcp_port, self_id) = {
            let engine = self.shared.lock_engine();
            (
                engine.leave_message(),
                engine.members(),
                self.shared.config.tcp_port,
                engine.self_client_id().to_owned(),
            )
        };
        for (client_id, member) in members {
            if client_id == self_id {
                continue;
            }
            let Some(address) = tcp_address(&member.peer_info.ip, tcp_port) else {
                continue;
            };
            let _ = self.shared.send_tcp_exchange(address, leave.clone()).await;
        }
    }
}

impl Drop for GossipProvider {
    /// Provider 被丢弃时通知任务退出（未显式 shutdown 的兜底）。
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
    }
}

/// Provider 共享运行期状态（主任务与连接任务共享）。
struct GossipShared {
    /// Provider 配置。
    config: GossipProviderConfig,
    /// Gossip 引擎（互斥锁串行化状态访问）。
    engine: Mutex<GossipEngine>,
    /// 对端上线/下线回调。
    callback: Arc<dyn DiscoveryCallback>,
    /// 当前时间提供器。
    now_ms: NowMsFn,
    /// UDP 广播/接收共用的套接字（对齐源同一 DatagramSocket）。
    udp: UdpSocket,
}

impl GossipShared {
    /// 获取引擎锁；锁中毒时取回内部状态（引擎操作不会 panic）。
    fn lock_engine(&self) -> MutexGuard<'_, GossipEngine> {
        self.engine.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 当前时间（epoch 毫秒）。
    fn now(&self) -> i64 {
        (self.now_ms)()
    }

    /// 执行引擎产出的上层事件与网络指令（忽略 reply/probe）。
    async fn apply(&self, outcome: GossipOutcome) {
        let GossipOutcome {
            events, directives, ..
        } = outcome;
        for event in events {
            match event {
                GossipEvent::PeerAlive(peer) => self.callback.peer_discovered(peer),
                GossipEvent::PeerDead { client_id } => self.callback.peer_lost(&client_id),
            }
        }
        for directive in directives {
            match directive {
                GossipDirective::TcpSend { address, message } => {
                    let _ = self.send_tcp_exchange(address, message).await;
                }
                GossipDirective::UdpBroadcast(message) => self.broadcast_udp(&message).await,
            }
        }
    }

    /// 向 `255.255.255.255:udpPort` 广播消息；序列化或发送失败仅记录日志。
    ///
    /// 形参 `message`：待广播消息。
    async fn broadcast_udp(&self, message: &GossipMessage) {
        let payload = match serde_json::to_vec(message) {
            Ok(payload) => payload,
            Err(error) => {
                warn!(%error, "Gossip UDP 广播序列化失败");
                return;
            }
        };
        if payload.len() > MAX_UDP_PACKET_SIZE {
            warn!(
                length = payload.len(),
                "Gossip UDP 广播超过 4096 字节，跳过"
            );
            return;
        }
        let address = SocketAddr::new(IpAddr::V4(BROADCAST_ADDRESS), self.config.udp_port);
        if let Err(error) = self.udp.send_to(&payload, address).await {
            warn!(%error, "Gossip UDP 广播失败");
        }
    }

    /// 通过 TCP 发送消息并等待一帧应答（3 秒超时，失败返回 `None`）。
    ///
    /// 形参 `address`：目标地址；
    /// 形参 `message`：待发送消息。
    async fn send_tcp_exchange(
        &self,
        address: SocketAddr,
        message: GossipMessage,
    ) -> Option<GossipMessage> {
        match exchange(address, message, self.config.tcp_timeout).await {
            Ok(reply) => reply,
            Err(error) => {
                debug!(%address, %error, "Gossip TCP 交换失败");
                None
            }
        }
    }

    /// 处理一个入站 TCP 连接：读取一帧、分发状态机并回写同步应答。
    ///
    /// 形参 `stream`：已接受的 TCP 连接。
    async fn handle_connection(&self, mut stream: TcpStream) {
        let message = match timeout(self.config.tcp_timeout, read_frame(&mut stream)).await {
            Ok(Ok(Some(message))) => message,
            Ok(Ok(None)) => return,
            Ok(Err(error)) => {
                debug!(%error, "Gossip TCP 读取失败");
                return;
            }
            Err(_) => {
                debug!("Gossip TCP 读取超时");
                return;
            }
        };
        debug!(
            kind = ?message.kind,
            sender_id = %message.sender_id,
            "Gossip TCP 收到消息"
        );
        let now = self.now();
        let outcome = self.lock_engine().on_message(&message, now);
        if message.kind == GossipType::PingReq {
            if let Some(probe) = outcome.probe.clone() {
                let ping = self.lock_engine().ping_message();
                let probe_reply = self.send_tcp_exchange(probe.address, ping).await;
                let (reply, merge_outcome) = {
                    let now = self.now();
                    self.lock_engine()
                        .finish_ping_req(&probe.target_id, probe_reply.as_ref(), now)
                };
                write_reply(&mut stream, &reply).await;
                self.apply(merge_outcome).await;
            } else if let Some(reply) = &outcome.reply {
                write_reply(&mut stream, reply).await;
            }
            self.apply(outcome).await;
            return;
        }
        if let Some(reply) = &outcome.reply {
            write_reply(&mut stream, reply).await;
        }
        self.apply(outcome).await;
    }

    /// 执行一次协议轮次：PING 目标，失败后按代理顺序间接探测，全部失败标记 SUSPECT。
    async fn protocol_round(&self) {
        let attempt = self.lock_engine().protocol_round();
        let Some(attempt) = attempt else {
            return;
        };
        let reply = self
            .send_tcp_exchange(attempt.address, attempt.message.clone())
            .await;
        if reply
            .as_ref()
            .is_some_and(|message| message.kind == GossipType::Ack)
        {
            let now = self.now();
            let outcome = self.lock_engine().on_ping_reply(reply.as_ref(), now);
            self.apply(outcome).await;
            return;
        }
        let mut reachable = false;
        for proxy in attempt.proxies {
            let request = self.lock_engine().ping_req_message(&attempt.target_id);
            let response = self.send_tcp_exchange(proxy.address, request).await;
            let (probe_reachable, merge_outcome) = {
                let now = self.now();
                self.lock_engine().on_probe_reply(response.as_ref(), now)
            };
            self.apply(merge_outcome).await;
            if probe_reachable {
                reachable = true;
                break;
            }
        }
        if !reachable {
            let outcome = {
                let now = self.now();
                self.lock_engine().on_probes_failed(
                    &attempt.target_id,
                    attempt.target_incarnation,
                    now,
                )
            };
            self.apply(outcome).await;
        }
    }

    /// 执行一次 SUSPECT 超时扫描并广播 DEAD。
    async fn suspect_tick(&self) {
        let outcome = {
            let now = self.now();
            self.lock_engine().tick_suspects(now)
        };
        self.apply(outcome).await;
    }

    /// 向种子节点发送 JOIN 并合并应答成员表（源丢弃应答，见 P-229）。
    ///
    /// 形参 `seeds`：已解析的种子地址列表。
    async fn join_cluster(&self, seeds: Vec<SocketAddr>) {
        let join = self.lock_engine().join_message();
        for seed in seeds {
            let reply = self.send_tcp_exchange(seed, join.clone()).await;
            if let Some(reply) = reply {
                let now = self.now();
                let outcome = self.lock_engine().on_message(&reply, now);
                self.apply(outcome).await;
            }
        }
    }
}

/// 建立 TCP 连接、写入一帧并读取一帧应答。
///
/// 形参 `address`：目标地址；
/// 形参 `message`：待发送消息；
/// 形参 `tcp_timeout`：连接超时与读写超时（分别计时，对齐源两条 3 秒超时）。
async fn exchange(
    address: SocketAddr,
    message: GossipMessage,
    tcp_timeout: Duration,
) -> IoResult<Option<GossipMessage>> {
    // 连接超时与读超时分开计时（对齐源 connect 3s + SO_TIMEOUT 3s）。
    let mut stream = timeout(tcp_timeout, TcpStream::connect(address))
        .await
        .map_err(|_| IoError::new(ErrorKind::TimedOut, "Gossip TCP 连接超时"))??;
    let frame = encode_tcp_frame(&message).map_err(IoError::other)?;
    timeout(tcp_timeout, async {
        stream.write_all(&frame).await?;
        stream.flush().await?;
        read_frame(&mut stream).await
    })
    .await
    .map_err(|_| IoError::new(ErrorKind::TimedOut, "Gossip TCP 读写超时"))?
}

/// 读取一帧 TCP 消息：4 字节大端长度 + JSON。
///
/// 形参 `stream`：TCP 连接。
async fn read_frame(stream: &mut TcpStream) -> std::io::Result<Option<GossipMessage>> {
    let mut length_bytes = [0_u8; 4];
    stream.read_exact(&mut length_bytes).await?;
    let Some(length) = frame_payload_len(length_bytes) else {
        warn!(
            prefix = i32::from_be_bytes(length_bytes),
            "Gossip TCP 帧长度异常"
        );
        return Ok(None);
    };
    let mut payload = vec![0_u8; length];
    stream.read_exact(&mut payload).await?;
    Ok(decode_tcp_payload(&payload))
}

/// 回写一帧同步应答；失败仅记录调试日志（连接可能已由对端关闭）。
///
/// 形参 `stream`：TCP 连接；
/// 形参 `message`：应答消息。
async fn write_reply(stream: &mut TcpStream, message: &GossipMessage) {
    let frame = match encode_tcp_frame(message) {
        Ok(frame) => frame,
        Err(error) => {
            warn!(%error, "Gossip TCP 应答编码失败");
            return;
        }
    };
    if let Err(error) = stream.write_all(&frame).await {
        debug!(%error, "Gossip TCP 应答写出失败");
    }
    let _ = stream.flush().await;
}

/// 生成 UDP 接收任务。
///
/// 形参 `shared`：Provider 共享状态；
/// 形参 `stop`：停止信号接收端。
fn spawn_udp_receiver(
    shared: Arc<GossipShared>,
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = vec![0_u8; MAX_UDP_PACKET_SIZE];
        loop {
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                received = shared.udp.recv_from(&mut buffer) => {
                    match received {
                        Ok((length, address)) => {
                            let message: GossipMessage = match serde_json::from_slice(&buffer[..length]) {
                                Ok(message) => message,
                                Err(error) => {
                                    warn!(%error, from = %address, "Gossip UDP 消息解析失败");
                                    continue;
                                }
                            };
                            // 源仅处理状态广播（ALIVE/SUSPECT/DEAD），其余类型忽略。
                            if !matches!(
                                message.kind,
                                GossipType::Alive | GossipType::Suspect | GossipType::Dead
                            ) {
                                continue;
                            }
                            debug!(
                                kind = ?message.kind,
                                sender_id = %message.sender_id,
                                from = %address,
                                "Gossip UDP 收到状态消息"
                            );
                            let outcome = {
                                let now = shared.now();
                                shared.lock_engine().on_message(&message, now)
                            };
                            shared.apply(outcome).await;
                        }
                        Err(error) => {
                            if *stop.borrow() {
                                break;
                            }
                            warn!(%error, "Gossip UDP 接收异常");
                        }
                    }
                }
            }
        }
        debug!("Gossip UDP 接收任务退出");
    })
}

/// 生成 TCP 监听任务：每连接派生独立处理任务。
///
/// 形参 `listener`：TCP 监听套接字；
/// 形参 `shared`：Provider 共享状态；
/// 形参 `stop`：停止信号接收端。
fn spawn_tcp_listener(
    listener: TcpListener,
    shared: Arc<GossipShared>,
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, address)) => {
                            debug!(%address, "Gossip TCP 接受连接");
                            let shared = Arc::clone(&shared);
                            tokio::spawn(async move {
                                shared.handle_connection(stream).await;
                            });
                        }
                        Err(error) => {
                            if *stop.borrow() {
                                break;
                            }
                            warn!(%error, "Gossip TCP 接受连接异常");
                        }
                    }
                }
            }
        }
        debug!("Gossip TCP 监听任务退出");
    })
}

/// 生成协议轮次任务（首个 tick 延迟一个周期，对齐源初始延迟）。
///
/// 形参 `shared`：Provider 共享状态；
/// 形参 `stop`：停止信号接收端。
fn spawn_protocol_loop(
    shared: Arc<GossipShared>,
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let period = shared.config.protocol_period;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => shared.protocol_round().await,
            }
        }
        debug!("Gossip 协议任务退出");
    })
}

/// 生成 SUSPECT 超时扫描任务（初始延迟与周期均为 `suspectTimeout`，对齐源）。
///
/// 形参 `shared`：Provider 共享状态；
/// 形参 `stop`：停止信号接收端。
fn spawn_suspect_loop(
    shared: Arc<GossipShared>,
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let period = shared.config.suspect_timeout;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => shared.suspect_tick().await,
            }
        }
        debug!("Gossip SUSPECT 扫描任务退出");
    })
}

/// 解析种子节点列表：`host:port` 文本通过系统解析器得到地址；失败条目跳过并告警。
///
/// 形参 `seed_nodes`：配置中的种子文本列表。
async fn resolve_seed_nodes(seed_nodes: &[String]) -> Vec<SocketAddr> {
    let mut resolved = Vec::new();
    for node in seed_nodes {
        match tokio::net::lookup_host(node.as_str()).await {
            Ok(mut addresses) => match addresses.next() {
                Some(address) => resolved.push(address),
                None => warn!(node = node.as_str(), "种子节点解析结果为空"),
            },
            Err(error) => warn!(node = node.as_str(), %error, "种子节点地址解析失败"),
        }
    }
    resolved
}

/// 将对端 IP 文本与统一 TCP 端口组合为地址；非法 IP 返回 `None`。
///
/// 形参 `ip`：IP 文本；
/// 形参 `tcp_port`：统一 TCP 端口。
fn tcp_address(ip: &str, tcp_port: u16) -> Option<SocketAddr> {
    let ip: IpAddr = ip.trim().parse().ok()?;
    Some(SocketAddr::new(ip, tcp_port))
}

/// 将时长转换为毫秒（超出 `i64` 时饱和）。
///
/// 形参 `duration`：待转换时长。
fn duration_millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::{Ipv4Addr, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::{GossipProvider, GossipProviderConfig};
    use crate::discovery::model::PeerInfo;
    use crate::discovery::{
        DiscoveryCallback, GossipMessage, GossipProperties, GossipType, MAX_INTERVAL_SECONDS,
        MemberState, MemberStatus, decode_tcp_payload, encode_tcp_frame, frame_payload_len,
    };

    /// 记录回调：收集发现与下线事件。
    #[derive(Default)]
    struct RecordingCallback {
        /// 已发现对端。
        discovered: Mutex<Vec<PeerInfo>>,
        /// 已下线 clientId。
        lost: Mutex<Vec<String>>,
    }

    impl RecordingCallback {
        /// 是否已发现指定 clientId。
        fn contains(&self, client_id: &str) -> bool {
            self.discovered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|peer| peer.client_id == client_id)
        }

        /// 是否已收到指定 clientId 的下线事件。
        fn lost_contains(&self, client_id: &str) -> bool {
            self.lost
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|id| id == client_id)
        }

        /// 等待条件成立（最多 `timeout`）。
        async fn wait_until(
            &self,
            timeout_duration: Duration,
            condition: impl Fn(&Self) -> bool,
        ) -> bool {
            let deadline = tokio::time::Instant::now() + timeout_duration;
            while tokio::time::Instant::now() < deadline {
                if condition(self) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            condition(self)
        }
    }

    impl DiscoveryCallback for RecordingCallback {
        fn peer_discovered(&self, peer: PeerInfo) {
            self.discovered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(peer);
        }

        fn peer_lost(&self, client_id: &str) {
            self.lost
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(client_id.to_owned());
        }
    }

    /// 从配置属性映射 Provider 配置。
    #[test]
    fn should_map_provider_config_from_properties() {
        let props = GossipProperties {
            enabled: true,
            tcp_port: 54322,
            udp_port: 54323,
            seed_nodes: vec!["192.168.1.1:54322".to_owned()],
            protocol_period: Duration::from_secs(1),
            indirect_probes: 3,
            suspect_timeout: Duration::from_secs(5),
        };
        let config = GossipProviderConfig::from_properties(&props);
        assert_eq!(config.tcp_port, 54322);
        assert_eq!(config.udp_port, 54323);
        assert_eq!(config.seed_nodes, vec!["192.168.1.1:54322".to_owned()]);
        assert_eq!(config.protocol_period, Duration::from_secs(1));
        assert_eq!(config.indirect_probes, 3);
        assert_eq!(config.suspect_timeout, Duration::from_secs(5));
        assert_eq!(config.tcp_timeout, Duration::from_millis(3_000));
    }

    /// 空自身 clientId 拒绝启动。
    #[tokio::test]
    async fn should_reject_empty_self_client_id() {
        let config = GossipProviderConfig {
            tcp_port: free_tcp_port(),
            udp_port: free_udp_port(),
            seed_nodes: Vec::new(),
            protocol_period: Duration::from_millis(100),
            indirect_probes: 3,
            suspect_timeout: Duration::from_millis(300),
            tcp_timeout: Duration::from_millis(200),
        };
        let self_info = PeerInfo::new("", "n", "127.0.0.1", 8080, vec![], 0, BTreeMap::new());
        let result =
            GossipProvider::start(config, self_info, Arc::new(RecordingCallback::default())).await;
        assert!(result.is_err());
    }

    /// 启动 Provider 并在端口被抢占时重试（最多 5 次，每次重新分配端口）。
    ///
    /// 形参 `label`：节点名称（失败信息）；
    /// 形参 `self_peer`：自身对端信息；
    /// 形参 `callback`：状态回调；
    /// 形参 `build_config`：以 `(tcp_port, udp_port)` 构造配置的闭包（可捕获种子地址）。
    async fn start_with_retry(
        label: &str,
        self_peer: PeerInfo,
        callback: Arc<dyn DiscoveryCallback>,
        build_config: impl Fn(u16, u16) -> GossipProviderConfig,
    ) -> (GossipProvider, u16) {
        let mut last_error = None;
        for _ in 0..5 {
            let tcp_port = free_tcp_port();
            let udp_port = free_udp_port();
            let config = build_config(tcp_port, udp_port);
            match GossipProvider::start(config, self_peer.clone(), Arc::clone(&callback)).await {
                Ok(provider) => return (provider, tcp_port),
                Err(error) => last_error = Some(error),
            }
        }
        panic!("启动{label}失败（端口重试 5 次）: {last_error:?}");
    }

    /// 两节点回环测试：种子 JOIN 双向互见（源协议假定所有节点共享同一 TCP 端口，
    /// 同机不同端口的 PING 会指回自身，故 DEAD 判定由独立用例覆盖）。
    #[tokio::test]
    async fn should_discover_each_other_via_seed_join() {
        let callback_a = Arc::new(RecordingCallback::default());
        let callback_b = Arc::new(RecordingCallback::default());
        let peer_b = PeerInfo::new(
            "node-b",
            "节点 B",
            "127.0.0.1",
            8081,
            Vec::new(),
            0,
            BTreeMap::new(),
        );
        let callback_b_trait: Arc<dyn DiscoveryCallback> = callback_b.clone();
        let (provider_b, b_tcp) = start_with_retry(
            "节点 B",
            peer_b,
            callback_b_trait,
            |tcp_port, udp_port| GossipProviderConfig {
                tcp_port,
                udp_port,
                seed_nodes: Vec::new(),
                protocol_period: Duration::from_millis(100),
                indirect_probes: 3,
                suspect_timeout: Duration::from_millis(300),
                tcp_timeout: Duration::from_millis(500),
            },
        )
        .await;

        let peer_a = PeerInfo::new(
            "node-a",
            "节点 A",
            "127.0.0.1",
            8080,
            Vec::new(),
            0,
            BTreeMap::new(),
        );
        let callback_a_trait: Arc<dyn DiscoveryCallback> = callback_a.clone();
        let (provider_a, _) = start_with_retry(
            "节点 A",
            peer_a,
            callback_a_trait,
            |tcp_port, udp_port| GossipProviderConfig {
                tcp_port,
                udp_port,
                seed_nodes: vec![format!("127.0.0.1:{b_tcp}")],
                protocol_period: Duration::from_millis(100),
                indirect_probes: 3,
                suspect_timeout: Duration::from_millis(300),
                tcp_timeout: Duration::from_millis(500),
            },
        )
        .await;

        assert!(
            callback_a
                .wait_until(Duration::from_secs(3), |callback| callback
                    .contains("node-b"))
                .await,
            "节点 A 应通过 JOIN/ACK 发现节点 B"
        );
        assert!(
            callback_b
                .wait_until(Duration::from_secs(3), |callback| callback
                    .contains("node-a"))
                .await,
            "节点 B 应通过 JOIN 携带的成员表发现节点 A"
        );
        provider_b.shutdown().await;
        provider_a.abort();
    }

    /// 对端不可达：协议轮次失败 → SUSPECT → 超时 DEAD 并上报下线。
    ///
    /// 用假种子服务器返回一个不可达 IP（TEST-NET）的成员，避免依赖真实对端进程；
    /// TCP 超时缩短到 200ms，SUSPECT 超时 300ms，便于快速验证完整回调链路。
    #[tokio::test]
    async fn should_emit_offline_when_peer_unreachable() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("绑定假种子监听");
        let seed_port = listener.local_addr().expect("读取假种子地址").port();
        let fake_seed = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("接受 JOIN 连接");
            let mut length_bytes = [0_u8; 4];
            stream
                .read_exact(&mut length_bytes)
                .await
                .expect("读取帧头");
            let length = frame_payload_len(length_bytes).expect("帧长度合法");
            let mut payload = vec![0_u8; length];
            stream.read_exact(&mut payload).await.expect("读取帧负载");
            let join = decode_tcp_payload(&payload).expect("解析 JOIN");
            assert_eq!(join.kind, GossipType::Join);
            let mut members = BTreeMap::new();
            members.insert(
                "ghost".to_owned(),
                MemberState::new(
                    PeerInfo::new(
                        "ghost",
                        "不可达节点",
                        // TEST-NET-1 地址：不可路由，连接超时/主机不可达。
                        "192.0.2.10",
                        8082,
                        Vec::new(),
                        0,
                        BTreeMap::new(),
                    ),
                    0,
                    MemberStatus::Alive,
                    1,
                ),
            );
            let ack = GossipMessage::ack("fake-seed", 0, members);
            let frame = encode_tcp_frame(&ack).expect("编码 ACK");
            stream.write_all(&frame).await.expect("写出 ACK");
            let _ = stream.shutdown().await;
        });

        let callback = Arc::new(RecordingCallback::default());
        let self_info = PeerInfo::new(
            "node-a",
            "节点 A",
            "127.0.0.1",
            8080,
            Vec::new(),
            0,
            BTreeMap::new(),
        );
        let callback_trait: Arc<dyn DiscoveryCallback> = callback.clone();
        let (provider, _) = start_with_retry(
            "节点 A",
            self_info,
            callback_trait,
            |tcp_port, udp_port| GossipProviderConfig {
                tcp_port,
                udp_port,
                seed_nodes: vec![format!("127.0.0.1:{seed_port}")],
                protocol_period: Duration::from_millis(100),
                indirect_probes: 3,
                suspect_timeout: Duration::from_millis(300),
                tcp_timeout: Duration::from_millis(200),
            },
        )
        .await;
        fake_seed.await.expect("假种子任务不应 panic");

        assert!(
            callback
                .wait_until(Duration::from_secs(2), |callback| callback
                    .contains("ghost"))
                .await,
            "应通过种子 ACK 发现 ghost"
        );
        assert!(
            callback
                .wait_until(Duration::from_secs(5), |callback| callback
                    .lost_contains("ghost"))
                .await,
            "ghost 不可达应在 SUSPECT 超时后判定 DEAD 并上报下线；当前成员: {:?}",
            provider.members()
        );
        assert!(!provider.members().contains_key("ghost"));
        provider.shutdown().await;
    }

    /// 非法端口/定时器配置在监听与派生任务之前返回错误（避免 interval panic）。
    #[tokio::test]
    async fn should_reject_invalid_timing_before_listening() {
        let self_info = PeerInfo::new(
            "node-a",
            "节点 A",
            "127.0.0.1",
            8080,
            Vec::new(),
            0,
            BTreeMap::new(),
        );
        let callback: Arc<dyn DiscoveryCallback> = Arc::new(RecordingCallback::default());
        let max_seconds = MAX_INTERVAL_SECONDS;
        let cases = [
            (
                "TCP 端口 0",
                0_u16,
                free_udp_port(),
                Duration::from_millis(100),
                Duration::from_millis(300),
                Duration::from_millis(300),
            ),
            (
                "UDP 端口 0",
                free_tcp_port(),
                0_u16,
                Duration::from_millis(100),
                Duration::from_millis(300),
                Duration::from_millis(300),
            ),
            (
                "协议周期 0",
                free_tcp_port(),
                free_udp_port(),
                Duration::ZERO,
                Duration::from_millis(300),
                Duration::from_millis(300),
            ),
            (
                "SUSPECT 超时 0",
                free_tcp_port(),
                free_udp_port(),
                Duration::from_millis(100),
                Duration::ZERO,
                Duration::from_millis(300),
            ),
            (
                "TCP 超时 0",
                free_tcp_port(),
                free_udp_port(),
                Duration::from_millis(100),
                Duration::from_millis(300),
                Duration::ZERO,
            ),
            (
                "协议周期超上限",
                free_tcp_port(),
                free_udp_port(),
                Duration::from_secs(max_seconds + 1),
                Duration::from_millis(300),
                Duration::from_millis(300),
            ),
            (
                "SUSPECT 超时超上限",
                free_tcp_port(),
                free_udp_port(),
                Duration::from_millis(100),
                Duration::from_secs(max_seconds + 1),
                Duration::from_millis(300),
            ),
            (
                "TCP 超时超上限",
                free_tcp_port(),
                free_udp_port(),
                Duration::from_millis(100),
                Duration::from_millis(300),
                Duration::from_secs(max_seconds + 1),
            ),
        ];
        for (label, tcp_port, udp_port, protocol_period, suspect_timeout, tcp_timeout) in cases {
            let config = GossipProviderConfig {
                tcp_port,
                udp_port,
                seed_nodes: Vec::new(),
                protocol_period,
                indirect_probes: 3,
                suspect_timeout,
                tcp_timeout,
            };
            let result =
                GossipProvider::start(config, self_info.clone(), Arc::clone(&callback)).await;
            assert!(result.is_err(), "{label} 应在启动前被拒绝");
        }
    }

    /// 绑定临时 TCP 端口并立即释放，返回端口号。
    fn free_tcp_port() -> u16 {
        let listener = StdTcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("绑定临时 TCP 端口");
        listener.local_addr().expect("读取本地地址").port()
    }

    /// 绑定临时 UDP 端口并立即释放，返回端口号。
    fn free_udp_port() -> u16 {
        let socket = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("绑定临时 UDP 端口");
        socket.local_addr().expect("读取本地地址").port()
    }
}
