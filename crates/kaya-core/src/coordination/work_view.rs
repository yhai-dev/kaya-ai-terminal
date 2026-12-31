use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use crate::coordination::engine::CoordinationEngine;
use crate::coordination::execution::{ClaimExecutionState, ClaimOccupancy, ReleaseReason};
use crate::coordination::model::{AgentInstanceKey, SchedulingAuthoritySnapshot};
use crate::coordination::projection_output::{generation, identifier};
use crate::coordination::work::{
    Assignment, AssignmentEndReason, AssignmentMode, AssignmentState, Attention, ReportKind,
    ReportSource, WaitingOn, WorkCounts, WorkItem, WorkItemMode, WorkLifecycle, WorkOutcome,
};
use crate::coordination::work_store::{CoordinationError, CoordinationResult};

#[derive(Debug, Clone, Serialize)]
pub struct WorkReportView {
    pub kind: ReportKind,
    pub source: ReportSource,
    pub observed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkAssignmentView {
    pub assignment_id: String,
    pub agent_instance: AgentInstanceKey,
    pub mode: AssignmentMode,
    pub attempt: u32,
    pub state: AssignmentState,
    pub recovery_of: Option<String>,
    pub claim_id: Option<String>,
    pub latest_report: Option<WorkReportView>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<AssignmentEndReason>,
    pub revision: u64,
}

impl From<Assignment> for WorkAssignmentView {
    fn from(assignment: Assignment) -> Self {
        Self {
            assignment_id: identifier(&assignment.assignment_id),
            agent_instance: AgentInstanceKey {
                device_id: identifier(&assignment.agent_instance.device_id),
                pane_id: identifier(&assignment.agent_instance.pane_id),
                agent_id: identifier(&assignment.agent_instance.agent_id),
                generation: generation(&assignment.agent_instance.generation),
                native_session_id: assignment
                    .agent_instance
                    .native_session_id
                    .as_deref()
                    .map(identifier),
            },
            mode: assignment.mode,
            attempt: assignment.attempt,
            state: assignment.state,
            recovery_of: assignment.recovery_of.as_deref().map(identifier),
            claim_id: assignment.claim_id.as_deref().map(identifier),
            latest_report: assignment.latest_report.map(|report| WorkReportView {
                kind: report.kind,
                source: report.source,
                observed_at: report.observed_at,
            }),
            started_at: assignment.started_at,
            ended_at: assignment.ended_at,
            end_reason: assignment.end_reason,
            revision: assignment.revision,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkClaimView {
    pub claim_id: String,
    pub execution_device_id: String,
    pub execution_epoch: u64,
    pub execution_state: ClaimExecutionState,
    pub occupancy: ClaimOccupancy,
    pub confirmed: bool,
    pub release_reason: Option<ReleaseReason>,
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerInputState {
    Queued,
    Delivered,
    Failed,
    Ambiguous,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceReview {
    pub delivery: ReviewDelivery,
    pub claimed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDelivery {
    Pending,
    Ambiguous,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkItemView {
    pub work_item_id: String,
    pub owner_device_id: String,
    pub coordinator_epoch: u64,
    pub project_id: Option<String>,
    pub mode: WorkItemMode,
    pub goal_summary: String,
    pub lifecycle: WorkLifecycle,
    pub outcome: Option<WorkOutcome>,
    pub waiting_on: WaitingOn,
    pub attention: Option<Attention>,
    pub current_acceptance_id: Option<String>,
    pub revision: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub assignment: Option<WorkAssignmentView>,
    pub claim: Option<WorkClaimView>,
    pub mandate: Option<WorkMandateView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduler_block: Option<SchedulerBlockView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_input_state: Option<OwnerInputState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_review: Option<DeviceReview>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SchedulerBlockView {
    pub reason_code: String,
    pub target: Option<AgentInstanceKey>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkMandateView {
    pub revision: u64,
    pub status: crate::coordination::work::MandateStatus,
    pub project_scope: Vec<String>,
    pub action_scope: Vec<crate::coordination::work::ActionScope>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkListView {
    pub authority: SchedulingAuthoritySnapshot,
    pub work_revision: u64,
    pub items: Vec<WorkItemView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkStateView {
    pub authority: SchedulingAuthoritySnapshot,
    pub work_revision: u64,
    pub counts: WorkCounts,
}

impl CoordinationEngine {
    pub async fn work_state(&self) -> CoordinationResult<WorkStateView> {
        let work_revision = self.store().work_revision().await?;
        let authority = self.scheduling_authority().await?;
        let counts = self.store().work_counts().await?;
        if self.store().work_revision().await? != work_revision
            || self.scheduling_authority().await? != authority
        {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        Ok(WorkStateView {
            authority,
            work_revision,
            counts,
        })
    }

    pub async fn work_list(&self, limit: usize) -> CoordinationResult<WorkListView> {
        self.work_list_scoped(limit, None).await
    }

    /// 按可见项目集合过滤读取 Assignment / Claim；None 表示不额外过滤。
    pub async fn work_list_scoped(
        &self,
        limit: usize,
        projects: Option<&HashSet<String>>,
    ) -> CoordinationResult<WorkListView> {
        let work_revision = self.store().work_revision().await?;
        let authority = self.scheduling_authority().await?;
        let items = self.store().list_work_items(200).await?;
        let mut views = Vec::with_capacity(items.len());
        for item in items
            .into_iter()
            .filter(|item| project_visible(item, projects))
            .take(limit.min(200))
        {
            views.push(self.work_item_view(item).await?);
        }
        if self.store().work_revision().await? != work_revision
            || self.scheduling_authority().await? != authority
        {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        Ok(WorkListView {
            authority,
            work_revision,
            items: views,
        })
    }

    pub async fn work_view(&self, work_item_id: &str) -> CoordinationResult<Option<WorkItemView>> {
        self.work_view_scoped(work_item_id, None).await
    }

    pub async fn work_view_scoped(
        &self,
        work_item_id: &str,
        projects: Option<&HashSet<String>>,
    ) -> CoordinationResult<Option<WorkItemView>> {
        let work_revision = self.store().work_revision().await?;
        let Some(item) = self
            .work_item(work_item_id)
            .await?
            .filter(|item| project_visible(item, projects))
        else {
            return Ok(None);
        };
        let view = self.work_item_view(item).await?;
        if self.store().work_revision().await? != work_revision {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        Ok(Some(view))
    }

    async fn work_item_view(&self, item: WorkItem) -> CoordinationResult<WorkItemView> {
        let owner_id = item.work_item_id.clone();
        let device = self.device_id().to_owned();
        let (owner_input_state, device_review) = self
            .store()
            .access(move |store| {
                Ok((
                    store.owner_input_state(&owner_id)?,
                    store.device_review(&owner_id, &device)?,
                ))
            })
            .await?;
        let id = item.work_item_id.clone();
        let revision = item.revision;
        let scheduler_block = self
            .store()
            .access(move |store| store.scheduler_block(&id, revision))
            .await?
            .map(|block| SchedulerBlockView {
                reason_code: block.reason_code,
                target: block.target.map(|target| AgentInstanceKey {
                    device_id: identifier(&target.device_id),
                    pane_id: identifier(&target.pane_id),
                    agent_id: identifier(&target.agent_id),
                    generation: generation(&target.generation),
                    native_session_id: target.native_session_id.as_deref().map(identifier),
                }),
            });
        let mandate = if let Some(id) = item.mandate_id.clone() {
            self.store()
                .access(move |store| store.mandate(&id))
                .await?
                .map(|mandate| WorkMandateView {
                    revision: mandate.revision,
                    status: mandate.status,
                    project_scope: mandate
                        .project_scope
                        .iter()
                        .map(|id| identifier(id))
                        .collect(),
                    action_scope: mandate.action_scope,
                })
        } else {
            None
        };
        let assignment = self
            .store()
            .list_assignments(item.work_item_id.clone())
            .await?
            .into_iter()
            .last();
        let claim = match assignment.as_ref().and_then(|value| value.claim_id.clone()) {
            Some(claim_id) => self.store().execution_claim(claim_id).await?,
            None => None,
        };
        Ok(WorkItemView {
            work_item_id: identifier(&item.work_item_id),
            owner_device_id: identifier(&item.owner_device_id),
            coordinator_epoch: item.coordinator_epoch,
            project_id: item.project_id.as_deref().map(identifier),
            mode: item.mode,
            goal_summary: strict(&item.goal_summary),
            lifecycle: item.lifecycle,
            outcome: item.outcome,
            waiting_on: item.waiting_on,
            attention: item.attention,
            current_acceptance_id: item.current_acceptance_id.as_deref().map(identifier),
            revision: item.revision,
            created_at: item.created_at,
            updated_at: item.updated_at,
            assignment: assignment.map(WorkAssignmentView::from),
            claim: claim.map(|claim| WorkClaimView {
                claim_id: identifier(&claim.claim_id),
                execution_device_id: identifier(&claim.execution_device_id),
                execution_epoch: claim.execution_epoch,
                execution_state: claim.execution_state,
                occupancy: claim.occupancy,
                confirmed: claim.confirmed,
                release_reason: claim.release_reason,
                revision: claim.revision,
            }),
            mandate,
            scheduler_block,
            owner_input_state,
            device_review,
        })
    }
}

fn project_visible(item: &WorkItem, projects: Option<&HashSet<String>>) -> bool {
    projects.is_none_or(|projects| {
        item.project_id
            .as_ref()
            .is_some_and(|id| projects.contains(id))
    })
}

fn strict(value: &str) -> String {
    crate::llm::scrub::scrub_text(value, crate::llm::scrub::ScrubLevel::Strict).text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::work::{AssignmentReport, ReportKind, ReportSource};

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test]
    async fn device_review_survives_host_identity_creation_and_requires_local_confirmation() {
        use crate::coordination::adoption::ConfirmDeviceReview;
        use crate::coordination::work_store::store_dispatch::tests::{accept, store};
        use crate::remote::device::{
            device_path_for, ensure_device_at, save_device_blocking, DeviceIdentity,
        };
        let (directory, mut original) = store();
        let home = directory.path();
        let legacy_path = home.join(".kaya/remote/device.json");
        save_device_blocking(
            &legacy_path,
            &DeviceIdentity {
                device_id: "device-a".into(),
                device_name: "Old Mac".into(),
                spa_enabled: true,
            },
        )
        .unwrap();
        let legacy = std::fs::read(&legacy_path).unwrap();
        let queued = accept(&mut original);
        let mut ended = queued.clone();
        ended.work_item_id = "wi_ended".into();
        ended.lifecycle = WorkLifecycle::Ended;
        ended.outcome = Some(WorkOutcome::Completed);
        original.insert_work_item(&ended).unwrap();
        drop(original);

        let host_path = device_path_for(home.to_str().unwrap());
        let host = ensure_device_at(&host_path).await.unwrap();
        assert_ne!(host.device_id, queued.owner_device_id);
        assert!(!host.spa_enabled);
        // 设备落盘后、工作恢复前退出，重启仍要识别换代。
        let device = ensure_device_at(&host_path).await.unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(home.join("work.sqlite3"), device.device_id.clone()).unwrap();
        engine.configure_home(home);
        engine.recover().await.unwrap();
        let list = engine.work_list(1).await.unwrap();
        let review = &list.items[0];
        assert_eq!(review.work_item_id, queued.work_item_id);
        assert!(review.assignment.is_none() && review.mandate.is_none());
        assert_eq!(
            serde_json::to_value(review).unwrap()["device_review"],
            serde_json::json!({"delivery":"unknown","claimed":false})
        );
        assert!(engine
            .work_view("wi_ended")
            .await
            .unwrap()
            .unwrap()
            .device_review
            .is_none());
        engine
            .confirm_device_review(ConfirmDeviceReview {
                work_item_id: review.work_item_id.clone(),
                expected_revision: review.revision,
                expected_owner_device_id: review.owner_device_id.clone(),
                expected_writer_epoch: list.authority.writer_epoch,
                confirm_device_review: true,
            })
            .await
            .unwrap();
        let item = engine
            .work_view(&queued.work_item_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.owner_device_id, device.device_id);
        assert!(item.device_review.unwrap().claimed);
        assert_eq!(item.mode, WorkItemMode::Observed);
        assert!(item.mandate.is_none() && item.assignment.is_none());
        assert_eq!(ensure_device_at(&host_path).await.unwrap(), host);
        assert_eq!(std::fs::read(legacy_path).unwrap(), legacy);
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn owner_input_delivery_projection_survives_restart_without_changing_original_execution()
    {
        use crate::coordination::outbox::OutboxState;
        use crate::coordination::work_store::store_router::tests::{request, running_owner};
        for (state, expected) in [
            (OutboxState::Pending, "queued"),
            (OutboxState::Dropped, "failed"),
            (OutboxState::Ambiguous, "ambiguous"),
            (OutboxState::Done, "delivered"),
        ] {
            let (directory, mut store, claim) = running_owner();
            let original_work = store.work_item("wi_1").unwrap().unwrap();
            let original_assignments = store.list_assignments("wi_1").unwrap();
            let effect = store
                .route_admission(request(&store))
                .unwrap()
                .continuation
                .unwrap()
                .effect;
            let before = store.work_revision().unwrap();
            if state != OutboxState::Pending {
                let effect = store.claim_execution_effect(&effect.effect_id).unwrap();
                store
                    .finish_execution_effect(&effect.effect_id, effect.attempt, state)
                    .unwrap();
            }
            let after = store.work_revision().unwrap();
            assert_eq!(store.work_item("wi_1").unwrap().unwrap(), original_work);
            assert_eq!(
                store.list_assignments("wi_1").unwrap(),
                original_assignments
            );
            assert_eq!(
                store.execution_claim(&claim.claim_id).unwrap().unwrap(),
                claim
            );
            drop(store);
            let (engine, actor) =
                CoordinationEngine::spawn(directory.path().join("work.sqlite3"), "device-a".into())
                    .unwrap();
            let view =
                serde_json::to_value(engine.work_view("wi_1").await.unwrap().unwrap()).unwrap();
            assert_eq!(
                view.get("owner_input_state")
                    .and_then(serde_json::Value::as_str),
                Some(expected)
            );
            if state != OutboxState::Pending {
                assert!(after > before, "投递状态改变必须唤醒版本驱动投影");
            }
            actor.shutdown().await.unwrap();
        }
    }

    #[test]
    fn owner_input_projection_keeps_older_ambiguity_until_settled_and_publishes_recovery() {
        use crate::coordination::outbox::OutboxState;
        use crate::coordination::work_store::store_router::tests::{request, running_owner};
        let (_directory, mut store, _) = running_owner();
        let first = store
            .route_admission(request(&store))
            .unwrap()
            .continuation
            .unwrap()
            .effect;
        let first = store.claim_execution_effect(&first.effect_id).unwrap();
        let before = store.work_revision().unwrap();
        assert_eq!(store.recover_execution_outbox().unwrap(), 1);
        assert!(store.work_revision().unwrap() > before);
        let mut next = request(&store);
        next.event.source_event_id = "message-2".into();
        next.event.payload_ref = "conversation:th_1/message-2".into();
        next.owner_input.as_mut().unwrap().id = "oci_22222222222222222222222222222222".into();
        store.route_admission(next).unwrap();
        assert!(matches!(
            store.owner_input_state("wi_1").unwrap(),
            Some(OwnerInputState::Ambiguous)
        ));
        let before = store.work_revision().unwrap();
        store
            .settle_ambiguous_execution_effect(
                &first.effect_id,
                first.attempt,
                OutboxState::Dropped,
            )
            .unwrap();
        assert!(store.work_revision().unwrap() > before);
        assert!(matches!(
            store.owner_input_state("wi_1").unwrap(),
            Some(OwnerInputState::Queued)
        ));
    }

    #[test]
    fn report_projection_keeps_provenance_without_report_body() {
        let now = Utc::now();
        let view = WorkAssignmentView::from(Assignment {
            assignment_id: "as_1".into(),
            work_item_id: "wi_1".into(),
            agent_instance: AgentInstanceKey {
                device_id: "01JAA9Z3W4BEXKD8H7S6F5N2MQ".into(),
                pane_id: "tab_1234567890abcdef1234567890abcdef".into(),
                agent_id: "claude".into(),
                generation: "1:1".into(),
                native_session_id: None,
            },
            mode: AssignmentMode::Dispatched,
            attempt: 1,
            state: AssignmentState::Running,
            recovery_of: None,
            claim_id: Some("clm_1".into()),
            active_children: 0,
            latest_report: Some(AssignmentReport {
                kind: ReportKind::Progress,
                source: ReportSource::Native,
                summary: "raw report body".into(),
                observed_at: now,
            }),
            started_at: now,
            ended_at: None,
            end_reason: None,
            revision: 1,
        });
        let wire = serde_json::to_string(&view).expect("serialize");
        assert!(wire.contains("\"source\":\"native\""));
        assert!(!wire.contains("raw report body"));
        assert_eq!(view.agent_instance.device_id, "01JAA9Z3W4BEXKD8H7S6F5N2MQ");
        assert_eq!(
            view.agent_instance.pane_id,
            "tab_1234567890abcdef1234567890abcdef"
        );
    }
}
