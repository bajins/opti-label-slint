//! P5 设备发现核心：模型、对端注册表、mDNS、UDP 组播、Gossip/SWIM 与服务编排。
//!
//! 本模块对齐源 `print/discovery` 的纯逻辑与网络协议：
//! * 模型（[`model`]）：[`PeerInfo`]、[`DiscoveryEvent`]、[`DiscoveryStatusResult`]；
//! * 注册表（[`registry`]）：线程安全对端表、注入时钟与过期清理；
//! * UDP 组播（[`udp`]）：`0x01 + int32 大端长度 + UTF-8 JSON` 编解码与组播心跳；
//! * mDNS（[`mdns`]）：DNS-SD 注册/浏览、TXT 编解码与周期续约（mdns-sd 实现）；
//! * Gossip/SWIM（[`gossip`]）：TCP 成员表交换、UDP 状态广播与可脱离网络单测的纯状态机；
//! * 服务编排（[`service`]）：Provider 生命周期、注册表/事件广播联动与过期清理。
//!
//! 设计意图：网络传输与状态判定分离——[`gossip::GossipEngine`] 只接受消息与当前时间，
//! 返回待执行的网络指令与上层事件；Provider 只负责收发、定时与生命周期，从而让 SWIM
//! 的分支（JOIN/PING/ACK/间接探测/SUSPECT/DEAD/incarnation 反驳）可以在无网络环境下
//! 确定性测试。[`service::DiscoveryServiceImpl`] 聚合三类 Provider 并以可注入时钟、
//! 假 Provider 与假本机 IP 完成编排单测；REST/WebSocket 接口位于 `ol-server`，应用
//! 装配与打印机查询远程表位于 `ol-app`。
//!
//! 与源实现的已知差异（UDP 接口选择、TCP 帧上限、Gossip 种子加入修正等）登记于
//! `docs/parity/README.md`。

pub mod gossip;
pub mod mdns;
pub mod model;
pub mod registry;
pub mod service;
pub mod udp;

use std::io::Error as IoError;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ol_core::config::Config;
use thiserror::Error;
use uuid::Uuid;

pub use gossip::GossipDirective;
pub use gossip::GossipEngine;
pub use gossip::GossipEngineConfig;
pub use gossip::GossipEvent;
pub use gossip::GossipMessage;
pub use gossip::GossipOutcome;
pub use gossip::GossipPingAttempt;
pub use gossip::GossipProbe;
pub use gossip::GossipProvider;
pub use gossip::GossipProviderConfig;
pub use gossip::GossipState;
pub use gossip::GossipType;
pub use gossip::MAX_TCP_FRAME_SIZE;
pub use gossip::MemberState;
pub use gossip::MemberStatus;
pub use gossip::decode_tcp_frame;
pub use gossip::decode_tcp_payload;
pub use gossip::encode_tcp_frame;
pub use gossip::frame_payload_len;
pub use model::DiscoveryEvent;
pub use model::DiscoveryEventType;
pub use model::DiscoveryStatusResult;
pub use model::PeerInfo;
pub use registry::PeerRegistry;
pub use registry::RegisterOutcome;
pub use service::DiscoveryProvider;
pub use service::DiscoveryService;
pub use service::DiscoveryServiceImpl;
pub use service::ProviderBuilder;
pub use service::default_provider_builder;
pub use udp::UdpMessageCodec;
pub use udp::UdpMulticastProvider;
pub use udp::UdpProviderConfig;

/// 对等节点默认超时（毫秒），对齐源 `discovery.peerTimeout`。
pub const DEFAULT_PEER_TIMEOUT_MS: i64 = 15_000;
/// 默认过期清理间隔（毫秒），对齐源 `discovery.evictInterval`。
pub const DEFAULT_EVICT_INTERVAL_MS: u64 = 5_000;
/// 定时器类配置的秒上限：对齐源 Java `int` 秒上限（约 68 年），并保证
/// `Instant + Duration` 不会溢出（见 P-237）。
pub const MAX_INTERVAL_SECONDS: u64 = i32::MAX as u64;
/// 毫秒类配置（`peerTimeout`/`evictInterval`）的上限（等价 `i32::MAX` 秒）。
pub const MAX_INTERVAL_MILLIS: u64 = MAX_INTERVAL_SECONDS * 1_000;
/// Provider 定时器可接受的最大间隔。
pub const MAX_PROVIDER_INTERVAL: Duration = Duration::from_secs(MAX_INTERVAL_SECONDS);

/// 校验定时器间隔：必须大于 0 且不超过 [`MAX_PROVIDER_INTERVAL`]。
///
/// 形参 `name`：配置项名称（用于错误文案）；
/// 形参 `value`：待校验间隔。
pub(crate) fn validate_interval(name: &str, value: Duration) -> Result<(), DiscoveryError> {
    if value.is_zero() {
        return Err(DiscoveryError::Config(format!("{name} 必须大于 0")));
    }
    if value > MAX_PROVIDER_INTERVAL {
        return Err(DiscoveryError::Config(format!(
            "{name} 超出上限（{MAX_INTERVAL_SECONDS} 秒）"
        )));
    }
    Ok(())
}

/// 当前时间提供器（epoch 毫秒）；生产使用系统墙钟，测试可注入假时钟。
pub type NowMsFn = Arc<dyn Fn() -> i64 + Send + Sync>;

/// 系统墙钟（epoch 毫秒）；早于纪元或超出 `i64` 时收敛到 0 或 `i64::MAX`。
pub fn system_now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// 发现模块错误：配置非法、网络初始化失败、服务启动失败与报文编解码失败。
#[derive(Debug, Error)]
pub enum DiscoveryError {
    /// 配置值无法解析或超出协议范围。
    #[error("发现配置无效: {0}")]
    Config(String),
    /// 网络资源（套接字、组播组、监听端口）初始化失败。
    #[error("发现网络初始化失败: {0}")]
    Network(#[from] IoError),
    /// 服务编排启动失败（Provider 装配超时或启动状态不可用）。
    #[error("发现服务启动失败: {0}")]
    Startup(String),
    /// 报文序列化失败或超出协议上限。
    #[error("发现报文编解码失败: {0}")]
    Codec(String),
}

/// Provider 向聚合层上报对端状态的回调（对齐源
/// `DiscoveryProvider.Callback`）。
///
/// 回调在 Provider 的接收/协议任务中同步调用，实现应为非阻塞（通常写入注册表与事件
/// 发布队列）；实现需自行保证线程安全。
pub trait DiscoveryCallback: Send + Sync {
    /// 发现新的对端或收到已有对端的心跳/成员表更新。
    ///
    /// 形参 `peer`：本次发现或更新的对端信息。
    fn peer_discovered(&self, peer: PeerInfo);

    /// 对端下线（主动 LEAVE、DEAD 判定或间接探测失败后的死亡广播）。
    ///
    /// 形参 `client_id`：下线对端的唯一标识。
    fn peer_lost(&self, client_id: &str);
}

/// UDP 组播发现配置（由 `ol-core` 配置映射并解析组播地址）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdpProperties {
    /// 是否启用 UDP 组播发现。
    pub enabled: bool,
    /// 组播组地址文本（协议启动时解析，非法值导致启动失败）。
    pub multicast_group: String,
    /// 组播端口。
    pub multicast_port: u16,
    /// 心跳发送间隔。
    pub heartbeat_interval: Duration,
    /// 组播 TTL（仅局域网，默认 1）。
    pub ttl: u32,
    /// 绑定网卡名称（`None` 表示自动选择非回环接口）。
    pub network_interface: Option<String>,
}

/// mDNS 发现配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsProperties {
    /// 是否启用 mDNS 发现。
    pub enabled: bool,
    /// DNS-SD 服务类型。
    pub service_type: String,
    /// 服务续约间隔（刷新 TXT 中的 `lastSeen`）。
    pub renew_interval: Duration,
}

/// Gossip/SWIM 协议配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GossipProperties {
    /// 是否启用 Gossip 发现。
    pub enabled: bool,
    /// TCP 监听端口（同时用于连接其他成员）。
    pub tcp_port: u16,
    /// UDP 广播/监听端口。
    pub udp_port: u16,
    /// 种子节点原始列表（`host:port` 文本，启动时解析）。
    pub seed_nodes: Vec<String>,
    /// 协议周期。
    pub protocol_period: Duration,
    /// 每轮间接探测的代理数量。
    pub indirect_probes: usize,
    /// SUSPECT 超时时长。
    pub suspect_timeout: Duration,
}

/// 发现模块配置属性（对应源 `discovery.*` 分组）。
///
/// `client_id` 为空时在映射阶段生成 32 位小写十六进制 UUID（去横线）；`client_name`
/// 为空时使用「应用名@主机名」；`port` 为空时回退服务器端口。映射应在启动时调用一次，
/// 避免每次调用生成新的客户端标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryProperties {
    /// 是否启用发现模块（总开关）。
    pub enabled: bool,
    /// 自身客户端唯一标识（32 位小写十六进制）。
    pub client_id: String,
    /// 自身客户端可读名称。
    pub client_name: String,
    /// 自身服务端口。
    pub port: u16,
    /// 对等节点超时。
    pub peer_timeout: Duration,
    /// 过期清理间隔。
    pub evict_interval: Duration,
    /// UDP 组播配置。
    pub udp: UdpProperties,
    /// mDNS 配置。
    pub mdns: MdnsProperties,
    /// Gossip 配置。
    pub gossip: GossipProperties,
}

impl DiscoveryProperties {
    /// 从应用完整配置映射发现模块配置。
    ///
    /// 形参 `config`：`ol-core` 已合并默认值、外部 yml 与命令行覆盖的完整配置。
    ///
    /// 返回值：解析后的发现属性；客户端标识与名称在此处解析为最终值，端口按
    /// 「发现端口优先，回退服务器端口」确定。数值约束按源 JSR-303 校验
    /// （端口 1-65535、peerTimeout/evictInterval ≥1000ms、心跳/协议/超时 ≥1 秒、
    /// TTL 0-255）；非法配置返回 [`DiscoveryError::Config`]，调用方不得启动 Provider
    /// （避免 0 间隔导致定时任务 panic）。间隔上限见 [`MAX_INTERVAL_SECONDS`]。
    pub fn from_config(config: &Config) -> Result<Self, DiscoveryError> {
        let discovery = &config.discovery;
        let client_id = if discovery.client_id.trim().is_empty() {
            Uuid::new_v4().simple().to_string()
        } else {
            discovery.client_id.trim().to_owned()
        };
        let client_name = if discovery.client_name.trim().is_empty() {
            format!("{}@{}", config.app.name, local_hostname())
        } else {
            discovery.client_name.trim().to_owned()
        };
        let port = discovery.port.unwrap_or(config.server.port);
        let properties = Self {
            enabled: discovery.enabled,
            client_id,
            client_name,
            port,
            peer_timeout: Duration::from_millis(discovery.peer_timeout),
            evict_interval: Duration::from_millis(discovery.evict_interval),
            udp: UdpProperties {
                enabled: discovery.udp.enabled,
                multicast_group: discovery.udp.multicast_group.clone(),
                multicast_port: discovery.udp.multicast_port,
                heartbeat_interval: Duration::from_secs(discovery.udp.heartbeat_interval),
                ttl: discovery.udp.ttl,
                network_interface: non_empty(&discovery.udp.network_interface),
            },
            mdns: MdnsProperties {
                enabled: discovery.mdns.enabled,
                service_type: discovery.mdns.service_type.clone(),
                renew_interval: Duration::from_secs(discovery.mdns.renew_interval_seconds),
            },
            gossip: GossipProperties {
                enabled: discovery.gossip.enabled,
                tcp_port: discovery.gossip.tcp_port,
                udp_port: discovery.gossip.udp_port,
                seed_nodes: parse_seed_nodes(&discovery.gossip.seed_nodes),
                protocol_period: Duration::from_secs(discovery.gossip.protocol_period),
                indirect_probes: discovery.gossip.indirect_probes as usize,
                suspect_timeout: Duration::from_secs(discovery.gossip.suspect_timeout),
            },
        };
        properties.validate()?;
        Ok(properties)
    }

    /// 按源 JSR-303 约束校验映射后的数值配置。
    ///
    /// 端口 1-65535；`peerTimeout`/`evictInterval` ≥1000ms；UDP 心跳、Gossip 协议
    /// 周期与 SUSPECT 超时 ≥1 秒；TTL 0-255；间隔均不超过安全上限。
    fn validate(&self) -> Result<(), DiscoveryError> {
        if self.port == 0 {
            return Err(DiscoveryError::Config(
                "discovery.port 必须在 1-65535 范围内".to_owned(),
            ));
        }
        if self.peer_timeout < Duration::from_millis(1_000) {
            return Err(DiscoveryError::Config(
                "discovery.peerTimeout 不能小于 1000ms".to_owned(),
            ));
        }
        if self.peer_timeout > Duration::from_millis(MAX_INTERVAL_MILLIS) {
            return Err(DiscoveryError::Config(format!(
                "discovery.peerTimeout 超出上限（{MAX_INTERVAL_SECONDS} 秒）"
            )));
        }
        if self.evict_interval < Duration::from_millis(1_000) {
            return Err(DiscoveryError::Config(
                "discovery.evictInterval 不能小于 1000ms".to_owned(),
            ));
        }
        if self.evict_interval > Duration::from_millis(MAX_INTERVAL_MILLIS) {
            return Err(DiscoveryError::Config(format!(
                "discovery.evictInterval 超出上限（{MAX_INTERVAL_SECONDS} 秒）"
            )));
        }
        if self.udp.multicast_port == 0 {
            return Err(DiscoveryError::Config(
                "discovery.udp.multicastPort 必须在 1-65535 范围内".to_owned(),
            ));
        }
        validate_interval(
            "discovery.udp.heartbeatInterval",
            self.udp.heartbeat_interval,
        )?;
        if self.udp.ttl > 255 {
            return Err(DiscoveryError::Config(
                "discovery.udp.ttl 必须在 0-255 范围内".to_owned(),
            ));
        }
        validate_interval(
            "discovery.mdns.renewIntervalSeconds",
            self.mdns.renew_interval,
        )?;
        if self.gossip.tcp_port == 0 {
            return Err(DiscoveryError::Config(
                "discovery.gossip.tcpPort 必须在 1-65535 范围内".to_owned(),
            ));
        }
        if self.gossip.udp_port == 0 {
            return Err(DiscoveryError::Config(
                "discovery.gossip.udpPort 必须在 1-65535 范围内".to_owned(),
            ));
        }
        validate_interval(
            "discovery.gossip.protocolPeriod",
            self.gossip.protocol_period,
        )?;
        validate_interval(
            "discovery.gossip.suspectTimeout",
            self.gossip.suspect_timeout,
        )?;
        Ok(())
    }

    /// 构造 UDP 组播 Provider 配置（解析组播地址并校验 TTL）。
    ///
    /// 返回值：可用于 [`UdpMulticastProvider::start`] 的配置；组播地址非法或 TTL
    /// 超出 0-255 时返回 [`DiscoveryError::Config`]。
    pub fn udp_provider_config(&self) -> Result<UdpProviderConfig, DiscoveryError> {
        UdpProviderConfig::from_properties(&self.udp)
    }

    /// 构造 Gossip Provider 配置（种子节点保留原始文本，启动时解析）。
    pub fn gossip_provider_config(&self) -> GossipProviderConfig {
        GossipProviderConfig::from_properties(&self.gossip)
    }
}

/// 将配置文本去空白后转为 `Option`；空白返回 `None`。
///
/// 形参 `value`：配置原文。
fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// 解析逗号分隔的种子节点文本，保留非空条目（地址在 Provider 启动时解析）。
///
/// 形参 `raw`：`discovery.gossip.seedNodes` 原文。
fn parse_seed_nodes(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|node| !node.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 读取本机主机名：Windows 使用 `COMPUTERNAME`，其余平台使用 `HOSTNAME`。
fn local_hostname() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "unknown".to_owned()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ol_core::config::{Config, defaults};

    use super::{
        DiscoveryProperties, MAX_INTERVAL_MILLIS, MAX_INTERVAL_SECONDS, local_hostname,
        parse_seed_nodes,
    };

    /// 默认配置映射后应命中源默认值基线。
    #[test]
    fn should_match_source_defaults_when_map_default_config() {
        let props = DiscoveryProperties::from_config(&defaults()).expect("默认配置应通过校验");
        assert!(!props.enabled);
        assert_eq!(props.port, 8080);
        assert_eq!(props.peer_timeout, Duration::from_millis(15_000));
        assert_eq!(props.evict_interval, Duration::from_millis(5_000));
        assert!(!props.udp.enabled);
        assert_eq!(props.udp.multicast_group, "239.255.255.250");
        assert_eq!(props.udp.multicast_port, 54321);
        assert_eq!(props.udp.heartbeat_interval, Duration::from_secs(5));
        assert_eq!(props.udp.ttl, 1);
        assert_eq!(props.udp.network_interface, None);
        assert!(!props.mdns.enabled);
        assert_eq!(props.mdns.service_type, "_print-discovery._tcp.local.");
        assert_eq!(props.mdns.renew_interval, Duration::from_secs(10));
        assert!(!props.gossip.enabled);
        assert_eq!(props.gossip.tcp_port, 54322);
        assert_eq!(props.gossip.udp_port, 54323);
        assert!(props.gossip.seed_nodes.is_empty());
        assert_eq!(props.gossip.protocol_period, Duration::from_secs(1));
        assert_eq!(props.gossip.indirect_probes, 3);
        assert_eq!(props.gossip.suspect_timeout, Duration::from_secs(5));
    }

    /// 空 clientId 应生成 32 位小写十六进制；空 clientName 应为「应用名@主机名」。
    #[test]
    fn should_generate_client_identity_when_blank() {
        let config = defaults();
        let props = DiscoveryProperties::from_config(&config).expect("默认配置应通过校验");
        assert_eq!(props.client_id.len(), 32);
        assert!(
            props
                .client_id
                .chars()
                .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch)),
            "clientId 应仅含小写十六进制字符: {}",
            props.client_id
        );
        assert_eq!(
            props.client_name,
            format!("{}@{}", config.app.name, local_hostname())
        );
    }

    /// 显式配置的 clientId/clientName/port 应原样保留（端口优先于 server.port）。
    #[test]
    fn should_keep_explicit_values_when_configured() {
        let mut config = defaults();
        config.discovery.client_id = "client-1".to_owned();
        config.discovery.client_name = "node-1".to_owned();
        config.discovery.port = Some(9000);
        config.discovery.mdns.renew_interval_seconds = 3;
        config.discovery.gossip.seed_nodes = " 10.0.0.1:54322 , ,host:54322 ".to_owned();
        let props = DiscoveryProperties::from_config(&config).expect("显式配置应通过校验");
        assert_eq!(props.client_id, "client-1");
        assert_eq!(props.client_name, "node-1");
        assert_eq!(props.port, 9000);
        // mDNS 续约间隔读取配置键，不再固定 10 秒（P-236 关闭）。
        assert_eq!(props.mdns.renew_interval, Duration::from_secs(3));
        assert_eq!(
            props.gossip.seed_nodes,
            vec!["10.0.0.1:54322".to_owned(), "host:54322".to_owned()]
        );
    }

    /// 种子节点解析应丢弃空段并保留原始 host:port 文本。
    #[test]
    fn should_drop_blank_seed_segments() {
        assert!(parse_seed_nodes(" , , ").is_empty());
        assert_eq!(
            parse_seed_nodes("a:1,b:2"),
            vec!["a:1".to_owned(), "b:2".to_owned()]
        );
    }

    /// 主机名不应为空白。
    #[test]
    fn should_return_non_blank_hostname() {
        assert!(!local_hostname().trim().is_empty());
    }

    /// Provider 配置映射：组播地址解析与 Gossip 默认端口/超时。
    #[test]
    fn should_map_provider_configs_from_properties() {
        let props = DiscoveryProperties::from_config(&defaults()).expect("默认配置应通过校验");
        let udp = props.udp_provider_config().expect("默认组播配置应可解析");
        assert_eq!(
            udp.multicast_group,
            "239.255.255.250"
                .parse::<std::net::Ipv4Addr>()
                .expect("地址")
        );
        assert_eq!(udp.multicast_port, 54321);
        assert_eq!(udp.ttl, 1);
        let gossip = props.gossip_provider_config();
        assert_eq!(gossip.tcp_port, 54322);
        assert_eq!(gossip.udp_port, 54323);
        assert_eq!(gossip.protocol_period, Duration::from_secs(1));
        assert_eq!(gossip.indirect_probes, 3);
        assert_eq!(gossip.suspect_timeout, Duration::from_secs(5));
        assert_eq!(gossip.tcp_timeout, Duration::from_millis(3_000));
    }

    /// 断言给定配置变更会触发校验错误。
    ///
    /// 形参 `label`：失败时的说明；
    /// 形参 `mutate`：对默认配置施加的非法变更。
    fn assert_invalid(label: &str, mutate: impl Fn(&mut Config)) {
        let mut config = defaults();
        mutate(&mut config);
        assert!(
            DiscoveryProperties::from_config(&config).is_err(),
            "{label} 应被拒绝"
        );
    }

    /// 源 JSR-303 下界：0/低于最小值的端口与间隔必须返回错误（避免定时任务 panic）。
    #[test]
    fn should_reject_values_below_source_minimums() {
        assert_invalid("discovery.port=0", |config| config.discovery.port = Some(0));
        assert_invalid("server.port=0 且未配置发现端口", |config| {
            config.server.port = 0;
        });
        assert_invalid("peerTimeout=0", |config| {
            config.discovery.peer_timeout = 0;
        });
        assert_invalid("peerTimeout=999", |config| {
            config.discovery.peer_timeout = 999;
        });
        assert_invalid("evictInterval=0", |config| {
            config.discovery.evict_interval = 0;
        });
        assert_invalid("evictInterval=999", |config| {
            config.discovery.evict_interval = 999;
        });
        assert_invalid("udp.multicastPort=0", |config| {
            config.discovery.udp.multicast_port = 0;
        });
        assert_invalid("udp.heartbeatInterval=0", |config| {
            config.discovery.udp.heartbeat_interval = 0;
        });
        assert_invalid("udp.ttl=256", |config| {
            config.discovery.udp.ttl = 256;
        });
        assert_invalid("mdns.renewIntervalSeconds=0", |config| {
            config.discovery.mdns.renew_interval_seconds = 0;
        });
        assert_invalid("gossip.tcpPort=0", |config| {
            config.discovery.gossip.tcp_port = 0;
        });
        assert_invalid("gossip.udpPort=0", |config| {
            config.discovery.gossip.udp_port = 0;
        });
        assert_invalid("gossip.protocolPeriod=0", |config| {
            config.discovery.gossip.protocol_period = 0;
        });
        assert_invalid("gossip.suspectTimeout=0", |config| {
            config.discovery.gossip.suspect_timeout = 0;
        });
    }

    /// 定时器上限：极大值配置返回错误，避免 `Instant + Duration` 溢出。
    #[test]
    fn should_reject_extreme_interval_values() {
        assert_invalid("peerTimeout 超上限", |config| {
            config.discovery.peer_timeout = MAX_INTERVAL_MILLIS + 1;
        });
        assert_invalid("peerTimeout=u64::MAX", |config| {
            config.discovery.peer_timeout = u64::MAX;
        });
        assert_invalid("evictInterval 超上限", |config| {
            config.discovery.evict_interval = MAX_INTERVAL_MILLIS + 1;
        });
        assert_invalid("evictInterval=u64::MAX", |config| {
            config.discovery.evict_interval = u64::MAX;
        });
        assert_invalid("heartbeatInterval 超上限", |config| {
            config.discovery.udp.heartbeat_interval = MAX_INTERVAL_SECONDS + 1;
        });
        assert_invalid("heartbeatInterval=u64::MAX", |config| {
            config.discovery.udp.heartbeat_interval = u64::MAX;
        });
        assert_invalid("protocolPeriod 超上限", |config| {
            config.discovery.gossip.protocol_period = MAX_INTERVAL_SECONDS + 1;
        });
        assert_invalid("protocolPeriod=u64::MAX", |config| {
            config.discovery.gossip.protocol_period = u64::MAX;
        });
        assert_invalid("suspectTimeout 超上限", |config| {
            config.discovery.gossip.suspect_timeout = MAX_INTERVAL_SECONDS + 1;
        });
        assert_invalid("suspectTimeout=u64::MAX", |config| {
            config.discovery.gossip.suspect_timeout = u64::MAX;
        });
    }

    /// 边界值（下界/上界）应通过校验且不 panic。
    #[test]
    fn should_accept_boundary_values() {
        let mut config = defaults();
        config.discovery.port = Some(u16::MAX);
        config.discovery.peer_timeout = MAX_INTERVAL_MILLIS;
        config.discovery.evict_interval = 1_000;
        config.discovery.udp.multicast_port = 1;
        config.discovery.udp.heartbeat_interval = MAX_INTERVAL_SECONDS;
        config.discovery.udp.ttl = 255;
        config.discovery.mdns.renew_interval_seconds = 1;
        config.discovery.gossip.tcp_port = 1;
        config.discovery.gossip.udp_port = u16::MAX;
        config.discovery.gossip.protocol_period = 1;
        config.discovery.gossip.suspect_timeout = MAX_INTERVAL_SECONDS;
        config.discovery.gossip.indirect_probes = u32::MAX;
        let props = DiscoveryProperties::from_config(&config).expect("边界值应通过校验");
        assert_eq!(props.port, u16::MAX);
        assert_eq!(props.udp.ttl, 255);
    }
}
