//! 设备发现模型：对端信息、发现事件与状态查询响应。
//!
//! JSON 字段名与枚举大小写对齐源 Jackson 序列化（`PeerInfo` camelCase、`lastSeen`
//! epoch 毫秒；`DiscoveryEvent.type` 取 `ONLINE/OFFLINE/UPDATE`；状态 DTO camelCase）。
//! [`PeerInfo`] 的相等/哈希语义与源一致：仅按 `clientId` 比较，便于注册表与集合按
//! 客户端标识聚合；需要逐字段比较时请显式断言各字段。

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

use serde::{Deserialize, Deserializer, Serialize};

use crate::discovery::system_now_ms;

/// 将 JSON `null`（以及缺失字段配合 `default`）反序列化为类型默认值。
///
/// 源 Jackson 把 `null` 写入 Java 引用/原始字段（引用为 `null`、原始类型为 0），这里
/// 收敛为 Rust 类型默认值，避免远端异常报文导致整条消息解析失败。
///
/// 形参 `deserializer`：字段反序列化器。
pub(crate) fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// 对端客户端信息。
///
/// 字段顺序即 Jackson 实测序列化顺序，UDP 报文 Golden 哈希依赖该顺序；`equals` 与源
/// 一致仅比较 `client_id`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerInfo {
    /// 唯一标识（UUID 去横线的 32 位十六进制）。
    #[serde(default, deserialize_with = "null_to_default")]
    pub client_id: String,
    /// 可读名称（如主机名或自定义名称）。
    #[serde(default, deserialize_with = "null_to_default")]
    pub client_name: String,
    /// 本机 IP 地址。
    #[serde(default, deserialize_with = "null_to_default")]
    pub ip: String,
    /// 对端服务端口。
    #[serde(default, deserialize_with = "null_to_default")]
    pub port: u16,
    /// 本机打印机名称列表。
    #[serde(default, deserialize_with = "null_to_default")]
    pub printers: Vec<String>,
    /// 最后心跳时间（epoch 毫秒）。
    #[serde(default, deserialize_with = "null_to_default")]
    pub last_seen: i64,
    /// 扩展元数据。
    #[serde(default, deserialize_with = "null_to_default")]
    pub metadata: BTreeMap<String, String>,
}

impl PeerInfo {
    /// 构造对端信息。
    ///
    /// 形参 `client_id`：唯一标识；
    /// 形参 `client_name`：可读名称；
    /// 形参 `ip`：本机 IP；
    /// 形参 `port`：服务端口；
    /// 形参 `printers`：打印机名称列表；
    /// 形参 `last_seen`：最后心跳时间（epoch 毫秒）；
    /// 形参 `metadata`：扩展元数据。
    pub fn new(
        client_id: impl Into<String>,
        client_name: impl Into<String>,
        ip: impl Into<String>,
        port: u16,
        printers: Vec<String>,
        last_seen: i64,
        metadata: BTreeMap<String, String>,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            client_name: client_name.into(),
            ip: ip.into(),
            port,
            printers,
            last_seen,
            metadata,
        }
    }

    /// 返回替换 `last_seen` 后的副本（心跳发送时刷新时间戳）。
    ///
    /// 形参 `last_seen`：新的最后心跳时间（epoch 毫秒）。
    pub fn with_last_seen(&self, last_seen: i64) -> Self {
        Self {
            last_seen,
            ..self.clone()
        }
    }

    /// 按系统墙钟判断是否已超过超时时间未更新心跳。
    ///
    /// 形参 `timeout_ms`：超时阈值（毫秒）。
    pub fn is_expired(&self, timeout_ms: i64) -> bool {
        self.is_expired_at(system_now_ms(), timeout_ms)
    }

    /// 按指定当前时间判断是否过期：`now - last_seen > timeout`（严格大于）。
    ///
    /// 形参 `now_ms`：当前时间（epoch 毫秒）；
    /// 形参 `timeout_ms`：超时阈值（毫秒）。
    pub fn is_expired_at(&self, now_ms: i64, timeout_ms: i64) -> bool {
        now_ms.saturating_sub(self.last_seen) > timeout_ms
    }
}

impl Default for PeerInfo {
    /// 默认对端：空标识/名称/IP、端口 0、空打印机与元数据、时间 0。
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_name: String::new(),
            ip: String::new(),
            port: 0,
            printers: Vec::new(),
            last_seen: 0,
            metadata: BTreeMap::new(),
        }
    }
}

/// 相等性对齐源：仅比较 `client_id`。
impl PartialEq for PeerInfo {
    fn eq(&self, other: &Self) -> bool {
        self.client_id == other.client_id
    }
}

impl Eq for PeerInfo {}

/// 哈希对齐源：仅基于 `client_id`（与相等性一致）。
impl Hash for PeerInfo {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.client_id.hash(state);
    }
}

/// 发现事件类型（JSON 名称对齐源枚举常量）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DiscoveryEventType {
    /// 对端上线。
    Online,
    /// 对端下线。
    Offline,
    /// 对端信息更新。
    Update,
}

/// 发现事件：事件类型与触发的对端信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryEvent {
    /// 事件类型（JSON 键为 `type`，对齐源 `getType()`）。
    #[serde(rename = "type")]
    pub kind: DiscoveryEventType,
    /// 触发事件的对端信息。
    pub peer_info: PeerInfo,
}

impl DiscoveryEvent {
    /// 构造发现事件。
    ///
    /// 形参 `kind`：事件类型；
    /// 形参 `peer_info`：对端信息。
    pub fn new(kind: DiscoveryEventType, peer_info: PeerInfo) -> Self {
        Self { kind, peer_info }
    }
}

/// 发现模块状态查询响应（对应源 `DiscoveryStatusResult`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryStatusResult {
    /// 发现模块是否启用。
    pub enabled: bool,
    /// 在线对端数量。
    pub peer_count: usize,
    /// 活跃 Provider 类型列表。
    pub active_providers: Vec<String>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        DiscoveryEvent, DiscoveryEventType, DiscoveryStatusResult, PeerInfo, null_to_default,
    };

    /// 构造全字段固定对端（与源 Golden 夹具一致）。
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

    /// JSON 字段名、顺序与类型对齐源 Jackson 全字段序列化。
    #[test]
    fn should_serialize_full_peer_like_jackson() {
        let json = serde_json::to_string(&full_peer()).expect("序列化 PeerInfo");
        assert_eq!(
            json,
            "{\"clientId\":\"client-1\",\"clientName\":\"node-1\",\"ip\":\"192.168.1.10\",\"port\":9000,\"printers\":[\"HP-LaserJet\",\"Canon-Pixma\"],\"lastSeen\":1000,\"metadata\":{\"zone\":\"A\"}}"
        );
    }

    /// 默认对端序列化为非 null 的空字段（Rust 口径，源为 null 引用）。
    #[test]
    fn should_serialize_default_peer_with_empty_values() {
        let json = serde_json::to_string(&PeerInfo::default()).expect("序列化默认 PeerInfo");
        assert_eq!(
            json,
            "{\"clientId\":\"\",\"clientName\":\"\",\"ip\":\"\",\"port\":0,\"printers\":[],\"lastSeen\":0,\"metadata\":{}}"
        );
    }

    /// 远端 `null` 字段应回退默认值，未知字段应忽略（对齐 Jackson 宽容读取）。
    #[test]
    fn should_tolerate_null_and_unknown_fields_when_deserialize() {
        let json = r#"{"clientId":"c1","clientName":null,"ip":null,"port":null,"printers":null,"lastSeen":null,"metadata":null,"extra":1}"#;
        let peer: PeerInfo = serde_json::from_str(json).expect("宽容反序列化");
        assert_eq!(peer.client_id, "c1");
        assert!(peer.client_name.is_empty());
        assert!(peer.ip.is_empty());
        assert_eq!(peer.port, 0);
        assert!(peer.printers.is_empty());
        assert_eq!(peer.last_seen, 0);
        assert!(peer.metadata.is_empty());
    }

    /// 中文/emoji/多键元数据应无损往返（BTreeMap 按键排序）。
    #[test]
    fn should_round_trip_unicode_and_metadata() {
        let peer = PeerInfo::new(
            "节点-1",
            "打印机🚀",
            "10.0.0.1",
            65535,
            vec!["打印机一".to_owned(), "🖨️".to_owned()],
            1_700_000_000_000,
            BTreeMap::from([
                ("b".to_owned(), "二".to_owned()),
                ("a".to_owned(), "一".to_owned()),
            ]),
        );
        let json = serde_json::to_vec(&peer).expect("序列化");
        let decoded: PeerInfo = serde_json::from_slice(&json).expect("反序列化");
        assert_eq!(decoded.client_id, peer.client_id);
        assert_eq!(decoded.client_name, peer.client_name);
        assert_eq!(decoded.printers, peer.printers);
        assert_eq!(decoded.metadata, peer.metadata);
        // BTreeMap 序列化顺序为键排序，而非插入顺序。
        assert!(
            String::from_utf8_lossy(&json).contains("\"metadata\":{\"a\":\"一\",\"b\":\"二\"}")
        );
    }

    /// 相等性与哈希仅按 clientId（源 equals/hashCode 语义）。
    #[test]
    fn should_compare_only_by_client_id() {
        let a = PeerInfo::new(
            "c1",
            "nodeA",
            "10.0.0.1",
            8000,
            vec!["P1".to_owned()],
            1000,
            BTreeMap::new(),
        );
        let b = PeerInfo::new(
            "c1",
            "nodeB",
            "10.0.0.2",
            9000,
            vec!["P2".to_owned()],
            2000,
            BTreeMap::new(),
        );
        assert_eq!(a, b);
        let mut set = std::collections::HashSet::new();
        set.insert(a.clone());
        set.insert(b);
        assert_eq!(set.len(), 1);

        let c = PeerInfo::new(
            "c2",
            "nodeA",
            "10.0.0.1",
            8000,
            vec![],
            1000,
            BTreeMap::new(),
        );
        assert_ne!(a, c);
    }

    /// isExpired 严格大于语义：阈值前不逾期、未来时间不逾期。
    #[test]
    fn should_check_expiry_with_strict_greater() {
        let peer = PeerInfo::new("c1", "n", "10.0.0.1", 8000, vec![], 10_000, BTreeMap::new());
        assert!(!peer.is_expired_at(10_000, 5_000));
        assert!(!peer.is_expired_at(15_000, 5_000));
        assert!(peer.is_expired_at(15_001, 5_000));
        assert!(!peer.is_expired_at(5_000, 5_000));
        // 负超时：now >= lastSeen 时 now - lastSeen > -1 恒成立。
        assert!(peer.is_expired_at(10_000, -1));
    }

    /// with_last_seen 只替换时间戳。
    #[test]
    fn should_replace_last_seen_only() {
        let peer = full_peer().with_last_seen(42);
        assert_eq!(peer.last_seen, 42);
        assert_eq!(peer.client_id, "client-1");
        assert_eq!(peer.printers.len(), 2);
    }

    /// DiscoveryEvent JSON：type 枚举常量名 + camelCase peerInfo。
    #[test]
    fn should_serialize_discovery_event_like_source_enum() {
        let event = DiscoveryEvent::new(DiscoveryEventType::Online, full_peer());
        let json = serde_json::to_string(&event).expect("序列化事件");
        assert!(json.starts_with("{\"type\":\"ONLINE\",\"peerInfo\":{\"clientId\":\"client-1\""));
        let decoded: DiscoveryEvent = serde_json::from_str(&json).expect("反序列化事件");
        assert_eq!(decoded.kind, DiscoveryEventType::Online);
        assert_eq!(decoded.peer_info.client_id, "client-1");
    }

    /// 三种事件类型枚举名与源一致。
    #[test]
    fn should_use_source_enum_names_for_event_type() {
        assert_eq!(
            serde_json::to_string(&DiscoveryEventType::Online).expect("序列化"),
            "\"ONLINE\""
        );
        assert_eq!(
            serde_json::to_string(&DiscoveryEventType::Offline).expect("序列化"),
            "\"OFFLINE\""
        );
        assert_eq!(
            serde_json::to_string(&DiscoveryEventType::Update).expect("序列化"),
            "\"UPDATE\""
        );
    }

    /// DiscoveryStatusResult JSON 字段名对齐源。
    #[test]
    fn should_serialize_status_result_camel_case() {
        let status = DiscoveryStatusResult {
            enabled: true,
            peer_count: 2,
            active_providers: vec!["udp-multicast".to_owned(), "gossip".to_owned()],
        };
        let json = serde_json::to_string(&status).expect("序列化状态");
        assert_eq!(
            json,
            "{\"enabled\":true,\"peerCount\":2,\"activeProviders\":[\"udp-multicast\",\"gossip\"]}"
        );
    }

    /// null_to_default 用于容器与原始类型：null → 默认值。
    #[test]
    fn should_map_null_to_default_in_helper() {
        #[derive(serde::Deserialize)]
        struct Wrapper {
            #[serde(default, deserialize_with = "null_to_default")]
            value: u16,
        }
        let wrapper: Wrapper = serde_json::from_str(r#"{"value":null}"#).expect("宽容解析");
        assert_eq!(wrapper.value, 0);
    }
}
