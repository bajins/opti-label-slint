//! UDP 组播发现：报文编解码与组播心跳 Provider。
//!
//! 报文格式对齐源 `UdpMessageCodec`：1 字节协议版本 `0x01` + 4 字节大端 JSON 长度 +
//! UTF-8 JSON `PeerInfo`，整包最大 4096 字节（源接收缓冲上限）。解码严格校验长度与
//! 总长一致、版本、JSON 合法性与非空 `clientId`，失败返回 `None`（不 panic）。
//!
//! Provider 绑定 `0.0.0.0:multicastPort` 并加入组播组：发送端每 `heartbeatInterval`
//! 向 `group:port` 发送自身 `PeerInfo`（`lastSeen` 刷新为发送时刻，TTL 按配置）；接收端
//! 解码后过滤自身 `clientId`，其余交给 [`DiscoveryCallback`]。套接字按 Java
//! `MulticastSocket` 语义开启 `SO_REUSEADDR`，允许同机多实例/测试共享组播端口；网卡按
//! 配置名称或「非回环、含 IPv4 地址」自动选择并记录实际选择。发送/接收错误仅记录日志，
//! 不终止循环；[`UdpMulticastProvider::shutdown`] 停止任务并释放端口。

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket as StdUdpSocket};
use std::sync::Arc;
#[cfg(test)]
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use network_interface::Addr;
use network_interface::NetworkInterface as NetworkInterfaceInfo;
use network_interface::NetworkInterfaceConfig;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::discovery::model::PeerInfo;
use crate::discovery::{
    DiscoveryCallback, DiscoveryError, NowMsFn, UdpProperties, system_now_ms, validate_interval,
};

/// UDP 组播报文编解码。
pub struct UdpMessageCodec;

impl UdpMessageCodec {
    /// 当前协议版本号。
    pub const PROTOCOL_VERSION: u8 = 0x01;
    /// 报文头长度：1 字节版本 + 4 字节长度。
    pub const HEADER_LENGTH: usize = 5;
    /// UDP 报文最大长度（对齐源接收缓冲 4096 字节）。
    pub const MAX_PACKET_SIZE: usize = 4096;

    /// 将 [`PeerInfo`] 编码为 UDP 报文。
    ///
    /// 形参 `peer`：待编码的对端信息。
    ///
    /// 返回值：`0x01 + int32 大端长度 + UTF-8 JSON`；序列化失败或整包超过 4096
    /// 字节时返回 [`DiscoveryError::Codec`]。
    pub fn encode(peer: &PeerInfo) -> Result<Vec<u8>, DiscoveryError> {
        let json = serde_json::to_vec(peer)
            .map_err(|error| DiscoveryError::Codec(format!("PeerInfo 序列化失败: {error}")))?;
        let total = Self::HEADER_LENGTH + json.len();
        if total > Self::MAX_PACKET_SIZE {
            return Err(DiscoveryError::Codec(format!(
                "UDP 报文超过 {} 字节: {total}",
                Self::MAX_PACKET_SIZE
            )));
        }
        let mut packet = Vec::with_capacity(total);
        packet.push(Self::PROTOCOL_VERSION);
        // 长度字段为大端 int32；总长受 4096 限制，转换必然成功。
        let json_len = i32::try_from(json.len())
            .map_err(|_| DiscoveryError::Codec("UDP 报文长度超出 int32".to_owned()))?;
        packet.extend_from_slice(&json_len.to_be_bytes());
        packet.extend_from_slice(&json);
        Ok(packet)
    }

    /// 将 UDP 报文解码为 [`PeerInfo`]。
    ///
    /// 形参 `data`：完整报文字节（含 5 字节头）。
    ///
    /// 返回值：版本、长度、UTF-8、JSON 与非空 `clientId` 均合法时返回对端信息，
    /// 否则返回 `None` 并记录告警（对齐源返回 `null`）。
    pub fn decode(data: &[u8]) -> Option<PeerInfo> {
        if data.len() < Self::HEADER_LENGTH {
            warn!(
                length = data.len(),
                "UDP 报文长度不足，期望至少 {} 字节",
                Self::HEADER_LENGTH
            );
            return None;
        }
        if data.len() > Self::MAX_PACKET_SIZE {
            warn!(length = data.len(), "UDP 报文超过最大长度，丢弃");
            return None;
        }
        let version = data[0];
        if version != Self::PROTOCOL_VERSION {
            warn!(
                expected = Self::PROTOCOL_VERSION,
                actual = version,
                "UDP 报文版本不匹配"
            );
            return None;
        }
        let json_len = i32::from_be_bytes([data[1], data[2], data[3], data[4]]);
        if json_len <= 0 {
            warn!(json_len, "UDP 报文 JSON 长度非法");
            return None;
        }
        let json_len = json_len as usize;
        // 严格一致：拒绝截断报文与尾随垃圾（P-226）。
        if json_len != data.len() - Self::HEADER_LENGTH {
            warn!(
                json_len,
                remaining = data.len() - Self::HEADER_LENGTH,
                "UDP 报文 JSON 长度与总长不一致"
            );
            return None;
        }
        let peer: PeerInfo = match serde_json::from_slice(&data[Self::HEADER_LENGTH..]) {
            Ok(peer) => peer,
            Err(error) => {
                warn!(%error, "UDP 报文 JSON 解析失败");
                return None;
            }
        };
        if peer.client_id.trim().is_empty() {
            warn!("UDP 报文缺少 clientId，丢弃");
            return None;
        }
        Some(peer)
    }
}

/// UDP 组播 Provider 配置（组播地址已解析）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdpProviderConfig {
    /// 组播组地址。
    pub multicast_group: Ipv4Addr,
    /// 组播端口。
    pub multicast_port: u16,
    /// 心跳发送间隔。
    pub heartbeat_interval: Duration,
    /// 组播 TTL（0-255）。
    pub ttl: u32,
    /// 绑定网卡名称（`None` 表示自动选择）。
    pub network_interface: Option<String>,
}

impl UdpProviderConfig {
    /// 从配置属性解析组播地址并校验数值范围。
    ///
    /// 形参 `props`：`discovery.udp` 配置属性。
    ///
    /// 返回值：解析后的 Provider 配置；组播地址非法/非组播地址、端口为 0、心跳间隔
    /// 为 0 或超出安全上限、TTL 超范围时返回 [`DiscoveryError::Config`]。
    pub fn from_properties(props: &UdpProperties) -> Result<Self, DiscoveryError> {
        let group: Ipv4Addr = props.multicast_group.trim().parse().map_err(|_| {
            DiscoveryError::Config(format!("组播地址非法: {}", props.multicast_group))
        })?;
        let config = Self {
            multicast_group: group,
            multicast_port: props.multicast_port,
            heartbeat_interval: props.heartbeat_interval,
            ttl: props.ttl,
            network_interface: props.network_interface.clone(),
        };
        config.validate()?;
        Ok(config)
    }

    /// 校验 Provider 配置，保证定时器间隔非零且在安全上限内。
    fn validate(&self) -> Result<(), DiscoveryError> {
        if !self.multicast_group.is_multicast() {
            return Err(DiscoveryError::Config(format!(
                "组播地址不在组播范围: {}",
                self.multicast_group
            )));
        }
        if self.multicast_port == 0 {
            return Err(DiscoveryError::Config(
                "组播端口必须在 1-65535 范围内".to_owned(),
            ));
        }
        validate_interval("UDP 组播心跳间隔", self.heartbeat_interval)?;
        if self.ttl > 255 {
            return Err(DiscoveryError::Config(format!(
                "组播 TTL 超出 0-255: {}",
                self.ttl
            )));
        }
        Ok(())
    }
}

/// UDP 组播发现 Provider：加入组播组、周期心跳与接收分发。
pub struct UdpMulticastProvider {
    /// 组播发送/接收共用的套接字（对齐源 MulticastSocket 同口收发）。
    socket: Arc<UdpSocket>,
    /// 组播目标地址。
    group: SocketAddrV4,
    /// 自身对端信息（心跳载荷）。
    self_info: PeerInfo,
    /// 当前时间提供器。
    now_ms: NowMsFn,
    /// 停止信号。
    stop_tx: watch::Sender<bool>,
    /// 后台任务句柄。
    tasks: Vec<JoinHandle<()>>,
    /// 实际选择的网卡描述（日志与诊断）。
    interface_description: String,
}

impl UdpMulticastProvider {
    /// 使用系统时钟启动 Provider。
    ///
    /// 形参 `config`：已解析的组播配置；
    /// 形参 `self_info`：自身对端信息（`clientId` 非空）；
    /// 形参 `callback`：接收回调。
    pub async fn start(
        config: UdpProviderConfig,
        self_info: PeerInfo,
        callback: Arc<dyn DiscoveryCallback>,
    ) -> Result<Self, DiscoveryError> {
        Self::start_with_clock(config, self_info, callback, Arc::new(system_now_ms)).await
    }

    /// 使用指定时钟启动 Provider（测试注入假时钟）。
    ///
    /// 形参 `config`：已解析的组播配置；
    /// 形参 `self_info`：自身对端信息（`clientId` 非空）；
    /// 形参 `callback`：接收回调；
    /// 形参 `now_ms`：返回当前 epoch 毫秒的函数。
    pub async fn start_with_clock(
        config: UdpProviderConfig,
        self_info: PeerInfo,
        callback: Arc<dyn DiscoveryCallback>,
        now_ms: NowMsFn,
    ) -> Result<Self, DiscoveryError> {
        config.validate()?;
        if self_info.client_id.trim().is_empty() {
            return Err(DiscoveryError::Config("自身 clientId 不能为空".to_owned()));
        }
        let (interface_name, interface_ip) = resolve_multicast_interface(&config);
        let socket = create_multicast_socket(config.multicast_port, interface_ip)?;
        let join_address = interface_ip.unwrap_or(Ipv4Addr::UNSPECIFIED);
        if let Err(error) = socket.join_multicast_v4(config.multicast_group, join_address) {
            warn!(
                group = %config.multicast_group,
                interface = %join_address,
                %error,
                "加入 UDP 组播组失败"
            );
            return Err(DiscoveryError::Network(error));
        }
        socket.set_multicast_ttl_v4(config.ttl)?;
        // 组播回环默认开启（源 MulticastSocket 默认），便于同机调试与多实例测试。
        socket.set_multicast_loop_v4(true)?;
        let socket = Arc::new(socket);
        let group = SocketAddrV4::new(config.multicast_group, config.multicast_port);
        let interface_description = match (&interface_name, interface_ip) {
            (Some(name), Some(ip)) => format!("{name} ({ip})"),
            _ => "默认接口".to_owned(),
        };
        info!(
            group = %group,
            interface = %interface_description,
            ttl = config.ttl,
            "UDP 组播发现已启动"
        );

        let (stop_tx, stop_rx) = watch::channel(false);
        let tasks = vec![
            spawn_receiver(
                Arc::clone(&socket),
                self_info.client_id.clone(),
                Arc::clone(&callback),
                stop_rx.clone(),
            ),
            spawn_heartbeat(
                Arc::clone(&socket),
                group,
                self_info.clone(),
                config.heartbeat_interval,
                now_ms.clone(),
                stop_rx,
            ),
        ];

        Ok(Self {
            socket,
            group,
            self_info,
            now_ms,
            stop_tx,
            tasks,
            interface_description,
        })
    }

    /// Provider 类型标识（对齐源 `"udp-multicast"`）。
    pub fn provider_type(&self) -> &'static str {
        "udp-multicast"
    }

    /// 实际选择的网卡描述（诊断用）。
    pub fn interface_description(&self) -> &str {
        &self.interface_description
    }

    /// 手动触发一次组播心跳（调试/强制刷新），发送失败仅记录日志。
    pub async fn trigger_heartbeat(&self) {
        if let Err(error) =
            send_heartbeat(&self.socket, self.group, &self.self_info, &self.now_ms).await
        {
            warn!(%error, "UDP 组播手动心跳触发失败");
        }
    }

    /// 停止 Provider：通知任务退出并等待其结束，随后释放套接字。
    pub async fn shutdown(mut self) {
        let _ = self.stop_tx.send(true);
        for task in self.tasks.drain(..) {
            let _ = task.await;
        }
        info!("UDP 组播发现已停止");
    }

    /// 立即中止 Provider（不等待任务，用于进程退出兜底与测试崩溃模拟）。
    pub fn abort(mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

impl Drop for UdpMulticastProvider {
    /// Provider 被丢弃时通知任务退出（未显式 shutdown 的兜底）。
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
    }
}

/// 接收任务：循环读取组播报文，解码后过滤自身并回调。
///
/// 形参 `socket`：组播套接字；
/// 形参 `self_id`：自身 clientId（过滤自身心跳）；
/// 形参 `callback`：接收回调；
/// 形参 `stop`：停止信号接收端。
fn spawn_receiver(
    socket: Arc<UdpSocket>,
    self_id: String,
    callback: Arc<dyn DiscoveryCallback>,
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = vec![0_u8; UdpMessageCodec::MAX_PACKET_SIZE];
        loop {
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                received = socket.recv_from(&mut buffer) => {
                    match received {
                        Ok((length, address)) => {
                            let Some(peer) = UdpMessageCodec::decode(&buffer[..length]) else {
                                continue;
                            };
                            if peer.client_id == self_id {
                                continue;
                            }
                            debug!(
                                client_id = %peer.client_id,
                                client_name = %peer.client_name,
                                from = %address,
                                "UDP 组播收到对端心跳"
                            );
                            callback.peer_discovered(peer);
                        }
                        Err(error) => {
                            if *stop.borrow() {
                                break;
                            }
                            warn!(%error, "UDP 组播接收异常");
                        }
                    }
                }
            }
        }
        debug!("UDP 组播接收任务退出");
    })
}

/// 心跳任务：周期向组播组发送自身 PeerInfo（首个 tick 立即发送，对齐源初始延迟 0）。
///
/// 形参 `socket`：组播套接字；
/// 形参 `group`：组播目标地址；
/// 形参 `self_info`：自身对端信息；
/// 形参 `interval_duration`：心跳间隔；
/// 形参 `now_ms`：当前时间提供器；
/// 形参 `stop`：停止信号接收端。
fn spawn_heartbeat(
    socket: Arc<UdpSocket>,
    group: SocketAddrV4,
    self_info: PeerInfo,
    interval_duration: Duration,
    now_ms: NowMsFn,
    mut stop: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval_duration);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    if let Err(error) = send_heartbeat(&socket, group, &self_info, &now_ms).await
                        && !*stop.borrow()
                    {
                        warn!(%error, "UDP 组播心跳发送失败");
                    }
                }
            }
        }
        debug!("UDP 组播心跳任务退出");
    })
}

/// 发送一次心跳：编码自身信息（刷新 lastSeen）并发送到组播组。
///
/// 形参 `socket`：组播套接字；
/// 形参 `group`：组播目标地址；
/// 形参 `self_info`：自身对端信息；
/// 形参 `now_ms`：当前时间提供器。
async fn send_heartbeat(
    socket: &UdpSocket,
    group: SocketAddrV4,
    self_info: &PeerInfo,
    now_ms: &NowMsFn,
) -> Result<(), DiscoveryError> {
    let peer = self_info.with_last_seen(now_ms());
    let packet = UdpMessageCodec::encode(&peer)?;
    socket.send_to(&packet, group).await?;
    debug!(client_id = %peer.client_id, "UDP 组播心跳已发送");
    Ok(())
}

/// 创建组播套接字：`SO_REUSEADDR` + 非阻塞 + 绑定 `0.0.0.0:port`，有选定网卡时
/// 以 `IP_MULTICAST_IF` 固定发送出口（等价源 `setNetworkInterface`）。
///
/// 形参 `port`：组播端口；
/// 形参 `interface_ip`：选定的网卡地址（`None` 使用系统默认出口）。
fn create_multicast_socket(
    port: u16,
    interface_ip: Option<Ipv4Addr>,
) -> Result<UdpSocket, DiscoveryError> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    // Java MulticastSocket 默认开启地址复用；同机组播多实例/测试依赖该选项。
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    if let Some(interface_ip) = interface_ip {
        socket.set_multicast_if_v4(&interface_ip)?;
    }
    let std_socket: StdUdpSocket = socket.into();
    Ok(UdpSocket::from_std(std_socket)?)
}

/// 解析组播网卡：配置名称优先，否则选择首个非回环且含 IPv4 地址的接口。
///
/// `network-interface` 只暴露接口名称/地址/`internal` 标志，没有 Java
/// `isUp/supportsMulticast` 属性，故以「非回环 + 有 IPv4 地址」近似（P-227）。
///
/// 形参 `config`：组播 Provider 配置。
///
/// 返回值：接口名称与 IPv4 地址；无可用接口时返回 `(None, None)` 并记录告警。
fn resolve_multicast_interface(config: &UdpProviderConfig) -> (Option<String>, Option<Ipv4Addr>) {
    let interfaces = match <NetworkInterfaceInfo as NetworkInterfaceConfig>::show() {
        Ok(interfaces) => interfaces,
        Err(error) => {
            warn!(%error, "枚举网络接口失败，使用默认接口");
            return (None, None);
        }
    };
    if let Some(name) = config.network_interface.as_deref() {
        let matched = interfaces.iter().find_map(|interface| {
            if interface.name.eq_ignore_ascii_case(name) {
                first_ipv4(interface).map(|ip| (interface.name.clone(), ip))
            } else {
                None
            }
        });
        if let Some(found) = matched {
            return (Some(found.0), Some(found.1));
        }
        warn!(interface = name, "配置的网络接口不可用，将自动选择");
    }
    for interface in &interfaces {
        if interface.internal {
            continue;
        }
        if let Some(ip) = first_ipv4(interface) {
            return (Some(interface.name.clone()), Some(ip));
        }
    }
    warn!("未找到合适的组播网络接口，使用默认接口");
    (None, None)
}

/// 返回接口的首个非回环、非链路本地（169.254/16）IPv4 地址。
///
/// 链路本地地址通常出现在「媒体已断开」的网卡上（APIPA），以其作为组播接口在 Windows
/// 会返回地址无效；跳过后可近似源 `isUp()` 过滤（P-227）。
///
/// 形参 `interface`：网络接口信息。
fn first_ipv4(interface: &NetworkInterfaceInfo) -> Option<Ipv4Addr> {
    interface.addr.iter().find_map(|address| match address {
        Addr::V4(v4) if !v4.ip.is_loopback() && !v4.ip.is_link_local() => Some(v4.ip),
        _ => None,
    })
}

/// 测试用记录回调：收集发现/下线事件供断言。
#[cfg(test)]
#[derive(Default)]
struct RecordingCallback {
    /// 已发现对端。
    discovered: Mutex<Vec<PeerInfo>>,
    /// 已下线 clientId。
    lost: Mutex<Vec<String>>,
}

#[cfg(test)]
impl RecordingCallback {
    /// 是否已发现指定 clientId。
    fn contains(&self, client_id: &str) -> bool {
        self.discovered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|peer| peer.client_id == client_id)
    }

    /// 等待发现指定 clientId（最多 `timeout`）。
    async fn wait_discovered(&self, client_id: &str, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if self.contains(client_id) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.contains(client_id)
    }
}

#[cfg(test)]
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket as StdUdpSocket};
    use std::sync::Arc;
    use std::time::Duration;

    use super::{RecordingCallback, UdpMessageCodec, UdpMulticastProvider, UdpProviderConfig};
    use crate::discovery::model::PeerInfo;
    use crate::discovery::{DiscoveryCallback, MAX_INTERVAL_SECONDS, UdpProperties};

    /// 构造固定对端。
    fn full_peer() -> PeerInfo {
        PeerInfo::new(
            "client-1",
            "node-1",
            "192.168.1.10",
            9000,
            vec!["HP-LaserJet".to_owned(), "Canon-Pixma".to_owned()],
            1000,
            BTreeMap::from([("zone".to_owned(), "A".to_owned())]),
        )
    }

    /// 编码报文的头部为版本 0x01 + 大端长度，长度等于剩余字节。
    #[test]
    fn should_write_version_and_big_endian_length() {
        let packet = UdpMessageCodec::encode(&full_peer()).expect("编码");
        assert_eq!(packet[0], UdpMessageCodec::PROTOCOL_VERSION);
        assert_eq!(UdpMessageCodec::PROTOCOL_VERSION, 0x01);
        assert_eq!(UdpMessageCodec::HEADER_LENGTH, 5);
        let json_len = i32::from_be_bytes([packet[1], packet[2], packet[3], packet[4]]);
        assert_eq!(
            json_len,
            (packet.len() - UdpMessageCodec::HEADER_LENGTH) as i32
        );
        let json = serde_json::to_string(&full_peer()).expect("JSON");
        assert_eq!(&packet[UdpMessageCodec::HEADER_LENGTH..], json.as_bytes());
    }

    /// 编码→解码逐字段还原（中文/emoji/空集合）。
    #[test]
    fn should_round_trip_all_fields() {
        let peer = PeerInfo::new(
            "节点-1",
            "打印机🚀",
            "10.0.0.1",
            54321,
            vec!["一号机".to_owned(), "🖨️".to_owned()],
            1_700_000_000_000,
            BTreeMap::from([("region".to_owned(), "华东".to_owned())]),
        );
        let packet = UdpMessageCodec::encode(&peer).expect("编码");
        let decoded = UdpMessageCodec::decode(&packet).expect("解码");
        assert_eq!(decoded.client_id, peer.client_id);
        assert_eq!(decoded.client_name, peer.client_name);
        assert_eq!(decoded.ip, peer.ip);
        assert_eq!(decoded.port, peer.port);
        assert_eq!(decoded.printers, peer.printers);
        assert_eq!(decoded.last_seen, peer.last_seen);
        assert_eq!(decoded.metadata, peer.metadata);

        let empty = PeerInfo::new("c2", "n2", "10.0.0.2", 1, vec![], 0, BTreeMap::new());
        let decoded =
            UdpMessageCodec::decode(&UdpMessageCodec::encode(&empty).expect("编码")).expect("解码");
        assert!(decoded.printers.is_empty());
        assert!(decoded.metadata.is_empty());
    }

    /// 长度不足报文头返回 None。
    #[test]
    fn should_reject_short_packet() {
        assert!(UdpMessageCodec::decode(&[]).is_none());
        assert!(UdpMessageCodec::decode(&[0x01]).is_none());
        assert!(UdpMessageCodec::decode(&[0x01, 0, 0, 0][..]).is_none());
    }

    /// 版本不匹配返回 None。
    #[test]
    fn should_reject_wrong_version() {
        let mut packet = UdpMessageCodec::encode(&full_peer()).expect("编码");
        packet[0] = 0x02;
        assert!(UdpMessageCodec::decode(&packet).is_none());
    }

    /// JSON 长度为 0/负数/超过剩余长度/与剩余不一致均返回 None。
    #[test]
    fn should_reject_invalid_json_length() {
        let json = serde_json::to_vec(&full_peer()).expect("JSON");
        for declared in [0_i32, -1, json.len() as i32 + 1] {
            let mut packet = vec![UdpMessageCodec::PROTOCOL_VERSION];
            packet.extend_from_slice(&declared.to_be_bytes());
            packet.extend_from_slice(&json);
            assert!(
                UdpMessageCodec::decode(&packet).is_none(),
                "declared={declared} 应被拒绝"
            );
        }
        // 声明长度小于实际剩余（尾随垃圾）应拒绝（严格一致校验）。
        let mut packet = vec![UdpMessageCodec::PROTOCOL_VERSION];
        packet.extend_from_slice(&(json.len() as i32 - 1).to_be_bytes());
        packet.extend_from_slice(&json);
        assert!(UdpMessageCodec::decode(&packet).is_none());
    }

    /// 非法 JSON 与非 UTF-8 返回 None。
    #[test]
    fn should_reject_invalid_json_and_non_utf8() {
        let payloads: [&[u8]; 2] = [b"not a json", &[0x7b, 0xff, 0xfe, 0x7d]];
        for payload in payloads {
            let mut packet = vec![UdpMessageCodec::PROTOCOL_VERSION];
            packet.extend_from_slice(&(payload.len() as i32).to_be_bytes());
            packet.extend_from_slice(payload);
            assert!(UdpMessageCodec::decode(&packet).is_none());
        }
    }

    /// 缺少/空 clientId 的报文应拒绝。
    #[test]
    fn should_reject_missing_client_id() {
        let json = br#"{"clientName":"node"}"#;
        let mut packet = vec![UdpMessageCodec::PROTOCOL_VERSION];
        packet.extend_from_slice(&(json.len() as i32).to_be_bytes());
        packet.extend_from_slice(json);
        assert!(UdpMessageCodec::decode(&packet).is_none());
    }

    /// 编码超过 4096 字节返回错误；解码超过 4096 字节输入返回 None。
    #[test]
    fn should_reject_oversize_packets() {
        let huge = PeerInfo::new(
            "c1",
            "x".repeat(UdpMessageCodec::MAX_PACKET_SIZE),
            "10.0.0.1",
            1,
            vec![],
            0,
            BTreeMap::new(),
        );
        assert!(UdpMessageCodec::encode(&huge).is_err());
        assert!(
            UdpMessageCodec::decode(&vec![0_u8; UdpMessageCodec::MAX_PACKET_SIZE + 1]).is_none()
        );
    }

    /// 从配置属性解析组播地址/端口/TTL，并校验非法值。
    #[test]
    fn should_parse_provider_config_and_validate() {
        let mut props = UdpProperties {
            enabled: true,
            multicast_group: "239.255.255.250".to_owned(),
            multicast_port: 54321,
            heartbeat_interval: Duration::from_secs(5),
            ttl: 1,
            network_interface: None,
        };
        let config = UdpProviderConfig::from_properties(&props).expect("解析默认组播");
        assert_eq!(config.multicast_group, Ipv4Addr::new(239, 255, 255, 250));
        assert_eq!(config.multicast_port, 54321);

        props.multicast_group = "192.168.1.1".to_owned();
        assert!(UdpProviderConfig::from_properties(&props).is_err());
        props.multicast_group = "not-an-ip".to_owned();
        assert!(UdpProviderConfig::from_properties(&props).is_err());
        props.multicast_group = "239.0.0.1".to_owned();
        props.ttl = 256;
        assert!(UdpProviderConfig::from_properties(&props).is_err());
        props.ttl = 1;
        props.multicast_port = 0;
        assert!(UdpProviderConfig::from_properties(&props).is_err());
        props.multicast_port = 54321;
        props.heartbeat_interval = Duration::ZERO;
        assert!(UdpProviderConfig::from_properties(&props).is_err());
        props.heartbeat_interval = Duration::from_secs(MAX_INTERVAL_SECONDS + 1);
        assert!(UdpProviderConfig::from_properties(&props).is_err());
    }

    /// 空自身 clientId 拒绝启动。
    #[tokio::test]
    async fn should_reject_empty_self_client_id() {
        let config = UdpProviderConfig {
            multicast_group: Ipv4Addr::new(239, 255, 255, 250),
            multicast_port: free_udp_port(),
            heartbeat_interval: Duration::from_secs(60),
            ttl: 1,
            network_interface: None,
        };
        let self_info = PeerInfo::new("", "n", "127.0.0.1", 8080, vec![], 0, BTreeMap::new());
        let result =
            UdpMulticastProvider::start(config, self_info, Arc::new(RecordingCallback::default()))
                .await;
        assert!(result.is_err());
    }

    /// 非法端口/心跳间隔在绑定与派生任务之前返回错误（不 panic）。
    #[tokio::test]
    async fn should_reject_invalid_provider_timing_before_binding() {
        let callback: Arc<dyn DiscoveryCallback> = Arc::new(RecordingCallback::default());
        let self_info = PeerInfo::new(
            "self-1",
            "本机",
            "127.0.0.1",
            8080,
            Vec::new(),
            0,
            BTreeMap::new(),
        );
        let cases = [
            ("零心跳", free_udp_port(), Duration::ZERO),
            (
                "超长心跳",
                free_udp_port(),
                Duration::from_secs(MAX_INTERVAL_SECONDS + 1),
            ),
            ("零端口", 0_u16, Duration::from_secs(1)),
        ];
        for (label, port, heartbeat) in cases {
            let config = UdpProviderConfig {
                multicast_group: Ipv4Addr::new(239, 255, 255, 250),
                multicast_port: port,
                heartbeat_interval: heartbeat,
                ttl: 1,
                network_interface: None,
            };
            let result =
                UdpMulticastProvider::start(config, self_info.clone(), Arc::clone(&callback)).await;
            assert!(result.is_err(), "{label} 应在启动前被拒绝");
        }
    }

    /// 真实组播网络冒烟：gated（`OL_DISCOVERY_NET_SMOKE=1`），环境不支持时输出 SKIP。
    #[tokio::test]
    async fn should_discover_remote_and_send_heartbeat_when_network_smoke_enabled() {
        if std::env::var("OL_DISCOVERY_NET_SMOKE").as_deref() != Ok("1") {
            eprintln!("SKIP: 未设置 OL_DISCOVERY_NET_SMOKE=1（UDP 组播真实网络冒烟）");
            return;
        }
        let group = Ipv4Addr::new(239, 255, 255, 250);
        let port = free_udp_port();
        let receiver = match multicast_receiver(group, port) {
            Ok(receiver) => receiver,
            Err(error) => {
                eprintln!("SKIP: 无法绑定组播接收端口 {port}: {error}");
                return;
            }
        };
        let sender = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("绑定心跳发送套接字");
        sender.set_multicast_loop_v4(true).expect("开启组播回环");
        sender.set_multicast_ttl_v4(1).expect("设置 TTL");

        // 预检：同机组播回环可用。
        let probe = PeerInfo::new("probe", "probe", "127.0.0.1", 1, vec![], 0, BTreeMap::new());
        let probe_packet = UdpMessageCodec::encode(&probe).expect("编码预检报文");
        sender
            .send_to(&probe_packet, SocketAddrV4::new(group, port))
            .expect("发送预检报文");
        receiver
            .set_read_timeout(Some(Duration::from_millis(2_000)))
            .expect("设置读超时");
        let mut buffer = [0_u8; UdpMessageCodec::MAX_PACKET_SIZE];
        if receiver.recv_from(&mut buffer).is_err() {
            eprintln!("SKIP: 本机 UDP 组播回环不可用（group {group}:{port}）");
            return;
        }

        let callback = Arc::new(RecordingCallback::default());
        let self_info = PeerInfo::new(
            "self-1",
            "本机节点",
            "127.0.0.1",
            8080,
            vec!["P1".to_owned()],
            0,
            BTreeMap::new(),
        );
        let config = UdpProviderConfig {
            multicast_group: group,
            multicast_port: port,
            heartbeat_interval: Duration::from_secs(3_600),
            ttl: 1,
            network_interface: None,
        };
        let callback_trait: Arc<dyn DiscoveryCallback> = callback.clone();
        let provider = UdpMulticastProvider::start(config, self_info.clone(), callback_trait)
            .await
            .expect("启动 UDP 组播 Provider");
        let remote = PeerInfo::new(
            "remote-1",
            "远端节点",
            "192.168.1.50",
            9000,
            vec!["HP-LaserJet".to_owned()],
            0,
            BTreeMap::new(),
        );
        let packet = UdpMessageCodec::encode(&remote).expect("编码远端心跳");
        sender
            .send_to(&packet, SocketAddrV4::new(group, port))
            .expect("发送远端心跳");
        assert!(
            callback
                .wait_discovered("remote-1", Duration::from_secs(3))
                .await,
            "应收到远端心跳"
        );

        // 自身心跳应被过滤。
        let self_packet = UdpMessageCodec::encode(&self_info).expect("编码自身心跳");
        sender
            .send_to(&self_packet, SocketAddrV4::new(group, port))
            .expect("发送自身心跳");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!callback.contains("self-1"), "自身心跳应被过滤");

        // 手动心跳：接收方应收到自身 PeerInfo（跳过队列中更早的远端心跳）。
        provider.trigger_heartbeat().await;
        let receive = tokio::task::spawn_blocking(move || {
            receiver
                .set_read_timeout(Some(Duration::from_millis(500)))
                .map_err(|error| error.to_string())?;
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut buffer = [0_u8; UdpMessageCodec::MAX_PACKET_SIZE];
            loop {
                if std::time::Instant::now() >= deadline {
                    return Err("3 秒内未收到 Provider 心跳".to_owned());
                }
                let Ok((length, _)) = receiver.recv_from(&mut buffer) else {
                    continue;
                };
                if let Some(peer) = UdpMessageCodec::decode(&buffer[..length])
                    && peer.client_id == "self-1"
                {
                    return Ok::<Vec<u8>, String>(buffer[..length].to_vec());
                }
            }
        })
        .await
        .expect("接收任务不应 panic");
        let packet = receive.expect("应收到 Provider 心跳");
        let heartbeat = UdpMessageCodec::decode(&packet).expect("解码心跳");
        assert_eq!(heartbeat.client_id, "self-1");
        assert!(heartbeat.last_seen > 0, "发送端应刷新 lastSeen");

        provider.shutdown().await;
    }

    /// 绑定临时 UDP 端口并立即释放，返回端口号。
    fn free_udp_port() -> u16 {
        let socket = StdUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("绑定临时 UDP 端口");
        socket.local_addr().expect("读取本地地址").port()
    }

    /// 创建组播接收套接字（复用地址 + 加入组播组 + 读超时）。
    ///
    /// 形参 `group`：组播组地址；
    /// 形参 `port`：组播端口。
    fn multicast_receiver(group: Ipv4Addr, port: u16) -> std::io::Result<StdUdpSocket> {
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        socket.set_reuse_address(true)?;
        socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
        let std_socket: StdUdpSocket = socket.into();
        std_socket.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)?;
        Ok(std_socket)
    }
}
