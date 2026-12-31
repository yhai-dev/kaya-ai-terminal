//! 旧诊断回执的兼容数据类型；不再执行独立模型调用。
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchdogRequest {
    pub assignment_id: String,
    pub expected_assignment_revision: u64,
    pub generation: String,
    pub stall_epoch: u64,
    pub policy_version: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchdogAction {
    ContinueObserving,
    NeedsEvidence,
    NeedsPerson,
    SuggestStop,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchdogSuggestion {
    pub action: WatchdogAction,
    pub reason_code: String,
    pub summary: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchdogReceipt {
    pub request: WatchdogRequest,
    pub state: String,
    pub result_code: String,
    pub suggestion: Option<WatchdogSuggestion>,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchdogReservation {
    pub receipt: WatchdogReceipt,
    pub execute: bool,
}
