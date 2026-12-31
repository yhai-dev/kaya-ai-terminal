// 阶段五主动策略、接收幂等与停滞记录，全部经既有单写者 actor 串行化。
use super::store_work::{
    insert_mandate_tx, insert_work_item_tx, read_assignment_tx, read_work_item_tx,
};
use super::{
    bump_work_revision, ensure_work_write_allowed, new_id, read_meta_u64, read_project_with_conn,
    sqlite_i64, to_json, CoordinationError, CoordinationResult, WorkStore, WorkStoreHandle,
};
use crate::coordination::capabilities::stable_hash;
use crate::coordination::external::*;
use crate::coordination::model::{clean_metadata, ProjectEnrollment};
use crate::coordination::plan::PlanNode;
use crate::coordination::proactivity::*;
use crate::coordination::source::{
    ConsumeEventCommand, ConsumeEventReceipt, DecisionKind, Disposition,
};
use crate::coordination::speculation::{
    verify_speculation, ExecutionRoot, IsolationProof, SpeculationScope,
};
use crate::coordination::stall::*;
use crate::coordination::watchdog::*;
use crate::coordination::work::{
    ActionScope, Mandate, MandateStatus, MandateStrength, WaitingOn, WorkItem, WorkItemMode,
    WorkLifecycle,
};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

pub(super) const PROACTIVITY_SCHEMA_SQL:&str="
CREATE TABLE proactivity_policy(revision INTEGER PRIMARY KEY, mode TEXT NOT NULL, policy_version TEXT NOT NULL, stall_after_ms INTEGER NOT NULL, watchdog_enabled INTEGER NOT NULL, watchdog_cooldown_ms INTEGER NOT NULL, created_at TEXT NOT NULL, policy_json TEXT NOT NULL);
CREATE TABLE proactive_rules(rule_id TEXT NOT NULL, revision INTEGER NOT NULL, enabled INTEGER NOT NULL, rule_hash TEXT NOT NULL, rule_json TEXT NOT NULL, PRIMARY KEY(rule_id,revision));
CREATE TABLE proactive_observations(observation_id TEXT PRIMARY KEY, trigger_id TEXT NOT NULL, rule_id TEXT NOT NULL, rule_revision INTEGER NOT NULL, policy_version TEXT NOT NULL, observation_json TEXT NOT NULL, UNIQUE(trigger_id,rule_id,rule_revision));
CREATE TABLE proactive_acceptances(trigger_id TEXT NOT NULL, rule_id TEXT NOT NULL, rule_revision INTEGER NOT NULL, work_item_id TEXT NOT NULL REFERENCES work_items(work_item_id), accepted_at TEXT NOT NULL, PRIMARY KEY(trigger_id,rule_id,rule_revision));
CREATE TABLE proactive_receipts(trigger_identity TEXT PRIMARY KEY, request_fingerprint TEXT NOT NULL, receipt_json TEXT NOT NULL);
CREATE TABLE stall_samples(assignment_id TEXT PRIMARY KEY, sample_json TEXT NOT NULL);
CREATE TABLE watchdog_receipts(assignment_id TEXT NOT NULL, stall_epoch INTEGER NOT NULL, policy_version TEXT NOT NULL, receipt_json TEXT NOT NULL, PRIMARY KEY(assignment_id,stall_epoch,policy_version));
CREATE TABLE external_source_bindings(source_id TEXT PRIMARY KEY, revision INTEGER NOT NULL, binding_json TEXT NOT NULL);";

#[derive(Debug, Clone)]
pub struct ProactiveAcceptCommand {
    pub source_event: ConsumeEventCommand,
    pub trigger: ProactiveTrigger,
    pub expected_policy_revision: u64,
    pub rule_id: String,
    pub rule_revision: u64,
    pub proposal: PlanNode,
    pub goal_identity_hash: String,
    pub owner_device_id: String,
    pub expected_writer_epoch: u64,
    pub execution_authorized: bool,
    pub target_semantics_verified: bool,
    pub isolation_proof: Option<IsolationProof>,
    pub protected_roots: Vec<ExecutionRoot>,
    pub external_event: Option<(u64, ExternalAdmission, ExternalCoordinationEvent)>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProactiveAcceptReceipt {
    pub observation: Option<ProactiveObservation>,
    pub work_item_id: Option<String>,
    pub work_revision: u64,
    pub duplicate: bool,
    pub reason_code: String,
    #[serde(default)]
    pub execution_scope: Option<SpeculationScope>,
}
fn invalid(code: &'static str) -> CoordinationError {
    CoordinationError::InvalidWorkEntity(code)
}
fn json<T: serde::de::DeserializeOwned>(raw: &str) -> CoordinationResult<T> {
    serde_json::from_str(raw).map_err(|_| CoordinationError::StorageCorrupt("proactivity_json"))
}
#[derive(Debug, Deserialize)]
struct LegacyPeerExecutionCatalog {
    projects: Vec<LegacyRemoteProjectCatalog>,
}

#[derive(Debug, Deserialize)]
struct LegacyRemoteProjectCatalog {
    project: LegacyRemoteProject,
    agent_id: String,
    grant_revision: u64,
    capability_revision: String,
    root_identity: String,
    instances: Vec<LegacyRemoteInstanceFact>,
}

#[derive(Debug, Deserialize)]
struct LegacyRemoteProject {
    project_id: String,
    revision: u64,
}

#[derive(Debug, Deserialize)]
struct LegacyRemoteInstanceFact {
    instance: crate::coordination::model::AgentInstanceKey,
}

fn sqlite_table_exists(conn: &Connection, table: &str) -> CoordinationResult<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            params![table],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn legacy_catalog_entry_scope(entry: &LegacyRemoteProjectCatalog) -> String {
    let mut instances = entry
        .instances
        .iter()
        .map(|fact| fact.instance.source_partition())
        .collect::<Vec<_>>();
    instances.sort();
    let scopes = vec![(
        entry.project.project_id.as_str(),
        entry.agent_id.as_str(),
        entry.project.revision,
        entry.grant_revision,
        entry.capability_revision.as_str(),
        entry.root_identity.as_str(),
        instances,
    )];
    stable_hash(&scopes)
}

/// 兼容升级前落盘的跨机访问表：若库中存在 `peer_project_access`，按升级前相同公式把
/// `peer:{device}:{project}:{agent}:{enabled}:{scope}` 纳入 `policy_version`，
/// 确保带历史跨机数据的升级库不会误围栏既有本机 Mandate / Claim / RuntimeConfigIntent；
/// 全新库无该表时直接返回空，不影响纯本机策略哈希。
fn legacy_foreign_scope_versions(conn: &Connection) -> CoordinationResult<Vec<(String, u64)>> {
    if !sqlite_table_exists(conn, "peer_project_access")? {
        return Ok(vec![]);
    }
    let has_catalogs = sqlite_table_exists(conn, "peer_project_catalogs")?;
    let sql = if has_catalogs {
        "SELECT a.device_id, a.project_id, a.agent_id, a.revision, a.enabled, c.catalog_json
         FROM peer_project_access a
         LEFT JOIN peer_project_catalogs c ON c.device_id = a.device_id
         ORDER BY a.device_id, a.project_id, a.agent_id"
    } else {
        "SELECT a.device_id, a.project_id, a.agent_id, a.revision, a.enabled, NULL
         FROM peer_project_access a
         ORDER BY a.device_id, a.project_id, a.agent_id"
    };
    let mut query = conn.prepare(sql)?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, bool>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (device, project, agent, revision, enabled, catalog_json) in rows {
        let scope = catalog_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<LegacyPeerExecutionCatalog>(raw).ok())
            .and_then(|catalog| {
                catalog
                    .projects
                    .into_iter()
                    .find(|entry| entry.project.project_id == project && entry.agent_id == agent)
            })
            .map(|entry| legacy_catalog_entry_scope(&entry))
            .unwrap_or_else(|| "missing".to_string());
        out.push((
            format!("peer:{device}:{project}:{agent}:{enabled}:{scope}"),
            revision.max(0) as u64,
        ));
    }
    Ok(out)
}

fn project_versions(conn: &Connection) -> CoordinationResult<Vec<(String, u64)>> {
    // 未接入的目录发现没有改变授权；仍由最终执行许可独立核验全部项目根归属。
    let mut query = conn.prepare(
        "SELECT p.project_id,p.revision FROM projects p
         WHERE EXISTS(SELECT 1 FROM project_access_grants g WHERE g.project_id=p.project_id)
         ORDER BY p.project_id",
    )?;
    let mut rows = query
        .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?.max(0) as u64)))?
        .collect::<Result<Vec<(String, u64)>, _>>()?;
    let mut grants=conn.prepare("SELECT project_id,agent_id,revision FROM project_access_grants ORDER BY project_id,agent_id")?;
    rows.extend(
        grants
            .query_map([], |r| {
                Ok((
                    format!(
                        "grant:{}:{}",
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?
                    ),
                    r.get::<_, i64>(2)?.max(0) as u64,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?,
    );
    rows.extend(legacy_foreign_scope_versions(conn)?);
    Ok(rows)
}
fn policy(conn: &Connection) -> CoordinationResult<ProactivityPolicy> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT policy_json FROM proactivity_policy ORDER BY revision DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let mut value = match raw {
        Some(raw) => json(&raw)?,
        None => ProactivityPolicy::default(),
    };
    value.policy_version = policy_version(&value, &project_versions(conn)?);
    Ok(value)
}
pub(super) fn current_policy(conn: &Connection) -> CoordinationResult<ProactivityPolicy> {
    policy(conn)
}
fn append_policy(
    conn: &Connection,
    mut value: ProactivityPolicy,
) -> CoordinationResult<ProactivityPolicy> {
    value.revision = value
        .revision
        .checked_add(1)
        .ok_or_else(|| invalid("policy_revision"))?;
    value.policy_version = policy_version(&value, &project_versions(conn)?);
    conn.execute(
        "INSERT INTO proactivity_policy VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            sqlite_i64(value.revision, "policy_revision")?,
            super::store_work::enum_text(&value.mode)?,
            value.policy_version,
            sqlite_i64(value.stall_after_ms, "policy_interval")?,
            value.watchdog_enabled,
            sqlite_i64(value.watchdog_cooldown_ms, "policy_interval")?,
            Utc::now().to_rfc3339(),
            to_json(&value)?
        ],
    )?;
    // 已在途的执行 / Claim 保留；旧待发许可先失效，继续需当前规则复核。
    conn.execute("UPDATE execution_outbox_effects SET state='dropped' WHERE state='pending' AND work_item_id IN (SELECT wi.work_item_id FROM work_items wi JOIN mandates m ON m.mandate_id=wi.mandate_id WHERE m.strength='inferred' AND m.status='active')",[])?;
    conn.execute("UPDATE mandates SET status='revoked',revision=revision+1 WHERE strength='inferred' AND status='active'",[])?;
    if super::store_release::fence_policy_executions(conn, &value.policy_version)? {
        bump_work_revision(conn)?;
    }
    Ok(value)
}
fn cas(policy: &ProactivityPolicy, expected: u64) -> CoordinationResult<()> {
    if policy.revision != expected {
        Err(CoordinationError::WorkRevisionConflict)
    } else {
        Ok(())
    }
}
impl WorkStore {
    pub fn proactivity_policy(&self) -> CoordinationResult<ProactivityPolicy> {
        policy(&self.conn)
    }
    pub fn update_proactivity_policy(
        &mut self,
        command: PolicyUpdateCommand,
    ) -> CoordinationResult<ProactivityPolicy> {
        if !valid_interval(command.stall_after_ms) || !valid_interval(command.watchdog_cooldown_ms)
        {
            return Err(invalid("policy_interval"));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut value = policy(&tx)?;
        cas(&value, command.expected_revision)?;
        value.mode = command.mode;
        value.stall_after_ms = command.stall_after_ms;
        value.watchdog_enabled = command.watchdog_enabled;
        value.watchdog_cooldown_ms = command.watchdog_cooldown_ms;
        let value = append_policy(&tx, value)?;
        tx.commit()?;
        Ok(value)
    }
    pub fn upsert_proactive_rule(
        &mut self,
        mut command: RuleUpdateCommand,
    ) -> CoordinationResult<ProactivityPolicy> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut value = policy(&tx)?;
        cas(&value, command.expected_policy_revision)?;
        let position = value
            .rules
            .iter()
            .position(|r| r.rule_id == command.rule.rule_id);
        match position {
            Some(i) if command.expected_rule_revision == Some(value.rules[i].revision) => {}
            None if command.expected_rule_revision.is_none()
                && value.rules.len() < MAX_PROACTIVE_RULES => {}
            _ => return Err(CoordinationError::WorkRevisionConflict),
        }
        command.rule.revision = command
            .expected_rule_revision
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| invalid("rule_revision"))?;
        command.rule.created_by = "local_user".into();
        command.rule.created_at = Utc::now();
        command.rule.summary =
            clean_metadata(&command.rule.summary, 512).ok_or_else(|| invalid("rule_summary"))?;
        command.rule.rule_hash = rule_hash(&command.rule)?;
        validate_rule(&command.rule)?;
        conn_rule(&tx, &command.rule)?;
        if let Some(i) = position {
            value.rules[i] = command.rule;
        } else {
            value.rules.push(command.rule);
        }
        let value = append_policy(&tx, value)?;
        tx.commit()?;
        Ok(value)
    }
    pub fn disable_proactive_rule(
        &mut self,
        id: String,
        expected_policy: u64,
        expected_rule: u64,
    ) -> CoordinationResult<ProactivityPolicy> {
        let current = self.proactivity_policy()?;
        let mut rule = current
            .rules
            .iter()
            .find(|r| r.rule_id == id)
            .cloned()
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        rule.enabled = false;
        self.upsert_proactive_rule(RuleUpdateCommand {
            expected_policy_revision: expected_policy,
            expected_rule_revision: Some(expected_rule),
            rule,
        })
    }
    pub fn proactive_observations(
        &self,
        limit: usize,
    ) -> CoordinationResult<Vec<ProactiveObservation>> {
        let mut q = self.conn.prepare(
            "SELECT observation_json FROM proactive_observations ORDER BY rowid DESC LIMIT ?1",
        )?;
        let rows = q
            .query_map(params![limit.min(200) as i64], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.iter().map(|s| json(s)).collect()
    }
    pub fn accept_proactive_work(
        &mut self,
        command: ProactiveAcceptCommand,
    ) -> CoordinationResult<ProactiveAcceptReceipt> {
        if command.trigger.source_id != command.source_event.source_id
            || command.goal_identity_hash.len() != 64
        {
            return Err(invalid("proactive_source"));
        }
        let consumed_source = self.find_duplicate(command.source_event.clone())?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some((revision, admission, event)) = &command.external_event {
            let binding =
                read_binding(&tx, &event.source_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
            if binding.revision != *revision {
                return Err(CoordinationError::WorkRevisionConflict);
            }
            let normalized = normalize_external_event(&binding, admission, event.clone())?;
            if normalized.event_fingerprint() != command.source_event.event_fingerprint() {
                return Err(CoordinationError::EventIdentityConflict);
            }
            validate_external_artifacts(&tx, &binding, event)?;
        }
        let identity = stable_hash(&(
            &command.source_event.source_id,
            &command.source_event.source_event_id,
        ));
        // 执行目标与当前规则可能已变化；源事件的耐久身份决定原回执重放，
        // 不能用重新选出的实例创建第二份工作或误改停止后的历史。
        let fingerprint = command.source_event.event_fingerprint();
        if let Some((previous,raw))=tx.query_row("SELECT request_fingerprint,receipt_json FROM proactive_receipts WHERE trigger_identity=?1",params![identity],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?{
            if previous!=fingerprint{return Err(CoordinationError::EventIdentityConflict);}let mut result:ProactiveAcceptReceipt=json(&raw)?;result.duplicate=true;return Ok(result);
        }
        if let Some(original) = consumed_source {
            // 旧事实可能在off/无规则时只做过context接收；新Policy不能赋予旧事件第二次接受权。
            return Ok(ProactiveAcceptReceipt {
                observation: None,
                work_item_id: None,
                work_revision: original.work_revision,
                duplicate: true,
                reason_code: "source_already_consumed".into(),
                execution_scope: None,
            });
        }
        let current = policy(&tx)?;
        cas(&current, command.expected_policy_revision)?;
        let rule = current
            .rules
            .iter()
            .find(|r| r.rule_id == command.rule_id && r.revision == command.rule_revision)
            .cloned();
        let matching = matches!(match_rules(&command.trigger,&current),RuleMatch::Unique{ref rule_id,revision}if rule_id==&command.rule_id&&revision==command.rule_revision);
        let now = Utc::now();
        let mut reason = "mode_off";
        let mut decision = ObservationDecision::Ignored;
        let mut accepted: Option<WorkItem> = None;
        let mut execution_scope = None;
        if current.mode != ProactivityMode::Off {
            reason = if !matching {
                "rule_not_unique"
            } else {
                "would_accept"
            };
            decision = if matching {
                ObservationDecision::WouldAccept
            } else {
                ObservationDecision::Blocked
            };
            if matching {
                let rule = rule.as_ref().ok_or_else(|| invalid("rule_missing"))?;
                let project = read_project_with_conn(&tx, &command.proposal.project_id)?
                    .ok_or(CoordinationError::UnknownProject)?;
                let active:i64=tx.query_row("SELECT COUNT(*) FROM proactive_acceptances pa JOIN work_items wi ON wi.work_item_id=pa.work_item_id WHERE pa.rule_id=?1 AND wi.lifecycle='open'",params![rule.rule_id],|r|r.get(0))?;
                let previous: Option<String> = tx.query_row(
                    "SELECT MAX(accepted_at) FROM proactive_acceptances WHERE rule_id=?1",
                    params![rule.rule_id],
                    |r| r.get(0),
                )?;
                let cooling = previous
                    .as_deref()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|then| {
                        (now - then.with_timezone(&Utc)).num_milliseconds()
                            < rule.cooldown_ms as i64
                    });
                let actions = command
                    .proposal
                    .action_scope
                    .iter()
                    .copied()
                    .filter(|a| rule.action_scope.contains(a))
                    .collect::<Vec<_>>();
                let scope_ok = command.proposal.project_id == command.trigger.project_id
                    && !actions.is_empty()
                    && command
                        .proposal
                        .required_resources
                        .iter()
                        .all(|r| rule.resource_scope.contains(r))
                    && command.proposal.declared_write_scope.iter().all(|s| {
                        !s.contains("..")
                            && !s.starts_with('/')
                            && rule.resource_scope.iter().any(|r| {
                                s == r || s.strip_prefix(r).is_some_and(|v| v.starts_with('/'))
                            })
                    });
                reason = if !command.target_semantics_verified {
                    "missing_target_semantics"
                } else if project.enrollment != ProjectEnrollment::Enrolled {
                    "project_not_enrolled"
                } else if !command.execution_authorized {
                    "execution_grant_required"
                } else if !scope_ok {
                    "rule_scope_blocked"
                } else if active >= i64::from(rule.max_active_work) {
                    "active_limit"
                } else if cooling {
                    "rule_cooldown"
                } else if verify_speculation(
                    rule,
                    &project,
                    command.isolation_proof.as_ref(),
                    &command.protected_roots,
                )
                .is_err()
                {
                    "speculation_blocked"
                } else {
                    "accepted"
                };
                if reason == "accepted" && current.mode == ProactivityMode::Auto {
                    ensure_work_write_allowed(&tx)?;
                    if read_meta_u64(&tx, "task_scheduling_writer_epoch")?
                        != command.expected_writer_epoch
                    {
                        return Err(CoordinationError::WorkRevisionConflict);
                    }
                    execution_scope = Some(SpeculationScope::capture(
                        rule,
                        &project,
                        command.isolation_proof.as_ref(),
                    ));
                    let mandate_id = new_id("mnd");
                    let work_id = new_id("work");
                    let goal_text = if rule.speculation == SpeculationMode::ReadOnly {
                        format!(
                            "[只读任务：不得修改文件或配置] {}",
                            command.proposal.goal_summary
                        )
                    } else {
                        command.proposal.goal_summary.clone()
                    };
                    let goal =
                        clean_metadata(&goal_text, 512).ok_or_else(|| invalid("proactive_goal"))?;
                    let mandate = Mandate {
                        mandate_id: mandate_id.clone(),
                        source_trigger_id: None,
                        plan_id: None,
                        plan_revision: None,
                        approved_plan_hash: None,
                        strength: MandateStrength::Inferred,
                        project_scope: vec![project.project_id.clone()],
                        action_scope: actions.clone(),
                        resource_scope: command.proposal.required_resources.clone(),
                        policy_version: current.policy_version.clone(),
                        matched_rules: vec![format!(
                            "{}:{}:{}",
                            rule.rule_id, rule.revision, rule.rule_hash
                        )],
                        status: MandateStatus::Active,
                        revision: 1,
                        created_at: now,
                    };
                    let item = WorkItem {
                        work_item_id: work_id,
                        owner_device_id: command.owner_device_id.clone(),
                        coordinator_epoch: command.expected_writer_epoch,
                        plan_id: None,
                        plan_revision: None,
                        mode: WorkItemMode::Managed,
                        project_id: Some(project.project_id),
                        parent_id: None,
                        goal_summary: goal.clone(),
                        goal_hash: stable_hash(&goal),
                        acceptance_criteria: rule.acceptance_criteria.clone(),
                        current_acceptance_id: None,
                        mandate_id: Some(mandate_id),
                        inputs: vec![],
                        declared_write_scope: if actions.contains(&ActionScope::Edit) {
                            command.proposal.declared_write_scope.clone()
                        } else {
                            vec![]
                        },
                        required_resources: command.proposal.required_resources.clone(),
                        legacy_evidence: None,
                        lifecycle: WorkLifecycle::Open,
                        outcome: None,
                        waiting_on: WaitingOn::Worker,
                        attention: None,
                        revision: 1,
                        created_at: now,
                        updated_at: now,
                    };
                    if let Some(code) = crate::coordination::work::validate_mandate(&mandate) {
                        return Err(invalid(code));
                    }
                    insert_mandate_tx(&tx, &mandate)?;
                    insert_work_item_tx(&tx, &item)?;
                    let mut target = command.proposal.clone();
                    target.work_item_id = item.work_item_id.clone();
                    target.goal_summary = item.goal_summary.clone();
                    target.acceptance_criteria = item.acceptance_criteria.clone();
                    target.action_scope = actions;
                    target.declared_write_scope = item.declared_write_scope.clone();
                    target.required_resources = item.required_resources.clone();
                    target.target_reason = "proactive_rule_match".into();
                    target.required_capabilities = target
                        .required_capabilities
                        .iter()
                        .map(|s| {
                            clean_metadata(s, 128).ok_or_else(|| invalid("proactive_capability"))
                        })
                        .collect::<CoordinationResult<Vec<_>>>()?;
                    tx.execute(
                        "INSERT INTO work_targets VALUES(?1,?2,?3,?4)",
                        params![
                            item.work_item_id,
                            format!("rule:{}", rule.rule_id),
                            sqlite_i64(rule.revision, "rule_revision")?,
                            to_json(&target)?
                        ],
                    )?;
                    accepted = Some(item);
                } else if reason == "accepted" {
                    reason = "would_accept";
                } else {
                    decision = ObservationDecision::Blocked;
                }
            }
        }
        let mut source = command.source_event.clone();
        source.decision.kind = if accepted.is_some() {
            DecisionKind::Accept
        } else {
            DecisionKind::Ignore
        };
        source.decision.reason_code = reason.into();
        source.decision.policy_version = current.policy_version.clone();
        source.decision.work_refs = accepted.iter().map(|w| w.work_item_id.clone()).collect();
        source.disposition = if accepted.is_some() {
            Disposition::Accepted
        } else {
            Disposition::Evaluated
        };
        source.outbox.clear();
        let event = Self::consume_event_tx(&tx, source)?;
        let observation = if current.mode == ProactivityMode::Off {
            None
        } else {
            let value = ProactiveObservation {
                observation_id: new_id("pobs"),
                trigger_id: event.trigger.trigger_id.clone(),
                rule_id: command.rule_id.clone(),
                rule_revision: command.rule_revision,
                policy_version: current.policy_version.clone(),
                decision,
                reason_code: reason.into(),
                proposed_goal_summary: clean_metadata(&command.proposal.goal_summary, 512),
                created_at: now,
            };
            tx.execute(
                "INSERT INTO proactive_observations VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    value.observation_id,
                    value.trigger_id,
                    value.rule_id,
                    sqlite_i64(value.rule_revision, "rule_revision")?,
                    value.policy_version,
                    to_json(&value)?
                ],
            )?;
            Some(value)
        };
        if let Some(item) = &accepted {
            tx.execute(
                "UPDATE mandates SET source_trigger_id=?1 WHERE mandate_id=?2",
                params![event.trigger.trigger_id, item.mandate_id],
            )?;
            tx.execute(
                "INSERT INTO proactive_acceptances VALUES(?1,?2,?3,?4,?5)",
                params![
                    event.trigger.trigger_id,
                    command.rule_id,
                    sqlite_i64(command.rule_revision, "rule_revision")?,
                    item.work_item_id,
                    now.to_rfc3339()
                ],
            )?;
            for thread in &event.trigger.thread_ids {
                tx.execute(
                    "INSERT INTO subscriptions VALUES(?1,?2,'context',?3)",
                    params![item.work_item_id, thread, now.to_rfc3339()],
                )?;
            }
        }
        let receipt = ProactiveAcceptReceipt {
            observation,
            work_item_id: accepted.map(|w| w.work_item_id),
            work_revision: event.work_revision,
            duplicate: false,
            reason_code: reason.into(),
            execution_scope,
        };
        tx.execute(
            "INSERT INTO proactive_receipts VALUES(?1,?2,?3)",
            params![identity, fingerprint, to_json(&receipt)?],
        )?;
        tx.commit()?;
        Ok(receipt)
    }
}
fn conn_rule(conn: &Connection, rule: &ProactiveRule) -> CoordinationResult<()> {
    conn.execute(
        "INSERT INTO proactive_rules VALUES(?1,?2,?3,?4,?5)",
        params![
            rule.rule_id,
            sqlite_i64(rule.revision, "rule_revision")?,
            rule.enabled,
            rule.rule_hash,
            to_json(rule)?
        ],
    )?;
    Ok(())
}

impl WorkStore {
    pub fn stall_samples(&self) -> CoordinationResult<Vec<StallSample>> {
        let mut q = self
            .conn
            .prepare("SELECT sample_json FROM stall_samples ORDER BY assignment_id LIMIT 512")?;
        let rows = q
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.iter().map(|s| json(s)).collect()
    }
    pub fn stall_sample_views(&self) -> CoordinationResult<Vec<StallSampleView>> {
        let snapshot = self.conn.unchecked_transaction()?;
        let views = self
            .stall_samples()?
            .into_iter()
            .map(|mut sample| {
                let assignment_revision = self
                    .assignment(&sample.assignment_id)?
                    .filter(|assignment| {
                        assignment.agent_instance == sample.instance
                            && assignment.state
                                == crate::coordination::work::AssignmentState::Running
                            && assignment.revision > 0
                    })
                    .map(|assignment| assignment.revision);
                if assignment_revision.is_none() {
                    sample.state = StallState::Unknown;
                }
                Ok(StallSampleView {
                    sample,
                    assignment_revision,
                })
            })
            .collect::<CoordinationResult<Vec<_>>>()?;
        snapshot.commit()?;
        Ok(views)
    }
    pub fn reset_stall_baselines(&mut self) -> CoordinationResult<()> {
        let samples = self.stall_samples()?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for mut sample in samples {
            sample.state = StallState::Unknown;
            sample.revision += 1;
            write_stall(&tx, &sample)?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn update_stall_sample(
        &mut self,
        id: String,
        expected: Option<u64>,
        mut facts: StallFacts,
        now: DateTime<Utc>,
    ) -> CoordinationResult<StallSample> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = read_stall(&tx, &id)?;
        if current.as_ref().map(|s| s.revision) != expected {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let assignment =
            read_assignment_tx(&tx, &id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if assignment.agent_instance != facts.instance {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let item = read_work_item_tx(&tx, &assignment.work_item_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        facts.running &= assignment.state == crate::coordination::work::AssignmentState::Running
            && item.is_open();
        // 只有同一事务中登记的语义事实计数有权推进；传入的屏幕/assignment revision不作证据。
        facts.semantic_progress_revision =
            super::store_progress::semantic_revision(&tx, &item.work_item_id)?;
        facts.waiting_on = item.waiting_on;
        facts.held_claim&=tx.query_row("SELECT COUNT(*) FROM execution_claims WHERE current_assignment_id=?1 AND occupancy='held' AND execution_state!='unknown'",params![id],|r|r.get::<_,i64>(0))?>0;
        let policy = policy(&tx)?;
        let sample = match current {
            Some(old) => detect_stall(&old, &facts, now, policy.stall_after_ms).sample,
            None => {
                let mut baseline = StallSample::baseline(&id, &facts, now);
                if !facts.fresh || !facts.presence_known || !facts.running || !facts.held_claim {
                    baseline.state = StallState::Unknown;
                }
                baseline
            }
        };
        write_stall(&tx, &sample)?;
        tx.commit()?;
        Ok(sample)
    }
    pub fn reserve_watchdog(
        &mut self,
        request: WatchdogRequest,
        now: DateTime<Utc>,
    ) -> CoordinationResult<WatchdogReservation> {
        let _ = (request, now);
        Err(invalid("watchdog_retired"))
    }
    pub fn complete_watchdog(
        &mut self,
        request: WatchdogRequest,
        suggestion: WatchdogSuggestion,
    ) -> CoordinationResult<WatchdogReceipt> {
        let _ = (request, suggestion);
        Err(invalid("watchdog_retired"))
    }
    pub fn cancel_watchdog(
        &mut self,
        request: WatchdogRequest,
    ) -> CoordinationResult<WatchdogReceipt> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut receipt =
            read_watchdog(&tx, &request)?.ok_or_else(|| invalid("watchdog_unknown"))?;
        if receipt.state == "pending" {
            receipt.state = "cancelled".into();
            receipt.result_code = "watchdog_cancelled".into();
            write_watchdog(&tx, &receipt)?;
        }
        tx.commit()?;
        Ok(receipt)
    }
    pub fn watchdog_receipt(
        &self,
        request: WatchdogRequest,
    ) -> CoordinationResult<Option<WatchdogReceipt>> {
        read_watchdog(&self.conn, &request)
    }
    pub fn external_bindings(&self) -> CoordinationResult<Vec<ExternalSourceBinding>> {
        let mut q = self.conn.prepare(
            "SELECT binding_json FROM external_source_bindings ORDER BY source_id LIMIT 64",
        )?;
        let rows = q
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.iter().map(|s| json(s)).collect()
    }
    pub fn upsert_external_binding(
        &mut self,
        mut binding: ExternalSourceBinding,
        expected: Option<u64>,
    ) -> CoordinationResult<ExternalSourceBinding> {
        validate_external_binding(&binding)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let old = read_binding(&tx, &binding.source_id)?;
        if old.as_ref().map(|b| b.revision) != expected {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        if read_project_with_conn(&tx, &binding.project_id)?.is_none() {
            return Err(CoordinationError::UnknownProject);
        }
        let count: i64 =
            tx.query_row("SELECT COUNT(*) FROM external_source_bindings", [], |r| {
                r.get(0)
            })?;
        if old.is_none() && count >= 64 {
            return Err(invalid("external_binding_limit"));
        }
        binding.revision = expected
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| invalid("external_binding_revision"))?;
        binding.created_at = old.map(|b| b.created_at).unwrap_or_else(Utc::now);
        tx.execute("INSERT INTO external_source_bindings VALUES(?1,?2,?3) ON CONFLICT(source_id) DO UPDATE SET revision=excluded.revision,binding_json=excluded.binding_json",params![binding.source_id,sqlite_i64(binding.revision,"binding_revision")?,to_json(&binding)?])?;
        tx.commit()?;
        Ok(binding)
    }
    pub fn disable_external_binding(
        &mut self,
        id: String,
        expected: u64,
    ) -> CoordinationResult<ExternalSourceBinding> {
        let mut binding =
            read_binding(&self.conn, &id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        binding.enabled = false;
        self.upsert_external_binding(binding, Some(expected))
    }
    pub fn import_external_event(
        &mut self,
        expected: u64,
        admission: ExternalAdmission,
        event: ExternalCoordinationEvent,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let binding =
            read_binding(&tx, &event.source_id)?.ok_or(CoordinationError::UnknownWorkEntity)?;
        if binding.revision != expected {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        validate_external_artifacts(&tx, &binding, &event)?;
        let command = normalize_external_event(&binding, &admission, event)?;
        let receipt = Self::consume_event_tx(&tx, command)?;
        tx.commit()?;
        Ok(receipt)
    }
    /// 只接收壳层采集的真实语义事件；同Source既有回执先于新Policy复验，不能observe→auto重放。
    pub fn accept_local_proactively(
        &mut self,
        mut source: ConsumeEventCommand,
        trigger: ProactiveTrigger,
        owner: String,
        target: Option<crate::coordination::model::AgentInstanceKey>,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        if let Some(previous) = self.find_duplicate(source.clone())? {
            return Ok(previous);
        }
        let current = self.proactivity_policy()?;
        let rule = match match_rules(&trigger, &current) {
            RuleMatch::Unique { rule_id, revision } => current
                .rules
                .iter()
                .find(|r| r.rule_id == rule_id && r.revision == revision)
                .cloned(),
            _ => None,
        };
        let latest_policy_at: Option<String> = self
            .conn
            .query_row(
                "SELECT created_at FROM proactivity_policy ORDER BY revision DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let predates_policy = latest_policy_at
            .as_deref()
            .and_then(|v| DateTime::parse_from_rfc3339(v).ok())
            .is_some_and(|at| source.observed_at < at.with_timezone(&Utc));
        if !trigger.verified_local_source
            || current.mode == ProactivityMode::Off
            || rule.is_none()
            || predates_policy
        {
            source.outbox.clear();
            source.decision.kind = DecisionKind::Ignore;
            source.decision.policy_version = current.policy_version;
            source.decision.reason_code = if predates_policy {
                "local_event_precedes_policy"
            } else {
                "local_observation_only"
            }
            .into();
            source.disposition = Disposition::Evaluated;
            return self.consume_event(source);
        }
        let rule = rule.unwrap();
        let project = read_project_with_conn(&self.conn, &trigger.project_id)?
            .ok_or(CoordinationError::UnknownProject)?;
        let persistent_grant = target
            .as_ref()
            .map(|instance| {
                super::read_grant_with_conn(&self.conn, &project.project_id, &instance.agent_id)
            })
            .transpose()?
            .flatten()
            .is_some();
        let authorized = project.device_id == owner
            && persistent_grant
            && target.as_ref().is_some_and(|instance| {
                instance.has_required_identity() && instance.device_id == owner
            });
        let target = target.filter(|_| authorized);
        let protected = self
            .list_projects()?
            .into_iter()
            .filter(|p| p.project_id != project.project_id)
            .map(|p| ExecutionRoot {
                device_id: p.device_id,
                canonical_root: p.canonical_root.into(),
            })
            .collect::<Vec<_>>();
        let proof = if rule.speculation == SpeculationMode::IsolatedWorktree {
            crate::coordination::speculation::prove_isolated_worktree(&project, &protected).ok()
        } else {
            None
        };
        let proposal = fixed_rule_proposal(&rule, project.project_id, target);
        let original = source.clone();
        let snapshot = self.scheduling_authority()?;
        self.accept_proactive_work(ProactiveAcceptCommand {
            source_event: source,
            trigger,
            expected_policy_revision: current.revision,
            rule_id: rule.rule_id.clone(),
            rule_revision: rule.revision,
            goal_identity_hash: stable_hash(&(&rule.rule_id, &rule.summary)),
            proposal,
            owner_device_id: owner,
            expected_writer_epoch: snapshot.writer_epoch,
            execution_authorized: authorized,
            target_semantics_verified: true,
            isolation_proof: proof,
            protected_roots: protected,
            external_event: None,
        })?;
        self.find_duplicate(original)?
            .ok_or(CoordinationError::SourceEventUnavailable)
    }

    pub fn import_external_proactively(
        &mut self,
        expected: u64,
        admission: ExternalAdmission,
        event: ExternalCoordinationEvent,
        owner: String,
        authorized: bool,
        target: Option<crate::coordination::model::AgentInstanceKey>,
        proof: Option<IsolationProof>,
        protected: Vec<ExecutionRoot>,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        let current = self.proactivity_policy()?;
        let binding = read_binding(&self.conn, &event.source_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if binding.revision != expected {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        let source = normalize_external_event(&binding, &admission, event.clone())?;
        if let Some(original) = self.find_duplicate(source.clone())? {
            return Ok(original);
        }
        let trigger = ProactiveTrigger {
            source_id: source.source_id.clone(),
            trigger_class: event.kind,
            project_id: event.project_id.clone(),
            verified_local_source: false,
            verified_external_source: true,
        };
        if current.mode == ProactivityMode::Off || current.rules.is_empty() {
            return self.import_external_event(expected, admission, event);
        }
        let rule = match match_rules(&trigger, &current) {
            RuleMatch::Unique { rule_id, revision } => current
                .rules
                .iter()
                .find(|r| r.rule_id == rule_id && r.revision == revision)
                .cloned(),
            _ => None,
        };
        let Some(rule) = rule else {
            return self.import_external_event(expected, admission, event);
        };
        // 目标使用本机用户书面规则中明确写下的固定目标，而不是 Bot 消息正文。
        let proposal = fixed_rule_proposal(&rule, event.project_id.clone(), target);
        let original = source.clone();
        let snapshot = self.scheduling_authority()?;
        self.accept_proactive_work(ProactiveAcceptCommand {
            source_event: source,
            trigger,
            expected_policy_revision: current.revision,
            rule_id: rule.rule_id.clone(),
            rule_revision: rule.revision,
            goal_identity_hash: stable_hash(&(&rule.rule_id, &rule.summary)),
            proposal,
            owner_device_id: owner,
            expected_writer_epoch: snapshot.writer_epoch,
            execution_authorized: authorized,
            target_semantics_verified: true,
            isolation_proof: proof,
            protected_roots: protected,
            external_event: Some((expected, admission, event)),
        })?;
        self.find_duplicate(original)?
            .ok_or(CoordinationError::SourceEventUnavailable)
    }
}
fn validate_external_artifacts(
    conn: &Connection,
    binding: &ExternalSourceBinding,
    event: &ExternalCoordinationEvent,
) -> CoordinationResult<()> {
    for artifact in &event.artifact_refs {
        let persisted = super::store_work::read_artifact_tx(conn, &artifact.artifact_id)?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if persisted.project_id != binding.project_id
            || persisted.revision != artifact.revision
            || persisted.content_hash != artifact.content_hash
            || persisted.kind != artifact.kind
            || persisted.logical_name != artifact.logical_name
        {
            return Err(invalid("external_artifact_scope"));
        }
    }
    Ok(())
}
fn read_stall(conn: &Connection, id: &str) -> CoordinationResult<Option<StallSample>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT sample_json FROM stall_samples WHERE assignment_id=?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    value.map(|s| json(&s)).transpose()
}
fn write_stall(conn: &Connection, sample: &StallSample) -> CoordinationResult<()> {
    conn.execute("INSERT INTO stall_samples VALUES(?1,?2) ON CONFLICT(assignment_id) DO UPDATE SET sample_json=excluded.sample_json",params![sample.assignment_id,to_json(sample)?])?;
    Ok(())
}
fn read_binding(conn: &Connection, id: &str) -> CoordinationResult<Option<ExternalSourceBinding>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT binding_json FROM external_source_bindings WHERE source_id=?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    value.map(|s| json(&s)).transpose()
}
fn read_watchdog(
    conn: &Connection,
    request: &WatchdogRequest,
) -> CoordinationResult<Option<WatchdogReceipt>> {
    let value:Option<String>=conn.query_row("SELECT receipt_json FROM watchdog_receipts WHERE assignment_id=?1 AND stall_epoch=?2 AND policy_version=?3",params![request.assignment_id,sqlite_i64(request.stall_epoch,"stall_epoch")?,request.policy_version],|r|r.get(0)).optional()?;
    let receipt = value.map(|s| json::<WatchdogReceipt>(&s)).transpose()?;
    if receipt
        .as_ref()
        .is_some_and(|value| value.request != *request)
    {
        return Err(CoordinationError::WorkRevisionConflict);
    }
    Ok(receipt)
}
fn write_watchdog(conn: &Connection, receipt: &WatchdogReceipt) -> CoordinationResult<()> {
    conn.execute("INSERT INTO watchdog_receipts VALUES(?1,?2,?3,?4) ON CONFLICT(assignment_id,stall_epoch,policy_version) DO UPDATE SET receipt_json=excluded.receipt_json",params![receipt.request.assignment_id,sqlite_i64(receipt.request.stall_epoch,"stall_epoch")?,receipt.request.policy_version,to_json(receipt)?])?;
    Ok(())
}
/// 撤销旧待处理回执的发布权，不改变策略版本、工作 revision 或 Claim。
pub(super) fn retire_watchdogs(conn: &mut Connection) -> CoordinationResult<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut malformed = false;
    {
        use rusqlite::types::ValueRef::{Blob, Integer};
        // octet_length 直接取列长度，SQLite 可用记录元数据拒绝大字段。
        // 合格文本才转为原始字节，由 Rust 逐行核验 UTF-8、JSON 与身份列。
        let mut query = tx.prepare(
            "SELECT rowid,
                    CASE WHEN typeof(assignment_id) = 'text' AND octet_length(assignment_id) <= 65536
                         THEN CAST(assignment_id AS BLOB) END,
                    CASE WHEN typeof(stall_epoch) = 'integer' THEN stall_epoch END,
                    CASE WHEN typeof(policy_version) = 'text' AND octet_length(policy_version) <= 65536
                         THEN CAST(policy_version AS BLOB) END,
                    CASE WHEN typeof(receipt_json) = 'text' AND octet_length(receipt_json) <= 65536
                         THEN CAST(receipt_json AS BLOB) END
             FROM watchdog_receipts
             WHERE rowid >= ?1
             ORDER BY rowid LIMIT 64",
        )?;
        let mut update =
            tx.prepare("UPDATE watchdog_receipts SET receipt_json = ?1 WHERE rowid = ?2")?;
        // 首批包含最小 rowid。读到最大 rowid 或空批次即结束。
        let mut start = Some(i64::MIN);
        while let Some(first_rowid) = start.take() {
            let mut rows = query.query([first_rowid])?;
            while let Some(row) = rows.next()? {
                let rowid: i64 = row.get(0)?;
                start = rowid.checked_add(1);
                let (Blob(assignment), Integer(epoch), Blob(policy), Blob(raw)) = (
                    row.get_ref(1)?,
                    row.get_ref(2)?,
                    row.get_ref(3)?,
                    row.get_ref(4)?,
                ) else {
                    malformed = true;
                    continue;
                };
                let Some(mut receipt) = std::str::from_utf8(raw)
                    .ok()
                    .and_then(|text| serde_json::from_str::<WatchdogReceipt>(text).ok())
                else {
                    malformed = true;
                    continue;
                };
                if assignment != receipt.request.assignment_id.as_bytes()
                    || u64::try_from(epoch).ok() != Some(receipt.request.stall_epoch)
                    || policy != receipt.request.policy_version.as_bytes()
                {
                    malformed = true;
                    continue;
                }
                if receipt.state == "pending" {
                    receipt.state = "cancelled".into();
                    receipt.result_code = "watchdog_cancelled".into();
                    update.execute(params![to_json(&receipt)?, rowid])?;
                }
            }
        }
    }
    tx.commit()?;
    if malformed {
        eprintln!("[coordination] retired_watchdog_history_malformed");
    }
    Ok(())
}

impl WorkStoreHandle {
    pub async fn accept_local_proactively(
        &self,
        source: ConsumeEventCommand,
        trigger: ProactiveTrigger,
        owner: String,
        target: Option<crate::coordination::model::AgentInstanceKey>,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        self.access(move |store| store.accept_local_proactively(source, trigger, owner, target))
            .await
    }
}

impl WorkStoreHandle {
    pub async fn proactivity_policy(&self) -> CoordinationResult<ProactivityPolicy> {
        self.access(|s| s.proactivity_policy()).await
    }
    pub async fn update_proactivity_policy(
        &self,
        c: PolicyUpdateCommand,
    ) -> CoordinationResult<ProactivityPolicy> {
        self.access(move |s| s.update_proactivity_policy(c)).await
    }
    pub async fn upsert_proactive_rule(
        &self,
        c: RuleUpdateCommand,
    ) -> CoordinationResult<ProactivityPolicy> {
        self.access(move |s| s.upsert_proactive_rule(c)).await
    }
    pub async fn disable_proactive_rule(
        &self,
        id: String,
        policy: u64,
        rule: u64,
    ) -> CoordinationResult<ProactivityPolicy> {
        self.access(move |s| s.disable_proactive_rule(id, policy, rule))
            .await
    }
    pub async fn proactive_observations(
        &self,
        limit: usize,
    ) -> CoordinationResult<Vec<ProactiveObservation>> {
        self.access(move |s| s.proactive_observations(limit)).await
    }
    pub async fn accept_proactive_work(
        &self,
        c: ProactiveAcceptCommand,
    ) -> CoordinationResult<ProactiveAcceptReceipt> {
        self.access(move |s| s.accept_proactive_work(c)).await
    }
    pub async fn reset_stall_baselines(&self) -> CoordinationResult<()> {
        self.access(|s| s.reset_stall_baselines()).await
    }
    pub async fn stall_samples(&self) -> CoordinationResult<Vec<StallSample>> {
        self.access(|s| s.stall_samples()).await
    }
    pub async fn stall_sample_views(&self) -> CoordinationResult<Vec<StallSampleView>> {
        self.access(|s| s.stall_sample_views()).await
    }
    pub async fn update_stall_sample(
        &self,
        id: String,
        rev: Option<u64>,
        facts: StallFacts,
        now: DateTime<Utc>,
    ) -> CoordinationResult<StallSample> {
        self.access(move |s| s.update_stall_sample(id, rev, facts, now))
            .await
    }
    pub async fn reserve_watchdog(
        &self,
        r: WatchdogRequest,
        now: DateTime<Utc>,
    ) -> CoordinationResult<WatchdogReservation> {
        self.access(move |s| s.reserve_watchdog(r, now)).await
    }
    pub async fn complete_watchdog(
        &self,
        r: WatchdogRequest,
        v: WatchdogSuggestion,
    ) -> CoordinationResult<WatchdogReceipt> {
        self.access(move |s| s.complete_watchdog(r, v)).await
    }
    pub async fn cancel_watchdog(&self, r: WatchdogRequest) -> CoordinationResult<WatchdogReceipt> {
        self.access(move |s| s.cancel_watchdog(r)).await
    }
    pub async fn watchdog_receipt(
        &self,
        r: WatchdogRequest,
    ) -> CoordinationResult<Option<WatchdogReceipt>> {
        self.access(move |s| s.watchdog_receipt(r)).await
    }
    pub async fn external_bindings(&self) -> CoordinationResult<Vec<ExternalSourceBinding>> {
        self.access(|s| s.external_bindings()).await
    }
    pub async fn upsert_external_binding(
        &self,
        b: ExternalSourceBinding,
        r: Option<u64>,
    ) -> CoordinationResult<ExternalSourceBinding> {
        self.access(move |s| s.upsert_external_binding(b, r)).await
    }
    pub async fn disable_external_binding(
        &self,
        id: String,
        r: u64,
    ) -> CoordinationResult<ExternalSourceBinding> {
        self.access(move |s| s.disable_external_binding(id, r))
            .await
    }
    pub async fn import_external_event(
        &self,
        r: u64,
        a: ExternalAdmission,
        e: ExternalCoordinationEvent,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        self.access(move |s| s.import_external_event(r, a, e)).await
    }
    pub async fn import_external_proactively(
        &self,
        r: u64,
        a: ExternalAdmission,
        e: ExternalCoordinationEvent,
        owner: String,
        authorized: bool,
        target: Option<crate::coordination::model::AgentInstanceKey>,
        proof: Option<IsolationProof>,
        protected: Vec<ExecutionRoot>,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        self.access(move |s| {
            s.import_external_proactively(r, a, e, owner, authorized, target, proof, protected)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::capabilities::ProjectAccessGrant;
    use crate::coordination::model::{Project, ProjectKind};
    use crate::coordination::source::{Actor, ActorKind, DecisionInput, Trust};
    fn setup() -> WorkStore {
        let mut store = WorkStore::initialize(Connection::open_in_memory().unwrap()).unwrap();
        store
            .ensure_project(
                Project {
                    project_id: "project-1".into(),
                    device_id: "device-a".into(),
                    canonical_root: "/work/project".into(),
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
            .set_project_access(
                1,
                None,
                ProjectAccessGrant {
                    project_id: "project-1".into(),
                    agent_id: "kimi-code".into(),
                    include_user_config: false,
                    user_roots: vec![],
                    extra_roots: vec![],
                    granted_at: Utc::now(),
                    revision: 1,
                },
            )
            .unwrap();
        store
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .unwrap();
        store.cutover_complete(1).unwrap();
        store
    }
    fn add_rule(store: &mut WorkStore) -> ProactivityPolicy {
        store
            .upsert_proactive_rule(RuleUpdateCommand {
                expected_policy_revision: 0,
                expected_rule_revision: None,
                rule: crate::coordination::proactivity::tests::rule(),
            })
            .unwrap()
    }
    fn command(policy: &ProactivityPolicy, id: &str) -> ProactiveAcceptCommand {
        let source = ConsumeEventCommand {
            source_id: "pty:local".into(),
            source_event_id: id.into(),
            cursor_sequence: None,
            thread_ids: vec!["thread-1".into()],
            actor: Actor {
                kind: ActorKind::Agent,
                id: Some("kimi-code".into()),
            },
            trust: Trust::LocalObserved,
            payload_ref: format!("fact:{id}"),
            observed_at: Utc::now(),
            disposition: Disposition::Evaluated,
            decision: DecisionInput {
                kind: DecisionKind::Ignore,
                reason_code: "progress".into(),
                policy_version: policy.policy_version.clone(),
                work_refs: vec![],
            },
            outbox: vec![],
        };
        ProactiveAcceptCommand {
            source_event: source,
            trigger: crate::coordination::proactivity::tests::trigger(),
            expected_policy_revision: policy.revision,
            rule_id: "rule-1".into(),
            rule_revision: 1,
            proposal: PlanNode {
                work_item_id: "suggested-id".into(),
                project_id: "project-1".into(),
                goal_summary: "核对项目证据".into(),
                acceptance_criteria: policy.rules[0].acceptance_criteria.clone(),
                target: None,
                required_capabilities: vec![],
                declared_write_scope: vec![],
                required_resources: vec![],
                action_scope: vec![ActionScope::Read, ActionScope::Dispatch],
                target_reason: "rule".into(),
            },
            goal_identity_hash: "a".repeat(64),
            owner_device_id: "device-a".into(),
            expected_writer_epoch: 1,
            execution_authorized: true,
            target_semantics_verified: true,
            isolation_proof: None,
            protected_roots: vec![],
            external_event: None,
        }
    }
    #[test]
    fn metadata_only_discovery_preserves_policy_and_active_work_but_grant_changes_fence() {
        let mut store = setup();
        let initial = add_rule(&mut store);
        let before = store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: initial.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let accepted = store
            .accept_proactive_work(command(&before, "metadata-discovery"))
            .unwrap();
        assert_eq!(accepted.reason_code, "accepted");
        let inferred = store
            .work_item(accepted.work_item_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        let mut explicit = inferred.clone();
        explicit.work_item_id = "wi_explicit".into();
        explicit.mandate_id = Some("mnd_explicit".into());
        let mut mandate = store
            .mandate(inferred.mandate_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        mandate.mandate_id = "mnd_explicit".into();
        mandate.strength = MandateStrength::Explicit;
        mandate.matched_rules.clear();
        store.accept_work(&mandate, &explicit).unwrap();
        store
            .ensure_project(
                Project {
                    project_id: "unrelated".into(),
                    device_id: "device-a".into(),
                    canonical_root: "/work/unrelated".into(),
                    kind: ProjectKind::Directory,
                    parent_id: None,
                    aliases: vec![],
                    enrollment: ProjectEnrollment::MetadataOnly,
                    revision: 1,
                },
                None,
            )
            .unwrap();
        store.pending_execution_cancellations().unwrap();
        for item in [&inferred, &explicit] {
            let current = store.work_item(&item.work_item_id).unwrap().unwrap();
            assert_eq!(
                current.waiting_on, item.waiting_on,
                "metadata discovery must not fence {:?} work",
                current.mandate_id
            );
            assert_eq!(current.attention, item.attention);
        }
        let after = store.proactivity_policy().unwrap();
        assert_eq!(after.revision, before.revision);
        assert_eq!(after.policy_version, before.policy_version);

        let project = store.project("project-1").unwrap().unwrap();
        let mut grant = store
            .project_access_grant("project-1", "kimi-code")
            .unwrap()
            .unwrap();
        let revision = grant.revision;
        grant.include_user_config = true;
        store
            .set_project_access(project.revision, Some(revision), grant)
            .unwrap();
        assert_ne!(
            store.proactivity_policy().unwrap().policy_version,
            before.policy_version
        );
        store.pending_execution_cancellations().unwrap();
        for item in [&inferred, &explicit] {
            let current = store.work_item(&item.work_item_id).unwrap().unwrap();
            assert_eq!(
                current.waiting_on,
                WaitingOn::Person,
                "real authorization changes still fence stale work"
            );
            assert!(current.attention.is_some());
        }
    }

    fn isolated_dispatch() -> (
        tempfile::TempDir,
        WorkStore,
        crate::coordination::outbox::ExecutionOutboxEffect,
        std::path::PathBuf,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let root = base.join("work");
        let gitdir = base.join("repo/.git/worktrees/work");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(root.join(".git"), format!("gitdir: {}", gitdir.display())).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..").unwrap();
        std::fs::write(gitdir.join("gitdir"), root.join(".git").to_str().unwrap()).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/work").unwrap();
        let mut store = setup();
        store
            .conn
            .execute(
                "UPDATE projects SET canonical_root=?1 WHERE project_id='project-1'",
                params![root.to_str().unwrap()],
            )
            .unwrap();
        let mut rule = crate::coordination::proactivity::tests::rule();
        rule.speculation = SpeculationMode::IsolatedWorktree;
        rule.action_scope = vec![ActionScope::Edit, ActionScope::Dispatch];
        let initial = store
            .upsert_proactive_rule(RuleUpdateCommand {
                expected_policy_revision: 0,
                expected_rule_revision: None,
                rule,
            })
            .unwrap();
        let policy = store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: initial.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let project = store.project("project-1").unwrap().unwrap();
        let mut request = command(&policy, "isolated");
        request.proposal.action_scope = vec![ActionScope::Edit, ActionScope::Dispatch];
        request.proposal.declared_write_scope = vec!["src".into()];
        request.isolation_proof =
            Some(crate::coordination::speculation::prove_isolated_worktree(&project, &[]).unwrap());
        let accepted = store.accept_proactive_work(request).unwrap();
        assert_eq!(accepted.reason_code, "accepted");
        let item = store
            .work_item(accepted.work_item_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        let mut dispatch = super::super::store_dispatch::tests::command(&item, false);
        dispatch.begin.agent_instance.agent_id = "kimi-code".into();
        dispatch.target = Some(
            super::super::store_execution::ReservationTarget::from_instance(
                &dispatch.begin.agent_instance,
                true,
                false,
            ),
        );
        store.dispatch(&dispatch).unwrap();
        let effect = store
            .list_execution_effects(Some(&item.work_item_id))
            .unwrap()
            .into_iter()
            .find(|e| e.kind.is_actual_write())
            .unwrap();
        let effect = store.claim_execution_effect(&effect.effect_id).unwrap();
        (directory, store, effect, gitdir)
    }
    fn gate_facts() -> crate::coordination::outbox::ExecutionGateFacts {
        crate::coordination::outbox::ExecutionGateFacts {
            coding_enabled: true,
            tab_grant_valid: true,
            capabilities_valid: true,
            target_alive: true,
            target_generation: Some("1:1".into()),
        }
    }
    #[test]
    fn isolation_is_rechecked_at_every_machine_write_checkpoint() {
        use crate::coordination::outbox::ExecutionGateCheckpoint::*;
        for sealed in [false, true] {
            for checkpoint in [QueueHead, PaneBound, BodyWrite, SubmitWrite] {
                let (_dir, mut store, effect, gitdir) = isolated_dispatch();
                let check = |store: &mut WorkStore| {
                    if sealed {
                        store
                            .with_gate_receipt(|view| {
                                view.check_execution_gate(
                                    &effect.effect_id,
                                    checkpoint,
                                    &gate_facts(),
                                )
                            })
                            .map(|_| ())
                    } else {
                        store.check_execution_gate(&effect.effect_id, checkpoint, &gate_facts())
                    }
                };
                check(&mut store).unwrap();
                std::fs::write(gitdir.join("gitdir"), "/no-longer-the-original-worktree").unwrap();
                assert!(
                    check(&mut store).is_err(),
                    "stale worktree proof must deny {checkpoint:?}, sealed={sealed}"
                );
                let claim = store
                    .execution_claim(effect.claim_id.as_deref().unwrap())
                    .unwrap()
                    .unwrap();
                assert!(
                    claim.is_held(),
                    "scope mismatch cannot fabricate process termination"
                );
                assert_eq!(
                    claim.execution_state,
                    crate::coordination::execution::ClaimExecutionState::StopRequested,
                    "rejected sealed permission must commit its complete scope fence"
                );
            }
        }
    }
    #[test]
    fn actual_cwd_subdirectory_is_allowed_but_escape_fences_original_claim() {
        let (dir, store, effect, _gitdir) = isolated_dispatch();
        let assignment = store
            .assignment(effect.assignment_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        let root = store.project("project-1").unwrap().unwrap().canonical_root;
        assert!(store
            .check_actual_execution_root(&effect.effect_id, &assignment.agent_instance, None)
            .is_err());
        let original = store
            .execution_claim(effect.claim_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            original.execution_state,
            crate::coordination::execution::ClaimExecutionState::Reserved,
            "missing cwd is unknown, not fabricated scope-violation evidence"
        );
        let sub = std::path::Path::new(&root).join("src");
        assert!(store
            .check_actual_execution_root(
                &effect.effect_id,
                &assignment.agent_instance,
                sub.to_str()
            )
            .is_ok());
        assert_eq!(
            store
                .reconcile_speculative_roots(vec![(
                    assignment.agent_instance.clone(),
                    dir.path().to_str().map(str::to_owned)
                )])
                .unwrap(),
            1,
            "watcher and pre-reserve sync use the same durable fence after actual cwd escape"
        );
        let claim = store
            .execution_claim(effect.claim_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert!(claim.is_held());
        assert_eq!(
            claim.execution_state,
            crate::coordination::execution::ClaimExecutionState::StopRequested
        );
    }
    #[test]
    fn actual_scope_violation_invalidates_downstream() {
        use crate::coordination::outbox::ExecutionGateCheckpoint;
        use crate::coordination::work::{AcceptanceRecord, AcceptanceStatus};
        use crate::coordination::work_graph::{
            BindingState, DependencyBinding, DependencySpec, ResolutionPolicy,
        };
        let (_dir, mut store, effect, gitdir) = isolated_dispatch();
        let item = store.work_item(&effect.work_item_id).unwrap().unwrap();
        let mut downstream = item.clone();
        downstream.work_item_id = "downstream-1".into();
        downstream.mandate_id = Some("mandate-downstream".into());
        downstream.revision = 1;
        let mut mandate = store
            .mandate(item.mandate_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        mandate.mandate_id = "mandate-downstream".into();
        mandate.strength = MandateStrength::Explicit;
        mandate.matched_rules.clear();
        store.accept_work(&mandate, &downstream).unwrap();
        let acceptance = store
            .insert_acceptance(&AcceptanceRecord {
                acceptance_id: "acceptance-upstream".into(),
                work_item_id: item.work_item_id.clone(),
                generation: 1,
                plan_revision: None,
                criteria_hash: item.criteria_hash(),
                artifacts: vec![],
                evidence_refs: vec![],
                status: AcceptanceStatus::Valid,
                created_at: Utc::now(),
                withdrawn_at: None,
                withdrawal_reason: None,
                revision: 1,
            })
            .unwrap();
        let spec = DependencySpec {
            dependency_id: "dependency-1".into(),
            plan_revision: 1,
            upstream_work_item_id: item.work_item_id.clone(),
            downstream_work_item_id: downstream.work_item_id.clone(),
            acceptance_criteria_hash: item.criteria_hash(),
            artifact_selector: None,
            resolution_policy: ResolutionPolicy::FirstValidOnly,
        };
        let binding = DependencyBinding::unresolved(&spec);
        store
            .conn
            .execute(
                "INSERT INTO dependency_specs VALUES('dependency-1','plan-fixture',1,?1,?2,?3)",
                params![
                    item.work_item_id,
                    downstream.work_item_id,
                    to_json(&spec).unwrap()
                ],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO dependency_bindings VALUES('dependency-1',1,'unresolved',?1)",
                params![to_json(&binding).unwrap()],
            )
            .unwrap();
        store
            .resolve_dependencies(&downstream.work_item_id, 1)
            .unwrap();
        assert_eq!(
            store
                .work_dependencies(&downstream.work_item_id)
                .unwrap()
                .bindings[0]
                .state,
            BindingState::Resolved
        );
        std::fs::write(gitdir.join("gitdir"), "/wrong-worktree").unwrap();
        assert!(store
            .check_execution_gate(
                &effect.effect_id,
                ExecutionGateCheckpoint::BodyWrite,
                &gate_facts()
            )
            .is_err());
        assert_eq!(
            store
                .acceptance(&acceptance.acceptance_id)
                .unwrap()
                .unwrap()
                .status,
            AcceptanceStatus::Withdrawn
        );
        assert_eq!(
            store
                .work_dependencies(&downstream.work_item_id)
                .unwrap()
                .bindings[0]
                .state,
            BindingState::Invalidated
        );
        assert_eq!(
            store
                .work_item(&downstream.work_item_id)
                .unwrap()
                .unwrap()
                .waiting_on,
            WaitingOn::Dependency
        );
    }
    #[test]
    fn defaults_cas_and_rule_history_are_durable_without_changing_authority() {
        let mut store = setup();
        let before = store.scheduling_authority().unwrap();
        let work_rev = store.work_revision().unwrap();
        let default = store.proactivity_policy().unwrap();
        assert_eq!(default.mode, ProactivityMode::Observe);
        assert!(!default.watchdog_enabled);
        let policy = add_rule(&mut store);
        assert_eq!(policy.revision, 1);
        assert!(store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: 0,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000
            })
            .is_err());
        let disabled = store.disable_proactive_rule("rule-1".into(), 1, 1).unwrap();
        assert!(!disabled.rules[0].enabled);
        assert_eq!(disabled.rules[0].revision, 2);
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM proactive_rules", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(store.scheduling_authority().unwrap(), before);
        assert_eq!(store.work_revision().unwrap(), work_rev);
    }
    #[test]
    fn observe_creates_no_work_and_replay_is_idempotent() {
        let mut store = setup();
        let policy = add_rule(&mut store);
        let command = command(&policy, "observe");
        let first = store.accept_proactive_work(command.clone()).unwrap();
        assert_eq!(first.reason_code, "would_accept");
        assert!(first.work_item_id.is_none());
        assert!(store.list_work_items(10).unwrap().is_empty());
        assert!(store.read_outbox().unwrap().is_empty());
        let repeated = store.accept_proactive_work(command).unwrap();
        assert!(repeated.duplicate);
        assert_eq!(store.proactive_observations(10).unwrap().len(), 1);
    }
    #[test]
    fn local_observe_receipt_policy_boundary_and_missing_grant_never_replay_as_auto_work() {
        let mut store = setup();
        let observe = add_rule(&mut store);
        let request = command(&observe, "local-observed");
        let old_at = request.source_event.observed_at;
        let target = crate::coordination::model::AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "kimi-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        store
            .accept_local_proactively(
                request.source_event.clone(),
                request.trigger.clone(),
                "device-a".into(),
                Some(target.clone()),
            )
            .unwrap();
        assert!(store.list_work_items(10).unwrap().is_empty());
        let auto = store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: observe.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let repeated = store
            .accept_local_proactively(
                request.source_event,
                request.trigger,
                "device-a".into(),
                Some(target.clone()),
            )
            .unwrap();
        assert!(repeated.duplicate);
        let mut old = command(&auto, "buffered-before-auto");
        old.source_event.observed_at = old_at;
        store
            .accept_local_proactively(
                old.source_event,
                old.trigger,
                "device-a".into(),
                Some(target.clone()),
            )
            .unwrap();
        let fresh = command(&auto, "no-current-grant");
        store
            .accept_local_proactively(fresh.source_event, fresh.trigger, "device-a".into(), None)
            .unwrap();
        let mut target_without_project_grant = target;
        target_without_project_grant.agent_id = "claude-code".into();
        let no_project_grant = command(&auto, "target-grant-revoked");
        store
            .accept_local_proactively(
                no_project_grant.source_event,
                no_project_grant.trigger,
                "device-a".into(),
                Some(target_without_project_grant),
            )
            .unwrap();
        assert!(store.list_work_items(10).unwrap().is_empty());
        assert!(store.list_execution_effects(None).unwrap().is_empty());
        assert!(store
            .proactive_observations(10)
            .unwrap()
            .iter()
            .any(|o| o.reason_code == "execution_grant_required"));
    }

    #[test]
    fn ui_uuid_rule_accepts_a_valid_mandate_and_generates_execution_payload() {
        let mut store = setup();
        let mut rule = crate::coordination::proactivity::tests::rule();
        rule.rule_id = "rule_a1714a7b-6c54-418e-a31c-4b97c9c0ec53".into();
        let initial = store
            .upsert_proactive_rule(RuleUpdateCommand {
                expected_policy_revision: 0,
                expected_rule_revision: None,
                rule,
            })
            .unwrap();
        let policy = store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: initial.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let mut request = command(&policy, "ui-rule-uuid");
        request.rule_id = policy.rules[0].rule_id.clone();
        let accepted = store.accept_proactive_work(request).unwrap();
        assert_eq!(accepted.reason_code, "accepted");
        let item = store
            .work_item(accepted.work_item_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        let mandate = store
            .mandate(item.mandate_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            crate::coordination::work::validate_mandate(&mandate),
            None,
            "a persisted inferred Mandate must satisfy the same validator as explicit work"
        );
        let body = store
            .execution_payload(&item.work_item_id, item.revision, None)
            .unwrap();
        let payload: crate::coordination::payload::InferredExecutionPayload =
            serde_json::from_str(&body).unwrap();
        assert_eq!(payload.provenance.rule_id, policy.rules[0].rule_id);
        assert_eq!(payload.provenance.rule_hash, policy.rules[0].rule_hash);
    }

    #[test]
    fn inferred_execution_payload_keeps_fixed_rule_criteria_scope_and_provenance() {
        use crate::coordination::payload::{execution_body_is_safe, InferredExecutionPayload};
        let mut store = setup();
        let initial = add_rule(&mut store);
        let policy = store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: initial.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let accepted = store
            .accept_proactive_work(command(&policy, "payload"))
            .unwrap();
        let id = accepted.work_item_id.unwrap();
        let item = store.work_item(&id).unwrap().unwrap();
        let body = store.execution_payload(&id, item.revision, None).unwrap();
        let payload: InferredExecutionPayload = serde_json::from_str(&body).unwrap();
        assert_eq!(payload.kaya_execution_payload, 2);
        assert_eq!(
            payload.acceptance_criteria,
            policy.rules[0].acceptance_criteria
        );
        assert_eq!(payload.declared_write_scope, item.declared_write_scope);
        assert_eq!(payload.required_resources, item.required_resources);
        assert_eq!(payload.provenance.rule_id, policy.rules[0].rule_id);
        assert_eq!(payload.provenance.rule_revision, policy.rules[0].revision);
        assert_eq!(payload.provenance.rule_hash, policy.rules[0].rule_hash);
        assert_eq!(payload.provenance.policy_version, policy.policy_version);
        assert_eq!(payload.provenance.mandate_id, item.mandate_id.unwrap());
        assert_eq!(
            store.execution_payload(&id, item.revision, None).unwrap(),
            body,
            "fixed accepted input does not float"
        );
        let req = store.execution_capability_requirements(&id).unwrap();
        assert!(execution_body_is_safe(&body, Some(&req)));
        let mut malicious: serde_json::Value = serde_json::from_str(&body).unwrap();
        malicious["upstream_body"] = serde_json::json!("unapproved private input");
        assert!(!execution_body_is_safe(&malicious.to_string(), Some(&req)));
        // 固定target与受理工作不一致时不能退回summary或猜来源。
        store.conn.execute("UPDATE work_targets SET target_json=json_set(target_json,'$.goal_summary','changed goal') WHERE work_item_id=?1",params![id]).unwrap();
        assert!(store.execution_payload(&id, item.revision, None).is_err());
        store
            .disable_proactive_rule(policy.rules[0].rule_id.clone(), policy.revision, 1)
            .unwrap();
        assert!(store.execution_payload(&id, item.revision, None).is_err());
    }

    #[test]
    fn active_limit_stopped_replay_and_policy_fence_are_atomic() {
        let mut store = setup();
        let initial = add_rule(&mut store);
        let policy = store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: initial.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let command = command(&policy, "first");
        let accepted = store.accept_proactive_work(command.clone()).unwrap();
        assert_eq!(accepted.reason_code, "accepted");
        let blocked = store
            .accept_proactive_work(super::tests::command(&policy, "second"))
            .unwrap();
        assert_eq!(blocked.reason_code, "active_limit");
        let item = store
            .work_item(accepted.work_item_id.as_ref().unwrap())
            .unwrap()
            .unwrap();
        let mandate_id = item.mandate_id.unwrap();
        store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: policy.revision,
                mode: ProactivityMode::Off,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let mandate = super::super::store_work::read_mandate_tx(&store.conn, &mandate_id)
            .unwrap()
            .unwrap();
        assert_eq!(mandate.status, MandateStatus::Revoked);
        assert!(store.accept_proactive_work(command).unwrap().duplicate);
        assert_eq!(store.list_work_items(10).unwrap().len(), 1);
    }
    #[test]
    fn auto_without_write_grants_stays_observation_only() {
        let mut store = setup();
        let initial = add_rule(&mut store);
        let policy = store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: initial.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let mut request = command(&policy, "no-grant");
        request.execution_authorized = false;
        let receipt = store.accept_proactive_work(request).unwrap();
        assert_eq!(receipt.reason_code, "execution_grant_required");
        assert!(receipt.work_item_id.is_none());
        assert!(store.list_work_items(10).unwrap().is_empty());
    }
    #[test]
    fn consumed_source_without_proactive_receipt_cannot_gain_work_after_policy_change() {
        let mut store = setup();
        let observe = add_rule(&mut store);
        let mut request = command(&observe, "already-consumed");
        store.consume_event(request.source_event.clone()).unwrap();
        let auto = store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: observe.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        request.expected_policy_revision = auto.revision;
        let receipt = store.accept_proactive_work(request).unwrap();
        assert!(receipt.duplicate);
        assert!(receipt.work_item_id.is_none());
        assert!(store.list_work_items(10).unwrap().is_empty());
    }

    #[test]
    fn external_off_to_auto_replays_original_receipt_without_new_work() {
        let mut store = setup();
        let mut rule = crate::coordination::proactivity::tests::rule();
        rule.trigger_classes = vec![TriggerClass::ExternalCi];
        rule.source_ids = vec!["external:ci".into()];
        let initial = store
            .upsert_proactive_rule(RuleUpdateCommand {
                expected_policy_revision: 0,
                expected_rule_revision: None,
                rule,
            })
            .unwrap();
        let off = store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: initial.revision,
                mode: ProactivityMode::Off,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        store
            .upsert_external_binding(
                ExternalSourceBinding {
                    source_id: "ci".into(),
                    source_kind: TriggerClass::ExternalCi,
                    project_id: "project-1".into(),
                    thread_namespace: "repo".into(),
                    source_identity_hash: "a".repeat(64),
                    enabled: true,
                    revision: 1,
                    created_at: Utc::now(),
                },
                None,
            )
            .unwrap();
        let event = ExternalCoordinationEvent {
            version: 1,
            source_id: "ci".into(),
            source_event_id: "ci-off".into(),
            external_thread_id: "repo:pr:1".into(),
            kind: TriggerClass::ExternalCi,
            project_id: "project-1".into(),
            actor_kind: ExternalActorKind::Bot,
            observed_at: Utc::now(),
            summary: Some("CI succeeded".into()),
            artifact_refs: vec![],
            external_status: ExternalStatus::Succeeded,
        };
        let first = store
            .import_external_proactively(
                1,
                ExternalAdmission::UserImport,
                event.clone(),
                "device-a".into(),
                true,
                None,
                None,
                vec![],
            )
            .unwrap();
        assert!(store.list_work_items(10).unwrap().is_empty());
        store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: off.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let before = store.work_revision().unwrap();
        let repeated = store
            .import_external_proactively(
                1,
                ExternalAdmission::UserImport,
                event.clone(),
                "device-a".into(),
                true,
                None,
                None,
                vec![],
            )
            .unwrap();
        assert!(repeated.duplicate);
        assert_eq!(repeated.trigger.trigger_id, first.trigger.trigger_id);
        assert_eq!(repeated.trigger.disposition, first.trigger.disposition);
        assert!(
            store.list_work_items(10).unwrap().is_empty(),
            "same old Source identity cannot gain an inferred WorkItem after mode changes"
        );
        assert_eq!(store.work_revision().unwrap(), before);
        assert!(store.list_execution_effects(None).unwrap().is_empty());
        let mut conflict = event;
        conflict.summary = Some("changed source content".into());
        assert!(store
            .import_external_proactively(
                1,
                ExternalAdmission::UserImport,
                conflict,
                "device-a".into(),
                true,
                None,
                None,
                vec![]
            )
            .is_err());
        assert!(store.list_work_items(10).unwrap().is_empty());
    }

    #[test]
    fn external_source_rule_accepts_once_and_ci_never_completes_work() {
        let mut store = setup();
        let mut rule = crate::coordination::proactivity::tests::rule();
        rule.trigger_classes = vec![TriggerClass::ExternalCi];
        rule.source_ids = vec!["external:ci".into()];
        let initial = store
            .upsert_proactive_rule(RuleUpdateCommand {
                expected_policy_revision: 0,
                expected_rule_revision: None,
                rule,
            })
            .unwrap();
        store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: initial.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let binding = ExternalSourceBinding {
            source_id: "ci".into(),
            source_kind: TriggerClass::ExternalCi,
            project_id: "project-1".into(),
            thread_namespace: "repo".into(),
            source_identity_hash: "a".repeat(64),
            enabled: true,
            revision: 1,
            created_at: Utc::now(),
        };
        store.upsert_external_binding(binding, None).unwrap();
        let event = ExternalCoordinationEvent {
            version: 1,
            source_id: "ci".into(),
            source_event_id: "ci-1".into(),
            external_thread_id: "repo:pr:1".into(),
            kind: TriggerClass::ExternalCi,
            project_id: "project-1".into(),
            actor_kind: ExternalActorKind::Bot,
            observed_at: Utc::now(),
            summary: Some("CI succeeded".into()),
            artifact_refs: vec![],
            external_status: ExternalStatus::Succeeded,
        };
        let first = store
            .import_external_proactively(
                1,
                ExternalAdmission::UserImport,
                event.clone(),
                "device-a".into(),
                true,
                None,
                None,
                vec![],
            )
            .unwrap();
        assert_eq!(first.trigger.actor.kind, ActorKind::Bot);
        let work = store.list_work_items(10).unwrap().pop().unwrap();
        assert!(work.is_open());
        assert!(work.current_acceptance_id.is_none());
        let revision = work.revision;
        store
            .stop_work(
                "device-a",
                &work.work_item_id,
                revision,
                Some(1),
                Utc::now(),
            )
            .unwrap();
        let replay = store
            .import_external_proactively(
                1,
                ExternalAdmission::UserImport,
                event.clone(),
                "device-a".into(),
                false,
                None,
                None,
                vec![],
            )
            .unwrap();
        assert!(replay.duplicate);
        assert_eq!(store.list_work_items(10).unwrap().len(), 1);
        assert_eq!(
            store
                .work_item(&work.work_item_id)
                .unwrap()
                .unwrap()
                .outcome,
            Some(crate::coordination::work::WorkOutcome::Stopped)
        );
        store.disable_external_binding("ci".into(), 1).unwrap();
        assert!(store
            .import_external_proactively(
                1,
                ExternalAdmission::UserImport,
                event,
                "device-a".into(),
                true,
                None,
                None,
                vec![]
            )
            .is_err());
    }

    fn running(
        store: &mut WorkStore,
    ) -> (
        crate::coordination::model::AgentInstanceKey,
        crate::coordination::work::Assignment,
        ProactivityPolicy,
    ) {
        let initial = add_rule(store);
        let policy = store
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: initial.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: true,
                watchdog_cooldown_ms: 60_000,
            })
            .unwrap();
        let receipt = store
            .accept_proactive_work(command(&policy, "running"))
            .unwrap();
        let item = store
            .work_item(receipt.work_item_id.as_ref().unwrap())
            .unwrap()
            .unwrap();
        let instance = crate::coordination::model::AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "kimi-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        let dispatched = store
            .dispatch(&super::super::store_dispatch::DispatchCommand {
                begin: super::super::store_lifecycle::BeginAssignmentCommand {
                    owner_device_id: "device-a".into(),
                    work_item_id: item.work_item_id.clone(),
                    assignment_id: "assignment-1".into(),
                    agent_instance: instance.clone(),
                    recovery_of: None,
                    expected_work_revision: item.revision,
                    expected_mandate_revision: 1,
                    now: Utc::now(),
                },
                reservation_id: "reservation-1".into(),
                reserve_effect_id: "reserve-1".into(),
                dispatch_effect_id: "dispatch-1".into(),
                target: Some(
                    super::super::store_execution::ReservationTarget::from_instance(
                        &instance, true, false,
                    ),
                ),
            })
            .unwrap();
        let claim = dispatched.claim.unwrap();
        store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .unwrap();
        let assignment = store.assignment("assignment-1").unwrap().unwrap();
        (instance, assignment, policy)
    }
    #[test]
    fn retired_watchdog_write_error_rolls_back_prior_row_updates() {
        let mut conn = setup().conn;
        let mut receipt = WatchdogReceipt {
            request: WatchdogRequest {
                assignment_id: "old".into(),
                expected_assignment_revision: 1,
                generation: "old-generation".into(),
                stall_epoch: 1,
                policy_version: "legacy".into(),
            },
            state: "pending".into(),
            result_code: "watchdog_pending".into(),
            suggestion: None,
            created_at: Utc::now(),
        };
        write_watchdog(&conn, &receipt).unwrap();
        let first = receipt.request.clone();
        receipt.request.stall_epoch = 2;
        write_watchdog(&conn, &receipt).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_watchdog_retire BEFORE UPDATE ON watchdog_receipts
                WHEN OLD.stall_epoch = 2 BEGIN SELECT RAISE(ABORT, 'fixture_write_failure'); END;",
        )
        .unwrap();

        assert!(retire_watchdogs(&mut conn).is_err());
        assert_eq!(
            read_watchdog(&conn, &first).unwrap().unwrap().state,
            "pending"
        );
        assert_eq!(
            read_watchdog(&conn, &receipt.request).unwrap(),
            Some(receipt)
        );
    }

    #[test]
    fn retired_watchdog_skips_large_fields_with_a_sqlite_length_limit() {
        let mut conn = setup().conn;
        let pending = WatchdogReceipt {
            request: WatchdogRequest {
                assignment_id: "healthy".into(),
                expected_assignment_revision: 1,
                generation: "old-generation".into(),
                stall_epoch: 1,
                policy_version: "legacy".into(),
            },
            state: "pending".into(),
            result_code: "watchdog_pending".into(),
            suggestion: None,
            created_at: Utc::now(),
        };
        let large = vec![b'x'; 2 * 1024 * 1024];
        let bad_rows = [
            (large.as_slice(), b"legacy".as_slice(), b"{}".as_slice()),
            (b"bad-policy", large.as_slice(), b"{}"),
            (b"bad-receipt", b"legacy", large.as_slice()),
        ];
        for (assignment, policy, receipt) in bad_rows {
            conn.execute(
                "INSERT INTO watchdog_receipts VALUES (CAST(?1 AS TEXT), 1, CAST(?2 AS TEXT), CAST(?3 AS TEXT))",
                params![assignment, policy, receipt],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO watchdog_receipts VALUES ('bad-blob', 1, 'legacy', ?1)",
            [&large],
        )
        .unwrap();
        write_watchdog(&conn, &pending).unwrap();

        // SAFETY: 仅调整此测试独占且仍存活的 SQLite 连接，随后恢复原限制。
        let previous_limit = unsafe {
            rusqlite::ffi::sqlite3_limit(conn.handle(), rusqlite::ffi::SQLITE_LIMIT_LENGTH, 1 << 20)
        };
        let result = retire_watchdogs(&mut conn);
        // SAFETY: 仍是同一连接，且上面的事务已经退出。
        unsafe {
            rusqlite::ffi::sqlite3_limit(
                conn.handle(),
                rusqlite::ffi::SQLITE_LIMIT_LENGTH,
                previous_limit,
            );
        }
        result.expect("oversized legacy fields must be skipped before SQLite loads them");
        assert_eq!(
            read_watchdog(&conn, &pending.request)
                .unwrap()
                .unwrap()
                .state,
            "cancelled"
        );
        for (index, expected) in bad_rows.into_iter().enumerate() {
            let stored: (Vec<u8>, Vec<u8>, Vec<u8>) = conn
                .query_row(
                    "SELECT CAST(assignment_id AS BLOB), CAST(policy_version AS BLOB), CAST(receipt_json AS BLOB) FROM watchdog_receipts WHERE rowid = ?1",
                    [index as i64 + 1],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                (
                    stored.0.as_slice(),
                    stored.1.as_slice(),
                    stored.2.as_slice()
                ),
                expected
            );
        }
        assert_eq!(
            conn.query_row(
                "SELECT receipt_json FROM watchdog_receipts WHERE assignment_id = 'bad-blob'",
                [],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .unwrap(),
            large
        );
    }

    #[test]
    fn retired_watchdog_pages_history_without_rescanning_or_losing_rowid_endpoints() {
        fn visit_history(row_count: i64) -> usize {
            use std::sync::{
                atomic::{AtomicUsize, Ordering},
                Arc,
            };

            let mut conn = setup().conn;
            let mut receipt = WatchdogReceipt {
                request: WatchdogRequest {
                    assignment_id: "history".into(),
                    expected_assignment_revision: 1,
                    generation: "old-generation".into(),
                    stall_epoch: 1,
                    policy_version: "legacy".into(),
                },
                state: "completed".into(),
                result_code: "watchdog_advice".into(),
                suggestion: None,
                created_at: Utc::now(),
            };
            let tx = conn.transaction().unwrap();
            {
                let mut insert = tx
                    .prepare("INSERT INTO watchdog_receipts VALUES ('history', ?1, 'legacy', ?2)")
                    .unwrap();
                for epoch in 1..=row_count {
                    receipt.request.stall_epoch = epoch as u64;
                    insert
                        .execute(params![epoch, to_json(&receipt).unwrap()])
                        .unwrap();
                }
            }
            receipt.state = "pending".into();
            receipt.result_code = "watchdog_pending".into();
            for (rowid, epoch) in [(i64::MIN, row_count + 1), (i64::MAX, row_count + 2)] {
                receipt.request.stall_epoch = epoch as u64;
                tx.execute(
                    "INSERT INTO watchdog_receipts(rowid, assignment_id, stall_epoch, policy_version, receipt_json)
                     VALUES (?1, 'history', ?2, 'legacy', ?3)",
                    params![rowid, epoch, to_json(&receipt).unwrap()],
                )
                .unwrap();
            }
            tx.commit().unwrap();

            // 用 SQLite 指令计数比较伸缩性，避免墙钟与并发负载影响。
            let steps = Arc::new(AtomicUsize::new(0));
            let counter = steps.clone();
            conn.progress_handler(
                1000,
                Some(move || {
                    counter.fetch_add(1000, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
            retire_watchdogs(&mut conn).unwrap();
            conn.progress_handler(0, None::<fn() -> bool>).unwrap();
            for epoch in [row_count + 1, row_count + 2] {
                receipt.request.stall_epoch = epoch as u64;
                assert_eq!(
                    read_watchdog(&conn, &receipt.request)
                        .unwrap()
                        .unwrap()
                        .state,
                    "cancelled",
                    "pending row at signed rowid endpoint"
                );
            }
            steps.load(Ordering::Relaxed)
        }

        let small = visit_history(4096);
        let large = visit_history(16384);
        eprintln!("watchdog history: 4096 rows {small} steps, 16384 rows {large} steps");
        assert!(small > 0);
        assert!(
            large <= small * 6,
            "4096 rows: {small} steps, 16384 rows: {large} steps"
        );
    }

    #[test]
    fn retired_watchdog_rejects_legacy_pending_and_new_requests() {
        let mut store = setup();
        let (instance, assignment, policy) = running(&mut store);
        let now = Utc::now();
        let facts = StallFacts {
            instance: instance.clone(),
            running: true,
            held_claim: true,
            fresh: true,
            presence_known: true,
            waiting_on: WaitingOn::Worker,
            semantic_progress_revision: 0,
        };
        let baseline = store
            .update_stall_sample(assignment.assignment_id.clone(), None, facts.clone(), now)
            .unwrap();
        let stalled = store
            .update_stall_sample(
                assignment.assignment_id.clone(),
                Some(baseline.revision),
                facts,
                now + chrono::Duration::seconds(61),
            )
            .unwrap();
        let request = WatchdogRequest {
            assignment_id: assignment.assignment_id.clone(),
            expected_assignment_revision: assignment.revision,
            generation: instance.generation,
            stall_epoch: stalled.stall_epoch,
            policy_version: policy.policy_version,
        };
        let pending = WatchdogReceipt {
            request: request.clone(),
            state: "pending".into(),
            result_code: "watchdog_pending".into(),
            suggestion: None,
            created_at: now,
        };
        write_watchdog(&store.conn, &pending).unwrap();
        let mut historical_request = request.clone();
        historical_request.stall_epoch += 1;
        let historical = WatchdogReceipt {
            request: historical_request.clone(),
            state: "completed".into(),
            result_code: "watchdog_advice".into(),
            suggestion: Some(WatchdogSuggestion {
                action: WatchdogAction::NeedsPerson,
                reason_code: "needs_person".into(),
                summary: "historical".into(),
            }),
            created_at: now,
        };
        write_watchdog(&store.conn, &historical).unwrap();
        let mut fresh_request = request.clone();
        fresh_request.stall_epoch += 2;
        let before = store.work_revision().unwrap();
        assert!(store.reserve_watchdog(fresh_request.clone(), now).is_err());
        assert!(store.watchdog_receipt(fresh_request).unwrap().is_none());
        assert!(store.reserve_watchdog(request.clone(), now).is_err());
        assert!(store
            .complete_watchdog(
                request.clone(),
                WatchdogSuggestion {
                    action: WatchdogAction::NeedsPerson,
                    reason_code: "needs_person".into(),
                    summary: "old".into()
                }
            )
            .is_err());
        assert_eq!(store.work_revision().unwrap(), before);
        assert_eq!(
            store
                .watchdog_receipt(request.clone())
                .unwrap()
                .unwrap()
                .state,
            "pending"
        );
        let item = store.work_item(&assignment.work_item_id).unwrap().unwrap();
        let claims = store
            .claims_for_assignment(&assignment.assignment_id)
            .unwrap();
        let authority = store.scheduling_authority().unwrap();
        let legacy_policy = store.proactivity_policy().unwrap();
        let conn = store.conn;
        conn.execute(
            "INSERT INTO watchdog_receipts VALUES (?1, ?2, ?3, ?4)",
            params!["bad-history", 1, 1, "{incomplete legacy receipt"],
        )
        .unwrap();
        let mut bad_receipt = serde_json::to_vec(&pending).unwrap();
        bad_receipt.pop();
        bad_receipt.extend_from_slice(b",\"old\":\"\xFF\"}");
        let intact = serde_json::to_vec(&pending).unwrap();
        let oversized = format!(r#"{{"state":"pending","old":"{}"}}"#, "x".repeat(65536));
        let bad_rows = [
            (
                b"bad-receipt".as_slice(),
                b"legacy".as_slice(),
                bad_receipt.as_slice(),
            ),
            (b"bad-\xFF", b"legacy", intact.as_slice()),
            (b"bad-policy", b"bad-\xFF", intact.as_slice()),
            (b"large-receipt", b"legacy", oversized.as_bytes()),
        ];
        let mut rowids = Vec::new();
        for (assignment, policy, receipt) in bad_rows {
            conn.execute(
                "INSERT INTO watchdog_receipts VALUES (CAST(?1 AS TEXT), 1, CAST(?2 AS TEXT), CAST(?3 AS TEXT))",
                params![assignment, policy, receipt],
            )
            .unwrap();
            rowids.push(conn.last_insert_rowid());
        }
        let mut later_pending = pending.clone();
        later_pending.request.stall_epoch += 3;
        write_watchdog(&conn, &later_pending).unwrap();
        let reopened = WorkStore::initialize(conn).unwrap();
        let raw: String = reopened
            .conn
            .query_row(
                "SELECT receipt_json FROM watchdog_receipts WHERE assignment_id = 'bad-history'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw, "{incomplete legacy receipt");
        for (rowid, (assignment, policy, receipt)) in rowids.into_iter().zip(bad_rows) {
            let stored: (Vec<u8>, Vec<u8>, Vec<u8>) = reopened
                .conn
                .query_row(
                    "SELECT CAST(assignment_id AS BLOB), CAST(policy_version AS BLOB), CAST(receipt_json AS BLOB) FROM watchdog_receipts WHERE rowid = ?1",
                    [rowid],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                (
                    stored.0.as_slice(),
                    stored.1.as_slice(),
                    stored.2.as_slice()
                ),
                (assignment, policy, receipt)
            );
        }
        assert_eq!(
            reopened
                .watchdog_receipt(later_pending.request.clone())
                .unwrap()
                .unwrap()
                .state,
            "cancelled"
        );
        assert_eq!(
            reopened.watchdog_receipt(request).unwrap().unwrap().state,
            "cancelled"
        );
        assert_eq!(
            reopened.watchdog_receipt(historical_request).unwrap(),
            Some(historical)
        );
        assert_eq!(
            serde_json::to_value(reopened.stall_samples().unwrap()[0].clone()).unwrap(),
            serde_json::to_value(stalled).unwrap()
        );
        assert_eq!(reopened.work_revision().unwrap(), before);
        assert_eq!(
            serde_json::to_value(
                reopened
                    .work_item(&assignment.work_item_id)
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(item).unwrap()
        );
        assert_eq!(
            serde_json::to_value(
                reopened
                    .claims_for_assignment(&assignment.assignment_id)
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(claims).unwrap()
        );
        assert_eq!(
            serde_json::to_value(reopened.scheduling_authority().unwrap()).unwrap(),
            serde_json::to_value(authority).unwrap()
        );
        assert_eq!(
            reopened.proactivity_policy().unwrap().policy_version,
            legacy_policy.policy_version
        );
        assert_eq!(
            reopened.proactivity_policy().unwrap().revision,
            legacy_policy.revision
        );
        assert!(legacy_policy.watchdog_enabled);
    }
    #[test]
    fn stall_view_uses_current_assignment_revision_instead_of_semantic_progress() {
        let mut store = setup();
        let (instance, assignment, _) = running(&mut store);
        // 让三个独立 revision 明确不同，避免偶然相等掩盖接线错误。
        let assignment = store
            .update_assignment(&assignment, assignment.revision)
            .unwrap();
        let assignment = store
            .update_assignment(&assignment, assignment.revision)
            .unwrap();
        let now = Utc::now();
        let facts = StallFacts {
            instance,
            running: true,
            held_claim: true,
            fresh: true,
            presence_known: true,
            waiting_on: WaitingOn::Worker,
            semantic_progress_revision: assignment.revision,
        };
        let baseline = store
            .update_stall_sample(assignment.assignment_id.clone(), None, facts.clone(), now)
            .unwrap();
        let stalled = store
            .update_stall_sample(
                assignment.assignment_id.clone(),
                Some(baseline.revision),
                facts,
                now + chrono::Duration::seconds(61),
            )
            .unwrap();
        assert_eq!(stalled.state, StallState::Stalled);
        assert_eq!(stalled.last_progress_revision, 0);
        assert_ne!(assignment.revision, stalled.revision);
        let revision = store.work_revision().unwrap();
        let views = store.stall_sample_views().unwrap();
        let view = &views[0];
        assert_eq!(view.assignment_revision, Some(assignment.revision));
        assert_eq!(store.work_revision().unwrap(), revision);
        let wire = serde_json::to_value(view).unwrap();
        assert_eq!(wire["last_progress_revision"], 0);
        assert_eq!(wire["assignment_revision"], assignment.revision);
        assert!(serde_json::to_value(&store.stall_samples().unwrap()[0])
            .unwrap()
            .get("assignment_revision")
            .is_none());
    }

    #[test]
    fn stale_stall_views_do_not_expose_an_assignment_revision() {
        for stale in ["ended", "different_instance", "missing"] {
            let mut store = setup();
            let (instance, mut assignment, _) = running(&mut store);
            let now = Utc::now();
            let mut sample = store
                .update_stall_sample(
                    assignment.assignment_id.clone(),
                    None,
                    StallFacts {
                        instance,
                        running: true,
                        held_claim: true,
                        fresh: true,
                        presence_known: true,
                        waiting_on: WaitingOn::Worker,
                        semantic_progress_revision: 0,
                    },
                    now,
                )
                .unwrap();
            match stale {
                "ended" => {
                    assignment.state = crate::coordination::work::AssignmentState::Ended;
                    assignment.ended_at = Some(now);
                    assignment.end_reason =
                        Some(crate::coordination::work::AssignmentEndReason::Interrupted);
                    store
                        .update_assignment(&assignment, assignment.revision)
                        .unwrap();
                }
                "different_instance" => {
                    sample.instance.generation = "43:2".into();
                    write_stall(&store.conn, &sample).unwrap();
                }
                "missing" => {
                    sample.assignment_id = "missing-assignment".into();
                    store.conn.execute("UPDATE stall_samples SET assignment_id=?1,sample_json=?2 WHERE assignment_id=?3", params![sample.assignment_id, to_json(&sample).unwrap(), assignment.assignment_id]).unwrap();
                }
                _ => unreachable!(),
            }
            let revision = store.work_revision().unwrap();
            let views = store.stall_sample_views().unwrap();
            assert_eq!(views.len(), 1);
            assert_eq!(views[0].assignment_revision, None, "{stale}");
            assert_eq!(views[0].sample.state, StallState::Unknown, "{stale}");
            assert!(serde_json::to_value(&views[0]).unwrap()["assignment_revision"].is_null());
            assert_eq!(store.work_revision().unwrap(), revision);
            assert_eq!(store.stall_samples().unwrap()[0].state, sample.state);
        }
    }

    #[test]
    fn real_dispatch_progresses_to_stalled_without_watchdog() {
        let mut store = setup();
        let (instance, assignment, policy) = running(&mut store);
        assert_eq!(
            assignment.state,
            crate::coordination::work::AssignmentState::Running
        );
        let now = Utc::now();
        let facts = StallFacts {
            instance: instance.clone(),
            running: true,
            held_claim: true,
            fresh: true,
            presence_known: true,
            waiting_on: WaitingOn::Worker,
            semantic_progress_revision: assignment.revision,
        };
        let baseline = store
            .update_stall_sample(assignment.assignment_id.clone(), None, facts.clone(), now)
            .unwrap();
        let stalled = store
            .update_stall_sample(
                assignment.assignment_id.clone(),
                Some(baseline.revision),
                facts,
                now + chrono::Duration::seconds(61),
            )
            .unwrap();
        assert_eq!(stalled.state, StallState::Stalled);
        let request = WatchdogRequest {
            assignment_id: assignment.assignment_id.clone(),
            expected_assignment_revision: assignment.revision,
            generation: instance.generation,
            stall_epoch: stalled.stall_epoch,
            policy_version: policy.policy_version,
        };
        assert!(store
            .reserve_watchdog(request, now + chrono::Duration::seconds(61))
            .is_err());
        assert!(store
            .work_item(&assignment.work_item_id)
            .unwrap()
            .unwrap()
            .is_open());
        store.reset_stall_baselines().unwrap();
        assert_eq!(store.stall_samples().unwrap()[0].state, StallState::Unknown);
    }

    #[test]
    fn pure_local_upgrade_preserves_policy_version_and_does_not_fence_existing_mandates_or_claims()
    {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("work.sqlite3");
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("work");
        let gitdir = base.join("repo/.git/worktrees/work");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(root.join(".git"), format!("gitdir: {}", gitdir.display())).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..").unwrap();
        std::fs::write(gitdir.join("gitdir"), root.join(".git").to_str().unwrap()).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/work").unwrap();

        let (pre_upgrade_policy_version, mandate_id, work_item_id, claim_id, write_effect_id) = {
            let mut store = WorkStore::open(&db_path).unwrap();
            store
                .ensure_project(
                    Project {
                        project_id: "project-1".into(),
                        device_id: "device-a".into(),
                        canonical_root: root.to_str().unwrap().to_string(),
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
                .set_project_access(
                    1,
                    None,
                    ProjectAccessGrant {
                        project_id: "project-1".into(),
                        agent_id: "kimi-code".into(),
                        include_user_config: false,
                        user_roots: vec![],
                        extra_roots: vec![],
                        granted_at: Utc::now(),
                        revision: 1,
                    },
                )
                .unwrap();
            store
                .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
                .unwrap();
            store.cutover_complete(1).unwrap();

            let mut rule = crate::coordination::proactivity::tests::rule();
            rule.speculation = SpeculationMode::IsolatedWorktree;
            rule.action_scope = vec![ActionScope::Edit, ActionScope::Dispatch];
            let initial = store
                .upsert_proactive_rule(RuleUpdateCommand {
                    expected_policy_revision: 0,
                    expected_rule_revision: None,
                    rule,
                })
                .unwrap();
            let policy = store
                .update_proactivity_policy(PolicyUpdateCommand {
                    expected_revision: initial.revision,
                    mode: ProactivityMode::Auto,
                    stall_after_ms: 60_000,
                    watchdog_enabled: false,
                    watchdog_cooldown_ms: 60_000,
                })
                .unwrap();
            let project = store.project("project-1").unwrap().unwrap();
            let mut accept_req = command(&policy, "upgrade-no-false-fence");
            accept_req.proposal.action_scope = vec![ActionScope::Edit, ActionScope::Dispatch];
            accept_req.proposal.declared_write_scope = vec!["src".into()];
            accept_req.isolation_proof = Some(
                crate::coordination::speculation::prove_isolated_worktree(&project, &[]).unwrap(),
            );
            let accepted = store.accept_proactive_work(accept_req).unwrap();
            let work_item_id = accepted.work_item_id.unwrap();
            let item = store.work_item(&work_item_id).unwrap().unwrap();
            let mandate_id = item.mandate_id.clone().unwrap();
            let instance = crate::coordination::model::AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "pane-1".into(),
                agent_id: "kimi-code".into(),
                generation: "1:1".into(),
                native_session_id: None,
            };
            let dispatched = store
                .dispatch(&super::super::store_dispatch::DispatchCommand {
                    begin: super::super::store_lifecycle::BeginAssignmentCommand {
                        owner_device_id: "device-a".into(),
                        work_item_id: item.work_item_id.clone(),
                        assignment_id: "assignment-upgrade-1".into(),
                        agent_instance: instance.clone(),
                        recovery_of: None,
                        expected_work_revision: item.revision,
                        expected_mandate_revision: 1,
                        now: Utc::now(),
                    },
                    reservation_id: "reservation-upgrade-1".into(),
                    reserve_effect_id: "reserve-upgrade-1".into(),
                    dispatch_effect_id: "dispatch-upgrade-1".into(),
                    target: Some(
                        super::super::store_execution::ReservationTarget::from_instance(
                            &instance, true, false,
                        ),
                    ),
                })
                .unwrap();
            let claim = dispatched.claim.unwrap();

            // 用升级前纯本机 7 元组公式直接计算并校验持久化的 `policy_version`。
            let rule = &policy.rules[0];
            let legacy_hash = crate::coordination::capabilities::stable_hash(&(
                policy.mode,
                vec![(&rule.rule_id, rule.revision, &rule.rule_hash)],
                vec![
                    ("grant:project-1:kimi-code".to_string(), 1u64),
                    ("project-1".to_string(), 2u64),
                ],
                0u64,
                policy.stall_after_ms,
                policy.watchdog_enabled,
                policy.watchdog_cooldown_ms,
            ));
            assert_eq!(policy.policy_version, legacy_hash);
            let mandate = store.mandate(&mandate_id).unwrap().unwrap();
            assert_eq!(mandate.policy_version, legacy_hash);

            (
                legacy_hash,
                mandate_id,
                work_item_id,
                claim.claim_id,
                "dispatch-upgrade-1".to_string(),
            )
        };

        // 重新打开库并执行升级恢复，确认零跨机数据下策略哈希一致且不误围栏现有 Mandate/Claim。
        let mut reopened = WorkStore::open(&db_path).unwrap();
        assert_eq!(reopened.recover("device-a").unwrap(), 0);
        let post_policy = reopened.proactivity_policy().unwrap();
        assert_eq!(post_policy.policy_version, pre_upgrade_policy_version);

        let cancellations = reopened.pending_execution_cancellations().unwrap();
        assert!(
            cancellations.is_empty(),
            "pure-local upgrade must not fence local mandates/reservations: {cancellations:?}"
        );

        let mandate = reopened.mandate(&mandate_id).unwrap().unwrap();
        assert_eq!(
            mandate.status,
            crate::coordination::work::MandateStatus::Active
        );
        assert_eq!(mandate.policy_version, pre_upgrade_policy_version);

        let item = reopened.work_item(&work_item_id).unwrap().unwrap();
        assert!(item.is_open());

        let claim = reopened.execution_claim(&claim_id).unwrap().unwrap();
        assert!(claim.is_held());

        let claimed_effect = reopened.claim_execution_effect(&write_effect_id).unwrap();
        reopened
            .check_execution_gate(
                &claimed_effect.effect_id,
                crate::coordination::outbox::ExecutionGateCheckpoint::BodyWrite,
                &crate::coordination::outbox::ExecutionGateFacts {
                    coding_enabled: true,
                    tab_grant_valid: true,
                    capabilities_valid: true,
                    target_alive: true,
                    target_generation: Some("1:1".into()),
                },
            )
            .unwrap();
    }

    #[test]
    fn legacy_peer_project_tables_upgrade_preserves_policy_version_and_does_not_fence_local_work() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("work.sqlite3");
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("work");
        let root2 = base.join("work2");
        let gitdir = base.join("repo/.git/worktrees/work");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(&root2).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(root.join(".git"), format!("gitdir: {}", gitdir.display())).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..").unwrap();
        std::fs::write(gitdir.join("gitdir"), root.join(".git").to_str().unwrap()).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/work").unwrap();

        let catalog_device_b = serde_json::json!({
            "device_id": "device-b",
            "process_epoch": "ep-b-1",
            "catalog_revision": "cat-rev-b",
            "generated_at": Utc::now().to_rfc3339(),
            "expires_at": (Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            "projects": [
                {
                    "project": {
                        "project_id": "prj-remote-enabled",
                        "device_id": "device-b",
                        "canonical_root": "/remote/enabled",
                        "kind": "repository",
                        "parent_id": null,
                        "aliases": [],
                        "enrollment": "enrolled",
                        "revision": 7
                    },
                    "agent_id": "claude-code",
                    "grant_revision": 3,
                    "capability_revision": "cap-rev-1",
                    "root_identity": "root-id-enabled",
                    "instances": [
                        {
                            "instance": {
                                "device_id": "device-b",
                                "pane_id": "pane-z",
                                "agent_id": "claude-code",
                                "generation": "20:1",
                                "native_session_id": "sess-z"
                            },
                            "presence": "alive",
                            "activity": "idle"
                        },
                        {
                            "instance": {
                                "device_id": "device-b",
                                "pane_id": "pane-a",
                                "agent_id": "claude-code",
                                "generation": "10:1",
                                "native_session_id": null
                            },
                            "presence": "alive",
                            "activity": "idle"
                        }
                    ]
                },
                {
                    "project": {
                        "project_id": "prj-remote-disabled",
                        "device_id": "device-b",
                        "canonical_root": "/remote/disabled",
                        "kind": "directory",
                        "parent_id": null,
                        "aliases": [],
                        "enrollment": "enrolled",
                        "revision": 2
                    },
                    "agent_id": "codex",
                    "grant_revision": 9,
                    "capability_revision": "cap-rev-2",
                    "root_identity": "root-id-disabled",
                    "instances": [
                        {
                            "instance": {
                                "device_id": "device-b",
                                "pane_id": "pane-c",
                                "agent_id": "codex",
                                "generation": "30:1",
                                "native_session_id": null
                            }
                        }
                    ]
                }
            ]
        })
        .to_string();

        // 按升级前 origin/master 公式独立计算两个命中条目的 scope 哈希。
        let scope_enabled = stable_hash(&vec![(
            "prj-remote-enabled".to_string(),
            "claude-code".to_string(),
            7u64,
            3u64,
            "cap-rev-1".to_string(),
            "root-id-enabled".to_string(),
            vec![
                "device-b:pane-a:claude-code:10:1".to_string(),
                "device-b:pane-z:claude-code:20:1".to_string(),
            ],
        )]);
        let scope_disabled = stable_hash(&vec![(
            "prj-remote-disabled".to_string(),
            "codex".to_string(),
            2u64,
            9u64,
            "cap-rev-2".to_string(),
            "root-id-disabled".to_string(),
            vec!["device-b:pane-c:codex:30:1".to_string()],
        )]);

        let (
            pre_upgrade_policy_version,
            mandate_id,
            work_item_id,
            claim_id,
            write_effect_id,
            runtime_lease,
        ) = {
            let mut store = WorkStore::open(&db_path).unwrap();
            let now_ts = Utc::now().to_rfc3339();
            store
                .conn
                .execute_batch(
                    "CREATE TABLE peer_project_catalogs (
                        device_id TEXT PRIMARY KEY,
                        process_epoch TEXT NOT NULL,
                        catalog_revision TEXT NOT NULL,
                        catalog_json TEXT NOT NULL,
                        expires_at TEXT NOT NULL
                    );
                    CREATE TABLE peer_project_access (
                        device_id TEXT NOT NULL,
                        project_id TEXT NOT NULL,
                        agent_id TEXT NOT NULL,
                        revision INTEGER NOT NULL,
                        enabled INTEGER NOT NULL,
                        PRIMARY KEY(device_id, project_id, agent_id)
                    );",
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO peer_project_catalogs VALUES ('device-b', 'ep-b-1', 'cat-rev-b', ?1, ?2)",
                    params![catalog_device_b, now_ts],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO peer_project_catalogs VALUES ('device-d', 'ep-d-1', 'cat-rev-d', '{}', ?1)",
                    params![now_ts],
                )
                .unwrap();
            for (device, project, agent, rev, enabled) in [
                ("device-b", "prj-remote-enabled", "claude-code", 4i64, 1i64),
                ("device-b", "prj-remote-disabled", "codex", 2i64, 0i64),
                ("device-b", "prj-remote-missing", "kimi-code", 5i64, 1i64),
                ("device-c", "prj-no-catalog", "claude-code", 3i64, 0i64),
                ("device-d", "prj-empty-json", "claude-code", 1i64, 1i64),
            ] {
                store
                    .conn
                    .execute(
                        "INSERT INTO peer_project_access VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![device, project, agent, rev, enabled],
                    )
                    .unwrap();
            }

            store
                .ensure_project(
                    Project {
                        project_id: "project-1".into(),
                        device_id: "device-a".into(),
                        canonical_root: root.to_str().unwrap().to_string(),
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
                .set_project_access(
                    1,
                    None,
                    ProjectAccessGrant {
                        project_id: "project-1".into(),
                        agent_id: "kimi-code".into(),
                        include_user_config: false,
                        user_roots: vec![],
                        extra_roots: vec![],
                        granted_at: Utc::now(),
                        revision: 1,
                    },
                )
                .unwrap();
            store
                .ensure_project(
                    Project {
                        project_id: "project-2".into(),
                        device_id: "device-a".into(),
                        canonical_root: root2.to_str().unwrap().to_string(),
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
                .set_project_access(
                    1,
                    None,
                    ProjectAccessGrant {
                        project_id: "project-2".into(),
                        agent_id: "kimi-code".into(),
                        include_user_config: false,
                        user_roots: vec![],
                        extra_roots: vec![],
                        granted_at: Utc::now(),
                        revision: 1,
                    },
                )
                .unwrap();
            store
                .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
                .unwrap();
            store.cutover_complete(1).unwrap();

            let mut rule = crate::coordination::proactivity::tests::rule();
            rule.speculation = SpeculationMode::IsolatedWorktree;
            rule.action_scope = vec![ActionScope::Edit, ActionScope::Dispatch];
            let initial = store
                .upsert_proactive_rule(RuleUpdateCommand {
                    expected_policy_revision: 0,
                    expected_rule_revision: None,
                    rule,
                })
                .unwrap();
            let policy = store
                .update_proactivity_policy(PolicyUpdateCommand {
                    expected_revision: initial.revision,
                    mode: ProactivityMode::Auto,
                    stall_after_ms: 60_000,
                    watchdog_enabled: false,
                    watchdog_cooldown_ms: 60_000,
                })
                .unwrap();

            let rule = &policy.rules[0];
            let mut legacy_projects = vec![
                ("grant:project-1:kimi-code".to_string(), 1u64),
                ("grant:project-2:kimi-code".to_string(), 1u64),
                ("project-1".to_string(), 2u64),
                ("project-2".to_string(), 2u64),
                (
                    format!("peer:device-b:prj-remote-enabled:claude-code:true:{scope_enabled}"),
                    4u64,
                ),
                (
                    format!("peer:device-b:prj-remote-disabled:codex:false:{scope_disabled}"),
                    2u64,
                ),
                (
                    "peer:device-b:prj-remote-missing:kimi-code:true:missing".to_string(),
                    5u64,
                ),
                (
                    "peer:device-c:prj-no-catalog:claude-code:false:missing".to_string(),
                    3u64,
                ),
                (
                    "peer:device-d:prj-empty-json:claude-code:true:missing".to_string(),
                    1u64,
                ),
            ];
            legacy_projects.sort();
            let legacy_hash = stable_hash(&(
                policy.mode,
                vec![(&rule.rule_id, rule.revision, &rule.rule_hash)],
                legacy_projects,
                0u64,
                policy.stall_after_ms,
                policy.watchdog_enabled,
                policy.watchdog_cooldown_ms,
            ));
            assert_eq!(policy.policy_version, legacy_hash);

            let project = store.project("project-1").unwrap().unwrap();
            let mut accept_req = command(&policy, "upgrade-with-legacy-peers");
            accept_req.proposal.action_scope = vec![ActionScope::Edit, ActionScope::Dispatch];
            accept_req.proposal.declared_write_scope = vec!["src".into()];
            accept_req.isolation_proof = Some(
                crate::coordination::speculation::prove_isolated_worktree(&project, &[]).unwrap(),
            );
            let accepted = store.accept_proactive_work(accept_req).unwrap();
            let work_item_id = accepted.work_item_id.unwrap();
            let item = store.work_item(&work_item_id).unwrap().unwrap();
            let mandate_id = item.mandate_id.clone().unwrap();
            let instance = crate::coordination::model::AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "pane-1".into(),
                agent_id: "kimi-code".into(),
                generation: "1:1".into(),
                native_session_id: None,
            };
            let dispatched = store
                .dispatch(&super::super::store_dispatch::DispatchCommand {
                    begin: super::super::store_lifecycle::BeginAssignmentCommand {
                        owner_device_id: "device-a".into(),
                        work_item_id: item.work_item_id.clone(),
                        assignment_id: "assignment-peer-upgrade-1".into(),
                        agent_instance: instance.clone(),
                        recovery_of: None,
                        expected_work_revision: item.revision,
                        expected_mandate_revision: 1,
                        now: Utc::now(),
                    },
                    reservation_id: "reservation-peer-upgrade-1".into(),
                    reserve_effect_id: "reserve-peer-upgrade-1".into(),
                    dispatch_effect_id: "dispatch-peer-upgrade-1".into(),
                    target: Some(
                        super::super::store_execution::ReservationTarget::from_instance(
                            &instance, true, false,
                        ),
                    ),
                })
                .unwrap();
            let claim = dispatched.claim.unwrap();

            let project2 = store.project("project-2").unwrap().unwrap();
            let runtime_instance = crate::coordination::model::AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "pane-2".into(),
                agent_id: "kimi-code".into(),
                generation: "2:1".into(),
                native_session_id: None,
            };
            let runtime_lease = store
                .begin_runtime_config(crate::coordination::runtime_config::RuntimeConfigIntent {
                    owner: "device-a".into(),
                    project_id: "project-2".into(),
                    project_revision: project2.revision,
                    grant_revision: 1,
                    target: runtime_instance,
                    fields: vec!["model".into()],
                    patch_hash: stable_hash(&"model=sonnet"),
                    cancellation_history:
                        crate::agents::state_registry::CancellationObservationHistory::new(false),
                })
                .unwrap();
            let intent_policy: String = store
                .conn
                .query_row(
                    "SELECT policy_version FROM runtime_config_intents WHERE effect_id = ?1",
                    params![runtime_lease.effect.effect_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(intent_policy, legacy_hash);
            assert_eq!(
                store.mandate(&mandate_id).unwrap().unwrap().policy_version,
                legacy_hash
            );

            (
                legacy_hash,
                mandate_id,
                work_item_id,
                claim.claim_id,
                "dispatch-peer-upgrade-1".to_string(),
                runtime_lease,
            )
        };

        let mut reopened = WorkStore::open(&db_path).unwrap();
        assert_eq!(reopened.recover("device-a").unwrap(), 0);
        let post_policy = reopened.proactivity_policy().unwrap();
        assert_eq!(post_policy.policy_version, pre_upgrade_policy_version);

        assert!(reopened
            .pending_execution_cancellations()
            .unwrap()
            .is_empty());
        assert!(reopened
            .pending_execution_cancellations_for_device("device-a")
            .unwrap()
            .is_empty());

        let mandate = reopened.mandate(&mandate_id).unwrap().unwrap();
        assert_eq!(mandate.status, MandateStatus::Active);
        assert_eq!(mandate.policy_version, pre_upgrade_policy_version);

        let item = reopened.work_item(&work_item_id).unwrap().unwrap();
        assert!(item.is_open());
        assert_ne!(item.waiting_on, WaitingOn::Person);

        let claim = reopened.execution_claim(&claim_id).unwrap().unwrap();
        assert!(claim.is_held());

        let claimed_effect = reopened.claim_execution_effect(&write_effect_id).unwrap();
        reopened
            .check_execution_gate(
                &claimed_effect.effect_id,
                crate::coordination::outbox::ExecutionGateCheckpoint::BodyWrite,
                &crate::coordination::outbox::ExecutionGateFacts {
                    coding_enabled: true,
                    tab_grant_valid: true,
                    capabilities_valid: true,
                    target_alive: true,
                    target_generation: Some("1:1".into()),
                },
            )
            .unwrap();
        reopened.check_runtime_config_gate(&runtime_lease).unwrap();

        // 若旧库只有 peer_project_access 而无 peer_project_catalogs，也必须安全回退到 "missing" 而不报错。
        reopened
            .conn
            .execute("DROP TABLE peer_project_catalogs", [])
            .unwrap();
        let no_catalog_policy = reopened.proactivity_policy().unwrap();
        assert_ne!(no_catalog_policy.policy_version, pre_upgrade_policy_version);
        // 清空 peer_project_access 行后，策略哈希回到纯本机哈希。
        reopened
            .conn
            .execute("DELETE FROM peer_project_access", [])
            .unwrap();
        let rule = &post_policy.rules[0];
        let pure_local_hash = stable_hash(&(
            post_policy.mode,
            vec![(&rule.rule_id, rule.revision, &rule.rule_hash)],
            vec![
                ("grant:project-1:kimi-code".to_string(), 1u64),
                ("grant:project-2:kimi-code".to_string(), 1u64),
                ("project-1".to_string(), 2u64),
                ("project-2".to_string(), 2u64),
            ],
            0u64,
            post_policy.stall_after_ms,
            post_policy.watchdog_enabled,
            post_policy.watchdog_cooldown_ms,
        ));
        assert_eq!(
            reopened.proactivity_policy().unwrap().policy_version,
            pure_local_hash
        );
    }
}
