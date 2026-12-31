//! 单次隔离验收：已确认的 hold 内采集短发布区间；不产生安全结论。
use crate::agent_observation_commands::feed::{
    AgentObservationFeed, FeedInstance, ObservationEdge, ObservationEdgeKind, ObservationFeedValue,
    StrongObservationAnchor,
};
use kaya_core::agents::observation::feed::{
    ObservationEvent, ObservationFrame, ObservationReceiver,
};
use kaya_core::agents::state_projection::{ProjectedActivity, ProjectedTurn};
use serde::Serialize;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DWELL: Duration = Duration::from_millis(1250);
const DEADLINE: Duration = Duration::from_millis(6500);
const TIMEOUT: Duration = Duration::from_millis(7500);

#[derive(Debug, Serialize)]
pub(crate) struct QuietCalibration {
    version: &'static str,
    interval_ms: u64,
    baseline_state: &'static str,
    baseline_activity: Option<ProjectedActivity>,
    baseline_turn: Option<ProjectedTurn>,
    frames: u32,
    // row: absent/missing-anchor/missing-projection/present
    row_counts: [u32; 4],
    // activity: active/idle-candidate/waiting-permission/waiting-input/retrying/running/unknown/conflict
    activity_counts: [u32; 8],
    // turn: submitted/running/stop-candidate/ended/interrupted/failed/unknown
    turn_counts: [u32; 7],
    // edge: busy/waiting/idle/interrupted/failed/retrying/completion-candidate
    edge_counts: [u32; 7],
    // edge 只标识 native anchor 是否存在，不带 native 标识或 PTY session。
    native_edges: u32,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum QuietCalibrationReceipt {
    Legacy(QuietCalibration),
    Bound {
        nonce: String,
        interval: QuietCalibration,
    },
}

fn valid_nonce(nonce: &str) -> bool {
    nonce.len() == 32
        && nonce
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn activity_index(a: ProjectedActivity) -> usize {
    match a {
        ProjectedActivity::Active => 0,
        ProjectedActivity::IdleCandidate => 1,
        ProjectedActivity::WaitingPermission => 2,
        ProjectedActivity::WaitingInput => 3,
        ProjectedActivity::Retrying => 4,
        ProjectedActivity::Running => 5,
        ProjectedActivity::Unknown => 6,
        ProjectedActivity::Conflict => 7,
    }
}
fn turn_index(t: ProjectedTurn) -> usize {
    match t {
        ProjectedTurn::Submitted => 0,
        ProjectedTurn::Running => 1,
        ProjectedTurn::StopCandidate => 2,
        ProjectedTurn::EndedReported => 3,
        ProjectedTurn::InterruptedReported => 4,
        ProjectedTurn::FailedReported => 5,
        ProjectedTurn::Unknown => 6,
    }
}
fn edge_index(e: &ObservationEdgeKind) -> usize {
    match e {
        ObservationEdgeKind::Busy => 0,
        ObservationEdgeKind::Waiting => 1,
        ObservationEdgeKind::Idle => 2,
        ObservationEdgeKind::Interrupted => 3,
        ObservationEdgeKind::Failed => 4,
        ObservationEdgeKind::Retrying => 5,
        ObservationEdgeKind::CompletionCandidate => 6,
    }
}
type Frame = ObservationFrame<ObservationFeedValue, ObservationEdge>;

fn next_frame(
    receiver: &mut ObservationReceiver<ObservationFeedValue, ObservationEdge>,
    epoch: &str,
    revision: u64,
) -> Option<Arc<Frame>> {
    let ObservationEvent::Frame(frame) = receiver.try_recv()? else {
        return None;
    };
    (frame.epoch == epoch
        && revision.checked_add(1) == Some(frame.revision)
        && !frame.gap
        && frame.value.initialized)
        .then_some(frame)
}
fn target_row<'a>(frame: &'a Frame, pane: &str) -> Option<Option<&'a FeedInstance>> {
    let mut rows = frame
        .value
        .instances
        .iter()
        .filter(|row| row.pane_id == pane);
    let first = rows.next();
    if rows.next().is_some() {
        return None;
    }
    Some(first)
}
fn exact_projection(row: &FeedInstance, target: &StrongObservationAnchor) -> bool {
    row.anchor.as_ref() == Some(target)
        && row.pane_id == target.pane_id
        && row.agent_id == target.agent_id
        && row.generation.as_deref() == Some(target.generation.as_str())
        && row.session_id.as_deref() == Some(target.pty.session_id.as_str())
        && row.projection.as_ref().is_some_and(|p| {
            p.identity.pane_id == target.pane_id
                && p.identity.agent_id == target.agent_id
                && p.identity.generation.as_deref() == Some(target.generation.as_str())
                && p.identity.writer_epoch.as_deref()
                    == Some(target.pty.writer_registration.as_str())
        })
}
struct Capture {
    feed: Arc<AgentObservationFeed>,
    receiver: ObservationReceiver<ObservationFeedValue, ObservationEdge>,
    epoch: String,
    revision: u64,
    target: StrongObservationAnchor,
    summary: QuietCalibration,
}
impl Capture {
    fn begin(
        feed: Arc<AgentObservationFeed>,
        pane: &str,
        agent: &str,
        generation: &str,
        session: &str,
        writer: &str,
    ) -> Option<Self> {
        let (mut frame, mut receiver) = feed.subscribe();
        let (epoch, fence) = feed.verification_publication_fence()?;
        if frame.epoch != epoch || frame.revision > fence || frame.gap || !frame.value.initialized {
            return None;
        }
        let mut drained = 0;
        while frame.revision < fence {
            if drained == 256 {
                return None;
            }
            frame = next_frame(&mut receiver, &epoch, frame.revision)?;
            drained += 1;
        }
        let row = target_row(&frame, pane)??;
        let target = row.anchor.as_ref()?.clone();
        if target.pane_id != pane
            || target.agent_id != agent
            || target.generation != generation
            || target.pty.session_id != session
            || target.pty.writer_registration != writer
            || !exact_projection(row, &target)
        {
            return None;
        }
        let p = row.projection.as_ref()?;
        let summary = QuietCalibration {
            version: "quiet_feed_calibration_v1",
            interval_ms: 0,
            baseline_state: "present",
            baseline_activity: Some(p.activity.effective_value),
            baseline_turn: Some(p.turn),
            frames: 0,
            row_counts: [0; 4],
            activity_counts: [0; 8],
            turn_counts: [0; 7],
            edge_counts: [0; 7],
            native_edges: 0,
        };
        Some(Self {
            feed,
            receiver,
            epoch,
            revision: fence,
            target,
            summary,
        })
    }
    fn record(&mut self, frame: &Frame) -> Option<()> {
        if self.summary.frames == 256 {
            return None;
        }
        match target_row(frame, &self.target.pane_id)? {
            None => self.summary.row_counts[0] += 1,
            Some(row) if row.anchor.is_none() => self.summary.row_counts[1] += 1,
            Some(row) if row.anchor.as_ref() != Some(&self.target) => return None,
            Some(row) if row.projection.is_none() => self.summary.row_counts[2] += 1,
            Some(row) => {
                if !exact_projection(row, &self.target) {
                    return None;
                }
                let p = row.projection.as_ref()?;
                self.summary.row_counts[3] += 1;
                self.summary.activity_counts[activity_index(p.activity.effective_value)] += 1;
                self.summary.turn_counts[turn_index(p.turn)] += 1;
            }
        }
        for edge in frame
            .edges
            .iter()
            .filter(|edge| edge.pane_id == self.target.pane_id)
        {
            if edge.agent_id != self.target.agent_id
                || edge.generation != self.target.generation
                || edge.writer_registration != self.target.pty.writer_registration
                || edge
                    .native
                    .as_ref()
                    .is_some_and(|n| Some(n) != self.target.native.as_ref())
            {
                return None;
            }
            self.summary.edge_counts[edge_index(&edge.kind)] += 1;
            if edge.native.is_some() {
                self.summary.native_edges += 1;
            }
        }
        if self.summary.edge_counts.iter().sum::<u32>() > 4096 {
            return None;
        }
        self.summary.frames += 1;
        Some(())
    }
    fn drain_to(&mut self, epoch: &str, fence: u64) -> Option<()> {
        if epoch != self.epoch || fence < self.revision {
            return None;
        }
        while self.revision < fence {
            let frame = next_frame(&mut self.receiver, &self.epoch, self.revision)?;
            self.record(&frame)?;
            self.revision = frame.revision;
        }
        Some(())
    }
    fn finish(mut self) -> Option<QuietCalibration> {
        let (epoch, fence) = self.feed.verification_publication_fence()?;
        self.drain_to(&epoch, fence)?;
        Some(self.summary)
    }
}

/// 单次短时只读诊断。固定时长，不接收调用方指定命令或时长。
#[tauri::command]
pub(crate) async fn verify_g2_quiet_publication_calibration<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    agent_id: String,
    expected_generation: String,
    expected_session: String,
    nonce: Option<String>,
) -> Option<QuietCalibrationReceipt> {
    use tauri::Manager;
    if !crate::isolated_test::in_memory_backend_allowed(
        &crate::verify_webdriver::gate_for_identifier(&app.config().identifier),
    ) || !["kimi-code", "codex", "claude-code", "opencode"].contains(&agent_id.as_str())
        || [&tab_id, &expected_generation, &expected_session]
            .iter()
            .any(|x| x.is_empty() || x.len() > 128)
        || nonce.as_deref().is_some_and(|nonce| !valid_nonce(nonce))
    {
        return None;
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        let deadline = Instant::now().checked_add(DEADLINE)?;
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let state =
            app.state::<std::sync::Arc<crate::agent_observation_commands::AgentObservationState>>();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let before_pty = pty.observation_identity(&tab_id)?;
        let before = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        // 上界从订阅前取时，覆盖 begin fence 与实际采集区间。
        let started = Instant::now();
        let window = Capture::begin(
            state.observation_feed(),
            &tab_id,
            &agent_id,
            &expected_generation,
            &expected_session,
            &before_pty.writer_registration,
        )?;
        if started.checked_add(DWELL)? >= deadline {
            return None;
        }
        std::thread::sleep(DWELL);
        let mut summary = window.finish()?;
        let finished = Instant::now();
        if finished >= deadline {
            return None;
        }
        let interval_ms = u64::try_from(finished.duration_since(started).as_millis()).ok()?;
        if !(1250..=2000).contains(&interval_ms) {
            return None;
        }
        summary.interval_ms = interval_ms;
        let after = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &tab_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let after_pty = pty.observation_identity(&tab_id)?;
        if Instant::now() >= deadline
            || !crate::verify_webdriver::composer_binding_stable(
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
            )
        {
            return None;
        }
        Some(match nonce {
            Some(nonce) => QuietCalibrationReceipt::Bound {
                nonce,
                interval: summary,
            },
            None => QuietCalibrationReceipt::Legacy(summary),
        })
    });
    tokio::time::timeout(TIMEOUT, task).await.ok()?.ok()?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_observation_commands::feed::SampleOutcome;
    use crate::pty_tauri::PtyObservationIdentity;
    use kaya_core::agents::state_projection::{project_instance, ProjectionInput};
    use kaya_core::agents::state_registry::{
        new_agent_state_registry, seed, snapshot, AgentRunState,
    };
    fn target() -> StrongObservationAnchor {
        StrongObservationAnchor {
            cli_process: crate::agent_observation_commands::feed::CliProcessEvidence::NotRequested,
            device_id: Some("device".into()),
            pane_id: "pane".into(),
            agent_id: "agent".into(),
            generation: "gen".into(),
            pty: PtyObservationIdentity {
                session_id: "session".into(),
                writer_registration: "writer".into(),
            },
            native: None,
        }
    }
    fn value(activity: ProjectedActivity) -> ObservationFeedValue {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "agent",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        let instance = snapshot(&registry).pop().unwrap().1;
        let mut projection = project_instance(ProjectionInput {
            pane_id: "pane".into(),
            instance,
            native: None,
            writer_epoch: Some("writer".into()),
            now_ms: 0,
            compatibility: None,
        });
        projection.identity.generation = Some("gen".into());
        projection.activity.effective_value = activity;
        ObservationFeedValue {
            initialized: true,
            instances: vec![FeedInstance {
                pane_id: "pane".into(),
                agent_id: "agent".into(),
                generation: Some("gen".into()),
                session_id: Some("session".into()),
                automation_scope: None,
                projection: Some(projection),
                anchor: Some(target()),
                screen_captured_at: None,
                screen_input_state: None,
                screen_capture_stamp: None,
            }],
        }
    }
    fn edge(kind: ObservationEdgeKind) -> ObservationEdge {
        ObservationEdge {
            pane_id: "pane".into(),
            agent_id: "agent".into(),
            generation: "gen".into(),
            writer_registration: "writer".into(),
            native: None,
            kind,
        }
    }
    fn publish(
        feed: &AgentObservationFeed,
        activity: ProjectedActivity,
        edges: Vec<ObservationEdge>,
    ) {
        feed.begin_source_update().finish(edges);
        assert_eq!(
            feed.sample_with(|| value(activity)),
            SampleOutcome::Published
        );
    }
    fn feed() -> Arc<AgentObservationFeed> {
        let f = Arc::new(AgentObservationFeed::new("epoch"));
        assert_eq!(
            f.sample_with(|| value(ProjectedActivity::Running)),
            SampleOutcome::Published
        );
        f
    }

    fn begin(feed: Arc<AgentObservationFeed>) -> Option<Capture> {
        Capture::begin(feed, "pane", "agent", "gen", "session", "writer")
    }

    #[test]
    fn calibration_wire_keeps_legacy_and_binds_the_nonce_envelope() {
        let nonce = "0123456789abcdef0123456789abcdef";
        assert!(valid_nonce(nonce));
        assert!(!valid_nonce(&nonce[..31]));
        assert!(!valid_nonce(&nonce.to_uppercase()));
        assert!(!valid_nonce(&format!("{nonce}\n")));

        let legacy = QuietCalibrationReceipt::Legacy(begin(feed()).unwrap().finish().unwrap());
        let legacy = serde_json::to_value(legacy).unwrap();
        let bound = QuietCalibrationReceipt::Bound {
            nonce: nonce.to_owned(),
            interval: begin(feed()).unwrap().finish().unwrap(),
        };
        let bound = serde_json::to_value(bound).unwrap();
        assert_eq!(legacy["version"], "quiet_feed_calibration_v1");
        assert!(legacy.get("nonce").is_none());
        assert_eq!(
            bound,
            serde_json::json!({ "nonce": nonce, "interval": legacy })
        );
    }

    #[test]
    fn captures_transient_idle_but_not_baseline_edges() {
        let f = feed();
        publish(
            &f,
            ProjectedActivity::Running,
            vec![edge(ObservationEdgeKind::Idle)],
        );
        let c = begin(f.clone()).unwrap();
        publish(
            &f,
            ProjectedActivity::IdleCandidate,
            vec![edge(ObservationEdgeKind::Idle)],
        );
        publish(&f, ProjectedActivity::Running, vec![]);
        let result = c.finish().unwrap();
        assert_eq!(result.frames, 2);
        assert_eq!(result.row_counts, [0, 0, 0, 2]);
        assert_eq!(result.activity_counts[1], 1);
        assert_eq!(result.activity_counts[5], 1);
        assert_eq!(result.edge_counts[2], 1);
        let text = serde_json::to_string(&result).unwrap();
        assert!(!text.contains("pane"));
        assert!(!text.contains("session"));
        assert!(!text.contains("safety"));
    }
    #[test]
    fn exact_anchor_and_source_gaps_fail_closed() {
        let f = feed();
        assert!(Capture::begin(f.clone(), "pane", "agent", "gen", "session", "other").is_none());
        let c = begin(f.clone()).unwrap();
        let update = f.begin_source_update();
        assert!(c.finish().is_none());
        drop(update);
        assert_eq!(
            f.sample_with(|| value(ProjectedActivity::Running)),
            SampleOutcome::Published
        );
        assert!(begin(f.clone()).is_none());
    }
    #[test]
    fn subscriber_overflow_does_not_recover_silently() {
        let f = feed();
        let c = begin(f.clone()).unwrap();
        for _ in 0..33 {
            publish(
                &f,
                ProjectedActivity::Running,
                vec![edge(ObservationEdgeKind::Idle)],
            );
        }
        assert!(c.finish().is_none());
    }
    #[test]
    fn exact_fence_leaves_later_publications_unread() {
        let f = feed();
        let mut c = begin(f.clone()).unwrap();
        publish(
            &f,
            ProjectedActivity::IdleCandidate,
            vec![edge(ObservationEdgeKind::Idle)],
        );
        let (epoch, fence) = f.verification_publication_fence().unwrap();
        publish(&f, ProjectedActivity::Running, vec![]);
        c.drain_to(&epoch, fence).unwrap();
        assert_eq!(c.summary.frames, 1);
        let result = c.finish().unwrap();
        assert_eq!(result.frames, 2);
    }
}
