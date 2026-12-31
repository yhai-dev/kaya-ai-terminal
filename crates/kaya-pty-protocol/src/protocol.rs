use crate::osc7501::{AgyWireQuery, AgyWireStatus};
use crate::types::{
    HostErrorCode, HostId, HostRole, HostSessionId, PaneId, ScrollbackFenceInfo, ScrollbackOffset,
    ScrollbackRangeChunk, SessionSummary,
};
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlRequest {
    Hello {
        client_version: String,
        protocol_min: u32,
        protocol_max: u32,
        auth_token: String,
    },
    CreateSession {
        pane_id: PaneId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_session_id: Option<HostSessionId>,
        shell: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
        #[serde(default)]
        zdotdir_path: Option<String>,
        cols: u16,
        rows: u16,
        #[serde(default = "default_true")]
        scrollback_enabled: bool,
    },
    AttachBackend {
        pane_id: PaneId,
    },
    AttachUi {
        host_session_id: HostSessionId,
        cols: u16,
        rows: u16,
    },
    DetachUi {
        host_session_id: HostSessionId,
    },
    WriteInput {
        host_session_id: HostSessionId,
        request_id: u64,
        data: Vec<u8>,
    },
    Resize {
        host_session_id: HostSessionId,
        cols: u16,
        rows: u16,
    },
    SetScrollbackPersistence {
        host_session_id: HostSessionId,
        enabled: bool,
    },
    QueryScrollbackFence {
        host_session_id: HostSessionId,
    },
    ReadScrollbackRange {
        pane_id: PaneId,
        baseline_monotonic_offset: u64,
        max_bytes: usize,
    },
    DeleteScrollback {
        pane_id: PaneId,
    },
    CloseSession {
        host_session_id: HostSessionId,
    },
    FlowCredit {
        host_session_id: HostSessionId,
        frames: u32,
        bytes: u64,
    },
    DetachClient,
    ShutdownAll {
        timeout_ms: u64,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlResponse {
    HelloAck {
        host_id: HostId,
        protocol_version: u32,
        binary_version: String,
        binary_sha256: String,
        role: HostRole,
        #[serde(default)]
        sessions: Vec<SessionSummary>,
    },
    CreateSessionAck {
        host_session_id: HostSessionId,
        #[serde(default)]
        shell_pid: Option<u32>,
        #[serde(default)]
        offset: ScrollbackOffset,
    },
    AttachBackendAck {
        host_session_id: HostSessionId,
        #[serde(default)]
        shell_pid: Option<u32>,
        cols: u16,
        rows: u16,
        #[serde(default)]
        screen_text_seed: String,
        #[serde(default)]
        has_alt_screen: bool,
        #[serde(default)]
        offset: ScrollbackOffset,
        #[serde(default)]
        agy_status: Option<AgyWireStatus>,
    },
    AttachUiAck {
        host_session_id: HostSessionId,
        snapshot_seq: u64,
        #[serde(default)]
        primary_scrollback_tail: Vec<u8>,
        #[serde(default)]
        vt_state_snapshot: Vec<u8>,
        #[serde(default)]
        agy_status: Option<AgyWireStatus>,
    },
    ScrollbackFenceAck {
        fence: ScrollbackFenceInfo,
    },
    ScrollbackRangeAck {
        chunk: ScrollbackRangeChunk,
    },
    Ok,
    ShutdownAck {
        closed_sessions: u32,
    },
    Error {
        code: HostErrorCode,
        message: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HostEvent {
    OutputChunk {
        host_session_id: HostSessionId,
        host_seq: u64,
        data: Vec<u8>,
        #[serde(default)]
        offset: ScrollbackOffset,
    },
    AgyStatus {
        host_session_id: HostSessionId,
        status: AgyWireStatus,
    },
    AgyQuery {
        host_session_id: HostSessionId,
        query: AgyWireQuery,
    },
    SessionExited {
        host_session_id: HostSessionId,
        pane_id: PaneId,
        #[serde(default)]
        exit_code: Option<i32>,
    },
    #[serde(other)]
    Unknown,
}
