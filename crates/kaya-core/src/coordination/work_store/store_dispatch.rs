// 两段派发、执行 Outbox 与最终许可复验(阶段三 Task 3;spec §5.2 / §6)。

use chrono::Utc;
use rusqlite::{params, OptionalExtension, Row};

use super::store_execution::{
    read_claim_tx, reserve_execution_tx, same_instance, update_request_claim_tx, ReservationTarget,
};
use super::store_lifecycle::{begin_assignment_tx, validate_dispatch, BeginAssignmentCommand};
use super::store_work::{
    enum_text, parse_enum, parse_optional_enum, parse_optional_timestamp, read_assignment_tx,
    read_mandate_tx, read_work_item_tx,
};
use super::{
    bump_work_revision, canonical_store_timestamp, ensure_work_write_allowed, format_timestamp,
    parse_row_json, parse_row_timestamp, read_meta_u64, to_json, CoordinationError,
    CoordinationResult, WorkStore,
};
use crate::coordination::execution::{
    validate_reservation, ClaimExecutionState, DispatchOutcome, ExecutionClaim, ExecutionRequest,
    ExecutionReservation, ReservationState, ResourceScope,
};
use crate::coordination::model::Project;
use crate::coordination::outbox::{
    ExecutionGateCheckpoint, ExecutionGateFacts, ExecutionOutboxEffect, ExecutionOutboxKind,
    OutboxState,
};
use crate::coordination::source::valid_payload_ref;
use crate::coordination::work::{
    ActionScope, AssignmentEndReason, AssignmentState, Mandate, WorkItem, WorkItemMode,
    WorkLifecycle,
};

const RESERVATION_COLUMNS: &str = "reservation_id, assignment_id, owner_device_id, \
     coordinator_epoch, execution_device_id, agent_instance_json, resource_scope_json, \
     request_fingerprint, state, claim_id, execution_epoch, claim_revision, denial_code, revision, \
     created_at";
const EFFECT_COLUMNS: &str = "effect_id, kind, work_item_id, assignment_id, reservation_id, \
     owner_device_id, coordinator_epoch, execution_device_id, execution_epoch, claim_id, \
     claim_revision, mandate_revision, work_revision, payload_ref, dependency_fingerprint, state, \
     attempt, not_before, created_at";

#[derive(Debug, Clone)]
pub struct DispatchCommand {
    pub begin: BeginAssignmentCommand,
    pub reservation_id: String,
    pub reserve_effect_id: String,
    pub dispatch_effect_id: String,
    /// 本机预留必须携带 watcher 目标事实。
    pub target: Option<ReservationTarget>,
}

fn read_reservation_row(row: &Row<'_>) -> rusqlite::Result<ExecutionReservation> {
    Ok(ExecutionReservation {
        reservation_id: row.get(0)?,
        assignment_id: row.get(1)?,
        owner_device_id: row.get(2)?,
        coordinator_epoch: row.get::<_, i64>(3)?.try_into().unwrap_or(0),
        execution_device_id: row.get(4)?,
        agent_instance: parse_row_json(row, 5)?,
        resource_scope: parse_row_json(row, 6)?,
        request_fingerprint: row.get(7)?,
        state: parse_enum(row, 8)?,
        claim_id: row.get(9)?,
        execution_epoch: row
            .get::<_, Option<i64>>(10)?
            .and_then(|value| value.try_into().ok()),
        claim_revision: row
            .get::<_, Option<i64>>(11)?
            .and_then(|value| value.try_into().ok()),
        denial_code: parse_optional_enum(row, 12)?,
        revision: row.get::<_, i64>(13)?.try_into().unwrap_or(0),
        created_at: parse_row_timestamp(row, 14)?,
    })
}

fn read_effect_row(row: &Row<'_>) -> rusqlite::Result<ExecutionOutboxEffect> {
    Ok(ExecutionOutboxEffect {
        effect_id: row.get(0)?,
        kind: parse_enum(row, 1)?,
        work_item_id: row.get(2)?,
        assignment_id: row.get(3)?,
        reservation_id: row.get(4)?,
        owner_device_id: row.get(5)?,
        coordinator_epoch: row.get::<_, i64>(6)?.try_into().unwrap_or(0),
        execution_device_id: row.get(7)?,
        execution_epoch: row
            .get::<_, Option<i64>>(8)?
            .and_then(|value| value.try_into().ok()),
        claim_id: row.get(9)?,
        claim_revision: row
            .get::<_, Option<i64>>(10)?
            .and_then(|value| value.try_into().ok()),
        mandate_revision: row
            .get::<_, Option<i64>>(11)?
            .and_then(|value| value.try_into().ok()),
        work_revision: row.get::<_, i64>(12)?.try_into().unwrap_or(0),
        payload_ref: row.get(13)?,
        dependency_fingerprint: row.get(14)?,
        state: parse_enum(row, 15)?,
        attempt: row.get::<_, i64>(16)?.try_into().unwrap_or(0),
        not_before: parse_optional_timestamp(row, 17)?,
        created_at: parse_row_timestamp(row, 18)?,
    })
}

pub(super) fn dispatch_tx(
    tx: &rusqlite::Transaction<'_>,
    command: &DispatchCommand,
    cancellation_histories: &mut std::collections::HashMap<
        String,
        std::sync::Arc<crate::agents::state_registry::CancellationObservationHistory>,
    >,
    payload_override: Option<&str>,
) -> CoordinationResult<DispatchOutcome> {
    #[cfg(feature = "isolated-test")]
    crate::g2_safety_audit::record_non_pty_effect(
        crate::g2_safety_audit::NonPtyEffectKind::CoordinationDispatch,
    );
    ensure_work_write_allowed(tx)?;
    let (assignment, item) = begin_assignment_tx(tx, &command.begin)?;
    super::store_plan::check_dependencies_tx(tx, &item.work_item_id, None)?;
    if item.owner_device_id != assignment.agent_instance.device_id {
        return Err(CoordinationError::InvalidWorkEntity(
            "dispatch_target_facts",
        ));
    }
    let target = command
        .target
        .as_ref()
        .ok_or(CoordinationError::InvalidWorkEntity(
            "dispatch_target_facts",
        ))?;
    let mandate = read_mandate_tx(
        tx,
        item.mandate_id
            .as_deref()
            .ok_or(CoordinationError::InvalidWorkEntity("work_item_mandate"))?,
    )?
    .ok_or(CoordinationError::UnknownWorkEntity)?;
    if item.declared_write_scope.is_empty()
        && mandate
            .action_scope
            .iter()
            .any(|action| matches!(action, ActionScope::Edit | ActionScope::Configure))
    {
        return Err(CoordinationError::InvalidWorkEntity("unknown_write_scope"));
    }
    let project_id = item
        .project_id
        .as_deref()
        .ok_or(CoordinationError::InvalidWorkEntity("dispatch_project"))?;
    let project =
        super::read_project_with_conn(tx, project_id)?.ok_or(CoordinationError::UnknownProject)?;
    let resource_scope = execution_resource_scope(&item, &project)?;
    let fingerprint = crate::coordination::execution::request_fingerprint(
        &assignment.assignment_id,
        &item.owner_device_id,
        item.coordinator_epoch,
        &assignment.agent_instance.device_id,
        &assignment.agent_instance,
        &resource_scope,
    );
    let request = ExecutionRequest {
        reservation_id: command.reservation_id.clone(),
        owner_device_id: item.owner_device_id.clone(),
        coordinator_epoch: item.coordinator_epoch,
        assignment_id: assignment.assignment_id.clone(),
        agent_instance: assignment.agent_instance.clone(),
        resource_scope: resource_scope.clone(),
        request_fingerprint: fingerprint.clone(),
        state: ReservationState::Prepared,
        claim_id: None,
        execution_epoch: None,
        claim_revision: None,
        denial_code: None,
        received_at: command.begin.now,
        revision: 1,
    };
    let mut reservation = ExecutionReservation {
        reservation_id: command.reservation_id.clone(),
        assignment_id: assignment.assignment_id.clone(),
        owner_device_id: item.owner_device_id.clone(),
        coordinator_epoch: item.coordinator_epoch,
        execution_device_id: assignment.agent_instance.device_id.clone(),
        agent_instance: assignment.agent_instance.clone(),
        resource_scope,
        request_fingerprint: fingerprint,
        state: ReservationState::Prepared,
        claim_id: None,
        execution_epoch: None,
        claim_revision: None,
        denial_code: None,
        revision: 1,
        created_at: command.begin.now,
    };
    if let Some(code) = validate_reservation(&reservation) {
        return Err(CoordinationError::InvalidWorkEntity(code));
    }
    insert_reservation_tx(tx, &reservation)?;
    let mut reserve_effect = execution_effect(
        command.reserve_effect_id.clone(),
        ExecutionOutboxKind::ExecutionReserve,
        &item,
        &assignment,
        &reservation,
        &mandate,
        None,
        format!("execution_reservation:{}", reservation.reservation_id),
        OutboxState::Pending,
        0,
    );
    insert_effect_tx(tx, &reserve_effect)?;

    let mut assignment = assignment;
    let mut claim = None;
    {
        let outcome = reserve_execution_tx(tx, &request, target, cancellation_histories)?;
        reserve_effect.state = OutboxState::Done;
        reserve_effect.attempt = 1;
        update_effect_tx(tx, &reserve_effect)?;
        match outcome.request.state {
            ReservationState::Accepted => {
                let accepted = outcome.claim.ok_or(CoordinationError::InvalidWorkEntity(
                    "reservation_claim_missing",
                ))?;
                reservation.state = ReservationState::Accepted;
                reservation.claim_id = Some(accepted.claim_id.clone());
                reservation.execution_epoch = Some(accepted.execution_epoch);
                reservation.claim_revision = Some(accepted.revision);
                reservation.revision += 1;
                update_reservation_tx(tx, &reservation)?;
                assignment.claim_id = Some(accepted.claim_id.clone());
                assignment.revision += 1;
                update_assignment_tx(tx, &assignment)?;
                insert_effect_tx(
                    tx,
                    &execution_effect(
                        command.dispatch_effect_id.clone(),
                        ExecutionOutboxKind::TerminalWrite,
                        &item,
                        &assignment,
                        &reservation,
                        &mandate,
                        Some(&accepted),
                        payload_override
                            .map(str::to_owned)
                            .unwrap_or_else(|| work_payload_ref(&item.work_item_id)),
                        OutboxState::Pending,
                        0,
                    ),
                )?;
                claim = Some(accepted);
            }
            ReservationState::Denied => {
                reservation.state = ReservationState::Denied;
                reservation.denial_code = outcome.request.denial_code;
                reservation.revision += 1;
                update_reservation_tx(tx, &reservation)?;
                assignment.state = AssignmentState::Ended;
                assignment.ended_at = Some(command.begin.now);
                assignment.end_reason = Some(AssignmentEndReason::Failed);
                assignment.revision += 1;
                update_assignment_tx(tx, &assignment)?;
                reservation_denied_work_tx(tx, &item.work_item_id)?;
            }
            _ => {
                return Err(CoordinationError::InvalidWorkEntity(
                    "reservation_result_state",
                ));
            }
        }
    }
    let item =
        read_work_item_tx(tx, &item.work_item_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
    bump_work_revision(tx)?;
    Ok(DispatchOutcome {
        assignment,
        work_item: item,
        reservation,
        claim,
    })
}

impl WorkStore {
    pub fn dispatch(&mut self, command: &DispatchCommand) -> CoordinationResult<DispatchOutcome> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous = self
            .cancellation_histories
            .keys()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let outcome = dispatch_tx(&tx, command, &mut self.cancellation_histories, None);
        let result = outcome.and_then(|outcome| {
            tx.commit()?;
            Ok(outcome)
        });
        if result.is_err() {
            self.cancellation_histories
                .retain(|id, _| previous.contains(id));
        }
        result
    }

    pub fn execution_reservation(
        &self,
        reservation_id: &str,
    ) -> CoordinationResult<Option<ExecutionReservation>> {
        read_reservation_tx(&self.conn, reservation_id)
    }

    pub fn execution_effect(
        &self,
        effect_id: &str,
    ) -> CoordinationResult<Option<ExecutionOutboxEffect>> {
        read_effect_tx(&self.conn, effect_id)
    }

    pub fn list_execution_effects(
        &self,
        work_item_id: Option<&str>,
    ) -> CoordinationResult<Vec<ExecutionOutboxEffect>> {
        let mut sql = format!(
            "SELECT {EFFECT_COLUMNS} FROM execution_outbox_effects \
             WHERE kind IN ('execution_reserve', 'terminal_write', 'runtime_config')"
        );
        if work_item_id.is_some() {
            sql.push_str(" AND work_item_id = ?1");
        }
        sql.push_str(" ORDER BY created_at, effect_id");
        let mut statement = self.conn.prepare(&sql)?;
        let rows = match work_item_id {
            Some(work_item_id) => statement
                .query_map(params![work_item_id], read_effect_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => statement
                .query_map([], read_effect_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(rows)
    }

    /// 仅返回当前设备可自动 drain 的本机待投递 `terminal_write` Effect；
    /// 历史 `ambiguous` `execution_reserve`、跨机/外机记录与未到期 `not_before`
    /// 一律在 `LIMIT` 之前于 SQL 层排除，避免饿死本机自动排空。
    pub fn list_drainable_execution_effects_for_device(
        &self,
        device_id: &str,
        now: chrono::DateTime<Utc>,
        limit: usize,
    ) -> CoordinationResult<Vec<ExecutionOutboxEffect>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT {EFFECT_COLUMNS}
             FROM execution_outbox_effects
             WHERE state = 'pending'
               AND kind = 'terminal_write'
               AND owner_device_id = ?1
               AND execution_device_id = ?1
               AND (not_before IS NULL OR not_before <= ?2)
             ORDER BY created_at ASC, effect_id ASC
             LIMIT ?3"
        );
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement
            .query_map(
                params![device_id, format_timestamp(now), limit_i64],
                read_effect_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// 仅供跨 crate 集成测试在单事务内批量注入历史 outbox 与 held Claim 夹具，不暴露到生产构建。
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn seed_execution_outbox_and_claims_for_test(
        &mut self,
        effects: &[ExecutionOutboxEffect],
        claims: &[ExecutionClaim],
    ) -> CoordinationResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for claim in claims {
            tx.execute(
                "INSERT INTO execution_claims(
                    claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                    coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                    agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                    execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                    created_at, released_at, revision
                 ) VALUES (
                    ?1, ?2, ?3, ?4,
                    ?5, ?6, ?7, ?8,
                    ?9, ?10, ?11, ?12, ?13,
                    ?14, ?15, ?16, ?17, ?18,
                    ?19, ?20, ?21
                 )",
                params![
                    claim.claim_id,
                    claim.reservation_id,
                    claim.current_assignment_id,
                    claim.coordinator_device_id,
                    claim.coordinator_epoch as i64,
                    claim.execution_device_id,
                    claim.execution_epoch as i64,
                    to_json(&claim.agent_instance)?,
                    claim.agent_instance.device_id,
                    claim.agent_instance.pane_id,
                    claim.agent_instance.agent_id,
                    claim.agent_instance.generation,
                    to_json(&claim.resource_scope)?,
                    enum_text(&claim.execution_state)?,
                    enum_text(&claim.occupancy)?,
                    i64::from(claim.confirmed),
                    claim
                        .release_reason
                        .map(|reason| enum_text(&reason))
                        .transpose()?,
                    claim.release_evidence_id,
                    format_timestamp(claim.created_at),
                    claim.released_at.map(format_timestamp),
                    claim.revision as i64,
                ],
            )?;
        }
        for effect in effects {
            tx.execute(
                "INSERT INTO execution_outbox_effects(
                    effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                    coordinator_epoch, execution_device_id, execution_epoch, claim_id,
                    claim_revision, mandate_revision, work_revision, payload_ref,
                    dependency_fingerprint, state, attempt, not_before, created_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6,
                    ?7, ?8, ?9, ?10,
                    ?11, ?12, ?13, ?14,
                    ?15, ?16, ?17, ?18, ?19
                 )",
                params![
                    effect.effect_id,
                    enum_text(&effect.kind)?,
                    effect.work_item_id,
                    effect.assignment_id,
                    effect.reservation_id,
                    effect.owner_device_id,
                    effect.coordinator_epoch as i64,
                    effect.execution_device_id,
                    effect.execution_epoch.map(|value| value as i64),
                    effect.claim_id,
                    effect.claim_revision.map(|value| value as i64),
                    effect.mandate_revision.map(|value| value as i64),
                    effect.work_revision as i64,
                    effect.payload_ref,
                    effect.dependency_fingerprint,
                    enum_text(&effect.state)?,
                    effect.attempt as i64,
                    effect.not_before.map(format_timestamp),
                    format_timestamp(effect.created_at),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 追加投递状态独立于原任务生命周期；未结算 ambiguous 优先，否则取最新输入。
    pub(crate) fn owner_input_state(
        &self,
        work_item_id: &str,
    ) -> CoordinationResult<Option<crate::coordination::work_view::OwnerInputState>> {
        use crate::coordination::work_view::OwnerInputState;
        let state: Option<(String,String,Option<String>)> = self
            .conn
            .query_row(
                "SELECT e.state,e.kind,r.state FROM execution_outbox_effects e LEFT JOIN execution_reservations r ON r.reservation_id=e.reservation_id WHERE e.work_item_id=?1 AND e.payload_ref GLOB 'owner_input:*' ORDER BY (e.state='ambiguous') DESC,e.rowid DESC LIMIT 1",
                params![work_item_id],
                |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
            )
            .optional()?;
        state
            .map(|(state, kind, reservation)| match state.as_str() {
                "done" if kind == "execution_reserve" => {
                    // reserve只确认占用；被fence且没有派生Send时本次输入已失败。
                    // 正常派生Send的rowid更晚，会按其真实投递状态显示。
                    Ok(
                        if matches!(
                            reservation.as_deref(),
                            Some("denied" | "release_requested" | "released" | "unknown")
                        ) {
                            OwnerInputState::Failed
                        } else {
                            OwnerInputState::Queued
                        },
                    )
                }
                "pending" | "executing" => Ok(OwnerInputState::Queued),
                "done" => Ok(OwnerInputState::Delivered),
                "dropped" => Ok(OwnerInputState::Failed),
                "ambiguous" => Ok(OwnerInputState::Ambiguous),
                _ => Err(CoordinationError::InvalidWorkEntity("effect_state")),
            })
            .transpose()
    }

    pub fn claim_execution_effect(
        &mut self,
        effect_id: &str,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let candidate =
            read_effect_tx(&tx, effect_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if candidate
            .payload_ref
            .starts_with(crate::coordination::owner_input::OWNER_INPUT_PREFIX)
        {
            super::store_router::ensure_owner_fifo_head(&tx, &candidate)?;
        }
        let changed = tx.execute(
            "UPDATE execution_outbox_effects SET state = 'executing', attempt = attempt + 1 \
             WHERE effect_id = ?1 AND state = 'pending' \
             AND (not_before IS NULL OR not_before <= ?2)",
            params![effect_id, format_timestamp(Utc::now())],
        )?;
        if changed != 1 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let effect = read_effect_tx(&tx, effect_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        tx.commit()?;
        Ok(effect)
    }

    pub fn finish_execution_effect(
        &mut self,
        effect_id: &str,
        expected_attempt: u32,
        state: OutboxState,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        if !matches!(
            state,
            OutboxState::Done | OutboxState::Ambiguous | OutboxState::Dropped
        ) {
            return Err(CoordinationError::InvalidWorkEntity("effect_finish_state"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE execution_outbox_effects SET state = ?1 WHERE effect_id = ?2 \
             AND state = 'executing' AND attempt = ?3",
            params![enum_text(&state)?, effect_id, expected_attempt as i64],
        )?;
        if changed != 1 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let effect = read_effect_tx(&tx, effect_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if effect
            .payload_ref
            .starts_with(crate::coordination::owner_input::OWNER_INPUT_PREFIX)
        {
            bump_work_revision(&tx)?;
        }
        tx.commit()?;
        Ok(effect)
    }

    pub fn settle_ambiguous_execution_effect(
        &mut self,
        effect_id: &str,
        expected_attempt: u32,
        state: OutboxState,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        if !matches!(state, OutboxState::Done | OutboxState::Dropped) {
            return Err(CoordinationError::InvalidWorkEntity("effect_settle_state"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE execution_outbox_effects SET state = ?1 WHERE effect_id = ?2 \
             AND state = 'ambiguous' AND attempt = ?3",
            params![enum_text(&state)?, effect_id, expected_attempt as i64],
        )?;
        if changed != 1 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let effect = read_effect_tx(&tx, effect_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if effect
            .payload_ref
            .starts_with(crate::coordination::owner_input::OWNER_INPUT_PREFIX)
        {
            bump_work_revision(&tx)?;
        }
        tx.commit()?;
        Ok(effect)
    }

    pub fn recover_execution_outbox(&mut self) -> CoordinationResult<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let owner_changed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM execution_outbox_effects WHERE state='executing' \
             AND payload_ref GLOB 'owner_input:*')",
            [],
            |row| row.get(0),
        )?;
        let changed = tx.execute(
            "UPDATE execution_outbox_effects SET state = 'ambiguous' WHERE state = 'executing'",
            [],
        )?;
        if owner_changed {
            bump_work_revision(&tx)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn check_execution_gate(
        &self,
        effect_id: &str,
        _checkpoint: ExecutionGateCheckpoint,
        facts: &ExecutionGateFacts,
    ) -> CoordinationResult<()> {
        let effect =
            read_effect_tx(&self.conn, effect_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if effect.state != OutboxState::Executing {
            return Err(CoordinationError::InvalidWorkEntity("gate_effect_state"));
        }
        let item = read_work_item_tx(&self.conn, &effect.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        let mandate = read_mandate_tx(
            &self.conn,
            item.mandate_id
                .as_deref()
                .ok_or(CoordinationError::InvalidWorkEntity("work_item_mandate"))?,
        )?
        .ok_or(CoordinationError::UnknownWorkEntity)?;
        let assignment_id = effect
            .assignment_id
            .as_deref()
            .ok_or(CoordinationError::InvalidWorkEntity("gate_assignment"))?;
        let assignment = read_assignment_tx(&self.conn, assignment_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        self.check_speculation_scope(&item)?;
        validate_common_permit(&self.conn, &effect, &item, &mandate, &assignment, facts)?;
        let reservation = read_reservation_tx(
            &self.conn,
            effect
                .reservation_id
                .as_deref()
                .ok_or(CoordinationError::InvalidWorkEntity("gate_reservation"))?,
        )?
        .ok_or(CoordinationError::UnknownWorkEntity)?;
        if effect.kind == ExecutionOutboxKind::ExecutionReserve {
            if reservation.state != ReservationState::Prepared {
                return Err(CoordinationError::InvalidWorkEntity(
                    "gate_reservation_state",
                ));
            }
            return Ok(());
        }
        if reservation.state != ReservationState::Accepted {
            return Err(CoordinationError::InvalidWorkEntity(
                "gate_reservation_state",
            ));
        }
        let claim = read_claim_tx(
            &self.conn,
            effect
                .claim_id
                .as_deref()
                .ok_or(CoordinationError::InvalidWorkEntity("gate_claim"))?,
        )?
        .ok_or(CoordinationError::UnknownWorkEntity)?;
        let owner_state = crate::coordination::owner_input::parse_owner_input_ref(
            &effect.payload_ref,
        )
        .map(|(mode, _)| match mode {
            crate::coordination::owner_input::OwnerContinuationMode::AppendExisting => {
                ClaimExecutionState::Running
            }
            crate::coordination::owner_input::OwnerContinuationMode::ResumeNewExecution => {
                ClaimExecutionState::Reserved
            }
        });
        if owner_state.is_some_and(|expected| claim.execution_state != expected)
            || !claim.is_held()
            || !claim.confirmed
            || claim.execution_state == ClaimExecutionState::StopRequested
            || claim.execution_state == ClaimExecutionState::Stopping
            || claim.execution_state == ClaimExecutionState::Stopped
            || claim.execution_state == ClaimExecutionState::Unknown
            || Some(claim.claim_id.as_str()) != assignment.claim_id.as_deref()
            || claim.current_assignment_id != assignment.assignment_id
            || claim.execution_device_id != reservation.execution_device_id
            || Some(claim.execution_epoch) != effect.execution_epoch
            || Some(claim.revision) != effect.claim_revision
            || Some(claim.claim_id.as_str()) != reservation.claim_id.as_deref()
            || Some(claim.revision) != reservation.claim_revision
            || !same_instance(&claim.agent_instance, &assignment.agent_instance)
        {
            return Err(CoordinationError::InvalidWorkEntity("gate_claim_permit"));
        }
        let project_id = item
            .project_id
            .as_deref()
            .ok_or(CoordinationError::InvalidWorkEntity("dispatch_project"))?;
        let project = super::read_project_with_conn(&self.conn, project_id)?
            .ok_or(CoordinationError::UnknownProject)?;
        let expected_scope = execution_resource_scope(&item, &project)?;
        if claim.resource_scope != expected_scope {
            return Err(CoordinationError::InvalidWorkEntity("gate_resource_scope"));
        }
        super::store_execution::check_held_resource_conflicts(&self.conn, &claim)?;
        Ok(())
    }
}

// 拒绝证明本次未投递；保留失败历史，但允许下一轮按现有授权重新预留。
fn reservation_denied_work_tx(
    conn: &rusqlite::Connection,
    work_item_id: &str,
) -> CoordinationResult<()> {
    conn.execute("UPDATE work_items SET waiting_on='worker',attention='blocked',revision=revision+1,updated_at=?1 WHERE work_item_id=?2 AND lifecycle='open' AND waiting_on='delivery'", params![format_timestamp(Utc::now()), work_item_id])?;
    Ok(())
}

pub(super) fn fence_stopped_work_tx(
    tx: &rusqlite::Transaction<'_>,
    work_item_id: &str,
) -> CoordinationResult<()> {
    let reservations = reservations_for_work(tx, work_item_id)?;
    for mut reservation in reservations {
        match reservation.state {
            ReservationState::Prepared => {
                let reserve = reserve_effect_for_reservation(tx, &reservation.reservation_id)?;
                let next = match reserve.as_ref().map(|effect| effect.state) {
                    Some(OutboxState::Pending) | Some(OutboxState::Dropped) => {
                        if let Some(effect) = reserve {
                            tx.execute(
                                "UPDATE execution_outbox_effects SET state = 'dropped' \
                                 WHERE effect_id = ?1 AND state = 'pending'",
                                params![effect.effect_id],
                            )?;
                        }
                        ReservationState::Released
                    }
                    _ => ReservationState::Unknown,
                };
                reservation.state = next;
                reservation.revision += 1;
                update_reservation_tx(tx, &reservation)?;
            }
            ReservationState::Accepted => {
                reservation.state = ReservationState::ReleaseRequested;
                reservation.revision += 1;
                update_reservation_tx(tx, &reservation)?;
            }
            ReservationState::Denied
            | ReservationState::ReleaseRequested
            | ReservationState::Released
            | ReservationState::Unknown => {}
        }
    }
    tx.execute(
        "UPDATE execution_outbox_effects SET state = 'dropped' \
         WHERE work_item_id = ?1 AND state = 'pending'",
        params![work_item_id],
    )?;
    let claim_ids = assignment_claim_ids(tx, work_item_id)?;
    for claim_id in claim_ids {
        tx.execute(
            "UPDATE execution_claims SET execution_state = 'stop_requested', \
             revision = revision + 1 WHERE claim_id = ?1 AND occupancy = 'held' AND execution_state!='unknown'",
            params![claim_id],
        )?;
        if let Some(claim) = read_claim_tx(tx, &claim_id)? {
            if claim.execution_state == ClaimExecutionState::StopRequested {
                update_request_claim_tx(tx, &claim, ReservationState::ReleaseRequested)?;
            }
        }
    }
    Ok(())
}

fn validate_common_permit(
    conn: &rusqlite::Connection,
    effect: &ExecutionOutboxEffect,
    item: &WorkItem,
    mandate: &Mandate,
    assignment: &crate::coordination::work::Assignment,
    facts: &ExecutionGateFacts,
) -> CoordinationResult<()> {
    if item.mode != WorkItemMode::Managed
        || item.lifecycle != WorkLifecycle::Open
        || item.owner_device_id != effect.owner_device_id
        || item.revision != effect.work_revision
        || item.coordinator_epoch != effect.coordinator_epoch
        || item.coordinator_epoch != read_meta_u64(conn, "task_scheduling_writer_epoch")?
        || mandate.revision != effect.mandate_revision.unwrap_or(0)
        || !mandate.status.is_active()
        || assignment.state == AssignmentState::Ended
    {
        return Err(CoordinationError::InvalidWorkEntity("gate_work_permit"));
    }
    if item.declared_write_scope.is_empty()
        && mandate
            .action_scope
            .iter()
            .any(|action| matches!(action, ActionScope::Edit | ActionScope::Configure))
    {
        return Err(CoordinationError::InvalidWorkEntity("unknown_write_scope"));
    }
    let dependency_view = super::store_plan::dependency_view(conn, &item.work_item_id)?;
    if !dependency_view.specs.is_empty() && effect.dependency_fingerprint.is_none() {
        return Err(CoordinationError::InvalidWorkEntity(
            "dependency_unresolved",
        ));
    }
    super::store_plan::check_dependencies_tx(
        conn,
        &item.work_item_id,
        effect.dependency_fingerprint.as_deref(),
    )?;
    if mandate.policy_version != super::store_proactivity::current_policy(conn)?.policy_version {
        return Err(CoordinationError::InvalidWorkEntity("policy_stale"));
    }
    validate_dispatch(conn, item, mandate, &assignment.agent_instance)?;
    if !facts.coding_enabled
        || !facts.tab_grant_valid
        || !facts.capabilities_valid
        || !facts.target_alive
        || facts.target_generation.as_deref() != Some(assignment.agent_instance.generation.as_str())
    {
        return Err(CoordinationError::InvalidWorkEntity("gate_runtime_permit"));
    }
    let expected_payload = if effect.kind == ExecutionOutboxKind::ExecutionReserve {
        format!(
            "execution_reservation:{}",
            effect.reservation_id.as_deref().unwrap_or_default()
        )
    } else {
        work_payload_ref(&item.work_item_id)
    };
    if effect
        .payload_ref
        .starts_with(crate::coordination::owner_input::OWNER_INPUT_PREFIX)
    {
        super::store_router::validate_owner_input_effect(conn, effect, assignment)?;
    } else if effect.payload_ref != expected_payload {
        return Err(CoordinationError::InvalidWorkEntity("gate_payload"));
    }
    Ok(())
}

pub(super) fn execution_resource_scope(
    item: &WorkItem,
    project: &Project,
) -> CoordinationResult<ResourceScope> {
    if item.declared_write_scope.is_empty() && item.required_resources.is_empty() {
        return ResourceScope::new(Vec::<String>::new())
            .ok_or(CoordinationError::InvalidWorkEntity("resource_scope"));
    }
    let mut resources = Vec::new();
    for scope in &item.declared_write_scope {
        resources.push(normalize_write_scope(&project.canonical_root, scope)?);
    }
    resources.extend(
        item.required_resources
            .iter()
            .map(|resource| format!("name:{resource}")),
    );
    ResourceScope::new(resources).ok_or(CoordinationError::InvalidWorkEntity("resource_scope"))
}

pub(crate) fn normalize_write_scope(project_root: &str, scope: &str) -> CoordinationResult<String> {
    let root = normalize_path(project_root)?;
    let scope = scope.replace('\\', "/");
    if scope.split('/').any(|component| component == "..") {
        return Err(CoordinationError::InvalidWorkEntity("write_scope_escape"));
    }
    let is_absolute = scope.starts_with('/')
        || scope
            .split('/')
            .next()
            .is_some_and(|component| component.ends_with(':'));
    let combined = if is_absolute {
        normalize_path(&scope)?
    } else {
        normalize_path(&format!("{root}/{scope}"))?
    };
    if combined != root && !combined.starts_with(&format!("{root}/")) {
        return Err(CoordinationError::InvalidWorkEntity("write_scope_escape"));
    }
    // 用实际存在的最近祖先解析symlink；新文件保留尚不存在的后缀。
    // 目录丢失/悬空链接/越界一律拒绝，不能把词法别名当隔离资源。
    let canonical_root = std::fs::canonicalize(project_root)
        .map_err(|_| CoordinationError::InvalidWorkEntity("write_scope_root"))?;
    if !canonical_root.is_dir() {
        return Err(CoordinationError::InvalidWorkEntity("write_scope_root"));
    }
    // canonical_root 保留 Windows 的原生 verbatim 前缀。比较用的 C:/... / UNC
    // 字符串不得再当作原生路径；尤其不能向 \\?\ 路径拼入正斜杠。
    let relative = if combined == root {
        ""
    } else {
        combined
            .strip_prefix(&format!("{root}/"))
            .ok_or(CoordinationError::InvalidWorkEntity("write_scope_escape"))?
    };
    let mut ancestor = canonical_root.clone();
    for part in relative.split('/').filter(|part| !part.is_empty()) {
        #[cfg(windows)]
        validate_windows_scope_component(part)?;
        let mut components = std::path::Path::new(part).components();
        if !matches!(components.next(), Some(std::path::Component::Normal(_)))
            || components.next().is_some()
        {
            return Err(CoordinationError::InvalidWorkEntity("write_scope_escape"));
        }
        ancestor.push(part);
    }
    let mut suffix = Vec::new();
    loop {
        match std::fs::symlink_metadata(&ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor
                    .file_name()
                    .ok_or(CoordinationError::InvalidWorkEntity("write_scope_root"))?
                    .to_os_string();
                suffix.push(name);
                if !ancestor.pop() {
                    return Err(CoordinationError::InvalidWorkEntity("write_scope_root"));
                }
            }
            Err(_) => return Err(CoordinationError::InvalidWorkEntity("write_scope_root")),
        }
    }
    let mut resolved = std::fs::canonicalize(&ancestor)
        .map_err(|_| CoordinationError::InvalidWorkEntity("write_scope_root"))?;
    if !suffix.is_empty() && !resolved.is_dir() {
        return Err(CoordinationError::InvalidWorkEntity("write_scope_root"));
    }
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    if !resolved.starts_with(&canonical_root) {
        return Err(CoordinationError::InvalidWorkEntity("write_scope_escape"));
    }
    let rendered = resolved
        .to_str()
        .ok_or(CoordinationError::InvalidWorkEntity("write_scope_root"))?;
    normalize_path(rendered)
}

#[cfg(any(windows, test))]
fn validate_windows_scope_component(part: &str) -> CoordinationResult<()> {
    if part.contains(':') {
        // ADS 不是独立的普通路径资源，不能借 file:stream 绕过同文件占用。
        return Err(CoordinationError::InvalidWorkEntity("write_scope_escape"));
    }
    // 普通 Win32 路径会裁掉尾点 / U+0020；不能把 verbatim 下的拼写
    // 登记为另一个普通资源，也不能静默改写用户声明的范围。
    if part.ends_with('.') || part.ends_with(' ') {
        return Err(CoordinationError::InvalidWorkEntity("write_scope_escape"));
    }
    Ok(())
}

fn normalize_path(value: &str) -> CoordinationResult<String> {
    let mut parts = Vec::new();
    let normalized = crate::coordination::execution::resource_path_spelling(value);
    if normalized.starts_with("//?/") || normalized.starts_with("//./") {
        return Err(CoordinationError::InvalidWorkEntity("write_scope_root"));
    }
    let unc = normalized.starts_with("//");
    for component in normalized.split('/') {
        match component {
            "" | "." => {}
            ".." => return Err(CoordinationError::InvalidWorkEntity("write_scope_escape")),
            component => parts.push(component),
        }
    }
    if parts.is_empty() || (unc && parts.len() < 2) {
        return Err(CoordinationError::InvalidWorkEntity("write_scope_root"));
    }
    let prefix = if unc {
        "//"
    } else if parts[0].ends_with(':') {
        ""
    } else {
        "/"
    };
    Ok(format!("{prefix}{}", parts.join("/")))
}

fn work_payload_ref(work_item_id: &str) -> String {
    format!("work_item:{work_item_id}/goal_summary")
}

pub(super) fn execution_effect(
    effect_id: String,
    kind: ExecutionOutboxKind,
    item: &WorkItem,
    assignment: &crate::coordination::work::Assignment,
    reservation: &ExecutionReservation,
    mandate: &Mandate,
    claim: Option<&ExecutionClaim>,
    payload_ref: String,
    state: OutboxState,
    attempt: u32,
) -> ExecutionOutboxEffect {
    ExecutionOutboxEffect {
        effect_id,
        kind,
        work_item_id: item.work_item_id.clone(),
        assignment_id: Some(assignment.assignment_id.clone()),
        reservation_id: Some(reservation.reservation_id.clone()),
        owner_device_id: item.owner_device_id.clone(),
        coordinator_epoch: item.coordinator_epoch,
        execution_device_id: Some(reservation.execution_device_id.clone()),
        execution_epoch: claim.map(|claim| claim.execution_epoch),
        claim_id: claim.map(|claim| claim.claim_id.clone()),
        claim_revision: claim.map(|claim| claim.revision),
        mandate_revision: Some(mandate.revision),
        work_revision: item.revision,
        payload_ref,
        dependency_fingerprint: None,
        state,
        attempt,
        not_before: None,
        created_at: canonical_store_timestamp(assignment.started_at),
    }
}

pub(super) fn insert_reservation_tx(
    tx: &rusqlite::Transaction<'_>,
    reservation: &ExecutionReservation,
) -> CoordinationResult<()> {
    tx.execute(
        "INSERT INTO execution_reservations(reservation_id, assignment_id, owner_device_id, \
         coordinator_epoch, execution_device_id, agent_instance_json, resource_scope_json, \
         request_fingerprint, state, claim_id, execution_epoch, claim_revision, denial_code, \
         revision, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, \
         ?14, ?15)",
        params![
            reservation.reservation_id,
            reservation.assignment_id,
            reservation.owner_device_id,
            reservation.coordinator_epoch as i64,
            reservation.execution_device_id,
            to_json(&reservation.agent_instance)?,
            to_json(&reservation.resource_scope)?,
            reservation.request_fingerprint,
            enum_text(&reservation.state)?,
            reservation.claim_id,
            reservation.execution_epoch.map(|value| value as i64),
            reservation.claim_revision.map(|value| value as i64),
            reservation
                .denial_code
                .map(|code| enum_text(&code))
                .transpose()?,
            reservation.revision as i64,
            format_timestamp(reservation.created_at),
        ],
    )?;
    Ok(())
}

fn update_reservation_tx(
    tx: &rusqlite::Transaction<'_>,
    reservation: &ExecutionReservation,
) -> CoordinationResult<()> {
    if let Some(code) = validate_reservation(reservation) {
        return Err(CoordinationError::InvalidWorkEntity(code));
    }
    let changed = tx.execute(
        "UPDATE execution_reservations SET state = ?1, claim_id = ?2, execution_epoch = ?3, \
         claim_revision = ?4, denial_code = ?5, revision = ?6 \
         WHERE reservation_id = ?7 AND revision = ?8",
        params![
            enum_text(&reservation.state)?,
            reservation.claim_id,
            reservation.execution_epoch.map(|value| value as i64),
            reservation.claim_revision.map(|value| value as i64),
            reservation
                .denial_code
                .map(|code| enum_text(&code))
                .transpose()?,
            reservation.revision as i64,
            reservation.reservation_id,
            (reservation.revision - 1) as i64,
        ],
    )?;
    if changed != 1 {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    Ok(())
}

fn update_assignment_tx(
    tx: &rusqlite::Transaction<'_>,
    assignment: &crate::coordination::work::Assignment,
) -> CoordinationResult<()> {
    if let Some(code) = crate::coordination::work::validate_assignment(assignment) {
        return Err(CoordinationError::InvalidWorkEntity(code));
    }
    let changed = tx.execute(
        "UPDATE assignments SET state = ?1, claim_id = ?2, ended_at = ?3, end_reason = ?4, \
         revision = ?5 WHERE assignment_id = ?6 AND revision = ?7",
        params![
            enum_text(&assignment.state)?,
            assignment.claim_id,
            assignment.ended_at.map(format_timestamp),
            assignment
                .end_reason
                .map(|reason| enum_text(&reason))
                .transpose()?,
            assignment.revision as i64,
            assignment.assignment_id,
            (assignment.revision - 1) as i64,
        ],
    )?;
    if changed != 1 {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    Ok(())
}

pub(super) fn insert_effect_tx(
    tx: &rusqlite::Transaction<'_>,
    effect: &ExecutionOutboxEffect,
) -> CoordinationResult<()> {
    if !valid_payload_ref(&effect.payload_ref) {
        return Err(CoordinationError::InvalidWorkEntity("effect_payload_ref"));
    }
    let mut effect = effect.clone();
    let item =
        read_work_item_tx(tx, &effect.work_item_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
    if item.plan_id.is_some() {
        effect.dependency_fingerprint = Some(super::store_plan::check_dependencies_tx(
            tx,
            &effect.work_item_id,
            None,
        )?);
    }
    tx.execute(
        "INSERT INTO execution_outbox_effects(effect_id, kind, work_item_id, assignment_id, \
         reservation_id, owner_device_id, coordinator_epoch, execution_device_id, execution_epoch, \
         claim_id, claim_revision, mandate_revision, work_revision, payload_ref, \
         dependency_fingerprint, state, attempt, not_before, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            effect.effect_id,
            enum_text(&effect.kind)?,
            effect.work_item_id,
            effect.assignment_id,
            effect.reservation_id,
            effect.owner_device_id,
            effect.coordinator_epoch as i64,
            effect.execution_device_id,
            effect.execution_epoch.map(|value| value as i64),
            effect.claim_id,
            effect.claim_revision.map(|value| value as i64),
            effect.mandate_revision.map(|value| value as i64),
            effect.work_revision as i64,
            effect.payload_ref,
            effect.dependency_fingerprint,
            enum_text(&effect.state)?,
            effect.attempt as i64,
            effect.not_before.map(format_timestamp),
            format_timestamp(effect.created_at),
        ],
    )?;
    Ok(())
}

fn update_effect_tx(
    tx: &rusqlite::Transaction<'_>,
    effect: &ExecutionOutboxEffect,
) -> CoordinationResult<()> {
    let changed = tx.execute(
        "UPDATE execution_outbox_effects SET state = ?1, attempt = ?2 WHERE effect_id = ?3",
        params![
            enum_text(&effect.state)?,
            effect.attempt as i64,
            effect.effect_id
        ],
    )?;
    if changed != 1 {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    Ok(())
}

pub(super) fn read_reservation_tx(
    conn: &rusqlite::Connection,
    reservation_id: &str,
) -> CoordinationResult<Option<ExecutionReservation>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {RESERVATION_COLUMNS} FROM execution_reservations WHERE reservation_id = ?1"
        ))?
        .query_row(params![reservation_id], read_reservation_row)
        .optional()?)
}

pub(super) fn read_effect_tx(
    conn: &rusqlite::Connection,
    effect_id: &str,
) -> CoordinationResult<Option<ExecutionOutboxEffect>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {EFFECT_COLUMNS} FROM execution_outbox_effects \
             WHERE effect_id = ?1 AND kind IN ('execution_reserve', 'terminal_write', 'runtime_config')"
        ))?
        .query_row(params![effect_id], read_effect_row)
        .optional()?)
}

fn reserve_effect_for_reservation(
    conn: &rusqlite::Connection,
    reservation_id: &str,
) -> CoordinationResult<Option<ExecutionOutboxEffect>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {EFFECT_COLUMNS} FROM execution_outbox_effects \
             WHERE reservation_id = ?1 AND kind = 'execution_reserve'"
        ))?
        .query_row(params![reservation_id], read_effect_row)
        .optional()?)
}

fn reservations_for_work(
    conn: &rusqlite::Connection,
    work_item_id: &str,
) -> CoordinationResult<Vec<ExecutionReservation>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {RESERVATION_COLUMNS} FROM execution_reservations \
         WHERE assignment_id IN (SELECT assignment_id FROM assignments WHERE work_item_id = ?1)"
    ))?;
    let ids = statement
        .query_map(params![work_item_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ids.into_iter()
        .map(|id| read_reservation_tx(conn, &id)?.ok_or(CoordinationError::UnknownWorkEntity))
        .collect()
}

fn assignment_claim_ids(
    conn: &rusqlite::Connection,
    work_item_id: &str,
) -> CoordinationResult<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT c.claim_id FROM execution_claims c JOIN assignments a \
         ON a.assignment_id = c.current_assignment_id WHERE a.work_item_id = ?1 \
         AND c.occupancy = 'held'",
    )?;
    let rows = statement
        .query_map(params![work_item_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

impl super::WorkStoreHandle {
    pub async fn list_drainable_execution_effects_for_device(
        &self,
        device_id: String,
        now: chrono::DateTime<Utc>,
        limit: usize,
    ) -> CoordinationResult<Vec<ExecutionOutboxEffect>> {
        self.access(move |store| {
            store.list_drainable_execution_effects_for_device(&device_id, now, limit)
        })
        .await
    }

    #[cfg(any(test, feature = "test-helpers"))]
    pub async fn seed_execution_outbox_and_claims_for_test(
        &self,
        effects: Vec<ExecutionOutboxEffect>,
        claims: Vec<ExecutionClaim>,
    ) -> CoordinationResult<()> {
        self.access(move |store| store.seed_execution_outbox_and_claims_for_test(&effects, &claims))
            .await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::coordination::capabilities::{stable_hash, ProjectAccessGrant};
    use crate::coordination::execution::DenialCode;
    use crate::coordination::model::{AgentInstanceKey, ProjectEnrollment, ProjectKind};
    use crate::coordination::work::{
        AcceptanceCriterion, MandateStatus, MandateStrength, WaitingOn,
    };
    use tempfile::tempdir;

    pub(crate) fn store() -> (tempfile::TempDir, WorkStore) {
        let directory = tempdir().expect("tempdir");
        let mut store = WorkStore::open(directory.path().join("work.sqlite3")).expect("store");
        store
            .conn
            .execute_batch(
                "UPDATE meta SET value = 'coordination' WHERE key = 'scheduling_authority';
                 UPDATE meta SET value = '1' WHERE key = 'task_scheduling_writer_epoch';",
            )
            .expect("authority");
        let project_root = directory.path().join("project");
        std::fs::create_dir_all(&project_root).expect("project directory");
        store
            .ensure_project(
                Project {
                    project_id: "prj_1".into(),
                    device_id: "device-a".into(),
                    canonical_root: project_root.to_string_lossy().into_owned(),
                    kind: ProjectKind::Directory,
                    parent_id: None,
                    aliases: vec!["prj_1".into()],
                    enrollment: ProjectEnrollment::MetadataOnly,
                    revision: 1,
                },
                None,
            )
            .expect("project");
        store
            .set_project_access(
                1,
                None,
                ProjectAccessGrant {
                    project_id: "prj_1".into(),
                    agent_id: "claude-code".into(),
                    include_user_config: false,
                    user_roots: vec![],
                    extra_roots: vec![],
                    granted_at: Utc::now(),
                    revision: 0,
                },
            )
            .expect("grant");
        (directory, store)
    }

    fn instance() -> AgentInstanceKey {
        AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            generation: "1:1".into(),
            native_session_id: None,
        }
    }

    pub(crate) fn accept(store: &mut WorkStore) -> WorkItem {
        accept_for_project(store, "prj_1")
    }

    fn accept_for_project(store: &mut WorkStore, project_id: &str) -> WorkItem {
        let goal_summary = "更新 API 契约".to_owned();
        let mandate = Mandate {
            mandate_id: "mnd_1".into(),
            source_trigger_id: None,
            plan_id: None,
            plan_revision: None,
            approved_plan_hash: None,
            strength: MandateStrength::Explicit,
            project_scope: vec![project_id.into()],
            action_scope: vec![ActionScope::Dispatch, ActionScope::Edit],
            resource_scope: vec!["repo/a".into()],
            policy_version: store.proactivity_policy().unwrap().policy_version,
            matched_rules: vec![],
            status: MandateStatus::Active,
            revision: 1,
            created_at: Utc::now(),
        };
        let item = WorkItem {
            work_item_id: "wi_1".into(),
            owner_device_id: "device-a".into(),
            coordinator_epoch: 1,
            plan_id: None,
            plan_revision: None,
            mode: WorkItemMode::Managed,
            project_id: Some(project_id.into()),
            parent_id: None,
            goal_hash: stable_hash(&goal_summary),
            goal_summary,
            acceptance_criteria: vec![
                AcceptanceCriterion::new("test", "tests pass").expect("criterion")
            ],
            current_acceptance_id: None,
            mandate_id: Some("mnd_1".into()),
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
        };
        store.accept_work(&mandate, &item).expect("accept").1
    }

    pub(crate) fn command(item: &WorkItem, observed_busy: bool) -> DispatchCommand {
        DispatchCommand {
            begin: BeginAssignmentCommand {
                owner_device_id: "device-a".into(),
                work_item_id: item.work_item_id.clone(),
                assignment_id: "as_1".into(),
                agent_instance: instance(),
                recovery_of: None,
                expected_work_revision: item.revision,
                expected_mandate_revision: 1,
                now: Utc::now(),
            },
            reservation_id: "rsv_1".into(),
            reserve_effect_id: "eff_reserve".into(),
            dispatch_effect_id: "eff_dispatch".into(),
            target: Some(ReservationTarget::from_instance(
                &instance(),
                true,
                observed_busy,
            )),
        }
    }

    pub(crate) fn local_dispatch(store: &mut WorkStore) -> DispatchOutcome {
        let item = accept(store);
        store.dispatch(&command(&item, false)).expect("dispatch")
    }

    pub(crate) fn actual_effect(store: &WorkStore) -> ExecutionOutboxEffect {
        store
            .list_execution_effects(Some("wi_1"))
            .expect("effects")
            .into_iter()
            .find(|effect| effect.kind.is_actual_write())
            .expect("actual effect")
    }

    fn facts() -> ExecutionGateFacts {
        ExecutionGateFacts {
            coding_enabled: true,
            tab_grant_valid: true,
            capabilities_valid: true,
            target_alive: true,
            target_generation: Some("1:1".into()),
        }
    }

    #[test]
    fn owned_input_phase_never_absorbs_earlier_busy_or_survives_lease_and_epoch_loss() {
        use crate::coordination::input_phase::OwnedInputPhaseLease;
        for loss in 0..7 {
            let (_directory, mut store) = store();
            let dispatched = local_dispatch(&mut store);
            let claim = dispatched.claim.unwrap();
            let effect = actual_effect(&store);
            let effect = store.claim_execution_effect(&effect.effect_id).unwrap();
            let domain = crate::pty::pane_writer::PaneWriteDomain::new();
            let _guard = domain.acquire().unwrap();
            let phase = OwnedInputPhaseLease::new(
                effect.effect_id,
                claim.claim_id.clone(),
                claim.revision,
                claim.agent_instance.clone(),
                ExecutionOutboxKind::TerminalWrite,
                &domain,
                domain.dispatch_input_epoch().unwrap(),
                move |_, _, frame| loss != 3 && frame == "trusted-frame",
            );
            let marker = phase.marker();
            let observed_at = if loss == 0 {
                marker.started_at - chrono::Duration::seconds(1)
            } else {
                Utc::now()
            };
            let captured_at = if loss == 0 {
                marker.started - std::time::Duration::from_secs(1)
            } else {
                std::time::Instant::now()
            };
            store.register_owned_input_phase(marker).unwrap();
            let mut phase = Some(phase);
            if loss == 1 {
                phase.take();
            }
            if loss == 2 {
                domain.quarantine_user_input();
            }
            let fact = crate::coordination::observed::ObservedBusyFact {
                captured_at: Some(captured_at),
                frame_fingerprint: match loss {
                    5 => None,
                    6 => Some("independent-frame".into()),
                    _ => Some("trusted-frame".into()),
                },
                history_token: None,
                instance: claim.agent_instance.clone(),
                project_id: Some("prj_1".into()),
                canonical_root: None,
                observed_at,
            };
            store.sync_observed_busy(vec![fact.clone()]).unwrap();
            assert_eq!(
                store
                    .execution_claim(&claim.claim_id)
                    .unwrap()
                    .unwrap()
                    .execution_state,
                if loss == 4 {
                    ClaimExecutionState::Reserved
                } else {
                    ClaimExecutionState::Unknown
                },
                "loss={loss}"
            );
            if loss == 4 {
                phase.take();
                store.sync_observed_busy(vec![fact]).unwrap();
                assert_eq!(
                    store
                        .execution_claim(&claim.claim_id)
                        .unwrap()
                        .unwrap()
                        .execution_state,
                    ClaimExecutionState::Unknown
                );
            }
        }
    }

    #[test]
    fn original_busy_history_ack_is_per_event_and_does_not_replay_own_echo() {
        use crate::coordination::input_phase::OwnedInputPhaseLease;
        for earlier_pending in [false, true] {
            let (_directory, mut store) = store();
            let dispatched = local_dispatch(&mut store);
            let claim = dispatched.claim.unwrap();
            let effect = actual_effect(&store);
            let effect = store.claim_execution_effect(&effect.effect_id).unwrap();
            let domain = crate::pty::pane_writer::PaneWriteDomain::new();
            let _guard = domain.acquire().unwrap();
            let phase = OwnedInputPhaseLease::new(
                effect.effect_id,
                claim.claim_id.clone(),
                claim.revision,
                claim.agent_instance.clone(),
                ExecutionOutboxKind::TerminalWrite,
                &domain,
                domain.dispatch_input_epoch().unwrap(),
                |_, _, frame| frame == "trusted-frame",
            );
            let marker = phase.marker();
            let original_capture = marker.started - std::time::Duration::from_millis(1);
            store.register_owned_input_phase(marker).unwrap();
            let current = crate::coordination::observed::ObservedBusyFact {
                captured_at: Some(std::time::Instant::now()),
                frame_fingerprint: Some("trusted-frame".into()),
                history_token: Some(("original-history".into(), 2)),
                instance: claim.agent_instance.clone(),
                project_id: Some("prj_1".into()),
                canonical_root: None,
                observed_at: Utc::now(),
            };
            // 最新echo先经异步observer落库，较早Busy仍可能在原history待同步。
            store.sync_observed_busy(vec![current.clone()]).unwrap();
            assert_eq!(
                store
                    .execution_claim(&claim.claim_id)
                    .unwrap()
                    .unwrap()
                    .execution_state,
                ClaimExecutionState::Reserved
            );
            drop(phase);
            store.sync_observed_busy(vec![current.clone()]).unwrap();
            assert_eq!(
                store
                    .execution_claim(&claim.claim_id)
                    .unwrap()
                    .unwrap()
                    .execution_state,
                ClaimExecutionState::Reserved,
                "同一已ack echo不能在phase结束后重新fence"
            );
            let mut pending = current;
            pending.history_token = Some(("original-history".into(), 1));
            // 旧frame晚到或根本没有原采样时间，均不能享当前phase豁免。
            pending.captured_at = earlier_pending.then_some(original_capture);
            store.sync_observed_busy(vec![pending]).unwrap();
            assert_eq!(
                store
                    .execution_claim(&claim.claim_id)
                    .unwrap()
                    .unwrap()
                    .execution_state,
                ClaimExecutionState::Unknown,
                "不能用最大seq吞掉未处理旧Busy"
            );
        }
    }

    #[test]
    fn explicit_unplanned_policy_changes_fence_pending_and_reserved_permissions() {
        let (_directory, mut store) = store();
        let dispatched = local_dispatch(&mut store);
        let claim_id = dispatched.claim.unwrap().claim_id;
        let policy = store.proactivity_policy().unwrap();
        store
            .update_proactivity_policy(crate::coordination::proactivity::PolicyUpdateCommand {
                expected_revision: policy.revision,
                mode: policy.mode,
                stall_after_ms: policy.stall_after_ms,
                watchdog_enabled: !policy.watchdog_enabled,
                watchdog_cooldown_ms: policy.watchdog_cooldown_ms,
            })
            .unwrap();
        assert_eq!(actual_effect(&store).state, OutboxState::Dropped);
        let claim = store.execution_claim(&claim_id).unwrap().unwrap();
        assert!(claim.is_held());
        assert_eq!(claim.execution_state, ClaimExecutionState::StopRequested);
    }

    #[test]
    fn independent_busy_permanently_fences_reserved_body_after_idle() {
        assert_independent_busy_is_not_zero_delivery(false);
        assert_independent_busy_is_not_zero_delivery(true);
    }

    fn assert_independent_busy_is_not_zero_delivery(stop_before_busy: bool) {
        let (_directory, mut store) = store();
        let dispatched = local_dispatch(&mut store);
        let effect = actual_effect(&store);
        if stop_before_busy {
            store
                .stop_work(
                    "device-a",
                    "wi_1",
                    dispatched.work_item.revision,
                    Some(1),
                    Utc::now(),
                )
                .unwrap();
        }
        store
            .sync_observed_busy(vec![crate::coordination::observed::ObservedBusyFact {
                captured_at: Some(std::time::Instant::now()),
                frame_fingerprint: None,
                history_token: None,
                instance: dispatched.assignment.agent_instance.clone(),
                project_id: Some("prj_1".into()),
                canonical_root: None,
                observed_at: Utc::now(),
            }])
            .unwrap();
        // Idle 是新的快照，不撤销此前独立 Busy 事实留下的 fence。
        store.sync_observed_busy(vec![]).unwrap();
        let claim = store
            .execution_claim(&dispatched.claim.unwrap().claim_id)
            .unwrap()
            .unwrap();
        assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
        assert!(claim.is_held());
        let pending = store.execution_effect(&effect.effect_id).unwrap().unwrap();
        assert_eq!(pending.state, OutboxState::Dropped);
        assert!(store.claim_execution_effect(&effect.effect_id).is_err());
        // 自动 cancellation 不能把独立用户 Busy 当成“本 Effect 零投递”后释放。
        for attempt in 0..2 {
            if attempt == 1 {
                let work = store.work_item("wi_1").unwrap().unwrap();
                if work.is_open() {
                    store
                        .stop_work("device-a", "wi_1", work.revision, Some(1), Utc::now())
                        .unwrap();
                }
                drop(store);
                store = WorkStore::open(_directory.path().join("work.sqlite3")).unwrap();
            }
            let cancellation = store.pending_execution_cancellations().unwrap().remove(0);
            let response = store
                .cancel_undelivered_execution(&cancellation.cancellation_request(), true)
                .unwrap();
            assert_eq!(response.result_code, "unknown");
            assert!(!store
                .settle_execution_cancellation(&cancellation.reservation_id, response)
                .unwrap());
            assert!(store
                .execution_claim(&claim.claim_id)
                .unwrap()
                .unwrap()
                .is_held());
        }
        let mut other = dispatched.assignment.agent_instance;
        other.pane_id = "pane-other".into();
        let scope = ResourceScope::new(vec!["/unrelated-project/file".into()]).unwrap();
        let request = ExecutionRequest {
            reservation_id: "rsv_independent".into(),
            owner_device_id: "device-a".into(),
            coordinator_epoch: 1,
            assignment_id: "as_independent".into(),
            agent_instance: other.clone(),
            request_fingerprint: crate::coordination::execution::request_fingerprint(
                "as_independent",
                "device-a",
                1,
                "device-a",
                &other,
                &scope,
            ),
            resource_scope: scope,
            state: ReservationState::Prepared,
            claim_id: None,
            execution_epoch: None,
            claim_revision: None,
            denial_code: None,
            received_at: Utc::now(),
            revision: 1,
        };
        let denied = store
            .reserve_execution(
                &request,
                &ReservationTarget::from_instance(&other, true, false),
            )
            .unwrap();
        assert_eq!(denied.request.denial_code, Some(DenialCode::Busy));
    }

    #[test]
    fn explicit_unplanned_execution_rechecks_current_policy_at_every_checkpoint() {
        let (_directory, mut store) = store();
        local_dispatch(&mut store);
        let effect = actual_effect(&store);
        let effect = store.claim_execution_effect(&effect.effect_id).unwrap();
        store
            .conn
            .execute(
                "UPDATE mandates SET policy_version='stale-policy' WHERE mandate_id='mnd_1'",
                [],
            )
            .unwrap();
        for checkpoint in [
            ExecutionGateCheckpoint::QueueHead,
            ExecutionGateCheckpoint::PaneBound,
            ExecutionGateCheckpoint::BodyWrite,
            ExecutionGateCheckpoint::SubmitWrite,
        ] {
            let error = store
                .check_execution_gate(&effect.effect_id, checkpoint, &facts())
                .unwrap_err();
            assert!(matches!(
                error,
                CoordinationError::InvalidWorkEntity("policy_stale")
            ));
        }
    }

    #[test]
    fn denied_reservation_returns_work_to_worker_and_allows_new_attempt() {
        let (_directory, mut store) = store();
        let item = accept(&mut store);
        let denied = store.dispatch(&command(&item, true)).unwrap();
        assert_eq!(denied.work_item.waiting_on, WaitingOn::Worker);
        let mut retry = command(&denied.work_item, false);
        retry.begin.assignment_id = "as_retry".into();
        retry.reservation_id = "rsv_retry".into();
        retry.reserve_effect_id = "eff_retry_reserve".into();
        retry.dispatch_effect_id = "eff_retry_body".into();
        let accepted = store.dispatch(&retry).unwrap();
        assert_eq!(accepted.assignment.attempt, 2);
        assert_eq!(accepted.reservation.state, ReservationState::Accepted);
    }

    #[test]
    fn local_dispatch_commits_reservation_claim_and_dispatch_effect_atomically() {
        let (_directory, mut store) = store();
        let dispatched = local_dispatch(&mut store);
        assert_eq!(dispatched.reservation.state, ReservationState::Accepted);
        assert_eq!(dispatched.assignment.state, AssignmentState::Pending);
        assert!(dispatched.assignment.claim_id.is_some());
        assert!(dispatched.claim.expect("claim").is_held());
        let effects = store.list_execution_effects(Some("wi_1")).expect("effects");
        assert_eq!(effects.len(), 2);
        assert!(effects.iter().any(|effect| {
            effect.kind == ExecutionOutboxKind::ExecutionReserve
                && effect.state == OutboxState::Done
        }));
        assert!(effects.iter().any(|effect| {
            effect.kind == ExecutionOutboxKind::TerminalWrite
                && effect.state == OutboxState::Pending
        }));
        assert_eq!(store.work_revision().expect("revision"), 2);
    }

    #[test]
    fn local_denial_ends_the_attempt_without_a_dispatch_effect() {
        let (_directory, mut store) = store();
        let item = accept(&mut store);
        let denied = store.dispatch(&command(&item, true)).expect("denied");
        assert_eq!(denied.reservation.state, ReservationState::Denied);
        assert_eq!(denied.reservation.denial_code, Some(DenialCode::Busy));
        assert_eq!(denied.assignment.state, AssignmentState::Ended);
        assert!(denied.claim.is_none());
        assert_eq!(
            store
                .list_execution_effects(Some("wi_1"))
                .expect("effects")
                .len(),
            1
        );
        assert!(store.held_claims("device-a").expect("held").is_empty());
    }

    #[test]
    fn configure_scope_reserves_without_granting_edit() {
        let (_directory, mut store) = store();
        let item = accept(&mut store);
        store
            .conn
            .execute(
                "UPDATE mandates SET action_scope_json=?1 WHERE mandate_id='mnd_1'",
                params![serde_json::to_string(&vec![
                    ActionScope::Dispatch,
                    ActionScope::Configure
                ])
                .unwrap()],
            )
            .unwrap();
        let dispatched = store
            .dispatch(&command(&item, false))
            .expect("explicit Configure scope is not Edit authorization");
        assert!(dispatched.claim.is_some());
        let mandate = store.mandate("mnd_1").unwrap().unwrap();
        assert!(!mandate.action_scope.contains(&ActionScope::Edit));
    }

    #[test]
    fn gate_accepts_all_four_checkpoints_with_the_same_permit() {
        let (_directory, mut store) = store();
        local_dispatch(&mut store);
        let effect = actual_effect(&store);
        let effect = store
            .claim_execution_effect(&effect.effect_id)
            .expect("claim");
        for checkpoint in [
            ExecutionGateCheckpoint::QueueHead,
            ExecutionGateCheckpoint::PaneBound,
            ExecutionGateCheckpoint::BodyWrite,
            ExecutionGateCheckpoint::SubmitWrite,
        ] {
            store
                .check_execution_gate(&effect.effect_id, checkpoint, &facts())
                .expect("gate");
        }
        store
            .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Done)
            .expect("done");
    }

    #[test]
    fn stop_before_every_checkpoint_fences_the_effect_without_releasing_the_claim() {
        for checkpoint in [
            ExecutionGateCheckpoint::QueueHead,
            ExecutionGateCheckpoint::PaneBound,
            ExecutionGateCheckpoint::BodyWrite,
            ExecutionGateCheckpoint::SubmitWrite,
        ] {
            let (_directory, mut store) = store();
            local_dispatch(&mut store);
            let effect = actual_effect(&store);
            let effect = store
                .claim_execution_effect(&effect.effect_id)
                .expect("claim");
            store
                .stop_work("device-a", "wi_1", 2, Some(1), Utc::now())
                .expect("stop");
            store
                .check_execution_gate(&effect.effect_id, checkpoint, &facts())
                .expect_err("stopped permit");
            let claim = store
                .execution_claim("clm_remote")
                .expect("claim")
                .or_else(|| {
                    store
                        .held_claims("device-a")
                        .expect("held")
                        .into_iter()
                        .next()
                })
                .expect("held");
            assert_eq!(claim.execution_state, ClaimExecutionState::StopRequested);
            assert!(claim.is_held());
            store
                .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Dropped)
                .expect("known no write");
        }
    }

    #[test]
    fn epoch_work_and_claim_generation_changes_invalidate_the_gate() {
        let (_directory, mut epoch_store) = store();
        local_dispatch(&mut epoch_store);
        let effect = actual_effect(&epoch_store);
        let effect = epoch_store
            .claim_execution_effect(&effect.effect_id)
            .expect("claim");
        epoch_store
            .conn
            .execute(
                "UPDATE meta SET value = '2' WHERE key = 'task_scheduling_writer_epoch'",
                [],
            )
            .expect("epoch");
        epoch_store
            .check_execution_gate(
                &effect.effect_id,
                ExecutionGateCheckpoint::BodyWrite,
                &facts(),
            )
            .expect_err("old epoch");

        let (_directory, mut work_store) = store();
        local_dispatch(&mut work_store);
        let effect = actual_effect(&work_store);
        let effect = work_store
            .claim_execution_effect(&effect.effect_id)
            .expect("claim");
        let mut item = work_store.work_item("wi_1").expect("item").expect("exists");
        item.waiting_on = WaitingOn::Person;
        item.updated_at = Utc::now();
        work_store
            .update_work_item(&item, 2)
            .expect("work revision");
        work_store
            .check_execution_gate(
                &effect.effect_id,
                ExecutionGateCheckpoint::BodyWrite,
                &facts(),
            )
            .expect_err("old work revision");

        let (_directory, mut claim_store) = store();
        let dispatched = local_dispatch(&mut claim_store);
        let claim = dispatched.claim.expect("claim");
        let effect = actual_effect(&claim_store);
        let effect = claim_store
            .claim_execution_effect(&effect.effect_id)
            .expect("claim effect");
        claim_store
            .continue_execution_claim(&claim.claim_id, "as_other", claim.revision)
            .expect("continuation");
        claim_store
            .check_execution_gate(
                &effect.effect_id,
                ExecutionGateCheckpoint::SubmitWrite,
                &facts(),
            )
            .expect_err("old claim revision");
    }

    #[test]
    fn ambiguous_and_recovered_executing_effects_are_not_reclaimed() {
        let (_directory, mut store) = store();
        local_dispatch(&mut store);
        let effect = actual_effect(&store);
        let effect = store
            .claim_execution_effect(&effect.effect_id)
            .expect("claim");
        store
            .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Ambiguous)
            .expect("ambiguous");
        store
            .claim_execution_effect(&effect.effect_id)
            .expect_err("ambiguous must not resend");
        let settled = store
            .settle_ambiguous_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Done)
            .expect("settle confirmed remote result");
        assert_eq!(settled.state, OutboxState::Done);

        let (_directory, mut recovered) = self::store();
        local_dispatch(&mut recovered);
        let effect = actual_effect(&recovered);
        recovered
            .claim_execution_effect(&effect.effect_id)
            .expect("claim");
        assert_eq!(recovered.recover_execution_outbox().expect("recover"), 1);
        assert_eq!(
            recovered
                .execution_effect(&effect.effect_id)
                .expect("effect")
                .expect("exists")
                .state,
            OutboxState::Ambiguous
        );
        recovered
            .claim_execution_effect(&effect.effect_id)
            .expect_err("recovered ambiguous must not resend");
    }

    #[cfg(unix)]
    #[test]
    fn write_scope_resolves_existing_ancestors_and_rejects_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("alias")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        let root = root.to_string_lossy();
        assert_eq!(
            normalize_write_scope(&root, "alias/new-file").unwrap(),
            normalize_write_scope(&root, "real/new-file").unwrap()
        );
        assert!(normalize_write_scope(&root, "escape/new-file").is_err());
    }

    #[test]
    fn windows_paths_keep_verbatim_drive_and_unc_roots() {
        for path in [r"C:\Repo\Existing\NewFile", r"\\?\C:\Repo\Existing\NewFile"] {
            assert_eq!(normalize_path(path).unwrap(), "C:/Repo/Existing/NewFile");
        }
        for path in [r"\\server\share\Repo", r"\\?\UNC\server\share\Repo"] {
            assert_eq!(normalize_path(path).unwrap(), "//server/share/Repo");
        }
        assert_eq!(normalize_path(r"\\?\c:\RePo\Café").unwrap(), "c:/RePo/Café");
        assert!(normalize_path(r"\\?\GLOBALROOT\Device\Volume\Repo").is_err());
        assert!(normalize_path(r"\\.\Device\Repo").is_err());
        assert!(normalize_path(r"\\server").is_err());
    }

    #[test]
    fn windows_scope_components_reject_win32_trailing_aliases() {
        for part in [
            "file.",
            "file ",
            "dir.",
            "dir ",
            "file. ",
            "file .",
            "name:",
            "file:stream",
        ] {
            assert!(validate_windows_scope_component(part).is_err(), "{part:?}");
        }
        for part in [
            "file",
            "dir",
            ".gitignore",
            "file.name",
            "file\u{00a0}",
            "file\u{ff0e}",
        ] {
            assert!(validate_windows_scope_component(part).is_ok(), "{part:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_scope_preserves_literal_trailing_dot_components() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("dir.")).unwrap();
        std::fs::write(directory.path().join("file."), b"dotted file").unwrap();
        std::fs::write(directory.path().join("file"), b"plain file").unwrap();
        let root = directory.path().to_str().unwrap();
        let dotted = normalize_write_scope(root, "file.").unwrap();
        let plain = normalize_write_scope(root, "file").unwrap();
        assert!(dotted.ends_with("/file."));
        assert_ne!(dotted, plain);
        assert!(normalize_write_scope(root, "dir./new-file.")
            .unwrap()
            .ends_with("/dir./new-file."));
    }

    #[cfg(windows)]
    #[test]
    fn windows_canonical_write_scope_uses_native_ancestors_and_preserves_tail_spelling() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        std::fs::create_dir_all(root.join("Existing")).unwrap();
        std::fs::write(root.join("Existing").join("known.txt"), b"fixture").unwrap();
        let canonical = root.canonicalize().unwrap();
        let root_text = canonical.to_str().unwrap();
        assert!(root_text.starts_with(r"\\?\"));
        let expected = format!(
            "{}/Existing/NewFile/Café",
            normalize_path(root_text).unwrap()
        );
        let actual = normalize_write_scope(root_text, "Existing/NewFile/Café").unwrap();
        assert_eq!(actual, expected);
        assert!(ResourceScope::new([actual.clone()]).unwrap().overlaps(
            &ResourceScope::new([actual
                .replace("NewFile", "newfile")
                .replace("Café", "Cafe\u{301}")])
            .unwrap()
        ));
        let absolute = canonical.join("Existing").join("known.txt");
        assert_eq!(
            normalize_write_scope(root_text, absolute.to_str().unwrap()).unwrap(),
            format!("{}/Existing/known.txt", normalize_path(root_text).unwrap())
        );
        let outside = directory.path().join("root-other");
        std::fs::create_dir(&outside).unwrap();
        assert!(normalize_write_scope(root_text, outside.to_str().unwrap()).is_err());
        assert!(normalize_write_scope(root_text, "../escape").is_err());
        assert!(normalize_write_scope(root_text, "C:escape").is_err());
        assert!(normalize_write_scope(root_text, "Existing/known.txt:stream").is_err());
        for scope in [
            "Existing/new.",
            "Existing/new ",
            "Missing./file",
            "Missing /file",
            "Existing/known.txt.",
            "Existing/known.txt ",
        ] {
            assert!(
                normalize_write_scope(root_text, scope).is_err(),
                "{scope:?}"
            );
        }
    }

    #[test]
    fn configure_without_bounded_scope_never_reserves() {
        let (_dir, mut store) = store();
        let item = accept(&mut store);
        store
            .conn
            .execute(
                "UPDATE mandates SET action_scope_json=?1 WHERE mandate_id='mnd_1'",
                params![serde_json::to_string(&vec![
                    ActionScope::Dispatch,
                    ActionScope::Configure
                ])
                .unwrap()],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE work_items SET declared_write_scope_json='[]' WHERE work_item_id='wi_1'",
                [],
            )
            .unwrap();
        assert!(store.dispatch(&command(&item, false)).is_err());
        assert!(store.list_assignments("wi_1").unwrap().is_empty());
        assert!(store
            .list_execution_effects(Some("wi_1"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn unknown_write_scope_is_rejected_before_any_reservation() {
        let (_directory, mut store) = store();
        let mut item = accept(&mut store);
        item.declared_write_scope.clear();
        item.updated_at = Utc::now();
        let item = store.update_work_item(&item, 1).expect("scope update");
        store
            .dispatch(&command(&item, false))
            .expect_err("unknown write scope");
        assert!(store
            .list_assignments("wi_1")
            .expect("assignments")
            .is_empty());
        assert!(store
            .list_execution_effects(Some("wi_1"))
            .expect("effects")
            .is_empty());
    }

    #[test]
    fn list_drainable_execution_effects_for_device_filters_in_sql_before_limit() {
        let (_dir, store) = store();
        let now = Utc::now();
        let older = format_timestamp(now - chrono::Duration::seconds(60));
        let newer = format_timestamp(now - chrono::Duration::seconds(1));
        let future = format_timestamp(now + chrono::Duration::seconds(300));

        // 注入 130 条更早的 ambiguous execution_reserve（含跨机与本机 execution_device_id）及外机 pending 行。
        for idx in 0..130usize {
            let exec_dev = if idx % 2 == 0 { "device-b" } else { "device-a" };
            store
                .conn
                .execute(
                    "INSERT INTO execution_outbox_effects(
                        effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                        coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                        mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                        attempt, not_before, created_at
                    ) VALUES (
                        ?1, 'execution_reserve', 'wi_old', 'as_old', 'rsv_old', 'device-a',
                        1, ?2, NULL, NULL, NULL,
                        1, 1, 'execution_reservation:rsv_old', NULL, 'ambiguous',
                        1, NULL, ?3
                    )",
                    params![format!("eff_amb_res_{idx:03}"), exec_dev, older],
                )
                .unwrap();
        }
        // 各种不可自动 drain 的干扰行：外机 owner、外机 exec、NULL exec、pending reserve、pending runtime_config、future not_before。
        for (id, kind, owner, exec_dev, state, not_before) in [
            (
                "eff_foreign_owner",
                "terminal_write",
                "device-b",
                Some("device-a"),
                "pending",
                None,
            ),
            (
                "eff_foreign_exec",
                "terminal_write",
                "device-a",
                Some("device-b"),
                "pending",
                None,
            ),
            (
                "eff_null_exec",
                "terminal_write",
                "device-a",
                None,
                "pending",
                None,
            ),
            (
                "eff_pending_reserve",
                "execution_reserve",
                "device-a",
                Some("device-a"),
                "pending",
                None,
            ),
            (
                "eff_pending_cfg",
                "runtime_config",
                "device-a",
                Some("device-a"),
                "pending",
                None,
            ),
            (
                "eff_future_not_before",
                "terminal_write",
                "device-a",
                Some("device-a"),
                "pending",
                Some(future.as_str()),
            ),
            (
                "eff_local_ambiguous",
                "terminal_write",
                "device-a",
                Some("device-a"),
                "ambiguous",
                None,
            ),
        ] {
            store
                .conn
                .execute(
                    "INSERT INTO execution_outbox_effects(
                        effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                        coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                        mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                        attempt, not_before, created_at
                    ) VALUES (
                        ?1, ?2, 'wi_noise', 'as_noise', 'rsv_noise', ?3,
                        1, ?4, 1, 'clm_noise', 1,
                        1, 1, 'work_item:wi_noise/goal_summary', NULL, ?5,
                        0, ?6, ?7
                    )",
                    params![id, kind, owner, exec_dev, state, not_before, older],
                )
                .unwrap();
        }
        // 两条较新的本机可 drain pending terminal_write（其一带已到期 not_before）。
        for (id, not_before) in [
            ("eff_local_ready_1", None),
            ("eff_local_ready_2", Some(older.as_str())),
        ] {
            store
                .conn
                .execute(
                    "INSERT INTO execution_outbox_effects(
                        effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                        coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                        mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                        attempt, not_before, created_at
                    ) VALUES (
                        ?1, 'terminal_write', 'wi_local', 'as_local', 'rsv_local', 'device-a',
                        1, 'device-a', 1, 'clm_local', 1,
                        1, 1, 'work_item:wi_local/goal_summary', NULL, 'pending',
                        0, ?2, ?3
                    )",
                    params![id, not_before, newer],
                )
                .unwrap();
        }

        let drainable = store
            .list_drainable_execution_effects_for_device("device-a", now, 32)
            .unwrap();
        let ids: Vec<&str> = drainable.iter().map(|e| e.effect_id.as_str()).collect();
        assert_eq!(ids, vec!["eff_local_ready_1", "eff_local_ready_2"]);
        assert!(store
            .list_drainable_execution_effects_for_device("device-a", now, 0)
            .unwrap()
            .is_empty());
    }
}
