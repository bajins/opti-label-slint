//! Gossip/SWIM 协议引擎：消息处理、协议轮次、间接探测与状态广播决策。
//!
//! 引擎是纯逻辑层：输入为消息与当前时间，输出为上层事件（成员上线/下线）与网络指令
//! （TCP 单向发送、UDP 有限广播）；网络收发、定时与生命周期由 Provider 负责。这样
//! `on_message`/`protocol_round`/`tick_suspects` 的状态转换可以在无网络环境下确定性测试。
//!
//! 逐分支对齐源 `GossipProvider`：
//! * 入站 JOIN/PING 合并成员表并回 ACK；ACK 仅合并；ALIVE 仅合并携带的成员表；
//! * SUSPECT 标记目标（自身被怀疑则递增 incarnation 反驳并广播 ALIVE）；
//! * DEAD/LEAVE 移除目标并上报下线；
//! * PING_REQ 由 Provider 代探目标后按结果回 PING_REQ_ACK/NACK；
//! * 协议轮次随机 PING 一个 ALIVE 成员，失败后按 `indirectProbes` 数量经代理间接探测，
//!   全部失败才标记 SUSPECT（UDP 广播 + TCP 推随机子集）；
//! * SUSPECT 超时（`suspectTimeout`）转 DEAD 广播并上报下线。
//!
//! 与源的差异：JOIN 携带自身成员表，Provider 会合并种子应答的 ACK（源 JOIN 不带成员且
//! 丢弃 ACK，导致种子加入实际不生效，见 P-229）；自身反驳不再向聚合层上报自身为对端。

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};

use rand::SeedableRng;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;

use crate::discovery::model::PeerInfo;

use super::message::GossipMessage;
use super::message::GossipType;
use super::state::GossipState;
use super::state::MemberState;
use super::state::MemberStatus;

/// Gossip 引擎配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GossipEngineConfig {
    /// TCP 端口（源对所有成员统一使用本节点配置端口连接）。
    pub tcp_port: u16,
    /// 每轮间接探测的代理数量。
    pub indirect_probes: usize,
    /// SUSPECT 超时（毫秒）。
    pub suspect_timeout_ms: i64,
    /// 随机数种子（测试固定，生产可用时间/随机熵）。
    pub rng_seed: u64,
}

/// 上层事件：成员上线或下线（SUSPECT 不上报，对齐源）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GossipEvent {
    /// 成员处于 ALIVE（新发现或心跳/反熵更新）。
    PeerAlive(PeerInfo),
    /// 成员被判定 DEAD 或主动 LEAVE（已从成员表移除）。
    PeerDead {
        /// 下线成员的 clientId。
        client_id: String,
    },
}

/// 引擎产出的网络指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GossipDirective {
    /// TCP 单向发送（发送后读取并丢弃应答，对齐源 `sendTcpMessage` 的同步等待）。
    TcpSend {
        /// 目标地址（成员 IP + 本节点配置的 TCP 端口）。
        address: SocketAddr,
        /// 待发送消息。
        message: GossipMessage,
    },
    /// UDP 有限广播（`255.255.255.255:udpPort`）。
    UdpBroadcast(GossipMessage),
}

/// 代探目标：clientId 与 TCP 地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GossipProbe {
    /// 被探测目标 clientId。
    pub target_id: String,
    /// 目标 TCP 地址。
    pub address: SocketAddr,
}

/// 一次协议轮次的 PING 尝试。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GossipPingAttempt {
    /// 目标 clientId。
    pub target_id: String,
    /// 目标选中的 incarnation（SUSPECT 声明使用）。
    pub target_incarnation: i64,
    /// 目标 TCP 地址。
    pub address: SocketAddr,
    /// 携带完整成员表的 PING 消息。
    pub message: GossipMessage,
    /// 间接探测代理（已随机排序，数量不超过 `indirect_probes`）。
    pub proxies: Vec<GossipProbe>,
}

/// 引擎处理结果：事件 + 网络指令 + 同步回复 + 待代探目标。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GossipOutcome {
    /// 上层事件。
    pub events: Vec<GossipEvent>,
    /// 网络指令。
    pub directives: Vec<GossipDirective>,
    /// 入站 TCP 消息的同步回复（ACK/NACK 等）。
    pub reply: Option<GossipMessage>,
    /// PING_REQ 的代探目标。
    pub probe: Option<GossipProbe>,
}

impl GossipOutcome {
    /// 合并另一个处理结果（事件/指令/回复/代探目标依次追加）。
    ///
    /// 形参 `other`：待合并的结果。
    pub fn absorb(&mut self, other: Self) {
        self.events.extend(other.events);
        self.directives.extend(other.directives);
        if other.reply.is_some() {
            self.reply = other.reply;
        }
        if other.probe.is_some() {
            self.probe = other.probe;
        }
    }
}

/// Gossip 协议引擎。
pub struct GossipEngine {
    /// 成员状态机。
    state: GossipState,
    /// 自身对端信息。
    self_peer: PeerInfo,
    /// 引擎配置。
    config: GossipEngineConfig,
    /// 随机数源（代理排序、随机成员选择与 TCP 推送子集）。
    rng: StdRng,
}

impl GossipEngine {
    /// 创建引擎并登记自身为 ALIVE。
    ///
    /// 形参 `self_peer`：自身对端信息（clientId 非空由 Provider 校验）；
    /// 形参 `config`：引擎配置；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    pub fn new(self_peer: PeerInfo, config: GossipEngineConfig, now_ms: i64) -> Self {
        let mut state = GossipState::new(self_peer.client_id.clone());
        state.init_self(self_peer.clone(), now_ms);
        Self {
            state,
            self_peer,
            config,
            rng: StdRng::seed_from_u64(config.rng_seed),
        }
    }

    /// 自身 clientId。
    pub fn self_client_id(&self) -> &str {
        &self.self_peer.client_id
    }

    /// 自身 incarnation。
    pub fn self_incarnation(&self) -> i64 {
        self.state.self_incarnation()
    }

    /// 成员状态快照（clientId 排序）。
    pub fn members(&self) -> BTreeMap<String, MemberState> {
        self.state.members_snapshot()
    }

    /// 按 clientId 查询成员状态。
    ///
    /// 形参 `client_id`：客户端唯一标识。
    pub fn member(&self, client_id: &str) -> Option<MemberState> {
        self.state.get(client_id).cloned()
    }

    /// 构造 JOIN 消息（携带当前成员表，修正源种子加入不生效的问题，见 P-229）。
    pub fn join_message(&self) -> GossipMessage {
        let mut message = GossipMessage::join(self.self_client_id(), self.state.self_incarnation());
        message.members = Some(self.state.members_snapshot());
        message
    }

    /// 构造 LEAVE 消息。
    pub fn leave_message(&self) -> GossipMessage {
        GossipMessage::leave(self.self_client_id(), self.state.self_incarnation())
    }

    /// 构造携带完整成员表的 PING 消息。
    pub fn ping_message(&self) -> GossipMessage {
        GossipMessage::ping(
            self.self_client_id(),
            self.state.self_incarnation(),
            self.state.members_snapshot(),
        )
    }

    /// 构造携带完整成员表的 ACK 消息。
    fn ack_message(&self) -> GossipMessage {
        GossipMessage::ack(
            self.self_client_id(),
            self.state.self_incarnation(),
            self.state.members_snapshot(),
        )
    }

    /// 构造携带完整成员表的 PING_REQ 消息（间接探测请求）。
    ///
    /// 形参 `target_id`：被探测目标 clientId。
    pub fn ping_req_message(&self, target_id: &str) -> GossipMessage {
        GossipMessage::ping_req(
            self.self_client_id(),
            target_id,
            self.state.self_incarnation(),
            self.state.members_snapshot(),
        )
    }

    /// 构造仅携带自身成员状态的 ALIVE 消息（反驳与手动心跳使用）。
    pub fn alive_self_message(&self) -> GossipMessage {
        let mut message =
            GossipMessage::alive(self.self_client_id(), self.state.self_incarnation());
        let mut members = BTreeMap::new();
        if let Some(self_state) = self.state.get(self.self_client_id()) {
            members.insert(self.self_client_id().to_owned(), self_state.clone());
        }
        message.members = Some(members);
        message
    }

    /// 执行一个协议轮次：随机选择 ALIVE 成员并给出 PING 尝试（无候选返回 `None`）。
    pub fn protocol_round(&mut self) -> Option<GossipPingAttempt> {
        let (target_id, target) = self.state.random_alive_member(&mut self.rng)?;
        let address = self.member_address(&target.peer_info)?;
        let mut candidates = self.state.alive_members_excluding(&[target_id.as_str()]);
        candidates.shuffle(&mut self.rng);
        candidates.truncate(self.config.indirect_probes);
        let proxies = candidates
            .into_iter()
            .filter_map(|(client_id, member)| {
                self.member_address(&member.peer_info)
                    .map(|address| GossipProbe {
                        target_id: client_id,
                        address,
                    })
            })
            .collect();
        Some(GossipPingAttempt {
            target_id,
            target_incarnation: target.incarnation,
            address,
            message: self.ping_message(),
            proxies,
        })
    }

    /// 处理入站消息（TCP 与 UDP 共用；Provider 仅对 TCP 连接写回 `reply`）。
    ///
    /// 形参 `message`：入站消息；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    pub fn on_message(&mut self, message: &GossipMessage, now_ms: i64) -> GossipOutcome {
        match message.kind {
            GossipType::Join | GossipType::Ping => {
                let mut outcome = self.merge_members(message.members.as_ref(), now_ms);
                outcome.reply = Some(self.ack_message());
                outcome
            }
            GossipType::Ack => self.merge_members(message.members.as_ref(), now_ms),
            GossipType::Alive => {
                let mut outcome = self.merge_members(message.members.as_ref(), now_ms);
                // 源在 TCP 通道收到状态消息后回 ACK；UDP 通道由 Provider 忽略 reply。
                outcome.reply = Some(self.ack_message());
                outcome
            }
            GossipType::Suspect => self.handle_suspect(message, now_ms),
            GossipType::Dead => {
                let mut outcome = GossipOutcome::default();
                if let Some(target_id) = message.target_id.as_deref()
                    && self
                        .state
                        .mark_dead(target_id, message.incarnation)
                        .is_some()
                {
                    outcome.events.push(GossipEvent::PeerDead {
                        client_id: target_id.to_owned(),
                    });
                }
                outcome.reply = Some(self.ack_message());
                outcome
            }
            GossipType::Leave => {
                let mut outcome = GossipOutcome::default();
                if self
                    .state
                    .mark_dead(&message.sender_id, message.incarnation)
                    .is_some()
                {
                    outcome.events.push(GossipEvent::PeerDead {
                        client_id: message.sender_id.clone(),
                    });
                }
                outcome
            }
            GossipType::PingReq => self.handle_ping_req(message, now_ms),
            GossipType::PingReqAck | GossipType::PingReqNack => GossipOutcome::default(),
        }
    }

    /// 处理 PING_REQ：合并请求成员表并给出代探目标（无目标信息时即时回 NACK）。
    ///
    /// 形参 `message`：PING_REQ 消息；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    fn handle_ping_req(&mut self, message: &GossipMessage, now_ms: i64) -> GossipOutcome {
        let mut outcome = self.merge_members(message.members.as_ref(), now_ms);
        let Some(target_id) = message.target_id.as_deref() else {
            // 源：targetId 为 null 时代理无目标信息，回 targetId=null 的 NACK，
            // 避免请求方一直等待应答超时。
            let mut reply = GossipMessage::ping_req_nack(
                self.self_client_id(),
                "",
                self.state.self_incarnation(),
            );
            reply.target_id = None;
            outcome.reply = Some(reply);
            return outcome;
        };
        let probe = self.state.get(target_id).and_then(|member| {
            self.member_address(&member.peer_info)
                .map(|address| GossipProbe {
                    target_id: target_id.to_owned(),
                    address,
                })
        });
        if probe.is_none() {
            outcome.reply = Some(GossipMessage::ping_req_nack(
                self.self_client_id(),
                target_id,
                self.state.self_incarnation(),
            ));
        }
        outcome.probe = probe;
        outcome
    }

    /// 完成 PING_REQ：按代探结果生成 PING_REQ_ACK/NACK 回复并合并应答成员表。
    ///
    /// 形参 `target_id`：被探测目标 clientId；
    /// 形参 `probe_reply`：目标对代理 PING 的应答（`None` 表示不可达）；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    ///
    /// 返回值：`(回复消息, 合并应答成员表产生的结果)`。
    pub fn finish_ping_req(
        &mut self,
        target_id: &str,
        probe_reply: Option<&GossipMessage>,
        now_ms: i64,
    ) -> (GossipMessage, GossipOutcome) {
        // 目标对代理 PING 的应答必须是 ACK；不可达（None/超时）不合并成员表。
        let outcome = probe_reply
            .filter(|message| message.kind == GossipType::Ack)
            .map(|message| self.merge_members(message.members.as_ref(), now_ms))
            .unwrap_or_default();
        let reachable = probe_reply.is_some_and(|message| message.kind == GossipType::Ack);
        let reply = if reachable {
            GossipMessage::ping_req_ack(
                self.self_client_id(),
                target_id,
                self.state.self_incarnation(),
                self.state.members_snapshot(),
            )
        } else {
            GossipMessage::ping_req_nack(
                self.self_client_id(),
                target_id,
                self.state.self_incarnation(),
            )
        };
        (reply, outcome)
    }

    /// 处理协议 PING 的应答：仅 ACK 合并成员表。
    ///
    /// 形参 `reply`：PING 的应答消息；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    pub fn on_ping_reply(&mut self, reply: Option<&GossipMessage>, now_ms: i64) -> GossipOutcome {
        match reply {
            Some(message) if message.kind == GossipType::Ack => {
                self.merge_members(message.members.as_ref(), now_ms)
            }
            _ => GossipOutcome::default(),
        }
    }

    /// 处理间接探测应答：合并携带成员表并返回目标是否可达（PING_REQ_ACK）。
    ///
    /// 形参 `reply`：代理回复（`None` 表示代理不可达）；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    ///
    /// 返回值：`(目标是否可达, 合并结果)`。
    pub fn on_probe_reply(
        &mut self,
        reply: Option<&GossipMessage>,
        now_ms: i64,
    ) -> (bool, GossipOutcome) {
        let Some(message) = reply else {
            return (false, GossipOutcome::default());
        };
        let outcome = self.merge_members(message.members.as_ref(), now_ms);
        (message.kind == GossipType::PingReqAck, outcome)
    }

    /// 间接探测全部失败：标记目标 SUSPECT 并广播（UDP + TCP 随机子集）。
    ///
    /// 形参 `target_id`：被探测目标；
    /// 形参 `target_incarnation`：目标选中时的 incarnation；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    pub fn on_probes_failed(
        &mut self,
        target_id: &str,
        target_incarnation: i64,
        now_ms: i64,
    ) -> GossipOutcome {
        let suspect = self
            .state
            .mark_suspect(target_id, target_incarnation, now_ms);
        let mut outcome = GossipOutcome::default();
        if suspect.self_refuted {
            outcome.directives.extend(self.refutation_directives());
        }
        if suspect.changed {
            let message =
                GossipMessage::suspect(self.self_client_id(), target_id, target_incarnation);
            outcome
                .directives
                .push(GossipDirective::UdpBroadcast(message.clone()));
            outcome
                .directives
                .extend(self.push_state_over_tcp(&message));
        }
        outcome
    }

    /// SUSPECT 超时扫描：移除超时成员并广播 DEAD（UDP + TCP 随机子集）。
    ///
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    pub fn tick_suspects(&mut self, now_ms: i64) -> GossipOutcome {
        let evicted = self
            .state
            .evict_suspects(now_ms, self.config.suspect_timeout_ms);
        let mut outcome = GossipOutcome::default();
        for (client_id, _peer) in evicted {
            outcome.events.push(GossipEvent::PeerDead {
                client_id: client_id.clone(),
            });
            // 对齐源：定时扫描广播的 DEAD 使用发送者自身 incarnation 作为声明值。
            let message = GossipMessage::dead(
                self.self_client_id(),
                client_id,
                self.state.self_incarnation(),
            );
            outcome
                .directives
                .push(GossipDirective::UdpBroadcast(message.clone()));
            outcome
                .directives
                .extend(self.push_state_over_tcp(&message));
        }
        outcome
    }

    /// 合并远程成员表并转换为事件/指令。
    ///
    /// 形参 `members`：远程成员表（`None` 直接返回空结果）；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    fn merge_members(
        &mut self,
        members: Option<&BTreeMap<String, MemberState>>,
        now_ms: i64,
    ) -> GossipOutcome {
        let mut outcome = GossipOutcome::default();
        let Some(members) = members else {
            return outcome;
        };
        let merge = self.state.merge(members, now_ms);
        if merge.self_refuted {
            outcome.directives.extend(self.refutation_directives());
        }
        for (client_id, state) in merge.changes {
            match state.status {
                MemberStatus::Alive => {
                    // 源会把自身反驳的变更也上报为对端；Rust 过滤自身，避免注册表收录本机。
                    if client_id != self.self_client_id() {
                        outcome.events.push(GossipEvent::PeerAlive(state.peer_info));
                    }
                }
                MemberStatus::Dead => outcome.events.push(GossipEvent::PeerDead { client_id }),
                MemberStatus::Suspect => {}
            }
        }
        outcome
    }

    /// 处理 SUSPECT 声明：标记目标，自身被怀疑时广播 ALIVE 反驳。
    ///
    /// 形参 `message`：SUSPECT 消息；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    fn handle_suspect(&mut self, message: &GossipMessage, now_ms: i64) -> GossipOutcome {
        let mut outcome = GossipOutcome::default();
        if let Some(target_id) = message.target_id.as_deref() {
            let suspect = self
                .state
                .mark_suspect(target_id, message.incarnation, now_ms);
            if suspect.self_refuted {
                outcome.directives.extend(self.refutation_directives());
            }
        }
        outcome.reply = Some(self.ack_message());
        outcome
    }

    /// 构造自身 ALIVE 反驳的广播与 TCP 推送指令。
    fn refutation_directives(&mut self) -> Vec<GossipDirective> {
        let message = self.alive_self_message();
        let mut directives = vec![GossipDirective::UdpBroadcast(message.clone())];
        directives.extend(self.push_state_over_tcp(&message));
        directives
    }

    /// 生成向随机 ALIVE 成员子集推送状态消息的 TCP 指令（数量不超过 `indirect_probes`）。
    ///
    /// 形参 `message`：待推送的状态消息。
    fn push_state_over_tcp(&mut self, message: &GossipMessage) -> Vec<GossipDirective> {
        let mut candidates = self.state.alive_members_excluding(&[]);
        if candidates.is_empty() {
            return Vec::new();
        }
        candidates.shuffle(&mut self.rng);
        candidates.truncate(self.config.indirect_probes);
        candidates
            .into_iter()
            .filter_map(|(_, member)| {
                self.member_address(&member.peer_info)
                    .map(|address| GossipDirective::TcpSend {
                        address,
                        message: message.clone(),
                    })
            })
            .collect()
    }

    /// 将对端 IP 与统一 TCP 端口组合为套接字地址；非法 IP 返回 `None`。
    ///
    /// 形参 `peer`：对端信息（`ip` 字段）。
    fn member_address(&self, peer: &PeerInfo) -> Option<SocketAddr> {
        let ip: IpAddr = peer.ip.trim().parse().ok()?;
        Some(SocketAddr::new(ip, self.config.tcp_port))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use super::{GossipDirective, GossipEngine, GossipEngineConfig, GossipEvent};
    use crate::discovery::MemberState;
    use crate::discovery::MemberStatus;
    use crate::discovery::gossip::message::{GossipMessage, GossipType};
    use crate::discovery::model::PeerInfo;

    /// 引擎配置（固定种子与统一 TCP 端口）。
    fn config() -> GossipEngineConfig {
        GossipEngineConfig {
            tcp_port: 54322,
            indirect_probes: 3,
            suspect_timeout_ms: 5_000,
            rng_seed: 42,
        }
    }

    /// 构造对端。
    fn peer(client_id: &str, name: &str, ip: &str) -> PeerInfo {
        PeerInfo::new(client_id, name, ip, 8080, Vec::new(), 0, BTreeMap::new())
    }

    /// 创建已登记自身的引擎。
    fn engine() -> GossipEngine {
        GossipEngine::new(peer("self", "selfNode", "127.0.0.1"), config(), 1_000)
    }

    /// 构造单成员表（固定时间戳）。
    fn member_map(
        client_id: &str,
        incarnation: i64,
        status: MemberStatus,
        ip: &str,
    ) -> BTreeMap<String, MemberState> {
        BTreeMap::from([(
            client_id.to_owned(),
            MemberState::with_time(peer(client_id, "node", ip), incarnation, status, 1),
        )])
    }

    /// 引擎初始化后自身成员为 ALIVE、incarnation 0。
    #[test]
    fn should_init_self_alive() {
        let engine = engine();
        let members = engine.members();
        let self_state = members.get("self").expect("自身成员存在");
        assert_eq!(self_state.status, MemberStatus::Alive);
        assert_eq!(self_state.incarnation, 0);
        assert_eq!(engine.self_incarnation(), 0);
    }

    /// JOIN/PING 合并成员表并回 ACK（ACK 携带本地成员表）。
    #[test]
    fn should_merge_and_reply_ack_on_join_and_ping() {
        let mut engine = engine();
        let join = GossipMessage::ping(
            "c1",
            1,
            member_map("c1", 1, MemberStatus::Alive, "10.0.0.1"),
        );
        let outcome = engine.on_message(&join, 2_000);
        let reply = outcome.reply.as_ref().expect("应回 ACK");
        assert_eq!(reply.kind, GossipType::Ack);
        assert_eq!(reply.sender_id, "self");
        assert!(
            reply
                .members
                .as_ref()
                .is_some_and(|members| members.contains_key("c1"))
        );
        assert!(outcome.events.iter().any(|event| matches!(
            event,
            GossipEvent::PeerAlive(peer) if peer.client_id == "c1"
        )));
        assert!(engine.member("c1").is_some());
    }

    /// ACK 仅合并成员表，不回复。
    #[test]
    fn should_merge_without_reply_on_ack() {
        let mut engine = engine();
        let ack = GossipMessage::ack(
            "c1",
            1,
            member_map("c1", 1, MemberStatus::Alive, "10.0.0.1"),
        );
        let outcome = engine.on_message(&ack, 2_000);
        assert!(outcome.reply.is_none());
        assert!(!outcome.events.is_empty());
    }

    /// ALIVE 仅合并携带成员表（不依据 senderId 直接标记）。
    #[test]
    fn should_merge_only_carried_members_on_alive() {
        let mut engine = engine();
        let alive = GossipMessage::alive("c1", 1);
        let outcome = engine.on_message(&alive, 2_000);
        assert!(outcome.events.is_empty());
        assert!(engine.member("c1").is_none());
    }

    /// 自身被 SUSPECT：递增 incarnation 并广播 ALIVE 反驳（UDP + TCP 子集）。
    #[test]
    fn should_refute_and_broadcast_when_self_suspected() {
        let mut engine = engine();
        engine.on_message(
            &GossipMessage::ping(
                "c1",
                0,
                member_map("c1", 0, MemberStatus::Alive, "10.0.0.1"),
            ),
            1_500,
        );
        let outcome = engine.on_message(&GossipMessage::suspect("c1", "self", 5), 2_000);
        assert_eq!(engine.self_incarnation(), 6);
        assert!(
            outcome
                .directives
                .iter()
                .any(|directive| matches!(directive, GossipDirective::UdpBroadcast(message) if message.kind == GossipType::Alive))
        );
        assert!(
            outcome
                .directives
                .iter()
                .any(|directive| matches!(directive, GossipDirective::TcpSend { address, .. } if *address == SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 54322)))
        );
        assert!(outcome.events.is_empty(), "自身反驳不上报为对端事件");
    }

    /// 远端 SUSPECT 仅改变成员状态，不上报事件。
    #[test]
    fn should_mark_remote_suspect_without_event() {
        let mut engine = engine();
        engine.on_message(
            &GossipMessage::ping(
                "c1",
                0,
                member_map("c1", 0, MemberStatus::Alive, "10.0.0.1"),
            ),
            1_500,
        );
        let outcome = engine.on_message(&GossipMessage::suspect("s9", "c1", 0), 2_000);
        assert_eq!(
            engine.member("c1").map(|member| member.status),
            Some(MemberStatus::Suspect)
        );
        assert!(outcome.events.is_empty());
        assert_eq!(
            outcome.reply.as_ref().map(|reply| reply.kind),
            Some(GossipType::Ack)
        );
    }

    /// DEAD/LEAVE 移除成员并上报下线；DEAD 消息回复 ACK，LEAVE 不回复。
    #[test]
    fn should_emit_peer_dead_on_dead_and_leave() {
        let mut engine = engine();
        engine.on_message(
            &GossipMessage::ping(
                "c1",
                0,
                member_map("c1", 0, MemberStatus::Alive, "10.0.0.1"),
            ),
            1_500,
        );
        let outcome = engine.on_message(&GossipMessage::dead("s9", "c1", 0), 2_000);
        assert!(engine.member("c1").is_none());
        assert!(outcome.events.iter().any(|event| matches!(
            event,
            GossipEvent::PeerDead { client_id } if client_id == "c1"
        )));
        assert_eq!(
            outcome.reply.as_ref().map(|reply| reply.kind),
            Some(GossipType::Ack)
        );

        engine.on_message(
            &GossipMessage::ping(
                "c2",
                0,
                member_map("c2", 0, MemberStatus::Alive, "10.0.0.2"),
            ),
            2_500,
        );
        let outcome = engine.on_message(&GossipMessage::leave("c2", 0), 3_000);
        assert!(engine.member("c2").is_none());
        assert!(outcome.events.iter().any(|event| matches!(
            event,
            GossipEvent::PeerDead { client_id } if client_id == "c2"
        )));
        assert!(outcome.reply.is_none());
    }

    /// PING_REQ：有目标信息时给出代探计划；无目标信息时即时回 NACK。
    #[test]
    fn should_plan_probe_when_ping_req_target_known() {
        let mut engine = engine();
        engine.on_message(
            &GossipMessage::ping(
                "c1",
                0,
                member_map("c1", 0, MemberStatus::Alive, "10.0.0.1"),
            ),
            1_500,
        );
        let request = GossipMessage::ping_req("s9", "c1", 0, BTreeMap::new());
        let outcome = engine.on_message(&request, 2_000);
        assert!(outcome.reply.is_none());
        let probe = outcome.probe.as_ref().expect("应给出代探目标");
        assert_eq!(probe.target_id, "c1");
        assert_eq!(
            probe.address,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 54322)
        );

        let unknown = GossipMessage::ping_req("s9", "ghost", 0, BTreeMap::new());
        let outcome = engine.on_message(&unknown, 2_500);
        assert!(outcome.probe.is_none());
        assert_eq!(
            outcome.reply.as_ref().map(|reply| reply.kind),
            Some(GossipType::PingReqNack)
        );
    }

    /// PING_REQ 缺少 targetId：立即回 targetId=null 的 NACK，避免请求方等待超时。
    #[test]
    fn should_reply_nack_when_ping_req_without_target() {
        let mut engine = engine();
        let request = GossipMessage {
            kind: GossipType::PingReq,
            sender_id: "s9".to_owned(),
            incarnation: 0,
            members: None,
            target_id: None,
        };
        let outcome = engine.on_message(&request, 2_000);
        let reply = outcome.reply.expect("应回 NACK");
        assert_eq!(reply.kind, GossipType::PingReqNack);
        assert!(reply.target_id.is_none());
        assert!(outcome.probe.is_none());
    }

    /// 完成 PING_REQ：目标可达回 ACK（携带成员表），不可达回 NACK。
    #[test]
    fn should_finish_ping_req_with_ack_or_nack() {
        let mut engine = engine();
        let ack = GossipMessage::ack(
            "c1",
            0,
            member_map("c1", 0, MemberStatus::Alive, "10.0.0.1"),
        );
        let (reply, outcome) = engine.finish_ping_req("c1", Some(&ack), 2_000);
        assert_eq!(reply.kind, GossipType::PingReqAck);
        assert!(
            reply
                .members
                .as_ref()
                .is_some_and(|members| members.contains_key("c1"))
        );
        assert!(outcome.events.iter().any(|event| matches!(
            event,
            GossipEvent::PeerAlive(peer) if peer.client_id == "c1"
        )));

        let (reply, _) = engine.finish_ping_req("ghost", None, 3_000);
        assert_eq!(reply.kind, GossipType::PingReqNack);
    }

    /// 协议轮次无候选返回 None；有候选时 PING 携带完整成员表且代理排除目标。
    #[test]
    fn should_build_ping_attempt_with_proxies() {
        let mut engine = engine();
        assert!(engine.protocol_round().is_none());
        engine.on_message(
            &GossipMessage::ping(
                "c1",
                0,
                member_map("c1", 0, MemberStatus::Alive, "10.0.0.1"),
            ),
            1_500,
        );
        engine.on_message(
            &GossipMessage::ping(
                "c2",
                0,
                member_map("c2", 0, MemberStatus::Alive, "10.0.0.2"),
            ),
            1_500,
        );
        let attempt = engine.protocol_round().expect("应有 PING 目标");
        assert!(attempt.target_id == "c1" || attempt.target_id == "c2");
        assert_eq!(attempt.message.kind, GossipType::Ping);
        assert!(
            attempt
                .message
                .members
                .as_ref()
                .is_some_and(|members| members.len() == 3)
        );
        for proxy in &attempt.proxies {
            assert_ne!(proxy.target_id, attempt.target_id);
            assert_ne!(proxy.target_id, "self");
        }
    }

    /// 间接探测失败标记 SUSPECT 并广播 SUSPECT（UDP + TCP 子集）。
    #[test]
    fn should_mark_suspect_and_broadcast_when_probes_failed() {
        let mut engine = engine();
        engine.on_message(
            &GossipMessage::ping(
                "c1",
                0,
                member_map("c1", 0, MemberStatus::Alive, "10.0.0.1"),
            ),
            1_500,
        );
        engine.on_message(
            &GossipMessage::ping(
                "c2",
                0,
                member_map("c2", 0, MemberStatus::Alive, "10.0.0.2"),
            ),
            1_500,
        );
        let outcome = engine.on_probes_failed("c1", 0, 2_000);
        assert_eq!(
            engine.member("c1").map(|member| member.status),
            Some(MemberStatus::Suspect)
        );
        assert!(outcome.events.is_empty(), "SUSPECT 不上报");
        assert!(
            outcome
                .directives
                .iter()
                .any(|directive| matches!(directive, GossipDirective::UdpBroadcast(message) if message.kind == GossipType::Suspect && message.target_id.as_deref() == Some("c1")))
        );
        assert!(
            outcome
                .directives
                .iter()
                .any(|directive| matches!(directive, GossipDirective::TcpSend { address, .. } if address.ip() == IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))))
        );
    }

    /// SUSPECT 超时扫描：未超时不处理，超时后上报 DEAD 并广播。
    #[test]
    fn should_evict_suspect_and_broadcast_dead_after_timeout() {
        let mut engine = engine();
        engine.on_message(
            &GossipMessage::ping(
                "c1",
                0,
                member_map("c1", 0, MemberStatus::Alive, "10.0.0.1"),
            ),
            1_500,
        );
        engine.on_message(&GossipMessage::suspect("s9", "c1", 0), 2_000);
        let outcome = engine.tick_suspects(6_000);
        assert!(outcome.events.is_empty(), "等于阈值不清理");
        assert!(engine.member("c1").is_some());

        let outcome = engine.tick_suspects(7_001);
        assert!(outcome.events.iter().any(|event| matches!(
            event,
            GossipEvent::PeerDead { client_id } if client_id == "c1"
        )));
        assert!(engine.member("c1").is_none());
        assert!(
            outcome
                .directives
                .iter()
                .any(|directive| matches!(directive, GossipDirective::UdpBroadcast(message) if message.kind == GossipType::Dead && message.target_id.as_deref() == Some("c1")))
        );
    }

    /// JOIN 携带成员表（修正种子加入），LEAVE/ALIVE 消息字段对齐源。
    #[test]
    fn should_build_join_leave_and_alive_messages() {
        let engine = engine();
        let join = engine.join_message();
        assert_eq!(join.kind, GossipType::Join);
        assert!(
            join.members
                .as_ref()
                .is_some_and(|members| members.contains_key("self"))
        );
        let leave = engine.leave_message();
        assert_eq!(leave.kind, GossipType::Leave);
        assert_eq!(leave.sender_id, "self");
        let alive = engine.alive_self_message();
        assert_eq!(alive.kind, GossipType::Alive);
        assert_eq!(alive.members.as_ref().map(BTreeMap::len), Some(1));
    }

    /// 间接探测代理数量不超过 indirect_probes，且按配置截断。
    #[test]
    fn should_cap_proxies_by_indirect_probes() {
        let mut config = config();
        config.indirect_probes = 1;
        let mut engine = GossipEngine::new(peer("self", "self", "127.0.0.1"), config, 1_000);
        for index in 1..=3 {
            let client_id = format!("c{index}");
            engine.on_message(
                &GossipMessage::ping(
                    &client_id,
                    0,
                    member_map(&client_id, 0, MemberStatus::Alive, "10.0.0.1"),
                ),
                1_500,
            );
        }
        let attempt = engine.protocol_round().expect("应有目标");
        assert!(attempt.proxies.len() <= 1);
    }

    /// 固定种子下随机选择可重复（确定性测试基础）。
    #[test]
    fn should_be_deterministic_with_same_seed() {
        fn first_target(seed: u64) -> String {
            let mut config = config();
            config.rng_seed = seed;
            let mut engine = GossipEngine::new(peer("self", "self", "127.0.0.1"), config, 1_000);
            for index in 1..=3 {
                let client_id = format!("c{index}");
                engine.on_message(
                    &GossipMessage::ping(
                        &client_id,
                        0,
                        member_map(&client_id, 0, MemberStatus::Alive, "10.0.0.1"),
                    ),
                    1_500,
                );
            }
            engine.protocol_round().expect("应有目标").target_id
        }
        assert_eq!(first_target(7), first_target(7));
    }
}
