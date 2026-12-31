// 工作实体持久化(阶段三 Task 0/1;spec §3.1 / §4)。
//
// 所有写入口都在同一 BEGIN IMMEDIATE 事务内完成:校验 → 条件写入 → 推进
// work_revision → 提交。任务写只在 scheduling_authority=coordination 且
// tombstone=false 时允许;迁移导入走独立入口,不经过这里。

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};

use super::{
    bump_work_revision, ensure_work_write_allowed, format_timestamp, parse_row_json,
    parse_row_timestamp, to_json, CoordinationError, CoordinationResult, WorkStore,
};
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::work::{
    validate_acceptance, validate_artifact, validate_assignment, validate_evidence,
    validate_mandate, validate_subscription, validate_work_item, AcceptanceRecord,
    AcceptanceStatus, Artifact, Assignment, Evidence, Mandate, MandateStatus, Subscription,
    WorkItem,
};

const MANDATE_COLUMNS: &str = "mandate_id, source_trigger_id, plan_id, plan_revision, \
     approved_plan_hash, strength, project_scope_json, action_scope_json, resource_scope_json, \
     policy_version, matched_rules_json, status, revision, created_at";

const WORK_ITEM_COLUMNS: &str = "work_item_id, owner_device_id, coordinator_epoch, plan_id, \
     plan_revision, mode, project_id, parent_id, goal_summary, goal_hash, \
     acceptance_criteria_json, current_acceptance_id, mandate_id, inputs_json, \
     declared_write_scope_json, required_resources_json, legacy_evidence_json, lifecycle, \
     outcome, waiting_on, attention, revision, created_at, updated_at";

const ASSIGNMENT_COLUMNS: &str = "assignment_id, work_item_id, agent_instance_json, mode, \
     attempt, state, recovery_of, claim_id, active_children, latest_report_json, started_at, \
     ended_at, end_reason, revision";

const ACCEPTANCE_COLUMNS: &str = "acceptance_id, work_item_id, generation, plan_revision, \
     criteria_hash, artifacts_json, evidence_refs_json, status, created_at, withdrawn_at, \
     withdrawal_reason, revision";

const ARTIFACT_COLUMNS: &str = "artifact_id, kind, project_id, logical_name, revision, \
     content_hash, source_assignment, validity, validity_revision, validity_reason, created_at";

const EVIDENCE_COLUMNS: &str = "evidence_id, kind, source, agent_instance_json, observed_at, \
     acceptance_id, summary, content_hash, valid";

pub(super) fn parse_optional_timestamp(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<DateTime<Utc>>> {
    let value: Option<String> = row.get(index)?;
    match value {
        Some(value) => DateTime::parse_from_rfc3339(&value)
            .map(|timestamp| Some(timestamp.with_timezone(&Utc)))
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            }),
        None => Ok(None),
    }
}

fn parse_optional_json<T: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<T>> {
    let value: Option<String> = row.get(index)?;
    match value {
        Some(value) => serde_json::from_str(&value).map(Some).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        }),
        None => Ok(None),
    }
}

pub(super) fn enum_text<T: serde::Serialize>(value: &T) -> CoordinationResult<String> {
    match serde_json::to_value(value).map_err(|_| CoordinationError::StorageCorrupt("enum_json"))? {
        serde_json::Value::String(text) => Ok(text),
        _ => Err(CoordinationError::StorageCorrupt("enum_shape")),
    }
}

pub(super) fn parse_enum<T: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    let value: String = row.get(index)?;
    serde_json::from_value(serde_json::Value::String(value)).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

pub(super) fn parse_optional_enum<T: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<T>> {
    let value: Option<String> = row.get(index)?;
    match value {
        Some(value) => serde_json::from_value(serde_json::Value::String(value))
            .map(Some)
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            }),
        None => Ok(None),
    }
}

fn parse_u64(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    Ok(row.get::<_, i64>(index)?.try_into().unwrap_or(0))
}

fn parse_optional_u64(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    Ok(row
        .get::<_, Option<i64>>(index)?
        .and_then(|value| value.try_into().ok()))
}

fn read_mandate_row(row: &Row<'_>) -> rusqlite::Result<Mandate> {
    Ok(Mandate {
        mandate_id: row.get(0)?,
        source_trigger_id: row.get(1)?,
        plan_id: row.get(2)?,
        plan_revision: parse_optional_u64(row, 3)?,
        approved_plan_hash: row.get(4)?,
        strength: parse_enum(row, 5)?,
        project_scope: parse_row_json(row, 6)?,
        action_scope: parse_row_json(row, 7)?,
        resource_scope: parse_row_json(row, 8)?,
        policy_version: row.get(9)?,
        matched_rules: parse_row_json(row, 10)?,
        status: parse_enum(row, 11)?,
        revision: parse_u64(row, 12)?,
        created_at: parse_row_timestamp(row, 13)?,
    })
}

fn read_work_item_row(row: &Row<'_>) -> rusqlite::Result<WorkItem> {
    Ok(WorkItem {
        work_item_id: row.get(0)?,
        owner_device_id: row.get(1)?,
        coordinator_epoch: parse_u64(row, 2)?,
        plan_id: row.get(3)?,
        plan_revision: parse_optional_u64(row, 4)?,
        mode: parse_enum(row, 5)?,
        project_id: row.get(6)?,
        parent_id: row.get(7)?,
        goal_summary: row.get(8)?,
        goal_hash: row.get(9)?,
        acceptance_criteria: parse_row_json(row, 10)?,
        current_acceptance_id: row.get(11)?,
        mandate_id: row.get(12)?,
        inputs: parse_row_json(row, 13)?,
        declared_write_scope: parse_row_json(row, 14)?,
        required_resources: parse_row_json(row, 15)?,
        legacy_evidence: parse_optional_json(row, 16)?,
        lifecycle: parse_enum(row, 17)?,
        outcome: parse_optional_enum(row, 18)?,
        waiting_on: parse_enum(row, 19)?,
        attention: parse_optional_enum(row, 20)?,
        revision: parse_u64(row, 21)?,
        created_at: parse_row_timestamp(row, 22)?,
        updated_at: parse_row_timestamp(row, 23)?,
    })
}

fn read_assignment_row(row: &Row<'_>) -> rusqlite::Result<Assignment> {
    Ok(Assignment {
        assignment_id: row.get(0)?,
        work_item_id: row.get(1)?,
        agent_instance: parse_row_json(row, 2)?,
        mode: parse_enum(row, 3)?,
        attempt: row.get::<_, i64>(4)?.try_into().unwrap_or(0),
        state: parse_enum(row, 5)?,
        recovery_of: row.get(6)?,
        claim_id: row.get(7)?,
        active_children: row.get(8)?,
        latest_report: parse_optional_json(row, 9)?,
        started_at: parse_row_timestamp(row, 10)?,
        ended_at: parse_optional_timestamp(row, 11)?,
        end_reason: parse_optional_enum(row, 12)?,
        revision: parse_u64(row, 13)?,
    })
}

fn read_acceptance_row(row: &Row<'_>) -> rusqlite::Result<AcceptanceRecord> {
    Ok(AcceptanceRecord {
        acceptance_id: row.get(0)?,
        work_item_id: row.get(1)?,
        generation: parse_u64(row, 2)?,
        plan_revision: parse_optional_u64(row, 3)?,
        criteria_hash: row.get(4)?,
        artifacts: parse_row_json(row, 5)?,
        evidence_refs: parse_row_json(row, 6)?,
        status: parse_enum(row, 7)?,
        created_at: parse_row_timestamp(row, 8)?,
        withdrawn_at: parse_optional_timestamp(row, 9)?,
        withdrawal_reason: row.get(10)?,
        revision: parse_u64(row, 11)?,
    })
}

fn read_artifact_row(row: &Row<'_>) -> rusqlite::Result<Artifact> {
    Ok(Artifact {
        artifact_id: row.get(0)?,
        kind: parse_enum(row, 1)?,
        project_id: row.get(2)?,
        logical_name: row.get(3)?,
        revision: parse_u64(row, 4)?,
        content_hash: row.get(5)?,
        source_assignment: row.get(6)?,
        validity: parse_enum(row, 7)?,
        validity_revision: parse_u64(row, 8)?,
        validity_reason: row.get(9)?,
        created_at: parse_row_timestamp(row, 10)?,
    })
}

fn read_evidence_row(row: &Row<'_>) -> rusqlite::Result<Evidence> {
    Ok(Evidence {
        evidence_id: row.get(0)?,
        kind: parse_enum(row, 1)?,
        source: row.get(2)?,
        agent_instance: parse_optional_json(row, 3)?,
        observed_at: parse_row_timestamp(row, 4)?,
        acceptance_id: row.get(5)?,
        summary: row.get(6)?,
        content_hash: row.get(7)?,
        valid: row.get::<_, i64>(8)? != 0,
    })
}

pub(super) fn read_mandate_tx(
    conn: &Connection,
    mandate_id: &str,
) -> CoordinationResult<Option<Mandate>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {MANDATE_COLUMNS} FROM mandates WHERE mandate_id = ?1"
        ))?
        .query_row(params![mandate_id], read_mandate_row)
        .optional()?)
}

pub(super) fn read_work_item_tx(
    conn: &Connection,
    work_item_id: &str,
) -> CoordinationResult<Option<WorkItem>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {WORK_ITEM_COLUMNS} FROM work_items WHERE work_item_id = ?1"
        ))?
        .query_row(params![work_item_id], read_work_item_row)
        .optional()?)
}

pub(super) fn read_assignment_tx(
    conn: &Connection,
    assignment_id: &str,
) -> CoordinationResult<Option<Assignment>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {ASSIGNMENT_COLUMNS} FROM assignments WHERE assignment_id = ?1"
        ))?
        .query_row(params![assignment_id], read_assignment_row)
        .optional()?)
}

pub(super) fn read_acceptance_tx(
    conn: &Connection,
    acceptance_id: &str,
) -> CoordinationResult<Option<AcceptanceRecord>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {ACCEPTANCE_COLUMNS} FROM acceptance_records WHERE acceptance_id = ?1"
        ))?
        .query_row(params![acceptance_id], read_acceptance_row)
        .optional()?)
}

pub(super) fn read_artifact_tx(
    conn: &Connection,
    artifact_id: &str,
) -> CoordinationResult<Option<Artifact>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE artifact_id = ?1"
        ))?
        .query_row(params![artifact_id], read_artifact_row)
        .optional()?)
}

pub(super) fn read_evidence_tx(
    conn: &Connection,
    evidence_id: &str,
) -> CoordinationResult<Option<Evidence>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {EVIDENCE_COLUMNS} FROM evidence WHERE evidence_id = ?1"
        ))?
        .query_row(params![evidence_id], read_evidence_row)
        .optional()?)
}

impl WorkStore {
    pub fn insert_mandate(&mut self, mandate: &Mandate) -> CoordinationResult<u64> {
        if let Some(code) = validate_mandate(mandate) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        insert_mandate_tx(&tx, mandate)?;
        let revision = bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(revision)
    }

    pub fn mandate(&self, mandate_id: &str) -> CoordinationResult<Option<Mandate>> {
        Ok(self
            .conn
            .prepare(&format!(
                "SELECT {MANDATE_COLUMNS} FROM mandates WHERE mandate_id = ?1"
            ))?
            .query_row(params![mandate_id], read_mandate_row)
            .optional()?)
    }

    pub fn set_mandate_status(
        &mut self,
        mandate_id: &str,
        status: MandateStatus,
        expected_revision: u64,
    ) -> CoordinationResult<Mandate> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let changed = tx.execute(
            "UPDATE mandates SET status = ?1, revision = revision + 1 \
             WHERE mandate_id = ?2 AND revision = ?3",
            params![enum_text(&status)?, mandate_id, expected_revision as i64],
        )?;
        if changed == 0 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        bump_work_revision(&tx)?;
        let mandate = tx
            .prepare(&format!(
                "SELECT {MANDATE_COLUMNS} FROM mandates WHERE mandate_id = ?1"
            ))?
            .query_row(params![mandate_id], read_mandate_row)?;
        tx.commit()?;
        Ok(mandate)
    }

    pub fn insert_work_item(&mut self, item: &WorkItem) -> CoordinationResult<u64> {
        if let Some(code) = validate_work_item(item) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        insert_work_item_tx(&tx, item)?;
        let revision = bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(revision)
    }

    pub fn work_item(&self, work_item_id: &str) -> CoordinationResult<Option<WorkItem>> {
        Ok(self
            .conn
            .prepare(&format!(
                "SELECT {WORK_ITEM_COLUMNS} FROM work_items WHERE work_item_id = ?1"
            ))?
            .query_row(params![work_item_id], read_work_item_row)
            .optional()?)
    }

    pub fn list_work_items(&self, limit: usize) -> CoordinationResult<Vec<WorkItem>> {
        let limit = limit.min(512) as i64;
        let mut statement = self.conn.prepare(&format!(
            "SELECT {WORK_ITEM_COLUMNS} FROM work_items w
             ORDER BY (w.lifecycle='open' AND w.waiting_on='person' AND w.attention='review'
                 AND EXISTS (SELECT 1 FROM device_work_reviews r WHERE r.work_item_id=w.work_item_id)
             ) DESC, updated_at DESC, work_item_id LIMIT ?1"
        ))?;
        let rows = statement.query_map(params![limit], read_work_item_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn update_work_item(
        &mut self,
        item: &WorkItem,
        expected_revision: u64,
    ) -> CoordinationResult<WorkItem> {
        if let Some(code) = validate_work_item(item) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let changed = tx.execute(
            "UPDATE work_items SET project_id = ?1, parent_id = ?2, goal_summary = ?3, \
             goal_hash = ?4, acceptance_criteria_json = ?5, current_acceptance_id = ?6, \
             mandate_id = ?7, inputs_json = ?8, declared_write_scope_json = ?9, \
             required_resources_json = ?10, legacy_evidence_json = ?11, lifecycle = ?12, \
             outcome = ?13, waiting_on = ?14, attention = ?15, revision = ?16, updated_at = ?17 \
             WHERE work_item_id = ?18 AND revision = ?19",
            params![
                item.project_id,
                item.parent_id,
                item.goal_summary,
                item.goal_hash,
                to_json(&item.acceptance_criteria)?,
                item.current_acceptance_id,
                item.mandate_id,
                to_json(&item.inputs)?,
                to_json(&item.declared_write_scope)?,
                to_json(&item.required_resources)?,
                item.legacy_evidence.as_ref().map(to_json).transpose()?,
                enum_text(&item.lifecycle)?,
                item.outcome
                    .map(|outcome| enum_text(&outcome))
                    .transpose()?,
                enum_text(&item.waiting_on)?,
                item.attention
                    .map(|attention| enum_text(&attention))
                    .transpose()?,
                (expected_revision + 1) as i64,
                format_timestamp(item.updated_at),
                item.work_item_id,
                expected_revision as i64,
            ],
        )?;
        if changed == 0 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        bump_work_revision(&tx)?;
        let stored = tx
            .prepare(&format!(
                "SELECT {WORK_ITEM_COLUMNS} FROM work_items WHERE work_item_id = ?1"
            ))?
            .query_row(params![item.work_item_id], read_work_item_row)?;
        tx.commit()?;
        Ok(stored)
    }

    pub fn insert_assignment(&mut self, assignment: &Assignment) -> CoordinationResult<u64> {
        if let Some(code) = validate_assignment(assignment) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        insert_assignment_tx(&tx, assignment)?;
        let revision = bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(revision)
    }

    pub fn assignment(&self, assignment_id: &str) -> CoordinationResult<Option<Assignment>> {
        Ok(self
            .conn
            .prepare(&format!(
                "SELECT {ASSIGNMENT_COLUMNS} FROM assignments WHERE assignment_id = ?1"
            ))?
            .query_row(params![assignment_id], read_assignment_row)
            .optional()?)
    }

    pub fn list_assignments(&self, work_item_id: &str) -> CoordinationResult<Vec<Assignment>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {ASSIGNMENT_COLUMNS} FROM assignments WHERE work_item_id = ?1 \
             ORDER BY attempt ASC"
        ))?;
        let rows = statement.query_map(params![work_item_id], read_assignment_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn update_assignment(
        &mut self,
        assignment: &Assignment,
        expected_revision: u64,
    ) -> CoordinationResult<Assignment> {
        if let Some(code) = validate_assignment(assignment) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let changed = tx.execute(
            "UPDATE assignments SET state = ?1, recovery_of = ?2, claim_id = ?3, \
             active_children = ?4, latest_report_json = ?5, ended_at = ?6, end_reason = ?7, \
             revision = ?8 WHERE assignment_id = ?9 AND revision = ?10",
            params![
                enum_text(&assignment.state)?,
                assignment.recovery_of,
                assignment.claim_id,
                assignment.active_children as i64,
                assignment.latest_report.as_ref().map(to_json).transpose()?,
                assignment.ended_at.map(format_timestamp),
                assignment
                    .end_reason
                    .map(|reason| enum_text(&reason))
                    .transpose()?,
                (expected_revision + 1) as i64,
                assignment.assignment_id,
                expected_revision as i64,
            ],
        )?;
        if changed == 0 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        bump_work_revision(&tx)?;
        let stored = tx
            .prepare(&format!(
                "SELECT {ASSIGNMENT_COLUMNS} FROM assignments WHERE assignment_id = ?1"
            ))?
            .query_row(params![assignment.assignment_id], read_assignment_row)?;
        tx.commit()?;
        Ok(stored)
    }

    pub fn insert_subscription(&mut self, subscription: &Subscription) -> CoordinationResult<bool> {
        if let Some(code) = validate_subscription(subscription) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let item = read_work_item_tx(&tx, &subscription.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if item.lifecycle != crate::coordination::work::WorkLifecycle::Open {
            return Err(CoordinationError::InvalidWorkEntity("work_item_ended"));
        }
        if subscription.mode == crate::coordination::work::SubscriptionMode::Owner {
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

    pub fn list_subscriptions(&self, work_item_id: &str) -> CoordinationResult<Vec<Subscription>> {
        let mut statement = self.conn.prepare(
            "SELECT work_item_id, thread_id, mode, created_at FROM subscriptions \
             WHERE work_item_id = ?1 ORDER BY thread_id",
        )?;
        let rows = statement.query_map(params![work_item_id], |row| {
            Ok(Subscription {
                work_item_id: row.get(0)?,
                thread_id: row.get(1)?,
                mode: parse_enum(row, 2)?,
                created_at: parse_row_timestamp(row, 3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// generation 由存储分配:同一 WorkItem 内单调递增,调用方不能指定。
    pub fn insert_acceptance(
        &mut self,
        record: &AcceptanceRecord,
    ) -> CoordinationResult<AcceptanceRecord> {
        let mut candidate = record.clone();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let last: Option<i64> = tx
            .prepare("SELECT MAX(generation) FROM acceptance_records WHERE work_item_id = ?1")?
            .query_row(params![record.work_item_id], |row| row.get(0))?;
        candidate.generation = last
            .unwrap_or(0)
            .checked_add(1)
            .and_then(|value| u64::try_from(value).ok())
            .ok_or(CoordinationError::InvalidWorkEntity(
                "acceptance_generation",
            ))?;
        candidate.revision = 1;
        if let Some(code) = validate_acceptance(&candidate) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        // 时间戳精度由 insert_acceptance_tx 单源收敛:入库与返回是同一份
        // canonical 记录,保证与 SQLite 读回逐字相等(Windows 时钟)。
        let stored = insert_acceptance_tx(&tx, &candidate)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(stored)
    }

    pub fn acceptance(&self, acceptance_id: &str) -> CoordinationResult<Option<AcceptanceRecord>> {
        Ok(self
            .conn
            .prepare(&format!(
                "SELECT {ACCEPTANCE_COLUMNS} FROM acceptance_records WHERE acceptance_id = ?1"
            ))?
            .query_row(params![acceptance_id], read_acceptance_row)
            .optional()?)
    }

    pub fn list_acceptances(
        &self,
        work_item_id: &str,
    ) -> CoordinationResult<Vec<AcceptanceRecord>> {
        let mut statement = self.conn.prepare(&format!(
            "SELECT {ACCEPTANCE_COLUMNS} FROM acceptance_records WHERE work_item_id = ?1 \
             ORDER BY generation ASC"
        ))?;
        let rows = statement.query_map(params![work_item_id], read_acceptance_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn withdraw_acceptance(
        &mut self,
        acceptance_id: &str,
        reason: &str,
        expected_revision: u64,
    ) -> CoordinationResult<AcceptanceRecord> {
        if crate::coordination::model::clean_metadata(reason, 512).as_deref() != Some(reason) {
            return Err(CoordinationError::InvalidWorkEntity("acceptance_reason"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let changed = tx.execute(
            "UPDATE acceptance_records SET status = ?1, withdrawn_at = ?2, \
             withdrawal_reason = ?3, revision = revision + 1 \
             WHERE acceptance_id = ?4 AND revision = ?5 AND status = 'valid'",
            params![
                enum_text(&AcceptanceStatus::Withdrawn)?,
                format_timestamp(Utc::now()),
                reason,
                acceptance_id,
                expected_revision as i64,
            ],
        )?;
        if changed == 0 {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        bump_work_revision(&tx)?;
        let stored = tx
            .prepare(&format!(
                "SELECT {ACCEPTANCE_COLUMNS} FROM acceptance_records WHERE acceptance_id = ?1"
            ))?
            .query_row(params![acceptance_id], read_acceptance_row)?;
        tx.commit()?;
        Ok(stored)
    }

    pub fn insert_artifact(&mut self, artifact: &Artifact) -> CoordinationResult<()> {
        if let Some(code) = validate_artifact(artifact) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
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
                format_timestamp(artifact.created_at),
            ],
        )?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn artifact(&self, artifact_id: &str) -> CoordinationResult<Option<Artifact>> {
        Ok(self
            .conn
            .prepare(&format!(
                "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE artifact_id = ?1"
            ))?
            .query_row(params![artifact_id], read_artifact_row)
            .optional()?)
    }

    pub fn insert_evidence(&mut self, evidence: &Evidence) -> CoordinationResult<()> {
        if let Some(code) = validate_evidence(evidence) {
            return Err(CoordinationError::InvalidWorkEntity(code));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        insert_evidence_tx(&tx, evidence)?;
        bump_work_revision(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn evidence(&self, evidence_id: &str) -> CoordinationResult<Option<Evidence>> {
        Ok(self
            .conn
            .prepare(&format!(
                "SELECT {EVIDENCE_COLUMNS} FROM evidence WHERE evidence_id = ?1"
            ))?
            .query_row(params![evidence_id], read_evidence_row)
            .optional()?)
    }
}

pub(super) fn insert_mandate_tx(
    tx: &rusqlite::Transaction<'_>,
    mandate: &Mandate,
) -> CoordinationResult<()> {
    tx.execute(
        "INSERT INTO mandates(mandate_id, source_trigger_id, plan_id, plan_revision, \
         approved_plan_hash, strength, project_scope_json, action_scope_json, \
         resource_scope_json, policy_version, matched_rules_json, status, revision, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            mandate.mandate_id,
            mandate.source_trigger_id,
            mandate.plan_id,
            mandate.plan_revision.map(|value| value as i64),
            mandate.approved_plan_hash,
            enum_text(&mandate.strength)?,
            to_json(&mandate.project_scope)?,
            to_json(&mandate.action_scope)?,
            to_json(&mandate.resource_scope)?,
            mandate.policy_version,
            to_json(&mandate.matched_rules)?,
            enum_text(&mandate.status)?,
            mandate.revision as i64,
            format_timestamp(mandate.created_at),
        ],
    )?;
    Ok(())
}

pub(super) fn insert_work_item_tx(
    tx: &rusqlite::Transaction<'_>,
    item: &WorkItem,
) -> CoordinationResult<()> {
    tx.execute(
        "INSERT INTO work_items(work_item_id, owner_device_id, coordinator_epoch, plan_id, \
         plan_revision, mode, project_id, parent_id, goal_summary, goal_hash, \
         acceptance_criteria_json, current_acceptance_id, mandate_id, inputs_json, \
         declared_write_scope_json, required_resources_json, legacy_evidence_json, lifecycle, \
         outcome, waiting_on, attention, revision, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
         ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
        params![
            item.work_item_id,
            item.owner_device_id,
            item.coordinator_epoch as i64,
            item.plan_id,
            item.plan_revision.map(|value| value as i64),
            enum_text(&item.mode)?,
            item.project_id,
            item.parent_id,
            item.goal_summary,
            item.goal_hash,
            to_json(&item.acceptance_criteria)?,
            item.current_acceptance_id,
            item.mandate_id,
            to_json(&item.inputs)?,
            to_json(&item.declared_write_scope)?,
            to_json(&item.required_resources)?,
            item.legacy_evidence.as_ref().map(to_json).transpose()?,
            enum_text(&item.lifecycle)?,
            item.outcome
                .map(|outcome| enum_text(&outcome))
                .transpose()?,
            enum_text(&item.waiting_on)?,
            item.attention
                .map(|attention| enum_text(&attention))
                .transpose()?,
            item.revision as i64,
            format_timestamp(item.created_at),
            format_timestamp(item.updated_at),
        ],
    )?;
    Ok(())
}

pub(super) fn insert_assignment_tx(
    tx: &rusqlite::Transaction<'_>,
    assignment: &Assignment,
) -> CoordinationResult<()> {
    tx.execute(
        "INSERT INTO assignments(assignment_id, work_item_id, agent_instance_json, mode, attempt, \
         state, recovery_of, claim_id, active_children, latest_report_json, started_at, ended_at, \
         end_reason, revision) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            assignment.assignment_id,
            assignment.work_item_id,
            to_json(&assignment.agent_instance)?,
            enum_text(&assignment.mode)?,
            assignment.attempt as i64,
            enum_text(&assignment.state)?,
            assignment.recovery_of,
            assignment.claim_id,
            assignment.active_children as i64,
            assignment
                .latest_report
                .as_ref()
                .map(to_json)
                .transpose()?,
            format_timestamp(assignment.started_at),
            assignment.ended_at.map(format_timestamp),
            assignment
                .end_reason
                .map(|reason| enum_text(&reason))
                .transpose()?,
            assignment.revision as i64,
        ],
    )?;
    Ok(())
}

/// 事务入口是 AcceptanceRecord 时间戳精度的**唯一**收敛点:SQLite 只存
/// 微秒(format_timestamp),入库与返回共用同一份 canonical 记录,调用方
/// 持有/返回的记录才能与读回逐字相等(Windows 时钟可带亚微秒部分)。
pub(super) fn insert_acceptance_tx(
    tx: &rusqlite::Transaction<'_>,
    record: &AcceptanceRecord,
) -> CoordinationResult<AcceptanceRecord> {
    let mut canonical = record.clone();
    canonical.created_at = super::canonical_store_timestamp(canonical.created_at);
    canonical.withdrawn_at = canonical.withdrawn_at.map(super::canonical_store_timestamp);
    tx.execute(
        "INSERT INTO acceptance_records(acceptance_id, work_item_id, generation, plan_revision, \
         criteria_hash, artifacts_json, evidence_refs_json, status, created_at, withdrawn_at, \
         withdrawal_reason, revision) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            canonical.acceptance_id,
            canonical.work_item_id,
            canonical.generation as i64,
            canonical.plan_revision.map(|value| value as i64),
            canonical.criteria_hash,
            to_json(&canonical.artifacts)?,
            to_json(&canonical.evidence_refs)?,
            enum_text(&canonical.status)?,
            format_timestamp(canonical.created_at),
            canonical.withdrawn_at.map(format_timestamp),
            canonical.withdrawal_reason,
            canonical.revision as i64,
        ],
    )?;
    Ok(canonical)
}

pub(super) fn insert_evidence_tx(
    tx: &rusqlite::Transaction<'_>,
    evidence: &Evidence,
) -> CoordinationResult<()> {
    tx.execute(
        "INSERT INTO evidence(evidence_id, kind, source, agent_instance_json, observed_at, \
         acceptance_id, summary, content_hash, valid) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            evidence.evidence_id,
            enum_text(&evidence.kind)?,
            evidence.source,
            evidence.agent_instance.as_ref().map(to_json).transpose()?,
            format_timestamp(evidence.observed_at),
            evidence.acceptance_id,
            evidence.summary,
            evidence.content_hash,
            if evidence.valid { 1 } else { 0 },
        ],
    )?;
    Ok(())
}

pub(super) fn instance_key(instance: &AgentInstanceKey) -> (&str, &str, &str, &str) {
    (
        &instance.device_id,
        &instance.pane_id,
        &instance.agent_id,
        &instance.generation,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::capabilities::stable_hash;
    use crate::coordination::work::{
        AcceptanceCriterion, ActionScope, ArtifactKind, ArtifactValidity, AssignmentMode,
        AssignmentState, EvidenceKind, MandateStrength, ReportKind, ReportSource, SubscriptionMode,
        WaitingOn, WorkItemMode, WorkLifecycle,
    };
    use tempfile::tempdir;

    fn store() -> (tempfile::TempDir, WorkStore) {
        let directory = tempdir().expect("tempdir");
        let store = WorkStore::open(directory.path().join("work.sqlite3")).expect("store");
        store
            .conn
            .execute(
                "UPDATE meta SET value = 'coordination' WHERE key = 'scheduling_authority'",
                [],
            )
            .expect("authority");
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
            action_scope: vec![ActionScope::Edit],
            resource_scope: vec!["repo/a".into()],
            policy_version: "policy-1".into(),
            matched_rules: vec![],
            status: MandateStatus::Active,
            revision: 1,
            created_at: Utc::now(),
        }
    }

    fn work_item(id: &str, mandate_id: &str) -> WorkItem {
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
            required_resources: vec![],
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

    #[test]
    fn schema_v3_upgrades_to_work_schema_without_authority_change() {
        use crate::coordination::model::SchedulingAuthority;
        use rusqlite::Connection;
        let directory = tempdir().expect("tempdir");
        let path = directory.path().join("work.sqlite3");
        WorkStore::open(&path).expect("open");
        {
            let conn = Connection::open(&path).expect("downgrade fixture");
            conn.execute_batch(
                "DROP TABLE proactivity_policy;
                 DROP TABLE proactive_rules;
                 DROP TABLE proactive_observations;
                 DROP TABLE proactive_acceptances;
                 DROP TABLE proactive_receipts;
                 DROP TABLE stall_samples;
                 DROP TABLE watchdog_receipts;
                 DROP TABLE external_source_bindings;
                 DROP TABLE plan_proposal_receipts;
                 DROP TABLE plan_approval_receipts;
                 DROP TABLE router_receipts;
                 DROP TABLE work_targets;
                 DROP TABLE dependency_bindings;
                 DROP TABLE dependency_specs;
                 DROP TABLE coordination_plans;
                 DROP TABLE migration_records;
                 DROP TABLE migration_batches;
                 DROP TABLE scheduler_blocks;
                 DROP TABLE work_report_receipts;
                 DROP TABLE work_progress_receipts;
                 DROP TABLE work_semantic_progress;
                 DROP TABLE runtime_config_intents;
                 DROP TABLE execution_outbox_effects;
                 DROP TABLE execution_effect_receipts;
                 DROP TABLE execution_requests;
                 DROP TABLE subscriptions;
                 DROP TABLE evidence;
                 DROP TABLE work_artifact_refs;
                 DROP TABLE artifacts;
                 DROP TABLE acceptance_records;
                 DROP TABLE execution_claims;
                 DROP TABLE execution_reservations;
                 DROP TABLE assignments;
                 DROP TABLE work_items;
                 DROP TABLE mandates;
                 PRAGMA user_version = 3;",
            )
            .expect("schema v3 fixture");
        }
        let store = WorkStore::open(&path).expect("migrate v3");
        assert_eq!(store.work_revision().expect("revision"), 0);
        let authority = store.scheduling_authority().expect("authority");
        assert_eq!(authority.authority, SchedulingAuthority::Legacy);
        assert!(!authority.tombstone);
        assert!(store.list_work_items(10).expect("items").is_empty());
        assert_eq!(
            store
                .conn
                .query_row::<u32, _, _>("PRAGMA user_version", [], |row| row.get(0))
                .expect("version"),
            crate::coordination::work_store::SCHEMA_VERSION
        );
    }

    #[test]
    fn work_writes_are_denied_until_coordination_authority() {
        let directory = tempdir().expect("tempdir");
        let mut store = WorkStore::open(directory.path().join("work.sqlite3")).expect("store");
        let error = store
            .insert_mandate(&mandate("mnd_1"))
            .expect_err("legacy denies mandate writes");
        assert_eq!(error.code(), "work_write_denied");
        store
            .conn
            .execute(
                "UPDATE meta SET value = 'coordination' WHERE key = 'scheduling_authority'",
                [],
            )
            .expect("authority");
        store.insert_mandate(&mandate("mnd_1")).expect("mandate");
        store
            .insert_work_item(&work_item("wi_1", "mnd_1"))
            .expect("work item");
        assert_eq!(store.work_revision().expect("revision"), 2);
    }

    #[test]
    fn work_item_update_requires_the_expected_revision() {
        let (_directory, mut store) = store();
        store.insert_mandate(&mandate("mnd_1")).expect("mandate");
        store
            .insert_work_item(&work_item("wi_1", "mnd_1"))
            .expect("work item");
        let mut item = store.work_item("wi_1").expect("read").expect("exists");
        item.waiting_on = WaitingOn::Person;
        let error = store
            .update_work_item(&item, 9)
            .expect_err("stale revision");
        assert_eq!(error.code(), "work_revision_conflict");
        let updated = store.update_work_item(&item, 1).expect("update");
        assert_eq!(updated.revision, 2);
        assert_eq!(updated.waiting_on, WaitingOn::Person);
    }

    #[test]
    fn insert_acceptance_canonicalizes_created_at_to_store_micro_precision() {
        // review #168(2026-11-13):Windows 时钟可带微秒以下部分;SQLite 时间戳
        // 只存微秒(format_timestamp),insert 若原样返回纳秒精度的 created_at,
        // 读回即与返回值严格不等 —— owner resume 路由断言在 Windows CI 必炸。
        // 复用 Effect.created_at 的 canonical_store_timestamp 口径:入库时对齐
        // 微秒,保证 AcceptanceRecord 往返逐字相等。
        let (_directory, mut store) = store();
        store.insert_mandate(&mandate("mnd_1")).expect("mandate");
        store
            .insert_work_item(&work_item("wi_1", "mnd_1"))
            .expect("work item");
        // 确定性亚微秒输入:.543098300Z(纳秒=300 不可经 SQLite 微秒往返)。
        let nanos = DateTime::from_timestamp(1_700_000_000, 543_098_300).expect("timestamp");
        let record = AcceptanceRecord {
            acceptance_id: "acc_1".into(),
            work_item_id: "wi_1".into(),
            generation: 1,
            plan_revision: None,
            criteria_hash: "a".repeat(64),
            artifacts: vec![],
            evidence_refs: vec![],
            status: AcceptanceStatus::Valid,
            created_at: nanos,
            withdrawn_at: None,
            withdrawal_reason: None,
            revision: 1,
        };
        let inserted = store.insert_acceptance(&record).expect("insert");
        let read_back = store.acceptance("acc_1").expect("read").expect("exists");
        assert_eq!(inserted, read_back, "返回值必须可经 SQLite 精确往返");
        assert_eq!(
            inserted.created_at.timestamp_subsec_nanos() % 1_000,
            0,
            "纳秒输入不得留下不可 roundtrip 的亚微秒部分"
        );
        assert_eq!(
            inserted.created_at,
            DateTime::from_timestamp(1_700_000_000, 543_098_000).expect("micros")
        );
    }

    #[test]
    fn acceptance_generation_is_allocated_by_the_store() {
        let (_directory, mut store) = store();
        store.insert_mandate(&mandate("mnd_1")).expect("mandate");
        store
            .insert_work_item(&work_item("wi_1", "mnd_1"))
            .expect("work item");
        let mut record = AcceptanceRecord {
            acceptance_id: "acc_1".into(),
            work_item_id: "wi_1".into(),
            generation: 0,
            plan_revision: None,
            criteria_hash: "a".repeat(64),
            artifacts: vec![],
            evidence_refs: vec![],
            status: AcceptanceStatus::Valid,
            created_at: Utc::now(),
            withdrawn_at: None,
            withdrawal_reason: None,
            revision: 0,
        };
        let first = store.insert_acceptance(&record).expect("first");
        assert_eq!(first.generation, 1);
        record.acceptance_id = "acc_2".into();
        record.generation = 7;
        let second = store.insert_acceptance(&record).expect("second");
        assert_eq!(second.generation, 2);
        let withdrawn = store
            .withdraw_acceptance("acc_1", "evidence invalidated", 1)
            .expect("withdraw");
        assert_eq!(withdrawn.status, AcceptanceStatus::Withdrawn);
        assert_eq!(withdrawn.revision, 2);
    }

    #[test]
    fn a_thread_has_at_most_one_owner_subscription() {
        let (_directory, mut store) = store();
        store.insert_mandate(&mandate("mnd_1")).expect("mandate");
        store
            .insert_work_item(&work_item("wi_1", "mnd_1"))
            .expect("first item");
        store
            .insert_work_item(&work_item("wi_2", "mnd_1"))
            .expect("second item");
        let subscription = |work_item_id: &str, mode| Subscription {
            work_item_id: work_item_id.into(),
            thread_id: "thread-1".into(),
            mode,
            created_at: Utc::now(),
        };
        assert!(store
            .insert_subscription(&subscription("wi_1", SubscriptionMode::Owner))
            .expect("owner"));
        let error = store
            .insert_subscription(&subscription("wi_2", SubscriptionMode::Owner))
            .expect_err("second owner");
        assert_eq!(error.code(), "invalid_work_entity");
        assert!(store
            .insert_subscription(&subscription("wi_2", SubscriptionMode::Context))
            .expect("context"));
    }

    #[test]
    fn assignments_round_trip_and_artifact_validation_rejects_bad_hashes() {
        let (_directory, mut store) = store();
        store.insert_mandate(&mandate("mnd_1")).expect("mandate");
        store
            .insert_work_item(&work_item("wi_1", "mnd_1"))
            .expect("work item");
        let assignment = Assignment {
            assignment_id: "as_1".into(),
            work_item_id: "wi_1".into(),
            agent_instance: AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "pane-1".into(),
                agent_id: "claude-code".into(),
                generation: "1:1".into(),
                native_session_id: None,
            },
            mode: AssignmentMode::Dispatched,
            attempt: 1,
            state: AssignmentState::Pending,
            recovery_of: None,
            claim_id: None,
            active_children: 0,
            latest_report: Some(crate::coordination::work::AssignmentReport {
                kind: ReportKind::Progress,
                source: ReportSource::Inferred,
                summary: "started".into(),
                observed_at: Utc::now(),
            }),
            started_at: Utc::now(),
            ended_at: None,
            end_reason: None,
            revision: 1,
        };
        store.insert_assignment(&assignment).expect("assignment");
        let stored = store
            .assignment("as_1")
            .expect("read")
            .expect("assignment exists");
        assert_eq!(stored.state, AssignmentState::Pending);
        assert_eq!(store.list_assignments("wi_1").expect("list").len(), 1);

        let artifact = Artifact {
            artifact_id: "art_1".into(),
            kind: ArtifactKind::Commit,
            project_id: "prj_1".into(),
            logical_name: Some("commit".into()),
            revision: 1,
            content_hash: Some("not-a-hash".into()),
            source_assignment: Some("as_1".into()),
            validity: ArtifactValidity::Valid,
            validity_revision: 1,
            validity_reason: None,
            created_at: Utc::now(),
        };
        let error = store.insert_artifact(&artifact).expect_err("bad hash");
        assert_eq!(error.code(), "invalid_work_entity");
    }

    #[test]
    fn evidence_and_mandate_status_are_persisted() {
        let (_directory, mut store) = store();
        store.insert_mandate(&mandate("mnd_1")).expect("mandate");
        let evidence = Evidence {
            evidence_id: "ev_1".into(),
            kind: EvidenceKind::TestReport,
            source: "assignment:as_1".into(),
            agent_instance: None,
            observed_at: Utc::now(),
            acceptance_id: None,
            summary: "cargo test passed".into(),
            content_hash: Some("b".repeat(64)),
            valid: true,
        };
        store.insert_evidence(&evidence).expect("evidence");
        assert!(store.evidence("ev_1").expect("read").is_some());
        let withdrawn = store
            .set_mandate_status("mnd_1", MandateStatus::Withdrawn, 1)
            .expect("withdraw");
        assert_eq!(withdrawn.status, MandateStatus::Withdrawn);
        assert_eq!(withdrawn.revision, 2);
    }
}
