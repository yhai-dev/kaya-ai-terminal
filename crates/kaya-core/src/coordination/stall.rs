use crate::coordination::model::AgentInstanceKey;
use crate::coordination::work::WaitingOn;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StallState {
    Healthy,
    Waiting,
    Stalled,
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StallSample {
    pub assignment_id: String,
    pub instance: AgentInstanceKey,
    pub last_progress_revision: u64,
    pub last_progress_at: DateTime<Utc>,
    pub stall_epoch: u64,
    pub state: StallState,
    pub watchdog_requested_at: Option<DateTime<Utc>>,
    pub revision: u64,
}
/// 只读 IPC 投影；语义进展、采样与实际 Assignment 的 revision 相互独立。
/// 不写回 stall_samples，避免把用于 CAS 的瞬时版本变成持久停滞证据。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StallSampleView {
    #[serde(flatten)]
    pub sample: StallSample,
    pub assignment_revision: Option<u64>,
}
#[derive(Debug, Clone)]
pub struct StallFacts {
    pub instance: AgentInstanceKey,
    pub running: bool,
    pub held_claim: bool,
    pub fresh: bool,
    pub presence_known: bool,
    pub waiting_on: WaitingOn,
    pub semantic_progress_revision: u64,
}
#[derive(Debug, Clone)]
pub struct StallTransition {
    pub state: StallState,
    pub sample: StallSample,
}
impl StallSample {
    pub fn baseline(id: &str, facts: &StallFacts, now: DateTime<Utc>) -> Self {
        Self {
            assignment_id: id.into(),
            instance: facts.instance.clone(),
            last_progress_revision: facts.semantic_progress_revision,
            last_progress_at: now,
            stall_epoch: 0,
            state: StallState::Healthy,
            watchdog_requested_at: None,
            revision: 1,
        }
    }
}
pub fn detect_stall(
    sample: &StallSample,
    facts: &StallFacts,
    now: DateTime<Utc>,
    threshold_ms: u64,
) -> StallTransition {
    let mut updated = sample.clone();
    let state = if now < sample.last_progress_at
        || !facts.fresh
        || !facts.presence_known
        || sample.instance != facts.instance
        || !facts.running
        || !facts.held_claim
        || facts.semantic_progress_revision < sample.last_progress_revision
    {
        StallState::Unknown
    } else if !matches!(facts.waiting_on, WaitingOn::None | WaitingOn::Worker) {
        StallState::Waiting
    } else if facts.semantic_progress_revision > sample.last_progress_revision
        || matches!(sample.state, StallState::Unknown | StallState::Waiting)
    {
        updated.last_progress_at = now;
        updated.last_progress_revision = facts.semantic_progress_revision;
        StallState::Healthy
    } else if (now - sample.last_progress_at).num_milliseconds() >= threshold_ms as i64 {
        if sample.state != StallState::Stalled {
            updated.stall_epoch = sample.stall_epoch.saturating_add(1);
        }
        StallState::Stalled
    } else {
        StallState::Healthy
    };
    updated.state = state;
    if updated != *sample {
        updated.revision = sample.revision.saturating_add(1);
    }
    StallTransition {
        state,
        sample: updated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn facts() -> StallFacts {
        StallFacts {
            instance: AgentInstanceKey {
                device_id: "a".into(),
                pane_id: "p".into(),
                agent_id: "kimi-code".into(),
                generation: "42:1".into(),
                native_session_id: None,
            },
            running: true,
            held_claim: true,
            fresh: true,
            presence_known: true,
            waiting_on: WaitingOn::None,
            semantic_progress_revision: 1,
        }
    }
    #[test]
    fn cold_boot_unknown_clock_and_waits_do_not_trigger() {
        let now = Utc::now();
        let facts = facts();
        let baseline = StallSample::baseline("assignment-1", &facts, now);
        assert_eq!(
            detect_stall(
                &baseline,
                &facts,
                now - chrono::Duration::seconds(1),
                60_000
            )
            .state,
            StallState::Unknown
        );
        let mut unknown = facts.clone();
        unknown.fresh = false;
        assert_eq!(
            detect_stall(
                &baseline,
                &unknown,
                now + chrono::Duration::hours(1),
                60_000
            )
            .state,
            StallState::Unknown
        );
        for waiting in [
            WaitingOn::Person,
            WaitingOn::Dependency,
            WaitingOn::Delivery,
            WaitingOn::Evidence,
        ] {
            let mut waiting_facts = facts.clone();
            waiting_facts.waiting_on = waiting;
            assert_eq!(
                detect_stall(
                    &baseline,
                    &waiting_facts,
                    now + chrono::Duration::hours(1),
                    60_000
                )
                .state,
                StallState::Waiting
            );
        }
    }
    #[test]
    fn spinner_does_not_reset_progress_and_same_epoch_is_idempotent() {
        let now = Utc::now();
        let facts = facts();
        let baseline = StallSample::baseline("assignment-1", &facts, now);
        let stalled = detect_stall(
            &baseline,
            &facts,
            now + chrono::Duration::seconds(61),
            60_000,
        );
        assert_eq!(stalled.state, StallState::Stalled);
        assert_eq!(stalled.sample.stall_epoch, 1);
        let repeated = detect_stall(
            &stalled.sample,
            &facts,
            now + chrono::Duration::seconds(90),
            60_000,
        );
        assert_eq!(repeated.sample.stall_epoch, 1);
        let mut progressed = facts.clone();
        progressed.semantic_progress_revision = 2;
        let reset = detect_stall(
            &stalled.sample,
            &progressed,
            now + chrono::Duration::seconds(91),
            60_000,
        );
        assert_eq!(reset.state, StallState::Healthy);
        let again = detect_stall(
            &reset.sample,
            &progressed,
            now + chrono::Duration::seconds(152),
            60_000,
        );
        assert_eq!(again.sample.stall_epoch, 2);
    }
}
