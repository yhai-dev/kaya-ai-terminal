//! Isolated shadow-only projection diagnostic. No live state mutation or wire data.
use kaya_core::agents::observation::screen::{InputState, ScreenActivity, ScreenObservation};
use kaya_core::agents::observation::{
    capabilities, BackgroundCompleteness, NativeActivity, NativeObservation, NativeTurnState,
    ObservationConfidence, ObservationHealth, ObservationSource, PendingKind, PendingRequest,
    PendingState, TurnObservation, OBSERVATION_SCHEMA_VERSION,
};
use kaya_core::agents::state_projection::{
    project_instance, AgentStateProjection, EvidenceHealth, ProjectedActivity, ProjectionInput,
    ProjectionSource,
};
use kaya_core::agents::state_registry::{AgentInstanceState, AgentRunState};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Pure shadow test. Native and screen observations below are explicitly synthetic.
/// The caller must already have bound this clone to the current source transaction.
pub(crate) fn exercise_shadow_projection(
    pane: &str,
    agent: &str,
    generation: &str,
    writer: &str,
    mut instance: AgentInstanceState,
) -> Option<bool> {
    if [pane, agent, generation, writer]
        .iter()
        .any(|v| v.is_empty() || v.len() > 128)
        || !["kimi-code", "codex", "claude-code", "opencode"].contains(&agent)
        || instance.agent_id != agent
        || instance.state == AgentRunState::Exited
        || !instance.observed_instance_checked
        || instance.observed_instance_generation.as_deref() != Some(generation)
    {
        return None;
    }
    let original_instance = instance.clone();
    let now = SystemTime::now();
    let now_ms = u64::try_from(now.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()?;
    if now_ms == 0 {
        return None;
    }
    // Both snapshots use the same timestamp and identical native/context inputs.
    instance.last_observation_at = now;
    instance.screen_observation = Some(ScreenObservation {
        activity: ScreenActivity::Active,
        input_state: InputState::Unknown,
        captured_at: Instant::now(),
        frame_fingerprint: "synthetic".to_owned(),
        resize_generation: 0,
    });
    let native = NativeObservation {
        schema_version: OBSERVATION_SCHEMA_VERSION,
        activity: NativeActivity::Running,
        last_turn_observation: TurnObservation::Unknown,
        current_turn: Some(NativeTurnState::Running),
        native_turn_id: None,
        pending_requests: vec![PendingRequest {
            kind: PendingKind::Permission,
            native_request_id: Some("synthetic-request".to_owned()),
            state: PendingState::ReportedPending,
        }],
        background_tasks: vec!["synthetic-task".to_owned()],
        background_completeness: BackgroundCompleteness::Partial,
        observation_health: ObservationHealth::Observed,
        capabilities: capabilities(agent).ok()?,
        capability_evidence: Default::default(),
        observed_at_ms: Some(now_ms),
        source: ObservationSource::NativeHook,
        confidence: ObservationConfidence::Observed,
        tool_failure_count: 0,
    };
    // Independently preserve runtime/context even compared with the untouched input clone.
    let original_runtime = project_instance(ProjectionInput {
        pane_id: pane.to_owned(),
        instance: original_instance,
        native: Some(native.clone()),
        writer_epoch: Some(writer.to_owned()),
        now_ms,
        compatibility: None,
    })
    .runtime;
    let control_input = ProjectionInput {
        pane_id: pane.to_owned(),
        instance,
        native: Some(native),
        writer_epoch: Some(writer.to_owned()),
        now_ms,
        compatibility: None,
    };
    let mut conflict_input = control_input.clone();
    let screen = conflict_input.instance.screen_observation.as_mut()?;
    screen.activity = ScreenActivity::IdleCandidate;
    screen.input_state = InputState::Empty;
    let control = project_instance(control_input);
    let conflict = project_instance(conflict_input);
    let correct_identity = |p: &AgentStateProjection| {
        p.identity.pane_id == pane
            && p.identity.agent_id == agent
            && p.identity.generation.as_deref() == Some(generation)
            && p.identity.writer_epoch.as_deref() == Some(writer)
    };
    Some(
        correct_identity(&control)
            && correct_identity(&conflict)
            && control.activity.effective_value == ProjectedActivity::Running
            && control.activity.native_activity == Some(NativeActivity::Running)
            && control.activity.screen_activity == ScreenActivity::Active
            && control.activity.source == Some(ProjectionSource::NativeHook)
            && control.activity.health == EvidenceHealth::Fresh
            && !control.activity.conflict
            && conflict.activity.effective_value == ProjectedActivity::Running
            && conflict.activity.native_activity == Some(NativeActivity::Running)
            && conflict.activity.screen_activity == ScreenActivity::IdleCandidate
            && conflict.activity.source == Some(ProjectionSource::NativeHook)
            && conflict.activity.health == EvidenceHealth::Degraded
            && conflict.activity.conflict
            && control.identity == conflict.identity
            && control.turn == conflict.turn
            && control.pending == conflict.pending
            && control.pending.permission.count == 1
            && control.background == conflict.background
            && control.background.known_count == 1
            && control.runtime == conflict.runtime
            && control.runtime == original_runtime
            && control.compatibility == conflict.compatibility
            && control.channel_health == conflict.channel_health
            && control.pattern_health == conflict.pattern_health,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaya_core::agents::state_registry::{entry_snapshot, new_agent_state_registry, seed};
    use kaya_core::coordination::model::{Fact, FactConfidence};
    fn instance(agent: &str) -> AgentInstanceState {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            agent,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        let mut value = entry_snapshot(&registry, "pane").unwrap();
        value.observed_instance_checked = true;
        value.observed_instance_generation = Some("generation".into());
        value.coordination_facts.actual_context_pct = Some(Fact {
            value: 47,
            source: "screen".into(),
            observed_at: chrono::Utc::now(),
            generation: Some("generation".into()),
            confidence: FactConfidence::Observed,
            stale_after: Some(chrono::Utc::now() + chrono::Duration::minutes(1)),
        });
        value
    }
    #[test]
    fn real_projector_flags_only_injected_conflict_for_each_agent() {
        for agent in ["kimi-code", "codex", "claude-code", "opencode"] {
            let sample = instance(agent);
            let now_ms = chrono::Utc::now().timestamp_millis() as u64;
            let view = project_instance(ProjectionInput {
                pane_id: "pane".into(),
                instance: sample.clone(),
                native: None,
                writer_epoch: Some("writer".into()),
                now_ms,
                compatibility: None,
            });
            assert_eq!(
                view.runtime.context.state,
                kaya_core::agents::state_projection::FieldState::Known
            );
            assert_eq!(view.runtime.context.value.as_ref().map(|v| v.pct), Some(47));
            assert_eq!(
                exercise_shadow_projection("pane", agent, "generation", "writer", instance(agent)),
                Some(true)
            );
        }
    }
    #[test]
    fn shadow_inputs_do_not_mutate_original_runtime_context_or_screen() {
        let original = instance("codex");
        let before = original.coordination_facts.actual_context_pct.clone();
        assert!(original.screen_observation.is_none());
        assert_eq!(
            exercise_shadow_projection("pane", "codex", "generation", "writer", original.clone()),
            Some(true)
        );
        assert_eq!(original.coordination_facts.actual_context_pct, before);
        assert!(original.screen_observation.is_none());
    }
    #[test]
    fn stale_wrong_or_absent_identity_is_not_projected() {
        let mut exited = instance("codex");
        exited.state = AgentRunState::Exited;
        assert_eq!(
            exercise_shadow_projection("pane", "codex", "generation", "writer", exited),
            None
        );
        let mut unchecked = instance("codex");
        unchecked.observed_instance_checked = false;
        assert_eq!(
            exercise_shadow_projection("pane", "codex", "generation", "writer", unchecked),
            None
        );
        assert_eq!(
            exercise_shadow_projection("pane", "codex", "other", "writer", instance("codex")),
            None
        );
        assert_eq!(
            exercise_shadow_projection(
                "pane",
                "kimi-code",
                "generation",
                "writer",
                instance("codex")
            ),
            None
        );
        assert_eq!(
            exercise_shadow_projection("pane", "codex", "generation", "", instance("codex")),
            None
        );
    }
}
