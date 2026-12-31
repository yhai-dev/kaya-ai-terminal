//! isolated-test 慢档发现来源与首次发布证明；不参与生产调度。
use crate::pty_tauri::PtyObservationIdentity;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

const LIMIT: usize = 128;
const EPOCH_LIMIT: usize = 4;
const HISTORY_LIMIT: usize = 64;
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub pane: String,
    pub agent: String,
    pub generation: String,
    pub pty: PtyObservationIdentity,
    pub captured_at: Instant,
    pub scan_seq: u64,
    pub slow: bool,
}
// 仅隔离诊断；不增加采样或改变候选判决。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CandidateMissing {
    Raw,
    Identity,
    Capture,
    Screen,
    Registry,
    #[cfg(test)]
    Pty,
    PtyStateUnavailable,
    PtySessionMissing,
    PtySessionAmbiguous,
    PtySessionDead,
    PtyStoreUnavailable,
    PtyStoreDifferent,
    PtyWriterChanged,
    PtySessionEmpty,
}
impl CandidateMissing {
    fn reason(self) -> &'static str {
        match self {
            Self::Raw => "candidate_raw_unavailable",
            Self::Identity => "candidate_identity_unavailable",
            Self::Capture => "candidate_capture_unavailable",
            Self::Screen => "candidate_screen_unavailable",
            Self::Registry => "candidate_registry_unavailable",
            #[cfg(test)]
            Self::Pty => "candidate_pty_unavailable",
            Self::PtyStateUnavailable => "candidate_pty_state_unavailable",
            Self::PtySessionMissing => "candidate_pty_session_missing",
            Self::PtySessionAmbiguous => "candidate_pty_session_ambiguous",
            Self::PtySessionDead => "candidate_pty_session_dead",
            Self::PtyStoreUnavailable => "candidate_pty_store_unavailable",
            Self::PtyStoreDifferent => "candidate_pty_store_different",
            Self::PtyWriterChanged => "candidate_pty_writer_changed",
            Self::PtySessionEmpty => "candidate_pty_session_empty",
        }
    }
}
#[derive(Clone)]
pub(crate) struct PublishedRow {
    pub pane: String,
    pub agent: String,
    pub generation: Option<String>,
    pub pty: Option<PtyObservationIdentity>,
    pub captured_at: Option<Instant>,
    pub anchored: bool,
}
#[derive(Clone)]
struct First {
    candidate: Option<Candidate>,
    rejection: &'static str,
    epoch: String,
    revision: u64,
}
#[derive(Default)]
struct EpochHistory {
    latest: Option<u64>,
    last_gap: Option<u64>,
    invalid: bool,
    frames: VecDeque<(u64, bool, bool, HashSet<String>)>,
}
#[derive(Clone)]
struct ScanBoundary {
    epoch: String,
    revision: u64,
}
#[derive(Default)]
pub(crate) struct Tracker {
    staged: HashMap<String, Option<Candidate>>,
    missing_reason: HashMap<String, CandidateMissing>,
    first: HashMap<String, First>,
    weak_seen: HashSet<String>,
    scan_boundaries: HashMap<String, ScanBoundary>,
    scan_blocked: HashSet<String>,
    epochs: HashMap<String, EpochHistory>,
}
#[derive(serde::Serialize)]
pub(crate) struct SlowDiscoveryProof {
    epoch: String,
    revision: String,
    scan_seq: String,
    mode_at_scan: &'static str,
    baseline_epoch: String,
    baseline_revision: String,
}
impl Tracker {
    #[cfg(test)]
    pub fn stage(&mut self, pane: &str, candidate: Option<Candidate>) {
        if pane.is_empty()
            || self.first.contains_key(pane)
            || self.staged.contains_key(pane)
            || self.staged.len() >= LIMIT
        {
            return;
        }
        self.staged.insert(pane.to_owned(), candidate);
    }
    pub(crate) fn stage_scan(
        &mut self,
        pane: &str,
        candidate: Option<Candidate>,
        epoch: &str,
        revision: u64,
        gap: bool,
    ) {
        if pane.is_empty() || self.first.contains_key(pane) || self.scan_blocked.contains(pane) {
            return;
        }
        if !self.staged.contains_key(pane) && self.staged.len() >= LIMIT {
            return;
        }
        let poison = |this: &mut Self| {
            this.staged.insert(pane.to_owned(), None);
            this.scan_blocked.insert(pane.to_owned());
        };
        if gap || epoch.is_empty() || candidate.as_ref().is_some_and(|c| c.pane != pane) {
            poison(self);
            return;
        }
        let Some(boundary) = self.scan_boundaries.get(pane).cloned() else {
            // A pre-existing legacy stage with no source boundary cannot be upgraded.
            if self.staged.contains_key(pane) {
                poison(self);
                return;
            }
            self.scan_boundaries.insert(
                pane.to_owned(),
                ScanBoundary {
                    epoch: epoch.to_owned(),
                    revision,
                },
            );
            self.staged.insert(pane.to_owned(), candidate);
            return;
        };
        let crossed_gap = self
            .epochs
            .get(epoch)
            .is_some_and(|h| h.invalid || h.last_gap.is_some_and(|r| r > boundary.revision));
        if boundary.epoch != epoch || revision < boundary.revision || crossed_gap {
            poison(self);
            return;
        }
        let Some(previous) = self.staged.get(pane).cloned() else {
            poison(self);
            return;
        };
        match (previous, candidate) {
            (None, None) => {}
            (None, Some(next)) => {
                self.staged.insert(pane.to_owned(), Some(next));
                self.scan_boundaries.insert(
                    pane.to_owned(),
                    ScanBoundary {
                        epoch: epoch.to_owned(),
                        revision,
                    },
                );
            }
            (Some(_), None) => poison(self),
            (Some(old), Some(next)) => {
                if old.pane != next.pane
                    || old.agent != next.agent
                    || old.generation != next.generation
                    || old.pty != next.pty
                {
                    poison(self);
                    return;
                }
                if next.captured_at == old.captured_at {
                    return;
                }
                if next.captured_at < old.captured_at
                    || next.scan_seq <= old.scan_seq
                    || (!old.slow && next.slow)
                {
                    poison(self);
                    return;
                }
                self.staged.insert(pane.to_owned(), Some(next));
                self.scan_boundaries.insert(
                    pane.to_owned(),
                    ScanBoundary {
                        epoch: epoch.to_owned(),
                        revision,
                    },
                );
            }
        }
    }
    pub(crate) fn stage_scan_diagnostic(
        &mut self,
        pane: &str,
        candidate: Option<Candidate>,
        why: Option<CandidateMissing>,
        epoch: &str,
        revision: u64,
        gap: bool,
    ) {
        // 不改原状态机；仅跟随其有界 staged 保存最近一次实际扫描的缺失原因。
        self.stage_scan(pane, candidate, epoch, revision, gap);
        if !self.first.contains_key(pane)
            && !self.scan_blocked.contains(pane)
            && matches!(self.staged.get(pane), Some(None))
        {
            if let Some(reason) = why {
                self.missing_reason.insert(pane.to_owned(), reason);
            } else {
                self.missing_reason.remove(pane);
            }
        } else {
            self.missing_reason.remove(pane);
        }
    }
    pub(crate) fn finish_scan(&mut self, seen: &HashSet<String>) {
        for (pane, candidate) in &mut self.staged {
            if candidate.is_some() && !seen.contains(pane) {
                *candidate = None;
                self.scan_blocked.insert(pane.clone());
            }
        }
    }
    pub fn publish(
        &mut self,
        epoch: &str,
        revision: u64,
        gap: bool,
        initialized: bool,
        rows: &[PublishedRow],
    ) {
        if epoch.is_empty()
            || (!self.epochs.contains_key(epoch) && self.epochs.len() >= EPOCH_LIMIT)
        {
            return;
        }
        // A gap observed after staging permanently invalidates that source, even if
        // a later baseline is clean and no further scan is staged before publication.
        if gap || !initialized {
            for (pane, boundary) in &self.scan_boundaries {
                if boundary.epoch == epoch && revision >= boundary.revision {
                    self.staged.insert(pane.clone(), None);
                    self.scan_blocked.insert(pane.clone());
                }
            }
        }
        let history = self.epochs.entry(epoch.to_owned()).or_default();
        if history.latest.is_some_and(|last| revision <= last) || rows.len() > LIMIT {
            history.invalid = true;
            return;
        }
        history.latest = Some(revision);
        if gap || !initialized {
            history.last_gap = Some(revision);
        }
        if history.frames.len() == HISTORY_LIMIT {
            history.frames.pop_front();
        }
        history.frames.push_back((
            revision,
            gap,
            initialized,
            rows.iter().map(|row| row.pane.clone()).collect(),
        ));
        if !initialized {
            return;
        }
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for row in rows {
            *counts.entry(&row.pane).or_default() += 1;
        }
        for row in rows {
            if row.pane.is_empty()
                || self.first.contains_key(&row.pane)
                || self.first.len() >= LIMIT
            {
                continue;
            }
            // 单条、无 gap 的未锚定行并非发现；不消费原始候选或冻结首个锚。
            // gap / 重复目标仍按原规则冻结失败，不得后续补证。
            if !gap && counts.get(row.pane.as_str()) == Some(&1) && !row.anchored {
                if self.weak_seen.len() < LIMIT {
                    self.weak_seen.insert(row.pane.clone());
                }
                continue;
            }
            self.weak_seen.remove(&row.pane);
            let domain_ok = !self.scan_blocked.contains(&row.pane)
                && self
                    .scan_boundaries
                    .get(&row.pane)
                    .is_none_or(|b| b.epoch == epoch && b.revision <= revision);
            let staged = self.staged.remove(&row.pane);
            let missing = self.missing_reason.remove(&row.pane);
            self.scan_boundaries.remove(&row.pane);
            self.scan_blocked.remove(&row.pane);
            let rejection = if gap {
                "first_gap"
            } else if counts.get(row.pane.as_str()) != Some(&1) {
                "first_ambiguous"
            } else if !row.anchored {
                "first_unanchored"
            } else if !domain_ok {
                "candidate_mismatch"
            } else {
                match staged.as_ref() {
                    None => "candidate_unstaged",
                    Some(None) => missing
                        .map(CandidateMissing::reason)
                        .unwrap_or("candidate_unavailable"),
                    Some(Some(c))
                        if c.pane != row.pane
                            || c.agent != row.agent
                            || row.generation.as_deref() != Some(c.generation.as_str())
                            || row.pty.as_ref() != Some(&c.pty)
                            || row.captured_at != Some(c.captured_at) =>
                    {
                        "candidate_mismatch"
                    }
                    Some(Some(_)) => "matched",
                }
            };
            // Preserve the original filter precisely; rejection never authorizes.
            let candidate = staged.flatten().filter(|c| {
                !gap && !epoch.is_empty()
                    && domain_ok
                    && counts.get(row.pane.as_str()) == Some(&1)
                    && row.anchored
                    && c.pane == row.pane
                    && c.agent == row.agent
                    && row.generation.as_deref() == Some(c.generation.as_str())
                    && row.pty.as_ref() == Some(&c.pty)
                    && row.captured_at == Some(c.captured_at)
            });
            self.first.insert(
                row.pane.clone(),
                First {
                    candidate,
                    rejection,
                    epoch: epoch.to_owned(),
                    revision,
                },
            );
        }
    }
    pub(crate) fn proof_for(
        &self,
        pane: &str,
        agent: &str,
        generation: &str,
        pty: &PtyObservationIdentity,
        epoch: &str,
        revision: u64,
        baseline_revision: u64,
    ) -> Option<SlowDiscoveryProof> {
        let candidate = self.first.get(pane)?.candidate.as_ref()?;
        if candidate.agent != agent || candidate.generation != generation || &candidate.pty != pty {
            return None;
        }
        self.proof(candidate, epoch, revision, baseline_revision)
    }
    pub(crate) fn diagnose_for(
        &self,
        pane: &str,
        agent: &str,
        generation: &str,
        pty: &PtyObservationIdentity,
        epoch: &str,
        revision: u64,
        baseline_revision: u64,
    ) -> &'static str {
        if self
            .proof_for(
                pane,
                agent,
                generation,
                pty,
                epoch,
                revision,
                baseline_revision,
            )
            .is_some()
        {
            return "matched";
        }
        let Some(first) = self.first.get(pane) else {
            return if self.weak_seen.contains(pane) {
                "first_unanchored"
            } else {
                "first_not_published"
            };
        };
        let Some(c) = first.candidate.as_ref() else {
            return first.rejection;
        };
        if c.agent != agent || c.generation != generation || &c.pty != pty {
            return "identity_mismatch";
        }
        if first.epoch != epoch {
            return "first_epoch_mismatch";
        }
        if first.revision != revision {
            return "first_revision_mismatch";
        }
        if !c.slow {
            return "not_slow";
        }
        let Some(history) = self.epochs.get(epoch) else {
            return "history_missing";
        };
        if history.invalid {
            return "history_invalid";
        }
        let Some(baseline) = history.frames.iter().find(|f| f.0 == baseline_revision) else {
            return "baseline_missing";
        };
        if baseline.1 || !baseline.2 {
            return "baseline_invalid";
        }
        if baseline.3.contains(pane) {
            return "baseline_contains_pane";
        }
        if baseline_revision >= revision {
            return "baseline_order";
        }
        if history.last_gap.is_some_and(|gap| gap >= baseline_revision) {
            return "history_gap";
        }
        "probe_unavailable"
    }
    fn proof(
        &self,
        expected: &Candidate,
        epoch: &str,
        revision: u64,
        baseline_revision: u64,
    ) -> Option<SlowDiscoveryProof> {
        let history = self.epochs.get(epoch)?;
        let baseline = history
            .frames
            .iter()
            .find(|frame| frame.0 == baseline_revision)?;
        if history.invalid
            || baseline.1
            || !baseline.2
            || baseline.3.contains(&expected.pane)
            || baseline_revision >= revision
            || history.last_gap.is_some_and(|gap| gap >= baseline_revision)
        {
            return None;
        }
        let first = self.first.get(&expected.pane)?;
        let c = first.candidate.as_ref()?;
        if !c.slow || c != expected || first.epoch != epoch || first.revision != revision {
            return None;
        }
        Some(SlowDiscoveryProof {
            epoch: epoch.to_owned(),
            revision: revision.to_string(),
            scan_seq: c.scan_seq.to_string(),
            mode_at_scan: "slow",
            baseline_epoch: epoch.to_owned(),
            baseline_revision: baseline_revision.to_string(),
        })
    }
}

fn row_anchor_valid(row: &crate::agent_observation_commands::feed::FeedInstance) -> bool {
    row.anchor.as_ref().is_some_and(|anchor| {
        anchor.pane_id == row.pane_id
            && anchor.agent_id == row.agent_id
            && row.generation.as_deref() == Some(anchor.generation.as_str())
            && row.session_id.as_deref() == Some(anchor.pty.session_id.as_str())
    }) && row.projection.is_some()
}

/// 只消费真正 `publish` 返回的不可变帧，不改变生产 feed 或其比较语义。
pub(crate) fn published(
    tracker: &mut Tracker,
    frame: &kaya_core::agents::observation::feed::ObservationFrame<
        crate::agent_observation_commands::feed::ObservationFeedValue,
        crate::agent_observation_commands::feed::ObservationEdge,
    >,
) {
    let rows: Vec<_> = frame
        .value
        .instances
        .iter()
        .map(|row| PublishedRow {
            pane: row.pane_id.clone(),
            agent: row.agent_id.clone(),
            generation: row.generation.clone(),
            pty: row.anchor.as_ref().map(|anchor| anchor.pty.clone()),
            captured_at: row.screen_captured_at,
            anchored: row_anchor_valid(row),
        })
        .collect();
    tracker.publish(
        &frame.epoch,
        frame.revision,
        frame.gap,
        frame.value.initialized,
        &rows,
    );
}

fn parse_revision(value: &str) -> Option<u64> {
    if value.is_empty()
        || (value.len() > 1 && value.starts_with('0'))
        || !value.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    value.parse().ok()
}

#[tauri::command]
pub(crate) async fn verify_slow_discovery<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    epoch: String,
    revision: String,
    baseline_epoch: String,
    baseline_revision: String,
) -> Option<SlowDiscoveryProof> {
    verify_slow_discovery_diagnostic(
        app,
        tab_id,
        agent_id,
        expected_generation,
        expected_session,
        epoch,
        revision,
        baseline_epoch,
        baseline_revision,
    )
    .await
    .proof
}

/// 与通过证明共用相同的历史和实例双采样；只返回固定原因及原证明。
#[derive(serde::Serialize)]
pub(crate) struct SlowDiscoveryDiagnostic {
    reason: &'static str,
    proof: Option<SlowDiscoveryProof>,
}
impl SlowDiscoveryDiagnostic {
    fn from_result(result: Result<SlowDiscoveryProof, &'static str>) -> Self {
        match result {
            Ok(proof) => Self {
                reason: "matched",
                proof: Some(proof),
            },
            Err(reason) => Self {
                reason,
                proof: None,
            },
        }
    }
}

#[tauri::command]
pub(crate) async fn verify_slow_discovery_diagnostic<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    epoch: String,
    revision: String,
    baseline_epoch: String,
    baseline_revision: String,
) -> SlowDiscoveryDiagnostic {
    use tauri::Manager;
    if !crate::isolated_test::in_memory_backend_allowed(
        &crate::verify_webdriver::gate_for_identifier(&app.config().identifier),
    ) || !["kimi-code", "codex", "claude-code", "opencode"].contains(&agent_id.as_str())
        || [&tab_id, &expected_generation, &expected_session, &epoch]
            .iter()
            .any(|v| v.is_empty() || v.len() > 128)
        || baseline_epoch != epoch
    {
        return SlowDiscoveryDiagnostic::from_result(Err("gate_rejected"));
    }
    let Some(revision) = parse_revision(&revision) else {
        return SlowDiscoveryDiagnostic::from_result(Err("bad_revision"));
    };
    let Some(baseline_revision) = parse_revision(&baseline_revision) else {
        return SlowDiscoveryDiagnostic::from_result(Err("bad_revision"));
    };
    let task = tauri::async_runtime::spawn_blocking(
        move || -> Result<SlowDiscoveryProof, &'static str> {
            let pty = app.state::<crate::pty_tauri::PtyState>();
            let catalog = kaya_core::agents::catalog::load_catalog();
            let deadline = Instant::now() + std::time::Duration::from_secs(4);
            let before_pty = pty
                .observation_identity(&tab_id)
                .ok_or("pty_before_unavailable")?;
            let before = crate::agent_runtime_config_tauri::sample_instance_info(
                &pty.terminal_writers,
                &tab_id,
                &catalog,
                deadline,
            )
            .map_err(|_| "process_before_unavailable")?;
            let state = app
                .state::<std::sync::Arc<crate::agent_observation_commands::AgentObservationState>>(
                );
            let result = state.observation_feed().slow_discovery_diagnostic(
                &tab_id,
                &agent_id,
                &expected_generation,
                &before_pty,
                &epoch,
                revision,
                baseline_revision,
            );
            let after = crate::agent_runtime_config_tauri::sample_instance_info(
                &pty.terminal_writers,
                &tab_id,
                &catalog,
                deadline,
            )
            .map_err(|_| "process_after_unavailable")?;
            let after_pty = pty
                .observation_identity(&tab_id)
                .ok_or("pty_after_unavailable")?;
            if !crate::verify_webdriver::composer_binding_stable(
                &agent_id,
                &expected_generation,
                &expected_session,
                Some((
                    &before.agent_id,
                    &before.generation,
                    &before_pty.session_id,
                    &before_pty.writer_registration,
                )),
                Some((
                    &after.agent_id,
                    &after.generation,
                    &after_pty.session_id,
                    &after_pty.writer_registration,
                )),
            ) {
                return Err("binding_changed");
            }
            result
        },
    );
    let result = match tokio::time::timeout(std::time::Duration::from_secs(5), task).await {
        Ok(Ok(result)) => result,
        _ => Err("probe_unavailable"),
    };
    SlowDiscoveryDiagnostic::from_result(result)
}

#[cfg(test)]
mod tests {
    use super::{Candidate, CandidateMissing, PublishedRow, Tracker};
    use crate::pty_tauri::PtyObservationIdentity;
    use std::collections::HashSet;
    use std::time::Instant;

    fn candidate(slow: bool, scan_seq: u64, captured_at: Instant) -> Candidate {
        Candidate {
            pane: "p".into(),
            agent: "codex".into(),
            generation: "g".into(),
            pty: PtyObservationIdentity {
                session_id: "s".into(),
                writer_registration: "w".into(),
            },
            captured_at,
            scan_seq,
            slow,
        }
    }
    fn row(c: &Candidate) -> PublishedRow {
        PublishedRow {
            pane: c.pane.clone(),
            agent: c.agent.clone(),
            generation: Some(c.generation.clone()),
            pty: Some(c.pty.clone()),
            captured_at: Some(c.captured_at),
            anchored: true,
        }
    }
    #[test]
    fn candidate_detail_freezes_without_authorizing_or_changing_transitions() {
        for (why, code) in [
            (CandidateMissing::Raw, "candidate_raw_unavailable"),
            (CandidateMissing::Identity, "candidate_identity_unavailable"),
            (CandidateMissing::Capture, "candidate_capture_unavailable"),
            (CandidateMissing::Screen, "candidate_screen_unavailable"),
            (CandidateMissing::Registry, "candidate_registry_unavailable"),
            (CandidateMissing::Pty, "candidate_pty_unavailable"),
            (
                CandidateMissing::PtyStateUnavailable,
                "candidate_pty_state_unavailable",
            ),
            (
                CandidateMissing::PtySessionMissing,
                "candidate_pty_session_missing",
            ),
            (
                CandidateMissing::PtySessionAmbiguous,
                "candidate_pty_session_ambiguous",
            ),
            (
                CandidateMissing::PtySessionDead,
                "candidate_pty_session_dead",
            ),
            (
                CandidateMissing::PtyStoreUnavailable,
                "candidate_pty_store_unavailable",
            ),
            (
                CandidateMissing::PtyStoreDifferent,
                "candidate_pty_store_different",
            ),
            (
                CandidateMissing::PtyWriterChanged,
                "candidate_pty_writer_changed",
            ),
            (
                CandidateMissing::PtySessionEmpty,
                "candidate_pty_session_empty",
            ),
        ] {
            let c = candidate(true, 32, Instant::now());
            let mut t = Tracker::default();
            t.publish("e", 10, false, true, &[]);
            t.stage_scan_diagnostic("p", None, Some(why), "e", 10, false);
            t.publish("e", 14, false, true, &[row(&c)]);
            assert_eq!(t.diagnose_for("p", "codex", "g", &c.pty, "e", 14, 10), code);
            assert!(t
                .proof_for("p", "codex", "g", &c.pty, "e", 14, 10)
                .is_none());
            t.stage_scan_diagnostic("p", Some(c.clone()), None, "e", 14, false);
            assert_eq!(t.diagnose_for("p", "codex", "g", &c.pty, "e", 14, 10), code);
        }
        let c = candidate(true, 32, Instant::now());
        let mut t = Tracker::default();
        t.publish("e", 10, false, true, &[]);
        t.stage_scan_diagnostic("p", None, Some(CandidateMissing::Raw), "e", 10, false);
        let mut weak = row(&c);
        weak.anchored = false;
        t.publish("e", 11, false, true, &[weak]);
        t.stage_scan_diagnostic("p", None, Some(CandidateMissing::Pty), "e", 11, false);
        t.publish("e", 14, false, true, &[row(&c)]);
        assert_eq!(
            t.diagnose_for("p", "codex", "g", &c.pty, "e", 14, 10),
            "candidate_pty_unavailable"
        );

        let mut valid = Tracker::default();
        valid.publish("e", 10, false, true, &[]);
        valid.stage_scan_diagnostic("p", None, Some(CandidateMissing::Capture), "e", 10, false);
        valid.stage_scan_diagnostic("p", Some(c.clone()), None, "e", 10, false);
        valid.publish("e", 14, false, true, &[row(&c)]);
        assert!(valid
            .proof_for("p", "codex", "g", &c.pty, "e", 14, 10)
            .is_some());

        let mut poisoned = Tracker::default();
        poisoned.publish("e", 10, false, true, &[]);
        poisoned.stage_scan_diagnostic("p", Some(c.clone()), None, "e", 10, false);
        poisoned.stage_scan_diagnostic("p", None, Some(CandidateMissing::Capture), "e", 10, false);
        poisoned.publish("e", 14, false, true, &[row(&c)]);
        assert_eq!(
            poisoned.diagnose_for("p", "codex", "g", &c.pty, "e", 14, 10),
            "candidate_mismatch"
        );
        assert!(poisoned
            .proof_for("p", "codex", "g", &c.pty, "e", 14, 10)
            .is_none());
    }
    #[test]
    fn cold_diagnostic_distinguishes_first_source_and_fence_without_authorizing() {
        let c = candidate(true, 32, Instant::now());
        let diagnose = |t: &Tracker, epoch, rev, base| {
            t.diagnose_for("p", "codex", "g", &c.pty, epoch, rev, base)
        };
        let mut tracker = Tracker::default();
        assert_eq!(diagnose(&tracker, "e", 14, 10), "first_not_published");
        tracker.publish("e", 10, false, true, &[]);
        tracker.publish("e", 14, false, true, &[row(&c)]);
        assert_eq!(diagnose(&tracker, "e", 14, 10), "candidate_unstaged");
        let mut valid = Tracker::default();
        valid.publish("e", 10, false, true, &[]);
        valid.stage("p", Some(c.clone()));
        valid.publish("e", 14, false, true, &[row(&c)]);
        assert_eq!(diagnose(&valid, "e", 14, 10), "matched");
        assert_eq!(diagnose(&valid, "e", 15, 10), "first_revision_mismatch");
        assert_eq!(diagnose(&valid, "other", 14, 10), "first_epoch_mismatch");
        assert_eq!(diagnose(&valid, "e", 14, 11), "baseline_missing");
        assert_eq!(
            valid.diagnose_for("p", "codex", "bad", &c.pty, "e", 14, 10),
            "identity_mismatch"
        );
        let mut fast = Tracker::default();
        fast.publish("e", 10, false, true, &[]);
        fast.stage("p", Some(candidate(false, 32, c.captured_at)));
        fast.publish("e", 14, false, true, &[row(&c)]);
        assert_eq!(diagnose(&fast, "e", 14, 10), "not_slow");
        let mut mismatch = Tracker::default();
        mismatch.publish("e", 10, false, true, &[]);
        mismatch.stage("p", Some(c.clone()));
        let mut bad = row(&c);
        bad.captured_at = None;
        mismatch.publish("e", 14, false, true, &[bad]);
        assert_eq!(diagnose(&mismatch, "e", 14, 10), "candidate_mismatch");
    }
    #[test]
    fn cold_diagnostic_tracks_unavailable_source_gap_and_anchor_without_proof() {
        let c = candidate(true, 32, Instant::now());
        let reason = |t: &Tracker| t.diagnose_for("p", "codex", "g", &c.pty, "e", 14, 10);
        let mut unavailable = Tracker::default();
        unavailable.publish("e", 10, false, true, &[]);
        unavailable.stage("p", None);
        unavailable.publish("e", 14, false, true, &[row(&c)]);
        assert_eq!(reason(&unavailable), "candidate_unavailable");
        let mut unanchored = Tracker::default();
        unanchored.publish("e", 10, false, true, &[]);
        unanchored.stage("p", Some(c.clone()));
        let mut weak = row(&c);
        weak.anchored = false;
        unanchored.publish("e", 14, false, true, &[weak]);
        assert_eq!(reason(&unanchored), "first_unanchored");
        let mut gap = Tracker::default();
        gap.publish("e", 10, false, true, &[]);
        gap.publish("e", 11, true, true, &[]);
        gap.stage("p", Some(c.clone()));
        gap.publish("e", 14, false, true, &[row(&c)]);
        assert_eq!(reason(&gap), "history_gap");
        for tracker in [&unavailable, &unanchored, &gap] {
            assert!(tracker
                .proof_for("p", "codex", "g", &c.pty, "e", 14, 10)
                .is_none());
        }
    }
    #[test]
    fn weak_publication_then_same_source_first_anchor_can_prove_slow() {
        let c = candidate(true, 32, Instant::now());
        let mut t = Tracker::default();
        t.publish("e", 10, false, true, &[]);
        t.stage("p", Some(c.clone()));
        let mut weak = row(&c);
        weak.anchored = false;
        t.publish("e", 11, false, true, &[weak]);
        assert!(t
            .proof_for("p", "codex", "g", &c.pty, "e", 11, 10)
            .is_none());
        t.publish("e", 12, false, true, &[row(&c)]);
        assert!(t
            .proof_for("p", "codex", "g", &c.pty, "e", 12, 10)
            .is_some());
        assert!(t
            .proof_for("p", "codex", "g", &c.pty, "e", 11, 10)
            .is_none());
        assert!(t
            .proof_for("p", "codex", "g", &c.pty, "e", 13, 10)
            .is_none());
    }
    #[test]
    fn weak_then_gap_duplicate_or_earlier_anchor_cannot_be_skipped() {
        let c = candidate(true, 32, Instant::now());
        for case in 0..3 {
            let mut t = Tracker::default();
            t.publish("e", 10, false, true, &[]);
            let mut weak = row(&c);
            weak.anchored = false;
            t.publish("e", 11, false, true, &[weak.clone()]);
            if case == 0 {
                t.publish("e", 12, true, true, &[weak.clone()]);
            }
            if case == 1 {
                t.publish("e", 12, false, true, &[weak.clone(), weak.clone()]);
            }
            if case == 2 {
                t.publish("e", 12, false, true, &[row(&c)]);
            }
            t.stage("p", Some(c.clone()));
            t.publish("e", 13, false, true, &[row(&c)]);
            assert!(t
                .proof_for("p", "codex", "g", &c.pty, "e", 13, 10)
                .is_none());
        }
    }
    #[test]
    fn weak_then_changed_source_or_fast_scan_remains_unproved() {
        let c = candidate(true, 32, Instant::now());
        for case in 0..3 {
            let mut t = Tracker::default();
            t.publish("e", 10, false, true, &[]);
            let mut weak = row(&c);
            weak.anchored = false;
            t.publish("e", 11, false, true, &[weak]);
            let staged = if case == 0 {
                candidate(false, 32, c.captured_at)
            } else {
                c.clone()
            };
            t.stage("p", Some(staged));
            let mut strong = row(&c);
            if case == 1 {
                strong.captured_at = Some(c.captured_at + std::time::Duration::from_nanos(1));
            }
            if case == 2 {
                strong.pty.as_mut().unwrap().writer_registration = "different".into();
            }
            t.publish("e", 12, false, true, &[strong]);
            assert!(t
                .proof_for("p", "codex", "g", &c.pty, "e", 12, 10)
                .is_none());
            if case == 0 {
                assert_eq!(
                    t.diagnose_for("p", "codex", "g", &c.pty, "e", 12, 10),
                    "not_slow"
                );
            }
            t.stage("p", Some(c.clone()));
            t.publish("e", 13, false, true, &[row(&c)]);
            assert!(t
                .proof_for("p", "codex", "g", &c.pty, "e", 13, 10)
                .is_none());
        }
    }
    #[test]
    fn scan_stage_uses_newer_capture_and_actual_gear_before_first_anchor() {
        let at = Instant::now();
        let first = candidate(true, 32, at);
        let mut t = Tracker::default();
        t.publish("e", 10, false, true, &[]);
        t.stage_scan("p", None, "e", 10, false);
        t.stage_scan("p", Some(first.clone()), "e", 10, false);
        let mut weak = row(&first);
        weak.anchored = false;
        t.publish("e", 11, false, true, &[weak]);
        let mut newer = first.clone();
        newer.captured_at += std::time::Duration::from_nanos(1);
        newer.scan_seq = 33;
        t.stage_scan("p", Some(newer.clone()), "e", 11, false);
        t.publish("e", 12, false, true, &[row(&newer)]);
        let p = t
            .proof_for("p", "codex", "g", &newer.pty, "e", 12, 10)
            .expect("new exact slow capture");
        assert_eq!(p.scan_seq, "33");
        t.stage_scan(
            "p",
            Some(candidate(false, 34, newer.captured_at)),
            "e",
            12,
            false,
        );
        assert!(t
            .proof_for("p", "codex", "g", &newer.pty, "e", 12, 10)
            .is_some());
    }
    #[test]
    fn same_capture_never_gets_new_gear_and_fast_is_not_promoted() {
        let at = Instant::now();
        let fast = candidate(false, 32, at);
        let mut t = Tracker::default();
        t.publish("e", 10, false, true, &[]);
        t.stage_scan("p", Some(fast.clone()), "e", 10, false);
        t.stage_scan("p", Some(candidate(true, 33, at)), "e", 10, false);
        t.publish("e", 11, false, true, &[row(&fast)]);
        assert_eq!(
            t.diagnose_for("p", "codex", "g", &fast.pty, "e", 11, 10),
            "not_slow"
        );
        assert!(t
            .proof_for("p", "codex", "g", &fast.pty, "e", 11, 10)
            .is_none());
        let mut u = Tracker::default();
        u.publish("e", 10, false, true, &[]);
        let slow = candidate(true, 32, at);
        u.stage_scan("p", Some(slow.clone()), "e", 10, false);
        let mut newer = slow.clone();
        newer.captured_at += std::time::Duration::from_nanos(1);
        newer.scan_seq = 33;
        newer.slow = false;
        u.stage_scan("p", Some(newer.clone()), "e", 10, false);
        u.publish("e", 11, false, true, &[row(&newer)]);
        assert_eq!(
            u.diagnose_for("p", "codex", "g", &slow.pty, "e", 11, 10),
            "not_slow"
        );
    }
    #[test]
    fn scan_stage_blocks_identity_epoch_gap_and_out_of_order_then_never_revives() {
        let at = Instant::now();
        let c = candidate(true, 32, at);
        for case in 0..7 {
            let mut t = Tracker::default();
            t.publish("e", 10, false, true, &[]);
            t.stage_scan("p", Some(c.clone()), "e", 10, false);
            let mut n = c.clone();
            n.captured_at += std::time::Duration::from_nanos(1);
            n.scan_seq = 33;
            if case == 0 {
                n.generation = "other".into();
            }
            if case == 1 {
                n.pty.writer_registration = "other".into();
            }
            if case == 2 {
                n.pty.session_id = "other".into();
            }
            if case == 3 {
                n.scan_seq = 32;
            }
            let epoch = if case == 4 { "other" } else { "e" };
            let gap = case == 5;
            if case == 6 {
                t.stage_scan("p", None, "e", 10, false);
            } else {
                t.stage_scan("p", Some(n), epoch, 10, gap);
            }
            let mut after = c.clone();
            after.captured_at += std::time::Duration::from_nanos(2);
            after.scan_seq = 34;
            t.stage_scan("p", Some(after.clone()), "e", 10, false);
            t.publish("e", 11, false, true, &[row(&after)]);
            assert!(
                t.proof_for("p", "codex", "g", &c.pty, "e", 11, 10)
                    .is_none(),
                "case {case}"
            );
        }
    }
    #[test]
    fn intervening_gap_blocks_scan_candidate_even_if_next_watermark_is_clean() {
        let c = candidate(true, 32, Instant::now());
        let mut t = Tracker::default();
        t.publish("e", 10, false, true, &[]);
        t.stage_scan("p", Some(c.clone()), "e", 10, false);
        t.publish("e", 11, true, true, &[]);
        t.publish("e", 12, false, true, &[]);
        let mut n = c.clone();
        n.captured_at += std::time::Duration::from_nanos(1);
        n.scan_seq = 33;
        t.stage_scan("p", Some(n.clone()), "e", 12, false);
        t.publish("e", 13, false, true, &[row(&n)]);
        assert!(t
            .proof_for("p", "codex", "g", &c.pty, "e", 13, 12)
            .is_none());
    }
    #[test]
    fn gap_invalidates_pending_candidate_even_without_later_stage() {
        let c = candidate(true, 32, Instant::now());
        let mut t = Tracker::default();
        t.publish("e", 10, false, true, &[]);
        t.stage_scan("p", Some(c.clone()), "e", 10, false);
        t.publish("e", 11, true, true, &[]);
        t.publish("e", 12, false, true, &[]);
        t.publish("e", 13, false, true, &[row(&c)]);
        assert!(t
            .proof_for("p", "codex", "g", &c.pty, "e", 13, 12)
            .is_none());
    }
    #[test]
    fn epoch_change_without_restaging_cannot_reuse_old_source() {
        let c = candidate(true, 32, Instant::now());
        let mut t = Tracker::default();
        t.publish("e", 10, false, true, &[]);
        t.stage_scan("p", Some(c.clone()), "e", 10, false);
        t.publish("other", 20, false, true, &[]);
        t.publish("other", 21, false, true, &[row(&c)]);
        assert!(t
            .proof_for("p", "codex", "g", &c.pty, "other", 21, 20)
            .is_none());
    }
    #[test]
    fn same_capture_restage_never_changes_original_slow_seq() {
        let c = candidate(true, 32, Instant::now());
        let mut t = Tracker::default();
        t.publish("e", 10, false, true, &[]);
        t.stage_scan("p", Some(c.clone()), "e", 10, false);
        t.stage_scan(
            "p",
            Some(candidate(false, 33, c.captured_at)),
            "e",
            10,
            false,
        );
        t.publish("e", 11, false, true, &[row(&c)]);
        let proof = t.proof_for("p", "codex", "g", &c.pty, "e", 11, 10).unwrap();
        assert_eq!(proof.scan_seq, "32");
        assert_eq!(proof.mode_at_scan, "slow");
    }
    #[test]
    fn pending_none_cannot_cross_epoch_or_gap_before_becoming_candidate() {
        let c = candidate(true, 32, Instant::now());
        for case in 0..2 {
            let mut t = Tracker::default();
            t.publish("e", 10, false, true, &[]);
            t.stage_scan("p", None, "e", 10, false);
            if case == 0 {
                t.stage_scan("p", Some(c.clone()), "other", 10, false);
            } else {
                t.publish("e", 11, true, true, &[]);
                t.publish("e", 12, false, true, &[]);
                t.stage_scan("p", Some(c.clone()), "e", 12, false);
            }
            t.stage_scan("p", Some(c.clone()), "e", 12, false);
            t.publish("e", 13, false, true, &[row(&c)]);
            assert!(t
                .proof_for("p", "codex", "g", &c.pty, "e", 13, 10)
                .is_none());
        }
    }
    #[test]
    fn missing_target_in_later_real_scan_invalidates_earlier_candidate() {
        let c = candidate(true, 32, Instant::now());
        let mut t = Tracker::default();
        t.publish("e", 10, false, true, &[]);
        t.stage_scan("p", Some(c.clone()), "e", 10, false);
        t.finish_scan(&HashSet::new());
        let mut later = c.clone();
        later.captured_at += std::time::Duration::from_nanos(1);
        later.scan_seq = 33;
        t.stage_scan("p", Some(later.clone()), "e", 10, false);
        t.publish("e", 11, false, true, &[row(&later)]);
        assert!(t
            .proof_for("p", "codex", "g", &c.pty, "e", 11, 10)
            .is_none());
    }
    #[test]
    fn revision_wire_is_canonical_decimal() {
        assert_eq!(super::parse_revision("0"), Some(0));
        assert_eq!(
            super::parse_revision("18446744073709551615"),
            Some(u64::MAX)
        );
        for value in ["", "01", "+1", "-1", " 1", "18446744073709551616"] {
            assert!(super::parse_revision(value).is_none());
        }
    }
    #[test]
    fn published_anchor_must_match_all_row_identity_fields() {
        use crate::agent_observation_commands::feed::{FeedInstance, StrongObservationAnchor};
        use kaya_core::agents::state_projection::{project_instance, ProjectionInput};
        use kaya_core::agents::state_registry::{self, AgentRunState};
        let registry = state_registry::new_agent_state_registry();
        state_registry::seed(
            &registry,
            "p",
            "codex",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        let instance = state_registry::entry_snapshot(&registry, "p").unwrap();
        let projection = project_instance(ProjectionInput {
            pane_id: "p".into(),
            instance,
            native: None,
            writer_epoch: Some("w".into()),
            now_ms: 0,
            compatibility: None,
        });
        let mut value = FeedInstance {
            pane_id: "p".into(),
            agent_id: "codex".into(),
            generation: Some("g".into()),
            session_id: Some("s".into()),
            automation_scope: None,
            projection: Some(projection),
            anchor: Some(StrongObservationAnchor {
                cli_process:
                    crate::agent_observation_commands::feed::CliProcessEvidence::NotRequested,
                device_id: None,
                pane_id: "p".into(),
                agent_id: "codex".into(),
                generation: "g".into(),
                pty: PtyObservationIdentity {
                    session_id: "s".into(),
                    writer_registration: "w".into(),
                },
                native: None,
            }),
            screen_captured_at: None,
            screen_input_state: None,
            #[cfg(feature = "isolated-test")]
            screen_capture_stamp: None,
        };
        assert!(super::row_anchor_valid(&value));
        value.anchor.as_mut().unwrap().pane_id = "other".into();
        assert!(!super::row_anchor_valid(&value));
        value.anchor.as_mut().unwrap().pane_id = "p".into();
        value.anchor.as_mut().unwrap().agent_id = "other".into();
        assert!(!super::row_anchor_valid(&value));
        value.anchor.as_mut().unwrap().agent_id = "codex".into();
        value.anchor.as_mut().unwrap().generation = "other".into();
        assert!(!super::row_anchor_valid(&value));
        value.anchor.as_mut().unwrap().generation = "g".into();
        value.anchor.as_mut().unwrap().pty.session_id = "other".into();
        assert!(!super::row_anchor_valid(&value));
    }
    #[test]
    fn source_proof_uses_actual_immutable_feed_publication() {
        use crate::agent_observation_commands::feed::{
            AgentObservationFeed, FeedInstance, ObservationFeedValue, SampleOutcome,
            StrongObservationAnchor,
        };
        use kaya_core::agents::state_projection::{project_instance, ProjectionInput};
        use kaya_core::agents::state_registry::{self, AgentRunState};
        let pane = "slow-feed-integration";
        let registry = state_registry::new_agent_state_registry();
        state_registry::seed(
            &registry,
            pane,
            "codex",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        let instance = state_registry::entry_snapshot(&registry, pane).unwrap();
        let projection = project_instance(ProjectionInput {
            pane_id: pane.into(),
            instance,
            native: None,
            writer_epoch: Some("w".into()),
            now_ms: 0,
            compatibility: None,
        });
        let at = Instant::now();
        let c = Candidate {
            pane: pane.into(),
            agent: "codex".into(),
            generation: "g".into(),
            pty: PtyObservationIdentity {
                session_id: "s".into(),
                writer_registration: "w".into(),
            },
            captured_at: at,
            scan_seq: 32,
            slow: true,
        };
        let row = FeedInstance {
            pane_id: pane.into(),
            agent_id: "codex".into(),
            generation: Some("g".into()),
            session_id: Some("s".into()),
            automation_scope: None,
            projection: Some(projection),
            anchor: Some(StrongObservationAnchor {
                cli_process:
                    crate::agent_observation_commands::feed::CliProcessEvidence::NotRequested,
                device_id: None,
                pane_id: pane.into(),
                agent_id: "codex".into(),
                generation: "g".into(),
                pty: c.pty.clone(),
                native: None,
            }),
            screen_captured_at: Some(at),
            screen_input_state: None,
            #[cfg(feature = "isolated-test")]
            screen_capture_stamp: None,
        };
        let feed = AgentObservationFeed::new("integration-epoch");
        assert_eq!(
            feed.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![]
            }),
            SampleOutcome::Published
        );
        let baseline = feed.snapshot();
        feed.stage_slow_scan(
            pane,
            Some(c.clone()),
            None,
            "integration-epoch",
            baseline.revision,
            false,
        );
        assert_eq!(
            feed.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![row.clone()]
            }),
            SampleOutcome::Published
        );
        let frame = feed.snapshot();
        assert!(feed
            .slow_discovery_proof(
                pane,
                "codex",
                "g",
                &c.pty,
                "integration-epoch",
                frame.revision,
                baseline.revision
            )
            .is_some());
        assert!(feed
            .slow_discovery_proof(
                pane,
                "codex",
                "g",
                &c.pty,
                "integration-epoch",
                frame.revision + 1,
                baseline.revision
            )
            .is_none());
        // 同 epoch/revision 的另一个 feed 没有同源候选，不得借用首个 feed 的证明。
        let other = AgentObservationFeed::new("integration-epoch");
        assert_eq!(
            other.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![]
            }),
            SampleOutcome::Published
        );
        assert_eq!(
            other.sample_with(|| ObservationFeedValue {
                initialized: true,
                instances: vec![row]
            }),
            SampleOutcome::Published
        );
        assert!(other
            .slow_discovery_proof(
                pane,
                "codex",
                "g",
                &c.pty,
                "integration-epoch",
                frame.revision,
                baseline.revision
            )
            .is_none());
    }

    #[test]
    fn evicted_baseline_never_qualifies() {
        let at = Instant::now();
        let c = candidate(true, 90, at);
        let mut state = Tracker::default();
        state.publish("e", 1, false, true, &[]);
        for revision in 2..=65 {
            state.publish("e", revision, false, true, &[]);
        }
        state.stage("p", Some(c.clone()));
        state.publish("e", 66, false, true, &[row(&c)]);
        assert!(state.proof(&c, "e", 66, 1).is_none());
    }

    #[test]
    fn gap_ancestry_requires_actual_clean_target_free_baseline() {
        let at = Instant::now();
        let c = candidate(true, 32, at);
        let mut state = Tracker::default();
        state.publish("e", 10, false, true, &[]);
        state.publish("e", 11, true, true, &[]);
        state.stage("p", Some(c.clone()));
        state.publish("e", 14, false, true, &[row(&c)]);
        assert!(state.proof(&c, "e", 14, 10).is_none());
        assert!(state.proof(&c, "e", 14, 12).is_none()); // 未发布的伪基线
        let mut clean = Tracker::default();
        clean.publish("e", 10, false, true, &[]);
        clean.stage("p", Some(c.clone()));
        clean.publish("e", 14, false, true, &[row(&c)]);
        assert!(clean.proof(&c, "e", 14, 10).is_some());
        clean.publish("e", 15, true, true, &[]);
        assert!(clean.proof(&c, "e", 14, 10).is_none());
    }

    #[test]
    fn first_published_exact_slow_source_is_immutable() {
        let at = Instant::now();
        let c = candidate(true, 32, at);
        let mut state = Tracker::default();
        state.publish("epoch", 10, false, true, &[]);
        state.stage("p", Some(c.clone()));
        state.publish("epoch", 14, false, true, &[row(&c)]);
        let proof = state.proof(&c, "epoch", 14, 10).unwrap();
        assert_eq!(proof.scan_seq, "32");
        assert_eq!(proof.mode_at_scan, "slow");
        assert!(state.proof(&c, "epoch", 15, 10).is_none());
        let mut changed = c.clone();
        changed.pty.writer_registration = "other".into();
        assert!(state.proof(&changed, "epoch", 14, 10).is_none());
        state.stage("p", Some(candidate(false, 33, at)));
        state.publish("epoch", 15, false, true, &[row(&c)]);
        assert!(state.proof(&c, "epoch", 14, 10).is_some());
        assert!(state.proof(&c, "epoch", 15, 10).is_none());
    }
    #[test]
    fn weak_can_precede_first_anchor_but_fast_anchor_cannot_be_replaced() {
        let at = Instant::now();
        let good = candidate(true, 32, at);
        for fast in [false, true] {
            let mut state = Tracker::default();
            state.publish("e", 0, false, true, &[]);
            if fast {
                state.stage("p", Some(candidate(false, 31, at)));
                state.publish("e", 1, false, true, &[row(&good)]);
            } else {
                let mut weak = row(&good);
                weak.anchored = false;
                state.publish("e", 1, false, true, &[weak]);
            }
            state.stage("p", Some(good.clone()));
            state.publish("e", 2, false, true, &[row(&good)]);
            assert_eq!(state.proof(&good, "e", 2, 0).is_some(), !fast);
        }
    }
    #[test]
    fn gap_duplicates_and_changed_source_fail_closed() {
        let at = Instant::now();
        let c = candidate(true, 32, at);
        for case in 0..3 {
            let mut state = Tracker::default();
            state.publish("e", 0, false, true, &[]);
            state.stage("p", Some(c.clone()));
            let mut rows = vec![row(&c)];
            if case == 1 {
                rows.push(row(&c));
            }
            if case == 2 {
                rows[0].captured_at = Some(at + std::time::Duration::from_nanos(1));
            }
            state.publish("e", 1, case == 0, true, &rows);
            assert!(state.proof(&c, "e", 1, 0).is_none());
        }
    }
}
