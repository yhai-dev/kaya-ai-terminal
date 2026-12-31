//! 设备换代只隔离旧工作。工作库里的设备、项目、实例都只是核对线索，不提供授权。
use super::{
    bump_work_revision, ensure_work_write_allowed, format_timestamp, has_active_local_execution,
    read_meta_u64, sqlite_i64, store_work, work_item_has_unsettled_cross_device, CoordinationError,
    CoordinationResult, WorkStore,
};
use crate::coordination::adoption::ConfirmDeviceReview;
use crate::coordination::work_view::{DeviceReview, ReviewDelivery};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};

// previous_owner 始终是首次换代前的执行来源。后续认领只更新 work_items.owner_device_id。
pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS device_work_reviews (
    work_item_id TEXT PRIMARY KEY REFERENCES work_items(work_item_id),
    previous_owner TEXT NOT NULL,
    delivery TEXT NOT NULL
)";

fn local_candidate(conn: &Connection, id: &str, previous: &str) -> CoordinationResult<bool> {
    if work_item_has_unsettled_cross_device(conn, id, previous)? {
        return Ok(false);
    }
    if has_active_local_execution(conn, id, previous)? {
        return Ok(true);
    }
    // 重新打开时 pending 已经封存，不能依赖活实例。尚未派发的工作用原项目归属核对。
    Ok(conn.query_row(
        "SELECT (
             EXISTS(SELECT 1 FROM work_items w JOIN projects p ON p.project_id=w.project_id
                    WHERE w.work_item_id=?1 AND p.device_id=?2)
             OR EXISTS(SELECT 1 FROM execution_outbox_effects WHERE work_item_id=?1
                    AND kind IN ('terminal_write','runtime_config','execution_reserve')
                    AND owner_device_id=?2 AND (execution_device_id IS NULL OR execution_device_id=?2))
         ) AND NOT EXISTS(SELECT 1 FROM execution_outbox_effects WHERE work_item_id=?1
                AND (kind='peer_send' OR owner_device_id!=?2 OR execution_device_id!=?2))
           AND NOT EXISTS(SELECT 1 FROM assignments WHERE work_item_id=?1
                AND (CASE WHEN json_valid(agent_instance_json)
                     THEN json_extract(agent_instance_json,'$.device_id') END) IS NOT ?2)",
        params![id, previous],
        |row| row.get(0),
    )?)
}

pub(super) fn stage_tx(conn: &Connection, device: &str, now: &str) -> CoordinationResult<usize> {
    let mut query = conn.prepare(
        "SELECT w.work_item_id, w.owner_device_id, r.previous_owner FROM work_items w
         LEFT JOIN device_work_reviews r USING(work_item_id)
         WHERE w.lifecycle='open' AND w.owner_device_id!=?1
           AND (r.work_item_id IS NULL OR (w.mode='observed' AND w.mandate_id IS NULL
                AND (w.waiting_on!='person' OR w.attention IS NOT 'review')))",
    )?;
    let candidates = query
        .query_map([device], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut count = 0;
    for (id, owner, origin) in candidates {
        if !local_candidate(conn, &id, origin.as_deref().unwrap_or(&owner))? {
            continue;
        }
        // 普通恢复会封存旧票（pending -> dropped，executing -> ambiguous）。
        // 只在首次换代前记录投递分类，后续换代不能从已封存的票重新推断。
        if origin.is_none() {
            conn.execute(
                "INSERT INTO device_work_reviews(work_item_id,previous_owner,delivery)
                 SELECT ?1,?2,CASE
                   WHEN MAX(state IN ('executing','ambiguous')) THEN 'ambiguous'
                   WHEN MAX(state='pending') THEN 'pending'
                   ELSE 'unknown' END
                 FROM execution_outbox_effects WHERE work_item_id=?1",
                params![id, owner],
            )?;
        }
        conn.execute(
            "UPDATE subscriptions SET mode='context' WHERE work_item_id=?1 AND mode='owner'",
            [&id],
        )?;
        // 旧库不能为身份换代提供零投递释放证明。保留原实例、子执行和占用。
        conn.execute(
            "UPDATE execution_claims SET execution_state='unknown',revision=revision+1
             WHERE occupancy='held' AND execution_state!='unknown' AND current_assignment_id IN
                (SELECT assignment_id FROM assignments WHERE work_item_id=?1)",
            [&id],
        )?;
        count += conn.execute(
            "UPDATE work_items SET mode='observed',mandate_id=NULL,waiting_on='person',
                attention='review',revision=revision+1,updated_at=?2 WHERE work_item_id=?1",
            params![id, now],
        )?;
    }
    Ok(count)
}

impl WorkStore {
    pub(crate) fn device_review(
        &self,
        id: &str,
        device: &str,
    ) -> CoordinationResult<Option<DeviceReview>> {
        Ok(self
            .conn
            .query_row(
                "SELECT r.delivery,w.owner_device_id=?2
                 FROM device_work_reviews r JOIN work_items w USING(work_item_id)
                 WHERE r.work_item_id=?1 AND w.lifecycle='open'",
                [id, device],
                |row| {
                    Ok(DeviceReview {
                        delivery: store_work::parse_enum::<ReviewDelivery>(row, 0)?,
                        claimed: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn confirm_device_review(
        &mut self,
        device: &str,
        input: ConfirmDeviceReview,
    ) -> CoordinationResult<()> {
        if !crate::agents::SYSTEM_CODEX_PLATFORM
            || !input.confirm_device_review
            || input.expected_owner_device_id == device
        {
            return Err(CoordinationError::InvalidWorkEntity("adoption_denied"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let id = &input.work_item_id;
        // A → B → C：按 A 复核原执行是否为本机，按 B 和当前版本核验用户看到的记录。
        let origin: String = tx
            .query_row(
                "SELECT previous_owner FROM device_work_reviews WHERE work_item_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(CoordinationError::WorkRevisionConflict)?;
        if read_meta_u64(&tx, "task_scheduling_writer_epoch")? != input.expected_writer_epoch
            || !local_candidate(&tx, id, &origin)?
        {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        // 只改工作记录的归属。绝不迁移旧项目、Mandate、订阅、Claim 或 Effect 到新设备。
        let changed = tx.execute(
            "UPDATE work_items SET owner_device_id=?1,coordinator_epoch=?2,waiting_on='evidence',
                attention=NULL,revision=revision+1,updated_at=?3
             WHERE work_item_id=?4 AND owner_device_id=?5 AND revision=?6 AND lifecycle='open'
               AND mode='observed' AND mandate_id IS NULL AND waiting_on='person' AND attention='review'
               AND NOT EXISTS(SELECT 1 FROM execution_outbox_effects WHERE work_item_id=?4
                    AND state IN ('pending','executing'))",
            params![device, sqlite_i64(input.expected_writer_epoch,"writer_epoch")?,
                format_timestamp(Utc::now()), id, input.expected_owner_device_id,
                sqlite_i64(input.expected_revision,"work_revision")?],
        )?;
        if changed != 1 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }
}
