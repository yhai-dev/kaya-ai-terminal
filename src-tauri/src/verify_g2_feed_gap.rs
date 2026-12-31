use kaya_core::agents::observation::feed::ObservationFeed;
#[derive(Clone, Debug, PartialEq, Eq)]
struct ShadowRow<T> {
    anchor: T,
    serial: u8,
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct GapEvidence {
    pub gap_delivered: bool,
    pub blocked_until_recover: bool,
    pub recovered_current: bool,
    pub later_frame_delivered: bool,
    pub control_contiguous: bool,
}
pub(crate) fn exercise_shadow_gap<T: Clone + PartialEq>(anchor: T) -> Option<GapEvidence> {
    use kaya_core::agents::observation::feed::ObservationEvent;
    let feed = ObservationFeed::<ShadowRow<T>, ()>::new(
        "g2-shadow",
        ShadowRow {
            anchor: anchor.clone(),
            serial: 0,
        },
    );
    let (base, mut delayed) = feed.subscribe();
    let (control_base, mut control) = feed.subscribe();
    if base.revision != 0 || control_base.revision != 0 || delayed.recover().is_some() {
        return None;
    }
    for serial in 1..=33 {
        let capture = feed.begin_capture()?;
        feed.publish(
            capture,
            ShadowRow {
                anchor: anchor.clone(),
                serial,
            },
        )
        .ok()??;
        match control.try_recv() {
            Some(ObservationEvent::Frame(frame))
                if frame.revision == u64::from(serial)
                    && !frame.gap
                    && frame.value.anchor == anchor
                    && frame.value.serial == serial => {}
            _ => return None,
        }
    }
    let gap_delivered = matches!(delayed.try_recv(), Some(ObservationEvent::Gap));
    feed.publish(
        feed.begin_capture()?,
        ShadowRow {
            anchor: anchor.clone(),
            serial: 34,
        },
    )
    .ok()??;
    let control_during_recovery = matches!(control.try_recv(), Some(ObservationEvent::Frame(frame)) if frame.revision == 34 && !frame.gap && frame.value.anchor == anchor && frame.value.serial == 34);
    let blocked_until_recover = delayed.try_recv().is_none();
    let recovered = delayed.recover()?;
    let recovered_current = recovered.epoch == "g2-shadow"
        && recovered.revision == 34
        && !recovered.gap
        && recovered.value.anchor == anchor
        && recovered.value.serial == 34
        && delayed.try_recv().is_none();
    feed.publish(
        feed.begin_capture()?,
        ShadowRow {
            anchor: anchor.clone(),
            serial: 35,
        },
    )
    .ok()??;
    let valid = |event: Option<ObservationEvent<ShadowRow<T>, ()>>| matches!(event, Some(ObservationEvent::Frame(frame)) if frame.revision == 35 && !frame.gap && frame.value.anchor == anchor && frame.value.serial == 35);
    let later_frame_delivered = valid(delayed.try_recv());
    let control_contiguous = control_during_recovery && valid(control.try_recv());
    Some(GapEvidence {
        gap_delivered,
        blocked_until_recover,
        recovered_current,
        later_frame_delivered,
        control_contiguous,
    })
}

/// Separate, injected transport diagnostic. It never publishes to the live feed.
/// False means completed but unproven; None means task timeout or join failure.
#[cfg(feature = "isolated-test")]
#[derive(Clone, Copy)]
enum ShadowCase {
    SubscriberGap,
    ProjectionConflict,
}

#[cfg(feature = "isolated-test")]
async fn verify_g2_injected_shadow<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    expected_writer: String,
    case: ShadowCase,
) -> Option<bool> {
    use tauri::Manager;
    if !crate::isolated_test::in_memory_backend_allowed(
        &crate::verify_webdriver::gate_for_identifier(&app.config().identifier),
    ) || !["kimi-code", "codex", "claude-code", "opencode"].contains(&agent_id.as_str())
        || [
            &tab_id,
            &expected_generation,
            &expected_session,
            &expected_writer,
        ]
        .iter()
        .any(|v| v.is_empty() || v.len() > 128)
    {
        return Some(false);
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let state =
            app.state::<std::sync::Arc<crate::agent_observation_commands::AgentObservationState>>();
        let feed = state.observation_feed();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        feed.with_current_source(
            || {
                let before = pty.observation_identity(&tab_id)?;
                let first = crate::agent_runtime_config_tauri::sample_instance_info(
                    &pty.terminal_writers,
                    &tab_id,
                    &catalog,
                    deadline,
                )
                .ok()?;
                let frame = feed.snapshot();
                if frame.gap || !frame.value.initialized {
                    return None;
                }
                let mut rows = frame
                    .value
                    .instances
                    .iter()
                    .filter(|row| row.pane_id == tab_id);
                let row = rows.next()?;
                if rows.next().is_some()
                    || row.agent_id != agent_id
                    || row.generation.as_deref() != Some(expected_generation.as_str())
                {
                    return None;
                }
                let anchor = row.anchor.as_ref()?;
                if !identity_matches(
                    [
                        &tab_id,
                        &agent_id,
                        &expected_generation,
                        &expected_session,
                        &expected_writer,
                    ],
                    [
                        &anchor.pane_id,
                        &anchor.agent_id,
                        &anchor.generation,
                        &anchor.pty.session_id,
                        &anchor.pty.writer_registration,
                    ],
                ) || anchor.pty != before
                {
                    return None;
                }
                let anchor = anchor.clone();
                match case {
                    ShadowCase::SubscriberGap => {
                        let evidence = exercise_shadow_gap(anchor.clone())?;
                        if !evidence.gap_delivered
                            || !evidence.blocked_until_recover
                            || !evidence.recovered_current
                            || !evidence.later_frame_delivered
                            || !evidence.control_contiguous
                        {
                            return None;
                        }
                    }
                    ShadowCase::ProjectionConflict => {
                        let registry =
                            app.state::<kaya_core::agents::state_registry::AgentStateRegistry>();
                        let instance =
                            kaya_core::agents::state_registry::entry_snapshot(&registry, &tab_id)?;
                        if crate::verify_g2_shadow_projection::exercise_shadow_projection(
                            &tab_id,
                            &agent_id,
                            &expected_generation,
                            &expected_writer,
                            instance,
                        ) != Some(true)
                        {
                            return None;
                        }
                    }
                }
                let last = crate::agent_runtime_config_tauri::sample_instance_info(
                    &pty.terminal_writers,
                    &tab_id,
                    &catalog,
                    deadline,
                )
                .ok()?;
                let after = pty.observation_identity(&tab_id)?;
                if before != after
                    || before.writer_registration != expected_writer
                    || !crate::verify_webdriver::composer_binding_stable(
                        &agent_id,
                        &expected_generation,
                        &expected_session,
                        Some((
                            &first.agent_id,
                            &first.generation,
                            &before.session_id,
                            &before.writer_registration,
                        )),
                        Some((
                            &last.agent_id,
                            &last.generation,
                            &after.session_id,
                            &after.writer_registration,
                        )),
                    )
                {
                    return None;
                }
                Some((frame, anchor))
            },
            |candidate, source| {
                let Some((frame, anchor)) = candidate else {
                    return false;
                };
                if !complete_source_cut(
                    source.gap_pending,
                    source.frame.gap,
                    source.frame.value.initialized,
                    source.frame.epoch == frame.epoch && source.frame.revision == frame.revision,
                    source.source_revision,
                    source.sampled_source_revision,
                    source.pending_edges.is_empty(),
                ) {
                    return false;
                }
                let mut rows = source
                    .frame
                    .value
                    .instances
                    .iter()
                    .filter(|row| row.pane_id == tab_id);
                matches!(rows.next(), Some(row) if row.anchor.as_ref() == Some(&anchor))
                    && rows.next().is_none()
            },
        )
        .unwrap_or(false)
    });
    match tokio::time::timeout(std::time::Duration::from_secs(5), task).await {
        Ok(Ok(outcome)) => Some(outcome),
        _ => None,
    }
}
/// Separate entrypoints share binding/cut validation; neither changes the live source.
#[cfg(feature = "isolated-test")]
#[tauri::command]
pub(crate) async fn verify_g2_injected_subscriber_gap<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    expected_writer: String,
) -> Option<bool> {
    verify_g2_injected_shadow(
        app,
        tab_id,
        agent_id,
        expected_generation,
        expected_session,
        expected_writer,
        ShadowCase::SubscriberGap,
    )
    .await
}
#[cfg(feature = "isolated-test")]
#[tauri::command]
pub(crate) async fn verify_g2_injected_projection_conflict<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    expected_writer: String,
) -> Option<bool> {
    verify_g2_injected_shadow(
        app,
        tab_id,
        agent_id,
        expected_generation,
        expected_session,
        expected_writer,
        ShadowCase::ProjectionConflict,
    )
    .await
}

fn identity_matches(expected: [&str; 5], actual: [&str; 5]) -> bool {
    expected
        .iter()
        .zip(actual)
        .all(|(a, b)| !a.is_empty() && *a == b)
}
#[cfg(test)]
pub(crate) fn test_identity(expected: [&str; 5], actual: [&str; 5]) -> bool {
    identity_matches(expected, actual)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_shadow_for_each_agent_signals_gap_and_resumes_while_control_stays_contiguous() {
        for agent in ["kimi-code", "codex", "claude-code", "opencode"] {
            let proof =
                exercise_shadow_gap(("pane", agent, "generation", "session", "writer")).unwrap();
            assert!(
                proof.gap_delivered
                    && proof.blocked_until_recover
                    && proof.recovered_current
                    && proof.later_frame_delivered
                    && proof.control_contiguous
            );
        }
    }
    #[test]
    fn independent_live_feed_is_unchanged_by_shadow() {
        let live = ObservationFeed::<_, ()>::new("live", "anchor");
        let (baseline, mut receiver) = live.subscribe();
        assert!(exercise_shadow_gap(baseline.value).unwrap().gap_delivered);
        assert!(std::sync::Arc::ptr_eq(&baseline, &live.snapshot()));
        assert!(receiver.try_recv().is_none());
    }
    #[test]
    fn rejects_each_wrong_anchor_component() {
        let expected = ["pane", "codex", "generation", "session", "writer"];
        assert!(identity_matches(expected, expected));
        for i in 0..5 {
            let mut wrong = expected;
            wrong[i] = "other";
            assert!(!identity_matches(expected, wrong));
        }
        let mut empty = expected;
        empty[4] = "";
        assert!(!identity_matches(empty, empty));
    }
}
fn complete_source_cut(
    gap_pending: bool,
    frame_gap: bool,
    initialized: bool,
    same_frame: bool,
    current: u64,
    sampled: Option<u64>,
    edges_empty: bool,
) -> bool {
    !gap_pending
        && !frame_gap
        && initialized
        && same_frame
        && sampled == Some(current)
        && edges_empty
}
#[cfg(test)]
pub(crate) fn test_source_cut(
    gap: bool,
    fgap: bool,
    initialized: bool,
    same: bool,
    current: u64,
    sampled: Option<u64>,
    empty: bool,
) -> bool {
    complete_source_cut(gap, fgap, initialized, same, current, sampled, empty)
}
#[cfg(test)]
mod source_cut_tests {
    use super::complete_source_cut;
    #[test]
    fn requires_unmodified_sampled_source_and_no_global_pending_edges() {
        assert!(complete_source_cut(
            false,
            false,
            true,
            true,
            9,
            Some(9),
            true
        ));
        for state in [
            (true, false, true, true, Some(9), true),
            (false, true, true, true, Some(9), true),
            (false, false, false, true, Some(9), true),
            (false, false, true, false, Some(9), true),
            (false, false, true, true, Some(8), true),
            (false, false, true, true, None, true),
            (false, false, true, true, Some(9), false),
        ] {
            assert!(!complete_source_cut(
                state.0, state.1, state.2, state.3, 9, state.4, state.5
            ));
        }
    }
}

#[cfg(test)]
mod source_race_tests {
    use super::*;
    #[test]
    fn source_update_after_capture_rejects_shadow_commit() {
        let feed = ObservationFeed::<_, &str>::new("live", 0);
        let capture = feed.begin_capture().unwrap();
        assert!(exercise_shadow_gap("same-anchor").unwrap().gap_delivered);
        feed.begin_source_update().finish(vec!["other-pane-edge"]);
        assert!(feed.with_current_source(&capture, |_| true).is_none());
    }
    #[test]
    fn published_revision_change_without_source_update_is_still_detected() {
        let feed = ObservationFeed::<_, ()>::new("live", 0);
        let baseline = feed.snapshot();
        let capture = feed.begin_capture().unwrap();
        feed.publish(feed.begin_capture().unwrap(), 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            feed.with_current_source(&capture, |current| {
                current.frame.epoch == baseline.epoch && current.frame.revision == baseline.revision
            }),
            Some(false)
        );
    }
}
