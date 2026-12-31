// 未投递取消由执行端同事务判定;超时或控制停止本身不证明执行结束。
use super::store_execution::{
    insert_claim_tx, insert_request_tx, read_claim_tx, read_request_tx, release_execution_claim_tx,
};
use super::{
    bump_work_revision, format_timestamp, CoordinationError, CoordinationResult, WorkStore,
    WorkStoreHandle,
};
use crate::coordination::execution::{
    ClaimExecutionState, ClaimOccupancy, DenialCode, ExecutionClaim, ExecutionRequest,
    ExecutionReservation, ExecutionResponse, ReleaseReason, ReservationState,
};
use crate::coordination::work::{Evidence, EvidenceKind};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};

fn claim_matches_stored(claim: &ExecutionClaim, current: &ExecutionClaim) -> bool {
    let normalize = |c: &ExecutionClaim| {
        let mut normalized = c.clone();
        normalized.created_at = super::canonical_store_timestamp(normalized.created_at);
        normalized.released_at = normalized.released_at.map(super::canonical_store_timestamp);
        normalized
    };
    normalize(claim) == normalize(current)
}
fn invalid() -> CoordinationError {
    CoordinationError::InvalidWorkEntity("cancellation_identity")
}
fn request_matches(left: &ExecutionRequest, right: &ExecutionRequest) -> bool {
    left.owner_device_id == right.owner_device_id
        && left.reservation_id == right.reservation_id
        && left.assignment_id == right.assignment_id
        && left.coordinator_epoch == right.coordinator_epoch
        && left.agent_instance == right.agent_instance
        && left.request_fingerprint == right.request_fingerprint
        && left.resource_scope == right.resource_scope
}
fn response(
    request: ExecutionRequest,
    claim: Option<crate::coordination::execution::ExecutionClaim>,
    code: &str,
) -> ExecutionResponse {
    ExecutionResponse {
        result_code: code.into(),
        request: Some(request),
        claim,
        payload_hash: None,
        durable: true,
    }
}

const RESERVE_CONTRACT_SOURCE: &str = "execution_registry_reserve_contract_v2";
const CANCELLATION_PROOF_SOURCE: &str = "execution_registry_cancel_v2";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LegacyForeignExecutionScope {
    pub project_id: String,
    pub execution_device_id: String,
    pub canonical_root: String,
    pub root_identity: String,
    pub project_revision: u64,
    pub grant_revision: u64,
    pub catalog_revision: String,
    pub declared_write_scope: Vec<String>,
    pub required_resources: Vec<String>,
    pub action_scope: Vec<crate::coordination::work::ActionScope>,
}

fn observation_process_epoch() -> &'static str {
    static EPOCH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    EPOCH.get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
}

// 版本与完整不可变身份绑定。请求state/revision可因停止推进，不能替换这些身份；
// 日期按库的微秒精度归一，避免首次插入与重启读回产生不同hash。
// 保留原跨机版本 8 元组第 7 槽位（`foreign_scope`，当前恒为 None -> JSON null），
// 确保与升级前数据库落盘的 ev_reserve_v2_ / ev_cancel_v2_ 哈希逐字节兼容。
fn cancellation_identity_with_foreign_scope(
    request: &ExecutionRequest,
    claim: &ExecutionClaim,
    foreign_scope: Option<&LegacyForeignExecutionScope>,
) -> String {
    crate::coordination::capabilities::stable_hash(&(
        RESERVE_CONTRACT_SOURCE,
        (
            &request.owner_device_id,
            &request.reservation_id,
            &request.assignment_id,
            request.coordinator_epoch,
            &request.agent_instance,
            &request.resource_scope,
            foreign_scope,
            &request.request_fingerprint,
        ),
        (
            &claim.claim_id,
            &claim.reservation_id,
            &claim.current_assignment_id,
            &claim.coordinator_device_id,
            claim.coordinator_epoch,
            &claim.execution_device_id,
            claim.execution_epoch,
            &claim.agent_instance,
            &claim.resource_scope,
            format_timestamp(claim.created_at),
        ),
    ))
}

fn cancellation_identity(request: &ExecutionRequest, claim: &ExecutionClaim) -> String {
    cancellation_identity_with_foreign_scope(request, claim, None)
}

/// 只在fresh reserve首次插入Claim/request的同一事务中调用；旧请求重放不补签。
pub(super) fn record_reserve_contract_tx(
    conn: &rusqlite::Transaction<'_>,
    request: &ExecutionRequest,
    claim: &ExecutionClaim,
    history: &crate::agents::state_registry::CancellationObservationHistory,
) -> CoordinationResult<()> {
    let identity = cancellation_identity(request, claim);
    super::store_work::insert_evidence_tx(
        conn,
        &Evidence {
            evidence_id: format!("ev_reserve_v2_{identity}"),
            kind: EvidenceKind::NativeReport,
            source: RESERVE_CONTRACT_SOURCE.into(),
            agent_instance: Some(claim.agent_instance.clone()),
            observed_at: claim.created_at,
            acceptance_id: None,
            summary: "执行预留使用持久独立工作围栏契约创建".into(),
            content_hash: Some(crate::coordination::capabilities::stable_hash(&(
                identity,
                observation_process_epoch(),
                history.id(),
            ))),
            valid: true,
        },
    )
}

fn has_current_reserve_contract(
    conn: &Connection,
    request: &ExecutionRequest,
    claim: &ExecutionClaim,
    history: Option<&crate::agents::state_registry::CancellationObservationHistory>,
) -> CoordinationResult<bool> {
    let Some(history) = history.filter(|history| history.clean()) else {
        return Ok(false);
    };
    let identity = cancellation_identity(request, claim);
    Ok(
        super::store_work::read_evidence_tx(conn, &format!("ev_reserve_v2_{identity}"))?
            .is_some_and(|evidence| {
                evidence.valid
                    && evidence.kind == EvidenceKind::NativeReport
                    && evidence.source == RESERVE_CONTRACT_SOURCE
                    && evidence.agent_instance.as_ref() == Some(&claim.agent_instance)
                    && evidence.acceptance_id.is_none()
                    && evidence.content_hash.as_deref()
                        == Some(
                            crate::coordination::capabilities::stable_hash(&(
                                identity.as_str(),
                                observation_process_epoch(),
                                history.id(),
                            ))
                            .as_str(),
                        )
                    && format_timestamp(evidence.observed_at) == format_timestamp(claim.created_at)
            }),
    )
}

// 既有wire的release_evidence_id承载精确版本和身份hash。仅真实零投递事务签出；
// 普通durable/CancelledBeforeDelivery字段、cap版本或旧SQLite重放都不补此证明。
pub(super) fn cancellation_proof_id_with_legacy_foreign_scope(
    request: &ExecutionRequest,
    claim: &ExecutionClaim,
    released_revision: u64,
    foreign_scope: Option<&LegacyForeignExecutionScope>,
) -> String {
    let hash = crate::coordination::capabilities::stable_hash(&(
        CANCELLATION_PROOF_SOURCE,
        cancellation_identity_with_foreign_scope(request, claim, foreign_scope),
        released_revision,
    ));
    format!("ev_cancel_v2_{hash}")
}

pub(super) fn cancellation_proof_id(
    request: &ExecutionRequest,
    claim: &ExecutionClaim,
    released_revision: u64,
) -> String {
    cancellation_proof_id_with_legacy_foreign_scope(request, claim, released_revision, None)
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> CoordinationResult<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_legacy_foreign_scope(
    conn: &Connection,
    table: &str,
    where_clause: &str,
    params: impl rusqlite::Params,
) -> CoordinationResult<Option<Option<String>>> {
    if !table_has_column(conn, table, "foreign_scope_json")? {
        return Ok(None);
    }
    let sql = format!("SELECT foreign_scope_json FROM {table} WHERE {where_clause} LIMIT 1");
    Ok(conn
        .prepare(&sql)?
        .query_row(params, |row| row.get::<_, Option<String>>(0))
        .optional()?)
}

pub(super) fn matches_cancellation_proof(
    conn: &Connection,
    request: &ExecutionRequest,
    claim: &ExecutionClaim,
    released_revision: u64,
    evidence_id: &str,
) -> CoordinationResult<bool> {
    if !evidence_id.starts_with("ev_cancel_v2_") {
        return Ok(false);
    }
    let req_col = read_legacy_foreign_scope(
        conn,
        "execution_requests",
        "owner_device_id = ?1 AND reservation_id = ?2",
        params![request.owner_device_id, request.reservation_id],
    )?;
    let res_col = read_legacy_foreign_scope(
        conn,
        "execution_reservations",
        "reservation_id = ?1 AND owner_device_id = ?2",
        params![request.reservation_id, request.owner_device_id],
    )?;

    let parse_raw = |raw: &str| serde_json::from_str::<LegacyForeignExecutionScope>(raw).ok();

    let foreign_scope = match (req_col, res_col) {
        (Some(Some(req_raw)), Some(Some(res_raw))) => {
            let (Some(req_scope), Some(res_scope)) = (parse_raw(&req_raw), parse_raw(&res_raw))
            else {
                return Ok(false);
            };
            if req_scope != res_scope {
                return Ok(false);
            }
            Some(req_scope)
        }
        (Some(Some(_)), Some(None)) | (Some(None), Some(Some(_))) => return Ok(false),
        (Some(Some(raw)), None) | (None, Some(Some(raw))) => {
            let Some(scope) = parse_raw(&raw) else {
                return Ok(false);
            };
            Some(scope)
        }
        (Some(None), None) | (None, Some(None)) | (Some(None), Some(None)) | (None, None) => None,
    };

    let expected = cancellation_proof_id_with_legacy_foreign_scope(
        request,
        claim,
        released_revision,
        foreign_scope.as_ref(),
    );
    Ok(evidence_id == expected)
}
impl WorkStore {
    /// 调用者须持实际registry锁直到最终事务提交；本方法不回读registry或输入phase。
    pub(crate) fn cancellation_history_matches(
        &self,
        claim_id: &str,
        target: &crate::coordination::model::AgentInstanceKey,
        entry: Option<&crate::agents::state_registry::AgentInstanceState>,
    ) -> bool {
        let Some(entry) = entry else {
            return false;
        };
        entry.agent_id == target.agent_id
            && entry.observed_instance_checked
            && entry.observed_instance_generation.as_deref() == Some(target.generation.as_str())
            && entry.state == crate::agents::state_registry::AgentRunState::Idle
            && entry.cancellation_history.clean()
            && !entry.history_capacity_exhausted
            && entry.retired_busy_histories.is_empty()
            && self
                .cancellation_histories
                .get(claim_id)
                .is_some_and(|history| {
                    std::sync::Arc::ptr_eq(history, &entry.cancellation_history) && history.clean()
                })
    }

    fn fence_cancellation_observation_gap(
        &mut self,
        original: &ExecutionRequest,
    ) -> CoordinationResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = read_request_tx(&tx, &original.owner_device_id, &original.reservation_id)?
            .ok_or_else(invalid)?;
        if !request_matches(&current, original) {
            return Err(invalid());
        }
        if let Some(claim) = current
            .claim_id
            .as_deref()
            .map(|id| read_claim_tx(&tx, id))
            .transpose()?
            .flatten()
            .filter(|claim| claim.is_held())
        {
            if !super::store_observed::independent_busy_seen(&tx, &claim)? {
                super::store_work::insert_evidence_tx(
                    &tx,
                    &Evidence {
                        evidence_id: super::new_id("ev"),
                        kind: EvidenceKind::TerminalObservation,
                        source: format!("independent_busy:{}", claim.claim_id),
                        agent_instance: Some(claim.agent_instance.clone()),
                        observed_at: Utc::now(),
                        acceptance_id: None,
                        summary: "原实例观察连续性或零投递证明缺失，保留执行占用".into(),
                        content_hash: None,
                        valid: true,
                    },
                )?;
            }
            tx.execute("UPDATE execution_claims SET execution_state='unknown',revision=revision+1 WHERE claim_id=?1 AND occupancy='held' AND execution_state!='unknown'", params![claim.claim_id])?;
            let fenced = read_claim_tx(&tx, &claim.claim_id)?.ok_or_else(invalid)?;
            super::store_execution::update_request_claim_tx(
                &tx,
                &fenced,
                ReservationState::Unknown,
            )?;
            tx.execute("UPDATE execution_outbox_effects SET state=CASE WHEN state='pending' THEN 'dropped' ELSE 'ambiguous' END WHERE claim_id=?1 AND state IN ('pending','executing')",params![claim.claim_id])?;
            bump_work_revision(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// writer_quiescent仅由执行壳持有实际PaneWriteDomain后给出,不是IPC参数。
    pub fn cancel_undelivered_execution(
        &mut self,
        original: &ExecutionRequest,
        writer_quiescent: bool,
    ) -> CoordinationResult<ExecutionResponse> {
        if crate::coordination::execution::validate_request(original).is_some() {
            return Err(invalid());
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = read_request_tx(&tx, &original.owner_device_id, &original.reservation_id)?;
        let Some(current) = current else {
            let mut cancelled = original.clone();
            cancelled.state = ReservationState::Denied;
            cancelled.denial_code = Some(DenialCode::Denied);
            cancelled.claim_id = None;
            cancelled.execution_epoch = None;
            cancelled.claim_revision = None;
            cancelled.revision = 1;
            insert_request_tx(&tx, &cancelled)?;
            bump_work_revision(&tx)?;
            tx.commit()?;
            return Ok(response(cancelled, None, "cancelled_before_delivery"));
        };
        if !request_matches(&current, original) {
            return Err(invalid());
        }
        let claim = current
            .claim_id
            .as_deref()
            .map(|id| read_claim_tx(&tx, id))
            .transpose()?
            .flatten();
        if current.state == ReservationState::Denied || current.state == ReservationState::Released
        {
            tx.commit()?;
            return Ok(response(current, claim, "cancelled_before_delivery"));
        }
        let Some(claim) = claim else {
            return Err(invalid());
        };
        let actual:i64=tx.query_row("SELECT COUNT(*) FROM execution_outbox_effects WHERE reservation_id=?1 AND kind IN ('terminal_write','runtime_config') AND state!='dropped'",params![original.reservation_id],|row|row.get(0))?;
        let mut receipts=tx.prepare("SELECT state,receipt_json FROM execution_effect_receipts WHERE owner_device_id=?1 AND reservation_id=?2")?;
        let rows = receipts
            .query_map(
                params![original.owner_device_id, original.reservation_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        drop(receipts);
        let mut body_unsettled = false;
        for (state, raw) in rows {
            let receipt: ExecutionResponse = serde_json::from_str(&raw)
                .map_err(|_| CoordinationError::StorageCorrupt("cancel_receipt"))?;
            if state == "unknown" || (receipt.payload_hash.is_some() && state != "denied") {
                body_unsettled = true;
            }
        }
        let independent_busy: bool = super::store_observed::independent_busy_seen(&tx, &claim)?;
        if !writer_quiescent
            || !has_current_reserve_contract(
                &tx,
                &current,
                &claim,
                self.cancellation_histories
                    .get(&claim.claim_id)
                    .map(std::sync::Arc::as_ref),
            )?
            || independent_busy
            || claim.execution_state == ClaimExecutionState::Unknown
            || actual != 0
            || body_unsettled
            || !matches!(
                claim.execution_state,
                ClaimExecutionState::Reserved
                    | ClaimExecutionState::StopRequested
                    | ClaimExecutionState::Unknown
            )
        {
            // 即使不能证明未投递,已收到的控制帧也必须fence正文/提交键的旧许可。
            if claim.occupancy == ClaimOccupancy::Held
                && !independent_busy
                && !matches!(
                    claim.execution_state,
                    ClaimExecutionState::StopRequested | ClaimExecutionState::Unknown
                )
            {
                tx.execute("UPDATE execution_claims SET execution_state='stop_requested',revision=revision+1 WHERE claim_id=?1 AND occupancy='held' AND revision=?2",params![claim.claim_id,claim.revision as i64])?;
                let fenced = read_claim_tx(&tx, &claim.claim_id)?.ok_or_else(invalid)?;
                super::store_execution::update_request_claim_tx(
                    &tx,
                    &fenced,
                    ReservationState::ReleaseRequested,
                )?;
                bump_work_revision(&tx)?;
            }
            let current =
                read_request_tx(&tx, &original.owner_device_id, &original.reservation_id)?
                    .ok_or_else(invalid)?;
            let claim = read_claim_tx(&tx, &claim.claim_id)?;
            tx.commit()?;
            return Ok(response(current, claim, "unknown"));
        }
        let released_revision = claim
            .revision
            .checked_add(1)
            .ok_or(CoordinationError::WorkRevisionConflict)?;
        super::sqlite_i64(released_revision, "claim_revision")?;
        let evidence_id = cancellation_proof_id(&current, &claim, released_revision);
        let evidence = Evidence {
            evidence_id: evidence_id.clone(),
            kind: EvidenceKind::DeliveryCancellation,
            source: CANCELLATION_PROOF_SOURCE.into(),
            agent_instance: Some(claim.agent_instance.clone()),
            observed_at: Utc::now(),
            acceptance_id: None,
            summary: "执行端确认未投递且写域无在途写入".into(),
            content_hash: Some(crate::coordination::capabilities::stable_hash(&(
                CANCELLATION_PROOF_SOURCE,
                cancellation_identity(&current, &claim),
                released_revision,
            ))),
            valid: true,
        };
        super::store_work::insert_evidence_tx(&tx, &evidence)?;
        tx.execute("UPDATE execution_claims SET execution_state='reserved' WHERE claim_id=?1 AND occupancy='held' AND revision=?2",params![claim.claim_id,claim.revision as i64])?;
        let released = release_execution_claim_tx(
            &tx,
            &claim.claim_id,
            ReleaseReason::CancelledBeforeDelivery,
            Some(&evidence_id),
            claim.revision,
        )?;
        let current = read_request_tx(&tx, &original.owner_device_id, &original.reservation_id)?
            .ok_or_else(invalid)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(response(
            current,
            Some(released),
            "cancelled_before_delivery",
        ))
    }
    pub fn pending_execution_cancellations(
        &mut self,
    ) -> CoordinationResult<Vec<ExecutionReservation>> {
        self.pending_execution_cancellations_filtered(None)
    }

    pub fn pending_execution_cancellations_for_device(
        &mut self,
        device_id: &str,
    ) -> CoordinationResult<Vec<ExecutionReservation>> {
        self.pending_execution_cancellations_filtered(Some(device_id))
    }

    fn pending_execution_cancellations_filtered(
        &mut self,
        device_id: Option<&str>,
    ) -> CoordinationResult<Vec<ExecutionReservation>> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let policy = super::store_proactivity::current_policy(&tx)?;
        if fence_policy_executions(&tx, &policy.policy_version)? {
            bump_work_revision(&tx)?;
        }
        tx.commit()?;
        // Done effects are delivery history, not outstanding revision-bound permits.
        // 必须在 LIMIT 128 之前过滤跨机与非本机预留，避免 >128 条历史跨机/外机记录饿死本机取消窗口。
        let ids = match device_id {
            Some(device_id) => {
                let mut query = self.conn.prepare(
                    "SELECT r.reservation_id
                     FROM execution_reservations r
                     JOIN assignments a ON a.assignment_id = r.assignment_id
                     JOIN work_items w ON w.work_item_id = a.work_item_id
                     WHERE r.owner_device_id = ?1
                       AND r.execution_device_id = ?1
                       AND r.state IN ('prepared','accepted','release_requested','unknown')
                       AND (w.lifecycle='ended' OR r.state='release_requested' OR EXISTS(SELECT 1 FROM execution_outbox_effects e WHERE e.reservation_id=r.reservation_id AND ((e.state!='done' AND e.work_revision!=w.revision) OR (e.kind IN ('terminal_write','runtime_config') AND e.state='dropped'))))
                     ORDER BY r.created_at LIMIT 128",
                )?;
                let ids = query
                    .query_map(params![device_id], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                ids
            }
            None => {
                let mut query = self.conn.prepare(
                    "SELECT r.reservation_id
                     FROM execution_reservations r
                     JOIN assignments a ON a.assignment_id = r.assignment_id
                     JOIN work_items w ON w.work_item_id = a.work_item_id
                     WHERE r.owner_device_id = r.execution_device_id
                       AND r.state IN ('prepared','accepted','release_requested','unknown')
                       AND (w.lifecycle='ended' OR r.state='release_requested' OR EXISTS(SELECT 1 FROM execution_outbox_effects e WHERE e.reservation_id=r.reservation_id AND ((e.state!='done' AND e.work_revision!=w.revision) OR (e.kind IN ('terminal_write','runtime_config') AND e.state='dropped'))))
                     ORDER BY r.created_at LIMIT 128",
                )?;
                let ids = query
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                ids
            }
        };
        ids.into_iter()
            .map(|id| self.execution_reservation(&id)?.ok_or_else(invalid))
            .collect()
    }
    pub fn settle_execution_cancellation(
        &mut self,
        reservation_id: &str,
        remote: ExecutionResponse,
    ) -> CoordinationResult<bool> {
        if !remote.durable {
            return Ok(false);
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let reservation =
            super::store_dispatch::read_reservation_tx(&tx, reservation_id)?.ok_or_else(invalid)?;
        let original = reservation_request(&reservation);
        let Some(request) = remote.request.as_ref() else {
            return Ok(false);
        };
        if crate::coordination::execution::validate_request(request).is_some()
            || !request_matches(request, &original)
        {
            return Err(invalid());
        }
        let terminal = request.state == ReservationState::Denied && remote.claim.is_none()
            || request.state == ReservationState::Released
                && remote.claim.as_ref().is_some_and(|claim| {
                    claim.occupancy == ClaimOccupancy::Released
                        && claim.execution_state == ClaimExecutionState::Reserved
                        && claim.release_reason == Some(ReleaseReason::CancelledBeforeDelivery)
                });
        if !terminal {
            return Ok(false);
        }
        if reservation.claim_id.is_some() && remote.claim.is_none() {
            return Err(invalid());
        }
        let current_claim = remote
            .claim
            .as_ref()
            .map(|claim| read_claim_tx(&tx, &claim.claim_id))
            .transpose()?
            .flatten();
        if let Some(claim) = remote.claim.as_ref() {
            if crate::coordination::execution::validate_claim(claim).is_some()
                || claim.release_evidence_id.is_none()
                || request.claim_id.as_deref() != Some(claim.claim_id.as_str())
                || request.execution_epoch != Some(claim.execution_epoch)
                || request.claim_revision != Some(claim.revision)
                || reservation
                    .claim_id
                    .as_deref()
                    .is_some_and(|id| id != claim.claim_id)
                || reservation
                    .execution_epoch
                    .is_some_and(|epoch| epoch != claim.execution_epoch)
                || claim.execution_device_id != reservation.execution_device_id
                || claim.coordinator_device_id != original.owner_device_id
                || claim.coordinator_epoch != original.coordinator_epoch
                || claim.agent_instance != original.agent_instance
                || claim.resource_scope != original.resource_scope
                || claim.current_assignment_id != original.assignment_id
                || claim.reservation_id.as_deref() != Some(reservation_id)
                || !claim.confirmed
            {
                return Err(invalid());
            }
            if let Some(current) = &current_claim {
                if current.reservation_id != claim.reservation_id
                    || current.execution_epoch != claim.execution_epoch
                    || current.current_assignment_id != claim.current_assignment_id
                    || current.coordinator_device_id != claim.coordinator_device_id
                    || current.coordinator_epoch != claim.coordinator_epoch
                    || current.execution_device_id != claim.execution_device_id
                    || current.resource_scope != claim.resource_scope
                    || current.agent_instance != claim.agent_instance
                {
                    return Err(invalid());
                }
            }
        }
        // 已释放的旧投影通常只读；本机取消先同步Released时，仅精确v2回执补齐Pending投影。
        if reservation.state == ReservationState::Released {
            let duplicate = match (remote.claim.as_ref(), current_claim.as_ref()) {
                (None, None) => reservation.claim_id.is_none(),
                (Some(claim), Some(current)) => {
                    !current.is_held()
                        && current.release_reason == claim.release_reason
                        && current.execution_state == claim.execution_state
                        && current.release_evidence_id == claim.release_evidence_id
                        && current.released_at.map(format_timestamp)
                            == claim.released_at.map(format_timestamp)
                }
                _ => false,
            };
            if duplicate {
                let assignment =
                    super::store_work::read_assignment_tx(&tx, &reservation.assignment_id)?
                        .ok_or_else(invalid)?;
                if assignment.state == crate::coordination::work::AssignmentState::Pending {
                    let exact = match (remote.claim.as_ref(), current_claim.as_ref()) {
                        (Some(claim), Some(current))
                            if claim_matches_stored(claim, current)
                                && claim.execution_state == ClaimExecutionState::Reserved
                                && assignment.claim_id.as_deref()
                                    == Some(claim.claim_id.as_str())
                                && assignment.agent_instance == claim.agent_instance =>
                        {
                            match claim.release_evidence_id.as_deref() {
                                Some(evidence_id) => matches_cancellation_proof(
                                    &tx,
                                    request,
                                    claim,
                                    claim.revision,
                                    evidence_id,
                                )?,
                                None => false,
                            }
                        }
                        _ => false,
                    };
                    // 不满足补投影条件时仍保留历史Released精确回执的只读幂等契约。
                    if exact && assignment.active_children == 0 {
                        let item =
                            super::store_work::read_work_item_tx(&tx, &assignment.work_item_id)?
                                .ok_or_else(invalid)?;
                        tx.execute("UPDATE assignments SET state='ended',end_reason='interrupted',ended_at=?1,revision=revision+1 WHERE assignment_id=?2 AND state='pending' AND revision=?3 AND active_children=0", params![Utc::now().to_rfc3339(),assignment.assignment_id,super::sqlite_i64(assignment.revision,"assignment_revision")?])?;
                        if item.is_open()
                            && !matches!(
                                item.waiting_on,
                                crate::coordination::work::WaitingOn::Dependency
                                    | crate::coordination::work::WaitingOn::Person
                            )
                        {
                            tx.execute("UPDATE work_items SET waiting_on='person',attention='review',revision=revision+1 WHERE work_item_id=?1", params![item.work_item_id])?;
                        }
                        bump_work_revision(&tx)?;
                    }
                }
            }
            tx.commit()?;
            return Ok(duplicate);
        }
        if let Some(claim) = remote.claim.as_ref() {
            let proof_ok = claim.execution_state == ClaimExecutionState::Reserved
                && match claim.release_evidence_id.as_deref() {
                    Some(evidence_id) => matches_cancellation_proof(
                        &tx,
                        request,
                        claim,
                        claim.revision,
                        evidence_id,
                    )?,
                    None => false,
                };
            if !proof_ok {
                return Ok(false);
            }
        }
        let assignment = super::store_work::read_assignment_tx(&tx, &reservation.assignment_id)?
            .ok_or_else(invalid)?;
        let item = super::store_work::read_work_item_tx(&tx, &assignment.work_item_id)?
            .ok_or_else(invalid)?;
        if item.is_open() && reservation.state != ReservationState::ReleaseRequested {
            let invalid_permit:i64=tx.query_row("SELECT COUNT(*) FROM execution_outbox_effects WHERE reservation_id=?1 AND ((state!='done' AND work_revision!=?2) OR (kind IN ('terminal_write','runtime_config') AND state='dropped'))",params![reservation_id,item.revision as i64],|row|row.get(0))?;
            if invalid_permit == 0 {
                return Err(invalid());
            }
        }
        if let Some(claim) = remote.claim {
            if current_claim.is_some() {
                tx.execute("UPDATE execution_claims SET occupancy='released',execution_state='reserved',release_reason='cancelled_before_delivery',release_evidence_id=?1,released_at=?2,revision=MAX(revision+1,?3) WHERE claim_id=?4",params![claim.release_evidence_id,claim.released_at.map(format_timestamp),claim.revision as i64,claim.claim_id])?;
            } else {
                insert_claim_tx(&tx, &claim)?;
            }
            tx.execute("UPDATE execution_reservations SET claim_id=?1,execution_epoch=?2,claim_revision=?3 WHERE reservation_id=?4",params![claim.claim_id,claim.execution_epoch as i64,claim.revision as i64,reservation_id])?;
            tx.execute(
                "UPDATE assignments SET claim_id=?1 WHERE assignment_id=?2 AND claim_id IS NULL",
                params![claim.claim_id, original.assignment_id],
            )?;
        }
        // 接收端耐久取消已fence原Claim,所以晚到正文必被拒绝;可据此收敛home在途投影。
        tx.execute("UPDATE execution_outbox_effects SET state='dropped' WHERE reservation_id=?1 AND state IN ('pending','executing','ambiguous')",params![reservation_id])?;
        tx.execute("UPDATE execution_reservations SET state='released',revision=revision+1 WHERE reservation_id=?1 AND state!='released'",params![reservation_id])?;
        tx.execute("UPDATE assignments SET state='ended',end_reason='interrupted',ended_at=?1,revision=revision+1 WHERE assignment_id=?2 AND state='pending'",params![Utc::now().to_rfc3339(),reservation.assignment_id])?;
        if item.is_open()
            && !matches!(
                item.waiting_on,
                crate::coordination::work::WaitingOn::Dependency
                    | crate::coordination::work::WaitingOn::Person
            )
        {
            tx.execute("UPDATE work_items SET waiting_on='person',attention='review',revision=revision+1 WHERE work_item_id=?1",params![item.work_item_id])?;
        }
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(true)
    }
}

/// 只撤销旧许可/请求收尾,绝不把未知实际执行宣称为已结束。
pub(super) fn fence_work_execution(conn: &Connection, id: &str) -> CoordinationResult<bool> {
    let mut changed=conn.execute("UPDATE execution_reservations SET state=CASE WHEN state='prepared' THEN CASE WHEN EXISTS(SELECT 1 FROM execution_outbox_effects e WHERE e.reservation_id=execution_reservations.reservation_id AND e.kind='execution_reserve' AND e.state IN ('pending','dropped')) THEN 'released' ELSE 'unknown' END ELSE 'release_requested' END,revision=revision+1 WHERE assignment_id IN(SELECT assignment_id FROM assignments WHERE work_item_id=?1) AND state IN ('prepared','accepted')",params![id])?;
    changed+=conn.execute("UPDATE execution_outbox_effects SET state='dropped' WHERE work_item_id=?1 AND state='pending'",params![id])?;
    changed+=conn.execute("UPDATE execution_claims SET execution_state='stop_requested',revision=revision+1 WHERE current_assignment_id IN(SELECT assignment_id FROM assignments WHERE work_item_id=?1) AND occupancy='held' AND execution_state NOT IN ('stop_requested','unknown')",params![id])?;
    changed+=conn.execute("UPDATE execution_requests SET state='release_requested',claim_revision=(SELECT revision FROM execution_claims WHERE claim_id=execution_requests.claim_id),revision=revision+1 WHERE claim_id IN(SELECT c.claim_id FROM execution_claims c JOIN assignments a ON a.assignment_id=c.current_assignment_id WHERE a.work_item_id=?1 AND c.occupancy='held') AND (state!='release_requested' OR claim_revision!=(SELECT revision FROM execution_claims WHERE claim_id=execution_requests.claim_id))",params![id])?;
    Ok(changed != 0)
}
pub(super) fn fence_policy_executions(conn: &Connection, policy: &str) -> CoordinationResult<bool> {
    let ids = {
        let mut q=conn.prepare("SELECT w.work_item_id FROM work_items w JOIN mandates m ON m.mandate_id=w.mandate_id WHERE w.lifecycle='open' AND (m.status!='active' OR m.policy_version!=?1)")?;
        let ids = q
            .query_map(params![policy], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        ids
    };
    let mut changed = false;
    for id in ids {
        changed |= fence_work_execution(conn, &id)?;
        changed|=conn.execute("UPDATE work_items SET waiting_on='person',attention='review',revision=revision+1 WHERE work_item_id=?1 AND NOT(waiting_on='person' AND attention='review')",params![id])?!=0;
    }
    Ok(changed)
}
pub fn reservation_request(reservation: &ExecutionReservation) -> ExecutionRequest {
    ExecutionRequest {
        reservation_id: reservation.reservation_id.clone(),
        owner_device_id: reservation.owner_device_id.clone(),
        coordinator_epoch: reservation.coordinator_epoch,
        assignment_id: reservation.assignment_id.clone(),
        agent_instance: reservation.agent_instance.clone(),
        resource_scope: reservation.resource_scope.clone(),
        request_fingerprint: reservation.request_fingerprint.clone(),
        state: ReservationState::Prepared,
        claim_id: None,
        execution_epoch: None,
        claim_revision: None,
        denial_code: None,
        received_at: reservation.created_at,
        revision: 1,
    }
}
impl ExecutionReservation {
    pub fn cancellation_request(&self) -> ExecutionRequest {
        reservation_request(self)
    }
}
impl WorkStoreHandle {
    pub async fn cancel_undelivered_execution(
        &self,
        request: ExecutionRequest,
        guard: Option<crate::pty::pane_writer::PaneWriteGuard>,
        registry: crate::agents::state_registry::AgentStateRegistry,
    ) -> CoordinationResult<ExecutionResponse> {
        self.access(move |store| {
            // registry同步Busy历史与原写域租约都持到最终SQL事务提交。
            let entries = registry.lock();
            let current =
                store.query_execution(&request.owner_device_id, &request.reservation_id)?;
            let history_verified = current.claim.as_ref().is_none_or(|claim| {
                !claim.is_held()
                    || store.cancellation_history_matches(
                        &claim.claim_id,
                        &request.agent_instance,
                        entries.get(&request.agent_instance.pane_id),
                    )
            });
            if !history_verified {
                store.fence_cancellation_observation_gap(&request)?;
            }
            let result =
                store.cancel_undelivered_execution(&request, guard.is_some() && history_verified);
            drop(entries);
            drop(guard);
            result
        })
        .await
    }
    pub async fn pending_execution_cancellations(
        &self,
    ) -> CoordinationResult<Vec<ExecutionReservation>> {
        self.access(|store| store.pending_execution_cancellations())
            .await
    }
    pub async fn pending_execution_cancellations_for_device(
        &self,
        device_id: String,
    ) -> CoordinationResult<Vec<ExecutionReservation>> {
        self.access(move |store| store.pending_execution_cancellations_for_device(&device_id))
            .await
    }
    pub async fn settle_execution_cancellation(
        &self,
        id: String,
        response: ExecutionResponse,
    ) -> CoordinationResult<bool> {
        self.access(move |store| store.settle_execution_cancellation(&id, response))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::execution::{request_fingerprint, ResourceScope};
    use crate::coordination::model::AgentInstanceKey;
    use crate::coordination::work_store::store_execution::ReservationTarget;

    async fn drain_local_cancellations(
        handle: &WorkStoreHandle,
        registry: &crate::agents::state_registry::AgentStateRegistry,
        domain: &std::sync::Arc<crate::pty::pane_writer::PaneWriteDomain>,
    ) -> usize {
        let pending = handle.pending_execution_cancellations().await.unwrap();
        let count = pending.len();
        for reservation in pending {
            let response = handle
                .cancel_undelivered_execution(
                    reservation.cancellation_request(),
                    Some(domain.acquire().unwrap()),
                    registry.clone(),
                )
                .await
                .unwrap();
            handle
                .settle_execution_cancellation(reservation.reservation_id, response)
                .await
                .unwrap();
        }
        count
    }

    #[test]
    fn unfinished_delivery_still_cancels_after_revision_change() {
        use super::super::store_dispatch::tests as dispatch;
        use crate::coordination::outbox::OutboxState;

        for state in [
            OutboxState::Pending,
            OutboxState::Executing,
            OutboxState::Ambiguous,
            OutboxState::Dropped,
        ] {
            let (_directory, mut store) = dispatch::store();
            let item = dispatch::accept(&mut store);
            store.dispatch(&dispatch::command(&item, false)).unwrap();
            if state != OutboxState::Pending {
                let effect = store.claim_execution_effect("eff_dispatch").unwrap();
                if state != OutboxState::Executing {
                    store
                        .finish_execution_effect("eff_dispatch", effect.attempt, state)
                        .unwrap();
                }
            }
            if state == OutboxState::Dropped {
                // A dropped actual write alone must cancel, without a revision change.
                assert_eq!(store.pending_execution_cancellations().unwrap().len(), 1);
            }
            let item = store.work_item("wi_1").unwrap().unwrap();
            store.update_work_item(&item, item.revision).unwrap();
            let pending = store.pending_execution_cancellations().unwrap();
            assert_eq!(pending.len(), 1, "must retain cancellation for {state:?}");
            assert_eq!(pending[0].reservation_id, "rsv_1");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn delivered_dispatch_survives_drain_and_allows_owner_continuation() {
        use super::super::{store_dispatch::tests as dispatch, store_router::tests as router};
        use crate::agents::state_registry::{
            apply_payload, new_agent_state_registry, reconcile_observed_instance, seed,
            AgentRunState,
        };
        use crate::coordination::execution_registry::ExecutionRegistry;
        use crate::coordination::outbox::{
            ExecutionGateCheckpoint, ExecutionGateFacts, OutboxState,
        };
        use crate::coordination::work::SubscriptionMode;
        use crate::coordination::work_store::WorkStoreActor;

        for busy in [false, true] {
            let (directory, store) = dispatch::store();
            drop(store);
            let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).unwrap();
            let handle = &actor.handle;
            let execution = ExecutionRegistry::new("device-a".into(), handle.clone());
            let registry = new_agent_state_registry();
            seed(
                &registry,
                "pane-1",
                "claude-code",
                AgentRunState::Idle,
                String::new(),
                vec![],
                None,
            );
            reconcile_observed_instance(&registry, "pane-1", "claude-code", Some("1:1"));
            let mut command = handle
                .access(|store| {
                    let item = dispatch::accept(store);
                    Ok(dispatch::command(&item, false))
                })
                .await
                .unwrap();
            command.target =
                Some(execution.reservation_target(&registry, &command.begin.agent_instance));
            let outcome = handle
                .access(move |store| store.dispatch(&command))
                .await
                .unwrap();
            let claim = outcome.claim.unwrap();
            let domain = crate::pty::pane_writer::PaneWriteDomain::new();
            let facts = ExecutionGateFacts {
                coding_enabled: true,
                tab_grant_valid: true,
                capabilities_valid: true,
                target_alive: true,
                target_generation: Some("1:1".into()),
            };
            let gate_facts = facts.clone();
            let effect = handle
                .access(move |store| {
                    let effect = store.claim_execution_effect("eff_dispatch")?;
                    store.check_execution_gate(
                        "eff_dispatch",
                        ExecutionGateCheckpoint::BodyWrite,
                        &gate_facts,
                    )?;
                    store.check_execution_gate(
                        "eff_dispatch",
                        ExecutionGateCheckpoint::SubmitWrite,
                        &gate_facts,
                    )?;
                    Ok(effect)
                })
                .await
                .unwrap();
            let running = execution
                .mark_running(&claim.claim_id, claim.revision)
                .await
                .unwrap();
            handle
                .access(move |store| {
                    store.finish_execution_effect("eff_dispatch", effect.attempt, OutboxState::Done)
                })
                .await
                .unwrap();
            if busy {
                apply_payload(
                    &mut registry.lock(),
                    &crate::pty::status_sink::TuiInteractionPayload {
                        kind: "busy",
                        tab_id: "pane-1".into(),
                        agent_id: "claude-code".into(),
                        excerpt: String::new(),
                        options: vec![],
                        status: None,
                    },
                    std::time::SystemTime::now(),
                );
                execution.sync_observed_registry(&registry).await.unwrap();
            }
            let drained = drain_local_cancellations(handle, &registry, &domain).await;
            assert_eq!(
                execution.claim(&running.claim_id).await.unwrap().unwrap(),
                running,
                "successful delivery must remain Running after drain (busy={busy})"
            );
            assert_eq!(drained, 0);
            // A metadata-only revision must not turn historical Done effects into cancellation.
            handle
                .access(|store| {
                    let item = store.work_item("wi_1")?.unwrap();
                    store.update_work_item(&item, item.revision)?;
                    Ok(())
                })
                .await
                .unwrap();
            assert_eq!(
                drain_local_cancellations(handle, &registry, &domain).await,
                0
            );
            let original_claim_id = running.claim_id.clone();
            handle
                .access(move |store| {
                    router::owner(store, SubscriptionMode::Owner);
                    store.route_admission(router::request(store))?;
                    let effect = store
                        .list_execution_effects(None)?
                        .into_iter()
                        .find(|effect| {
                            effect.effect_id != "eff_dispatch" && effect.effect_id != "eff_reserve"
                        })
                        .unwrap();
                    assert_eq!(effect.claim_id.as_deref(), Some(original_claim_id.as_str()));
                    assert_eq!(effect.assignment_id.as_deref(), Some("as_1"));
                    let effect = store.claim_execution_effect(&effect.effect_id)?;
                    store.check_execution_gate(
                        &effect.effect_id,
                        ExecutionGateCheckpoint::BodyWrite,
                        &facts,
                    )?;
                    store.finish_execution_effect(
                        &effect.effect_id,
                        effect.attempt,
                        OutboxState::Done,
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
            assert_eq!(
                drain_local_cancellations(handle, &registry, &domain).await,
                0
            );
            // Neither stop nor project revocation is an ordinary revision change.
            handle
                .access(move |store| {
                    if busy {
                        let project = store.project("prj_1")?.unwrap();
                        store.revoke_project_access("prj_1", "claude-code", project.revision, 1)?;
                    } else {
                        let item = store.work_item("wi_1")?.unwrap();
                        store.stop_work("device-a", "wi_1", item.revision, Some(1), Utc::now())?;
                    }
                    Ok(())
                })
                .await
                .unwrap();
            assert_eq!(
                drain_local_cancellations(handle, &registry, &domain).await,
                1
            );
            let retained = execution.claim(&running.claim_id).await.unwrap().unwrap();
            assert_eq!(retained.occupancy, ClaimOccupancy::Held);
            assert!(matches!(
                retained.execution_state,
                ClaimExecutionState::StopRequested | ClaimExecutionState::Unknown
            ));
            actor.shutdown().await.unwrap();
        }
    }

    fn request() -> ExecutionRequest {
        let instance = AgentInstanceKey {
            device_id: "exec".into(),
            pane_id: "pane-a".into(),
            agent_id: "claude-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        let scope = ResourceScope::new(vec!["/repo/src".into()]).unwrap();
        ExecutionRequest {
            reservation_id: "reservation-a".into(),
            owner_device_id: "home".into(),
            coordinator_epoch: 1,
            assignment_id: "assignment-a".into(),
            request_fingerprint: request_fingerprint(
                "assignment-a",
                "home",
                1,
                "exec",
                &instance,
                &scope,
            ),
            agent_instance: instance,
            resource_scope: scope,
            state: ReservationState::Prepared,
            claim_id: None,
            execution_epoch: None,
            claim_revision: None,
            denial_code: None,
            received_at: Utc::now(),
            revision: 1,
        }
    }

    fn cancellation_pair() -> (
        tempfile::TempDir,
        WorkStore,
        ExecutionRequest,
        crate::coordination::execution::ExecutionClaim,
    ) {
        let (dir, mut store) = super::super::store_dispatch::tests::store();
        let outcome = super::super::store_dispatch::tests::local_dispatch(&mut store);
        let claim = outcome.claim.unwrap();
        let request = outcome.reservation.cancellation_request();
        let work = store.work_item("wi_1").unwrap().unwrap();
        store
            .stop_work("device-a", "wi_1", work.revision, Some(1), Utc::now())
            .unwrap();
        (dir, store, request, claim)
    }

    #[test]
    fn unsigned_fresh_reservation_cannot_gain_cancellation_proof_after_restart() {
        let (dir, store, request, claim) = cancellation_pair();
        drop(store);
        let mut reopened = WorkStore::open(dir.path().join("work.sqlite3")).unwrap();
        let response = reopened
            .cancel_undelivered_execution(&request, true)
            .unwrap();
        assert_eq!(response.result_code, "unknown");
        let retained = response.claim.as_ref().unwrap();
        assert_eq!(retained.occupancy, ClaimOccupancy::Held);
        assert!(retained.release_evidence_id.is_none());
        assert!(!reopened
            .settle_execution_cancellation(&request.reservation_id, response)
            .unwrap());
        assert_eq!(
            reopened
                .execution_claim(&claim.claim_id)
                .unwrap()
                .unwrap()
                .occupancy,
            ClaimOccupancy::Held
        );
    }

    #[test]
    fn old_released_cancel_after_busy_cannot_be_upgraded_into_fresh_proof_or_release_home() {
        let (_home_dir, mut home, request, claim) = cancellation_pair();
        let exec_dir = tempfile::tempdir().unwrap();
        let mut execution = WorkStore::open(exec_dir.path().join("work.sqlite")).unwrap();
        execution
            .conn
            .execute_batch(
                "UPDATE meta SET value = 'coordination' WHERE key = 'scheduling_authority';
                 UPDATE meta SET value = '1' WHERE key = 'task_scheduling_writer_epoch';",
            )
            .unwrap();
        let reserved = execution
            .reserve_execution(
                &request,
                &ReservationTarget::from_instance(&request.agent_instance, true, false),
            )
            .unwrap();
        let exec_claim = reserved.claim.unwrap();
        execution
            .conn
            .execute(
                "DELETE FROM evidence WHERE source='execution_registry_reserve_contract_v2'",
                [],
            )
            .unwrap();
        // 模拟旧v3：Busy曾经把许可转Unknown，Idle后旧cancel却洗回Reserved并释放。
        execution
            .conn
            .execute(
                "UPDATE execution_claims SET execution_state='unknown' WHERE claim_id=?1",
                params![exec_claim.claim_id],
            )
            .unwrap();
        execution
            .conn
            .execute(
                "UPDATE execution_claims SET execution_state='reserved' WHERE claim_id=?1",
                params![exec_claim.claim_id],
            )
            .unwrap();
        execution
            .record_execution_evidence(&Evidence {
                evidence_id: "ev_legacy_cancel".into(),
                kind: EvidenceKind::DeliveryCancellation,
                source: "execution_registry_cancel".into(),
                agent_instance: Some(exec_claim.agent_instance.clone()),
                observed_at: Utc::now(),
                acceptance_id: None,
                summary: "旧取消记录".into(),
                content_hash: None,
                valid: true,
            })
            .unwrap();
        execution
            .release_execution_claim(
                &exec_claim.claim_id,
                ReleaseReason::CancelledBeforeDelivery,
                Some("ev_legacy_cancel"),
                exec_claim.revision,
            )
            .unwrap();
        drop(execution);
        let mut execution = WorkStore::open(exec_dir.path().join("work.sqlite")).unwrap();
        let mut replay = execution
            .cancel_undelivered_execution(&request, true)
            .unwrap();
        assert_eq!(
            replay
                .claim
                .as_ref()
                .unwrap()
                .release_evidence_id
                .as_deref(),
            Some("ev_legacy_cancel")
        );
        let mut queried = execution
            .query_execution(&request.owner_device_id, &request.reservation_id)
            .unwrap();
        assert_eq!(
            queried
                .claim
                .as_ref()
                .unwrap()
                .release_evidence_id
                .as_deref(),
            Some("ev_legacy_cancel")
        );
        // 对齐home原Claim身份，验证普通ev_legacy_cancel不能新释放home Claim。
        for resp in [&mut replay, &mut queried] {
            let released = resp.claim.as_mut().unwrap();
            released.claim_id = claim.claim_id.clone();
            resp.request.as_mut().unwrap().claim_id = Some(claim.claim_id.clone());
        }
        let revision = home.work_revision().unwrap();
        for response in [replay.clone(), queried] {
            assert!(
                !home
                    .settle_execution_cancellation(&request.reservation_id, response)
                    .unwrap(),
                "ordinary durable old cancellation is not current zero-delivery proof"
            );
            assert!(home
                .execution_claim(&claim.claim_id)
                .unwrap()
                .unwrap()
                .is_held());
            assert_eq!(home.work_revision().unwrap(), revision);
        }
        // 已存在的旧Released投影只能按同身份只读确认，不补Claim/Assignment历史。
        let historical = replay.claim.as_ref().unwrap();
        home.conn.execute("UPDATE execution_claims SET occupancy='released',execution_state='reserved',release_reason='cancelled_before_delivery',release_evidence_id=?1,released_at=?2 WHERE claim_id=?3", params![historical.release_evidence_id, historical.released_at.map(format_timestamp),claim.claim_id]).unwrap();
        home.conn
            .execute(
                "UPDATE execution_reservations SET state='released' WHERE reservation_id=?1",
                params![request.reservation_id],
            )
            .unwrap();
        let assignment = home
            .assignment(&claim.current_assignment_id)
            .unwrap()
            .unwrap();
        assert!(home
            .settle_execution_cancellation(&request.reservation_id, replay.clone())
            .unwrap());
        assert_eq!(home.work_revision().unwrap(), revision);
        assert_eq!(
            home.assignment(&claim.current_assignment_id)
                .unwrap()
                .unwrap(),
            assignment
        );
        let mut other_identity = replay;
        other_identity.request.as_mut().unwrap().coordinator_epoch += 1;
        assert!(home
            .settle_execution_cancellation(&request.reservation_id, other_identity)
            .is_err());
        assert_eq!(
            execution
                .evidence("ev_legacy_cancel")
                .unwrap()
                .unwrap()
                .source,
            "execution_registry_cancel"
        );
    }

    #[test]
    fn upgraded_unknown_or_stop_requested_without_creation_contract_stays_held() {
        for state in ["unknown", "stop_requested"] {
            let (dir, execution, request, claim) = cancellation_pair();
            execution
                .conn
                .execute(
                    "DELETE FROM evidence WHERE source='execution_registry_reserve_contract_v2'",
                    [],
                )
                .unwrap();
            execution
                .conn
                .execute(
                    "UPDATE execution_claims SET execution_state=?1 WHERE claim_id=?2",
                    params![state, claim.claim_id],
                )
                .unwrap();
            drop(execution);
            let mut execution = WorkStore::open(dir.path().join("work.sqlite3")).unwrap();
            assert!(
                execution
                    .reserve_execution(
                        &request,
                        &ReservationTarget::from_instance(&request.agent_instance, true, false)
                    )
                    .unwrap()
                    .duplicate
            );
            assert_eq!(execution.conn.query_row("SELECT COUNT(*) FROM evidence WHERE source='execution_registry_reserve_contract_v2'", [], |row| row.get::<_,i64>(0)).unwrap(), 0, "duplicate reserve cannot retroactively sign old creation history");
            let response = execution
                .cancel_undelivered_execution(&request, true)
                .unwrap();
            assert!(
                response.claim.unwrap().is_held(),
                "untracked old {state} cannot receive new proof"
            );
            assert_eq!(
                execution
                    .conn
                    .query_row(
                        "SELECT COUNT(*) FROM evidence WHERE source='execution_registry_cancel_v2'",
                        [],
                        |row| row.get::<_, i64>(0)
                    )
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn current_zero_delivery_proof_is_durable_bound_and_can_release_home_after_restart() {
        let (dir, mut store, request, claim) = cancellation_pair();
        store
            .conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let home_path = home_dir.path().join("home.sqlite3");
        std::fs::copy(dir.path().join("work.sqlite3"), &home_path).unwrap();
        let mut home = WorkStore::open(&home_path).unwrap();
        assert_eq!(store.conn.query_row("SELECT COUNT(*) FROM evidence WHERE source='execution_registry_reserve_contract_v2'", [], |row| row.get::<_,i64>(0)).unwrap(), 1);
        let cancelled = store.cancel_undelivered_execution(&request, true).unwrap();
        let proof = cancelled
            .claim
            .as_ref()
            .unwrap()
            .release_evidence_id
            .as_ref()
            .unwrap();
        assert!(proof.starts_with("ev_cancel_v2_"));
        assert_eq!(
            store.evidence(proof).unwrap().unwrap().source,
            "execution_registry_cancel_v2"
        );
        let mut old_version = cancelled.clone();
        old_version.claim.as_mut().unwrap().release_evidence_id =
            Some(proof.replacen("_v2_", "_v1_", 1));
        assert!(!home
            .settle_execution_cancellation(&request.reservation_id, old_version)
            .unwrap());
        let mut changed_revision = cancelled.clone();
        changed_revision.claim.as_mut().unwrap().revision += 1;
        changed_revision.request.as_mut().unwrap().claim_revision =
            Some(changed_revision.claim.as_ref().unwrap().revision);
        assert!(!home
            .settle_execution_cancellation(&request.reservation_id, changed_revision)
            .unwrap());
        assert!(home
            .execution_claim(&claim.claim_id)
            .unwrap()
            .unwrap()
            .is_held());
        let queried = store
            .query_execution(&request.owner_device_id, &request.reservation_id)
            .unwrap();
        assert!(home
            .settle_execution_cancellation(&request.reservation_id, queried)
            .unwrap());
        assert!(!home
            .execution_claim(&claim.claim_id)
            .unwrap()
            .unwrap()
            .is_held());
        let revision = home.work_revision().unwrap();
        assert!(home
            .settle_execution_cancellation(&request.reservation_id, cancelled.clone())
            .unwrap());
        assert_eq!(home.work_revision().unwrap(), revision);
        assert!(home.list_acceptances("wi_1").unwrap().is_empty());
        drop(store);
        let mut reopened = WorkStore::open(dir.path().join("work.sqlite3")).unwrap();
        let replay = reopened
            .cancel_undelivered_execution(&request, true)
            .unwrap();
        assert_eq!(cancelled, replay);
    }
    #[test]
    fn failed_creation_marker_rolls_back_fresh_request_and_claim() {
        let dir = tempfile::tempdir().unwrap();
        let mut execution = WorkStore::open(dir.path().join("work.sqlite")).unwrap();
        execution.conn.execute_batch("CREATE TRIGGER reject_contract BEFORE INSERT ON evidence WHEN NEW.source='execution_registry_reserve_contract_v2' BEGIN SELECT RAISE(ABORT, 'contract failed'); END;").unwrap();
        let request = request();
        assert!(execution
            .reserve_execution(
                &request,
                &ReservationTarget::from_instance(&request.agent_instance, true, false)
            )
            .is_err());
        assert!(execution
            .execution_request(&request.owner_device_id, &request.reservation_id)
            .unwrap()
            .is_none());
        assert!(execution.held_claims("exec").unwrap().is_empty());
    }

    #[test]
    fn denied_without_claim_tombstone_still_closes_an_unknown_home_reserve() {
        let (_home_dir, mut home) = super::super::store_dispatch::tests::store();
        let item = super::super::store_dispatch::tests::accept(&mut home);
        let cmd = super::super::store_dispatch::tests::command(&item, false);
        let outcome = home.dispatch(&cmd).unwrap();
        let claim = outcome.claim.unwrap();
        let request = outcome.reservation.cancellation_request();
        home.conn
            .execute(
                "UPDATE execution_reservations SET state='unknown',claim_id=NULL,execution_epoch=NULL,claim_revision=NULL WHERE reservation_id=?1",
                params![request.reservation_id],
            )
            .unwrap();
        home.conn
            .execute(
                "UPDATE assignments SET claim_id=NULL WHERE assignment_id=?1",
                params![request.assignment_id],
            )
            .unwrap();
        home.conn
            .execute(
                "DELETE FROM execution_claims WHERE claim_id=?1",
                params![claim.claim_id],
            )
            .unwrap();
        let work = home.work_item("wi_1").unwrap().unwrap();
        home.stop_work("device-a", "wi_1", work.revision, Some(1), Utc::now())
            .unwrap();
        assert_eq!(
            home.execution_reservation(&request.reservation_id)
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Unknown
        );
        let dir = tempfile::tempdir().unwrap();
        let mut execution = WorkStore::open(dir.path().join("work.sqlite")).unwrap();
        let denied = execution
            .cancel_undelivered_execution(&request, false)
            .unwrap();
        assert!(denied.claim.is_none());
        assert!(home
            .settle_execution_cancellation(&request.reservation_id, denied.clone())
            .unwrap());
        assert_eq!(
            home.execution_reservation(&request.reservation_id)
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Released
        );
        let revision = home.work_revision().unwrap();
        assert!(home
            .settle_execution_cancellation(&request.reservation_id, denied)
            .unwrap());
        assert_eq!(home.work_revision().unwrap(), revision);
    }

    #[test]
    fn cancel_before_reserve_is_durable_and_late_reserve_never_holds_claim() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = WorkStore::open(dir.path().join("work.sqlite")).unwrap();
        let request = request();
        let response = store.cancel_undelivered_execution(&request, false).unwrap();
        assert!(response.durable);
        assert_eq!(response.request.unwrap().state, ReservationState::Denied);
        let reserve = store
            .reserve_execution(
                &request,
                &ReservationTarget::from_instance(&request.agent_instance, true, false),
            )
            .unwrap();
        assert!(reserve.duplicate);
        assert!(reserve.claim.is_none());
        assert_eq!(reserve.request.state, ReservationState::Denied);
    }
    #[test]
    fn reserved_cancel_requires_quiescent_writer_and_replays_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("work.sqlite");
        let mut store = WorkStore::open(&path).unwrap();
        let request = request();
        let reserved = store
            .reserve_execution(
                &request,
                &ReservationTarget::from_instance(&request.agent_instance, true, false),
            )
            .unwrap();
        let unknown = store.cancel_undelivered_execution(&request, false).unwrap();
        assert_eq!(unknown.claim.unwrap().occupancy, ClaimOccupancy::Held);
        let cancelled = store.cancel_undelivered_execution(&request, true).unwrap();
        assert_eq!(
            cancelled.claim.as_ref().unwrap().occupancy,
            ClaimOccupancy::Released
        );
        assert_eq!(
            cancelled.claim.as_ref().unwrap().release_reason,
            Some(ReleaseReason::CancelledBeforeDelivery)
        );
        let claim_id = reserved.claim.unwrap().claim_id;
        drop(store);
        let mut reopened = WorkStore::open(path).unwrap();
        let replay = reopened
            .cancel_undelivered_execution(&request, true)
            .unwrap();
        assert_eq!(replay.claim.unwrap().claim_id, claim_id);
        assert!(reopened.held_claims("exec").unwrap().is_empty());
    }
    #[test]
    fn running_or_body_accepted_claim_is_never_cancelled_as_undelivered() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = WorkStore::open(dir.path().join("work.sqlite")).unwrap();
        let request = request();
        let reserved = store
            .reserve_execution(
                &request,
                &ReservationTarget::from_instance(&request.agent_instance, true, false),
            )
            .unwrap();
        let claim = reserved.claim.unwrap();
        store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .unwrap();
        let response = store.cancel_undelivered_execution(&request, true).unwrap();
        assert_eq!(response.result_code, "unknown");
        assert_eq!(response.claim.unwrap().occupancy, ClaimOccupancy::Held);
    }

    #[test]
    fn cancellation_after_body_admission_fences_old_permit_and_keeps_held_claim() {
        use crate::coordination::outbox::{ExecutionGateCheckpoint, ExecutionGateFacts};
        let (_dir, mut store) = super::super::store_dispatch::tests::store();
        let dispatched = super::super::store_dispatch::tests::local_dispatch(&mut store);
        let claim = dispatched.claim.unwrap();
        let request = dispatched.reservation.cancellation_request();
        let effect = super::super::store_dispatch::tests::actual_effect(&store);
        let effect = store.claim_execution_effect(&effect.effect_id).unwrap();
        let response = store.cancel_undelivered_execution(&request, true).unwrap();
        assert_eq!(response.result_code, "unknown");
        let current = response.claim.unwrap();
        assert_eq!(current.occupancy, ClaimOccupancy::Held);
        assert!(current.revision > claim.revision);
        assert_eq!(current.execution_state, ClaimExecutionState::StopRequested);
        let facts = ExecutionGateFacts {
            coding_enabled: true,
            tab_grant_valid: true,
            capabilities_valid: true,
            target_alive: true,
            target_generation: Some(request.agent_instance.generation.clone()),
        };
        assert!(store
            .check_execution_gate(
                &effect.effect_id,
                ExecutionGateCheckpoint::BodyWrite,
                &facts
            )
            .is_err());
    }

    #[test]
    fn cancellation_identity_and_proof_keep_master_8tuple_none_slot() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = WorkStore::open(dir.path().join("work.sqlite")).unwrap();
        let request = request();
        let reserved = store
            .reserve_execution(
                &request,
                &ReservationTarget::from_instance(&request.agent_instance, true, false),
            )
            .unwrap();
        let claim = reserved.claim.unwrap();
        let accepted_req = reserved.request;
        let expected_identity = crate::coordination::capabilities::stable_hash(&(
            RESERVE_CONTRACT_SOURCE,
            (
                &accepted_req.owner_device_id,
                &accepted_req.reservation_id,
                &accepted_req.assignment_id,
                accepted_req.coordinator_epoch,
                &accepted_req.agent_instance,
                &accepted_req.resource_scope,
                None::<()>,
                &accepted_req.request_fingerprint,
            ),
            (
                &claim.claim_id,
                &claim.reservation_id,
                &claim.current_assignment_id,
                &claim.coordinator_device_id,
                claim.coordinator_epoch,
                &claim.execution_device_id,
                claim.execution_epoch,
                &claim.agent_instance,
                &claim.resource_scope,
                format_timestamp(claim.created_at),
            ),
        ));
        assert!(store
            .evidence(&format!("ev_reserve_v2_{expected_identity}"))
            .unwrap()
            .is_some());

        let cancelled = store.cancel_undelivered_execution(&request, true).unwrap();
        let cancelled_claim = cancelled.claim.unwrap();
        let expected_cancel_id = format!(
            "ev_cancel_v2_{}",
            crate::coordination::capabilities::stable_hash(&(
                CANCELLATION_PROOF_SOURCE,
                expected_identity,
                cancelled_claim.revision,
            ))
        );
        assert_eq!(
            cancelled_claim.release_evidence_id.as_deref(),
            Some(expected_cancel_id.as_str())
        );
        assert!(matches_cancellation_proof(
            &store.conn,
            cancelled.request.as_ref().unwrap(),
            &cancelled_claim,
            cancelled_claim.revision,
            cancelled_claim.release_evidence_id.as_deref().unwrap(),
        )
        .unwrap());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn legacy_cross_device_and_foreign_reservations_do_not_starve_local_cancellations() {
        use crate::coordination::work_store::WorkStoreActor;

        let (dir, mut store) = super::super::store_dispatch::tests::store();
        let outcome = super::super::store_dispatch::tests::local_dispatch(&mut store);
        let local_rsv_id = outcome.reservation.reservation_id.clone();
        let work = store.work_item("wi_1").unwrap().unwrap();
        let now = Utc::now();
        store
            .stop_work("device-a", "wi_1", work.revision, Some(1), now)
            .unwrap();

        let scope = ResourceScope::new(vec!["/work/repo".into()]).unwrap();
        let scope_json = serde_json::to_string(&scope).unwrap();
        let criteria_json = "[]";
        let remote_instance = AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-remote".into(),
            agent_id: "claude-code".into(),
            generation: "99:1".into(),
            native_session_id: None,
        };
        let remote_instance_json = serde_json::to_string(&remote_instance).unwrap();

        // 1. 插入 150 条（>128）创建时间更早的遗留跨机预留（owner=device-a, execution=device-b）。
        for idx in 0..150i64 {
            let wi_id = format!("wi_legacy_cross_{idx}");
            let as_id = format!("as_legacy_cross_{idx}");
            let rsv_id = format!("rsv_legacy_cross_{idx}");
            let ts = format_timestamp(now - chrono::Duration::seconds(10_000 - idx));
            let fp =
                request_fingerprint(&as_id, "device-a", 1, "device-b", &remote_instance, &scope);
            store
                .conn
                .execute(
                    "INSERT INTO work_items(
                        work_item_id, owner_device_id, coordinator_epoch, plan_id, plan_revision,
                        mode, project_id, parent_id, goal_summary, goal_hash, acceptance_criteria_json,
                        current_acceptance_id, mandate_id, inputs_json, declared_write_scope_json,
                        required_resources_json, legacy_evidence_json, lifecycle, outcome, waiting_on,
                        attention, revision, created_at, updated_at
                    ) VALUES (
                        ?1, 'device-a', 1, NULL, NULL,
                        'managed', 'prj_1', NULL, '历史跨机预留', ?2, ?3,
                        NULL, NULL, '[]', '[]',
                        '[]', NULL, 'ended', 'stopped', 'none',
                        NULL, 1, ?4, ?4
                    )",
                    params![wi_id, "a".repeat(64), criteria_json, ts],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO assignments(
                        assignment_id, work_item_id, agent_instance_json, mode, attempt, state,
                        recovery_of, claim_id, active_children, latest_report_json, started_at,
                        ended_at, end_reason, revision
                    ) VALUES (
                        ?1, ?2, ?3, 'dispatched', 1, 'pending',
                        NULL, NULL, 0, NULL, ?4,
                        NULL, NULL, 1
                    )",
                    params![as_id, wi_id, remote_instance_json, ts],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_reservations(
                        reservation_id, assignment_id, owner_device_id, coordinator_epoch,
                        execution_device_id, agent_instance_json, resource_scope_json,
                        request_fingerprint, state, claim_id, execution_epoch, claim_revision,
                        denial_code, revision, created_at
                    ) VALUES (
                        ?1, ?2, 'device-a', 1,
                        'device-b', ?3, ?4,
                        ?5, 'release_requested', NULL, NULL, NULL,
                        NULL, 1, ?6
                    )",
                    params![rsv_id, as_id, remote_instance_json, scope_json, fp, ts],
                )
                .unwrap();
        }

        let pending_all = store.pending_execution_cancellations().unwrap();
        assert_eq!(pending_all.len(), 1);
        assert_eq!(pending_all[0].reservation_id, local_rsv_id);

        let pending_a = store
            .pending_execution_cancellations_for_device("device-a")
            .unwrap();
        assert_eq!(pending_a.len(), 1);
        assert_eq!(pending_a[0].reservation_id, local_rsv_id);
        assert!(store
            .pending_execution_cancellations_for_device("device-b")
            .unwrap()
            .is_empty());

        // 2. 再插入 150 条（>128）更早的外机同机预留（owner=device-b, execution=device-b），
        //    确认 pending_execution_cancellations_for_device("device-a") 仍不被饿死。
        for idx in 0..150i64 {
            let wi_id = format!("wi_foreign_local_{idx}");
            let as_id = format!("as_foreign_local_{idx}");
            let rsv_id = format!("rsv_foreign_local_{idx}");
            let ts = format_timestamp(now - chrono::Duration::seconds(20_000 - idx));
            let fp =
                request_fingerprint(&as_id, "device-b", 1, "device-b", &remote_instance, &scope);
            store
                .conn
                .execute(
                    "INSERT INTO work_items(
                        work_item_id, owner_device_id, coordinator_epoch, plan_id, plan_revision,
                        mode, project_id, parent_id, goal_summary, goal_hash, acceptance_criteria_json,
                        current_acceptance_id, mandate_id, inputs_json, declared_write_scope_json,
                        required_resources_json, legacy_evidence_json, lifecycle, outcome, waiting_on,
                        attention, revision, created_at, updated_at
                    ) VALUES (
                        ?1, 'device-b', 1, NULL, NULL,
                        'managed', 'prj_1', NULL, '外机同机预留', ?2, ?3,
                        NULL, NULL, '[]', '[]',
                        '[]', NULL, 'ended', 'stopped', 'none',
                        NULL, 1, ?4, ?4
                    )",
                    params![wi_id, "b".repeat(64), criteria_json, ts],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO assignments(
                        assignment_id, work_item_id, agent_instance_json, mode, attempt, state,
                        recovery_of, claim_id, active_children, latest_report_json, started_at,
                        ended_at, end_reason, revision
                    ) VALUES (
                        ?1, ?2, ?3, 'dispatched', 1, 'pending',
                        NULL, NULL, 0, NULL, ?4,
                        NULL, NULL, 1
                    )",
                    params![as_id, wi_id, remote_instance_json, ts],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_reservations(
                        reservation_id, assignment_id, owner_device_id, coordinator_epoch,
                        execution_device_id, agent_instance_json, resource_scope_json,
                        request_fingerprint, state, claim_id, execution_epoch, claim_revision,
                        denial_code, revision, created_at
                    ) VALUES (
                        ?1, ?2, 'device-b', 1,
                        'device-b', ?3, ?4,
                        ?5, 'release_requested', NULL, NULL, NULL,
                        NULL, 1, ?6
                    )",
                    params![rsv_id, as_id, remote_instance_json, scope_json, fp, ts],
                )
                .unwrap();
        }

        let pending_a = store
            .pending_execution_cancellations_for_device("device-a")
            .unwrap();
        assert_eq!(pending_a.len(), 1);
        assert_eq!(pending_a[0].reservation_id, local_rsv_id);

        drop(store);
        let actor = WorkStoreActor::spawn(dir.path().join("work.sqlite3")).unwrap();
        let async_a = actor
            .handle
            .pending_execution_cancellations_for_device("device-a".into())
            .await
            .unwrap();
        assert_eq!(async_a.len(), 1);
        assert_eq!(async_a[0].reservation_id, local_rsv_id);

        let async_b = actor
            .handle
            .pending_execution_cancellations_for_device("device-b".into())
            .await
            .unwrap();
        assert_eq!(async_b.len(), 128);
        assert!(async_b
            .iter()
            .all(|r| r.owner_device_id == "device-b" && r.execution_device_id == "device-b"));

        let async_all = actor
            .handle
            .pending_execution_cancellations()
            .await
            .unwrap();
        assert_eq!(async_all.len(), 128);
        assert!(async_all
            .iter()
            .all(|r| r.owner_device_id == r.execution_device_id));
        actor.shutdown().await.unwrap();
    }

    #[test]
    fn settle_execution_cancellation_verifies_legacy_foreign_scope_proof() {
        let (_dir, mut store) = super::super::store_dispatch::tests::store();
        let dispatched = super::super::store_dispatch::tests::local_dispatch(&mut store);
        let rsv_id = dispatched.reservation.reservation_id.clone();
        let assignment_id = dispatched.reservation.assignment_id.clone();
        let work = store.work_item("wi_1").unwrap().unwrap();
        store
            .stop_work("device-a", "wi_1", work.revision, Some(1), Utc::now())
            .unwrap();

        let legacy_scope = LegacyForeignExecutionScope {
            project_id: "prj_1".into(),
            execution_device_id: "device-a".into(),
            canonical_root: "/work/repo".into(),
            root_identity: "root-id-1".into(),
            project_revision: 1,
            grant_revision: 1,
            catalog_revision: "cat-1".into(),
            declared_write_scope: vec!["/work/repo".into()],
            required_resources: vec![],
            action_scope: vec![],
        };
        let legacy_scope_json = serde_json::to_string(&legacy_scope).unwrap();
        store
            .conn
            .execute(
                "ALTER TABLE execution_reservations ADD COLUMN foreign_scope_json TEXT",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "ALTER TABLE execution_requests ADD COLUMN foreign_scope_json TEXT",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE execution_reservations SET foreign_scope_json=?1 WHERE reservation_id=?2",
                params![legacy_scope_json, rsv_id],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE execution_requests SET foreign_scope_json=?1 WHERE reservation_id=?2",
                params![legacy_scope_json, rsv_id],
            )
            .unwrap();

        // stop_work 会将本地 claim.revision 推进至 2；从库里重读后再 +1（=3），确保步骤 2 落库后 current.revision == claim.revision。
        let mut claim = store
            .execution_claim(&dispatched.claim.unwrap().claim_id)
            .unwrap()
            .unwrap();
        claim.occupancy = ClaimOccupancy::Released;
        claim.execution_state = ClaimExecutionState::Reserved;
        claim.release_reason = Some(ReleaseReason::CancelledBeforeDelivery);
        claim.released_at = Some(Utc::now());
        claim.revision += 1;
        let mut req = dispatched.reservation.cancellation_request();
        req.state = ReservationState::Released;
        req.claim_id = Some(claim.claim_id.clone());
        req.execution_epoch = Some(claim.execution_epoch);
        req.claim_revision = Some(claim.revision);

        // 1) 无 foreign_scope 的证明在存在 legacy foreign_scope_json 时必须拒绝（fail-closed）
        let mut wrong_claim = claim.clone();
        wrong_claim.release_evidence_id = Some(cancellation_proof_id(
            &req,
            &wrong_claim,
            wrong_claim.revision,
        ));
        let wrong_resp = ExecutionResponse {
            result_code: "released".into(),
            request: Some(req.clone()),
            claim: Some(wrong_claim),
            payload_hash: None,
            durable: true,
        };
        assert!(
            !store
                .settle_execution_cancellation(&rsv_id, wrong_resp)
                .unwrap(),
            "缺少 legacy foreign_scope 的取消证明不得结算"
        );

        // 2) 携带匹配的 legacy foreign_scope 证明在主路径（line 697）成功结算
        let mut scoped_claim = claim.clone();
        scoped_claim.release_evidence_id = Some(cancellation_proof_id_with_legacy_foreign_scope(
            &req,
            &scoped_claim,
            scoped_claim.revision,
            Some(&legacy_scope),
        ));
        let scoped_resp = ExecutionResponse {
            result_code: "released".into(),
            request: Some(req.clone()),
            claim: Some(scoped_claim.clone()),
            payload_hash: None,
            durable: true,
        };
        assert!(
            store
                .settle_execution_cancellation(&rsv_id, scoped_resp.clone())
                .unwrap(),
            "匹配的 legacy foreign_scope 证明必须通过主路径结算"
        );
        assert_eq!(
            store.execution_reservation(&rsv_id).unwrap().unwrap().state,
            ReservationState::Released
        );

        // 3) 模拟 reservation 已 Released 但 assignment 仍 Pending（补投影分支 line 668）：
        //    必须同样经 matches_cancellation_proof 核验 legacy foreign_scope 后才补齐 Ended 投影。
        store
            .conn
            .execute(
                "UPDATE assignments SET state='pending', end_reason=NULL, ended_at=NULL WHERE assignment_id=?1",
                params![assignment_id],
            )
            .unwrap();
        assert!(store
            .settle_execution_cancellation(&rsv_id, scoped_resp)
            .unwrap());
        let state_after: String = store
            .conn
            .query_row(
                "SELECT state FROM assignments WHERE assignment_id=?1",
                params![assignment_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            state_after, "ended",
            "Released 重复回执分支必须经 matches_cancellation_proof 校验 legacy foreign_scope 后补齐 assignment 投影"
        );
    }
}
