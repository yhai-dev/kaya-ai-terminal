// 只有本机用户可通过专用 IPC 登记手动证据。模型 report 不调用本入口。
use super::store_work::{insert_evidence_tx, read_assignment_tx, read_work_item_tx};
use super::{
    bump_work_revision, ensure_work_write_allowed, format_timestamp, read_meta_u64,
    CoordinationError, CoordinationResult, WorkStore, WorkStoreHandle,
};
use crate::coordination::capabilities::stable_hash;
use crate::coordination::model::clean_metadata;
use crate::coordination::work::{Evidence, EvidenceKind, WorkLifecycle};
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
impl WorkStore {
    pub fn register_manual_evidence(
        &mut self,
        owner_device_id: &str,
        work_item_id: &str,
        expected_revision: u64,
        summary: &str,
    ) -> CoordinationResult<Evidence> {
        let summary = clean_metadata(summary, 512).ok_or(CoordinationError::InvalidWorkEntity(
            "manual_evidence_summary",
        ))?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let item =
            read_work_item_tx(&tx, work_item_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if item.revision != expected_revision {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        if item.owner_device_id != owner_device_id
            || item.coordinator_epoch != read_meta_u64(&tx, "task_scheduling_writer_epoch")?
            || item.lifecycle != WorkLifecycle::Open
        {
            return Err(CoordinationError::WorkWriteDenied);
        }
        let assignment_id: Option<String> = tx.query_row("SELECT assignment_id FROM assignments WHERE work_item_id = ?1 ORDER BY attempt DESC LIMIT 1", params![work_item_id], |row| row.get(0)).optional()?;
        let instance = assignment_id
            .map(|id| read_assignment_tx(&tx, &id))
            .transpose()?
            .flatten()
            .map(|assignment| assignment.agent_instance);
        let evidence = Evidence {
            evidence_id: format!("ev_{}", uuid::Uuid::new_v4().simple()),
            kind: EvidenceKind::ManualConfirmation,
            source: format!("local_user:{work_item_id}"),
            agent_instance: instance,
            observed_at: Utc::now(),
            acceptance_id: None,
            content_hash: Some(stable_hash(&summary)),
            summary,
            valid: true,
        };
        if let Some(code) = crate::coordination::work::validate_evidence(&evidence) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        insert_evidence_tx(&tx, &evidence)?;
        super::store_progress::record_progress_tx(
            &tx,
            work_item_id,
            "manual_evidence",
            evidence
                .content_hash
                .as_deref()
                .expect("derived summary hash"),
        )?;
        tx.execute("UPDATE work_items SET revision = revision + 1, updated_at = ?1 WHERE work_item_id = ?2", params![format_timestamp(evidence.observed_at),work_item_id])?;
        super::store_scheduler_projection::advance_evidence_revision_tx(
            &tx,
            work_item_id,
            item.revision,
            item.revision
                .checked_add(1)
                .ok_or(CoordinationError::WorkRevisionConflict)?,
        )?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(evidence)
    }
}
impl WorkStoreHandle {
    pub async fn register_manual_evidence(
        &self,
        owner: String,
        id: String,
        expected: u64,
        summary: String,
    ) -> CoordinationResult<Evidence> {
        self.access(move |store| store.register_manual_evidence(&owner, &id, expected, &summary))
            .await
    }
}
