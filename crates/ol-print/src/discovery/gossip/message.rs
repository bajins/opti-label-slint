//! Gossip 协议消息模型与 TCP 长度前缀帧编解码。
//!
//! 消息 JSON 对齐源 Jackson 序列化：`{type, senderId, incarnation, members, targetId}`
//! （字段顺序按源实测，UDP 广播 Golden 哈希依赖该顺序）；`members` 为
//! `clientId -> MemberState` 的增量成员表，`targetId` 仅 SUSPECT/DEAD 与间接探测使用。
//! TCP 帧为 `int32 大端长度 + JSON`，读取上限按源 `GossipProvider.readMessage` 的
//! 4 MiB（UDP 报文另行限制 4096 字节，见 `udp` 模块）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::discovery::DiscoveryError;
use crate::discovery::model::null_to_default;

use super::state::MemberState;

/// Gossip 消息类型（TCP 可靠交换 + UDP 状态广播）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GossipType {
    /// 加入集群（TCP）。
    Join,
    /// 离开集群（TCP）。
    Leave,
    /// 协议 ping（TCP，携带成员表反熵）。
    Ping,
    /// 协议 ack（TCP，携带成员表反熵）。
    Ack,
    /// 存活声明（UDP 广播，用于反驳 SUSPECT）。
    Alive,
    /// 怀疑声明（UDP 广播）。
    Suspect,
    /// 死亡声明（UDP 广播）。
    Dead,
    /// 间接探测请求（TCP）：请求代理代为探测目标。
    PingReq,
    /// 间接探测成功回复（TCP）。
    PingReqAck,
    /// 间接探测失败回复（TCP）。
    PingReqNack,
}

/// Gossip 协议消息。
///
/// 字段声明顺序即源 Jackson 序列化顺序（`type/senderId/incarnation/members/targetId`），
/// 修改顺序会破坏与源测试 Golden 哈希的字节兼容性；`members`/`targetId` 缺省序列化为
/// `null`（Jackson 默认包含 null 字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GossipMessage {
    /// 消息类型（JSON 键为 `type`）。
    #[serde(rename = "type")]
    pub kind: GossipType,
    /// 发送者 clientId。
    #[serde(default, deserialize_with = "null_to_default")]
    pub sender_id: String,
    /// 发送者的 incarnation（单调递增，用于冲突解决）。
    #[serde(default, deserialize_with = "null_to_default")]
    pub incarnation: i64,
    /// 增量成员信息（TCP 消息携带）。
    #[serde(default)]
    pub members: Option<BTreeMap<String, MemberState>>,
    /// 目标 clientId（SUSPECT/DEAD 与间接探测）。
    #[serde(default)]
    pub target_id: Option<String>,
}

impl GossipMessage {
    /// 创建 JOIN 消息。
    ///
    /// 形参 `sender_id`：发送者 clientId；
    /// 形参 `incarnation`：发送者 incarnation。
    pub fn join(sender_id: impl Into<String>, incarnation: i64) -> Self {
        Self::simple(GossipType::Join, sender_id, incarnation)
    }

    /// 创建 LEAVE 消息。
    ///
    /// 形参 `sender_id`：发送者 clientId；
    /// 形参 `incarnation`：发送者 incarnation。
    pub fn leave(sender_id: impl Into<String>, incarnation: i64) -> Self {
        Self::simple(GossipType::Leave, sender_id, incarnation)
    }

    /// 创建 ALIVE 声明。
    ///
    /// 形参 `sender_id`：发送者 clientId；
    /// 形参 `incarnation`：发送者 incarnation。
    pub fn alive(sender_id: impl Into<String>, incarnation: i64) -> Self {
        Self::simple(GossipType::Alive, sender_id, incarnation)
    }

    /// 创建 SUSPECT 声明。
    ///
    /// 形参 `sender_id`：发送者 clientId；
    /// 形参 `target_id`：被怀疑目标；
    /// 形参 `incarnation`：目标的 incarnation。
    pub fn suspect(
        sender_id: impl Into<String>,
        target_id: impl Into<String>,
        incarnation: i64,
    ) -> Self {
        let mut message = Self::simple(GossipType::Suspect, sender_id, incarnation);
        message.target_id = Some(target_id.into());
        message
    }

    /// 创建 DEAD 声明。
    ///
    /// 形参 `sender_id`：发送者 clientId；
    /// 形参 `target_id`：死亡目标；
    /// 形参 `incarnation`：死亡判定使用的 incarnation（对齐源：定时扫描广播自身值）。
    pub fn dead(
        sender_id: impl Into<String>,
        target_id: impl Into<String>,
        incarnation: i64,
    ) -> Self {
        let mut message = Self::simple(GossipType::Dead, sender_id, incarnation);
        message.target_id = Some(target_id.into());
        message
    }

    /// 创建 PING 消息（携带成员表反熵）。
    ///
    /// 形参 `sender_id`：发送者 clientId；
    /// 形参 `incarnation`：发送者 incarnation；
    /// 形参 `members`：增量成员表。
    pub fn ping(
        sender_id: impl Into<String>,
        incarnation: i64,
        members: BTreeMap<String, MemberState>,
    ) -> Self {
        let mut message = Self::simple(GossipType::Ping, sender_id, incarnation);
        message.members = Some(members);
        message
    }

    /// 创建 ACK 消息（携带成员表反熵）。
    ///
    /// 形参 `sender_id`：发送者 clientId；
    /// 形参 `incarnation`：发送者 incarnation；
    /// 形参 `members`：增量成员表。
    pub fn ack(
        sender_id: impl Into<String>,
        incarnation: i64,
        members: BTreeMap<String, MemberState>,
    ) -> Self {
        let mut message = Self::simple(GossipType::Ack, sender_id, incarnation);
        message.members = Some(members);
        message
    }

    /// 创建 PING_REQ 消息（SWIM 间接探测请求）。
    ///
    /// 形参 `sender_id`：发起者 clientId；
    /// 形参 `target_id`：被探测目标；
    /// 形参 `incarnation`：发起者 incarnation；
    /// 形参 `members`：增量成员表（反熵）。
    pub fn ping_req(
        sender_id: impl Into<String>,
        target_id: impl Into<String>,
        incarnation: i64,
        members: BTreeMap<String, MemberState>,
    ) -> Self {
        let mut message = Self::simple(GossipType::PingReq, sender_id, incarnation);
        message.target_id = Some(target_id.into());
        message.members = Some(members);
        message
    }

    /// 创建 PING_REQ_ACK 消息（间接探测成功）。
    ///
    /// 形参 `sender_id`：代理 clientId；
    /// 形参 `target_id`：被探测目标；
    /// 形参 `incarnation`：代理 incarnation；
    /// 形参 `members`：增量成员表（反熵）。
    pub fn ping_req_ack(
        sender_id: impl Into<String>,
        target_id: impl Into<String>,
        incarnation: i64,
        members: BTreeMap<String, MemberState>,
    ) -> Self {
        let mut message = Self::simple(GossipType::PingReqAck, sender_id, incarnation);
        message.target_id = Some(target_id.into());
        message.members = Some(members);
        message
    }

    /// 创建 PING_REQ_NACK 消息（间接探测失败或代理无目标信息）。
    ///
    /// 形参 `sender_id`：代理 clientId；
    /// 形参 `target_id`：被探测目标；
    /// 形参 `incarnation`：代理 incarnation。
    pub fn ping_req_nack(
        sender_id: impl Into<String>,
        target_id: impl Into<String>,
        incarnation: i64,
    ) -> Self {
        let mut message = Self::simple(GossipType::PingReqNack, sender_id, incarnation);
        message.target_id = Some(target_id.into());
        message
    }

    /// 构造仅含类型/发送者/incarnation 的消息。
    ///
    /// 形参 `kind`：消息类型；
    /// 形参 `sender_id`：发送者 clientId；
    /// 形参 `incarnation`：发送者 incarnation。
    fn simple(kind: GossipType, sender_id: impl Into<String>, incarnation: i64) -> Self {
        Self {
            kind,
            sender_id: sender_id.into(),
            incarnation,
            members: None,
            target_id: None,
        }
    }

    /// 目标 clientId 文本（缺省为空串，便于日志）。
    pub fn target_id_str(&self) -> &str {
        self.target_id.as_deref().unwrap_or("")
    }
}

/// TCP 帧最大负载（对齐源 `readMessage` 的 4 MiB 上限）。
pub const MAX_TCP_FRAME_SIZE: usize = 4 * 1024 * 1024;

/// 将消息编码为 TCP 帧（4 字节大端长度 + JSON）。
///
/// 形参 `message`：待发送消息。
///
/// 返回值：完整帧；序列化失败或超过 [`MAX_TCP_FRAME_SIZE`] 时返回
/// [`DiscoveryError::Codec`]。
pub fn encode_tcp_frame(message: &GossipMessage) -> Result<Vec<u8>, DiscoveryError> {
    let json = serde_json::to_vec(message)
        .map_err(|error| DiscoveryError::Codec(format!("Gossip 消息序列化失败: {error}")))?;
    if json.len() > MAX_TCP_FRAME_SIZE {
        return Err(DiscoveryError::Codec(format!(
            "Gossip TCP 帧超过上限: {}",
            json.len()
        )));
    }
    let length = i32::try_from(json.len())
        .map_err(|_| DiscoveryError::Codec("Gossip TCP 帧长度超出 int32".to_owned()))?;
    let mut frame = Vec::with_capacity(4 + json.len());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&json);
    Ok(frame)
}

/// 校验 4 字节长度前缀并返回负载长度。
///
/// 形参 `prefix`：帧头 4 字节。
///
/// 返回值：`1..=MAX_TCP_FRAME_SIZE` 时返回长度；否则返回 `None`（对齐源日志后拒绝）。
pub fn frame_payload_len(prefix: [u8; 4]) -> Option<usize> {
    let length = i32::from_be_bytes(prefix);
    if length <= 0 || length as usize > MAX_TCP_FRAME_SIZE {
        return None;
    }
    Some(length as usize)
}

/// 解码 TCP 帧负载（JSON → 消息）。
///
/// 形参 `payload`：长度前缀之后的 JSON 字节。
pub fn decode_tcp_payload(payload: &[u8]) -> Option<GossipMessage> {
    serde_json::from_slice(payload).ok()
}

/// 解码完整 TCP 帧（长度前缀 + JSON），用于离线测试与诊断。
///
/// 形参 `frame`：完整帧字节。
pub fn decode_tcp_frame(frame: &[u8]) -> Option<GossipMessage> {
    if frame.len() < 4 {
        return None;
    }
    let length = frame_payload_len([frame[0], frame[1], frame[2], frame[3]])?;
    if frame.len() != 4 + length {
        return None;
    }
    decode_tcp_payload(&frame[4..])
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        GossipMessage, GossipType, MAX_TCP_FRAME_SIZE, decode_tcp_frame, encode_tcp_frame,
        frame_payload_len,
    };
    use crate::discovery::MemberState;
    use crate::discovery::MemberStatus;
    use crate::discovery::model::PeerInfo;

    /// 构造稳定对端（与源 Golden 一致）。
    fn stable_peer() -> PeerInfo {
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

    /// 构造稳定成员表（固定 statusChangeTime）。
    fn stable_members() -> BTreeMap<String, MemberState> {
        let mut members = BTreeMap::new();
        members.insert(
            "client-1".to_owned(),
            MemberState::with_time(stable_peer(), 2, MemberStatus::Alive, 5000),
        );
        members
    }

    /// 各类工厂方法应设置正确字段（JOIN/LEAVE/ALIVE 无 target/members）。
    #[test]
    fn should_set_fields_when_factory_methods_create() {
        let join = GossipMessage::join("c1", 5);
        assert_eq!(join.kind, GossipType::Join);
        assert_eq!(join.sender_id, "c1");
        assert_eq!(join.incarnation, 5);
        assert!(join.target_id.is_none());
        assert!(join.members.is_none());

        let leave = GossipMessage::leave("c1", 3);
        assert_eq!(leave.kind, GossipType::Leave);
        assert_eq!(leave.incarnation, 3);

        let alive = GossipMessage::alive("c1", 7);
        assert_eq!(alive.kind, GossipType::Alive);
        assert_eq!(alive.incarnation, 7);

        let suspect = GossipMessage::suspect("s1", "t1", 2);
        assert_eq!(suspect.kind, GossipType::Suspect);
        assert_eq!(suspect.target_id.as_deref(), Some("t1"));
        assert_eq!(suspect.incarnation, 2);

        let dead = GossipMessage::dead("s1", "t1", 9);
        assert_eq!(dead.kind, GossipType::Dead);
        assert_eq!(dead.target_id.as_deref(), Some("t1"));

        let ping = GossipMessage::ping("s1", 1, stable_members());
        assert_eq!(ping.kind, GossipType::Ping);
        assert_eq!(ping.members.as_ref().map(BTreeMap::len), Some(1));
        assert!(ping.target_id.is_none());

        let ack = GossipMessage::ack("s1", 1, stable_members());
        assert_eq!(ack.kind, GossipType::Ack);

        let ping_req = GossipMessage::ping_req("s1", "t1", 1, stable_members());
        assert_eq!(ping_req.kind, GossipType::PingReq);
        assert_eq!(ping_req.target_id.as_deref(), Some("t1"));
        assert!(ping_req.members.is_some());

        let ping_req_ack = GossipMessage::ping_req_ack("p1", "t1", 1, stable_members());
        assert_eq!(ping_req_ack.kind, GossipType::PingReqAck);
        assert_eq!(ping_req_ack.target_id.as_deref(), Some("t1"));

        let ping_req_nack = GossipMessage::ping_req_nack("p1", "t1", 4);
        assert_eq!(ping_req_nack.kind, GossipType::PingReqNack);
        assert!(ping_req_nack.members.is_none());
    }

    /// JOIN JSON 字段与顺序对齐源 Jackson（含 null 字段）。
    #[test]
    fn should_serialize_join_like_jackson() {
        let json = serde_json::to_string(&GossipMessage::join("client-1", 5)).expect("序列化");
        assert_eq!(
            json,
            "{\"type\":\"JOIN\",\"senderId\":\"client-1\",\"incarnation\":5,\"members\":null,\"targetId\":null}"
        );
    }

    /// 全部消息类型序列化→反序列化→再序列化字节一致。
    #[test]
    fn should_preserve_bytes_when_round_trip_all_types() {
        let messages = vec![
            GossipMessage::join("client-1", 5),
            GossipMessage::leave("client-1", 3),
            GossipMessage::alive("client-1", 7),
            GossipMessage::suspect("sender-1", "target-1", 2),
            GossipMessage::dead("sender-1", "target-1", 9),
            GossipMessage::ping_req_nack("proxy-1", "target-1", 4),
            GossipMessage::ping("sender-1", 1, stable_members()),
            GossipMessage::ack("sender-1", 1, stable_members()),
            GossipMessage::ping_req("sender-1", "target-1", 1, stable_members()),
            GossipMessage::ping_req_ack("proxy-1", "target-1", 1, stable_members()),
        ];
        for message in messages {
            let original = serde_json::to_vec(&message).expect("序列化");
            let decoded: GossipMessage = serde_json::from_slice(&original).expect("反序列化");
            assert_eq!(
                serde_json::to_vec(&decoded).expect("再序列化"),
                original,
                "round-trip {:?} 应字节一致",
                message.kind
            );
        }
    }

    /// incarnation 取 i64::MAX 应精确往返（长整型不溢出）。
    #[test]
    fn should_round_trip_max_incarnation() {
        let message = GossipMessage::alive("c1", i64::MAX);
        let decoded: GossipMessage =
            serde_json::from_slice(&serde_json::to_vec(&message).expect("序列化"))
                .expect("反序列化");
        assert_eq!(decoded.incarnation, i64::MAX);
    }

    /// 空成员表与默认字段应可往返。
    #[test]
    fn should_round_trip_empty_members() {
        let message = GossipMessage::ack("", 0, BTreeMap::new());
        let json = serde_json::to_vec(&message).expect("序列化");
        let decoded: GossipMessage = serde_json::from_slice(&json).expect("反序列化");
        assert!(decoded.sender_id.is_empty());
        assert_eq!(decoded.members.as_ref().map(BTreeMap::len), Some(0));
    }

    /// TCP 帧 = 4 字节大端长度 + JSON，可离线解码；长度非法/不一致/超限返回 None。
    #[test]
    fn should_encode_and_decode_tcp_frame() {
        let message = GossipMessage::ping("sender-1", 1, stable_members());
        let frame = encode_tcp_frame(&message).expect("编码帧");
        let length = i32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        assert_eq!(length, frame.len() - 4);
        assert_eq!(decode_tcp_frame(&frame).expect("解码帧"), message);

        assert!(decode_tcp_frame(&[]).is_none());
        assert!(decode_tcp_frame(&[0, 0, 0, 0]).is_none());
        let mut negative = frame.clone();
        negative[..4].copy_from_slice(&(-1_i32).to_be_bytes());
        assert!(decode_tcp_frame(&negative).is_none());
        let mut oversize = frame.clone();
        oversize[..4].copy_from_slice(&((MAX_TCP_FRAME_SIZE + 1) as i32).to_be_bytes());
        assert!(decode_tcp_frame(&oversize).is_none());
        // 帧负载截断（长度前缀大于实际剩余）。
        let truncated = &frame[..frame.len() - 1];
        assert!(decode_tcp_frame(truncated).is_none());
    }

    /// 长度前缀校验边界：1..=4MiB 接受，0/负数/超限拒绝。
    #[test]
    fn should_validate_frame_prefix_boundaries() {
        assert_eq!(frame_payload_len(1_i32.to_be_bytes()), Some(1));
        assert_eq!(
            frame_payload_len((MAX_TCP_FRAME_SIZE as i32).to_be_bytes()),
            Some(MAX_TCP_FRAME_SIZE)
        );
        assert_eq!(frame_payload_len(0_i32.to_be_bytes()), None);
        assert_eq!(frame_payload_len((-1_i32).to_be_bytes()), None);
        assert_eq!(
            frame_payload_len(((MAX_TCP_FRAME_SIZE + 1) as i32).to_be_bytes()),
            None
        );
    }

    /// 非法 JSON 负载返回 None。
    #[test]
    fn should_reject_invalid_tcp_payload() {
        assert!(decode_tcp_frame(b"\x00\x00\x00\x09not a json").is_none());
    }
}
