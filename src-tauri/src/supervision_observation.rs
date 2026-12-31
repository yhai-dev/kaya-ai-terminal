//! 只读 Supervisor 消费严格锚定的桌面观察帧。
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use kaya_core::agents::{
    instance::InstanceIdentity,
    observation::{feed::ObservationFrame, BackgroundCompleteness, PendingState},
    state_projection::{AgentStateProjection, ChannelHealth, ProjectedActivity, ProjectedTurn},
};
use kaya_core::supervision::{
    NativeAnchor, SupervisionError, SupervisorJob, SupervisorOwner, SupervisorRelation,
    SupervisorStore, SupervisorTarget, Trigger, MAX_QUEUE_AGE_MS,
};

use crate::agent_observation_commands::feed::{
    FeedInstance, ObservationEdge, ObservationEdgeKind, ObservationFeedValue,
    StrongObservationAnchor,
};

pub(crate) type LocalObservationFrame = ObservationFrame<ObservationFeedValue, ObservationEdge>;

/// 用户点击跟进时看到的当前本机实例。完整作用域从后端快照解析。
pub(crate) struct FollowSelection<'a> {
    pub pane_id: &'a str,
    pub agent_id: &'a str,
    pub pty_session_id: &'a str,
    pub cli_generation: &'a str,
    /// 单 pane 末检双采确认的实际 CLI 进程。
    pub cli_process: InstanceIdentity,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Facts {
    activity: ProjectedActivity,
    turn: ProjectedTurn,
    permission: (PendingState, u32),
    input: (PendingState, u32),
    background: (BackgroundCompleteness, u32),
    health: ChannelHealth,
    conflict: bool,
}

impl From<&AgentStateProjection> for Facts {
    fn from(value: &AgentStateProjection) -> Self {
        Self {
            activity: value.activity.effective_value,
            turn: value.turn,
            permission: (
                value.pending.permission.state,
                value.pending.permission.count,
            ),
            input: (value.pending.input.state, value.pending.input.count),
            background: (value.background.completeness, value.background.known_count),
            health: value.channel_health.clone(),
            conflict: value.activity.conflict || value.pending.conflict,
        }
    }
}

impl Facts {
    fn waiting(&self) -> bool {
        !self.conflict
            && matches!(
                self.activity,
                ProjectedActivity::WaitingPermission | ProjectedActivity::WaitingInput
            )
    }

    fn has_actionable_evidence(&self) -> bool {
        self.waiting()
            || self.turn == ProjectedTurn::Running
            || matches!(
                self.activity,
                ProjectedActivity::Running | ProjectedActivity::Retrying
            )
    }

    fn trigger_after(&self, prior: &Self) -> Option<Trigger> {
        if self.waiting() && !prior.waiting() {
            return Some(Trigger::Waiting);
        }
        if self.turn != prior.turn {
            match self.turn {
                ProjectedTurn::InterruptedReported => return Some(Trigger::Interrupted),
                ProjectedTurn::FailedReported => return Some(Trigger::Failed),
                ProjectedTurn::StopCandidate | ProjectedTurn::EndedReported => {
                    return Some(Trigger::CompletionCandidate)
                }
                _ => {}
            }
        }
        if self.activity == ProjectedActivity::Retrying && self.activity != prior.activity {
            return Some(Trigger::HealthAnomaly);
        }
        // Active / IdleCandidate 等屏幕推测可随草稿变化，只更新实时事实。
        let actionable = self.has_actionable_evidence() || prior.has_actionable_evidence();
        actionable.then_some(if !prior.conflict && self.conflict {
            Trigger::HealthAnomaly
        } else {
            Trigger::FactChanged
        })
    }
}

struct Tracked {
    relation: SupervisorRelation,
    target: SupervisorTarget,
    cli_process: InstanceIdentity,
    feed_epoch: String,
    revision: u64,
    facts: Facts,
    reconcile: bool,
    queue_gap: bool,
}

pub(crate) struct SupervisionObservation {
    pub store: SupervisorStore,
    tracked: parking_lot::Mutex<HashMap<String, Tracked>>,
}

pub(crate) fn anchor_target(anchor: &StrongObservationAnchor) -> Option<SupervisorTarget> {
    Some(SupervisorTarget {
        device_id: anchor.device_id.clone()?,
        pane_id: anchor.pane_id.clone(),
        agent_id: anchor.agent_id.clone(),
        pty_session_id: anchor.pty.session_id.clone(),
        cli_generation: anchor.generation.clone(),
        writer_registration: anchor.pty.writer_registration.clone(),
        native: anchor.native.as_ref().map(|native| NativeAnchor {
            collector_epoch: native.collector_epoch.clone(),
            binding_id: native.binding_epoch.clone(),
            consent_revision: native.consent_revision,
            collection_epoch: native.collection_epoch,
            compatibility_epoch: native.compatibility_epoch,
        }),
    })
}

pub(crate) fn exact_row(row: &FeedInstance, target: &SupervisorTarget) -> bool {
    row.pane_id == target.pane_id
        && row.anchor.as_ref().and_then(anchor_target).as_ref() == Some(target)
}

pub(crate) fn facts_match_consumed_frame(
    row: &FeedInstance,
    frame: &LocalObservationFrame,
    target: &SupervisorTarget,
    consumed_revision: u64,
) -> bool {
    if consumed_revision != frame.revision || !exact_row(row, target) {
        return false;
    }
    let (Some(live_cli), Some(actual)) = (
        row.cli_process().verified(),
        row.projection.as_ref().map(Facts::from),
    ) else {
        return false;
    };
    frame
        .value
        .instances
        .iter()
        .find(|published| exact_row(published, target))
        .filter(|published| published.cli_process().matches_published(live_cli))
        .and_then(|published| published.projection.as_ref())
        .is_some_and(|published| Facts::from(published) == actual)
}

fn trigger_for_edge(edge: &ObservationEdge, target: &SupervisorTarget) -> Option<Trigger> {
    if edge.pane_id != target.pane_id
        || edge.agent_id != target.agent_id
        || edge.generation != target.cli_generation
        || edge.writer_registration != target.writer_registration
    {
        return None;
    }
    if let Some(native) = &edge.native {
        if !target.native.as_ref().is_some_and(|target| {
            target.collector_epoch == native.collector_epoch
                && target.binding_id == native.binding_epoch
                && target.consent_revision == native.consent_revision
                && target.collection_epoch == native.collection_epoch
                && target.compatibility_epoch == native.compatibility_epoch
        }) {
            return None;
        }
    }
    Some(match edge.kind {
        ObservationEdgeKind::Busy | ObservationEdgeKind::Idle if edge.native.is_none() => {
            return None;
        }
        ObservationEdgeKind::Busy => Trigger::Progress,
        ObservationEdgeKind::Waiting => Trigger::Waiting,
        ObservationEdgeKind::Idle => Trigger::FactChanged,
        ObservationEdgeKind::Interrupted => Trigger::Interrupted,
        ObservationEdgeKind::Failed => Trigger::Failed,
        ObservationEdgeKind::Retrying => Trigger::HealthAnomaly,
        ObservationEdgeKind::CompletionCandidate => Trigger::CompletionCandidate,
    })
}

impl SupervisionObservation {
    pub fn open(path: PathBuf) -> Result<Self, SupervisionError> {
        Ok(Self {
            store: SupervisorStore::open(path)?,
            tracked: Default::default(),
        })
    }

    /// 调用方先验证本机用户的跟进授权及当前 Chat 会话。
    pub fn bind(
        &self,
        frame: &LocalObservationFrame,
        target: FollowSelection<'_>,
        owner_session: &str,
        scope: &str,
        authorization: &str,
        task_revision: u64,
    ) -> Result<SupervisorRelation, SupervisionError> {
        let row = frame
            .value
            .instances
            .iter()
            .find(|row| {
                row.pane_id == target.pane_id
                    && row.agent_id == target.agent_id
                    && row.generation.as_deref() == Some(target.cli_generation)
                    && row.cli_process().matches_published(target.cli_process)
                    && row
                        .anchor
                        .as_ref()
                        .is_some_and(|anchor| anchor.pty.session_id == target.pty_session_id)
            })
            .ok_or(SupervisionError::Stale)?;
        let cli_process = target.cli_process;
        let target = row
            .anchor
            .as_ref()
            .and_then(anchor_target)
            .ok_or(SupervisionError::Stale)?;
        let facts = row
            .projection
            .as_ref()
            .map(Facts::from)
            .ok_or(SupervisionError::Stale)?;
        let mut tracked = self.tracked.lock();
        let keep_ids: HashSet<String> = tracked.keys().cloned().collect();
        self.store.prune_disabled_or_overflow(&keep_ids)?;
        let relation = self.store.bind_with_epoch(
            target.clone(),
            owner_session,
            scope,
            authorization,
            task_revision,
            &frame.epoch,
        )?;
        tracked.insert(
            relation.id.clone(),
            Tracked {
                relation: relation.clone(),
                target,
                cli_process,
                facts,
                feed_epoch: frame.epoch.clone(),
                revision: frame.revision,
                reconcile: false,
                queue_gap: false,
            },
        );
        Ok(relation)
    }

    pub fn stop(&self, id: &str, owner: &SupervisorOwner) -> Result<(), SupervisionError> {
        let mut tracked = self.tracked.lock();
        let result = self.store.disable(id, owner);
        if tracked
            .get(id)
            .is_some_and(|item| &item.relation.owner == owner)
        {
            tracked.remove(id);
        }
        result
    }

    pub fn prune_orphaned(&self) -> Result<usize, SupervisionError> {
        let tracked = self.tracked.lock();
        let keep_ids: HashSet<String> = tracked.keys().cloned().collect();
        self.store.prune_orphaned(&keep_ids)
    }

    /// 清理不再追踪的 `Disabled` 关系；仅当总数达 `RELATION_LIMIT` 时按从旧到新淘汰未追踪的 `NeedsReconcile`。
    pub fn prune_disabled_or_overflow(&self) -> Result<usize, SupervisionError> {
        let tracked = self.tracked.lock();
        let keep_ids: HashSet<String> = tracked.keys().cloned().collect();
        self.store.prune_disabled_or_overflow(&keep_ids)
    }

    pub fn request(&self, id: &str, session: &str, now: u64) -> Result<(), SupervisionError> {
        let tracked = self.tracked.lock();
        let item = tracked
            .get(id)
            .filter(|item| !item.reconcile && item.relation.owner.session_id == session)
            .ok_or(SupervisionError::Stale)?;
        self.store.enqueue_with_epoch(
            id,
            &item.relation.owner,
            &item.target,
            item.relation.task_revision,
            &item.feed_epoch,
            item.revision,
            Trigger::UserRequest,
            now,
            now.saturating_add(MAX_QUEUE_AGE_MS),
        )
    }

    /// 返回无法接收全部重要事实的关系，调用方据此显示容量状态。
    pub fn observe(&self, frame: &LocalObservationFrame, now_ms: u64) -> Vec<String> {
        let mut saturated = Vec::new();
        let mut tracked = self.tracked.lock();
        for item in tracked.values_mut() {
            let same_feed = item.feed_epoch == frame.epoch;
            if same_feed && frame.revision <= item.revision && !frame.gap {
                continue;
            }
            let current = same_feed
                .then(|| {
                    frame
                        .value
                        .instances
                        .iter()
                        .find(|row| exact_row(row, &item.target))
                        .filter(|row| {
                            if item.reconcile {
                                row.cli_process().verified() == Some(item.cli_process)
                            } else {
                                row.cli_process().matches_published(item.cli_process)
                            }
                        })
                        .and_then(|row| row.projection.as_ref())
                        .map(Facts::from)
                })
                .flatten();
            let effective_rev = if same_feed {
                item.revision = item.revision.max(frame.revision);
                item.revision
            } else {
                frame.revision
            };
            let Some(facts) = current else {
                if !item.reconcile {
                    let _ = self.store.invalidate_target(
                        &item.relation.id,
                        &item.relation.owner,
                        &item.target,
                    );
                    item.reconcile = true;
                }
                continue;
            };
            if item.reconcile {
                // 只允许逐字相同的原锚回到现行授权。换代须重新选定。
                if let Ok(relation) = self.store.reconcile_with_epoch(
                    &item.relation.id,
                    item.target.clone(),
                    &frame.epoch,
                ) {
                    item.reconcile = false;
                    item.relation = relation;
                } else {
                    continue;
                }
            }

            let keep_until = now_ms.saturating_add(MAX_QUEUE_AGE_MS);
            let enqueue = |reason| {
                self.store.enqueue_with_epoch(
                    &item.relation.id,
                    &item.relation.owner,
                    &item.target,
                    item.relation.task_revision,
                    &frame.epoch,
                    effective_rev,
                    reason,
                    now_ms,
                    keep_until,
                )
            };
            let mut triggers: Vec<_> = if frame.gap {
                Vec::new()
            } else {
                frame
                    .edges
                    .iter()
                    .filter_map(|edge| trigger_for_edge(edge, &item.target))
                    .collect()
            };
            if frame.gap || item.queue_gap {
                self.store
                    .revoke_reports(&item.relation.id, &item.relation.owner, &item.target);
                if item.queue_gap
                    || facts.has_actionable_evidence()
                    || item.facts.has_actionable_evidence()
                {
                    triggers.push(Trigger::HealthAnomaly);
                }
            }
            if facts != item.facts {
                triggers.extend(facts.trigger_after(&item.facts));
                item.facts = facts;
            }
            item.queue_gap = false;
            for reason in triggers {
                item.queue_gap |= matches!(enqueue(reason), Err(SupervisionError::QueueFull));
            }
            if item.queue_gap {
                // 投递尚不完整，先撤销旧报告资格，并推进水位淘汰对应旧水位的在途分析。
                self.store
                    .revoke_reports(&item.relation.id, &item.relation.owner, &item.target);
                let _ = enqueue(Trigger::FactChanged);
                saturated.push(item.relation.id.clone());
            }
        }
        saturated
    }

    /// 在发起回合和发布前用本轮票复核相同 scope、实例与任务 revision。
    pub fn target_is_current(&self, frame: &LocalObservationFrame, job: &SupervisorJob) -> bool {
        self.tracked
            .lock()
            .get(&job.relation_id)
            .is_some_and(|item| {
                !item.reconcile
                    && item.relation.owner == job.owner
                    && item.feed_epoch == frame.epoch
                    && job.observation_epoch == frame.epoch
                    && item.relation.task_revision == job.task_revision
                    && item.target == job.target
                    && self
                        .store
                        .target_is_current(&job.relation_id, &job.owner, &job.target)
                    && frame.value.instances.iter().any(|row| {
                        exact_row(row, &item.target)
                            && row.projection.is_some()
                            && row.cli_process().matches_published(item.cli_process)
                    })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_observation_commands::feed::CliProcessEvidence;
    use crate::pty_tauri::PtyObservationIdentity;
    use kaya_core::agents::{
        state_projection::{project_instance, ProjectionInput},
        state_registry::{entry_snapshot, new_agent_state_registry, seed, AgentRunState},
    };

    const TEST_CLI_PROCESS: InstanceIdentity = InstanceIdentity {
        pid: 7,
        started_at: 10,
    };

    fn frame(revision: u64, writer: &str, events: Vec<ObservationEdge>) -> LocalObservationFrame {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "codex",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        let projection = project_instance(ProjectionInput {
            pane_id: "pane".into(),
            instance: entry_snapshot(&registry, "pane").unwrap(),
            native: None,
            writer_epoch: Some(writer.into()),
            now_ms: 0,
            compatibility: None,
        });
        LocalObservationFrame {
            epoch: "boot".into(),
            revision,
            edges: events,
            gap: false,
            value: ObservationFeedValue {
                initialized: true,
                instances: vec![FeedInstance {
                    pane_id: "pane".into(),
                    agent_id: "codex".into(),
                    generation: Some("7:10".into()),
                    session_id: Some("pty".into()),
                    projection: Some(projection),
                    automation_scope: None,
                    #[cfg(feature = "isolated-test")]
                    screen_captured_at: None,
                    #[cfg(feature = "isolated-test")]
                    screen_input_state: None,
                    #[cfg(feature = "isolated-test")]
                    screen_capture_stamp: None,
                    anchor: Some(StrongObservationAnchor {
                        cli_process: CliProcessEvidence::Verified(TEST_CLI_PROCESS),
                        device_id: Some("device".into()),
                        pane_id: "pane".into(),
                        agent_id: "codex".into(),
                        generation: "7:10".into(),
                        pty: PtyObservationIdentity {
                            session_id: "pty".into(),
                            writer_registration: writer.into(),
                        },
                        native: None,
                    }),
                }],
            },
        }
    }

    fn waiting(writer: &str) -> ObservationEdge {
        ObservationEdge {
            pane_id: "pane".into(),
            agent_id: "codex".into(),
            generation: "7:10".into(),
            writer_registration: writer.into(),
            native: None,
            kind: ObservationEdgeKind::Waiting,
        }
    }

    #[test]
    fn editing_and_clearing_a_draft_do_not_schedule_supervision() {
        let temp = tempfile::tempdir().unwrap();
        let service = SupervisionObservation::open(temp.path().join("relations.json")).unwrap();
        let mut idle = frame(1, "writer", vec![]);
        let projection = idle.value.instances[0].projection.as_mut().unwrap();
        projection.activity.effective_value = ProjectedActivity::IdleCandidate;
        projection.turn = ProjectedTurn::Unknown;
        service
            .bind(
                &idle,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();

        let mut draft = frame(2, "writer", vec![]);
        draft.value.instances[0]
            .projection
            .as_mut()
            .unwrap()
            .activity
            .effective_value = ProjectedActivity::Active;
        draft.edges.push(ObservationEdge {
            kind: ObservationEdgeKind::Busy,
            ..waiting("writer")
        });
        service.observe(&draft, 1);
        assert!(service.store.next(2_001).is_none());

        draft.gap = true;
        service.observe(&draft, 2_001);
        assert!(service.store.next(4_001).is_none());

        idle.revision += 2;
        idle.edges.push(ObservationEdge {
            kind: ObservationEdgeKind::Idle,
            ..waiting("writer")
        });
        service.observe(&idle, 3_000);
        assert!(service.store.next(5_000).is_none());
    }

    #[test]
    fn report_fact_wire_changes_when_waiting_counts_or_background_evidence_change() {
        let original = frame(1, "writer", vec![]);
        let projection = original.value.instances[0].projection.as_ref().unwrap();
        let initial = serde_json::to_value(Facts::from(projection)).unwrap();
        let mut changed = projection.clone();
        changed.pending.permission.count += 1;
        assert_ne!(
            serde_json::to_value(Facts::from(&changed)).unwrap(),
            initial
        );
        changed = projection.clone();
        changed.background.known_count += 1;
        assert_ne!(
            serde_json::to_value(Facts::from(&changed)).unwrap(),
            initial
        );
    }

    #[test]
    fn unpublished_count_change_cannot_be_combined_with_consumed_event_revision() {
        let published = frame(5, "writer", vec![]);
        let mut fresh = published.value.instances[0].clone();
        let target = anchor_target(fresh.anchor.as_ref().unwrap()).unwrap();
        fresh.anchor.as_mut().unwrap().cli_process = CliProcessEvidence::Verified(TEST_CLI_PROCESS);
        assert!(facts_match_consumed_frame(&fresh, &published, &target, 5));
        assert!(!facts_match_consumed_frame(&fresh, &published, &target, 4));
        fresh.projection.as_mut().unwrap().pending.input.count += 1;
        assert!(!facts_match_consumed_frame(&fresh, &published, &target, 5));
    }

    #[test]
    fn consumed_frame_accepts_unrequested_cli_but_requires_exact_live_identity() {
        use crate::agent_observation_commands::feed::CliProcessEvidence::{
            NotRequested, Unproven, Verified,
        };
        use kaya_core::agents::instance::InstanceIdentity;

        let mut published = frame(5, "writer", vec![]);
        let mut live = published.value.instances[0].clone();
        let target = anchor_target(live.anchor.as_ref().unwrap()).unwrap();
        let exact = Verified(InstanceIdentity {
            pid: 7,
            started_at: 10,
        });
        let different_start = Verified(InstanceIdentity {
            pid: 7,
            started_at: 11,
        });
        for (feed_sample, live_sample, expected) in [
            (NotRequested, exact, true),
            (NotRequested, NotRequested, false),
            (NotRequested, Unproven, false),
            (Unproven, exact, false),
            (different_start, exact, false),
            (exact, exact, true),
        ] {
            published.value.instances[0]
                .anchor
                .as_mut()
                .unwrap()
                .cli_process = feed_sample;
            live.anchor.as_mut().unwrap().cli_process = live_sample;
            assert_eq!(
                facts_match_consumed_frame(&live, &published, &target, 5),
                expected,
                "feed={feed_sample:?}, live={live_sample:?}",
            );
        }
    }

    #[test]
    fn follows_only_original_pty_and_material_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let service = SupervisionObservation::open(temp.path().join("relations.json")).unwrap();
        let relation = service
            .bind(
                &frame(1, "original", vec![]),
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        service.observe(&frame(2, "original", vec![waiting("other")]), 10);
        assert!(service.store.next(2000).is_none());

        service.observe(&frame(3, "original", vec![waiting("original")]), 3000);
        let job = service
            .store
            .next(5000)
            .expect("one original waiting notification");
        assert_eq!(job.events[0].reason, Trigger::Waiting);
        let quiet = frame(4, "original", vec![]);
        service.observe(&quiet, 5100);
        assert!(service.target_is_current(&quiet, &job));
        assert!(!*job.cancel.borrow());

        let replacement = frame(5, "replacement", vec![waiting("replacement")]);
        service.observe(&replacement, 5200);
        assert!(*job.cancel.borrow());
        assert!(!service.target_is_current(&replacement, &job));
        assert_eq!(
            service.store.snapshot()[0].status,
            kaya_core::supervision::RelationStatus::NeedsReconcile
        );
        service.store.abandon(job, 5200);
        assert!(service.store.next(50_000).is_none());
        service.stop(&relation.id, &relation.owner).unwrap();
    }

    #[test]
    fn full_relation_queue_leaves_a_visible_gap_and_recovers_without_replaying_edges() {
        use kaya_core::supervision::PENDING_LIMIT;

        let temp = tempfile::tempdir().unwrap();
        let service = SupervisionObservation::open(temp.path().join("relations.json")).unwrap();
        let relation = service
            .bind(
                &frame(1, "original", vec![]),
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        let end = 1 + PENDING_LIMIT as u64;
        for revision in 2..=end {
            assert!(service
                .observe(&frame(revision, "original", vec![waiting("original")]), 1)
                .is_empty());
        }
        assert_eq!(
            service.observe(&frame(end + 1, "original", vec![waiting("original")]), 2),
            vec![relation.id]
        );

        let job = service.store.next(2001).unwrap();
        assert_eq!(job.events.len(), PENDING_LIMIT);
        let delivered = service.store.finish(job, 2002).unwrap();
        service.store.claim(delivered, 2003).unwrap();
        assert!(service
            .observe(&frame(end + 2, "original", vec![]), 2100)
            .is_empty());
        let followup = service.store.next(4100).unwrap();
        assert_eq!(followup.events.len(), 1);
        assert_eq!(followup.events[0].reason, Trigger::HealthAnomaly);
    }

    #[test]
    fn prune_orphaned_removes_untracked_reconcile_rows_while_keeping_tracked() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("relations.json");
        let first = SupervisionObservation::open(path.clone()).unwrap();
        let orphan = first
            .bind(
                &frame(1, "original", vec![]),
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "old-session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        drop(first);

        let second = SupervisionObservation::open(path).unwrap();
        assert_eq!(second.store.snapshot().len(), 1);
        assert_eq!(second.store.snapshot()[0].id, orphan.id);

        let mut second_frame = frame(2, "original", vec![]);
        let second_instance = &mut second_frame.value.instances[0];
        second_instance.pane_id = "pane-2".into();
        second_instance.generation = Some("8:10".into());
        second_instance.session_id = Some("pty-2".into());
        if let Some(anchor) = second_instance.anchor.as_mut() {
            anchor.pane_id = "pane-2".into();
            anchor.generation = "8:10".into();
            anchor.pty.session_id = "pty-2".into();
        }
        let kept = second
            .bind(
                &second_frame,
                FollowSelection {
                    pane_id: "pane-2",
                    agent_id: "codex",
                    pty_session_id: "pty-2",
                    cli_generation: "8:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "new-session",
                "scope",
                "consent",
                1,
            )
            .unwrap();
        let mut replacement_frame = frame(3, "replacement", vec![]);
        let replacement_instance = &mut replacement_frame.value.instances[0];
        replacement_instance.pane_id = "pane-2".into();
        replacement_instance.generation = Some("8:10".into());
        replacement_instance.session_id = Some("pty-2".into());
        if let Some(anchor) = replacement_instance.anchor.as_mut() {
            anchor.pane_id = "pane-2".into();
            anchor.generation = "8:10".into();
            anchor.pty.session_id = "pty-2".into();
        }
        second.observe(&replacement_frame, 100);
        assert_eq!(second.store.snapshot().len(), 2);

        let pruned = second.prune_orphaned().unwrap();
        assert_eq!(pruned, 1);
        let remaining = second.store.snapshot();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, kept.id);
        assert_eq!(
            remaining[0].status,
            kaya_core::supervision::RelationStatus::NeedsReconcile
        );
    }

    #[test]
    fn observation_gap_with_unchanged_facts_and_same_revision_revokes_prior_report() {
        let temp = tempfile::tempdir().unwrap();
        let service = SupervisionObservation::open(temp.path().join("relations.json")).unwrap();
        let initial = frame(1, "original", vec![]);
        let target = anchor_target(initial.value.instances[0].anchor.as_ref().unwrap()).unwrap();
        let relation = service
            .bind(
                &initial,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();

        let mut observed = frame(2, "original", vec![waiting("original")]);
        observed.value.instances[0]
            .projection
            .as_mut()
            .unwrap()
            .turn = ProjectedTurn::Running;
        assert!(service.observe(&observed, 10).is_empty());
        let job = service.store.next(2_010).unwrap();
        let ticket = service.store.finish(job, 2_011).unwrap();
        let claimed = service.store.claim(ticket, 2_012).unwrap();
        assert_eq!(
            service.store.with_current_report(
                &relation,
                &target,
                2,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "current"
            ),
            Some("current")
        );

        // 相同 revision 且事实完全未变化的 gap 帧绝不得被静默忽略，必须立即撤销旧报告资格并触发异常恢复。
        let mut same_rev_gap = observed;
        same_rev_gap.edges.clear();
        same_rev_gap.gap = true;
        assert!(service.observe(&same_rev_gap, 2_020).is_empty());
        assert_eq!(
            service.store.with_current_report(
                &relation,
                &target,
                2,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "current"
            ),
            None
        );

        let recovery = service
            .store
            .next(4_020)
            .expect("same-revision gap must schedule HealthAnomaly recovery");
        assert_eq!(recovery.events.len(), 1);
        assert_eq!(recovery.events[0].reason, Trigger::HealthAnomaly);
        let recovery_ticket = service.store.finish(recovery, 4_021).unwrap();
        let recovered = service.store.claim(recovery_ticket, 4_022).unwrap();
        assert_eq!(
            service.store.with_current_report(
                &relation,
                &target,
                2,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "old"
            ),
            None
        );
        assert_eq!(
            service.store.with_current_report(
                &relation,
                &target,
                2,
                recovered.reconcile_epoch,
                recovered.claim_seq,
                || "recovered"
            ),
            Some("recovered")
        );
    }

    #[test]
    fn queue_full_revokes_prior_report_eligibility_immediately() {
        use kaya_core::supervision::PENDING_LIMIT;

        let temp = tempfile::tempdir().unwrap();
        let service = SupervisionObservation::open(temp.path().join("relations.json")).unwrap();
        let initial = frame(1, "original", vec![]);
        let target = anchor_target(initial.value.instances[0].anchor.as_ref().unwrap()).unwrap();
        let relation = service
            .bind(
                &initial,
                FollowSelection {
                    pane_id: "pane",
                    agent_id: "codex",
                    pty_session_id: "pty",
                    cli_generation: "7:10",
                    cli_process: TEST_CLI_PROCESS,
                },
                "session",
                "scope",
                "consent",
                1,
            )
            .unwrap();

        // 1 条在 t=2_000 即就绪的事件 + 127 条在 t=4_000 才就绪的事件 → 消费 1 条并认领后 pending=127。
        assert!(service
            .observe(&frame(2, "original", vec![waiting("original")]), 0)
            .is_empty());
        let tail_rev = 1 + PENDING_LIMIT as u64;
        for revision in 3..=tail_rev {
            assert!(service
                .observe(
                    &frame(revision, "original", vec![waiting("original")]),
                    2_000
                )
                .is_empty());
        }
        let job = service.store.next(2_000).unwrap();
        assert_eq!(job.events.len(), 1);
        assert_eq!(job.observation_revision, tail_rev);
        let ticket = service.store.finish(job, 2_001).unwrap();
        let claimed = service.store.claim(ticket, 2_002).unwrap();
        assert_eq!(
            service.store.with_current_report(
                &relation,
                &target,
                tail_rev,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "ok"
            ),
            Some("ok")
        );

        // 下一帧带两条边沿：第 1 条占满第 128 槽，第 2 条触发 QueueFull；旧报告资格必须立即撤销。
        let mut overflow = frame(tail_rev + 1, "original", vec![waiting("original")]);
        overflow.value.instances[0]
            .projection
            .as_mut()
            .unwrap()
            .turn = ProjectedTurn::FailedReported;
        let saturated = service.observe(&overflow, 2_003);
        assert_eq!(saturated, vec![relation.id.clone()]);
        assert_eq!(
            service.store.with_current_report(
                &relation,
                &target,
                tail_rev,
                claimed.reconcile_epoch,
                claimed.claim_seq,
                || "ok"
            ),
            None
        );

        // 即使随后排空并认领积压批次，只要队列缺口尚未恢复，下一次事实不变的观察仍须立刻撤销该报告并调度 HealthAnomaly。
        let drained = service.store.next(4_003).unwrap();
        assert_eq!(drained.events.len(), PENDING_LIMIT);
        let drained_ticket = service.store.finish(drained, 4_004).unwrap();
        let drained_claim = service.store.claim(drained_ticket, 4_005).unwrap();
        assert_eq!(
            service.store.with_current_report(
                &relation,
                &target,
                tail_rev + 1,
                drained_claim.reconcile_epoch,
                drained_claim.claim_seq,
                || "drained"
            ),
            Some("drained")
        );
        assert!(service
            .observe(&frame(tail_rev + 2, "original", vec![]), 4_100)
            .is_empty());
        assert_eq!(
            service.store.with_current_report(
                &relation,
                &target,
                tail_rev + 1,
                drained_claim.reconcile_epoch,
                drained_claim.claim_seq,
                || "drained"
            ),
            None
        );
        let followup = service.store.next(6_100).unwrap();
        assert_eq!(followup.events.len(), 1);
        assert_eq!(followup.events[0].reason, Trigger::HealthAnomaly);
    }
}
