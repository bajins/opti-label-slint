//! 设备发现 Golden 与跨模块场景测试。
//!
//! 固化与源 Java 测试一致的 SHA-256 报文基线（Jackson 字节顺序）：
//! * `PeerInfo` 全字段 JSON 与 UDP 整包（版本 + 大端长度 + JSON）；
//! * `GossipMessage` 十种类型的序列化字节（JOIN/LEAVE/ALIVE/SUSPECT/DEAD/PING_REQ_NACK/
//!   PING/ACK/PING_REQ/PING_REQ_ACK）；
//! * 注册表状态转换、Gossip 引擎状态表与配置默认值映射。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};

use ol_print::discovery::model::{DiscoveryEvent, DiscoveryEventType, PeerInfo};
use ol_print::discovery::registry::RegisterOutcome;
use ol_print::discovery::udp::UdpMessageCodec;
use ol_print::discovery::{
    DiscoveryProperties, GossipEngine, GossipEngineConfig, GossipEvent, GossipMessage, GossipState,
    MemberState, MemberStatus, PeerRegistry, UdpProviderConfig, decode_tcp_frame, encode_tcp_frame,
};

/// 计算字节数组的 SHA-256 小写十六进制摘要。
///
/// 形参 `data`：待哈希字节。
fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// 构造与源 Golden 夹具一致的全字段对端。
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

/// 构造与源 GossipMessageTest 一致的固定成员表。
fn stable_members() -> BTreeMap<String, MemberState> {
    BTreeMap::from([(
        "client-1".to_owned(),
        MemberState::with_time(full_peer(), 2, MemberStatus::Alive, 5000),
    )])
}

/// PeerInfo 全字段 JSON 命中源 Java Golden 哈希。
#[test]
fn should_match_java_peer_info_json_golden() {
    let json = serde_json::to_vec(&full_peer()).expect("序列化 PeerInfo");
    assert_eq!(
        sha256_hex(&json),
        "7242e1e3293c345959b4b8ccd912abaa67a912b9ca9d849289cb5216314ac253"
    );
}

/// UDP 整包与 JSON 部分命中源 UdpMessageCodecTest Golden 哈希。
#[test]
fn should_match_java_udp_packet_golden() {
    let packet = UdpMessageCodec::encode(&full_peer()).expect("编码 UDP 报文");
    assert_eq!(
        sha256_hex(&packet),
        "7fc473d1c0e438b4b82f5a575c8489295e0b7ac36121396ee612fc5041f22d91"
    );
    assert_eq!(
        sha256_hex(&packet[UdpMessageCodec::HEADER_LENGTH..]),
        "7242e1e3293c345959b4b8ccd912abaa67a912b9ca9d849289cb5216314ac253"
    );
}

/// GossipMessage 十种类型序列化命中源 GossipMessageTest Golden 哈希。
#[test]
fn should_match_java_gossip_message_golden() {
    let cases: Vec<(&str, GossipMessage, &str)> = vec![
        (
            "JOIN",
            GossipMessage::join("client-1", 5),
            "51624f56f77e6a1412c55960203f514bc40fcca3f6e936bda9918f78c0b388da",
        ),
        (
            "LEAVE",
            GossipMessage::leave("client-1", 3),
            "5908c814ea945432d6b524f7a427d65ad1a546a8448d583115f5ae96f58353af",
        ),
        (
            "ALIVE",
            GossipMessage::alive("client-1", 7),
            "366334dd623db9170c8f454f8262fcae3e91852d3725b4a5525561c0caacc92c",
        ),
        (
            "SUSPECT",
            GossipMessage::suspect("sender-1", "target-1", 2),
            "f1026f032c008e840c096a3aac37b9f5d6fbfd795f3e629f9c0f96812411da5c",
        ),
        (
            "DEAD",
            GossipMessage::dead("sender-1", "target-1", 9),
            "97ce0554aa305f77f0ce9fb6ac4195078789744b05b0f33eb2a1b6b7f716cf09",
        ),
        (
            "PING_REQ_NACK",
            GossipMessage::ping_req_nack("proxy-1", "target-1", 4),
            "9223e733f9db81eba3169d63b835b3eb46a3901872f812775ca76677a29a59c1",
        ),
        (
            "PING",
            GossipMessage::ping("sender-1", 1, stable_members()),
            "16c537c9f5f98ef3605dba09bbcc173870ac18cd222efbb9031eb5e3b7eea8a0",
        ),
        (
            "ACK",
            GossipMessage::ack("sender-1", 1, stable_members()),
            "06fc9cf5e4bf8cc649ed170e77003ab46868dff6ce999bcb9389f9ef8e4f631e",
        ),
        (
            "PING_REQ",
            GossipMessage::ping_req("sender-1", "target-1", 1, stable_members()),
            "7dfb600c8a0890efe3cf9833306f9766dd20a852f3324d60ab66423e0398b1cc",
        ),
        (
            "PING_REQ_ACK",
            GossipMessage::ping_req_ack("proxy-1", "target-1", 1, stable_members()),
            "32828c6d6c50a7bef61f12f89ebc97704b9b3630a614688625fca7ddcd0dca59",
        ),
    ];
    for (label, message, expected) in cases {
        let json = serde_json::to_vec(&message).expect("序列化 Gossip 消息");
        assert_eq!(sha256_hex(&json), expected, "{label} Golden 哈希漂移");
    }
}

/// 中文/emoji PeerInfo 的 UDP 报文可无损往返。
#[test]
fn should_round_trip_unicode_peer_through_udp_codec() {
    let peer = PeerInfo::new(
        "节点-1",
        "打印机🚀",
        "10.0.0.1",
        54321,
        vec!["一号打印机".to_owned()],
        1_700_000_000_000,
        BTreeMap::from([("region".to_owned(), "华东".to_owned())]),
    );
    let packet = UdpMessageCodec::encode(&peer).expect("编码");
    let decoded = UdpMessageCodec::decode(&packet).expect("解码");
    assert_eq!(decoded.client_id, peer.client_id);
    assert_eq!(decoded.client_name, peer.client_name);
    assert_eq!(decoded.printers, peer.printers);
    assert_eq!(decoded.metadata, peer.metadata);
}

/// DiscoveryEvent 序列化字段名与枚举大小写对齐源。
#[test]
fn should_serialize_discovery_event_golden() {
    let event = DiscoveryEvent::new(DiscoveryEventType::Update, full_peer());
    let json = serde_json::to_string(&event).expect("序列化事件");
    assert!(json.starts_with("{\"type\":\"UPDATE\",\"peerInfo\":{"));
    let decoded: DiscoveryEvent = serde_json::from_str(&json).expect("反序列化事件");
    assert_eq!(decoded.kind, DiscoveryEventType::Update);
}

/// 注册表：首次 ONLINE、更新 UPDATE、时钟推进后过期清理返回完整对端。
#[test]
fn should_drive_registry_state_transitions_with_fake_clock() {
    let clock_value = Arc::new(AtomicI64::new(1_000));
    let handle = Arc::clone(&clock_value);
    let clock: Arc<dyn Fn() -> i64 + Send + Sync> = Arc::new(move || handle.load(Ordering::SeqCst));
    let registry = PeerRegistry::with_peer_timeout(clock, 5_000);

    let first = registry.register(full_peer());
    assert!(matches!(first, RegisterOutcome::Online(_)));
    assert_eq!(first.event_type(), Some(DiscoveryEventType::Online));
    let updated = registry.register(PeerInfo::new(
        "client-1",
        "node-1b",
        "192.168.1.10",
        9000,
        vec![],
        0,
        BTreeMap::new(),
    ));
    assert!(matches!(updated, RegisterOutcome::Update(_)));
    assert_eq!(registry.size(), 1);

    assert!(registry.evict_expired().is_empty());
    clock_value.store(6_001, Ordering::SeqCst);
    let evicted = registry.evict_expired();
    assert_eq!(evicted.len(), 1);
    assert_eq!(evicted[0].client_id, "client-1");
    assert_eq!(registry.size(), 0);
}

/// GossipState 状态表：incarnation 胜出、ALIVE 反驳与 SUSPECT/DEAD 转换。
#[test]
fn should_follow_gossip_state_transition_table() {
    let mut state = GossipState::new("self");
    state.init_self(full_peer(), 1_000);

    let remote_state = |status: MemberStatus, incarnation: i64| {
        BTreeMap::from([(
            "client-1".to_owned(),
            MemberState::with_time(full_peer(), incarnation, status, 1),
        )])
    };

    // incarnation 更大的 SUSPECT 覆盖 ALIVE。
    state.merge(&remote_state(MemberStatus::Alive, 0), 1_100);
    let outcome = state.merge(&remote_state(MemberStatus::Suspect, 1), 1_200);
    assert_eq!(
        outcome.changes.get("client-1").map(|member| member.status),
        Some(MemberStatus::Suspect)
    );
    // incarnation 相同，ALIVE 胜过 SUSPECT。
    let outcome = state.merge(&remote_state(MemberStatus::Alive, 1), 1_300);
    assert_eq!(
        state.get("client-1").map(|member| member.status),
        Some(MemberStatus::Alive)
    );
    assert!(!outcome.changes.is_empty());
    // mark_suspect 仅当 incarnation 不大于声明值。
    assert!(!state.mark_suspect("client-1", 0, 1_400).changed);
    assert!(state.mark_suspect("client-1", 1, 1_500).changed);
    // SUSPECT 超时清理严格大于。
    assert!(state.evict_suspects(1_500 + 5_000, 5_000).is_empty());
    let evicted = state.evict_suspects(1_500 + 5_001, 5_000);
    assert_eq!(evicted.len(), 1);
    assert_eq!(evicted[0].0, "client-1");
}

/// GossipEngine 场景：自身被 SUSPECT 时递增 incarnation 并广播 ALIVE 反驳。
#[test]
fn should_refute_suspect_with_alive_broadcast_in_engine() {
    let self_peer = PeerInfo::new(
        "self",
        "自身",
        "127.0.0.1",
        8080,
        Vec::new(),
        0,
        BTreeMap::new(),
    );
    let config = GossipEngineConfig {
        tcp_port: 54322,
        indirect_probes: 3,
        suspect_timeout_ms: 5_000,
        rng_seed: 7,
    };
    let mut engine = GossipEngine::new(self_peer, config, 1_000);
    let suspect = GossipMessage::suspect("remote", "self", 4);
    let outcome = engine.on_message(&suspect, 2_000);
    assert_eq!(engine.self_incarnation(), 5);
    let alive_broadcast = outcome.directives.iter().any(|directive| {
        matches!(
            directive,
            ol_print::discovery::GossipDirective::UdpBroadcast(message)
                if message.kind == ol_print::discovery::GossipType::Alive
        )
    });
    assert!(alive_broadcast, "应广播 ALIVE 反驳");
    assert!(outcome.events.is_empty(), "自身反驳不产生对端事件");
}

/// GossipEngine 场景：不可达成员经 SUSPECT 超时产生 PeerDead 事件与 DEAD 广播。
#[test]
fn should_emit_peer_dead_after_suspect_timeout() {
    let self_peer = PeerInfo::new(
        "self",
        "自身",
        "127.0.0.1",
        8080,
        Vec::new(),
        0,
        BTreeMap::new(),
    );
    let config = GossipEngineConfig {
        tcp_port: 54322,
        indirect_probes: 3,
        suspect_timeout_ms: 500,
        rng_seed: 11,
    };
    let mut engine = GossipEngine::new(self_peer, config, 1_000);
    let members = BTreeMap::from([(
        "client-1".to_owned(),
        MemberState::with_time(full_peer(), 0, MemberStatus::Alive, 1),
    )]);
    engine.on_message(&GossipMessage::ping("client-1", 0, members), 1_100);
    let attempt = engine.protocol_round().expect("应有 PING 目标");
    assert_eq!(attempt.target_id, "client-1");
    let outcome = engine.on_probes_failed(&attempt.target_id, attempt.target_incarnation, 1_200);
    assert!(outcome.events.is_empty(), "SUSPECT 不上报");
    assert!(engine.tick_suspects(1_700).events.is_empty());
    let outcome = engine.tick_suspects(1_701);
    assert!(outcome.events.iter().any(|event| matches!(
        event,
        GossipEvent::PeerDead { client_id } if client_id == "client-1"
    )));
    assert!(outcome.directives.iter().any(|directive| matches!(
        directive,
        ol_print::discovery::GossipDirective::UdpBroadcast(message)
            if message.kind == ol_print::discovery::GossipType::Dead
    )));
}

/// TCP 帧编解码与 UDP 报文版本在跨模块边界保持兼容。
#[test]
fn should_frame_gossip_message_over_tcp() {
    let message = GossipMessage::ping("client-1", 3, stable_members());
    let frame = encode_tcp_frame(&message).expect("编码 TCP 帧");
    assert_eq!(
        i32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize,
        frame.len() - 4
    );
    assert_eq!(decode_tcp_frame(&frame).expect("解码 TCP 帧"), message);
}

/// 默认配置映射命中源默认值（含 UDP 组播地址与 Gossip 端口）。
#[test]
fn should_map_default_discovery_properties() {
    let props = DiscoveryProperties::from_config(&ol_core::config::defaults());
    assert!(!props.enabled);
    assert_eq!(props.peer_timeout, Duration::from_millis(15_000));
    assert_eq!(props.evict_interval, Duration::from_millis(5_000));
    assert_eq!(props.udp.multicast_group, "239.255.255.250");
    assert_eq!(props.udp.multicast_port, 54321);
    assert_eq!(props.gossip.tcp_port, 54322);
    assert_eq!(props.gossip.udp_port, 54323);
    assert_eq!(props.gossip.indirect_probes, 3);
    assert_eq!(props.gossip.suspect_timeout, Duration::from_secs(5));
    let udp = UdpProviderConfig::from_properties(&props.udp).expect("解析默认组播配置");
    assert_eq!(udp.multicast_port, 54321);
}
