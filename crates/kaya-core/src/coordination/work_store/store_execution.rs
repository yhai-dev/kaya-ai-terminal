// 执行端占用权威的持久化入口(阶段三 Task 2;spec §5)。
//
// 一次 reserve 在单个 BEGIN IMMEDIATE 事务里完成:身份/指纹复核 → 实例与
// 资源冲突检查 → 写入 Claim 与耐久受理记录。同一 (owner, reservation_id)
// 重放返回原结果;冲突返回原拒绝,零写入。

use chrono::Utc;
use rusqlite::{params, OptionalExtension, Row};
use uuid::Uuid;

use super::{
    bump_work_revision, format_timestamp, parse_row_json, parse_row_timestamp, read_meta_u64,
    to_json, CoordinationError, CoordinationResult, WorkStore,
};
use crate::coordination::execution::{
    validate_claim, validate_receipt, validate_release_request, validate_request,
    ClaimExecutionState, ClaimOccupancy, DenialCode, EffectReceipt, ExecutionClaim,
    ExecutionReceiptOutcome, ExecutionRequest, ExecutionResponse, ReceiptState,
    ReleaseExecutionRequest, ReleaseReason, ReservationState,
};
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::work::{validate_evidence, Evidence, EvidenceKind};

/// 执行端看到的实例事实。由 Engine 从 watcher / 原生事件构造;存储层只按它
/// 做原子检查,不自行推断存活。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationTarget {
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub alive: bool,
    /// watcher 已观察到该实例正在执行用户任务。
    pub observed_busy: bool,
    pub(crate) cancellation_history:
        std::sync::Arc<crate::agents::state_registry::CancellationObservationHistory>,
}

impl ReservationTarget {
    pub fn from_instance(instance: &AgentInstanceKey, alive: bool, observed_busy: bool) -> Self {
        Self {
            device_id: instance.device_id.clone(),
            pane_id: instance.pane_id.clone(),
            agent_id: instance.agent_id.clone(),
            generation: instance.generation.clone(),
            alive,
            observed_busy,
            cancellation_history:
                crate::agents::state_registry::CancellationObservationHistory::new(false),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReserveOutcome {
    pub request: ExecutionRequest,
    pub claim: Option<ExecutionClaim>,
    pub duplicate: bool,
}

const CLAIM_COLUMNS: &str = "claim_id, reservation_id, current_assignment_id, \
     coordinator_device_id, coordinator_epoch, execution_device_id, execution_epoch, \
     agent_instance_json, agent_device_id, pane_id, agent_id, generation, resource_scope_json, \
     execution_state, occupancy, confirmed, release_reason, release_evidence_id, created_at, \
     released_at, revision";

const REQUEST_COLUMNS: &str = "owner_device_id, reservation_id, coordinator_epoch, assignment_id, \
     agent_instance_json, resource_scope_json, request_fingerprint, state, claim_id, \
     execution_epoch, claim_revision, denial_code, received_at, revision";

fn read_claim_row(row: &Row<'_>) -> rusqlite::Result<ExecutionClaim> {
    Ok(ExecutionClaim {
        claim_id: row.get(0)?,
        reservation_id: row.get(1)?,
        current_assignment_id: row.get(2)?,
        coordinator_device_id: row.get(3)?,
        coordinator_epoch: row.get::<_, i64>(4)?.try_into().unwrap_or(0),
        execution_device_id: row.get(5)?,
        execution_epoch: row.get::<_, i64>(6)?.try_into().unwrap_or(0),
        agent_instance: parse_row_json(row, 7)?,
        resource_scope: parse_row_json(row, 12)?,
        execution_state: super::store_work::parse_enum(row, 13)?,
        occupancy: super::store_work::parse_enum(row, 14)?,
        confirmed: row.get::<_, i64>(15)? != 0,
        release_reason: super::store_work::parse_optional_enum(row, 16)?,
        release_evidence_id: row.get(17)?,
        created_at: parse_row_timestamp(row, 18)?,
        released_at: super::store_work::parse_optional_timestamp(row, 19)?,
        revision: row.get::<_, i64>(20)?.try_into().unwrap_or(0),
    })
}

fn read_request_row(row: &Row<'_>) -> rusqlite::Result<ExecutionRequest> {
    Ok(ExecutionRequest {
        owner_device_id: row.get(0)?,
        reservation_id: row.get(1)?,
        coordinator_epoch: row.get::<_, i64>(2)?.try_into().unwrap_or(0),
        assignment_id: row.get(3)?,
        agent_instance: parse_row_json(row, 4)?,
        resource_scope: parse_row_json(row, 5)?,
        request_fingerprint: row.get(6)?,
        state: super::store_work::parse_enum(row, 7)?,
        claim_id: row.get(8)?,
        execution_epoch: row
            .get::<_, Option<i64>>(9)?
            .and_then(|v| v.try_into().ok()),
        claim_revision: row
            .get::<_, Option<i64>>(10)?
            .and_then(|v| v.try_into().ok()),
        denial_code: super::store_work::parse_optional_enum(row, 11)?,
        received_at: parse_row_timestamp(row, 12)?,
        revision: row.get::<_, i64>(13)?.try_into().unwrap_or(0),
    })
}

impl WorkStore {
    /// 同一 (owner_device_id, reservation_id) 重放返回原结果;指纹不同属于
    /// 身份冲突,零写入。
    pub fn reserve_execution(
        &mut self,
        request: &ExecutionRequest,
        target: &ReservationTarget,
    ) -> CoordinationResult<ReserveOutcome> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = reserve_execution_tx(&tx, request, target, &mut self.cancellation_histories)?;
        if !outcome.duplicate {
            bump_work_revision(&tx)?;
        }
        tx.commit()?;
        Ok(outcome)
    }

    pub fn register_observed_execution(
        &mut self,
        claim: &ExecutionClaim,
    ) -> CoordinationResult<ExecutionClaim> {
        if let Some(code) = validate_claim(claim) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        if claim.reservation_id.is_some()
            || !claim.confirmed
            || claim.occupancy != ClaimOccupancy::Held
            || claim.coordinator_epoch != 0
            || claim.coordinator_device_id != claim.execution_device_id
            || claim.agent_instance.device_id != claim.execution_device_id
            || claim.execution_epoch != 1
            || claim.revision != 1
            || !matches!(
                claim.execution_state,
                ClaimExecutionState::Running | ClaimExecutionState::Unknown
            )
        {
            return Err(CoordinationError::InvalidWorkEntity("observed_claim"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(existing) = read_claim_tx(&tx, &claim.claim_id)? {
            if existing.reservation_id.is_none()
                && existing.current_assignment_id == claim.current_assignment_id
                && same_instance(&existing.agent_instance, &claim.agent_instance)
                && existing.resource_scope == claim.resource_scope
                && existing.occupancy == ClaimOccupancy::Held
            {
                tx.commit()?;
                return Ok(existing);
            }
            return Err(CoordinationError::ExecutionConflict);
        }
        let mut statement = tx.prepare(&format!(
            "SELECT {CLAIM_COLUMNS} FROM execution_claims \
             WHERE execution_device_id = ?1 AND occupancy = 'held'"
        ))?;
        let rows = statement.query_map(params![claim.execution_device_id], read_claim_row)?;
        for other in rows {
            let other = other?;
            if same_instance(&other.agent_instance, &claim.agent_instance)
                || other.blocks_scope(&claim.resource_scope)
            {
                return Err(CoordinationError::ExecutionConflict);
            }
        }
        drop(statement);
        insert_claim_tx(&tx, claim)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(claim.clone())
    }

    pub fn record_execution_evidence(&mut self, evidence: &Evidence) -> CoordinationResult<()> {
        if let Some(code) = validate_evidence(evidence) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        super::store_work::insert_evidence_tx(&tx, evidence)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn mark_execution_running(
        &mut self,
        claim_id: &str,
        expected_revision: u64,
    ) -> CoordinationResult<ExecutionClaim> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE execution_claims SET execution_state = 'running', revision = revision + 1 \
             WHERE claim_id = ?1 AND revision = ?2 AND occupancy = 'held' AND confirmed = 1 \
             AND execution_state = 'reserved'",
            params![claim_id, expected_revision as i64],
        )?;
        if changed != 1 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let claim = read_claim_tx(&tx, claim_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        update_request_claim_tx(&tx, &claim, ReservationState::Accepted)?;
        update_reservation_claim_tx(&tx, &claim, ReservationState::Accepted)?;
        // 真实写入已完成才进入running；停止后的迟到成功只更新实际占用，不复活工作。
        tx.execute("UPDATE assignments SET state='running',revision=revision+1 WHERE assignment_id=?1 AND state='pending'", params![claim.current_assignment_id])?;
        tx.execute("UPDATE work_items SET waiting_on='worker',revision=revision+1 WHERE lifecycle='open' AND waiting_on='delivery' AND work_item_id IN (SELECT work_item_id FROM assignments WHERE assignment_id=?1 AND state='running')", params![claim.current_assignment_id])?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(claim)
    }

    pub fn execution_request(
        &self,
        owner_device_id: &str,
        reservation_id: &str,
    ) -> CoordinationResult<Option<ExecutionRequest>> {
        read_request_tx(&self.conn, owner_device_id, reservation_id)
    }

    pub fn execution_claim(&self, claim_id: &str) -> CoordinationResult<Option<ExecutionClaim>> {
        read_claim_tx(&self.conn, claim_id)
    }

    pub fn held_claims(
        &self,
        execution_device_id: &str,
    ) -> CoordinationResult<Vec<ExecutionClaim>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {CLAIM_COLUMNS} FROM execution_claims \
             WHERE execution_device_id = ?1 AND occupancy = 'held' ORDER BY created_at ASC"
        ))?;
        let rows = statement.query_map(params![execution_device_id], read_claim_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn claims_for_assignment(
        &self,
        assignment_id: &str,
    ) -> CoordinationResult<Vec<ExecutionClaim>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {CLAIM_COLUMNS} FROM execution_claims \
             WHERE current_assignment_id = ?1 ORDER BY created_at ASC"
        ))?;
        let rows = statement.query_map(params![assignment_id], read_claim_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 释放必须携带与原因匹配、绑定实例代际的结构化证据。
    pub fn release_execution_claim(
        &mut self,
        claim_id: &str,
        reason: ReleaseReason,
        evidence_id: Option<&str>,
        expected_revision: u64,
    ) -> CoordinationResult<ExecutionClaim> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let stored =
            release_execution_claim_tx(&tx, claim_id, reason, evidence_id, expected_revision)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(stored)
    }

    /// 同一实际执行上下文恢复控制:保留 claim_id 与连续占用,提升
    /// execution_epoch / revision 并把 current_assignment 接到新 Assignment。
    pub fn continue_execution_claim(
        &mut self,
        claim_id: &str,
        assignment_id: &str,
        expected_revision: u64,
    ) -> CoordinationResult<ExecutionClaim> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let claim = read_claim_tx(&tx, claim_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if claim.revision != expected_revision || claim.occupancy != ClaimOccupancy::Held {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        if !claim.confirmed
            || matches!(
                claim.execution_state,
                ClaimExecutionState::Unknown
                    | ClaimExecutionState::StopRequested
                    | ClaimExecutionState::Stopping
                    | ClaimExecutionState::Stopped
            )
        {
            return Err(CoordinationError::InvalidWorkEntity(
                "claim_not_continuable",
            ));
        }
        let changed = tx.execute(
            "UPDATE execution_claims SET current_assignment_id = ?1, \
             execution_epoch = execution_epoch + 1, revision = revision + 1 \
             WHERE claim_id = ?2 AND occupancy = 'held' AND revision = ?3 AND confirmed = 1",
            params![assignment_id, claim_id, expected_revision as i64],
        )?;
        if changed != 1 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let stored = read_claim_tx(&tx, claim_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if let Some(code) = validate_claim(&stored) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        update_request_claim_tx(&tx, &stored, ReservationState::Accepted)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(stored)
    }

    pub fn reserve_execution_with_receipt(
        &mut self,
        effect_id: &str,
        request: &ExecutionRequest,
        target: &ReservationTarget,
    ) -> CoordinationResult<ExecutionReceiptOutcome> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(receipt) = read_effect_receipt_tx(&tx, &request.owner_device_id, effect_id)? {
            if receipt.reservation_id != request.reservation_id
                || receipt.assignment_id != request.assignment_id
                || receipt.request_fingerprint != request.request_fingerprint
            {
                return Err(CoordinationError::InvalidWorkEntity(
                    "receipt_identity_conflict",
                ));
            }
            let response = decode_execution_receipt(&receipt)?;
            tx.commit()?;
            return Ok(ExecutionReceiptOutcome {
                response,
                duplicate: true,
            });
        }
        let outcome = reserve_execution_tx(&tx, request, target, &mut self.cancellation_histories)?;
        let result_code = match outcome.request.state {
            ReservationState::Accepted => "accepted",
            ReservationState::Denied => "denied",
            _ => {
                return Err(CoordinationError::InvalidWorkEntity(
                    "reservation_result_state",
                ))
            }
        };
        let response = ExecutionResponse {
            result_code: result_code.to_owned(),
            request: Some(outcome.request.clone()),
            claim: outcome.claim.clone(),
            payload_hash: None,
            durable: true,
        };
        let receipt = execution_receipt(
            effect_id,
            &target.device_id,
            &outcome.request,
            &response,
            Utc::now(),
        )?;
        let inserted = insert_effect_receipt_tx(&tx, &receipt)?;
        if !outcome.duplicate || inserted {
            bump_work_revision(&tx)?;
        }
        tx.commit()?;
        Ok(ExecutionReceiptOutcome {
            response,
            duplicate: outcome.duplicate,
        })
    }

    pub fn release_execution_with_receipt(
        &mut self,
        request: &ReleaseExecutionRequest,
    ) -> CoordinationResult<ExecutionReceiptOutcome> {
        if let Some(code) = validate_release_request(request) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(receipt) =
            read_effect_receipt_tx(&tx, &request.owner_device_id, &request.effect_id)?
        {
            if receipt.reservation_id != request.reservation_id
                || receipt.claim_id.as_deref() != Some(request.claim_id.as_str())
            {
                return Err(CoordinationError::InvalidWorkEntity(
                    "receipt_identity_conflict",
                ));
            }
            let response = decode_execution_receipt(&receipt)?;
            tx.commit()?;
            return Ok(ExecutionReceiptOutcome {
                response,
                duplicate: true,
            });
        }
        let claim =
            read_claim_tx(&tx, &request.claim_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if claim.coordinator_device_id != request.owner_device_id
            || claim.reservation_id.as_deref() != Some(request.reservation_id.as_str())
        {
            return Err(CoordinationError::InvalidWorkEntity("release_owner"));
        }
        let stored = release_execution_claim_tx(
            &tx,
            &request.claim_id,
            request.reason,
            request.evidence_id.as_deref(),
            request.expected_revision,
        )?;
        let execution_request =
            read_request_tx(&tx, &request.owner_device_id, &request.reservation_id)?
                .ok_or(CoordinationError::UnknownWorkEntity)?;
        let response = ExecutionResponse {
            result_code: "released".into(),
            request: Some(execution_request.clone()),
            claim: Some(stored),
            payload_hash: None,
            durable: true,
        };
        let receipt = execution_receipt(
            &request.effect_id,
            &claim.execution_device_id,
            &execution_request,
            &response,
            Utc::now(),
        )?;
        insert_effect_receipt_tx(&tx, &receipt)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(ExecutionReceiptOutcome {
            response,
            duplicate: false,
        })
    }

    pub fn query_execution(
        &self,
        owner_device_id: &str,
        reservation_id: &str,
    ) -> CoordinationResult<ExecutionResponse> {
        let request = read_request_tx(&self.conn, owner_device_id, reservation_id)?;
        let claim = match request
            .as_ref()
            .and_then(|request| request.claim_id.as_deref())
        {
            Some(claim_id) => read_claim_tx(&self.conn, claim_id)?,
            None => None,
        };
        let durable = request.is_some();
        Ok(ExecutionResponse {
            result_code: if durable { "ok" } else { "not_found" }.into(),
            request,
            claim,
            payload_hash: None,
            durable,
        })
    }

    pub fn query_execution_effect(
        &self,
        owner_device_id: &str,
        reservation_id: &str,
        effect_id: &str,
    ) -> CoordinationResult<ExecutionResponse> {
        let receipt = read_effect_receipt_tx(&self.conn, owner_device_id, effect_id)?;
        match receipt {
            Some(receipt) if receipt.reservation_id == reservation_id => {
                decode_execution_receipt(&receipt)
            }
            Some(_) => Err(CoordinationError::InvalidWorkEntity("query_identity")),
            None => Ok(ExecutionResponse {
                result_code: "not_found".into(),
                request: None,
                claim: None,
                payload_hash: None,
                durable: false,
            }),
        }
    }

    pub fn record_effect_receipt(&mut self, receipt: &EffectReceipt) -> CoordinationResult<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let inserted = insert_effect_receipt_tx(&tx, receipt)?;
        if inserted {
            bump_work_revision(&tx)?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub fn effect_receipt(
        &self,
        owner_device_id: &str,
        effect_id: &str,
    ) -> CoordinationResult<Option<EffectReceipt>> {
        read_effect_receipt_tx(&self.conn, owner_device_id, effect_id)
    }
}

pub(super) fn check_held_resource_conflicts(
    conn: &rusqlite::Connection,
    claim: &ExecutionClaim,
) -> CoordinationResult<()> {
    let mut statement=conn.prepare("SELECT claim_id FROM execution_claims WHERE execution_device_id=?1 AND occupancy='held' AND claim_id!=?2")?;
    let ids = statement
        .query_map(params![claim.execution_device_id, claim.claim_id], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for id in ids {
        let other = read_claim_tx(conn, &id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if same_instance(&other.agent_instance, &claim.agent_instance)
            || other.blocks_scope(&claim.resource_scope)
        {
            return Err(CoordinationError::InvalidWorkEntity(
                "gate_resource_conflict",
            ));
        }
    }
    Ok(())
}

pub(super) fn release_execution_claim_tx(
    tx: &rusqlite::Transaction<'_>,
    claim_id: &str,
    reason: ReleaseReason,
    evidence_id: Option<&str>,
    expected_revision: u64,
) -> CoordinationResult<ExecutionClaim> {
    let claim = read_claim_tx(tx, claim_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
    if claim.revision != expected_revision || claim.occupancy != ClaimOccupancy::Held {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    validate_release(tx, &claim, reason, evidence_id)?;
    let state = if reason == ReleaseReason::CancelledBeforeDelivery {
        ClaimExecutionState::Reserved
    } else {
        ClaimExecutionState::Stopped
    };
    let released_at = Utc::now();
    let changed = tx.execute(
        "UPDATE execution_claims SET occupancy = 'released', execution_state = ?1, \
         release_reason = ?2, release_evidence_id = ?3, released_at = ?4, \
         revision = revision + 1 WHERE claim_id = ?5 AND occupancy = 'held' \
         AND revision = ?6 AND confirmed = 1",
        params![
            super::store_work::enum_text(&state)?,
            super::store_work::enum_text(&reason)?,
            evidence_id,
            format_timestamp(released_at),
            claim_id,
            expected_revision as i64,
        ],
    )?;
    if changed != 1 {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    let stored = read_claim_tx(tx, claim_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
    update_request_claim_tx(tx, &stored, ReservationState::Released)?;
    update_reservation_claim_tx(tx, &stored, ReservationState::Released)?;
    Ok(stored)
}

pub(super) fn execution_receipt(
    effect_id: &str,
    execution_device_id: &str,
    request: &ExecutionRequest,
    response: &ExecutionResponse,
    received_at: chrono::DateTime<Utc>,
) -> CoordinationResult<EffectReceipt> {
    let state = match response.result_code.as_str() {
        "accepted" | "released" => ReceiptState::Accepted,
        "denied" => ReceiptState::Denied,
        "unknown" => ReceiptState::Unknown,
        _ => return Err(CoordinationError::InvalidWorkEntity("receipt_result_code")),
    };
    let claim = response.claim.as_ref();
    let receipt = EffectReceipt {
        effect_id: effect_id.to_owned(),
        owner_device_id: request.owner_device_id.clone(),
        assignment_id: request.assignment_id.clone(),
        reservation_id: request.reservation_id.clone(),
        coordinator_epoch: request.coordinator_epoch,
        execution_device_id: execution_device_id.to_owned(),
        execution_epoch: claim
            .map(|claim| claim.execution_epoch)
            .or(request.execution_epoch)
            .unwrap_or(0),
        claim_id: claim
            .map(|claim| claim.claim_id.clone())
            .or_else(|| request.claim_id.clone()),
        claim_revision: claim.map(|claim| claim.revision).or(request.claim_revision),
        agent_instance: request.agent_instance.clone(),
        request_fingerprint: request.request_fingerprint.clone(),
        state,
        result_code: response.result_code.clone(),
        receipt_json: to_json(response)?,
        received_at,
    };
    if let Some(code) = validate_receipt(&receipt) {
        return Err(CoordinationError::InvalidWorkEntity(code));
    }
    Ok(receipt)
}

pub(super) fn decode_execution_receipt(
    receipt: &EffectReceipt,
) -> CoordinationResult<ExecutionResponse> {
    let mut response: ExecutionResponse = serde_json::from_str(&receipt.receipt_json)
        .map_err(|_| CoordinationError::InvalidWorkEntity("receipt_payload"))?;
    if response.result_code != receipt.result_code
        || response.request.as_ref().is_some_and(|request| {
            request.owner_device_id != receipt.owner_device_id
                || request.assignment_id != receipt.assignment_id
                || request.reservation_id != receipt.reservation_id
                || request.request_fingerprint != receipt.request_fingerprint
        })
        || response.claim.as_ref().is_some_and(|claim| {
            Some(claim.claim_id.as_str()) != receipt.claim_id.as_deref()
                || claim.current_assignment_id != receipt.assignment_id
                || claim.reservation_id.as_deref() != Some(receipt.reservation_id.as_str())
        })
    {
        return Err(CoordinationError::InvalidWorkEntity("receipt_payload"));
    }
    response.durable = true;
    Ok(response)
}

pub(super) fn insert_effect_receipt_tx(
    conn: &rusqlite::Connection,
    receipt: &EffectReceipt,
) -> CoordinationResult<bool> {
    if let Some(code) = validate_receipt(receipt) {
        return Err(CoordinationError::InvalidWorkEntity(code));
    }
    let changed = conn.execute(
        "INSERT INTO execution_effect_receipts(effect_id, owner_device_id, assignment_id, \
         reservation_id, coordinator_epoch, execution_device_id, execution_epoch, claim_id, \
         claim_revision, agent_instance_json, request_fingerprint, state, result_code, \
         receipt_json, received_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, \
         ?12, ?13, ?14, ?15) ON CONFLICT(owner_device_id, effect_id) DO NOTHING",
        params![
            receipt.effect_id,
            receipt.owner_device_id,
            receipt.assignment_id,
            receipt.reservation_id,
            receipt.coordinator_epoch as i64,
            receipt.execution_device_id,
            receipt.execution_epoch as i64,
            receipt.claim_id,
            receipt.claim_revision.map(|value| value as i64),
            to_json(&receipt.agent_instance)?,
            receipt.request_fingerprint,
            super::store_work::enum_text(&receipt.state)?,
            receipt.result_code,
            receipt.receipt_json,
            format_timestamp(receipt.received_at),
        ],
    )?;
    Ok(changed > 0)
}

pub(super) fn read_effect_receipt_tx(
    conn: &rusqlite::Connection,
    owner_device_id: &str,
    effect_id: &str,
) -> CoordinationResult<Option<EffectReceipt>> {
    Ok(conn
        .prepare(
            "SELECT effect_id, owner_device_id, assignment_id, reservation_id, \
             coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision, \
             agent_instance_json, request_fingerprint, state, result_code, receipt_json, \
             received_at FROM execution_effect_receipts \
             WHERE owner_device_id = ?1 AND effect_id = ?2",
        )?
        .query_row(params![owner_device_id, effect_id], |row| {
            Ok(EffectReceipt {
                effect_id: row.get(0)?,
                owner_device_id: row.get(1)?,
                assignment_id: row.get(2)?,
                reservation_id: row.get(3)?,
                coordinator_epoch: row.get::<_, i64>(4)?.try_into().unwrap_or(0),
                execution_device_id: row.get(5)?,
                execution_epoch: row.get::<_, i64>(6)?.try_into().unwrap_or(0),
                claim_id: row.get(7)?,
                claim_revision: row
                    .get::<_, Option<i64>>(8)?
                    .and_then(|v| v.try_into().ok()),
                agent_instance: parse_row_json(row, 9)?,
                request_fingerprint: row.get(10)?,
                state: super::store_work::parse_enum(row, 11)?,
                result_code: row.get(12)?,
                receipt_json: row.get(13)?,
                received_at: parse_row_timestamp(row, 14)?,
            })
        })
        .optional()?)
}

pub(super) fn reserve_execution_tx(
    tx: &rusqlite::Transaction<'_>,
    request: &ExecutionRequest,
    target: &ReservationTarget,
    cancellation_histories: &mut std::collections::HashMap<
        String,
        std::sync::Arc<crate::agents::state_registry::CancellationObservationHistory>,
    >,
) -> CoordinationResult<ReserveOutcome> {
    if let Some(code) = validate_request(request) {
        return Err(CoordinationError::InvalidWorkEntity(code));
    }
    if request.state != ReservationState::Prepared
        || request.claim_id.is_some()
        || request.execution_epoch.is_some()
        || request.claim_revision.is_some()
        || request.denial_code.is_some()
        || request.revision != 1
    {
        return Err(CoordinationError::InvalidWorkEntity(
            "reservation_request_state",
        ));
    }
    let expected_fingerprint = crate::coordination::execution::request_fingerprint(
        &request.assignment_id,
        &request.owner_device_id,
        request.coordinator_epoch,
        &target.device_id,
        &request.agent_instance,
        &request.resource_scope,
    );
    if request.request_fingerprint != expected_fingerprint {
        return Err(CoordinationError::InvalidWorkEntity(
            "reservation_fingerprint",
        ));
    }
    if let Some(existing) = read_request_tx(tx, &request.owner_device_id, &request.reservation_id)?
    {
        if existing.request_fingerprint != request.request_fingerprint
            || existing.assignment_id != request.assignment_id
            || existing.coordinator_epoch != request.coordinator_epoch
            || existing.resource_scope != request.resource_scope
            || !same_instance(&existing.agent_instance, &request.agent_instance)
        {
            return Err(CoordinationError::InvalidWorkEntity(
                "reservation_identity_conflict",
            ));
        }
        let claim = match &existing.claim_id {
            Some(claim_id) => read_claim_tx(tx, claim_id)?,
            None => None,
        };
        return Ok(ReserveOutcome {
            request: existing,
            claim,
            duplicate: true,
        });
    }

    let denial = target_denial(target, request, tx)?;
    let received_at = Utc::now();
    if let Some(denial_code) = denial {
        let denied = ExecutionRequest {
            state: ReservationState::Denied,
            claim_id: None,
            execution_epoch: None,
            claim_revision: None,
            denial_code: Some(denial_code),
            received_at,
            revision: 1,
            ..request.clone()
        };
        insert_request_tx(tx, &denied)?;
        return Ok(ReserveOutcome {
            request: denied,
            claim: None,
            duplicate: false,
        });
    }

    let claim = ExecutionClaim {
        claim_id: format!("clm_{}", Uuid::new_v4().simple()),
        reservation_id: Some(request.reservation_id.clone()),
        current_assignment_id: request.assignment_id.clone(),
        coordinator_device_id: request.owner_device_id.clone(),
        coordinator_epoch: request.coordinator_epoch,
        execution_device_id: target.device_id.clone(),
        execution_epoch: 1,
        agent_instance: request.agent_instance.clone(),
        resource_scope: request.resource_scope.clone(),
        execution_state: ClaimExecutionState::Reserved,
        occupancy: ClaimOccupancy::Held,
        confirmed: true,
        release_reason: None,
        release_evidence_id: None,
        created_at: received_at,
        released_at: None,
        revision: 1,
    };
    let accepted = ExecutionRequest {
        state: ReservationState::Accepted,
        claim_id: Some(claim.claim_id.clone()),
        execution_epoch: Some(claim.execution_epoch),
        claim_revision: Some(claim.revision),
        denial_code: None,
        received_at,
        revision: 1,
        ..request.clone()
    };
    if let Some(code) = validate_claim(&claim) {
        return Err(CoordinationError::InvalidWorkEntity(code));
    }
    insert_claim_tx(tx, &claim)?;
    insert_request_tx(tx, &accepted)?;
    super::store_release::record_reserve_contract_tx(
        tx,
        &accepted,
        &claim,
        &target.cancellation_history,
    )?;
    cancellation_histories.insert(claim.claim_id.clone(), target.cancellation_history.clone());
    Ok(ReserveOutcome {
        request: accepted,
        claim: Some(claim),
        duplicate: false,
    })
}

fn validate_release(
    conn: &rusqlite::Connection,
    claim: &ExecutionClaim,
    reason: ReleaseReason,
    evidence_id: Option<&str>,
) -> CoordinationResult<()> {
    if !claim.confirmed {
        return Err(CoordinationError::InvalidWorkEntity("release_unconfirmed"));
    }
    let valid_state = match reason {
        ReleaseReason::CancelledBeforeDelivery => {
            claim.execution_state == ClaimExecutionState::Reserved
        }
        ReleaseReason::Completed => claim.execution_state == ClaimExecutionState::Running,
        ReleaseReason::Failed | ReleaseReason::Stopped => matches!(
            claim.execution_state,
            ClaimExecutionState::Running
                | ClaimExecutionState::StopRequested
                | ClaimExecutionState::Stopping
                | ClaimExecutionState::Unknown
        ),
        ReleaseReason::Exited => true,
    };
    if !valid_state {
        return Err(CoordinationError::InvalidWorkEntity("release_state"));
    }
    let evidence_id =
        evidence_id.ok_or(CoordinationError::InvalidWorkEntity("release_evidence"))?;
    let evidence = super::store_work::read_evidence_tx(conn, evidence_id)?
        .ok_or(CoordinationError::InvalidWorkEntity("release_evidence"))?;
    let expected_kind = match reason {
        ReleaseReason::CancelledBeforeDelivery => EvidenceKind::DeliveryCancellation,
        ReleaseReason::Completed => EvidenceKind::TaskCompletion,
        ReleaseReason::Failed => EvidenceKind::TaskFailure,
        ReleaseReason::Stopped => EvidenceKind::TaskStop,
        ReleaseReason::Exited => EvidenceKind::ProcessExit,
    };
    if !evidence.valid
        || evidence.kind != expected_kind
        || evidence
            .agent_instance
            .as_ref()
            .is_none_or(|instance| !same_instance(instance, &claim.agent_instance))
    {
        return Err(CoordinationError::InvalidWorkEntity("release_evidence"));
    }
    if let Some(assignment) =
        super::store_work::read_assignment_tx(conn, &claim.current_assignment_id)?
    {
        if assignment.active_children != 0
            || (reason != ReleaseReason::CancelledBeforeDelivery
                && assignment.state != crate::coordination::work::AssignmentState::Ended)
        {
            return Err(CoordinationError::InvalidWorkEntity("release_children"));
        }
    }
    if let Some(reservation_id) = claim.reservation_id.as_deref() {
        if reason == ReleaseReason::CancelledBeforeDelivery {
            let delivered: Option<String> = conn
                .prepare(
                    "SELECT effect_id FROM execution_outbox_effects WHERE reservation_id = ?1 \
                     AND kind IN ('terminal_write', 'runtime_config') \
                     AND state != 'dropped' LIMIT 1",
                )?
                .query_row(params![reservation_id], |row| row.get(0))
                .optional()?;
            if delivered.is_some() {
                return Err(CoordinationError::InvalidWorkEntity("release_delivered"));
            }
        } else {
            let in_flight: Option<String> = conn
                .prepare(
                    "SELECT effect_id FROM execution_outbox_effects WHERE reservation_id = ?1 \
                     AND kind IN ('terminal_write', 'runtime_config') \
                     AND state IN ('pending', 'executing', 'ambiguous') LIMIT 1",
                )?
                .query_row(params![reservation_id], |row| row.get(0))
                .optional()?;
            if in_flight.is_some() {
                return Err(CoordinationError::InvalidWorkEntity("release_in_flight"));
            }
        }
        let unknown_receipt: Option<String> = conn
            .prepare(
                "SELECT effect_id FROM execution_effect_receipts WHERE reservation_id = ?1 \
                 AND state = 'unknown' LIMIT 1",
            )?
            .query_row(params![reservation_id], |row| row.get(0))
            .optional()?;
        if unknown_receipt.is_some() {
            return Err(CoordinationError::InvalidWorkEntity(
                "release_receipt_unknown",
            ));
        }
    }
    Ok(())
}

pub(super) fn update_request_claim_tx(
    tx: &rusqlite::Transaction<'_>,
    claim: &ExecutionClaim,
    state: ReservationState,
) -> CoordinationResult<()> {
    let Some(reservation_id) = claim.reservation_id.as_deref() else {
        return Ok(());
    };
    tx.execute(
        "UPDATE execution_requests SET state = ?1, execution_epoch = ?2, claim_revision = ?3, \
         revision = revision + 1 WHERE owner_device_id = ?4 AND reservation_id = ?5",
        params![
            super::store_work::enum_text(&state)?,
            claim.execution_epoch as i64,
            claim.revision as i64,
            claim.coordinator_device_id,
            reservation_id,
        ],
    )?;
    Ok(())
}

fn update_reservation_claim_tx(
    tx: &rusqlite::Transaction<'_>,
    claim: &ExecutionClaim,
    state: ReservationState,
) -> CoordinationResult<()> {
    tx.execute(
        "UPDATE execution_reservations SET state = ?1, execution_epoch = ?2, \
         claim_revision = ?3, revision = revision + 1 WHERE claim_id = ?4",
        params![
            super::store_work::enum_text(&state)?,
            claim.execution_epoch as i64,
            claim.revision as i64,
            claim.claim_id,
        ],
    )?;
    Ok(())
}

pub(super) fn same_instance(left: &AgentInstanceKey, right: &AgentInstanceKey) -> bool {
    left.device_id == right.device_id
        && left.pane_id == right.pane_id
        && left.agent_id == right.agent_id
        && left.generation == right.generation
}

fn target_denial(
    target: &ReservationTarget,
    request: &ExecutionRequest,
    tx: &rusqlite::Transaction<'_>,
) -> CoordinationResult<Option<DenialCode>> {
    if request.owner_device_id == target.device_id {
        if request.coordinator_epoch != read_meta_u64(tx, "task_scheduling_writer_epoch")? {
            return Ok(Some(DenialCode::Denied));
        }
    } else {
        let latest_epoch: Option<i64> = tx
            .prepare(
                "SELECT MAX(coordinator_epoch) FROM execution_requests WHERE owner_device_id = ?1",
            )?
            .query_row(params![request.owner_device_id], |row| row.get(0))?;
        if latest_epoch
            .and_then(|epoch| u64::try_from(epoch).ok())
            .is_some_and(|epoch| request.coordinator_epoch < epoch)
        {
            return Ok(Some(DenialCode::Denied));
        }
    }
    if target.device_id != request.agent_instance.device_id
        || target.pane_id != request.agent_instance.pane_id
        || target.agent_id != request.agent_instance.agent_id
        || target.generation != request.agent_instance.generation
        || !target.alive
    {
        return Ok(Some(DenialCode::Denied));
    }
    if target.observed_busy {
        return Ok(Some(DenialCode::Busy));
    }
    let mut statement = tx.prepare(&format!(
        "SELECT {CLAIM_COLUMNS} FROM execution_claims \
         WHERE execution_device_id = ?1 AND occupancy = 'held'"
    ))?;
    let rows = statement.query_map(params![target.device_id], read_claim_row)?;
    for claim in rows {
        let claim = claim?;
        let instance = &claim.agent_instance;
        if instance.device_id == target.device_id
            && instance.pane_id == target.pane_id
            && instance.agent_id == target.agent_id
            && instance.generation == target.generation
        {
            return Ok(Some(DenialCode::Busy));
        }
        if claim.blocks_scope(&request.resource_scope) {
            return Ok(Some(DenialCode::Busy));
        }
    }
    Ok(None)
}

pub(super) fn insert_claim_tx(
    tx: &rusqlite::Transaction<'_>,
    claim: &ExecutionClaim,
) -> CoordinationResult<()> {
    let (device_id, pane_id, agent_id, generation) =
        super::store_work::instance_key(&claim.agent_instance);
    tx.execute(
        "INSERT INTO execution_claims(claim_id, reservation_id, current_assignment_id, \
         coordinator_device_id, coordinator_epoch, execution_device_id, execution_epoch, \
         agent_instance_json, agent_device_id, pane_id, agent_id, generation, resource_scope_json, \
         execution_state, occupancy, confirmed, release_reason, release_evidence_id, created_at, \
         released_at, revision) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, \
         ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
        params![
            claim.claim_id,
            claim.reservation_id,
            claim.current_assignment_id,
            claim.coordinator_device_id,
            claim.coordinator_epoch as i64,
            claim.execution_device_id,
            claim.execution_epoch as i64,
            to_json(&claim.agent_instance)?,
            device_id,
            pane_id,
            agent_id,
            generation,
            to_json(&claim.resource_scope)?,
            super::store_work::enum_text(&claim.execution_state)?,
            super::store_work::enum_text(&claim.occupancy)?,
            if claim.confirmed { 1 } else { 0 },
            claim
                .release_reason
                .map(|reason| super::store_work::enum_text(&reason))
                .transpose()?,
            claim.release_evidence_id,
            format_timestamp(claim.created_at),
            claim.released_at.map(format_timestamp),
            claim.revision as i64,
        ],
    )?;
    Ok(())
}

pub(super) fn insert_request_tx(
    tx: &rusqlite::Transaction<'_>,
    request: &ExecutionRequest,
) -> CoordinationResult<()> {
    tx.execute(
        "INSERT INTO execution_requests(owner_device_id, reservation_id, coordinator_epoch, \
         assignment_id, agent_instance_json, resource_scope_json, request_fingerprint, state, \
         claim_id, execution_epoch, claim_revision, denial_code, received_at, revision) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            request.owner_device_id,
            request.reservation_id,
            request.coordinator_epoch as i64,
            request.assignment_id,
            to_json(&request.agent_instance)?,
            to_json(&request.resource_scope)?,
            request.request_fingerprint,
            super::store_work::enum_text(&request.state)?,
            request.claim_id,
            request.execution_epoch.map(|value| value as i64),
            request.claim_revision.map(|value| value as i64),
            request
                .denial_code
                .map(|code| super::store_work::enum_text(&code))
                .transpose()?,
            format_timestamp(request.received_at),
            request.revision as i64,
        ],
    )?;
    Ok(())
}

pub(super) fn read_claim_tx(
    conn: &rusqlite::Connection,
    claim_id: &str,
) -> CoordinationResult<Option<ExecutionClaim>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {CLAIM_COLUMNS} FROM execution_claims WHERE claim_id = ?1"
        ))?
        .query_row(params![claim_id], read_claim_row)
        .optional()?)
}

pub(super) fn read_request_tx(
    conn: &rusqlite::Connection,
    owner_device_id: &str,
    reservation_id: &str,
) -> CoordinationResult<Option<ExecutionRequest>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {REQUEST_COLUMNS} FROM execution_requests \
             WHERE owner_device_id = ?1 AND reservation_id = ?2"
        ))?
        .query_row(params![owner_device_id, reservation_id], read_request_row)
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::execution::{
        request_fingerprint, DenialCode, ReceiptState, ResourceScope,
    };
    use tempfile::tempdir;

    fn store() -> (tempfile::TempDir, WorkStore) {
        let directory = tempdir().expect("tempdir");
        let store = WorkStore::open(directory.path().join("work.sqlite3")).expect("store");
        store
            .conn
            .execute_batch(
                "UPDATE meta SET value = 'coordination' WHERE key = 'scheduling_authority';
                 UPDATE meta SET value = '1' WHERE key = 'task_scheduling_writer_epoch';",
            )
            .expect("authority");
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

    fn scope(resources: &[&str]) -> ResourceScope {
        ResourceScope::new(resources.iter().map(|value| (*value).to_owned())).expect("scope")
    }

    fn request(reservation_id: &str, assignment_id: &str, resources: &[&str]) -> ExecutionRequest {
        let agent_instance = instance();
        let resource_scope = scope(resources);
        ExecutionRequest {
            reservation_id: reservation_id.into(),
            owner_device_id: "device-a".into(),
            coordinator_epoch: 1,
            assignment_id: assignment_id.into(),
            request_fingerprint: request_fingerprint(
                assignment_id,
                "device-a",
                1,
                "device-a",
                &agent_instance,
                &resource_scope,
            ),
            agent_instance,
            resource_scope,
            state: ReservationState::Prepared,
            claim_id: None,
            execution_epoch: None,
            claim_revision: None,
            denial_code: None,
            received_at: Utc::now(),
            revision: 1,
        }
    }

    fn refingerprint(request: &mut ExecutionRequest) {
        let fingerprint = request_fingerprint(
            &request.assignment_id,
            &request.owner_device_id,
            request.coordinator_epoch,
            &request.agent_instance.device_id,
            &request.agent_instance,
            &request.resource_scope,
        );
        request.request_fingerprint = fingerprint;
    }

    fn release_evidence(store: &mut WorkStore, id: &str, kind: EvidenceKind) {
        store
            .record_execution_evidence(&Evidence {
                evidence_id: id.into(),
                kind,
                source: "execution_registry:verified".into(),
                agent_instance: Some(instance()),
                observed_at: Utc::now(),
                acceptance_id: None,
                summary: "verified execution transition".into(),
                content_hash: Some("d".repeat(64)),
                valid: true,
            })
            .expect("release evidence");
    }

    fn target(observed_busy: bool) -> ReservationTarget {
        ReservationTarget {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            generation: "1:1".into(),
            alive: true,
            observed_busy,
            cancellation_history:
                crate::agents::state_registry::CancellationObservationHistory::new(false),
        }
    }

    fn observed_claim() -> ExecutionClaim {
        ExecutionClaim {
            claim_id: "clm_observed".into(),
            reservation_id: None,
            current_assignment_id: "obs_1".into(),
            coordinator_device_id: "device-a".into(),
            coordinator_epoch: 0,
            execution_device_id: "device-a".into(),
            execution_epoch: 1,
            agent_instance: instance(),
            resource_scope: scope(&["repo/a"]),
            execution_state: ClaimExecutionState::Running,
            occupancy: ClaimOccupancy::Held,
            confirmed: true,
            release_reason: None,
            release_evidence_id: None,
            created_at: Utc::now(),
            released_at: None,
            revision: 1,
        }
    }

    #[test]
    fn a_second_reservation_for_the_same_instance_is_busy() {
        let (_directory, mut store) = store();
        let first = store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(false))
            .expect("first");
        assert!(first.claim.is_some());
        let second = store
            .reserve_execution(&request("rsv_2", "as_2", &[]), &target(false))
            .expect("second");
        assert_eq!(second.request.denial_code, Some(DenialCode::Busy));
        assert!(second.claim.is_none());
        assert_eq!(store.held_claims("device-a").expect("held").len(), 1);
    }

    #[test]
    fn overlapping_resources_across_instances_are_busy() {
        let (_directory, mut store) = store();
        store
            .reserve_execution(&request("rsv_1", "as_1", &["repo/a"]), &target(false))
            .expect("first");
        let mut other = request("rsv_2", "as_2", &["repo/a"]);
        other.agent_instance.pane_id = "pane-2".into();
        refingerprint(&mut other);
        let mut other_target = target(false);
        other_target.pane_id = "pane-2".into();
        let second = store
            .reserve_execution(&other, &other_target)
            .expect("second");
        assert_eq!(second.request.denial_code, Some(DenialCode::Busy));
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn nonexistent_case_and_unicode_path_aliases_cannot_hold_two_claims() {
        for (left, right) in [
            ("/repo/src/NewFile.ts", "/repo/src/newfile.ts"),
            ("/repo/src/CAFÉ.ts", "/repo/src/cafe\u{301}.ts"),
            ("/repo/src/Straße.ts", "/repo/src/STRASSE.ts"),
        ] {
            let (_directory, mut store) = store();
            store
                .reserve_execution(&request("rsv_1", "as_1", &[left]), &target(false))
                .unwrap();
            let mut other = request("rsv_2", "as_2", &[right]);
            other.agent_instance.pane_id = "pane-2".into();
            refingerprint(&mut other);
            let mut second_target = target(false);
            second_target.pane_id = "pane-2".into();
            let second = store.reserve_execution(&other, &second_target).unwrap();
            assert_eq!(
                second.request.denial_code,
                Some(DenialCode::Busy),
                "{left} aliases {right}"
            );
            assert_eq!(store.held_claims("device-a").unwrap().len(), 1);
        }
        assert!(!scope(&["name:GPU"]).overlaps(&scope(&["name:gpu"])));
    }

    #[test]
    fn observed_activity_blocks_new_reservations() {
        let (_directory, mut store) = store();
        let outcome = store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(true))
            .expect("reserve");
        assert_eq!(outcome.request.denial_code, Some(DenialCode::Busy));
        assert!(outcome.claim.is_none());
    }

    #[test]
    fn replaying_the_same_reservation_returns_the_original_claim() {
        let (_directory, mut store) = store();
        let first = store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(false))
            .expect("first");
        let replay = store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(false))
            .expect("replay");
        assert!(replay.duplicate);
        assert_eq!(
            replay.claim.as_ref().map(|claim| &claim.claim_id),
            first.claim.as_ref().map(|claim| &claim.claim_id)
        );
    }

    #[test]
    fn a_mismatched_fingerprint_is_an_identity_conflict() {
        let (_directory, mut store) = store();
        store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(false))
            .expect("first");
        let mut changed = request("rsv_1", "as_1", &[]);
        changed.request_fingerprint = "b".repeat(64);
        let error = store
            .reserve_execution(&changed, &target(false))
            .expect_err("conflict");
        assert_eq!(error.code(), "invalid_work_entity");
    }

    #[test]
    fn release_frees_the_instance_and_requires_the_expected_revision() {
        let (_directory, mut store) = store();
        let first = store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(false))
            .expect("first");
        let claim = first.claim.expect("claim");
        let claim = store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .expect("running");
        release_evidence(&mut store, "ev_complete", EvidenceKind::TaskCompletion);
        let error = store
            .release_execution_claim(
                &claim.claim_id,
                ReleaseReason::Completed,
                Some("ev_complete"),
                claim.revision + 5,
            )
            .expect_err("stale revision");
        assert_eq!(error.code(), "work_revision_conflict");
        let released = store
            .release_execution_claim(
                &claim.claim_id,
                ReleaseReason::Completed,
                Some("ev_complete"),
                claim.revision,
            )
            .expect("release");
        assert_eq!(released.occupancy, ClaimOccupancy::Released);
        assert_eq!(released.release_reason, Some(ReleaseReason::Completed));
        let next = store
            .reserve_execution(&request("rsv_2", "as_2", &[]), &target(false))
            .expect("second");
        assert!(next.claim.is_some());
    }

    #[test]
    fn continuation_keeps_the_claim_and_bumps_the_execution_epoch() {
        let (_directory, mut store) = store();
        let first = store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(false))
            .expect("first");
        let claim = first.claim.expect("claim");
        let continued = store
            .continue_execution_claim(&claim.claim_id, "as_2", claim.revision)
            .expect("continue");
        assert_eq!(continued.claim_id, claim.claim_id);
        assert_eq!(continued.execution_epoch, claim.execution_epoch + 1);
        assert_eq!(continued.current_assignment_id, "as_2");
        assert!(continued.is_held());
    }

    #[test]
    fn cross_home_reservations_still_have_one_execution_owner() {
        let (_directory, mut store) = store();
        let mut first = request("rsv_1", "as_1", &[]);
        first.owner_device_id = "home-a".into();
        refingerprint(&mut first);
        let mut second = request("rsv_2", "as_2", &[]);
        second.owner_device_id = "home-b".into();
        refingerprint(&mut second);
        assert!(store
            .reserve_execution(&first, &target(false))
            .expect("first")
            .claim
            .is_some());
        let denied = store
            .reserve_execution(&second, &target(false))
            .expect("second");
        assert_eq!(denied.request.denial_code, Some(DenialCode::Busy));
        assert!(denied.claim.is_none());
        assert_eq!(store.held_claims("device-a").expect("held").len(), 1);
    }

    #[test]
    fn remote_registry_is_independent_of_local_legacy_scheduling() {
        let directory = tempdir().expect("tempdir");
        let mut store = WorkStore::open(directory.path().join("work.sqlite3")).expect("store");
        let mut remote = request("rsv_remote", "as_remote", &[]);
        remote.owner_device_id = "device-b".into();
        refingerprint(&mut remote);
        let outcome = store
            .reserve_execution(&remote, &target(false))
            .expect("remote reserve");
        assert!(outcome.claim.is_some());
        assert_eq!(
            store.scheduling_authority().expect("authority").authority,
            crate::coordination::model::SchedulingAuthority::Legacy
        );
    }

    #[test]
    fn a_fingerprint_is_recomputed_before_the_first_write() {
        let (_directory, mut store) = store();
        let mut changed = request("rsv_1", "as_1", &[]);
        changed.resource_scope = scope(&["repo/other"]);
        let error = store
            .reserve_execution(&changed, &target(false))
            .expect_err("stale fingerprint");
        assert_eq!(error.code(), "invalid_work_entity");
        assert!(store
            .execution_request("device-a", "rsv_1")
            .expect("request")
            .is_none());
        assert!(store.held_claims("device-a").expect("held").is_empty());
    }

    #[test]
    fn denied_replay_returns_the_original_denial_after_the_instance_frees() {
        let (_directory, mut store) = store();
        let first = store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(false))
            .expect("first");
        let denied = store
            .reserve_execution(&request("rsv_2", "as_2", &[]), &target(false))
            .expect("denied");
        assert_eq!(denied.request.denial_code, Some(DenialCode::Busy));
        let claim = first.claim.expect("claim");
        release_evidence(&mut store, "ev_cancel", EvidenceKind::DeliveryCancellation);
        store
            .release_execution_claim(
                &claim.claim_id,
                ReleaseReason::CancelledBeforeDelivery,
                Some("ev_cancel"),
                claim.revision,
            )
            .expect("release");
        let replay = store
            .reserve_execution(&request("rsv_2", "as_2", &[]), &target(false))
            .expect("replay");
        assert!(replay.duplicate);
        assert_eq!(replay.request.denial_code, Some(DenialCode::Busy));
        assert!(replay.claim.is_none());
    }

    #[test]
    fn observed_claims_block_dispatch_and_survive_restart() {
        let (directory, mut store) = store();
        let observed = observed_claim();
        store
            .register_observed_execution(&observed)
            .expect("observed");
        let denied = store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(false))
            .expect("managed reserve");
        assert_eq!(denied.request.denial_code, Some(DenialCode::Busy));
        let path = directory.path().join("work.sqlite3");
        drop(store);
        let mut reopened = WorkStore::open(path).expect("reopen");
        assert_eq!(reopened.held_claims("device-a").expect("held").len(), 1);
        let replay = reopened
            .register_observed_execution(&observed)
            .expect("observed replay");
        assert_eq!(replay.claim_id, observed.claim_id);
        release_evidence(&mut reopened, "ev_observed_stop", EvidenceKind::TaskStop);
        let released = reopened
            .release_execution_claim(
                &observed.claim_id,
                ReleaseReason::Stopped,
                Some("ev_observed_stop"),
                1,
            )
            .expect("release observed");
        assert_eq!(released.occupancy, ClaimOccupancy::Released);
    }

    #[test]
    fn all_five_release_paths_require_matching_structured_evidence() {
        let (_directory, mut store) = store();
        let cases = [
            (
                ReleaseReason::CancelledBeforeDelivery,
                EvidenceKind::DeliveryCancellation,
                false,
            ),
            (ReleaseReason::Completed, EvidenceKind::TaskCompletion, true),
            (ReleaseReason::Failed, EvidenceKind::TaskFailure, true),
            (ReleaseReason::Stopped, EvidenceKind::TaskStop, true),
            (ReleaseReason::Exited, EvidenceKind::ProcessExit, false),
        ];
        for (index, (reason, kind, running)) in cases.into_iter().enumerate() {
            let reservation_id = format!("rsv_{index}");
            let evidence_id = format!("ev_{index}");
            let outcome = store
                .reserve_execution(
                    &request(&reservation_id, &format!("as_{index}"), &[]),
                    &target(false),
                )
                .expect("reserve");
            let mut claim = outcome.claim.expect("claim");
            if running {
                claim = store
                    .mark_execution_running(&claim.claim_id, claim.revision)
                    .expect("running");
            }
            release_evidence(&mut store, &evidence_id, kind);
            let released = store
                .release_execution_claim(
                    &claim.claim_id,
                    reason,
                    Some(&evidence_id),
                    claim.revision,
                )
                .expect("release");
            assert_eq!(released.release_reason, Some(reason));
        }
    }

    #[test]
    fn idle_or_self_report_evidence_never_releases_a_claim() {
        let (_directory, mut store) = store();
        let outcome = store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(false))
            .expect("reserve");
        let claim = outcome.claim.expect("claim");
        let claim = store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .expect("running");
        for (id, kind) in [
            ("ev_idle", EvidenceKind::TerminalObservation),
            ("ev_self", EvidenceKind::NativeReport),
        ] {
            release_evidence(&mut store, id, kind);
            store
                .release_execution_claim(
                    &claim.claim_id,
                    ReleaseReason::Completed,
                    Some(id),
                    claim.revision,
                )
                .expect_err("weak evidence");
        }
        store
            .release_execution_claim(
                &claim.claim_id,
                ReleaseReason::Completed,
                None,
                claim.revision,
            )
            .expect_err("missing evidence");
        assert!(store
            .execution_claim(&claim.claim_id)
            .expect("claim")
            .expect("exists")
            .is_held());
    }

    #[test]
    fn unknown_claims_cannot_be_continued() {
        let (_directory, mut store) = store();
        let outcome = store
            .reserve_execution(&request("rsv_1", "as_1", &[]), &target(false))
            .expect("reserve");
        let claim = outcome.claim.expect("claim");
        store
            .conn
            .execute(
                "UPDATE execution_claims SET execution_state = 'unknown' WHERE claim_id = ?1",
                params![claim.claim_id],
            )
            .expect("unknown fixture");
        store
            .continue_execution_claim(&claim.claim_id, "as_2", claim.revision)
            .expect_err("unknown continuation");
        assert_eq!(
            store
                .execution_claim(&claim.claim_id)
                .expect("claim")
                .expect("exists")
                .execution_epoch,
            1
        );
    }

    #[test]
    fn receipts_are_scoped_to_the_owner_device() {
        let (_directory, mut store) = store();
        let receipt = EffectReceipt {
            effect_id: "eff_1".into(),
            owner_device_id: "device-a".into(),
            assignment_id: "as_1".into(),
            reservation_id: "rsv_1".into(),
            coordinator_epoch: 1,
            execution_device_id: "device-a".into(),
            execution_epoch: 1,
            claim_id: Some("clm_1".into()),
            claim_revision: Some(1),
            agent_instance: instance(),
            request_fingerprint: "a".repeat(64),
            state: ReceiptState::Accepted,
            result_code: "accepted".into(),
            receipt_json: "{}".into(),
            received_at: Utc::now(),
        };
        assert!(store.record_effect_receipt(&receipt).expect("insert"));
        assert!(!store.record_effect_receipt(&receipt).expect("duplicate"));
        assert!(store
            .effect_receipt("device-a", "eff_1")
            .expect("read")
            .is_some());
        assert!(store
            .effect_receipt("device-b", "eff_1")
            .expect("other owner")
            .is_none());
    }

    #[test]
    fn reserve_receipt_replays_the_original_response_after_restart() {
        let (directory, mut store) = store();
        let first = store
            .reserve_execution_with_receipt(
                "eff_reserve",
                &request("rsv_1", "as_1", &[]),
                &target(false),
            )
            .expect("reserve");
        assert!(!first.duplicate);
        let claim = first.response.claim.as_ref().expect("claim");
        store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .expect("running");
        let path = directory.path().join("work.sqlite3");
        drop(store);
        let mut reopened = WorkStore::open(path).expect("reopen");
        let replay = reopened
            .reserve_execution_with_receipt(
                "eff_reserve",
                &request("rsv_1", "as_1", &[]),
                &target(false),
            )
            .expect("replay");
        assert!(replay.duplicate);
        assert_eq!(replay.response, first.response);
        assert_eq!(reopened.held_claims("device-a").expect("held").len(), 1);
        let current = reopened
            .query_execution("device-a", "rsv_1")
            .expect("query");
        assert_eq!(current.result_code, "ok");
        assert_eq!(
            current.claim.expect("current claim").execution_state,
            ClaimExecutionState::Running
        );
    }

    #[test]
    fn release_receipt_is_idempotent_across_restart() {
        let (directory, mut store) = store();
        let reserved = store
            .reserve_execution_with_receipt(
                "eff_reserve",
                &request("rsv_1", "as_1", &[]),
                &target(false),
            )
            .expect("reserve");
        let claim = reserved.response.claim.as_ref().expect("claim");
        let running = store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .expect("running");
        release_evidence(&mut store, "ev_stop", EvidenceKind::TaskStop);
        let release = ReleaseExecutionRequest {
            effect_id: "eff_release".into(),
            owner_device_id: "device-a".into(),
            reservation_id: "rsv_1".into(),
            claim_id: running.claim_id.clone(),
            reason: ReleaseReason::Stopped,
            evidence_id: Some("ev_stop".into()),
            expected_revision: running.revision,
        };
        let first = store
            .release_execution_with_receipt(&release)
            .expect("release");
        let path = directory.path().join("work.sqlite3");
        drop(store);
        let mut reopened = WorkStore::open(path).expect("reopen");
        let replay = reopened
            .release_execution_with_receipt(&release)
            .expect("release replay");
        assert!(replay.duplicate);
        assert_eq!(replay.response, first.response);
        assert_eq!(
            replay.response.claim.expect("released").occupancy,
            ClaimOccupancy::Released
        );
    }
}
