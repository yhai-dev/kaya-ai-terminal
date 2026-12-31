use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_OUTBOX_EFFECTS_PER_EVENT: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxKind {
    ChatReply,
    Notification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxState {
    Pending,
    Executing,
    Done,
    Ambiguous,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxInput {
    pub kind: OutboxKind,
    pub payload_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxEffect {
    pub effect_id: String,
    pub trigger_id: String,
    pub kind: OutboxKind,
    pub payload_ref: String,
    pub state: OutboxState,
    pub attempt: u32,
    pub work_revision: u64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionOutboxKind {
    ExecutionReserve,
    TerminalWrite,
    RuntimeConfig,
}

impl ExecutionOutboxKind {
    pub fn is_actual_write(self) -> bool {
        self != Self::ExecutionReserve
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionOutboxEffect {
    pub effect_id: String,
    pub kind: ExecutionOutboxKind,
    pub work_item_id: String,
    pub assignment_id: Option<String>,
    pub reservation_id: Option<String>,
    pub owner_device_id: String,
    pub coordinator_epoch: u64,
    pub execution_device_id: Option<String>,
    pub execution_epoch: Option<u64>,
    pub claim_id: Option<String>,
    pub claim_revision: Option<u64>,
    pub mandate_revision: Option<u64>,
    /// WorkItem revision，不是全局事件计数；停止与改派必须使它失效。
    pub work_revision: u64,
    pub payload_ref: String,
    pub dependency_fingerprint: Option<String>,
    pub state: OutboxState,
    pub attempt: u32,
    pub not_before: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionGateCheckpoint {
    QueueHead,
    PaneBound,
    BodyWrite,
    SubmitWrite,
}

/// OS / 授权事实由调用方在每个检查点重新采集；SQLite 只复核工作许可。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionGateFacts {
    pub coding_enabled: bool,
    pub tab_grant_valid: bool,
    pub capabilities_valid: bool,
    pub target_alive: bool,
    pub target_generation: Option<String>,
}
