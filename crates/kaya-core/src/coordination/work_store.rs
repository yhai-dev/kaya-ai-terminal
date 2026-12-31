use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row};
use serde::de::DeserializeOwned;
use serde::Serialize;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::coordination::capabilities::{
    AuthorizedRoot, CapabilityScanOutcome, CapabilitySnapshot, CapabilitySnapshotState,
    ProjectAccessGrant, ScanDiagnostic,
};
use crate::coordination::cutover::{CutoverStatus, LegacyMigrationBatch, MigrationImportOutcome};
use crate::coordination::execution::{
    ClaimExecutionState, ClaimOccupancy, DispatchOutcome, ExecutionClaim, ExecutionReceiptOutcome,
    ExecutionRequest, ExecutionReservation, ExecutionResponse, ReceiptState,
    ReleaseExecutionRequest, ReleaseReason, ReservationState,
};
use crate::coordination::model::{
    Project, ProjectEnrollment, ProjectKind, SchedulingAuthority, SchedulingAuthoritySnapshot,
};
use crate::coordination::outbox::{
    ExecutionGateCheckpoint, ExecutionGateFacts, ExecutionOutboxEffect, OutboxEffect, OutboxState,
    MAX_OUTBOX_EFFECTS_PER_EVENT,
};
use crate::coordination::source::{
    valid_bounded_identifier, valid_payload_ref, ConsumeEventCommand, ConsumeEventReceipt,
    Decision, SourceCursor, Trigger, MAX_EVENT_ID_BYTES, MAX_THREAD_IDS, MAX_WORK_REFS,
};
use crate::coordination::work::{
    AcceptanceRecord, Artifact, ArtifactValidity, Assignment, AssignmentEndReason, AssignmentState,
    Attention, Evidence, EvidenceKind, Mandate, Subscription, WaitingOn, WorkCounts, WorkItem,
};
use crate::coordination::work_store::store_dispatch::DispatchCommand;
use crate::coordination::work_store::store_execution::{ReservationTarget, ReserveOutcome};
use crate::coordination::work_store::store_lifecycle::BeginAssignmentCommand;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod codex_grants;
pub mod gate_epoch;
#[cfg(test)]
mod gate_receipt_tests;

/// 仅存内存的许可回执；对应数据库的任意提交都会同步使旧回执失效。
#[derive(Clone)]
pub struct GateReceipt {
    epoch: std::sync::Arc<gate_epoch::GateEpoch>,
    version: u64,
    cwd: Option<(Option<String>, u64)>,
}

impl GateReceipt {
    /// 只能由执行端actor绑定同轮裁决的内存cwd；不参与持久化或wire。
    pub(crate) fn bind_cwd(
        mut self,
        entry: &crate::agents::state_registry::AgentInstanceState,
    ) -> Self {
        self.cwd = Some((entry.cwd.clone(), entry.cwd_revision()));
        self
    }

    pub fn matches_cwd(&self, entry: &crate::agents::state_registry::AgentInstanceState) -> bool {
        self.cwd.as_ref().is_some_and(|(expected, revision)| {
            expected.as_deref() == entry.cwd.as_deref() && *revision == entry.cwd_revision()
        })
    }

    pub fn is_current(&self) -> bool {
        self.version != 0 && self.version != u64::MAX && self.epoch.current() == self.version
    }
}

impl std::fmt::Debug for GateReceipt {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output
            .debug_struct("GateReceipt")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

const SCHEMA_VERSION: u32 = 7;
const CODEX_HOME_REVOCATION_PREFIX: &str = "codex-home-revocation/";
const CAPABILITY_SCHEMA_SQL: &str = "CREATE TABLE project_access_grants (
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    agent_id TEXT NOT NULL,
    include_user_config INTEGER NOT NULL,
    user_roots_json TEXT NOT NULL,
    extra_roots_json TEXT NOT NULL,
    granted_at TEXT NOT NULL,
    revision INTEGER NOT NULL,
    PRIMARY KEY(project_id, agent_id)
);
CREATE TABLE capability_snapshots (
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    agent_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    content_hash TEXT NOT NULL,
    snapshot_json TEXT NOT NULL,
    observed_at TEXT NOT NULL,
    stale_after TEXT NOT NULL,
    last_attempt_at TEXT NOT NULL,
    state TEXT NOT NULL,
    diagnostics_json TEXT NOT NULL,
    PRIMARY KEY(project_id, agent_id)
);";
const WORK_SCHEMA_SQL: &str = "CREATE TABLE mandates (
    mandate_id TEXT PRIMARY KEY,
    source_trigger_id TEXT,
    plan_id TEXT,
    plan_revision INTEGER,
    approved_plan_hash TEXT,
    strength TEXT NOT NULL,
    project_scope_json TEXT NOT NULL,
    action_scope_json TEXT NOT NULL,
    resource_scope_json TEXT NOT NULL,
    policy_version TEXT NOT NULL,
    matched_rules_json TEXT NOT NULL,
    status TEXT NOT NULL,
    revision INTEGER NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE work_items (
    work_item_id TEXT PRIMARY KEY,
    owner_device_id TEXT NOT NULL,
    coordinator_epoch INTEGER NOT NULL,
    plan_id TEXT,
    plan_revision INTEGER,
    mode TEXT NOT NULL,
    project_id TEXT,
    parent_id TEXT,
    goal_summary TEXT NOT NULL,
    goal_hash TEXT NOT NULL,
    acceptance_criteria_json TEXT NOT NULL,
    current_acceptance_id TEXT,
    mandate_id TEXT,
    inputs_json TEXT NOT NULL,
    declared_write_scope_json TEXT NOT NULL,
    required_resources_json TEXT NOT NULL,
    legacy_evidence_json TEXT,
    lifecycle TEXT NOT NULL,
    outcome TEXT,
    waiting_on TEXT NOT NULL,
    attention TEXT,
    revision INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX work_items_lifecycle_idx ON work_items(lifecycle);
CREATE INDEX work_items_owner_idx ON work_items(owner_device_id);
CREATE TABLE assignments (
    assignment_id TEXT PRIMARY KEY,
    work_item_id TEXT NOT NULL REFERENCES work_items(work_item_id),
    agent_instance_json TEXT NOT NULL,
    mode TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    state TEXT NOT NULL,
    recovery_of TEXT,
    claim_id TEXT,
    active_children INTEGER NOT NULL,
    latest_report_json TEXT,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    end_reason TEXT,
    revision INTEGER NOT NULL
);
CREATE INDEX assignments_work_item_idx ON assignments(work_item_id);
CREATE TABLE execution_reservations (
    reservation_id TEXT PRIMARY KEY,
    assignment_id TEXT NOT NULL REFERENCES assignments(assignment_id),
    owner_device_id TEXT NOT NULL,
    coordinator_epoch INTEGER NOT NULL,
    execution_device_id TEXT NOT NULL,
    agent_instance_json TEXT NOT NULL,
    resource_scope_json TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    state TEXT NOT NULL,
    claim_id TEXT,
    execution_epoch INTEGER,
    claim_revision INTEGER,
    denial_code TEXT,
    revision INTEGER NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX reservations_assignment_idx ON execution_reservations(assignment_id);
CREATE TABLE execution_claims (
    claim_id TEXT PRIMARY KEY,
    reservation_id TEXT,
    current_assignment_id TEXT NOT NULL,
    coordinator_device_id TEXT NOT NULL,
    coordinator_epoch INTEGER NOT NULL,
    execution_device_id TEXT NOT NULL,
    execution_epoch INTEGER NOT NULL,
    agent_instance_json TEXT NOT NULL,
    agent_device_id TEXT NOT NULL,
    pane_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    generation TEXT NOT NULL,
    resource_scope_json TEXT NOT NULL,
    execution_state TEXT NOT NULL,
    occupancy TEXT NOT NULL,
    confirmed INTEGER NOT NULL,
    release_reason TEXT,
    release_evidence_id TEXT,
    created_at TEXT NOT NULL,
    released_at TEXT,
    revision INTEGER NOT NULL
);
CREATE UNIQUE INDEX execution_claims_held_instance_idx
    ON execution_claims(execution_device_id, agent_device_id, pane_id, agent_id, generation)
    WHERE occupancy = 'held';
CREATE INDEX execution_claims_device_idx
    ON execution_claims(execution_device_id, occupancy);
CREATE INDEX execution_claims_assignment_idx
    ON execution_claims(current_assignment_id);
CREATE TABLE acceptance_records (
    acceptance_id TEXT PRIMARY KEY,
    work_item_id TEXT NOT NULL REFERENCES work_items(work_item_id),
    generation INTEGER NOT NULL,
    plan_revision INTEGER,
    criteria_hash TEXT NOT NULL,
    artifacts_json TEXT NOT NULL,
    evidence_refs_json TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    withdrawn_at TEXT,
    withdrawal_reason TEXT,
    revision INTEGER NOT NULL,
    UNIQUE(work_item_id, generation)
);
CREATE TABLE artifacts (
    artifact_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    project_id TEXT NOT NULL,
    logical_name TEXT,
    revision INTEGER NOT NULL,
    content_hash TEXT,
    source_assignment TEXT,
    validity TEXT NOT NULL,
    validity_revision INTEGER NOT NULL,
    validity_reason TEXT,
    created_at TEXT NOT NULL
);
CREATE TABLE evidence (
    evidence_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    source TEXT NOT NULL,
    agent_instance_json TEXT,
    observed_at TEXT NOT NULL,
    acceptance_id TEXT,
    summary TEXT NOT NULL,
    content_hash TEXT,
    valid INTEGER NOT NULL
);
CREATE TABLE subscriptions (
    work_item_id TEXT NOT NULL REFERENCES work_items(work_item_id),
    thread_id TEXT NOT NULL,
    mode TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY(work_item_id, thread_id)
);
CREATE INDEX subscriptions_thread_idx ON subscriptions(thread_id);
CREATE UNIQUE INDEX subscriptions_owner_thread_idx ON subscriptions(thread_id)
    WHERE mode = 'owner';
CREATE TABLE execution_requests (
    owner_device_id TEXT NOT NULL,
    reservation_id TEXT NOT NULL,
    coordinator_epoch INTEGER NOT NULL,
    assignment_id TEXT NOT NULL,
    agent_instance_json TEXT NOT NULL,
    resource_scope_json TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    state TEXT NOT NULL,
    claim_id TEXT,
    execution_epoch INTEGER,
    claim_revision INTEGER,
    denial_code TEXT,
    received_at TEXT NOT NULL,
    revision INTEGER NOT NULL,
    PRIMARY KEY(owner_device_id, reservation_id)
);
CREATE INDEX execution_requests_assignment_idx ON execution_requests(assignment_id);
CREATE TABLE execution_effect_receipts (
    effect_id TEXT NOT NULL,
    owner_device_id TEXT NOT NULL,
    assignment_id TEXT NOT NULL,
    reservation_id TEXT NOT NULL,
    coordinator_epoch INTEGER NOT NULL,
    execution_device_id TEXT NOT NULL,
    execution_epoch INTEGER NOT NULL,
    claim_id TEXT,
    claim_revision INTEGER,
    agent_instance_json TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL,
    state TEXT NOT NULL,
    result_code TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    received_at TEXT NOT NULL,
    PRIMARY KEY(owner_device_id, effect_id)
);
CREATE TABLE execution_outbox_effects (
    effect_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    work_item_id TEXT NOT NULL,
    assignment_id TEXT,
    reservation_id TEXT,
    owner_device_id TEXT NOT NULL,
    coordinator_epoch INTEGER NOT NULL,
    execution_device_id TEXT,
    execution_epoch INTEGER,
    claim_id TEXT,
    claim_revision INTEGER,
    mandate_revision INTEGER,
    work_revision INTEGER NOT NULL,
    payload_ref TEXT NOT NULL,
    dependency_fingerprint TEXT,
    state TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    not_before TEXT,
    created_at TEXT NOT NULL
);
CREATE INDEX execution_outbox_state_idx ON execution_outbox_effects(state);
CREATE INDEX execution_outbox_work_item_idx ON execution_outbox_effects(work_item_id);
CREATE TABLE migration_batches (
    batch_id TEXT PRIMARY KEY,
    source_hash TEXT NOT NULL UNIQUE,
    imported_at TEXT NOT NULL,
    record_count INTEGER NOT NULL,
    state TEXT NOT NULL
);
CREATE TABLE migration_records (
    batch_id TEXT NOT NULL REFERENCES migration_batches(batch_id),
    source_record_hash TEXT NOT NULL,
    work_item_id TEXT NOT NULL,
    claim_id TEXT,
    state TEXT NOT NULL,
    PRIMARY KEY(batch_id, source_record_hash)
);";
const ACTOR_QUEUE_CAPACITY: usize = 256;
const MAX_REASON_CODE_BYTES: usize = 64;
const MAX_POLICY_VERSION_BYTES: usize = 64;

mod store_adopt;
pub(crate) mod store_completion;
pub(crate) mod store_cutover;
mod store_device_review;
pub(crate) mod store_dispatch;
pub(crate) mod store_execution;
pub(crate) mod store_lifecycle;
mod store_managed_exit;
pub mod store_observed;
pub mod store_plan;
pub mod store_proactivity;
pub(crate) mod store_progress;
pub(crate) mod store_release;
pub mod store_router;
mod store_runtime_config;
pub(crate) mod store_scheduler_projection;
pub(crate) mod store_scheduling;
mod store_speculation;
mod store_user_evidence;
mod store_work;
pub mod store_work_refs;

#[derive(Debug, Error)]
pub enum CoordinationError {
    #[error("event identity conflicts with the persisted trigger")]
    EventIdentityConflict,
    #[error("source event is older than the persisted cursor")]
    StaleSourceEvent,
    #[error("invalid source event: {0}")]
    InvalidSourceEvent(&'static str),
    #[error("source event identity is unavailable")]
    SourceEventUnavailable,
    #[error("coordination engine is unavailable")]
    CoordinationUnavailable,
    #[error("unsupported scheduling authority for phase 1")]
    UnsupportedSchedulingAuthority,
    #[error("unsupported coordination view")]
    UnsupportedView,
    #[error("unknown agent instance")]
    UnknownInstance,
    #[error("project identity conflicts with the persisted project")]
    ProjectIdentityConflict,
    #[error("unknown project")]
    UnknownProject,
    #[error("project revision conflicts with the persisted project")]
    ProjectRevisionConflict,
    #[error("project access grant revision conflicts with the persisted grant")]
    GrantRevisionConflict,
    #[error("project is not enrolled for this agent")]
    ProjectNotEnrolled,
    #[error("capability scan failed")]
    CapabilityScanFailed,
    #[error("unknown work entity")]
    UnknownWorkEntity,
    #[error("work entity revision conflicts with the persisted value")]
    WorkRevisionConflict,
    #[error("task writes are not allowed under the current scheduling authority")]
    WorkWriteDenied,
    #[error("cutover conflicts with the persisted scheduling state")]
    CutoverStateConflict,
    #[error("invalid cutover input: {0}")]
    InvalidCutover(&'static str),
    #[error("reverse migration checkpoint conflicts with the persisted work graph")]
    ReverseCheckpointConflict,
    #[error("invalid legacy migration input: {0}")]
    InvalidMigration(&'static str),
    #[error("legacy migration batch conflicts with the persisted import")]
    MigrationConflict,
    #[error("execution reservation is busy or denied")]
    ExecutionConflict,
    #[error("invalid work entity: {0}")]
    InvalidWorkEntity(&'static str),
    #[error("coordination storage is corrupt: {0}")]
    StorageCorrupt(&'static str),
    #[error("coordination storage failure")]
    Storage(#[source] rusqlite::Error),
}

impl CoordinationError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::EventIdentityConflict => "event_identity_conflict",
            Self::StaleSourceEvent => "stale_source_event",
            Self::InvalidSourceEvent(_) => "invalid_source_event",
            Self::SourceEventUnavailable => "source_event_unavailable",
            Self::CoordinationUnavailable => "coordination_unavailable",
            Self::UnsupportedSchedulingAuthority => "unsupported_scheduling_authority",
            Self::UnsupportedView => "unsupported_view",
            Self::UnknownInstance => "unknown_instance",
            Self::ProjectIdentityConflict => "project_identity_conflict",
            Self::UnknownProject => "unknown_project",
            Self::ProjectRevisionConflict => "project_revision_conflict",
            Self::GrantRevisionConflict => "grant_revision_conflict",
            Self::ProjectNotEnrolled => "project_not_enrolled",
            Self::CapabilityScanFailed => "capability_scan_failed",
            Self::UnknownWorkEntity => "unknown_work_entity",
            Self::WorkRevisionConflict => "work_revision_conflict",
            Self::WorkWriteDenied => "work_write_denied",
            Self::CutoverStateConflict => "cutover_state_conflict",
            Self::InvalidCutover(_) => "invalid_cutover",
            Self::ReverseCheckpointConflict => "reverse_checkpoint_conflict",
            Self::InvalidMigration(_) => "invalid_migration",
            Self::MigrationConflict => "migration_conflict",
            Self::ExecutionConflict => "execution_conflict",
            Self::InvalidWorkEntity(_) => "invalid_work_entity",
            Self::StorageCorrupt(_) => "storage_corrupt",
            Self::Storage(_) => "storage_failure",
        }
    }
}

impl From<rusqlite::Error> for CoordinationError {
    fn from(value: rusqlite::Error) -> Self {
        match value {
            rusqlite::Error::IntegralValueOutOfRange(_, _) => {
                Self::StorageCorrupt("integer_out_of_range")
            }
            other => Self::Storage(other),
        }
    }
}

pub type CoordinationResult<T> = Result<T, CoordinationError>;

#[derive(Clone, Default)]
struct ObservationHistoryAck {
    through: u64,
    pending: std::collections::HashSet<u64>,
}
impl ObservationHistoryAck {
    fn mark(&mut self, sequence: u64) -> bool {
        if sequence <= self.through || !self.pending.insert(sequence) {
            return false;
        }
        while self.pending.remove(&(self.through + 1)) {
            self.through += 1;
        }
        true
    }
}

pub struct WorkStore {
    conn: Connection,
    gate_epoch: std::sync::Arc<gate_epoch::GateEpoch>,
    observation_history_ack: std::collections::HashMap<String, ObservationHistoryAck>,
    cancellation_histories: std::collections::HashMap<
        String,
        std::sync::Arc<crate::agents::state_registry::CancellationObservationHistory>,
    >,
    input_phases: std::collections::HashMap<
        String,
        std::sync::Weak<crate::coordination::input_phase::OwnedInputPhase>,
    >,
}

impl WorkStore {
    pub fn open(path: impl AsRef<Path>) -> CoordinationResult<Self> {
        let requested_path = path.as_ref();
        let parent = requested_path
            .parent()
            .ok_or(CoordinationError::InvalidSourceEvent("storage_parent"))?;
        std::fs::create_dir_all(parent).map_err(|_| {
            CoordinationError::Storage(rusqlite::Error::InvalidPath(requested_path.to_path_buf()))
        })?;
        if std::fs::symlink_metadata(parent)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(true)
        {
            return Err(CoordinationError::InvalidSourceEvent(
                "storage_parent_symlink",
            ));
        }
        let canonical_parent = parent.canonicalize().map_err(|_| {
            CoordinationError::Storage(rusqlite::Error::InvalidPath(parent.to_path_buf()))
        })?;
        let file_name = requested_path
            .file_name()
            .ok_or(CoordinationError::InvalidSourceEvent("storage_file_name"))?;
        let path = canonical_parent.join(file_name);
        secure_directory(&canonical_parent)?;
        let gate_epoch = gate_epoch::GateEpoch::for_store_path(&path)?;
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        secure_file(&path)?;
        Self::initialize_with_epoch(conn, gate_epoch)
    }

    #[cfg(test)]
    fn initialize(conn: Connection) -> CoordinationResult<Self> {
        Self::initialize_with_epoch(conn, gate_epoch::GateEpoch::memory())
    }

    fn initialize_with_epoch(
        mut conn: Connection,
        gate_epoch: std::sync::Arc<gate_epoch::GateEpoch>,
    ) -> CoordinationResult<Self> {
        // 在schema/PRAGMA等任何写入之前安装；涵盖autocommit、DDL与DELETE整表形态。
        let invalidation = gate_epoch.clone();
        conn.commit_hook(Some(move || {
            invalidation.bump();
            false
        }))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
        let mut version: u32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(CoordinationError::StorageCorrupt(
                "unsupported_schema_version",
            ));
        }
        if version == 0 {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE meta (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                CREATE TABLE sources (
                    source_id TEXT PRIMARY KEY,
                    cursor_sequence INTEGER NOT NULL,
                    cursor_event_id TEXT,
                    revision INTEGER NOT NULL
                );
                CREATE TABLE triggers (
                    trigger_id TEXT PRIMARY KEY,
                    source_id TEXT NOT NULL,
                    source_event_id TEXT NOT NULL,
                    event_fingerprint TEXT NOT NULL,
                    actor_json TEXT NOT NULL,
                    trust TEXT NOT NULL,
                    payload_ref TEXT NOT NULL,
                    thread_ids_json TEXT NOT NULL,
                    observed_at TEXT NOT NULL,
                    disposition TEXT NOT NULL,
                    revision INTEGER NOT NULL,
                    source_sequence INTEGER NOT NULL,
                    consume_revision INTEGER NOT NULL,
                    UNIQUE(source_id, source_event_id)
                );
                CREATE TABLE decisions (
                    decision_id TEXT PRIMARY KEY,
                    trigger_id TEXT NOT NULL UNIQUE REFERENCES triggers(trigger_id),
                    kind TEXT NOT NULL,
                    reason_code TEXT NOT NULL,
                    policy_version TEXT NOT NULL,
                    work_refs_json TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE outbox_effects (
                    effect_id TEXT PRIMARY KEY,
                    trigger_id TEXT NOT NULL REFERENCES triggers(trigger_id),
                    kind TEXT NOT NULL,
                    payload_ref TEXT NOT NULL,
                    state TEXT NOT NULL,
                    attempt INTEGER NOT NULL,
                    work_revision INTEGER NOT NULL,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE projects (
                    project_id TEXT PRIMARY KEY,
                    device_id TEXT NOT NULL,
                    canonical_root TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    parent_id TEXT,
                    aliases_json TEXT NOT NULL,
                    enrollment TEXT NOT NULL,
                    revision INTEGER NOT NULL,
                    UNIQUE(device_id, canonical_root)
                );
                CREATE TABLE project_observed_roots (
                    observed_root TEXT PRIMARY KEY,
                    project_id TEXT NOT NULL REFERENCES projects(project_id)
                );
                CREATE INDEX project_observed_root_project_idx
                    ON project_observed_roots(project_id);
                CREATE INDEX outbox_trigger_idx ON outbox_effects(trigger_id);
                CREATE INDEX outbox_state_idx ON outbox_effects(state);",
            )?;
            tx.execute_batch(CAPABILITY_SCHEMA_SQL)?;
            tx.execute_batch(WORK_SCHEMA_SQL)?;
            tx.execute_batch(store_work_refs::WORK_REFS_SCHEMA_SQL)?;
            tx.execute_batch(store_plan::PLAN_SCHEMA_SQL)?;
            tx.execute_batch(store_proactivity::PROACTIVITY_SCHEMA_SQL)?;
            tx.execute_batch(store_runtime_config::RUNTIME_CONFIG_SCHEMA_SQL)?;
            tx.execute_batch(store_scheduler_projection::SCHEDULER_PROJECTION_SCHEMA_SQL)?;
            tx.execute(
                "INSERT INTO meta(key, value) VALUES
                    ('work_revision', '0'),
                    ('scheduling_authority', 'legacy'),
                    ('task_scheduling_writer_epoch', '0'),
                    ('task_scheduling_tombstone', 'false')",
                [],
            )?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
            version = SCHEMA_VERSION;
        }
        if version == 1 {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE project_observed_roots (
                    observed_root TEXT PRIMARY KEY,
                    project_id TEXT NOT NULL REFERENCES projects(project_id)
                );
                CREATE INDEX project_observed_root_project_idx
                    ON project_observed_roots(project_id);",
            )?;
            tx.pragma_update(None, "user_version", 2)?;
            tx.commit()?;
            version = 2;
        }
        if version == 2 {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(CAPABILITY_SCHEMA_SQL)?;
            tx.pragma_update(None, "user_version", 3)?;
            tx.commit()?;
            version = 3;
        }
        if version == 3 {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(WORK_SCHEMA_SQL)?;
            tx.pragma_update(None, "user_version", 4)?;
            tx.commit()?;
            version = 4;
        }
        if version == 4 {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(store_plan::PLAN_SCHEMA_SQL)?;
            tx.pragma_update(None, "user_version", 5)?;
            tx.commit()?;
            version = 5;
        }
        if version == 5 {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(store_proactivity::PROACTIVITY_SCHEMA_SQL)?;
            tx.execute_batch(store_runtime_config::RUNTIME_CONFIG_SCHEMA_SQL)?;
            tx.execute_batch(store_scheduler_projection::SCHEDULER_PROJECTION_SCHEMA_SQL)?;
            tx.pragma_update(None, "user_version", 6)?;
            tx.commit()?;
            version = 6;
        }
        if version == 6 {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute_batch(store_work_refs::WORK_REFS_SCHEMA_SQL)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
            version = SCHEMA_VERSION;
        }
        debug_assert_eq!(version, SCHEMA_VERSION);
        conn.execute_batch(store_device_review::SCHEMA)?;
        conn.execute_batch(store_runtime_config::RUNTIME_CONFIG_SCHEMA_SQL)?;
        conn.execute_batch(store_scheduler_projection::SCHEDULER_PROJECTION_SCHEMA_SQL)?;
        // v6未发布：fresh、迁移和早期v6使用同一份语义进展账。
        conn.execute_batch(store_progress::PROGRESS_SCHEMA_SQL)?;
        store_proactivity::retire_watchdogs(&mut conn)?;
        Ok(Self {
            conn,
            gate_epoch,
            input_phases: Default::default(),
            cancellation_histories: Default::default(),
            observation_history_ack: Default::default(),
        })
    }

    /// 幂等收敛跨机遗留状态，不删除历史表，也不影响纯本机进行中状态：
    /// 仍为 `held` 的跨机 Claim 仅当存在精确绑定的权威零送达 `ev_cancel_v2_` 证明时才释放；
    /// 已在升级前落盘为 `released` 的 Claim 仍由后续对账收敛其预留/请求/Assignment；
    /// 其余结果未知的远端 Claim 保持 `held` 且标记为 `unknown`，`unknown` 回执与非零 `active_children`
    /// 绝不伪造终结，受影响的本机开放工作统一收敛为等待人工核验（`waiting_on = person`）。
    pub fn recover(&mut self, self_device_id: &str) -> CoordinationResult<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = format_timestamp(Utc::now());
        let mut converged = 0usize;

        // Apple Silicon 的宿主身份可能在上次启动中已创建。按工作逐项识别，
        // 不依赖首次建文件的瞬时标记，也不读取工作区的 device.json 或 peers.json。
        if crate::agents::SYSTEM_CODEX_PLATFORM {
            converged += store_device_review::stage_tx(&tx, self_device_id, &now)?;
        }

        // 1. 仅未离机的 pending 跨机 outbox 可确证未投递并丢弃；executing 必须转为 ambiguous 保留现场。
        //    修改前先收集受影响的本机 work_item_id，确保仅靠 Step 1 收敛的跨机 outbox 仍进入 Step 7。
        let mut affected_local_work_items: std::collections::BTreeSet<String> = {
            let mut query = tx.prepare(
                "SELECT DISTINCT work_item_id
                 FROM execution_outbox_effects
                 WHERE owner_device_id = ?1
                   AND state IN ('pending', 'executing')
                   AND (
                       kind = 'peer_send'
                       OR (execution_device_id IS NOT NULL AND execution_device_id != ?1)
                   )",
            )?;
            let ids = query
                .query_map(params![self_device_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            ids.into_iter().collect()
        };
        converged += tx.execute(
            "UPDATE execution_outbox_effects
             SET state = 'dropped'
             WHERE state = 'pending'
               AND (
                   kind = 'peer_send'
                   OR owner_device_id != ?1
                   OR (execution_device_id IS NOT NULL AND execution_device_id != ?1)
               )",
            params![self_device_id],
        )?;
        converged += tx.execute(
            "UPDATE execution_outbox_effects
             SET state = 'ambiguous'
             WHERE state = 'executing'
               AND (
                   kind = 'peer_send'
                   OR owner_device_id != ?1
                   OR (execution_device_id IS NOT NULL AND execution_device_id != ?1)
               )",
            params![self_device_id],
        )?;

        // 2. 不得改写 execution_effect_receipts：unknown 回执原样保留。

        // 3. 逐条检查跨机 held Claim：仅存在精确绑定零送达 ev_cancel_v2_ 证明时才释放，否则保持 held + unknown。
        let held_claim_ids = {
            let mut query = tx.prepare(
                "SELECT claim_id
                 FROM execution_claims
                 WHERE occupancy = 'held'
                 ORDER BY created_at ASC, claim_id ASC",
            )?;
            let ids = query
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            ids
        };
        for claim_id in held_claim_ids {
            let Some(claim) = store_execution::read_claim_tx(&tx, &claim_id)? else {
                continue;
            };
            if !is_cross_device_claim(&claim, self_device_id) {
                continue;
            }
            if let Some(work_item_id) =
                local_work_item_for_assignment(&tx, &claim.current_assignment_id, self_device_id)?
            {
                affected_local_work_items.insert(work_item_id);
            }

            if let Some((reason, evidence_id)) = find_recovery_release_proof(&tx, &claim)? {
                if let Some(assignment) =
                    store_work::read_assignment_tx(&tx, &claim.current_assignment_id)?
                {
                    if assignment.state != AssignmentState::Ended {
                        converged += close_assignment_with_reason_tx(
                            &tx,
                            &assignment.assignment_id,
                            release_reason_end_reason(reason),
                            &now,
                        )?;
                    }
                }
                store_execution::release_execution_claim_tx(
                    &tx,
                    &claim.claim_id,
                    reason,
                    Some(&evidence_id),
                    claim.revision,
                )?;
                converged += 1;
            } else if claim.execution_state != ClaimExecutionState::Unknown {
                let unknown_text = store_work::enum_text(&ClaimExecutionState::Unknown)?;
                converged += tx.execute(
                    "UPDATE execution_claims
                     SET execution_state = ?1,
                         revision = revision + 1
                     WHERE claim_id = ?2
                       AND occupancy = 'held'
                       AND execution_state != ?1",
                    params![unknown_text, claim.claim_id],
                )?;
            }
        }

        // 4. 逐条检查非终态跨机 Reservation：仅在关联 Claim 完整终结或有零投递/拒收证明时收口。
        let open_reservation_ids = {
            let mut query = tx.prepare(
                "SELECT reservation_id
                 FROM execution_reservations
                 WHERE state IN ('prepared', 'accepted', 'release_requested', 'unknown')
                 ORDER BY created_at ASC, reservation_id ASC",
            )?;
            let ids = query
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            ids
        };
        for reservation_id in open_reservation_ids {
            let Some(reservation) = store_dispatch::read_reservation_tx(&tx, &reservation_id)?
            else {
                continue;
            };
            if !is_cross_device_reservation(&reservation, self_device_id) {
                continue;
            }
            if reservation.owner_device_id == self_device_id {
                if let Some(work_item_id) =
                    local_work_item_for_assignment(&tx, &reservation.assignment_id, self_device_id)?
                {
                    affected_local_work_items.insert(work_item_id);
                }
            }
            converged += reconcile_cross_device_reservation(&tx, &reservation)?;
        }

        // 5. 逐条检查非终态跨机 execution_requests：仅关联 Claim 已获证明释放或预留权威拒收时收口。
        let open_request_keys = {
            let mut query = tx.prepare(
                "SELECT owner_device_id, reservation_id
                 FROM execution_requests
                 WHERE state IN ('prepared', 'accepted', 'release_requested', 'unknown')
                 ORDER BY received_at ASC, reservation_id ASC",
            )?;
            let keys = query
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            keys
        };
        for (owner_device_id, reservation_id) in open_request_keys {
            let Some(request) =
                store_execution::read_request_tx(&tx, &owner_device_id, &reservation_id)?
            else {
                continue;
            };
            let reservation = store_dispatch::read_reservation_tx(&tx, &reservation_id)?;
            let cross_device = is_cross_device_request(&request, self_device_id)
                || reservation.as_ref().is_some_and(|item| {
                    request_matches_reservation_identity(&request, item)
                        && is_cross_device_reservation(item, self_device_id)
                });
            if !cross_device {
                continue;
            }
            converged += reconcile_cross_device_request(&tx, &request, reservation.as_ref())?;
        }

        // 6. 逐条检查非终态跨机 Assignment：绝不清零 active_children；仅在已无子树、无 held Claim、
        //    无未知回执且无在途 outbox 并将所有占域/预留权威结清时才收敛为 ended。
        let active_assignments = {
            let mut query = tx.prepare(
                "SELECT a.assignment_id, a.work_item_id, a.agent_instance_json, w.owner_device_id
                 FROM assignments a
                 JOIN work_items w ON w.work_item_id = a.work_item_id
                 WHERE a.state != 'ended'
                 ORDER BY a.started_at ASC, a.assignment_id ASC",
            )?;
            let rows = query
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for (assignment_id, work_item_id, agent_instance_json, owner_device_id) in
            active_assignments
        {
            if owner_device_id != self_device_id
                || instance_device_id(&agent_instance_json).as_deref() != Some(self_device_id)
            {
                if owner_device_id == self_device_id {
                    affected_local_work_items.insert(work_item_id.clone());
                }
                if let Some(end_reason) = assignment_terminable_end_reason(&tx, &assignment_id)? {
                    converged +=
                        close_assignment_with_reason_tx(&tx, &assignment_id, end_reason, &now)?;
                }
            }
        }

        // 7. 补全任何仍停留在 worker / delivery 或带有未结跨机执行但标为 none 的本机开放 WorkItem，
        //    使其绝不卡在假定远端 Worker 还会回报的等待态。
        let open_local_work_items = {
            let mut query = tx.prepare(
                "SELECT work_item_id
                 FROM work_items
                 WHERE owner_device_id = ?1
                   AND lifecycle = 'open'
                   AND waiting_on IN ('delivery', 'worker', 'none')
                 ORDER BY created_at ASC, work_item_id ASC",
            )?;
            let ids = query
                .query_map(params![self_device_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            ids
        };
        for work_item_id in open_local_work_items {
            if affected_local_work_items.contains(&work_item_id)
                || work_item_has_unsettled_cross_device(&tx, &work_item_id, self_device_id)?
            {
                affected_local_work_items.insert(work_item_id);
            }
        }

        for work_item_id in affected_local_work_items {
            if has_active_local_execution(&tx, &work_item_id, self_device_id)? {
                continue;
            }
            let Some(item) = store_work::read_work_item_tx(&tx, &work_item_id)? else {
                continue;
            };
            if item.owner_device_id != self_device_id || !item.is_open() {
                continue;
            }
            let unsettled_cross_device =
                work_item_has_unsettled_cross_device(&tx, &work_item_id, self_device_id)?;
            let needs_transition =
                matches!(item.waiting_on, WaitingOn::Delivery | WaitingOn::Worker)
                    || (item.waiting_on == WaitingOn::None && unsettled_cross_device);
            if !needs_transition {
                continue;
            }
            let next_attention = if item.attention == Some(Attention::Failed)
                || work_item_has_denied_cross_device(&tx, &work_item_id, self_device_id)?
            {
                Attention::Failed
            } else if unsettled_cross_device {
                Attention::Blocked
            } else {
                Attention::Review
            };
            converged += tx.execute(
                "UPDATE work_items
                 SET waiting_on = ?1,
                     attention = ?2,
                     revision = revision + 1,
                     updated_at = ?3
                 WHERE work_item_id = ?4
                   AND owner_device_id = ?5
                   AND lifecycle = 'open'",
                params![
                    store_work::enum_text(&WaitingOn::Person)?,
                    store_work::enum_text(&next_attention)?,
                    now,
                    work_item_id,
                    self_device_id,
                ],
            )?;
        }

        if converged > 0 {
            bump_work_revision(&tx)?;
        }
        tx.commit()?;
        Ok(converged)
    }

    fn gate_receipt(&self) -> GateReceipt {
        GateReceipt {
            epoch: self.gate_epoch.clone(),
            version: self.gate_epoch.current(),
            cwd: None,
        }
    }

    /// 最终许可使用同一SQLite写锁快照，避免别的连接在commit hook与WAL发布之间
    /// 先更新epoch、却让本连接读到旧权限。成功路径只读并ROLLBACK；拒绝时的范围
    /// fence已由savepoint完整写入，必须单独提交，且绝不返回许可。
    pub(crate) fn with_gate_receipt(
        &mut self,
        check: impl FnOnce(&Self) -> CoordinationResult<()>,
    ) -> CoordinationResult<GateReceipt> {
        if !self.conn.is_autocommit() {
            return Err(CoordinationError::WorkWriteDenied);
        }
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let receipt = self.gate_receipt();
        let changes = self.conn.total_changes();
        let result = check(self);
        let scope_fenced = matches!(
            &result,
            Err(CoordinationError::InvalidWorkEntity(
                "actual_scope_violation"
            ))
        );
        // 其它SQL错误不能提交一半的拒绝事实。成功检查也不允许悄悄写库后取得许可。
        if scope_fenced {
            if let Err(error) = self.conn.execute_batch("COMMIT") {
                let _ = self.conn.execute_batch("ROLLBACK");
                return Err(error.into());
            }
            return Err(CoordinationError::InvalidWorkEntity(
                "actual_scope_violation",
            ));
        }
        self.conn.execute_batch("ROLLBACK")?;
        result?;
        if self.conn.total_changes() != changes || !receipt.is_current() {
            return Err(CoordinationError::WorkWriteDenied);
        }
        Ok(receipt)
    }

    pub fn consume_event(
        &mut self,
        command: ConsumeEventCommand,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let receipt = Self::consume_event_tx(&tx, command)?;
        tx.commit()?;
        Ok(receipt)
    }

    pub(super) fn consume_event_tx(
        conn: &Connection,
        command: ConsumeEventCommand,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        let command = command.normalized();
        validate_command(&command)?;
        let fingerprint = command.event_fingerprint();
        let trigger_id = new_id("trg");
        let decision_id = new_id("dec");
        let created_at = Utc::now();
        let effect_ids: Vec<String> = command.outbox.iter().map(|_| new_id("eff")).collect();

        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT trigger_id, event_fingerprint FROM triggers
                 WHERE source_id = ?1 AND source_event_id = ?2",
                params![command.source_id, command.source_event_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((_, persisted_fingerprint)) = existing {
            if persisted_fingerprint != fingerprint {
                return Err(CoordinationError::EventIdentityConflict);
            }
            return read_receipt(conn, &command.source_id, &command.source_event_id, true);
        }

        let current_cursor = read_source_cursor(conn, &command.source_id)?;
        let assigned_sequence =
            match command.cursor_sequence {
                Some(sequence) if sequence <= current_cursor.sequence => {
                    return Err(CoordinationError::StaleSourceEvent);
                }
                Some(sequence) => sequence,
                None => current_cursor.sequence.checked_add(1).ok_or(
                    CoordinationError::StorageCorrupt("source_sequence_overflow"),
                )?,
            };
        let work_revision = read_meta_u64(conn, "work_revision")?
            .checked_add(1)
            .ok_or(CoordinationError::StorageCorrupt("work_revision_overflow"))?;
        let source_sequence = sqlite_i64(assigned_sequence, "source_sequence_overflow")?;
        let revision_i64 = sqlite_i64(work_revision, "work_revision_overflow")?;

        conn.execute(
            "INSERT INTO triggers(
                trigger_id, source_id, source_event_id, event_fingerprint, actor_json,
                trust, payload_ref, thread_ids_json, observed_at, disposition, revision,
                source_sequence, consume_revision
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11, ?12)",
            params![
                trigger_id,
                command.source_id,
                command.source_event_id,
                fingerprint,
                to_json(&command.actor)?,
                to_json(&command.trust)?,
                command.payload_ref,
                to_json(&command.thread_ids)?,
                format_timestamp(command.observed_at),
                to_json(&command.disposition)?,
                source_sequence,
                revision_i64,
            ],
        )?;
        conn.execute(
            "INSERT INTO decisions(
                decision_id, trigger_id, kind, reason_code, policy_version,
                work_refs_json, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                decision_id,
                trigger_id,
                to_json(&command.decision.kind)?,
                command.decision.reason_code,
                command.decision.policy_version,
                to_json(&command.decision.work_refs)?,
                format_timestamp(created_at),
            ],
        )?;
        for (input, effect_id) in command.outbox.iter().zip(effect_ids) {
            conn.execute(
                "INSERT INTO outbox_effects(
                    effect_id, trigger_id, kind, payload_ref, state, attempt,
                    work_revision, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7)",
                params![
                    effect_id,
                    trigger_id,
                    to_json(&input.kind)?,
                    input.payload_ref,
                    to_json(&OutboxState::Pending)?,
                    revision_i64,
                    format_timestamp(created_at),
                ],
            )?;
        }
        conn.execute(
            "INSERT INTO sources(source_id, cursor_sequence, cursor_event_id, revision)
             VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(source_id) DO UPDATE SET
                cursor_sequence = excluded.cursor_sequence,
                cursor_event_id = excluded.cursor_event_id,
                revision = sources.revision + 1",
            params![command.source_id, source_sequence, command.source_event_id],
        )?;
        conn.execute(
            "UPDATE meta SET value = ?2 WHERE key = ?1",
            params!["work_revision", work_revision.to_string()],
        )?;
        read_receipt(conn, &command.source_id, &command.source_event_id, false)
    }

    pub fn find_duplicate(
        &self,
        command: ConsumeEventCommand,
    ) -> CoordinationResult<Option<ConsumeEventReceipt>> {
        let command = command.normalized();
        validate_command(&command)?;
        let fingerprint = command.event_fingerprint();
        let existing: Option<String> = self
            .conn
            .query_row(
                "SELECT event_fingerprint FROM triggers
                 WHERE source_id = ?1 AND source_event_id = ?2",
                params![command.source_id, command.source_event_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(persisted_fingerprint) = existing else {
            return Ok(None);
        };
        if persisted_fingerprint != fingerprint {
            return Err(CoordinationError::EventIdentityConflict);
        }
        read_receipt(
            &self.conn,
            &command.source_id,
            &command.source_event_id,
            true,
        )
        .map(Some)
    }

    pub fn read_inbox(
        &self,
        source_id: &str,
        source_event_id: &str,
    ) -> CoordinationResult<Option<ConsumeEventReceipt>> {
        let exists: Option<String> = self
            .conn
            .query_row(
                "SELECT trigger_id FROM triggers WHERE source_id = ?1 AND source_event_id = ?2",
                params![source_id, source_event_id],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Ok(None);
        }
        read_receipt(&self.conn, source_id, source_event_id, true).map(Some)
    }

    pub fn read_outbox(&self) -> CoordinationResult<Vec<OutboxEffect>> {
        let mut statement = self.conn.prepare(
            "SELECT effect_id, trigger_id, kind, payload_ref, state, attempt,
                    work_revision, created_at
             FROM outbox_effects ORDER BY created_at, effect_id",
        )?;
        let rows = statement.query_map([], row_to_outbox)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn work_revision(&self) -> CoordinationResult<u64> {
        read_meta_u64(&self.conn, "work_revision")
    }

    pub fn source_cursor(&self, source_id: &str) -> CoordinationResult<SourceCursor> {
        read_source_cursor(&self.conn, source_id)
    }

    pub fn ensure_project(
        &mut self,
        project: Project,
        observed_root: Option<String>,
    ) -> CoordinationResult<Project> {
        validate_project(&project)?;
        if observed_root
            .as_ref()
            .is_some_and(|root| !valid_bounded_identifier(root, 4096))
        {
            return Err(CoordinationError::InvalidSourceEvent(
                "project_observed_root",
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(existing) = read_project_with_conn(&tx, &project.project_id)? {
            if existing.device_id != project.device_id
                || existing.canonical_root != project.canonical_root
            {
                return Err(CoordinationError::ProjectIdentityConflict);
            }
        } else {
            let existing_root: Option<String> = tx
                .query_row(
                    "SELECT project_id FROM projects WHERE device_id = ?1 AND canonical_root = ?2",
                    params![project.device_id, project.canonical_root],
                    |row| row.get(0),
                )
                .optional()?;
            if existing_root.is_some() {
                return Err(CoordinationError::ProjectIdentityConflict);
            }
            tx.execute(
                "INSERT INTO projects(
                    project_id, device_id, canonical_root, kind, parent_id,
                    aliases_json, enrollment, revision
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
                params![
                    project.project_id,
                    project.device_id,
                    project.canonical_root,
                    to_json(&project.kind)?,
                    project.parent_id,
                    to_json(&project.aliases)?,
                    to_json(&project.enrollment)?,
                ],
            )?;
        }
        if let Some(observed_root) = observed_root {
            tx.execute(
                "INSERT INTO project_observed_roots(observed_root, project_id)
                 VALUES (?1, ?2)
                 ON CONFLICT(observed_root) DO UPDATE SET project_id = excluded.project_id",
                params![observed_root, project.project_id],
            )?;
        }
        tx.commit()?;
        read_project_with_conn(&self.conn, &project.project_id)?
            .ok_or(CoordinationError::UnknownProject)
    }

    pub fn project(&self, project_id: &str) -> CoordinationResult<Option<Project>> {
        read_project_with_conn(&self.conn, project_id)
    }

    pub fn list_projects(&self) -> CoordinationResult<Vec<Project>> {
        Self::list_projects_from_conn(&self.conn)
    }

    // 授权和项目必须取自同一 SQLite 快照。其他 Agent 的授权不能让 Codex 继续访问。
    pub(crate) fn with_codex_project_snapshot<R>(
        path: &Path,
        project_id: &str,
        submission: bool,
        publish: impl FnOnce(&[Project]) -> R,
    ) -> CoordinationResult<R> {
        let (access, wait, behavior) = if submission {
            // 只持有写入权直到短同步提交结束，不写数据库。其他进程的撤权也经同一写入权。
            (
                OpenFlags::SQLITE_OPEN_READ_WRITE,
                Duration::ZERO,
                rusqlite::TransactionBehavior::Immediate,
            )
        } else {
            (
                OpenFlags::SQLITE_OPEN_READ_ONLY,
                Duration::from_millis(250),
                rusqlite::TransactionBehavior::Deferred,
            )
        };
        let mut conn = Self::open_project_snapshot(path, access)?;
        conn.busy_timeout(wait)?;
        let tx = conn.transaction_with_behavior(behavior)?;
        let _grant = read_grant_with_conn(&tx, project_id, "codex")?
            .ok_or(CoordinationError::ProjectNotEnrolled)?;
        let projects = Self::list_projects_from_conn(&tx)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(home) = codex_grants::home_for_database(path) {
            let project = projects
                .iter()
                .find(|p| p.project_id == project_id)
                .ok_or(CoordinationError::ProjectNotEnrolled)?;
            if !codex_grants::matches(home, project, &_grant) {
                return Err(CoordinationError::ProjectNotEnrolled);
            }
        }
        Ok(publish(&projects))
    }

    fn open_project_snapshot(path: &Path, access: OpenFlags) -> CoordinationResult<Connection> {
        if !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
            return Err(CoordinationError::CoordinationUnavailable);
        }
        let filename = path
            .file_name()
            .ok_or(CoordinationError::CoordinationUnavailable)?;
        let parent = path
            .parent()
            .and_then(|dir| dir.canonicalize().ok())
            .ok_or(CoordinationError::CoordinationUnavailable)?;
        Ok(Connection::open_with_flags(
            parent.join(filename),
            access | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?)
    }

    fn list_projects_from_conn(conn: &Connection) -> CoordinationResult<Vec<Project>> {
        let mut statement = conn.prepare(
            "SELECT project_id, device_id, canonical_root, kind, parent_id,
                    aliases_json, enrollment, revision
             FROM projects ORDER BY project_id",
        )?;
        let rows = statement.query_map([], row_to_project)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub(crate) fn codex_home_revocations(&self) -> CoordinationResult<Vec<(String, u64)>> {
        let mut statement = self
            .conn
            .prepare("SELECT key, value FROM meta WHERE key GLOB 'codex-home-revocation/*'")?;
        let mut rows = statement.query([])?;
        let mut revocations = Vec::new();
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let revision: String = row.get(1)?;
            let project = key
                .strip_prefix(CODEX_HOME_REVOCATION_PREFIX)
                .ok_or(CoordinationError::StorageCorrupt("codex_home_revocation"))?;
            let revision = revision
                .parse()
                .map_err(|_| CoordinationError::StorageCorrupt("codex_home_revocation"))?;
            revocations.push((project.to_owned(), revision));
        }
        Ok(revocations)
    }

    pub fn list_project_roots(&self) -> CoordinationResult<Vec<(String, String)>> {
        let mut statement = self.conn.prepare(
            "SELECT observed_root, project_id FROM project_observed_roots
             ORDER BY observed_root",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn set_project_access(
        &mut self,
        expected_project_revision: u64,
        expected_grant_revision: Option<u64>,
        grant: ProjectAccessGrant,
    ) -> CoordinationResult<(Project, ProjectAccessGrant)> {
        validate_grant(&grant)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut project = read_project_with_conn(&tx, &grant.project_id)?
            .ok_or(CoordinationError::UnknownProject)?;
        if project.revision != expected_project_revision {
            return Err(CoordinationError::ProjectRevisionConflict);
        }
        let existing = read_grant_with_conn(&tx, &grant.project_id, &grant.agent_id)?;
        match (&existing, expected_grant_revision) {
            (None, None) => {}
            (Some(current), Some(expected)) if current.revision == expected => {}
            _ => return Err(CoordinationError::GrantRevisionConflict),
        }
        let unchanged = existing.as_ref().is_some_and(|current| {
            current.include_user_config == grant.include_user_config
                && current.user_roots == grant.user_roots
                && current.extra_roots == grant.extra_roots
        });
        if project.enrollment == ProjectEnrollment::MetadataOnly
            || (grant.agent_id == "codex" && !unchanged)
        {
            project.revision += 1;
            project.enrollment = ProjectEnrollment::Enrolled;
            tx.execute(
                "UPDATE projects SET enrollment = ?1, revision = ?2 WHERE project_id = ?3",
                params![
                    to_json(&project.enrollment)?,
                    sqlite_i64(project.revision, "project_revision")?,
                    grant.project_id
                ],
            )?;
        }
        let mut persisted = if unchanged {
            existing.clone().expect("unchanged grant exists")
        } else {
            ProjectAccessGrant {
                granted_at: existing
                    .as_ref()
                    .map(|_| Utc::now())
                    .unwrap_or(grant.granted_at),
                revision: existing.as_ref().map_or(1, |current| current.revision + 1),
                ..grant
            }
        };
        if !unchanged {
            // 授权根实变时旧 Ready 已无来源保证；必须与新 grant 同事务撤销，
            // 不能把后续异步扫描之前的窗口交给另一 Engine 继续签新许可。
            tx.execute(
                "DELETE FROM capability_snapshots WHERE project_id = ?1 AND agent_id = ?2",
                params![persisted.project_id, persisted.agent_id],
            )?;
            tx.execute(
                "INSERT INTO project_access_grants(
                    project_id, agent_id, include_user_config, user_roots_json,
                    extra_roots_json, granted_at, revision
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(project_id, agent_id) DO UPDATE SET
                    include_user_config = excluded.include_user_config,
                    user_roots_json = excluded.user_roots_json,
                    extra_roots_json = excluded.extra_roots_json,
                    granted_at = excluded.granted_at,
                    revision = excluded.revision",
                params![
                    persisted.project_id,
                    persisted.agent_id,
                    persisted.include_user_config,
                    to_json(&persisted.user_roots)?,
                    to_json(&persisted.extra_roots)?,
                    format_timestamp(persisted.granted_at),
                    sqlite_i64(persisted.revision, "grant_revision")?,
                ],
            )?;
        } else {
            persisted = existing.expect("existing grant");
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if persisted.agent_id == "codex" {
            codex_grants::publish(&tx, &project, Some(&persisted))?;
        }
        tx.commit()?;
        Ok((project, persisted))
    }

    pub fn revoke_project_access(
        &mut self,
        project_id: &str,
        agent_id: &str,
        expected_project_revision: u64,
        expected_grant_revision: u64,
    ) -> CoordinationResult<Project> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut project =
            read_project_with_conn(&tx, project_id)?.ok_or(CoordinationError::UnknownProject)?;
        if project.revision != expected_project_revision {
            return Err(CoordinationError::ProjectRevisionConflict);
        }
        let grant = read_grant_with_conn(&tx, project_id, agent_id)?
            .ok_or(CoordinationError::ProjectNotEnrolled)?;
        if grant.revision != expected_grant_revision {
            return Err(CoordinationError::GrantRevisionConflict);
        }
        tx.execute(
            "DELETE FROM capability_snapshots WHERE project_id = ?1 AND agent_id = ?2",
            params![project_id, agent_id],
        )?;
        tx.execute(
            "DELETE FROM project_access_grants WHERE project_id = ?1 AND agent_id = ?2",
            params![project_id, agent_id],
        )?;
        let remaining: i64 = tx.query_row(
            "SELECT COUNT(*) FROM project_access_grants WHERE project_id = ?1",
            [project_id],
            |row| row.get(0),
        )?;
        if remaining == 0 {
            project.enrollment = ProjectEnrollment::MetadataOnly;
        }
        // 单个 grant 删除再创建时版本从 1 开始。以项目版本隔开两次授权，旧许可不能复活。
        if remaining == 0 || agent_id == "codex" {
            project.revision += 1;
            tx.execute(
                "UPDATE projects SET enrollment = ?1, revision = ?2 WHERE project_id = ?3",
                params![
                    to_json(&project.enrollment)?,
                    sqlite_i64(project.revision, "project_revision")?,
                    project_id
                ],
            )?;
            // 与 Codex 撤权或最后一个授权撤销同事务提交。即使桌面进程在收到回执前退出，也能恢复工作区清理。
            tx.execute(
                "INSERT INTO meta(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![
                    format!("{CODEX_HOME_REVOCATION_PREFIX}{project_id}"),
                    project.revision.to_string()
                ],
            )?;
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if agent_id == "codex" {
            codex_grants::publish(&tx, &project, None)?;
        }
        tx.commit()?;
        Ok(project)
    }

    pub fn replace_capability_snapshot(
        &mut self,
        expected_project_revision: u64,
        expected_grant_revision: u64,
        outcome: CapabilityScanOutcome,
    ) -> CoordinationResult<(CapabilitySnapshot, Project, Vec<Project>)> {
        validate_snapshot(&outcome.snapshot)?;
        if outcome.discovered_projects.len() > 256 {
            return Err(CoordinationError::InvalidSourceEvent(
                "discovered_projects_limit",
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut project = read_project_with_conn(&tx, &outcome.snapshot.project_id)?
            .ok_or(CoordinationError::UnknownProject)?;
        if project.revision != expected_project_revision {
            return Err(CoordinationError::ProjectRevisionConflict);
        }
        if project.enrollment != ProjectEnrollment::Enrolled {
            return Err(CoordinationError::ProjectNotEnrolled);
        }
        let grant = read_grant_with_conn(
            &tx,
            &outcome.snapshot.project_id,
            &outcome.snapshot.agent_id,
        )?
        .ok_or(CoordinationError::ProjectNotEnrolled)?;
        if grant.revision != expected_grant_revision {
            return Err(CoordinationError::GrantRevisionConflict);
        }
        if let Some(kind) = outcome.root_kind {
            if project.kind != kind {
                project.kind = kind;
                project.revision += 1;
                tx.execute(
                    "UPDATE projects SET kind = ?1, revision = ?2 WHERE project_id = ?3",
                    params![
                        to_json(&project.kind)?,
                        sqlite_i64(project.revision, "project_revision")?,
                        project.project_id
                    ],
                )?;
            }
        }
        let mut discovered_projects = Vec::new();
        for discovered in outcome.discovered_projects {
            validate_discovered_project(&discovered.project)?;
            if !valid_metadata_text(&discovered.observed_root, 4096) {
                return Err(CoordinationError::InvalidSourceEvent("discovered_project"));
            }
            if let Some(existing) = read_project_with_conn(&tx, &discovered.project.project_id)? {
                if existing.device_id != discovered.project.device_id
                    || existing.canonical_root != discovered.project.canonical_root
                {
                    return Err(CoordinationError::ProjectIdentityConflict);
                }
                discovered_projects.push(existing);
            } else {
                tx.execute(
                    "INSERT INTO projects(
                        project_id, device_id, canonical_root, kind, parent_id,
                        aliases_json, enrollment, revision
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        discovered.project.project_id,
                        discovered.project.device_id,
                        discovered.project.canonical_root,
                        to_json(&discovered.project.kind)?,
                        discovered.project.parent_id,
                        to_json(&discovered.project.aliases)?,
                        to_json(&discovered.project.enrollment)?,
                        sqlite_i64(discovered.project.revision, "project_revision")?,
                    ],
                )?;
                discovered_projects.push(discovered.project.clone());
            }
            tx.execute(
                "INSERT INTO project_observed_roots(observed_root, project_id)
                 VALUES (?1, ?2)
                 ON CONFLICT(observed_root) DO UPDATE SET project_id = excluded.project_id",
                params![discovered.observed_root, discovered.project.project_id],
            )?;
        }
        let previous = read_snapshot_with_conn(
            &tx,
            &outcome.snapshot.project_id,
            &outcome.snapshot.agent_id,
        )?;
        let mut snapshot = outcome.snapshot;
        snapshot.revision = previous.map_or(1, |current| current.revision + 1);
        write_snapshot_with_conn(&tx, &snapshot)?;
        tx.commit()?;
        Ok((snapshot, project, discovered_projects))
    }

    pub fn record_capability_scan_failure(
        &mut self,
        project_id: &str,
        agent_id: &str,
        expected_project_revision: u64,
        expected_grant_revision: u64,
        diagnostics: Vec<ScanDiagnostic>,
    ) -> CoordinationResult<CapabilitySnapshot> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let project =
            read_project_with_conn(&tx, project_id)?.ok_or(CoordinationError::UnknownProject)?;
        if project.revision != expected_project_revision {
            return Err(CoordinationError::ProjectRevisionConflict);
        }
        let grant = read_grant_with_conn(&tx, project_id, agent_id)?
            .ok_or(CoordinationError::ProjectNotEnrolled)?;
        if grant.revision != expected_grant_revision {
            return Err(CoordinationError::GrantRevisionConflict);
        }
        let now = Utc::now();
        let previous = read_snapshot_with_conn(&tx, project_id, agent_id)?;
        let mut snapshot = previous.unwrap_or_else(|| CapabilitySnapshot {
            project_id: project_id.to_owned(),
            agent_id: agent_id.to_owned(),
            revision: 0,
            content_hash: String::new(),
            definitions: vec![],
            declared: Default::default(),
            edges: vec![],
            observed_at: now,
            stale_after: now,
            last_attempt_at: now,
            state: CapabilitySnapshotState::Degraded,
            diagnostics: vec![],
        });
        snapshot.revision += 1;
        snapshot.last_attempt_at = now;
        snapshot.state = CapabilitySnapshotState::Degraded;
        snapshot.diagnostics = diagnostics;
        validate_snapshot(&snapshot)?;
        write_snapshot_with_conn(&tx, &snapshot)?;
        tx.commit()?;
        Ok(snapshot)
    }

    pub fn project_access_grant(
        &self,
        project_id: &str,
        agent_id: &str,
    ) -> CoordinationResult<Option<ProjectAccessGrant>> {
        read_grant_with_conn(&self.conn, project_id, agent_id)
    }

    pub fn list_project_access_grants(&self) -> CoordinationResult<Vec<ProjectAccessGrant>> {
        let mut statement = self.conn.prepare(
            "SELECT project_id, agent_id, include_user_config, user_roots_json,
                    extra_roots_json, granted_at, revision
             FROM project_access_grants ORDER BY project_id, agent_id",
        )?;
        let rows = statement.query_map([], row_to_grant)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn capability_snapshot(
        &self,
        project_id: &str,
        agent_id: &str,
    ) -> CoordinationResult<Option<CapabilitySnapshot>> {
        read_snapshot_with_conn(&self.conn, project_id, agent_id)
    }

    pub fn list_capability_snapshots(&self) -> CoordinationResult<Vec<CapabilitySnapshot>> {
        let mut statement = self.conn.prepare(
            "SELECT snapshot_json FROM capability_snapshots ORDER BY project_id, agent_id",
        )?;
        let rows = statement.query_map([], |row| {
            let json: String = row.get(0)?;
            serde_json::from_str(&json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn scheduling_authority(&self) -> CoordinationResult<SchedulingAuthoritySnapshot> {
        let authority = read_meta_string(&self.conn, "scheduling_authority")?;
        let authority = match authority.as_str() {
            "legacy" => SchedulingAuthority::Legacy,
            "migrating" => SchedulingAuthority::Migrating,
            "coordination" => SchedulingAuthority::Coordination,
            _ => return Err(CoordinationError::StorageCorrupt("scheduling_authority")),
        };
        let tombstone = match read_meta_string(&self.conn, "task_scheduling_tombstone")?.as_str() {
            "false" => false,
            "true" => true,
            _ => return Err(CoordinationError::StorageCorrupt("scheduling_tombstone")),
        };
        Ok(SchedulingAuthoritySnapshot {
            authority,
            writer_epoch: read_meta_u64(&self.conn, "task_scheduling_writer_epoch")?,
            tombstone,
        })
    }
}

fn read_receipt(
    conn: &Connection,
    source_id: &str,
    source_event_id: &str,
    duplicate: bool,
) -> CoordinationResult<ConsumeEventReceipt> {
    let (trigger, source_cursor, work_revision) = conn
        .prepare(
            "SELECT trigger_id, source_id, source_event_id, actor_json, trust, payload_ref,
                    thread_ids_json, observed_at, disposition, revision, source_sequence,
                    consume_revision
             FROM triggers WHERE source_id = ?1 AND source_event_id = ?2",
        )?
        .query_row(params![source_id, source_event_id], |row| {
            Ok((
                row_to_trigger(row)?,
                row_to_source_cursor(row)?,
                row.get(11)?,
            ))
        })
        .map_err(CoordinationError::from)
        .and_then(
            |(trigger, cursor, revision): (Trigger, SourceCursor, i64)| {
                Ok((
                    trigger,
                    cursor,
                    u64::try_from(revision)
                        .map_err(|_| CoordinationError::StorageCorrupt("negative_work_revision"))?,
                ))
            },
        )?;
    let decision = conn
        .prepare(
            "SELECT decision_id, trigger_id, kind, reason_code, policy_version,
                    work_refs_json, created_at
             FROM decisions WHERE trigger_id = ?1",
        )?
        .query_row(params![trigger.trigger_id], row_to_decision)?;
    let mut statement = conn.prepare(
        "SELECT effect_id, trigger_id, kind, payload_ref, state, attempt,
                work_revision, created_at
         FROM outbox_effects WHERE trigger_id = ?1 ORDER BY created_at, effect_id",
    )?;
    let effects = statement
        .query_map(params![trigger.trigger_id], row_to_outbox)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ConsumeEventReceipt {
        trigger,
        decision,
        effects,
        source_cursor,
        work_revision,
        duplicate,
    })
}

fn row_to_trigger(row: &Row<'_>) -> rusqlite::Result<Trigger> {
    Ok(Trigger {
        trigger_id: row.get(0)?,
        source_id: row.get(1)?,
        source_event_id: row.get(2)?,
        actor: parse_row_json(row, 3)?,
        trust: parse_row_json(row, 4)?,
        payload_ref: row.get(5)?,
        thread_ids: parse_row_json(row, 6)?,
        observed_at: parse_row_timestamp(row, 7)?,
        disposition: parse_row_json(row, 8)?,
        revision: row.get::<_, i64>(9)?.try_into().unwrap_or(0),
    })
}

fn row_to_source_cursor(row: &Row<'_>) -> rusqlite::Result<SourceCursor> {
    Ok(SourceCursor {
        sequence: row.get::<_, i64>(10)?.try_into().unwrap_or(0),
        event_id: Some(row.get(2)?),
    })
}

fn row_to_decision(row: &Row<'_>) -> rusqlite::Result<Decision> {
    Ok(Decision {
        decision_id: row.get(0)?,
        trigger_id: row.get(1)?,
        kind: parse_row_json(row, 2)?,
        reason_code: row.get(3)?,
        policy_version: row.get(4)?,
        work_refs: parse_row_json(row, 5)?,
        created_at: parse_row_timestamp(row, 6)?,
    })
}

fn row_to_outbox(row: &Row<'_>) -> rusqlite::Result<OutboxEffect> {
    Ok(OutboxEffect {
        effect_id: row.get(0)?,
        trigger_id: row.get(1)?,
        kind: parse_row_json(row, 2)?,
        payload_ref: row.get(3)?,
        state: parse_row_json(row, 4)?,
        attempt: row.get::<_, i64>(5)?.try_into().unwrap_or(0),
        work_revision: row.get::<_, i64>(6)?.try_into().unwrap_or(0),
        created_at: parse_row_timestamp(row, 7)?,
    })
}

fn read_project_with_conn(
    conn: &Connection,
    project_id: &str,
) -> CoordinationResult<Option<Project>> {
    conn.prepare(
        "SELECT project_id, device_id, canonical_root, kind, parent_id,
                aliases_json, enrollment, revision
         FROM projects WHERE project_id = ?1",
    )?
    .query_row(params![project_id], row_to_project)
    .optional()
    .map_err(Into::into)
}

fn row_to_project(row: &Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        project_id: row.get(0)?,
        device_id: row.get(1)?,
        canonical_root: row.get(2)?,
        kind: parse_row_json(row, 3)?,
        parent_id: row.get(4)?,
        aliases: parse_row_json(row, 5)?,
        enrollment: parse_row_json(row, 6)?,
        revision: row.get::<_, i64>(7)?.try_into().unwrap_or(0),
    })
}

fn read_grant_with_conn(
    conn: &Connection,
    project_id: &str,
    agent_id: &str,
) -> CoordinationResult<Option<ProjectAccessGrant>> {
    conn.prepare(
        "SELECT project_id, agent_id, include_user_config, user_roots_json,
                extra_roots_json, granted_at, revision
         FROM project_access_grants WHERE project_id = ?1 AND agent_id = ?2",
    )?
    .query_row(params![project_id, agent_id], row_to_grant)
    .optional()
    .map_err(Into::into)
}

fn row_to_grant(row: &Row<'_>) -> rusqlite::Result<ProjectAccessGrant> {
    Ok(ProjectAccessGrant {
        project_id: row.get(0)?,
        agent_id: row.get(1)?,
        include_user_config: row.get(2)?,
        user_roots: parse_row_json(row, 3)?,
        extra_roots: parse_row_json(row, 4)?,
        granted_at: parse_row_timestamp(row, 5)?,
        revision: row.get::<_, i64>(6)?.try_into().unwrap_or(0),
    })
}

fn read_snapshot_with_conn(
    conn: &Connection,
    project_id: &str,
    agent_id: &str,
) -> CoordinationResult<Option<CapabilitySnapshot>> {
    conn.prepare(
        "SELECT snapshot_json FROM capability_snapshots
         WHERE project_id = ?1 AND agent_id = ?2",
    )?
    .query_row(params![project_id, agent_id], |row| {
        let json: String = row.get(0)?;
        serde_json::from_str(&json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    })
    .optional()
    .map_err(Into::into)
}

fn write_snapshot_with_conn(
    conn: &Connection,
    snapshot: &CapabilitySnapshot,
) -> CoordinationResult<()> {
    let snapshot_json = to_json(snapshot)?;
    if snapshot_json.len() > 512 * 1024 {
        return Err(CoordinationError::InvalidSourceEvent("snapshot_size"));
    }
    conn.execute(
        "INSERT INTO capability_snapshots(
            project_id, agent_id, revision, content_hash, snapshot_json,
            observed_at, stale_after, last_attempt_at, state, diagnostics_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(project_id, agent_id) DO UPDATE SET
            revision = excluded.revision,
            content_hash = excluded.content_hash,
            snapshot_json = excluded.snapshot_json,
            observed_at = excluded.observed_at,
            stale_after = excluded.stale_after,
            last_attempt_at = excluded.last_attempt_at,
            state = excluded.state,
            diagnostics_json = excluded.diagnostics_json",
        params![
            snapshot.project_id,
            snapshot.agent_id,
            sqlite_i64(snapshot.revision, "snapshot_revision")?,
            snapshot.content_hash,
            snapshot_json,
            format_timestamp(snapshot.observed_at),
            format_timestamp(snapshot.stale_after),
            format_timestamp(snapshot.last_attempt_at),
            to_json(&snapshot.state)?,
            to_json(&snapshot.diagnostics)?,
        ],
    )?;
    Ok(())
}

fn parse_row_json<T: DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    let value: String = row.get(index)?;
    serde_json::from_str(&value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn parse_row_timestamp(row: &Row<'_>, index: usize) -> rusqlite::Result<DateTime<Utc>> {
    let value: String = row.get(index)?;
    DateTime::parse_from_rfc3339(&value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
}

fn read_source_cursor(conn: &Connection, source_id: &str) -> CoordinationResult<SourceCursor> {
    let cursor = conn
        .prepare("SELECT cursor_sequence, cursor_event_id FROM sources WHERE source_id = ?1")?
        .query_row(params![source_id], |row| {
            Ok(SourceCursor {
                sequence: row.get::<_, i64>(0)?.try_into().unwrap_or(0),
                event_id: row.get(1)?,
            })
        })
        .optional()?;
    Ok(cursor.unwrap_or_default())
}

fn read_meta_string(conn: &Connection, key: &str) -> CoordinationResult<String> {
    conn.prepare("SELECT value FROM meta WHERE key = ?1")?
        .query_row(params![key], |row| row.get(0))
        .map_err(Into::into)
}

fn read_meta_u64(conn: &Connection, key: &str) -> CoordinationResult<u64> {
    read_meta_string(conn, key)?
        .parse::<u64>()
        .map_err(|_| CoordinationError::StorageCorrupt("invalid_meta_integer"))
}

fn validate_command(command: &ConsumeEventCommand) -> CoordinationResult<()> {
    if command.cursor_sequence == Some(0) {
        return Err(CoordinationError::InvalidSourceEvent("cursor_sequence"));
    }
    if command
        .cursor_sequence
        .is_some_and(|sequence| sequence > i64::MAX as u64)
    {
        return Err(CoordinationError::InvalidSourceEvent("cursor_sequence"));
    }
    for (value, error) in [
        (&command.source_id, "source_id"),
        (&command.source_event_id, "source_event_id"),
        (&command.decision.reason_code, "reason_code"),
    ] {
        if !valid_bounded_identifier(value, MAX_EVENT_ID_BYTES) {
            return Err(CoordinationError::InvalidSourceEvent(error));
        }
    }
    if !valid_bounded_identifier(&command.decision.policy_version, MAX_POLICY_VERSION_BYTES) {
        return Err(CoordinationError::InvalidSourceEvent("policy_version"));
    }
    if command.decision.reason_code.len() > MAX_REASON_CODE_BYTES {
        return Err(CoordinationError::InvalidSourceEvent("reason_code"));
    }
    if !valid_payload_ref(&command.payload_ref) {
        return Err(CoordinationError::InvalidSourceEvent("payload_ref"));
    }
    if command.thread_ids.len() > MAX_THREAD_IDS {
        return Err(CoordinationError::InvalidSourceEvent("thread_ids_limit"));
    }
    if command.decision.work_refs.len() > MAX_WORK_REFS {
        return Err(CoordinationError::InvalidSourceEvent("work_refs_limit"));
    }
    if command.outbox.len() > MAX_OUTBOX_EFFECTS_PER_EVENT {
        return Err(CoordinationError::InvalidSourceEvent("outbox_limit"));
    }
    if command
        .thread_ids
        .iter()
        .chain(command.decision.work_refs.iter())
        .any(|value| !valid_bounded_identifier(value, MAX_EVENT_ID_BYTES))
    {
        return Err(CoordinationError::InvalidSourceEvent("reference_id"));
    }
    if let Some(actor_id) = &command.actor.id {
        if !valid_bounded_identifier(actor_id, MAX_EVENT_ID_BYTES) {
            return Err(CoordinationError::InvalidSourceEvent("actor_id"));
        }
    }
    if command
        .outbox
        .iter()
        .any(|effect| !valid_payload_ref(&effect.payload_ref))
    {
        return Err(CoordinationError::InvalidSourceEvent("outbox_payload_ref"));
    }
    Ok(())
}

fn validate_project(project: &Project) -> CoordinationResult<()> {
    if !valid_bounded_identifier(&project.project_id, MAX_EVENT_ID_BYTES)
        || !valid_bounded_identifier(&project.device_id, MAX_EVENT_ID_BYTES)
    {
        return Err(CoordinationError::InvalidSourceEvent("project_identity"));
    }
    if project.canonical_root.is_empty()
        || project.canonical_root.len() > 4096
        || project.canonical_root.chars().any(char::is_control)
    {
        return Err(CoordinationError::InvalidSourceEvent("project_root"));
    }
    if project.aliases.len() > 16
        || project
            .aliases
            .iter()
            .any(|alias| !valid_bounded_identifier(alias, MAX_EVENT_ID_BYTES))
    {
        return Err(CoordinationError::InvalidSourceEvent("project_aliases"));
    }
    if project.kind != ProjectKind::Directory
        || project.enrollment != ProjectEnrollment::MetadataOnly
        || project.parent_id.is_some()
    {
        return Err(CoordinationError::InvalidSourceEvent("phase1_project_kind"));
    }
    Ok(())
}

fn validate_grant(grant: &ProjectAccessGrant) -> CoordinationResult<()> {
    if !valid_bounded_identifier(&grant.project_id, MAX_EVENT_ID_BYTES)
        || !valid_bounded_identifier(&grant.agent_id, MAX_EVENT_ID_BYTES)
        || grant.revision > i64::MAX as u64
        || (!grant.include_user_config && !grant.user_roots.is_empty())
        || grant.user_roots.len() > 16
        || grant.extra_roots.len() > 16
    {
        return Err(CoordinationError::InvalidSourceEvent(
            "project_access_grant",
        ));
    }
    for root in grant.user_roots.iter().chain(&grant.extra_roots) {
        validate_authorized_root(root)?;
    }
    Ok(())
}

fn validate_authorized_root(root: &AuthorizedRoot) -> CoordinationResult<()> {
    if !valid_bounded_identifier(&root.root_id, 128)
        || !root.path.is_absolute()
        || root.path.as_os_str().len() > 4096
        || root
            .path
            .as_os_str()
            .to_str()
            .is_none_or(|path| path.is_empty() || path.chars().any(char::is_control))
    {
        return Err(CoordinationError::InvalidSourceEvent("authorized_root"));
    }
    Ok(())
}

fn validate_snapshot(snapshot: &CapabilitySnapshot) -> CoordinationResult<()> {
    if !valid_bounded_identifier(&snapshot.project_id, MAX_EVENT_ID_BYTES)
        || !valid_bounded_identifier(&snapshot.agent_id, MAX_EVENT_ID_BYTES)
        || snapshot.definitions.len() > 256
        || snapshot.edges.len() > 256
        || snapshot.diagnostics.len() > 64
        || snapshot.revision > i64::MAX as u64
        || (snapshot.state == CapabilitySnapshotState::Ready
            && (snapshot.stale_after <= snapshot.observed_at || snapshot.content_hash.len() != 64))
    {
        return Err(CoordinationError::InvalidSourceEvent("capability_snapshot"));
    }
    for definition in &snapshot.definitions {
        if definition.project_id.as_deref() != Some(snapshot.project_id.as_str())
            || definition.agent_id != snapshot.agent_id
            || !valid_metadata_text(&definition.definition_id, 256)
            || !valid_metadata_text(&definition.name, 256)
            || definition
                .conflict
                .as_ref()
                .is_some_and(|code| !valid_metadata_text(code, 64))
        {
            return Err(CoordinationError::InvalidSourceEvent(
                "capability_definition",
            ));
        }
        validate_capability_source(&definition.source)?;
    }
    for diagnostic in &snapshot.diagnostics {
        if !valid_metadata_text(&diagnostic.code, 64) {
            return Err(CoordinationError::InvalidSourceEvent("scan_diagnostic"));
        }
        if let Some(source) = &diagnostic.source {
            validate_capability_source(source)?;
        }
    }
    for edge in &snapshot.edges {
        if !valid_bounded_identifier(&edge.from_project, MAX_EVENT_ID_BYTES)
            || !valid_bounded_identifier(&edge.to_project, MAX_EVENT_ID_BYTES)
            || !valid_metadata_text(&edge.source, 128)
        {
            return Err(CoordinationError::InvalidSourceEvent("project_edge"));
        }
    }
    let field_maps =
        std::iter::once(&snapshot.declared.fields).chain(snapshot.declared.profiles.values());
    for fields in field_maps {
        if fields.len() > 32 {
            return Err(CoordinationError::InvalidSourceEvent("declared_fields"));
        }
        for (field, fact) in fields {
            if !valid_metadata_text(field, 64)
                || !valid_metadata_text(&fact.value, 512)
                || !valid_metadata_text(&fact.source, 512)
            {
                return Err(CoordinationError::InvalidSourceEvent("declared_fact"));
            }
        }
    }
    Ok(())
}

fn validate_capability_source(
    source: &crate::coordination::capabilities::CapabilitySource,
) -> CoordinationResult<()> {
    let path = Path::new(&source.relative_path);
    if !valid_metadata_text(&source.root_id, 128)
        || !valid_metadata_text(&source.relative_path, 1024)
        || source.content_hash.len() != 64
        || !source.content_hash.chars().all(|c| c.is_ascii_hexdigit())
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(CoordinationError::InvalidSourceEvent("capability_source"));
    }
    Ok(())
}

fn validate_discovered_project(project: &Project) -> CoordinationResult<()> {
    if !valid_bounded_identifier(&project.project_id, MAX_EVENT_ID_BYTES)
        || !valid_bounded_identifier(&project.device_id, MAX_EVENT_ID_BYTES)
        || project.canonical_root.is_empty()
        || project.canonical_root.len() > 4096
        || project.canonical_root.chars().any(char::is_control)
        || project.kind != ProjectKind::Package
        || project.enrollment != ProjectEnrollment::MetadataOnly
        || project.parent_id.is_none()
        || project.revision != 1
        || project.aliases.len() > 16
        || project
            .aliases
            .iter()
            .any(|alias| !valid_metadata_text(alias, 256))
    {
        return Err(CoordinationError::InvalidSourceEvent("discovered_project"));
    }
    Ok(())
}

fn valid_metadata_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

fn instance_device_id(agent_instance_json: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(agent_instance_json)
        .ok()
        .and_then(|value| {
            value
                .get("device_id")
                .and_then(|device| device.as_str())
                .map(str::to_owned)
        })
}

fn is_cross_device_claim(claim: &ExecutionClaim, self_device_id: &str) -> bool {
    claim.coordinator_device_id != self_device_id
        || claim.execution_device_id != self_device_id
        || claim.agent_instance.device_id != self_device_id
}

fn is_cross_device_reservation(reservation: &ExecutionReservation, self_device_id: &str) -> bool {
    reservation.owner_device_id != self_device_id
        || reservation.execution_device_id != self_device_id
        || reservation.agent_instance.device_id != self_device_id
}

fn is_cross_device_request(request: &ExecutionRequest, self_device_id: &str) -> bool {
    request.owner_device_id != self_device_id || request.agent_instance.device_id != self_device_id
}

fn local_work_item_for_assignment(
    conn: &Connection,
    assignment_id: &str,
    self_device_id: &str,
) -> CoordinationResult<Option<String>> {
    Ok(conn
        .prepare(
            "SELECT w.work_item_id
             FROM assignments a
             JOIN work_items w ON w.work_item_id = a.work_item_id
             WHERE a.assignment_id = ?1
               AND w.owner_device_id = ?2
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?)
}

fn release_reason_end_reason(reason: ReleaseReason) -> AssignmentEndReason {
    match reason {
        ReleaseReason::Completed => AssignmentEndReason::Completed,
        ReleaseReason::Failed => AssignmentEndReason::Failed,
        ReleaseReason::CancelledBeforeDelivery | ReleaseReason::Stopped | ReleaseReason::Exited => {
            AssignmentEndReason::Interrupted
        }
    }
}

fn assignment_has_zero_children(
    conn: &Connection,
    assignment_id: &str,
) -> CoordinationResult<(Option<Assignment>, bool)> {
    let raw: Option<(String, i64)> = conn
        .prepare(
            "SELECT typeof(active_children), active_children
             FROM assignments
             WHERE assignment_id = ?1",
        )?
        .query_row(params![assignment_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((kind, count)) = raw else {
        return Ok((None, true));
    };
    if kind != "integer" || count != 0 {
        let assignment = store_work::read_assignment_tx(conn, assignment_id)
            .ok()
            .flatten();
        return Ok((assignment, false));
    }
    let assignment = store_work::read_assignment_tx(conn, assignment_id)?;
    let zero = assignment
        .as_ref()
        .is_none_or(|item| item.active_children == 0);
    Ok((assignment, zero))
}

fn has_unsettled_outbox_in_scope(
    conn: &Connection,
    claim_id: Option<&str>,
    reservation_id: Option<&str>,
    assignment_id: Option<&str>,
) -> CoordinationResult<bool> {
    let found: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_outbox_effects
             WHERE state IN ('pending', 'executing', 'ambiguous')
               AND (
                   (?1 IS NOT NULL AND claim_id = ?1)
                   OR (?2 IS NOT NULL AND reservation_id = ?2)
                   OR (?3 IS NOT NULL AND assignment_id = ?3)
               )
             LIMIT 1",
        )?
        .query_row(params![claim_id, reservation_id, assignment_id], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(found.is_some())
}

fn has_non_dropped_write_outbox_in_scope(
    conn: &Connection,
    claim_id: Option<&str>,
    reservation_id: Option<&str>,
    assignment_id: Option<&str>,
) -> CoordinationResult<bool> {
    let found: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_outbox_effects
             WHERE state != 'dropped'
               AND kind != 'execution_reserve'
               AND (
                   (?1 IS NOT NULL AND claim_id = ?1)
                   OR (?2 IS NOT NULL AND reservation_id = ?2)
                   OR (?3 IS NOT NULL AND assignment_id = ?3)
               )
             LIMIT 1",
        )?
        .query_row(params![claim_id, reservation_id, assignment_id], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(found.is_some())
}

fn has_reserve_activity_beyond_dropped(
    conn: &Connection,
    reservation_id: Option<&str>,
    assignment_id: Option<&str>,
    include_done: bool,
) -> CoordinationResult<bool> {
    let sql = if include_done {
        "SELECT 1
         FROM execution_outbox_effects
         WHERE kind = 'execution_reserve'
           AND state IN ('pending', 'executing', 'ambiguous', 'done')
           AND (
               (?1 IS NOT NULL AND reservation_id = ?1)
               OR (?2 IS NOT NULL AND assignment_id = ?2)
           )
         LIMIT 1"
    } else {
        "SELECT 1
         FROM execution_outbox_effects
         WHERE kind = 'execution_reserve'
           AND state IN ('pending', 'executing', 'ambiguous')
           AND (
               (?1 IS NOT NULL AND reservation_id = ?1)
               OR (?2 IS NOT NULL AND assignment_id = ?2)
           )
         LIMIT 1"
    };
    let found: Option<i64> = conn
        .prepare(sql)?
        .query_row(params![reservation_id, assignment_id], |row| row.get(0))
        .optional()?;
    Ok(found.is_some())
}

fn has_unknown_receipt_in_scope(
    conn: &Connection,
    claim_id: Option<&str>,
    reservation_id: Option<&str>,
    assignment_id: Option<&str>,
) -> CoordinationResult<bool> {
    let found: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_effect_receipts
             WHERE state = 'unknown'
               AND (
                   (?1 IS NOT NULL AND claim_id = ?1)
                   OR (?2 IS NOT NULL AND reservation_id = ?2)
                   OR (?3 IS NOT NULL AND assignment_id = ?3)
               )
             LIMIT 1",
        )?
        .query_row(params![claim_id, reservation_id, assignment_id], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(found.is_some())
}

fn has_delivery_or_unknown_receipt_for_zero_delivery(
    conn: &Connection,
    claim_id: Option<&str>,
    reservation_id: Option<&str>,
    assignment_id: Option<&str>,
) -> CoordinationResult<bool> {
    let keys = {
        let mut query = conn.prepare(
            "SELECT owner_device_id, effect_id
             FROM execution_effect_receipts
             WHERE (?1 IS NOT NULL AND claim_id = ?1)
                OR (?2 IS NOT NULL AND reservation_id = ?2)
                OR (?3 IS NOT NULL AND assignment_id = ?3)",
        )?;
        let rows = query
            .query_map(params![claim_id, reservation_id, assignment_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    for (owner_device_id, effect_id) in keys {
        let Some(receipt) =
            store_execution::read_effect_receipt_tx(conn, &owner_device_id, &effect_id)?
        else {
            return Ok(true);
        };
        match receipt.state {
            ReceiptState::Unknown => return Ok(true),
            ReceiptState::Denied => continue,
            ReceiptState::Accepted => {
                if claim_id.is_none() || receipt.result_code != "accepted" {
                    return Ok(true);
                }
                let outbox_kind: Option<String> = conn
                    .prepare(
                        "SELECT kind FROM execution_outbox_effects WHERE effect_id = ?1 LIMIT 1",
                    )?
                    .query_row(params![receipt.effect_id], |row| row.get(0))
                    .optional()?;
                if outbox_kind
                    .as_deref()
                    .is_some_and(|kind| kind != "execution_reserve")
                {
                    return Ok(true);
                }
                let Ok(response) = store_execution::decode_execution_receipt(&receipt) else {
                    return Ok(true);
                };
                if response.result_code != "accepted"
                    || response.payload_hash.is_some()
                    || response
                        .request
                        .as_ref()
                        .is_some_and(|req| req.state != ReservationState::Accepted)
                    || response
                        .claim
                        .as_ref()
                        .is_some_and(|claim| claim.execution_state != ClaimExecutionState::Reserved)
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

enum ReservationClaimLookup {
    None,
    Matched(ExecutionClaim),
    Conflict,
}

struct ExpectedReservationClaim<'a> {
    reservation_id: &'a str,
    assignment_id: &'a str,
    owner_device_id: &'a str,
    coordinator_epoch: u64,
    execution_device_id: &'a str,
    agent_instance: &'a crate::coordination::model::AgentInstanceKey,
    resource_scope: &'a crate::coordination::execution::ResourceScope,
    claim_id: Option<&'a str>,
    execution_epoch: Option<u64>,
    claim_revision: Option<u64>,
}

impl<'a> ExpectedReservationClaim<'a> {
    fn from_reservation(reservation: &'a ExecutionReservation) -> Self {
        Self {
            reservation_id: &reservation.reservation_id,
            assignment_id: &reservation.assignment_id,
            owner_device_id: &reservation.owner_device_id,
            coordinator_epoch: reservation.coordinator_epoch,
            execution_device_id: &reservation.execution_device_id,
            agent_instance: &reservation.agent_instance,
            resource_scope: &reservation.resource_scope,
            claim_id: reservation.claim_id.as_deref(),
            execution_epoch: reservation.execution_epoch,
            claim_revision: reservation.claim_revision,
        }
    }

    fn from_request(request: &'a ExecutionRequest) -> Self {
        Self {
            reservation_id: &request.reservation_id,
            assignment_id: &request.assignment_id,
            owner_device_id: &request.owner_device_id,
            coordinator_epoch: request.coordinator_epoch,
            execution_device_id: &request.agent_instance.device_id,
            agent_instance: &request.agent_instance,
            resource_scope: &request.resource_scope,
            claim_id: request.claim_id.as_deref(),
            execution_epoch: request.execution_epoch,
            claim_revision: request.claim_revision,
        }
    }
}

fn claim_matches_expected_reservation(
    claim: &ExecutionClaim,
    expected: &ExpectedReservationClaim<'_>,
) -> bool {
    claim.reservation_id.as_deref() == Some(expected.reservation_id)
        && claim.current_assignment_id == expected.assignment_id
        && claim.coordinator_device_id == expected.owner_device_id
        && claim.coordinator_epoch == expected.coordinator_epoch
        && claim.execution_device_id == expected.execution_device_id
        && store_execution::same_instance(&claim.agent_instance, expected.agent_instance)
        && claim.resource_scope == *expected.resource_scope
        && expected.claim_id.is_none_or(|cid| claim.claim_id == cid)
        && expected
            .execution_epoch
            .is_none_or(|ep| claim.execution_epoch == ep)
        && expected
            .claim_revision
            .is_none_or(|rev| claim.revision >= rev)
}

fn request_matches_reservation_identity(
    request: &ExecutionRequest,
    reservation: &ExecutionReservation,
) -> bool {
    request.reservation_id == reservation.reservation_id
        && request.owner_device_id == reservation.owner_device_id
        && request.assignment_id == reservation.assignment_id
        && request.coordinator_epoch == reservation.coordinator_epoch
        && request.request_fingerprint == reservation.request_fingerprint
        && reservation.execution_device_id == request.agent_instance.device_id
        && store_execution::same_instance(&request.agent_instance, &reservation.agent_instance)
        && request.resource_scope == reservation.resource_scope
}

/// 严格三态查找 Reservation/Request 关联 Claim：
/// 枚举全部候选（禁用 LIMIT 1），任一多候选、悬空 claim_id 或不可变身份不一致均判 `Conflict`。
fn lookup_claim_for_reservation(
    conn: &Connection,
    expected: &ExpectedReservationClaim<'_>,
) -> CoordinationResult<ReservationClaimLookup> {
    let candidate_ids = {
        let mut query = conn.prepare(
            "SELECT claim_id
             FROM execution_claims
             WHERE reservation_id = ?1
                OR (?2 IS NOT NULL AND claim_id = ?2)
             ORDER BY claim_id ASC",
        )?;
        let rows = query
            .query_map(params![expected.reservation_id, expected.claim_id], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    if candidate_ids.is_empty() {
        return Ok(if expected.claim_id.is_some() {
            ReservationClaimLookup::Conflict
        } else {
            ReservationClaimLookup::None
        });
    }
    if candidate_ids.len() > 1 {
        return Ok(ReservationClaimLookup::Conflict);
    }
    let Some(claim) = store_execution::read_claim_tx(conn, &candidate_ids[0])? else {
        return Ok(ReservationClaimLookup::Conflict);
    };
    if claim_matches_expected_reservation(&claim, expected) {
        Ok(ReservationClaimLookup::Matched(claim))
    } else {
        Ok(ReservationClaimLookup::Conflict)
    }
}

fn find_valid_claim_evidence(
    conn: &Connection,
    claim: &ExecutionClaim,
    expected_kind: EvidenceKind,
) -> CoordinationResult<Vec<Evidence>> {
    let kind_text = store_work::enum_text(&expected_kind)?;
    let ids = {
        let mut query = conn.prepare(
            "SELECT evidence_id
             FROM evidence
             WHERE kind = ?1
               AND valid = 1
             ORDER BY observed_at DESC, rowid DESC",
        )?;
        let rows = query
            .query_map(params![kind_text], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let mut matches = Vec::new();
    for evidence_id in ids {
        let Some(evidence) = store_work::read_evidence_tx(conn, &evidence_id)? else {
            continue;
        };
        if !evidence.valid || evidence.kind != expected_kind {
            continue;
        }
        if evidence
            .agent_instance
            .as_ref()
            .is_none_or(|instance| !store_execution::same_instance(instance, &claim.agent_instance))
        {
            continue;
        }
        if evidence.observed_at < claim.created_at {
            continue;
        }
        let reused: Option<String> = conn
            .prepare(
                "SELECT claim_id
                 FROM execution_claims
                 WHERE release_evidence_id = ?1
                   AND claim_id != ?2
                 LIMIT 1",
            )?
            .query_row(params![evidence.evidence_id, claim.claim_id], |row| {
                row.get(0)
            })
            .optional()?;
        if reused.is_some() {
            continue;
        }
        matches.push(evidence);
    }
    Ok(matches)
}

fn find_recovery_release_proof(
    conn: &Connection,
    claim: &ExecutionClaim,
) -> CoordinationResult<Option<(ReleaseReason, String)>> {
    if !claim.confirmed {
        return Ok(None);
    }
    let (assignment, zero_children) =
        assignment_has_zero_children(conn, &claim.current_assignment_id)?;
    if !zero_children {
        return Ok(None);
    }
    let reservation_id = claim.reservation_id.as_deref();
    let assignment_id = Some(claim.current_assignment_id.as_str());
    if has_unsettled_outbox_in_scope(conn, Some(&claim.claim_id), reservation_id, assignment_id)? {
        return Ok(None);
    }
    if has_unknown_receipt_in_scope(conn, Some(&claim.claim_id), reservation_id, assignment_id)? {
        return Ok(None);
    }

    // 权威零送达证明：仅 Reserved 确认 Claim 且无实际写入/无正文或未知回执时允许按精确绑定 ev_cancel_v2_ 释放；
    // 普通 TaskCompletion/TaskFailure/TaskStop/ProcessExit 不绑定 claim_id/assignment_id 且无法证明 OS 后代已退出，绝不释放 held Claim。
    if claim.execution_state == ClaimExecutionState::Reserved
        && assignment
            .as_ref()
            .is_none_or(|item| item.state != AssignmentState::Running)
        && !has_non_dropped_write_outbox_in_scope(
            conn,
            Some(&claim.claim_id),
            reservation_id,
            assignment_id,
        )?
        && !has_delivery_or_unknown_receipt_for_zero_delivery(
            conn,
            Some(&claim.claim_id),
            reservation_id,
            assignment_id,
        )?
    {
        let Some(rid) = reservation_id else {
            return Ok(None);
        };
        let Some(released_revision) = claim.revision.checked_add(1) else {
            return Ok(None);
        };
        let request =
            match store_execution::read_request_tx(conn, &claim.coordinator_device_id, rid)? {
                Some(req) => Some(req),
                None => store_dispatch::read_reservation_tx(conn, rid)?
                    .filter(|res| res.owner_device_id == claim.coordinator_device_id)
                    .map(|res| store_release::reservation_request(&res)),
            };
        let Some(req) = request else {
            return Ok(None);
        };
        for evidence in find_valid_claim_evidence(conn, claim, EvidenceKind::DeliveryCancellation)?
        {
            if !evidence.evidence_id.starts_with("ev_cancel_v2_") {
                continue;
            }
            if store_release::matches_cancellation_proof(
                conn,
                &req,
                claim,
                released_revision,
                &evidence.evidence_id,
            )? {
                return Ok(Some((
                    ReleaseReason::CancelledBeforeDelivery,
                    evidence.evidence_id,
                )));
            }
        }
    }

    Ok(None)
}

fn claim_is_terminally_settled(
    conn: &Connection,
    claim: &ExecutionClaim,
) -> CoordinationResult<bool> {
    if !claim.confirmed
        || claim.occupancy != ClaimOccupancy::Released
        || claim.release_reason.is_none()
        || claim.release_evidence_id.is_none()
        || claim.released_at.is_none()
    {
        return Ok(false);
    }
    let (_, zero_children) = assignment_has_zero_children(conn, &claim.current_assignment_id)?;
    if !zero_children {
        return Ok(false);
    }
    if has_unsettled_outbox_in_scope(
        conn,
        Some(&claim.claim_id),
        claim.reservation_id.as_deref(),
        Some(&claim.current_assignment_id),
    )? {
        return Ok(false);
    }
    if has_unknown_receipt_in_scope(
        conn,
        Some(&claim.claim_id),
        claim.reservation_id.as_deref(),
        Some(&claim.current_assignment_id),
    )? {
        return Ok(false);
    }
    Ok(true)
}

fn close_assignment_with_reason_tx(
    tx: &rusqlite::Transaction<'_>,
    assignment_id: &str,
    end_reason: AssignmentEndReason,
    now: &str,
) -> CoordinationResult<usize> {
    Ok(tx.execute(
        "UPDATE assignments
         SET state = 'ended',
             end_reason = ?1,
             ended_at = ?2,
             revision = revision + 1
         WHERE assignment_id = ?3
           AND state != 'ended'
           AND typeof(active_children) = 'integer'
           AND active_children = 0",
        params![store_work::enum_text(&end_reason)?, now, assignment_id],
    )?)
}

fn reconcile_cross_device_reservation(
    tx: &rusqlite::Transaction<'_>,
    reservation: &ExecutionReservation,
) -> CoordinationResult<usize> {
    match lookup_claim_for_reservation(
        tx,
        &ExpectedReservationClaim::from_reservation(reservation),
    )? {
        ReservationClaimLookup::Matched(claim) => {
            if claim_is_terminally_settled(tx, &claim)? {
                return Ok(tx.execute(
                    "UPDATE execution_reservations
                     SET state = 'released',
                         claim_id = ?2,
                         execution_epoch = ?3,
                         claim_revision = ?4,
                         denial_code = NULL,
                         revision = revision + 1
                     WHERE reservation_id = ?1
                       AND state != 'released'",
                    params![
                        reservation.reservation_id,
                        claim.claim_id,
                        sqlite_i64(claim.execution_epoch, "execution_epoch")?,
                        sqlite_i64(claim.revision, "claim_revision")?,
                    ],
                )?);
            }
            return mark_reservation_unknown_tx(tx, reservation);
        }
        ReservationClaimLookup::Conflict => {
            return mark_reservation_unknown_tx(tx, reservation);
        }
        ReservationClaimLookup::None => {}
    }

    if reservation.claim_id.is_some() {
        return mark_reservation_unknown_tx(tx, reservation);
    }

    // 跨表引用 execution_requests 必须严格核对唯一性与身份，任何多行或身份失配一律 fail-closed 为 unknown。
    let request_owners = {
        let mut query = tx.prepare(
            "SELECT owner_device_id
             FROM execution_requests
             WHERE reservation_id = ?1
             ORDER BY owner_device_id ASC",
        )?;
        let rows = query
            .query_map(params![reservation.reservation_id], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    if request_owners.len() > 1 {
        return mark_reservation_unknown_tx(tx, reservation);
    }
    if let Some(req_owner) = request_owners.first() {
        let Some(req) =
            store_execution::read_request_tx(tx, req_owner, &reservation.reservation_id)?
        else {
            return mark_reservation_unknown_tx(tx, reservation);
        };
        if !request_matches_reservation_identity(&req, reservation)
            || req.state != ReservationState::Denied
            || req.claim_id.is_some()
        {
            return mark_reservation_unknown_tx(tx, reservation);
        }
        let (_, zero_children) = assignment_has_zero_children(tx, &reservation.assignment_id)?;
        let non_denied_rcpt: Option<i64> = tx
            .prepare(
                "SELECT 1 FROM execution_effect_receipts WHERE reservation_id = ?1 AND state != 'denied' LIMIT 1",
            )?
            .query_row(params![reservation.reservation_id], |row| row.get(0))
            .optional()?;
        if zero_children
            && non_denied_rcpt.is_none()
            && !has_unsettled_outbox_in_scope(
                tx,
                None,
                Some(&reservation.reservation_id),
                Some(&reservation.assignment_id),
            )?
            && !has_non_dropped_write_outbox_in_scope(
                tx,
                None,
                Some(&reservation.reservation_id),
                Some(&reservation.assignment_id),
            )?
        {
            let code = req
                .denial_code
                .as_ref()
                .and_then(|c| store_work::enum_text(c).ok())
                .or_else(|| {
                    reservation
                        .denial_code
                        .as_ref()
                        .and_then(|c| store_work::enum_text(c).ok())
                })
                .unwrap_or_else(|| "denied".to_string());
            return Ok(tx.execute(
                "UPDATE execution_reservations
                 SET state = 'denied',
                     claim_id = NULL,
                     execution_epoch = NULL,
                     claim_revision = NULL,
                     denial_code = ?2,
                     revision = revision + 1
                 WHERE reservation_id = ?1
                   AND state != 'denied'",
                params![reservation.reservation_id, code],
            )?);
        }
        return mark_reservation_unknown_tx(tx, reservation);
    }

    // 权威零投递证明（未发出预留）：仅 prepared 且从未离开本机、无请求/无回执/无写效果/无 running 子树时关闭。
    if reservation.state == ReservationState::Prepared {
        let (assignment, zero_children) =
            assignment_has_zero_children(tx, &reservation.assignment_id)?;
        let any_receipt: Option<i64> = tx
            .prepare(
                "SELECT 1 FROM execution_effect_receipts WHERE reservation_id = ?1 AND state != 'denied' LIMIT 1",
            )?
            .query_row(params![reservation.reservation_id], |row| row.get(0))
            .optional()?;
        if zero_children
            && assignment
                .as_ref()
                .is_none_or(|item| item.state != AssignmentState::Running)
            && any_receipt.is_none()
            && !has_non_dropped_write_outbox_in_scope(
                tx,
                None,
                Some(&reservation.reservation_id),
                Some(&reservation.assignment_id),
            )?
            && !has_reserve_activity_beyond_dropped(
                tx,
                Some(&reservation.reservation_id),
                Some(&reservation.assignment_id),
                true,
            )?
        {
            return Ok(tx.execute(
                "UPDATE execution_reservations
                 SET state = 'released',
                     denial_code = NULL,
                     revision = revision + 1
                 WHERE reservation_id = ?1
                   AND state = 'prepared'",
                params![reservation.reservation_id],
            )?);
        }
    }

    mark_reservation_unknown_tx(tx, reservation)
}

fn mark_reservation_unknown_tx(
    tx: &rusqlite::Transaction<'_>,
    reservation: &ExecutionReservation,
) -> CoordinationResult<usize> {
    if reservation.state == ReservationState::Unknown && reservation.denial_code.is_none() {
        return Ok(0);
    }
    Ok(tx.execute(
        "UPDATE execution_reservations
         SET state = 'unknown',
             denial_code = NULL,
             revision = revision + 1
         WHERE reservation_id = ?1",
        params![reservation.reservation_id],
    )?)
}

fn reconcile_cross_device_request(
    tx: &rusqlite::Transaction<'_>,
    request: &ExecutionRequest,
    reservation: Option<&ExecutionReservation>,
) -> CoordinationResult<usize> {
    match lookup_claim_for_reservation(tx, &ExpectedReservationClaim::from_request(request))? {
        ReservationClaimLookup::Matched(claim) => {
            if claim_is_terminally_settled(tx, &claim)? {
                return Ok(tx.execute(
                    "UPDATE execution_requests
                     SET state = 'released',
                         claim_id = ?3,
                         execution_epoch = ?4,
                         claim_revision = ?5,
                         denial_code = NULL,
                         revision = revision + 1
                     WHERE owner_device_id = ?1
                       AND reservation_id = ?2
                       AND state != 'released'",
                    params![
                        request.owner_device_id,
                        request.reservation_id,
                        claim.claim_id,
                        sqlite_i64(claim.execution_epoch, "execution_epoch")?,
                        sqlite_i64(claim.revision, "claim_revision")?,
                    ],
                )?);
            }
            return mark_request_unknown_tx(tx, request);
        }
        ReservationClaimLookup::Conflict => {
            return mark_request_unknown_tx(tx, request);
        }
        ReservationClaimLookup::None => {}
    }

    if request.claim_id.is_none()
        && reservation.is_some_and(|item| {
            request_matches_reservation_identity(request, item)
                && item.state == ReservationState::Denied
                && item.claim_id.is_none()
                && item.denial_code.is_some()
        })
    {
        let (_, zero_children) = assignment_has_zero_children(tx, &request.assignment_id)?;
        let non_denied_rcpt: Option<i64> = tx
            .prepare(
                "SELECT 1 FROM execution_effect_receipts WHERE reservation_id = ?1 AND state != 'denied' LIMIT 1",
            )?
            .query_row(params![request.reservation_id], |row| row.get(0))
            .optional()?;
        if zero_children
            && non_denied_rcpt.is_none()
            && !has_unsettled_outbox_in_scope(
                tx,
                None,
                Some(&request.reservation_id),
                Some(&request.assignment_id),
            )?
            && !has_non_dropped_write_outbox_in_scope(
                tx,
                None,
                Some(&request.reservation_id),
                Some(&request.assignment_id),
            )?
        {
            let denial = reservation
                .and_then(|item| item.denial_code.as_ref())
                .and_then(|code| store_work::enum_text(code).ok())
                .unwrap_or_else(|| "denied".to_string());
            return Ok(tx.execute(
                "UPDATE execution_requests
                 SET state = 'denied',
                     claim_id = NULL,
                     execution_epoch = NULL,
                     claim_revision = NULL,
                     denial_code = ?3,
                     revision = revision + 1
                 WHERE owner_device_id = ?1
                   AND reservation_id = ?2
                   AND state != 'denied'",
                params![request.owner_device_id, request.reservation_id, denial],
            )?);
        }
    }

    mark_request_unknown_tx(tx, request)
}

fn mark_request_unknown_tx(
    tx: &rusqlite::Transaction<'_>,
    request: &ExecutionRequest,
) -> CoordinationResult<usize> {
    if request.state == ReservationState::Unknown && request.denial_code.is_none() {
        return Ok(0);
    }
    Ok(tx.execute(
        "UPDATE execution_requests
         SET state = 'unknown',
             denial_code = NULL,
             revision = revision + 1
         WHERE owner_device_id = ?1
           AND reservation_id = ?2",
        params![request.owner_device_id, request.reservation_id],
    )?)
}

fn assignment_terminable_end_reason(
    conn: &Connection,
    assignment_id: &str,
) -> CoordinationResult<Option<AssignmentEndReason>> {
    let (Some(assignment), zero_children) = assignment_has_zero_children(conn, assignment_id)?
    else {
        return Ok(None);
    };
    if !zero_children || assignment.state == AssignmentState::Ended {
        return Ok(None);
    }

    let held_claim: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_claims
             WHERE occupancy = 'held'
               AND (current_assignment_id = ?1 OR (?2 IS NOT NULL AND claim_id = ?2))
             LIMIT 1",
        )?
        .query_row(params![assignment_id, assignment.claim_id], |row| {
            row.get(0)
        })
        .optional()?;
    if held_claim.is_some() {
        return Ok(None);
    }

    let open_reservation: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_reservations
             WHERE assignment_id = ?1
               AND state IN ('prepared', 'accepted', 'release_requested', 'unknown')
             LIMIT 1",
        )?
        .query_row(params![assignment_id], |row| row.get(0))
        .optional()?;
    if open_reservation.is_some() {
        return Ok(None);
    }

    let open_request: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_requests
             WHERE assignment_id = ?1
               AND state IN ('prepared', 'accepted', 'release_requested', 'unknown')
             LIMIT 1",
        )?
        .query_row(params![assignment_id], |row| row.get(0))
        .optional()?;
    if open_request.is_some() {
        return Ok(None);
    }

    if has_unsettled_outbox_in_scope(
        conn,
        assignment.claim_id.as_deref(),
        None,
        Some(assignment_id),
    )? || has_unknown_receipt_in_scope(
        conn,
        assignment.claim_id.as_deref(),
        None,
        Some(assignment_id),
    )? {
        return Ok(None);
    }

    let claim_ids = {
        let mut query = conn.prepare(
            "SELECT claim_id
             FROM execution_claims
             WHERE current_assignment_id = ?1
                OR (?2 IS NOT NULL AND claim_id = ?2)
             ORDER BY claim_id ASC",
        )?;
        let rows = query
            .query_map(params![assignment_id, assignment.claim_id], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    if claim_ids.len() > 1 {
        return Ok(None);
    }
    if claim_ids.is_empty() && assignment.claim_id.is_some() {
        return Ok(None);
    }

    let reservation_ids = {
        let mut query = conn.prepare(
            "SELECT reservation_id
             FROM execution_reservations
             WHERE assignment_id = ?1
             ORDER BY reservation_id ASC",
        )?;
        let rows = query
            .query_map(params![assignment_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    if let Some(claim_id) = claim_ids.first() {
        let Some(work_item) = store_work::read_work_item_tx(conn, &assignment.work_item_id)? else {
            return Ok(None);
        };
        let Some(claim) = store_execution::read_claim_tx(conn, claim_id)? else {
            return Ok(None);
        };
        let identity_matches = claim.current_assignment_id == assignment.assignment_id
            && assignment
                .claim_id
                .as_deref()
                .is_none_or(|cid| claim.claim_id == cid)
            && claim.coordinator_device_id == work_item.owner_device_id
            && claim.coordinator_epoch == work_item.coordinator_epoch
            && claim.execution_device_id == assignment.agent_instance.device_id
            && store_execution::same_instance(&claim.agent_instance, &assignment.agent_instance);
        if !identity_matches {
            return Ok(None);
        }
        // 若该 Assignment 存在关联预留，也必须均为 released 且与该唯一 Claim 身份一致，防止错位旧盘误关。
        for reservation_id in &reservation_ids {
            let Some(reservation) = store_dispatch::read_reservation_tx(conn, reservation_id)?
            else {
                return Ok(None);
            };
            if reservation.state != ReservationState::Released
                || !claim_matches_expected_reservation(
                    &claim,
                    &ExpectedReservationClaim::from_reservation(&reservation),
                )
            {
                return Ok(None);
            }
        }
        if claim_is_terminally_settled(conn, &claim)? {
            return Ok(claim.release_reason.map(release_reason_end_reason));
        }
        return Ok(None);
    }

    // 无 Claim 时：若预留或请求仍残留悬空 claim_id，绝不伪造收口。
    let dangling_ref: Option<i64> = conn
        .prepare(
            "SELECT 1 FROM execution_reservations WHERE assignment_id = ?1 AND claim_id IS NOT NULL
             UNION ALL
             SELECT 1 FROM execution_requests WHERE assignment_id = ?1 AND claim_id IS NOT NULL
             LIMIT 1",
        )?
        .query_row(params![assignment_id], |row| row.get(0))
        .optional()?;
    if dangling_ref.is_some() {
        return Ok(None);
    }

    // 无 Claim 时：仅在预留已权威拒收或权威零投递（pending 从未投递）时收口。
    let reservation_states = {
        let mut query =
            conn.prepare("SELECT state FROM execution_reservations WHERE assignment_id = ?1")?;
        let states = query
            .query_map(params![assignment_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        states
    };
    let has_denied = reservation_states.iter().any(|state| state == "denied");
    if reservation_states.is_empty() && assignment.state != AssignmentState::Pending {
        return Ok(None);
    }
    if has_non_dropped_write_outbox_in_scope(conn, None, None, Some(assignment_id))?
        || has_delivery_or_unknown_receipt_for_zero_delivery(conn, None, None, Some(assignment_id))?
        || has_reserve_activity_beyond_dropped(conn, None, Some(assignment_id), !has_denied)?
    {
        return Ok(None);
    }

    Ok(Some(if has_denied {
        AssignmentEndReason::Failed
    } else {
        AssignmentEndReason::Interrupted
    }))
}

fn has_active_local_execution(
    conn: &Connection,
    work_item_id: &str,
    self_device_id: &str,
) -> CoordinationResult<bool> {
    let active_assignments = {
        let mut query = conn.prepare(
            "SELECT agent_instance_json
             FROM assignments
             WHERE work_item_id = ?1
               AND state != 'ended'",
        )?;
        let rows = query
            .query_map(params![work_item_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    if active_assignments
        .iter()
        .any(|json| instance_device_id(json).as_deref() == Some(self_device_id))
    {
        return Ok(true);
    }

    let local_held_claim: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_claims c
             JOIN assignments a ON a.assignment_id = c.current_assignment_id
             WHERE a.work_item_id = ?1
               AND c.occupancy = 'held'
               AND c.coordinator_device_id = ?2
               AND c.execution_device_id = ?2
               AND c.agent_device_id = ?2
             LIMIT 1",
        )?
        .query_row(params![work_item_id, self_device_id], |row| row.get(0))
        .optional()?;
    if local_held_claim.is_some() {
        return Ok(true);
    }

    let local_outbox: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_outbox_effects
             WHERE work_item_id = ?1
               AND kind != 'peer_send'
               AND owner_device_id = ?2
               AND (execution_device_id IS NULL OR execution_device_id = ?2)
               AND state IN ('pending', 'executing', 'ambiguous')
             LIMIT 1",
        )?
        .query_row(params![work_item_id, self_device_id], |row| row.get(0))
        .optional()?;
    Ok(local_outbox.is_some())
}

fn work_item_has_unsettled_cross_device(
    conn: &Connection,
    work_item_id: &str,
    self_device_id: &str,
) -> CoordinationResult<bool> {
    let active_cross_assignments = {
        let mut query = conn.prepare(
            "SELECT agent_instance_json
             FROM assignments
             WHERE work_item_id = ?1
               AND state != 'ended'",
        )?;
        let rows = query
            .query_map(params![work_item_id], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    if active_cross_assignments
        .iter()
        .any(|json| instance_device_id(json).as_deref() != Some(self_device_id))
    {
        return Ok(true);
    }

    let held_cross_claim: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_claims c
             JOIN assignments a ON a.assignment_id = c.current_assignment_id
             WHERE a.work_item_id = ?1
               AND c.occupancy = 'held'
               AND (
                   c.coordinator_device_id != ?2
                   OR c.execution_device_id != ?2
                   OR c.agent_device_id != ?2
               )
             LIMIT 1",
        )?
        .query_row(params![work_item_id, self_device_id], |row| row.get(0))
        .optional()?;
    if held_cross_claim.is_some() {
        return Ok(true);
    }

    let open_cross_reservation: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_reservations r
             JOIN assignments a ON a.assignment_id = r.assignment_id
             WHERE a.work_item_id = ?1
               AND r.state IN ('prepared', 'accepted', 'release_requested', 'unknown')
               AND (r.owner_device_id != ?2 OR r.execution_device_id != ?2)
             LIMIT 1",
        )?
        .query_row(params![work_item_id, self_device_id], |row| row.get(0))
        .optional()?;
    if open_cross_reservation.is_some() {
        return Ok(true);
    }

    let open_cross_outbox: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_outbox_effects
             WHERE work_item_id = ?1
               AND state IN ('pending', 'executing', 'ambiguous')
               AND (
                   kind = 'peer_send'
                   OR owner_device_id != ?2
                   OR (execution_device_id IS NOT NULL AND execution_device_id != ?2)
               )
             LIMIT 1",
        )?
        .query_row(params![work_item_id, self_device_id], |row| row.get(0))
        .optional()?;
    if open_cross_outbox.is_some() {
        return Ok(true);
    }

    let unknown_receipt: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_effect_receipts r
             JOIN assignments a ON a.assignment_id = r.assignment_id
             WHERE a.work_item_id = ?1
               AND r.state = 'unknown'
               AND (r.owner_device_id != ?2 OR r.execution_device_id != ?2)
             LIMIT 1",
        )?
        .query_row(params![work_item_id, self_device_id], |row| row.get(0))
        .optional()?;
    Ok(unknown_receipt.is_some())
}

fn assignment_is_cross_device(
    conn: &Connection,
    assignment_id: &str,
    agent_instance_json: &str,
    self_device_id: &str,
) -> CoordinationResult<bool> {
    if instance_device_id(agent_instance_json).as_deref() != Some(self_device_id) {
        return Ok(true);
    }
    let cross_reservation: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_reservations
             WHERE assignment_id = ?1
               AND (owner_device_id != ?2 OR execution_device_id != ?2)
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?;
    if cross_reservation.is_some() {
        return Ok(true);
    }
    let cross_claim: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_claims
             WHERE current_assignment_id = ?1
               AND (
                   coordinator_device_id != ?2
                   OR execution_device_id != ?2
                   OR agent_device_id != ?2
               )
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?;
    if cross_claim.is_some() {
        return Ok(true);
    }
    let cross_outbox: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_outbox_effects
             WHERE assignment_id = ?1
               AND (
                   kind = 'peer_send'
                   OR owner_device_id != ?2
                   OR (execution_device_id IS NOT NULL AND execution_device_id != ?2)
               )
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?;
    if cross_outbox.is_some() {
        return Ok(true);
    }
    let cross_receipt: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_effect_receipts
             WHERE assignment_id = ?1
               AND (owner_device_id != ?2 OR execution_device_id != ?2)
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?;
    Ok(cross_receipt.is_some())
}

fn assignment_has_unsettled_cross_device(
    conn: &Connection,
    assignment_id: &str,
    agent_instance_json: &str,
    state: &str,
    self_device_id: &str,
) -> CoordinationResult<bool> {
    if state != "ended"
        && instance_device_id(agent_instance_json).as_deref() != Some(self_device_id)
    {
        return Ok(true);
    }
    let held_cross_claim: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_claims
             WHERE current_assignment_id = ?1
               AND occupancy = 'held'
               AND (
                   coordinator_device_id != ?2
                   OR execution_device_id != ?2
                   OR agent_device_id != ?2
               )
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?;
    if held_cross_claim.is_some() {
        return Ok(true);
    }
    let open_cross_reservation: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_reservations
             WHERE assignment_id = ?1
               AND state IN ('prepared', 'accepted', 'release_requested', 'unknown')
               AND (owner_device_id != ?2 OR execution_device_id != ?2)
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?;
    if open_cross_reservation.is_some() {
        return Ok(true);
    }
    let open_cross_outbox: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_outbox_effects
             WHERE assignment_id = ?1
               AND state IN ('pending', 'executing', 'ambiguous')
               AND (
                   kind = 'peer_send'
                   OR owner_device_id != ?2
                   OR (execution_device_id IS NOT NULL AND execution_device_id != ?2)
               )
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?;
    if open_cross_outbox.is_some() {
        return Ok(true);
    }
    let unknown_cross_receipt: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_effect_receipts
             WHERE assignment_id = ?1
               AND state = 'unknown'
               AND (owner_device_id != ?2 OR execution_device_id != ?2)
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?;
    Ok(unknown_cross_receipt.is_some())
}

fn assignment_has_denied_cross_device(
    conn: &Connection,
    assignment_id: &str,
    end_reason: Option<&str>,
    self_device_id: &str,
) -> CoordinationResult<bool> {
    if end_reason == Some("failed") {
        return Ok(true);
    }
    let denied_reservation: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_reservations
             WHERE assignment_id = ?1
               AND (owner_device_id != ?2 OR execution_device_id != ?2)
               AND state = 'denied'
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?;
    if denied_reservation.is_some() {
        return Ok(true);
    }
    let failed_claim: Option<i64> = conn
        .prepare(
            "SELECT 1
             FROM execution_claims
             WHERE current_assignment_id = ?1
               AND (
                   coordinator_device_id != ?2
                   OR execution_device_id != ?2
                   OR agent_device_id != ?2
               )
               AND release_reason = 'failed'
             LIMIT 1",
        )?
        .query_row(params![assignment_id, self_device_id], |row| row.get(0))
        .optional()?;
    Ok(failed_claim.is_some())
}

fn work_item_has_denied_cross_device(
    conn: &Connection,
    work_item_id: &str,
    self_device_id: &str,
) -> CoordinationResult<bool> {
    let assignments = {
        let mut query = conn.prepare(
            "SELECT assignment_id, agent_instance_json, state, end_reason
             FROM assignments
             WHERE work_item_id = ?1
             ORDER BY attempt DESC, started_at DESC, assignment_id DESC",
        )?;
        let rows = query
            .query_map(params![work_item_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    // 仅检查最新跨机尝试或当前仍未结清的跨机尝试，避免早先已结清的历史拒收错误覆盖后续尝试的关注度。
    let mut checked_latest = false;
    for (assignment_id, agent_instance_json, state, end_reason) in assignments {
        if !assignment_is_cross_device(conn, &assignment_id, &agent_instance_json, self_device_id)?
        {
            continue;
        }
        let is_latest = !checked_latest;
        checked_latest = true;
        let is_unsettled = assignment_has_unsettled_cross_device(
            conn,
            &assignment_id,
            &agent_instance_json,
            &state,
            self_device_id,
        )?;
        if (is_latest || is_unsettled)
            && assignment_has_denied_cross_device(
                conn,
                &assignment_id,
                end_reason.as_deref(),
                self_device_id,
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn to_json<T: Serialize>(value: &T) -> CoordinationResult<String> {
    serde_json::to_string(value).map_err(|_| CoordinationError::StorageCorrupt("json_serialize"))
}

/// 任务写事务的工作 revision 推进入口。能力 / 项目 / 迁移 DDL 不调用它。
fn bump_work_revision(conn: &Connection) -> CoordinationResult<u64> {
    let next = read_meta_u64(conn, "work_revision")?
        .checked_add(1)
        .ok_or(CoordinationError::StorageCorrupt("work_revision_overflow"))?;
    conn.execute(
        "UPDATE meta SET value = ?1 WHERE key = 'work_revision'",
        params![next.to_string()],
    )?;
    Ok(next)
}

fn ensure_work_write_allowed(conn: &Connection) -> CoordinationResult<()> {
    let authority = read_meta_string(conn, "scheduling_authority")?;
    let tombstone = read_meta_string(conn, "task_scheduling_tombstone")?;
    if authority != "coordination" || tombstone != "false" {
        return Err(CoordinationError::WorkWriteDenied);
    }
    Ok(())
}

fn format_timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Micros, true)
}

// SQLite 时间戳保存微秒；Effect.created_at 也使用同一精度，保持读回后的严格相等。
// Windows 时钟可带微秒以下部分，不能让一次持久化使刚创建的 lease 失效。
fn canonical_store_timestamp(value: DateTime<Utc>) -> DateTime<Utc> {
    value - chrono::Duration::nanoseconds(i64::from(value.timestamp_subsec_nanos() % 1_000))
}

fn sqlite_i64(value: u64, error: &'static str) -> CoordinationResult<i64> {
    i64::try_from(value).map_err(|_| CoordinationError::StorageCorrupt(error))
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

#[cfg(unix)]
fn secure_directory(path: &Path) -> CoordinationResult<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|_| CoordinationError::Storage(rusqlite::Error::InvalidPath(path.to_path_buf())))
}

#[cfg(not(unix))]
fn secure_directory(_path: &Path) -> CoordinationResult<()> {
    Ok(())
}

#[cfg(unix)]
fn secure_file(path: &Path) -> CoordinationResult<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|_| CoordinationError::Storage(rusqlite::Error::InvalidPath(path.to_path_buf())))
}

#[cfg(not(unix))]
fn secure_file(_path: &Path) -> CoordinationResult<()> {
    Ok(())
}

enum WorkStoreCommand {
    Execute(Box<dyn FnOnce(&mut WorkStore) + Send>),
    Consume {
        command: ConsumeEventCommand,
        respond: oneshot::Sender<CoordinationResult<ConsumeEventReceipt>>,
    },
    FindDuplicate {
        command: ConsumeEventCommand,
        respond: oneshot::Sender<CoordinationResult<Option<ConsumeEventReceipt>>>,
    },
    ReadInbox {
        source_id: String,
        source_event_id: String,
        respond: oneshot::Sender<CoordinationResult<Option<ConsumeEventReceipt>>>,
    },
    ReadOutbox {
        respond: oneshot::Sender<CoordinationResult<Vec<OutboxEffect>>>,
    },
    ReadRevision {
        respond: oneshot::Sender<CoordinationResult<u64>>,
    },
    SourceCursor {
        source_id: String,
        respond: oneshot::Sender<CoordinationResult<SourceCursor>>,
    },
    EnsureProject {
        project: Project,
        observed_root: Option<String>,
        respond: oneshot::Sender<CoordinationResult<Project>>,
    },
    ReadProject {
        project_id: String,
        respond: oneshot::Sender<CoordinationResult<Option<Project>>>,
    },
    ListProjects {
        respond: oneshot::Sender<CoordinationResult<Vec<Project>>>,
    },
    ListProjectRoots {
        respond: oneshot::Sender<CoordinationResult<Vec<(String, String)>>>,
    },
    SetProjectAccess {
        expected_project_revision: u64,
        expected_grant_revision: Option<u64>,
        grant: ProjectAccessGrant,
        respond: oneshot::Sender<CoordinationResult<(Project, ProjectAccessGrant)>>,
    },
    RevokeProjectAccess {
        project_id: String,
        agent_id: String,
        expected_project_revision: u64,
        expected_grant_revision: u64,
        respond: oneshot::Sender<CoordinationResult<Project>>,
    },
    ReplaceCapabilitySnapshot {
        expected_project_revision: u64,
        expected_grant_revision: u64,
        outcome: CapabilityScanOutcome,
        respond: oneshot::Sender<CoordinationResult<(CapabilitySnapshot, Project, Vec<Project>)>>,
    },
    RecordCapabilityScanFailure {
        project_id: String,
        agent_id: String,
        expected_project_revision: u64,
        expected_grant_revision: u64,
        diagnostics: Vec<ScanDiagnostic>,
        respond: oneshot::Sender<CoordinationResult<CapabilitySnapshot>>,
    },
    ListProjectAccessGrants {
        respond: oneshot::Sender<CoordinationResult<Vec<ProjectAccessGrant>>>,
    },
    ListCapabilitySnapshots {
        respond: oneshot::Sender<CoordinationResult<Vec<CapabilitySnapshot>>>,
    },
    SchedulingAuthority {
        respond: oneshot::Sender<CoordinationResult<SchedulingAuthoritySnapshot>>,
    },
    CutoverStatus {
        respond: oneshot::Sender<CoordinationResult<CutoverStatus>>,
    },
    CutoverBegin {
        expected_writer_epoch: u64,
        legacy_gate_version: String,
        respond: oneshot::Sender<CoordinationResult<CutoverStatus>>,
    },
    CutoverComplete {
        expected_writer_epoch: u64,
        respond: oneshot::Sender<CoordinationResult<CutoverStatus>>,
    },
    CutoverAbort {
        expected_writer_epoch: u64,
        respond: oneshot::Sender<CoordinationResult<CutoverStatus>>,
    },
    CutoverReverseBegin {
        expected_writer_epoch: u64,
        expected_checkpoint: String,
        respond: oneshot::Sender<CoordinationResult<CutoverStatus>>,
    },
    CutoverReverseAbort {
        expected_writer_epoch: u64,
        respond: oneshot::Sender<CoordinationResult<CutoverStatus>>,
    },
    CutoverRestoreLegacy {
        expected_writer_epoch: u64,
        expected_checkpoint: String,
        respond: oneshot::Sender<CoordinationResult<CutoverStatus>>,
    },
    ImportLegacy {
        owner_device_id: String,
        expected_writer_epoch: u64,
        batch: LegacyMigrationBatch,
        now: DateTime<Utc>,
        respond: oneshot::Sender<CoordinationResult<MigrationImportOutcome>>,
    },
    AcceptWork {
        mandate: Mandate,
        item: WorkItem,
        respond: oneshot::Sender<CoordinationResult<(Mandate, WorkItem)>>,
    },
    BeginAssignment {
        command: BeginAssignmentCommand,
        respond: oneshot::Sender<CoordinationResult<(Assignment, WorkItem)>>,
    },
    StopWork {
        owner_device_id: String,
        work_item_id: String,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
        respond: oneshot::Sender<CoordinationResult<(WorkItem, Option<Mandate>, Vec<Assignment>)>>,
    },
    CreateAcceptance {
        owner_device_id: String,
        record: AcceptanceRecord,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
        respond: oneshot::Sender<CoordinationResult<(AcceptanceRecord, WorkItem)>>,
    },
    CompleteWork {
        owner_device_id: String,
        record: AcceptanceRecord,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
        respond: oneshot::Sender<CoordinationResult<(AcceptanceRecord, WorkItem)>>,
    },
    WithdrawAcceptance {
        owner_device_id: String,
        acceptance_id: String,
        reason: String,
        expected_acceptance_revision: u64,
        expected_work_revision: Option<u64>,
        respond: oneshot::Sender<CoordinationResult<(AcceptanceRecord, WorkItem)>>,
    },
    SubscribeWork {
        owner_device_id: String,
        subscription: Subscription,
        expected_work_revision: u64,
        respond: oneshot::Sender<CoordinationResult<bool>>,
    },
    SetArtifactValidity {
        artifact_id: String,
        validity: ArtifactValidity,
        reason: Option<String>,
        expected_validity_revision: u64,
        respond: oneshot::Sender<CoordinationResult<Artifact>>,
    },
    RegisterWorkArtifact {
        owner_device_id: String,
        work_item_id: String,
        artifact: Artifact,
        expected_work_revision: u64,
        respond: oneshot::Sender<CoordinationResult<Artifact>>,
    },
    WorkCounts {
        respond: oneshot::Sender<CoordinationResult<WorkCounts>>,
    },
    ReadWorkItem {
        work_item_id: String,
        respond: oneshot::Sender<CoordinationResult<Option<WorkItem>>>,
    },
    ListWorkItems {
        limit: usize,
        respond: oneshot::Sender<CoordinationResult<Vec<WorkItem>>>,
    },
    ReadAssignment {
        assignment_id: String,
        respond: oneshot::Sender<CoordinationResult<Option<Assignment>>>,
    },
    ListAssignments {
        work_item_id: String,
        respond: oneshot::Sender<CoordinationResult<Vec<Assignment>>>,
    },
    ListAcceptances {
        work_item_id: String,
        respond: oneshot::Sender<CoordinationResult<Vec<AcceptanceRecord>>>,
    },
    ReserveExecution {
        request: ExecutionRequest,
        target: ReservationTarget,
        respond: oneshot::Sender<CoordinationResult<ReserveOutcome>>,
    },
    ReserveExecutionReceipt {
        effect_id: String,
        request: ExecutionRequest,
        target: ReservationTarget,
        respond: oneshot::Sender<CoordinationResult<ExecutionReceiptOutcome>>,
    },
    ReleaseExecutionReceipt {
        request: ReleaseExecutionRequest,
        respond: oneshot::Sender<CoordinationResult<ExecutionReceiptOutcome>>,
    },
    QueryExecution {
        owner_device_id: String,
        reservation_id: String,
        respond: oneshot::Sender<CoordinationResult<ExecutionResponse>>,
    },
    QueryExecutionEffect {
        owner_device_id: String,
        reservation_id: String,
        effect_id: String,
        respond: oneshot::Sender<CoordinationResult<ExecutionResponse>>,
    },
    RegisterObservedExecution {
        claim: ExecutionClaim,
        respond: oneshot::Sender<CoordinationResult<ExecutionClaim>>,
    },
    RecordExecutionEvidence {
        evidence: Evidence,
        respond: oneshot::Sender<CoordinationResult<()>>,
    },
    MarkExecutionRunning {
        claim_id: String,
        expected_revision: u64,
        respond: oneshot::Sender<CoordinationResult<ExecutionClaim>>,
    },
    ReleaseExecution {
        claim_id: String,
        reason: ReleaseReason,
        evidence_id: Option<String>,
        expected_revision: u64,
        respond: oneshot::Sender<CoordinationResult<ExecutionClaim>>,
    },
    ContinueExecution {
        claim_id: String,
        assignment_id: String,
        expected_revision: u64,
        respond: oneshot::Sender<CoordinationResult<ExecutionClaim>>,
    },
    ReadExecutionClaim {
        claim_id: String,
        respond: oneshot::Sender<CoordinationResult<Option<ExecutionClaim>>>,
    },
    HeldExecutionClaims {
        execution_device_id: String,
        respond: oneshot::Sender<CoordinationResult<Vec<ExecutionClaim>>>,
    },
    Dispatch {
        command: DispatchCommand,
        respond: oneshot::Sender<CoordinationResult<DispatchOutcome>>,
    },
    ReadReservation {
        reservation_id: String,
        respond: oneshot::Sender<CoordinationResult<Option<ExecutionReservation>>>,
    },
    ReadExecutionEffect {
        effect_id: String,
        respond: oneshot::Sender<CoordinationResult<Option<ExecutionOutboxEffect>>>,
    },
    ListExecutionEffects {
        work_item_id: Option<String>,
        respond: oneshot::Sender<CoordinationResult<Vec<ExecutionOutboxEffect>>>,
    },
    ClaimExecutionEffect {
        effect_id: String,
        respond: oneshot::Sender<CoordinationResult<ExecutionOutboxEffect>>,
    },
    FinishExecutionEffect {
        effect_id: String,
        expected_attempt: u32,
        state: OutboxState,
        respond: oneshot::Sender<CoordinationResult<ExecutionOutboxEffect>>,
    },
    SettleAmbiguousExecutionEffect {
        effect_id: String,
        expected_attempt: u32,
        state: OutboxState,
        respond: oneshot::Sender<CoordinationResult<ExecutionOutboxEffect>>,
    },
    Recover {
        self_device_id: String,
        respond: oneshot::Sender<CoordinationResult<usize>>,
    },
    RecoverExecutionOutbox {
        respond: oneshot::Sender<CoordinationResult<usize>>,
    },
    CheckExecutionGate {
        effect_id: String,
        checkpoint: ExecutionGateCheckpoint,
        facts: ExecutionGateFacts,
        respond: oneshot::Sender<CoordinationResult<()>>,
    },
    Shutdown,
}

#[derive(Clone)]
pub struct WorkStoreHandle {
    tx: mpsc::Sender<WorkStoreCommand>,
    database_path: PathBuf,
}

impl std::fmt::Debug for WorkStoreHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkStoreHandle").finish_non_exhaustive()
    }
}

impl WorkStoreHandle {
    pub(crate) fn with_codex_project_snapshot<R>(
        &self,
        project_id: &str,
        submission: bool,
        publish: impl FnOnce(&[Project]) -> R,
    ) -> CoordinationResult<R> {
        WorkStore::with_codex_project_snapshot(&self.database_path, project_id, submission, publish)
    }

    /// typed 内部操作仍在同一 actor 执行，不暴露通用 IPC 或第二个写者。
    pub(crate) async fn access<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut WorkStore) -> CoordinationResult<T> + Send + 'static,
    ) -> CoordinationResult<T> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::Execute(Box::new(move |store| {
                let _ = respond.send(operation(store));
            })))
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn consume_event(
        &self,
        command: ConsumeEventCommand,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::Consume { command, respond })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub fn try_consume_event(
        &self,
        command: ConsumeEventCommand,
    ) -> CoordinationResult<oneshot::Receiver<CoordinationResult<ConsumeEventReceipt>>> {
        let (respond, response) = oneshot::channel();
        self.tx
            .try_send(WorkStoreCommand::Consume { command, respond })
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        Ok(response)
    }

    pub async fn find_duplicate(
        &self,
        command: ConsumeEventCommand,
    ) -> CoordinationResult<Option<ConsumeEventReceipt>> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::FindDuplicate { command, respond })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn read_inbox(
        &self,
        source_id: String,
        source_event_id: String,
    ) -> CoordinationResult<Option<ConsumeEventReceipt>> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::ReadInbox {
                source_id,
                source_event_id,
                respond,
            })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn read_outbox(&self) -> CoordinationResult<Vec<OutboxEffect>> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::ReadOutbox { respond })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn work_revision(&self) -> CoordinationResult<u64> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::ReadRevision { respond })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn source_cursor(&self, source_id: String) -> CoordinationResult<SourceCursor> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::SourceCursor { source_id, respond })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn ensure_project(
        &self,
        project: Project,
        observed_root: Option<String>,
    ) -> CoordinationResult<Project> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::EnsureProject {
                project,
                observed_root,
                respond,
            })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn project(&self, project_id: String) -> CoordinationResult<Option<Project>> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::ReadProject {
                project_id,
                respond,
            })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn list_projects(&self) -> CoordinationResult<Vec<Project>> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::ListProjects { respond })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn list_project_roots(&self) -> CoordinationResult<Vec<(String, String)>> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::ListProjectRoots { respond })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn set_project_access(
        &self,
        expected_project_revision: u64,
        expected_grant_revision: Option<u64>,
        grant: ProjectAccessGrant,
    ) -> CoordinationResult<(Project, ProjectAccessGrant)> {
        self.request(|respond| WorkStoreCommand::SetProjectAccess {
            expected_project_revision,
            expected_grant_revision,
            grant,
            respond,
        })
        .await
    }

    pub async fn revoke_project_access(
        &self,
        project_id: String,
        agent_id: String,
        expected_project_revision: u64,
        expected_grant_revision: u64,
    ) -> CoordinationResult<Project> {
        self.request(|respond| WorkStoreCommand::RevokeProjectAccess {
            project_id,
            agent_id,
            expected_project_revision,
            expected_grant_revision,
            respond,
        })
        .await
    }

    pub async fn replace_capability_snapshot(
        &self,
        expected_project_revision: u64,
        expected_grant_revision: u64,
        outcome: CapabilityScanOutcome,
    ) -> CoordinationResult<(CapabilitySnapshot, Project, Vec<Project>)> {
        self.request(|respond| WorkStoreCommand::ReplaceCapabilitySnapshot {
            expected_project_revision,
            expected_grant_revision,
            outcome,
            respond,
        })
        .await
    }

    pub async fn record_capability_scan_failure(
        &self,
        project_id: String,
        agent_id: String,
        expected_project_revision: u64,
        expected_grant_revision: u64,
        diagnostics: Vec<ScanDiagnostic>,
    ) -> CoordinationResult<CapabilitySnapshot> {
        self.request(|respond| WorkStoreCommand::RecordCapabilityScanFailure {
            project_id,
            agent_id,
            expected_project_revision,
            expected_grant_revision,
            diagnostics,
            respond,
        })
        .await
    }

    pub async fn list_project_access_grants(&self) -> CoordinationResult<Vec<ProjectAccessGrant>> {
        self.request(|respond| WorkStoreCommand::ListProjectAccessGrants { respond })
            .await
    }

    pub async fn list_capability_snapshots(&self) -> CoordinationResult<Vec<CapabilitySnapshot>> {
        self.request(|respond| WorkStoreCommand::ListCapabilitySnapshots { respond })
            .await
    }

    async fn request<R>(
        &self,
        command: impl FnOnce(oneshot::Sender<CoordinationResult<R>>) -> WorkStoreCommand,
    ) -> CoordinationResult<R> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(command(respond))
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn scheduling_authority(&self) -> CoordinationResult<SchedulingAuthoritySnapshot> {
        let (respond, response) = oneshot::channel();
        self.tx
            .send(WorkStoreCommand::SchedulingAuthority { respond })
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        response
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)?
    }

    pub async fn cutover_status(&self) -> CoordinationResult<CutoverStatus> {
        self.request(|respond| WorkStoreCommand::CutoverStatus { respond })
            .await
    }

    pub async fn cutover_begin(
        &self,
        expected_writer_epoch: u64,
        legacy_gate_version: String,
    ) -> CoordinationResult<CutoverStatus> {
        self.request(|respond| WorkStoreCommand::CutoverBegin {
            expected_writer_epoch,
            legacy_gate_version,
            respond,
        })
        .await
    }

    pub async fn cutover_complete(
        &self,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<CutoverStatus> {
        self.request(|respond| WorkStoreCommand::CutoverComplete {
            expected_writer_epoch,
            respond,
        })
        .await
    }

    pub async fn cutover_abort(
        &self,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<CutoverStatus> {
        self.request(|respond| WorkStoreCommand::CutoverAbort {
            expected_writer_epoch,
            respond,
        })
        .await
    }

    pub async fn cutover_reverse_begin(
        &self,
        expected_writer_epoch: u64,
        expected_checkpoint: String,
    ) -> CoordinationResult<CutoverStatus> {
        self.request(|respond| WorkStoreCommand::CutoverReverseBegin {
            expected_writer_epoch,
            expected_checkpoint,
            respond,
        })
        .await
    }

    pub async fn cutover_reverse_abort(
        &self,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<CutoverStatus> {
        self.request(|respond| WorkStoreCommand::CutoverReverseAbort {
            expected_writer_epoch,
            respond,
        })
        .await
    }

    pub async fn cutover_restore_legacy(
        &self,
        expected_writer_epoch: u64,
        expected_checkpoint: String,
    ) -> CoordinationResult<CutoverStatus> {
        self.request(|respond| WorkStoreCommand::CutoverRestoreLegacy {
            expected_writer_epoch,
            expected_checkpoint,
            respond,
        })
        .await
    }

    pub async fn import_legacy(
        &self,
        owner_device_id: String,
        expected_writer_epoch: u64,
        batch: LegacyMigrationBatch,
    ) -> CoordinationResult<MigrationImportOutcome> {
        self.request(|respond| WorkStoreCommand::ImportLegacy {
            owner_device_id,
            expected_writer_epoch,
            batch,
            now: Utc::now(),
            respond,
        })
        .await
    }

    pub async fn accept_work(
        &self,
        mandate: Mandate,
        item: WorkItem,
    ) -> CoordinationResult<(Mandate, WorkItem)> {
        self.request(|respond| WorkStoreCommand::AcceptWork {
            mandate,
            item,
            respond,
        })
        .await
    }

    pub async fn begin_assignment(
        &self,
        command: BeginAssignmentCommand,
    ) -> CoordinationResult<(Assignment, WorkItem)> {
        self.request(|respond| WorkStoreCommand::BeginAssignment { command, respond })
            .await
    }

    pub async fn stop_work(
        &self,
        owner_device_id: String,
        work_item_id: String,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
    ) -> CoordinationResult<(WorkItem, Option<Mandate>, Vec<Assignment>)> {
        self.request(|respond| WorkStoreCommand::StopWork {
            owner_device_id,
            work_item_id,
            expected_work_revision,
            expected_mandate_revision,
            respond,
        })
        .await
    }

    pub async fn create_acceptance(
        &self,
        owner_device_id: String,
        record: AcceptanceRecord,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        self.request(|respond| WorkStoreCommand::CreateAcceptance {
            owner_device_id,
            record,
            expected_work_revision,
            expected_mandate_revision,
            respond,
        })
        .await
    }

    pub async fn complete_work(
        &self,
        owner_device_id: String,
        record: AcceptanceRecord,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        self.request(|respond| WorkStoreCommand::CompleteWork {
            owner_device_id,
            record,
            expected_work_revision,
            expected_mandate_revision,
            respond,
        })
        .await
    }

    pub async fn withdraw_acceptance(
        &self,
        owner_device_id: String,
        acceptance_id: String,
        reason: String,
        expected_acceptance_revision: u64,
        expected_work_revision: Option<u64>,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        self.request(|respond| WorkStoreCommand::WithdrawAcceptance {
            owner_device_id,
            acceptance_id,
            reason,
            expected_acceptance_revision,
            expected_work_revision,
            respond,
        })
        .await
    }

    pub async fn subscribe_work(
        &self,
        owner_device_id: String,
        subscription: Subscription,
        expected_work_revision: u64,
    ) -> CoordinationResult<bool> {
        self.request(|respond| WorkStoreCommand::SubscribeWork {
            owner_device_id,
            subscription,
            expected_work_revision,
            respond,
        })
        .await
    }

    pub async fn set_artifact_validity(
        &self,
        artifact_id: String,
        validity: ArtifactValidity,
        reason: Option<String>,
        expected_validity_revision: u64,
    ) -> CoordinationResult<Artifact> {
        self.request(|respond| WorkStoreCommand::SetArtifactValidity {
            artifact_id,
            validity,
            reason,
            expected_validity_revision,
            respond,
        })
        .await
    }

    pub async fn register_work_artifact(
        &self,
        owner_device_id: String,
        work_item_id: String,
        artifact: Artifact,
        expected_work_revision: u64,
    ) -> CoordinationResult<Artifact> {
        self.request(|respond| WorkStoreCommand::RegisterWorkArtifact {
            owner_device_id,
            work_item_id,
            artifact,
            expected_work_revision,
            respond,
        })
        .await
    }

    pub async fn work_counts(&self) -> CoordinationResult<WorkCounts> {
        self.request(|respond| WorkStoreCommand::WorkCounts { respond })
            .await
    }

    pub async fn work_item(&self, work_item_id: String) -> CoordinationResult<Option<WorkItem>> {
        self.request(|respond| WorkStoreCommand::ReadWorkItem {
            work_item_id,
            respond,
        })
        .await
    }

    pub async fn list_work_items(&self, limit: usize) -> CoordinationResult<Vec<WorkItem>> {
        self.request(|respond| WorkStoreCommand::ListWorkItems { limit, respond })
            .await
    }

    pub async fn assignment(
        &self,
        assignment_id: String,
    ) -> CoordinationResult<Option<Assignment>> {
        self.request(|respond| WorkStoreCommand::ReadAssignment {
            assignment_id,
            respond,
        })
        .await
    }

    pub async fn list_assignments(
        &self,
        work_item_id: String,
    ) -> CoordinationResult<Vec<Assignment>> {
        self.request(|respond| WorkStoreCommand::ListAssignments {
            work_item_id,
            respond,
        })
        .await
    }

    pub async fn list_acceptances(
        &self,
        work_item_id: String,
    ) -> CoordinationResult<Vec<AcceptanceRecord>> {
        self.request(|respond| WorkStoreCommand::ListAcceptances {
            work_item_id,
            respond,
        })
        .await
    }

    pub async fn reserve_execution(
        &self,
        request: ExecutionRequest,
        target: ReservationTarget,
    ) -> CoordinationResult<ReserveOutcome> {
        self.request(|respond| WorkStoreCommand::ReserveExecution {
            request,
            target,
            respond,
        })
        .await
    }

    pub async fn reserve_execution_with_receipt(
        &self,
        effect_id: String,
        request: ExecutionRequest,
        target: ReservationTarget,
    ) -> CoordinationResult<ExecutionReceiptOutcome> {
        self.request(|respond| WorkStoreCommand::ReserveExecutionReceipt {
            effect_id,
            request,
            target,
            respond,
        })
        .await
    }

    pub async fn release_execution_with_receipt(
        &self,
        request: ReleaseExecutionRequest,
    ) -> CoordinationResult<ExecutionReceiptOutcome> {
        self.request(|respond| WorkStoreCommand::ReleaseExecutionReceipt { request, respond })
            .await
    }

    pub async fn query_execution(
        &self,
        owner_device_id: String,
        reservation_id: String,
    ) -> CoordinationResult<ExecutionResponse> {
        self.request(|respond| WorkStoreCommand::QueryExecution {
            owner_device_id,
            reservation_id,
            respond,
        })
        .await
    }

    pub async fn query_execution_effect(
        &self,
        owner_device_id: String,
        reservation_id: String,
        effect_id: String,
    ) -> CoordinationResult<ExecutionResponse> {
        self.request(|respond| WorkStoreCommand::QueryExecutionEffect {
            owner_device_id,
            reservation_id,
            effect_id,
            respond,
        })
        .await
    }

    pub async fn register_observed_execution(
        &self,
        claim: ExecutionClaim,
    ) -> CoordinationResult<ExecutionClaim> {
        self.request(|respond| WorkStoreCommand::RegisterObservedExecution { claim, respond })
            .await
    }

    pub async fn record_execution_evidence(&self, evidence: Evidence) -> CoordinationResult<()> {
        self.request(|respond| WorkStoreCommand::RecordExecutionEvidence { evidence, respond })
            .await
    }

    pub async fn mark_execution_running(
        &self,
        claim_id: String,
        expected_revision: u64,
    ) -> CoordinationResult<ExecutionClaim> {
        self.request(|respond| WorkStoreCommand::MarkExecutionRunning {
            claim_id,
            expected_revision,
            respond,
        })
        .await
    }

    pub async fn release_execution_claim(
        &self,
        claim_id: String,
        reason: ReleaseReason,
        evidence_id: Option<String>,
        expected_revision: u64,
    ) -> CoordinationResult<ExecutionClaim> {
        self.request(|respond| WorkStoreCommand::ReleaseExecution {
            claim_id,
            reason,
            evidence_id,
            expected_revision,
            respond,
        })
        .await
    }

    pub async fn continue_execution_claim(
        &self,
        claim_id: String,
        assignment_id: String,
        expected_revision: u64,
    ) -> CoordinationResult<ExecutionClaim> {
        self.request(|respond| WorkStoreCommand::ContinueExecution {
            claim_id,
            assignment_id,
            expected_revision,
            respond,
        })
        .await
    }

    pub async fn execution_claim(
        &self,
        claim_id: String,
    ) -> CoordinationResult<Option<ExecutionClaim>> {
        self.request(|respond| WorkStoreCommand::ReadExecutionClaim { claim_id, respond })
            .await
    }

    pub async fn held_claims(
        &self,
        execution_device_id: String,
    ) -> CoordinationResult<Vec<ExecutionClaim>> {
        self.request(|respond| WorkStoreCommand::HeldExecutionClaims {
            execution_device_id,
            respond,
        })
        .await
    }

    pub async fn dispatch(&self, command: DispatchCommand) -> CoordinationResult<DispatchOutcome> {
        self.request(|respond| WorkStoreCommand::Dispatch { command, respond })
            .await
    }

    pub async fn execution_reservation(
        &self,
        reservation_id: String,
    ) -> CoordinationResult<Option<ExecutionReservation>> {
        self.request(|respond| WorkStoreCommand::ReadReservation {
            reservation_id,
            respond,
        })
        .await
    }

    pub async fn execution_effect(
        &self,
        effect_id: String,
    ) -> CoordinationResult<Option<ExecutionOutboxEffect>> {
        self.request(|respond| WorkStoreCommand::ReadExecutionEffect { effect_id, respond })
            .await
    }

    pub async fn list_execution_effects(
        &self,
        work_item_id: Option<String>,
    ) -> CoordinationResult<Vec<ExecutionOutboxEffect>> {
        self.request(|respond| WorkStoreCommand::ListExecutionEffects {
            work_item_id,
            respond,
        })
        .await
    }

    pub async fn claim_execution_effect(
        &self,
        effect_id: String,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        self.request(|respond| WorkStoreCommand::ClaimExecutionEffect { effect_id, respond })
            .await
    }

    pub async fn finish_execution_effect(
        &self,
        effect_id: String,
        expected_attempt: u32,
        state: OutboxState,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        self.request(|respond| WorkStoreCommand::FinishExecutionEffect {
            effect_id,
            expected_attempt,
            state,
            respond,
        })
        .await
    }

    pub async fn settle_ambiguous_execution_effect(
        &self,
        effect_id: String,
        expected_attempt: u32,
        state: OutboxState,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        self.request(|respond| WorkStoreCommand::SettleAmbiguousExecutionEffect {
            effect_id,
            expected_attempt,
            state,
            respond,
        })
        .await
    }

    pub async fn recover(&self, self_device_id: String) -> CoordinationResult<usize> {
        self.request(|respond| WorkStoreCommand::Recover {
            self_device_id,
            respond,
        })
        .await
    }

    pub async fn recover_execution_outbox(&self) -> CoordinationResult<usize> {
        self.request(|respond| WorkStoreCommand::RecoverExecutionOutbox { respond })
            .await
    }

    pub async fn check_execution_gate(
        &self,
        effect_id: String,
        checkpoint: ExecutionGateCheckpoint,
        facts: ExecutionGateFacts,
    ) -> CoordinationResult<()> {
        self.request(|respond| WorkStoreCommand::CheckExecutionGate {
            effect_id,
            checkpoint,
            facts,
            respond,
        })
        .await
    }

    async fn shutdown(&self) -> CoordinationResult<()> {
        self.tx
            .send(WorkStoreCommand::Shutdown)
            .await
            .map_err(|_| CoordinationError::CoordinationUnavailable)
    }
}

pub struct WorkStoreActor {
    pub handle: WorkStoreHandle,
    join: Option<JoinHandle<()>>,
}

impl WorkStoreActor {
    pub fn spawn(path: impl Into<PathBuf>) -> CoordinationResult<Self> {
        let path = path.into();
        let mut store = WorkStore::open(&path)?;
        let database_path = path
            .canonicalize()
            .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        let (tx, mut rx) = mpsc::channel(ACTOR_QUEUE_CAPACITY);
        let join = tokio::task::spawn_blocking(move || {
            while let Some(command) = rx.blocking_recv() {
                match command {
                    WorkStoreCommand::Execute(operation) => operation(&mut store),
                    WorkStoreCommand::Consume { command, respond } => {
                        let _ = respond.send(store.consume_event(command));
                    }
                    WorkStoreCommand::FindDuplicate { command, respond } => {
                        let _ = respond.send(store.find_duplicate(command));
                    }
                    WorkStoreCommand::ReadInbox {
                        source_id,
                        source_event_id,
                        respond,
                    } => {
                        let _ = respond.send(store.read_inbox(&source_id, &source_event_id));
                    }
                    WorkStoreCommand::ReadOutbox { respond } => {
                        let _ = respond.send(store.read_outbox());
                    }
                    WorkStoreCommand::ReadRevision { respond } => {
                        let _ = respond.send(store.work_revision());
                    }
                    WorkStoreCommand::SourceCursor { source_id, respond } => {
                        let _ = respond.send(store.source_cursor(&source_id));
                    }
                    WorkStoreCommand::EnsureProject {
                        project,
                        observed_root,
                        respond,
                    } => {
                        let _ = respond.send(store.ensure_project(project, observed_root));
                    }
                    WorkStoreCommand::ReadProject {
                        project_id,
                        respond,
                    } => {
                        let _ = respond.send(store.project(&project_id));
                    }
                    WorkStoreCommand::ListProjects { respond } => {
                        let _ = respond.send(store.list_projects());
                    }
                    WorkStoreCommand::ListProjectRoots { respond } => {
                        let _ = respond.send(store.list_project_roots());
                    }
                    WorkStoreCommand::SetProjectAccess {
                        expected_project_revision,
                        expected_grant_revision,
                        grant,
                        respond,
                    } => {
                        let _ = respond.send(store.set_project_access(
                            expected_project_revision,
                            expected_grant_revision,
                            grant,
                        ));
                    }
                    WorkStoreCommand::RevokeProjectAccess {
                        project_id,
                        agent_id,
                        expected_project_revision,
                        expected_grant_revision,
                        respond,
                    } => {
                        let _ = respond.send(store.revoke_project_access(
                            &project_id,
                            &agent_id,
                            expected_project_revision,
                            expected_grant_revision,
                        ));
                    }
                    WorkStoreCommand::ReplaceCapabilitySnapshot {
                        expected_project_revision,
                        expected_grant_revision,
                        outcome,
                        respond,
                    } => {
                        let _ = respond.send(store.replace_capability_snapshot(
                            expected_project_revision,
                            expected_grant_revision,
                            outcome,
                        ));
                    }
                    WorkStoreCommand::RecordCapabilityScanFailure {
                        project_id,
                        agent_id,
                        expected_project_revision,
                        expected_grant_revision,
                        diagnostics,
                        respond,
                    } => {
                        let _ = respond.send(store.record_capability_scan_failure(
                            &project_id,
                            &agent_id,
                            expected_project_revision,
                            expected_grant_revision,
                            diagnostics,
                        ));
                    }
                    WorkStoreCommand::ListProjectAccessGrants { respond } => {
                        let _ = respond.send(store.list_project_access_grants());
                    }
                    WorkStoreCommand::ListCapabilitySnapshots { respond } => {
                        let _ = respond.send(store.list_capability_snapshots());
                    }
                    WorkStoreCommand::SchedulingAuthority { respond } => {
                        let _ = respond.send(store.scheduling_authority());
                    }
                    WorkStoreCommand::CutoverStatus { respond } => {
                        let _ = respond.send(store.cutover_status());
                    }
                    WorkStoreCommand::CutoverBegin {
                        expected_writer_epoch,
                        legacy_gate_version,
                        respond,
                    } => {
                        let _ = respond
                            .send(store.cutover_begin(expected_writer_epoch, &legacy_gate_version));
                    }
                    WorkStoreCommand::CutoverComplete {
                        expected_writer_epoch,
                        respond,
                    } => {
                        let _ = respond.send(store.cutover_complete(expected_writer_epoch));
                    }
                    WorkStoreCommand::CutoverAbort {
                        expected_writer_epoch,
                        respond,
                    } => {
                        let _ = respond.send(store.cutover_abort(expected_writer_epoch));
                    }
                    WorkStoreCommand::CutoverReverseBegin {
                        expected_writer_epoch,
                        expected_checkpoint,
                        respond,
                    } => {
                        let _ = respond.send(
                            store
                                .cutover_reverse_begin(expected_writer_epoch, &expected_checkpoint),
                        );
                    }
                    WorkStoreCommand::CutoverReverseAbort {
                        expected_writer_epoch,
                        respond,
                    } => {
                        let _ = respond.send(store.cutover_reverse_abort(expected_writer_epoch));
                    }
                    WorkStoreCommand::CutoverRestoreLegacy {
                        expected_writer_epoch,
                        expected_checkpoint,
                        respond,
                    } => {
                        let _ =
                            respond.send(store.cutover_restore_legacy(
                                expected_writer_epoch,
                                &expected_checkpoint,
                            ));
                    }
                    WorkStoreCommand::ImportLegacy {
                        owner_device_id,
                        expected_writer_epoch,
                        batch,
                        now,
                        respond,
                    } => {
                        let _ = respond.send(store.import_legacy(
                            &owner_device_id,
                            expected_writer_epoch,
                            &batch,
                            now,
                        ));
                    }
                    WorkStoreCommand::AcceptWork {
                        mandate,
                        item,
                        respond,
                    } => {
                        let _ = respond.send(store.accept_work(&mandate, &item));
                    }
                    WorkStoreCommand::BeginAssignment { command, respond } => {
                        let _ = respond.send(store.begin_assignment(&command));
                    }
                    WorkStoreCommand::StopWork {
                        owner_device_id,
                        work_item_id,
                        expected_work_revision,
                        expected_mandate_revision,
                        respond,
                    } => {
                        let _ = respond.send(store.stop_work(
                            &owner_device_id,
                            &work_item_id,
                            expected_work_revision,
                            expected_mandate_revision,
                            Utc::now(),
                        ));
                    }
                    WorkStoreCommand::CreateAcceptance {
                        owner_device_id,
                        record,
                        expected_work_revision,
                        expected_mandate_revision,
                        respond,
                    } => {
                        let _ = respond.send(store.create_acceptance(
                            &owner_device_id,
                            &record,
                            expected_work_revision,
                            expected_mandate_revision,
                        ));
                    }
                    WorkStoreCommand::CompleteWork {
                        owner_device_id,
                        record,
                        expected_work_revision,
                        expected_mandate_revision,
                        respond,
                    } => {
                        let _ = respond.send(store.complete_work(
                            &owner_device_id,
                            &record,
                            expected_work_revision,
                            expected_mandate_revision,
                        ));
                    }
                    WorkStoreCommand::WithdrawAcceptance {
                        owner_device_id,
                        acceptance_id,
                        reason,
                        expected_acceptance_revision,
                        expected_work_revision,
                        respond,
                    } => {
                        let _ = respond.send(store.withdraw_current_acceptance(
                            &owner_device_id,
                            &acceptance_id,
                            &reason,
                            expected_acceptance_revision,
                            expected_work_revision,
                            Utc::now(),
                        ));
                    }
                    WorkStoreCommand::SubscribeWork {
                        owner_device_id,
                        subscription,
                        expected_work_revision,
                        respond,
                    } => {
                        let _ = respond.send(store.subscribe_work(
                            &owner_device_id,
                            &subscription,
                            expected_work_revision,
                        ));
                    }
                    WorkStoreCommand::SetArtifactValidity {
                        artifact_id,
                        validity,
                        reason,
                        expected_validity_revision,
                        respond,
                    } => {
                        let _ = respond.send(store.set_artifact_validity(
                            &artifact_id,
                            validity,
                            reason.as_deref(),
                            expected_validity_revision,
                        ));
                    }
                    WorkStoreCommand::RegisterWorkArtifact {
                        owner_device_id,
                        work_item_id,
                        artifact,
                        expected_work_revision,
                        respond,
                    } => {
                        let _ = respond.send(store.register_work_artifact(
                            &owner_device_id,
                            &work_item_id,
                            &artifact,
                            expected_work_revision,
                        ));
                    }
                    WorkStoreCommand::WorkCounts { respond } => {
                        let _ = respond.send(store.work_counts());
                    }
                    WorkStoreCommand::ReadWorkItem {
                        work_item_id,
                        respond,
                    } => {
                        let _ = respond.send(store.work_item(&work_item_id));
                    }
                    WorkStoreCommand::ListWorkItems { limit, respond } => {
                        let _ = respond.send(store.list_work_items(limit));
                    }
                    WorkStoreCommand::ReadAssignment {
                        assignment_id,
                        respond,
                    } => {
                        let _ = respond.send(store.assignment(&assignment_id));
                    }
                    WorkStoreCommand::ListAssignments {
                        work_item_id,
                        respond,
                    } => {
                        let _ = respond.send(store.list_assignments(&work_item_id));
                    }
                    WorkStoreCommand::ListAcceptances {
                        work_item_id,
                        respond,
                    } => {
                        let _ = respond.send(store.list_acceptances(&work_item_id));
                    }
                    WorkStoreCommand::ReserveExecution {
                        request,
                        target,
                        respond,
                    } => {
                        let _ = respond.send(store.reserve_execution(&request, &target));
                    }
                    WorkStoreCommand::ReserveExecutionReceipt {
                        effect_id,
                        request,
                        target,
                        respond,
                    } => {
                        let _ = respond.send(
                            store.reserve_execution_with_receipt(&effect_id, &request, &target),
                        );
                    }
                    WorkStoreCommand::ReleaseExecutionReceipt { request, respond } => {
                        let _ = respond.send(store.release_execution_with_receipt(&request));
                    }
                    WorkStoreCommand::QueryExecution {
                        owner_device_id,
                        reservation_id,
                        respond,
                    } => {
                        let _ =
                            respond.send(store.query_execution(&owner_device_id, &reservation_id));
                    }
                    WorkStoreCommand::QueryExecutionEffect {
                        owner_device_id,
                        reservation_id,
                        effect_id,
                        respond,
                    } => {
                        let _ = respond.send(store.query_execution_effect(
                            &owner_device_id,
                            &reservation_id,
                            &effect_id,
                        ));
                    }
                    WorkStoreCommand::RegisterObservedExecution { claim, respond } => {
                        let _ = respond.send(store.register_observed_execution(&claim));
                    }
                    WorkStoreCommand::RecordExecutionEvidence { evidence, respond } => {
                        let _ = respond.send(store.record_execution_evidence(&evidence));
                    }
                    WorkStoreCommand::MarkExecutionRunning {
                        claim_id,
                        expected_revision,
                        respond,
                    } => {
                        let _ = respond
                            .send(store.mark_execution_running(&claim_id, expected_revision));
                    }
                    WorkStoreCommand::ReleaseExecution {
                        claim_id,
                        reason,
                        evidence_id,
                        expected_revision,
                        respond,
                    } => {
                        let _ = respond.send(store.release_execution_claim(
                            &claim_id,
                            reason,
                            evidence_id.as_deref(),
                            expected_revision,
                        ));
                    }
                    WorkStoreCommand::ContinueExecution {
                        claim_id,
                        assignment_id,
                        expected_revision,
                        respond,
                    } => {
                        let _ = respond.send(store.continue_execution_claim(
                            &claim_id,
                            &assignment_id,
                            expected_revision,
                        ));
                    }
                    WorkStoreCommand::ReadExecutionClaim { claim_id, respond } => {
                        let _ = respond.send(store.execution_claim(&claim_id));
                    }
                    WorkStoreCommand::HeldExecutionClaims {
                        execution_device_id,
                        respond,
                    } => {
                        let _ = respond.send(store.held_claims(&execution_device_id));
                    }
                    WorkStoreCommand::Dispatch { command, respond } => {
                        let _ = respond.send(store.dispatch(&command));
                    }
                    WorkStoreCommand::ReadReservation {
                        reservation_id,
                        respond,
                    } => {
                        let _ = respond.send(store.execution_reservation(&reservation_id));
                    }
                    WorkStoreCommand::ReadExecutionEffect { effect_id, respond } => {
                        let _ = respond.send(store.execution_effect(&effect_id));
                    }
                    WorkStoreCommand::ListExecutionEffects {
                        work_item_id,
                        respond,
                    } => {
                        let _ = respond.send(store.list_execution_effects(work_item_id.as_deref()));
                    }
                    WorkStoreCommand::ClaimExecutionEffect { effect_id, respond } => {
                        let _ = respond.send(store.claim_execution_effect(&effect_id));
                    }
                    WorkStoreCommand::FinishExecutionEffect {
                        effect_id,
                        expected_attempt,
                        state,
                        respond,
                    } => {
                        let _ = respond.send(store.finish_execution_effect(
                            &effect_id,
                            expected_attempt,
                            state,
                        ));
                    }
                    WorkStoreCommand::SettleAmbiguousExecutionEffect {
                        effect_id,
                        expected_attempt,
                        state,
                        respond,
                    } => {
                        let _ = respond.send(store.settle_ambiguous_execution_effect(
                            &effect_id,
                            expected_attempt,
                            state,
                        ));
                    }
                    WorkStoreCommand::Recover {
                        self_device_id,
                        respond,
                    } => {
                        let _ = respond.send(store.recover(&self_device_id));
                    }
                    WorkStoreCommand::RecoverExecutionOutbox { respond } => {
                        let _ = respond.send(store.recover_execution_outbox());
                    }
                    WorkStoreCommand::CheckExecutionGate {
                        effect_id,
                        checkpoint,
                        facts,
                        respond,
                    } => {
                        let _ = respond
                            .send(store.check_execution_gate(&effect_id, checkpoint, &facts));
                    }
                    WorkStoreCommand::Shutdown => break,
                }
            }
        });
        Ok(Self {
            handle: WorkStoreHandle { tx, database_path },
            join: Some(join),
        })
    }

    pub async fn shutdown(mut self) -> CoordinationResult<()> {
        self.handle.shutdown().await?;
        if let Some(join) = self.join.take() {
            join.await
                .map_err(|_| CoordinationError::CoordinationUnavailable)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::source::tests::command;
    use crate::coordination::source::{DecisionKind, Disposition};
    use tempfile::tempdir;

    fn store() -> (tempfile::TempDir, WorkStore) {
        let directory = tempdir().expect("tempdir");
        let path = directory.path().join("coordination/work.sqlite3");
        let store = WorkStore::open(path).expect("open work store");
        (directory, store)
    }

    fn capability_project(id: &str) -> Project {
        Project {
            project_id: id.into(),
            device_id: "device-a".into(),
            canonical_root: format!("/canonical/{id}"),
            kind: ProjectKind::Directory,
            parent_id: None,
            aliases: vec![id.into()],
            enrollment: ProjectEnrollment::MetadataOnly,
            revision: 1,
        }
    }

    fn access_grant(project_id: &str, agent_id: &str) -> ProjectAccessGrant {
        ProjectAccessGrant {
            project_id: project_id.into(),
            agent_id: agent_id.into(),
            include_user_config: false,
            user_roots: vec![],
            extra_roots: vec![],
            granted_at: Utc::now(),
            revision: 0,
        }
    }

    fn scan_outcome(project_id: &str, agent_id: &str) -> CapabilityScanOutcome {
        let now = Utc::now();
        CapabilityScanOutcome {
            snapshot: CapabilitySnapshot {
                project_id: project_id.into(),
                agent_id: agent_id.into(),
                revision: 0,
                content_hash: "a".repeat(64),
                definitions: vec![],
                declared: Default::default(),
                edges: vec![],
                observed_at: now,
                stale_after: now + chrono::Duration::minutes(15),
                last_attempt_at: now,
                state: CapabilitySnapshotState::Ready,
                diagnostics: vec![],
            },
            discovered_projects: vec![],
            root_kind: None,
        }
    }

    #[test]
    fn consume_commits_trigger_decision_outbox_cursor_and_revision() {
        let (_directory, mut store) = store();
        let receipt = store
            .consume_event(command("message-1", 1))
            .expect("consume");
        assert!(!receipt.duplicate);
        assert_eq!(receipt.work_revision, 1);
        assert_eq!(receipt.trigger.disposition, Disposition::Evaluated);
        assert_eq!(receipt.decision.kind, DecisionKind::Ignore);
        assert_eq!(receipt.effects.len(), 1);
        assert_eq!(receipt.effects[0].state, OutboxState::Pending);
        assert_eq!(receipt.source_cursor.sequence, 1);
        assert_eq!(store.work_revision().expect("revision"), 1);
        assert_eq!(store.read_outbox().expect("outbox"), receipt.effects);
        assert_eq!(
            store.scheduling_authority().expect("authority"),
            SchedulingAuthoritySnapshot::phase1_legacy()
        );
    }

    #[test]
    fn schema_v1_upgrades_and_preserves_observed_project_roots() {
        let directory = tempdir().expect("tempdir");
        let path = directory.path().join("work.sqlite3");
        let project = Project {
            project_id: "prj_test".into(),
            device_id: "device-a".into(),
            canonical_root: "/canonical/project".into(),
            kind: ProjectKind::Directory,
            parent_id: None,
            aliases: vec!["project".into()],
            enrollment: ProjectEnrollment::MetadataOnly,
            revision: 1,
        };
        {
            let mut store = WorkStore::open(&path).expect("open v2");
            store
                .ensure_project(project.clone(), None)
                .expect("insert project");
        }
        {
            let conn = Connection::open(&path).expect("downgrade fixture");
            conn.execute_batch(
                "DROP TABLE IF EXISTS proactivity_policy;
                 DROP TABLE IF EXISTS proactive_rules;
                 DROP TABLE IF EXISTS proactive_observations;
                 DROP TABLE IF EXISTS proactive_acceptances;
                 DROP TABLE IF EXISTS proactive_receipts;
                 DROP TABLE IF EXISTS stall_samples;
                 DROP TABLE IF EXISTS watchdog_receipts;
                 DROP TABLE IF EXISTS external_source_bindings;
                 DROP TABLE IF EXISTS plan_proposal_receipts;
                 DROP TABLE IF EXISTS plan_approval_receipts;
                 DROP TABLE IF EXISTS router_receipts;
                 DROP TABLE IF EXISTS work_targets;
                 DROP TABLE IF EXISTS dependency_bindings;
                 DROP TABLE IF EXISTS dependency_specs;
                 DROP TABLE IF EXISTS coordination_plans;
                 DROP TABLE IF EXISTS migration_records;
                 DROP TABLE IF EXISTS migration_batches;
                 DROP TABLE IF EXISTS scheduler_blocks;
                 DROP TABLE IF EXISTS work_report_receipts;
                 DROP TABLE IF EXISTS work_progress_receipts;
                 DROP TABLE IF EXISTS work_semantic_progress;
                 DROP TABLE IF EXISTS runtime_config_intents;
                 DROP TABLE IF EXISTS execution_outbox_effects;
                 DROP TABLE IF EXISTS execution_effect_receipts;
                 DROP TABLE IF EXISTS execution_requests;
                 DROP TABLE IF EXISTS subscriptions;
                 DROP TABLE IF EXISTS evidence;
                 DROP TABLE IF EXISTS work_artifact_refs;
                 DROP TABLE IF EXISTS artifacts;
                 DROP TABLE IF EXISTS acceptance_records;
                 DROP TABLE IF EXISTS execution_claims;
                 DROP TABLE IF EXISTS execution_reservations;
                 DROP TABLE IF EXISTS assignments;
                 DROP TABLE IF EXISTS work_items;
                 DROP TABLE IF EXISTS mandates;
                 DROP TABLE capability_snapshots;
                 DROP TABLE project_access_grants;
                 DROP TABLE project_observed_roots;
                 PRAGMA user_version = 1;",
            )
            .expect("schema v1 fixture");
        }
        {
            let mut store = WorkStore::open(&path).expect("migrate v1");
            store
                .ensure_project(project, Some("/logical/project".into()))
                .expect("insert observed root");
        }
        let store = WorkStore::open(&path).expect("reopen");
        assert_eq!(
            store.list_project_roots().expect("roots"),
            vec![("/logical/project".into(), "prj_test".into())]
        );
    }

    #[test]
    fn duplicate_returns_original_receipt_without_new_effects_or_cursor_advance() {
        let (_directory, mut store) = store();
        let first = store.consume_event(command("message-1", 1)).expect("first");
        let duplicate = store
            .consume_event(command("message-1", 1))
            .expect("duplicate");
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.trigger.trigger_id, first.trigger.trigger_id);
        assert_eq!(duplicate.decision.decision_id, first.decision.decision_id);
        assert_eq!(duplicate.effects, first.effects);
        assert_eq!(duplicate.work_revision, first.work_revision);
        assert_eq!(store.work_revision().expect("revision"), 1);
        assert_eq!(store.read_outbox().expect("outbox").len(), 1);
    }

    #[test]
    fn duplicate_preflight_is_read_only_and_checks_fingerprint() {
        let (_directory, mut store) = store();
        assert!(store
            .find_duplicate(command("message-1", 1))
            .expect("missing")
            .is_none());
        let first = store.consume_event(command("message-1", 1)).expect("first");
        let duplicate = store
            .find_duplicate(command("message-1", 1))
            .expect("duplicate")
            .expect("receipt");
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.trigger.trigger_id, first.trigger.trigger_id);
        assert_eq!(store.work_revision().expect("revision"), 1);

        let mut conflict = command("message-1", 1);
        conflict.payload_ref = "conversation:conversation-1/changed".into();
        let error = store.find_duplicate(conflict).expect_err("conflict");
        assert_eq!(error.code(), "event_identity_conflict");
        assert_eq!(store.work_revision().expect("revision"), 1);
    }

    #[test]
    fn same_event_id_with_different_fingerprint_is_zero_write_conflict() {
        let (_directory, mut store) = store();
        store.consume_event(command("message-1", 1)).expect("first");
        let mut conflict = command("message-1", 2);
        conflict.payload_ref = "conversation:conversation-1/other-message".into();
        let error = store.consume_event(conflict).expect_err("conflict");
        assert_eq!(error.code(), "event_identity_conflict");
        assert_eq!(store.work_revision().expect("revision"), 1);
        assert_eq!(
            store
                .source_cursor("desktop-chat:conversation-1")
                .expect("cursor")
                .sequence,
            1
        );
        assert_eq!(store.read_outbox().expect("outbox").len(), 1);
    }

    #[test]
    fn stale_new_event_is_rejected_but_cursor_holes_are_allowed() {
        let (_directory, mut store) = store();
        store.consume_event(command("message-2", 2)).expect("first");
        let error = store
            .consume_event(command("message-1", 1))
            .expect_err("stale");
        assert_eq!(error.code(), "stale_source_event");
        let next = store.consume_event(command("message-5", 5)).expect("hole");
        assert_eq!(next.source_cursor.sequence, 5);
        assert_eq!(store.work_revision().expect("revision"), 2);
    }

    #[test]
    fn restart_replays_original_decision_and_preserves_legacy_authority() {
        let directory = tempdir().expect("tempdir");
        let path = directory.path().join("work.sqlite3");
        let first = {
            let mut store = WorkStore::open(&path).expect("open");
            store
                .consume_event(command("message-1", 1))
                .expect("consume")
        };
        let mut reopened = WorkStore::open(&path).expect("reopen");
        let replayed = reopened
            .consume_event(command("message-1", 1))
            .expect("replay");
        assert!(replayed.duplicate);
        assert_eq!(replayed.trigger.trigger_id, first.trigger.trigger_id);
        assert_eq!(replayed.decision.decision_id, first.decision.decision_id);
        assert_eq!(
            reopened.scheduling_authority().expect("authority"),
            SchedulingAuthoritySnapshot::phase1_legacy()
        );
    }

    #[test]
    fn engine_assigned_sequence_survives_restart_and_duplicate_replay() {
        let directory = tempdir().expect("tempdir");
        let path = directory.path().join("work.sqlite3");
        {
            let mut store = WorkStore::open(&path).expect("open");
            for (event_id, expected) in [("message-1", 1), ("message-2", 2)] {
                let mut event = command(event_id, 99);
                event.cursor_sequence = None;
                let receipt = store.consume_event(event).expect("consume");
                assert_eq!(receipt.source_cursor.sequence, expected);
            }
        }
        let mut reopened = WorkStore::open(&path).expect("reopen");
        let mut duplicate = command("message-2", 1);
        duplicate.cursor_sequence = None;
        let duplicate = reopened.consume_event(duplicate).expect("duplicate");
        assert!(duplicate.duplicate);
        assert_eq!(duplicate.source_cursor.sequence, 2);

        let mut next = command("message-3", 1);
        next.cursor_sequence = None;
        let next = reopened.consume_event(next).expect("next");
        assert_eq!(next.source_cursor.sequence, 3);
        assert_eq!(reopened.work_revision().expect("revision"), 3);
    }

    #[test]
    fn outbox_insert_failure_rolls_back_whole_event() {
        let (_directory, mut store) = store();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_outbox BEFORE INSERT ON outbox_effects
                 BEGIN SELECT RAISE(ABORT, 'injected_outbox_failure'); END;",
            )
            .expect("install failure");
        let error = store
            .consume_event(command("message-1", 1))
            .expect_err("rollback");
        assert_eq!(error.code(), "storage_failure");
        assert_eq!(store.work_revision().expect("revision"), 0);
        assert_eq!(
            store
                .source_cursor("desktop-chat:conversation-1")
                .expect("cursor")
                .sequence,
            0
        );
        assert_eq!(
            store
                .read_inbox("desktop-chat:conversation-1", "message-1")
                .expect("inbox"),
            None
        );
    }

    #[test]
    fn invalid_inline_payload_is_rejected_before_storage() {
        let (_directory, mut store) = store();
        let mut invalid = command("message-1", 1);
        invalid.payload_ref = "conversation:raw user text".into();
        let error = store.consume_event(invalid).expect_err("invalid");
        assert_eq!(error.code(), "invalid_source_event");
        assert_eq!(store.work_revision().expect("revision"), 0);
    }

    #[cfg(unix)]
    #[test]
    fn database_and_wal_files_have_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempdir().expect("tempdir");
        let path = directory.path().join("coordination/work.sqlite3");
        let mut store = WorkStore::open(&path).expect("open");
        store
            .consume_event(command("message-1", 1))
            .expect("consume");
        for (path, expected) in [
            (directory.path().join("coordination"), 0o700),
            (path.clone(), 0o600),
            (path.with_extension("sqlite3-wal"), 0o600),
            (path.with_extension("sqlite3-shm"), 0o600),
        ] {
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, expected, "path: {path:?}");
        }
    }

    #[test]
    fn access_revisions_snapshots_and_pair_revoke_are_transactional() {
        let (_directory, mut store) = store();
        let project = capability_project("prj_access");
        store.ensure_project(project, None).expect("project");
        let (project, grant) = store
            .set_project_access(1, None, access_grant("prj_access", "claude-code"))
            .expect("enroll");
        assert_eq!(project.revision, 2);
        assert_eq!(project.enrollment, ProjectEnrollment::Enrolled);
        assert_eq!(grant.revision, 1);
        let stale = store.set_project_access(2, None, access_grant("prj_access", "claude-code"));
        assert!(matches!(
            stale,
            Err(CoordinationError::GrantRevisionConflict)
        ));
        store
            .set_project_access(2, None, access_grant("prj_access", "kimi-code"))
            .expect("second agent");
        let (snapshot, _, _) = store
            .replace_capability_snapshot(2, 1, scan_outcome("prj_access", "claude-code"))
            .expect("snapshot");
        assert_eq!(snapshot.revision, 1);
        assert_eq!(store.work_revision().expect("work revision"), 0);

        let project = store
            .revoke_project_access("prj_access", "claude-code", 2, 1)
            .expect("revoke one");
        assert_eq!(project.enrollment, ProjectEnrollment::Enrolled);
        assert!(store
            .capability_snapshot("prj_access", "claude-code")
            .expect("snapshot query")
            .is_none());
        assert!(store
            .project_access_grant("prj_access", "kimi-code")
            .expect("grant query")
            .is_some());
        let project = store
            .revoke_project_access("prj_access", "kimi-code", 2, 1)
            .expect("revoke last");
        assert_eq!(project.enrollment, ProjectEnrollment::MetadataOnly);
        assert_eq!(project.revision, 3);
        assert_eq!(
            store.scheduling_authority().expect("authority"),
            SchedulingAuthoritySnapshot::phase1_legacy()
        );
    }

    #[test]
    fn failed_refresh_preserves_but_degrades_snapshot_across_restart() {
        let directory = tempdir().expect("tempdir");
        let path = directory.path().join("work.sqlite3");
        {
            let mut store = WorkStore::open(&path).expect("open");
            store
                .ensure_project(capability_project("prj_degraded"), None)
                .expect("project");
            store
                .set_project_access(1, None, access_grant("prj_degraded", "codex"))
                .expect("grant");
            store
                .replace_capability_snapshot(2, 1, scan_outcome("prj_degraded", "codex"))
                .expect("ready snapshot");
            let degraded = store
                .record_capability_scan_failure(
                    "prj_degraded",
                    "codex",
                    2,
                    1,
                    vec![ScanDiagnostic {
                        code: "scan_failed".into(),
                        source: None,
                    }],
                )
                .expect("degraded");
            assert_eq!(degraded.revision, 2);
            assert_eq!(degraded.state, CapabilitySnapshotState::Degraded);
        }
        let store = WorkStore::open(&path).expect("reopen");
        let recovered = store
            .capability_snapshot("prj_degraded", "codex")
            .expect("query")
            .expect("snapshot");
        assert_eq!(recovered.state, CapabilitySnapshotState::Degraded);
        assert_eq!(recovered.revision, 2);
        assert!(!recovered.is_current(Utc::now()));
    }

    #[test]
    fn workspace_discovery_preserves_existing_child_enrollment_and_revision() {
        let (_directory, mut store) = store();
        store
            .ensure_project(capability_project("prj_parent"), None)
            .expect("parent");
        store
            .set_project_access(1, None, access_grant("prj_parent", "opencode"))
            .expect("parent grant");
        let child = capability_project("prj_child");
        store.ensure_project(child.clone(), None).expect("child");
        store
            .set_project_access(1, None, access_grant("prj_child", "codex"))
            .expect("child grant");
        let before = store.project("prj_child").expect("query").expect("child");
        assert_eq!(before.enrollment, ProjectEnrollment::Enrolled);
        assert_eq!(before.revision, 2);

        let mut outcome = scan_outcome("prj_parent", "opencode");
        let mut discovered_child = child;
        discovered_child.kind = ProjectKind::Package;
        discovered_child.parent_id = Some("prj_parent".into());
        outcome
            .discovered_projects
            .push(crate::coordination::capabilities::DiscoveredProject {
                project: discovered_child,
                observed_root: "/logical/child".into(),
            });
        let (_, _, children) = store
            .replace_capability_snapshot(2, 1, outcome)
            .expect("snapshot");
        assert_eq!(children, vec![before.clone()]);
        let after = store.project("prj_child").expect("query").expect("child");
        assert_eq!(after, before);
    }

    #[test]
    fn scan_commit_fails_closed_after_revoke_or_grant_change() {
        let (_directory, mut store) = store();
        store
            .ensure_project(capability_project("prj_race"), None)
            .expect("project");
        store
            .set_project_access(1, None, access_grant("prj_race", "claude-code"))
            .expect("grant");
        let mut changed = access_grant("prj_race", "claude-code");
        changed.include_user_config = true;
        store
            .set_project_access(2, Some(1), changed)
            .expect("grant update");
        let stale =
            store.replace_capability_snapshot(2, 1, scan_outcome("prj_race", "claude-code"));
        assert!(matches!(
            stale,
            Err(CoordinationError::GrantRevisionConflict)
        ));
        assert!(store
            .capability_snapshot("prj_race", "claude-code")
            .expect("query")
            .is_none());
        store
            .revoke_project_access("prj_race", "claude-code", 2, 2)
            .expect("revoke");
        let after_revoke =
            store.replace_capability_snapshot(3, 2, scan_outcome("prj_race", "claude-code"));
        assert!(matches!(
            after_revoke,
            Err(CoordinationError::ProjectNotEnrolled)
        ));
        assert!(store
            .capability_snapshot("prj_race", "claude-code")
            .expect("query")
            .is_none());
        assert_eq!(store.work_revision().expect("work revision"), 0);
    }

    #[test]
    fn schema_v2_upgrades_to_capability_schema_without_work_revision() {
        let directory = tempdir().expect("tempdir");
        let path = directory.path().join("work.sqlite3");
        {
            let mut store = WorkStore::open(&path).expect("open");
            store
                .ensure_project(capability_project("prj_v2"), None)
                .expect("project");
        }
        {
            let conn = Connection::open(&path).expect("downgrade fixture");
            conn.execute_batch(
                "DROP TABLE IF EXISTS proactivity_policy;
                 DROP TABLE IF EXISTS proactive_rules;
                 DROP TABLE IF EXISTS proactive_observations;
                 DROP TABLE IF EXISTS proactive_acceptances;
                 DROP TABLE IF EXISTS proactive_receipts;
                 DROP TABLE IF EXISTS stall_samples;
                 DROP TABLE IF EXISTS watchdog_receipts;
                 DROP TABLE IF EXISTS external_source_bindings;
                 DROP TABLE IF EXISTS plan_proposal_receipts;
                 DROP TABLE IF EXISTS plan_approval_receipts;
                 DROP TABLE IF EXISTS router_receipts;
                 DROP TABLE IF EXISTS work_targets;
                 DROP TABLE IF EXISTS dependency_bindings;
                 DROP TABLE IF EXISTS dependency_specs;
                 DROP TABLE IF EXISTS coordination_plans;
                 DROP TABLE IF EXISTS migration_records;
                 DROP TABLE IF EXISTS migration_batches;
                 DROP TABLE IF EXISTS scheduler_blocks;
                 DROP TABLE IF EXISTS work_report_receipts;
                 DROP TABLE IF EXISTS work_progress_receipts;
                 DROP TABLE IF EXISTS work_semantic_progress;
                 DROP TABLE IF EXISTS runtime_config_intents;
                 DROP TABLE IF EXISTS execution_outbox_effects;
                 DROP TABLE IF EXISTS execution_effect_receipts;
                 DROP TABLE IF EXISTS execution_requests;
                 DROP TABLE IF EXISTS subscriptions;
                 DROP TABLE IF EXISTS evidence;
                 DROP TABLE IF EXISTS work_artifact_refs;
                 DROP TABLE IF EXISTS artifacts;
                 DROP TABLE IF EXISTS acceptance_records;
                 DROP TABLE IF EXISTS execution_claims;
                 DROP TABLE IF EXISTS execution_reservations;
                 DROP TABLE IF EXISTS assignments;
                 DROP TABLE IF EXISTS work_items;
                 DROP TABLE IF EXISTS mandates;
                 DROP TABLE capability_snapshots;
                 DROP TABLE project_access_grants;
                 PRAGMA user_version = 2;",
            )
            .expect("schema v2");
        }
        let store = WorkStore::open(&path).expect("migrate");
        assert!(store
            .list_project_access_grants()
            .expect("grants")
            .is_empty());
        assert!(store
            .list_capability_snapshots()
            .expect("snapshots")
            .is_empty());
        assert_eq!(store.work_revision().expect("revision"), 0);
    }

    #[tokio::test]
    async fn actor_serializes_writes_and_supports_recovery_reads() {
        let directory = tempdir().expect("tempdir");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let first = actor
            .handle
            .consume_event(command("message-1", 1))
            .await
            .expect("consume");
        let duplicate = actor
            .handle
            .consume_event(command("message-1", 1))
            .await
            .expect("duplicate");
        assert!(duplicate.duplicate);
        assert_eq!(first.trigger.trigger_id, duplicate.trigger.trigger_id);
        assert_eq!(actor.handle.work_revision().await.expect("revision"), 1);
        assert_eq!(
            actor
                .handle
                .source_cursor("desktop-chat:conversation-1".into())
                .await
                .expect("cursor")
                .sequence,
            1
        );
        actor.shutdown().await.expect("shutdown");
    }

    fn seed_legacy_cross_device_rows(conn: &Connection, timestamp: &str) {
        let remote_instance = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-remote".into(),
            agent_id: "claude-code".into(),
            generation: "99:100".into(),
            native_session_id: None,
        };
        let remote_instance_json =
            serde_json::to_string(&remote_instance).expect("serialize remote instance");
        let local_instance = crate::coordination::model::AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-foreign-coord".into(),
            agent_id: "claude-code".into(),
            generation: "88:100".into(),
            native_session_id: None,
        };
        let local_instance_json =
            serde_json::to_string(&local_instance).expect("serialize local instance");
        let scope_json = serde_json::to_string(
            &crate::coordination::execution::ResourceScope::new(vec!["/remote/repo".into()])
                .expect("scope"),
        )
        .expect("serialize scope");
        let fingerprint = "a".repeat(64);
        let criteria_json =
            serde_json::to_string(&vec![crate::coordination::work::AcceptanceCriterion::new(
                "manual",
                "历史跨机验证",
            )
            .expect("criterion")])
            .expect("criteria");

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS peer_project_catalogs (
                device_id TEXT PRIMARY KEY,
                process_epoch TEXT NOT NULL,
                catalog_revision TEXT NOT NULL,
                catalog_json TEXT NOT NULL,
                expires_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS peer_catalog_requests (
                device_id TEXT NOT NULL,
                sequence INTEGER NOT NULL,
                settled INTEGER NOT NULL,
                PRIMARY KEY(device_id, sequence)
            );
            CREATE TABLE IF NOT EXISTS peer_project_access (
                device_id TEXT NOT NULL,
                project_id TEXT NOT NULL,
                agent_id TEXT NOT NULL,
                revision INTEGER NOT NULL,
                enabled INTEGER NOT NULL,
                PRIMARY KEY(device_id, project_id, agent_id)
            );
            ALTER TABLE execution_reservations ADD COLUMN foreign_scope_json TEXT;
            ALTER TABLE execution_requests ADD COLUMN foreign_scope_json TEXT;",
        )
        .expect("legacy peer schema");

        conn.execute(
            "INSERT INTO peer_project_catalogs VALUES ('device-b', 'ep-1', 'rev-1', '{}', ?1)",
            params![timestamp],
        )
        .expect("legacy catalog");
        conn.execute(
            "INSERT INTO peer_project_access VALUES ('device-b', 'prj_remote', 'claude-code', 1, 1)",
            [],
        )
        .expect("legacy access");

        conn.execute(
            "INSERT INTO mandates(
                mandate_id, source_trigger_id, plan_id, plan_revision, approved_plan_hash,
                strength, project_scope_json, action_scope_json, resource_scope_json,
                policy_version, matched_rules_json, status, revision, created_at
            ) VALUES (
                'mnd_remote', NULL, NULL, NULL, NULL,
                'explicit', '[\"prj_remote\"]', '[\"dispatch\"]', '[]',
                'policy-v1', '[]', 'active', 1, ?1
            )",
            params![timestamp],
        )
        .expect("mandate");

        conn.execute(
            "INSERT INTO work_items(
                work_item_id, owner_device_id, coordinator_epoch, plan_id, plan_revision,
                mode, project_id, parent_id, goal_summary, goal_hash, acceptance_criteria_json,
                current_acceptance_id, mandate_id, inputs_json, declared_write_scope_json,
                required_resources_json, legacy_evidence_json, lifecycle, outcome, waiting_on,
                attention, revision, created_at, updated_at
            ) VALUES (
                'wi_remote', 'device-a', 1, NULL, NULL,
                'managed', 'prj_remote', NULL, '历史远端任务', ?1, ?2,
                NULL, 'mnd_remote', '[]', '[]',
                '[]', NULL, 'open', NULL, 'delivery',
                NULL, 1, ?3, ?3
            )",
            params!["b".repeat(64), criteria_json, timestamp],
        )
        .expect("work item");

        conn.execute(
            "INSERT INTO assignments(
                assignment_id, work_item_id, agent_instance_json, mode, attempt, state,
                recovery_of, claim_id, active_children, latest_report_json, started_at,
                ended_at, end_reason, revision
            ) VALUES (
                'as_remote', 'wi_remote', ?1, 'dispatched', 1, 'running',
                NULL, 'clm_remote_exec', 1, NULL, ?2,
                NULL, NULL, 1
            )",
            params![remote_instance_json, timestamp],
        )
        .expect("remote assignment");

        conn.execute(
            "INSERT INTO execution_reservations(
                reservation_id, assignment_id, owner_device_id, coordinator_epoch,
                execution_device_id, agent_instance_json, resource_scope_json,
                request_fingerprint, state, claim_id, execution_epoch, claim_revision,
                denial_code, revision, created_at, foreign_scope_json
            ) VALUES (
                'rsv_remote', 'as_remote', 'device-a', 1,
                'device-b', ?1, ?2,
                ?3, 'release_requested', 'clm_remote_exec', 1, 1,
                NULL, 1, ?4, '{\"legacy\":true}'
            )",
            params![remote_instance_json, scope_json, fingerprint, timestamp],
        )
        .expect("remote reservation");

        conn.execute(
            "INSERT INTO execution_claims(
                claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                created_at, released_at, revision
            ) VALUES (
                'clm_remote_exec', 'rsv_remote', 'as_remote', 'device-a',
                1, 'device-b', 1, ?1,
                'device-b', 'pane-remote', 'claude-code', '99:100', ?2,
                'running', 'held', 1, NULL, NULL,
                ?3, NULL, 1
            )",
            params![remote_instance_json, scope_json, timestamp],
        )
        .expect("remote held claim");

        conn.execute(
            "INSERT INTO execution_claims(
                claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                created_at, released_at, revision
            ) VALUES (
                'clm_foreign_coord', 'rsv_foreign', 'as_foreign', 'device-b',
                1, 'device-a', 1, ?1,
                'device-a', 'pane-foreign-coord', 'claude-code', '88:100', ?2,
                'reserved', 'held', 1, NULL, NULL,
                ?3, NULL, 1
            )",
            params![local_instance_json, scope_json, timestamp],
        )
        .expect("foreign coordinator held claim");

        conn.execute(
            "INSERT INTO execution_requests(
                owner_device_id, reservation_id, coordinator_epoch, assignment_id,
                agent_instance_json, resource_scope_json, request_fingerprint, state,
                claim_id, execution_epoch, claim_revision, denial_code, received_at,
                revision, foreign_scope_json
            ) VALUES (
                'device-b', 'rsv_foreign', 1, 'as_foreign',
                ?1, ?2, ?3, 'accepted',
                'clm_foreign_coord', 1, 1, NULL, ?4,
                1, '{\"legacy\":true}'
            )",
            params![local_instance_json, scope_json, fingerprint, timestamp],
        )
        .expect("foreign execution request");

        conn.execute(
            "INSERT INTO execution_outbox_effects(
                effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                attempt, not_before, created_at
            ) VALUES (
                'eff_peer_pending', 'peer_send', 'wi_remote', 'as_remote', 'rsv_remote', 'device-a',
                1, 'device-b', 1, 'clm_remote_exec', 1,
                1, 1, 'work_item:wi_remote/goal_summary', NULL, 'pending',
                0, NULL, ?1
            )",
            params![timestamp],
        )
        .expect("peer_send pending effect");

        conn.execute(
            "INSERT INTO execution_outbox_effects(
                effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                attempt, not_before, created_at
            ) VALUES (
                'eff_peer_ambiguous', 'peer_send', 'wi_remote', 'as_remote', 'rsv_remote', 'device-a',
                1, 'device-b', 1, 'clm_remote_exec', 1,
                1, 1, 'work_item:wi_remote/goal_summary', NULL, 'ambiguous',
                1, NULL, ?1
            )",
            params![timestamp],
        )
        .expect("peer_send ambiguous effect");

        conn.execute(
            "INSERT INTO execution_outbox_effects(
                effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                attempt, not_before, created_at
            ) VALUES (
                'eff_remote_reserve', 'execution_reserve', 'wi_remote', 'as_remote', 'rsv_remote', 'device-a',
                1, 'device-b', NULL, NULL, NULL,
                1, 1, 'execution_reservation:rsv_remote', NULL, 'executing',
                1, NULL, ?1
            )",
            params![timestamp],
        )
        .expect("remote reserve effect");

        conn.execute(
            "INSERT INTO execution_effect_receipts(
                effect_id, owner_device_id, assignment_id, reservation_id, coordinator_epoch,
                execution_device_id, execution_epoch, claim_id, claim_revision,
                agent_instance_json, request_fingerprint, state, result_code, receipt_json,
                received_at
            ) VALUES (
                'eff_peer_rcpt', 'device-b', 'as_foreign', 'rsv_foreign', 1,
                'device-a', 1, 'clm_foreign_coord', 1,
                ?1, ?2, 'unknown', 'unknown', '{\"result_code\":\"unknown\",\"durable\":true}',
                ?3
            )",
            params![local_instance_json, fingerprint, timestamp],
        )
        .expect("foreign unknown receipt");
    }

    #[test]
    fn recover_preserves_unknown_cross_device_claims_receipts_and_children_idempotently() {
        let directory = tempdir().expect("tempdir");
        let path = directory.path().join("work.sqlite3");
        let timestamp = format_timestamp(Utc::now());
        {
            let mut store = WorkStore::open(&path).expect("open");
            store
                .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
                .expect("cutover begin");
            store.cutover_complete(1).expect("cutover complete");
            seed_legacy_cross_device_rows(&store.conn, &timestamp);
            assert!(
                !store.cutover_status().expect("status before recover").reverse_ready,
                "unsettled legacy remote claim/reservation/outbox must block reverse_cutover before recover"
            );
            assert!(store.cutover_reverse_begin(1, "stale-checkpoint").is_err());
        }

        // 升级后重新打开老库：不能 DROP 既有跨机表，且必须可无缝打开并列出过滤后的 effect。
        let mut store = WorkStore::open(&path).expect("reopen upgraded legacy db");
        let legacy_tables: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN ('peer_project_catalogs', 'peer_project_access')",
                [],
                |row| row.get(0),
            )
            .expect("legacy table check");
        assert_eq!(
            legacy_tables, 2,
            "legacy tables must be preserved without DROP TABLE"
        );

        let rev_before = store.work_revision().expect("revision before");
        let first_converged = store.recover("device-a").expect("first recover");
        assert!(
            first_converged >= 7,
            "expected >= 7 converged rows, got {first_converged}"
        );
        let rev_after = store.work_revision().expect("revision after");
        assert_eq!(rev_after, rev_before + 1);

        // 未知远端执行的 held Claim 绝不伪造释放，必须保持 held 且 execution_state 收口为 unknown。
        for claim_id in ["clm_remote_exec", "clm_foreign_coord"] {
            let claim = store
                .execution_claim(claim_id)
                .expect("read claim")
                .expect("claim exists");
            assert_eq!(crate::coordination::execution::validate_claim(&claim), None);
            assert_eq!(claim.occupancy, ClaimOccupancy::Held);
            assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
            assert_eq!(claim.release_reason, None);
            assert_eq!(claim.release_evidence_id, None);
            assert_eq!(claim.released_at, None);
        }

        let reservation = store
            .execution_reservation("rsv_remote")
            .expect("read reservation")
            .expect("reservation exists");
        assert_eq!(reservation.state, ReservationState::Unknown);

        // 无终止证明时不许清零 active_children 或伪造结束 assignment。
        let assignment = store
            .assignment("as_remote")
            .expect("read assignment")
            .expect("assignment exists");
        assert_eq!(assignment.state, AssignmentState::Running);
        assert_eq!(assignment.end_reason, None);
        assert_eq!(assignment.active_children, 1);

        // 受影响且无可信远端进展的本机 WorkItem 必须脱离 delivery/worker 等待态。
        let item = store.work_item("wi_remote").expect("item").expect("exists");
        assert_eq!(item.waiting_on, WaitingOn::Person);
        assert_eq!(item.attention, Some(Attention::Blocked));

        let req_state: String = store
            .conn
            .query_row(
                "SELECT state FROM execution_requests WHERE owner_device_id='device-b' AND reservation_id='rsv_foreign'",
                [],
                |row| row.get(0),
            )
            .expect("foreign request state");
        assert_eq!(req_state, "unknown");

        // unknown 回执必须完整保留原状态、result_code 与原始 receipt_json。
        let receipt_row: (String, String, String) = store
            .conn
            .query_row(
                "SELECT state, result_code, receipt_json FROM execution_effect_receipts WHERE owner_device_id='device-b' AND effect_id='eff_peer_rcpt'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("receipt state");
        assert_eq!(
            receipt_row,
            (
                "unknown".to_string(),
                "unknown".to_string(),
                "{\"result_code\":\"unknown\",\"durable\":true}".to_string(),
            )
        );

        // 仅 pending 跨机 outbox 丢弃；executing 转为 ambiguous；原 ambiguous 保持 ambiguous。
        let pending_state: String = store
            .conn
            .query_row(
                "SELECT state FROM execution_outbox_effects WHERE effect_id='eff_peer_pending'",
                [],
                |row| row.get(0),
            )
            .expect("pending outbox");
        assert_eq!(pending_state, "dropped");
        let executing_state: String = store
            .conn
            .query_row(
                "SELECT state FROM execution_outbox_effects WHERE effect_id='eff_remote_reserve'",
                [],
                |row| row.get(0),
            )
            .expect("executing reserve outbox");
        assert_eq!(executing_state, "ambiguous");
        let ambiguous_state: String = store
            .conn
            .query_row(
                "SELECT state FROM execution_outbox_effects WHERE effect_id='eff_peer_ambiguous'",
                [],
                |row| row.get(0),
            )
            .expect("ambiguous outbox");
        assert_eq!(ambiguous_state, "ambiguous");

        // 既有 peer_send 历史行仍留在表中且不触发反序列化报错。
        let effects = store
            .list_execution_effects(Some("wi_remote"))
            .expect("list effects skips legacy peer_send");
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].state, OutboxState::Ambiguous);

        // 存在未知执行与 held Claim 时，reverse_cutover 必须继续保持阻塞。
        let status = store
            .cutover_status()
            .expect("cutover status after recover");
        assert!(
            !status.reverse_ready,
            "reverse_cutover must remain blocked while unknown remote execution holds claims"
        );
        assert!(store.cutover_reverse_begin(1, "stale-checkpoint").is_err());

        // 重复执行 recover 必须严格幂等（0 条更新、work_revision 不再推进）。
        assert_eq!(store.recover("device-a").expect("second recover"), 0);
        assert_eq!(
            store.work_revision().expect("revision unchanged"),
            rev_after
        );
    }

    #[test]
    fn recover_transitions_worker_waiting_unknown_remote_work_to_person() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let timestamp = format_timestamp(Utc::now());
        seed_legacy_cross_device_rows(&store.conn, &timestamp);
        store
            .conn
            .execute(
                "UPDATE work_items SET waiting_on = 'worker' WHERE work_item_id = 'wi_remote'",
                [],
            )
            .unwrap();

        let converged = store.recover("device-a").expect("recover worker wait");
        assert!(converged >= 7);

        let item = store.work_item("wi_remote").unwrap().unwrap();
        assert_eq!(item.waiting_on, WaitingOn::Person);
        assert_eq!(item.attention, Some(Attention::Blocked));
        assert!(store
            .execution_claim("clm_remote_exec")
            .unwrap()
            .unwrap()
            .is_held());
        assert_eq!(store.recover("device-a").expect("idempotent"), 0);
    }

    #[test]
    fn recover_closes_only_authoritative_zero_delivery_executions() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let created_at = Utc::now();
        let timestamp = format_timestamp(created_at);
        let remote_instance = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-remote".into(),
            agent_id: "claude-code".into(),
            generation: "99:100".into(),
            native_session_id: None,
        };
        let blocked_instance = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-blocked-cancel".into(),
            agent_id: "claude-code".into(),
            generation: "99:101".into(),
            native_session_id: None,
        };
        let remote_instance_json = to_json(&remote_instance).unwrap();
        let blocked_instance_json = to_json(&blocked_instance).unwrap();
        let scope =
            crate::coordination::execution::ResourceScope::new(["/work/repo".to_string()]).unwrap();
        let scope_json = to_json(&scope).unwrap();
        let criteria_json =
            to_json(&Vec::<crate::coordination::work::AcceptanceCriterion>::new()).unwrap();

        store
            .conn
            .execute(
                "INSERT INTO mandates(
                    mandate_id, source_trigger_id, plan_id, plan_revision, approved_plan_hash,
                    strength, project_scope_json, action_scope_json, resource_scope_json,
                    policy_version, matched_rules_json, status, revision, created_at
                ) VALUES (
                    'mnd_zero', NULL, NULL, NULL, NULL,
                    'explicit', '[\"prj_zero\"]', '[\"dispatch\"]', '[]',
                    'policy-v1', '[]', 'active', 1, ?1
                )",
                params![timestamp],
            )
            .unwrap();

        // 用例 A：未曾发送出本机的 prepared 预留 + pending execution_reserve。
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
                    'wi_unsent', 'device-a', 1, NULL, NULL,
                    'managed', 'prj_zero', NULL, '未发出预留', ?1, ?2,
                    NULL, 'mnd_zero', '[]', '[]',
                    '[]', NULL, 'open', NULL, 'delivery',
                    NULL, 1, ?3, ?3
                )",
                params!["c".repeat(64), criteria_json, timestamp],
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
                    'as_unsent', 'wi_unsent', ?1, 'dispatched', 1, 'pending',
                    NULL, NULL, 0, NULL, ?2,
                    NULL, NULL, 1
                )",
                params![remote_instance_json, timestamp],
            )
            .unwrap();
        let fp_unsent = crate::coordination::execution::request_fingerprint(
            "as_unsent",
            "device-a",
            1,
            "device-b",
            &remote_instance,
            &scope,
        );
        store
            .conn
            .execute(
                "INSERT INTO execution_reservations(
                    reservation_id, assignment_id, owner_device_id, coordinator_epoch,
                    execution_device_id, agent_instance_json, resource_scope_json,
                    request_fingerprint, state, claim_id, execution_epoch, claim_revision,
                    denial_code, revision, created_at
                ) VALUES (
                    'rsv_unsent', 'as_unsent', 'device-a', 1,
                    'device-b', ?1, ?2,
                    ?3, 'prepared', NULL, NULL, NULL,
                    NULL, 1, ?4
                )",
                params![remote_instance_json, scope_json, fp_unsent, timestamp],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO execution_outbox_effects(
                    effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                    coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                    mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                    attempt, not_before, created_at
                ) VALUES (
                    'eff_unsent_res', 'execution_reserve', 'wi_unsent', 'as_unsent', 'rsv_unsent', 'device-a',
                    1, 'device-b', NULL, NULL, NULL,
                    1, 1, 'execution_reservation:rsv_unsent', NULL, 'pending',
                    0, NULL, ?1
                )",
                params![timestamp],
            )
            .unwrap();

        // 用例 B：已创建 Reserved held Claim，带合法 DeliveryCancellation（ev_cancel_v2_ 精确哈希）与纯预留回执。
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
                    'wi_cancel', 'device-a', 1, NULL, NULL,
                    'managed', 'prj_zero', NULL, '零投递取消', ?1, ?2,
                    NULL, 'mnd_zero', '[]', '[]',
                    '[]', NULL, 'open', NULL, 'delivery',
                    NULL, 1, ?3, ?3
                )",
                params!["d".repeat(64), criteria_json, timestamp],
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
                    'as_cancel', 'wi_cancel', ?1, 'dispatched', 1, 'pending',
                    NULL, 'clm_cancel', 0, NULL, ?2,
                    NULL, NULL, 1
                )",
                params![remote_instance_json, timestamp],
            )
            .unwrap();
        let fp_cancel = crate::coordination::execution::request_fingerprint(
            "as_cancel",
            "device-a",
            1,
            "device-b",
            &remote_instance,
            &scope,
        );
        store
            .conn
            .execute(
                "INSERT INTO execution_reservations(
                    reservation_id, assignment_id, owner_device_id, coordinator_epoch,
                    execution_device_id, agent_instance_json, resource_scope_json,
                    request_fingerprint, state, claim_id, execution_epoch, claim_revision,
                    denial_code, revision, created_at
                ) VALUES (
                    'rsv_cancel', 'as_cancel', 'device-a', 1,
                    'device-b', ?1, ?2,
                    ?3, 'release_requested', 'clm_cancel', 1, 1,
                    NULL, 1, ?4
                )",
                params![remote_instance_json, scope_json, fp_cancel, timestamp],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO execution_claims(
                    claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                    coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                    agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                    execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                    created_at, released_at, revision
                ) VALUES (
                    'clm_cancel', 'rsv_cancel', 'as_cancel', 'device-a',
                    1, 'device-b', 1, ?1,
                    'device-b', 'pane-remote', 'claude-code', '99:100', ?2,
                    'reserved', 'held', 1, NULL, NULL,
                    ?3, NULL, 1
                )",
                params![remote_instance_json, scope_json, timestamp],
            )
            .unwrap();
        let cancel_claim = store.execution_claim("clm_cancel").unwrap().unwrap();
        let cancel_res = store.execution_reservation("rsv_cancel").unwrap().unwrap();
        let cancel_req = super::store_release::reservation_request(&cancel_res);
        let mut accepted_req = cancel_req.clone();
        accepted_req.state = ReservationState::Accepted;
        accepted_req.claim_id = Some(cancel_claim.claim_id.clone());
        accepted_req.execution_epoch = Some(cancel_claim.execution_epoch);
        accepted_req.claim_revision = Some(cancel_claim.revision);
        let cancel_reserve_resp = to_json(&ExecutionResponse {
            result_code: "accepted".into(),
            request: Some(accepted_req),
            claim: Some(cancel_claim.clone()),
            payload_hash: None,
            durable: true,
        })
        .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO execution_effect_receipts(
                    effect_id, owner_device_id, assignment_id, reservation_id, coordinator_epoch,
                    execution_device_id, execution_epoch, claim_id, claim_revision,
                    agent_instance_json, request_fingerprint, state, result_code, receipt_json,
                    received_at
                ) VALUES (
                    'eff_cancel_reserve', 'device-a', 'as_cancel', 'rsv_cancel', 1,
                    'device-b', 1, 'clm_cancel', 1,
                    ?1, ?2, 'accepted', 'accepted', ?3,
                    ?4
                )",
                params![
                    remote_instance_json,
                    fp_cancel,
                    cancel_reserve_resp,
                    timestamp
                ],
            )
            .unwrap();
        let cancel_ev_id = super::store_release::cancellation_proof_id(
            &cancel_req,
            &cancel_claim,
            cancel_claim.revision + 1,
        );
        store
            .record_execution_evidence(&Evidence {
                evidence_id: cancel_ev_id.clone(),
                kind: EvidenceKind::DeliveryCancellation,
                source: "remote_cancel".into(),
                agent_instance: Some(remote_instance),
                observed_at: created_at + chrono::Duration::seconds(1),
                acceptance_id: None,
                summary: "confirmed zero delivery".into(),
                content_hash: None,
                valid: true,
            })
            .unwrap();

        // 用例 C：虽有 DeliveryCancellation 证据但已存在非丢弃实际写 outbox，不得按零投递释放。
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
                    'wi_cancel_blocked', 'device-a', 1, NULL, NULL,
                    'managed', 'prj_zero', NULL, '已发送禁止取消', ?1, ?2,
                    NULL, 'mnd_zero', '[]', '[]',
                    '[]', NULL, 'open', NULL, 'delivery',
                    NULL, 1, ?3, ?3
                )",
                params!["f".repeat(64), criteria_json, timestamp],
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
                    'as_cancel_blocked', 'wi_cancel_blocked', ?1, 'dispatched', 1, 'pending',
                    NULL, 'clm_cancel_blocked', 0, NULL, ?2,
                    NULL, NULL, 1
                )",
                params![blocked_instance_json, timestamp],
            )
            .unwrap();
        let fp_blocked = crate::coordination::execution::request_fingerprint(
            "as_cancel_blocked",
            "device-a",
            1,
            "device-b",
            &blocked_instance,
            &scope,
        );
        store
            .conn
            .execute(
                "INSERT INTO execution_reservations(
                    reservation_id, assignment_id, owner_device_id, coordinator_epoch,
                    execution_device_id, agent_instance_json, resource_scope_json,
                    request_fingerprint, state, claim_id, execution_epoch, claim_revision,
                    denial_code, revision, created_at
                ) VALUES (
                    'rsv_cancel_blocked', 'as_cancel_blocked', 'device-a', 1,
                    'device-b', ?1, ?2,
                    ?3, 'release_requested', 'clm_cancel_blocked', 1, 1,
                    NULL, 1, ?4
                )",
                params![blocked_instance_json, scope_json, fp_blocked, timestamp],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO execution_claims(
                    claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                    coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                    agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                    execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                    created_at, released_at, revision
                ) VALUES (
                    'clm_cancel_blocked', 'rsv_cancel_blocked', 'as_cancel_blocked', 'device-a',
                    1, 'device-b', 1, ?1,
                    'device-b', 'pane-blocked-cancel', 'claude-code', '99:101', ?2,
                    'reserved', 'held', 1, NULL, NULL,
                    ?3, NULL, 1
                )",
                params![blocked_instance_json, scope_json, timestamp],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO execution_outbox_effects(
                    effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                    coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                    mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                    attempt, not_before, created_at
                ) VALUES (
                    'eff_blocked_done', 'peer_send', 'wi_cancel_blocked', 'as_cancel_blocked', 'rsv_cancel_blocked', 'device-a',
                    1, 'device-b', 1, 'clm_cancel_blocked', 1,
                    1, 1, 'work_item:wi_cancel_blocked/goal_summary', NULL, 'done',
                    1, NULL, ?1
                )",
                params![timestamp],
            )
            .unwrap();
        store
            .record_execution_evidence(&Evidence {
                evidence_id: "ev_cancel_blocked".into(),
                kind: EvidenceKind::DeliveryCancellation,
                source: "remote_cancel".into(),
                agent_instance: Some(blocked_instance),
                observed_at: created_at + chrono::Duration::seconds(1),
                acceptance_id: None,
                summary: "cannot cancel after peer_send done".into(),
                content_hash: None,
                valid: true,
            })
            .unwrap();

        let converged = store.recover("device-a").expect("recover zero-delivery");
        assert!(converged >= 8);

        // 用例 A 断言：未发出预留可靠关闭。
        let rsv_unsent = store.execution_reservation("rsv_unsent").unwrap().unwrap();
        assert_eq!(rsv_unsent.state, ReservationState::Released);
        let as_unsent = store.assignment("as_unsent").unwrap().unwrap();
        assert_eq!(as_unsent.state, AssignmentState::Ended);
        assert_eq!(as_unsent.end_reason, Some(AssignmentEndReason::Interrupted));
        assert_eq!(
            store
                .execution_effect("eff_unsent_res")
                .unwrap()
                .unwrap()
                .state,
            OutboxState::Dropped
        );
        let wi_unsent = store.work_item("wi_unsent").unwrap().unwrap();
        assert_eq!(wi_unsent.waiting_on, WaitingOn::Person);
        assert_eq!(wi_unsent.attention, Some(Attention::Review));

        // 用例 B 断言：权威零投递取消证据释放 Claim，不保留 held。
        let clm_cancel = store.execution_claim("clm_cancel").unwrap().unwrap();
        assert_eq!(clm_cancel.occupancy, ClaimOccupancy::Released);
        assert_eq!(
            clm_cancel.release_reason,
            Some(ReleaseReason::CancelledBeforeDelivery)
        );
        assert_eq!(
            clm_cancel.release_evidence_id.as_deref(),
            Some(cancel_ev_id.as_str())
        );
        let rsv_cancel = store.execution_reservation("rsv_cancel").unwrap().unwrap();
        assert_eq!(rsv_cancel.state, ReservationState::Released);
        let as_cancel = store.assignment("as_cancel").unwrap().unwrap();
        assert_eq!(as_cancel.state, AssignmentState::Ended);
        let wi_cancel = store.work_item("wi_cancel").unwrap().unwrap();
        assert_eq!(wi_cancel.waiting_on, WaitingOn::Person);
        assert_eq!(wi_cancel.attention, Some(Attention::Review));

        // 用例 C 断言：存在已投递 peer_send 写效果时，不得按 CancelledBeforeDelivery 释放。
        let clm_blocked = store
            .execution_claim("clm_cancel_blocked")
            .unwrap()
            .unwrap();
        assert!(clm_blocked.is_held());
        assert_eq!(clm_blocked.execution_state, ClaimExecutionState::Unknown);
        assert_eq!(
            store
                .work_item("wi_cancel_blocked")
                .unwrap()
                .unwrap()
                .waiting_on,
            WaitingOn::Person
        );

        // 移除未完成阻断项并再执行一次 recover，验证纯零投递项使 reverse_ready 变为 true。
        assert!(!store.cutover_status().unwrap().reverse_ready);
        store
            .conn
            .execute(
                "DELETE FROM execution_claims WHERE claim_id = 'clm_cancel_blocked'",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "DELETE FROM execution_reservations WHERE reservation_id = 'rsv_cancel_blocked'",
                [],
            )
            .unwrap();
        let status = store.cutover_status().expect("cutover status");
        assert!(status.reverse_ready);
        let checkpoint = status.reverse_checkpoint.expect("reverse checkpoint");
        let reverse = store
            .cutover_reverse_begin(1, &checkpoint)
            .expect("reverse_cutover succeeds after authoritative zero-delivery recovery");
        assert!(reverse.snapshot.writer_epoch >= 2);
        assert_eq!(store.recover("device-a").expect("idempotent"), 0);
    }

    #[test]
    fn recover_rejects_non_v2_and_mismatched_delivery_cancellation_proofs() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let created_at = Utc::now();
        let timestamp = format_timestamp(created_at);
        let scope =
            crate::coordination::execution::ResourceScope::new(["/work/repo".to_string()]).unwrap();
        let scope_json = to_json(&scope).unwrap();
        let criteria_json =
            to_json(&Vec::<crate::coordination::work::AcceptanceCriterion>::new()).unwrap();

        let inst_legacy = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-legacy-cancel".into(),
            agent_id: "claude-code".into(),
            generation: "77:1".into(),
            native_session_id: None,
        };
        let inst_bad_hash = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-bad-v2-cancel".into(),
            agent_id: "claude-code".into(),
            generation: "78:1".into(),
            native_session_id: None,
        };

        store
            .conn
            .execute(
                "INSERT INTO mandates(
                    mandate_id, source_trigger_id, plan_id, plan_revision, approved_plan_hash,
                    strength, project_scope_json, action_scope_json, resource_scope_json,
                    policy_version, matched_rules_json, status, revision, created_at
                ) VALUES (
                    'mnd_nonv2', NULL, NULL, NULL, NULL,
                    'explicit', '[\"prj_nonv2\"]', '[\"dispatch\"]', '[]',
                    'policy-v1', '[]', 'active', 1, ?1
                )",
                params![timestamp],
            )
            .unwrap();

        for (wi_id, as_id, rsv_id, clm_id, inst, ev_id) in [
            (
                "wi_nonv2",
                "as_nonv2",
                "rsv_nonv2",
                "clm_nonv2",
                &inst_legacy,
                "ev_cancel_legacy_plain",
            ),
            (
                "wi_badv2",
                "as_badv2",
                "rsv_badv2",
                "clm_badv2",
                &inst_bad_hash,
                "ev_cancel_v2_0000000000000000000000000000000000000000000000000000000000000000",
            ),
        ] {
            let inst_json = to_json(inst).unwrap();
            let fp = crate::coordination::execution::request_fingerprint(
                as_id, "device-a", 1, "device-b", inst, &scope,
            );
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
                        'managed', 'prj_nonv2', NULL, '非v2取消证据不得释放', ?2, ?3,
                        NULL, 'mnd_nonv2', '[]', '[]',
                        '[]', NULL, 'open', NULL, 'delivery',
                        NULL, 1, ?4, ?4
                    )",
                    params![wi_id, "g".repeat(64), criteria_json, timestamp],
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
                        NULL, ?4, 0, NULL, ?5,
                        NULL, NULL, 1
                    )",
                    params![as_id, wi_id, inst_json, clm_id, timestamp],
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
                        ?5, 'release_requested', ?6, 1, 1,
                        NULL, 1, ?7
                    )",
                    params![rsv_id, as_id, inst_json, scope_json, fp, clm_id, timestamp],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_claims(
                        claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                        coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                        agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                        execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                        created_at, released_at, revision
                    ) VALUES (
                        ?1, ?2, ?3, 'device-a',
                        1, 'device-b', 1, ?4,
                        'device-b', ?5, 'claude-code', ?6, ?7,
                        'reserved', 'held', 1, NULL, NULL,
                        ?8, NULL, 1
                    )",
                    params![
                        clm_id,
                        rsv_id,
                        as_id,
                        inst_json,
                        inst.pane_id,
                        inst.generation,
                        scope_json,
                        timestamp
                    ],
                )
                .unwrap();
            store
                .record_execution_evidence(&Evidence {
                    evidence_id: ev_id.into(),
                    kind: EvidenceKind::DeliveryCancellation,
                    source: "legacy_cancel".into(),
                    agent_instance: Some(inst.clone()),
                    observed_at: created_at + chrono::Duration::seconds(1),
                    acceptance_id: None,
                    summary: "legacy or mismatched cancellation proof".into(),
                    content_hash: None,
                    valid: true,
                })
                .unwrap();
        }

        let converged = store.recover("device-a").expect("recover non-v2 proof");
        assert!(converged >= 6);

        for (clm_id, rsv_id, as_id, wi_id) in [
            ("clm_nonv2", "rsv_nonv2", "as_nonv2", "wi_nonv2"),
            ("clm_badv2", "rsv_badv2", "as_badv2", "wi_badv2"),
        ] {
            let claim = store.execution_claim(clm_id).unwrap().unwrap();
            assert!(claim.is_held(), "{clm_id} must stay held");
            assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
            assert_eq!(claim.release_reason, None);
            assert_eq!(claim.release_evidence_id, None);
            assert_eq!(
                store.execution_reservation(rsv_id).unwrap().unwrap().state,
                ReservationState::Unknown
            );
            assert_eq!(
                store.assignment(as_id).unwrap().unwrap().state,
                AssignmentState::Pending
            );
            let item = store.work_item(wi_id).unwrap().unwrap();
            assert_eq!(item.waiting_on, WaitingOn::Person);
            assert_eq!(item.attention, Some(Attention::Blocked));
        }

        assert!(!store.cutover_status().unwrap().reverse_ready);
        assert_eq!(store.recover("device-a").expect("idempotent"), 0);
    }

    #[test]
    fn recover_closes_only_complete_termination_proof_and_blocks_with_children_or_unknown_receipt()
    {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let created_at = Utc::now();
        let timestamp = format_timestamp(created_at);
        let scope =
            crate::coordination::execution::ResourceScope::new(["/work/repo".to_string()]).unwrap();
        let scope_json = to_json(&scope).unwrap();
        let criteria_json =
            to_json(&Vec::<crate::coordination::work::AcceptanceCriterion>::new()).unwrap();

        let inst_children = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-children".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            native_session_id: None,
        };
        let inst_rcpt = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-rcpt".into(),
            agent_id: "claude-code".into(),
            generation: "20:1".into(),
            native_session_id: None,
        };
        let inst_complete = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-complete".into(),
            agent_id: "claude-code".into(),
            generation: "30:1".into(),
            native_session_id: None,
        };

        store
            .conn
            .execute(
                "INSERT INTO mandates(
                    mandate_id, source_trigger_id, plan_id, plan_revision, approved_plan_hash,
                    strength, project_scope_json, action_scope_json, resource_scope_json,
                    policy_version, matched_rules_json, status, revision, created_at
                ) VALUES (
                    'mnd_term', NULL, NULL, NULL, NULL,
                    'explicit', '[\"prj_term\"]', '[\"dispatch\"]', '[]',
                    'policy-v1', '[]', 'active', 1, ?1
                )",
                params![timestamp],
            )
            .unwrap();

        for (wi_id, as_id, rsv_id, clm_id, inst, children, waiting_on) in [
            (
                "wi_children",
                "as_children",
                "rsv_children",
                "clm_children",
                &inst_children,
                1i64,
                "worker",
            ),
            (
                "wi_rcpt", "as_rcpt", "rsv_rcpt", "clm_rcpt", &inst_rcpt, 0i64, "worker",
            ),
            (
                "wi_complete",
                "as_complete",
                "rsv_complete",
                "clm_complete",
                &inst_complete,
                0i64,
                "worker",
            ),
        ] {
            let inst_json = to_json(inst).unwrap();
            let fp = crate::coordination::execution::request_fingerprint(
                as_id, "device-a", 1, "device-b", inst, &scope,
            );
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
                        'managed', 'prj_term', NULL, '终止证明用例', ?2, ?3,
                        NULL, 'mnd_term', '[]', '[]',
                        '[]', NULL, 'open', NULL, ?4,
                        NULL, 1, ?5, ?5
                    )",
                    params![wi_id, "e".repeat(64), criteria_json, waiting_on, timestamp],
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
                        ?1, ?2, ?3, 'dispatched', 1, 'running',
                        NULL, ?4, ?5, NULL, ?6,
                        NULL, NULL, 1
                    )",
                    params![as_id, wi_id, inst_json, clm_id, children, timestamp],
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
                        ?5, 'accepted', ?6, 1, 1,
                        NULL, 1, ?7
                    )",
                    params![rsv_id, as_id, inst_json, scope_json, fp, clm_id, timestamp],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_claims(
                        claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                        coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                        agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                        execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                        created_at, released_at, revision
                    ) VALUES (
                        ?1, ?2, ?3, 'device-a',
                        1, 'device-b', 1, ?4,
                        'device-b', ?5, 'claude-code', ?6, ?7,
                        'running', 'held', 1, NULL, NULL,
                        ?8, NULL, 1
                    )",
                    params![
                        clm_id,
                        rsv_id,
                        as_id,
                        inst_json,
                        inst.pane_id,
                        inst.generation,
                        scope_json,
                        timestamp
                    ],
                )
                .unwrap();
        }

        // 为 rsv_rcpt 注入 unknown 回执，即使存在 ProcessExit 也禁止释放。
        let fp_rcpt = crate::coordination::execution::request_fingerprint(
            "as_rcpt", "device-a", 1, "device-b", &inst_rcpt, &scope,
        );
        store
            .conn
            .execute(
                "INSERT INTO execution_effect_receipts(
                    effect_id, owner_device_id, assignment_id, reservation_id, coordinator_epoch,
                    execution_device_id, execution_epoch, claim_id, claim_revision,
                    agent_instance_json, request_fingerprint, state, result_code, receipt_json,
                    received_at
                ) VALUES (
                    'eff_rcpt_unknown', 'device-a', 'as_rcpt', 'rsv_rcpt', 1,
                    'device-b', 1, 'clm_rcpt', 1,
                    ?1, ?2, 'unknown', 'unknown', '{\"state\":\"unknown\"}',
                    ?3
                )",
                params![to_json(&inst_rcpt).unwrap(), fp_rcpt, timestamp],
            )
            .unwrap();

        let later = created_at + chrono::Duration::seconds(2);
        store
            .record_execution_evidence(&Evidence {
                evidence_id: "ev_term_children".into(),
                kind: EvidenceKind::TaskCompletion,
                source: "remote".into(),
                agent_instance: Some(inst_children.clone()),
                observed_at: later,
                acceptance_id: None,
                summary: "task done while child active".into(),
                content_hash: None,
                valid: true,
            })
            .unwrap();
        store
            .record_execution_evidence(&Evidence {
                evidence_id: "ev_term_rcpt".into(),
                kind: EvidenceKind::ProcessExit,
                source: "remote".into(),
                agent_instance: Some(inst_rcpt),
                observed_at: later,
                acceptance_id: None,
                summary: "process exit with unknown receipt".into(),
                content_hash: None,
                valid: true,
            })
            .unwrap();
        store
            .record_execution_evidence(&Evidence {
                evidence_id: "ev_term_complete".into(),
                kind: EvidenceKind::TaskCompletion,
                source: "remote".into(),
                agent_instance: Some(inst_complete),
                observed_at: later,
                acceptance_id: None,
                summary: "all tasks and descendants exited".into(),
                content_hash: None,
                valid: true,
            })
            .unwrap();

        let converged = store
            .recover("device-a")
            .expect("recover termination matrix");
        assert!(converged >= 8);

        // 1. active_children > 0 即使有 TaskCompletion 也不得释放 Claim 或清零 active_children。
        let clm_children = store.execution_claim("clm_children").unwrap().unwrap();
        assert!(clm_children.is_held());
        assert_eq!(clm_children.execution_state, ClaimExecutionState::Unknown);
        assert_eq!(clm_children.release_reason, None);
        assert_eq!(clm_children.release_evidence_id, None);
        let rsv_children = store
            .execution_reservation("rsv_children")
            .unwrap()
            .unwrap();
        assert_eq!(rsv_children.state, ReservationState::Unknown);
        let as_children = store.assignment("as_children").unwrap().unwrap();
        assert_eq!(as_children.state, AssignmentState::Running);
        assert_eq!(as_children.active_children, 1);
        let wi_children = store.work_item("wi_children").unwrap().unwrap();
        assert_eq!(wi_children.waiting_on, WaitingOn::Person);
        assert_eq!(wi_children.attention, Some(Attention::Blocked));

        // 2. unknown 回执即使有 ProcessExit 也不得释放 Claim 或改写回执。
        let clm_rcpt = store.execution_claim("clm_rcpt").unwrap().unwrap();
        assert!(clm_rcpt.is_held());
        assert_eq!(clm_rcpt.execution_state, ClaimExecutionState::Unknown);
        let rsv_rcpt = store.execution_reservation("rsv_rcpt").unwrap().unwrap();
        assert_eq!(rsv_rcpt.state, ReservationState::Unknown);
        let rcpt_state: (String, String) = store
            .conn
            .query_row(
                "SELECT state, result_code FROM execution_effect_receipts WHERE effect_id = 'eff_rcpt_unknown'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(rcpt_state, ("unknown".into(), "unknown".into()));
        let wi_rcpt = store.work_item("wi_rcpt").unwrap().unwrap();
        assert_eq!(wi_rcpt.waiting_on, WaitingOn::Person);
        assert_eq!(wi_rcpt.attention, Some(Attention::Blocked));

        // 3. 普通同实例 TaskCompletion 不绑定 claim_id/assignment_id 且无法证明 OS 后代退出，
        //    即使 active_children == 0 也绝不能释放仍 held 的跨机 Claim。
        let clm_complete = store.execution_claim("clm_complete").unwrap().unwrap();
        assert!(clm_complete.is_held());
        assert_eq!(clm_complete.execution_state, ClaimExecutionState::Unknown);
        assert_eq!(clm_complete.release_reason, None);
        assert_eq!(clm_complete.release_evidence_id, None);
        let as_complete = store.assignment("as_complete").unwrap().unwrap();
        assert_eq!(as_complete.state, AssignmentState::Running);
        assert_eq!(as_complete.end_reason, None);
        assert_eq!(as_complete.active_children, 0);
        let rsv_complete = store
            .execution_reservation("rsv_complete")
            .unwrap()
            .unwrap();
        assert_eq!(rsv_complete.state, ReservationState::Unknown);
        let wi_complete = store.work_item("wi_complete").unwrap().unwrap();
        assert_eq!(wi_complete.waiting_on, WaitingOn::Person);
        assert_eq!(wi_complete.attention, Some(Attention::Blocked));

        // 即使补全 active_children = 0、记录 TaskStop 并删除 unknown 回执，普通实例证据仍不可释放 held Claim。
        assert!(!store.cutover_status().unwrap().reverse_ready);
        store
            .conn
            .execute(
                "UPDATE assignments SET active_children = 0 WHERE assignment_id = 'as_children'",
                [],
            )
            .unwrap();
        store
            .record_execution_evidence(&Evidence {
                evidence_id: "ev_term_children_stop".into(),
                kind: EvidenceKind::TaskStop,
                source: "remote".into(),
                agent_instance: Some(inst_children),
                observed_at: later + chrono::Duration::seconds(1),
                acceptance_id: None,
                summary: "children exited and task stopped".into(),
                content_hash: None,
                valid: true,
            })
            .unwrap();
        store
            .conn
            .execute(
                "DELETE FROM execution_effect_receipts WHERE effect_id = 'eff_rcpt_unknown'",
                [],
            )
            .unwrap();
        assert_eq!(store.recover("device-a").unwrap(), 0);
        assert!(!store.cutover_status().unwrap().reverse_ready);
        for clm_id in ["clm_children", "clm_rcpt", "clm_complete"] {
            let claim = store.execution_claim(clm_id).unwrap().unwrap();
            assert!(claim.is_held(), "{clm_id} must remain held");
            assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
        }
    }

    struct CrossDeviceRecoveryFixture<'a> {
        wi_id: &'a str,
        as_id: &'a str,
        rsv_id: &'a str,
        clm_id: &'a str,
        pane_id: &'a str,
        generation: &'a str,
        assignment_state: &'a str,
        claim_state: &'a str,
        reservation_state: &'a str,
        waiting_on: &'a str,
        foreign_scope_json: Option<&'a str>,
        insert_reservation: bool,
        insert_request: bool,
    }

    fn seed_cross_device_recovery_fixture(
        store: &mut WorkStore,
        mandate_id: &str,
        created_at: DateTime<Utc>,
        fixture: &CrossDeviceRecoveryFixture<'_>,
    ) -> (
        crate::coordination::model::AgentInstanceKey,
        crate::coordination::execution::ResourceScope,
    ) {
        let timestamp = format_timestamp(created_at);
        let inst = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: fixture.pane_id.into(),
            agent_id: "claude-code".into(),
            generation: fixture.generation.into(),
            native_session_id: None,
        };
        let inst_json = to_json(&inst).unwrap();
        let scope =
            crate::coordination::execution::ResourceScope::new(["/work/repo".to_string()]).unwrap();
        let scope_json = to_json(&scope).unwrap();
        let criteria_json =
            to_json(&Vec::<crate::coordination::work::AcceptanceCriterion>::new()).unwrap();
        let fp = crate::coordination::execution::request_fingerprint(
            fixture.as_id,
            "device-a",
            1,
            "device-b",
            &inst,
            &scope,
        );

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
                    'managed', 'prj_fix', NULL, '跨机恢复用例', ?2, ?3,
                    NULL, ?4, '[]', '[]',
                    '[]', NULL, 'open', NULL, ?5,
                    NULL, 1, ?6, ?6
                )",
                params![
                    fixture.wi_id,
                    "a".repeat(64),
                    criteria_json,
                    mandate_id,
                    fixture.waiting_on,
                    timestamp
                ],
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
                    ?1, ?2, ?3, 'dispatched', 1, ?4,
                    NULL, ?5, 0, NULL, ?6,
                    NULL, NULL, 1
                )",
                params![
                    fixture.as_id,
                    fixture.wi_id,
                    inst_json,
                    fixture.assignment_state,
                    fixture.clm_id,
                    timestamp
                ],
            )
            .unwrap();

        if fixture.insert_reservation {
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
                        ?5, ?6, ?7, 1, 1,
                        NULL, 1, ?8
                    )",
                    params![
                        fixture.rsv_id,
                        fixture.as_id,
                        inst_json,
                        scope_json,
                        fp,
                        fixture.reservation_state,
                        fixture.clm_id,
                        timestamp
                    ],
                )
                .unwrap();
            if let Some(raw) = fixture.foreign_scope_json {
                store
                    .conn
                    .execute(
                        "UPDATE execution_reservations SET foreign_scope_json = ?1 WHERE reservation_id = ?2",
                        params![raw, fixture.rsv_id],
                    )
                    .unwrap();
            }
        }

        if fixture.insert_request {
            store
                .conn
                .execute(
                    "INSERT INTO execution_requests(
                        owner_device_id, reservation_id, coordinator_epoch, assignment_id,
                        agent_instance_json, resource_scope_json, request_fingerprint, state,
                        claim_id, execution_epoch, claim_revision, denial_code, received_at,
                        revision
                    ) VALUES (
                        'device-a', ?1, 1, ?2,
                        ?3, ?4, ?5, ?6,
                        ?7, 1, 1, NULL, ?8,
                        1
                    )",
                    params![
                        fixture.rsv_id,
                        fixture.as_id,
                        inst_json,
                        scope_json,
                        fp,
                        fixture.reservation_state,
                        fixture.clm_id,
                        timestamp
                    ],
                )
                .unwrap();
            if let Some(raw) = fixture.foreign_scope_json {
                store
                    .conn
                    .execute(
                        "UPDATE execution_requests SET foreign_scope_json = ?1 WHERE owner_device_id = 'device-a' AND reservation_id = ?2",
                        params![raw, fixture.rsv_id],
                    )
                    .unwrap();
            }
        }

        store
            .conn
            .execute(
                "INSERT INTO execution_claims(
                    claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                    coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                    agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                    execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                    created_at, released_at, revision
                ) VALUES (
                    ?1, ?2, ?3, 'device-a',
                    1, 'device-b', 1, ?4,
                    'device-b', ?5, 'claude-code', ?6, ?7,
                    ?8, 'held', 1, NULL, NULL,
                    ?9, NULL, 1
                )",
                params![
                    fixture.clm_id,
                    fixture.rsv_id,
                    fixture.as_id,
                    inst_json,
                    fixture.pane_id,
                    fixture.generation,
                    scope_json,
                    fixture.claim_state,
                    timestamp
                ],
            )
            .unwrap();

        (inst, scope)
    }

    fn seed_mandate(store: &mut WorkStore, mandate_id: &str, timestamp: &str) {
        store
            .conn
            .execute(
                "INSERT INTO mandates(
                    mandate_id, source_trigger_id, plan_id, plan_revision, approved_plan_hash,
                    strength, project_scope_json, action_scope_json, resource_scope_json,
                    policy_version, matched_rules_json, status, revision, created_at
                ) VALUES (
                    ?1, NULL, NULL, NULL, NULL,
                    'explicit', '[\"prj_fix\"]', '[\"dispatch\"]', '[]',
                    'policy-v1', '[]', 'active', 1, ?2
                )",
                params![mandate_id, timestamp],
            )
            .unwrap();
    }

    fn raw_master_cancel_proof_id(
        req: &ExecutionRequest,
        claim: &ExecutionClaim,
        foreign_scope_raw_json: Option<&str>,
        released_revision: u64,
    ) -> String {
        use sha2::{Digest, Sha256};

        let sha256_hex = |bytes: &[u8]| -> String {
            Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };
        let req_inst_json = serde_json::to_string(&req.agent_instance).unwrap();
        let req_scope_json = serde_json::to_string(&req.resource_scope).unwrap();
        let claim_inst_json = serde_json::to_string(&claim.agent_instance).unwrap();
        let claim_scope_json = serde_json::to_string(&claim.resource_scope).unwrap();
        let foreign_slot = foreign_scope_raw_json.unwrap_or("null");
        let created_str = format_timestamp(claim.created_at);
        let identity_payload = format!(
            "[\"execution_registry_reserve_contract_v2\",[{},{},{},{},{},{},{},{}],[{},{},{},{},{},{},{},{},{},{}]]",
            serde_json::to_string(&req.owner_device_id).unwrap(),
            serde_json::to_string(&req.reservation_id).unwrap(),
            serde_json::to_string(&req.assignment_id).unwrap(),
            req.coordinator_epoch,
            req_inst_json,
            req_scope_json,
            foreign_slot,
            serde_json::to_string(&req.request_fingerprint).unwrap(),
            serde_json::to_string(&claim.claim_id).unwrap(),
            serde_json::to_string(&claim.reservation_id).unwrap(),
            serde_json::to_string(&claim.current_assignment_id).unwrap(),
            serde_json::to_string(&claim.coordinator_device_id).unwrap(),
            claim.coordinator_epoch,
            serde_json::to_string(&claim.execution_device_id).unwrap(),
            claim.execution_epoch,
            claim_inst_json,
            claim_scope_json,
            serde_json::to_string(&created_str).unwrap(),
        );
        let identity = sha256_hex(identity_payload.as_bytes());
        let cancel_payload = format!(
            "[\"execution_registry_cancel_v2\",{},{}]",
            serde_json::to_string(&identity).unwrap(),
            released_revision
        );
        format!("ev_cancel_v2_{}", sha256_hex(cancel_payload.as_bytes()))
    }

    #[test]
    fn recover_never_releases_held_claim_from_ordinary_instance_evidence() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let created_at = Utc::now();
        let timestamp = format_timestamp(created_at);
        seed_mandate(&mut store, "mnd_ordinary", &timestamp);

        let cases = [
            (
                "comp",
                "running",
                "running",
                EvidenceKind::TaskCompletion,
                "ev_ord_comp",
            ),
            (
                "fail",
                "running",
                "running",
                EvidenceKind::TaskFailure,
                "ev_ord_fail",
            ),
            (
                "stop",
                "running",
                "stop_requested",
                EvidenceKind::TaskStop,
                "ev_ord_stop",
            ),
            (
                "exit",
                "pending",
                "reserved",
                EvidenceKind::ProcessExit,
                "ev_ord_exit",
            ),
        ];

        for (idx, (tag, as_state, clm_state, kind, ev_id)) in cases.iter().enumerate() {
            let wi_id = format!("wi_ord_{tag}");
            let as_id = format!("as_ord_{tag}");
            let rsv_id = format!("rsv_ord_{tag}");
            let clm_id = format!("clm_ord_{tag}");
            let pane_id = format!("pane-ord-{tag}");
            let generation = format!("{}:1", 40 + idx);
            let (inst, _) = seed_cross_device_recovery_fixture(
                &mut store,
                "mnd_ordinary",
                created_at,
                &CrossDeviceRecoveryFixture {
                    wi_id: &wi_id,
                    as_id: &as_id,
                    rsv_id: &rsv_id,
                    clm_id: &clm_id,
                    pane_id: &pane_id,
                    generation: &generation,
                    assignment_state: as_state,
                    claim_state: clm_state,
                    reservation_state: "accepted",
                    waiting_on: if *as_state == "running" {
                        "worker"
                    } else {
                        "delivery"
                    },
                    foreign_scope_json: None,
                    insert_reservation: true,
                    insert_request: true,
                },
            );
            store
                .record_execution_evidence(&Evidence {
                    evidence_id: (*ev_id).into(),
                    kind: *kind,
                    source: "remote".into(),
                    agent_instance: Some(inst),
                    observed_at: created_at + chrono::Duration::seconds(1),
                    acceptance_id: None,
                    summary: "all tasks and descendants exited".into(),
                    content_hash: None,
                    valid: true,
                })
                .unwrap();
        }

        let converged = store
            .recover("device-a")
            .expect("recover ordinary evidence");
        assert!(converged >= 12);

        for (tag, expected_as_state, _, _, _) in cases {
            let clm_id = format!("clm_ord_{tag}");
            let rsv_id = format!("rsv_ord_{tag}");
            let as_id = format!("as_ord_{tag}");
            let wi_id = format!("wi_ord_{tag}");

            let claim = store.execution_claim(&clm_id).unwrap().unwrap();
            assert!(claim.is_held(), "{clm_id} must stay held");
            assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
            assert_eq!(claim.release_reason, None);
            assert_eq!(claim.release_evidence_id, None);
            assert_eq!(claim.released_at, None);

            let reservation = store.execution_reservation(&rsv_id).unwrap().unwrap();
            assert_eq!(reservation.state, ReservationState::Unknown);
            let request = store
                .execution_request("device-a", &rsv_id)
                .unwrap()
                .unwrap();
            assert_eq!(request.state, ReservationState::Unknown);

            let assignment = store.assignment(&as_id).unwrap().unwrap();
            assert_ne!(assignment.state, AssignmentState::Ended);
            assert_eq!(
                store_work::enum_text(&assignment.state).unwrap(),
                expected_as_state
            );

            let item = store.work_item(&wi_id).unwrap().unwrap();
            assert_eq!(item.waiting_on, WaitingOn::Person);
            assert_eq!(item.attention, Some(Attention::Blocked));
        }

        assert!(!store.cutover_status().unwrap().reverse_ready);
        assert_eq!(store.recover("device-a").expect("idempotent"), 0);
    }

    #[test]
    fn recover_reconciles_already_released_preupgrade_claim_to_settlement() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let created_at = Utc::now();
        let released_at = created_at + chrono::Duration::seconds(5);
        let timestamp = format_timestamp(created_at);
        let released_ts = format_timestamp(released_at);
        seed_mandate(&mut store, "mnd_pre", &timestamp);

        let (inst, _) = seed_cross_device_recovery_fixture(
            &mut store,
            "mnd_pre",
            created_at,
            &CrossDeviceRecoveryFixture {
                wi_id: "wi_pre",
                as_id: "as_pre",
                rsv_id: "rsv_pre",
                clm_id: "clm_pre",
                pane_id: "pane-pre",
                generation: "50:1",
                assignment_state: "running",
                claim_state: "running",
                reservation_state: "accepted",
                waiting_on: "worker",
                foreign_scope_json: None,
                insert_reservation: true,
                insert_request: true,
            },
        );
        store
            .record_execution_evidence(&Evidence {
                evidence_id: "ev_preupgrade_completed".into(),
                kind: EvidenceKind::TaskCompletion,
                source: "remote".into(),
                agent_instance: Some(inst),
                observed_at: released_at,
                acceptance_id: None,
                summary: "pre-upgrade released completion".into(),
                content_hash: None,
                valid: true,
            })
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE execution_claims
                 SET occupancy = 'released',
                     execution_state = 'stopped',
                     release_reason = 'completed',
                     release_evidence_id = 'ev_preupgrade_completed',
                     released_at = ?1,
                     revision = 2
                 WHERE claim_id = 'clm_pre'",
                params![released_ts],
            )
            .unwrap();

        let converged = store.recover("device-a").expect("recover pre-released");
        assert!(converged >= 4);

        let claim = store.execution_claim("clm_pre").unwrap().unwrap();
        assert_eq!(claim.occupancy, ClaimOccupancy::Released);
        assert_eq!(claim.release_reason, Some(ReleaseReason::Completed));
        assert_eq!(
            claim.release_evidence_id.as_deref(),
            Some("ev_preupgrade_completed")
        );
        assert_eq!(
            store
                .execution_reservation("rsv_pre")
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Released
        );
        assert_eq!(
            store
                .execution_request("device-a", "rsv_pre")
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Released
        );
        let assignment = store.assignment("as_pre").unwrap().unwrap();
        assert_eq!(assignment.state, AssignmentState::Ended);
        assert_eq!(assignment.end_reason, Some(AssignmentEndReason::Completed));
        let item = store.work_item("wi_pre").unwrap().unwrap();
        assert_eq!(item.waiting_on, WaitingOn::Person);
        assert_eq!(item.attention, Some(Attention::Review));

        assert!(store.cutover_status().unwrap().reverse_ready);
        assert_eq!(store.recover("device-a").expect("idempotent"), 0);
    }

    #[test]
    fn recover_accepts_master_8tuple_cancellation_proof_with_and_without_foreign_scope() {
        let foreign_scope_json = concat!(
            "{",
            "\"project_id\":\"prj_remote\",",
            "\"execution_device_id\":\"device-b\",",
            "\"canonical_root\":\"/remote/repo\",",
            "\"root_identity\":\"root-id-1\",",
            "\"project_revision\":3,",
            "\"grant_revision\":7,",
            "\"catalog_revision\":\"cat-rev-9\",",
            "\"declared_write_scope\":[\"/remote/repo/src\"],",
            "\"required_resources\":[\"/remote/repo\"],",
            "\"action_scope\":[\"read\",\"edit\",\"dispatch\"]",
            "}"
        );

        // 1. 无 foreign_scope_json 列的新库/旧库：master 8-tuple (None) 精确匹配。
        {
            let (_dir, mut store) = super::store_dispatch::tests::store();
            let created_at = Utc::now();
            let timestamp = format_timestamp(created_at);
            seed_mandate(&mut store, "mnd_m8_nocol", &timestamp);
            let (inst, _scope) = seed_cross_device_recovery_fixture(
                &mut store,
                "mnd_m8_nocol",
                created_at,
                &CrossDeviceRecoveryFixture {
                    wi_id: "wi_m8_nocol",
                    as_id: "as_m8_nocol",
                    rsv_id: "rsv_m8_nocol",
                    clm_id: "clm_m8_nocol",
                    pane_id: "pane-m8-nocol",
                    generation: "60:1",
                    assignment_state: "pending",
                    claim_state: "reserved",
                    reservation_state: "release_requested",
                    waiting_on: "delivery",
                    foreign_scope_json: None,
                    insert_reservation: true,
                    insert_request: false,
                },
            );
            let res = store
                .execution_reservation("rsv_m8_nocol")
                .unwrap()
                .unwrap();
            let req = super::store_release::reservation_request(&res);
            let claim = store.execution_claim("clm_m8_nocol").unwrap().unwrap();
            let master_ev_id = raw_master_cancel_proof_id(&req, &claim, None, claim.revision + 1);
            assert_eq!(
                super::store_release::cancellation_proof_id(&req, &claim, claim.revision + 1),
                master_ev_id
            );
            store
                .record_execution_evidence(&Evidence {
                    evidence_id: master_ev_id.clone(),
                    kind: EvidenceKind::DeliveryCancellation,
                    source: "remote_cancel".into(),
                    agent_instance: Some(inst),
                    observed_at: created_at + chrono::Duration::seconds(1),
                    acceptance_id: None,
                    summary: "master 8-tuple none proof".into(),
                    content_hash: None,
                    valid: true,
                })
                .unwrap();

            assert_eq!(store.recover("device-a").unwrap(), 3);
            let released = store.execution_claim("clm_m8_nocol").unwrap().unwrap();
            assert_eq!(released.occupancy, ClaimOccupancy::Released);
            assert_eq!(
                released.release_reason,
                Some(ReleaseReason::CancelledBeforeDelivery)
            );
            assert_eq!(
                released.release_evidence_id.as_deref(),
                Some(master_ev_id.as_str())
            );
            assert_eq!(
                store
                    .execution_reservation("rsv_m8_nocol")
                    .unwrap()
                    .unwrap()
                    .state,
                ReservationState::Released
            );
            assert_eq!(
                store.assignment("as_m8_nocol").unwrap().unwrap().state,
                AssignmentState::Ended
            );
            assert_eq!(
                store.work_item("wi_m8_nocol").unwrap().unwrap().attention,
                Some(Attention::Review)
            );
            assert!(store.cutover_status().unwrap().reverse_ready);
            assert_eq!(store.recover("device-a").expect("idempotent"), 0);
        }

        // 2. 升级库（含 foreign_scope_json 列）：同时覆盖 None (NULL)、reservation 侧 Some 与 request 侧 Some。
        let (_dir, mut store) = super::store_dispatch::tests::store();
        store
            .conn
            .execute_batch(
                "ALTER TABLE execution_reservations ADD COLUMN foreign_scope_json TEXT;
                 ALTER TABLE execution_requests ADD COLUMN foreign_scope_json TEXT;",
            )
            .unwrap();
        let created_at = Utc::now();
        let timestamp = format_timestamp(created_at);
        seed_mandate(&mut store, "mnd_m8_up", &timestamp);

        let fixtures = [
            (
                CrossDeviceRecoveryFixture {
                    wi_id: "wi_m8_null",
                    as_id: "as_m8_null",
                    rsv_id: "rsv_m8_null",
                    clm_id: "clm_m8_null",
                    pane_id: "pane-m8-null",
                    generation: "61:1",
                    assignment_state: "pending",
                    claim_state: "reserved",
                    reservation_state: "release_requested",
                    waiting_on: "delivery",
                    foreign_scope_json: None,
                    insert_reservation: true,
                    insert_request: false,
                },
                None,
            ),
            (
                CrossDeviceRecoveryFixture {
                    wi_id: "wi_m8_res_some",
                    as_id: "as_m8_res_some",
                    rsv_id: "rsv_m8_res_some",
                    clm_id: "clm_m8_res_some",
                    pane_id: "pane-m8-res-some",
                    generation: "62:1",
                    assignment_state: "pending",
                    claim_state: "reserved",
                    reservation_state: "release_requested",
                    waiting_on: "delivery",
                    foreign_scope_json: Some(foreign_scope_json),
                    insert_reservation: true,
                    insert_request: false,
                },
                Some(foreign_scope_json),
            ),
            (
                CrossDeviceRecoveryFixture {
                    wi_id: "wi_m8_req_some",
                    as_id: "as_m8_req_some",
                    rsv_id: "rsv_m8_req_some",
                    clm_id: "clm_m8_req_some",
                    pane_id: "pane-m8-req-some",
                    generation: "63:1",
                    assignment_state: "pending",
                    claim_state: "reserved",
                    reservation_state: "release_requested",
                    waiting_on: "delivery",
                    foreign_scope_json: Some(foreign_scope_json),
                    insert_reservation: false,
                    insert_request: true,
                },
                Some(foreign_scope_json),
            ),
        ];

        let mut expected_ids = Vec::new();
        for (fixture, scope_raw) in &fixtures {
            let (inst, _scope) =
                seed_cross_device_recovery_fixture(&mut store, "mnd_m8_up", created_at, fixture);
            let req = if fixture.insert_request {
                store
                    .execution_request("device-a", fixture.rsv_id)
                    .unwrap()
                    .unwrap()
            } else {
                let res = store
                    .execution_reservation(fixture.rsv_id)
                    .unwrap()
                    .unwrap();
                super::store_release::reservation_request(&res)
            };
            let claim = store.execution_claim(fixture.clm_id).unwrap().unwrap();
            let ev_id = raw_master_cancel_proof_id(&req, &claim, *scope_raw, claim.revision + 1);
            store
                .record_execution_evidence(&Evidence {
                    evidence_id: ev_id.clone(),
                    kind: EvidenceKind::DeliveryCancellation,
                    source: "remote_cancel".into(),
                    agent_instance: Some(inst),
                    observed_at: created_at + chrono::Duration::seconds(1),
                    acceptance_id: None,
                    summary: "master 8-tuple upgrade proof".into(),
                    content_hash: None,
                    valid: true,
                })
                .unwrap();
            expected_ids.push((fixture, ev_id));
        }

        let converged = store
            .recover("device-a")
            .expect("recover upgraded 8-tuple proofs");
        assert!(converged >= 9);

        for (fixture, ev_id) in expected_ids {
            let claim = store.execution_claim(fixture.clm_id).unwrap().unwrap();
            assert_eq!(claim.occupancy, ClaimOccupancy::Released);
            assert_eq!(
                claim.release_reason,
                Some(ReleaseReason::CancelledBeforeDelivery)
            );
            assert_eq!(claim.release_evidence_id.as_deref(), Some(ev_id.as_str()));
            if fixture.insert_reservation {
                assert_eq!(
                    store
                        .execution_reservation(fixture.rsv_id)
                        .unwrap()
                        .unwrap()
                        .state,
                    ReservationState::Released
                );
            }
            if fixture.insert_request {
                assert_eq!(
                    store
                        .execution_request("device-a", fixture.rsv_id)
                        .unwrap()
                        .unwrap()
                        .state,
                    ReservationState::Released
                );
            }
            let assignment = store.assignment(fixture.as_id).unwrap().unwrap();
            assert_eq!(assignment.state, AssignmentState::Ended);
            assert_eq!(
                assignment.end_reason,
                Some(AssignmentEndReason::Interrupted)
            );
            let item = store.work_item(fixture.wi_id).unwrap().unwrap();
            assert_eq!(item.waiting_on, WaitingOn::Person);
            assert_eq!(item.attention, Some(Attention::Review));
        }

        assert!(store.cutover_status().unwrap().reverse_ready);
        assert_eq!(store.recover("device-a").expect("idempotent"), 0);
    }

    #[test]
    fn recover_rejects_prefix_tampered_and_corrupt_foreign_scope_cancellation_proofs() {
        let valid_foreign_scope_json = concat!(
            "{",
            "\"project_id\":\"prj_remote\",",
            "\"execution_device_id\":\"device-b\",",
            "\"canonical_root\":\"/remote/repo\",",
            "\"root_identity\":\"root-id-1\",",
            "\"project_revision\":3,",
            "\"grant_revision\":7,",
            "\"catalog_revision\":\"cat-rev-9\",",
            "\"declared_write_scope\":[\"/remote/repo/src\"],",
            "\"required_resources\":[\"/remote/repo\"],",
            "\"action_scope\":[\"read\",\"edit\"]",
            "}"
        );

        let (_dir, mut store) = super::store_dispatch::tests::store();
        store
            .conn
            .execute_batch(
                "ALTER TABLE execution_reservations ADD COLUMN foreign_scope_json TEXT;
                 ALTER TABLE execution_requests ADD COLUMN foreign_scope_json TEXT;",
            )
            .unwrap();
        let created_at = Utc::now();
        let timestamp = format_timestamp(created_at);
        seed_mandate(&mut store, "mnd_reject", &timestamp);

        let bad_cases = [
            ("prefix", Some(valid_foreign_scope_json), "prefix"),
            ("extended", Some(valid_foreign_scope_json), "extended"),
            ("tampered_none", Some(valid_foreign_scope_json), "none_hash"),
            ("corrupt_json", Some("{\"legacy\":true}"), "none_hash"),
            ("corrupt_null_text", Some("null"), "none_hash"),
            ("corrupt_syntax", Some("{not-valid-json"), "none_hash"),
            (
                "mismatch_some",
                Some(valid_foreign_scope_json),
                "mismatch_some",
            ),
            (
                "mismatch_none",
                Some(valid_foreign_scope_json),
                "mismatch_none",
            ),
        ];

        for (idx, (tag, scope_raw, mode)) in bad_cases.iter().enumerate() {
            let wi_id = format!("wi_bad_{tag}");
            let as_id = format!("as_bad_{tag}");
            let rsv_id = format!("rsv_bad_{tag}");
            let clm_id = format!("clm_bad_{tag}");
            let pane_id = format!("pane-bad-{tag}");
            let generation = format!("{}:1", 70 + idx);
            let is_mismatch = matches!(*mode, "mismatch_some" | "mismatch_none");
            let fixture = CrossDeviceRecoveryFixture {
                wi_id: &wi_id,
                as_id: &as_id,
                rsv_id: &rsv_id,
                clm_id: &clm_id,
                pane_id: &pane_id,
                generation: &generation,
                assignment_state: "pending",
                claim_state: "reserved",
                reservation_state: "release_requested",
                waiting_on: "delivery",
                foreign_scope_json: *scope_raw,
                insert_reservation: true,
                insert_request: is_mismatch,
            };
            let (inst, _scope) =
                seed_cross_device_recovery_fixture(&mut store, "mnd_reject", created_at, &fixture);
            if is_mismatch {
                store
                    .conn
                    .execute(
                        "UPDATE execution_reservations SET foreign_scope_json = NULL WHERE reservation_id = ?1",
                        params![rsv_id],
                    )
                    .unwrap();
            }
            let res = store.execution_reservation(&rsv_id).unwrap().unwrap();
            let req = super::store_release::reservation_request(&res);
            let claim = store.execution_claim(&clm_id).unwrap().unwrap();
            let valid_id = raw_master_cancel_proof_id(
                &req,
                &claim,
                if matches!(*mode, "none_hash" | "mismatch_none") {
                    None
                } else {
                    *scope_raw
                },
                claim.revision + 1,
            );
            let bad_ev_id = match *mode {
                "prefix" => valid_id[..40].to_string(),
                "extended" => format!("{valid_id}00"),
                _ => valid_id,
            };
            store
                .record_execution_evidence(&Evidence {
                    evidence_id: bad_ev_id,
                    kind: EvidenceKind::DeliveryCancellation,
                    source: "remote_cancel".into(),
                    agent_instance: Some(inst),
                    observed_at: created_at + chrono::Duration::seconds(1),
                    acceptance_id: None,
                    summary: "rejected cancellation proof".into(),
                    content_hash: None,
                    valid: true,
                })
                .unwrap();
        }

        let converged = store.recover("device-a").expect("recover bad proofs");
        assert!(converged >= bad_cases.len() * 3);

        for (tag, _, mode) in bad_cases {
            let clm_id = format!("clm_bad_{tag}");
            let rsv_id = format!("rsv_bad_{tag}");
            let as_id = format!("as_bad_{tag}");
            let wi_id = format!("wi_bad_{tag}");

            let claim = store.execution_claim(&clm_id).unwrap().unwrap();
            assert!(claim.is_held(), "{clm_id} must remain held");
            assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
            assert_eq!(claim.release_reason, None);
            assert_eq!(claim.release_evidence_id, None);
            assert_eq!(
                store.execution_reservation(&rsv_id).unwrap().unwrap().state,
                ReservationState::Unknown
            );
            if matches!(mode, "mismatch_some" | "mismatch_none") {
                assert_eq!(
                    store
                        .execution_request("device-a", &rsv_id)
                        .unwrap()
                        .unwrap()
                        .state,
                    ReservationState::Unknown
                );
            }
            assert_eq!(
                store.assignment(&as_id).unwrap().unwrap().state,
                AssignmentState::Pending
            );
            let item = store.work_item(&wi_id).unwrap().unwrap();
            assert_eq!(item.waiting_on, WaitingOn::Person);
            assert_eq!(item.attention, Some(Attention::Blocked));
        }

        assert!(!store.cutover_status().unwrap().reverse_ready);
        assert_eq!(store.recover("device-a").expect("idempotent"), 0);
    }

    #[test]
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn recover_device_rotation_quarantines_local_delivery_before_peer_cleanup() {
        use super::store_dispatch::tests::{actual_effect, local_dispatch, store};
        use crate::coordination::adoption::ConfirmDeviceReview;
        use crate::coordination::work_view::ReviewDelivery;
        for executing in [false, true] {
            let (directory, mut old) = store();
            let dispatch = local_dispatch(&mut old);
            let effect = actual_effect(&old);
            if executing {
                old.claim_execution_effect(&effect.effect_id).unwrap();
            }
            let before = old.work_item("wi_1").unwrap().unwrap();
            // 模拟尚未引入待核对表的旧工作库；同时保留真正的跨机历史。
            old.conn
                .execute_batch("DROP TABLE device_work_reviews")
                .unwrap();
            seed_legacy_cross_device_rows(&old.conn, &format_timestamp(Utc::now()));
            drop(old);
            let path = directory.path().join("work.sqlite3");
            let mut upgraded = WorkStore::open(&path).unwrap();
            upgraded.recover("new-device").unwrap();
            assert!(upgraded
                .device_review("wi_remote", "new-device")
                .unwrap()
                .is_none());
            let item = upgraded.work_item("wi_1").unwrap().unwrap();
            assert_eq!(item.waiting_on, WaitingOn::Person);
            assert_eq!(item.attention, Some(Attention::Review));
            assert_eq!(item.owner_device_id, before.owner_device_id);
            assert_eq!(item.revision, before.revision + 1);
            assert!(!item.is_managed() && item.is_open());
            assert!(item.mandate_id.is_none());
            let review = upgraded
                .device_review("wi_1", "new-device")
                .unwrap()
                .unwrap();
            assert!(!review.claimed);
            let (delivery, state) = if executing {
                (ReviewDelivery::Ambiguous, OutboxState::Ambiguous)
            } else {
                (ReviewDelivery::Pending, OutboxState::Dropped)
            };
            assert_eq!(review.delivery, delivery);
            assert_eq!(actual_effect(&upgraded).state, state);
            assert!(upgraded.claim_execution_effect(&effect.effect_id).is_err());
            let claim = upgraded
                .execution_claim(&dispatch.claim.unwrap().claim_id)
                .unwrap()
                .unwrap();
            assert!(claim.is_held());
            assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
            drop(upgraded);
            let mut upgraded = WorkStore::open(&path).unwrap();
            assert_eq!(upgraded.recover("new-device").unwrap(), 0);
            let input = ConfirmDeviceReview {
                work_item_id: item.work_item_id,
                expected_owner_device_id: before.owner_device_id,
                expected_revision: item.revision,
                expected_writer_epoch: 1,
                confirm_device_review: true,
            };
            let revision = upgraded.work_revision().unwrap();
            for bad in [
                ConfirmDeviceReview {
                    expected_revision: before.revision,
                    ..input.clone()
                },
                ConfirmDeviceReview {
                    expected_writer_epoch: 2,
                    ..input.clone()
                },
                ConfirmDeviceReview {
                    expected_owner_device_id: "peer".into(),
                    ..input.clone()
                },
                ConfirmDeviceReview {
                    confirm_device_review: false,
                    ..input.clone()
                },
                ConfirmDeviceReview {
                    work_item_id: "wi_remote".into(),
                    ..input.clone()
                },
            ] {
                assert!(upgraded.confirm_device_review("new-device", bad).is_err());
            }
            assert_eq!(upgraded.work_revision().unwrap(), revision);
            upgraded
                .confirm_device_review("new-device", input.clone())
                .unwrap();
            assert!(upgraded.confirm_device_review("new-device", input).is_err());
            assert_eq!(upgraded.work_revision().unwrap(), revision + 1);
            drop(upgraded);
            let mut reopened = WorkStore::open(&path).unwrap();
            assert_eq!(reopened.recover("new-device").unwrap(), 0);
            let claimed = reopened.work_item("wi_1").unwrap().unwrap();
            assert_eq!(claimed.owner_device_id, "new-device");
            assert!(claimed.is_open() && !claimed.is_managed() && claimed.mandate_id.is_none());
            assert_eq!(claimed.waiting_on, WaitingOn::Evidence);
            assert!(
                reopened
                    .device_review("wi_1", "new-device")
                    .unwrap()
                    .unwrap()
                    .claimed
            );
            assert_eq!(actual_effect(&reopened).state, state);
            assert_eq!(actual_effect(&reopened).owner_device_id, "device-a");
            assert!(reopened
                .list_drainable_execution_effects_for_device("new-device", Utc::now(), 100)
                .unwrap()
                .is_empty());
            assert_eq!(
                reopened.execution_claim(&claim.claim_id).unwrap().unwrap(),
                claim
            );
            reopened
                .stop_work("new-device", "wi_1", claimed.revision, None, Utc::now())
                .unwrap();
            assert!(reopened
                .execution_claim(&claim.claim_id)
                .unwrap()
                .unwrap()
                .is_held());
        }
    }

    #[test]
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn recover_device_rotation_requires_fresh_review_after_a_to_b_to_c() {
        use super::store_dispatch::tests::{actual_effect, local_dispatch, store};
        use crate::coordination::adoption::ConfirmDeviceReview;
        use crate::coordination::work_view::ReviewDelivery;

        for executing in [false, true] {
            let (directory, mut a) = store();
            let path = directory.path().join("work.sqlite3");
            let claim_id = local_dispatch(&mut a).claim.unwrap().claim_id;
            let effect = actual_effect(&a);
            let delivery = if executing {
                a.claim_execution_effect(&effect.effect_id).unwrap();
                ReviewDelivery::Ambiguous
            } else {
                ReviewDelivery::Pending
            };
            drop(a);

            let mut b = WorkStore::open(&path).unwrap();
            b.recover("device-b").unwrap();
            let first = ConfirmDeviceReview {
                work_item_id: "wi_1".into(),
                expected_owner_device_id: "device-a".into(),
                expected_revision: b.work_item("wi_1").unwrap().unwrap().revision,
                expected_writer_epoch: 1,
                confirm_device_review: true,
            };
            b.confirm_device_review("device-b", first.clone()).unwrap();
            let claimed = b.work_item("wi_1").unwrap().unwrap();
            assert!(
                b.device_review("wi_1", "device-b")
                    .unwrap()
                    .unwrap()
                    .claimed
            );
            assert!(
                !b.device_review("wi_1", "device-c")
                    .unwrap()
                    .unwrap()
                    .claimed
            );
            let sealed = b.list_execution_effects(Some("wi_1")).unwrap();
            let held = b.execution_claim(&claim_id).unwrap().unwrap();
            assert!(held.is_held());
            assert_eq!(held.execution_state, ClaimExecutionState::Unknown);
            drop(b);

            let mut c = WorkStore::open(&path).unwrap();
            c.recover("device-c").unwrap();
            let pending = c.work_item("wi_1").unwrap().unwrap();
            assert_eq!(pending.owner_device_id, "device-b");
            assert_eq!(pending.revision, claimed.revision + 1);
            assert_eq!(pending.waiting_on, WaitingOn::Person);
            assert_eq!(pending.attention, Some(Attention::Review));
            assert!(!pending.is_managed() && pending.mandate_id.is_none());
            let review = c.device_review("wi_1", "device-c").unwrap().unwrap();
            assert!(!review.claimed);
            assert_eq!(review.delivery, delivery);
            assert_eq!(c.recover("device-c").unwrap(), 0);
            assert!(c
                .stop_work("device-c", "wi_1", pending.revision, None, Utc::now())
                .is_err());
            let second = ConfirmDeviceReview {
                expected_owner_device_id: "device-b".into(),
                expected_revision: pending.revision,
                ..first.clone()
            };
            for stale in [
                ConfirmDeviceReview {
                    expected_revision: pending.revision,
                    ..first
                },
                ConfirmDeviceReview {
                    expected_revision: claimed.revision,
                    ..second.clone()
                },
                ConfirmDeviceReview {
                    confirm_device_review: false,
                    ..second.clone()
                },
            ] {
                assert!(c.confirm_device_review("device-c", stale).is_err());
            }
            c.confirm_device_review("device-c", second).unwrap();
            drop(c);

            let mut c = WorkStore::open(&path).unwrap();
            assert_eq!(c.recover("device-c").unwrap(), 0);
            let item = c.work_item("wi_1").unwrap().unwrap();
            assert_eq!(item.owner_device_id, "device-c");
            assert!(!item.is_managed() && item.mandate_id.is_none());
            let review = c.device_review("wi_1", "device-c").unwrap().unwrap();
            assert!(review.claimed);
            assert_eq!(review.delivery, delivery);
            assert_eq!(c.list_execution_effects(Some("wi_1")).unwrap(), sealed);
            assert!(c.claim_execution_effect(&effect.effect_id).is_err());
            assert!(c
                .list_drainable_execution_effects_for_device("device-c", Utc::now(), 100)
                .unwrap()
                .is_empty());
            c.stop_work("device-c", "wi_1", item.revision, None, Utc::now())
                .unwrap();
            assert_eq!(c.execution_claim(&claim_id).unwrap().unwrap(), held);
            assert!(c.device_review("wi_1", "device-c").unwrap().is_none());
        }
    }

    #[test]
    fn recover_preserves_pure_local_held_claim_and_in_flight_work() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let local = super::store_dispatch::tests::local_dispatch(&mut store);
        let local_claim = local.claim.expect("local claim");
        let local_effect = super::store_dispatch::tests::actual_effect(&store);
        assert!(local_claim.is_held());
        assert_eq!(local_effect.state, OutboxState::Pending);

        let timestamp = format_timestamp(Utc::now());
        seed_legacy_cross_device_rows(&store.conn, &timestamp);

        let converged = store.recover("device-a").expect("recover mixed db");
        assert!(converged >= 7);

        // 无终结证明的远端 held Claim 保持 held（execution_state = Unknown），纯本机 held Claim 与 Pending TerminalWrite 完整保留。
        let remote_claim = store
            .execution_claim("clm_remote_exec")
            .expect("remote claim")
            .expect("exists");
        assert!(remote_claim.is_held());
        assert_eq!(remote_claim.execution_state, ClaimExecutionState::Unknown);

        let preserved_claim = store
            .execution_claim(&local_claim.claim_id)
            .expect("local claim")
            .expect("exists");
        assert!(preserved_claim.is_held());
        assert_eq!(preserved_claim.revision, local_claim.revision);

        let preserved_effect = store
            .execution_effect(&local_effect.effect_id)
            .expect("local effect")
            .expect("exists");
        assert_eq!(preserved_effect.state, OutboxState::Pending);

        let preserved_reservation = store
            .execution_reservation(&local.reservation.reservation_id)
            .expect("local reservation")
            .expect("exists");
        assert_eq!(
            preserved_reservation.state,
            crate::coordination::execution::ReservationState::Accepted
        );

        let preserved_assignment = store
            .assignment(&local.assignment.assignment_id)
            .expect("local assignment")
            .expect("exists");
        assert_eq!(
            preserved_assignment.state,
            crate::coordination::work::AssignmentState::Pending
        );

        assert!(
            !store.cutover_status().expect("status").reverse_ready,
            "pure-local held claim must continue gating reverse_cutover"
        );

        let rev_after_first = store.work_revision().expect("revision");
        assert_eq!(store.recover("device-a").expect("second recover"), 0);
        assert_eq!(
            store.work_revision().expect("revision stable"),
            rev_after_first
        );
    }

    #[test]
    fn recover_does_not_hijack_locally_queued_work_with_settled_remote_history() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let now = Utc::now();
        let ts = format_timestamp(now);
        let ended_ts = format_timestamp(now + chrono::Duration::seconds(5));
        seed_mandate(&mut store, "mnd_hist", &ts);

        let remote_inst = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-hist".into(),
            agent_id: "claude-code".into(),
            generation: "91:1".into(),
            native_session_id: None,
        };
        let remote_inst_json = to_json(&remote_inst).unwrap();
        let scope =
            crate::coordination::execution::ResourceScope::new(["/work/repo".to_string()]).unwrap();
        let scope_json = to_json(&scope).unwrap();
        let criteria_json = "[]";

        for (wi_id, as_id, rsv_id, clm_id, eff_id, waiting_on, rsv_state, end_reason, eff_state) in [
            (
                "wi_hist_worker_released",
                "as_hist_1",
                "rsv_hist_1",
                Some("clm_hist_1"),
                "eff_hist_1",
                "worker",
                "released",
                "interrupted",
                "dropped",
            ),
            (
                "wi_hist_worker_denied",
                "as_hist_2",
                "rsv_hist_2",
                None,
                "eff_hist_2",
                "worker",
                "denied",
                "failed",
                "done",
            ),
            (
                "wi_hist_none_settled",
                "as_hist_3",
                "rsv_hist_3",
                Some("clm_hist_3"),
                "eff_hist_3",
                "none",
                "released",
                "completed",
                "done",
            ),
        ] {
            let fp = crate::coordination::execution::request_fingerprint(
                as_id,
                "device-a",
                1,
                "device-b",
                &remote_inst,
                &scope,
            );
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
                        'managed', 'prj_fix', NULL, '已结清历史远端尝试', ?2, ?3,
                        NULL, 'mnd_hist', '[]', '[]',
                        '[]', NULL, 'open', NULL, ?4,
                        NULL, 1, ?5, ?5
                    )",
                    params![wi_id, "h".repeat(64), criteria_json, waiting_on, ts],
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
                        ?1, ?2, ?3, 'dispatched', 1, 'ended',
                        NULL, ?4, 0, NULL, ?5,
                        ?6, ?7, 2
                    )",
                    params![
                        as_id,
                        wi_id,
                        remote_inst_json,
                        clm_id,
                        ts,
                        ended_ts,
                        end_reason
                    ],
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
                        ?5, ?6, ?7, 1, 2,
                        NULL, 2, ?8
                    )",
                    params![
                        rsv_id,
                        as_id,
                        remote_inst_json,
                        scope_json,
                        fp,
                        rsv_state,
                        clm_id,
                        ts
                    ],
                )
                .unwrap();
            if let Some(claim_id) = clm_id {
                store
                    .conn
                    .execute(
                        "INSERT INTO execution_claims(
                            claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                            coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                            agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                            execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                            created_at, released_at, revision
                        ) VALUES (
                            ?1, ?2, ?3, 'device-a',
                            1, 'device-b', 1, ?4,
                            'device-b', 'pane-hist', 'claude-code', '91:1', ?5,
                            'stopped', 'released', 1, 'completed', 'ev_settled',
                            ?6, ?7, 2
                        )",
                        params![claim_id, rsv_id, as_id, remote_inst_json, scope_json, ts, ended_ts],
                    )
                    .unwrap();
            }
            store
                .conn
                .execute(
                    "INSERT INTO execution_outbox_effects(
                        effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                        coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                        mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                        attempt, not_before, created_at
                    ) VALUES (
                        ?1, 'peer_send', ?2, ?3, ?4, 'device-a',
                        1, 'device-b', 1, ?5, 2,
                        1, 1, 'work_item:hist/goal_summary', NULL, ?6,
                        1, NULL, ?7
                    )",
                    params![eff_id, wi_id, as_id, rsv_id, clm_id, eff_state, ts],
                )
                .unwrap();
        }

        let rev_before = store.work_revision().unwrap();
        assert_eq!(store.recover("device-a").unwrap(), 0);
        assert_eq!(store.work_revision().unwrap(), rev_before);

        for (wi_id, expected_wait) in [
            ("wi_hist_worker_released", WaitingOn::Worker),
            ("wi_hist_worker_denied", WaitingOn::Worker),
            ("wi_hist_none_settled", WaitingOn::None),
        ] {
            let item = store.work_item(wi_id).unwrap().unwrap();
            assert_eq!(
                item.waiting_on, expected_wait,
                "{wi_id} must not be hijacked"
            );
            assert_eq!(item.attention, None);
            assert_eq!(item.revision, 1);
        }
    }

    #[test]
    fn recover_ignores_pure_local_unknown_receipt_but_blocks_cross_device_unknown_receipt() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let now = Utc::now();
        let ts = format_timestamp(now);
        let ended_ts = format_timestamp(now + chrono::Duration::seconds(3));
        seed_mandate(&mut store, "mnd_rcpt", &ts);

        let local_inst = crate::coordination::model::AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-local-rcpt".into(),
            agent_id: "claude-code".into(),
            generation: "92:1".into(),
            native_session_id: None,
        };
        let remote_inst = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-remote-rcpt".into(),
            agent_id: "claude-code".into(),
            generation: "93:1".into(),
            native_session_id: None,
        };
        let scope =
            crate::coordination::execution::ResourceScope::new(["/work/repo".to_string()]).unwrap();

        // 1. 纯本机 unknown 回执（owner=device-a, execution=device-a），无论 waiting_on 是 worker 还是 none 都不得触发跨机接管。
        for (wi_id, as_id, rsv_id, eff_id, waiting_on) in [
            (
                "wi_local_rcpt_worker",
                "as_lr_1",
                "rsv_lr_1",
                "eff_lr_1",
                "worker",
            ),
            (
                "wi_local_rcpt_none",
                "as_lr_2",
                "rsv_lr_2",
                "eff_lr_2",
                "none",
            ),
        ] {
            let fp = crate::coordination::execution::request_fingerprint(
                as_id,
                "device-a",
                1,
                "device-a",
                &local_inst,
                &scope,
            );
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
                        'managed', 'prj_fix', NULL, '纯本机未知回执', ?2, '[]',
                        NULL, 'mnd_rcpt', '[]', '[]',
                        '[]', NULL, 'open', NULL, ?3,
                        NULL, 1, ?4, ?4
                    )",
                    params![wi_id, "j".repeat(64), waiting_on, ts],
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
                        ?1, ?2, ?3, 'dispatched', 1, 'ended',
                        NULL, NULL, 0, NULL, ?4,
                        ?5, 'interrupted', 2
                    )",
                    params![as_id, wi_id, to_json(&local_inst).unwrap(), ts, ended_ts],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_effect_receipts(
                        effect_id, owner_device_id, assignment_id, reservation_id, coordinator_epoch,
                        execution_device_id, execution_epoch, claim_id, claim_revision,
                        agent_instance_json, request_fingerprint, state, result_code, receipt_json,
                        received_at
                    ) VALUES (
                        ?1, 'device-a', ?2, ?3, 1,
                        'device-a', 1, NULL, NULL,
                        ?4, ?5, 'unknown', 'unknown', '{\"result_code\":\"unknown\",\"durable\":true}',
                        ?6
                    )",
                    params![eff_id, as_id, rsv_id, to_json(&local_inst).unwrap(), fp, ts],
                )
                .unwrap();
        }

        // 2. 跨机 unknown 回执（owner=device-a, execution=device-b），即使 assignment 已 ended 仍须收敛到 WaitingOn::Person + Blocked。
        {
            let fp = crate::coordination::execution::request_fingerprint(
                "as_rr_1",
                "device-a",
                1,
                "device-b",
                &remote_inst,
                &scope,
            );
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
                        'wi_remote_rcpt_none', 'device-a', 1, NULL, NULL,
                        'managed', 'prj_fix', NULL, '跨机未知回执', ?1, '[]',
                        NULL, 'mnd_rcpt', '[]', '[]',
                        '[]', NULL, 'open', NULL, 'none',
                        NULL, 1, ?2, ?2
                    )",
                    params!["k".repeat(64), ts],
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
                        'as_rr_1', 'wi_remote_rcpt_none', ?1, 'dispatched', 1, 'ended',
                        NULL, NULL, 0, NULL, ?2,
                        ?3, 'interrupted', 2
                    )",
                    params![to_json(&remote_inst).unwrap(), ts, ended_ts],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_effect_receipts(
                        effect_id, owner_device_id, assignment_id, reservation_id, coordinator_epoch,
                        execution_device_id, execution_epoch, claim_id, claim_revision,
                        agent_instance_json, request_fingerprint, state, result_code, receipt_json,
                        received_at
                    ) VALUES (
                        'eff_rr_1', 'device-a', 'as_rr_1', 'rsv_rr_1', 1,
                        'device-b', 1, NULL, NULL,
                        ?1, ?2, 'unknown', 'unknown', '{\"result_code\":\"unknown\",\"durable\":true}',
                        ?3
                    )",
                    params![to_json(&remote_inst).unwrap(), fp, ts],
                )
                .unwrap();
        }

        // 3. 当前仍 held 的跨机 Claim 仍须收敛到 WaitingOn::Person + Blocked 并保持 held/unknown。
        seed_cross_device_recovery_fixture(
            &mut store,
            "mnd_rcpt",
            now,
            &CrossDeviceRecoveryFixture {
                wi_id: "wi_remote_held",
                as_id: "as_remote_held",
                rsv_id: "rsv_remote_held",
                clm_id: "clm_remote_held",
                pane_id: "pane-remote-held",
                generation: "94:1",
                assignment_state: "running",
                claim_state: "running",
                reservation_state: "accepted",
                waiting_on: "worker",
                foreign_scope_json: None,
                insert_reservation: true,
                insert_request: false,
            },
        );

        let converged = store.recover("device-a").unwrap();
        assert!(converged >= 4);

        // 纯本机 unknown 回执对应的 WorkItem 完整保留原等待态，不被跨机逻辑接管。
        let local_worker = store.work_item("wi_local_rcpt_worker").unwrap().unwrap();
        assert_eq!(local_worker.waiting_on, WaitingOn::Worker);
        assert_eq!(local_worker.attention, None);
        let local_none = store.work_item("wi_local_rcpt_none").unwrap().unwrap();
        assert_eq!(local_none.waiting_on, WaitingOn::None);
        assert_eq!(local_none.attention, None);

        // 跨机 unknown 回执对应的 WorkItem 必须收敛到 Person + Blocked，回执保留 unknown。
        let remote_rcpt_item = store.work_item("wi_remote_rcpt_none").unwrap().unwrap();
        assert_eq!(remote_rcpt_item.waiting_on, WaitingOn::Person);
        assert_eq!(remote_rcpt_item.attention, Some(Attention::Blocked));
        let remote_rcpt_state: String = store
            .conn
            .query_row(
                "SELECT state FROM execution_effect_receipts WHERE effect_id = 'eff_rr_1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remote_rcpt_state, "unknown");

        // 跨机 held Claim 保持 held + unknown，WorkItem 收敛到 Person + Blocked。
        let held_claim = store.execution_claim("clm_remote_held").unwrap().unwrap();
        assert!(held_claim.is_held());
        assert_eq!(held_claim.execution_state, ClaimExecutionState::Unknown);
        let held_item = store.work_item("wi_remote_held").unwrap().unwrap();
        assert_eq!(held_item.waiting_on, WaitingOn::Person);
        assert_eq!(held_item.attention, Some(Attention::Blocked));

        assert_eq!(store.recover("device-a").unwrap(), 0);
    }

    #[test]
    fn recover_step1_tracks_pending_outbox_and_scopes_denied_attention_to_latest_cross_device_attempt(
    ) {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let now = Utc::now();
        let t1 = format_timestamp(now - chrono::Duration::seconds(60));
        let t1_end = format_timestamp(now - chrono::Duration::seconds(55));
        let t2 = format_timestamp(now);
        seed_mandate(&mut store, "mnd_19c", &t1);

        let remote_inst_1 = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-step1".into(),
            agent_id: "claude-code".into(),
            generation: "95:1".into(),
            native_session_id: None,
        };
        let remote_inst_2 = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-retry-held".into(),
            agent_id: "claude-code".into(),
            generation: "96:1".into(),
            native_session_id: None,
        };
        let remote_inst_3 = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-retry-unsent".into(),
            agent_id: "claude-code".into(),
            generation: "97:1".into(),
            native_session_id: None,
        };
        let remote_inst_4 = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-latest-denied".into(),
            agent_id: "claude-code".into(),
            generation: "98:1".into(),
            native_session_id: None,
        };
        let scope =
            crate::coordination::execution::ResourceScope::new(["/work/repo".to_string()]).unwrap();
        let scope_json = to_json(&scope).unwrap();

        // 用例 1：仅有 Step 1 pending peer_send outbox（assignment 已 ended、reservation 已 released），
        //        Step 1 必须在 drop 前登记 work_item_id，确保 Step 7 仍收敛该 WorkItem。
        {
            let fp = crate::coordination::execution::request_fingerprint(
                "as_step1_only",
                "device-a",
                1,
                "device-b",
                &remote_inst_1,
                &scope,
            );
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
                        'wi_step1_only', 'device-a', 1, NULL, NULL,
                        'managed', 'prj_fix', NULL, '仅pending跨机outbox', ?1, '[]',
                        NULL, 'mnd_19c', '[]', '[]',
                        '[]', NULL, 'open', NULL, 'delivery',
                        NULL, 1, ?2, ?2
                    )",
                    params!["m".repeat(64), t2],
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
                        'as_step1_only', 'wi_step1_only', ?1, 'dispatched', 1, 'ended',
                        NULL, NULL, 0, NULL, ?2,
                        ?2, 'interrupted', 2
                    )",
                    params![to_json(&remote_inst_1).unwrap(), t2],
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
                        'rsv_step1_only', 'as_step1_only', 'device-a', 1,
                        'device-b', ?1, ?2,
                        ?3, 'released', NULL, NULL, NULL,
                        NULL, 2, ?4
                    )",
                    params![to_json(&remote_inst_1).unwrap(), scope_json, fp, t2],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_outbox_effects(
                        effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                        coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                        mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                        attempt, not_before, created_at
                    ) VALUES (
                        'eff_step1_only', 'peer_send', 'wi_step1_only', 'as_step1_only', 'rsv_step1_only', 'device-a',
                        1, 'device-b', NULL, NULL, NULL,
                        1, 1, 'work_item:wi_step1_only/goal_summary', NULL, 'pending',
                        0, NULL, ?1
                    )",
                    params![t2],
                )
                .unwrap();
        }

        // 用例 2：历史 attempt=1 远端拒收，随后 attempt=2 为跨机 held Claim（未结清）-> 必须标 Blocked 而非 Failed。
        {
            let fp1 = crate::coordination::execution::request_fingerprint(
                "as_rb_1",
                "device-a",
                1,
                "device-b",
                &remote_inst_2,
                &scope,
            );
            let fp2 = crate::coordination::execution::request_fingerprint(
                "as_rb_2",
                "device-a",
                1,
                "device-b",
                &remote_inst_2,
                &scope,
            );
            let inst_json = to_json(&remote_inst_2).unwrap();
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
                        'wi_retry_blocked', 'device-a', 1, NULL, NULL,
                        'managed', 'prj_fix', NULL, '历史拒收后新尝试未结', ?1, '[]',
                        NULL, 'mnd_19c', '[]', '[]',
                        '[]', NULL, 'open', NULL, 'worker',
                        NULL, 1, ?2, ?2
                    )",
                    params!["n".repeat(64), t1],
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
                        'as_rb_1', 'wi_retry_blocked', ?1, 'dispatched', 1, 'ended',
                        NULL, NULL, 0, NULL, ?2,
                        ?3, 'failed', 2
                    )",
                    params![inst_json, t1, t1_end],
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
                        'rsv_rb_1', 'as_rb_1', 'device-a', 1,
                        'device-b', ?1, ?2,
                        ?3, 'denied', NULL, NULL, NULL,
                        'denied', 2, ?4
                    )",
                    params![inst_json, scope_json, fp1, t1],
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
                        'as_rb_2', 'wi_retry_blocked', ?1, 'dispatched', 2, 'running',
                        'as_rb_1', 'clm_rb_2', 0, NULL, ?2,
                        NULL, NULL, 1
                    )",
                    params![inst_json, t2],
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
                        'rsv_rb_2', 'as_rb_2', 'device-a', 1,
                        'device-b', ?1, ?2,
                        ?3, 'accepted', 'clm_rb_2', 1, 1,
                        NULL, 1, ?4
                    )",
                    params![inst_json, scope_json, fp2, t2],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_claims(
                        claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                        coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                        agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                        execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                        created_at, released_at, revision
                    ) VALUES (
                        'clm_rb_2', 'rsv_rb_2', 'as_rb_2', 'device-a',
                        1, 'device-b', 1, ?1,
                        'device-b', 'pane-retry-held', 'claude-code', '96:1', ?2,
                        'running', 'held', 1, NULL, NULL,
                        ?3, NULL, 1
                    )",
                    params![inst_json, scope_json, t2],
                )
                .unwrap();
        }

        // 用例 3：历史 attempt=1 远端拒收，随后 attempt=2 为未发出预留（可靠收口为 interrupted）-> 必须标 Review 而非 Failed。
        {
            let fp1 = crate::coordination::execution::request_fingerprint(
                "as_rrv_1",
                "device-a",
                1,
                "device-b",
                &remote_inst_3,
                &scope,
            );
            let fp2 = crate::coordination::execution::request_fingerprint(
                "as_rrv_2",
                "device-a",
                1,
                "device-b",
                &remote_inst_3,
                &scope,
            );
            let inst_json = to_json(&remote_inst_3).unwrap();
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
                        'wi_retry_review', 'device-a', 1, NULL, NULL,
                        'managed', 'prj_fix', NULL, '历史拒收后新尝试零投递收口', ?1, '[]',
                        NULL, 'mnd_19c', '[]', '[]',
                        '[]', NULL, 'open', NULL, 'delivery',
                        NULL, 1, ?2, ?2
                    )",
                    params!["p".repeat(64), t1],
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
                        'as_rrv_1', 'wi_retry_review', ?1, 'dispatched', 1, 'ended',
                        NULL, NULL, 0, NULL, ?2,
                        ?3, 'failed', 2
                    )",
                    params![inst_json, t1, t1_end],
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
                        'rsv_rrv_1', 'as_rrv_1', 'device-a', 1,
                        'device-b', ?1, ?2,
                        ?3, 'denied', NULL, NULL, NULL,
                        'denied', 2, ?4
                    )",
                    params![inst_json, scope_json, fp1, t1],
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
                        'as_rrv_2', 'wi_retry_review', ?1, 'dispatched', 2, 'pending',
                        'as_rrv_1', NULL, 0, NULL, ?2,
                        NULL, NULL, 1
                    )",
                    params![inst_json, t2],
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
                        'rsv_rrv_2', 'as_rrv_2', 'device-a', 1,
                        'device-b', ?1, ?2,
                        ?3, 'prepared', NULL, NULL, NULL,
                        NULL, 1, ?4
                    )",
                    params![inst_json, scope_json, fp2, t2],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_outbox_effects(
                        effect_id, kind, work_item_id, assignment_id, reservation_id, owner_device_id,
                        coordinator_epoch, execution_device_id, execution_epoch, claim_id, claim_revision,
                        mandate_revision, work_revision, payload_ref, dependency_fingerprint, state,
                        attempt, not_before, created_at
                    ) VALUES (
                        'eff_rrv_2', 'execution_reserve', 'wi_retry_review', 'as_rrv_2', 'rsv_rrv_2', 'device-a',
                        1, 'device-b', NULL, NULL, NULL,
                        1, 1, 'execution_reservation:rsv_rrv_2', NULL, 'pending',
                        0, NULL, ?1
                    )",
                    params![t2],
                )
                .unwrap();
        }

        // 用例 4：最新跨机尝试本身被拒收 -> 仍应标 Failed。
        {
            let fp = crate::coordination::execution::request_fingerprint(
                "as_den_latest",
                "device-a",
                1,
                "device-b",
                &remote_inst_4,
                &scope,
            );
            let inst_json = to_json(&remote_inst_4).unwrap();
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
                        'wi_latest_denied', 'device-a', 1, NULL, NULL,
                        'managed', 'prj_fix', NULL, '最新尝试拒收', ?1, '[]',
                        NULL, 'mnd_19c', '[]', '[]',
                        '[]', NULL, 'open', NULL, 'delivery',
                        NULL, 1, ?2, ?2
                    )",
                    params!["q".repeat(64), t2],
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
                        'as_den_latest', 'wi_latest_denied', ?1, 'dispatched', 1, 'pending',
                        NULL, NULL, 0, NULL, ?2,
                        NULL, NULL, 1
                    )",
                    params![inst_json, t2],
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
                        'rsv_den_latest', 'as_den_latest', 'device-a', 1,
                        'device-b', ?1, ?2,
                        ?3, 'prepared', NULL, NULL, NULL,
                        NULL, 1, ?4
                    )",
                    params![inst_json, scope_json, fp, t2],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_requests(
                        owner_device_id, reservation_id, coordinator_epoch, assignment_id,
                        agent_instance_json, resource_scope_json, request_fingerprint, state,
                        claim_id, execution_epoch, claim_revision, denial_code, received_at,
                        revision
                    ) VALUES (
                        'device-a', 'rsv_den_latest', 1, 'as_den_latest',
                        ?1, ?2, ?3, 'denied',
                        NULL, NULL, NULL, 'denied', ?4,
                        1
                    )",
                    params![inst_json, scope_json, fp, t2],
                )
                .unwrap();
        }

        let converged = store.recover("device-a").unwrap();
        assert!(converged >= 10);

        // 用例 1 断言：仅 pending peer_send outbox 也被 Step 1 追踪并在 Step 7 收敛。
        let eff_state: String = store
            .conn
            .query_row(
                "SELECT state FROM execution_outbox_effects WHERE effect_id = 'eff_step1_only'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(eff_state, "dropped");
        let wi_step1 = store.work_item("wi_step1_only").unwrap().unwrap();
        assert_eq!(wi_step1.waiting_on, WaitingOn::Person);
        assert_eq!(wi_step1.attention, Some(Attention::Review));

        // 用例 2 断言：最新未结跨机尝试得到 Blocked，不被历史 attempt=1 拒收误标为 Failed。
        let wi_rb = store.work_item("wi_retry_blocked").unwrap().unwrap();
        assert_eq!(wi_rb.waiting_on, WaitingOn::Person);
        assert_eq!(wi_rb.attention, Some(Attention::Blocked));
        assert!(store
            .execution_claim("clm_rb_2")
            .unwrap()
            .unwrap()
            .is_held());

        // 用例 3 断言：最新零投递收口尝试得到 Review，不被历史 attempt=1 拒收误标为 Failed。
        let wi_rrv = store.work_item("wi_retry_review").unwrap().unwrap();
        assert_eq!(wi_rrv.waiting_on, WaitingOn::Person);
        assert_eq!(wi_rrv.attention, Some(Attention::Review));
        assert_eq!(
            store
                .execution_reservation("rsv_rrv_2")
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Released
        );

        // 用例 4 断言：最新跨机尝试本身拒收，仍得到 Failed。
        let wi_den = store.work_item("wi_latest_denied").unwrap().unwrap();
        assert_eq!(wi_den.waiting_on, WaitingOn::Person);
        assert_eq!(wi_den.attention, Some(Attention::Failed));
        assert_eq!(
            store
                .execution_reservation("rsv_den_latest")
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Denied
        );

        assert_eq!(store.recover("device-a").unwrap(), 0);
    }

    #[test]
    fn recover_rejects_wrong_identity_claim_for_reservation_request_and_assignment() {
        let now = Utc::now();
        let released_at = now + chrono::Duration::seconds(5);
        let ts = format_timestamp(now);
        let released_ts = format_timestamp(released_at);

        let mismatches = [
            "reservation_id",
            "assignment_id",
            "coordinator_device_id",
            "coordinator_epoch",
            "execution_device_id",
            "agent_instance",
            "resource_scope",
            "execution_epoch",
            "claim_revision",
        ];

        for field in mismatches {
            let (_dir, mut store) = super::store_dispatch::tests::store();
            seed_mandate(&mut store, "mnd_id_check", &ts);
            let _ = seed_cross_device_recovery_fixture(
                &mut store,
                "mnd_id_check",
                now,
                &CrossDeviceRecoveryFixture {
                    wi_id: "wi_id",
                    as_id: "as_id",
                    rsv_id: "rsv_id",
                    clm_id: "clm_id",
                    pane_id: "pane-id",
                    generation: "61:1",
                    assignment_state: "running",
                    claim_state: "running",
                    reservation_state: "accepted",
                    waiting_on: "worker",
                    foreign_scope_json: None,
                    insert_reservation: true,
                    insert_request: true,
                },
            );
            // 预留与请求期望 claim_revision = 2，将 Claim 置为已确认终结释放态后逐一破坏不可变身份字段。
            store
                .conn
                .execute(
                    "UPDATE execution_reservations SET claim_revision = 2 WHERE reservation_id = 'rsv_id'",
                    [],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE execution_requests SET claim_revision = 2 WHERE owner_device_id = 'device-a' AND reservation_id = 'rsv_id'",
                    [],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE execution_claims
                     SET occupancy = 'released',
                         execution_state = 'stopped',
                         confirmed = 1,
                         release_reason = 'completed',
                         release_evidence_id = 'ev_released_ok',
                         released_at = ?1,
                         revision = 2
                     WHERE claim_id = 'clm_id'",
                    params![released_ts],
                )
                .unwrap();

            match field {
                "reservation_id" => {
                    store
                        .conn
                        .execute(
                            "UPDATE execution_claims SET reservation_id = 'rsv_other' WHERE claim_id = 'clm_id'",
                            [],
                        )
                        .unwrap();
                }
                "assignment_id" => {
                    store
                        .conn
                        .execute(
                            "UPDATE execution_claims SET current_assignment_id = 'as_other' WHERE claim_id = 'clm_id'",
                            [],
                        )
                        .unwrap();
                }
                "coordinator_device_id" => {
                    store
                        .conn
                        .execute(
                            "UPDATE execution_claims SET coordinator_device_id = 'device-other' WHERE claim_id = 'clm_id'",
                            [],
                        )
                        .unwrap();
                }
                "coordinator_epoch" => {
                    store
                        .conn
                        .execute(
                            "UPDATE execution_claims SET coordinator_epoch = 99 WHERE claim_id = 'clm_id'",
                            [],
                        )
                        .unwrap();
                }
                "execution_device_id" => {
                    store
                        .conn
                        .execute(
                            "UPDATE execution_claims SET execution_device_id = 'device-c' WHERE claim_id = 'clm_id'",
                            [],
                        )
                        .unwrap();
                }
                "agent_instance" => {
                    let wrong_inst = crate::coordination::model::AgentInstanceKey {
                        device_id: "device-b".into(),
                        pane_id: "pane-id".into(),
                        agent_id: "claude-code".into(),
                        generation: "999:9".into(),
                        native_session_id: None,
                    };
                    store
                        .conn
                        .execute(
                            "UPDATE execution_claims
                             SET agent_instance_json = ?1, generation = '999:9'
                             WHERE claim_id = 'clm_id'",
                            params![to_json(&wrong_inst).unwrap()],
                        )
                        .unwrap();
                }
                "resource_scope" => {
                    let wrong_scope = crate::coordination::execution::ResourceScope::new([
                        "/work/other".to_string(),
                    ])
                    .unwrap();
                    store
                        .conn
                        .execute(
                            "UPDATE execution_claims SET resource_scope_json = ?1 WHERE claim_id = 'clm_id'",
                            params![to_json(&wrong_scope).unwrap()],
                        )
                        .unwrap();
                }
                "execution_epoch" => {
                    store
                        .conn
                        .execute(
                            "UPDATE execution_claims SET execution_epoch = 2 WHERE claim_id = 'clm_id'",
                            [],
                        )
                        .unwrap();
                }
                "claim_revision" => {
                    store
                        .conn
                        .execute(
                            "UPDATE execution_claims SET revision = 1 WHERE claim_id = 'clm_id'",
                            [],
                        )
                        .unwrap();
                }
                _ => unreachable!(),
            }

            let converged = store.recover("device-a").unwrap();
            assert!(converged >= 3, "mismatch {field} must mark unknown");

            let rsv = store.execution_reservation("rsv_id").unwrap().unwrap();
            assert_eq!(
                rsv.state,
                ReservationState::Unknown,
                "mismatch {field} must not settle reservation to released"
            );
            assert_eq!(
                rsv.claim_id.as_deref(),
                Some("clm_id"),
                "mismatch {field} must preserve original claim_id"
            );

            let req = store
                .execution_request("device-a", "rsv_id")
                .unwrap()
                .unwrap();
            assert_eq!(
                req.state,
                ReservationState::Unknown,
                "mismatch {field} must not settle request to released"
            );
            assert_eq!(req.claim_id.as_deref(), Some("clm_id"));

            let assignment = store.assignment("as_id").unwrap().unwrap();
            assert_eq!(
                assignment.state,
                AssignmentState::Running,
                "mismatch {field} must keep assignment non-ended"
            );
            assert_eq!(assignment.end_reason, None);

            let item = store.work_item("wi_id").unwrap().unwrap();
            assert_eq!(item.waiting_on, WaitingOn::Person);
            assert_eq!(item.attention, Some(Attention::Blocked));
            assert_eq!(store.recover("device-a").unwrap(), 0);
        }
    }

    #[test]
    fn recover_rejects_dangling_claim_id_even_when_released_claim_shares_reservation() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let now = Utc::now();
        let released_at = now + chrono::Duration::seconds(5);
        let ts = format_timestamp(now);
        let released_ts = format_timestamp(released_at);
        seed_mandate(&mut store, "mnd_dangling", &ts);

        let _ = seed_cross_device_recovery_fixture(
            &mut store,
            "mnd_dangling",
            now,
            &CrossDeviceRecoveryFixture {
                wi_id: "wi_dang",
                as_id: "as_dang",
                rsv_id: "rsv_dang",
                clm_id: "clm_other_released",
                pane_id: "pane-dang",
                generation: "62:1",
                assignment_state: "running",
                claim_state: "running",
                reservation_state: "accepted",
                waiting_on: "worker",
                foreign_scope_json: None,
                insert_reservation: true,
                insert_request: true,
            },
        );
        // 让已存在的 clm_other_released 终结释放，同时把 reservation/request/assignment 指向不存在的 clm_missing。
        store
            .conn
            .execute(
                "UPDATE execution_claims
                 SET occupancy = 'released',
                     execution_state = 'stopped',
                     confirmed = 1,
                     release_reason = 'completed',
                     release_evidence_id = 'ev_other_released',
                     released_at = ?1,
                     revision = 4
                 WHERE claim_id = 'clm_other_released'",
                params![released_ts],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE execution_reservations SET claim_id = 'clm_missing' WHERE reservation_id = 'rsv_dang'",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE execution_requests SET claim_id = 'clm_missing' WHERE owner_device_id = 'device-a' AND reservation_id = 'rsv_dang'",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE assignments SET claim_id = 'clm_missing' WHERE assignment_id = 'as_dang'",
                [],
            )
            .unwrap();

        let converged = store.recover("device-a").unwrap();
        assert!(converged >= 3);

        let rsv = store.execution_reservation("rsv_dang").unwrap().unwrap();
        assert_eq!(rsv.state, ReservationState::Unknown);
        assert_eq!(
            rsv.claim_id.as_deref(),
            Some("clm_missing"),
            "悬空 claim_id 不得被共享 reservation_id 的另一 Claim 覆盖"
        );
        let req = store
            .execution_request("device-a", "rsv_dang")
            .unwrap()
            .unwrap();
        assert_eq!(req.state, ReservationState::Unknown);
        assert_eq!(req.claim_id.as_deref(), Some("clm_missing"));
        let assignment = store.assignment("as_dang").unwrap().unwrap();
        assert_eq!(assignment.state, AssignmentState::Running);
        assert_eq!(assignment.end_reason, None);
        let item = store.work_item("wi_dang").unwrap().unwrap();
        assert_eq!(item.waiting_on, WaitingOn::Person);
        assert_eq!(item.attention, Some(Attention::Blocked));
        assert_eq!(store.recover("device-a").unwrap(), 0);
    }

    #[test]
    fn recover_keeps_unknown_when_held_and_released_claims_conflict_on_reservation() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let now = Utc::now();
        let released_at = now + chrono::Duration::seconds(5);
        let ts = format_timestamp(now);
        let released_ts = format_timestamp(released_at);
        seed_mandate(&mut store, "mnd_conflict", &ts);

        let (inst, scope) = seed_cross_device_recovery_fixture(
            &mut store,
            "mnd_conflict",
            now,
            &CrossDeviceRecoveryFixture {
                wi_id: "wi_conf",
                as_id: "as_conf",
                rsv_id: "rsv_conf",
                clm_id: "clm_held",
                pane_id: "pane-conf",
                generation: "63:1",
                assignment_state: "running",
                claim_state: "running",
                reservation_state: "accepted",
                waiting_on: "worker",
                foreign_scope_json: None,
                insert_reservation: true,
                insert_request: true,
            },
        );
        // 清空 reservation/request 的直接 claim_id（模拟旧盘按 reservation_id 兜底查找）
        // 并额外插入一条更高 revision=5 的 released Claim 与 rev=1 held Claim 冲突。
        store
            .conn
            .execute(
                "UPDATE execution_reservations SET claim_id = NULL, execution_epoch = NULL, claim_revision = NULL WHERE reservation_id = 'rsv_conf'",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE execution_requests SET claim_id = NULL, execution_epoch = NULL, claim_revision = NULL WHERE owner_device_id = 'device-a' AND reservation_id = 'rsv_conf'",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO execution_claims(
                    claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                    coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                    agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                    execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                    created_at, released_at, revision
                ) VALUES (
                    'clm_released_high', 'rsv_conf', 'as_conf', 'device-a',
                    1, 'device-b', 1, ?1,
                    'device-b', 'pane-conf', 'claude-code', '63:1', ?2,
                    'stopped', 'released', 1, 'completed', 'ev_conf_released',
                    ?3, ?4, 5
                )",
                params![
                    to_json(&inst).unwrap(),
                    to_json(&scope).unwrap(),
                    ts,
                    released_ts
                ],
            )
            .unwrap();

        let converged = store.recover("device-a").unwrap();
        assert!(converged >= 4);

        let held = store.execution_claim("clm_held").unwrap().unwrap();
        assert_eq!(held.occupancy, ClaimOccupancy::Held);
        assert_eq!(held.execution_state, ClaimExecutionState::Unknown);

        let rsv = store.execution_reservation("rsv_conf").unwrap().unwrap();
        assert_eq!(rsv.state, ReservationState::Unknown);
        let req = store
            .execution_request("device-a", "rsv_conf")
            .unwrap()
            .unwrap();
        assert_eq!(req.state, ReservationState::Unknown);

        let assignment = store.assignment("as_conf").unwrap().unwrap();
        assert_eq!(assignment.state, AssignmentState::Running);
        assert_eq!(assignment.end_reason, None);

        let item = store.work_item("wi_conf").unwrap().unwrap();
        assert_eq!(item.waiting_on, WaitingOn::Person);
        assert_eq!(item.attention, Some(Attention::Blocked));
        assert!(!store.cutover_status().unwrap().reverse_ready);
        assert_eq!(store.recover("device-a").unwrap(), 0);
    }

    #[test]
    fn recover_rejects_unconfirmed_released_claim_and_settles_confirmed_matching_baseline() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let now = Utc::now();
        let released_at = now + chrono::Duration::seconds(5);
        let ts = format_timestamp(now);
        let released_ts = format_timestamp(released_at);
        seed_mandate(&mut store, "mnd_confirm", &ts);

        // 1. 负例：confirmed = 0 的 released Claim 不得收口 Reservation/Request/Assignment。
        let _ = seed_cross_device_recovery_fixture(
            &mut store,
            "mnd_confirm",
            now,
            &CrossDeviceRecoveryFixture {
                wi_id: "wi_unconf",
                as_id: "as_unconf",
                rsv_id: "rsv_unconf",
                clm_id: "clm_unconf",
                pane_id: "pane-unconf",
                generation: "64:1",
                assignment_state: "running",
                claim_state: "running",
                reservation_state: "accepted",
                waiting_on: "worker",
                foreign_scope_json: None,
                insert_reservation: true,
                insert_request: true,
            },
        );
        store
            .conn
            .execute(
                "UPDATE execution_claims
                 SET occupancy = 'released',
                     execution_state = 'stopped',
                     confirmed = 0,
                     release_reason = 'completed',
                     release_evidence_id = 'ev_unconf',
                     released_at = ?1,
                     revision = 2
                 WHERE claim_id = 'clm_unconf'",
                params![released_ts],
            )
            .unwrap();

        // 2. 正例基线：唯一已确认（confirmed = 1）且全身份匹配的终结释放 Claim 正常收口。
        let _ = seed_cross_device_recovery_fixture(
            &mut store,
            "mnd_confirm",
            now,
            &CrossDeviceRecoveryFixture {
                wi_id: "wi_ok",
                as_id: "as_ok",
                rsv_id: "rsv_ok",
                clm_id: "clm_ok",
                pane_id: "pane-ok",
                generation: "65:1",
                assignment_state: "running",
                claim_state: "running",
                reservation_state: "accepted",
                waiting_on: "worker",
                foreign_scope_json: None,
                insert_reservation: true,
                insert_request: true,
            },
        );
        store
            .conn
            .execute(
                "UPDATE execution_claims
                 SET occupancy = 'released',
                     execution_state = 'stopped',
                     confirmed = 1,
                     release_reason = 'completed',
                     release_evidence_id = 'ev_ok',
                     released_at = ?1,
                     revision = 3
                 WHERE claim_id = 'clm_ok'",
                params![released_ts],
            )
            .unwrap();

        // 3. 负例：预留已提前标为 released，但同一 Assignment 存在两条 released Claim（多重冲突）-> 禁止收口 Assignment。
        let (dup_inst, dup_scope) = seed_cross_device_recovery_fixture(
            &mut store,
            "mnd_confirm",
            now,
            &CrossDeviceRecoveryFixture {
                wi_id: "wi_dup_as",
                as_id: "as_dup_as",
                rsv_id: "rsv_dup_as",
                clm_id: "clm_dup_1",
                pane_id: "pane-dup-as",
                generation: "66:1",
                assignment_state: "running",
                claim_state: "running",
                reservation_state: "released",
                waiting_on: "worker",
                foreign_scope_json: None,
                insert_reservation: true,
                insert_request: false,
            },
        );
        store
            .conn
            .execute(
                "UPDATE execution_claims
                 SET occupancy = 'released',
                     execution_state = 'stopped',
                     confirmed = 1,
                     release_reason = 'completed',
                     release_evidence_id = 'ev_dup_1',
                     released_at = ?1,
                     revision = 2
                 WHERE claim_id = 'clm_dup_1'",
                params![released_ts],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO execution_claims(
                    claim_id, reservation_id, current_assignment_id, coordinator_device_id,
                    coordinator_epoch, execution_device_id, execution_epoch, agent_instance_json,
                    agent_device_id, pane_id, agent_id, generation, resource_scope_json,
                    execution_state, occupancy, confirmed, release_reason, release_evidence_id,
                    created_at, released_at, revision
                ) VALUES (
                    'clm_dup_2', 'rsv_dup_as_other', 'as_dup_as', 'device-a',
                    1, 'device-b', 1, ?1,
                    'device-b', 'pane-dup-as', 'claude-code', '66:1', ?2,
                    'stopped', 'released', 1, 'failed', 'ev_dup_2',
                    ?3, ?4, 3
                )",
                params![
                    to_json(&dup_inst).unwrap(),
                    to_json(&dup_scope).unwrap(),
                    ts,
                    released_ts
                ],
            )
            .unwrap();

        // 4. 负例：execution_requests 与 execution_reservations 共享 reservation_id 但 assignment_id/fingerprint 失配，
        //    双方都不得拿对方 denied 误收口，必须标 unknown。
        {
            let inst_xr = crate::coordination::model::AgentInstanceKey {
                device_id: "device-b".into(),
                pane_id: "pane-xr".into(),
                agent_id: "claude-code".into(),
                generation: "67:1".into(),
                native_session_id: None,
            };
            let scope_xr =
                crate::coordination::execution::ResourceScope::new(["/work/repo".to_string()])
                    .unwrap();
            let fp_rsv = crate::coordination::execution::request_fingerprint(
                "as_xr", "device-a", 1, "device-b", &inst_xr, &scope_xr,
            );
            let fp_other = crate::coordination::execution::request_fingerprint(
                "as_xr_other",
                "device-a",
                1,
                "device-b",
                &inst_xr,
                &scope_xr,
            );
            let inst_json = to_json(&inst_xr).unwrap();
            let scope_json = to_json(&scope_xr).unwrap();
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
                        'wi_xr', 'device-a', 1, NULL, NULL,
                        'managed', 'prj_fix', NULL, '错位请求预留', ?1, '[]',
                        NULL, 'mnd_confirm', '[]', '[]',
                        '[]', NULL, 'open', NULL, 'delivery',
                        NULL, 1, ?2, ?2
                    )",
                    params!["z".repeat(64), ts],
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
                        'as_xr', 'wi_xr', ?1, 'dispatched', 1, 'pending',
                        NULL, NULL, 0, NULL, ?2,
                        NULL, NULL, 1
                    )",
                    params![inst_json, ts],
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
                        'rsv_xr', 'as_xr', 'device-a', 1,
                        'device-b', ?1, ?2,
                        ?3, 'prepared', NULL, NULL, NULL,
                        NULL, 1, ?4
                    )",
                    params![inst_json, scope_json, fp_rsv, ts],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO execution_requests(
                        owner_device_id, reservation_id, coordinator_epoch, assignment_id,
                        agent_instance_json, resource_scope_json, request_fingerprint, state,
                        claim_id, execution_epoch, claim_revision, denial_code, received_at,
                        revision
                    ) VALUES (
                        'device-a', 'rsv_xr', 1, 'as_xr_other',
                        ?1, ?2, ?3, 'denied',
                        NULL, NULL, NULL, 'denied', ?4,
                        1
                    )",
                    params![inst_json, scope_json, fp_other, ts],
                )
                .unwrap();
        }

        let converged = store.recover("device-a").unwrap();
        assert!(converged >= 8);

        // 1. unconfirmed 断言
        assert_eq!(
            store
                .execution_reservation("rsv_unconf")
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Unknown
        );
        assert_eq!(
            store
                .execution_request("device-a", "rsv_unconf")
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Unknown
        );
        assert_eq!(
            store.assignment("as_unconf").unwrap().unwrap().state,
            AssignmentState::Running
        );
        let wi_unconf = store.work_item("wi_unconf").unwrap().unwrap();
        assert_eq!(wi_unconf.waiting_on, WaitingOn::Person);
        assert_eq!(wi_unconf.attention, Some(Attention::Blocked));

        // 2. positive baseline 断言
        let rsv_ok = store.execution_reservation("rsv_ok").unwrap().unwrap();
        assert_eq!(rsv_ok.state, ReservationState::Released);
        assert_eq!(rsv_ok.claim_revision, Some(3));
        let req_ok = store
            .execution_request("device-a", "rsv_ok")
            .unwrap()
            .unwrap();
        assert_eq!(req_ok.state, ReservationState::Released);
        assert_eq!(req_ok.claim_revision, Some(3));
        let as_ok = store.assignment("as_ok").unwrap().unwrap();
        assert_eq!(as_ok.state, AssignmentState::Ended);
        assert_eq!(as_ok.end_reason, Some(AssignmentEndReason::Completed));
        let wi_ok = store.work_item("wi_ok").unwrap().unwrap();
        assert_eq!(wi_ok.waiting_on, WaitingOn::Person);
        assert_eq!(wi_ok.attention, Some(Attention::Review));

        // 3. assignment 多重 Claim 断言
        assert_eq!(
            store.assignment("as_dup_as").unwrap().unwrap().state,
            AssignmentState::Running
        );

        // 4. 错位 request/reservation 交叉引用断言
        assert_eq!(
            store
                .execution_reservation("rsv_xr")
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Unknown
        );
        assert_eq!(
            store.assignment("as_xr").unwrap().unwrap().state,
            AssignmentState::Pending
        );

        assert_eq!(store.recover("device-a").unwrap(), 0);
    }

    #[test]
    fn recover_rejects_request_reservation_cross_settle_when_execution_device_id_mismatches() {
        let (_dir, mut store) = super::store_dispatch::tests::store();
        let now = Utc::now();
        let ts = format_timestamp(now);
        seed_mandate(&mut store, "mnd_exec_dev_mismatch", &ts);

        let inst = crate::coordination::model::AgentInstanceKey {
            device_id: "device-b".into(),
            pane_id: "pane-exec-dev".into(),
            agent_id: "claude-code".into(),
            generation: "68:1".into(),
            native_session_id: None,
        };
        let scope =
            crate::coordination::execution::ResourceScope::new(["/work/repo".to_string()]).unwrap();
        let inst_json = to_json(&inst).unwrap();
        let scope_json = to_json(&scope).unwrap();

        // 情形 1：prepared reservation（execution_device_id = device-c）与 denied request（agent_instance.device_id = device-b）
        // 其余全部字段完全一致（含 request_fingerprint），reservation 不得按 denied 收口，必须标 unknown。
        let fp_1 = crate::coordination::execution::request_fingerprint(
            "as_ed_1", "device-a", 1, "device-b", &inst, &scope,
        );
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
                    'wi_ed_1', 'device-a', 1, NULL, NULL,
                    'managed', 'prj_fix', NULL, '执行设备失配预留', ?1, '[]',
                    NULL, 'mnd_exec_dev_mismatch', '[]', '[]',
                    '[]', NULL, 'open', NULL, 'delivery',
                    NULL, 1, ?2, ?2
                )",
                params!["e".repeat(64), ts],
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
                    'as_ed_1', 'wi_ed_1', ?1, 'dispatched', 1, 'pending',
                    NULL, NULL, 0, NULL, ?2,
                    NULL, NULL, 1
                )",
                params![inst_json, ts],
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
                    'rsv_ed_1', 'as_ed_1', 'device-a', 1,
                    'device-c', ?1, ?2,
                    ?3, 'prepared', NULL, NULL, NULL,
                    NULL, 1, ?4
                )",
                params![inst_json, scope_json, fp_1, ts],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO execution_requests(
                    owner_device_id, reservation_id, coordinator_epoch, assignment_id,
                    agent_instance_json, resource_scope_json, request_fingerprint, state,
                    claim_id, execution_epoch, claim_revision, denial_code, received_at,
                    revision
                ) VALUES (
                    'device-a', 'rsv_ed_1', 1, 'as_ed_1',
                    ?1, ?2, ?3, 'denied',
                    NULL, NULL, NULL, 'denied', ?4,
                    1
                )",
                params![inst_json, scope_json, fp_1, ts],
            )
            .unwrap();

        // 情形 2：prepared request（agent_instance.device_id = device-b）与 denied reservation（execution_device_id = device-c）
        // 其余全部字段完全一致，request 不得按 denied 收口，必须标 unknown。
        let fp_2 = crate::coordination::execution::request_fingerprint(
            "as_ed_2", "device-a", 1, "device-b", &inst, &scope,
        );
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
                    'wi_ed_2', 'device-a', 1, NULL, NULL,
                    'managed', 'prj_fix', NULL, '执行设备失配请求', ?1, '[]',
                    NULL, 'mnd_exec_dev_mismatch', '[]', '[]',
                    '[]', NULL, 'open', NULL, 'delivery',
                    NULL, 1, ?2, ?2
                )",
                params!["f".repeat(64), ts],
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
                    'as_ed_2', 'wi_ed_2', ?1, 'dispatched', 1, 'pending',
                    NULL, NULL, 0, NULL, ?2,
                    NULL, NULL, 1
                )",
                params![inst_json, ts],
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
                    'rsv_ed_2', 'as_ed_2', 'device-a', 1,
                    'device-c', ?1, ?2,
                    ?3, 'denied', NULL, NULL, NULL,
                    'denied', 1, ?4
                )",
                params![inst_json, scope_json, fp_2, ts],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO execution_requests(
                    owner_device_id, reservation_id, coordinator_epoch, assignment_id,
                    agent_instance_json, resource_scope_json, request_fingerprint, state,
                    claim_id, execution_epoch, claim_revision, denial_code, received_at,
                    revision
                ) VALUES (
                    'device-a', 'rsv_ed_2', 1, 'as_ed_2',
                    ?1, ?2, ?3, 'prepared',
                    NULL, NULL, NULL, NULL, ?4,
                    1
                )",
                params![inst_json, scope_json, fp_2, ts],
            )
            .unwrap();

        let rsv1_before = store.execution_reservation("rsv_ed_1").unwrap().unwrap();
        let req1_before = store
            .execution_request("device-a", "rsv_ed_1")
            .unwrap()
            .unwrap();
        assert!(
            !request_matches_reservation_identity(&req1_before, &rsv1_before),
            "execution_device_id 与 request.agent_instance.device_id 失配时身份校验必须返回 false"
        );

        let converged = store.recover("device-a").unwrap();
        assert!(converged >= 2);
        assert_eq!(
            store
                .execution_reservation("rsv_ed_1")
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Unknown,
            "execution_device_id 失配时不得借 denied request 收口 reservation"
        );
        assert_eq!(
            store.assignment("as_ed_1").unwrap().unwrap().state,
            AssignmentState::Pending
        );
        assert_eq!(
            store
                .execution_request("device-a", "rsv_ed_2")
                .unwrap()
                .unwrap()
                .state,
            ReservationState::Unknown,
            "execution_device_id 失配时不得借 denied reservation 收口 request"
        );
        assert_eq!(store.recover("device-a").unwrap(), 0);
    }
}
