// Scheduler只持有自己的阻塞投影；不接管人工等待，不扩大授权，不产生Chat。
use super::*;
use crate::coordination::scheduler::SchedulerBlock;
use crate::coordination::work::{Attention, WaitingOn};
use rusqlite::{params, OptionalExtension};

pub(super) const SCHEDULER_PROJECTION_SCHEMA_SQL:&str="CREATE TABLE IF NOT EXISTS scheduler_blocks(work_item_id TEXT PRIMARY KEY REFERENCES work_items(work_item_id),work_revision INTEGER NOT NULL,block_json TEXT NOT NULL)";
#[derive(Debug, Clone)]
pub(crate) struct SchedulerProjectionCommand {
    pub owner: String,
    pub writer_epoch: u64,
    pub work_item_id: String,
    pub work_revision: u64,
    pub mandate_revision: Option<u64>,
    pub policy_version: String,
    /// None表示已重新就绪，只清除本Scheduler仍持有的阻塞。
    pub blocked: Option<(String, Option<crate::coordination::model::AgentInstanceKey>)>,
}
fn state(reason: &str) -> Option<(WaitingOn, Option<Attention>)> {
    Some(match reason {
        "authorization_required"
        | "project_not_enrolled"
        | "coordinator_stale"
        | "mandate_missing"
        | "mandate_invalid"
        | "target_unknown"
        | "target_stale"
        | "execution_root_unknown"
        | "unknown_write_scope"
        | "write_scope_escape"
        | "resource_scope_invalid" => (WaitingOn::Person, Some(Attention::Review)),
        "dependency_unresolved" => (WaitingOn::Dependency, None),
        "dependency_invalidated" => (WaitingOn::Dependency, Some(Attention::Review)),
        "resource_busy" | "instance_stale" => (WaitingOn::Worker, None),
        "capability_unavailable" => (WaitingOn::Worker, Some(Attention::Review)),
        _ => return None,
    })
}
fn read(conn: &Connection, id: &str, revision: u64) -> CoordinationResult<Option<SchedulerBlock>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT block_json FROM scheduler_blocks WHERE work_item_id=?1 AND work_revision=?2",
            params![id, sqlite_i64(revision, "work_revision")?],
            |row| row.get(0),
        )
        .optional()?;
    raw.map(|raw| {
        let block: SchedulerBlock = serde_json::from_str(&raw)
            .map_err(|_| CoordinationError::StorageCorrupt("scheduler_block"))?;
        if block.work_item_id != id
            || block.work_revision != revision
            || state(&block.reason_code).is_none()
        {
            return Err(CoordinationError::StorageCorrupt("scheduler_block"));
        }
        Ok(block)
    })
    .transpose()
}

// 只加证据的事务不改变调度等待的所有权；把现有CAS身份一同推进。
pub(super) fn advance_evidence_revision_tx(
    conn: &Connection,
    id: &str,
    previous: u64,
    next: u64,
) -> CoordinationResult<()> {
    let Some(mut block) = read(conn, id, previous)? else {
        return Ok(());
    };
    let Some(item) = super::store_work::read_work_item_tx(conn, id)? else {
        return Ok(());
    };
    if item.revision != next || state(&block.reason_code) != Some((item.waiting_on, item.attention))
    {
        return Ok(());
    }
    block.work_revision = next;
    conn.execute("UPDATE scheduler_blocks SET work_revision=?1,block_json=?2 WHERE work_item_id=?3 AND work_revision=?4",params![sqlite_i64(next,"work_revision")?,to_json(&block)?,id,sqlite_i64(previous,"work_revision")?])?;
    Ok(())
}
impl WorkStore {
    pub fn scheduler_block(
        &self,
        id: &str,
        revision: u64,
    ) -> CoordinationResult<Option<SchedulerBlock>> {
        read(&self.conn, id, revision)
    }
    pub(crate) fn project_scheduler_state(
        &mut self,
        command: SchedulerProjectionCommand,
    ) -> CoordinationResult<WorkItem> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let mut item = super::store_work::read_work_item_tx(&tx, &command.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if item.owner_device_id != command.owner
            || item.coordinator_epoch != command.writer_epoch
            || read_meta_u64(&tx, "task_scheduling_writer_epoch")? != command.writer_epoch
            || item.revision != command.work_revision
        {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let mandate = item
            .mandate_id
            .as_deref()
            .map(|id| super::store_work::read_mandate_tx(&tx, id))
            .transpose()?
            .flatten();
        if mandate.as_ref().map(|mandate| mandate.revision) != command.mandate_revision
            || super::store_proactivity::current_policy(&tx)?.policy_version
                != command.policy_version
        {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        if !item.is_open() || !item.is_managed() {
            return Ok(item);
        }
        let active:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM assignments a WHERE a.work_item_id=?1 AND a.state!='ended') OR EXISTS(SELECT 1 FROM execution_claims c JOIN assignments a ON a.assignment_id=c.current_assignment_id WHERE a.work_item_id=?1 AND c.occupancy='held') OR EXISTS(SELECT 1 FROM execution_reservations r JOIN assignments a ON a.assignment_id=r.assignment_id WHERE a.work_item_id=?1 AND r.state IN ('prepared','accepted','unknown','release_requested'))",params![item.work_item_id],|row|row.get(0))?;
        if active {
            return Ok(item);
        }
        let owned = read(&tx, &item.work_item_id, item.revision)?;
        let (waiting, attention, next) = match command.blocked {
            Some((reason, target)) => {
                let Some((waiting, attention)) = state(&reason) else {
                    return Ok(item);
                };
                // 没有当前Scheduler身份的人工/evidence等待绝不由后台改写。
                if owned.is_none()
                    && matches!(
                        item.waiting_on,
                        WaitingOn::Person | WaitingOn::Delivery | WaitingOn::Evidence
                    )
                {
                    return Ok(item);
                }
                if target
                    .as_ref()
                    .is_some_and(|target| !target.has_required_identity())
                {
                    return Err(CoordinationError::InvalidWorkEntity("scheduler_target"));
                }
                let mut block = SchedulerBlock {
                    work_item_id: item.work_item_id.clone(),
                    work_revision: item.revision,
                    reason_code: reason,
                    target,
                    previous_waiting_on: owned
                        .as_ref()
                        .map_or(item.waiting_on, |block| block.previous_waiting_on),
                    previous_attention: owned
                        .as_ref()
                        .map_or(item.attention, |block| block.previous_attention),
                };
                if owned.as_ref() == Some(&block)
                    && item.waiting_on == waiting
                    && item.attention == attention
                {
                    return Ok(item);
                }
                block.work_revision = item
                    .revision
                    .checked_add(1)
                    .ok_or(CoordinationError::WorkRevisionConflict)?;
                (waiting, attention, Some(block))
            }
            None => {
                let Some(owned) = owned else {
                    return Ok(item);
                };
                (owned.previous_waiting_on, owned.previous_attention, None)
            }
        };
        item.revision = item
            .revision
            .checked_add(1)
            .ok_or(CoordinationError::WorkRevisionConflict)?;
        item.waiting_on = waiting;
        item.attention = attention;
        item.updated_at = Utc::now();
        let changed=tx.execute("UPDATE work_items SET waiting_on=?1,attention=?2,revision=?3,updated_at=?4 WHERE work_item_id=?5 AND revision=?6",params![super::store_work::enum_text(&waiting)?,attention.map(|attention|super::store_work::enum_text(&attention)).transpose()?,sqlite_i64(item.revision,"work_revision")?,format_timestamp(item.updated_at),item.work_item_id,sqlite_i64(command.work_revision,"work_revision")?])?;
        if changed != 1 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        match next {
            Some(block) => {
                tx.execute("INSERT INTO scheduler_blocks VALUES(?1,?2,?3) ON CONFLICT(work_item_id) DO UPDATE SET work_revision=excluded.work_revision,block_json=excluded.block_json",params![item.work_item_id,sqlite_i64(item.revision,"work_revision")?,to_json(&block)?])?;
            }
            None => {
                tx.execute(
                    "DELETE FROM scheduler_blocks WHERE work_item_id=?1",
                    params![item.work_item_id],
                )?;
            }
        }
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(item)
    }
}

#[cfg(test)]
mod tests {
    use super::super::store_dispatch::tests::{accept, store};
    use super::*;
    fn command(
        store: &WorkStore,
        item: &WorkItem,
        reason: Option<&str>,
    ) -> SchedulerProjectionCommand {
        SchedulerProjectionCommand {
            owner: item.owner_device_id.clone(),
            writer_epoch: item.coordinator_epoch,
            work_item_id: item.work_item_id.clone(),
            work_revision: item.revision,
            mandate_revision: Some(1),
            policy_version: store.proactivity_policy().unwrap().policy_version,
            blocked: reason.map(|reason| (reason.into(), None)),
        }
    }
    #[test]
    fn scheduler_block_projection_uses_cas_stable_revision_and_correct_waiting_categories() {
        let (_dir, mut store) = store();
        let item = accept(&mut store);
        let original = item.waiting_on;
        let initial = command(&store, &item, Some("authorization_required"));
        let auth = store.project_scheduler_state(initial.clone()).unwrap();
        assert_eq!(auth.waiting_on, WaitingOn::Person);
        assert_eq!(auth.attention, Some(Attention::Review));
        let same = command(&store, &auth, Some("authorization_required"));
        assert_eq!(
            store.project_scheduler_state(same).unwrap().revision,
            auth.revision
        );
        assert!(
            store.project_scheduler_state(initial).is_err(),
            "stale projection cannot overwrite current work"
        );
        let busy_command = command(&store, &auth, Some("resource_busy"));
        let busy = store.project_scheduler_state(busy_command).unwrap();
        assert_eq!(busy.waiting_on, WaitingOn::Worker);
        assert_eq!(busy.attention, None);
        let dependency_command = command(&store, &busy, Some("dependency_unresolved"));
        let dependency = store.project_scheduler_state(dependency_command).unwrap();
        assert_eq!(dependency.waiting_on, WaitingOn::Dependency);
        let ready_command = command(&store, &dependency, None);
        let ready = store.project_scheduler_state(ready_command).unwrap();
        assert_eq!(ready.waiting_on, original);
        assert!(store
            .scheduler_block(&ready.work_item_id, ready.revision)
            .unwrap()
            .is_none());
    }
    #[test]
    fn scheduler_projection_never_clears_a_new_manual_person_wait() {
        let (_dir, mut store) = store();
        let item = accept(&mut store);
        let blocked_command = command(&store, &item, Some("authorization_required"));
        let mut waiting = store.project_scheduler_state(blocked_command).unwrap();
        let revision = waiting.revision;
        waiting.waiting_on = WaitingOn::Person;
        waiting.attention = Some(Attention::Answer);
        waiting.revision += 1;
        let manual = store.update_work_item(&waiting, revision).unwrap();
        assert!(store
            .scheduler_block(&manual.work_item_id, manual.revision)
            .unwrap()
            .is_none());
        let ready_command = command(&store, &manual, None);
        let unchanged = store.project_scheduler_state(ready_command).unwrap();
        assert_eq!(unchanged.revision, manual.revision);
        assert_eq!(unchanged.attention, Some(Attention::Answer));
        let snapshot = store
            .scheduling_snapshot(
                "device-a",
                &store.proactivity_policy().unwrap().policy_version,
            )
            .unwrap();
        assert!(snapshot.scheduler_blocks.is_empty());
        assert!(
            matches!(&crate::coordination::scheduler::schedule(&snapshot)[0],crate::coordination::scheduler::ScheduleCandidate::Blocked{reason_code,..} if reason_code=="waiting_on_evidence_or_person")
        );
    }
    #[test]
    fn scheduler_owned_block_survives_restart_and_remains_eligible_for_reevaluation() {
        let (dir, mut store) = store();
        let item = accept(&mut store);
        let blocked_command = command(&store, &item, Some("authorization_required"));
        let blocked = store.project_scheduler_state(blocked_command).unwrap();
        drop(store);
        let recovered = WorkStore::open(dir.path().join("work.sqlite3")).unwrap();
        let record = recovered
            .scheduler_block(&blocked.work_item_id, blocked.revision)
            .unwrap()
            .unwrap();
        assert_eq!(record.reason_code, "authorization_required");
        let snapshot = recovered
            .scheduling_snapshot(
                "device-a",
                &recovered.proactivity_policy().unwrap().policy_version,
            )
            .unwrap();
        assert_eq!(snapshot.scheduler_blocks.len(), 1);
        assert!(
            !matches!(&crate::coordination::scheduler::schedule(&snapshot)[0],crate::coordination::scheduler::ScheduleCandidate::Blocked{reason_code,..} if reason_code=="waiting_on_evidence_or_person")
        );
    }
}
