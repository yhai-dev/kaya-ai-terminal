// 普通managed执行的release-only终止：真实退出不代表任务验收，也不复活用户停止的工作。
use super::store_execution::{read_claim_tx, read_request_tx, release_execution_claim_tx};
use super::store_work::{insert_evidence_tx, read_assignment_tx, read_work_item_tx};
use super::{
    bump_work_revision, format_timestamp, new_id, to_json, CoordinationError, CoordinationResult,
    WorkStore,
};
use crate::coordination::execution::{
    ExecutionClaim, ExecutionRequest, ExecutionResponse, ReleaseReason,
};
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::work::{Evidence, EvidenceKind, WorkItemMode};
use chrono::Utc;
use rusqlite::{params, Connection};

fn invalid() -> CoordinationError {
    CoordinationError::InvalidWorkEntity("managed_exit_identity")
}

fn request_matches_claim(request: &ExecutionRequest, claim: &ExecutionClaim) -> bool {
    request.owner_device_id == claim.coordinator_device_id
        && request.coordinator_epoch == claim.coordinator_epoch
        && request.assignment_id == claim.current_assignment_id
        && request.claim_id.as_deref() == Some(claim.claim_id.as_str())
        && Some(request.reservation_id.as_str()) == claim.reservation_id.as_deref()
        && request.execution_epoch == Some(claim.execution_epoch)
        && request.claim_revision == Some(claim.revision)
        && request.agent_instance == claim.agent_instance
        && request.resource_scope == claim.resource_scope
        && request.request_fingerprint
            == crate::coordination::execution::request_fingerprint(
                &request.assignment_id,
                &request.owner_device_id,
                request.coordinator_epoch,
                &claim.execution_device_id,
                &claim.agent_instance,
                &claim.resource_scope,
            )
}

fn finish_assignment_tx(
    conn: &Connection,
    claim: &ExecutionClaim,
    now: chrono::DateTime<Utc>,
) -> CoordinationResult<bool> {
    let Some(assignment) = read_assignment_tx(conn, &claim.current_assignment_id)? else {
        return Ok(false);
    };
    let item = read_work_item_tx(conn, &assignment.work_item_id)?.ok_or_else(invalid)?;
    let known_no_children: bool = conn.query_row(
        "SELECT typeof(active_children)='integer' AND active_children=0 FROM assignments WHERE assignment_id=?1",
        params![assignment.assignment_id], |row| row.get(0),
    )?;
    if !known_no_children
        || assignment.active_children != 0
        || assignment.agent_instance != claim.agent_instance
        || assignment.claim_id.as_deref() != Some(claim.claim_id.as_str())
        || item.mode != WorkItemMode::Managed
        || item.owner_device_id != claim.coordinator_device_id
        || item.coordinator_epoch != claim.coordinator_epoch
    {
        return Ok(false);
    }
    conn.execute("UPDATE assignments SET state='ended',end_reason='interrupted',ended_at=?1,revision=revision+1 WHERE assignment_id=?2 AND (state!='ended' OR end_reason!='interrupted')", params![format_timestamp(now), assignment.assignment_id])?;
    // Stop/已有最终结果保持原值，只有仍open的失败执行收口为dropped。
    conn.execute("UPDATE work_items SET lifecycle='ended',outcome='dropped',waiting_on='none',attention='failed',revision=revision+1,updated_at=?1 WHERE work_item_id=?2 AND lifecycle='open'", params![format_timestamp(now), item.work_item_id])?;
    conn.execute("UPDATE mandates SET status='revoked',revision=revision+1 WHERE mandate_id=?1 AND status='active'", params![item.mandate_id])?;
    Ok(true)
}

fn effects_match_claim(conn: &Connection, claim: &ExecutionClaim) -> CoordinationResult<bool> {
    let mismatched: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM execution_outbox_effects WHERE reservation_id=?1 AND \
         (kind='runtime_config' OR (kind='terminal_write' AND \
         (owner_device_id IS NOT ?2 OR coordinator_epoch IS NOT ?3 OR assignment_id IS NOT ?4 \
         OR execution_device_id IS NOT ?5 OR execution_epoch IS NOT ?6 OR claim_id IS NOT ?7))))",
        params![
            claim.reservation_id,
            claim.coordinator_device_id,
            claim.coordinator_epoch as i64,
            claim.current_assignment_id,
            claim.execution_device_id,
            claim.execution_epoch as i64,
            claim.claim_id
        ],
        |row| row.get(0),
    )?;
    Ok(!mismatched)
}

impl WorkStore {
    pub(crate) fn managed_exit_candidates(
        &self,
        device: &str,
    ) -> CoordinationResult<Vec<ExecutionClaim>> {
        let mut query = self.conn.prepare("SELECT c.claim_id FROM execution_claims c WHERE c.occupancy='held' AND c.confirmed=1 AND c.execution_device_id=?1 AND c.reservation_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM execution_outbox_effects e WHERE e.claim_id=c.claim_id AND e.kind='runtime_config') ORDER BY c.created_at LIMIT 128")?;
        let ids = query
            .query_map(params![device], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        ids.into_iter()
            .map(|id| self.execution_claim(&id)?.ok_or_else(invalid))
            .collect()
    }

    pub(crate) fn settle_managed_process_exit(
        &mut self,
        id: &str,
        expected_revision: u64,
        instance: &AgentInstanceKey,
    ) -> CoordinationResult<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(claim) = read_claim_tx(&tx, id)? else {
            return Ok(false);
        };
        if !claim.is_held()
            || !claim.confirmed
            || claim.revision != expected_revision
            || claim.agent_instance != *instance
            || claim.execution_device_id != instance.device_id
            || !crate::coordination::observed_exit::verified_process_exit(instance)
        {
            return Ok(false);
        }
        let Some(reservation_id) = claim.reservation_id.as_deref() else {
            return Ok(false);
        };
        let Some(request) = read_request_tx(&tx, &claim.coordinator_device_id, reservation_id)?
        else {
            return Ok(false);
        };
        if !request_matches_claim(&request, &claim) || !effects_match_claim(&tx, &claim)? {
            return Ok(false);
        }
        let config: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM execution_outbox_effects WHERE reservation_id=?1 AND kind='runtime_config')", params![reservation_id], |row| row.get(0))?;
        if config {
            return Ok(false);
        }
        // receipt的持久身份不能因真实退出而被放宽。只结算原request自己的未知写。
        let ids = {
            let mut q = tx.prepare("SELECT effect_id FROM execution_effect_receipts WHERE owner_device_id=?1 AND reservation_id=?2")?;
            let ids = q
                .query_map(
                    params![claim.coordinator_device_id, reservation_id],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            ids
        };
        let mut unknown = Vec::new();
        for effect_id in ids {
            let receipt = super::store_execution::read_effect_receipt_tx(
                &tx,
                &claim.coordinator_device_id,
                &effect_id,
            )?
            .ok_or_else(invalid)?;
            if receipt.assignment_id != claim.current_assignment_id
                || receipt.coordinator_epoch != claim.coordinator_epoch
                || receipt.execution_device_id != claim.execution_device_id
                || receipt.execution_epoch != claim.execution_epoch
                || receipt.agent_instance != claim.agent_instance
                || receipt.request_fingerprint != request.request_fingerprint
                || receipt.claim_id.as_deref() != Some(id)
            {
                return Ok(false);
            }
            if receipt.state == crate::coordination::execution::ReceiptState::Unknown {
                let previous: ExecutionResponse = serde_json::from_str(&receipt.receipt_json)
                    .map_err(|_| CoordinationError::StorageCorrupt("managed_exit_receipt"))?;
                unknown.push((effect_id, previous.payload_hash));
            }
        }
        let now = Utc::now();
        if !finish_assignment_tx(&tx, &claim, now)? {
            return Ok(false);
        }
        // 已认领/已写未知由ProcessExit结算done，不伪记为未投递；pending才可drop。
        tx.execute("UPDATE execution_outbox_effects SET state=CASE WHEN state='pending' THEN 'dropped' WHEN state IN ('executing','ambiguous') THEN 'done' ELSE state END WHERE reservation_id=?1 AND kind='terminal_write'", params![reservation_id])?;
        tx.execute("UPDATE execution_effect_receipts SET state='accepted',result_code='process_exited' WHERE owner_device_id=?1 AND reservation_id=?2 AND state='unknown'", params![claim.coordinator_device_id, reservation_id])?;
        let evidence_id = new_id("ev");
        insert_evidence_tx(
            &tx,
            &Evidence {
                evidence_id: evidence_id.clone(),
                kind: EvidenceKind::ProcessExit,
                source: "os_verified_managed_exit".into(),
                agent_instance: Some(instance.clone()),
                observed_at: now,
                acceptance_id: None,
                summary: "操作系统已核验原实例退出，派发操作中断".into(),
                content_hash: None,
                valid: true,
            },
        )?;
        let released = release_execution_claim_tx(
            &tx,
            id,
            ReleaseReason::Exited,
            Some(&evidence_id),
            expected_revision,
        )?;
        let request = read_request_tx(&tx, &claim.coordinator_device_id, reservation_id)?
            .ok_or_else(invalid)?;
        for (effect_id, payload_hash) in unknown {
            let response = ExecutionResponse {
                result_code: "process_exited".into(),
                request: Some(request.clone()),
                claim: Some(released.clone()),
                payload_hash,
                durable: true,
            };
            tx.execute("UPDATE execution_effect_receipts SET claim_revision=?1,receipt_json=?2 WHERE owner_device_id=?3 AND effect_id=?4", params![released.revision as i64, to_json(&response)?, claim.coordinator_device_id, effect_id])?;
        }
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::store_execution::ReservationTarget;
    use super::*;

    #[test]
    fn unknown_stored_children_are_not_treated_as_zero_on_process_exit() {
        let (_dir, mut store) = super::super::store_dispatch::tests::store();
        let item = super::super::store_dispatch::tests::accept(&mut store);
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let mut started = 0;
        for _ in 0..50 {
            started = crate::agents::instance::process_started_at(pid);
            if started != 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_ne!(started, 0);
        let mut command = super::super::store_dispatch::tests::command(&item, false);
        command.begin.agent_instance.generation = format!("{pid}:{started}");
        let instance = command.begin.agent_instance.clone();
        command.target = Some(ReservationTarget::from_instance(&instance, true, false));
        let claim = store.dispatch(&command).unwrap().claim.unwrap();
        store
            .conn
            .execute(
                "UPDATE assignments SET active_children=-1 WHERE assignment_id=?1",
                params![claim.current_assignment_id],
            )
            .unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(
            store
                .assignment(&claim.current_assignment_id)
                .unwrap_err()
                .code(),
            "storage_corrupt"
        );
        assert!(!store
            .settle_managed_process_exit(&claim.claim_id, claim.revision, &instance)
            .unwrap());
        assert!(store
            .execution_claim(&claim.claim_id)
            .unwrap()
            .unwrap()
            .is_held());
    }
}
