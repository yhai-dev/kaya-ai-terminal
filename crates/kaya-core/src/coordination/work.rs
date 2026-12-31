// 阶段三可靠工作领域(2026-11-02;spec §4)。
//
// 这里的类型是 WorkStore 的权威形状：Mandate 授权范围、WorkItem 目标与验收、
// Assignment 执行尝试、Subscription 后续请求归属、AcceptanceRecord 验收历史。
// 只保存结构化元数据与脱敏标量，不保存用户正文、终端输出、env 或凭据。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::coordination::capabilities::stable_hash;
use crate::coordination::model::{clean_metadata, AgentInstanceKey};
use crate::coordination::source::valid_bounded_identifier;

pub const MAX_GOAL_BYTES: usize = 512;
pub const MAX_SUMMARY_BYTES: usize = 512;
pub const MAX_CRITERIA: usize = 32;
pub const MAX_SCOPE_ITEMS: usize = 32;
pub const MAX_ARTIFACTS_PER_ACCEPTANCE: usize = 32;
pub const MAX_EVIDENCE_REFS: usize = 32;
pub const MAX_RULES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MandateStrength {
    Explicit,
    Inferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MandateStatus {
    Active,
    Withdrawn,
    Revoked,
}

impl MandateStatus {
    pub fn is_active(self) -> bool {
        self == Self::Active
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionScope {
    Read,
    Edit,
    Dispatch,
    Configure,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mandate {
    pub mandate_id: String,
    /// 阶段三只有本地用户操作创建 Mandate，来源 Trigger 可缺省。
    pub source_trigger_id: Option<String>,
    /// 阶段四起绑定不可变计划 revision；阶段三保持 None。
    pub plan_id: Option<String>,
    pub plan_revision: Option<u64>,
    pub approved_plan_hash: Option<String>,
    pub strength: MandateStrength,
    pub project_scope: Vec<String>,
    pub action_scope: Vec<ActionScope>,
    pub resource_scope: Vec<String>,
    pub policy_version: String,
    pub matched_rules: Vec<String>,
    pub status: MandateStatus,
    pub revision: u64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemMode {
    Managed,
    Observed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkLifecycle {
    Open,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkOutcome {
    Completed,
    Stopped,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingOn {
    None,
    Person,
    Delivery,
    Dependency,
    Worker,
    Trigger,
    Evidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attention {
    Answer,
    Review,
    Blocked,
    Failed,
}

/// 迁移期保留的 legacy 对账证据。只保留对账身份,不推断执行是否终止。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyEvidence {
    pub remote_task_id: Option<String>,
    pub remote_link: Option<String>,
    pub dispatched_at_ms: Option<u64>,
    pub adopted: Option<bool>,
    pub fail_cause: Option<String>,
    pub attempt: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceCriterion {
    pub kind: String,
    pub summary: String,
    /// 规范化后的验收标准哈希，供 AcceptanceRecord 绑定。
    pub hash: String,
}

impl AcceptanceCriterion {
    pub fn new(kind: &str, summary: &str) -> Option<Self> {
        let kind = clean_metadata(kind, 64)?;
        let summary = clean_metadata(summary, MAX_SUMMARY_BYTES)?;
        let hash = stable_hash(&(&kind, &summary));
        Some(Self {
            kind,
            summary,
            hash,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkItem {
    pub work_item_id: String,
    pub owner_device_id: String,
    pub coordinator_epoch: u64,
    pub plan_id: Option<String>,
    pub plan_revision: Option<u64>,
    pub mode: WorkItemMode,
    /// 迁移对账期间允许缺失；调度前必须解析。
    pub project_id: Option<String>,
    pub parent_id: Option<String>,
    /// 已 Strict scrub 的目标摘要，不是用户原文。
    pub goal_summary: String,
    pub goal_hash: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub current_acceptance_id: Option<String>,
    pub mandate_id: Option<String>,
    pub inputs: Vec<String>,
    pub declared_write_scope: Vec<String>,
    pub required_resources: Vec<String>,
    /// 迁移自 legacy todoList 时保留的对账身份；正常新任务为 None。
    pub legacy_evidence: Option<LegacyEvidence>,
    pub lifecycle: WorkLifecycle,
    pub outcome: Option<WorkOutcome>,
    pub waiting_on: WaitingOn,
    pub attention: Option<Attention>,
    pub revision: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl WorkItem {
    pub fn is_open(&self) -> bool {
        self.lifecycle == WorkLifecycle::Open
    }

    pub fn is_managed(&self) -> bool {
        self.mode == WorkItemMode::Managed
    }

    pub fn criteria_hash(&self) -> String {
        stable_hash(
            &self
                .acceptance_criteria
                .iter()
                .map(|criterion| criterion.hash.clone())
                .collect::<Vec<_>>(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentMode {
    Dispatched,
    Observed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentState {
    Pending,
    Running,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentEndReason {
    Completed,
    Failed,
    Interrupted,
    Superseded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    Progress,
    Waiting,
    Ready,
    Blocked,
    Failed,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportSource {
    Native,
    Inferred,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssignmentReport {
    pub kind: ReportKind,
    pub source: ReportSource,
    pub summary: String,
    pub observed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Assignment {
    pub assignment_id: String,
    pub work_item_id: String,
    pub agent_instance: AgentInstanceKey,
    pub mode: AssignmentMode,
    pub attempt: u32,
    pub state: AssignmentState,
    pub recovery_of: Option<String>,
    pub claim_id: Option<String>,
    pub active_children: u32,
    pub latest_report: Option<AssignmentReport>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<AssignmentEndReason>,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionMode {
    Owner,
    Context,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub work_item_id: String,
    pub thread_id: String,
    pub mode: SubscriptionMode,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptanceStatus {
    Valid,
    Withdrawn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub artifact_id: String,
    pub kind: ArtifactKind,
    pub logical_name: Option<String>,
    pub revision: u64,
    pub content_hash: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Commit,
    WorktreeDiff,
    FileSet,
    Schema,
    TestReport,
    NativeReport,
    ExternalRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceRecord {
    pub acceptance_id: String,
    pub work_item_id: String,
    pub generation: u64,
    pub plan_revision: Option<u64>,
    pub criteria_hash: String,
    pub artifacts: Vec<ArtifactRef>,
    pub evidence_refs: Vec<String>,
    pub status: AcceptanceStatus,
    pub created_at: DateTime<Utc>,
    pub withdrawn_at: Option<DateTime<Utc>>,
    pub withdrawal_reason: Option<String>,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactValidity {
    Valid,
    Invalidated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub artifact_id: String,
    pub kind: ArtifactKind,
    pub project_id: String,
    pub logical_name: Option<String>,
    pub revision: u64,
    pub content_hash: Option<String>,
    pub source_assignment: Option<String>,
    pub validity: ArtifactValidity,
    pub validity_revision: u64,
    pub validity_reason: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCounts {
    pub total: u64,
    pub open: u64,
    pub ended: u64,
    pub held: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    GitCommit,
    TestReport,
    NativeReport,
    TerminalObservation,
    ManualConfirmation,
    ExternalRef,
    TaskCompletion,
    TaskFailure,
    TaskStop,
    ProcessExit,
    DeliveryCancellation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub evidence_id: String,
    pub kind: EvidenceKind,
    pub source: String,
    pub agent_instance: Option<AgentInstanceKey>,
    pub observed_at: DateTime<Utc>,
    pub acceptance_id: Option<String>,
    /// 已 Strict scrub 的摘要，不是证据正文。
    pub summary: String,
    pub content_hash: Option<String>,
    pub valid: bool,
}

// 当前规则引用是确定的id:revision:hash，不把真实hash当自由文本交给Strict。
// 旧迁移仅兼容短的安全说明；带冒号的结构化引用必须完整校验，不能退回文本兜底。
fn valid_matched_rule_reference(value: &str) -> bool {
    if value.len() > 256 {
        return false;
    }
    let mut parts = value.rsplitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(hash), Some(revision), Some(id)) => {
            crate::coordination::plan::valid_id(id)
                && crate::coordination::plan::valid_hash(hash)
                && revision.parse::<u64>().ok().is_some_and(|revision_number| {
                    revision_number > 0
                        && revision_number <= i64::MAX as u64
                        && revision_number.to_string() == revision
                })
        }
        _ => {
            !value.contains(':')
                && value.len() <= 128
                && clean_metadata(value, 128).as_deref() == Some(value)
        }
    }
}

pub fn validate_mandate(mandate: &Mandate) -> Option<&'static str> {
    if !valid_bounded_identifier(&mandate.mandate_id, 128)
        || crate::coordination::model::clean_policy_version(&mandate.policy_version)
            .is_none_or(|v| v != mandate.policy_version)
        || mandate.project_scope.len() > MAX_SCOPE_ITEMS
        || mandate.action_scope.is_empty()
        || mandate.resource_scope.len() > MAX_SCOPE_ITEMS
        || mandate.matched_rules.len() > MAX_RULES
        || mandate.revision == 0
    {
        return Some("mandate");
    }
    if mandate
        .project_scope
        .iter()
        .any(|value| !valid_bounded_identifier(value, 128))
        || mandate
            .resource_scope
            .iter()
            .any(|value| clean_metadata(value, 256).as_deref() != Some(value.as_str()))
        || mandate
            .matched_rules
            .iter()
            .any(|value| !valid_matched_rule_reference(value))
    {
        return Some("mandate_text");
    }
    if mandate.plan_id.is_some() != mandate.plan_revision.is_some()
        || mandate
            .approved_plan_hash
            .as_deref()
            .is_some_and(|hash| hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return Some("mandate_plan_binding");
    }
    None
}

pub fn validate_work_item(item: &WorkItem) -> Option<&'static str> {
    if !valid_bounded_identifier(&item.work_item_id, 128)
        || !valid_bounded_identifier(&item.owner_device_id, 128)
        || item.goal_summary.is_empty()
        || item.goal_summary.len() > MAX_GOAL_BYTES
        || item.acceptance_criteria.len() > MAX_CRITERIA
        || item.inputs.len() > MAX_SCOPE_ITEMS
        || item.declared_write_scope.len() > MAX_SCOPE_ITEMS
        || item.required_resources.len() > MAX_SCOPE_ITEMS
        || item.revision == 0
    {
        return Some("work_item");
    }
    if clean_metadata(&item.goal_summary, MAX_GOAL_BYTES).as_deref()
        != Some(item.goal_summary.as_str())
        || item.goal_hash.len() != 64
        || !item.goal_hash.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Some("work_item_text");
    }
    if item.acceptance_criteria.iter().any(|criterion| {
        criterion.hash.len() != 64
            || !criterion.hash.chars().all(|c| c.is_ascii_hexdigit())
            || stable_hash(&(&criterion.kind, &criterion.summary)) != criterion.hash
            || clean_metadata(&criterion.kind, 64).as_deref() != Some(criterion.kind.as_str())
            || clean_metadata(&criterion.summary, MAX_SUMMARY_BYTES).as_deref()
                != Some(criterion.summary.as_str())
    }) || item
        .declared_write_scope
        .iter()
        .chain(item.required_resources.iter())
        .chain(item.inputs.iter())
        .any(|value| clean_metadata(value, 256).as_deref() != Some(value.as_str()))
    {
        return Some("work_item_metadata");
    }
    match (item.lifecycle, item.outcome) {
        (WorkLifecycle::Open, Some(_)) => return Some("work_item_outcome"),
        (WorkLifecycle::Ended, None) => return Some("work_item_outcome"),
        _ => {}
    }
    if item.legacy_evidence.as_ref().is_some_and(|evidence| {
        evidence
            .remote_task_id
            .as_deref()
            .is_some_and(|value| clean_metadata(value, 256).as_deref() != Some(value))
            || evidence
                .remote_link
                .as_deref()
                .is_some_and(|value| clean_metadata(value, 256).as_deref() != Some(value))
            || evidence
                .fail_cause
                .as_deref()
                .is_some_and(|value| clean_metadata(value, 64).as_deref() != Some(value))
    }) {
        return Some("work_item_legacy_evidence");
    }
    if item.mode == WorkItemMode::Managed && item.mandate_id.is_none() {
        // managed 在 dispatch 时还必须复核 Mandate 有效；这里只要求引用存在。
        return Some("work_item_mandate");
    }
    None
}

pub fn validate_assignment(assignment: &Assignment) -> Option<&'static str> {
    if !valid_bounded_identifier(&assignment.assignment_id, 128)
        || !valid_bounded_identifier(&assignment.work_item_id, 128)
        || assignment
            .recovery_of
            .as_deref()
            .is_some_and(|value| !valid_bounded_identifier(value, 128))
        || assignment
            .claim_id
            .as_deref()
            .is_some_and(|value| !valid_bounded_identifier(value, 128))
        || !assignment.agent_instance.has_required_identity()
        || assignment.attempt == 0
        || assignment.revision == 0
        || assignment.active_children > 64
    {
        return Some("assignment");
    }
    if let Some(report) = &assignment.latest_report {
        if clean_metadata(&report.summary, MAX_SUMMARY_BYTES).as_deref()
            != Some(report.summary.as_str())
        {
            return Some("assignment_report");
        }
    }
    match assignment.state {
        AssignmentState::Ended if assignment.end_reason.is_none() => Some("assignment_end"),
        AssignmentState::Ended if assignment.ended_at.is_none() => Some("assignment_end"),
        AssignmentState::Pending | AssignmentState::Running
            if assignment.ended_at.is_some() || assignment.end_reason.is_some() =>
        {
            Some("assignment_end")
        }
        _ => None,
    }
}

pub fn validate_subscription(subscription: &Subscription) -> Option<&'static str> {
    if !valid_bounded_identifier(&subscription.work_item_id, 128)
        || clean_metadata(&subscription.thread_id, 256).is_none()
    {
        return Some("subscription");
    }
    None
}

pub fn validate_acceptance(record: &AcceptanceRecord) -> Option<&'static str> {
    if !valid_bounded_identifier(&record.acceptance_id, 128)
        || !valid_bounded_identifier(&record.work_item_id, 128)
        || record.generation == 0
        || record.criteria_hash.len() != 64
        || !record.criteria_hash.chars().all(|c| c.is_ascii_hexdigit())
        || record.artifacts.len() > MAX_ARTIFACTS_PER_ACCEPTANCE
        || record.evidence_refs.len() > MAX_EVIDENCE_REFS
        || record.revision == 0
    {
        return Some("acceptance_record");
    }
    match record.status {
        AcceptanceStatus::Valid
            if record.withdrawn_at.is_some() || record.withdrawal_reason.is_some() =>
        {
            return Some("acceptance_withdrawal");
        }
        AcceptanceStatus::Withdrawn
            if record.withdrawn_at.is_none()
                || record.withdrawal_reason.as_deref().is_none_or(|reason| {
                    clean_metadata(reason, MAX_SUMMARY_BYTES).as_deref() != Some(reason)
                }) =>
        {
            return Some("acceptance_withdrawal");
        }
        _ => {}
    }
    if record
        .artifacts
        .iter()
        .any(|artifact| !valid_bounded_identifier(&artifact.artifact_id, 128))
        || record
            .evidence_refs
            .iter()
            .any(|value| !valid_bounded_identifier(value, 128))
    {
        return Some("acceptance_refs");
    }
    None
}

pub fn validate_artifact(artifact: &Artifact) -> Option<&'static str> {
    if !valid_bounded_identifier(&artifact.artifact_id, 128)
        || !valid_bounded_identifier(&artifact.project_id, 128)
        || artifact.revision == 0
        || artifact.validity_revision == 0
    {
        return Some("artifact");
    }
    if let Some(hash) = &artifact.content_hash {
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some("artifact_hash");
        }
    }
    if let Some(name) = &artifact.logical_name {
        if clean_metadata(name, 256).as_deref() != Some(name.as_str()) {
            return Some("artifact_name");
        }
    }
    if artifact
        .source_assignment
        .as_deref()
        .is_some_and(|value| !valid_bounded_identifier(value, 128))
    {
        return Some("artifact_source");
    }
    match artifact.validity {
        ArtifactValidity::Valid if artifact.validity_reason.is_some() => {
            return Some("artifact_validity");
        }
        ArtifactValidity::Invalidated
            if artifact.validity_reason.as_deref().is_none_or(|reason| {
                clean_metadata(reason, MAX_SUMMARY_BYTES).as_deref() != Some(reason)
            }) =>
        {
            return Some("artifact_validity");
        }
        _ => {}
    }
    None
}

pub fn validate_evidence(evidence: &Evidence) -> Option<&'static str> {
    if !valid_bounded_identifier(&evidence.evidence_id, 128)
        || !valid_evidence_source(&evidence.source)
        || clean_metadata(&evidence.summary, MAX_SUMMARY_BYTES).as_deref()
            != Some(evidence.summary.as_str())
        || evidence
            .acceptance_id
            .as_deref()
            .is_some_and(|value| !valid_bounded_identifier(value, 128))
        || evidence
            .agent_instance
            .as_ref()
            .is_some_and(|instance| !instance.has_required_identity())
    {
        return Some("evidence");
    }
    if evidence
        .content_hash
        .as_deref()
        .is_some_and(|hash| hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return Some("evidence_hash");
    }
    None
}

fn valid_evidence_source(source: &str) -> bool {
    if let Some(work_id) = source.strip_prefix("local_user:") {
        return crate::coordination::plan::valid_id(work_id);
    }
    clean_metadata(source, 256).as_deref() == Some(source)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manual_evidence_source_keeps_only_typed_work_identity() {
        let mut evidence = Evidence {
            evidence_id: "ev_1".into(),
            kind: EvidenceKind::ManualConfirmation,
            source: format!("local_user:work_{}", uuid::Uuid::new_v4().simple()),
            agent_instance: None,
            observed_at: chrono::Utc::now(),
            acceptance_id: None,
            summary: "用户确认的证据".into(),
            content_hash: None,
            valid: true,
        };
        assert!(validate_evidence(&evidence).is_none());
        evidence.source = "local_user:sk-proj-AbCdEfGhIjKlMnOpQrStUvWxYz1234567890".into();
        assert!(validate_evidence(&evidence).is_some());
    }

    fn criterion() -> AcceptanceCriterion {
        AcceptanceCriterion::new("test", "cargo test passes").expect("criterion")
    }

    fn work_item() -> WorkItem {
        let criteria = vec![criterion()];
        let goal_summary = "更新 API 契约".to_owned();
        WorkItem {
            work_item_id: "wi_1".into(),
            owner_device_id: "device-a".into(),
            coordinator_epoch: 1,
            plan_id: None,
            plan_revision: None,
            mode: WorkItemMode::Managed,
            project_id: Some("prj_1".into()),
            parent_id: None,
            goal_hash: stable_hash(&goal_summary),
            goal_summary,
            acceptance_criteria: criteria,
            current_acceptance_id: None,
            mandate_id: Some("mnd_1".into()),
            inputs: vec![],
            declared_write_scope: vec![],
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
    fn goal_summary_must_already_be_scrubbed() {
        let mut item = work_item();
        assert_eq!(validate_work_item(&item), None);
        item.goal_summary = "AKIA9a0G2w8l4beaUCgs".to_owned();
        assert_eq!(validate_work_item(&item), Some("work_item_text"));
    }

    #[test]
    fn ended_work_item_requires_an_outcome() {
        let mut item = work_item();
        item.lifecycle = WorkLifecycle::Ended;
        assert_eq!(validate_work_item(&item), Some("work_item_outcome"));
        item.outcome = Some(WorkOutcome::Stopped);
        assert_eq!(validate_work_item(&item), None);
    }

    #[test]
    fn managed_work_item_requires_a_mandate_reference() {
        let mut item = work_item();
        item.mandate_id = None;
        assert_eq!(validate_work_item(&item), Some("work_item_mandate"));
    }

    #[test]
    fn acceptance_withdrawal_requires_reason_and_time() {
        let mut record = AcceptanceRecord {
            acceptance_id: "acc_1".into(),
            work_item_id: "wi_1".into(),
            generation: 1,
            plan_revision: None,
            criteria_hash: "a".repeat(64),
            artifacts: vec![],
            evidence_refs: vec![],
            status: AcceptanceStatus::Withdrawn,
            created_at: Utc::now(),
            withdrawn_at: None,
            withdrawal_reason: None,
            revision: 2,
        };
        assert_eq!(validate_acceptance(&record), Some("acceptance_withdrawal"));
        record.withdrawn_at = Some(Utc::now());
        record.withdrawal_reason = Some("evidence invalidated".into());
        assert_eq!(validate_acceptance(&record), None);
    }

    #[test]
    fn mandate_project_ids_are_identifiers_not_secret_text() {
        let mandate = Mandate {
            mandate_id: "mnd_1".into(),
            source_trigger_id: None,
            plan_id: None,
            plan_revision: None,
            approved_plan_hash: None,
            strength: MandateStrength::Explicit,
            project_scope: vec![format!("prj_{}", "a".repeat(32))],
            action_scope: vec![ActionScope::Edit],
            resource_scope: vec![],
            policy_version: "test-v1".into(),
            matched_rules: vec![],
            status: MandateStatus::Active,
            revision: 1,
            created_at: Utc::now(),
        };
        assert_eq!(validate_mandate(&mandate), None);
    }

    #[test]
    fn matched_rule_references_are_typed_and_legacy_text_stays_strict() {
        let mut mandate = Mandate {
            mandate_id: "mnd_1".into(),
            source_trigger_id: None,
            plan_id: None,
            plan_revision: None,
            approved_plan_hash: None,
            strength: MandateStrength::Inferred,
            project_scope: vec!["prj_1".into()],
            action_scope: vec![ActionScope::Read, ActionScope::Dispatch],
            resource_scope: vec![],
            policy_version: "test-v1".into(),
            matched_rules: vec![],
            status: MandateStatus::Active,
            revision: 1,
            created_at: Utc::now(),
        };
        let id = "rule_a1714a7b-6c54-418e-a31c-4b97c9c0ec53";
        let hash = stable_hash(&"written-rule");
        mandate.matched_rules = vec![format!("{id}:1:{hash}")];
        assert_eq!(validate_mandate(&mandate), None);
        mandate.matched_rules = vec!["explicit-user-request".into()];
        assert_eq!(validate_mandate(&mandate), None);
        for invalid in [
            format!("{id}:0:{hash}"),
            format!("{id}:01:{hash}"),
            format!("{id}:18446744073709551616:{hash}"),
            format!("{id}:1:invalid-hash"),
            format!("sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789:1:{hash}"),
            "sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789".into(),
        ] {
            mandate.matched_rules = vec![invalid];
            assert_eq!(validate_mandate(&mandate), Some("mandate_text"));
        }
    }

    #[test]
    fn criteria_hash_is_stable_across_rebuilds() {
        let item = work_item();
        let before = item.criteria_hash();
        let mut rebuilt = item;
        rebuilt.revision = 9;
        assert_eq!(before, rebuilt.criteria_hash());
    }
}
