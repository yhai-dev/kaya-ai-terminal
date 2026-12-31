// 持久 cutover 状态机与 legacy 快照原子导入。
// 迁移写只允许出现在 legacy → coordination 的 migrating 阶段；重复批次可在
// complete / abort 后读取原结果，但绝不再次创建工作实体。

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};

use super::store_execution::insert_claim_tx;
use super::store_work::{
    insert_acceptance_tx, insert_assignment_tx, insert_evidence_tx, insert_mandate_tx,
    insert_work_item_tx,
};
use super::{
    bump_work_revision, read_meta_string, read_meta_u64, sqlite_i64, CoordinationError,
    CoordinationResult, WorkStore,
};
use crate::coordination::capabilities::stable_hash;
use crate::coordination::cutover::{
    legacy_batch_hash, legacy_record_hash, migrated_id, CutoverDirection, CutoverStatus,
    LegacyAcceptance, LegacyDelivery, LegacyMigrationBatch, LegacyMigrationRecord,
    LegacyReconciliationInput, LegacyReconciliationRequired, LegacyRecordState,
    MigrationImportOutcome, MigrationRecordOutcome, LEGACY_WRITER_GATE_V1, MAX_MIGRATION_RECORDS,
};
use crate::coordination::execution::{
    validate_claim, ClaimExecutionState, ClaimOccupancy, ExecutionClaim, ReleaseReason,
    ResourceScope,
};
use crate::coordination::model::{
    clean_metadata, AgentInstanceKey, SchedulingAuthority, SchedulingAuthoritySnapshot,
};
use crate::coordination::source::valid_bounded_identifier;
use crate::coordination::work::{
    validate_acceptance, validate_assignment, validate_evidence, validate_mandate,
    validate_work_item, AcceptanceRecord, AcceptanceStatus, Assignment, AssignmentEndReason,
    AssignmentMode, AssignmentState, Attention, Evidence, EvidenceKind, LegacyEvidence, Mandate,
    MandateStatus, MandateStrength, WaitingOn, WorkItem, WorkItemMode, WorkLifecycle, WorkOutcome,
};

const DIRECTION_KEY: &str = "cutover_direction";
const GATE_VERSION_KEY: &str = "cutover_legacy_gate_version";
const WRITES_KEY: &str = "cutover_coordination_writes";
const REVERSE_CHECKPOINT_KEY: &str = "cutover_reverse_checkpoint";

impl WorkStore {
    pub fn cutover_status(&self) -> CoordinationResult<CutoverStatus> {
        cutover_status_tx(&self.conn)
    }

    pub fn cutover_begin(
        &mut self,
        expected_writer_epoch: u64,
        legacy_gate_version: &str,
    ) -> CoordinationResult<CutoverStatus> {
        if legacy_gate_version != LEGACY_WRITER_GATE_V1 {
            return Err(CoordinationError::InvalidCutover("legacy_gate_version"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let snapshot = scheduling_snapshot_tx(&tx)?;
        if snapshot.authority != SchedulingAuthority::Legacy
            || snapshot.tombstone
            || optional_meta(&tx, DIRECTION_KEY)?.is_some()
        {
            return Err(CoordinationError::CutoverStateConflict);
        }
        ensure_epoch(&snapshot, expected_writer_epoch)?;
        let next_epoch = next_epoch(snapshot.writer_epoch)?;
        set_meta(&tx, "scheduling_authority", "migrating")?;
        set_meta(&tx, "task_scheduling_writer_epoch", &next_epoch.to_string())?;
        set_meta(&tx, "task_scheduling_tombstone", "true")?;
        set_meta(&tx, DIRECTION_KEY, "forward")?;
        set_meta(&tx, GATE_VERSION_KEY, legacy_gate_version)?;
        set_meta(
            &tx,
            WRITES_KEY,
            if has_work_items(&tx)? {
                "true"
            } else {
                "false"
            },
        )?;
        delete_meta(&tx, REVERSE_CHECKPOINT_KEY)?;
        let status = cutover_status_tx(&tx)?;
        tx.commit()?;
        Ok(status)
    }

    pub fn cutover_complete(
        &mut self,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<CutoverStatus> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let snapshot = scheduling_snapshot_tx(&tx)?;
        ensure_epoch(&snapshot, expected_writer_epoch)?;
        if snapshot.authority != SchedulingAuthority::Migrating
            || !snapshot.tombstone
            || optional_meta(&tx, DIRECTION_KEY)?.as_deref() != Some("forward")
        {
            return Err(CoordinationError::CutoverStateConflict);
        }
        if !legacy_reconciliation_required_tx(&tx)?.is_empty() {
            return Err(CoordinationError::InvalidCutover(
                "legacy_reconciliation_required",
            ));
        }
        set_meta(&tx, "scheduling_authority", "coordination")?;
        set_meta(&tx, "task_scheduling_tombstone", "false")?;
        delete_meta(&tx, DIRECTION_KEY)?;
        delete_meta(&tx, REVERSE_CHECKPOINT_KEY)?;
        let status = cutover_status_tx(&tx)?;
        tx.commit()?;
        Ok(status)
    }

    pub fn cutover_abort(
        &mut self,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<CutoverStatus> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let snapshot = scheduling_snapshot_tx(&tx)?;
        ensure_epoch(&snapshot, expected_writer_epoch)?;
        if snapshot.authority != SchedulingAuthority::Migrating
            || !snapshot.tombstone
            || optional_meta(&tx, DIRECTION_KEY)?.as_deref() != Some("forward")
        {
            return Err(CoordinationError::CutoverStateConflict);
        }
        if has_coordination_writes(&tx)? {
            return Err(CoordinationError::CutoverStateConflict);
        }
        restore_legacy_tx(&tx, snapshot.writer_epoch)?;
        let status = cutover_status_tx(&tx)?;
        tx.commit()?;
        Ok(status)
    }

    pub fn cutover_reconcile(
        &mut self,
        owner_device_id: &str,
        input: LegacyReconciliationInput,
    ) -> CoordinationResult<CutoverStatus> {
        if !input.confirmed_execution_ended
            || clean_metadata(&input.evidence_summary, 512).as_deref()
                != Some(input.evidence_summary.as_str())
        {
            return Err(CoordinationError::InvalidCutover(
                "legacy_reconciliation_evidence",
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let status = cutover_status_tx(&tx)?;
        ensure_epoch(&status.snapshot, input.expected_writer_epoch)?;
        if status.snapshot.authority != SchedulingAuthority::Migrating
            || status.direction != Some(CutoverDirection::Forward)
        {
            return Err(CoordinationError::CutoverStateConflict);
        }
        let required = status
            .reconciliation_required
            .iter()
            .find(|entry| entry.work_item_id == input.work_item_id)
            .ok_or(CoordinationError::InvalidCutover(
                "legacy_reconciliation_required",
            ))?;
        let item = super::store_work::read_work_item_tx(&tx, &input.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if required.work_revision != input.expected_work_revision
            || item.owner_device_id != owner_device_id
        {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        // 该路径只处置没有可核验实例的旧记录，绝不释放真实 Claim 或结束 Assignment。
        let occupied: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM assignments WHERE work_item_id=?1) OR EXISTS(SELECT 1 FROM migration_records WHERE work_item_id=?1 AND claim_id IS NOT NULL)", params![item.work_item_id], |row| row.get(0))?;
        if occupied {
            return Err(CoordinationError::InvalidCutover(
                "legacy_reconciliation_held",
            ));
        }
        let now = Utc::now();
        let evidence = Evidence {
            evidence_id: super::new_id("evd"),
            kind: EvidenceKind::ManualConfirmation,
            source: format!("local_user:{}", item.work_item_id),
            agent_instance: None,
            observed_at: now,
            acceptance_id: None,
            summary: input.evidence_summary,
            content_hash: Some(stable_hash(&(
                input.expected_writer_epoch,
                &item.work_item_id,
                item.revision,
                "all_execution_and_children_ended",
            ))),
            valid: true,
        };
        if validate_evidence(&evidence).is_some() {
            return Err(CoordinationError::InvalidCutover(
                "legacy_reconciliation_evidence",
            ));
        }
        insert_evidence_tx(&tx, &evidence)?;
        tx.execute("UPDATE migration_records SET state='manually_reconciled' WHERE work_item_id=?1 AND claim_id IS NULL", params![item.work_item_id])?;
        tx.execute("UPDATE work_items SET lifecycle='ended',outcome='dropped',waiting_on='none',attention='review',revision=revision+1,updated_at=?2 WHERE work_item_id=?1", params![item.work_item_id, super::format_timestamp(now)])?;
        bump_work_revision(&tx)?;
        let status = cutover_status_tx(&tx)?;
        tx.commit()?;
        Ok(status)
    }

    pub fn cutover_reverse_begin(
        &mut self,
        expected_writer_epoch: u64,
        expected_checkpoint: &str,
    ) -> CoordinationResult<CutoverStatus> {
        if !valid_hash(expected_checkpoint) {
            return Err(CoordinationError::InvalidCutover("reverse_checkpoint"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let snapshot = scheduling_snapshot_tx(&tx)?;
        ensure_epoch(&snapshot, expected_writer_epoch)?;
        if snapshot.authority != SchedulingAuthority::Coordination || snapshot.tombstone {
            return Err(CoordinationError::CutoverStateConflict);
        }
        if !reverse_ready_tx(&tx)? || graph_checkpoint_tx(&tx)? != expected_checkpoint {
            return Err(CoordinationError::ReverseCheckpointConflict);
        }
        let next_epoch = next_epoch(snapshot.writer_epoch)?;
        set_meta(&tx, "scheduling_authority", "migrating")?;
        set_meta(&tx, "task_scheduling_writer_epoch", &next_epoch.to_string())?;
        set_meta(&tx, "task_scheduling_tombstone", "true")?;
        set_meta(&tx, DIRECTION_KEY, "reverse")?;
        set_meta(&tx, REVERSE_CHECKPOINT_KEY, expected_checkpoint)?;
        let status = cutover_status_tx(&tx)?;
        tx.commit()?;
        Ok(status)
    }

    pub fn cutover_reverse_abort(
        &mut self,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<CutoverStatus> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let snapshot = scheduling_snapshot_tx(&tx)?;
        ensure_epoch(&snapshot, expected_writer_epoch)?;
        if snapshot.authority != SchedulingAuthority::Migrating
            || !snapshot.tombstone
            || optional_meta(&tx, DIRECTION_KEY)?.as_deref() != Some("reverse")
        {
            return Err(CoordinationError::CutoverStateConflict);
        }
        let next_epoch = next_epoch(snapshot.writer_epoch)?;
        set_meta(&tx, "scheduling_authority", "coordination")?;
        set_meta(&tx, "task_scheduling_writer_epoch", &next_epoch.to_string())?;
        set_meta(&tx, "task_scheduling_tombstone", "false")?;
        delete_meta(&tx, DIRECTION_KEY)?;
        delete_meta(&tx, REVERSE_CHECKPOINT_KEY)?;
        let status = cutover_status_tx(&tx)?;
        tx.commit()?;
        Ok(status)
    }

    pub fn cutover_restore_legacy(
        &mut self,
        expected_writer_epoch: u64,
        expected_checkpoint: &str,
    ) -> CoordinationResult<CutoverStatus> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let snapshot = scheduling_snapshot_tx(&tx)?;
        ensure_epoch(&snapshot, expected_writer_epoch)?;
        if snapshot.authority != SchedulingAuthority::Migrating
            || !snapshot.tombstone
            || optional_meta(&tx, DIRECTION_KEY)?.as_deref() != Some("reverse")
        {
            return Err(CoordinationError::CutoverStateConflict);
        }
        let persisted = optional_meta(&tx, REVERSE_CHECKPOINT_KEY)?
            .ok_or(CoordinationError::StorageCorrupt("reverse_checkpoint"))?;
        if persisted != expected_checkpoint
            || graph_checkpoint_tx(&tx)? != expected_checkpoint
            || !reverse_ready_tx(&tx)?
        {
            return Err(CoordinationError::ReverseCheckpointConflict);
        }
        restore_legacy_tx(&tx, snapshot.writer_epoch)?;
        let status = cutover_status_tx(&tx)?;
        tx.commit()?;
        Ok(status)
    }

    pub fn import_legacy(
        &mut self,
        owner_device_id: &str,
        expected_writer_epoch: u64,
        batch: &LegacyMigrationBatch,
        now: DateTime<Utc>,
    ) -> CoordinationResult<MigrationImportOutcome> {
        if !valid_bounded_identifier(owner_device_id, 128)
            || !valid_bounded_identifier(&batch.migration_batch_id, 128)
            || batch.records.len() > MAX_MIGRATION_RECORDS
        {
            return Err(CoordinationError::InvalidMigration("batch"));
        }
        let source_hash = legacy_batch_hash(&batch.records);
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some((batch_id, persisted_hash, record_count)) =
            batch_by_id(&tx, &batch.migration_batch_id)?
        {
            if persisted_hash != source_hash || record_count != batch.records.len() {
                return Err(CoordinationError::MigrationConflict);
            }
            let outcome = read_migration_outcome(&tx, &batch_id, owner_device_id, true)?;
            tx.commit()?;
            return Ok(outcome);
        }
        if let Some(batch_id) = tx
            .query_row(
                "SELECT batch_id FROM migration_batches WHERE source_hash = ?1",
                params![source_hash],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        {
            let outcome = read_migration_outcome(&tx, &batch_id, owner_device_id, true)?;
            tx.commit()?;
            return Ok(outcome);
        }

        let snapshot = scheduling_snapshot_tx(&tx)?;
        ensure_epoch(&snapshot, expected_writer_epoch)?;
        if snapshot.authority != SchedulingAuthority::Migrating
            || !snapshot.tombstone
            || optional_meta(&tx, DIRECTION_KEY)?.as_deref() != Some("forward")
        {
            return Err(CoordinationError::WorkWriteDenied);
        }
        for record in &batch.records {
            validate_migration_record(record)?;
            let work_item_id = migrated_id("wi", owner_device_id, &record.source_record_id);
            if read_migration_work_item(&tx, &work_item_id)?.is_some() {
                return Err(CoordinationError::MigrationConflict);
            }
        }

        tx.execute(
            "INSERT INTO migration_batches(batch_id, source_hash, imported_at, record_count, state) \
             VALUES (?1, ?2, ?3, ?4, 'importing')",
            params![
                batch.migration_batch_id,
                source_hash,
                super::format_timestamp(now),
                batch.records.len() as i64
            ],
        )?;
        let mut outcomes = Vec::with_capacity(batch.records.len());
        for record in &batch.records {
            outcomes.push(import_record_tx(
                &tx,
                owner_device_id,
                snapshot.writer_epoch,
                &batch.migration_batch_id,
                record,
                now,
            )?);
        }
        tx.execute(
            "UPDATE migration_batches SET state = 'complete' WHERE batch_id = ?1",
            params![batch.migration_batch_id],
        )?;
        if !batch.records.is_empty() {
            set_meta(&tx, WRITES_KEY, "true")?;
            bump_work_revision(&tx)?;
        }
        let mut outcome =
            read_migration_outcome(&tx, &batch.migration_batch_id, owner_device_id, false)?;
        outcome.records = outcomes;
        tx.commit()?;
        Ok(outcome)
    }
}

fn import_record_tx(
    tx: &rusqlite::Transaction<'_>,
    owner_device_id: &str,
    writer_epoch: u64,
    batch_id: &str,
    record: &LegacyMigrationRecord,
    now: DateTime<Utc>,
) -> CoordinationResult<MigrationRecordOutcome> {
    let source_record_hash = legacy_record_hash(record);
    let work_item_id = migrated_id("wi", owner_device_id, &record.source_record_id);
    let mandate_id = migrated_id("mnd", owner_device_id, &record.source_record_id);
    let assignment_id = migrated_id("as", owner_device_id, &record.source_record_id);
    let claim_id = migrated_id("clm", owner_device_id, &record.source_record_id);
    let acceptance_id = migrated_id("acc", owner_device_id, &record.source_record_id);

    let clean_pending = matches!(
        record.state,
        LegacyRecordState::Pending | LegacyRecordState::Done
    ) && record.delivery == LegacyDelivery::NeverDispatched
        && record.attempts == 0
        && record.dispatched_at_ms.is_none()
        && record.remote_task_id.is_none();
    let possibly_delivered = !clean_pending;
    let terminal = record.terminal_evidence.as_ref();
    let has_acceptance = record.state == LegacyRecordState::Done && record.acceptance.is_some();
    let completed = has_acceptance && (!possibly_delivered || terminal.is_some());
    let historical_done = record.state == LegacyRecordState::Done
        && record.acceptance.is_none()
        && !possibly_delivered;
    let managed = !record.adopted
        && record.project_id.is_some()
        && record.mandate.is_some()
        && (!possibly_delivered || record.agent_instance.is_some());
    let ended = completed || terminal.is_some() || historical_done;
    let remote = record
        .agent_instance
        .as_ref()
        .is_some_and(|instance| instance.device_id != owner_device_id);

    if managed {
        let evidence = record
            .mandate
            .as_ref()
            .ok_or(CoordinationError::InvalidMigration("mandate"))?;
        let mandate = Mandate {
            mandate_id: mandate_id.clone(),
            source_trigger_id: None,
            plan_id: None,
            plan_revision: None,
            approved_plan_hash: None,
            strength: MandateStrength::Explicit,
            project_scope: vec![record.project_id.clone().unwrap_or_default()],
            action_scope: evidence.action_scope.clone(),
            resource_scope: evidence.resource_scope.clone(),
            policy_version: evidence.policy_version.clone(),
            matched_rules: evidence.matched_rules.clone(),
            status: if ended {
                MandateStatus::Withdrawn
            } else {
                MandateStatus::Active
            },
            revision: 1,
            created_at: now,
        };
        if validate_mandate(&mandate).is_some() {
            return Err(CoordinationError::InvalidMigration("mandate"));
        }
        insert_mandate_tx(tx, &mandate)?;
    }

    let outcome = if completed {
        Some(WorkOutcome::Completed)
    } else if ended {
        match terminal.map(|evidence| evidence.kind) {
            Some(EvidenceKind::TaskStop | EvidenceKind::DeliveryCancellation) => {
                Some(WorkOutcome::Stopped)
            }
            _ => Some(WorkOutcome::Dropped),
        }
    } else {
        None
    };
    let waiting_on = if ended {
        WaitingOn::None
    } else if record.state == LegacyRecordState::Done {
        WaitingOn::Evidence
    } else if !possibly_delivered {
        if managed {
            WaitingOn::Trigger
        } else {
            WaitingOn::Person
        }
    } else if remote {
        WaitingOn::Delivery
    } else {
        WaitingOn::Worker
    };
    let attention = if ended || (managed && !possibly_delivered) {
        None
    } else if record.state.is_failed() {
        Some(Attention::Failed)
    } else if possibly_delivered && !record.adopted {
        Some(Attention::Blocked)
    } else {
        Some(Attention::Review)
    };
    let criteria = record
        .acceptance
        .as_ref()
        .map(|acceptance| acceptance.criteria.clone())
        .unwrap_or_default();
    let mut item = WorkItem {
        work_item_id: work_item_id.clone(),
        owner_device_id: owner_device_id.to_owned(),
        coordinator_epoch: writer_epoch,
        plan_id: None,
        plan_revision: None,
        mode: if managed {
            WorkItemMode::Managed
        } else {
            WorkItemMode::Observed
        },
        project_id: record.project_id.clone(),
        parent_id: None,
        goal_summary: record.goal_summary.clone(),
        goal_hash: stable_hash(&record.goal_summary),
        acceptance_criteria: criteria,
        current_acceptance_id: completed.then(|| acceptance_id.clone()),
        mandate_id: managed.then(|| mandate_id.clone()),
        inputs: vec![],
        declared_write_scope: record.declared_write_scope.clone(),
        required_resources: record.required_resources.clone(),
        legacy_evidence: Some(LegacyEvidence {
            remote_task_id: record.remote_task_id.clone(),
            remote_link: record.remote_link.map(|link| link.as_str().to_owned()),
            dispatched_at_ms: record.dispatched_at_ms,
            adopted: Some(record.adopted),
            fail_cause: record.fail_cause.clone(),
            attempt: Some(record.attempts),
        }),
        lifecycle: if ended {
            WorkLifecycle::Ended
        } else {
            WorkLifecycle::Open
        },
        outcome,
        waiting_on,
        attention,
        revision: 1,
        created_at: now,
        updated_at: now,
    };
    if validate_work_item(&item).is_some() {
        return Err(CoordinationError::InvalidMigration("work_item"));
    }

    let needs_assignment = record.agent_instance.is_some() && possibly_delivered;
    let claim = if needs_assignment {
        let instance = record
            .agent_instance
            .as_ref()
            .ok_or(CoordinationError::InvalidMigration("instance"))?;
        let execution_state = if ended {
            match terminal.map(|evidence| evidence.kind) {
                Some(EvidenceKind::TaskStop | EvidenceKind::DeliveryCancellation) => {
                    ClaimExecutionState::Stopped
                }
                _ => ClaimExecutionState::Unknown,
            }
        } else if record.adopted {
            ClaimExecutionState::Running
        } else {
            ClaimExecutionState::Unknown
        };
        let release_reason = if ended {
            Some(release_reason(record, terminal))
        } else {
            None
        };
        let claim = ExecutionClaim {
            claim_id: claim_id.clone(),
            reservation_id: None,
            current_assignment_id: assignment_id.clone(),
            coordinator_device_id: if remote {
                owner_device_id.to_owned()
            } else {
                instance.device_id.clone()
            },
            coordinator_epoch: if remote { writer_epoch } else { 0 },
            execution_device_id: instance.device_id.clone(),
            execution_epoch: 1,
            agent_instance: instance.clone(),
            // 旧队列没有经过执行端路径核验的写范围；抽象 required_resources
            // 也不能证明只读。未获终止证据的已投递任务保守持有未知写范围。
            resource_scope: ResourceScope::new(if ended {
                record.required_resources.clone()
            } else {
                vec!["*".into()]
            })
            .ok_or(CoordinationError::InvalidMigration("resource_scope"))?,
            execution_state,
            occupancy: if ended {
                ClaimOccupancy::Released
            } else {
                ClaimOccupancy::Held
            },
            confirmed: ended || !remote,
            release_reason,
            release_evidence_id: terminal.map(|evidence| evidence.evidence_id.clone()),
            created_at: record
                .dispatched_at_ms
                .and_then(|milliseconds| DateTime::from_timestamp_millis(milliseconds as i64))
                .map(|timestamp| timestamp.with_timezone(&Utc))
                .unwrap_or(now),
            released_at: ended
                .then(|| terminal.map(|evidence| evidence.observed_at).unwrap_or(now)),
            revision: if ended { 2 } else { 1 },
        };
        if validate_claim(&claim).is_some() {
            return Err(CoordinationError::InvalidMigration("claim"));
        }
        Some(claim)
    } else {
        None
    };

    if needs_assignment {
        let assignment = Assignment {
            assignment_id: assignment_id.clone(),
            work_item_id: work_item_id.clone(),
            agent_instance: record
                .agent_instance
                .clone()
                .unwrap_or_else(|| AgentInstanceKey {
                    device_id: String::new(),
                    pane_id: String::new(),
                    agent_id: String::new(),
                    generation: String::new(),
                    native_session_id: None,
                }),
            mode: if managed && !record.adopted {
                AssignmentMode::Dispatched
            } else {
                AssignmentMode::Observed
            },
            attempt: record.attempts.max(1),
            state: if ended {
                AssignmentState::Ended
            } else {
                AssignmentState::Running
            },
            recovery_of: None,
            claim_id: claim.as_ref().map(|claim| claim.claim_id.clone()),
            active_children: 0,
            latest_report: None,
            started_at: claim.as_ref().map(|claim| claim.created_at).unwrap_or(now),
            ended_at: ended.then(|| terminal.map(|evidence| evidence.observed_at).unwrap_or(now)),
            end_reason: if ended {
                Some(if completed {
                    AssignmentEndReason::Completed
                } else if record.state.is_failed() {
                    AssignmentEndReason::Failed
                } else {
                    AssignmentEndReason::Interrupted
                })
            } else {
                None
            },
            revision: 1,
        };
        if validate_assignment(&assignment).is_some() {
            return Err(CoordinationError::InvalidMigration("assignment"));
        }
        item.updated_at = assignment.started_at.max(now);
        insert_work_item_tx(tx, &item)?;
        insert_assignment_tx(tx, &assignment)?;
    } else {
        insert_work_item_tx(tx, &item)?;
    }
    if let Some(claim) = &claim {
        insert_claim_tx(tx, claim)?;
    }

    if let Some(evidence) = terminal {
        insert_evidence_tx(tx, evidence)?;
    }
    if completed {
        let acceptance = record
            .acceptance
            .as_ref()
            .ok_or(CoordinationError::InvalidMigration("acceptance"))?;
        // 旧快照只有引用，没有不可变产物实体。未物化的引用不能成为依赖验收。
        for reference in &acceptance.artifacts {
            let artifact = super::store_work::read_artifact_tx(tx, &reference.artifact_id)?.ok_or(
                CoordinationError::InvalidMigration("acceptance_artifact_missing"),
            )?;
            if artifact.revision != reference.revision
                || artifact.kind != reference.kind
                || artifact.logical_name != reference.logical_name
                || artifact.content_hash != reference.content_hash
                || Some(artifact.project_id.as_str()) != item.project_id.as_deref()
            {
                return Err(CoordinationError::InvalidMigration(
                    "acceptance_artifact_missing",
                ));
            }
        }
        let acceptance_record = AcceptanceRecord {
            acceptance_id: acceptance_id.clone(),
            work_item_id: work_item_id.clone(),
            generation: 1,
            plan_revision: None,
            criteria_hash: item.criteria_hash(),
            artifacts: acceptance.artifacts.clone(),
            evidence_refs: acceptance
                .evidence
                .iter()
                .map(|evidence| evidence.evidence_id.clone())
                .collect(),
            status: AcceptanceStatus::Valid,
            created_at: now,
            withdrawn_at: None,
            withdrawal_reason: None,
            revision: 1,
        };
        if validate_acceptance(&acceptance_record).is_some() {
            return Err(CoordinationError::InvalidMigration("acceptance"));
        }
        // 记录本身不被返回;时间戳精度仍由事务入口单源收敛。
        let _ = insert_acceptance_tx(tx, &acceptance_record)?;
        for evidence in &acceptance.evidence {
            let mut evidence = evidence.clone();
            evidence.acceptance_id = Some(acceptance_id.clone());
            if validate_evidence(&evidence).is_some() {
                return Err(CoordinationError::InvalidMigration("acceptance_evidence"));
            }
            insert_evidence_tx(tx, &evidence)?;
        }
    }

    let state = migration_state(
        record,
        managed,
        completed,
        ended,
        remote,
        possibly_delivered,
    );
    tx.execute(
        "INSERT INTO migration_records(batch_id, source_record_hash, work_item_id, claim_id, state) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![batch_id, source_record_hash, work_item_id, claim.as_ref().map(|c| c.claim_id.clone()), state],
    )?;
    Ok(MigrationRecordOutcome {
        source_record_hash,
        work_item_id,
        claim_id: claim.map(|claim| claim.claim_id),
        state: state.to_owned(),
    })
}

fn validate_migration_record(record: &LegacyMigrationRecord) -> CoordinationResult<()> {
    if !valid_bounded_identifier(&record.source_record_id, 128)
        || clean_metadata(&record.goal_summary, 512).as_deref()
            != Some(record.goal_summary.as_str())
        || record
            .project_id
            .as_deref()
            .is_some_and(|project| !valid_bounded_identifier(project, 128))
        || record
            .agent_instance
            .as_ref()
            .is_some_and(|instance| !instance.has_required_identity())
        || record.declared_write_scope.len() > 32
        || record.required_resources.len() > 32
        || record
            .declared_write_scope
            .iter()
            .chain(record.required_resources.iter())
            .any(|value| clean_metadata(value, 256).as_deref() != Some(value.as_str()))
        || record
            .remote_task_id
            .as_deref()
            .is_some_and(|value| clean_metadata(value, 256).as_deref() != Some(value))
        || record
            .fail_cause
            .as_deref()
            .is_some_and(|value| clean_metadata(value, 64).as_deref() != Some(value))
    {
        return Err(CoordinationError::InvalidMigration("record"));
    }
    if let Some(mandate) = &record.mandate {
        if !valid_hash(&mandate.original_request_hash)
            || !valid_hash(&mandate.scope_evidence_hash)
            || mandate.action_scope.is_empty()
            || mandate.action_scope.len() > 32
            || mandate.resource_scope.len() > 32
            || mandate.matched_rules.len() > 32
            || clean_metadata(&mandate.policy_version, 64).as_deref()
                != Some(mandate.policy_version.as_str())
            || mandate
                .resource_scope
                .iter()
                .chain(mandate.matched_rules.iter())
                .any(|value| clean_metadata(value, 256).as_deref() != Some(value.as_str()))
        {
            return Err(CoordinationError::InvalidMigration("mandate_evidence"));
        }
    }
    if let Some(evidence) = &record.terminal_evidence {
        validate_terminal_evidence(record, evidence)?;
    }
    if let Some(acceptance) = &record.acceptance {
        validate_legacy_acceptance(record, acceptance)?;
    }
    Ok(())
}

fn validate_terminal_evidence(
    record: &LegacyMigrationRecord,
    evidence: &Evidence,
) -> CoordinationResult<()> {
    if validate_evidence(evidence).is_some()
        || !evidence.valid
        || evidence.acceptance_id.is_some()
        || !matches!(
            evidence.kind,
            EvidenceKind::TaskCompletion
                | EvidenceKind::TaskFailure
                | EvidenceKind::TaskStop
                | EvidenceKind::ProcessExit
                | EvidenceKind::DeliveryCancellation
        )
        || (record.agent_instance.is_some() && evidence.agent_instance != record.agent_instance)
    {
        return Err(CoordinationError::InvalidMigration("terminal_evidence"));
    }
    Ok(())
}

fn validate_legacy_acceptance(
    record: &LegacyMigrationRecord,
    acceptance: &LegacyAcceptance,
) -> CoordinationResult<()> {
    if acceptance.criteria.is_empty()
        || acceptance.evidence.is_empty()
        || acceptance.criteria.len() > 32
        || acceptance.artifacts.len() > 32
        || acceptance.evidence.len() > 32
        || acceptance.evidence.iter().any(|evidence| {
            validate_evidence(evidence).is_some()
                || !evidence.valid
                || evidence.acceptance_id.is_some()
                || evidence
                    .agent_instance
                    .as_ref()
                    .is_some_and(|instance| record.agent_instance.as_ref() != Some(instance))
        })
        || acceptance.artifacts.iter().any(|artifact| {
            !valid_bounded_identifier(&artifact.artifact_id, 128) || artifact.revision == 0
        })
    {
        return Err(CoordinationError::InvalidMigration("acceptance"));
    }
    let mut ids = std::collections::HashSet::new();
    if acceptance
        .evidence
        .iter()
        .any(|evidence| !ids.insert(&evidence.evidence_id))
        || record.terminal_evidence.as_ref().is_some_and(|terminal| {
            acceptance
                .evidence
                .iter()
                .any(|evidence| evidence.evidence_id == terminal.evidence_id)
        })
    {
        return Err(CoordinationError::InvalidMigration("evidence_identity"));
    }
    Ok(())
}

fn release_reason(record: &LegacyMigrationRecord, terminal: Option<&Evidence>) -> ReleaseReason {
    match terminal.map(|evidence| evidence.kind) {
        Some(EvidenceKind::DeliveryCancellation) => ReleaseReason::CancelledBeforeDelivery,
        Some(EvidenceKind::TaskCompletion) => ReleaseReason::Completed,
        Some(EvidenceKind::TaskStop) => ReleaseReason::Stopped,
        Some(EvidenceKind::ProcessExit) => ReleaseReason::Exited,
        _ if record.state.is_failed() => ReleaseReason::Failed,
        _ => ReleaseReason::Stopped,
    }
}

fn migration_state(
    record: &LegacyMigrationRecord,
    managed: bool,
    completed: bool,
    ended: bool,
    remote: bool,
    possibly_delivered: bool,
) -> &'static str {
    if completed {
        "completed"
    } else if ended {
        "historical"
    } else if record.adopted {
        "observed_adopted"
    } else if remote {
        "remote_recovery"
    } else if record.state.is_failed() {
        "failed_recovery"
    } else if possibly_delivered {
        "delivery_recovery"
    } else if managed {
        "managed_pending"
    } else {
        "observed_pending"
    }
}

fn scheduling_snapshot_tx(conn: &Connection) -> CoordinationResult<SchedulingAuthoritySnapshot> {
    let authority = match read_meta_string(conn, "scheduling_authority")?.as_str() {
        "legacy" => SchedulingAuthority::Legacy,
        "migrating" => SchedulingAuthority::Migrating,
        "coordination" => SchedulingAuthority::Coordination,
        _ => return Err(CoordinationError::StorageCorrupt("scheduling_authority")),
    };
    let tombstone = match read_meta_string(conn, "task_scheduling_tombstone")?.as_str() {
        "true" => true,
        "false" => false,
        _ => return Err(CoordinationError::StorageCorrupt("scheduling_tombstone")),
    };
    Ok(SchedulingAuthoritySnapshot {
        authority,
        writer_epoch: read_meta_u64(conn, "task_scheduling_writer_epoch")?,
        tombstone,
    })
}

fn cutover_status_tx(conn: &Connection) -> CoordinationResult<CutoverStatus> {
    let snapshot = scheduling_snapshot_tx(conn)?;
    let direction = match optional_meta(conn, DIRECTION_KEY)?.as_deref() {
        Some("forward") => Some(CutoverDirection::Forward),
        Some("reverse") => Some(CutoverDirection::Reverse),
        Some(_) => return Err(CoordinationError::StorageCorrupt("cutover_direction")),
        None => None,
    };
    if (snapshot.authority == SchedulingAuthority::Migrating) != direction.is_some() {
        return Err(CoordinationError::StorageCorrupt("cutover_direction"));
    }
    let coordination_writes = has_coordination_writes(conn)?;
    let reverse_ready = snapshot.authority == SchedulingAuthority::Coordination
        && !snapshot.tombstone
        && reverse_ready_tx(conn)?;
    let reverse_checkpoint = if direction == Some(CutoverDirection::Reverse) {
        Some(
            optional_meta(conn, REVERSE_CHECKPOINT_KEY)?
                .ok_or(CoordinationError::StorageCorrupt("reverse_checkpoint"))?,
        )
    } else if snapshot.authority == SchedulingAuthority::Coordination {
        Some(graph_checkpoint_tx(conn)?)
    } else {
        None
    };
    Ok(CutoverStatus {
        snapshot,
        direction,
        legacy_gate_version: optional_meta(conn, GATE_VERSION_KEY)?,
        coordination_writes,
        reverse_ready,
        reverse_checkpoint,
        reconciliation_required: legacy_reconciliation_required_tx(conn)?,
    })
}

fn legacy_reconciliation_required_tx(
    conn: &Connection,
) -> CoordinationResult<Vec<LegacyReconciliationRequired>> {
    let mut query = conn.prepare("SELECT wi.work_item_id, wi.revision, wi.goal_summary FROM migration_records mr JOIN work_items wi ON wi.work_item_id=mr.work_item_id WHERE mr.claim_id IS NULL AND mr.state IN ('observed_adopted','remote_recovery','failed_recovery','delivery_recovery') AND wi.lifecycle='open' ORDER BY wi.work_item_id")?;
    let rows = query
        .query_map([], |row| {
            Ok(LegacyReconciliationRequired {
                work_item_id: row.get(0)?,
                work_revision: row.get::<_, i64>(1)? as u64,
                goal_summary: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

impl crate::coordination::engine::CoordinationEngine {
    pub async fn cutover_reconcile(
        &self,
        input: LegacyReconciliationInput,
    ) -> CoordinationResult<CutoverStatus> {
        let owner = self.device_id().to_owned();
        self.store()
            .access(move |store| store.cutover_reconcile(&owner, input))
            .await
    }
}

fn restore_legacy_tx(tx: &rusqlite::Transaction<'_>, current_epoch: u64) -> CoordinationResult<()> {
    let next_epoch = next_epoch(current_epoch)?;
    set_meta(tx, "scheduling_authority", "legacy")?;
    set_meta(tx, "task_scheduling_writer_epoch", &next_epoch.to_string())?;
    set_meta(tx, "task_scheduling_tombstone", "false")?;
    delete_meta(tx, DIRECTION_KEY)?;
    delete_meta(tx, REVERSE_CHECKPOINT_KEY)?;
    Ok(())
}

fn ensure_epoch(
    snapshot: &SchedulingAuthoritySnapshot,
    expected_writer_epoch: u64,
) -> CoordinationResult<()> {
    if snapshot.writer_epoch != expected_writer_epoch {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    sqlite_i64(snapshot.writer_epoch, "writer_epoch_overflow")?;
    Ok(())
}

fn next_epoch(current: u64) -> CoordinationResult<u64> {
    let next = current
        .checked_add(1)
        .ok_or(CoordinationError::StorageCorrupt("writer_epoch_overflow"))?;
    sqlite_i64(next, "writer_epoch_overflow")?;
    Ok(next)
}

fn has_work_items(conn: &Connection) -> CoordinationResult<bool> {
    Ok(
        conn.query_row("SELECT EXISTS(SELECT 1 FROM work_items)", [], |row| {
            row.get(0)
        })?,
    )
}

fn has_coordination_writes(conn: &Connection) -> CoordinationResult<bool> {
    Ok(optional_meta(conn, WRITES_KEY)?.as_deref() == Some("true") || has_work_items(conn)?)
}

fn reverse_ready_tx(conn: &Connection) -> CoordinationResult<bool> {
    Ok(conn.query_row(
        "SELECT NOT EXISTS(
             SELECT 1 FROM execution_outbox_effects
             WHERE state IN ('pending', 'executing', 'ambiguous')
         ) AND NOT EXISTS(
             SELECT 1 FROM execution_reservations
             WHERE state IN ('prepared', 'release_requested', 'unknown')
         ) AND NOT EXISTS(
             SELECT 1 FROM execution_claims WHERE occupancy = 'held'
         )",
        [],
        |row| row.get(0),
    )?)
}

fn graph_checkpoint_tx(conn: &Connection) -> CoordinationResult<String> {
    const QUERIES: &[(&str, &str)] = &[
        ("work_items", "SELECT work_item_id, owner_device_id, CAST(coordinator_epoch AS TEXT), mode, lifecycle, COALESCE(outcome, ''), waiting_on, COALESCE(attention, ''), CAST(revision AS TEXT), COALESCE(current_acceptance_id, '') FROM work_items ORDER BY work_item_id"),
        ("assignments", "SELECT assignment_id, work_item_id, mode, state, COALESCE(claim_id, ''), CAST(revision AS TEXT) FROM assignments ORDER BY assignment_id"),
        ("claims", "SELECT claim_id, current_assignment_id, execution_state, occupancy, CAST(confirmed AS TEXT), CAST(revision AS TEXT), COALESCE(release_evidence_id, '') FROM execution_claims ORDER BY claim_id"),
        ("reservations", "SELECT reservation_id, assignment_id, state, COALESCE(claim_id, ''), CAST(revision AS TEXT) FROM execution_reservations ORDER BY reservation_id"),
        ("outbox", "SELECT effect_id, work_item_id, state, CAST(attempt AS TEXT), CAST(work_revision AS TEXT) FROM execution_outbox_effects ORDER BY effect_id"),
        ("acceptance", "SELECT acceptance_id, work_item_id, CAST(generation AS TEXT), status, CAST(revision AS TEXT) FROM acceptance_records ORDER BY acceptance_id"),
        ("artifacts", "SELECT artifact_id, validity, CAST(validity_revision AS TEXT), CAST(revision AS TEXT) FROM artifacts ORDER BY artifact_id"),
        ("evidence", "SELECT evidence_id, kind, CAST(valid AS TEXT), COALESCE(acceptance_id, '') FROM evidence ORDER BY evidence_id"),
    ];
    let mut graph = Vec::with_capacity(QUERIES.len());
    for (table, sql) in QUERIES {
        let mut statement = conn.prepare(sql)?;
        let column_count = statement.column_count();
        let rows = statement
            .query_map([], |row| Ok(text_row(row, column_count)))?
            .collect::<Result<Vec<_>, _>>()?;
        graph.push((*table, rows));
    }
    Ok(stable_hash(&graph))
}

fn text_row(row: &Row<'_>, columns: usize) -> Vec<String> {
    (0..columns)
        .map(|index| row.get::<_, String>(index).unwrap_or_default())
        .collect()
}

fn batch_by_id(
    conn: &Connection,
    batch_id: &str,
) -> CoordinationResult<Option<(String, String, usize)>> {
    Ok(conn
        .query_row(
            "SELECT batch_id, source_hash, record_count, state FROM migration_batches \
             WHERE batch_id = ?1",
            params![batch_id],
            |row| {
                let state: String = row.get(3)?;
                if state != "complete" {
                    return Err(rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        "incomplete migration batch".into(),
                    ));
                }
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get::<_, i64>(2)?.max(0) as usize,
                ))
            },
        )
        .optional()?)
}

fn read_migration_outcome(
    conn: &Connection,
    batch_id: &str,
    owner_device_id: &str,
    duplicate: bool,
) -> CoordinationResult<MigrationImportOutcome> {
    let wrong_owner: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM migration_records mr
             JOIN work_items wi ON wi.work_item_id = mr.work_item_id
             WHERE mr.batch_id = ?1 AND wi.owner_device_id != ?2
         )",
        params![batch_id, owner_device_id],
        |row| row.get(0),
    )?;
    if wrong_owner {
        return Err(CoordinationError::MigrationConflict);
    }
    let mut statement = conn.prepare(
        "SELECT source_record_hash, work_item_id, claim_id, state FROM migration_records \
         WHERE batch_id = ?1 ORDER BY rowid",
    )?;
    let records = statement
        .query_map(params![batch_id], |row| {
            Ok(MigrationRecordOutcome {
                source_record_hash: row.get(0)?,
                work_item_id: row.get(1)?,
                claim_id: row.get(2)?,
                state: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(MigrationImportOutcome {
        migration_batch_id: batch_id.to_owned(),
        duplicate,
        records,
        status: cutover_status_tx(conn)?,
    })
}

fn read_migration_work_item(
    conn: &Connection,
    work_item_id: &str,
) -> CoordinationResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT work_item_id FROM work_items WHERE work_item_id = ?1",
            params![work_item_id],
            |row| row.get(0),
        )
        .optional()?)
}

fn optional_meta(conn: &Connection, key: &str) -> CoordinationResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?)
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> CoordinationResult<()> {
    let changed = conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    if changed != 1 {
        return Err(CoordinationError::StorageCorrupt("cutover_meta"));
    }
    Ok(())
}

fn delete_meta(conn: &Connection, key: &str) -> CoordinationResult<()> {
    conn.execute("DELETE FROM meta WHERE key = ?1", params![key])?;
    Ok(())
}

fn valid_hash(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|character| character.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::cutover::{LegacyRemoteLink, LEGACY_WRITER_GATE_V1};
    use crate::coordination::work::{AcceptanceCriterion, ActionScope};
    use std::path::PathBuf;
    use tempfile::TempDir;

    const HOME: &str = "device-home";

    fn open_store() -> (TempDir, PathBuf, WorkStore) {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("coordination.sqlite");
        let store = WorkStore::open(&path).expect("open store");
        (directory, path, store)
    }

    fn begin(store: &mut WorkStore) -> CutoverStatus {
        let epoch = store
            .scheduling_authority()
            .expect("authority")
            .writer_epoch;
        store
            .cutover_begin(epoch, LEGACY_WRITER_GATE_V1)
            .expect("begin cutover")
    }

    fn import(
        store: &mut WorkStore,
        batch_id: &str,
        records: Vec<LegacyMigrationRecord>,
    ) -> MigrationImportOutcome {
        let epoch = store
            .scheduling_authority()
            .expect("authority")
            .writer_epoch;
        store
            .import_legacy(
                HOME,
                epoch,
                &LegacyMigrationBatch {
                    migration_batch_id: batch_id.to_owned(),
                    records,
                },
                Utc::now(),
            )
            .expect("import batch")
    }

    fn complete(store: &mut WorkStore) -> CutoverStatus {
        let epoch = store
            .scheduling_authority()
            .expect("authority")
            .writer_epoch;
        store.cutover_complete(epoch).expect("complete cutover")
    }

    fn mandate() -> crate::coordination::cutover::LegacyMandateEvidence {
        crate::coordination::cutover::LegacyMandateEvidence {
            original_request_hash: stable_hash(&"original request"),
            scope_evidence_hash: stable_hash(&"original scope"),
            action_scope: vec![ActionScope::Read, ActionScope::Dispatch],
            resource_scope: vec!["repo/a".into()],
            policy_version: "legacy-v1".into(),
            matched_rules: vec!["explicit-user-request".into()],
        }
    }

    fn record(id: &str, state: LegacyRecordState) -> LegacyMigrationRecord {
        LegacyMigrationRecord {
            source_record_id: id.into(),
            goal_summary: format!("legacy task {id}"),
            project_id: Some("project-1".into()),
            agent_instance: None,
            state,
            delivery: LegacyDelivery::NeverDispatched,
            adopted: false,
            remote_link: None,
            remote_task_id: None,
            dispatched_at_ms: None,
            attempts: 0,
            fail_cause: None,
            declared_write_scope: vec!["repo/a".into()],
            required_resources: vec!["repo/a".into()],
            mandate: Some(mandate()),
            terminal_evidence: None,
            acceptance: None,
        }
    }

    fn dispatched(id: &str, state: LegacyRecordState, device: &str) -> LegacyMigrationRecord {
        LegacyMigrationRecord {
            agent_instance: Some(AgentInstanceKey {
                device_id: device.into(),
                pane_id: format!("pane-{id}"),
                agent_id: "claude-code".into(),
                generation: "generation-1".into(),
                native_session_id: None,
            }),
            delivery: LegacyDelivery::MaybeDelivered,
            attempts: 1,
            dispatched_at_ms: Some(1_700_000_000_000),
            ..record(id, state)
        }
    }

    fn evidence(id: &str, kind: EvidenceKind, instance: Option<AgentInstanceKey>) -> Evidence {
        Evidence {
            evidence_id: id.into(),
            kind,
            source: "legacy-todo".into(),
            agent_instance: instance,
            observed_at: Utc::now(),
            acceptance_id: None,
            summary: "structured legacy observation".into(),
            content_hash: Some(stable_hash(&id)),
            valid: true,
        }
    }

    fn acceptance(id: &str, instance: Option<AgentInstanceKey>) -> LegacyAcceptance {
        LegacyAcceptance {
            criteria: vec![
                AcceptanceCriterion::new("test", "legacy acceptance").expect("criterion")
            ],
            artifacts: vec![],
            evidence: vec![evidence(
                &format!("ev_{id}_acceptance"),
                EvidenceKind::TestReport,
                instance,
            )],
        }
    }

    #[test]
    fn cutover_state_is_durable_and_aborts_only_before_writes() {
        let (_directory, path, mut store) = open_store();
        let initial = store.cutover_status().expect("initial status");
        assert_eq!(
            initial.snapshot,
            SchedulingAuthoritySnapshot::phase1_legacy()
        );
        assert_eq!(initial.direction, None);
        assert!(!initial.coordination_writes);

        assert!(matches!(
            store.cutover_begin(0, "legacy-without-gate"),
            Err(CoordinationError::InvalidCutover("legacy_gate_version"))
        ));
        let migrating = begin(&mut store);
        assert_eq!(migrating.snapshot.authority, SchedulingAuthority::Migrating);
        assert_eq!(migrating.snapshot.writer_epoch, 1);
        assert!(migrating.snapshot.tombstone);
        assert_eq!(migrating.direction, Some(CutoverDirection::Forward));
        drop(store);

        let mut store = WorkStore::open(&path).expect("reopen migrating store");
        assert_eq!(
            store.cutover_status().expect("durable migrating").snapshot,
            migrating.snapshot
        );
        assert!(matches!(
            store.cutover_abort(0),
            Err(CoordinationError::WorkRevisionConflict)
        ));
        let aborted = store.cutover_abort(1).expect("abort empty cutover");
        assert_eq!(aborted.snapshot.authority, SchedulingAuthority::Legacy);
        assert_eq!(aborted.snapshot.writer_epoch, 2);
        assert!(!aborted.snapshot.tombstone);

        begin(&mut store);
        let outcome = import(
            &mut store,
            "batch-abort",
            vec![record("pending", LegacyRecordState::Pending)],
        );
        assert!(!outcome.duplicate);
        assert!(matches!(
            store.cutover_abort(3),
            Err(CoordinationError::CutoverStateConflict)
        ));
        let coordination = complete(&mut store);
        assert_eq!(
            coordination.snapshot.authority,
            SchedulingAuthority::Coordination
        );
        assert!(coordination.coordination_writes);
        assert!(matches!(
            store.cutover_abort(3),
            Err(CoordinationError::CutoverStateConflict)
        ));
        drop(store);

        let store = WorkStore::open(&path).expect("reopen coordination store");
        assert_eq!(
            store
                .cutover_status()
                .expect("durable coordination")
                .snapshot,
            coordination.snapshot
        );
    }

    #[test]
    fn migration_rejects_unbound_terminal_evidence_without_releasing_occupancy() {
        let (_directory, _path, mut store) = open_store();
        begin(&mut store);
        let mut item = dispatched("unbound-terminal", LegacyRecordState::Running, HOME);
        item.terminal_evidence = Some(evidence("ev_unbound", EvidenceKind::TaskStop, None));
        let epoch = store.scheduling_authority().unwrap().writer_epoch;
        let result = store.import_legacy(
            HOME,
            epoch,
            &LegacyMigrationBatch {
                migration_batch_id: "batch-unbound".into(),
                records: vec![item],
            },
            Utc::now(),
        );
        assert!(matches!(
            result,
            Err(CoordinationError::InvalidMigration("terminal_evidence"))
        ));
        assert!(store.list_work_items(100).unwrap().is_empty());
    }

    #[test]
    fn migration_rejects_empty_acceptance_proof() {
        let (_directory, _path, mut store) = open_store();
        begin(&mut store);
        let mut item = record("empty-proof", LegacyRecordState::Done);
        let mut proof = acceptance("empty-proof", None);
        proof.evidence.clear();
        item.acceptance = Some(proof);
        let epoch = store.scheduling_authority().unwrap().writer_epoch;
        let result = store.import_legacy(
            HOME,
            epoch,
            &LegacyMigrationBatch {
                migration_batch_id: "batch-empty-proof".into(),
                records: vec![item],
            },
            Utc::now(),
        );
        assert!(matches!(
            result,
            Err(CoordinationError::InvalidMigration("acceptance"))
        ));
        assert!(store.list_work_items(100).unwrap().is_empty());
    }

    #[test]
    fn migration_delivery_markers_require_reconciliation_even_with_never_dispatched_flag() {
        for marker in ["remote_task", "dispatched_at", "running"] {
            let (_directory, path, mut store) = open_store();
            begin(&mut store);
            let mut unknown = record(marker, LegacyRecordState::Pending);
            match marker {
                "remote_task" => unknown.remote_task_id = Some("old-remote-task".into()),
                "dispatched_at" => unknown.dispatched_at_ms = Some(1_700_000_000_000),
                "running" => unknown.state = LegacyRecordState::Running,
                _ => unreachable!(),
            }
            let outcome = import(&mut store, "batch-marker", vec![unknown]);
            assert_eq!(outcome.records[0].state, "delivery_recovery", "{marker}");
            drop(store);
            let mut store = WorkStore::open(&path).unwrap();
            assert_eq!(
                store
                    .cutover_status()
                    .unwrap()
                    .reconciliation_required
                    .len(),
                1
            );
            assert!(
                matches!(
                    store.cutover_complete(1),
                    Err(CoordinationError::InvalidCutover(
                        "legacy_reconciliation_required"
                    ))
                ),
                "{marker}"
            );
        }
    }

    #[test]
    fn cutover_cannot_drop_unidentified_possible_execution_on_restart() {
        let (_dir, path, mut store) = open_store();
        begin(&mut store);
        let mut unknown = dispatched("unknown", LegacyRecordState::Running, HOME);
        unknown.agent_instance = None;
        import(&mut store, "batch-unknown", vec![unknown]);
        assert!(matches!(
            store.cutover_complete(1),
            Err(CoordinationError::InvalidCutover(
                "legacy_reconciliation_required"
            ))
        ));
        drop(store);
        let mut store = WorkStore::open(&path).unwrap();
        assert!(matches!(
            store.cutover_complete(1),
            Err(CoordinationError::InvalidCutover(
                "legacy_reconciliation_required"
            ))
        ));
        assert_eq!(
            store.scheduling_authority().unwrap().authority,
            SchedulingAuthority::Migrating
        );
        let required = store
            .cutover_status()
            .unwrap()
            .reconciliation_required
            .remove(0);
        let input = LegacyReconciliationInput {
            expected_writer_epoch: 1,
            work_item_id: required.work_item_id.clone(),
            expected_work_revision: required.work_revision,
            evidence_summary: "用户核对原执行与全部子进程均已结束".into(),
            confirmed_execution_ended: false,
        };
        assert!(store.cutover_reconcile(HOME, input.clone()).is_err());
        let mut wrong_owner = input.clone();
        wrong_owner.confirmed_execution_ended = true;
        assert!(store
            .cutover_reconcile("another-device", wrong_owner.clone())
            .is_err());
        let status = store.cutover_reconcile(HOME, wrong_owner).unwrap();
        assert!(status.reconciliation_required.is_empty());
        assert!(store
            .list_assignments(&required.work_item_id)
            .unwrap()
            .is_empty());
        assert!(store.held_claims(HOME).unwrap().is_empty());
        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM evidence WHERE source=?1",
                    params![format!("local_user:{}", required.work_item_id)],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
        assert_eq!(
            store.cutover_complete(1).unwrap().snapshot.authority,
            SchedulingAuthority::Coordination
        );
    }

    #[test]
    fn manual_migration_reconciliation_cannot_release_a_known_claim() {
        let (_dir, _path, mut store) = open_store();
        begin(&mut store);
        let result = import(
            &mut store,
            "batch-held",
            vec![dispatched("known", LegacyRecordState::Running, HOME)],
        );
        let id = &result.records[0].work_item_id;
        let item = store.work_item(id).unwrap().unwrap();
        assert!(store
            .cutover_reconcile(
                HOME,
                LegacyReconciliationInput {
                    expected_writer_epoch: 1,
                    work_item_id: id.clone(),
                    expected_work_revision: item.revision,
                    evidence_summary: "用户核对原执行与全部子进程均已结束".into(),
                    confirmed_execution_ended: true
                }
            )
            .is_err());
        assert_eq!(store.held_claims(HOME).unwrap().len(), 1);
    }

    #[test]
    fn migration_cannot_accept_unmaterialized_artifact_references() {
        let (_dir, _path, mut store) = open_store();
        begin(&mut store);
        let mut item = record("unmaterialized", LegacyRecordState::Done);
        let mut proof = acceptance("unmaterialized", None);
        proof
            .artifacts
            .push(crate::coordination::work::ArtifactRef {
                artifact_id: "artifact_missing".into(),
                kind: crate::coordination::work::ArtifactKind::TestReport,
                logical_name: None,
                revision: 1,
                content_hash: Some(stable_hash(&"missing")),
            });
        item.acceptance = Some(proof);
        let result = store.import_legacy(
            HOME,
            1,
            &LegacyMigrationBatch {
                migration_batch_id: "batch-missing".into(),
                records: vec![item],
            },
            Utc::now(),
        );
        assert!(matches!(
            result,
            Err(CoordinationError::InvalidMigration(
                "acceptance_artifact_missing"
            ))
        ));
        assert!(store.list_work_items(10).unwrap().is_empty());
    }

    #[test]
    fn migration_is_idempotent_across_restart_and_completion() {
        let (_directory, path, mut store) = open_store();
        begin(&mut store);
        let batch = LegacyMigrationBatch {
            migration_batch_id: "batch-stable".into(),
            records: vec![record("pending", LegacyRecordState::Pending)],
        };
        let first = store
            .import_legacy(HOME, 1, &batch, Utc::now())
            .expect("first import");
        assert_eq!(first.records[0].state, "managed_pending");
        drop(store);

        let mut store = WorkStore::open(&path).expect("reopen before replay");
        let replay = store
            .import_legacy(HOME, 1, &batch, Utc::now())
            .expect("replay after restart");
        assert!(replay.duplicate);
        assert_eq!(replay.records, first.records);
        complete(&mut store);
        let after_complete = store
            .import_legacy(HOME, 1, &batch, Utc::now())
            .expect("replay after completion");
        assert!(after_complete.duplicate);
        assert_eq!(store.list_work_items(10).expect("work items").len(), 1);

        let mut changed = batch.clone();
        changed.records[0].goal_summary = "changed source".into();
        assert!(matches!(
            store.import_legacy(HOME, 1, &changed, Utc::now()),
            Err(CoordinationError::MigrationConflict)
        ));
        let same_snapshot_new_id = LegacyMigrationBatch {
            migration_batch_id: "batch-regenerated".into(),
            records: batch.records,
        };
        let duplicate = store
            .import_legacy(HOME, 1, &same_snapshot_new_id, Utc::now())
            .expect("snapshot dedupe");
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.migration_batch_id, "batch-stable");
        assert_eq!(store.list_work_items(10).expect("work items").len(), 1);
    }

    #[test]
    fn possibly_delivered_legacy_claim_has_explicit_unknown_writer_scope() {
        for abstract_resources in [vec![], vec!["repo/a".into()]] {
            let (_directory, _path, mut store) = open_store();
            begin(&mut store);
            let mut source = dispatched("unknown-writer", LegacyRecordState::Running, HOME);
            source.required_resources = abstract_resources;
            source.declared_write_scope.clear();
            source.mandate = None;
            import(&mut store, "unknown-scope", vec![source]);
            let claims = store.held_claims(HOME).unwrap();
            assert_eq!(claims.len(), 1);
            assert!(
                claims[0]
                    .resource_scope
                    .overlaps(&ResourceScope::new(["/different-project/file".into()]).unwrap()),
                "missing or abstract old scope cannot prove a delivered writer is readonly"
            );
            assert_eq!(claims[0].resource_scope.resources, vec!["*"]);
        }
    }

    #[test]
    fn failed_batch_rolls_back_every_entity_and_can_retry() {
        let (_directory, _path, mut store) = open_store();
        begin(&mut store);
        let mut first = dispatched("first", LegacyRecordState::Running, HOME);
        first.terminal_evidence = Some(evidence(
            "ev_shared",
            EvidenceKind::TaskStop,
            first.agent_instance.clone(),
        ));
        let mut second = dispatched("second", LegacyRecordState::Running, HOME);
        second.terminal_evidence = Some(evidence(
            "ev_shared",
            EvidenceKind::TaskStop,
            second.agent_instance.clone(),
        ));
        let epoch = store
            .scheduling_authority()
            .expect("authority")
            .writer_epoch;
        let result = store.import_legacy(
            HOME,
            epoch,
            &LegacyMigrationBatch {
                migration_batch_id: "batch-atomic".into(),
                records: vec![first, second.clone()],
            },
            Utc::now(),
        );
        assert!(result.is_err());
        assert!(store
            .list_work_items(10)
            .expect("rolled back items")
            .is_empty());
        let batches: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM migration_batches", [], |row| {
                row.get(0)
            })
            .expect("batch count");
        assert_eq!(batches, 0);

        second.terminal_evidence = Some(evidence(
            "ev_second",
            EvidenceKind::TaskStop,
            second.agent_instance.clone(),
        ));
        let first = dispatched("first", LegacyRecordState::Running, HOME);
        let mut first = first;
        first.terminal_evidence = Some(evidence(
            "ev_shared",
            EvidenceKind::TaskStop,
            first.agent_instance.clone(),
        ));
        let outcome = import(&mut store, "batch-atomic", vec![first, second]);
        assert_eq!(outcome.records.len(), 2);
        assert_eq!(store.list_work_items(10).expect("retried items").len(), 2);
    }

    #[test]
    fn migration_matrix_preserves_uncertainty_and_never_expands_authority() {
        let (_directory, _path, mut store) = open_store();
        begin(&mut store);
        let pending = record("pending", LegacyRecordState::Pending);
        let mut ambiguous = dispatched("ambiguous", LegacyRecordState::Pending, HOME);
        ambiguous.delivery = LegacyDelivery::NeverDispatched;
        let running = dispatched("running", LegacyRecordState::Running, HOME);
        let mut adopted = dispatched("adopted", LegacyRecordState::Running, HOME);
        adopted.adopted = true;
        let mut remote = dispatched("remote", LegacyRecordState::Pending, "device-peer");
        remote.remote_link = Some(LegacyRemoteLink::Down);
        remote.remote_task_id = Some("remote-task-1".into());
        remote.attempts = 3;
        let mut failed = dispatched("failed", LegacyRecordState::SensingFailed, HOME);
        failed.fail_cause = Some("sensing_failed".into());
        let mut terminated = dispatched("terminated", LegacyRecordState::Running, HOME);
        terminated.terminal_evidence = Some(evidence(
            "ev_terminated",
            EvidenceKind::TaskStop,
            terminated.agent_instance.clone(),
        ));
        let mut completed = dispatched("completed", LegacyRecordState::Done, HOME);
        completed.terminal_evidence = Some(evidence(
            "ev_completed_terminal",
            EvidenceKind::TaskCompletion,
            completed.agent_instance.clone(),
        ));
        completed.acceptance = Some(acceptance("completed", completed.agent_instance.clone()));
        let historical = record("historical", LegacyRecordState::Done);
        let mut missing = record("missing", LegacyRecordState::Running);
        missing.delivery = LegacyDelivery::MaybeDelivered;
        missing.attempts = 1;

        let outcome = import(
            &mut store,
            "batch-matrix",
            vec![
                pending, ambiguous, running, adopted, remote, failed, terminated, completed,
                historical, missing,
            ],
        );
        assert_eq!(outcome.records.len(), 10);
        let item = |store: &WorkStore, index: usize| {
            store
                .work_item(&outcome.records[index].work_item_id)
                .expect("read item")
                .expect("item exists")
        };
        let claim = |store: &WorkStore, index: usize| {
            store
                .execution_claim(
                    outcome.records[index]
                        .claim_id
                        .as_deref()
                        .expect("claim id"),
                )
                .expect("read claim")
                .expect("claim exists")
        };

        let pending_item = item(&store, 0);
        assert_eq!(pending_item.mode, WorkItemMode::Managed);
        assert_eq!(pending_item.waiting_on, WaitingOn::Trigger);
        assert!(store
            .list_assignments(&pending_item.work_item_id)
            .expect("pending assignments")
            .is_empty());
        assert!(outcome.records[0].claim_id.is_none());

        for index in [1, 2] {
            let unknown = claim(&store, index);
            assert_eq!(unknown.occupancy, ClaimOccupancy::Held);
            assert_eq!(unknown.execution_state, ClaimExecutionState::Unknown);
            assert!(unknown.confirmed);
            assert_eq!(unknown.coordinator_epoch, 0);
        }
        let adopted_item = item(&store, 3);
        assert_eq!(adopted_item.mode, WorkItemMode::Observed);
        assert!(adopted_item.mandate_id.is_none());
        let adopted_assignments = store
            .list_assignments(&adopted_item.work_item_id)
            .expect("adopted assignments");
        assert_eq!(adopted_assignments[0].mode, AssignmentMode::Observed);
        assert_eq!(
            claim(&store, 3).execution_state,
            ClaimExecutionState::Running
        );

        let remote_item = item(&store, 4);
        let legacy = remote_item.legacy_evidence.expect("remote legacy evidence");
        assert_eq!(legacy.remote_task_id.as_deref(), Some("remote-task-1"));
        assert_eq!(legacy.remote_link.as_deref(), Some("down"));
        assert_eq!(legacy.dispatched_at_ms, Some(1_700_000_000_000));
        assert_eq!(legacy.attempt, Some(3));
        let remote_claim = claim(&store, 4);
        assert!(!remote_claim.confirmed);
        assert_eq!(remote_claim.coordinator_epoch, 1);
        assert_eq!(remote_claim.execution_state, ClaimExecutionState::Unknown);

        assert_eq!(item(&store, 5).attention, Some(Attention::Failed));
        assert_eq!(claim(&store, 5).occupancy, ClaimOccupancy::Held);
        let terminated_claim = claim(&store, 6);
        assert_eq!(terminated_claim.occupancy, ClaimOccupancy::Released);
        assert_eq!(
            terminated_claim.release_reason,
            Some(ReleaseReason::Stopped)
        );
        assert_eq!(
            store
                .list_assignments(&item(&store, 6).work_item_id)
                .expect("ended assignments")[0]
                .state,
            AssignmentState::Ended
        );

        let completed_item = item(&store, 7);
        assert_eq!(completed_item.lifecycle, WorkLifecycle::Ended);
        assert_eq!(completed_item.outcome, Some(WorkOutcome::Completed));
        assert!(completed_item.current_acceptance_id.is_some());
        assert_eq!(
            store
                .list_acceptances(&completed_item.work_item_id)
                .expect("acceptances")
                .len(),
            1
        );
        assert_eq!(
            claim(&store, 7).release_reason,
            Some(ReleaseReason::Completed)
        );
        let historical_item = item(&store, 8);
        assert_eq!(historical_item.outcome, Some(WorkOutcome::Dropped));
        assert!(historical_item.current_acceptance_id.is_none());
        let missing_item = item(&store, 9);
        assert_eq!(missing_item.mode, WorkItemMode::Observed);
        assert!(missing_item.mandate_id.is_none());
        assert!(missing_item.is_open());
        assert!(outcome.records[9].claim_id.is_none());

        let effects: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM execution_outbox_effects", [], |row| {
                row.get(0)
            })
            .expect("effect count");
        assert_eq!(effects, 0, "migration must never redispatch");
    }

    #[test]
    fn reverse_migration_requires_settlement_and_a_fresh_checkpoint() {
        let (_directory, path, mut store) = open_store();
        begin(&mut store);
        let outcome = import(
            &mut store,
            "batch-reverse",
            vec![dispatched("running", LegacyRecordState::Running, HOME)],
        );
        complete(&mut store);
        assert!(!store.cutover_status().expect("held status").reverse_ready);
        assert!(matches!(
            store.cutover_reverse_begin(1, &"0".repeat(64)),
            Err(CoordinationError::ReverseCheckpointConflict)
        ));

        let claim_id = outcome.records[0].claim_id.clone().expect("claim");
        let instance = dispatched("running", LegacyRecordState::Running, HOME).agent_instance;
        store
            .stop_work(
                HOME,
                &outcome.records[0].work_item_id,
                1,
                Some(1),
                Utc::now(),
            )
            .expect("end interrupted assignment before release");
        store
            .record_execution_evidence(&evidence(
                "ev_reverse_exit",
                EvidenceKind::ProcessExit,
                instance,
            ))
            .expect("exit evidence");
        // Stop只登记停止意图；测试夹具另以已经取得的ProcessExit证据收口执行。
        let mut assignment = store
            .list_assignments(&outcome.records[0].work_item_id)
            .unwrap()
            .remove(0);
        let previous_revision = assignment.revision;
        assignment.state = AssignmentState::Ended;
        assignment.end_reason = Some(AssignmentEndReason::Interrupted);
        assignment.ended_at = Some(Utc::now());
        assignment.revision += 1;
        store
            .update_assignment(&assignment, previous_revision)
            .unwrap();
        let claim_revision = store
            .execution_claim(&claim_id)
            .expect("read stopped claim")
            .expect("stopped claim")
            .revision;
        store
            .release_execution_claim(
                &claim_id,
                ReleaseReason::Exited,
                Some("ev_reverse_exit"),
                claim_revision,
            )
            .expect("release migrated claim");
        let status = store.cutover_status().expect("released status");
        assert!(status.reverse_ready);
        let work_item_id = outcome.records[0].work_item_id.clone();
        let assignment_id = migrated_id("as", HOME, "running");
        let timestamp = super::super::format_timestamp(Utc::now());
        for reservation_state in ["prepared", "release_requested", "unknown"] {
            let reservation_id = format!("res_reverse_{reservation_state}");
            store
                .conn
                .execute(
                    "INSERT INTO execution_reservations(
                    reservation_id, assignment_id, owner_device_id, coordinator_epoch,
                    execution_device_id, agent_instance_json, resource_scope_json,
                    request_fingerprint, state, revision, created_at
                 ) VALUES (?1, ?2, 'device-home', 1, 'device-home', '{}', '[]',
                    'reverse-test', ?3, 1, ?4)",
                    params![reservation_id, assignment_id, reservation_state, timestamp],
                )
                .expect("insert unsettled reservation");
            assert!(
                !store
                    .cutover_status()
                    .expect("reservation status")
                    .reverse_ready,
                "{reservation_state} reservation must block reverse cutover"
            );
            store
                .conn
                .execute(
                    "DELETE FROM execution_reservations WHERE reservation_id = ?1",
                    params![reservation_id],
                )
                .expect("remove reverse fixture");
        }
        assert!(
            store
                .cutover_status()
                .expect("reservation settled status")
                .reverse_ready
        );
        store.conn.execute(
            "INSERT INTO execution_outbox_effects(
                effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                mandate_revision, work_revision, payload_ref, dependency_fingerprint, state, attempt,
                not_before, created_at
             ) VALUES ('eff_reverse', 'terminal_write', ?1, ?2, NULL, 'device-home', 1,
                'device-home', 1, ?3, 2, NULL, 0, 'legacy:goal', NULL, 'pending', 0, NULL, ?4)",
            params![work_item_id, assignment_id, claim_id, timestamp],
        ).expect("insert pending effect");
        assert!(!store.cutover_status().expect("outbox status").reverse_ready);
        store
            .conn
            .execute("UPDATE execution_outbox_effects SET state = 'done'", [])
            .expect("settle effect");
        assert!(
            store
                .cutover_status()
                .expect("settled status")
                .reverse_ready
        );

        let checkpoint = store
            .cutover_status()
            .expect("checkpoint status")
            .reverse_checkpoint
            .expect("checkpoint");
        let reverse = store
            .cutover_reverse_begin(1, &checkpoint)
            .expect("begin reverse");
        assert_eq!(reverse.direction, Some(CutoverDirection::Reverse));
        assert_eq!(reverse.snapshot.writer_epoch, 2);
        drop(store);
        let mut store = WorkStore::open(&path).expect("reopen reverse store");
        assert!(matches!(
            store.cutover_complete(2),
            Err(CoordinationError::CutoverStateConflict)
        ));
        store
            .record_execution_evidence(&evidence(
                "ev_late_reconciliation",
                EvidenceKind::ExternalRef,
                None,
            ))
            .expect("late graph change");
        assert!(matches!(
            store.cutover_restore_legacy(2, &checkpoint),
            Err(CoordinationError::ReverseCheckpointConflict)
        ));
        let coordination = store
            .cutover_reverse_abort(2)
            .expect("abort reverse attempt");
        assert_eq!(
            coordination.snapshot.authority,
            SchedulingAuthority::Coordination
        );
        assert_eq!(coordination.snapshot.writer_epoch, 3);
        let fresh = coordination.reverse_checkpoint.expect("fresh checkpoint");
        let reverse = store
            .cutover_reverse_begin(3, &fresh)
            .expect("restart reverse");
        let restored = store
            .cutover_restore_legacy(reverse.snapshot.writer_epoch, &fresh)
            .expect("restore legacy");
        assert_eq!(restored.snapshot.authority, SchedulingAuthority::Legacy);
        assert_eq!(restored.snapshot.writer_epoch, 5);
        assert!(!restored.snapshot.tombstone);
        assert_eq!(store.list_work_items(10).expect("preserved work").len(), 1);
    }
}
