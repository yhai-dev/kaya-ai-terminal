// 工作生命周期的多实体事务(阶段三 Task 1;spec §4 / §8)。
// 单个命令只推进一次 work_revision；任何校验失败都回滚整个命令。

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use rusqlite::{params, OptionalExtension};

use super::store_work::{
    enum_text, insert_acceptance_tx, insert_assignment_tx, insert_mandate_tx, insert_work_item_tx,
    read_acceptance_tx, read_artifact_tx, read_assignment_tx, read_evidence_tx, read_mandate_tx,
    read_work_item_tx,
};
use super::{
    bump_work_revision, ensure_work_write_allowed, format_timestamp, read_grant_with_conn,
    read_meta_u64, CoordinationError, CoordinationResult, WorkStore,
};
use crate::coordination::model::{clean_metadata, AgentInstanceKey, ProjectEnrollment};
use crate::coordination::work::{
    validate_acceptance, validate_artifact, validate_assignment, validate_mandate,
    validate_subscription, validate_work_item, AcceptanceRecord, AcceptanceStatus, ActionScope,
    Artifact, ArtifactKind, ArtifactValidity, Assignment, AssignmentMode, AssignmentState,
    Evidence, EvidenceKind, Mandate, MandateStatus, MandateStrength, Subscription,
    SubscriptionMode, WorkCounts, WorkItem, WorkItemMode, WorkLifecycle, WorkOutcome,
};

#[derive(Debug, Clone)]
pub struct BeginAssignmentCommand {
    pub owner_device_id: String,
    pub work_item_id: String,
    pub assignment_id: String,
    pub agent_instance: AgentInstanceKey,
    pub recovery_of: Option<String>,
    pub expected_work_revision: u64,
    pub expected_mandate_revision: u64,
    pub now: DateTime<Utc>,
}

impl WorkStore {
    pub fn work_counts(&self) -> CoordinationResult<WorkCounts> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(lifecycle = 'open'), 0), COALESCE(SUM(lifecycle = 'ended'), 0), \
             (SELECT COUNT(*) FROM execution_claims WHERE occupancy = 'held') FROM work_items",
            [],
            |row| Ok(WorkCounts { total: row.get::<_, i64>(0)? as u64, open: row.get::<_, i64>(1)? as u64, ended: row.get::<_, i64>(2)? as u64, held: row.get::<_, i64>(3)? as u64 }),
        )?)
    }

    pub fn register_work_artifact(
        &mut self,
        owner_device_id: &str,
        work_item_id: &str,
        artifact: &Artifact,
        expected_work_revision: u64,
    ) -> CoordinationResult<Artifact> {
        if let Some(code) = validate_artifact(artifact) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let item =
            read_work_item_tx(&tx, work_item_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        ensure_expected_revision(&item, expected_work_revision)?;
        ensure_home_epoch(&tx, &item, owner_device_id)?;
        if item.project_id.as_deref() != Some(artifact.project_id.as_str())
            || artifact.revision != 1
            || artifact.validity_revision != 1
            || artifact.validity != ArtifactValidity::Valid
        {
            return Err(CoordinationError::InvalidWorkEntity("artifact_work_scope"));
        }
        if let Some(source_id) = &artifact.source_assignment {
            let source =
                read_assignment_tx(&tx, source_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
            if source.work_item_id != work_item_id {
                return Err(CoordinationError::InvalidWorkEntity("artifact_work_scope"));
            }
        }
        tx.execute(
            "INSERT INTO artifacts(artifact_id, kind, project_id, logical_name, revision, \
             content_hash, source_assignment, validity, validity_revision, validity_reason, \
             created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                artifact.artifact_id,
                enum_text(&artifact.kind)?,
                artifact.project_id,
                artifact.logical_name,
                artifact.revision as i64,
                artifact.content_hash,
                artifact.source_assignment,
                enum_text(&artifact.validity)?,
                artifact.validity_revision as i64,
                artifact.validity_reason,
                format_timestamp(artifact.created_at)
            ],
        )?;
        tx.execute(
            "INSERT INTO work_artifact_refs(work_item_id,artifact_id) VALUES (?1,?2)",
            params![work_item_id, artifact.artifact_id],
        )?;
        tx.execute("UPDATE work_items SET revision = revision + 1, updated_at = ?1 WHERE work_item_id = ?2", params![format_timestamp(Utc::now()), work_item_id])?;
        super::store_scheduler_projection::advance_evidence_revision_tx(
            &tx,
            work_item_id,
            item.revision,
            item.revision
                .checked_add(1)
                .ok_or(CoordinationError::WorkRevisionConflict)?,
        )?;
        if let Some(hash) = &artifact.content_hash {
            let identity = crate::coordination::capabilities::stable_hash(&(
                &artifact.kind,
                &artifact.project_id,
                &artifact.logical_name,
                hash,
                &artifact.source_assignment,
            ));
            super::store_progress::record_progress_tx(&tx, work_item_id, "artifact", &identity)?;
        }
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(artifact.clone())
    }

    pub fn accept_work(
        &mut self,
        mandate: &Mandate,
        item: &WorkItem,
    ) -> CoordinationResult<(Mandate, WorkItem)> {
        if let Some(code) = validate_mandate(mandate) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        if let Some(code) = validate_work_item(item) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        if mandate.revision != 1
            || item.revision != 1
            || mandate.status != MandateStatus::Active
            || mandate.strength != MandateStrength::Explicit
            || mandate.plan_id.is_some()
            || mandate.plan_revision.is_some()
            || mandate.approved_plan_hash.is_some()
            || item.mode != WorkItemMode::Managed
            || item.lifecycle != WorkLifecycle::Open
            || item.outcome.is_some()
            || item.current_acceptance_id.is_some()
            || item.mandate_id.as_deref() != Some(mandate.mandate_id.as_str())
        {
            return Err(CoordinationError::InvalidWorkEntity("accept_shape"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        ensure_home_epoch(&tx, item, &item.owner_device_id)?;
        let project_id = item
            .project_id
            .as_deref()
            .ok_or(CoordinationError::InvalidWorkEntity("accept_project"))?;
        if mandate.project_scope.len() != 1 || mandate.project_scope[0] != project_id {
            return Err(CoordinationError::InvalidWorkEntity(
                "mandate_project_scope",
            ));
        }
        let project = super::read_project_with_conn(&tx, project_id)?
            .ok_or(CoordinationError::UnknownProject)?;
        if project.enrollment != ProjectEnrollment::Enrolled {
            return Err(CoordinationError::ProjectNotEnrolled);
        }
        insert_mandate_tx(&tx, mandate)?;
        insert_work_item_tx(&tx, item)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok((mandate.clone(), item.clone()))
    }

    pub fn begin_assignment(
        &mut self,
        command: &BeginAssignmentCommand,
    ) -> CoordinationResult<(Assignment, WorkItem)> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let result = begin_assignment_tx(&tx, command)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn stop_work(
        &mut self,
        owner_device_id: &str,
        work_item_id: &str,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
        now: DateTime<Utc>,
    ) -> CoordinationResult<(WorkItem, Option<Mandate>, Vec<Assignment>)> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let item =
            read_work_item_tx(&tx, work_item_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        ensure_expected_revision(&item, expected_work_revision)?;
        ensure_home_epoch(&tx, &item, owner_device_id)?;
        if item.lifecycle != WorkLifecycle::Open {
            return Err(CoordinationError::InvalidWorkEntity("work_item_ended"));
        }
        let mandate = match item.mandate_id.as_deref() {
            Some(mandate_id) => {
                let mandate = read_mandate_tx(&tx, mandate_id)?
                    .ok_or(CoordinationError::UnknownWorkEntity)?;
                if Some(mandate.revision) != expected_mandate_revision {
                    return Err(CoordinationError::WorkRevisionConflict);
                }
                let changed = tx.execute(
                    "UPDATE mandates SET status = 'withdrawn', revision = revision + 1 \
                     WHERE mandate_id = ?1 AND revision = ?2",
                    params![mandate.mandate_id, mandate.revision as i64],
                )?;
                if changed != 1 {
                    return Err(CoordinationError::WorkRevisionConflict);
                }
                Some(
                    read_mandate_tx(&tx, mandate_id)?
                        .ok_or(CoordinationError::UnknownWorkEntity)?,
                )
            }
            None if item.mode == WorkItemMode::Managed => {
                return Err(CoordinationError::InvalidWorkEntity("work_item_mandate"));
            }
            None => None,
        };
        let changed = tx.execute(
            "UPDATE work_items SET lifecycle = 'ended', outcome = 'stopped', \
             waiting_on = 'none', attention = NULL, revision = revision + 1, updated_at = ?1 \
             WHERE work_item_id = ?2 AND revision = ?3",
            params![format_timestamp(now), work_item_id, item.revision as i64],
        )?;
        if changed != 1 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let item =
            read_work_item_tx(&tx, work_item_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        super::store_dispatch::fence_stopped_work_tx(&tx, work_item_id)?;
        // 先 fence 原预留，再按零投递事实结束 pending；实际在飞或未知执行仍保留。
        tx.execute(
            "UPDATE assignments SET state = 'ended', ended_at = ?1, \
             end_reason = 'interrupted', revision = revision + 1 \
             WHERE work_item_id = ?2 AND state = 'pending' AND active_children = 0
             AND NOT EXISTS(SELECT 1 FROM execution_claims c WHERE c.current_assignment_id=assignments.assignment_id AND c.occupancy='held')
             AND NOT EXISTS(SELECT 1 FROM execution_reservations r WHERE r.assignment_id=assignments.assignment_id AND r.state IN ('prepared','accepted','unknown','release_requested'))
             AND NOT EXISTS(SELECT 1 FROM execution_outbox_effects e WHERE e.assignment_id=assignments.assignment_id AND e.state IN ('executing','ambiguous'))",
            params![format_timestamp(now), work_item_id],
        )?;
        let assignments = assignments_for_work(&tx, work_item_id)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok((item, mandate, assignments))
    }

    pub fn create_acceptance(
        &mut self,
        owner_device_id: &str,
        record: &AcceptanceRecord,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        self.commit_acceptance(
            owner_device_id,
            record,
            expected_work_revision,
            expected_mandate_revision,
            false,
        )
    }

    pub fn complete_work(
        &mut self,
        owner_device_id: &str,
        record: &AcceptanceRecord,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        self.commit_acceptance(
            owner_device_id,
            record,
            expected_work_revision,
            expected_mandate_revision,
            true,
        )
    }

    fn commit_acceptance(
        &mut self,
        owner_device_id: &str,
        record: &AcceptanceRecord,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
        complete: bool,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let item = read_work_item_tx(&tx, &record.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        ensure_expected_revision(&item, expected_work_revision)?;
        ensure_home_epoch(&tx, &item, owner_device_id)?;
        if item.outcome == Some(WorkOutcome::Stopped) {
            return Err(CoordinationError::InvalidWorkEntity("work_item_ended"));
        }
        if complete && item.lifecycle != WorkLifecycle::Open {
            return Err(CoordinationError::InvalidWorkEntity("work_item_ended"));
        }
        if let Some(mandate_id) = item.mandate_id.as_deref() {
            let mandate =
                read_mandate_tx(&tx, mandate_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
            if Some(mandate.revision) != expected_mandate_revision {
                return Err(CoordinationError::WorkRevisionConflict);
            }
            if item.mode == WorkItemMode::Managed && !mandate.status.is_active() {
                return Err(CoordinationError::InvalidWorkEntity("mandate_inactive"));
            }
        } else if item.mode == WorkItemMode::Managed {
            return Err(CoordinationError::InvalidWorkEntity("work_item_mandate"));
        }
        if complete {
            ensure_no_unresolved_execution(&tx, &item.work_item_id)?;
            if assignments_for_work(&tx, &item.work_item_id)?
                .iter()
                .any(|assignment| assignment.state != AssignmentState::Ended)
            {
                return Err(CoordinationError::InvalidWorkEntity(
                    "assignment_still_active",
                ));
            }
        }
        let mut candidate = record.clone();
        let last: Option<i64> = tx
            .prepare("SELECT MAX(generation) FROM acceptance_records WHERE work_item_id = ?1")?
            .query_row(params![item.work_item_id], |row| row.get(0))?;
        candidate.generation = last
            .unwrap_or(0)
            .checked_add(1)
            .and_then(|value| u64::try_from(value).ok())
            .ok_or(CoordinationError::InvalidWorkEntity(
                "acceptance_generation",
            ))?;
        candidate.plan_revision = item.plan_revision;
        candidate.criteria_hash = item.criteria_hash();
        candidate.status = AcceptanceStatus::Valid;
        candidate.withdrawn_at = None;
        candidate.withdrawal_reason = None;
        candidate.revision = 1;
        validate_acceptance_references(&tx, &item, &candidate)?;
        if let Some(code) = validate_acceptance(&candidate) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let candidate = insert_acceptance_tx(&tx, &candidate)?;
        if complete {
            let changed = tx.execute(
                "UPDATE work_items SET current_acceptance_id = ?1, lifecycle = 'ended', \
                 outcome = 'completed', waiting_on = 'none', attention = NULL, \
                 revision = revision + 1, updated_at = ?2 \
                 WHERE work_item_id = ?3 AND revision = ?4",
                params![
                    candidate.acceptance_id,
                    format_timestamp(candidate.created_at),
                    item.work_item_id,
                    item.revision as i64
                ],
            )?;
            if changed != 1 {
                return Err(CoordinationError::WorkRevisionConflict);
            }
        }
        let item = read_work_item_tx(&tx, &item.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok((candidate, item))
    }

    pub fn withdraw_current_acceptance(
        &mut self,
        owner_device_id: &str,
        acceptance_id: &str,
        reason: &str,
        expected_acceptance_revision: u64,
        expected_work_revision: Option<u64>,
        now: DateTime<Utc>,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        if clean_metadata(reason, 512).as_deref() != Some(reason) {
            return Err(CoordinationError::InvalidWorkEntity("acceptance_reason"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let record =
            read_acceptance_tx(&tx, acceptance_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if record.revision != expected_acceptance_revision
            || record.status != AcceptanceStatus::Valid
        {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let item = read_work_item_tx(&tx, &record.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        ensure_home_epoch(&tx, &item, owner_device_id)?;
        let is_current = item.current_acceptance_id.as_deref() == Some(acceptance_id);
        if is_current && expected_work_revision != Some(item.revision) {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let changed = tx.execute(
            "UPDATE acceptance_records SET status = 'withdrawn', withdrawn_at = ?1, \
             withdrawal_reason = ?2, revision = revision + 1 \
             WHERE acceptance_id = ?3 AND revision = ?4 AND status = 'valid'",
            params![
                format_timestamp(now),
                reason,
                acceptance_id,
                expected_acceptance_revision as i64
            ],
        )?;
        if changed != 1 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        if is_current {
            let changed = tx.execute(
                "UPDATE work_items SET current_acceptance_id = NULL, lifecycle = 'open', \
                 outcome = NULL, waiting_on = 'evidence', attention = 'review', \
                 revision = revision + 1, updated_at = ?1 \
                 WHERE work_item_id = ?2 AND revision = ?3",
                params![
                    format_timestamp(now),
                    item.work_item_id,
                    item.revision as i64
                ],
            )?;
            if changed != 1 {
                return Err(CoordinationError::WorkRevisionConflict);
            }
        }
        let record =
            read_acceptance_tx(&tx, acceptance_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        let item = read_work_item_tx(&tx, &item.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        super::store_plan::invalidate_dependants(&tx)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok((record, item))
    }

    pub fn subscribe_work(
        &mut self,
        owner_device_id: &str,
        subscription: &Subscription,
        expected_work_revision: u64,
    ) -> CoordinationResult<bool> {
        if let Some(code) = validate_subscription(subscription) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let item = read_work_item_tx(&tx, &subscription.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        ensure_expected_revision(&item, expected_work_revision)?;
        ensure_home_epoch(&tx, &item, owner_device_id)?;
        if item.lifecycle != WorkLifecycle::Open {
            return Err(CoordinationError::InvalidWorkEntity("work_item_ended"));
        }
        if subscription.mode == SubscriptionMode::Owner {
            let existing: Option<String> = tx
                .prepare(
                    "SELECT work_item_id FROM subscriptions WHERE thread_id = ?1 AND mode = 'owner'",
                )?
                .query_row(params![subscription.thread_id], |row| row.get(0))
                .optional()?;
            if existing.is_some_and(|owner| owner != subscription.work_item_id) {
                return Err(CoordinationError::InvalidWorkEntity(
                    "subscription_owner_conflict",
                ));
            }
        }
        let changed = tx.execute(
            "INSERT INTO subscriptions(work_item_id, thread_id, mode, created_at) \
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT(work_item_id, thread_id) DO NOTHING",
            params![
                subscription.work_item_id,
                subscription.thread_id,
                enum_text(&subscription.mode)?,
                format_timestamp(subscription.created_at),
            ],
        )?;
        if changed > 0 {
            bump_work_revision(&tx)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn set_artifact_validity(
        &mut self,
        artifact_id: &str,
        validity: ArtifactValidity,
        reason: Option<&str>,
        expected_validity_revision: u64,
    ) -> CoordinationResult<Artifact> {
        if validity == ArtifactValidity::Invalidated
            && reason.is_none_or(|reason| clean_metadata(reason, 512).as_deref() != Some(reason))
        {
            return Err(CoordinationError::InvalidWorkEntity(
                "artifact_validity_reason",
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let changed = tx.execute(
            "UPDATE artifacts SET validity = ?1, validity_reason = ?2, \
             validity_revision = validity_revision + 1 \
             WHERE artifact_id = ?3 AND validity_revision = ?4",
            params![
                enum_text(&validity)?,
                reason,
                artifact_id,
                expected_validity_revision as i64
            ],
        )?;
        if changed != 1 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let artifact =
            read_artifact_tx(&tx, artifact_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if let Some(code) = validate_artifact(&artifact) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        super::store_plan::invalidate_dependants(&tx)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(artifact)
    }
}

pub(super) fn begin_assignment_tx(
    tx: &rusqlite::Transaction<'_>,
    command: &BeginAssignmentCommand,
) -> CoordinationResult<(Assignment, WorkItem)> {
    let item = read_work_item_tx(tx, &command.work_item_id)?
        .ok_or(CoordinationError::UnknownWorkEntity)?;
    ensure_expected_revision(&item, command.expected_work_revision)?;
    ensure_home_epoch(tx, &item, &command.owner_device_id)?;
    let mandate_id = item
        .mandate_id
        .as_deref()
        .ok_or(CoordinationError::InvalidWorkEntity("work_item_mandate"))?;
    let mandate = read_mandate_tx(tx, mandate_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
    if mandate.revision != command.expected_mandate_revision {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    validate_dispatch(tx, &item, &mandate, &command.agent_instance)?;

    let assignments = assignments_for_work(tx, &item.work_item_id)?;
    if assignments
        .iter()
        .any(|assignment| assignment.state != AssignmentState::Ended)
    {
        return Err(CoordinationError::InvalidWorkEntity(
            "assignment_still_active",
        ));
    }
    ensure_no_unresolved_execution(tx, &item.work_item_id)?;
    let previous_attempt = assignments
        .iter()
        .map(|assignment| assignment.attempt)
        .max();
    if let Some(recovery_of) = command.recovery_of.as_deref() {
        let previous =
            read_assignment_tx(tx, recovery_of)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if previous.work_item_id != item.work_item_id || Some(previous.attempt) != previous_attempt
        {
            return Err(CoordinationError::InvalidWorkEntity(
                "assignment_recovery_parent",
            ));
        }
    }
    let attempt = previous_attempt
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(CoordinationError::InvalidWorkEntity("assignment_attempt"))?;
    let assignment = Assignment {
        assignment_id: command.assignment_id.clone(),
        work_item_id: item.work_item_id.clone(),
        agent_instance: command.agent_instance.clone(),
        mode: AssignmentMode::Dispatched,
        attempt,
        state: AssignmentState::Pending,
        recovery_of: command.recovery_of.clone(),
        claim_id: None,
        active_children: 0,
        latest_report: None,
        started_at: command.now,
        ended_at: None,
        end_reason: None,
        revision: 1,
    };
    if let Some(code) = validate_assignment(&assignment) {
        return Err(CoordinationError::InvalidWorkEntity(code));
    }
    insert_assignment_tx(tx, &assignment)?;
    let changed = tx.execute(
        "UPDATE work_items SET lifecycle = 'open', outcome = NULL, waiting_on = 'delivery', \
         attention = NULL, revision = revision + 1, updated_at = ?1 \
         WHERE work_item_id = ?2 AND revision = ?3",
        params![
            format_timestamp(command.now),
            item.work_item_id,
            item.revision as i64
        ],
    )?;
    if changed != 1 {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    let item =
        read_work_item_tx(tx, &item.work_item_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
    Ok((assignment, item))
}

fn ensure_expected_revision(item: &WorkItem, expected: u64) -> CoordinationResult<()> {
    if item.revision != expected {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    Ok(())
}

pub(super) fn ensure_home_epoch(
    conn: &rusqlite::Connection,
    item: &WorkItem,
    owner_device_id: &str,
) -> CoordinationResult<()> {
    if item.owner_device_id != owner_device_id
        || item.coordinator_epoch != read_meta_u64(conn, "task_scheduling_writer_epoch")?
    {
        return Err(CoordinationError::WorkWriteDenied);
    }
    Ok(())
}

pub(super) fn validate_dispatch(
    conn: &rusqlite::Connection,
    item: &WorkItem,
    mandate: &Mandate,
    target: &AgentInstanceKey,
) -> CoordinationResult<()> {
    if item.mode != WorkItemMode::Managed
        || item.outcome == Some(WorkOutcome::Stopped)
        || !mandate.status.is_active()
        || item.mandate_id.as_deref() != Some(mandate.mandate_id.as_str())
    {
        return Err(CoordinationError::InvalidWorkEntity("dispatch_work_state"));
    }
    let project_id = item
        .project_id
        .as_deref()
        .ok_or(CoordinationError::InvalidWorkEntity("dispatch_project"))?;
    if !mandate
        .project_scope
        .iter()
        .any(|scope| scope == project_id)
        || !mandate.action_scope.contains(&ActionScope::Dispatch)
        || (!item.declared_write_scope.is_empty()
            && !mandate.action_scope.contains(&ActionScope::Edit)
            && !mandate.action_scope.contains(&ActionScope::Configure))
        || item.required_resources.iter().any(|resource| {
            !mandate
                .resource_scope
                .iter()
                .any(|allowed| allowed == resource)
        })
    {
        return Err(CoordinationError::InvalidWorkEntity("mandate_scope"));
    }
    let project = super::read_project_with_conn(conn, project_id)?
        .ok_or(CoordinationError::UnknownProject)?;
    if project.enrollment != ProjectEnrollment::Enrolled
        || project.device_id != item.owner_device_id
        || project.device_id != target.device_id
        || read_grant_with_conn(conn, project_id, &target.agent_id)?.is_none()
    {
        return Err(CoordinationError::ProjectNotEnrolled);
    }
    Ok(())
}

fn assignments_for_work(
    conn: &rusqlite::Connection,
    work_item_id: &str,
) -> CoordinationResult<Vec<Assignment>> {
    let mut statement = conn.prepare(
        "SELECT assignment_id FROM assignments WHERE work_item_id = ?1 ORDER BY attempt ASC",
    )?;
    let ids = statement
        .query_map(params![work_item_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ids.into_iter()
        .map(|assignment_id| {
            read_assignment_tx(conn, &assignment_id)?.ok_or(CoordinationError::UnknownWorkEntity)
        })
        .collect()
}

fn ensure_no_unresolved_execution(
    conn: &rusqlite::Connection,
    work_item_id: &str,
) -> CoordinationResult<()> {
    let held: Option<String> = conn
        .prepare(
            "SELECT c.claim_id FROM execution_claims c \
             JOIN assignments a ON a.assignment_id = c.current_assignment_id \
             WHERE a.work_item_id = ?1 AND c.occupancy = 'held' LIMIT 1",
        )?
        .query_row(params![work_item_id], |row| row.get(0))
        .optional()?;
    if held.is_some() {
        return Err(CoordinationError::InvalidWorkEntity("execution_still_held"));
    }
    let reservation: Option<String> = conn
        .prepare(
            "SELECT r.reservation_id FROM execution_reservations r \
             JOIN assignments a ON a.assignment_id = r.assignment_id \
             WHERE a.work_item_id = ?1 \
             AND r.state IN ('prepared', 'accepted', 'release_requested', 'unknown') LIMIT 1",
        )?
        .query_row(params![work_item_id], |row| row.get(0))
        .optional()?;
    if reservation.is_some() {
        return Err(CoordinationError::InvalidWorkEntity(
            "reservation_unresolved",
        ));
    }
    Ok(())
}

pub(super) fn validate_acceptance_references(
    conn: &rusqlite::Connection,
    item: &WorkItem,
    record: &AcceptanceRecord,
) -> CoordinationResult<()> {
    if record.artifacts.is_empty() && record.evidence_refs.is_empty() {
        return Err(CoordinationError::InvalidWorkEntity("acceptance_evidence"));
    }
    let artifact_ids = record
        .artifacts
        .iter()
        .map(|artifact| artifact.artifact_id.as_str())
        .collect::<HashSet<_>>();
    let evidence_ids = record
        .evidence_refs
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    if artifact_ids.len() != record.artifacts.len()
        || evidence_ids.len() != record.evidence_refs.len()
    {
        return Err(CoordinationError::InvalidWorkEntity("acceptance_refs"));
    }
    let mut independent_artifact = false;
    for reference in &record.artifacts {
        let artifact = read_artifact_tx(conn, &reference.artifact_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if artifact.validity != ArtifactValidity::Valid
            || Some(artifact.project_id.as_str()) != item.project_id.as_deref()
            || artifact.kind != reference.kind
            || artifact.logical_name != reference.logical_name
            || artifact.revision != reference.revision
            || artifact.content_hash != reference.content_hash
        {
            return Err(CoordinationError::InvalidWorkEntity("acceptance_artifact"));
        }
        if let Some(source_assignment) = artifact.source_assignment.as_deref() {
            let assignment = read_assignment_tx(conn, source_assignment)?
                .ok_or(CoordinationError::UnknownWorkEntity)?;
            if assignment.work_item_id != item.work_item_id {
                return Err(CoordinationError::InvalidWorkEntity("acceptance_artifact"));
            }
        }
        independent_artifact |= artifact.kind != ArtifactKind::NativeReport;
    }
    let mut independent_evidence = false;
    for evidence_id in &record.evidence_refs {
        let evidence: Evidence =
            read_evidence_tx(conn, evidence_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if !evidence.valid
            || evidence
                .acceptance_id
                .as_deref()
                .is_some_and(|acceptance| acceptance != record.acceptance_id)
        {
            return Err(CoordinationError::InvalidWorkEntity(
                "acceptance_evidence_ref",
            ));
        }
        if evidence.kind == EvidenceKind::ManualConfirmation {
            // 人工证据来自专用登记入口；工作身份与当时实例不能被其它工作借用。
            let work_scoped = evidence.source == format!("local_user:{}", item.work_item_id);
            let acceptance_scoped = evidence.source == "local_user_verified"
                && evidence.acceptance_id.as_deref() == Some(record.acceptance_id.as_str());
            let assignments = assignments_for_work(conn, &item.work_item_id)?;
            let instance_matches = match evidence.agent_instance.as_ref() {
                Some(instance) => assignments.iter().any(|a| &a.agent_instance == instance),
                None => assignments.is_empty(),
            };
            if (!work_scoped && !acceptance_scoped) || !instance_matches {
                return Err(CoordinationError::InvalidWorkEntity(
                    "acceptance_evidence_ref",
                ));
            }
        }
        if let Some(assignment_id) = evidence.source.strip_prefix("assignment:") {
            let assignment = read_assignment_tx(conn, assignment_id)?.ok_or(
                CoordinationError::InvalidWorkEntity("acceptance_evidence_ref"),
            )?;
            if assignment.work_item_id != item.work_item_id
                || evidence.agent_instance.as_ref() != Some(&assignment.agent_instance)
            {
                return Err(CoordinationError::InvalidWorkEntity(
                    "acceptance_evidence_ref",
                ));
            }
        }
        independent_evidence |= evidence.kind != EvidenceKind::NativeReport;
    }
    if !independent_artifact && !independent_evidence {
        return Err(CoordinationError::InvalidWorkEntity(
            "acceptance_self_report_only",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::capabilities::{stable_hash, ProjectAccessGrant};
    use crate::coordination::model::{Project, ProjectKind};
    use crate::coordination::work::{
        AcceptanceCriterion, ArtifactRef, AssignmentEndReason, Attention, WaitingOn,
    };
    use tempfile::tempdir;

    fn store() -> (tempfile::TempDir, WorkStore) {
        let directory = tempdir().expect("tempdir");
        let mut store = WorkStore::open(directory.path().join("work.sqlite3")).expect("store");
        store
            .conn
            .execute_batch(
                "UPDATE meta SET value = 'coordination' WHERE key = 'scheduling_authority';
                 UPDATE meta SET value = '1' WHERE key = 'task_scheduling_writer_epoch';",
            )
            .expect("authority");
        let project = Project {
            project_id: "prj_1".into(),
            device_id: "device-a".into(),
            canonical_root: "/canonical/prj_1".into(),
            kind: ProjectKind::Directory,
            parent_id: None,
            aliases: vec!["prj_1".into()],
            enrollment: ProjectEnrollment::MetadataOnly,
            revision: 1,
        };
        store.ensure_project(project, None).expect("project");
        for agent in ["claude-code", "kimi-code"] {
            let revision = store
                .project("prj_1")
                .expect("read")
                .expect("project")
                .revision;
            store
                .set_project_access(
                    revision,
                    None,
                    ProjectAccessGrant {
                        project_id: "prj_1".into(),
                        agent_id: agent.into(),
                        include_user_config: false,
                        user_roots: vec![],
                        extra_roots: vec![],
                        granted_at: Utc::now(),
                        revision: 0,
                    },
                )
                .expect("grant");
        }
        (directory, store)
    }

    fn mandate(id: &str) -> Mandate {
        Mandate {
            mandate_id: id.into(),
            source_trigger_id: None,
            plan_id: None,
            plan_revision: None,
            approved_plan_hash: None,
            strength: MandateStrength::Explicit,
            project_scope: vec!["prj_1".into()],
            action_scope: vec![ActionScope::Dispatch, ActionScope::Edit],
            resource_scope: vec!["repo/a".into()],
            policy_version: "policy-1".into(),
            matched_rules: vec![],
            status: MandateStatus::Active,
            revision: 1,
            created_at: Utc::now(),
        }
    }

    fn item(id: &str, mandate_id: &str) -> WorkItem {
        let goal_summary = "更新 API 契约".to_owned();
        WorkItem {
            work_item_id: id.into(),
            owner_device_id: "device-a".into(),
            coordinator_epoch: 1,
            plan_id: None,
            plan_revision: None,
            mode: WorkItemMode::Managed,
            project_id: Some("prj_1".into()),
            parent_id: None,
            goal_hash: stable_hash(&goal_summary),
            goal_summary,
            acceptance_criteria: vec![
                AcceptanceCriterion::new("test", "cargo test passes").expect("criterion")
            ],
            current_acceptance_id: None,
            mandate_id: Some(mandate_id.into()),
            inputs: vec![],
            declared_write_scope: vec!["repo/a".into()],
            required_resources: vec!["repo/a".into()],
            legacy_evidence: None,
            lifecycle: WorkLifecycle::Open,
            outcome: None,
            waiting_on: WaitingOn::None,
            attention: None,
            revision: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn accept(store: &mut WorkStore, id: &str) -> (Mandate, WorkItem) {
        let mandate_id = format!("mnd_{id}");
        store
            .accept_work(&mandate(&mandate_id), &item(id, &mandate_id))
            .expect("accept")
    }

    fn target(agent_id: &str) -> AgentInstanceKey {
        AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: agent_id.into(),
            generation: "1:1".into(),
            native_session_id: None,
        }
    }

    fn begin(store: &mut WorkStore, work_item_id: &str, id: &str, revision: u64) -> Assignment {
        store
            .begin_assignment(&BeginAssignmentCommand {
                owner_device_id: "device-a".into(),
                work_item_id: work_item_id.into(),
                assignment_id: id.into(),
                agent_instance: target("claude-code"),
                recovery_of: None,
                expected_work_revision: revision,
                expected_mandate_revision: 1,
                now: Utc::now(),
            })
            .expect("assignment")
            .0
    }

    fn end_assignment(store: &mut WorkStore, assignment: &Assignment) {
        let mut ended = assignment.clone();
        ended.state = AssignmentState::Ended;
        ended.ended_at = Some(Utc::now());
        ended.end_reason = Some(AssignmentEndReason::Failed);
        store
            .update_assignment(&ended, assignment.revision)
            .expect("end assignment");
    }

    fn evidence(id: &str, kind: EvidenceKind) -> Evidence {
        Evidence {
            evidence_id: id.into(),
            kind,
            source: "test:local".into(),
            agent_instance: Some(target("claude-code")),
            observed_at: Utc::now(),
            acceptance_id: None,
            summary: "verified result".into(),
            content_hash: Some("b".repeat(64)),
            valid: true,
        }
    }

    fn artifact(id: &str) -> Artifact {
        Artifact {
            artifact_id: id.into(),
            kind: ArtifactKind::Commit,
            project_id: "prj_1".into(),
            logical_name: Some("commit".into()),
            revision: 1,
            content_hash: Some("c".repeat(64)),
            source_assignment: None,
            validity: ArtifactValidity::Valid,
            validity_revision: 1,
            validity_reason: None,
            created_at: Utc::now(),
        }
    }

    fn artifact_ref(artifact: &Artifact) -> ArtifactRef {
        ArtifactRef {
            artifact_id: artifact.artifact_id.clone(),
            kind: artifact.kind,
            logical_name: artifact.logical_name.clone(),
            revision: artifact.revision,
            content_hash: artifact.content_hash.clone(),
        }
    }

    fn acceptance(id: &str, work_item_id: &str) -> AcceptanceRecord {
        AcceptanceRecord {
            acceptance_id: id.into(),
            work_item_id: work_item_id.into(),
            generation: 99,
            plan_revision: Some(88),
            criteria_hash: "f".repeat(64),
            artifacts: vec![],
            evidence_refs: vec!["ev_1".into()],
            status: AcceptanceStatus::Valid,
            created_at: Utc::now(),
            withdrawn_at: None,
            withdrawal_reason: None,
            revision: 0,
        }
    }

    #[test]
    fn accept_is_atomic_and_allocates_one_work_revision() {
        let (_directory, mut store) = store();
        let (accepted_mandate, item) = accept(&mut store, "wi_1");
        assert_eq!(accepted_mandate.revision, 1);
        assert_eq!(item.revision, 1);
        assert_eq!(store.work_revision().expect("revision"), 1);

        let mut duplicate = item.clone();
        duplicate.mandate_id = Some("mnd_2".into());
        store
            .accept_work(&mandate("mnd_2"), &duplicate)
            .expect_err("duplicate work id");
        assert!(store.mandate("mnd_2").expect("read").is_none());
        assert_eq!(store.work_revision().expect("revision"), 1);
    }

    #[test]
    fn artifact_registration_checks_work_revision_owner_and_authority_atomically() {
        let (_directory, mut store) = store();
        let (_, item) = accept(&mut store, "wi_1");
        let artifact = artifact("art_1");
        assert!(store
            .register_work_artifact("device-a", &item.work_item_id, &artifact, 99)
            .is_err());
        assert!(store
            .register_work_artifact("device-b", &item.work_item_id, &artifact, 1)
            .is_err());
        assert!(store
            .artifact(&artifact.artifact_id)
            .expect("read")
            .is_none());
        let registered = store
            .register_work_artifact("device-a", &item.work_item_id, &artifact, 1)
            .expect("register");
        assert_eq!(registered.content_hash, artifact.content_hash);
        assert_eq!(store.work_revision().expect("revision"), 2);
        let mut other_project = artifact.clone();
        other_project.artifact_id = "art_other".into();
        other_project.project_id = "prj_other".into();
        assert!(store
            .register_work_artifact("device-a", &item.work_item_id, &other_project, 2)
            .is_err());
        store
            .conn
            .execute(
                "UPDATE meta SET value = 'migrating' WHERE key = 'scheduling_authority'",
                [],
            )
            .expect("authority");
        assert!(store
            .register_work_artifact("device-a", &item.work_item_id, &other_project, 2)
            .is_err());
        assert!(store.artifact("art_other").expect("read").is_none());
    }

    #[test]
    fn work_counts_include_all_lifecycle_rows() {
        let (_directory, mut store) = store();
        accept(&mut store, "wi_1");
        accept(&mut store, "wi_2");
        store
            .stop_work("device-a", "wi_2", 1, Some(1), Utc::now())
            .expect("stop");
        let counts = store.work_counts().expect("counts");
        assert_eq!(counts.total, 2);
        assert_eq!(counts.open, 1);
        assert_eq!(counts.ended, 1);
        assert_eq!(counts.held, 0);
    }

    #[test]
    fn manual_evidence_is_local_scoped_and_revision_guarded() {
        let (_directory, mut store) = store();
        let (_, item) = accept(&mut store, "wi_1");
        assert!(store
            .register_manual_evidence("device-b", "wi_1", 1, "verified report")
            .is_err());
        assert!(store
            .register_manual_evidence("device-a", "wi_1", 99, "verified report")
            .is_err());
        assert_eq!(store.work_revision().unwrap(), 1);
        let evidence = store
            .register_manual_evidence("device-a", &item.work_item_id, 1, "verified report")
            .unwrap();
        assert_eq!(evidence.kind, EvidenceKind::ManualConfirmation);
        assert_eq!(evidence.source, "local_user:wi_1");
        assert_eq!(store.work_item("wi_1").unwrap().unwrap().revision, 2);
        assert_eq!(store.work_revision().unwrap(), 2);
        assert!(store.list_execution_effects(None).unwrap().is_empty());
    }

    #[test]
    fn two_store_writers_wait_before_reading_instead_of_failing_snapshot_upgrade() {
        let (directory, mut first) = store();
        accept(&mut first, "wi_1");
        let mut second = WorkStore::open(directory.path().join("work.sqlite3")).unwrap();
        let tx = first
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx
                .send(second.begin_assignment(&BeginAssignmentCommand {
                    owner_device_id: "device-a".into(),
                    work_item_id: "wi_1".into(),
                    assignment_id: "as_concurrent".into(),
                    agent_instance: target("claude-code"),
                    recovery_of: None,
                    expected_work_revision: 1,
                    expected_mandate_revision: 1,
                    now: Utc::now(),
                }))
                .unwrap();
        });
        started_rx.recv().unwrap();
        let early = result_rx.recv_timeout(std::time::Duration::from_millis(100));
        tx.commit().unwrap();
        thread.join().unwrap();
        assert!(
            matches!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
            "second writer must wait before its reads: {early:?}"
        );
        let (assignment, _) = result_rx.recv().unwrap().unwrap();
        assert_eq!(assignment.assignment_id, "as_concurrent");
    }

    #[test]
    fn invalid_active_children_is_storage_corruption_and_never_known_empty() {
        for invalid_children in [-1_i64, i64::from(u32::MAX) + 1] {
            let (_directory, mut store) = store();
            let (_, item) = accept(&mut store, "wi_1");
            let assignment = begin(&mut store, &item.work_item_id, "as_1", 1);
            store
                .conn
                .execute(
                    "UPDATE assignments SET active_children=?1 WHERE assignment_id=?2",
                    params![invalid_children, assignment.assignment_id],
                )
                .unwrap();
            let error = store.assignment(&assignment.assignment_id).unwrap_err();
            assert_eq!(error.code(), "storage_corrupt");
        }
    }

    #[test]
    fn stop_does_not_end_a_running_assignment_without_termination_evidence() {
        let (_directory, mut store) = store();
        let (_, item) = accept(&mut store, "wi_1");
        let assignment = begin(&mut store, &item.work_item_id, "as_running", 1);
        store
            .conn
            .execute(
                "UPDATE assignments SET state='running' WHERE assignment_id=?1",
                params![assignment.assignment_id],
            )
            .unwrap();
        let (_, _, assignments) = store
            .stop_work("device-a", "wi_1", 2, Some(1), Utc::now())
            .unwrap();
        assert_eq!(assignments[0].state, AssignmentState::Running);
        assert!(assignments[0].ended_at.is_none());
        assert!(assignments[0].end_reason.is_none());
    }

    #[test]
    fn acceptance_rejects_another_work_manual_evidence() {
        let (_directory, mut store) = store();
        accept(&mut store, "wi_1");
        accept(&mut store, "wi_2");
        let evidence = store
            .register_manual_evidence("device-a", "wi_1", 1, "verified work one")
            .unwrap();
        let mut record = acceptance("acc_wrong_work", "wi_2");
        record.evidence_refs = vec![evidence.evidence_id];
        assert!(store
            .create_acceptance("device-a", &record, 1, Some(1))
            .is_err());
    }

    #[test]
    fn stop_withdraws_mandate_and_ends_attempt_without_reopening() {
        let (_directory, mut store) = store();
        let (_mandate, item) = accept(&mut store, "wi_1");
        let assignment = begin(&mut store, &item.work_item_id, "as_1", 1);
        store
            .stop_work("device-a", "wi_1", 1, Some(1), Utc::now())
            .expect_err("stale stop");
        let (stopped, mandate, assignments) = store
            .stop_work("device-a", "wi_1", 2, Some(1), Utc::now())
            .expect("stop");
        assert_eq!(stopped.lifecycle, WorkLifecycle::Ended);
        assert_eq!(stopped.outcome, Some(WorkOutcome::Stopped));
        assert_eq!(mandate.expect("mandate").status, MandateStatus::Withdrawn);
        assert_eq!(assignments[0].state, AssignmentState::Ended);
        assert_eq!(assignments[0].revision, assignment.revision + 1);
        assert_eq!(
            assignments[0].end_reason,
            Some(AssignmentEndReason::Interrupted)
        );
        let error = store
            .subscribe_work(
                "device-a",
                &Subscription {
                    work_item_id: "wi_1".into(),
                    thread_id: "thread-1".into(),
                    mode: SubscriptionMode::Owner,
                    created_at: Utc::now(),
                },
                stopped.revision,
            )
            .expect_err("stopped subscription");
        assert_eq!(error.code(), "invalid_work_entity");
        store
            .begin_assignment(&BeginAssignmentCommand {
                owner_device_id: "device-a".into(),
                work_item_id: "wi_1".into(),
                assignment_id: "as_2".into(),
                agent_instance: target("claude-code"),
                recovery_of: Some("as_1".into()),
                expected_work_revision: stopped.revision,
                expected_mandate_revision: 2,
                now: Utc::now(),
            })
            .expect_err("stopped work cannot retry");
    }

    #[test]
    fn retry_and_reassign_create_new_attempts_without_changing_work_identity() {
        let (_directory, mut store) = store();
        let (_mandate, _item) = accept(&mut store, "wi_1");
        let first = begin(&mut store, "wi_1", "as_1", 1);
        end_assignment(&mut store, &first);
        let (second, item) = store
            .begin_assignment(&BeginAssignmentCommand {
                owner_device_id: "device-a".into(),
                work_item_id: "wi_1".into(),
                assignment_id: "as_2".into(),
                agent_instance: first.agent_instance.clone(),
                recovery_of: Some(first.assignment_id.clone()),
                expected_work_revision: 2,
                expected_mandate_revision: 1,
                now: Utc::now(),
            })
            .expect("retry");
        assert_eq!(second.attempt, 2);
        assert_eq!(second.recovery_of.as_deref(), Some("as_1"));
        assert_eq!(item.work_item_id, "wi_1");
        end_assignment(&mut store, &second);
        let (third, _) = store
            .begin_assignment(&BeginAssignmentCommand {
                owner_device_id: "device-a".into(),
                work_item_id: "wi_1".into(),
                assignment_id: "as_3".into(),
                agent_instance: target("kimi-code"),
                recovery_of: Some(second.assignment_id.clone()),
                expected_work_revision: 3,
                expected_mandate_revision: 1,
                now: Utc::now(),
            })
            .expect("reassign");
        assert_eq!(third.attempt, 3);
        assert_eq!(third.agent_instance.agent_id, "kimi-code");
        end_assignment(&mut store, &third);
        store
            .begin_assignment(&BeginAssignmentCommand {
                owner_device_id: "device-a".into(),
                work_item_id: "wi_1".into(),
                assignment_id: "as_4".into(),
                agent_instance: target("claude-code"),
                recovery_of: Some("as_1".into()),
                expected_work_revision: 4,
                expected_mandate_revision: 1,
                now: Utc::now(),
            })
            .expect_err("recovery parent must be latest");
        assert_eq!(store.list_assignments("wi_1").expect("history").len(), 3);
    }

    #[test]
    fn acceptance_created_at_is_canonical_at_the_transaction_boundary() {
        // review #168(2026-11-13):公开 insert_acceptance 已对齐微秒,但事务入口
        // insert_acceptance_tx 未单源化 —— create_acceptance / complete_work 返回
        // 或后续持有的记录可带亚微秒,与 SQLite 读回逐字不等(Windows 时钟)。
        let (_directory, mut store) = store();
        accept(&mut store, "wi_1");
        store
            .insert_evidence(&evidence("ev_1", EvidenceKind::TestReport))
            .expect("evidence");
        let mut record = acceptance("acc_nanos", "wi_1");
        record.created_at =
            DateTime::from_timestamp(1_700_000_000, 543_098_300).expect("timestamp");
        let (created, _) = store
            .create_acceptance("device-a", &record, 1, Some(1))
            .expect("acceptance");
        let read_back = store
            .acceptance(&created.acceptance_id)
            .expect("read")
            .expect("exists");
        assert_eq!(created, read_back, "返回值必须可经 SQLite 精确往返");
        assert_eq!(
            created.created_at.timestamp_subsec_nanos() % 1_000,
            0,
            "纳秒输入不得留下不可 roundtrip 的亚微秒部分"
        );
        assert_eq!(
            created.created_at,
            DateTime::from_timestamp(1_700_000_000, 543_098_000).expect("micros")
        );
    }

    #[test]
    fn acceptance_generations_survive_withdrawal_and_artifact_invalidation() {
        let (_directory, mut store) = store();
        let (_mandate, item) = accept(&mut store, "wi_1");
        store
            .insert_evidence(&evidence("ev_1", EvidenceKind::TestReport))
            .expect("evidence");
        let artifact = artifact("art_1");
        store.insert_artifact(&artifact).expect("artifact");
        let (first, _) = store
            .create_acceptance("device-a", &acceptance("acc_1", "wi_1"), 1, Some(1))
            .expect("first acceptance");
        assert_eq!(first.generation, 1);
        assert_eq!(first.criteria_hash, item.criteria_hash());
        assert_eq!(first.plan_revision, None);

        let mut completion = acceptance("acc_2", "wi_1");
        completion.artifacts = vec![artifact_ref(&artifact)];
        let (second, completed) = store
            .complete_work("device-a", &completion, 1, Some(1))
            .expect("complete");
        assert_eq!(second.generation, 2);
        assert_eq!(completed.lifecycle, WorkLifecycle::Ended);
        assert_eq!(completed.outcome, Some(WorkOutcome::Completed));
        assert_eq!(completed.current_acceptance_id.as_deref(), Some("acc_2"));

        store
            .withdraw_current_acceptance(
                "device-a",
                "acc_2",
                "evidence invalidated",
                1,
                None,
                Utc::now(),
            )
            .expect_err("current work revision required");
        let (withdrawn, reopened) = store
            .withdraw_current_acceptance(
                "device-a",
                "acc_2",
                "evidence invalidated",
                1,
                Some(completed.revision),
                Utc::now(),
            )
            .expect("withdraw");
        assert_eq!(withdrawn.status, AcceptanceStatus::Withdrawn);
        assert_eq!(reopened.lifecycle, WorkLifecycle::Open);
        assert_eq!(reopened.waiting_on, WaitingOn::Evidence);
        assert_eq!(reopened.attention, Some(Attention::Review));
        assert_eq!(reopened.current_acceptance_id, None);
        assert_eq!(
            store
                .acceptance("acc_1")
                .expect("read")
                .expect("old")
                .status,
            AcceptanceStatus::Valid
        );

        let invalidated = store
            .set_artifact_validity(
                "art_1",
                ArtifactValidity::Invalidated,
                Some("commit replaced"),
                1,
            )
            .expect("invalidate");
        assert_eq!(invalidated.validity_revision, 2);
        assert_eq!(invalidated.revision, 1);
        store
            .create_acceptance("device-a", &completion, reopened.revision, Some(1))
            .expect_err("invalid artifact cannot accept");
        let (third, _) = store
            .create_acceptance(
                "device-a",
                &acceptance("acc_3", "wi_1"),
                reopened.revision,
                Some(1),
            )
            .expect("next generation");
        assert_eq!(third.generation, 3);
    }

    #[test]
    fn self_report_alone_cannot_accept_or_complete() {
        let (_directory, mut store) = store();
        accept(&mut store, "wi_1");
        store
            .insert_evidence(&evidence("ev_1", EvidenceKind::NativeReport))
            .expect("native report");
        let error = store
            .create_acceptance("device-a", &acceptance("acc_1", "wi_1"), 1, Some(1))
            .expect_err("self report only");
        assert_eq!(error.code(), "invalid_work_entity");
        assert!(store.list_acceptances("wi_1").expect("records").is_empty());
    }

    #[test]
    fn completion_requires_all_attempts_to_have_ended() {
        let (_directory, mut store) = store();
        accept(&mut store, "wi_1");
        begin(&mut store, "wi_1", "as_1", 1);
        store
            .insert_evidence(&evidence("ev_1", EvidenceKind::TestReport))
            .expect("evidence");
        store
            .complete_work("device-a", &acceptance("acc_1", "wi_1"), 2, Some(1))
            .expect_err("active assignment");
        assert_eq!(
            store
                .work_item("wi_1")
                .expect("read")
                .expect("item")
                .lifecycle,
            WorkLifecycle::Open
        );
        assert!(store.list_acceptances("wi_1").expect("records").is_empty());
    }

    #[test]
    fn dispatch_checks_scope_observed_mode_and_project_access() {
        let (_directory, mut store) = store();
        let (_mandate, item) = accept(&mut store, "wi_1");
        let mut out_of_scope = BeginAssignmentCommand {
            owner_device_id: "device-a".into(),
            work_item_id: "wi_1".into(),
            assignment_id: "as_1".into(),
            agent_instance: target("claude-code"),
            recovery_of: None,
            expected_work_revision: 1,
            expected_mandate_revision: 1,
            now: Utc::now(),
        };
        let mut mandate = store.mandate("mnd_wi_1").expect("read").expect("mandate");
        mandate.resource_scope.clear();
        store
            .conn
            .execute(
                "UPDATE mandates SET resource_scope_json = '[]' WHERE mandate_id = 'mnd_wi_1'",
                [],
            )
            .expect("scope fixture");
        store
            .begin_assignment(&out_of_scope)
            .expect_err("resource outside mandate");
        store.conn.execute(
            "UPDATE mandates SET resource_scope_json = '[\"repo/a\"]' WHERE mandate_id = 'mnd_wi_1'",
            [],
        ).expect("restore scope");
        mandate.resource_scope = vec!["repo/a".into()];

        let mut observed = item.clone();
        observed.work_item_id = "wi_observed".into();
        observed.mode = WorkItemMode::Observed;
        store.insert_work_item(&observed).expect("observed");
        out_of_scope.work_item_id = "wi_observed".into();
        store
            .begin_assignment(&out_of_scope)
            .expect_err("observed cannot dispatch");

        let project_revision = store
            .project("prj_1")
            .expect("read")
            .expect("project")
            .revision;
        store
            .revoke_project_access("prj_1", "claude-code", project_revision, 1)
            .expect("revoke");
        out_of_scope.work_item_id = "wi_1".into();
        let error = store
            .begin_assignment(&out_of_scope)
            .expect_err("unenrolled target");
        assert_eq!(error.code(), "project_not_enrolled");
    }

    #[test]
    fn wrong_home_or_epoch_cannot_mutate_work() {
        let (_directory, mut store) = store();
        accept(&mut store, "wi_1");
        let error = store
            .stop_work("device-b", "wi_1", 1, Some(1), Utc::now())
            .expect_err("wrong home");
        assert_eq!(error.code(), "work_write_denied");
        store
            .conn
            .execute(
                "UPDATE meta SET value = '2' WHERE key = 'task_scheduling_writer_epoch'",
                [],
            )
            .expect("epoch");
        let error = store
            .stop_work("device-a", "wi_1", 1, Some(1), Utc::now())
            .expect_err("old epoch");
        assert_eq!(error.code(), "work_write_denied");
        assert_eq!(
            store
                .work_item("wi_1")
                .expect("read")
                .expect("item")
                .lifecycle,
            WorkLifecycle::Open
        );
    }
}
