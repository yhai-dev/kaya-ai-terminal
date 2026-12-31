// 跨项目计划、精确批准和依赖快照只在同一 WorkStore actor 内变更。
use super::store_work::{
    insert_mandate_tx, insert_work_item_tx, read_acceptance_tx, read_artifact_tx, read_work_item_tx,
};
use super::{
    ensure_work_write_allowed, new_id, read_meta_u64, sqlite_i64, to_json, CoordinationError,
    CoordinationResult, WorkStore, WorkStoreHandle,
};
use crate::coordination::model::ProjectEnrollment;
use crate::coordination::plan::{validate_plan, CoordinationPlan, PlanDraft, PlanStatus};
use crate::coordination::source::{Actor, ActorKind, ConsumeEventCommand, Trust};
use crate::coordination::work::{
    validate_subscription, Mandate, MandateStatus, MandateStrength, Subscription, SubscriptionMode,
    WaitingOn, WorkItem, WorkItemMode, WorkLifecycle,
};
use crate::coordination::work_graph::{
    dependency_fingerprint, resolve_first_valid, validate_binding, BindingState, DependencyBinding,
    DependencySpec,
};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

pub(super) const PLAN_SCHEMA_SQL: &str = "
CREATE TABLE coordination_plans(plan_id TEXT NOT NULL, revision INTEGER NOT NULL, plan_hash TEXT NOT NULL, status TEXT NOT NULL, plan_json TEXT NOT NULL, PRIMARY KEY(plan_id, revision));
CREATE TABLE dependency_specs(dependency_id TEXT NOT NULL, plan_id TEXT NOT NULL, plan_revision INTEGER NOT NULL, upstream_work_item_id TEXT NOT NULL, downstream_work_item_id TEXT NOT NULL, spec_json TEXT NOT NULL, PRIMARY KEY(dependency_id, plan_revision));
CREATE TABLE dependency_bindings(dependency_id TEXT NOT NULL, spec_plan_revision INTEGER NOT NULL, state TEXT NOT NULL, binding_json TEXT NOT NULL, PRIMARY KEY(dependency_id, spec_plan_revision));
CREATE TABLE work_targets(work_item_id TEXT PRIMARY KEY REFERENCES work_items(work_item_id), plan_id TEXT NOT NULL, plan_revision INTEGER NOT NULL, target_json TEXT NOT NULL);
CREATE TABLE router_receipts(trigger_id TEXT PRIMARY KEY, decision_json TEXT NOT NULL);
CREATE TABLE plan_proposal_receipts(source_id TEXT NOT NULL,event_id TEXT NOT NULL,request_hash TEXT NOT NULL,plan_id TEXT NOT NULL,revision INTEGER NOT NULL,PRIMARY KEY(source_id,event_id));
CREATE TABLE plan_approval_receipts(plan_id TEXT NOT NULL, revision INTEGER NOT NULL, command_hash TEXT NOT NULL, receipt_json TEXT NOT NULL, PRIMARY KEY(plan_id,revision));";

#[derive(Debug, Clone)]
pub struct ApprovePlanCommand {
    pub owner_device_id: String,
    pub plan_id: String,
    pub revision: u64,
    pub plan_hash: String,
    pub expected_work_graph_revision: u64,
    pub expected_writer_epoch: u64,
    pub policy_version: String,
    pub source_event: ConsumeEventCommand,
    pub approved_by: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanApprovalReceipt {
    pub plan: CoordinationPlan,
    pub work_item_ids: Vec<String>,
    pub work_revision: u64,
    pub duplicate: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkDependencyView {
    pub specs: Vec<DependencySpec>,
    pub bindings: Vec<DependencyBinding>,
    pub fingerprint: Option<String>,
    pub blocked_reason: Option<String>,
}
fn invalid() -> CoordinationError {
    CoordinationError::InvalidWorkEntity("plan_stale")
}
fn epoch(conn: &Connection, expected: u64) -> CoordinationResult<()> {
    if read_meta_u64(conn, "task_scheduling_writer_epoch")? != expected {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    Ok(())
}
pub(super) fn read_plan(
    conn: &Connection,
    id: &str,
    rev: u64,
) -> CoordinationResult<Option<CoordinationPlan>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT plan_json FROM coordination_plans WHERE plan_id=?1 AND revision=?2",
            params![id, sqlite_i64(rev, "plan_revision")?],
            |r| r.get(0),
        )
        .optional()?;
    raw.map(|s| {
        serde_json::from_str(&s).map_err(|_| CoordinationError::StorageCorrupt("plan_json"))
    })
    .transpose()
}
fn write_plan(conn: &Connection, plan: &CoordinationPlan) -> CoordinationResult<()> {
    conn.execute("INSERT INTO coordination_plans VALUES (?1,?2,?3,?4,?5) ON CONFLICT(plan_id,revision) DO UPDATE SET status=excluded.status,plan_json=excluded.plan_json",params![plan.plan_id,sqlite_i64(plan.revision,"plan_revision")?,plan.plan_hash,super::store_work::enum_text(&plan.status)?,to_json(plan)?])?;
    Ok(())
}

fn original_plan_threads(conn: &Connection, trigger_id: &str) -> CoordinationResult<Vec<String>> {
    let original: Option<(String, String, String)> = conn
        .query_row(
            "SELECT actor_json,trust,thread_ids_json FROM triggers WHERE trigger_id=?1",
            params![trigger_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    // 手工计划可以没有 Chat 来源；审批 caller 不得补造原始对话身份。
    let Some((actor, trust, threads)) = original else {
        return Ok(vec![]);
    };
    let actor: Actor = serde_json::from_str(&actor)
        .map_err(|_| CoordinationError::StorageCorrupt("plan_source"))?;
    let trust: Trust = serde_json::from_str(&trust)
        .map_err(|_| CoordinationError::StorageCorrupt("plan_source"))?;
    if actor.kind != ActorKind::User || trust != Trust::AuthenticatedUser {
        return Ok(vec![]);
    }
    let mut threads: Vec<String> = serde_json::from_str(&threads)
        .map_err(|_| CoordinationError::StorageCorrupt("plan_source"))?;
    threads.sort();
    threads.dedup();
    Ok(threads)
}

impl WorkStore {
    pub fn plan_get(
        &self,
        id: &str,
        revision: u64,
    ) -> CoordinationResult<Option<CoordinationPlan>> {
        read_plan(&self.conn, id, revision)
    }
    pub fn plan_list(&self, limit: usize) -> CoordinationResult<Vec<CoordinationPlan>> {
        let mut q = self
            .conn
            .prepare("SELECT plan_json FROM coordination_plans ORDER BY rowid DESC LIMIT ?1")?;
        let rows = q
            .query_map(params![limit.min(200) as i64], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|s| {
                serde_json::from_str(&s).map_err(|_| CoordinationError::StorageCorrupt("plan_json"))
            })
            .collect()
    }
    pub fn save_plan_draft(
        &mut self,
        draft: PlanDraft,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<CoordinationPlan> {
        let id = draft.plan_id.clone().unwrap_or_else(|| new_id("plan"));
        let previous = draft.expected_revision;
        let revision = previous.unwrap_or(0).checked_add(1).ok_or_else(invalid)?;
        let plan = draft.into_plan(id, revision, Utc::now())?;
        self.insert_plan_draft(&plan, expected_writer_epoch)?;
        Ok(plan)
    }
    pub fn insert_plan_draft(
        &mut self,
        plan: &CoordinationPlan,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        insert_draft_tx(&tx, plan, expected_writer_epoch)?;
        tx.commit()?;
        Ok(())
    }
    pub fn save_plan_proposal(
        &mut self,
        mut draft: PlanDraft,
        expected_writer_epoch: u64,
        event: ConsumeEventCommand,
    ) -> CoordinationResult<CoordinationPlan> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        epoch(&tx, expected_writer_epoch)?;
        let request_hash = crate::coordination::capabilities::stable_hash(&(
            &draft,
            event.event_fingerprint(),
            expected_writer_epoch,
        ));
        if let Some((hash,id,rev))=tx.query_row("SELECT request_hash,plan_id,revision FROM plan_proposal_receipts WHERE source_id=?1 AND event_id=?2",params![event.source_id,event.source_event_id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?))).optional()? {
            if hash!=request_hash {return Err(CoordinationError::EventIdentityConflict);}
            return read_plan(&tx,&id,rev as u64)?.ok_or_else(invalid);
        }
        if draft.base_work_graph_revision != read_meta_u64(&tx, "work_revision")? {
            return Err(invalid());
        }
        let id = draft.plan_id.clone().unwrap_or_else(|| {
            format!(
                "plan_{}",
                &crate::coordination::capabilities::stable_hash(&(
                    &event.source_id,
                    &event.source_event_id
                ))[..32]
            )
        });
        let revision = draft
            .expected_revision
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(invalid)?;
        let source_id = event.source_id.clone();
        let event_id = event.source_event_id.clone();
        let receipt = Self::consume_event_tx(&tx, event)?;
        if receipt.duplicate {
            return Err(CoordinationError::EventIdentityConflict);
        }
        draft.base_work_graph_revision = receipt.work_revision;
        let plan = draft.into_plan(id, revision, Utc::now())?;
        insert_draft_tx(&tx, &plan, expected_writer_epoch)?;
        tx.execute(
            "INSERT INTO plan_proposal_receipts VALUES (?1,?2,?3,?4,?5)",
            params![
                source_id,
                event_id,
                request_hash,
                plan.plan_id,
                sqlite_i64(revision, "plan_revision")?
            ],
        )?;
        tx.commit()?;
        Ok(plan)
    }
    pub fn approve_plan(
        &mut self,
        command: ApprovePlanCommand,
    ) -> CoordinationResult<PlanApprovalReceipt> {
        // 壳层固定本机用户来源，存储再次拒绝 peer / bot 的扩权。
        if command.approved_by != "local_user"
            || command.source_event.actor.kind != ActorKind::User
            || command.source_event.trust != Trust::AuthenticatedUser
        {
            return Err(CoordinationError::WorkWriteDenied);
        }
        let fingerprint = crate::coordination::capabilities::stable_hash(&(
            &command.owner_device_id,
            &command.plan_id,
            command.revision,
            &command.plan_hash,
            command.expected_work_graph_revision,
            command.expected_writer_epoch,
            &command.policy_version,
            &command.approved_by,
            command.source_event.event_fingerprint(),
        ));
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some((hash,json))=tx.query_row("SELECT command_hash,receipt_json FROM plan_approval_receipts WHERE plan_id=?1 AND revision=?2",params![command.plan_id,sqlite_i64(command.revision,"plan_revision")?],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()? {
            if hash!=fingerprint{return Err(invalid());}
            let mut receipt:PlanApprovalReceipt=serde_json::from_str(&json).map_err(|_|CoordinationError::StorageCorrupt("approval_receipt"))?; receipt.duplicate=true;return Ok(receipt);
        }
        ensure_work_write_allowed(&tx)?;
        epoch(&tx, command.expected_writer_epoch)?;
        let mut plan = read_plan(&tx, &command.plan_id, command.revision)?.ok_or_else(invalid)?;
        validate_plan(&plan)?;
        if plan.policy_version != super::store_proactivity::current_policy(&tx)?.policy_version
            || plan.status != PlanStatus::Draft
            || plan.plan_hash != command.plan_hash
            || plan.policy_version != command.policy_version
            || plan.base_work_graph_revision != command.expected_work_graph_revision
            || read_meta_u64(&tx, "work_revision")? != command.expected_work_graph_revision
        {
            return Err(invalid());
        }
        if plan.revision > 1 {
            ensure_plan_settled(&tx, &plan.plan_id)?;
        }
        let original_threads = original_plan_threads(&tx, &plan.source_trigger_id)?;
        for node in &plan.nodes {
            let project = super::read_project_with_conn(&tx, &node.project_id)?
                .ok_or(CoordinationError::UnknownProject)?;
            if project.enrollment != ProjectEnrollment::Enrolled {
                return Err(CoordinationError::ProjectNotEnrolled);
            }
            let now = Utc::now();
            let mandate_id = new_id("mnd");
            let mandate = Mandate {
                mandate_id: mandate_id.clone(),
                source_trigger_id: Some(plan.source_trigger_id.clone()),
                plan_id: Some(plan.plan_id.clone()),
                plan_revision: Some(plan.revision),
                approved_plan_hash: Some(plan.plan_hash.clone()),
                strength: MandateStrength::Explicit,
                project_scope: vec![node.project_id.clone()],
                action_scope: node.action_scope.clone(),
                resource_scope: node.required_resources.clone(),
                policy_version: plan.policy_version.clone(),
                matched_rules: vec![],
                status: MandateStatus::Active,
                revision: 1,
                created_at: now,
            };
            let item = WorkItem {
                work_item_id: node.work_item_id.clone(),
                owner_device_id: command.owner_device_id.clone(),
                coordinator_epoch: command.expected_writer_epoch,
                plan_id: Some(plan.plan_id.clone()),
                plan_revision: Some(plan.revision),
                mode: WorkItemMode::Managed,
                project_id: Some(node.project_id.clone()),
                parent_id: None,
                goal_summary: node.goal_summary.clone(),
                goal_hash: crate::coordination::capabilities::stable_hash(&node.goal_summary),
                acceptance_criteria: node.acceptance_criteria.clone(),
                current_acceptance_id: None,
                mandate_id: Some(mandate_id),
                inputs: vec![],
                declared_write_scope: node.declared_write_scope.clone(),
                required_resources: node.required_resources.clone(),
                legacy_evidence: None,
                lifecycle: WorkLifecycle::Open,
                outcome: None,
                waiting_on: if plan
                    .dependencies
                    .iter()
                    .any(|s| s.downstream_work_item_id == node.work_item_id)
                {
                    WaitingOn::Dependency
                } else {
                    WaitingOn::Worker
                },
                attention: None,
                revision: 1,
                created_at: now,
                updated_at: now,
            };
            insert_mandate_tx(&tx, &mandate)?;
            insert_work_item_tx(&tx, &item)?;
            for thread in &original_threads {
                // 多分支批准只建立上下文；Owner 留给用户明确 Continue 的单项工作。
                let subscription = Subscription {
                    work_item_id: node.work_item_id.clone(),
                    thread_id: thread.clone(),
                    mode: SubscriptionMode::Context,
                    created_at: now,
                };
                if let Some(code) = validate_subscription(&subscription) {
                    return Err(CoordinationError::InvalidWorkEntity(code));
                }
                tx.execute(
                    "INSERT INTO subscriptions(work_item_id,thread_id,mode,created_at) \
                     VALUES (?1,?2,'context',?3) ON CONFLICT(work_item_id,thread_id) DO NOTHING",
                    params![node.work_item_id, thread, super::format_timestamp(now)],
                )?;
            }
            tx.execute(
                "INSERT INTO work_targets VALUES (?1,?2,?3,?4)",
                params![
                    node.work_item_id,
                    plan.plan_id,
                    sqlite_i64(plan.revision, "plan_revision")?,
                    to_json(node)?
                ],
            )?;
        }
        for spec in &plan.dependencies {
            tx.execute(
                "INSERT INTO dependency_specs VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    spec.dependency_id,
                    plan.plan_id,
                    sqlite_i64(plan.revision, "plan_revision")?,
                    spec.upstream_work_item_id,
                    spec.downstream_work_item_id,
                    to_json(spec)?
                ],
            )?;
            tx.execute(
                "INSERT INTO dependency_bindings VALUES (?1,?2,'unresolved',?3)",
                params![
                    spec.dependency_id,
                    sqlite_i64(spec.plan_revision, "plan_revision")?,
                    to_json(&DependencyBinding::unresolved(spec))?
                ],
            )?;
        }
        let event = Self::consume_event_tx(&tx, command.source_event)?;
        plan.status = PlanStatus::Approved;
        plan.approved_by = Some(command.approved_by);
        plan.approved_at = Some(Utc::now());
        write_plan(&tx, &plan)?;
        let receipt = PlanApprovalReceipt {
            work_item_ids: plan.nodes.iter().map(|n| n.work_item_id.clone()).collect(),
            plan,
            work_revision: event.work_revision,
            duplicate: false,
        };
        tx.execute(
            "INSERT INTO plan_approval_receipts VALUES (?1,?2,?3,?4)",
            params![
                receipt.plan.plan_id,
                sqlite_i64(receipt.plan.revision, "plan_revision")?,
                fingerprint,
                to_json(&receipt)?
            ],
        )?;
        tx.commit()?;
        Ok(receipt)
    }
    pub fn work_dependencies(&self, id: &str) -> CoordinationResult<WorkDependencyView> {
        dependency_view(&self.conn, id)
    }
    pub fn check_dependencies(
        &self,
        id: &str,
        expected: Option<&str>,
    ) -> CoordinationResult<String> {
        check_dependencies_tx(&self.conn, id, expected)
    }
    pub fn resolve_dependencies(
        &mut self,
        id: &str,
        expected_revision: u64,
    ) -> CoordinationResult<Vec<DependencyBinding>> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_work_write_allowed(&tx)?;
        let item = read_work_item_tx(&tx, id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if item.revision != expected_revision {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let mut view = dependency_view(&tx, id)?;
        let mut changed = false;
        for (spec, binding) in view.specs.iter().zip(&mut view.bindings) {
            if binding.state != BindingState::Unresolved {
                continue;
            }
            let (acceptances, artifacts) = dependency_records(&tx, spec)?;
            if let Ok(resolved) = resolve_first_valid(spec, &acceptances, &artifacts) {
                *binding = resolved;
                write_binding(&tx, binding)?;
                changed = true;
            }
        }
        if changed {
            tx.execute("UPDATE work_items SET revision=revision+1,waiting_on=CASE WHEN waiting_on='dependency' THEN 'worker' ELSE waiting_on END WHERE work_item_id=?1 AND lifecycle='open'",params![id])?;
            super::bump_work_revision(&tx)?;
        }
        tx.commit()?;
        Ok(view.bindings)
    }
}
fn write_binding(conn: &Connection, b: &DependencyBinding) -> CoordinationResult<()> {
    conn.execute("UPDATE dependency_bindings SET state=?1,binding_json=?2 WHERE dependency_id=?3 AND spec_plan_revision=?4",params![super::store_work::enum_text(&b.state)?,to_json(b)?,b.dependency_id,sqlite_i64(b.spec_plan_revision,"plan_revision")?])?;
    Ok(())
}
fn dependency_records(
    conn: &Connection,
    s: &DependencySpec,
) -> CoordinationResult<(
    Vec<crate::coordination::work::AcceptanceRecord>,
    Vec<crate::coordination::work::Artifact>,
)> {
    let mut q =
        conn.prepare("SELECT acceptance_id FROM acceptance_records WHERE work_item_id=?1")?;
    let ids = q
        .query_map(params![s.upstream_work_item_id], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let records = ids
        .into_iter()
        .map(|id| read_acceptance_tx(conn, &id)?.ok_or(CoordinationError::UnknownWorkEntity))
        .collect::<CoordinationResult<Vec<_>>>()?;
    let mut artifacts = vec![];
    for record in &records {
        for reference in &record.artifacts {
            if let Some(a) = read_artifact_tx(conn, &reference.artifact_id)? {
                let upstream = read_work_item_tx(conn, &s.upstream_work_item_id)?
                    .ok_or(CoordinationError::UnknownWorkEntity)?;
                if upstream.project_id.as_deref() == Some(a.project_id.as_str()) {
                    artifacts.push(a);
                }
            }
        }
    }
    artifacts.sort_by(|a, b| a.artifact_id.cmp(&b.artifact_id));
    artifacts.dedup_by(|a, b| a.artifact_id == b.artifact_id);
    Ok((records, artifacts))
}
pub(super) fn dependency_view(
    conn: &Connection,
    id: &str,
) -> CoordinationResult<WorkDependencyView> {
    let mut q=conn.prepare("SELECT s.spec_json,b.binding_json FROM dependency_specs s JOIN dependency_bindings b ON b.dependency_id=s.dependency_id AND b.spec_plan_revision=s.plan_revision WHERE s.downstream_work_item_id=?1 ORDER BY s.dependency_id")?;
    let pairs = q
        .query_map(params![id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut specs = vec![];
    let mut bindings = vec![];
    for (s, b) in pairs {
        specs.push(
            serde_json::from_str(&s)
                .map_err(|_| CoordinationError::StorageCorrupt("dependency_spec"))?,
        );
        bindings.push(
            serde_json::from_str(&b)
                .map_err(|_| CoordinationError::StorageCorrupt("dependency_binding"))?,
        );
    }
    let checked = (|| {
        for (s, b) in specs.iter().zip(&bindings) {
            let (a, r) = dependency_records(conn, s)?;
            validate_binding(s, b, &a, &r)?;
        }
        dependency_fingerprint(&specs, &bindings)
    })();
    let (fingerprint, blocked_reason) = match checked {
        Ok(hash) => (Some(hash), None),
        Err(_) => (None, Some("dependency_unresolved".into())),
    };
    Ok(WorkDependencyView {
        specs,
        bindings,
        fingerprint,
        blocked_reason,
    })
}
pub(super) fn check_dependencies_tx(
    conn: &Connection,
    id: &str,
    expected: Option<&str>,
) -> CoordinationResult<String> {
    let view = dependency_view(conn, id)?;
    let fingerprint = view
        .fingerprint
        .ok_or(CoordinationError::InvalidWorkEntity(
            "dependency_unresolved",
        ))?;
    if expected.is_some_and(|value| value != fingerprint) {
        return Err(CoordinationError::InvalidWorkEntity(
            "dependency_invalidated",
        ));
    }
    Ok(fingerprint)
}
impl WorkStoreHandle {
    pub async fn save_plan_draft(
        &self,
        draft: PlanDraft,
        epoch: u64,
    ) -> CoordinationResult<CoordinationPlan> {
        self.access(move |s| s.save_plan_draft(draft, epoch)).await
    }
    pub async fn plan_get(
        &self,
        id: String,
        rev: u64,
    ) -> CoordinationResult<Option<CoordinationPlan>> {
        self.access(move |s| s.plan_get(&id, rev)).await
    }
    pub async fn plan_list(&self, limit: usize) -> CoordinationResult<Vec<CoordinationPlan>> {
        self.access(move |s| s.plan_list(limit)).await
    }
    pub async fn approve_plan(
        &self,
        c: ApprovePlanCommand,
    ) -> CoordinationResult<PlanApprovalReceipt> {
        self.access(move |s| s.approve_plan(c)).await
    }
    pub async fn work_dependencies(&self, id: String) -> CoordinationResult<WorkDependencyView> {
        self.access(move |s| s.work_dependencies(&id)).await
    }
    pub async fn resolve_dependencies(
        &self,
        id: String,
        rev: u64,
    ) -> CoordinationResult<Vec<DependencyBinding>> {
        self.access(move |s| s.resolve_dependencies(&id, rev)).await
    }
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::coordination::model::{ProjectEnrollment, ProjectKind};
    use crate::coordination::plan::tests::plan;
    use crate::coordination::source::{
        Actor, ActorKind, DecisionInput, DecisionKind, Disposition, Trust,
    };

    fn setup() -> (tempfile::TempDir, WorkStore, CoordinationPlan) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = WorkStore::open(dir.path().join("work.sqlite")).unwrap();
        store
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .unwrap();
        store.cutover_complete(1).unwrap();
        let mut draft = plan();
        for node in &mut draft.nodes {
            let p = store
                .ensure_project(
                    crate::coordination::model::Project {
                        project_id: node.project_id.clone(),
                        device_id: "device-home".into(),
                        canonical_root: format!("/repo/{}", node.work_item_id),
                        kind: ProjectKind::Directory,
                        parent_id: None,
                        aliases: vec![],
                        enrollment: ProjectEnrollment::MetadataOnly,
                        revision: 1,
                    },
                    None,
                )
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE projects SET enrollment='\"enrolled\"' WHERE project_id=?1",
                    params![p.project_id],
                )
                .unwrap();
            node.project_id = p.project_id;
        }
        draft.base_work_graph_revision = store.work_revision().unwrap();
        draft.policy_version = store.proactivity_policy().unwrap().policy_version;
        draft.plan_hash = crate::coordination::plan::plan_hash(&draft).unwrap();
        (dir, store, draft)
    }

    pub(crate) fn command(plan: &CoordinationPlan) -> ApprovePlanCommand {
        ApprovePlanCommand {
            owner_device_id: "device-home".into(),
            plan_id: plan.plan_id.clone(),
            revision: plan.revision,
            plan_hash: plan.plan_hash.clone(),
            expected_work_graph_revision: plan.base_work_graph_revision,
            expected_writer_epoch: 1,
            policy_version: plan.policy_version.clone(),
            approved_by: "local_user".into(),
            source_event: ConsumeEventCommand {
                source_id: "local-plan-approval".into(),
                source_event_id: format!("{}:{}", plan.plan_id, plan.revision),
                cursor_sequence: None,
                thread_ids: vec![],
                actor: Actor {
                    kind: ActorKind::User,
                    id: Some("local_user".into()),
                },
                trust: Trust::AuthenticatedUser,
                payload_ref: format!("plan:{}", plan.plan_id),
                observed_at: Utc::now(),
                disposition: Disposition::Accepted,
                decision: DecisionInput {
                    kind: DecisionKind::Accept,
                    reason_code: "plan_approved".into(),
                    policy_version: plan.policy_version.clone(),
                    work_refs: plan.nodes.iter().map(|n| n.work_item_id.clone()).collect(),
                },
                outbox: vec![],
            },
        }
    }

    #[test]
    fn approval_is_atomic_replayable_and_binds_exact_hash() {
        let (_dir, mut store, plan) = setup();
        store.insert_plan_draft(&plan, 1).unwrap();
        let command = command(&plan);
        let receipt = store.approve_plan(command.clone()).unwrap();
        assert_eq!(receipt.work_item_ids.len(), 2);
        assert!(!receipt.duplicate);
        for id in &receipt.work_item_ids {
            let item = store.work_item(id).unwrap().unwrap();
            let mandate = store
                .mandate(item.mandate_id.as_deref().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(
                mandate.approved_plan_hash.as_deref(),
                Some(plan.plan_hash.as_str())
            );
        }
        let repeated = store.approve_plan(command).unwrap();
        assert!(repeated.duplicate);
        assert_eq!(repeated.work_revision, receipt.work_revision);
        assert_eq!(store.list_work_items(100).unwrap().len(), 2);
        assert!(store.check_dependencies("b", None).is_err());
        assert!(store.check_dependencies("a", None).is_ok());
    }

    #[tokio::test]
    async fn chat_plan_approval_subscribes_every_branch_and_actual_report_reaches_assignment() {
        use crate::coordination::work::{
            ActionScope, AssignmentState, ReportSource, SubscriptionMode,
        };
        use crate::llm::{
            locale::Locale,
            tool_registry::{dummy_abort_rx, Tool},
        };
        struct Quiet;
        impl crate::llm::agent_events::LlmEventSink for Quiet {
            fn emit(&self, _: crate::llm::events::LlmEvent) {
                panic!("coordination plan/report must not emit legacy queue or Chat events");
            }
        }
        // 与桌面 Chat Source 相同的认证与对话载体，走正式 Router admission。
        let chat_source = |id: &str| ConsumeEventCommand {
            source_id: "desktop-chat:conversation-1".into(),
            source_event_id: id.into(),
            cursor_sequence: None,
            thread_ids: vec!["conversation-1".into()],
            actor: Actor {
                kind: ActorKind::User,
                id: None,
            },
            trust: Trust::AuthenticatedUser,
            payload_ref: format!(
                "conversation:conversation-1/{id}/{}",
                crate::coordination::capabilities::stable_hash(
                    &Option::<crate::coordination::router::ThreadWorkContext>::None
                )
            ),
            observed_at: Utc::now(),
            disposition: Disposition::Accepted,
            decision: DecisionInput {
                kind: DecisionKind::Accept,
                reason_code: "legacy_chat_accepted".into(),
                policy_version: "phase1-v1".into(),
                work_refs: vec![],
            },
            outbox: vec![],
        };
        let (dir, mut store) = super::super::store_dispatch::tests::store();
        let event = chat_source("initial-plan-request");
        let original_event = event.clone();
        let source = store
            .route_admission(super::super::store_router::RouterAdmissionCommand {
                event,
                owner_device_id: "device-a".into(),
                context: None,
                payload_bytes: 100,
                owner_input: None,
            })
            .unwrap()
            .event
            .trigger
            .trigger_id;
        let duplicate = store
            .route_admission(super::super::store_router::RouterAdmissionCommand {
                event: original_event,
                owner_device_id: "device-a".into(),
                context: None,
                payload_bytes: 100,
                owner_input: None,
            })
            .unwrap();
        assert!(duplicate.event.duplicate);
        assert_eq!(duplicate.event.trigger.trigger_id, source);
        drop(store);
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            dir.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .unwrap();
        engine.recover().await.unwrap();
        let mut nodes = plan().nodes;
        for node in &mut nodes {
            node.project_id = "prj_1".into();
            node.action_scope = vec![ActionScope::Read, ActionScope::Dispatch];
            node.declared_write_scope.clear();
            node.required_resources.clear();
        }
        let draft = PlanDraft {
            plan_id: None,
            expected_revision: None,
            source_trigger_id: "caller-cannot-select-the-source".into(),
            base_work_graph_revision: engine.store().work_revision().await.unwrap(),
            policy_version: engine
                .store()
                .proactivity_policy()
                .await
                .unwrap()
                .policy_version,
            nodes,
            dependencies: vec![],
        };
        let mut tool = crate::llm::tools::task_queue::TaskQueueTool {
            queue_item_ids: vec![],
            queue: vec![],
            sink: std::sync::Arc::new(Quiet),
            conversation_id: "conversation-1".into(),
            coordination: Some(engine.clone()),
            source_trigger_id: Some(source.clone()),
            local_tabs: None,
            state_registry: None,
            remote_bridge: None,
            strict_scrub: false,
        };
        let proposal = tool
            .execute(
                serde_json::json!({"action":"propose_plan","plan":draft}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .unwrap();
        let proposal: serde_json::Value = serde_json::from_str(&proposal.output).unwrap();
        let saved = engine
            .store()
            .plan_get(proposal["plan_id"].as_str().unwrap().into(), 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.source_trigger_id, source);
        let mut approval = command(&saved);
        approval.owner_device_id = "device-a".into();
        assert!(
            approval.source_event.thread_ids.is_empty(),
            "production approval has no caller chat identity"
        );
        let first = engine.store().approve_plan(approval.clone()).await.unwrap();
        assert!(!first.duplicate);
        let repeated = engine.store().approve_plan(approval).await.unwrap();
        assert!(repeated.duplicate);
        assert_eq!(first.work_revision, repeated.work_revision);
        for id in first.work_item_ids {
            let subscriptions = engine
                .store()
                .access(move |s| s.list_subscriptions(&id))
                .await
                .unwrap();
            assert_eq!(subscriptions.len(), 1);
            assert_eq!(subscriptions[0].thread_id, "conversation-1");
            assert_eq!(
                subscriptions[0].mode,
                SubscriptionMode::Context,
                "approval must not arbitrarily own one of several branches"
            );
        }
        let assignment = engine
            .store()
            .access(|s| {
                let item = s.work_item("a")?.unwrap();
                let dispatch =
                    s.dispatch(&super::super::store_dispatch::tests::command(&item, false))?;
                let claim = dispatch.claim.unwrap();
                s.mark_execution_running(&claim.claim_id, claim.revision)?;
                Ok(s.list_assignments("a")?.remove(0))
            })
            .await
            .unwrap();
        let event = chat_source("progress-request");
        tool.source_trigger_id = Some(
            engine
                .store()
                .route_admission(super::super::store_router::RouterAdmissionCommand {
                    event,
                    owner_device_id: "device-a".into(),
                    context: None,
                    payload_bytes: 100,
                    owner_input: None,
                })
                .await
                .unwrap()
                .event
                .trigger
                .trigger_id,
        );
        let report = tool.execute(serde_json::json!({"action":"report","item_id":"a","verdict":"in_progress","verdict_summary":"已检查契约，等待核验"}), dummy_abort_rx(), Locale::ZhCn).await.unwrap();
        let report: serde_json::Value = serde_json::from_str(&report.output).unwrap();
        assert_eq!(report["source"], "inferred");
        let stored = engine
            .store()
            .assignment(assignment.assignment_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.latest_report.unwrap().source, ReportSource::Inferred);
        assert_eq!(stored.state, AssignmentState::Running);
        assert!(engine
            .store()
            .list_acceptances("a".into())
            .await
            .unwrap()
            .is_empty());
        assert!(engine
            .execution()
            .claim(assignment.claim_id.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap()
            .is_held());
        actor.shutdown().await.unwrap();
    }

    #[test]
    fn approval_does_not_inherit_caller_threads_or_untrusted_original_threads() {
        for (origin, trust) in [
            (None, Trust::AuthenticatedUser),
            (Some(ActorKind::Bot), Trust::AuthenticatedUser),
            (Some(ActorKind::User), Trust::Untrusted),
        ] {
            let (_dir, mut store, mut plan) = setup();
            if let Some(kind) = origin {
                let mut source = command(&plan).source_event;
                source.source_id = "untrusted-plan-origin".into();
                source.thread_ids = vec!["untrusted-thread".into()];
                source.actor.kind = kind;
                source.trust = trust;
                plan.source_trigger_id = store.consume_event(source).unwrap().trigger.trigger_id;
                plan.base_work_graph_revision = store.work_revision().unwrap();
                plan.plan_hash = crate::coordination::plan::plan_hash(&plan).unwrap();
            }
            store.insert_plan_draft(&plan, 1).unwrap();
            let mut approval = command(&plan);
            approval.source_event.thread_ids = vec!["caller-selected-thread".into()];
            store.approve_plan(approval).unwrap();
            for node in plan.nodes {
                assert!(store
                    .list_subscriptions(&node.work_item_id)
                    .unwrap()
                    .is_empty());
            }
        }
    }

    #[test]
    fn proposal_replay_returns_original_plan_after_graph_advances() {
        let (_dir, mut store, plan) = setup();
        let draft = PlanDraft {
            plan_id: None,
            expected_revision: None,
            source_trigger_id: plan.source_trigger_id.clone(),
            base_work_graph_revision: plan.base_work_graph_revision,
            policy_version: plan.policy_version.clone(),
            nodes: plan.nodes.clone(),
            dependencies: plan.dependencies.clone(),
        };
        let event = command(&plan).source_event;
        let saved = store
            .save_plan_proposal(draft.clone(), 1, event.clone())
            .unwrap();
        let repeated = store
            .save_plan_proposal(draft.clone(), 1, event.clone())
            .unwrap();
        assert_eq!(saved.plan_hash, repeated.plan_hash);
        assert_eq!(saved.plan_id, repeated.plan_id);
        let mut changed = draft;
        changed.nodes[0].goal_summary = "改变后的目标".into();
        assert!(store.save_plan_proposal(changed, 1, event).is_err());
    }

    #[test]
    fn withdrawn_binding_is_fenced_in_the_same_transaction() {
        use crate::coordination::work::{AcceptanceRecord, AcceptanceStatus};
        let (_dir, mut store, plan) = setup();
        store.insert_plan_draft(&plan, 1).unwrap();
        store.approve_plan(command(&plan)).unwrap();
        let record = AcceptanceRecord {
            acceptance_id: "acc-a".into(),
            work_item_id: "a".into(),
            generation: 1,
            plan_revision: Some(1),
            criteria_hash: plan.nodes[0].criteria_hash(),
            artifacts: vec![],
            evidence_refs: vec![],
            status: AcceptanceStatus::Valid,
            created_at: Utc::now(),
            withdrawn_at: None,
            withdrawal_reason: None,
            revision: 1,
        };
        let tx = store.conn.transaction().unwrap();
        super::super::store_work::insert_acceptance_tx(&tx, &record).unwrap();
        tx.commit().unwrap();
        let baseline = store.work_revision().unwrap();
        store.resolve_dependencies("b", 1).unwrap();
        assert!(
            store.work_revision().unwrap() > baseline,
            "resolved inputs change the semantic graph revision"
        );
        let resolved_revision = store.work_item("b").unwrap().unwrap().revision;
        let fingerprint = store.check_dependencies("b", None).unwrap();
        store
            .withdraw_current_acceptance(
                "device-home",
                "acc-a",
                "proof invalid",
                1,
                None,
                Utc::now(),
            )
            .unwrap();
        let view = store.work_dependencies("b").unwrap();
        assert_eq!(view.bindings[0].state, BindingState::Invalidated);
        assert!(store.check_dependencies("b", Some(&fingerprint)).is_err());
        assert_eq!(
            store.work_item("b").unwrap().unwrap().revision,
            resolved_revision + 1
        );
    }

    #[test]
    fn execution_payload_requires_resolution_and_keeps_exact_artifact_refs_without_upstream_text() {
        use crate::coordination::work::{
            AcceptanceRecord, AcceptanceStatus, Artifact, ArtifactKind, ArtifactRef,
            ArtifactValidity,
        };
        let (_dir, mut store, mut plan) = setup();
        plan.nodes[0].goal_summary = "UPSTREAM_PRIVATE_SUMMARY".into();
        plan.dependencies[0].artifact_selector =
            Some(crate::coordination::work_graph::ArtifactSelector {
                kind: ArtifactKind::Schema,
                logical_name: Some("api".into()),
            });
        plan.plan_hash = crate::coordination::plan::plan_hash(&plan).unwrap();
        store.insert_plan_draft(&plan, 1).unwrap();
        store.approve_plan(command(&plan)).unwrap();
        assert!(store
            .execution_payload("b", 1, Some(&"0".repeat(64)))
            .is_err());
        let artifact = Artifact {
            artifact_id: "artifact-a".into(),
            kind: ArtifactKind::Schema,
            project_id: plan.nodes[0].project_id.clone(),
            logical_name: Some("api".into()),
            revision: 3,
            content_hash: Some("a".repeat(64)),
            source_assignment: None,
            validity: ArtifactValidity::Valid,
            validity_revision: 1,
            validity_reason: None,
            created_at: Utc::now(),
        };
        let record = AcceptanceRecord {
            acceptance_id: "acceptance-a1".into(),
            work_item_id: "a".into(),
            generation: 1,
            plan_revision: Some(1),
            criteria_hash: plan.nodes[0].criteria_hash(),
            artifacts: vec![ArtifactRef {
                artifact_id: artifact.artifact_id.clone(),
                kind: artifact.kind,
                logical_name: artifact.logical_name.clone(),
                revision: artifact.revision,
                content_hash: artifact.content_hash.clone(),
            }],
            evidence_refs: vec![],
            status: AcceptanceStatus::Valid,
            created_at: Utc::now(),
            withdrawn_at: None,
            withdrawal_reason: None,
            revision: 1,
        };
        store.insert_artifact(&artifact).unwrap();
        let tx = store.conn.transaction().unwrap();
        super::super::store_work::insert_acceptance_tx(&tx, &record).unwrap();
        tx.commit().unwrap();
        store.resolve_dependencies("b", 1).unwrap();
        let fingerprint = store.check_dependencies("b", None).unwrap();
        let resolved_revision = store.work_item("b").unwrap().unwrap().revision;
        let body = store
            .execution_payload("b", resolved_revision, Some(&fingerprint))
            .unwrap();
        let payload: crate::coordination::payload::ExecutionPayload =
            serde_json::from_str(&body).unwrap();
        assert_eq!(payload.dependencies[0].acceptance_id, "acceptance-a1");
        assert_eq!(payload.dependencies[0].acceptance_generation, 1);
        assert_eq!(
            payload.dependencies[0].artifact_id.as_deref(),
            Some("artifact-a")
        );
        assert_eq!(payload.dependencies[0].artifact_hash, artifact.content_hash);
        assert_eq!(payload.dependencies[0].logical_name.as_deref(), Some("api"));
        assert!(!body.contains("UPSTREAM_PRIVATE_SUMMARY"));
        assert_eq!(
            payload.acceptance_criteria,
            plan.nodes[1].acceptance_criteria
        );
        let mut next = record;
        next.acceptance_id = "acceptance-a2".into();
        next.generation = 2;
        let tx = store.conn.transaction().unwrap();
        super::super::store_work::insert_acceptance_tx(&tx, &next).unwrap();
        tx.commit().unwrap();
        assert_eq!(
            store
                .execution_payload("b", resolved_revision, Some(&fingerprint))
                .unwrap(),
            body
        );
        let req = store.execution_capability_requirements("b").unwrap();
        assert!(crate::coordination::payload::execution_body_is_safe(
            &body,
            Some(&req)
        ));
        let mut malicious: serde_json::Value = serde_json::from_str(&body).unwrap();
        malicious["upstream_body"] = serde_json::json!("hidden source content");
        assert!(!crate::coordination::payload::execution_body_is_safe(
            &malicious.to_string(),
            Some(&req)
        ));
    }

    #[test]
    fn approved_plan_can_be_replaced_only_after_settlement_with_fresh_work_ids() {
        let (_dir, mut store, plan) = setup();
        store.insert_plan_draft(&plan, 1).unwrap();
        store.approve_plan(command(&plan)).unwrap();
        let replacement = |store: &WorkStore| {
            let mut nodes = plan.nodes.clone();
            for node in &mut nodes {
                node.work_item_id.push_str("-r2");
            }
            let mut dependencies = plan.dependencies.clone();
            for dep in &mut dependencies {
                dep.dependency_id.push_str("-r2");
                dep.plan_revision = 2;
                dep.upstream_work_item_id.push_str("-r2");
                dep.downstream_work_item_id.push_str("-r2");
            }
            PlanDraft {
                plan_id: Some(plan.plan_id.clone()),
                expected_revision: Some(1),
                source_trigger_id: "trigger-replan".into(),
                base_work_graph_revision: store.work_revision().unwrap(),
                policy_version: store.proactivity_policy().unwrap().policy_version,
                nodes,
                dependencies,
            }
        };
        assert!(store.save_plan_draft(replacement(&store), 1).is_err());
        for id in ["a", "b"] {
            store
                .stop_work("device-home", id, 1, Some(1), Utc::now())
                .unwrap();
        }
        let revised = store.save_plan_draft(replacement(&store), 1).unwrap();
        store.approve_plan(command(&revised)).unwrap();
        assert_eq!(
            store.plan_get(&plan.plan_id, 1).unwrap().unwrap().plan_hash,
            plan.plan_hash
        );
        assert_eq!(
            store.work_item("a").unwrap().unwrap().outcome,
            Some(crate::coordination::work::WorkOutcome::Stopped)
        );
        assert_eq!(
            store.work_item("a-r2").unwrap().unwrap().lifecycle,
            WorkLifecycle::Open
        );
        assert_eq!(
            store.plan_get(&plan.plan_id, 2).unwrap().unwrap().status,
            PlanStatus::Approved
        );
    }

    #[test]
    fn stale_or_partially_invalid_approval_creates_no_branch_or_cursor() {
        let (_dir, mut store, mut plan) = setup();
        let mut source = command(&plan).source_event;
        source.source_id = "chat-atomic-plan-origin".into();
        source.thread_ids = vec!["conversation-atomic".into()];
        plan.source_trigger_id = store.consume_event(source).unwrap().trigger.trigger_id;
        plan.base_work_graph_revision = store.work_revision().unwrap();
        plan.plan_hash = crate::coordination::plan::plan_hash(&plan).unwrap();
        store.insert_plan_draft(&plan, 1).unwrap();
        let mut stale = command(&plan);
        stale.policy_version = "old-policy".into();
        assert!(store.approve_plan(stale).is_err());
        store
            .conn
            .execute(
                "UPDATE projects SET enrollment='\"metadata_only\"' WHERE project_id=?1",
                params![plan.nodes[1].project_id],
            )
            .unwrap();
        assert!(store.approve_plan(command(&plan)).is_err());
        assert!(store.list_work_items(100).unwrap().is_empty());
        let subscriptions: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM subscriptions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            subscriptions, 0,
            "an invalid later branch rolls back earlier subscriptions"
        );
        assert_eq!(
            store.source_cursor("local-plan-approval").unwrap().sequence,
            0
        );
    }
}

/// 验收/产物失效与下游fence同事务提交；执行中的动作保留在途与Claim。
pub(super) fn invalidate_dependants(conn: &Connection) -> CoordinationResult<()> {
    let ids = {
        let mut q=conn.prepare("SELECT DISTINCT downstream_work_item_id FROM dependency_specs ORDER BY downstream_work_item_id")?;
        let ids = q
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        ids
    };
    for id in ids {
        let view = dependency_view(conn, &id)?;
        let mut invalidated = false;
        for (spec, mut binding) in view.specs.iter().zip(view.bindings) {
            if binding.state != BindingState::Resolved {
                continue;
            }
            let (a, r) = dependency_records(conn, spec)?;
            if validate_binding(spec, &binding, &a, &r).is_err() {
                binding.state = BindingState::Invalidated;
                binding.revision += 1;
                write_binding(conn, &binding)?;
                invalidated = true;
            }
        }
        if invalidated {
            conn.execute("UPDATE work_items SET waiting_on='dependency',attention='review',revision=revision+1 WHERE work_item_id=?1 AND lifecycle='open'",params![id])?;
            conn.execute("UPDATE execution_outbox_effects SET state='dropped' WHERE work_item_id=?1 AND state='pending'",params![id])?;
            super::store_release::fence_work_execution(conn, &id)?;
        }
    }
    Ok(())
}
fn insert_draft_tx(
    conn: &Connection,
    plan: &CoordinationPlan,
    expected_writer_epoch: u64,
) -> CoordinationResult<()> {
    validate_plan(plan)?;
    if plan.policy_version != super::store_proactivity::current_policy(conn)?.policy_version {
        return Err(invalid());
    }
    if plan.status != PlanStatus::Draft || plan.approved_by.is_some() || plan.approved_at.is_some()
    {
        return Err(invalid());
    }
    ensure_work_write_allowed(conn)?;
    epoch(conn, expected_writer_epoch)?;
    if read_meta_u64(conn, "work_revision")? != plan.base_work_graph_revision {
        return Err(invalid());
    }
    let previous:Option<(i64,String)>=conn.query_row("SELECT revision,status FROM coordination_plans WHERE plan_id=?1 ORDER BY revision DESC LIMIT 1",params![plan.plan_id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    match previous {
        None if plan.revision == 1 => {}
        Some((rev, status)) if rev + 1 == plan.revision as i64 && status == "draft" => {
            let mut old = read_plan(conn, &plan.plan_id, rev as u64)?.ok_or_else(invalid)?;
            old.status = PlanStatus::Superseded;
            write_plan(conn, &old)?;
        }
        Some((rev, status)) if rev + 1 == plan.revision as i64 && status == "approved" => {
            ensure_plan_settled(conn, &plan.plan_id)?;
            // 新计划修订使用新工作身份；历史批准/验收/Binding保持不可变。
            for node in &plan.nodes {
                if read_work_item_tx(conn, &node.work_item_id)?.is_some() {
                    return Err(CoordinationError::InvalidWorkEntity(
                        "plan_requires_fresh_work_ids",
                    ));
                }
            }
        }
        _ => return Err(invalid()),
    }
    write_plan(conn, plan)?;
    Ok(())
}

impl WorkStoreHandle {
    pub async fn save_plan_proposal(
        &self,
        draft: PlanDraft,
        epoch: u64,
        event: ConsumeEventCommand,
    ) -> CoordinationResult<CoordinationPlan> {
        self.access(move |s| s.save_plan_proposal(draft, epoch, event))
            .await
    }
}

fn ensure_plan_settled(conn: &Connection, plan_id: &str) -> CoordinationResult<()> {
    let unresolved:bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM work_items WHERE plan_id=?1 AND lifecycle='open') OR EXISTS(SELECT 1 FROM execution_claims c JOIN assignments a ON a.assignment_id=c.current_assignment_id JOIN work_items w ON w.work_item_id=a.work_item_id WHERE w.plan_id=?1 AND c.occupancy='held') OR EXISTS(SELECT 1 FROM execution_reservations r JOIN assignments a ON a.assignment_id=r.assignment_id JOIN work_items w ON w.work_item_id=a.work_item_id WHERE w.plan_id=?1 AND r.state IN ('prepared','accepted','unknown','release_requested')) OR EXISTS(SELECT 1 FROM execution_outbox_effects e JOIN work_items w ON w.work_item_id=e.work_item_id WHERE w.plan_id=?1 AND e.state IN ('pending','executing','ambiguous'))",params![plan_id],|row|row.get(0))?;
    if unresolved {
        return Err(CoordinationError::InvalidWorkEntity(
            "plan_previous_execution_unsettled",
        ));
    }
    Ok(())
}
