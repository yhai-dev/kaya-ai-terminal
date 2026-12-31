// 任务调度权威切换与 legacy 快照迁移(阶段三 Task 5;spec §7)。
// 输入只包含脱敏摘要、结构化证据与稳定身份，不包含用户正文或终端输出。

use serde::{Deserialize, Serialize};

use crate::coordination::capabilities::stable_hash;
use crate::coordination::model::{AgentInstanceKey, SchedulingAuthoritySnapshot};
use crate::coordination::work::{AcceptanceCriterion, ActionScope, ArtifactRef, Evidence};

pub const LEGACY_WRITER_GATE_V1: &str = "legacy-writer-gate-v1";
pub const MAX_MIGRATION_RECORDS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutoverDirection {
    Forward,
    Reverse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutoverStatus {
    pub snapshot: SchedulingAuthoritySnapshot,
    pub direction: Option<CutoverDirection>,
    pub legacy_gate_version: Option<String>,
    pub coordination_writes: bool,
    pub reverse_ready: bool,
    pub reverse_checkpoint: Option<String>,
    pub reconciliation_required: Vec<LegacyReconciliationRequired>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyReconciliationRequired {
    pub work_item_id: String,
    pub work_revision: u64,
    pub goal_summary: String,
}

/// 只能由本机用户明确核对后提交；不构成任务验收或任何执行许可。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyReconciliationInput {
    pub expected_writer_epoch: u64,
    pub work_item_id: String,
    pub expected_work_revision: u64,
    pub evidence_summary: String,
    pub confirmed_execution_ended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyRecordState {
    Pending,
    Running,
    Done,
    Failed,
    SensingFailed,
    EnvBlocked,
}

impl LegacyRecordState {
    pub fn is_failed(self) -> bool {
        matches!(self, Self::Failed | Self::SensingFailed | Self::EnvBlocked)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyDelivery {
    NeverDispatched,
    MaybeDelivered,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyRemoteLink {
    Up,
    Down,
}

impl LegacyRemoteLink {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyMandateEvidence {
    pub original_request_hash: String,
    pub scope_evidence_hash: String,
    pub action_scope: Vec<ActionScope>,
    pub resource_scope: Vec<String>,
    pub policy_version: String,
    pub matched_rules: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LegacyAcceptance {
    pub criteria: Vec<AcceptanceCriterion>,
    pub artifacts: Vec<ArtifactRef>,
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LegacyMigrationRecord {
    pub source_record_id: String,
    pub goal_summary: String,
    pub project_id: Option<String>,
    pub agent_instance: Option<AgentInstanceKey>,
    pub state: LegacyRecordState,
    pub delivery: LegacyDelivery,
    pub adopted: bool,
    pub remote_link: Option<LegacyRemoteLink>,
    pub remote_task_id: Option<String>,
    pub dispatched_at_ms: Option<u64>,
    pub attempts: u32,
    pub fail_cause: Option<String>,
    pub declared_write_scope: Vec<String>,
    pub required_resources: Vec<String>,
    pub mandate: Option<LegacyMandateEvidence>,
    pub terminal_evidence: Option<Evidence>,
    pub acceptance: Option<LegacyAcceptance>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LegacyMigrationBatch {
    pub migration_batch_id: String,
    pub records: Vec<LegacyMigrationRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationRecordOutcome {
    pub source_record_hash: String,
    pub work_item_id: String,
    pub claim_id: Option<String>,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationImportOutcome {
    pub migration_batch_id: String,
    pub duplicate: bool,
    pub records: Vec<MigrationRecordOutcome>,
    pub status: CutoverStatus,
}

pub fn legacy_record_hash(record: &LegacyMigrationRecord) -> String {
    stable_hash(record)
}

pub fn legacy_batch_hash(records: &[LegacyMigrationRecord]) -> String {
    let mut hashes = records.iter().map(legacy_record_hash).collect::<Vec<_>>();
    hashes.sort();
    stable_hash(&hashes)
}

pub fn migrated_id(prefix: &str, owner_device_id: &str, source_record_id: &str) -> String {
    let hash = stable_hash(&(prefix, owner_device_id, source_record_id));
    format!("{prefix}_mig_{}", &hash[..32])
}
