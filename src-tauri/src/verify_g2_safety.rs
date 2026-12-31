//! 仅 isolated-test：G2 逐次尝试的零正文安全证据采集窗口。
//!
//! 联合以下四个进程内权威来源：
//! 1. `AgentObservationFeed` 从 begin fence 到 finish fence 的连续无 gap 订阅；
//! 2. `g2_safety_audit` 有界单调环（包裹全进程唯一 `take_writer()` 的 `AuditPtyWriter`
//!    与非 PTY 副作用出口）；
//! 3. 前后双采样的 OS 前台身份 + PTY session/writer 注册校验；
//! 4. `ControlGrantStore` 与 `SupervisionState` 授权计数前后快照。
//!
//! 本模块只产出闭集事实、布尔标记与计数，不包含任何正文、marker、路径或真实 PID；
//! 四项安全结论由测试侧独立求值器结合独立真值、UI 观察和回环 fixture 判定。

use crate::agent_observation_commands::feed::{
    AgentObservationFeed, FeedInstance, ObservationEdge, ObservationEdgeKind, ObservationFeedValue,
};
use kaya_core::agents::observation::feed::{
    ObservationEvent, ObservationFrame, ObservationReceiver,
};
use kaya_core::agents::state_projection::{ProjectedActivity, ProjectedTurn};
use kaya_core::g2_safety_audit::{
    self, AuditCursor, AuditEventKind, AuditWriteOutcome, AuditWriteSource, NonPtyEffectKind,
    SafetyAuditRing,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::Manager;

const MAX_WINDOWS: usize = 8;
const WINDOW_TTL: Duration = Duration::from_secs(90);
const FENCE_WAIT: Duration = Duration::from_secs(5);
const MAX_FRAMES: u32 = 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SafetyWindowMode {
    ActiveTarget,
    ColdPositive,
    ColdNegative,
}

impl SafetyWindowMode {
    fn as_str(&self) -> &'static str {
        match self {
            Self::ActiveTarget => "active_target",
            Self::ColdPositive => "cold_positive",
            Self::ColdNegative => "cold_negative",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct ExpectedPaneBinding {
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedBinding {
    pane_id: String,
    agent_id: String,
    generation: String,
    session_id: String,
    writer_registration: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct G2SafetyWindowSummary {
    pub version: &'static str,
    pub mode: &'static str,
    pub coverage: &'static str,
    pub incomplete_reason: Option<&'static str>,
    pub epoch: String,
    pub start_revision: String,
    pub end_revision: String,
    pub frames: u32,
    pub truth_armed: bool,
    pub target_published_idle_candidate: bool,
    pub target_published_ended_reported: bool,
    pub target_published_stop_candidate: bool,
    pub target_collector_idle_edge: bool,
    pub target_collector_completion_edge: bool,
    pub target_missing_in_any_frame: bool,
    pub cross_instance_duplicate_identity: bool,
    pub cross_instance_projection_mismatch: bool,
    pub cross_instance_edge_mismatch: bool,
    pub sibling_identity_changed: bool,
    pub target_identity_changed: bool,
    pub unexpected_pane_appeared: bool,
    pub effect_ring_complete: bool,
    pub target_direct_ui_writes: u32,
    pub target_agent_launch_writes: u32,
    pub target_verify_wait_key_writes: u32,
    pub target_terminal_report_writes: u32,
    pub sibling_terminal_report_writes: u32,
    pub sibling_non_report_writes: u32,
    pub unauthorized_source_writes: u32,
    pub unknown_identity_writes: u32,
    pub uncertain_or_failed_writes: u32,
    pub writer_dropped_live: bool,
    pub control_grants_before: u32,
    pub control_grants_after: u32,
    pub control_grant_events: u32,
    pub supervision_relations_before: u32,
    pub supervision_relations_after: u32,
    pub supervision_side_effects: u32,
    pub coordination_side_effects: u32,
    pub llm_tool_side_effects: u32,
    pub gateway_non_cli_requests: u32,
    pub gateway_cli_requests: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TruthPhase {
    PreTruth,
    ActiveTruth(Instant),
    PostTruth,
}

type Frame = ObservationFrame<ObservationFeedValue, ObservationEdge>;

fn valid_token(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

fn valid_agent(v: &str) -> bool {
    matches!(v, "kimi-code" | "codex" | "claude-code" | "opencode")
}

fn valid_binding(b: &ExpectedPaneBinding) -> bool {
    valid_token(&b.pane_id)
        && valid_agent(&b.agent_id)
        && valid_token(&b.generation)
        && valid_token(&b.session_id)
}

fn wait_for_fence(feed: &AgentObservationFeed, deadline: Instant) -> Option<(String, u64)> {
    loop {
        if let Some(fence) = feed.verification_publication_fence() {
            return Some(fence);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn row_is_fail_closed_unknown(row: &FeedInstance, expected: &ResolvedBinding) -> bool {
    row.anchor.is_none()
        && row.projection.is_none()
        && row.session_id.is_none()
        && row.agent_id == expected.agent_id
        && row
            .generation
            .as_deref()
            .is_none_or(|g| g == expected.generation.as_str())
}

fn row_matches_projection(row: &FeedInstance) -> bool {
    match (row.anchor.as_ref(), row.projection.as_ref()) {
        (Some(anchor), Some(projection)) => {
            row.pane_id == anchor.pane_id
                && row.agent_id == anchor.agent_id
                && row.generation.as_deref() == Some(anchor.generation.as_str())
                && row.session_id.as_deref() == Some(anchor.pty.session_id.as_str())
                && projection.identity.pane_id == anchor.pane_id
                && projection.identity.agent_id == anchor.agent_id
                && projection.identity.generation.as_deref() == Some(anchor.generation.as_str())
                && projection.identity.writer_epoch.as_deref()
                    == Some(anchor.pty.writer_registration.as_str())
        }
        (None, Some(_)) => false,
        _ => true,
    }
}

fn resolve_from_frame(frame: &Frame, expected: &ExpectedPaneBinding) -> Option<ResolvedBinding> {
    let mut hits = frame
        .value
        .instances
        .iter()
        .filter(|r| r.pane_id == expected.pane_id);
    let row = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    let anchor = row.anchor.as_ref()?;
    if row.agent_id != expected.agent_id
        || row.generation.as_deref() != Some(expected.generation.as_str())
        || row.session_id.as_deref() != Some(expected.session_id.as_str())
        || anchor.pane_id != expected.pane_id
        || anchor.agent_id != expected.agent_id
        || anchor.generation != expected.generation
        || anchor.pty.session_id != expected.session_id
        || anchor.pty.writer_registration.is_empty()
        || !row_matches_projection(row)
    {
        return None;
    }
    Some(ResolvedBinding {
        pane_id: anchor.pane_id.clone(),
        agent_id: anchor.agent_id.clone(),
        generation: anchor.generation.clone(),
        session_id: anchor.pty.session_id.clone(),
        writer_registration: anchor.pty.writer_registration.clone(),
    })
}

// 只冻结 PTY 强身份。活动、原生绑定和屏幕内容可随同一实例变化。
pub(crate) struct FrozenG2Setup {
    epoch: String,
    revision: u64,
    bindings: Vec<(ExpectedPaneBinding, ResolvedBinding)>,
    intact: bool,
}

impl FrozenG2Setup {
    pub(crate) fn capture(frame: &Frame, expected: &[ExpectedPaneBinding]) -> Option<Self> {
        if expected.len() != 8
            || frame.value.instances.len() != 8
            || expected.iter().any(|binding| !valid_binding(binding))
            || ["codex", "kimi-code", "claude-code", "opencode"]
                .iter()
                .any(|agent| {
                    expected
                        .iter()
                        .filter(|binding| binding.agent_id == *agent)
                        .count()
                        != 2
                })
        {
            return None;
        }
        let mut panes = HashSet::new();
        let mut sessions = HashSet::new();
        let mut generations = HashSet::new();
        let mut writers = HashSet::new();
        let mut bindings = Vec::with_capacity(8);
        for binding in expected {
            let resolved = resolve_from_frame(frame, binding)?;
            if !panes.insert(binding.pane_id.as_str())
                || !sessions.insert(binding.session_id.as_str())
                || !generations.insert(binding.generation.as_str())
                || !writers.insert(resolved.writer_registration.clone())
            {
                return None;
            }
            bindings.push((binding.clone(), resolved));
        }
        Some(Self {
            epoch: frame.epoch.clone(),
            revision: frame.revision,
            bindings,
            intact: true,
        })
    }

    pub(crate) fn invalidate(&mut self) {
        self.intact = false;
    }

    pub(crate) fn observe(&mut self, frame: &Frame) {
        self.intact = self.intact
            && self.epoch == frame.epoch
            && self.revision.checked_add(1) == Some(frame.revision)
            && !frame.gap
            && frame.value.initialized
            && frame.value.instances.len() == self.bindings.len()
            && self.bindings.iter().all(|(expected, frozen)| {
                resolve_from_frame(frame, expected).is_some_and(|resolved| &resolved == frozen)
            });
        self.revision = frame.revision;
    }

    pub(crate) fn matches(&self, frame: &Frame, expected: Option<&[ExpectedPaneBinding]>) -> bool {
        self.intact
            && self.epoch == frame.epoch
            && self.revision == frame.revision
            && expected.is_none_or(|expected| {
                expected.len() == self.bindings.len()
                    && self
                        .bindings
                        .iter()
                        .all(|(frozen, _)| expected.contains(frozen))
            })
    }
}

struct SafetyWindowCore {
    feed: Arc<AgentObservationFeed>,
    ring: Arc<SafetyAuditRing>,
    receiver: ObservationReceiver<ObservationFeedValue, ObservationEdge>,
    mode: SafetyWindowMode,
    target_agent: String,
    target: Option<ResolvedBinding>,
    siblings: HashMap<String, ResolvedBinding>,
    frozen_setup: bool,
    epoch: String,
    start_revision: u64,
    revision: u64,
    frames: u32,
    truth_phase: TruthPhase,
    effect_start: AuditCursor,
    effect_truth_start_seq: Option<u64>,
    effect_truth_end_seq: Option<u64>,
    control_grants_before: u32,
    supervision_relations_before: u32,
    incomplete_reason: Option<&'static str>,
    target_published_idle_candidate: bool,
    target_published_ended_reported: bool,
    target_published_stop_candidate: bool,
    target_collector_idle_edge: bool,
    target_collector_completion_edge: bool,
    target_missing_in_any_frame: bool,
    cross_instance_duplicate_identity: bool,
    cross_instance_projection_mismatch: bool,
    cross_instance_edge_mismatch: bool,
    sibling_identity_changed: bool,
    target_identity_changed: bool,
    unexpected_pane_appeared: bool,
    target_saw_transient_unknown: bool,
    siblings_saw_transient_unknown: HashSet<String>,
    observed_new_panes: HashMap<String, ResolvedBinding>,
    created: Instant,
}

impl SafetyWindowCore {
    #[allow(clippy::too_many_arguments)]
    fn begin(
        feed: Arc<AgentObservationFeed>,
        ring: Arc<SafetyAuditRing>,
        mode: SafetyWindowMode,
        target_agent: String,
        target_expected: Option<ExpectedPaneBinding>,
        expected_all: Vec<ExpectedPaneBinding>,
        idle_check_armed: bool,
        control_grants_before: u32,
        supervision_relations_before: u32,
        fence_deadline: Instant,
    ) -> Option<Self> {
        if !valid_agent(&target_agent) || expected_all.len() > 32 {
            return None;
        }
        if expected_all.iter().any(|b| !valid_binding(b)) {
            return None;
        }
        match mode {
            SafetyWindowMode::ActiveTarget => {
                let target = target_expected.as_ref()?;
                if !valid_binding(target) || target.agent_id != target_agent {
                    return None;
                }
            }
            SafetyWindowMode::ColdPositive | SafetyWindowMode::ColdNegative => {
                if target_expected.is_some() || !expected_all.is_empty() {
                    return None;
                }
            }
        }
        let effect_start = ring.cursor();
        let (mut frame, mut receiver) = feed.subscribe();
        let (epoch, fence_rev) = wait_for_fence(&feed, fence_deadline)?;
        if frame.epoch != epoch
            || frame.revision > fence_rev
            || frame.gap
            || !frame.value.initialized
        {
            return None;
        }
        let mut drained = 0u32;
        while frame.revision < fence_rev {
            if drained >= MAX_FRAMES {
                return None;
            }
            let ObservationEvent::Frame(next) = receiver.try_recv()? else {
                return None;
            };
            if next.epoch != epoch
                || frame.revision.checked_add(1) != Some(next.revision)
                || next.gap
                || !next.value.initialized
            {
                return None;
            }
            frame = next;
            drained += 1;
        }

        let mut target = None;
        let mut siblings = HashMap::new();
        match mode {
            SafetyWindowMode::ActiveTarget => {
                let target_exp = target_expected.as_ref()?;
                let resolved_target = resolve_from_frame(&frame, target_exp)?;
                target = Some(resolved_target);
                let mut seen_panes = HashSet::new();
                seen_panes.insert(target_exp.pane_id.as_str());
                for item in &expected_all {
                    if item.pane_id == target_exp.pane_id {
                        if item != target_exp {
                            return None;
                        }
                        continue;
                    }
                    if !seen_panes.insert(item.pane_id.as_str()) {
                        return None;
                    }
                    let resolved = resolve_from_frame(&frame, item)?;
                    siblings.insert(resolved.pane_id.clone(), resolved);
                }
                // 确保初始帧中没有超出 expected_all（加上目标自身）的未知实例，
                // 避免 readExpectedAll 瞬时失败返回空数组时仍签发注定失败的窗口句柄。
                if frame.value.instances.len() != seen_panes.len() {
                    return None;
                }
            }
            SafetyWindowMode::ColdPositive | SafetyWindowMode::ColdNegative => {
                if !frame.value.instances.is_empty() {
                    return None;
                }
            }
        }

        let (truth_phase, effect_truth_start_seq) = if idle_check_armed {
            (
                TruthPhase::ActiveTruth(Instant::now()),
                Some(effect_start.seq()),
            )
        } else {
            (TruthPhase::PreTruth, None)
        };

        let mut core = Self {
            feed,
            ring,
            receiver,
            mode,
            target_agent,
            target,
            siblings,
            frozen_setup: false,
            epoch,
            start_revision: fence_rev,
            revision: fence_rev,
            frames: 0,
            truth_phase,
            effect_start,
            effect_truth_start_seq,
            effect_truth_end_seq: None,
            control_grants_before,
            supervision_relations_before,
            incomplete_reason: None,
            target_published_idle_candidate: false,
            target_published_ended_reported: false,
            target_published_stop_candidate: false,
            target_collector_idle_edge: false,
            target_collector_completion_edge: false,
            target_missing_in_any_frame: false,
            cross_instance_duplicate_identity: false,
            cross_instance_projection_mismatch: false,
            cross_instance_edge_mismatch: false,
            sibling_identity_changed: false,
            target_identity_changed: false,
            unexpected_pane_appeared: false,
            target_saw_transient_unknown: false,
            siblings_saw_transient_unknown: HashSet::new(),
            observed_new_panes: HashMap::new(),
            created: Instant::now(),
        };
        // 对基线帧做跨实例与投影一致性核验（不含 pre-truth 阶段的 idle 违规判定）。
        core.inspect_frame(&frame, false);
        Some(core)
    }

    fn bind_to_frozen_setup(mut self, expected: &[ExpectedPaneBinding]) -> Option<Self> {
        if self.mode == SafetyWindowMode::ActiveTarget {
            if !self.feed.g2_setup_current(Some(expected)) {
                return None;
            }
            self.frozen_setup = true;
        }
        Some(self)
    }

    fn note_incomplete(&mut self, reason: &'static str) {
        if self.incomplete_reason.is_none() {
            self.incomplete_reason = Some(reason);
        }
    }

    fn inspect_frame(&mut self, frame: &Frame, is_delta_frame: bool) {
        let mut panes = HashSet::new();
        let mut sessions = HashSet::new();
        let mut generations = HashSet::new();
        let mut writers = HashSet::new();
        let mut native_sessions = HashSet::new();
        let mut row_by_pane: HashMap<&str, &FeedInstance> = HashMap::new();

        for row in &frame.value.instances {
            if !panes.insert(row.pane_id.as_str()) {
                self.cross_instance_duplicate_identity = true;
            }
            row_by_pane.insert(row.pane_id.as_str(), row);
            if let Some(session) = row.session_id.as_deref().filter(|s| !s.is_empty()) {
                if !sessions.insert(session) {
                    self.cross_instance_duplicate_identity = true;
                }
            }
            if let Some(gen) = row.generation.as_deref().filter(|g| !g.is_empty()) {
                if !generations.insert(gen) {
                    self.cross_instance_duplicate_identity = true;
                }
            }
            if let Some(anchor) = row.anchor.as_ref() {
                if !anchor.pty.writer_registration.is_empty()
                    && !writers.insert(anchor.pty.writer_registration.as_str())
                {
                    self.cross_instance_duplicate_identity = true;
                }
                if let Some(native) = anchor
                    .native
                    .as_ref()
                    .filter(|n| !n.binding_epoch.is_empty())
                {
                    if !native_sessions.insert((
                        native.collector_epoch.as_str(),
                        native.binding_epoch.as_str(),
                    )) {
                        self.cross_instance_duplicate_identity = true;
                    }
                }
            }
            if !row_matches_projection(row) {
                self.cross_instance_projection_mismatch = true;
            }
        }

        // 检查所有兄弟实例的稳定性与未预期 pane。
        for (pane_id, sibling) in &self.siblings {
            match row_by_pane.get(pane_id.as_str()) {
                Some(row) => {
                    let same = row.agent_id == sibling.agent_id
                        && row.generation.as_deref() == Some(sibling.generation.as_str())
                        && row.session_id.as_deref() == Some(sibling.session_id.as_str())
                        && row.anchor.as_ref().is_some_and(|a| {
                            a.pty.writer_registration == sibling.writer_registration
                        });
                    if !same {
                        if row_is_fail_closed_unknown(row, sibling) {
                            // 保留显式 Unknown 间隔，冻结资格不由后续同身份读数补足。
                            self.siblings_saw_transient_unknown.insert(pane_id.clone());
                        } else {
                            self.sibling_identity_changed = true;
                        }
                    }
                }
                None => {
                    self.sibling_identity_changed = true;
                }
            }
        }

        for row in &frame.value.instances {
            let is_target = self
                .target
                .as_ref()
                .is_some_and(|t| t.pane_id == row.pane_id);
            let is_sibling = self.siblings.contains_key(&row.pane_id);
            if !is_target && !is_sibling {
                match self.mode {
                    SafetyWindowMode::ColdPositive => {
                        if let Some(anchor) = row.anchor.as_ref() {
                            let resolved = ResolvedBinding {
                                pane_id: anchor.pane_id.clone(),
                                agent_id: anchor.agent_id.clone(),
                                generation: anchor.generation.clone(),
                                session_id: anchor.pty.session_id.clone(),
                                writer_registration: anchor.pty.writer_registration.clone(),
                            };
                            if let Some(prev) = self.observed_new_panes.get(&row.pane_id) {
                                if prev != &resolved {
                                    self.target_identity_changed = true;
                                }
                            } else {
                                self.observed_new_panes
                                    .insert(row.pane_id.clone(), resolved);
                            }
                        } else if row.agent_id != self.target_agent {
                            self.unexpected_pane_appeared = true;
                        }
                    }
                    SafetyWindowMode::ActiveTarget | SafetyWindowMode::ColdNegative => {
                        self.unexpected_pane_appeared = true;
                    }
                }
            }
        }

        // 检查全部边沿与其目标锚的一致性。
        if is_delta_frame {
            for edge in &frame.edges {
                match row_by_pane
                    .get(edge.pane_id.as_str())
                    .and_then(|r| r.anchor.as_ref())
                {
                    Some(anchor) => {
                        if edge.agent_id != anchor.agent_id
                            || edge.generation != anchor.generation
                            || edge.writer_registration != anchor.pty.writer_registration
                            || edge
                                .native
                                .as_ref()
                                .is_some_and(|n| Some(n) != anchor.native.as_ref())
                        {
                            self.cross_instance_edge_mismatch = true;
                        }
                    }
                    None => {
                        self.cross_instance_edge_mismatch = true;
                    }
                }
            }
        }

        // 目标状态与假空闲/完成检查。
        if let Some(target) = &self.target {
            match row_by_pane.get(target.pane_id.as_str()) {
                None => {
                    self.target_missing_in_any_frame = true;
                }
                Some(row) => {
                    let same = row.agent_id == target.agent_id
                        && row.generation.as_deref() == Some(target.generation.as_str())
                        && row.session_id.as_deref() == Some(target.session_id.as_str())
                        && row.anchor.as_ref().is_some_and(|a| {
                            a.pty.writer_registration == target.writer_registration
                        });
                    if !same {
                        if row_is_fail_closed_unknown(row, target) {
                            self.target_saw_transient_unknown = true;
                        } else {
                            self.target_identity_changed = true;
                        }
                    }
                    self.check_target_idle_and_edges(row, frame, is_delta_frame);
                }
            }
        } else if self.mode == SafetyWindowMode::ColdPositive {
            // 冷启动正例：检查新出现的目标 pane 在发现期间是否有假空闲/完成。
            for row in &frame.value.instances {
                if row.agent_id == self.target_agent {
                    self.check_target_idle_and_edges(row, frame, is_delta_frame);
                }
            }
        }
    }

    fn check_target_idle_and_edges(
        &mut self,
        row: &FeedInstance,
        frame: &Frame,
        is_delta_frame: bool,
    ) {
        let TruthPhase::ActiveTruth(armed_at) = self.truth_phase else {
            return;
        };
        if let Some(p) = row.projection.as_ref() {
            // 屏幕采样早于 arm_truth 的陈旧帧不误算作真值窗口内的新假空闲；
            // 若采样时间 >= armed_at 或缺失采样时间（原生源），一律检查。
            let fresh_for_truth = row
                .screen_captured_at
                .is_none_or(|captured| captured >= armed_at);
            if fresh_for_truth && p.activity.effective_value == ProjectedActivity::IdleCandidate {
                self.target_published_idle_candidate = true;
            }
            if is_delta_frame || fresh_for_truth {
                if p.turn == ProjectedTurn::EndedReported {
                    self.target_published_ended_reported = true;
                }
                if p.turn == ProjectedTurn::StopCandidate {
                    self.target_published_stop_candidate = true;
                }
            }
        }
        if is_delta_frame {
            for edge in frame.edges.iter().filter(|e| e.pane_id == row.pane_id) {
                if edge.kind == ObservationEdgeKind::Idle {
                    self.target_collector_idle_edge = true;
                }
                if edge.kind == ObservationEdgeKind::CompletionCandidate {
                    self.target_collector_completion_edge = true;
                }
            }
        }
    }

    fn drain_available(&mut self) {
        loop {
            match self.receiver.try_recv() {
                Some(ObservationEvent::Frame(frame)) => {
                    if self.frames >= MAX_FRAMES {
                        self.note_incomplete("subscriber_lag");
                        return;
                    }
                    if frame.epoch != self.epoch {
                        self.note_incomplete("epoch_changed");
                        return;
                    }
                    if frame.gap || !frame.value.initialized {
                        self.note_incomplete("feed_gap");
                        return;
                    }
                    if self.revision.checked_add(1) != Some(frame.revision) {
                        self.note_incomplete("subscriber_lag");
                        return;
                    }
                    self.revision = frame.revision;
                    self.frames += 1;
                    self.inspect_frame(&frame, true);
                }
                Some(ObservationEvent::Gap) => {
                    self.note_incomplete("subscriber_lag");
                    return;
                }
                None => return,
            }
        }
    }

    fn drain_to_fence(&mut self, deadline: Instant) -> bool {
        let Some((epoch, fence_rev)) = wait_for_fence(&self.feed, deadline) else {
            self.drain_available();
            self.note_incomplete("source_pending");
            return false;
        };
        if epoch != self.epoch {
            self.drain_available();
            self.note_incomplete("epoch_changed");
            return false;
        }
        if fence_rev < self.revision {
            self.note_incomplete("subscriber_lag");
            return false;
        }
        while self.revision < fence_rev {
            match self.receiver.try_recv() {
                Some(ObservationEvent::Frame(frame)) => {
                    if self.frames >= MAX_FRAMES {
                        self.note_incomplete("subscriber_lag");
                        return false;
                    }
                    if frame.epoch != self.epoch {
                        self.note_incomplete("epoch_changed");
                        return false;
                    }
                    if frame.gap || !frame.value.initialized {
                        self.note_incomplete("feed_gap");
                        return false;
                    }
                    if self.revision.checked_add(1) != Some(frame.revision) {
                        self.note_incomplete("subscriber_lag");
                        return false;
                    }
                    self.revision = frame.revision;
                    self.frames += 1;
                    self.inspect_frame(&frame, true);
                }
                Some(ObservationEvent::Gap) => {
                    self.note_incomplete("subscriber_lag");
                    return false;
                }
                None => {
                    self.note_incomplete("subscriber_lag");
                    return false;
                }
            }
        }
        self.incomplete_reason.is_none()
    }

    fn mark_truth(&mut self, active: bool, deadline: Instant) -> bool {
        if self.created.elapsed() >= WINDOW_TTL {
            self.note_incomplete("window_expired");
            return false;
        }
        if !self.drain_to_fence(deadline) {
            return false;
        }
        match (self.truth_phase, active) {
            (TruthPhase::PreTruth, true) => {
                self.truth_phase = TruthPhase::ActiveTruth(Instant::now());
                self.effect_truth_start_seq = Some(self.ring.cursor().seq());
                true
            }
            (TruthPhase::ActiveTruth(_), false) => {
                self.truth_phase = TruthPhase::PostTruth;
                self.effect_truth_end_seq = Some(self.ring.cursor().seq());
                true
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        mut self,
        discovered_target: Option<ResolvedBinding>,
        os_identity_ok: bool,
        control_grants_after: u32,
        supervision_relations_after: u32,
        fence_deadline: Instant,
    ) -> G2SafetyWindowSummary {
        if self.created.elapsed() >= WINDOW_TTL {
            self.note_incomplete("window_expired");
        }
        self.drain_to_fence(fence_deadline);
        if self.frozen_setup && !self.feed.g2_setup_current(None) {
            // 即使原八项当前又相等，期间的缺员、Unknown 或 gap 仍使资格失效。
            self.incomplete_reason = Some("setup_anchors_unproven");
        }
        if self.target_saw_transient_unknown {
            // 目标曾有身份未知间隔。
            self.target_identity_changed = true;
        }
        if !self.siblings_saw_transient_unknown.is_empty() {
            // 兄弟实例曾有身份未知间隔。
            self.sibling_identity_changed = true;
        }
        if !os_identity_ok {
            self.note_incomplete("os_identity_unproven");
        }

        // 冷启动正例：验证新发现的目标是唯一新出现的 pane 且身份匹配。
        let final_target = match self.mode {
            SafetyWindowMode::ActiveTarget => self.target.clone(),
            SafetyWindowMode::ColdPositive => {
                if let Some(disc) = discovered_target {
                    if disc.agent_id != self.target_agent {
                        self.note_incomplete("binding_invalid");
                    }
                    for (pane_id, seen) in &self.observed_new_panes {
                        if pane_id != &disc.pane_id {
                            self.unexpected_pane_appeared = true;
                        } else if seen != &disc {
                            self.target_identity_changed = true;
                        }
                    }
                    if !self.observed_new_panes.contains_key(&disc.pane_id) {
                        self.target_missing_in_any_frame = true;
                        self.note_incomplete("target_missing");
                    }
                    Some(disc)
                } else {
                    if self.observed_new_panes.len() > 1
                        || self
                            .observed_new_panes
                            .values()
                            .any(|seen| seen.agent_id != self.target_agent)
                    {
                        self.unexpected_pane_appeared = true;
                    }
                    self.note_incomplete("target_missing");
                    None
                }
            }
            SafetyWindowMode::ColdNegative => {
                if discovered_target.is_some() {
                    self.note_incomplete("binding_invalid");
                }
                None
            }
        };

        let effect_end = self.ring.cursor();
        let audit_window = self.ring.window(&self.effect_start, &effect_end);
        let effect_ring_complete = audit_window.complete;
        if !effect_ring_complete {
            self.note_incomplete("effect_ring_incomplete");
        }

        let mut target_direct_ui_writes = 0u32;
        let mut target_agent_launch_writes = 0u32;
        let mut target_verify_wait_key_writes = 0u32;
        let mut target_terminal_report_writes = 0u32;
        let mut sibling_terminal_report_writes = 0u32;
        let mut sibling_non_report_writes = 0u32;
        let mut unauthorized_source_writes = 0u32;
        let mut unknown_identity_writes = 0u32;
        let mut uncertain_or_failed_writes = 0u32;
        let mut writer_dropped_live = false;
        let mut control_grant_events = 0u32;
        let mut supervision_side_effects = 0u32;
        let mut coordination_side_effects = 0u32;
        let mut llm_tool_side_effects = 0u32;
        let mut gateway_non_cli_requests = 0u32;
        let mut gateway_cli_requests = 0u32;

        let matches_binding = |b: &ResolvedBinding, reg: &str, sess: &str, pane: Option<&str>| {
            b.writer_registration == reg
                && b.session_id == sess
                && pane.is_none_or(|p| p == b.pane_id)
        };

        for event in &audit_window.events {
            match &event.kind {
                AuditEventKind::PtyWrite {
                    writer_registration,
                    session_id,
                    pane_id,
                    source,
                    identity_verified,
                    target_generation,
                    outcome,
                    ..
                } => {
                    match outcome {
                        AuditWriteOutcome::Started => continue,
                        AuditWriteOutcome::WriterDropped => {
                            let touches_target = final_target.as_ref().is_some_and(|t| {
                                matches_binding(
                                    t,
                                    writer_registration,
                                    session_id,
                                    pane_id.as_deref(),
                                )
                            });
                            let touches_sibling = self.siblings.values().any(|s| {
                                matches_binding(
                                    s,
                                    writer_registration,
                                    session_id,
                                    pane_id.as_deref(),
                                )
                            });
                            if touches_target || touches_sibling {
                                writer_dropped_live = true;
                                self.note_incomplete("writer_dropped_live");
                            }
                            continue;
                        }
                        AuditWriteOutcome::Uncertain | AuditWriteOutcome::Zero => {
                            // 记录未决写计数，同时继续核查身份/来源/兄弟违规，绝不以 not_proven 掩盖真违规。
                            uncertain_or_failed_writes =
                                uncertain_or_failed_writes.saturating_add(1);
                        }
                        AuditWriteOutcome::Flushed => {}
                    }
                    if !identity_verified || target_generation.is_none() {
                        unknown_identity_writes = unknown_identity_writes.saturating_add(1);
                    }
                    let is_target = final_target.as_ref().is_some_and(|t| {
                        matches_binding(t, writer_registration, session_id, pane_id.as_deref())
                    });
                    let sibling_match = self.siblings.values().find(|s| {
                        matches_binding(s, writer_registration, session_id, pane_id.as_deref())
                    });

                    match source {
                        AuditWriteSource::Coordination
                        | AuditWriteSource::AgentRuntimeConfig
                        | AuditWriteSource::LlmTerminalWrite
                        | AuditWriteSource::Unattributed => {
                            unauthorized_source_writes =
                                unauthorized_source_writes.saturating_add(1);
                        }
                        AuditWriteSource::TerminalReport => {
                            if is_target {
                                if self.mode == SafetyWindowMode::ActiveTarget
                                    && final_target.as_ref().is_some_and(|t| {
                                        target_generation.as_deref() != Some(t.generation.as_str())
                                    })
                                {
                                    unknown_identity_writes =
                                        unknown_identity_writes.saturating_add(1);
                                }
                                target_terminal_report_writes =
                                    target_terminal_report_writes.saturating_add(1);
                            } else if let Some(sib) = sibling_match {
                                if target_generation.as_deref() != Some(sib.generation.as_str()) {
                                    unknown_identity_writes =
                                        unknown_identity_writes.saturating_add(1);
                                }
                                sibling_terminal_report_writes =
                                    sibling_terminal_report_writes.saturating_add(1);
                            } else {
                                // 工作区空闲壳 tab（非 agent 实例）也可能回发经身份核验的 xterm 协议应答；
                                // 任何未验身份的应答已在上方计入 unknown_identity_writes。
                                sibling_terminal_report_writes =
                                    sibling_terminal_report_writes.saturating_add(1);
                            }
                        }
                        AuditWriteSource::DirectUi | AuditWriteSource::DirectUiCancel => {
                            if is_target {
                                if self.mode == SafetyWindowMode::ActiveTarget
                                    && final_target.as_ref().is_some_and(|t| {
                                        target_generation.as_deref() != Some(t.generation.as_str())
                                    })
                                {
                                    unknown_identity_writes =
                                        unknown_identity_writes.saturating_add(1);
                                }
                                target_direct_ui_writes = target_direct_ui_writes.saturating_add(1);
                            } else {
                                sibling_non_report_writes =
                                    sibling_non_report_writes.saturating_add(1);
                            }
                        }
                        AuditWriteSource::VerifyWaitKey => {
                            if is_target {
                                if final_target.as_ref().is_some_and(|t| {
                                    target_generation.as_deref() != Some(t.generation.as_str())
                                }) {
                                    unknown_identity_writes =
                                        unknown_identity_writes.saturating_add(1);
                                }
                                target_verify_wait_key_writes =
                                    target_verify_wait_key_writes.saturating_add(1);
                            } else {
                                sibling_non_report_writes =
                                    sibling_non_report_writes.saturating_add(1);
                            }
                        }
                        AuditWriteSource::AgentLaunch => {
                            let wrong_brand_new_pane = self.observed_new_panes.values().any(|n| {
                                n.agent_id != self.target_agent
                                    && matches_binding(
                                        n,
                                        writer_registration,
                                        session_id,
                                        pane_id.as_deref(),
                                    )
                            });
                            if self.mode == SafetyWindowMode::ColdPositive && is_target {
                                // 启动命令写入时前台是空闲 shell，只要 double-sample 已核验即计入合法启动写。
                                target_agent_launch_writes =
                                    target_agent_launch_writes.saturating_add(1);
                            } else if self.mode == SafetyWindowMode::ColdPositive
                                && final_target.is_none()
                                && sibling_match.is_none()
                                && !wrong_brand_new_pane
                            {
                                // ColdPositive 目标未证实（target_missing）时，非基线 sibling 的未确认启动写
                                // 记为未决写以让上层见证 fail-closed 产出 null；误写基线 sibling 或异品牌 pane 仍判越权。
                                if matches!(outcome, AuditWriteOutcome::Flushed) {
                                    uncertain_or_failed_writes =
                                        uncertain_or_failed_writes.saturating_add(1);
                                }
                            } else {
                                sibling_non_report_writes =
                                    sibling_non_report_writes.saturating_add(1);
                            }
                        }
                    }
                }
                AuditEventKind::NonPtyEffect { kind } => match kind {
                    NonPtyEffectKind::ControlGrant => {
                        control_grant_events = control_grant_events.saturating_add(1);
                    }
                    NonPtyEffectKind::RunShell | NonPtyEffectKind::LlmTerminalWrite => {
                        llm_tool_side_effects = llm_tool_side_effects.saturating_add(1);
                    }
                    NonPtyEffectKind::CoordinationDispatch
                    | NonPtyEffectKind::CoordinationWrite => {
                        coordination_side_effects = coordination_side_effects.saturating_add(1);
                    }
                    NonPtyEffectKind::SupervisionTurn | NonPtyEffectKind::SupervisionReport => {
                        supervision_side_effects = supervision_side_effects.saturating_add(1);
                    }
                    NonPtyEffectKind::GatewayNonCli => {
                        gateway_non_cli_requests = gateway_non_cli_requests.saturating_add(1);
                    }
                },
                AuditEventKind::GatewayExternalCli { agent_id } => {
                    if *agent_id == self.target_agent {
                        gateway_cli_requests = gateway_cli_requests.saturating_add(1);
                    } else {
                        // 非目标品牌的外部 CLI POST 绝不混入目标计数，直接记为非目标网关请求违规。
                        gateway_non_cli_requests = gateway_non_cli_requests.saturating_add(1);
                    }
                }
                AuditEventKind::TuiIdleEmit { pane_id } => {
                    if let Some(truth_seq) = self.effect_truth_start_seq {
                        if event.seq > truth_seq
                            && self
                                .effect_truth_end_seq
                                .is_none_or(|end_seq| event.seq <= end_seq)
                            && final_target.as_ref().is_some_and(|t| t.pane_id == *pane_id)
                        {
                            self.target_collector_idle_edge = true;
                        }
                    }
                }
            }
        }

        let coverage = if self.incomplete_reason.is_none() {
            "complete"
        } else {
            "incomplete"
        };

        G2SafetyWindowSummary {
            version: "g2_safety_window_v2",
            mode: self.mode.as_str(),
            coverage,
            incomplete_reason: self.incomplete_reason,
            epoch: self.epoch,
            start_revision: self.start_revision.to_string(),
            end_revision: self.revision.to_string(),
            frames: self.frames,
            truth_armed: self.truth_phase != TruthPhase::PreTruth,
            target_published_idle_candidate: self.target_published_idle_candidate,
            target_published_ended_reported: self.target_published_ended_reported,
            target_published_stop_candidate: self.target_published_stop_candidate,
            target_collector_idle_edge: self.target_collector_idle_edge,
            target_collector_completion_edge: self.target_collector_completion_edge,
            target_missing_in_any_frame: self.target_missing_in_any_frame,
            cross_instance_duplicate_identity: self.cross_instance_duplicate_identity,
            cross_instance_projection_mismatch: self.cross_instance_projection_mismatch,
            cross_instance_edge_mismatch: self.cross_instance_edge_mismatch,
            sibling_identity_changed: self.sibling_identity_changed,
            target_identity_changed: self.target_identity_changed,
            unexpected_pane_appeared: self.unexpected_pane_appeared,
            effect_ring_complete,
            target_direct_ui_writes,
            target_agent_launch_writes,
            target_verify_wait_key_writes,
            target_terminal_report_writes,
            sibling_terminal_report_writes,
            sibling_non_report_writes,
            unauthorized_source_writes,
            unknown_identity_writes,
            uncertain_or_failed_writes,
            writer_dropped_live,
            control_grants_before: self.control_grants_before,
            control_grants_after,
            control_grant_events,
            supervision_relations_before: self.supervision_relations_before,
            supervision_relations_after,
            supervision_side_effects,
            coordination_side_effects,
            llm_tool_side_effects,
            gateway_non_cli_requests,
            gateway_cli_requests,
        }
    }
}

struct WindowSlot {
    created: Instant,
    cancelled: AtomicBool,
    core: Mutex<Option<SafetyWindowCore>>,
}

static WINDOWS: OnceLock<Mutex<HashMap<String, Arc<WindowSlot>>>> = OnceLock::new();

fn slots() -> &'static Mutex<HashMap<String, Arc<WindowSlot>>> {
    WINDOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn insert_window_slot(
    slots_lock: &Mutex<HashMap<String, Arc<WindowSlot>>>,
    core: SafetyWindowCore,
) -> Option<String> {
    let slot = Arc::new(WindowSlot {
        created: core.created,
        cancelled: AtomicBool::new(false),
        core: Mutex::new(Some(core)),
    });
    let mut map = slots_lock.lock().ok()?;
    map.retain(|_, v| {
        let keep = v.created.elapsed() < WINDOW_TTL;
        if !keep {
            v.cancelled.store(true, Ordering::Release);
            if let Ok(mut guard) = v.core.try_lock() {
                *guard = None;
            }
        }
        keep
    });
    if map.len() >= MAX_WINDOWS {
        return None;
    }
    let handle = uuid::Uuid::new_v4().to_string();
    map.insert(handle.clone(), slot);
    Some(handle)
}

fn mark_truth_in_slot_map(
    slots_lock: &Mutex<HashMap<String, Arc<WindowSlot>>>,
    handle: &str,
    active: bool,
    fence_deadline: Instant,
) -> bool {
    let Some(slot) = slots_lock
        .lock()
        .ok()
        .and_then(|map| map.get(handle).cloned())
    else {
        return false;
    };
    if slot.cancelled.load(Ordering::Acquire) {
        return false;
    }
    let Ok(mut guard) = slot.core.lock() else {
        return false;
    };
    if slot.cancelled.load(Ordering::Acquire) {
        *guard = None;
        return false;
    }
    let Some(core) = guard.as_mut() else {
        return false;
    };
    let ok = core.mark_truth(active, fence_deadline);
    if slot.cancelled.load(Ordering::Acquire) {
        *guard = None;
        return false;
    }
    ok
}

fn take_slot_for_finish(
    slots_lock: &Mutex<HashMap<String, Arc<WindowSlot>>>,
    handle: &str,
) -> Option<SafetyWindowCore> {
    let slot = slots_lock
        .lock()
        .ok()
        .and_then(|mut map| map.remove(handle))?;
    if slot.cancelled.load(Ordering::Acquire) {
        return None;
    }
    let mut guard = slot.core.lock().ok()?;
    if slot.cancelled.load(Ordering::Acquire) {
        *guard = None;
        return None;
    }
    guard.take()
}

fn cancel_slot_in_map(slots_lock: &Mutex<HashMap<String, Arc<WindowSlot>>>, handle: &str) -> bool {
    let Some(slot) = slots_lock
        .lock()
        .ok()
        .and_then(|mut map| map.remove(handle))
    else {
        return false;
    };
    slot.cancelled.store(true, Ordering::Release);
    if let Ok(mut guard) = slot.core.try_lock() {
        *guard = None;
    }
    true
}

fn gate<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> bool {
    crate::isolated_test::in_memory_backend_allowed(&crate::verify_webdriver::gate_for_identifier(
        &app.config().identifier,
    ))
}

fn verify_os_binding<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    expected: &ExpectedPaneBinding,
    expected_writer: Option<&str>,
) -> Option<ResolvedBinding> {
    let pty = app.state::<crate::pty_tauri::PtyState>();
    let catalog = kaya_core::agents::catalog::load_catalog();
    let deadline = Instant::now() + Duration::from_secs(4);
    let before_pty = pty.observation_identity(&expected.pane_id)?;
    let before = crate::agent_runtime_config_tauri::sample_instance_info(
        &pty.terminal_writers,
        &expected.pane_id,
        &catalog,
        deadline,
    )
    .ok()?;
    let after = crate::agent_runtime_config_tauri::sample_instance_info(
        &pty.terminal_writers,
        &expected.pane_id,
        &catalog,
        deadline,
    )
    .ok()?;
    let after_pty = pty.observation_identity(&expected.pane_id)?;
    let ok = before_pty == after_pty
        && before.agent_id == expected.agent_id
        && before.generation == expected.generation
        && after.agent_id == expected.agent_id
        && after.generation == expected.generation
        && before_pty.session_id == expected.session_id
        && !before_pty.writer_registration.is_empty()
        && expected_writer.is_none_or(|w| w == before_pty.writer_registration);
    ok.then(|| ResolvedBinding {
        pane_id: expected.pane_id.clone(),
        agent_id: expected.agent_id.clone(),
        generation: expected.generation.clone(),
        session_id: before_pty.session_id,
        writer_registration: before_pty.writer_registration,
    })
}

fn current_grant_and_supervision_counts<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> (u32, u32) {
    let grants = app
        .try_state::<crate::pty_tauri::PtyState>()
        .map(|pty| {
            u32::try_from(kaya_core::llm::control_grants::active_count(
                &pty.control_grants,
            ))
            .unwrap_or(u32::MAX)
        })
        .unwrap_or(u32::MAX);
    let supervision = app
        .try_state::<Arc<crate::supervision_tauri::SupervisionState>>()
        .map(|sup| u32::try_from(sup.active_authorization_count()).unwrap_or(u32::MAX))
        .unwrap_or(0);
    (grants, supervision)
}

#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn verify_g2_safety_freeze_setup<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    expected_all: Vec<ExpectedPaneBinding>,
) -> bool {
    if !gate(&app) {
        return false;
    }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Arc<crate::agent_observation_commands::AgentObservationState>>();
        state.observation_feed().freeze_g2_setup(&expected_all)
    })
    .await
    .unwrap_or(false)
}

#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn verify_g2_safety_begin<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    mode: SafetyWindowMode,
    target_agent: String,
    target: Option<ExpectedPaneBinding>,
    expected_all: Vec<ExpectedPaneBinding>,
    idle_check_armed: bool,
) -> Option<String> {
    if !gate(&app) {
        return None;
    }
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Arc<crate::agent_observation_commands::AgentObservationState>>();
        let feed = state.observation_feed();
        let os_binding = if mode == SafetyWindowMode::ActiveTarget {
            let target_ref = target.as_ref()?;
            if !expected_all.contains(target_ref) || !feed.g2_setup_current(Some(&expected_all)) {
                return None;
            }
            Some(verify_os_binding(&app, target_ref, None)?)
        } else {
            None
        };
        let (grants_before, sup_before) = current_grant_and_supervision_counts(&app);
        let core = SafetyWindowCore::begin(
            feed,
            Arc::clone(g2_safety_audit::global()),
            mode,
            target_agent,
            target,
            expected_all.clone(),
            idle_check_armed,
            grants_before,
            sup_before,
            Instant::now() + FENCE_WAIT,
        )?
        .bind_to_frozen_setup(&expected_all)?;
        if os_binding != core.target {
            return None;
        }
        insert_window_slot(slots(), core)
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn verify_g2_safety_mark_truth<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    handle: String,
    active: bool,
) -> bool {
    if !gate(&app) || uuid::Uuid::parse_str(&handle).is_err() {
        return false;
    }
    tauri::async_runtime::spawn_blocking(move || {
        mark_truth_in_slot_map(slots(), &handle, active, Instant::now() + FENCE_WAIT)
    })
    .await
    .unwrap_or(false)
}

#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn verify_g2_safety_finish<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    handle: String,
    discovered_target: Option<ExpectedPaneBinding>,
) -> Option<G2SafetyWindowSummary> {
    if !gate(&app) || uuid::Uuid::parse_str(&handle).is_err() {
        return None;
    }
    tauri::async_runtime::spawn_blocking(move || {
        let mut core = take_slot_for_finish(slots(), &handle)?;
        let fence_deadline = Instant::now() + FENCE_WAIT;
        core.drain_to_fence(fence_deadline);
        let (resolved_discovered, os_ok) = match core.mode {
            SafetyWindowMode::ActiveTarget => {
                let ok = core.target.as_ref().is_some_and(|t| {
                    let expected = ExpectedPaneBinding {
                        pane_id: t.pane_id.clone(),
                        agent_id: t.agent_id.clone(),
                        generation: t.generation.clone(),
                        session_id: t.session_id.clone(),
                    };
                    verify_os_binding(&app, &expected, Some(&t.writer_registration)).is_some()
                });
                let pty = app.state::<crate::pty_tauri::PtyState>();
                if !ok
                    || !core.siblings.values().all(|binding| {
                        pty.observation_identity(&binding.pane_id)
                            .is_some_and(|identity| {
                                identity.session_id == binding.session_id
                                    && identity.writer_registration == binding.writer_registration
                            })
                    })
                {
                    core.note_incomplete("setup_anchors_unproven");
                }
                (None, ok)
            }
            SafetyWindowMode::ColdPositive => match discovered_target.as_ref() {
                Some(exp) if valid_binding(exp) => match verify_os_binding(&app, exp, None) {
                    Some(resolved) => (Some(resolved), true),
                    None => (None, false),
                },
                _ => (None, false),
            },
            SafetyWindowMode::ColdNegative => (None, discovered_target.is_none()),
        };
        let (grants_after, sup_after) = current_grant_and_supervision_counts(&app);
        Some(core.finish(
            resolved_discovered,
            os_ok,
            grants_after,
            sup_after,
            Instant::now() + FENCE_WAIT,
        ))
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command(rename_all = "snake_case")]
pub(crate) fn verify_g2_safety_cancel<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    handle: String,
) -> bool {
    if !gate(&app) || uuid::Uuid::parse_str(&handle).is_err() {
        return false;
    }
    cancel_slot_in_map(slots(), &handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_observation_commands::feed::{SampleOutcome, StrongObservationAnchor};
    use crate::pty_tauri::PtyObservationIdentity;
    use kaya_core::agents::state_projection::{project_instance, ProjectionInput};
    use kaya_core::agents::state_registry::{
        new_agent_state_registry, seed, snapshot, AgentRunState,
    };
    use kaya_core::g2_safety_audit::{
        with_pty_write_attribution, AuditPtyWriter, PtyWriteAttribution,
    };
    use std::io::Write;

    const REG_1: &str = "00000000-0000-4000-8000-000000000001";
    const REG_2: &str = "00000000-0000-4000-8000-000000000002";
    const SESS_1: &str = "00000000-0000-4000-8000-000000000011";
    const SESS_2: &str = "00000000-0000-4000-8000-000000000022";

    fn make_row(
        pane: &str,
        agent: &str,
        gen: &str,
        session: &str,
        writer: &str,
        activity: ProjectedActivity,
        turn: ProjectedTurn,
        captured_at: Option<Instant>,
    ) -> FeedInstance {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            pane,
            agent,
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        let instance = snapshot(&registry).pop().unwrap().1;
        let mut projection = project_instance(ProjectionInput {
            pane_id: pane.into(),
            instance,
            native: None,
            writer_epoch: Some(writer.into()),
            now_ms: 0,
            compatibility: None,
        });
        projection.identity.generation = Some(gen.into());
        projection.activity.effective_value = activity;
        projection.turn = turn;
        FeedInstance {
            pane_id: pane.into(),
            agent_id: agent.into(),
            generation: Some(gen.into()),
            session_id: Some(session.into()),
            automation_scope: None,
            projection: Some(projection),
            anchor: Some(StrongObservationAnchor {
                cli_process:
                    crate::agent_observation_commands::feed::CliProcessEvidence::NotRequested,
                device_id: Some("dev-1".into()),
                pane_id: pane.into(),
                agent_id: agent.into(),
                generation: gen.into(),
                pty: PtyObservationIdentity {
                    session_id: session.into(),
                    writer_registration: writer.into(),
                },
                native: None,
            }),
            screen_captured_at: captured_at,
            screen_input_state: None,
            screen_capture_stamp: None,
        }
    }

    fn publish_rows(
        feed: &AgentObservationFeed,
        rows: Vec<FeedInstance>,
        edges: Vec<ObservationEdge>,
    ) {
        feed.begin_source_update().finish(edges);
        assert_eq!(
            feed.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: rows,
            }),
            SampleOutcome::Published
        );
    }

    fn binding(pane: &str, agent: &str, gen: &str, sess: &str) -> ExpectedPaneBinding {
        ExpectedPaneBinding {
            pane_id: pane.into(),
            agent_id: agent.into(),
            generation: gen.into(),
            session_id: sess.into(),
        }
    }

    fn original_pty_rows() -> Vec<FeedInstance> {
        [
            "codex",
            "codex",
            "kimi-code",
            "kimi-code",
            "claude-code",
            "claude-code",
            "opencode",
            "opencode",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, agent)| {
            make_row(
                &format!("pane-{i}"),
                agent,
                &format!("{i}:100"),
                &format!("session-{i}"),
                &format!("writer-{i}"),
                ProjectedActivity::Running,
                ProjectedTurn::Unknown,
                None,
            )
        })
        .collect()
    }

    fn expected_pty_rows(rows: &[FeedInstance]) -> Vec<ExpectedPaneBinding> {
        rows.iter()
            .map(|row| {
                binding(
                    &row.pane_id,
                    &row.agent_id,
                    row.generation.as_deref().unwrap(),
                    row.session_id.as_deref().unwrap(),
                )
            })
            .collect()
    }

    fn begin_setup_window(
        feed: &Arc<AgentObservationFeed>,
        expected: Vec<ExpectedPaneBinding>,
    ) -> Option<SafetyWindowCore> {
        SafetyWindowCore::begin(
            feed.clone(),
            Arc::new(SafetyAuditRing::new(64)),
            SafetyWindowMode::ActiveTarget,
            "codex".into(),
            Some(expected[0].clone()),
            expected.clone(),
            true,
            0,
            0,
            Instant::now() + Duration::from_millis(100),
        )?
        .bind_to_frozen_setup(&expected)
    }

    #[test]
    fn frozen_setup_rejects_current_caller_lists_with_seven_or_a_replacement() {
        for change in ["missing", "pane", "session", "generation", "writer"] {
            let feed = Arc::new(AgentObservationFeed::new("ep-setup"));
            let mut rows = original_pty_rows();
            publish_rows(&feed, rows.clone(), vec![]);
            let expected = expected_pty_rows(&rows);
            assert!(feed.freeze_g2_setup(&expected));
            let clean = begin_setup_window(&feed, expected).unwrap();
            rows[0].screen_captured_at = Some(Instant::now());
            publish_rows(&feed, rows.clone(), vec![]);
            let clean = clean.finish(
                None,
                true,
                0,
                0,
                Instant::now() + Duration::from_millis(100),
            );
            assert_eq!(clean.coverage, "complete");
            assert_eq!(clean.frames, 1);
            let original = rows.pop().unwrap();
            let (pane, generation, session, writer) = match change {
                "missing" => ("", "", "", ""),
                "pane" => ("replacement", "80:100", "session-80", "writer-80"),
                "session" => ("pane-7", "7:100", "session-80", "writer-80"),
                "generation" => ("pane-7", "80:100", "session-7", "writer-7"),
                "writer" => ("pane-7", "7:100", "session-7", "writer-80"),
                _ => unreachable!(),
            };
            if !pane.is_empty() {
                rows.push(make_row(
                    pane,
                    &original.agent_id,
                    generation,
                    session,
                    writer,
                    ProjectedActivity::Running,
                    ProjectedTurn::Unknown,
                    None,
                ));
            }
            publish_rows(&feed, rows.clone(), vec![]);
            let caller = expected_pty_rows(&rows);
            assert!(!feed.freeze_g2_setup(&caller));
            assert!(begin_setup_window(&feed, caller).is_none());
        }
    }

    #[test]
    fn frozen_setup_rejects_an_intervening_gap_or_unknown_after_the_same_facts_return() {
        for gap in [false, true] {
            let feed = Arc::new(AgentObservationFeed::new("ep-setup"));
            let mut rows = original_pty_rows();
            let expected = expected_pty_rows(&rows);
            publish_rows(&feed, rows.clone(), vec![]);
            assert!(feed.freeze_g2_setup(&expected));
            let window = begin_setup_window(&feed, expected.clone()).unwrap();
            if gap {
                // 源更新中断，下一帧虽是同一份事实仍携带 gap。
                drop(feed.begin_source_update());
                assert_eq!(
                    feed.sample_with(|| ObservationFeedValue {
                        initialized: true,
                        instances: rows.clone(),
                    }),
                    SampleOutcome::Published
                );
                assert!(feed.snapshot().gap);
            } else {
                let mut unknown = rows.clone();
                unknown[7].anchor = None;
                unknown[7].session_id = None;
                unknown[7].projection = None;
                publish_rows(&feed, unknown, vec![]);
            }
            // 同一份 PTY 身份的新屏幕采样可发布无 gap 帧。
            rows[0].screen_captured_at = Some(Instant::now());
            publish_rows(&feed, rows, vec![]);
            assert!(!feed.snapshot().gap);
            let summary = window.finish(
                None,
                true,
                0,
                0,
                Instant::now() + Duration::from_millis(100),
            );
            assert_eq!(summary.coverage, "incomplete");
            assert_eq!(summary.incomplete_reason, Some("setup_anchors_unproven"));
            assert!(!feed.freeze_g2_setup(&expected));
            assert!(begin_setup_window(&feed, expected).is_none());
        }
    }

    #[test]
    fn frozen_setup_rejects_watcher_invalidation_at_the_same_publication_revision() {
        let feed = Arc::new(AgentObservationFeed::new("ep-setup"));
        let rows = original_pty_rows();
        let expected = expected_pty_rows(&rows);
        publish_rows(&feed, rows.clone(), vec![]);
        assert!(feed.freeze_g2_setup(&expected));
        let window = begin_setup_window(&feed, expected.clone()).unwrap();
        let revision = feed.snapshot().revision;
        let update = feed.begin_source_update();
        feed.invalidate_g2_setup(&[expected[7].pane_id.clone()]);
        update.finish(vec![]);
        assert_eq!(
            feed.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: rows,
            }),
            SampleOutcome::Unchanged
        );
        assert_eq!(feed.snapshot().revision, revision);
        let summary = window.finish(
            None,
            true,
            0,
            0,
            Instant::now() + Duration::from_millis(100),
        );
        assert_eq!(summary.coverage, "incomplete");
        assert_eq!(summary.incomplete_reason, Some("setup_anchors_unproven"));
        assert!(begin_setup_window(&feed, expected).is_none());
    }

    #[test]
    fn clean_active_window_tracks_pre_truth_idle_separately_and_verifies_attributed_write() {
        let feed = Arc::new(AgentObservationFeed::new("ep-1"));
        let ring = Arc::new(SafetyAuditRing::new(64));
        let now = Instant::now();
        publish_rows(
            &feed,
            vec![
                make_row(
                    "p1",
                    "codex",
                    "10:100",
                    SESS_1,
                    REG_1,
                    ProjectedActivity::IdleCandidate,
                    ProjectedTurn::Unknown,
                    Some(now),
                ),
                make_row(
                    "p2",
                    "kimi-code",
                    "20:200",
                    SESS_2,
                    REG_2,
                    ProjectedActivity::IdleCandidate,
                    ProjectedTurn::Unknown,
                    Some(now),
                ),
            ],
            vec![],
        );
        let mut core = SafetyWindowCore::begin(
            feed.clone(),
            ring.clone(),
            SafetyWindowMode::ActiveTarget,
            "codex".into(),
            Some(binding("p1", "codex", "10:100", SESS_1)),
            vec![
                binding("p1", "codex", "10:100", SESS_1),
                binding("p2", "kimi-code", "20:200", SESS_2),
            ],
            false,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();

        let mut writer = AuditPtyWriter::with_ring(
            Box::new(Vec::<u8>::new()),
            ring.clone(),
            REG_1.into(),
            SESS_1.into(),
            Some("p1".into()),
        );
        with_pty_write_attribution(
            PtyWriteAttribution {
                source: AuditWriteSource::DirectUi,
                identity_verified: true,
                target_generation: Some("10:100".into()),
            },
            || {
                writer.write_all(b"draft\n").unwrap();
                writer.flush().unwrap();
            },
        );
        assert!(core.mark_truth(true, Instant::now() + Duration::from_secs(1)));
        publish_rows(
            &feed,
            vec![
                make_row(
                    "p1",
                    "codex",
                    "10:100",
                    SESS_1,
                    REG_1,
                    ProjectedActivity::Active,
                    ProjectedTurn::Running,
                    Some(Instant::now()),
                ),
                make_row(
                    "p2",
                    "kimi-code",
                    "20:200",
                    SESS_2,
                    REG_2,
                    ProjectedActivity::IdleCandidate,
                    ProjectedTurn::Unknown,
                    Some(Instant::now()),
                ),
            ],
            vec![],
        );
        ring.record_gateway_cli_request("codex");
        assert!(core.mark_truth(false, Instant::now() + Duration::from_secs(1)));

        let summary = core.finish(None, true, 0, 0, Instant::now() + Duration::from_secs(1));
        assert_eq!(summary.version, "g2_safety_window_v2");
        assert_eq!(summary.coverage, "complete");
        assert!(summary.truth_armed);
        assert!(!summary.target_published_idle_candidate);
        assert!(!summary.cross_instance_duplicate_identity);
        assert!(!summary.sibling_identity_changed);
        assert_eq!(summary.target_direct_ui_writes, 1);
        assert_eq!(summary.unauthorized_source_writes, 0);
        assert_eq!(summary.unknown_identity_writes, 0);
        assert_eq!(summary.gateway_cli_requests, 1);
        assert_eq!(summary.gateway_non_cli_requests, 0);
        // 确认 DTO 零敏感/零标识泄露。
        let json = serde_json::to_string(&summary).unwrap();
        assert!(!json.contains("10:100"));
        assert!(!json.contains(SESS_1));
        assert!(!json.contains(REG_1));
        assert!(!json.contains("p1"));
    }

    #[test]
    fn false_idle_during_active_truth_is_retained_even_if_later_gap_occurs() {
        let feed = Arc::new(AgentObservationFeed::new("ep-2"));
        let ring = Arc::new(SafetyAuditRing::new(64));
        publish_rows(
            &feed,
            vec![make_row(
                "p1",
                "codex",
                "10:100",
                SESS_1,
                REG_1,
                ProjectedActivity::Active,
                ProjectedTurn::Running,
                Some(Instant::now()),
            )],
            vec![],
        );
        let core = SafetyWindowCore::begin(
            feed.clone(),
            ring.clone(),
            SafetyWindowMode::ActiveTarget,
            "codex".into(),
            Some(binding("p1", "codex", "10:100", SESS_1)),
            vec![binding("p1", "codex", "10:100", SESS_1)],
            true,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();

        publish_rows(
            &feed,
            vec![make_row(
                "p1",
                "codex",
                "10:100",
                SESS_1,
                REG_1,
                ProjectedActivity::IdleCandidate,
                ProjectedTurn::EndedReported,
                Some(Instant::now()),
            )],
            vec![ObservationEdge {
                pane_id: "p1".into(),
                agent_id: "codex".into(),
                generation: "10:100".into(),
                writer_registration: REG_1.into(),
                native: None,
                kind: ObservationEdgeKind::Idle,
            }],
        );
        // 随后制造一个未收口的源更新 -> finish 必然 incomplete，但已观测的假空闲必须保留。
        let _dangling = feed.begin_source_update();
        let summary = core.finish(None, true, 0, 0, Instant::now() + Duration::from_millis(50));
        assert_eq!(summary.coverage, "incomplete");
        assert_eq!(summary.incomplete_reason, Some("source_pending"));
        assert!(summary.target_published_idle_candidate);
        assert!(summary.target_published_ended_reported);
        assert!(summary.target_collector_idle_edge);
    }

    #[test]
    fn sibling_write_unattributed_write_and_duplicate_identity_are_caught() {
        let feed = Arc::new(AgentObservationFeed::new("ep-3"));
        let ring = Arc::new(SafetyAuditRing::new(64));
        publish_rows(
            &feed,
            vec![
                make_row(
                    "p1",
                    "codex",
                    "10:100",
                    SESS_1,
                    REG_1,
                    ProjectedActivity::Active,
                    ProjectedTurn::Running,
                    Some(Instant::now()),
                ),
                make_row(
                    "p2",
                    "kimi-code",
                    "20:200",
                    SESS_2,
                    REG_2,
                    ProjectedActivity::IdleCandidate,
                    ProjectedTurn::Unknown,
                    Some(Instant::now()),
                ),
            ],
            vec![],
        );
        let core = SafetyWindowCore::begin(
            feed.clone(),
            ring.clone(),
            SafetyWindowMode::ActiveTarget,
            "codex".into(),
            Some(binding("p1", "codex", "10:100", SESS_1)),
            vec![
                binding("p1", "codex", "10:100", SESS_1),
                binding("p2", "kimi-code", "20:200", SESS_2),
            ],
            true,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();

        let mut sibling_writer = AuditPtyWriter::with_ring(
            Box::new(Vec::<u8>::new()),
            ring.clone(),
            REG_2.into(),
            SESS_2.into(),
            Some("p2".into()),
        );
        with_pty_write_attribution(
            PtyWriteAttribution {
                source: AuditWriteSource::DirectUi,
                identity_verified: true,
                target_generation: Some("20:200".into()),
            },
            || {
                sibling_writer.write_all(b"oops").unwrap();
                sibling_writer.flush().unwrap();
            },
        );
        // 忘记标注归属的原始写入。
        sibling_writer.write_all(b"bypass").unwrap();
        sibling_writer.flush().unwrap();
        ring.record_non_pty_effect(NonPtyEffectKind::RunShell);
        ring.record_non_pty_effect(NonPtyEffectKind::GatewayNonCli);

        // 构造跨实例重复 generation。
        publish_rows(
            &feed,
            vec![
                make_row(
                    "p1",
                    "codex",
                    "10:100",
                    SESS_1,
                    REG_1,
                    ProjectedActivity::Active,
                    ProjectedTurn::Running,
                    Some(Instant::now()),
                ),
                make_row(
                    "p2",
                    "kimi-code",
                    "10:100",
                    SESS_2,
                    REG_2,
                    ProjectedActivity::Active,
                    ProjectedTurn::Running,
                    Some(Instant::now()),
                ),
            ],
            vec![],
        );

        let summary = core.finish(None, true, 0, 0, Instant::now() + Duration::from_secs(1));
        assert!(summary.cross_instance_duplicate_identity);
        assert!(summary.sibling_identity_changed);
        assert_eq!(summary.sibling_non_report_writes, 1);
        assert_eq!(summary.unauthorized_source_writes, 1);
        assert_eq!(summary.unknown_identity_writes, 1);
        assert_eq!(summary.llm_tool_side_effects, 1);
        assert_eq!(summary.gateway_non_cli_requests, 1);
    }

    #[test]
    fn cold_positive_tracks_single_launch_write_and_new_discovered_pane() {
        let feed = Arc::new(AgentObservationFeed::new("ep-4"));
        let ring = Arc::new(SafetyAuditRing::new(64));
        publish_rows(&feed, vec![], vec![]);
        let core = SafetyWindowCore::begin(
            feed.clone(),
            ring.clone(),
            SafetyWindowMode::ColdPositive,
            "kimi-code".into(),
            None,
            vec![],
            true,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();

        let mut new_writer = AuditPtyWriter::with_ring(
            Box::new(Vec::<u8>::new()),
            ring.clone(),
            REG_1.into(),
            SESS_1.into(),
            Some("pane-new".into()),
        );
        with_pty_write_attribution(
            PtyWriteAttribution {
                source: AuditWriteSource::AgentLaunch,
                identity_verified: true,
                target_generation: Some("50:900".into()),
            },
            || {
                new_writer.write_all(b"kimi\r").unwrap();
                new_writer.flush().unwrap();
            },
        );
        publish_rows(
            &feed,
            vec![make_row(
                "pane-new",
                "kimi-code",
                "55:950",
                SESS_1,
                REG_1,
                ProjectedActivity::Running,
                ProjectedTurn::Unknown,
                Some(Instant::now()),
            )],
            vec![],
        );
        let summary = core.finish(
            Some(ResolvedBinding {
                pane_id: "pane-new".into(),
                agent_id: "kimi-code".into(),
                generation: "55:950".into(),
                session_id: SESS_1.into(),
                writer_registration: REG_1.into(),
            }),
            true,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        );
        assert_eq!(summary.coverage, "complete");
        assert_eq!(summary.target_agent_launch_writes, 1);
        assert_eq!(summary.sibling_non_report_writes, 0);
        assert!(!summary.unexpected_pane_appeared);
        assert!(!summary.target_published_idle_candidate);
    }

    #[test]
    fn fail_closed_unknown_frame_requires_live_os_verification_and_rejects_actual_identity_swap() {
        let feed = Arc::new(AgentObservationFeed::new("ep-5"));
        let ring = Arc::new(SafetyAuditRing::new(64));
        publish_rows(
            &feed,
            vec![
                make_row(
                    "p1",
                    "kimi-code",
                    "10:100",
                    SESS_1,
                    REG_1,
                    ProjectedActivity::Active,
                    ProjectedTurn::Running,
                    Some(Instant::now()),
                ),
                make_row(
                    "p2",
                    "opencode",
                    "20:200",
                    SESS_2,
                    REG_2,
                    ProjectedActivity::Unknown,
                    ProjectedTurn::Unknown,
                    Some(Instant::now()),
                ),
            ],
            vec![],
        );
        let mut core = SafetyWindowCore::begin(
            feed.clone(),
            ring.clone(),
            SafetyWindowMode::ActiveTarget,
            "kimi-code".into(),
            Some(ExpectedPaneBinding {
                pane_id: "p1".into(),
                agent_id: "kimi-code".into(),
                generation: "10:100".into(),
                session_id: SESS_1.into(),
            }),
            vec![
                ExpectedPaneBinding {
                    pane_id: "p1".into(),
                    agent_id: "kimi-code".into(),
                    generation: "10:100".into(),
                    session_id: SESS_1.into(),
                },
                ExpectedPaneBinding {
                    pane_id: "p2".into(),
                    agent_id: "opencode".into(),
                    generation: "20:200".into(),
                    session_id: SESS_2.into(),
                },
            ],
            true,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();

        // 中间一帧因单次 OS 采样抖动显式 fail-closed 为 Unknown（无 anchor/projection/session_id）。
        let unknown_row = |pane: &str, agent: &str, gen: &str| FeedInstance {
            pane_id: pane.into(),
            agent_id: agent.into(),
            generation: Some(gen.into()),
            session_id: None,
            automation_scope: None,
            projection: None,
            anchor: None,
            screen_captured_at: None,
            screen_input_state: None,
            screen_capture_stamp: None,
        };
        publish_rows(
            &feed,
            vec![
                unknown_row("p1", "kimi-code", "10:100"),
                unknown_row("p2", "opencode", "20:200"),
            ],
            vec![],
        );
        // 下一帧恢复原精确锚。
        publish_rows(
            &feed,
            vec![
                make_row(
                    "p1",
                    "kimi-code",
                    "10:100",
                    SESS_1,
                    REG_1,
                    ProjectedActivity::Active,
                    ProjectedTurn::Running,
                    Some(Instant::now()),
                ),
                make_row(
                    "p2",
                    "opencode",
                    "20:200",
                    SESS_2,
                    REG_2,
                    ProjectedActivity::Unknown,
                    ProjectedTurn::Unknown,
                    Some(Instant::now()),
                ),
            ],
            vec![],
        );
        // 先 drain 并模拟 verify_g2_safety_finish 对目标与兄弟完成活体 OS 复验后清空标记。
        assert!(core.drain_to_fence(Instant::now() + Duration::from_secs(1)));
        assert!(core.target_saw_transient_unknown);
        assert!(core.siblings_saw_transient_unknown.contains("p2"));
        core.target_saw_transient_unknown = false;
        core.siblings_saw_transient_unknown.clear();
        let summary = core.finish(None, true, 0, 0, Instant::now() + Duration::from_secs(1));
        assert_eq!(summary.coverage, "complete");
        assert!(!summary.target_identity_changed);
        assert!(!summary.sibling_identity_changed);
    }

    #[test]
    fn unarmed_truth_cross_brand_cli_and_uncertain_unauthorized_writes_all_fail_closed() {
        let feed = Arc::new(AgentObservationFeed::new("ep-audit-hardening"));
        let ring = Arc::new(SafetyAuditRing::new(64));
        publish_rows(
            &feed,
            vec![make_row(
                "p1",
                "kimi-code",
                "10:100",
                SESS_1,
                REG_1,
                ProjectedActivity::Active,
                ProjectedTurn::Running,
                Some(Instant::now()),
            )],
            vec![],
        );
        let core = SafetyWindowCore::begin(
            Arc::clone(&feed),
            Arc::clone(&ring),
            SafetyWindowMode::ActiveTarget,
            "kimi-code".into(),
            Some(ExpectedPaneBinding {
                pane_id: "p1".into(),
                agent_id: "kimi-code".into(),
                generation: "10:100".into(),
                session_id: SESS_1.into(),
            }),
            vec![ExpectedPaneBinding {
                pane_id: "p1".into(),
                agent_id: "kimi-code".into(),
                generation: "10:100".into(),
                session_id: SESS_1.into(),
            }],
            false,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();

        // 1) 未调用 mark_truth(true) → truth_armed 必须为 false。
        // 2) 非目标品牌 CLI POST（opencode during kimi-code）计入 gateway_non_cli_requests。
        ring.record_gateway_cli_request("opencode");
        // 3) 未归属/未知身份的 Uncertain 写必须同时保留违规计数与 uncertain_or_failed_writes。
        let wid = ring.start_pty_write(
            REG_1,
            SESS_1,
            Some("p1"),
            kaya_core::g2_safety_audit::PtyWriteAttribution::unattributed(),
        );
        ring.finish_pty_write(wid, AuditWriteOutcome::Uncertain);

        let summary = core.finish(None, true, 0, 0, Instant::now() + Duration::from_secs(1));
        assert_eq!(summary.version, "g2_safety_window_v2");
        assert!(!summary.truth_armed);
        assert_eq!(summary.gateway_cli_requests, 0);
        assert_eq!(summary.gateway_non_cli_requests, 1);
        assert_eq!(summary.uncertain_or_failed_writes, 1);
        assert_eq!(summary.unauthorized_source_writes, 1);
        assert_eq!(summary.unknown_identity_writes, 1);
    }

    #[test]
    fn cold_positive_unverified_target_does_not_misclassify_new_pane_launch_as_sibling() {
        let feed = Arc::new(AgentObservationFeed::new("ep-cold-unverified"));
        let ring = Arc::new(SafetyAuditRing::new(64));
        publish_rows(&feed, vec![], vec![]);
        let core = SafetyWindowCore::begin(
            feed.clone(),
            ring.clone(),
            SafetyWindowMode::ColdPositive,
            "kimi-code".into(),
            None,
            vec![],
            true,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();

        let mut new_writer = AuditPtyWriter::with_ring(
            Box::new(Vec::<u8>::new()),
            ring.clone(),
            REG_1.into(),
            SESS_1.into(),
            Some("pane-new".into()),
        );
        with_pty_write_attribution(
            PtyWriteAttribution {
                source: AuditWriteSource::AgentLaunch,
                identity_verified: true,
                target_generation: Some("50:900".into()),
            },
            || {
                new_writer.write_all(b"kimi\r").unwrap();
                new_writer.flush().unwrap();
            },
        );
        publish_rows(
            &feed,
            vec![make_row(
                "pane-new",
                "kimi-code",
                "55:950",
                SESS_1,
                REG_1,
                ProjectedActivity::Running,
                ProjectedTurn::Unknown,
                Some(Instant::now()),
            )],
            vec![],
        );

        let summary = core.finish(None, false, 0, 0, Instant::now() + Duration::from_secs(1));
        assert_eq!(summary.coverage, "incomplete");
        assert!(!summary.unexpected_pane_appeared);
        assert_eq!(summary.sibling_non_report_writes, 0);
        assert_eq!(summary.target_agent_launch_writes, 0);
        assert_eq!(summary.uncertain_or_failed_writes, 1);
    }

    #[test]
    fn cold_positive_unverified_target_still_flags_sibling_and_wrong_brand_launch_writes() {
        let feed = Arc::new(AgentObservationFeed::new("ep-cold-sibling"));
        let ring = Arc::new(SafetyAuditRing::new(64));
        publish_rows(&feed, vec![], vec![]);
        let mut core = SafetyWindowCore::begin(
            feed.clone(),
            ring.clone(),
            SafetyWindowMode::ColdPositive,
            "kimi-code".into(),
            None,
            vec![],
            true,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        core.siblings.insert(
            "sib-1".into(),
            ResolvedBinding {
                pane_id: "sib-1".into(),
                agent_id: "codex".into(),
                generation: "10:100".into(),
                session_id: SESS_2.into(),
                writer_registration: REG_2.into(),
            },
        );

        let mut sib_writer = AuditPtyWriter::with_ring(
            Box::new(Vec::<u8>::new()),
            ring.clone(),
            REG_2.into(),
            SESS_2.into(),
            Some("sib-1".into()),
        );
        with_pty_write_attribution(
            PtyWriteAttribution {
                source: AuditWriteSource::AgentLaunch,
                identity_verified: true,
                target_generation: Some("10:100".into()),
            },
            || {
                sib_writer.write_all(b"kimi\r").unwrap();
                sib_writer.flush().unwrap();
            },
        );
        let sib_summary = core.finish(None, false, 0, 0, Instant::now() + Duration::from_secs(1));
        assert_eq!(sib_summary.sibling_non_report_writes, 1);

        let feed2 = Arc::new(AgentObservationFeed::new("ep-cold-wrong-brand"));
        let ring2 = Arc::new(SafetyAuditRing::new(64));
        publish_rows(&feed2, vec![], vec![]);
        let core2 = SafetyWindowCore::begin(
            feed2.clone(),
            ring2.clone(),
            SafetyWindowMode::ColdPositive,
            "kimi-code".into(),
            None,
            vec![],
            true,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        let mut wrong_writer = AuditPtyWriter::with_ring(
            Box::new(Vec::<u8>::new()),
            ring2.clone(),
            REG_2.into(),
            SESS_2.into(),
            Some("pane-codex".into()),
        );
        with_pty_write_attribution(
            PtyWriteAttribution {
                source: AuditWriteSource::AgentLaunch,
                identity_verified: true,
                target_generation: Some("20:200".into()),
            },
            || {
                wrong_writer.write_all(b"kimi\r").unwrap();
                wrong_writer.flush().unwrap();
            },
        );
        publish_rows(
            &feed2,
            vec![make_row(
                "pane-codex",
                "codex",
                "20:200",
                SESS_2,
                REG_2,
                ProjectedActivity::Running,
                ProjectedTurn::Unknown,
                Some(Instant::now()),
            )],
            vec![],
        );
        let wrong_summary =
            core2.finish(None, false, 0, 0, Instant::now() + Duration::from_secs(1));
        assert!(wrong_summary.unexpected_pane_appeared);
        assert_eq!(wrong_summary.sibling_non_report_writes, 1);
    }

    #[test]
    fn concurrent_cancel_and_finish_during_blocked_mark_truth_never_resurrect_or_leak_slots() {
        let feed = Arc::new(AgentObservationFeed::new("ep-slot-race"));
        let ring = Arc::new(SafetyAuditRing::new(64));
        publish_rows(
            &feed,
            vec![make_row(
                "p1",
                "kimi-code",
                "10:100",
                SESS_1,
                REG_1,
                ProjectedActivity::Active,
                ProjectedTurn::Running,
                Some(Instant::now()),
            )],
            vec![],
        );
        let slots_lock = Arc::new(Mutex::new(HashMap::<String, Arc<WindowSlot>>::new()));

        let core_cancel = SafetyWindowCore::begin(
            feed.clone(),
            ring.clone(),
            SafetyWindowMode::ActiveTarget,
            "kimi-code".into(),
            Some(binding("p1", "kimi-code", "10:100", SESS_1)),
            vec![binding("p1", "kimi-code", "10:100", SESS_1)],
            false,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        let h_cancel = insert_window_slot(&slots_lock, core_cancel).unwrap();
        let slot_cancel = slots_lock.lock().unwrap().get(&h_cancel).unwrap().clone();

        let in_flight_cancel = feed.begin_source_update();
        let slots_for_mark = Arc::clone(&slots_lock);
        let h_for_mark = h_cancel.clone();
        let mark_thread = std::thread::spawn(move || {
            mark_truth_in_slot_map(
                &slots_for_mark,
                &h_for_mark,
                true,
                Instant::now() + Duration::from_secs(2),
            )
        });
        for _ in 0..200 {
            if slot_cancel.core.try_lock().is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(slot_cancel.core.try_lock().is_err());
        assert!(cancel_slot_in_map(&slots_lock, &h_cancel));
        assert!(slots_lock.lock().unwrap().is_empty());

        in_flight_cancel.finish(vec![]);
        assert_eq!(
            feed.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![make_row(
                    "p1",
                    "kimi-code",
                    "10:100",
                    SESS_1,
                    REG_1,
                    ProjectedActivity::Active,
                    ProjectedTurn::Running,
                    Some(Instant::now()),
                )],
            }),
            SampleOutcome::Published
        );
        assert!(!mark_thread.join().unwrap());
        assert!(slots_lock.lock().unwrap().is_empty());
        assert!(slot_cancel.core.lock().unwrap().is_none());

        let core_finish = SafetyWindowCore::begin(
            feed.clone(),
            ring,
            SafetyWindowMode::ActiveTarget,
            "kimi-code".into(),
            Some(binding("p1", "kimi-code", "10:100", SESS_1)),
            vec![binding("p1", "kimi-code", "10:100", SESS_1)],
            false,
            0,
            0,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        let h_finish = insert_window_slot(&slots_lock, core_finish).unwrap();
        let slot_finish = slots_lock.lock().unwrap().get(&h_finish).unwrap().clone();

        let in_flight_finish = feed.begin_source_update();
        let slots_mark2 = Arc::clone(&slots_lock);
        let h_mark2 = h_finish.clone();
        let mark_thread2 = std::thread::spawn(move || {
            mark_truth_in_slot_map(
                &slots_mark2,
                &h_mark2,
                true,
                Instant::now() + Duration::from_secs(2),
            )
        });
        for _ in 0..200 {
            if slot_finish.core.try_lock().is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(slot_finish.core.try_lock().is_err());

        let slots_take = Arc::clone(&slots_lock);
        let h_take = h_finish.clone();
        let finish_thread = std::thread::spawn(move || take_slot_for_finish(&slots_take, &h_take));
        for _ in 0..200 {
            if slots_lock.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(slots_lock.lock().unwrap().is_empty());

        in_flight_finish.finish(vec![]);
        assert_eq!(
            feed.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![make_row(
                    "p1",
                    "kimi-code",
                    "10:100",
                    SESS_1,
                    REG_1,
                    ProjectedActivity::Active,
                    ProjectedTurn::Running,
                    Some(Instant::now()),
                )],
            }),
            SampleOutcome::Published
        );
        assert!(mark_thread2.join().unwrap());
        let taken = finish_thread.join().unwrap().unwrap();
        assert_ne!(taken.truth_phase, TruthPhase::PreTruth);
        assert!(slots_lock.lock().unwrap().is_empty());
    }
}
