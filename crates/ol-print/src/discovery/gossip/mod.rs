//! Gossip/SWIM 协议发现：消息模型、成员状态机、纯逻辑引擎与网络 Provider。
//!
//! 结构对应源 `print/discovery/gossip`：
//! * [`message`]：`GossipMessage`/`GossipType` 与 TCP 长度前缀帧；
//! * [`state`]：`GossipState`/`MemberState`/`MemberStatus` 与 incarnation 冲突解决；
//! * [`engine`]：消息处理、协议轮次、间接探测与广播决策（可脱离网络测试）；
//! * [`provider`]：TCP 监听/连接、UDP 广播、定时任务与生命周期。

pub mod engine;
pub mod message;
pub mod provider;
pub mod state;

pub use engine::GossipDirective;
pub use engine::GossipEngine;
pub use engine::GossipEngineConfig;
pub use engine::GossipEvent;
pub use engine::GossipOutcome;
pub use engine::GossipPingAttempt;
pub use engine::GossipProbe;
pub use message::GossipMessage;
pub use message::GossipType;
pub use message::MAX_TCP_FRAME_SIZE;
pub use message::decode_tcp_frame;
pub use message::decode_tcp_payload;
pub use message::encode_tcp_frame;
pub use message::frame_payload_len;
pub use provider::BROADCAST_ADDRESS;
pub use provider::GossipProvider;
pub use provider::GossipProviderConfig;
pub use provider::MAX_UDP_PACKET_SIZE;
pub use provider::TCP_TIMEOUT;
pub use state::GossipState;
pub use state::MemberState;
pub use state::MemberStatus;
pub use state::MergeOutcome;
pub use state::SuspectOutcome;
