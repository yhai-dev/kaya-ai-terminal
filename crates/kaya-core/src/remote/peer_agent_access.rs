//! 统一远端 Agent 桥接契约、目标自动路由、A 端投影注册表、B 端内存逐实例授权台账与 WaitingTickets。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex as FastMutex;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::time::Instant;

use super::peer_access::{is_peer_control_allowed, PeerAccessConfig};
use super::peer_protocol::{
    is_valid_peer_generation, is_valid_peer_id, PeerAccessMode, PeerAgentEventKind,
    PeerAgentEventV2, PeerErrorCode, PeerMenuOption, PeerNativeObservation, PeerReadResult,
    PeerStateProjection, PeerWriteResult, PEER_REPORT_MAX_BYTES,
};
use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
use crate::agents::state_registry::AgentRunState;
use crate::history::io::is_valid_tab_id;
use crate::pty::interaction_watch::{AgentUiStatus, MenuOption};

pub const PROJECTION_LIMIT: usize = 1024;
const PEER_SUMMARY_TTL: Duration = Duration::from_secs(30);
pub const WAITING_TICKET_LIMIT: usize = 256;
pub const PENDING_REQUEST_LIMIT: usize = 64;
pub const MAX_GRANTS_PER_DEVICE: usize = 16;
pub const MAX_PENDING_GRANTS_GLOBAL: usize = 256;
pub const PENDING_GRANT_TTL: Duration = Duration::from_secs(300);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
pub const INVALID_TICKET: &str = "peer_agent_waiting_ticket_invalid";

mod agent_run_state_serde {
    use super::*;

    pub fn serialize<S: Serializer>(state: &AgentRunState, s: S) -> Result<S::Ok, S::Error> {
        state.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<AgentRunState, D::Error> {
        let raw = String::deserialize(d)?;
        match raw.as_str() {
            "busy" => Ok(AgentRunState::Busy),
            "idle" => Ok(AgentRunState::Idle),
            "waiting" => Ok(AgentRunState::Waiting),
            "running" => Ok(AgentRunState::Running),
            "exited" => Ok(AgentRunState::Exited),
            other => Err(serde::de::Error::custom(format!(
                "unknown AgentRunState: {other}"
            ))),
        }
    }
}

// ─── 冻结跨 Crate 契约 B ───────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RemoteAgentEntry {
    pub device_id: String,
    pub device_name: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    #[serde(with = "agent_run_state_serde")]
    pub state: AgentRunState,
    pub access_mode: PeerAccessMode,
    pub excerpt: String,
    pub cwd: Option<String>,
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    pub instance_number: Option<u64>,
    pub options: Vec<PeerMenuOption>,
    pub waiting_token: Option<String>,
    pub status: Option<AgentUiStatus>,
    pub native_observation: Option<PeerNativeObservation>,
    pub state_projection: Option<PeerStateProjection>,
    pub updated_at_ms: i64,
}

impl Eq for RemoteAgentEntry {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetResolution {
    Local { pane_id: String },
    Remote(Box<RemoteAgentEntry>),
    Ambiguous { candidates: Vec<(String, String)> }, // (device_id, device_name)
    DeviceOffline { device_id: String },
    StaleInstance,
    NotFound,
}

#[derive(Debug, Clone)]
pub struct RemoteWriteInput {
    pub text: Option<String>,
    pub key: Option<String>,
    pub submit: bool,
    pub queue_on_grant: bool,
    pub origin: RemoteGrantOrigin,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteGrantOrigin {
    Desktop {
        conversation_id: String,
    },
    Feishu {
        conversation_id: String,
        chat_id: String,
    },
    TodoDock {
        todo_id: String,
    },
    DirectSlash {
        conversation_id: Option<String>,
    },
    UnsupportedChannel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedGrantOriginSnapshot {
    pub grant_id: String,
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub origin: RemoteGrantOrigin,
}

#[derive(Debug, Clone)]
pub enum RemoteWriteOutcome {
    Ok {
        duplicate_warning: Option<String>,
    },
    NeedGrant {
        grant_id: String,
        device_id: String,
        device_name: String,
        pane_id: String,
        agent_id: String,
        generation: String,
        preview: String,
    },
    Denied {
        code: PeerErrorCode,
    },
}

#[derive(Debug, Clone)]
pub struct RemoteReadOutput {
    pub text: String,
    pub truncated: bool,
}

#[async_trait]
pub trait RemoteAgentBridge: Send + Sync {
    fn self_device_id(&self) -> Option<String>;
    fn list_agents(&self, device_id: Option<&str>) -> Vec<RemoteAgentEntry>;
    fn resolve_remote(&self, pane_id: &str, device_id: Option<&str>) -> TargetResolution;
    async fn read_screen(
        &self,
        target: &RemoteAgentEntry,
        tail_kb: Option<u64>,
        strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode>;
    async fn read_report(
        &self,
        target: &RemoteAgentEntry,
        tail_kb: Option<u64>,
        strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode>;
    async fn write_input(
        &self,
        target: &RemoteAgentEntry,
        input: RemoteWriteInput,
    ) -> Result<RemoteWriteOutcome, PeerErrorCode>;
    async fn answer_menu(
        &self,
        target: &RemoteAgentEntry,
        key: String,
        waiting_token: String,
    ) -> Result<(), PeerErrorCode>;
    async fn send_grant_decision(
        &self,
        device_id: &str,
        grant_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        approved: bool,
    ) -> Result<(), String>;
    /// #18 付费门前置异步检查（仅在 `approved == true` 时校验付费资格；默认放行以兼容测试桩）。
    async fn check_grant_decision_paid_access(&self, _approved: bool) -> Result<(), String> {
        Ok(())
    }
    /// #18 在调用方持叶锁临界区内同步提交授权裁决帧（零 `.await`；支持叠加额外发前守卫）。
    /// 默认返回 `None` 表示桩实现未提供同步入口，调用方应回退到 `send_grant_decision`。
    #[allow(clippy::too_many_arguments)]
    fn try_send_grant_decision_sync(
        &self,
        _device_id: &str,
        _grant_id: &str,
        _pane_id: &str,
        _agent_id: &str,
        _generation: &str,
        _approved: bool,
        _extra_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Option<Result<(), String>> {
        None
    }
    fn lookup_grant_origin(
        &self,
        _device_id: &str,
        _grant_id: &str,
    ) -> Option<TrackedGrantOriginSnapshot> {
        None
    }
    fn pinned_target(&self) -> Option<&PinnedRemoteTarget> {
        None
    }
}

/// 绑定远端 `(device_id, pane_id)` 到指定 `(agent_id, generation)` 的代际钉死目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedRemoteTarget {
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
}

/// 代际钉死代理桥：对被钉死的 `(device_id, pane_id)` 在列表、目标解析及每次读/写/菜单应答前
/// 强制核验 `(agent_id, generation)` 未换代，失配或实例退出时 fail-closed 返回 `StaleInstance`。
pub struct GenerationPinnedRemoteBridge {
    inner: Arc<dyn RemoteAgentBridge>,
    pin: PinnedRemoteTarget,
}

impl GenerationPinnedRemoteBridge {
    pub fn new(inner: Arc<dyn RemoteAgentBridge>, pin: PinnedRemoteTarget) -> Self {
        Self { inner, pin }
    }

    pub fn pin(&self) -> &PinnedRemoteTarget {
        &self.pin
    }

    fn is_pin_mismatch(
        &self,
        device_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
    ) -> bool {
        device_id == self.pin.device_id
            && pane_id == self.pin.pane_id
            && (agent_id != self.pin.agent_id || generation != self.pin.generation)
    }

    fn verify_target_matches_pin(&self, target: &RemoteAgentEntry) -> Result<(), PeerErrorCode> {
        if self.is_pin_mismatch(
            &target.device_id,
            &target.pane_id,
            &target.agent_id,
            &target.generation,
        ) {
            return Err(PeerErrorCode::StaleInstance);
        }
        if target.device_id == self.pin.device_id && target.pane_id == self.pin.pane_id {
            match self
                .inner
                .resolve_remote(&target.pane_id, Some(&target.device_id))
            {
                TargetResolution::Remote(live)
                    if live.device_id == self.pin.device_id
                        && live.pane_id == self.pin.pane_id
                        && live.agent_id == self.pin.agent_id
                        && live.generation == self.pin.generation => {}
                _ => return Err(PeerErrorCode::StaleInstance),
            }
        }
        Ok(())
    }
}

#[async_trait]
impl RemoteAgentBridge for GenerationPinnedRemoteBridge {
    fn self_device_id(&self) -> Option<String> {
        self.inner.self_device_id()
    }

    fn list_agents(&self, device_id: Option<&str>) -> Vec<RemoteAgentEntry> {
        self.inner
            .list_agents(device_id)
            .into_iter()
            .filter(|e| !self.is_pin_mismatch(&e.device_id, &e.pane_id, &e.agent_id, &e.generation))
            .collect()
    }

    fn resolve_remote(&self, pane_id: &str, device_id: Option<&str>) -> TargetResolution {
        match self.inner.resolve_remote(pane_id, device_id) {
            TargetResolution::Remote(entry)
                if self.is_pin_mismatch(
                    &entry.device_id,
                    &entry.pane_id,
                    &entry.agent_id,
                    &entry.generation,
                ) =>
            {
                TargetResolution::StaleInstance
            }
            other => other,
        }
    }

    async fn read_screen(
        &self,
        target: &RemoteAgentEntry,
        tail_kb: Option<u64>,
        strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode> {
        self.verify_target_matches_pin(target)?;
        self.inner.read_screen(target, tail_kb, strict_scrub).await
    }

    async fn read_report(
        &self,
        target: &RemoteAgentEntry,
        tail_kb: Option<u64>,
        strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode> {
        self.verify_target_matches_pin(target)?;
        self.inner.read_report(target, tail_kb, strict_scrub).await
    }

    async fn write_input(
        &self,
        target: &RemoteAgentEntry,
        input: RemoteWriteInput,
    ) -> Result<RemoteWriteOutcome, PeerErrorCode> {
        self.verify_target_matches_pin(target)?;
        self.inner.write_input(target, input).await
    }

    async fn answer_menu(
        &self,
        target: &RemoteAgentEntry,
        key: String,
        waiting_token: String,
    ) -> Result<(), PeerErrorCode> {
        self.verify_target_matches_pin(target)?;
        self.inner.answer_menu(target, key, waiting_token).await
    }

    async fn send_grant_decision(
        &self,
        device_id: &str,
        grant_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        approved: bool,
    ) -> Result<(), String> {
        self.inner
            .send_grant_decision(device_id, grant_id, pane_id, agent_id, generation, approved)
            .await
    }

    async fn check_grant_decision_paid_access(&self, approved: bool) -> Result<(), String> {
        self.inner.check_grant_decision_paid_access(approved).await
    }

    fn try_send_grant_decision_sync(
        &self,
        device_id: &str,
        grant_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        approved: bool,
        extra_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Option<Result<(), String>> {
        self.inner.try_send_grant_decision_sync(
            device_id,
            grant_id,
            pane_id,
            agent_id,
            generation,
            approved,
            extra_guard,
        )
    }

    fn lookup_grant_origin(
        &self,
        device_id: &str,
        grant_id: &str,
    ) -> Option<TrackedGrantOriginSnapshot> {
        self.inner.lookup_grant_origin(device_id, grant_id)
    }

    fn pinned_target(&self) -> Option<&PinnedRemoteTarget> {
        Some(&self.pin)
    }
}

/// 纯函数统一目标解析：自动匹配全局唯一 `pane_id`（本机 ∪ 在线非 AGY 远端），
/// 跨设备碰撞时 fail-closed 返回 `Ambiguous { candidates }` 要求调用方传 `device_id` 消歧。
pub fn resolve_agent_target(
    pane_id: &str,
    device_id: Option<&str>,
    has_local: bool,
    remote: Option<&dyn RemoteAgentBridge>,
) -> TargetResolution {
    if !is_valid_tab_id(pane_id) {
        return TargetResolution::NotFound;
    }
    if let Some(dev) = device_id {
        if !is_valid_peer_id(dev) {
            return TargetResolution::NotFound;
        }
        let Some(bridge) = remote else {
            return TargetResolution::DeviceOffline {
                device_id: dev.to_owned(),
            };
        };
        if bridge.self_device_id().as_deref() == Some(dev) {
            return if has_local {
                TargetResolution::Local {
                    pane_id: pane_id.to_owned(),
                }
            } else {
                TargetResolution::NotFound
            };
        }
        return bridge.resolve_remote(pane_id, Some(dev));
    }

    let Some(bridge) = remote else {
        return if has_local {
            TargetResolution::Local {
                pane_id: pane_id.to_owned(),
            }
        } else {
            TargetResolution::NotFound
        };
    };

    if let Some(pin) = bridge.pinned_target() {
        if pin.pane_id == pane_id {
            match bridge.resolve_remote(pane_id, Some(&pin.device_id)) {
                TargetResolution::StaleInstance
                | TargetResolution::NotFound
                | TargetResolution::DeviceOffline { .. } => {
                    return TargetResolution::StaleInstance;
                }
                _ => {}
            }
        }
    }

    let mut remote_matches: Vec<RemoteAgentEntry> = bridge
        .list_agents(None)
        .into_iter()
        .filter(|entry| {
            entry.pane_id == pane_id
                && entry.agent_id != ANTIGRAVITY_CLI_ID
                && entry.state != AgentRunState::Exited
                && entry.access_mode != PeerAccessMode::Off
        })
        .collect();

    if has_local {
        if remote_matches.is_empty() {
            return TargetResolution::Local {
                pane_id: pane_id.to_owned(),
            };
        }
        let self_id = bridge
            .self_device_id()
            .unwrap_or_else(|| "local".to_owned());
        let mut candidates = Vec::with_capacity(1 + remote_matches.len());
        candidates.push((self_id, "local".to_owned()));
        for entry in remote_matches {
            candidates.push((entry.device_id, entry.device_name));
        }
        return TargetResolution::Ambiguous { candidates };
    }

    match remote_matches.len() {
        0 => TargetResolution::NotFound,
        1 => TargetResolution::Remote(Box::new(remote_matches.remove(0))),
        _ => {
            let candidates = remote_matches
                .into_iter()
                .map(|entry| (entry.device_id, entry.device_name))
                .collect();
            TargetResolution::Ambiguous { candidates }
        }
    }
}

// ─── A 端远端 Agent 投影注册表 ────────────────────────────────────────────

#[derive(Debug)]
struct ProjectionEntry {
    entry: RemoteAgentEntry,
    native_received_at: Option<Instant>,
    state_received_at: Option<Instant>,
}

impl ProjectionEntry {
    fn snapshot(&self, now: Instant) -> RemoteAgentEntry {
        let is_fresh = |received_at: Option<Instant>| {
            received_at.is_some_and(|at| now.saturating_duration_since(at) < PEER_SUMMARY_TTL)
        };
        let mut entry = self.entry.clone();
        if !is_fresh(self.native_received_at) {
            entry.native_observation = None;
        }
        if !is_fresh(self.state_received_at) {
            entry.state_projection = None;
        }
        entry
    }
}

/// v2 可重建的远端 Agent 投影，保留 `state_projection` 与 `native_observation`。
#[derive(Debug, Default)]
pub struct AgentProjection {
    entries: BTreeMap<(String, String), ProjectionEntry>,
}

impl AgentProjection {
    fn entry_state_for_appeared(event: &PeerAgentEventV2) -> AgentRunState {
        let _ = event;
        AgentRunState::Running
    }

    /// 应用单条 v2 `PeerAgentEventV2`；严格按 `(device_id, pane_id, agent_id, generation)` 对齐，
    /// 同步保留最新 `state_projection` 与 `native_observation`。
    pub fn apply(
        &mut self,
        device_id: &str,
        device_name: &str,
        event: &PeerAgentEventV2,
        now_ms: i64,
    ) -> bool {
        if !is_valid_peer_id(device_id)
            || !is_valid_tab_id(&event.pane_id)
            || !is_valid_peer_id(&event.agent_id)
            || event.agent_id == ANTIGRAVITY_CLI_ID
            || !is_valid_peer_generation(&event.generation)
        {
            return false;
        }
        let key = (device_id.to_owned(), event.pane_id.clone());

        if event.event_kind == PeerAgentEventKind::Exited {
            let should_remove = self.entries.get(&key).is_some_and(|current| {
                current.entry.generation == event.generation
                    && current.entry.agent_id == event.agent_id
            });
            if should_remove {
                self.entries.remove(&key);
            }
            return should_remove;
        }

        if event.access_mode == PeerAccessMode::Off {
            let should_remove = self
                .entries
                .get(&key)
                .is_some_and(|current| current.entry.generation == event.generation);
            if should_remove {
                self.entries.remove(&key);
            }
            return should_remove;
        }

        // 每个摘要只由实际收到该字段的帧续期。单调时钟不受设备时间或普通状态更新影响。
        let previous = self.entries.get(&key).filter(|current| {
            current.entry.agent_id == event.agent_id && current.entry.generation == event.generation
        });
        let received_at = Instant::now();
        let native_received_at = event
            .native_observation
            .is_some()
            .then_some(received_at)
            .or(previous.and_then(|current| current.native_received_at));
        let state_received_at = event
            .state_projection
            .is_some()
            .then_some(received_at)
            .or(previous.and_then(|current| current.state_received_at));
        let projected = |entry| ProjectionEntry {
            entry,
            native_received_at,
            state_received_at,
        };

        match event.event_kind {
            PeerAgentEventKind::Appeared => {
                let next = if let Some(cur) = previous.map(|current| &current.entry) {
                    RemoteAgentEntry {
                        device_id: device_id.to_owned(),
                        device_name: device_name.to_owned(),
                        pane_id: event.pane_id.clone(),
                        agent_id: event.agent_id.clone(),
                        generation: event.generation.clone(),
                        state: Self::entry_state_for_appeared(event),
                        access_mode: event.access_mode,
                        excerpt: event.excerpt.clone().unwrap_or_default(),
                        cwd: event.cwd.clone().or_else(|| cur.cwd.clone()),
                        project: event.project.clone().or_else(|| cur.project.clone()),
                        repo_key: event.repo_key.clone().or_else(|| cur.repo_key.clone()),
                        git_branch: event.git_branch.clone().or_else(|| cur.git_branch.clone()),
                        instance_number: event.instance_number.or(cur.instance_number),
                        options: event.options.clone(),
                        waiting_token: event.waiting_token.clone(),
                        status: event.status.clone().or_else(|| cur.status.clone()),
                        native_observation: event
                            .native_observation
                            .clone()
                            .or_else(|| cur.native_observation.clone()),
                        state_projection: event
                            .state_projection
                            .clone()
                            .or_else(|| cur.state_projection.clone()),
                        updated_at_ms: now_ms,
                    }
                } else {
                    if !self.entries.contains_key(&key) && self.entries.len() >= PROJECTION_LIMIT {
                        if let Some(oldest_key) = self
                            .entries
                            .iter()
                            .min_by_key(|(_, e)| e.entry.updated_at_ms)
                            .map(|(k, _)| k.clone())
                        {
                            self.entries.remove(&oldest_key);
                        }
                    }
                    RemoteAgentEntry {
                        device_id: device_id.to_owned(),
                        device_name: device_name.to_owned(),
                        pane_id: event.pane_id.clone(),
                        agent_id: event.agent_id.clone(),
                        generation: event.generation.clone(),
                        state: Self::entry_state_for_appeared(event),
                        access_mode: event.access_mode,
                        excerpt: event.excerpt.clone().unwrap_or_default(),
                        cwd: event.cwd.clone(),
                        project: event.project.clone(),
                        repo_key: event.repo_key.clone(),
                        git_branch: event.git_branch.clone(),
                        instance_number: event.instance_number,
                        options: event.options.clone(),
                        waiting_token: event.waiting_token.clone(),
                        status: event.status.clone(),
                        native_observation: event.native_observation.clone(),
                        state_projection: event.state_projection.clone(),
                        updated_at_ms: now_ms,
                    }
                };
                self.entries.insert(key, projected(next));
                true
            }
            PeerAgentEventKind::Busy
            | PeerAgentEventKind::Idle
            | PeerAgentEventKind::Waiting
            | PeerAgentEventKind::Resolved
            | PeerAgentEventKind::StatusUpdate => {
                let Some(cur) = self.entries.get(&key).map(|current| current.entry.clone()) else {
                    if !matches!(
                        event.event_kind,
                        PeerAgentEventKind::Busy
                            | PeerAgentEventKind::Idle
                            | PeerAgentEventKind::Waiting
                    ) {
                        return false;
                    }
                    if self.entries.len() >= PROJECTION_LIMIT {
                        if let Some(oldest_key) = self
                            .entries
                            .iter()
                            .min_by_key(|(_, e)| e.entry.updated_at_ms)
                            .map(|(k, _)| k.clone())
                        {
                            self.entries.remove(&oldest_key);
                        }
                    }
                    let (state, options, waiting_token) = match event.event_kind {
                        PeerAgentEventKind::Waiting => (
                            AgentRunState::Waiting,
                            event.options.clone(),
                            event.waiting_token.clone(),
                        ),
                        PeerAgentEventKind::Idle => (AgentRunState::Idle, Vec::new(), None),
                        _ => (AgentRunState::Busy, Vec::new(), None),
                    };
                    self.entries.insert(
                        key,
                        projected(RemoteAgentEntry {
                            device_id: device_id.to_owned(),
                            device_name: device_name.to_owned(),
                            pane_id: event.pane_id.clone(),
                            agent_id: event.agent_id.clone(),
                            generation: event.generation.clone(),
                            state,
                            access_mode: event.access_mode,
                            excerpt: event.excerpt.clone().unwrap_or_default(),
                            cwd: event.cwd.clone(),
                            project: event.project.clone(),
                            repo_key: event.repo_key.clone(),
                            git_branch: event.git_branch.clone(),
                            instance_number: event.instance_number,
                            options,
                            waiting_token,
                            status: event.status.clone(),
                            native_observation: event.native_observation.clone(),
                            state_projection: event.state_projection.clone(),
                            updated_at_ms: now_ms,
                        }),
                    );
                    return true;
                };
                if cur.generation != event.generation || cur.agent_id != event.agent_id {
                    return false;
                }
                let (state, excerpt, options, waiting_token) = match event.event_kind {
                    PeerAgentEventKind::StatusUpdate => {
                        (cur.state, cur.excerpt, cur.options, cur.waiting_token)
                    }
                    PeerAgentEventKind::Waiting => (
                        AgentRunState::Waiting,
                        event.excerpt.clone().unwrap_or_default(),
                        event.options.clone(),
                        event.waiting_token.clone(),
                    ),
                    PeerAgentEventKind::Idle => (
                        AgentRunState::Idle,
                        event.excerpt.clone().unwrap_or_default(),
                        Vec::new(),
                        None,
                    ),
                    PeerAgentEventKind::Busy | PeerAgentEventKind::Resolved => (
                        AgentRunState::Busy,
                        event.excerpt.clone().unwrap_or_default(),
                        Vec::new(),
                        None,
                    ),
                    PeerAgentEventKind::Appeared | PeerAgentEventKind::Exited => unreachable!(),
                };
                self.entries.insert(
                    key,
                    projected(RemoteAgentEntry {
                        device_id: device_id.to_owned(),
                        device_name: device_name.to_owned(),
                        pane_id: event.pane_id.clone(),
                        agent_id: cur.agent_id,
                        generation: cur.generation,
                        state,
                        access_mode: event.access_mode,
                        excerpt,
                        cwd: event.cwd.clone().or(cur.cwd),
                        project: event.project.clone().or(cur.project),
                        repo_key: event.repo_key.clone().or(cur.repo_key),
                        git_branch: event.git_branch.clone().or(cur.git_branch),
                        instance_number: event.instance_number.or(cur.instance_number),
                        options,
                        waiting_token,
                        status: event.status.clone().or(cur.status),
                        native_observation: event
                            .native_observation
                            .clone()
                            .or(cur.native_observation),
                        state_projection: event.state_projection.clone().or(cur.state_projection),
                        updated_at_ms: now_ms,
                    }),
                );
                true
            }
            PeerAgentEventKind::Exited => unreachable!(),
        }
    }

    pub fn update_device_name(&mut self, device_id: &str, device_name: &str) {
        for ((dev, _), entry) in &mut self.entries {
            if dev == device_id {
                entry.entry.device_name = device_name.to_owned();
            }
        }
    }

    pub fn snapshot(&self) -> Vec<RemoteAgentEntry> {
        let now = Instant::now();
        self.entries
            .values()
            .map(|entry| entry.snapshot(now))
            .collect()
    }

    pub fn get(&self, device_id: &str, pane_id: &str) -> Option<RemoteAgentEntry> {
        self.entries
            .get(&(device_id.to_owned(), pane_id.to_owned()))
            .map(|entry| entry.snapshot(Instant::now()))
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn remove_device(&mut self, device_id: &str) {
        self.entries.retain(|(dev, _), _| dev != device_id);
    }
}

/// 线程安全的 A 端远端 Agent 注册表（含在线设备跟踪与目标解析）。
#[derive(Debug, Default)]
struct RegistryState {
    projection: AgentProjection,
    online_devices: HashSet<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RemoteAgentRegistry {
    inner: Arc<FastMutex<RegistryState>>,
}

impl RemoteAgentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_device_online(&self, device_id: &str, online: bool) {
        if !is_valid_peer_id(device_id) {
            return;
        }
        let mut g = self.inner.lock();
        if online {
            g.online_devices.insert(device_id.to_owned());
        } else {
            g.online_devices.remove(device_id);
            g.projection.remove_device(device_id);
        }
    }

    pub fn update_device_name(&self, device_id: &str, device_name: &str) {
        self.inner
            .lock()
            .projection
            .update_device_name(device_id, device_name);
    }

    pub fn apply_event(
        &self,
        device_id: &str,
        device_name: &str,
        event: &PeerAgentEventV2,
        now_ms: i64,
    ) -> bool {
        if !is_valid_peer_id(device_id) {
            return false;
        }
        let mut g = self.inner.lock();
        let applied = g.projection.apply(device_id, device_name, event, now_ms);
        if applied {
            g.online_devices.insert(device_id.to_owned());
        }
        applied
    }

    pub fn remove_device(&self, device_id: &str) {
        let mut g = self.inner.lock();
        g.online_devices.remove(device_id);
        g.projection.remove_device(device_id);
    }

    pub fn clear(&self) {
        let mut g = self.inner.lock();
        g.online_devices.clear();
        g.projection.clear();
    }

    pub fn list(&self, device_id: Option<&str>) -> Vec<RemoteAgentEntry> {
        let g = self.inner.lock();
        let now = Instant::now();
        g.projection
            .entries
            .values()
            .filter(|projected| {
                let entry = &projected.entry;
                entry.agent_id != ANTIGRAVITY_CLI_ID
                    && entry.state != AgentRunState::Exited
                    && entry.access_mode != PeerAccessMode::Off
                    && g.online_devices.contains(&entry.device_id)
                    && device_id.is_none_or(|d| entry.device_id == d)
            })
            .map(|entry| entry.snapshot(now))
            .collect()
    }

    pub fn resolve_remote(&self, pane_id: &str, device_id: Option<&str>) -> TargetResolution {
        if !is_valid_tab_id(pane_id) {
            return TargetResolution::NotFound;
        }
        let g = self.inner.lock();
        if let Some(dev) = device_id {
            if !is_valid_peer_id(dev) {
                return TargetResolution::NotFound;
            }
            if !g.online_devices.contains(dev) {
                return TargetResolution::DeviceOffline {
                    device_id: dev.to_owned(),
                };
            }
            return match g.projection.get(dev, pane_id) {
                Some(entry)
                    if entry.agent_id != ANTIGRAVITY_CLI_ID
                        && entry.state != AgentRunState::Exited
                        && entry.access_mode != PeerAccessMode::Off =>
                {
                    TargetResolution::Remote(Box::new(entry))
                }
                _ => TargetResolution::NotFound,
            };
        }

        let now = Instant::now();
        let mut matches: Vec<RemoteAgentEntry> = g
            .projection
            .entries
            .values()
            .filter(|projected| {
                let entry = &projected.entry;
                entry.pane_id == pane_id
                    && entry.agent_id != ANTIGRAVITY_CLI_ID
                    && entry.state != AgentRunState::Exited
                    && entry.access_mode != PeerAccessMode::Off
                    && g.online_devices.contains(&entry.device_id)
            })
            .map(|entry| entry.snapshot(now))
            .collect();
        match matches.len() {
            0 => TargetResolution::NotFound,
            1 => TargetResolution::Remote(Box::new(matches.remove(0))),
            _ => {
                let candidates = matches
                    .into_iter()
                    .map(|e| (e.device_id, e.device_name))
                    .collect();
                TargetResolution::Ambiguous { candidates }
            }
        }
    }
}

// ─── B 端内存态逐实例授权台账 ────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RemoteGrantKey {
    pub source_device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedRemoteInput {
    pub text: Option<String>,
    pub key: Option<String>,
    pub submit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRemoteGrant {
    pub grant_id: String,
    pub key: RemoteGrantKey,
    pub request_id: String,
    pub preview: String,
    pub created_at: tokio::time::Instant,
    pub queued_input: Option<QueuedRemoteInput>,
}

/// `RemoteGrantStore::create_pending` 的结构化结果：即使本次建单因容量上限或 `grant_id` 冲突失败，
/// 仍必须把本次 `prune_expired` 清理出的已过期条目返回给调用方，避免丢失终态广播与元数据回收。
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct CreatePendingOutcome {
    pub created: Result<PendingRemoteGrant, PeerErrorCode>,
    pub expired: Vec<PendingRemoteGrant>,
}

/// 纯内存逐实例授权台账（绝不持久化，重启/换代/断线/降级即失效）。
#[derive(Debug, Default)]
pub struct RemoteGrantStore {
    granted: HashSet<RemoteGrantKey>,
    pending: HashMap<String, PendingRemoteGrant>,
}

impl RemoteGrantStore {
    pub fn is_granted(&self, key: &RemoteGrantKey) -> bool {
        self.granted.contains(key)
    }

    pub fn grant(&mut self, key: RemoteGrantKey) {
        self.granted.insert(key);
    }

    pub fn prune_expired(&mut self, now: tokio::time::Instant) -> Vec<PendingRemoteGrant> {
        let expired_ids: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| now.saturating_duration_since(p.created_at) >= PENDING_GRANT_TTL)
            .map(|(id, _)| id.clone())
            .collect();
        expired_ids
            .into_iter()
            .filter_map(|id| self.pending.remove(&id))
            .collect()
    }

    pub fn create_pending(
        &mut self,
        grant_id: String,
        key: RemoteGrantKey,
        request_id: String,
        preview: String,
        queued_input: Option<QueuedRemoteInput>,
        now: tokio::time::Instant,
    ) -> CreatePendingOutcome {
        let expired = self.prune_expired(now);
        if self.pending.len() >= MAX_PENDING_GRANTS_GLOBAL {
            return CreatePendingOutcome {
                created: Err(PeerErrorCode::Busy),
                expired,
            };
        }
        let dev_count = self
            .pending
            .values()
            .filter(|p| p.key.source_device_id == key.source_device_id)
            .count();
        if dev_count >= MAX_GRANTS_PER_DEVICE || self.pending.contains_key(&grant_id) {
            return CreatePendingOutcome {
                created: Err(PeerErrorCode::Busy),
                expired,
            };
        }
        let item = PendingRemoteGrant {
            grant_id: grant_id.clone(),
            key,
            request_id,
            preview,
            created_at: now,
            queued_input,
        };
        self.pending.insert(grant_id, item.clone());
        CreatePendingOutcome {
            created: Ok(item),
            expired,
        }
    }

    pub fn get_pending(&self, grant_id: &str) -> Option<&PendingRemoteGrant> {
        self.pending.get(grant_id)
    }

    pub fn take_pending(
        &mut self,
        grant_id: &str,
        now: tokio::time::Instant,
    ) -> Result<Option<PendingRemoteGrant>, Box<PendingRemoteGrant>> {
        let Some(item) = self.pending.remove(grant_id) else {
            return Ok(None);
        };
        if now.saturating_duration_since(item.created_at) >= PENDING_GRANT_TTL {
            return Err(Box::new(item));
        }
        Ok(Some(item))
    }

    pub fn revoke_device(&mut self, source_device_id: &str) -> Vec<PendingRemoteGrant> {
        self.granted
            .retain(|k| k.source_device_id != source_device_id);
        let ids: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| p.key.source_device_id == source_device_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| self.pending.remove(&id))
            .collect()
    }

    pub fn revoke_tab(
        &mut self,
        pane_id: &str,
        generation: Option<&str>,
    ) -> Vec<PendingRemoteGrant> {
        let matches = |k: &RemoteGrantKey| {
            k.pane_id == pane_id && generation.is_none_or(|g| k.generation == g)
        };
        self.granted.retain(|k| !matches(k));
        let ids: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| matches(&p.key))
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| self.pending.remove(&id))
            .collect()
    }

    /// 当 `peers.json` 降级或收紧权限时，立即撤销不再具备 `Control` 权限的授权与待决单。
    pub fn revoke_disallowed(&mut self, cfg: &PeerAccessConfig) -> Vec<PendingRemoteGrant> {
        self.granted
            .retain(|k| is_peer_control_allowed(cfg, &k.source_device_id, &k.agent_id));
        let ids: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, p)| {
                !is_peer_control_allowed(cfg, &p.key.source_device_id, &p.key.agent_id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| self.pending.remove(&id))
            .collect()
    }

    pub fn clear(&mut self) -> Vec<PendingRemoteGrant> {
        self.granted.clear();
        self.pending.drain().map(|(_, p)| p).collect()
    }

    pub fn list_pending(&self) -> Vec<PendingRemoteGrant> {
        self.pending.values().cloned().collect()
    }
}

// ─── WaitingTickets（严格分离只读 verify 与紧邻 write_all 前 consume）────

#[derive(Debug, Clone, PartialEq)]
pub struct WaitingTicket {
    pub token: String,
    pub options: Vec<MenuOption>,
    pub fingerprint: String,
    pub excerpt: String,
}

#[derive(Debug)]
struct WaitingState {
    generation: Option<String>,
    fingerprint: Option<String>,
    ticket: Option<WaitingTicket>,
    consumed: bool,
    suspended: bool,
}

#[derive(Debug, Default)]
pub struct WaitingTickets {
    panes: HashMap<(String, String), WaitingState>,
}

impl WaitingTickets {
    pub fn observe_screen(
        &mut self,
        tab: &str,
        agent: &str,
        generation: Option<&str>,
        fingerprint: &str,
        options: Vec<MenuOption>,
        excerpt: &str,
    ) {
        self.observe(tab, agent, generation, Some((fingerprint, options)));
        if let Some(state) = self.panes.get_mut(&(tab.to_owned(), agent.to_owned())) {
            if state.generation.as_deref() == generation
                && state.fingerprint.as_deref() == Some(fingerprint)
            {
                if let Some(ticket) = state.ticket.as_mut() {
                    ticket.excerpt = excerpt.to_owned();
                }
            }
        }
    }

    pub fn observe(
        &mut self,
        tab: &str,
        agent: &str,
        generation: Option<&str>,
        waiting: Option<(&str, Vec<MenuOption>)>,
    ) {
        let key = (tab.to_owned(), agent.to_owned());
        if !self.panes.contains_key(&key) && self.panes.len() >= WAITING_TICKET_LIMIT {
            return;
        }
        let state = self.panes.entry(key).or_insert_with(|| WaitingState {
            generation: generation.map(str::to_owned),
            fingerprint: None,
            ticket: None,
            consumed: false,
            suspended: false,
        });
        if generation.is_none() {
            state.suspended = true;
            return;
        }
        state.suspended = false;
        if state.generation.as_deref() != generation {
            state.generation = generation.map(str::to_owned);
            state.fingerprint = None;
            state.ticket = None;
            state.consumed = false;
        }
        let Some((fingerprint, options)) = waiting.filter(|_| generation.is_some()) else {
            state.fingerprint = None;
            state.ticket = None;
            state.consumed = false;
            return;
        };
        if state.consumed || state.fingerprint.as_deref() == Some(fingerprint) {
            return;
        }
        state.fingerprint = Some(fingerprint.to_owned());
        state.consumed = false;
        state.ticket = Some(WaitingTicket {
            token: uuid::Uuid::new_v4().to_string(),
            options,
            fingerprint: fingerprint.to_owned(),
            excerpt: String::new(),
        });
    }

    pub fn generation(&self, tab: &str, agent: &str) -> Option<String> {
        let state = self.panes.get(&(tab.to_owned(), agent.to_owned()))?;
        if state.suspended {
            None
        } else {
            state.generation.clone()
        }
    }

    pub fn retain_observed(
        &mut self,
        targets: &HashSet<(String, String)>,
        unknown_tabs: &HashSet<String>,
    ) {
        self.panes.retain(|key, state| {
            if unknown_tabs.contains(&key.0) {
                state.suspended = true;
                return true;
            }
            targets.contains(key)
        });
    }

    pub fn projection(&self, tab: &str, agent: &str, generation: &str) -> Option<&WaitingTicket> {
        let state = self.panes.get(&(tab.to_owned(), agent.to_owned()))?;
        if state.generation.as_deref() != Some(generation) || state.consumed || state.suspended {
            return None;
        }
        state.ticket.as_ref()
    }

    /// 只读前检：确认票有效且画面指纹匹配，绝不提前烧票（P1-9 修复）。
    pub fn verify(
        &self,
        tab: &str,
        agent: &str,
        generation: &str,
        token: &str,
        fingerprint: &str,
    ) -> Result<(), &'static str> {
        let state = self
            .panes
            .get(&(tab.to_owned(), agent.to_owned()))
            .ok_or(INVALID_TICKET)?;
        if state.generation.as_deref() != Some(generation) || state.consumed || state.suspended {
            return Err(INVALID_TICKET);
        }
        let ticket = state.ticket.as_ref().ok_or(INVALID_TICKET)?;
        if ticket.token != token || ticket.fingerprint != fingerprint {
            return Err(INVALID_TICKET);
        }
        Ok(())
    }

    /// 持 `PaneWriteDomain` + `writer.lock()` 紧邻 `write_all` 前原子烧票。
    pub fn consume(
        &mut self,
        tab: &str,
        agent: &str,
        generation: &str,
        token: &str,
        fingerprint: &str,
    ) -> Result<(), &'static str> {
        self.verify(tab, agent, generation, token, fingerprint)?;
        if let Some(state) = self.panes.get_mut(&(tab.to_owned(), agent.to_owned())) {
            state.consumed = true;
        }
        Ok(())
    }

    pub fn retire_for_input(&mut self, tab: &str, generation: Option<&str>) {
        for ((pane, _), state) in &mut self.panes {
            if pane == tab
                && state.ticket.is_some()
                && generation.is_none_or(|g| state.generation.as_deref() == Some(g))
            {
                state.consumed = true;
            }
        }
    }
}

pub fn waiting_tickets() -> &'static Mutex<WaitingTickets> {
    static TICKETS: OnceLock<Mutex<WaitingTickets>> = OnceLock::new();
    TICKETS.get_or_init(Mutex::default)
}

pub fn screen_fingerprint(screen: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(screen.as_bytes()))
}

// ─── 带 RAII Drop Guard 的在途读/写请求表 ───────────────────────────────────

#[derive(Debug)]
enum PendingSlot {
    Read {
        tx: tokio::sync::oneshot::Sender<PeerReadResult>,
        max_text_bytes: usize,
    },
    Write(tokio::sync::oneshot::Sender<PeerWriteResult>),
}

/// 超时或 task 取消时自动清理在途槽位，避免占满 `PENDING_REQUEST_LIMIT`。
pub struct PendingRequestGuard {
    pending: Arc<FastMutex<HashMap<(String, String), PendingSlot>>>,
    key: (String, String),
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        self.pending.lock().remove(&self.key);
    }
}

#[derive(Debug, Clone, Default)]
pub struct PendingPeerRequests {
    pending: Arc<FastMutex<HashMap<(String, String), PendingSlot>>>,
}

impl PendingPeerRequests {
    pub fn register_read(
        &self,
        device_id: &str,
        request_id: &str,
    ) -> Result<
        (
            tokio::sync::oneshot::Receiver<PeerReadResult>,
            PendingRequestGuard,
        ),
        PeerErrorCode,
    > {
        self.register_read_with_limit(device_id, request_id, PEER_REPORT_MAX_BYTES)
    }

    pub fn register_read_with_limit(
        &self,
        device_id: &str,
        request_id: &str,
        max_text_bytes: usize,
    ) -> Result<
        (
            tokio::sync::oneshot::Receiver<PeerReadResult>,
            PendingRequestGuard,
        ),
        PeerErrorCode,
    > {
        let key = (device_id.to_owned(), request_id.to_owned());
        let mut map = self.pending.lock();
        if map.contains_key(&key) || map.len() >= PENDING_REQUEST_LIMIT {
            return Err(PeerErrorCode::Busy);
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        map.insert(
            key.clone(),
            PendingSlot::Read {
                tx,
                max_text_bytes: max_text_bytes.min(PEER_REPORT_MAX_BYTES),
            },
        );
        Ok((
            rx,
            PendingRequestGuard {
                pending: self.pending.clone(),
                key,
            },
        ))
    }

    pub fn register_write(
        &self,
        device_id: &str,
        request_id: &str,
    ) -> Result<
        (
            tokio::sync::oneshot::Receiver<PeerWriteResult>,
            PendingRequestGuard,
        ),
        PeerErrorCode,
    > {
        let key = (device_id.to_owned(), request_id.to_owned());
        let mut map = self.pending.lock();
        if map.contains_key(&key) || map.len() >= PENDING_REQUEST_LIMIT {
            return Err(PeerErrorCode::Busy);
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        map.insert(key.clone(), PendingSlot::Write(tx));
        Ok((
            rx,
            PendingRequestGuard {
                pending: self.pending.clone(),
                key,
            },
        ))
    }

    pub fn resolve_read(&self, device_id: &str, request_id: &str, result: PeerReadResult) -> bool {
        let removed = self
            .pending
            .lock()
            .remove(&(device_id.to_owned(), request_id.to_owned()));
        match removed {
            Some(PendingSlot::Read { tx, max_text_bytes }) => {
                let checked = match result {
                    PeerReadResult::Ok { ref text, .. } if text.len() > max_text_bytes => {
                        PeerReadResult::Err {
                            code: PeerErrorCode::BadRequest,
                        }
                    }
                    other => other,
                };
                tx.send(checked).is_ok()
            }
            Some(other) => {
                // 类型不匹配说明协议误用：按 BadRequest 失败或忽略。
                drop(other);
                false
            }
            None => false,
        }
    }

    pub fn take_write(
        &self,
        device_id: &str,
        request_id: &str,
    ) -> Option<tokio::sync::oneshot::Sender<PeerWriteResult>> {
        let removed = self
            .pending
            .lock()
            .remove(&(device_id.to_owned(), request_id.to_owned()));
        match removed {
            Some(PendingSlot::Write(tx)) => Some(tx),
            Some(other) => {
                drop(other);
                None
            }
            None => None,
        }
    }

    pub fn resolve_write(
        &self,
        device_id: &str,
        request_id: &str,
        result: PeerWriteResult,
    ) -> bool {
        self.take_write(device_id, request_id)
            .is_some_and(|tx| tx.send(result).is_ok())
    }

    fn abort_slot(slot: PendingSlot, read_code: PeerErrorCode) {
        match slot {
            PendingSlot::Read { tx, .. } => {
                let _ = tx.send(PeerReadResult::Err { code: read_code });
            }
            PendingSlot::Write(tx) => {
                // 已发出的写请求在断连/清理时无法确认对端是否已写入 PTY，必须返回 Ambiguous
                // 阻止上层按 StaleInstance/Internal 盲目重发。
                let _ = tx.send(PeerWriteResult::Err {
                    code: PeerErrorCode::Ambiguous,
                });
            }
        }
    }

    pub fn fail_device(&self, device_id: &str, code: PeerErrorCode) {
        let removed: Vec<PendingSlot> = {
            let mut map = self.pending.lock();
            let keys: Vec<_> = map
                .keys()
                .filter(|(d, _)| d == device_id)
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for slot in removed {
            Self::abort_slot(slot, code);
        }
    }

    pub fn clear(&self, code: PeerErrorCode) {
        let removed: Vec<PendingSlot> = self.pending.lock().drain().map(|(_, v)| v).collect();
        for slot in removed {
            Self::abort_slot(slot, code);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.pending.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::observation::{
        BackgroundCompleteness, NativeActivity, ObservationHealth, PendingState, TurnObservation,
    };
    use crate::agents::state_projection::{
        EvidenceHealth, ProjectedActivity, ProjectedTurn, ProjectionSource,
    };
    use crate::remote::peer_access::PeerDevicePolicy;

    struct MultiRemoteStub {
        self_id: Option<String>,
        entries: Vec<RemoteAgentEntry>,
        online: HashSet<String>,
    }

    #[async_trait]
    impl RemoteAgentBridge for MultiRemoteStub {
        fn self_device_id(&self) -> Option<String> {
            self.self_id.clone()
        }
        fn list_agents(&self, device_id: Option<&str>) -> Vec<RemoteAgentEntry> {
            self.entries
                .iter()
                .filter(|e| device_id.is_none_or(|d| e.device_id == d))
                .cloned()
                .collect()
        }
        fn resolve_remote(&self, pane_id: &str, device_id: Option<&str>) -> TargetResolution {
            if let Some(d) = device_id {
                if !self.online.contains(d) {
                    return TargetResolution::DeviceOffline {
                        device_id: d.to_owned(),
                    };
                }
            }
            let found: Vec<_> = self
                .entries
                .iter()
                .filter(|e| e.pane_id == pane_id && device_id.is_none_or(|d| e.device_id == d))
                .cloned()
                .collect();
            match found.len() {
                0 => TargetResolution::NotFound,
                1 => TargetResolution::Remote(Box::new(found.into_iter().next().unwrap())),
                _ => TargetResolution::Ambiguous {
                    candidates: found
                        .into_iter()
                        .map(|e| (e.device_id, e.device_name))
                        .collect(),
                },
            }
        }
        async fn read_screen(
            &self,
            _: &RemoteAgentEntry,
            _: Option<u64>,
            _: bool,
        ) -> Result<RemoteReadOutput, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn read_report(
            &self,
            _: &RemoteAgentEntry,
            _: Option<u64>,
            _: bool,
        ) -> Result<RemoteReadOutput, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn write_input(
            &self,
            _: &RemoteAgentEntry,
            _: RemoteWriteInput,
        ) -> Result<RemoteWriteOutcome, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn answer_menu(
            &self,
            _: &RemoteAgentEntry,
            _: String,
            _: String,
        ) -> Result<(), PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn send_grant_decision(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: bool,
        ) -> Result<(), String> {
            Err("stub".into())
        }
    }

    fn sample_entry(dev: &str, name: &str, pane: &str) -> RemoteAgentEntry {
        RemoteAgentEntry {
            device_id: dev.into(),
            device_name: name.into(),
            pane_id: pane.into(),
            agent_id: "codex".into(),
            generation: "100:1".into(),
            state: AgentRunState::Idle,
            access_mode: PeerAccessMode::Control,
            excerpt: "ready".into(),
            cwd: Some("~/repo".into()),
            project: Some("kaya".into()),
            repo_key: None,
            git_branch: None,
            instance_number: Some(1),
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
            updated_at_ms: 1,
        }
    }

    #[test]
    fn resolve_agent_target_returns_ambiguous_fail_closed_and_disambiguates() {
        let stub = MultiRemoteStub {
            self_id: Some("dev-self".into()),
            entries: vec![
                sample_entry("dev-b", "B 机", "pane-dup"),
                sample_entry("dev-c", "C 机", "pane-unique"),
            ],
            online: ["dev-b", "dev-c"].into_iter().map(str::to_owned).collect(),
        };

        // 1) 本机 + 远端同 pane_id 碰撞（如克隆 localStorage），不指定 device_id → Ambiguous。
        let amb_local = resolve_agent_target("pane-dup", None, true, Some(&stub));
        assert_eq!(
            amb_local,
            TargetResolution::Ambiguous {
                candidates: vec![
                    ("dev-self".into(), "local".into()),
                    ("dev-b".into(), "B 机".into())
                ]
            }
        );

        // 2) 传入 device_id=dev-self 消歧为 Local；传入 device_id=dev-b 消歧为 Remote。
        assert_eq!(
            resolve_agent_target("pane-dup", Some("dev-self"), true, Some(&stub)),
            TargetResolution::Local {
                pane_id: "pane-dup".into()
            }
        );
        assert!(matches!(
            resolve_agent_target("pane-dup", Some("dev-b"), true, Some(&stub)),
            TargetResolution::Remote(ref e) if e.device_id == "dev-b"
        ));

        // 3) 两台远端同时出现同 pane_id → 同样 fail-closed Ambiguous。
        let stub2 = MultiRemoteStub {
            self_id: Some("dev-self".into()),
            entries: vec![
                sample_entry("dev-b", "B 机", "pane-dup"),
                sample_entry("dev-c", "C 机", "pane-dup"),
            ],
            online: ["dev-b", "dev-c"].into_iter().map(str::to_owned).collect(),
        };
        assert_eq!(
            resolve_agent_target("pane-dup", None, false, Some(&stub2)),
            TargetResolution::Ambiguous {
                candidates: vec![
                    ("dev-b".into(), "B 机".into()),
                    ("dev-c".into(), "C 机".into()),
                ]
            }
        );

        // 4) 唯一命中远端自动路由。
        assert!(matches!(
            resolve_agent_target("pane-unique", None, false, Some(&stub)),
            TargetResolution::Remote(ref e) if e.device_id == "dev-c"
        ));

        // 5) 离线设备显式返回 DeviceOffline。
        assert_eq!(
            resolve_agent_target("pane-unique", Some("dev-offline"), false, Some(&stub)),
            TargetResolution::DeviceOffline {
                device_id: "dev-offline".into()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn agent_projection_expires_each_summary_without_retiring_the_agent() {
        let registry = RemoteAgentRegistry::new();
        let state = PeerStateProjection {
            activity: ProjectedActivity::Running,
            turn: ProjectedTurn::Running,
            pending_permission_count: 1,
            pending_input_count: 0,
            pending_permission_state: PendingState::ReportedPending,
            pending_input_state: PendingState::Unknown,
            pending_conflict: false,
            background_count: 2,
            background_completeness: BackgroundCompleteness::Snapshot,
            background_health: EvidenceHealth::Fresh,
            compatibility_state: None,
            compatibility_epoch: None,
            capability_evidence: None,
            channel_screen: EvidenceHealth::Fresh,
            channel_native_hook: EvidenceHealth::Fresh,
            activity_source: Some(ProjectionSource::Screen),
            activity_confidence: None,
            activity_health: EvidenceHealth::Fresh,
            activity_conflict: false,
            activity_observed_at_ms: Some(123),
        };
        let native = PeerNativeObservation {
            activity: NativeActivity::Running,
            last_turn_observation: TurnObservation::Unknown,
            observation_health: ObservationHealth::Observed,
            pending_permission_count: 1,
            pending_input_count: 0,
            background_count: 2,
            background_completeness: BackgroundCompleteness::Snapshot,
            observed_at_ms: Some(123),
        };

        assert!(registry.apply_event(
            "dev-b",
            "B 机",
            &PeerAgentEventV2 {
                pane_id: "pane-1".into(),
                agent_id: "codex".into(),
                generation: "100:1".into(),
                event_kind: PeerAgentEventKind::Appeared,
                access_mode: PeerAccessMode::Control,
                instance_number: Some(3),
                excerpt: Some("started".into()),
                cwd: Some("~/work".into()),
                project: Some("kaya".into()),
                repo_key: Some("github.com/yunhou/kaya".into()),
                git_branch: Some("main".into()),
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: Some(native.clone()),
                state_projection: Some(state.clone()),
            },
            10,
        ));

        let idle = PeerAgentEventV2 {
            pane_id: "pane-1".into(),
            agent_id: "codex".into(),
            generation: "100:1".into(),
            event_kind: PeerAgentEventKind::Idle,
            access_mode: PeerAccessMode::Observe,
            instance_number: None,
            excerpt: Some("done".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        };

        // 缺省两个字段的 idle 边沿保留仍新鲜的摘要，且不刷新其接收时刻。
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(registry.apply_event("dev-b", "B 机", &idle, 20));
        let entry = registry.list(Some("dev-b")).pop().unwrap();
        assert_eq!(entry.state, AgentRunState::Idle);
        assert_eq!(entry.access_mode, PeerAccessMode::Observe);
        assert_eq!(entry.instance_number, Some(3));
        assert_eq!(entry.state_projection.as_ref(), Some(&state));
        assert_eq!(entry.native_observation.as_ref(), Some(&native));

        // 相同屏幕摘要的实际心跳只续屏幕字段，部分更新不得给 native 续期。
        let status = PeerAgentEventV2 {
            event_kind: PeerAgentEventKind::StatusUpdate,
            state_projection: Some(state.clone()),
            ..idle.clone()
        };
        assert!(registry.apply_event("dev-b", "B 机", &status, 21));
        tokio::time::advance(Duration::from_millis(19_999)).await;
        assert_eq!(
            registry.list(None)[0].native_observation.as_ref(),
            Some(&native)
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        let listed = registry.list(None).pop().unwrap();
        assert!(listed.native_observation.is_none());
        assert_eq!(listed.state_projection.as_ref(), Some(&state));

        // 只更新 native 后，屏幕继续按自身接收时刻过期。全部读面使用同一筛选。
        let status = PeerAgentEventV2 {
            event_kind: PeerAgentEventKind::StatusUpdate,
            native_observation: Some(native.clone()),
            ..idle
        };
        assert!(registry.apply_event("dev-b", "B 机", &status, 22));
        tokio::time::advance(Duration::from_secs(10)).await;
        let listed = registry.list(None).pop().unwrap();
        assert_eq!(listed.native_observation.as_ref(), Some(&native));
        assert!(listed.state_projection.is_none());
        assert_eq!(listed.state, AgentRunState::Idle);
        assert_eq!(listed.generation, "100:1");
        assert_eq!(
            registry.inner.lock().projection.snapshot(),
            vec![listed.clone()]
        );
        for device in [Some("dev-b"), None] {
            assert_eq!(
                registry.resolve_remote("pane-1", device),
                TargetResolution::Remote(Box::new(listed.clone())),
            );
        }

        tokio::time::advance(Duration::from_secs(20)).await;
        let listed = registry.list(None).pop().unwrap();
        assert!(listed.native_observation.is_none());
        assert!(listed.state_projection.is_none());
        assert_eq!(listed.state, AgentRunState::Idle);
        assert_eq!(listed.generation, "100:1");
    }

    #[tokio::test]
    async fn remote_grant_store_enforces_key_cap_ttl_and_revocation() {
        tokio::time::pause();
        let mut store = RemoteGrantStore::default();
        let key = RemoteGrantKey {
            source_device_id: "dev-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "codex".into(),
            generation: "100:1".into(),
        };
        store.grant(key.clone());
        assert!(store.is_granted(&key));

        // 换代必须要求精确匹配，旧代际授权对新代际无效。
        let new_gen = RemoteGrantKey {
            generation: "100:2".into(),
            ..key.clone()
        };
        assert!(!store.is_granted(&new_gen));

        // 单设备待决上限 16 条，第 17 条明确返回 Busy。
        let now = tokio::time::Instant::now();
        for i in 0..MAX_GRANTS_PER_DEVICE {
            let out = store.create_pending(
                format!("g-{i}"),
                key.clone(),
                format!("r-{i}"),
                "echo hi".into(),
                None,
                now,
            );
            assert!(out.created.is_ok());
            assert!(out.expired.is_empty());
        }
        let over = store.create_pending(
            "g-over".into(),
            key.clone(),
            "r-over".into(),
            "x".into(),
            None,
            now,
        );
        assert_eq!(over.created, Err(PeerErrorCode::Busy));
        assert!(over.expired.is_empty());

        // 5 分钟 TTL 过期清理。
        tokio::time::advance(PENDING_GRANT_TTL).await;
        let expired = store.prune_expired(tokio::time::Instant::now());
        assert_eq!(expired.len(), MAX_GRANTS_PER_DEVICE);

        // peers.json 权限降级（Control -> Observe）立即撤权并摘出挂起单。
        let live_out = store.create_pending(
            "g-live".into(),
            key.clone(),
            "r-live".into(),
            "cmd".into(),
            None,
            tokio::time::Instant::now(),
        );
        let pending = live_out.created.unwrap();
        assert_eq!(pending.grant_id, "g-live");
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            "dev-a".into(),
            PeerDevicePolicy {
                device_name: "A".into(),
                mode: PeerAccessMode::Observe,
                agents: vec![],
            },
        );
        let revoked = store.revoke_disallowed(&cfg);
        assert_eq!(revoked.len(), 1);
        assert!(!store.is_granted(&key));
    }

    #[tokio::test(start_paused = true)]
    async fn create_pending_enforces_global_cap_across_distinct_devices_without_eviction() {
        let mut store = RemoteGrantStore::default();
        let now = tokio::time::Instant::now();
        for i in 0..MAX_PENDING_GRANTS_GLOBAL {
            let key = RemoteGrantKey {
                source_device_id: format!("dev-{i}"),
                pane_id: "t1".into(),
                agent_id: "claude-code".into(),
                generation: "100:1".into(),
            };
            let out = store.create_pending(
                format!("g-{i}"),
                key,
                format!("r-{i}"),
                format!("cmd-{i}"),
                None,
                now,
            );
            let item = out.created.expect("under global cap should succeed");
            assert_eq!(item.grant_id, format!("g-{i}"));
            assert!(out.expired.is_empty());
        }
        assert_eq!(store.list_pending().len(), MAX_PENDING_GRANTS_GLOBAL);

        let overflow_key = RemoteGrantKey {
            source_device_id: "dev-overflow".into(),
            pane_id: "t1".into(),
            agent_id: "claude-code".into(),
            generation: "100:1".into(),
        };
        let overflow_out = store.create_pending(
            "g-overflow".into(),
            overflow_key.clone(),
            "r-overflow".into(),
            "cmd-overflow".into(),
            None,
            now,
        );
        assert_eq!(overflow_out.created, Err(PeerErrorCode::Busy));
        assert!(overflow_out.expired.is_empty());
        // Active pending grants must remain completely intact (fail-closed, zero eviction).
        assert_eq!(store.list_pending().len(), MAX_PENDING_GRANTS_GLOBAL);
        assert!(store.get_pending("g-overflow").is_none());
        for i in 0..MAX_PENDING_GRANTS_GLOBAL {
            assert!(
                store.get_pending(&format!("g-{i}")).is_some(),
                "existing pending grant g-{i} must not be evicted"
            );
        }

        // Once expired after TTL, prune_expired frees capacity for new grants.
        tokio::time::advance(PENDING_GRANT_TTL).await;
        let after_out = store.create_pending(
            "g-after-ttl".into(),
            overflow_key,
            "r-after-ttl".into(),
            "cmd-after-ttl".into(),
            None,
            tokio::time::Instant::now(),
        );
        let admitted = after_out
            .created
            .expect("expired grants should be pruned before enforcing global cap");
        assert_eq!(admitted.grant_id, "g-after-ttl");
        assert_eq!(after_out.expired.len(), MAX_PENDING_GRANTS_GLOBAL);
        assert_eq!(store.list_pending().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn create_pending_returns_expired_entries_on_per_device_cap_and_grant_id_collision() {
        // (a) 设备 B 有 2 条已过期挂起单，同时设备 A 已达单设备上限（16 条）并提交第 17 条：
        //     created 必须返回 Err(Busy)，且 expired 必须完整携带设备 B 的 2 条过期条目。
        let mut store = RemoteGrantStore::default();
        let key_b = RemoteGrantKey {
            source_device_id: "dev-b".into(),
            pane_id: "t1".into(),
            agent_id: "claude-code".into(),
            generation: "100:1".into(),
        };
        let key_a = RemoteGrantKey {
            source_device_id: "dev-a".into(),
            pane_id: "t1".into(),
            agent_id: "claude-code".into(),
            generation: "100:1".into(),
        };
        let t0 = tokio::time::Instant::now();
        for idx in 0..2 {
            let out = store.create_pending(
                format!("g-b-exp-{idx}"),
                key_b.clone(),
                format!("r-b-{idx}"),
                "echo b".into(),
                None,
                t0,
            );
            assert!(out.created.is_ok());
            assert!(out.expired.is_empty());
        }

        tokio::time::advance(PENDING_GRANT_TTL - Duration::from_secs(10)).await;
        let t1 = tokio::time::Instant::now();
        for idx in 0..MAX_GRANTS_PER_DEVICE {
            let out = store.create_pending(
                format!("g-a-{idx}"),
                key_a.clone(),
                format!("r-a-{idx}"),
                "echo a".into(),
                None,
                t1,
            );
            assert!(out.created.is_ok());
            assert!(out.expired.is_empty());
        }

        tokio::time::advance(Duration::from_secs(15)).await;
        let over_out = store.create_pending(
            "g-a-17th".into(),
            key_a.clone(),
            "r-a-17th".into(),
            "echo overflow".into(),
            None,
            tokio::time::Instant::now(),
        );
        assert_eq!(over_out.created, Err(PeerErrorCode::Busy));
        assert_eq!(over_out.expired.len(), 2);
        let expired_ids: HashSet<String> = over_out
            .expired
            .into_iter()
            .map(|item| item.grant_id)
            .collect();
        assert!(expired_ids.contains("g-b-exp-0"));
        assert!(expired_ids.contains("g-b-exp-1"));
        assert_eq!(store.list_pending().len(), MAX_GRANTS_PER_DEVICE);
        assert!(store.get_pending("g-a-17th").is_none());

        // (b) grant_id 碰撞同时触发另一条过期条目清理：created 返 Err(Busy) 且 expired 非空。
        let mut store2 = RemoteGrantStore::default();
        let t_start = tokio::time::Instant::now();
        assert!(store2
            .create_pending(
                "g-other-exp".into(),
                key_b.clone(),
                "r-other-exp".into(),
                "echo old".into(),
                None,
                t_start,
            )
            .created
            .is_ok());
        tokio::time::advance(PENDING_GRANT_TTL - Duration::from_secs(10)).await;
        assert!(store2
            .create_pending(
                "g-collide".into(),
                key_a.clone(),
                "r-col-1".into(),
                "echo live".into(),
                None,
                tokio::time::Instant::now(),
            )
            .created
            .is_ok());
        tokio::time::advance(Duration::from_secs(15)).await;
        let col_out = store2.create_pending(
            "g-collide".into(),
            key_a,
            "r-col-2".into(),
            "echo dup".into(),
            None,
            tokio::time::Instant::now(),
        );
        assert_eq!(col_out.created, Err(PeerErrorCode::Busy));
        assert_eq!(col_out.expired.len(), 1);
        assert_eq!(col_out.expired[0].grant_id, "g-other-exp");
        assert!(store2.get_pending("g-collide").is_some());
        assert!(store2.get_pending("g-other-exp").is_none());
    }

    #[test]
    fn waiting_tickets_verify_is_readonly_until_consume() {
        let mut tickets = WaitingTickets::default();
        tickets.observe(
            "t1",
            "codex",
            Some("1:1"),
            Some((
                "fp-1",
                vec![MenuOption {
                    key: "1".into(),
                    label: "Yes".into(),
                }],
            )),
        );
        let token = tickets
            .projection("t1", "codex", "1:1")
            .unwrap()
            .token
            .clone();

        // 只读 verify 不得烧掉票据。
        tickets
            .verify("t1", "codex", "1:1", &token, "fp-1")
            .unwrap();
        tickets
            .verify("t1", "codex", "1:1", &token, "fp-1")
            .unwrap();
        assert!(tickets.projection("t1", "codex", "1:1").is_some());

        // consume 后即烧毁，二次 consume/verify 均失效。
        tickets
            .consume("t1", "codex", "1:1", &token, "fp-1")
            .unwrap();
        assert!(tickets
            .verify("t1", "codex", "1:1", &token, "fp-1")
            .is_err());
        assert!(tickets
            .consume("t1", "codex", "1:1", &token, "fp-1")
            .is_err());
    }

    #[test]
    fn pending_peer_requests_guard_cleans_slot_on_drop() {
        let pending = PendingPeerRequests::default();
        let (_rx, guard) = pending.register_read("dev-b", "req-1").unwrap();
        assert_eq!(pending.len(), 1);
        drop(guard);
        assert_eq!(pending.len(), 0);
    }

    #[tokio::test]
    async fn pending_peer_requests_fail_device_and_clear_return_ambiguous_for_writes() {
        let pending = PendingPeerRequests::default();

        // 1) fail_device: read 收到 StaleInstance（可重试/幂等），write 必须收到 Ambiguous；
        //    其他设备（dev-c）的在途请求不受影响。
        let (rx_r_b, _g_rb) = pending.register_read("dev-b", "r-b").unwrap();
        let (rx_w_b, _g_wb) = pending.register_write("dev-b", "w-b").unwrap();
        let (rx_r_c, _g_rc) = pending.register_read("dev-c", "r-c").unwrap();
        let (rx_w_c, _g_wc) = pending.register_write("dev-c", "w-c").unwrap();

        pending.fail_device("dev-b", PeerErrorCode::StaleInstance);
        assert_eq!(
            rx_r_b.await.unwrap(),
            PeerReadResult::Err {
                code: PeerErrorCode::StaleInstance
            }
        );
        assert_eq!(
            rx_w_b.await.unwrap(),
            PeerWriteResult::Err {
                code: PeerErrorCode::Ambiguous
            }
        );
        assert_eq!(pending.len(), 2);

        // 2) clear: 同样对 read 返回给定 code，对 write 强制返回 Ambiguous（绝不返回 StaleInstance / Internal）。
        pending.clear(PeerErrorCode::Internal);
        assert_eq!(
            rx_r_c.await.unwrap(),
            PeerReadResult::Err {
                code: PeerErrorCode::Internal
            }
        );
        assert_eq!(
            rx_w_c.await.unwrap(),
            PeerWriteResult::Err {
                code: PeerErrorCode::Ambiguous
            }
        );
        assert_eq!(pending.len(), 0);
    }

    #[tokio::test]
    async fn pending_peer_requests_register_read_with_limit_rejects_oversized_text() {
        let pending = PendingPeerRequests::default();
        let (rx_ok, _g_ok) = pending
            .register_read_with_limit("dev-b", "r-ok", 1024)
            .unwrap();
        assert!(pending.resolve_read(
            "dev-b",
            "r-ok",
            PeerReadResult::Ok {
                text: "x".repeat(1024),
                truncated: false,
                state: None,
            },
        ));
        assert!(matches!(
            rx_ok.await.unwrap(),
            PeerReadResult::Ok { ref text, .. } if text.len() == 1024
        ));

        let (rx_over, _g_over) = pending
            .register_read_with_limit("dev-b", "r-over", 1024)
            .unwrap();
        assert!(pending.resolve_read(
            "dev-b",
            "r-over",
            PeerReadResult::Ok {
                text: "x".repeat(1025),
                truncated: false,
                state: None,
            },
        ));
        assert_eq!(
            rx_over.await.unwrap(),
            PeerReadResult::Err {
                code: PeerErrorCode::BadRequest
            }
        );

        // StateSnapshot 上限 0：任意非空正文判 BadRequest，空正文放行。
        let (rx_snap_ok, _g_so) = pending
            .register_read_with_limit("dev-b", "r-snap-ok", 0)
            .unwrap();
        assert!(pending.resolve_read(
            "dev-b",
            "r-snap-ok",
            PeerReadResult::Ok {
                text: String::new(),
                truncated: false,
                state: None,
            },
        ));
        assert!(matches!(
            rx_snap_ok.await.unwrap(),
            PeerReadResult::Ok { ref text, .. } if text.is_empty()
        ));

        let (rx_snap_bad, _g_sb) = pending
            .register_read_with_limit("dev-b", "r-snap-bad", 0)
            .unwrap();
        assert!(pending.resolve_read(
            "dev-b",
            "r-snap-bad",
            PeerReadResult::Ok {
                text: "a".into(),
                truncated: false,
                state: None,
            },
        ));
        assert_eq!(
            rx_snap_bad.await.unwrap(),
            PeerReadResult::Err {
                code: PeerErrorCode::BadRequest
            }
        );
    }

    #[tokio::test]
    async fn generation_pinned_remote_bridge_enforces_pin_and_delegates_others() {
        struct MutableBridge {
            entries: FastMutex<Vec<RemoteAgentEntry>>,
            grant_snapshot: Option<TrackedGrantOriginSnapshot>,
            ops_called: FastMutex<Vec<&'static str>>,
        }

        #[async_trait]
        impl RemoteAgentBridge for MutableBridge {
            fn self_device_id(&self) -> Option<String> {
                Some("dev-self".into())
            }
            fn list_agents(&self, device_id: Option<&str>) -> Vec<RemoteAgentEntry> {
                self.entries
                    .lock()
                    .iter()
                    .filter(|e| device_id.is_none_or(|d| e.device_id == d))
                    .cloned()
                    .collect()
            }
            fn resolve_remote(&self, pane_id: &str, device_id: Option<&str>) -> TargetResolution {
                let found: Vec<_> = self
                    .entries
                    .lock()
                    .iter()
                    .filter(|e| e.pane_id == pane_id && device_id.is_none_or(|d| e.device_id == d))
                    .cloned()
                    .collect();
                match found.len() {
                    0 => TargetResolution::NotFound,
                    1 => TargetResolution::Remote(Box::new(found.into_iter().next().unwrap())),
                    _ => TargetResolution::Ambiguous {
                        candidates: found
                            .into_iter()
                            .map(|e| (e.device_id, e.device_name))
                            .collect(),
                    },
                }
            }
            async fn read_screen(
                &self,
                _: &RemoteAgentEntry,
                _: Option<u64>,
                _: bool,
            ) -> Result<RemoteReadOutput, PeerErrorCode> {
                self.ops_called.lock().push("read_screen");
                Ok(RemoteReadOutput {
                    text: "screen".into(),
                    truncated: false,
                })
            }
            async fn read_report(
                &self,
                _: &RemoteAgentEntry,
                _: Option<u64>,
                _: bool,
            ) -> Result<RemoteReadOutput, PeerErrorCode> {
                self.ops_called.lock().push("read_report");
                Ok(RemoteReadOutput {
                    text: "report".into(),
                    truncated: false,
                })
            }
            async fn write_input(
                &self,
                _: &RemoteAgentEntry,
                _: RemoteWriteInput,
            ) -> Result<RemoteWriteOutcome, PeerErrorCode> {
                self.ops_called.lock().push("write_input");
                Ok(RemoteWriteOutcome::Ok {
                    duplicate_warning: None,
                })
            }
            async fn answer_menu(
                &self,
                _: &RemoteAgentEntry,
                _: String,
                _: String,
            ) -> Result<(), PeerErrorCode> {
                self.ops_called.lock().push("answer_menu");
                Ok(())
            }
            async fn send_grant_decision(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
                _: bool,
            ) -> Result<(), String> {
                self.ops_called.lock().push("send_grant_decision");
                Ok(())
            }
            fn lookup_grant_origin(
                &self,
                device_id: &str,
                grant_id: &str,
            ) -> Option<TrackedGrantOriginSnapshot> {
                self.grant_snapshot
                    .as_ref()
                    .filter(|s| s.device_id == device_id && s.grant_id == grant_id)
                    .cloned()
            }
        }

        let pinned_entry = sample_entry("dev-b", "B 机", "pane-1");
        let other_entry = sample_entry("dev-b", "B 机", "pane-2");
        let snapshot = TrackedGrantOriginSnapshot {
            grant_id: "g-1".into(),
            device_id: "dev-b".into(),
            pane_id: "pane-1".into(),
            agent_id: "codex".into(),
            generation: "100:1".into(),
            origin: RemoteGrantOrigin::UnsupportedChannel,
        };
        let inner = Arc::new(MutableBridge {
            entries: FastMutex::new(vec![pinned_entry.clone(), other_entry.clone()]),
            grant_snapshot: Some(snapshot.clone()),
            ops_called: FastMutex::new(Vec::new()),
        });
        let bridge = GenerationPinnedRemoteBridge::new(
            inner.clone(),
            PinnedRemoteTarget {
                device_id: "dev-b".into(),
                pane_id: "pane-1".into(),
                agent_id: "codex".into(),
                generation: "100:1".into(),
            },
        );

        // 1) 正向基线：代际匹配时，列表、解析、读写与代理查询全部放行。
        assert_eq!(bridge.list_agents(None).len(), 2);
        assert!(matches!(
            bridge.resolve_remote("pane-1", Some("dev-b")),
            TargetResolution::Remote(ref e) if e.generation == "100:1"
        ));
        assert!(bridge.read_screen(&pinned_entry, None, true).await.is_ok());
        assert!(bridge.read_report(&pinned_entry, None, true).await.is_ok());
        assert!(bridge
            .write_input(
                &pinned_entry,
                RemoteWriteInput {
                    text: Some("hi".into()),
                    key: None,
                    submit: true,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::UnsupportedChannel,
                },
            )
            .await
            .is_ok());
        assert!(bridge
            .answer_menu(&pinned_entry, "1".into(), "wt".into())
            .await
            .is_ok());
        assert_eq!(bridge.lookup_grant_origin("dev-b", "g-1"), Some(snapshot));
        assert!(bridge
            .send_grant_decision("dev-b", "g-1", "pane-1", "codex", "100:1", true)
            .await
            .is_ok());
        assert_eq!(inner.ops_called.lock().len(), 5);

        // 2) 远端同 pane 换代（100:1 -> 100:2）：
        //    - list_agents 滤掉新实例、保留其他 pane
        //    - resolve_remote 返回 StaleInstance
        //    - 用旧 target 或新 target 调 4 个操作均返回 Err(StaleInstance) 且绝不穿透到 inner！
        inner.entries.lock()[0].generation = "100:2".into();
        let respawned = inner.entries.lock()[0].clone();

        let listed = bridge.list_agents(None);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].pane_id, "pane-2");
        assert_eq!(
            bridge.resolve_remote("pane-1", Some("dev-b")),
            TargetResolution::StaleInstance
        );
        for candidate in [&pinned_entry, &respawned] {
            assert_eq!(
                bridge.read_screen(candidate, None, true).await.unwrap_err(),
                PeerErrorCode::StaleInstance
            );
            assert_eq!(
                bridge.read_report(candidate, None, true).await.unwrap_err(),
                PeerErrorCode::StaleInstance
            );
            assert_eq!(
                bridge
                    .write_input(
                        candidate,
                        RemoteWriteInput {
                            text: Some("stale".into()),
                            key: None,
                            submit: true,
                            queue_on_grant: false,
                            origin: RemoteGrantOrigin::Desktop {
                                conversation_id: "c1".into()
                            },
                        },
                    )
                    .await
                    .unwrap_err(),
                PeerErrorCode::StaleInstance
            );
            assert_eq!(
                bridge
                    .answer_menu(candidate, "1".into(), "wt".into())
                    .await
                    .unwrap_err(),
                PeerErrorCode::StaleInstance
            );
        }
        assert_eq!(
            inner.ops_called.lock().len(),
            5,
            "换代失配不得调用底层 bridge"
        );

        // 3) 非钉死 pane（pane-2）仍正常工作。
        assert!(bridge.read_screen(&other_entry, None, true).await.is_ok());
        assert_eq!(inner.ops_called.lock().len(), 6);

        // 4) RemoteGrantOrigin::UnsupportedChannel JSON 往返正确。
        let origin_json = serde_json::to_value(RemoteGrantOrigin::UnsupportedChannel).unwrap();
        assert_eq!(
            origin_json,
            serde_json::json!({ "kind": "unsupported_channel" })
        );
        assert_eq!(
            serde_json::from_value::<RemoteGrantOrigin>(origin_json).unwrap(),
            RemoteGrantOrigin::UnsupportedChannel
        );
    }

    #[test]
    fn resolve_agent_target_without_device_id_fails_closed_for_pinned_target() {
        struct PinnedResolveStub {
            entries: FastMutex<Vec<RemoteAgentEntry>>,
            offline_devices: FastMutex<HashSet<String>>,
        }

        #[async_trait]
        impl RemoteAgentBridge for PinnedResolveStub {
            fn self_device_id(&self) -> Option<String> {
                Some("dev-self".into())
            }
            fn list_agents(&self, device_id: Option<&str>) -> Vec<RemoteAgentEntry> {
                let offline = self.offline_devices.lock();
                self.entries
                    .lock()
                    .iter()
                    .filter(|e| {
                        !offline.contains(&e.device_id)
                            && device_id.is_none_or(|d| e.device_id == d)
                    })
                    .cloned()
                    .collect()
            }
            fn resolve_remote(&self, pane_id: &str, device_id: Option<&str>) -> TargetResolution {
                if let Some(dev) = device_id {
                    if self.offline_devices.lock().contains(dev) {
                        return TargetResolution::DeviceOffline {
                            device_id: dev.to_owned(),
                        };
                    }
                }
                let found = self
                    .list_agents(device_id)
                    .into_iter()
                    .filter(|e| e.pane_id == pane_id)
                    .collect::<Vec<_>>();
                match found.len() {
                    0 => TargetResolution::NotFound,
                    1 => TargetResolution::Remote(Box::new(found.into_iter().next().unwrap())),
                    _ => TargetResolution::Ambiguous {
                        candidates: found
                            .into_iter()
                            .map(|e| (e.device_id, e.device_name))
                            .collect(),
                    },
                }
            }
            async fn read_screen(
                &self,
                _: &RemoteAgentEntry,
                _: Option<u64>,
                _: bool,
            ) -> Result<RemoteReadOutput, PeerErrorCode> {
                unreachable!()
            }
            async fn read_report(
                &self,
                _: &RemoteAgentEntry,
                _: Option<u64>,
                _: bool,
            ) -> Result<RemoteReadOutput, PeerErrorCode> {
                unreachable!()
            }
            async fn write_input(
                &self,
                _: &RemoteAgentEntry,
                _: RemoteWriteInput,
            ) -> Result<RemoteWriteOutcome, PeerErrorCode> {
                unreachable!()
            }
            async fn answer_menu(
                &self,
                _: &RemoteAgentEntry,
                _: String,
                _: String,
            ) -> Result<(), PeerErrorCode> {
                unreachable!()
            }
            async fn send_grant_decision(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
                _: bool,
            ) -> Result<(), String> {
                unreachable!()
            }
        }

        let dev_b_entry = sample_entry("dev-b", "B 机", "pane-1");
        let dev_c_entry = sample_entry("dev-c", "C 机", "pane-1");
        let inner = Arc::new(PinnedResolveStub {
            entries: FastMutex::new(vec![dev_b_entry.clone()]),
            offline_devices: FastMutex::new(HashSet::new()),
        });
        let pinned = GenerationPinnedRemoteBridge::new(
            inner.clone(),
            PinnedRemoteTarget {
                device_id: "dev-b".into(),
                pane_id: "pane-1".into(),
                agent_id: "codex".into(),
                generation: "100:1".into(),
            },
        );

        // 正向基线：未换代时 device_id=None 正常命中远端，非钉死 pane 正常路由本机
        assert!(matches!(
            resolve_agent_target("pane-1", None, false, Some(&pinned)),
            TargetResolution::Remote(ref e) if e.device_id == "dev-b" && e.generation == "100:1"
        ));
        assert_eq!(
            resolve_agent_target("pane-other", None, true, Some(&pinned)),
            TargetResolution::Local {
                pane_id: "pane-other".into()
            }
        );

        // (a) 钉死目标换代 + has_local=true -> 必须返回 StaleInstance，绝不静默落回 Local
        inner.entries.lock()[0].generation = "100:2".into();
        assert_eq!(
            resolve_agent_target("pane-1", None, true, Some(&pinned)),
            TargetResolution::StaleInstance
        );

        // (b) 钉死目标换代 + 竞争对端 dev-c 存在同 pane_id -> 必须返回 StaleInstance，绝不路由到 dev-c
        inner.entries.lock().push(dev_c_entry.clone());
        assert_eq!(
            resolve_agent_target("pane-1", None, false, Some(&pinned)),
            TargetResolution::StaleInstance
        );
        assert_eq!(
            resolve_agent_target("pane-1", None, true, Some(&pinned)),
            TargetResolution::StaleInstance
        );

        // (c) 钉死目标彻底消失（仅剩 dev-c 或本地）或 dev-b 离线 -> 均必须返回 StaleInstance
        inner.entries.lock().retain(|e| e.device_id != "dev-b");
        assert_eq!(
            resolve_agent_target("pane-1", None, true, Some(&pinned)),
            TargetResolution::StaleInstance
        );
        assert_eq!(
            resolve_agent_target("pane-1", None, false, Some(&pinned)),
            TargetResolution::StaleInstance
        );

        inner.entries.lock().push(dev_b_entry);
        inner.offline_devices.lock().insert("dev-b".into());
        assert_eq!(
            resolve_agent_target("pane-1", None, true, Some(&pinned)),
            TargetResolution::StaleInstance
        );
    }
}
