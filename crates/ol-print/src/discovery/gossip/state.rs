//! Gossip/SWIM 成员状态机（纯逻辑，可与网络分离）。
//!
//! 每个成员有三种状态：ALIVE / SUSPECT / DEAD；`incarnation` 单调递增用于冲突解决：
//! incarnation 更大者胜出；相同时 ALIVE > SUSPECT > DEAD。被 SUSPECT 的节点通过递增
//! 自身 incarnation 并保持 ALIVE 进行反驳。状态机对齐源 `GossipState` 的全部规则：
//! * `merge`：跳过对自身的 DEAD 声明；本地不存在的 DEAD 不收录；远程状态胜出时以本地
//!   当前时间重置 `statusChangeTime`；自身被 SUSPECT 时递增 incarnation 反驳并保持 ALIVE；
//! * `markSuspect`：自身被怀疑时反驳（不算状态变更）；否则仅当本地 ALIVE 且
//!   incarnation 不大于声明值时转 SUSPECT；
//! * `markDead`：仅当 incarnation 不大于声明值时移除并返回 PeerInfo；已是 DEAD 不处理；
//! * `evictSuspects`：SUSPECT 状态超过超时阈值后移除（严格大于）。
//!
//! 源类使用 `ConcurrentHashMap` + `compute`；Rust 由 `GossipEngine` 以互斥锁串行化访问，
//! 状态机本身不做内部同步，便于确定性测试。

use std::collections::BTreeMap;

use rand::{Rng, RngExt};
use serde::{Deserialize, Serialize};

use crate::discovery::model::{PeerInfo, null_to_default};

/// 成员状态（JSON 名称对齐源枚举常量）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MemberStatus {
    /// 存活。
    Alive,
    /// 怀疑（等待反驳或超时）。
    Suspect,
    /// 死亡（从集群移除）。
    Dead,
}

/// 单个成员的状态信息。
///
/// 字段顺序即源 Jackson 序列化顺序（`peerInfo/incarnation/status/statusChangeTime`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberState {
    /// 客户端信息。
    #[serde(default, deserialize_with = "null_to_default")]
    pub peer_info: PeerInfo,
    /// incarnation（单调递增，用于冲突解决）。
    #[serde(default, deserialize_with = "null_to_default")]
    pub incarnation: i64,
    /// 当前状态。
    pub status: MemberStatus,
    /// 进入当前状态的时间（epoch 毫秒）。
    #[serde(default, deserialize_with = "null_to_default")]
    pub status_change_time: i64,
}

impl MemberState {
    /// 以当前时间创建成员状态（对齐源全参构造）。
    ///
    /// 形参 `peer_info`：客户端信息；
    /// 形参 `incarnation`：incarnation；
    /// 形参 `status`：初始状态；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    pub fn new(peer_info: PeerInfo, incarnation: i64, status: MemberStatus, now_ms: i64) -> Self {
        Self {
            peer_info,
            incarnation,
            status,
            status_change_time: now_ms,
        }
    }

    /// 以指定状态变更时间创建成员状态（测试固定时间戳）。
    ///
    /// 形参 `peer_info`：客户端信息；
    /// 形参 `incarnation`：incarnation；
    /// 形参 `status`：初始状态；
    /// 形参 `status_change_time`：进入状态的时间（epoch 毫秒）。
    pub fn with_time(
        peer_info: PeerInfo,
        incarnation: i64,
        status: MemberStatus,
        status_change_time: i64,
    ) -> Self {
        Self {
            peer_info,
            incarnation,
            status,
            status_change_time,
        }
    }
}

/// 成员合并结果：发生变更的成员与「自身是否被 SUSPECT 并反驳」。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeOutcome {
    /// 发生状态变更的成员（clientId → 变更后的状态）。
    pub changes: BTreeMap<String, MemberState>,
    /// 自身被远程 SUSPECT 并递增 incarnation 反驳。
    pub self_refuted: bool,
}

/// 标记 SUSPECT 的结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SuspectOutcome {
    /// 目标成员是否真的从 ALIVE 转为 SUSPECT（源返回值，自身反驳时为 false）。
    pub changed: bool,
    /// 自身被怀疑并递增 incarnation 反驳。
    pub self_refuted: bool,
}

/// Gossip 成员状态机。
pub struct GossipState {
    /// 自身 clientId。
    self_id: String,
    /// 自身 incarnation（被 SUSPECT 时递增以反驳）。
    self_incarnation: i64,
    /// 成员映射：clientId → MemberState。
    members: BTreeMap<String, MemberState>,
}

impl GossipState {
    /// 创建状态机（成员表为空，需调用 [`Self::init_self`] 登记自身）。
    ///
    /// 形参 `self_id`：自身 clientId。
    pub fn new(self_id: impl Into<String>) -> Self {
        Self {
            self_id: self_id.into(),
            self_incarnation: 0,
            members: BTreeMap::new(),
        }
    }

    /// 将自身以 ALIVE 状态加入成员表。
    ///
    /// 形参 `peer_info`：自身对端信息；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    pub fn init_self(&mut self, peer_info: PeerInfo, now_ms: i64) {
        self.members.insert(
            self.self_id.clone(),
            MemberState::new(
                peer_info,
                self.self_incarnation,
                MemberStatus::Alive,
                now_ms,
            ),
        );
    }

    /// 合并远程成员信息并解决 incarnation 冲突。
    ///
    /// 形参 `remote_members`：远程成员表；
    /// 形参 `now_ms`：当前时间（epoch 毫秒，用于重置状态变更时间）。
    pub fn merge(
        &mut self,
        remote_members: &BTreeMap<String, MemberState>,
        now_ms: i64,
    ) -> MergeOutcome {
        let mut outcome = MergeOutcome::default();
        for (client_id, remote) in remote_members {
            // 跳过对自身的 DEAD 声明（自身不会被自己声明为 DEAD）。
            if client_id == &self.self_id && remote.status == MemberStatus::Dead {
                continue;
            }
            match self.members.get(client_id) {
                None => {
                    // 本地无此成员：DEAD 不收录，其余直接加入（重置状态变更时间）。
                    if remote.status == MemberStatus::Dead {
                        continue;
                    }
                    let mut adopted = remote.clone();
                    adopted.status_change_time = now_ms;
                    self.members.insert(client_id.clone(), adopted.clone());
                    outcome.changes.insert(client_id.clone(), adopted);
                }
                Some(local) => {
                    if remote_wins(local, remote) {
                        if client_id == &self.self_id && remote.status == MemberStatus::Suspect {
                            // 自身被 SUSPECT：递增 incarnation 反驳，保持 ALIVE。
                            let new_incarnation = self
                                .self_incarnation
                                .max(remote.incarnation)
                                .saturating_add(1);
                            self.self_incarnation = new_incarnation;
                            if let Some(current) = self.members.get_mut(client_id) {
                                current.incarnation = new_incarnation;
                                current.status = MemberStatus::Alive;
                                current.status_change_time = now_ms;
                                outcome.changes.insert(client_id.clone(), current.clone());
                            }
                            outcome.self_refuted = true;
                        } else {
                            // 普通远程胜出：采用远程状态，重置时间为本地当前时间。
                            let mut adopted = remote.clone();
                            adopted.status_change_time = now_ms;
                            self.members.insert(client_id.clone(), adopted.clone());
                            outcome.changes.insert(client_id.clone(), adopted);
                        }
                    }
                    // 本地优先级更高或相等：保留本地状态。
                }
            }
        }
        outcome
    }

    /// 标记指定成员为 SUSPECT。
    ///
    /// 形参 `client_id`：目标 clientId；
    /// 形参 `incarnation`：声明中的 incarnation；
    /// 形参 `now_ms`：当前时间（epoch 毫秒）。
    pub fn mark_suspect(
        &mut self,
        client_id: &str,
        incarnation: i64,
        now_ms: i64,
    ) -> SuspectOutcome {
        if client_id == self.self_id {
            // 自身被 SUSPECT：递增 incarnation 反驳并保持 ALIVE，不算状态变更。
            if self.members.contains_key(client_id) {
                let new_incarnation = self.self_incarnation.max(incarnation).saturating_add(1);
                self.self_incarnation = new_incarnation;
                if let Some(current) = self.members.get_mut(client_id) {
                    current.incarnation = new_incarnation;
                    current.status = MemberStatus::Alive;
                    current.status_change_time = now_ms;
                }
                return SuspectOutcome {
                    changed: false,
                    self_refuted: true,
                };
            }
            return SuspectOutcome::default();
        }
        let Some(local) = self.members.get_mut(client_id) else {
            return SuspectOutcome::default();
        };
        if local.status == MemberStatus::Alive && local.incarnation <= incarnation {
            local.status = MemberStatus::Suspect;
            local.status_change_time = now_ms;
            return SuspectOutcome {
                changed: true,
                self_refuted: false,
            };
        }
        SuspectOutcome::default()
    }

    /// 标记指定成员为 DEAD（从成员表移除）。
    ///
    /// 形参 `client_id`：目标 clientId；
    /// 形参 `incarnation`：声明中的 incarnation（本地 incarnation 更大时不移除）。
    ///
    /// 返回值：被移除成员的 PeerInfo；成员不存在、已是 DEAD 或 incarnation 更大时
    /// 返回 `None`。
    pub fn mark_dead(&mut self, client_id: &str, incarnation: i64) -> Option<PeerInfo> {
        let local = self.members.get(client_id)?;
        if local.status == MemberStatus::Dead || local.incarnation > incarnation {
            return None;
        }
        self.members.remove(client_id).map(|state| state.peer_info)
    }

    /// 扫描 SUSPECT 超时的成员并移除。
    ///
    /// 形参 `now_ms`：当前时间（epoch 毫秒）；
    /// 形参 `suspect_timeout_ms`：怀疑超时阈值（严格大于才移除）。
    ///
    /// 返回值：被移除的 `(clientId, PeerInfo)` 列表（按 clientId 排序）。
    pub fn evict_suspects(
        &mut self,
        now_ms: i64,
        suspect_timeout_ms: i64,
    ) -> Vec<(String, PeerInfo)> {
        let expired: Vec<String> = self
            .members
            .iter()
            .filter(|(_, state)| {
                state.status == MemberStatus::Suspect
                    && now_ms.saturating_sub(state.status_change_time) > suspect_timeout_ms
            })
            .map(|(client_id, _)| client_id.clone())
            .collect();
        let mut evicted = Vec::with_capacity(expired.len());
        for client_id in expired {
            if let Some(state) = self.members.remove(&client_id) {
                evicted.push((client_id, state.peer_info));
            }
        }
        evicted
    }

    /// 成员表只读快照。
    pub fn members(&self) -> &BTreeMap<String, MemberState> {
        &self.members
    }

    /// 成员表克隆快照（用于消息携带）。
    pub fn members_snapshot(&self) -> BTreeMap<String, MemberState> {
        self.members.clone()
    }

    /// 按 clientId 查询成员状态。
    ///
    /// 形参 `client_id`：客户端唯一标识。
    pub fn get(&self, client_id: &str) -> Option<&MemberState> {
        self.members.get(client_id)
    }

    /// 自身 incarnation。
    pub fn self_incarnation(&self) -> i64 {
        self.self_incarnation
    }

    /// 自身 clientId。
    pub fn self_id(&self) -> &str {
        &self.self_id
    }

    /// 随机选择一个非自身、ALIVE 状态的成员用于协议 ping。
    ///
    /// 形参 `rng`：随机数源（测试注入固定种子）。
    ///
    /// 返回值：`(clientId, 成员状态)`；无可用成员时返回 `None`。
    pub fn random_alive_member(&self, rng: &mut impl Rng) -> Option<(String, MemberState)> {
        let candidates: Vec<(&String, &MemberState)> = self
            .members
            .iter()
            .filter(|(client_id, state)| {
                client_id.as_str() != self.self_id && state.status == MemberStatus::Alive
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let index = rng.random_range(0..candidates.len());
        let (client_id, state) = candidates[index];
        Some((client_id.clone(), state.clone()))
    }

    /// 除指定成员外的全部 ALIVE 成员（用于间接探测代理与 TCP 状态推送候选）。
    ///
    /// 形参 `excluded`：需排除的 clientId 列表（如自身与探测目标）。
    pub fn alive_members_excluding(&self, excluded: &[&str]) -> Vec<(String, MemberState)> {
        self.members
            .iter()
            .filter(|(client_id, state)| {
                client_id.as_str() != self.self_id
                    && state.status == MemberStatus::Alive
                    && !excluded.contains(&client_id.as_str())
            })
            .map(|(client_id, state)| (client_id.clone(), state.clone()))
            .collect()
    }
}

/// 判断远程状态是否优先于本地状态（incarnation 更大，或相同且状态更优）。
///
/// 形参 `local`：本地成员状态；
/// 形参 `remote`：远程成员状态。
fn remote_wins(local: &MemberState, remote: &MemberState) -> bool {
    if remote.incarnation != local.incarnation {
        return remote.incarnation > local.incarnation;
    }
    // 枚举顺序 ALIVE(0) < SUSPECT(1) < DEAD(2)，序号更小优先级更高。
    remote.status < local.status
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rand::SeedableRng;
    use rand::rngs::StdRng;

    use super::{GossipState, MemberState, MemberStatus};
    use crate::discovery::model::PeerInfo;

    /// 构造测试对端。
    fn peer(client_id: &str, name: &str) -> PeerInfo {
        PeerInfo::new(
            client_id,
            name,
            "127.0.0.1",
            8080,
            Vec::new(),
            0,
            BTreeMap::new(),
        )
    }

    /// 构造自初始化的状态机。
    fn state() -> GossipState {
        let mut state = GossipState::new("self");
        state.init_self(peer("self", "selfNode"), 1_000);
        state
    }

    /// 构造单成员远程表。
    fn remote(
        client_id: &str,
        incarnation: i64,
        status: MemberStatus,
    ) -> BTreeMap<String, MemberState> {
        BTreeMap::from([(
            client_id.to_owned(),
            MemberState::with_time(peer(client_id, "node"), incarnation, status, 1),
        )])
    }

    /// 合并新成员：收录并重置状态变更时间为本地当前时间。
    #[test]
    fn should_add_new_alive_member_on_merge() {
        let mut state = state();
        let outcome = state.merge(&remote("client1", 0, MemberStatus::Alive), 2_000);
        assert!(!outcome.self_refuted);
        let change = outcome.changes.get("client1").expect("应有变更");
        assert_eq!(change.status, MemberStatus::Alive);
        assert_eq!(change.status_change_time, 2_000);
        assert_eq!(
            state
                .get("client1")
                .map(|member| member.peer_info.client_id.as_str()),
            Some("client1")
        );
    }

    /// 相同状态合并不产生变更。
    #[test]
    fn should_not_change_when_merge_equal_state() {
        let mut state = state();
        state.merge(&remote("client1", 0, MemberStatus::Alive), 1_000);
        let outcome = state.merge(&remote("client1", 0, MemberStatus::Alive), 2_000);
        assert!(outcome.changes.is_empty());
        assert_eq!(
            state.get("client1").map(|member| member.status_change_time),
            Some(1_000)
        );
    }

    /// incarnation 更大的远程状态胜出。
    #[test]
    fn should_prefer_higher_incarnation_on_merge() {
        let mut state = state();
        state.merge(&remote("client1", 2, MemberStatus::Alive), 1_000);
        let outcome = state.merge(&remote("client1", 3, MemberStatus::Suspect), 2_000);
        let change = outcome.changes.get("client1").expect("应有变更");
        assert_eq!(change.status, MemberStatus::Suspect);
        assert_eq!(change.incarnation, 3);
        // incarnation 更小的远程声明不覆盖本地。
        let outcome = state.merge(&remote("client1", 1, MemberStatus::Dead), 3_000);
        assert!(outcome.changes.is_empty());
        assert_eq!(
            state.get("client1").map(|member| member.status),
            Some(MemberStatus::Suspect)
        );
    }

    /// incarnation 相同时 ALIVE > SUSPECT > DEAD。
    #[test]
    fn should_prefer_alive_over_suspect_over_dead_when_equal_incarnation() {
        let mut alive = state();
        alive.merge(&remote("c", 1, MemberStatus::Alive), 1_000);
        let outcome = alive.merge(&remote("c", 1, MemberStatus::Suspect), 2_000);
        assert!(outcome.changes.is_empty());
        assert_eq!(
            alive.get("c").map(|member| member.status),
            Some(MemberStatus::Alive)
        );

        let mut suspect = state();
        suspect.merge(&remote("c", 1, MemberStatus::Suspect), 1_000);
        let outcome = suspect.merge(&remote("c", 1, MemberStatus::Alive), 2_000);
        assert_eq!(
            outcome.changes.get("c").map(|member| member.status),
            Some(MemberStatus::Alive)
        );

        let mut dead = state();
        dead.merge(&remote("c", 1, MemberStatus::Alive), 1_000);
        let outcome = dead.merge(&remote("c", 2, MemberStatus::Dead), 2_000);
        assert_eq!(
            outcome.changes.get("c").map(|member| member.status),
            Some(MemberStatus::Dead)
        );
        assert_eq!(
            dead.get("c").map(|member| member.status),
            Some(MemberStatus::Dead)
        );
    }

    /// 本地不存在的 DEAD 不收录；对自身的 DEAD 声明跳过。
    #[test]
    fn should_skip_dead_for_absent_and_self() {
        let mut state = state();
        let outcome = state.merge(&remote("ghost", 9, MemberStatus::Dead), 1_000);
        assert!(outcome.changes.is_empty());
        assert!(state.get("ghost").is_none());

        let outcome = state.merge(&remote("self", 99, MemberStatus::Dead), 1_000);
        assert!(outcome.changes.is_empty());
        assert_eq!(
            state.get("self").map(|member| member.status),
            Some(MemberStatus::Alive)
        );
    }

    /// 自身被 SUSPECT：递增 incarnation 反驳并保持 ALIVE，变更表包含自身。
    #[test]
    fn should_refute_when_self_suspected_on_merge() {
        let mut state = state();
        let outcome = state.merge(&remote("self", 5, MemberStatus::Suspect), 2_000);
        assert!(outcome.self_refuted);
        let self_state = state.get("self").expect("自身成员存在");
        assert_eq!(self_state.status, MemberStatus::Alive);
        assert_eq!(self_state.incarnation, 6);
        assert_eq!(state.self_incarnation(), 6);
        assert_eq!(
            outcome.changes.get("self").map(|member| member.incarnation),
            Some(6)
        );
    }

    /// 自身 SUSPECT 声明 incarnation 更低时不反驳。
    #[test]
    fn should_not_refute_when_remote_suspect_incarnation_lower() {
        let mut state = state();
        state.merge(&remote("self", 5, MemberStatus::Suspect), 1_000);
        assert_eq!(state.self_incarnation(), 6);
        let outcome = state.merge(&remote("self", 3, MemberStatus::Suspect), 2_000);
        assert!(!outcome.self_refuted);
        assert_eq!(state.self_incarnation(), 6);
    }

    /// mark_suspect 对自身反驳但改变标志为 false。
    #[test]
    fn should_refute_without_changed_when_mark_self_suspect() {
        let mut state = state();
        let outcome = state.mark_suspect("self", 2, 2_000);
        assert!(!outcome.changed);
        assert!(outcome.self_refuted);
        assert_eq!(state.self_incarnation(), 3);
        assert_eq!(
            state.get("self").map(|member| member.status),
            Some(MemberStatus::Alive)
        );
    }

    /// mark_suspect 非自身：仅 ALIVE 且 incarnation 不大于声明值时转 SUSPECT。
    #[test]
    fn should_mark_remote_suspect_only_when_eligible() {
        let mut state = state();
        state.merge(&remote("c1", 2, MemberStatus::Alive), 1_000);
        let outcome = state.mark_suspect("c1", 1, 2_000);
        assert!(!outcome.changed, "incarnation 更大时不改状态");
        assert_eq!(
            state.get("c1").map(|member| member.status),
            Some(MemberStatus::Alive)
        );

        let outcome = state.mark_suspect("c1", 2, 2_000);
        assert!(outcome.changed);
        assert_eq!(
            state.get("c1").map(|member| member.status),
            Some(MemberStatus::Suspect)
        );
        assert_eq!(
            state.get("c1").map(|member| member.status_change_time),
            Some(2_000)
        );

        let outcome = state.mark_suspect("c1", 2, 3_000);
        assert!(!outcome.changed, "已是 SUSPECT 不再变更");
        assert_eq!(
            state.get("c1").map(|member| member.status_change_time),
            Some(2_000)
        );

        let outcome = state.mark_suspect("missing", 0, 3_000);
        assert!(!outcome.changed && !outcome.self_refuted);
    }

    /// mark_dead 在 incarnation 不大于声明值时移除并返回 PeerInfo。
    #[test]
    fn should_mark_dead_when_incarnation_allows() {
        let mut state = state();
        state.merge(&remote("c1", 5, MemberStatus::Alive), 1_000);
        assert!(state.mark_dead("c1", 3).is_none(), "incarnation 更大不移除");
        assert!(state.get("c1").is_some());

        let removed = state.mark_dead("c1", 5).expect("应移除成员");
        assert_eq!(removed.client_id, "c1");
        assert!(state.get("c1").is_none());
        assert!(
            state.mark_dead("c1", 5).is_none(),
            "已移除再次标记返回 None"
        );
        assert!(state.mark_dead("missing", 0).is_none());
    }

    /// 已是 DEAD 状态的成员 mark_dead 不处理。
    #[test]
    fn should_ignore_mark_dead_when_already_dead() {
        let mut state = state();
        state.merge(&remote("c1", 1, MemberStatus::Alive), 1_000);
        state.merge(&remote("c1", 2, MemberStatus::Dead), 2_000);
        assert_eq!(
            state.get("c1").map(|member| member.status),
            Some(MemberStatus::Dead)
        );
        assert!(state.mark_dead("c1", 9).is_none());
        assert_eq!(
            state.get("c1").map(|member| member.status),
            Some(MemberStatus::Dead)
        );
    }

    /// evict_suspects 仅清理超时的 SUSPECT（严格大于）。
    #[test]
    fn should_evict_suspects_after_timeout_only() {
        let mut state = state();
        state.merge(&remote("c1", 1, MemberStatus::Alive), 1_000);
        state.merge(&remote("c2", 1, MemberStatus::Alive), 1_000);
        state.mark_suspect("c1", 1, 1_000);
        assert!(
            state.evict_suspects(6_000, 5_000).is_empty(),
            "等于阈值不清理"
        );
        let evicted = state.evict_suspects(6_001, 5_000);
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].0, "c1");
        assert_eq!(evicted[0].1.client_id, "c1");
        assert!(state.get("c1").is_none());
        assert!(state.get("c2").is_some(), "ALIVE 成员不清理");
    }

    /// 随机选择只返回非自身 ALIVE 成员。
    #[test]
    fn should_pick_only_alive_remote_members() {
        let mut state = state();
        let mut rng = StdRng::seed_from_u64(7);
        assert!(state.random_alive_member(&mut rng).is_none());
        state.merge(&remote("c1", 1, MemberStatus::Alive), 1_000);
        state.merge(&remote("c2", 1, MemberStatus::Suspect), 1_000);
        let picked = state.random_alive_member(&mut rng).expect("应选择 c1");
        assert_eq!(picked.0, "c1");
        assert_eq!(state.alive_members_excluding(&[]).len(), 1);
        assert!(state.alive_members_excluding(&["c1"]).is_empty());
    }

    /// init_self 应登记自身 ALIVE 且 incarnation 为 0。
    #[test]
    fn should_register_self_alive_on_init() {
        let state = state();
        let self_state = state.get("self").expect("自身成员");
        assert_eq!(self_state.status, MemberStatus::Alive);
        assert_eq!(self_state.incarnation, 0);
        assert_eq!(self_state.status_change_time, 1_000);
        assert_eq!(state.self_id(), "self");
    }
}
