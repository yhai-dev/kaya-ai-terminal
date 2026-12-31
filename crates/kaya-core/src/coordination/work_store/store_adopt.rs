use super::store_execution::{read_claim_tx, update_request_claim_tx};
use super::store_work::{insert_mandate_tx, read_assignment_tx, read_work_item_tx};
use super::{
    bump_work_revision, ensure_work_write_allowed, format_timestamp, read_meta_u64,
    read_project_with_conn, to_json, CoordinationError, CoordinationResult, WorkStore,
};
use crate::coordination::adoption::AdoptWorkCommand;
use crate::coordination::capabilities::stable_hash;
use crate::coordination::execution::{ClaimExecutionState, ClaimOccupancy, ReservationState};
use crate::coordination::model::ProjectEnrollment;
use crate::coordination::work::{
    validate_mandate, validate_work_item, Attention, MandateStatus, WaitingOn, WorkItem,
    WorkItemMode, WorkLifecycle,
};
use chrono::Utc;
use rusqlite::params;

impl WorkStore {
    pub fn adopt_work(&mut self, command: AdoptWorkCommand) -> CoordinationResult<WorkItem> {
        let input = &command.input;
        if self.proactivity_policy()?.policy_version != input.policy_version
            || command.mandate.policy_version != input.policy_version
        {
            return Err(CoordinationError::InvalidWorkEntity("plan_stale"));
        }
        if command.approved_by != "local_user"
            || command.owner_device_id != input.target.device_id
            || validate_mandate(&command.mandate).is_some()
            || command.mandate.project_scope != vec![input.project_id.clone()]
            || command.mandate.action_scope != input.action_scope
            || command.mandate.resource_scope != input.resource_scope
        {
            return Err(CoordinationError::InvalidWorkEntity("adoption_denied"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        if read_meta_u64(&tx, "task_scheduling_writer_epoch")? != input.expected_writer_epoch {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let mut item = read_work_item_tx(&tx, &input.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if item.revision != input.expected_revision {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        if item.owner_device_id != command.owner_device_id
            || item.mode != WorkItemMode::Observed
            || item.lifecycle != WorkLifecycle::Open
            || item.project_id.as_deref() != Some(input.project_id.as_str())
            || tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM device_work_reviews WHERE work_item_id=?1)",
                [&item.work_item_id],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(CoordinationError::InvalidWorkEntity("adoption_scope"));
        }
        let project = read_project_with_conn(&tx, &input.project_id)?
            .ok_or(CoordinationError::UnknownProject)?;
        if project.enrollment != ProjectEnrollment::Enrolled {
            return Err(CoordinationError::ProjectNotEnrolled);
        }
        let assignment = read_assignment_tx(&tx, &input.assignment_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if assignment.work_item_id != item.work_item_id
            || assignment.agent_instance != input.target
            || assignment.revision != input.expected_assignment_revision
        {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let claim = assignment
            .claim_id
            .as_ref()
            .map(|id| read_claim_tx(&tx, id))
            .transpose()?
            .flatten();
        if claim.as_ref().map(|claim| claim.revision) != input.expected_claim_revision {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        if claim.as_ref().is_some_and(|claim| {
            claim.agent_instance != input.target
                || claim.execution_device_id != command.owner_device_id
                || claim.current_assignment_id != assignment.assignment_id
        }) {
            return Err(CoordinationError::InvalidWorkEntity("adoption_target"));
        }
        let continuable = claim.as_ref().is_some_and(|claim| {
            claim.confirmed
                && claim.occupancy == ClaimOccupancy::Held
                && matches!(
                    claim.execution_state,
                    ClaimExecutionState::Reserved | ClaimExecutionState::Running
                )
        });
        // 无终止证据与 unknown 占用不能转换为可调度工作；原 Assignment / Claim 全部保留。
        item.mode = if continuable {
            WorkItemMode::Managed
        } else {
            WorkItemMode::Observed
        };
        item.waiting_on = if continuable {
            WaitingOn::Worker
        } else {
            WaitingOn::Evidence
        };
        item.attention = (!continuable).then_some(Attention::Review);
        item.coordinator_epoch = input.expected_writer_epoch;
        item.goal_summary = input.goal_summary.clone();
        item.goal_hash = stable_hash(&item.goal_summary);
        item.acceptance_criteria = input.acceptance_criteria.clone();
        if let Some(previous) = &item.mandate_id {
            tx.execute("UPDATE mandates SET status = 'withdrawn', revision = revision + 1 WHERE mandate_id = ?1", params![previous])?;
        }
        item.mandate_id = Some(command.mandate.mandate_id.clone());
        item.revision += 1;
        item.updated_at = Utc::now();
        if validate_work_item(&item).is_some() || command.mandate.status != MandateStatus::Active {
            return Err(CoordinationError::InvalidWorkEntity("adoption_invalid"));
        }
        insert_mandate_tx(&tx, &command.mandate)?;
        tx.execute("UPDATE work_items SET mode = ?1, waiting_on = ?2, attention = ?3, coordinator_epoch = ?4, goal_summary = ?5, goal_hash = ?6, acceptance_criteria_json = ?7, mandate_id = ?8, revision = ?9, updated_at = ?10 WHERE work_item_id = ?11", params![super::store_work::enum_text(&item.mode)?, super::store_work::enum_text(&item.waiting_on)?, item.attention.as_ref().map(super::store_work::enum_text).transpose()?, item.coordinator_epoch as i64, item.goal_summary, item.goal_hash, to_json(&item.acceptance_criteria)?, item.mandate_id, item.revision as i64, format_timestamp(item.updated_at), item.work_item_id])?;
        if continuable {
            let mut claim = claim.expect("checked claim");
            claim.execution_epoch += 1;
            claim.revision += 1;
            claim.coordinator_epoch = input.expected_writer_epoch;
            tx.execute("UPDATE execution_claims SET execution_epoch = ?1, revision = ?2, coordinator_epoch = ?3 WHERE claim_id = ?4", params![claim.execution_epoch as i64, claim.revision as i64, claim.coordinator_epoch as i64, claim.claim_id])?;
            update_request_claim_tx(&tx, &claim, ReservationState::Accepted)?;
        }
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::adoption::AdoptWorkInput;
    use crate::coordination::execution::{ExecutionClaim, ResourceScope};
    use crate::coordination::model::AgentInstanceKey;
    use crate::coordination::work::{
        AcceptanceCriterion, ActionScope, Assignment, AssignmentMode, AssignmentState, Mandate,
        MandateStrength,
    };

    fn fixture(state: ClaimExecutionState) -> (tempfile::TempDir, WorkStore, AdoptWorkCommand) {
        let directory = tempfile::tempdir().unwrap();
        let mut store = WorkStore::open(directory.path().join("work.sqlite3")).unwrap();
        store
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .unwrap();
        store.cutover_complete(1).unwrap();
        let project =
            crate::coordination::project::metadata_only_project("device-a", directory.path())
                .unwrap();
        let project = store.ensure_project(project, None).unwrap();
        store
            .conn
            .execute(
                "UPDATE projects SET enrollment = ?1 WHERE project_id = ?2",
                params![
                    to_json(&ProjectEnrollment::Enrolled).unwrap(),
                    project.project_id
                ],
            )
            .unwrap();
        let instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "p1".into(),
            agent_id: "claude-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        let now = Utc::now();
        let item = WorkItem {
            work_item_id: "wi_1".into(),
            owner_device_id: "device-a".into(),
            coordinator_epoch: 1,
            plan_id: None,
            plan_revision: None,
            mode: WorkItemMode::Observed,
            project_id: Some(project.project_id.clone()),
            parent_id: None,
            goal_summary: "observed work".into(),
            goal_hash: stable_hash(&"observed work"),
            acceptance_criteria: vec![],
            current_acceptance_id: None,
            mandate_id: None,
            inputs: vec![],
            declared_write_scope: vec![],
            required_resources: vec![],
            legacy_evidence: None,
            lifecycle: WorkLifecycle::Open,
            outcome: None,
            waiting_on: WaitingOn::Evidence,
            attention: Some(Attention::Review),
            revision: 1,
            created_at: now,
            updated_at: now,
        };
        store.insert_work_item(&item).unwrap();
        let assignment = Assignment {
            assignment_id: "as_1".into(),
            work_item_id: "wi_1".into(),
            agent_instance: instance.clone(),
            mode: AssignmentMode::Observed,
            attempt: 1,
            state: AssignmentState::Running,
            recovery_of: None,
            claim_id: Some("clm_1".into()),
            active_children: 0,
            latest_report: None,
            started_at: now,
            ended_at: None,
            end_reason: None,
            revision: 1,
        };
        store.insert_assignment(&assignment).unwrap();
        let claim = ExecutionClaim {
            claim_id: "clm_1".into(),
            reservation_id: None,
            current_assignment_id: "as_1".into(),
            coordinator_device_id: "device-a".into(),
            coordinator_epoch: 0,
            execution_device_id: "device-a".into(),
            execution_epoch: 1,
            agent_instance: instance.clone(),
            resource_scope: ResourceScope::new(vec![]).unwrap(),
            execution_state: state,
            occupancy: ClaimOccupancy::Held,
            confirmed: true,
            release_reason: None,
            release_evidence_id: None,
            created_at: now,
            released_at: None,
            revision: 1,
        };
        store.register_observed_execution(&claim).unwrap();
        let version = store.proactivity_policy().unwrap().policy_version;
        let input = AdoptWorkInput {
            work_item_id: "wi_1".into(),
            expected_revision: 1,
            expected_writer_epoch: 1,
            assignment_id: "as_1".into(),
            expected_assignment_revision: 1,
            expected_claim_revision: Some(1),
            target: instance,
            goal_summary: "finish observed task".into(),
            acceptance_criteria: vec![AcceptanceCriterion::new("test", "green tests").unwrap()],
            project_id: project.project_id.clone(),
            action_scope: vec![ActionScope::Dispatch],
            resource_scope: vec![],
            policy_version: version.clone(),
        };
        let mandate = Mandate {
            mandate_id: "mnd_1".into(),
            source_trigger_id: None,
            plan_id: None,
            plan_revision: None,
            approved_plan_hash: None,
            strength: MandateStrength::Explicit,
            project_scope: vec![project.project_id],
            action_scope: input.action_scope.clone(),
            resource_scope: vec![],
            policy_version: version,
            matched_rules: vec![],
            status: MandateStatus::Active,
            revision: 1,
            created_at: now,
        };
        assert_eq!(validate_mandate(&mandate), None);
        (
            directory,
            store,
            AdoptWorkCommand {
                owner_device_id: "device-a".into(),
                approved_by: "local_user".into(),
                input,
                mandate,
            },
        )
    }

    #[test]
    fn adopting_unknown_keeps_claim_and_writes_no_task() {
        let (_directory, mut store, command) = fixture(ClaimExecutionState::Unknown);
        let before = store.execution_claim("clm_1").unwrap().unwrap();
        let item = store.adopt_work(command).unwrap();
        assert_eq!(item.mode, WorkItemMode::Observed);
        assert_eq!(item.waiting_on, WaitingOn::Evidence);
        assert!(item.mandate_id.is_some());
        assert_eq!(store.execution_claim("clm_1").unwrap().unwrap(), before);
        assert!(store.list_execution_effects(None).unwrap().is_empty());
        assert_eq!(store.list_assignments("wi_1").unwrap().len(), 1);
    }

    #[test]
    fn adoption_rejects_stale_revision_or_scope_and_continues_same_known_claim() {
        let (_directory, mut store, command) = fixture(ClaimExecutionState::Running);
        let mut stale = command.clone();
        stale.input.expected_revision = 0;
        assert!(store.adopt_work(stale).is_err());
        let mut wrong = command.clone();
        wrong.input.project_id = "prj_other".into();
        assert!(store.adopt_work(wrong).is_err());
        let item = store.adopt_work(command).unwrap();
        assert_eq!(item.mode, WorkItemMode::Managed);
        let claim = store.execution_claim("clm_1").unwrap().unwrap();
        assert_eq!(claim.occupancy, ClaimOccupancy::Held);
        assert_eq!(claim.execution_epoch, 2);
        assert_eq!(claim.current_assignment_id, "as_1");
        assert!(store.list_execution_effects(None).unwrap().is_empty());
    }

    #[test]
    fn router_owner_is_atomic_idempotent_and_requires_explicit_scope() {
        use super::super::store_router::RouterAdmissionCommand;
        use crate::coordination::router::{RouterRoute, ThreadWorkContext};
        use crate::coordination::source::{
            Actor, ActorKind, ConsumeEventCommand, DecisionInput, DecisionKind, Disposition, Trust,
        };
        let (_directory, mut store, command) = fixture(ClaimExecutionState::Running);
        let item = store.adopt_work(command).unwrap();
        let context = ThreadWorkContext {
            work_item_id: item.work_item_id.clone(),
            expected_work_revision: item.revision,
            project_scope: vec![item.project_id.unwrap()],
            action_scope: vec![ActionScope::Dispatch],
        };
        let event = ConsumeEventCommand {
            source_id: "desktop-chat:th_1".into(),
            source_event_id: "message-1".into(),
            cursor_sequence: None,
            thread_ids: vec!["th_1".into()],
            actor: Actor {
                kind: ActorKind::User,
                id: None,
            },
            trust: Trust::AuthenticatedUser,
            payload_ref: "conversation:th_1/message-1".into(),
            observed_at: Utc::now(),
            disposition: Disposition::Accepted,
            decision: DecisionInput {
                kind: DecisionKind::Accept,
                reason_code: "chat_admission".into(),
                policy_version: "old".into(),
                work_refs: vec![],
            },
            outbox: vec![],
        };
        let request = RouterAdmissionCommand {
            event,
            owner_device_id: "device-a".into(),
            context: Some(context),
            payload_bytes: 20,
            owner_input: None,
        };
        let first = store.route_admission(request.clone()).unwrap();
        assert_eq!(first.route, RouterRoute::Owner("wi_1".into()));
        let revision = store.work_revision().unwrap();
        let duplicate = store.route_admission(request.clone()).unwrap();
        assert!(duplicate.event.duplicate);
        assert_eq!(duplicate.route, first.route);
        assert_eq!(store.work_revision().unwrap(), revision);
        let owners: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM subscriptions WHERE thread_id = 'th_1' AND mode = 'owner'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owners, 1);
        let mut missing_scope = request.clone();
        missing_scope.event.source_event_id = "message-2".into();
        missing_scope.context = None;
        assert!(matches!(
            store.route_admission(missing_scope).unwrap().route,
            RouterRoute::Handback(_)
        ));
        let mut bot = request.clone();
        bot.event.source_event_id = "message-3".into();
        bot.event.actor.kind = ActorKind::Bot;
        bot.event.trust = Trust::LocalObserved;
        assert!(matches!(
            store.route_admission(bot).unwrap().route,
            RouterRoute::Eval(_)
        ));
        store
            .stop_work("device-a", "wi_1", item.revision, Some(1), Utc::now())
            .unwrap();
        let mut stopped = request;
        stopped.event.source_event_id = "message-4".into();
        assert!(matches!(
            store.route_admission(stopped).unwrap().route,
            RouterRoute::Handback(_)
        ));
        assert_eq!(
            store.work_item("wi_1").unwrap().unwrap().lifecycle,
            WorkLifecycle::Ended
        );
    }
}
