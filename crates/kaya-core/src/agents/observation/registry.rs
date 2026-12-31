//! 生命周期投影完全驻内存；不写 WorkStore，不产生 idle proof/Acceptance。
use super::{
    adapters::{
        capabilities, capability_for, capability_supported, classify_event_for, descriptor,
        EventRejection,
    },
    schema::*,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
const MAX_ACTIVE_BINDINGS: usize = 256;
const MAX_HISTORY_INSTANCES: usize = 256;
const MAX_HISTORY_EDGES: usize = 4096;
const MAX_INSTANCE_EDGES: usize = 128;
const MAX_SESSION_REFERENCES: usize = 128;
const HISTORY_TTL_MS: u64 = 15 * 60 * 1000;

struct Entry {
    descriptor: AdapterDescriptor,
    session: Option<String>,
    // 不淘汰 tombstone：迟到 SessionStart 不能把已经离开的主会话重新选回来。
    retired_sessions: BTreeSet<String>,
    // 未选中的 session/child 仅留固定事件元数据，不刷新主会话事实。
    unselected_sessions: BTreeMap<(Option<String>, Option<String>), (u64, ObservationEventKind)>,
    started: bool,
    execution_seen: bool,
    /// 当前回合已收到明确终局（TurnEnded/Interrupted/Failed）；迟到事件不得复活阶段。
    turn_finalized: bool,
    seen_turns: BTreeSet<String>,
    requests: BTreeMap<(String, String), PendingRequest>,
    resolved: BTreeSet<(String, String)>,
    background: BTreeSet<String>,
    ended_tasks: BTreeSet<String>,
    view: NativeObservation,
    /// 每能力独立证据；固定 11 项，Unsupported 由 descriptor 决定且不被事件改写。
    evidence: BTreeMap<ObservationCapability, CapabilityEvidence>,
    activity_at: Option<u64>,
    retired_at: Option<u64>,
    history: VecDeque<(u64, ObservationEventKind)>,
}
#[derive(Default)]
pub struct AgentObservationRegistry {
    entries: BTreeMap<String, Entry>,
}
impl AgentObservationRegistry {
    pub fn new() -> Self {
        Self::default()
    }
    /// 返回 `Ok(true)` 表示本次新建条目；调用方在首个 observe 失败时据此丢弃，
    /// 避免留下没有 `BoundInstance` 的孤立条目。
    pub fn register_binding(
        &mut self,
        key: &str,
        agent: &str,
        now_ms: u64,
    ) -> Result<bool, ObservationError> {
        let descriptor = descriptor(agent)?;
        let caps = capabilities(descriptor.agent_id.as_str())?;
        if key.is_empty() || key.len() > 256 {
            return Err(ObservationError::InvalidIdentifier);
        }
        self.prune(now_ms);
        if let Some(entry) = self.entries.get(key) {
            return if entry.descriptor == descriptor && entry.retired_at.is_none() {
                Ok(false)
            } else {
                Err(ObservationError::StaleBinding)
            };
        }
        if self
            .entries
            .values()
            .filter(|e| e.retired_at.is_none())
            .count()
            >= MAX_ACTIVE_BINDINGS
        {
            return Err(ObservationError::CapacityExceeded);
        }
        let evidence = initial_capability_evidence(descriptor.agent_id);
        self.entries.insert(
            key.to_owned(),
            Entry {
                descriptor,
                session: None,
                retired_sessions: BTreeSet::new(),
                unselected_sessions: BTreeMap::new(),
                started: false,
                execution_seen: false,
                turn_finalized: false,
                seen_turns: BTreeSet::new(),
                requests: BTreeMap::new(),
                resolved: BTreeSet::new(),
                background: BTreeSet::new(),
                ended_tasks: BTreeSet::new(),
                activity_at: None,
                retired_at: None,
                history: VecDeque::new(),
                evidence,
                view: NativeObservation {
                    schema_version: OBSERVATION_SCHEMA_VERSION,
                    activity: NativeActivity::Unknown,
                    last_turn_observation: TurnObservation::Unknown,
                    current_turn: None,
                    native_turn_id: None,
                    pending_requests: vec![],
                    background_tasks: vec![],
                    background_completeness: BackgroundCompleteness::Unknown,
                    observation_health: ObservationHealth::AwaitingEvent,
                    capabilities: caps,
                    capability_evidence: BTreeMap::new(),
                    observed_at_ms: None,
                    source: ObservationSource::NativeHook,
                    confidence: ObservationConfidence::Observed,
                    tool_failure_count: 0,
                },
            },
        );
        Ok(true)
    }
    /// 丢弃本次新建、尚无任何已接受事件的条目；释放活跃容量。
    pub fn discard_binding(&mut self, key: &str) {
        self.entries.remove(key);
    }
    pub fn observe(
        &mut self,
        key: &str,
        event: ObservationEvent,
        now_ms: u64,
    ) -> Result<NativeObservation, ObservationError> {
        self.observe_applied(key, event, now_ms)
            .map(|(view, _)| view)
    }

    /// 只报告 reducer 真正应用于当前所选会话的语义边沿。
    pub fn observe_applied(
        &mut self,
        key: &str,
        event: ObservationEvent,
        now_ms: u64,
    ) -> Result<(NativeObservation, Option<ObservationEventKind>), ObservationError> {
        let e = self
            .entries
            .get_mut(key)
            .ok_or(ObservationError::UnknownBinding)?;
        if e.retired_at.is_some() {
            return Err(ObservationError::StaleBinding);
        }
        match classify_event_for(&e.descriptor, &event) {
            Ok(()) => {}
            // 契约 / 协议维度不一致保持既有拒绝语义，绝不降级单个能力。
            Err(EventRejection::Contract) => return Err(ObservationError::InvalidPayload),
            // 契约相符但字段非法：只拒绝该 kind 对应能力，通道与绑定保持可用。
            Err(EventRejection::Field(error)) => {
                reject_capability_evidence(e, event.kind, error);
                return Err(ObservationError::CapabilityRejected);
            }
        }
        let applied = if select_session(e, &event, now_ms)? {
            let applied = reduce(e, &event, now_ms)?;
            if e.session.is_some()
                && e.session == event.native_session_id
                && (event.native_turn_id.is_none()
                    || (e.started && e.view.native_turn_id == event.native_turn_id))
            {
                applied
            } else {
                None
            }
        } else {
            None
        };
        // 合法契约事件（含未选中会话）都只把自身能力记为 Observed。
        mark_capability_observed(e, capability_for(event.kind), now_ms);
        e.history.push_back((now_ms, event.kind));
        while e.history.len() > MAX_INSTANCE_EDGES {
            e.history.pop_front();
        }
        self.prune(now_ms);
        self.snapshot(key, now_ms)
            .map(|view| (view, applied))
            .ok_or(ObservationError::UnknownBinding)
    }
    /// 结构可读但字段非法的事件：只完成绑定并降级该 kind 的能力，绝不全局降级。
    pub fn reject_invalid_event(
        &mut self,
        key: &str,
        kind: ObservationEventKind,
        error: ObservationError,
    ) -> Result<(), ObservationError> {
        let e = self
            .entries
            .get_mut(key)
            .ok_or(ObservationError::UnknownBinding)?;
        if e.retired_at.is_some() {
            return Err(ObservationError::StaleBinding);
        }
        reject_capability_evidence(e, kind, error);
        Ok(())
    }
    /// 新 compatibility epoch：supported 项回到 Unverified，Unsupported 保持不变，
    /// 不沿用旧版本证据。
    pub fn reset_capability_evidence(&mut self, key: &str) {
        let Some(e) = self.entries.get_mut(key) else {
            return;
        };
        for evidence in e.evidence.values_mut() {
            if evidence.state == CapabilityState::Unsupported {
                continue;
            }
            evidence.state = CapabilityState::Unverified;
            evidence.last_observed_at_ms = None;
            evidence.reason_code = None;
        }
    }
    pub fn capability_evidence(
        &self,
        key: &str,
    ) -> Option<&BTreeMap<ObservationCapability, CapabilityEvidence>> {
        self.entries.get(key).map(|e| &e.evidence)
    }
    pub fn snapshot(&self, key: &str, now_ms: u64) -> Option<NativeObservation> {
        let e = self.entries.get(key)?;
        if e.retired_at
            .is_some_and(|at| now_ms.saturating_sub(at) > HISTORY_TTL_MS)
        {
            return None;
        }
        let mut view = e.view.clone();
        view.pending_requests = e.requests.values().cloned().collect();
        view.background_tasks = e.background.iter().cloned().collect();
        view.capability_evidence = e
            .evidence
            .values()
            .map(|evidence| {
                (
                    evidence.capability,
                    CapabilityEvidenceWire {
                        state: evidence.state,
                        last_observed_at_ms: evidence.last_observed_at_ms,
                        reason_code: evidence.reason_code.map(str::to_owned),
                    },
                )
            })
            .collect();
        if e.retired_at.is_some() {
            view.activity = NativeActivity::Unknown;
            // 已退役实例不得再声称「仍在执行中」。
            view.current_turn = None;
            view.observation_health = ObservationHealth::Unbound;
        } else if e
            .activity_at
            .is_some_and(|at| now_ms.saturating_sub(at) > view.capabilities.activity_ttl_ms)
        {
            view.activity = NativeActivity::Unknown;
            // 陈旧证据不得续用旧阶段；心跳 / 新事件到达后重新证明。
            view.current_turn = None;
            if view.observation_health != ObservationHealth::Degraded {
                view.observation_health = ObservationHealth::Stale;
            }
            for request in &mut view.pending_requests {
                if request.state != PendingState::Resolved {
                    request.state = PendingState::Unknown;
                }
            }
        }
        Some(view)
    }
    pub fn mark_degraded(&mut self, key: &str) {
        if let Some(entry) = self.entries.get_mut(key) {
            degrade(entry);
        }
    }
    pub fn snapshots(&self, now_ms: u64) -> Vec<(String, NativeObservation)> {
        self.entries
            .keys()
            .filter_map(|key| self.snapshot(key, now_ms).map(|v| (key.clone(), v)))
            .collect()
    }
    pub fn retire(&mut self, key: &str, now_ms: u64) {
        if let Some(e) = self.entries.get_mut(key) {
            e.retired_at = Some(now_ms);
        }
        self.prune(now_ms);
    }
    fn prune(&mut self, now_ms: u64) {
        self.entries.retain(|_, e| {
            !e.retired_at
                .is_some_and(|at| now_ms.saturating_sub(at) > HISTORY_TTL_MS)
        });
        while self
            .entries
            .values()
            .filter(|e| e.retired_at.is_some())
            .count()
            > MAX_HISTORY_INSTANCES
        {
            let oldest = self
                .entries
                .iter()
                .filter_map(|(k, e)| e.retired_at.map(|at| (k.clone(), at)))
                .min_by_key(|(_, at)| *at)
                .map(|(k, _)| k);
            if let Some(k) = oldest {
                self.entries.remove(&k);
            } else {
                break;
            }
        }
        while self
            .entries
            .values()
            .map(|e| e.history.len())
            .sum::<usize>()
            > MAX_HISTORY_EDGES
        {
            let oldest = self
                .entries
                .iter()
                .filter(|(_, e)| !e.history.is_empty())
                .min_by_key(|(_, e)| (e.retired_at.is_none(), e.history.front().unwrap().0))
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                self.entries.get_mut(&k).unwrap().history.pop_front();
            } else {
                break;
            }
        }
    }
}
/// true 才能归入主投影；其他 session 独立记录，绝不按接收时间猜主从关系。
fn select_session(
    e: &mut Entry,
    event: &ObservationEvent,
    now: u64,
) -> Result<bool, ObservationError> {
    if event
        .native_session_id
        .as_ref()
        .is_some_and(|session| e.retired_sessions.contains(session))
    {
        return Err(ObservationError::StaleBinding);
    }
    let child = event.child_session
        || (event.native_task_id.is_some()
            && !matches!(
                event.kind,
                ObservationEventKind::BackgroundStarted | ObservationEventKind::BackgroundEnded
            ))
        || event.session_start_reason == Some(SessionStartReason::Fork);
    let explicit_selection = !child
        && matches!(
            event.session_start_reason,
            Some(SessionStartReason::Clear | SessionStartReason::Resume)
        );
    let known_unselected = e
        .unselected_sessions
        .keys()
        .any(|(session, _)| session == &event.native_session_id);
    let may_select = !child && (explicit_selection || (e.session.is_none() && !known_unselected));
    if !child && e.session == event.native_session_id {
        return Ok(true);
    }
    if may_select {
        let Some(next_session) = &event.native_session_id else {
            return record_unselected(e, event, now);
        };
        if !known_unselected && session_reference_count(e) >= MAX_SESSION_REFERENCES {
            degrade(e);
            return Err(ObservationError::CapacityExceeded);
        }
        if let Some(previous) = e.session.replace(next_session.clone()) {
            e.retired_sessions.insert(previous);
            // 已观察到但未选中的旧分支也不能凭迟到 source 夺回主投影。
            for (session, _) in e.unselected_sessions.keys() {
                if let Some(session) = session {
                    if session != next_session {
                        e.retired_sessions.insert(session.clone());
                    }
                }
            }
            reset_session_facts(e);
        }
        e.unselected_sessions.clear();
        return Ok(true);
    }
    record_unselected(e, event, now)
}
fn session_reference_count(e: &Entry) -> usize {
    usize::from(e.session.is_some()) + e.retired_sessions.len() + e.unselected_sessions.len()
}
fn record_unselected(
    e: &mut Entry,
    event: &ObservationEvent,
    now: u64,
) -> Result<bool, ObservationError> {
    degrade(e);
    let key = (
        event.native_session_id.clone(),
        event.native_task_id.clone(),
    );
    if !e.unselected_sessions.contains_key(&key)
        && session_reference_count(e) >= MAX_SESSION_REFERENCES
    {
        return Err(ObservationError::CapacityExceeded);
    }
    e.unselected_sessions.insert(key, (now, event.kind));
    Ok(false)
}
fn reset_session_facts(e: &mut Entry) {
    e.started = false;
    e.execution_seen = false;
    e.turn_finalized = false;
    e.seen_turns.clear();
    e.requests.clear();
    e.resolved.clear();
    e.background.clear();
    e.ended_tasks.clear();
    e.activity_at = None;
    e.view.activity = NativeActivity::Unknown;
    e.view.last_turn_observation = TurnObservation::Unknown;
    e.view.current_turn = None;
    e.view.native_turn_id = None;
    e.view.tool_failure_count = 0;
    e.view.background_completeness = BackgroundCompleteness::Unknown;
    if e.view.observation_health != ObservationHealth::Degraded {
        e.view.observation_health = ObservationHealth::AwaitingEvent;
    }
}
fn degrade(e: &mut Entry) {
    e.view.observation_health = ObservationHealth::Degraded;
}
/// supported 以 descriptor 白名单为唯一来源：Unsupported 恒为 Unsupported。
fn initial_capability_evidence(
    agent: AgentId,
) -> BTreeMap<ObservationCapability, CapabilityEvidence> {
    ObservationCapability::ALL
        .into_iter()
        .map(|capability| {
            let supported = capability_supported(agent, capability);
            (
                capability,
                CapabilityEvidence {
                    capability,
                    state: if supported {
                        CapabilityState::Unverified
                    } else {
                        CapabilityState::Unsupported
                    },
                    last_observed_at_ms: None,
                    reason_code: (!supported).then_some(CAPABILITY_REASON_UNSUPPORTED),
                },
            )
        })
        .collect()
}
fn capability_reason(error: ObservationError) -> &'static str {
    match error {
        ObservationError::InvalidIdentifier => CAPABILITY_REASON_INVALID_IDENTIFIER,
        ObservationError::InvalidPayload => CAPABILITY_REASON_INVALID_PAYLOAD,
        ObservationError::InputTooLarge | ObservationError::EventTooLarge => {
            CAPABILITY_REASON_TOO_LARGE
        }
        _ => CAPABILITY_REASON_REJECTED,
    }
}
fn mark_capability_observed(e: &mut Entry, capability: ObservationCapability, now: u64) {
    let Some(evidence) = e.evidence.get_mut(&capability) else {
        return;
    };
    if evidence.state == CapabilityState::Unsupported {
        return;
    }
    evidence.state = CapabilityState::Observed;
    evidence.last_observed_at_ms = Some(now);
    evidence.reason_code = None;
}
fn reject_capability_evidence(e: &mut Entry, kind: ObservationEventKind, error: ObservationError) {
    let Some(evidence) = e.evidence.get_mut(&capability_for(kind)) else {
        return;
    };
    if evidence.state == CapabilityState::Unsupported {
        return;
    }
    evidence.state = CapabilityState::Degraded;
    evidence.reason_code = Some(capability_reason(error));
}
fn activity(e: &mut Entry, next: NativeActivity, now: u64) {
    let conflict = matches!(
        (e.view.activity, next),
        (
            NativeActivity::Idle,
            NativeActivity::Running | NativeActivity::Retrying
        ) | (
            NativeActivity::Running | NativeActivity::Retrying,
            NativeActivity::Idle
        )
    );
    e.view.activity = if conflict && !e.view.capabilities.native_ordering {
        degrade(e);
        NativeActivity::Unknown
    } else {
        next
    };
    e.activity_at = Some(now);
    if matches!(next, NativeActivity::Running | NativeActivity::Retrying)
        && e.view.last_turn_observation == TurnObservation::StopCandidate
    {
        e.view.last_turn_observation = TurnObservation::Unknown;
    }
}
fn reduce(
    e: &mut Entry,
    event: &ObservationEvent,
    now: u64,
) -> Result<Option<ObservationEventKind>, ObservationError> {
    use ObservationEventKind::*;
    let mut applied = None;
    e.view.observed_at_ms = Some(now);
    if e.view.observation_health == ObservationHealth::AwaitingEvent {
        e.view.observation_health = ObservationHealth::Observed;
    }
    if matches!(event.kind, PromptSubmitted | TurnStarted) {
        if let Some(turn) = &event.native_turn_id {
            if e.view.native_turn_id.as_ref() != Some(turn) && e.seen_turns.contains(turn) {
                return Ok(None);
            }
            if e.view.native_turn_id.as_ref() == Some(turn) && e.started {
                if event.kind == TurnStarted && !e.execution_seen {
                    e.execution_seen = true;
                    activity(e, NativeActivity::Running, now);
                    if !e.turn_finalized {
                        e.view.current_turn = Some(NativeTurnState::Running);
                        if e.view.activity == NativeActivity::Running {
                            applied = Some(TurnStarted);
                        }
                    }
                }
                return Ok(applied);
            }
            if e.seen_turns.len() >= MAX_INSTANCE_EDGES {
                degrade(e);
                return Err(ObservationError::CapacityExceeded);
            }
            e.seen_turns.insert(turn.clone());
        } else if e.started {
            degrade(e);
            e.view.last_turn_observation = TurnObservation::Unknown;
            return Ok(None);
        }
        e.started = true;
        e.execution_seen = event.kind == TurnStarted;
        e.turn_finalized = false;
        e.view.native_turn_id = event.native_turn_id.clone();
        e.view.last_turn_observation = TurnObservation::Unknown;
        e.requests.clear();
        e.resolved.clear();
        e.view.activity = NativeActivity::Unknown;
        e.activity_at = Some(now);
        // Prompt 只表示已提交；只有 TurnStarted 才是明确执行证据。
        e.view.current_turn = Some(if event.kind == TurnStarted {
            NativeTurnState::Running
        } else {
            NativeTurnState::Submitted
        });
        if event.kind == TurnStarted {
            activity(e, NativeActivity::Running, now);
            if e.view.activity == NativeActivity::Running {
                applied = Some(TurnStarted);
            }
        }
        return Ok(applied);
    }
    // 明确旧 turn 只能留在历史；冷终局不据接收时间创建当前 turn。
    if event.native_turn_id.is_some() && event.native_turn_id != e.view.native_turn_id && e.started
    {
        return Ok(None);
    }
    let same_turn = e.started && event.native_turn_id == e.view.native_turn_id;
    match event.kind {
        ToolStarted | ToolEnded | ActivityRunning => {
            e.execution_seen = true;
            activity(e, NativeActivity::Running, now);
            if event.kind == ActivityRunning
                && !e.turn_finalized
                && e.view.activity == NativeActivity::Running
            {
                applied = Some(ActivityRunning);
            }
            // 明确终局后的迟到 / 重复事件只推进旧 activity，不复活当前阶段。
            if !e.turn_finalized && matches!(event.kind, ToolStarted | ActivityRunning) {
                // ActivityRunning（如 OpenCode busy）自带执行语义；工具事件必须先有已提交回合。
                if event.kind == ActivityRunning || e.started {
                    e.view.current_turn = Some(NativeTurnState::Running);
                }
            }
        }
        ActivityRetrying => {
            // 重试属于「仍在执行」，但不属于 brief 列出的明确执行证据（TurnStarted /
            // ToolStarted / ActivityRunning）。这里刻意不改 current_turn，也不为了对称
            // 伪造 Running：已有 Running 保持，缺失仍保持缺失。
            activity(e, NativeActivity::Retrying, now);
            if !e.turn_finalized && e.view.activity == NativeActivity::Retrying {
                applied = Some(ActivityRetrying);
            }
        }
        ActivityIdle => {
            if e.started || e.activity_at.is_some() {
                activity(e, NativeActivity::Idle, now);
                if e.view.activity == NativeActivity::Idle {
                    applied = Some(ActivityIdle);
                }
            }
            // 原生 idle 表示当前没有执行中的回合；不推断任何完成结论。
            e.view.current_turn = None;
        }
        ToolFailed => {
            e.view.tool_failure_count = e.view.tool_failure_count.saturating_add(1);
        }
        StopCandidate | TurnEnded | TurnInterrupted | TurnFailed if same_turn => {
            e.execution_seen = true;
            let next = match event.kind {
                StopCandidate => TurnObservation::StopCandidate,
                TurnEnded => TurnObservation::EndedReported,
                TurnInterrupted => TurnObservation::InterruptedReported,
                _ => TurnObservation::FailedReported,
            };
            let previous = e.view.last_turn_observation;
            let was_finalized = e.turn_finalized;
            if matches!(
                previous,
                TurnObservation::InterruptedReported | TurnObservation::FailedReported
            ) {
                if matches!(
                    next,
                    TurnObservation::InterruptedReported | TurnObservation::FailedReported
                ) && next != previous
                {
                    e.view.last_turn_observation = TurnObservation::Unknown;
                    degrade(e);
                }
            } else {
                e.view.last_turn_observation = next;
            }
            if !was_finalized
                && event.native_turn_id.is_some()
                && previous != next
                && e.view.last_turn_observation == next
            {
                applied = Some(event.kind);
            }
            // 当前阶段立即结束；Stop 是候选（后续同回合新活动可再证明 running），
            // 明确终局则冻结本回合，迟到事件不得复活。
            e.view.current_turn = None;
            if event.kind != StopCandidate {
                e.turn_finalized = true;
            }
        }
        // 无回合身份的终局（如 OpenCode session.error）：只撤销当前活动主张，
        // 不改旧终局词表，也不冻结下一回合（它没有 Prompt 可重置冻结位）。
        // 没有回合身份就没有顺序证明：这里既不是冻结，也不是完成证明；
        // `current_turn` 因此永远不得用于 Acceptance 或 Claim 释放。
        StopCandidate | TurnEnded | TurnInterrupted | TurnFailed => {
            e.view.current_turn = None;
        }
        PermissionRequested | PermissionResolved | InputRequested | InputResolved => {
            let kind = if matches!(event.kind, PermissionRequested | PermissionResolved) {
                PendingKind::Permission
            } else {
                PendingKind::Input
            };
            let resolving = matches!(event.kind, PermissionResolved | InputResolved);
            // 明确归属于已终局回合的迟到新请求不是当前等待；resolution 仍按
            // 既有逻辑登记 tombstone，无 turn ID 的歧义请求也沿用原有保守语义。
            if !resolving && e.turn_finalized && same_turn && event.native_turn_id.is_some() {
                return Ok(None);
            }
            let Some(id) = &event.native_request_id else {
                let key = (format!("{kind:?}"), String::new());
                if e.requests.len() >= MAX_PENDING_REQUESTS && !e.requests.contains_key(&key) {
                    degrade(e);
                    return Err(ObservationError::CapacityExceeded);
                }
                e.requests.insert(
                    key,
                    PendingRequest {
                        kind,
                        native_request_id: None,
                        state: PendingState::Unknown,
                    },
                );
                degrade(e);
                return Ok(None);
            };
            let key = (format!("{kind:?}"), id.clone());
            if resolving {
                if e.resolved.len() >= MAX_PENDING_REQUESTS && !e.resolved.contains(&key) {
                    degrade(e);
                    return Err(ObservationError::CapacityExceeded);
                }
                e.resolved.insert(key.clone());
                if let Some(p) = e.requests.get_mut(&key) {
                    p.state = PendingState::Resolved;
                }
            } else if !e.resolved.contains(&key) {
                if e.requests.len() >= MAX_PENDING_REQUESTS && !e.requests.contains_key(&key) {
                    degrade(e);
                    return Err(ObservationError::CapacityExceeded);
                }
                let confirmed = event.agent == AgentId::OpenCode;
                let previous = e.requests.get(&key).cloned();
                e.requests.insert(
                    key.clone(),
                    PendingRequest {
                        kind,
                        native_request_id: Some(id.clone()),
                        state: if confirmed {
                            PendingState::ConfirmedPending
                        } else {
                            PendingState::ReportedPending
                        },
                    },
                );
                if previous.as_ref() != e.requests.get(&key) {
                    applied = Some(event.kind);
                }
                if confirmed {
                    activity(
                        e,
                        if kind == PendingKind::Permission {
                            NativeActivity::WaitingPermission
                        } else {
                            NativeActivity::WaitingInput
                        },
                        now,
                    );
                }
            }
        }
        BackgroundStarted | BackgroundEnded => {
            let Some(id) = &event.native_task_id else {
                e.view.background_completeness = BackgroundCompleteness::Unknown;
                degrade(e);
                return Ok(None);
            };
            if event.kind == BackgroundEnded {
                if e.ended_tasks.len() >= MAX_BACKGROUND_TASKS && !e.ended_tasks.contains(id) {
                    degrade(e);
                    return Err(ObservationError::CapacityExceeded);
                }
                e.ended_tasks.insert(id.clone());
                e.background.remove(id);
            } else if !e.ended_tasks.contains(id) {
                if e.background.len() >= MAX_BACKGROUND_TASKS && !e.background.contains(id) {
                    degrade(e);
                    return Err(ObservationError::CapacityExceeded);
                }
                e.background.insert(id.clone());
            }
            e.view.background_completeness = BackgroundCompleteness::Partial;
        }
        SessionEnded => {
            e.view.activity = NativeActivity::Unknown;
            e.view.observation_health = ObservationHealth::Unbound;
            e.view.current_turn = None;
            e.turn_finalized = true;
        }
        _ => {}
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::observation::adapters::ADAPTER_SCHEMA_V2;
    use crate::agents::observation::normalize;
    use serde_json::json;
    fn event(name: &str, turn: &str, request: Option<&str>) -> ObservationEvent {
        normalize("codex", ADAPTER_SCHEMA_V2,&json!({"hook_event_name":name,"session_id":"session-1","turn_id":turn,"request_id":request})).unwrap()
    }
    fn registry() -> AgentObservationRegistry {
        let mut r = AgentObservationRegistry::new();
        r.register_binding("binding-1", "codex", 0).unwrap();
        r
    }
    fn kimi_registry() -> AgentObservationRegistry {
        let mut r = AgentObservationRegistry::new();
        r.register_binding("kimi", "kimi-code", 0).unwrap();
        r
    }
    fn kimi_event(name: &str, turn: &str) -> ObservationEvent {
        normalize(
            "kimi-code",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":name,"session_id":"session-1","turn_id":turn}),
        )
        .unwrap()
    }
    /// 结构可读但 request id 形状非法：`/` 不属于原生 ID 字符集。
    fn kimi_invalid_permission_result() -> ObservationEvent {
        serde_json::from_value(json!({
            "schema_version": 2,
            "agent": "kimi-code",
            "adapter_schema": ADAPTER_SCHEMA_V2,
            "contract_revision": 1,
            "kind": "permission_resolved",
            "native_session_id": "session-1",
            "native_request_id": "/Users/secret"
        }))
        .unwrap()
    }
    fn capability(
        r: &AgentObservationRegistry,
        key: &str,
        capability: ObservationCapability,
    ) -> CapabilityEvidence {
        *r.capability_evidence(key)
            .expect("绑定必须有证据表")
            .get(&capability)
            .expect("11 类能力都必须有记录")
    }
    fn claude_event(
        name: &str,
        session: &str,
        turn: Option<&str>,
        source: Option<&str>,
    ) -> ObservationEvent {
        normalize(
            "claude-code",
            ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":name,"session_id":session,"turn_id":turn,"source":source}),
        )
        .unwrap()
    }
    fn claude_registry() -> AgentObservationRegistry {
        let mut r = AgentObservationRegistry::new();
        r.register_binding("claude", "claude-code", 0).unwrap();
        r
    }
    #[test]
    fn applied_native_events_only_follow_the_selected_reducer_field() {
        use ObservationEventKind::*;
        let mut r = kimi_registry();
        let event = |name: &str, turn: &str| {
            normalize(
                "kimi-code",
                ADAPTER_SCHEMA_V2,
                &json!({"hook_event_name":name,"session_id":"session-1","turn_id":turn}),
            )
            .unwrap()
        };
        assert_eq!(
            r.observe_applied("kimi", event("TurnStarted", "turn-1"), 1)
                .unwrap()
                .1,
            Some(TurnStarted)
        );
        assert_eq!(
            r.observe_applied("kimi", event("TurnStarted", "turn-1"), 2)
                .unwrap()
                .1,
            None
        );
        assert_eq!(
            r.observe_applied("kimi", event("Interrupt", "old-turn"), 3)
                .unwrap()
                .1,
            None
        );
        assert_eq!(
            r.observe_applied("kimi", event("Interrupt", "turn-1"), 4)
                .unwrap()
                .1,
            Some(TurnInterrupted)
        );
        assert_eq!(
            r.observe_applied("kimi", event("Interrupt", "turn-1"), 5)
                .unwrap()
                .1,
            None
        );
        assert_eq!(
            r.observe_applied("kimi", event("StopFailure", "turn-1"), 6)
                .unwrap()
                .1,
            None
        );
        // 拒绝向旧终局补活动边沿，但保留原 reducer 自身的历史/冲突语义。
        assert_eq!(
            r.observe_applied("kimi", event("TurnStarted", "turn-1"), 7)
                .unwrap()
                .1,
            None
        );

        let mut c = claude_registry();
        let start = claude_event("UserPromptSubmit", "main", Some("turn-a"), None);
        c.observe_applied("claude", start, 1).unwrap();
        let mut child = claude_event("PermissionRequest", "child", Some("turn-a"), None);
        child.child_session = true;
        child.native_request_id = Some("req-child".into());
        assert_eq!(c.observe_applied("claude", child, 2).unwrap().1, None);
        let mut request = claude_event("PermissionRequest", "main", Some("turn-a"), None);
        request.native_request_id = Some("req-main".into());
        assert_eq!(
            c.observe_applied("claude", request.clone(), 3).unwrap().1,
            Some(PermissionRequested)
        );
        assert_eq!(c.observe_applied("claude", request, 4).unwrap().1, None);
        let mut unknown = claude_event("PermissionRequest", "main", Some("turn-a"), None);
        unknown.native_request_id = None;
        assert_eq!(c.observe_applied("claude", unknown, 5).unwrap().1, None);
    }

    #[test]
    fn explicit_finalized_turn_request_is_not_current_pending_but_no_id_remains_conservative() {
        use ObservationEventKind::*;
        let mut r = kimi_registry();
        let event = |name: &str| {
            normalize("kimi-code", ADAPTER_SCHEMA_V2,
            &json!({"hook_event_name":name,"session_id":"session-1","turn_id":"turn-1","request_id":"request-1"})).unwrap()
        };
        r.observe_applied("kimi", event("TurnStarted"), 1).unwrap();
        r.observe_applied("kimi", event("Interrupt"), 2).unwrap();
        let (view, applied) = r
            .observe_applied("kimi", event("PermissionRequest"), 3)
            .unwrap();
        assert_eq!(applied, None);
        assert!(
            view.pending_requests.is_empty(),
            "明确终局后的旧请求不能进入当前 pending"
        );
        let (view, applied) = r
            .observe_applied("kimi", event("PermissionResult"), 4)
            .unwrap();
        assert_eq!(applied, None);
        assert!(
            view.pending_requests.is_empty(),
            "允许迟到 resolution 留下 tombstone"
        );
        let mut ambiguous = event("PermissionRequest");
        ambiguous.native_turn_id = None;
        ambiguous.native_request_id = Some("request-2".into());
        let (view, applied) = r.observe_applied("kimi", ambiguous, 5).unwrap();
        assert_eq!(
            applied,
            Some(PermissionRequested),
            "无回合 ID 维持现有保守会话规则"
        );
        assert_eq!(view.pending_requests.len(), 1);
    }

    #[test]
    fn accepted_session_scoped_retry_still_emits_repeated_activity_evidence() {
        use ObservationEventKind::*;
        let mut r = AgentObservationRegistry::new();
        r.register_binding("open", "opencode", 0).unwrap();
        let retry = || {
            normalize("opencode", ADAPTER_SCHEMA_V2,
            &json!({"type":"session.status","properties":{"sessionID":"s","status":{"type":"retry"}}})).unwrap()
        };
        assert_eq!(
            r.observe_applied("open", retry(), 1).unwrap().1,
            Some(ActivityRetrying)
        );
        assert_eq!(
            r.observe_applied("open", retry(), 2).unwrap().1,
            Some(ActivityRetrying)
        );
        let mut child = retry();
        child.native_session_id = Some("other".into());
        assert_eq!(r.observe_applied("open", child, 3).unwrap().1, None);
    }

    #[test]
    fn clear_in_same_native_cli_retires_old_session_and_resets_only_observation_facts() {
        let mut r = claude_registry();
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "session-a", Some("turn-1"), None),
            1,
        )
        .unwrap();
        let mut pending = claude_event("PermissionRequest", "session-a", Some("turn-1"), None);
        pending.native_request_id = Some("request-1".into());
        r.observe("claude", pending, 2).unwrap();
        let mut background = claude_event("SubagentStart", "session-a", Some("turn-1"), None);
        background.native_task_id = Some("task-1".into());
        r.observe("claude", background, 3).unwrap();
        r.observe(
            "claude",
            claude_event("Stop", "session-a", Some("turn-1"), None),
            4,
        )
        .unwrap();
        let next = r
            .observe(
                "claude",
                claude_event("SessionStart", "session-b", None, Some("clear")),
                5,
            )
            .unwrap();
        assert_eq!(next.activity, NativeActivity::Unknown);
        assert_eq!(next.last_turn_observation, TurnObservation::Unknown);
        assert!(next.native_turn_id.is_none());
        assert!(next.pending_requests.is_empty());
        assert!(next.background_tasks.is_empty());
        assert_eq!(
            next.background_completeness,
            BackgroundCompleteness::Unknown
        );
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "session-b", Some("turn-1"), None),
            6,
        )
        .unwrap();
        assert_eq!(
            r.observe(
                "claude",
                claude_event("Stop", "session-b", Some("turn-1"), None),
                7
            )
            .unwrap()
            .last_turn_observation,
            TurnObservation::StopCandidate
        );
    }
    #[test]
    fn late_retired_session_start_cannot_rollback_current_primary_or_reopen_requests() {
        let mut r = claude_registry();
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "session-a", Some("turn-a"), None),
            1,
        )
        .unwrap();
        r.observe(
            "claude",
            claude_event("SessionStart", "session-b", None, Some("clear")),
            2,
        )
        .unwrap();
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "session-b", Some("turn-b"), None),
            3,
        )
        .unwrap();
        for source in ["clear", "resume"] {
            assert_eq!(
                r.observe(
                    "claude",
                    claude_event("SessionStart", "session-a", None, Some(source)),
                    4
                ),
                Err(ObservationError::StaleBinding)
            );
        }
        assert_eq!(
            r.snapshot("claude", 4).unwrap().native_turn_id.as_deref(),
            Some("turn-b")
        );
        assert!(r
            .observe(
                "claude",
                claude_event("PermissionRequest", "session-a", Some("turn-a"), None),
                5
            )
            .is_err());
        assert!(r.snapshot("claude", 5).unwrap().pending_requests.is_empty());
    }
    #[test]
    fn unknown_or_child_session_does_not_replace_primary_and_reports_gap() {
        let mut r = claude_registry();
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "primary", Some("turn-main"), None),
            1,
        )
        .unwrap();
        for source in [None, Some("fork"), Some("startup")] {
            assert!(r
                .observe(
                    "claude",
                    claude_event("SessionStart", "other", None, source),
                    2
                )
                .is_ok());
            let view = r.snapshot("claude", 2).unwrap();
            assert_eq!(view.native_turn_id.as_deref(), Some("turn-main"));
            assert_eq!(view.observation_health, ObservationHealth::Degraded);
        }
        let child=normalize("claude-code", ADAPTER_SCHEMA_V2,&json!({"hook_event_name":"SessionStart","session_id":"child","source":"clear","agent_id":"child-1"})).unwrap();
        assert!(r.observe("claude", child, 3).is_ok());
        assert_eq!(
            r.observe(
                "claude",
                claude_event("Stop", "primary", Some("turn-main"), None),
                4
            )
            .unwrap()
            .last_turn_observation,
            TurnObservation::StopCandidate
        );
    }
    #[test]
    fn child_hooks_with_shared_session_id_do_not_stop_the_primary_turn() {
        let mut r = claude_registry();
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "primary", Some("main-turn"), None),
            1,
        )
        .unwrap();
        let child=normalize("claude-code", ADAPTER_SCHEMA_V2,&json!({"hook_event_name":"Stop","session_id":"primary","turn_id":"main-turn","agent_id":"child-1"})).unwrap();
        let view = r.observe("claude", child, 2).unwrap();
        assert_eq!(view.last_turn_observation, TurnObservation::Unknown);
        assert_eq!(view.observed_at_ms, Some(1));
        assert_eq!(view.observation_health, ObservationHealth::Degraded);
    }
    #[test]
    fn unselected_sessions_are_bounded_and_never_refresh_the_primary_fact() {
        let mut r = claude_registry();
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "primary", Some("main-turn"), None),
            1,
        )
        .unwrap();
        for n in 0..127 {
            r.observe(
                "claude",
                claude_event("PreToolUse", &format!("child-{n}"), None, None),
                2,
            )
            .unwrap();
        }
        assert_eq!(
            r.observe(
                "claude",
                claude_event("PreToolUse", "overflow", None, None),
                3
            ),
            Err(ObservationError::CapacityExceeded)
        );
        let main = r.snapshot("claude", 3).unwrap();
        assert_eq!(main.native_turn_id.as_deref(), Some("main-turn"));
        assert_eq!(main.observed_at_ms, Some(1));
    }
    #[test]
    fn duplicate_primary_start_does_not_clear_a_started_turn_and_resume_can_select_new_session() {
        let mut r = claude_registry();
        r.observe(
            "claude",
            claude_event("SessionStart", "session-a", None, Some("clear")),
            1,
        )
        .unwrap();
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "session-a", Some("turn-a"), None),
            2,
        )
        .unwrap();
        let duplicate = r
            .observe(
                "claude",
                claude_event("SessionStart", "session-a", None, Some("clear")),
                3,
            )
            .unwrap();
        assert_eq!(duplicate.native_turn_id.as_deref(), Some("turn-a"));
        let switched = r
            .observe(
                "claude",
                claude_event("SessionStart", "session-c", None, Some("resume")),
                4,
            )
            .unwrap();
        assert!(switched.native_turn_id.is_none());
    }
    #[test]
    fn retired_session_budget_fails_closed_without_evicting_old_session_identity() {
        let mut r = claude_registry();
        r.observe(
            "claude",
            claude_event("SessionStart", "session-0", None, Some("clear")),
            0,
        )
        .unwrap();
        for n in 1..128 {
            r.observe(
                "claude",
                claude_event("SessionStart", &format!("session-{n}"), None, Some("clear")),
                n,
            )
            .unwrap();
        }
        assert_eq!(
            r.observe(
                "claude",
                claude_event("SessionStart", "overflow", None, Some("clear")),
                129
            ),
            Err(ObservationError::CapacityExceeded)
        );
        assert_eq!(
            r.observe(
                "claude",
                claude_event("SessionStart", "session-0", None, Some("clear")),
                130
            ),
            Err(ObservationError::StaleBinding)
        );
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "session-127", Some("current"), None),
            131,
        )
        .unwrap();
        assert_eq!(
            r.snapshot("claude", 131).unwrap().native_turn_id.as_deref(),
            Some("current")
        );
    }
    #[test]
    fn parent_context_with_shared_session_id_cannot_stop_the_primary_turn() {
        let mut r = claude_registry();
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "main", Some("turn"), None),
            1,
        )
        .unwrap();
        let child = normalize("claude-code", ADAPTER_SCHEMA_V2, &json!({"hook_event_name":"Stop","session_id":"main","turn_id":"turn","parent_session_id":"parent"})).unwrap();
        let view = r.observe("claude", child, 2).unwrap();
        assert_eq!(view.last_turn_observation, TurnObservation::Unknown);
        assert_eq!(view.observed_at_ms, Some(1));
    }
    #[test]
    fn cold_fork_cannot_become_primary_through_a_following_unscoped_hook() {
        let mut r = claude_registry();
        r.observe(
            "claude",
            claude_event("SessionStart", "fork", None, Some("fork")),
            1,
        )
        .unwrap();
        let fork = r
            .observe("claude", claude_event("PreToolUse", "fork", None, None), 2)
            .unwrap();
        assert_eq!(fork.activity, NativeActivity::Unknown);
        assert!(fork.observed_at_ms.is_none());
        r.observe(
            "claude",
            claude_event("UserPromptSubmit", "main", Some("main-turn"), None),
            3,
        )
        .unwrap();
        let main = r
            .observe("claude", claude_event("PreToolUse", "fork", None, None), 4)
            .unwrap();
        assert_eq!(main.native_turn_id.as_deref(), Some("main-turn"));
        assert_eq!(main.observed_at_ms, Some(3));
    }
    #[test]
    fn prompt_submission_then_actual_start_tracks_execution() {
        let mut r = AgentObservationRegistry::new();
        r.register_binding("b", "kimi-code", 0).unwrap();
        for (name, want) in [
            ("UserPromptSubmit", NativeActivity::Unknown),
            ("TurnStarted", NativeActivity::Running),
        ] {
            let event = normalize(
                "kimi-code",
                ADAPTER_SCHEMA_V2,
                &json!({"hook_event_name":name,"session_id":"session-1","turn_id":"turn-1"}),
            )
            .unwrap();
            assert_eq!(r.observe("b", event, 1).unwrap().activity, want);
        }
    }
    /// 旧 `TurnObservation` 词表不加 Submitted/Running；新阶段语义独立承载。
    #[test]
    fn submitted_is_not_running() {
        let mut registry = AgentObservationRegistry::new();
        registry.register_binding("b", "codex", 0).unwrap();
        registry
            .observe(
                "b",
                normalize(
                    "codex",
                    ADAPTER_SCHEMA_V2,
                    &json!({"hook_event_name":"UserPromptSubmit","turn_id":"t"}),
                )
                .unwrap(),
                10,
            )
            .unwrap();
        let native = registry.snapshot("b", 10).unwrap();
        assert_eq!(native.current_turn, Some(NativeTurnState::Submitted));
        assert_eq!(native.last_turn_observation, TurnObservation::Unknown);
        assert_eq!(native.activity, NativeActivity::Unknown);
        registry
            .observe(
                "b",
                normalize(
                    "codex",
                    ADAPTER_SCHEMA_V2,
                    &json!({"hook_event_name":"PreToolUse","turn_id":"t"}),
                )
                .unwrap(),
                11,
            )
            .unwrap();
        assert_eq!(
            registry.snapshot("b", 11).unwrap().current_turn,
            Some(NativeTurnState::Running)
        );
    }
    /// Stop / 终局 / session 切换清空当前阶段；迟到与重复事件不得复活。
    #[test]
    fn current_turn_clears_on_stop_terminal_and_session_reset() {
        let mut r = kimi_registry();
        let turn = |name: &str| {
            normalize(
                "kimi-code",
                ADAPTER_SCHEMA_V2,
                &json!({"hook_event_name":name,"session_id":"session-1","turn_id":"turn-1"}),
            )
            .unwrap()
        };
        assert_eq!(
            r.observe("kimi", turn("TurnStarted"), 1)
                .unwrap()
                .current_turn,
            Some(NativeTurnState::Running)
        );
        let stopped = r.observe("kimi", turn("Stop"), 2).unwrap();
        assert_eq!(stopped.current_turn, None);
        assert_eq!(
            stopped.last_turn_observation,
            TurnObservation::StopCandidate
        );
        // Stop 只是候选：同回合新活动可再证明 running（与既有 activity 语义一致）。
        assert_eq!(
            r.observe("kimi", turn("PreToolUse"), 3)
                .unwrap()
                .current_turn,
            Some(NativeTurnState::Running)
        );
        let interrupted = r.observe("kimi", turn("Interrupt"), 4).unwrap();
        assert_eq!(interrupted.current_turn, None);
        assert_eq!(
            interrupted.last_turn_observation,
            TurnObservation::InterruptedReported
        );
        // 明确终局后的迟到 / 重复工具事件只推进旧 activity，不复活当前阶段。
        let late = r.observe("kimi", turn("PreToolUse"), 5).unwrap();
        assert_eq!(late.current_turn, None);
        assert_eq!(
            late.last_turn_observation,
            TurnObservation::InterruptedReported
        );
        // 同回合重复 Prompt 也不复活。
        let duplicate = r.observe("kimi", turn("UserPromptSubmit"), 6).unwrap();
        assert_eq!(duplicate.current_turn, None);
        // session 结束清空当前阶段。
        r.observe("kimi", turn("TurnStarted"), 7).unwrap();
        let ended = r
            .observe(
                "kimi",
                normalize(
                    "kimi-code",
                    ADAPTER_SCHEMA_V2,
                    &json!({"hook_event_name":"SessionEnd","session_id":"session-1"}),
                )
                .unwrap(),
                8,
            )
            .unwrap();
        assert_eq!(ended.current_turn, None);
        // 同一 CLI 内的 clear 切换同样清空，且旧 turn 词表复位。
        let mut c = claude_registry();
        c.observe(
            "claude",
            claude_event("UserPromptSubmit", "session-a", Some("turn-a"), None),
            1,
        )
        .unwrap();
        assert_eq!(
            c.snapshot("claude", 1).unwrap().current_turn,
            Some(NativeTurnState::Submitted)
        );
        let next = c
            .observe(
                "claude",
                claude_event("SessionStart", "session-b", None, Some("clear")),
                2,
            )
            .unwrap();
        assert_eq!(next.current_turn, None);
        assert_eq!(next.last_turn_observation, TurnObservation::Unknown);
    }
    fn opencode_status(status: &str) -> ObservationEvent {
        normalize(
            "opencode",
            ADAPTER_SCHEMA_V2,
            &json!({"type":"session.status","properties":{"sessionID":"session-1","status":{"type":status}}}),
        )
        .unwrap()
    }
    fn opencode_registry() -> AgentObservationRegistry {
        let mut r = AgentObservationRegistry::new();
        r.register_binding("oc", "opencode", 0).unwrap();
        r
    }
    /// 重试仍是执行中，但既不是新回合也不是完成证明。
    #[test]
    fn opencode_retry_retains_running_without_finishing_the_turn() {
        let mut r = opencode_registry();
        assert_eq!(
            r.observe("oc", opencode_status("busy"), 1)
                .unwrap()
                .current_turn,
            Some(NativeTurnState::Running)
        );
        let retry = r.observe("oc", opencode_status("retry"), 2).unwrap();
        assert_eq!(retry.activity, NativeActivity::Retrying);
        assert_eq!(retry.current_turn, Some(NativeTurnState::Running));
        assert_eq!(retry.last_turn_observation, TurnObservation::Unknown);
    }
    /// idle 只撤销当前活动主张；新 busy 需要重新证明 running。
    #[test]
    fn opencode_idle_clears_then_fresh_busy_reproves_running() {
        let mut r = opencode_registry();
        assert_eq!(
            r.observe("oc", opencode_status("busy"), 1)
                .unwrap()
                .current_turn,
            Some(NativeTurnState::Running)
        );
        let idle = r.observe("oc", opencode_status("idle"), 2).unwrap();
        // 既有 activity 语义：无 native_ordering 时 Running→Idle 是冲突，降级为 Unknown。
        assert_eq!(idle.activity, NativeActivity::Unknown);
        assert_eq!(idle.observation_health, ObservationHealth::Degraded);
        assert_eq!(idle.current_turn, None);
        assert_eq!(idle.last_turn_observation, TurnObservation::Unknown);
        let busy = r.observe("oc", opencode_status("busy"), 3).unwrap();
        assert_eq!(busy.current_turn, Some(NativeTurnState::Running));
        assert_eq!(busy.activity, NativeActivity::Running);
    }
    /// 退役 / TTL 只清快照出口；内存事实保留，后续真实事件可重新证明。
    #[test]
    fn retire_and_ttl_clear_snapshot_without_erasing_stored_turn() {
        let mut r = registry();
        r.observe("binding-1", event("UserPromptSubmit", "turn-1", None), 10)
            .unwrap();
        assert_eq!(
            r.snapshot("binding-1", 10).unwrap().current_turn,
            Some(NativeTurnState::Submitted)
        );
        // codex activity ttl = 30s：30_011 - 10 > 30_000。
        let stale = r.snapshot("binding-1", 30_011).unwrap();
        assert_eq!(stale.current_turn, None);
        assert_eq!(stale.observation_health, ObservationHealth::Stale);
        assert_eq!(
            r.entries.get("binding-1").unwrap().view.current_turn,
            Some(NativeTurnState::Submitted),
            "TTL 只清投影副本，不改写内存事实"
        );
        let revived = r
            .observe("binding-1", event("PreToolUse", "turn-1", None), 30_011)
            .unwrap();
        assert_eq!(revived.current_turn, Some(NativeTurnState::Running));
        r.retire("binding-1", 30_012);
        let retired = r.snapshot("binding-1", 30_012).unwrap();
        assert_eq!(retired.current_turn, None);
        assert_eq!(retired.observation_health, ObservationHealth::Unbound);
        assert_eq!(
            r.entries.get("binding-1").unwrap().view.current_turn,
            Some(NativeTurnState::Running),
            "退役只清投影副本，不伪造内存状态"
        );
    }
    /// 无回合身份的终局撤销活动主张但不冻结；迟到旧回合终局仍被完全隔离。
    #[test]
    fn terminal_without_turn_identity_clears_without_freezing() {
        let mut r = registry();
        r.observe("binding-1", event("UserPromptSubmit", "turn-1", None), 1)
            .unwrap();
        r.observe("binding-1", event("PreToolUse", "turn-1", None), 2)
            .unwrap();
        let mut untracked = event("Interrupt", "turn-1", None);
        untracked.native_turn_id = None;
        let cleared = r.observe("binding-1", untracked, 3).unwrap();
        assert_eq!(cleared.current_turn, None);
        assert_eq!(
            cleared.last_turn_observation,
            TurnObservation::Unknown,
            "无回合身份不得伪造终局结论"
        );
        assert_eq!(cleared.native_turn_id.as_deref(), Some("turn-1"));
        assert_eq!(
            r.observe("binding-1", event("PreToolUse", "turn-1", None), 4)
                .unwrap()
                .current_turn,
            Some(NativeTurnState::Running),
            "未冻结：同回合后续工具证据可再次证明 running"
        );
        // 迟到旧回合的终局属于历史，不得清掉当前回合阶段（旧 turn 隔离）。
        let stale = r
            .observe("binding-1", event("Interrupt", "turn-old", None), 5)
            .unwrap();
        assert_eq!(stale.current_turn, Some(NativeTurnState::Running));
    }
    /// 可选字段：旧 wire 无该键照常反序列化，新增值不改 schema_version。
    #[test]
    fn current_turn_is_optional_on_legacy_wire() {
        let mut r = registry();
        let idle = serde_json::to_value(r.snapshot("binding-1", 1).unwrap()).unwrap();
        assert!(idle.get("current_turn").is_none());
        let legacy: NativeObservation = serde_json::from_value(idle).unwrap();
        assert_eq!(legacy.current_turn, None);
        assert_eq!(legacy.schema_version, OBSERVATION_SCHEMA_VERSION);
        r.observe("binding-1", event("UserPromptSubmit", "turn-1", None), 2)
            .unwrap();
        let wire = serde_json::to_value(r.snapshot("binding-1", 2).unwrap()).unwrap();
        assert_eq!(wire["schema_version"], OBSERVATION_SCHEMA_VERSION);
        assert_eq!(wire["current_turn"], "submitted");
        let decoded: NativeObservation = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded.current_turn, Some(NativeTurnState::Submitted));
    }
    #[test]
    fn transport_gap_stays_degraded_after_subsequent_normal_event() {
        let mut r = registry();
        r.observe("binding-1", event("UserPromptSubmit", "turn-1", None), 1)
            .unwrap();
        r.mark_degraded("binding-1");
        let p = r
            .observe("binding-1", event("PreToolUse", "turn-1", None), 2)
            .unwrap();
        assert_eq!(p.observation_health, ObservationHealth::Degraded);
    }
    #[test]
    fn capability_failure_is_scoped() {
        let mut r = kimi_registry();
        // 单个字段非法只拒绝本次事件，绝不把整家绑定标成 Degraded / Unsupported。
        assert_eq!(
            r.observe("kimi", kimi_invalid_permission_result(), 1),
            Err(ObservationError::CapabilityRejected)
        );
        let rejected = capability(&r, "kimi", ObservationCapability::PermissionResolution);
        assert_eq!(rejected.state, CapabilityState::Degraded);
        assert_eq!(rejected.reason_code, Some("invalid_identifier"));
        assert_eq!(
            capability(&r, "kimi", ObservationCapability::Start).state,
            CapabilityState::Unverified,
            "未观察过的能力不能因别家失败被降级"
        );
        let view = r.snapshot("kimi", 1).unwrap();
        assert_eq!(view.observation_health, ObservationHealth::AwaitingEvent);
        assert!(!view.capabilities.explicit_turn_end);
        assert!(!view.capabilities.background_snapshot);
        assert!(!view.capabilities.native_ordering);
        // 随后的合法 TurnStarted 仍可观察，且不抹掉别家的局部降级。
        let after = r
            .observe("kimi", kimi_event("TurnStarted", "turn-1"), 2)
            .unwrap();
        assert_eq!(after.activity, NativeActivity::Running);
        let start = capability(&r, "kimi", ObservationCapability::Start);
        assert_eq!(start.state, CapabilityState::Observed);
        assert_eq!(start.last_observed_at_ms, Some(2));
        assert_eq!(
            capability(&r, "kimi", ObservationCapability::PermissionResolution).state,
            CapabilityState::Degraded
        );
        assert_eq!(
            capability(&r, "kimi", ObservationCapability::Tools).state,
            CapabilityState::Unverified
        );
        assert_eq!(
            capability(&r, "kimi", ObservationCapability::TurnEnd).state,
            CapabilityState::Unsupported,
            "descriptor 不支持的 TurnEnd 恒为 Unsupported，绝不并入 TurnFailure"
        );
        assert_eq!(
            after.background_completeness,
            BackgroundCompleteness::Unknown
        );
        let mut background = kimi_event("TaskStarted", "turn-1");
        background.native_task_id = Some("task-1".into());
        let view = r.observe("kimi", background, 3).unwrap();
        assert_eq!(
            view.background_completeness,
            BackgroundCompleteness::Partial,
            "后台完整性永远不得升级为 snapshot"
        );
        assert_eq!(
            capability(&r, "kimi", ObservationCapability::Background).state,
            CapabilityState::Observed
        );
    }

    #[test]
    fn capability_epoch_reset_clears_supported_and_preserves_unsupported() {
        let mut r = kimi_registry();
        r.observe("kimi", kimi_event("TurnStarted", "turn-1"), 1)
            .unwrap();
        assert_eq!(
            r.observe("kimi", kimi_invalid_permission_result(), 2),
            Err(ObservationError::CapabilityRejected)
        );
        r.reset_capability_evidence("kimi");
        let table = r.capability_evidence("kimi").unwrap().clone();
        assert_eq!(table.len(), ObservationCapability::ALL.len());
        assert!(table.len() <= 11, "每绑定最多 11 项证据");
        for cleared in [
            ObservationCapability::Start,
            ObservationCapability::PermissionResolution,
        ] {
            assert_eq!(table[&cleared].state, CapabilityState::Unverified);
            assert_eq!(table[&cleared].last_observed_at_ms, None);
            assert_eq!(table[&cleared].reason_code, None);
        }
        assert_eq!(
            table[&ObservationCapability::TurnEnd].state,
            CapabilityState::Unsupported
        );
        // 不沿用旧版本证据。
        let view = r.snapshot("kimi", 3).unwrap();
        assert!(view
            .capability_evidence
            .values()
            .all(|evidence| evidence.last_observed_at_ms.is_none()));
        assert_eq!(
            view.capability_evidence[&ObservationCapability::TurnEnd].state,
            CapabilityState::Unsupported
        );
    }

    #[test]
    fn contract_mismatch_is_not_scoped_capability_degradation() {
        let mut r = kimi_registry();
        let mut mismatch = kimi_event("TurnStarted", "turn-1");
        mismatch.adapter_schema = ADAPTER_SCHEMA_V2 + 1;
        assert_eq!(
            r.observe("kimi", mismatch, 1),
            Err(ObservationError::InvalidPayload),
            "契约维度不一致保持既有拒绝语义"
        );
        assert!(r
            .capability_evidence("kimi")
            .unwrap()
            .values()
            .all(|evidence| evidence.state != CapabilityState::Degraded));
        assert!(r
            .snapshot("kimi", 1)
            .unwrap()
            .capability_evidence
            .values()
            .all(|evidence| evidence.state != CapabilityState::Degraded));
        // 契约相符但字段非法才进入单能力降级。
        assert_eq!(
            r.observe("kimi", kimi_invalid_permission_result(), 2),
            Err(ObservationError::CapabilityRejected)
        );
        assert_eq!(
            capability(&r, "kimi", ObservationCapability::PermissionResolution).state,
            CapabilityState::Degraded
        );
        assert_eq!(
            capability(&r, "kimi", ObservationCapability::Start).state,
            CapabilityState::Unverified
        );
        // descriptor 不支持的 kind 同样是契约问题，不得降级该能力。
        let mut unsupported = kimi_event("TurnStarted", "turn-1");
        unsupported.kind = ObservationEventKind::TurnEnded;
        assert_eq!(
            r.observe("kimi", unsupported, 3),
            Err(ObservationError::InvalidPayload)
        );
        assert_eq!(
            capability(&r, "kimi", ObservationCapability::TurnEnd).state,
            CapabilityState::Unsupported
        );
    }

    #[test]
    fn discarded_binding_frees_active_capacity_without_touching_history() {
        let mut r = AgentObservationRegistry::new();
        for n in 0..MAX_ACTIVE_BINDINGS {
            assert!(r.register_binding(&format!("k{n}"), "codex", 0).unwrap());
        }
        assert_eq!(
            r.register_binding("overflow", "codex", 0),
            Err(ObservationError::CapacityExceeded)
        );
        assert!(
            !r.register_binding("k0", "codex", 0).unwrap(),
            "已存在条目不能报告为新建"
        );
        r.discard_binding("k0");
        assert!(r.capability_evidence("k0").is_none());
        assert!(
            r.register_binding("replacement", "codex", 0).unwrap(),
            "丢弃首个失败条目必须释放活跃容量"
        );
    }

    #[test]
    fn capability_evidence_is_additive_and_omitted_when_empty() {
        let r = kimi_registry();
        let view = r.snapshot("kimi", 1).unwrap();
        assert_eq!(view.schema_version, OBSERVATION_SCHEMA_VERSION);
        let wire = serde_json::to_value(&view).unwrap();
        assert_eq!(wire["schema_version"], OBSERVATION_SCHEMA_VERSION);
        assert_eq!(
            wire["capability_evidence"].as_object().unwrap().len(),
            ObservationCapability::ALL.len()
        );
        // 完整 wire 也能反序列化回来（能力名作 map key）。
        let decoded_full: NativeObservation = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            decoded_full.capability_evidence.len(),
            ObservationCapability::ALL.len()
        );
        // 旧 wire 没有该字段：缺省为空，序列化时省略。
        let mut legacy = wire.clone();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("capability_evidence");
        let decoded: NativeObservation = serde_json::from_value(legacy).unwrap();
        assert!(decoded.capability_evidence.is_empty());
        assert!(serde_json::to_value(&decoded)
            .unwrap()
            .get("capability_evidence")
            .is_none());
    }

    #[test]
    fn retired_history_is_unavailable_after_retention_even_without_new_events() {
        let mut r = registry();
        r.observe("binding-1", event("UserPromptSubmit", "turn-1", None), 1)
            .unwrap();
        r.retire("binding-1", 2);
        assert!(r.snapshot("binding-1", 15 * 60 * 1000 + 3).is_none());
    }
    #[test]
    fn cold_terminal_report_does_not_invent_current_turn() {
        let mut r = registry();
        let p = r
            .observe("binding-1", event("Stop", "old", None), 1)
            .unwrap();
        assert_eq!(p.last_turn_observation, TurnObservation::Unknown);
        assert_eq!(p.activity, NativeActivity::Unknown);
        assert!(p.native_turn_id.is_none());
    }
    #[test]
    fn stop_never_becomes_success_and_new_activity_invalidates_candidate() {
        let mut r = registry();
        r.observe("binding-1", event("UserPromptSubmit", "turn-1", None), 1)
            .unwrap();
        let p = r
            .observe("binding-1", event("Stop", "turn-1", None), 2)
            .unwrap();
        assert_eq!(p.last_turn_observation, TurnObservation::StopCandidate);
        let p = r
            .observe("binding-1", event("PreToolUse", "turn-1", None), 3)
            .unwrap();
        assert_eq!(p.last_turn_observation, TurnObservation::Unknown);
        assert_eq!(
            r.snapshot("binding-1", 1_000_000).unwrap().activity,
            NativeActivity::Unknown
        );
    }
    #[test]
    fn stale_turn_cannot_replace_new_turn_or_erase_interrupt() {
        let mut r = registry();
        r.observe("binding-1", event("UserPromptSubmit", "turn-1", None), 1)
            .unwrap();
        r.observe("binding-1", event("UserPromptSubmit", "turn-2", None), 2)
            .unwrap();
        r.observe("binding-1", event("Interrupt", "turn-2", None), 3)
            .unwrap();
        r.observe("binding-1", event("Stop", "turn-1", None), 4)
            .unwrap();
        let p = r.snapshot("binding-1", 4).unwrap();
        assert_eq!(p.native_turn_id.as_deref(), Some("turn-2"));
        assert_eq!(
            p.last_turn_observation,
            TurnObservation::InterruptedReported
        );
    }
    #[test]
    fn resolved_request_tombstone_prevents_late_request_reopening() {
        let mut r = AgentObservationRegistry::new();
        r.register_binding("b", "kimi-code", 0).unwrap();
        for name in ["TurnStarted", "PermissionResult", "PermissionRequest"] {
            r.observe("b",normalize("kimi-code", ADAPTER_SCHEMA_V2,&json!({"hook_event_name":name,"session_id":"session-1","turn_id":42,"id":"request-1"})).unwrap(),1).unwrap();
        }
        assert!(r
            .snapshot("b", 1)
            .unwrap()
            .pending_requests
            .iter()
            .all(|p| p.state == PendingState::Resolved));
    }
    #[test]
    fn tool_failure_is_not_turn_failure_and_idle_preserves_interrupt() {
        let mut r = AgentObservationRegistry::new();
        r.register_binding("b", "claude-code", 0).unwrap();
        for name in ["UserPromptSubmit", "PostToolUseFailure", "PreToolUse"] {
            r.observe(
                "b",
                normalize(
                    "claude-code",
                    ADAPTER_SCHEMA_V2,
                    &json!({"hook_event_name":name,"session_id":"session-1","turn_id":"turn-1"}),
                )
                .unwrap(),
                1,
            )
            .unwrap();
        }
        let p = r.snapshot("b", 1).unwrap();
        assert_eq!(p.last_turn_observation, TurnObservation::Unknown);
        assert_eq!(p.tool_failure_count, 1);
        let mut r = registry();
        r.observe("binding-1", event("UserPromptSubmit", "turn-1", None), 1)
            .unwrap();
        r.observe("binding-1", event("Interrupt", "turn-1", None), 2)
            .unwrap();
        let mut idle = event("Stop", "turn-1", None);
        idle.kind = ObservationEventKind::ActivityIdle;
        reduce(r.entries.get_mut("binding-1").unwrap(), &idle, 3).unwrap();
        assert_eq!(
            r.snapshot("binding-1", 3).unwrap().last_turn_observation,
            TurnObservation::InterruptedReported
        );
    }
    #[test]
    fn pending_capacity_degrades_instead_of_resolving_live_requests() {
        let mut r = registry();
        r.observe("binding-1", event("UserPromptSubmit", "turn-1", None), 1)
            .unwrap();
        for n in 0..129 {
            let _ = r.observe(
                "binding-1",
                event("PermissionRequest", "turn-1", Some(&format!("request-{n}"))),
                2,
            );
        }
        let p = r.snapshot("binding-1", 2).unwrap();
        assert_eq!(p.pending_requests.len(), 128);
        assert_eq!(p.observation_health, ObservationHealth::Degraded);
    }
    #[test]
    fn session_mismatch_never_rebinds_existing_observation() {
        let mut r = registry();
        r.observe("binding-1", event("UserPromptSubmit", "turn-1", None), 1)
            .unwrap();
        let mut alien = event("Interrupt", "turn-1", None);
        alien.native_session_id = Some("other-session".into());
        assert_eq!(
            r.observe("binding-1", alien, 2).unwrap().observation_health,
            ObservationHealth::Degraded
        );
        assert_eq!(
            r.snapshot("binding-1", 2).unwrap().last_turn_observation,
            TurnObservation::Unknown
        );
    }
}
