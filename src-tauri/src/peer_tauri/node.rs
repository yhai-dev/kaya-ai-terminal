//! B 端执行器（v2 节点模式）。
//!
//! 职责：
//! - 使用按 `from_device_id` 隔离的有界任务池（每设备 8 / 全局 32）处理入站 `ReadRequest` /
//!   `WriteRequest` / `GrantSync::Decision`，绝不在 `dispatch_join` 读循环内联 `await` 重操作；
//! - 严格按 `peers.json` v2 独立准入（不再捆绑 B 端 `coding_mode`），硬守 AGY 排除、
//!   `PaneWriteDomain`、双采样与 `SUBMIT_KEY_DELAY` + 写后校验闭环；
//! - `ReadRequest(Report)` 严格只读 `(pane_id, generation)` 滚动日志基线之后的新增字节；
//! - `MenuAnswer` 先做只读 `verify` 与全量写前门禁，仅在紧邻 `write_all` 前原子 `consume` 票据。

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex as FastMutex;
use tauri::{AppHandle, Runtime};

use kaya_core::agents::catalog::{load_catalog, Catalog, ANTIGRAVITY_CLI_ID};
use kaya_core::agents::instance::input_instance_for_fd;
use kaya_core::agents::observation::AUTOMATIC_CONTINUATION_PAUSED;
use kaya_core::agents::running::{foreground_agent_outcome, DetectOutcome};
use kaya_core::agents::state_projection::AgentStateProjection;
use kaya_core::agents::state_registry::{entry_snapshot, AgentRunState, AgentStateRegistry};
use kaya_core::history::io::is_valid_tab_id;
use kaya_core::llm::scrub::{scrub_text, ScrubLevel};
use kaya_core::llm::tools::terminal_write::{
    WriteDedupStore, DEFAULT_MAX_WRITES_PER_MIN, DUP_WINDOW, MAX_TEXT_BYTES, SUBMIT_KEY_DELAY,
    VERIFY_DELAY,
};
use kaya_core::pty::history::TerminalHistoryStore;
use kaya_core::pty::interaction_watch::OBSERVATION_TAIL_LINES;
use kaya_core::pty::pane_writer::PaneWriteDomain;
use kaya_core::pty::status_sink::AgentStatusSink;
use kaya_core::pty::writer_store::{
    check_write_budget, record_write, AutomaticWriteCheck, TerminalWriterStore,
};
use kaya_core::pty::TerminalHistoryEntry;
use kaya_core::remote::peer_access::{
    access_mode_for, is_peer_control_allowed, load_peer_access_with_stamp,
    peer_access_stamp_matches, PeerAccessConfig, PeerAccessStamp,
};
use kaya_core::remote::peer_agent_access::{
    screen_fingerprint, waiting_tickets, PendingPeerRequests, QueuedRemoteInput,
    RemoteAgentRegistry,
};
use kaya_core::remote::peer_event_stream::PeerEventStreams;
use kaya_core::remote::peer_protocol::{
    is_valid_peer_generation, is_valid_peer_id, PeerAccessMode, PeerErrorCode, PeerFrameV2,
    PeerGrantAction, PeerGrantResolution, PeerGrantSync, PeerReadOp, PeerReadReply,
    PeerReadRequest, PeerReadResult, PeerStateProjection, PeerWriteOp, PeerWriteReply,
    PeerWriteRequest, PeerWriteResult, PEER_PREVIEW_MAX_BYTES, PEER_REPORT_DEFAULT_KB,
    PEER_REPORT_EMPTY_HINT, PEER_REPORT_MAX_BYTES, PEER_WRITE_TEXT_MAX_BYTES,
};
use kaya_core::remote::peer_registry::PeerRegistry;
use kaya_core::remote::peer_sender::{
    sanitize_peer_output, sanitize_peer_report, sanitize_peer_text, with_agent_event_for_tab,
    PeerSender,
};

use super::epoch_table::BoundedEpochTable;
use super::grants::{
    broadcast_expired_pending_with_outbox, emit_local_grant_requested, emit_local_grant_resolved,
    respond_on_executor_bound, PendingGrantLease, RemoteGrantManager, TerminalGrantOutboxCtx,
};

pub const MAX_INFLIGHT_PER_DEVICE: usize = 8;
pub const MAX_INFLIGHT_GLOBAL: usize = 32;
pub const WRITE_RECEIPT_LIMIT: usize = 512;
pub(crate) const WRITE_RECEIPT_DEVICE_EPOCH_LIMIT: usize = 1024;
pub const WRITE_RECEIPT_TTL: Duration = Duration::from_secs(300);
pub const MAX_RECEIPT_WAITERS_PER_KEY: usize = 4;

/// 按发送设备隔离的有界异步执行槽（同步尝试分配，零阻塞读循环）。
#[derive(Debug, Default)]
struct PoolCounts {
    global: usize,
    per_device: HashMap<String, usize>,
}

#[derive(Clone, Default)]
pub struct BoundedPeerExecutor {
    counts: Arc<FastMutex<PoolCounts>>,
}

pub struct WorkerPermit {
    counts: Arc<FastMutex<PoolCounts>>,
    device_id: String,
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        let mut g = self.counts.lock();
        g.global = g.global.saturating_sub(1);
        if let Some(c) = g.per_device.get_mut(&self.device_id) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                g.per_device.remove(&self.device_id);
            }
        }
    }
}

impl BoundedPeerExecutor {
    pub fn try_acquire(&self, device_id: &str) -> Result<WorkerPermit, ()> {
        let mut g = self.counts.lock();
        let dev_count = g.per_device.get(device_id).copied().unwrap_or(0);
        if g.global >= MAX_INFLIGHT_GLOBAL || dev_count >= MAX_INFLIGHT_PER_DEVICE {
            return Err(());
        }
        g.global += 1;
        *g.per_device.entry(device_id.to_owned()).or_insert(0) += 1;
        Ok(WorkerPermit {
            counts: self.counts.clone(),
            device_id: device_id.to_owned(),
        })
    }

    #[cfg(test)]
    pub fn inflight_global(&self) -> usize {
        self.counts.lock().global
    }
}

pub(crate) type StateProjectionObserver = Arc<dyn Fn() -> Vec<AgentStateProjection> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WriteReceiptKey {
    source_device_id: String,
    connection_epoch: u64,
    request_id: String,
}

#[derive(Debug)]
enum WriteReceiptEntry {
    InFlight {
        waiters: Vec<tokio::sync::oneshot::Sender<PeerWriteResult>>,
    },
    Completed {
        result: PeerWriteResult,
        completed_at: Instant,
    },
}

#[derive(Debug)]
enum WriteReceiptBegin {
    Acquired,
    StaleEpoch,
    CapacityFull,
    InFlightAttached(tokio::sync::oneshot::Receiver<PeerWriteResult>),
    InFlightSaturated,
    Completed(PeerWriteResult),
}

#[derive(Debug)]
struct WriteReceiptState {
    device_epochs: BoundedEpochTable,
    receipts: HashMap<WriteReceiptKey, WriteReceiptEntry>,
}

impl Default for WriteReceiptState {
    fn default() -> Self {
        Self {
            device_epochs: BoundedEpochTable::new(WRITE_RECEIPT_DEVICE_EPOCH_LIMIT),
            receipts: HashMap::new(),
        }
    }
}

/// 按 `(source_device_id, connection_epoch, request_id)` 隔离的有界幂等写回执缓存（含在途态与 TTL），
/// 并携带当前装配绑定的 `SessionRevocationTicket`（保持 `NodeExecDeps` 结构字面量零破坏）。
#[derive(Clone)]
pub(crate) struct WriteReceiptCache {
    inner: Arc<FastMutex<WriteReceiptState>>,
    session_ticket: Arc<super::bridge::SessionRevocationTicket>,
}

impl Default for WriteReceiptCache {
    fn default() -> Self {
        Self {
            inner: Arc::new(FastMutex::new(WriteReceiptState::default())),
            session_ticket: Arc::new(super::bridge::SessionRevocationTicket::always_live()),
        }
    }
}

impl WriteReceiptCache {
    pub(crate) fn with_session_ticket(
        &self,
        session_ticket: Arc<super::bridge::SessionRevocationTicket>,
    ) -> Self {
        Self {
            inner: self.inner.clone(),
            session_ticket,
        }
    }

    pub(crate) fn is_session_live(&self) -> bool {
        self.session_ticket.is_live()
    }

    pub(crate) fn session_ticket(&self) -> &Arc<super::bridge::SessionRevocationTicket> {
        &self.session_ticket
    }
    fn current_epoch_locked(state: &WriteReceiptState, device_id: &str) -> u64 {
        state.device_epochs.get(device_id)
    }

    pub fn current_epoch(&self, device_id: &str) -> u64 {
        let g = self.inner.lock();
        Self::current_epoch_locked(&g, device_id)
    }

    pub fn bump_device_epoch(&self, device_id: &str) -> u64 {
        let mut g = self.inner.lock();
        let now = Instant::now();
        Self::prune_locked(&mut g, now);
        let active_devs: Vec<String> = g
            .receipts
            .keys()
            .map(|k| k.source_device_id.clone())
            .collect();
        let epoch = g
            .device_epochs
            .bump_with_pins(device_id, active_devs.iter().map(String::as_str));
        Self::prune_locked(&mut g, now);
        epoch
    }

    pub fn bump_all_epochs_and_clear_receipts(&self) {
        let cleared = {
            let mut g = self.inner.lock();
            g.device_epochs.bump_all_and_clear();
            std::mem::take(&mut g.receipts)
        };
        // 释放锁后再 drop 旧在途等待者，使对端感知 RecvError -> Ambiguous（或流失效静默收敛）。
        drop(cleared);
    }

    fn prune_locked(state: &mut WriteReceiptState, now: Instant) {
        let device_epochs = &state.device_epochs;
        state.receipts.retain(|k, v| match v {
            WriteReceiptEntry::InFlight { .. } => true,
            WriteReceiptEntry::Completed { completed_at, .. } => {
                let cur_epoch = device_epochs.get(&k.source_device_id);
                k.connection_epoch >= cur_epoch
                    && now.saturating_duration_since(*completed_at) < WRITE_RECEIPT_TTL
            }
        });
    }

    fn begin(
        &self,
        source_device_id: &str,
        connection_epoch: u64,
        request_id: &str,
    ) -> WriteReceiptBegin {
        let mut g = self.inner.lock();
        let now = Instant::now();
        Self::prune_locked(&mut g, now);
        if connection_epoch < Self::current_epoch_locked(&g, source_device_id) {
            return WriteReceiptBegin::StaleEpoch;
        }
        let key = WriteReceiptKey {
            source_device_id: source_device_id.to_owned(),
            connection_epoch,
            request_id: request_id.to_owned(),
        };
        if let Some(existing) = g.receipts.get_mut(&key) {
            return match existing {
                WriteReceiptEntry::InFlight { waiters } => {
                    if waiters.len() >= MAX_RECEIPT_WAITERS_PER_KEY {
                        WriteReceiptBegin::InFlightSaturated
                    } else {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        waiters.push(tx);
                        WriteReceiptBegin::InFlightAttached(rx)
                    }
                }
                WriteReceiptEntry::Completed { result, .. } => {
                    WriteReceiptBegin::Completed(result.clone())
                }
            };
        }
        // 严禁淘汰未过期的同纪元 Completed 回执（防重放同一 request_id 二次写 PTY）：
        // 清理过期与旧纪元条目后若仍满载，新 request_id 从未被受理，直接 fail-closed 回 Busy。
        if g.receipts.len() >= WRITE_RECEIPT_LIMIT {
            return WriteReceiptBegin::CapacityFull;
        }
        g.receipts.insert(
            key,
            WriteReceiptEntry::InFlight {
                waiters: Vec::new(),
            },
        );
        WriteReceiptBegin::Acquired
    }

    fn remove_inflight(&self, source_device_id: &str, connection_epoch: u64, request_id: &str) {
        let waiters = {
            let mut g = self.inner.lock();
            let key = WriteReceiptKey {
                source_device_id: source_device_id.to_owned(),
                connection_epoch,
                request_id: request_id.to_owned(),
            };
            if matches!(
                g.receipts.get(&key),
                Some(WriteReceiptEntry::InFlight { .. })
            ) {
                match g.receipts.remove(&key) {
                    Some(WriteReceiptEntry::InFlight { waiters }) => waiters,
                    _ => Vec::new(),
                }
            } else {
                Vec::new()
            }
        };
        // 执行前 try_acquire 失败，已证明本 request_id 零执行，可通知挂接等待者返回 Busy。
        for tx in waiters {
            let _ = tx.send(PeerWriteResult::Err {
                code: PeerErrorCode::Busy,
            });
        }
    }

    fn complete(
        &self,
        source_device_id: &str,
        connection_epoch: u64,
        request_id: &str,
        result: PeerWriteResult,
    ) {
        let waiters = {
            let mut g = self.inner.lock();
            let now = Instant::now();
            Self::prune_locked(&mut g, now);
            let key = WriteReceiptKey {
                source_device_id: source_device_id.to_owned(),
                connection_epoch,
                request_id: request_id.to_owned(),
            };
            let current_epoch = Self::current_epoch_locked(&g, source_device_id);
            if connection_epoch < current_epoch {
                match g.receipts.remove(&key) {
                    Some(WriteReceiptEntry::InFlight { waiters }) => waiters,
                    _ => Vec::new(),
                }
            } else {
                match g.receipts.insert(
                    key,
                    WriteReceiptEntry::Completed {
                        result: result.clone(),
                        completed_at: now,
                    },
                ) {
                    Some(WriteReceiptEntry::InFlight { waiters }) => waiters,
                    _ => Vec::new(),
                }
            }
        };
        for tx in waiters {
            let _ = tx.send(result.clone());
        }
    }

    #[cfg(test)]
    pub(crate) fn seed_completed_for_test(
        &self,
        source_device_id: &str,
        connection_epoch: u64,
        request_id: &str,
        result: PeerWriteResult,
    ) {
        self.complete(source_device_id, connection_epoch, request_id, result);
    }

    #[cfg(test)]
    pub(crate) fn seed_inflight_for_test(
        &self,
        source_device_id: &str,
        connection_epoch: u64,
        request_id: &str,
    ) {
        let _ = self.begin(source_device_id, connection_epoch, request_id);
    }

    #[cfg(test)]
    pub(crate) fn remove_inflight_for_test(
        &self,
        source_device_id: &str,
        connection_epoch: u64,
        request_id: &str,
    ) {
        self.remove_inflight(source_device_id, connection_epoch, request_id);
    }

    #[cfg(test)]
    pub(crate) fn device_epoch_len(&self) -> usize {
        self.inner.lock().device_epochs.len()
    }
}

struct WriteReceiptGuard {
    cache: WriteReceiptCache,
    source_device_id: String,
    connection_epoch: u64,
    request_id: String,
    armed: bool,
}

impl WriteReceiptGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WriteReceiptGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cache.complete(
                &self.source_device_id,
                self.connection_epoch,
                &self.request_id,
                PeerWriteResult::Err {
                    code: PeerErrorCode::Ambiguous,
                },
            );
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RpcStreamBinding {
    pub stream_id: String,
    pub conn_epoch: u64,
    pub grant_device_epochs: (u64, u64),
}

#[derive(Clone)]
pub(crate) struct NodeExecDeps {
    pub self_device_id: String,
    pub access_dir: PathBuf,
    pub history: TerminalHistoryStore,
    pub writers: TerminalWriterStore,
    pub state_registry: AgentStateRegistry,
    pub write_dedup: WriteDedupStore,
    pub peer_registry: PeerRegistry,
    pub remote_agents: RemoteAgentRegistry,
    pub pending_requests: PendingPeerRequests,
    pub agent_streams: Arc<FastMutex<PeerEventStreams>>,
    pub state_observer: Option<StateProjectionObserver>,
    pub peer_sink: Option<Arc<dyn AgentStatusSink>>,
    pub access_epoch: Arc<AtomicU64>,
    pub write_receipts: WriteReceiptCache,
    pub grant_origins: Arc<FastMutex<super::bridge::GrantOriginLedger>>,
    pub early_grant_resolutions: Arc<
        FastMutex<HashMap<super::bridge::GrantIdentityKey, super::bridge::BufferedGrantResolution>>,
    >,
    pub grant_resolved_tx: tokio::sync::broadcast::Sender<super::bridge::RemoteGrantResolvedNotice>,
    pub grant_resolved_emitter: Arc<FastMutex<Option<super::GrantResolvedEmitterFn>>>,
    pub peer_frame_emitter: Arc<FastMutex<Option<super::PeerFrameEmitterFn>>>,
    #[cfg(test)]
    pub before_acquire_write_domain_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub before_write_linearize_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub before_commit_grant_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub before_create_pending_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

struct PartialRemoteInput {
    domain: Arc<PaneWriteDomain>,
    armed: bool,
}

impl Drop for PartialRemoteInput {
    fn drop(&mut self) {
        if self.armed {
            self.domain.quarantine_user_input();
        }
    }
}

/// 校验准入级别并返回 `Observe`/`Control` 权限；严格按 `peers.json` v2，不读 `coding_mode`。
fn check_access(
    cfg: &PeerAccessConfig,
    source_device_id: &str,
    agent_id: &str,
    require_control: bool,
) -> Result<PeerAccessMode, PeerErrorCode> {
    if agent_id == ANTIGRAVITY_CLI_ID {
        return Err(PeerErrorCode::OutOfScope);
    }
    if !cfg.enabled {
        return Err(PeerErrorCode::AccessDenied);
    }
    let Some(policy) = cfg.devices.get(source_device_id) else {
        return Err(PeerErrorCode::AccessDenied);
    };
    if policy.mode == PeerAccessMode::Off {
        return Err(PeerErrorCode::AccessDenied);
    }
    if !policy.agents.is_empty() && !policy.agents.iter().any(|a| a == agent_id) {
        return Err(PeerErrorCode::OutOfScope);
    }
    let mode = access_mode_for(cfg, source_device_id, agent_id);
    if mode == PeerAccessMode::Off {
        return Err(PeerErrorCode::AccessDenied);
    }
    if require_control && mode != PeerAccessMode::Control {
        return Err(PeerErrorCode::AccessDenied);
    }
    Ok(mode)
}

fn validate_target_ids(
    request_id: &str,
    pane_id: &str,
    agent_id: &str,
    generation: &str,
) -> Result<(), PeerErrorCode> {
    if !is_valid_peer_id(request_id)
        || !is_valid_tab_id(pane_id)
        || !is_valid_peer_id(agent_id)
        || !is_valid_peer_generation(generation)
    {
        return Err(PeerErrorCode::BadRequest);
    }
    if agent_id == ANTIGRAVITY_CLI_ID {
        return Err(PeerErrorCode::OutOfScope);
    }
    Ok(())
}

/// 仅凭内存注册表校验 `(pane_id, agent_id, generation)` 仍处于存活（非 Exited）态，零磁盘/OS 阻塞。
pub(crate) fn is_live_registry_instance(
    registry: &AgentStateRegistry,
    pane_id: &str,
    agent_id: &str,
    generation: &str,
) -> bool {
    entry_snapshot(registry, pane_id).is_some_and(|e| {
        e.state != AgentRunState::Exited
            && e.agent_id == agent_id
            && e.observed_instance_checked
            && e.observed_instance_generation.as_deref() == Some(generation)
    })
}

fn check_stream_binding(
    deps: &NodeExecDeps,
    device_id: &str,
    binding: Option<&RpcStreamBinding>,
) -> Result<(), PeerErrorCode> {
    if !deps.write_receipts.is_session_live() {
        return Err(PeerErrorCode::StaleInstance);
    }
    let Some(b) = binding else {
        return Ok(());
    };
    let streams = deps.agent_streams.lock();
    let peer_ok = deps
        .peer_registry
        .get(device_id)
        .is_some_and(|p| p.online && !p.incompatible_version);
    if !peer_ok
        || !streams.matches_open_stream(device_id, &b.stream_id)
        || deps.write_receipts.current_epoch(device_id) != b.conn_epoch
    {
        return Err(PeerErrorCode::StaleInstance);
    }
    Ok(())
}

/// 构造供 `RelayTransport` 异步写循环使用的无锁（不碰 `peers.lock`）发送守卫，
/// 同步核验会话撤销票据、本进程 `access_epoch`、跨进程 `PeerAccessStamp`、流绑定、对端在线及实例存活。
#[allow(clippy::too_many_arguments)]
fn make_nonblocking_live_guard(
    deps: &NodeExecDeps,
    target_device_id: &str,
    pane_id: &str,
    agent_id: &str,
    generation: &str,
    expected_access_epoch: u64,
    expected_access_stamp: PeerAccessStamp,
    stream_binding: Option<(String, u64)>,
) -> Arc<dyn Fn() -> bool + Send + Sync> {
    let access_dir = deps.access_dir.clone();
    let access_epoch = deps.access_epoch.clone();
    let peer_registry = deps.peer_registry.clone();
    let state_registry = deps.state_registry.clone();
    let agent_streams = deps.agent_streams.clone();
    let write_receipts = deps.write_receipts.clone();
    let target_device_id = target_device_id.to_owned();
    let pane_id = pane_id.to_owned();
    let agent_id = agent_id.to_owned();
    let generation = generation.to_owned();
    Arc::new(move || {
        if !write_receipts.is_session_live() {
            return false;
        }
        if access_epoch.load(Ordering::SeqCst) != expected_access_epoch {
            return false;
        }
        if !peer_access_stamp_matches(&access_dir, &expected_access_stamp) {
            return false;
        }
        // 严格锁序：agent_streams -> PeerRegistry -> WriteReceiptCache -> AgentStateRegistry
        if let Some((ref sid, conn_epoch)) = stream_binding {
            let streams = agent_streams.lock();
            if peer_registry
                .get(&target_device_id)
                .is_some_and(|p| !p.online || p.incompatible_version)
            {
                return false;
            }
            if !streams.matches_open_stream(&target_device_id, sid)
                || write_receipts.current_epoch(&target_device_id) != conn_epoch
            {
                return false;
            }
        } else if peer_registry
            .get(&target_device_id)
            .is_some_and(|p| !p.online || p.incompatible_version)
        {
            return false;
        }
        is_live_registry_instance(&state_registry, &pane_id, &agent_id, &generation)
    })
}

/// 阻塞校验 `(pane_id, agent_id, generation)` 与当前前台/注册表实例是否一致，
/// 成功时返回当前会话写入域的唯一 `owner_id`（`domain.registration_id()`）。
pub(crate) fn verify_live_instance_with_catalog(
    deps: &NodeExecDeps,
    catalog: &Catalog,
    pane_id: &str,
    agent_id: &str,
    generation: &str,
) -> Result<String, PeerErrorCode> {
    let Some((domain, _, alive, fg_fd)) = deps.writers.write_domain(pane_id) else {
        return Err(PeerErrorCode::StaleInstance);
    };
    if !alive.load(Ordering::SeqCst) {
        return Err(PeerErrorCode::StaleInstance);
    }
    if !is_live_registry_instance(&deps.state_registry, pane_id, agent_id, generation) {
        return Err(PeerErrorCode::StaleInstance);
    }
    if !matches!(
        foreground_agent_outcome(&fg_fd, catalog),
        DetectOutcome::Agent(current) if current.agent_id == agent_id
    ) || input_instance_for_fd(&fg_fd, catalog)
        .is_none_or(|identity| identity.generation() != generation)
    {
        return Err(PeerErrorCode::StaleInstance);
    }
    Ok(domain.registration_id().to_owned())
}

pub(crate) fn verify_live_instance_sync(
    deps: &NodeExecDeps,
    pane_id: &str,
    agent_id: &str,
    generation: &str,
) -> Result<String, PeerErrorCode> {
    let catalog = load_catalog();
    verify_live_instance_with_catalog(deps, &catalog, pane_id, agent_id, generation)
}

fn named_key_bytes(key: &str) -> Option<&'static [u8]> {
    Some(match key {
        "enter" => b"\r",
        "esc" => b"\x1b",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "tab" => b"\t",
        "backspace" => b"\x7f",
        _ => return None,
    })
}

fn text_has_forbidden_control_chars(text: &str) -> bool {
    text.chars()
        .any(|c| !(c == '\t' || c == '\n' || !c.is_control()))
}

pub(crate) fn normalize_input_payload(
    input: &QueuedRemoteInput,
) -> Result<(Vec<u8>, bool, String), PeerErrorCode> {
    match (&input.text, &input.key) {
        (Some(_), Some(_)) => Err(PeerErrorCode::BadRequest),
        (Some(raw_text), None) => {
            if raw_text.len() > PEER_WRITE_TEXT_MAX_BYTES.min(MAX_TEXT_BYTES) {
                return Err(PeerErrorCode::BadRequest);
            }
            let mut body = raw_text.as_bytes().to_vec();
            let mut stripped_submit = false;
            match body.last() {
                Some(&b'\n') => {
                    body.pop();
                    if body.last() == Some(&b'\r') {
                        body.pop();
                    }
                    stripped_submit = true;
                }
                Some(&b'\r') => {
                    body.pop();
                    stripped_submit = true;
                }
                _ => {}
            }
            let body_str = std::str::from_utf8(&body).map_err(|_| PeerErrorCode::BadRequest)?;
            if text_has_forbidden_control_chars(body_str) {
                return Err(PeerErrorCode::BadRequest);
            }
            let submit = input.submit || stripped_submit;
            if body.is_empty() && !submit {
                return Err(PeerErrorCode::BadRequest);
            }
            let preview_raw = if submit {
                format!("{body_str} [Enter]")
            } else {
                body_str.to_owned()
            };
            Ok((body, submit, preview_raw))
        }
        (None, Some(k)) => {
            let bytes = named_key_bytes(k).ok_or(PeerErrorCode::BadRequest)?;
            Ok((bytes.to_vec(), false, format!("[key:{k}]")))
        }
        (None, None) => Err(PeerErrorCode::BadRequest),
    }
}

fn format_grant_preview(raw_preview: &str) -> String {
    let scrubbed = scrub_text(raw_preview, ScrubLevel::Strict).text;
    let single = sanitize_peer_text(&scrubbed);
    let mut out = String::new();
    for ch in single.chars() {
        let out_ch = if ch.is_control() { ' ' } else { ch };
        if out.len() + out_ch.len_utf8() > PEER_PREVIEW_MAX_BYTES {
            break;
        }
        out.push(out_ch);
    }
    out
}

fn live_screen_text(history: &TerminalHistoryStore, tab_id: &str) -> Option<String> {
    let entry: Arc<std::sync::Mutex<TerminalHistoryEntry>> =
        kaya_core::pty::get_history_entry(history, tab_id)?;
    let grid = {
        let e = entry.lock().unwrap_or_else(|p| p.into_inner());
        e.live_grid_handle()
    }?;
    let screen = grid.lock().snapshot().text;
    Some(screen)
}

fn screen_shows_pending_input(history: &TerminalHistoryStore, tab_id: &str, text: &str) -> bool {
    let head: String = text.trim().chars().take(32).collect();
    if head.is_empty() {
        return false;
    }
    let Some(screen) = live_screen_text(history, tab_id) else {
        return false;
    };
    screen
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .is_some_and(|l| l.contains(head.as_str()))
}

fn verify_foreground_sync(
    fg_fd: &kaya_core::pty::writer_store::FgDetectFd,
    catalog: &Catalog,
    agent_id: &str,
    generation: &str,
) -> Result<(), PeerErrorCode> {
    if !matches!(
        foreground_agent_outcome(fg_fd, catalog),
        DetectOutcome::Agent(current) if current.agent_id == agent_id
    ) || input_instance_for_fd(fg_fd, catalog)
        .is_none_or(|identity| identity.generation() != generation)
    {
        return Err(PeerErrorCode::StaleInstance);
    }
    Ok(())
}

/// B 端同步受控 PTY 写入（支持已授权即时写入与授权通过后的补写）；
/// 强制双采样、写域、`SUBMIT_KEY_DELAY`、写后读屏补发 `\r`、共享每 pane 速率上限及 60s 去重告警。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_input_sync(
    deps: &NodeExecDeps,
    grants: &RemoteGrantManager,
    source_device_id: &str,
    pane_id: &str,
    agent_id: &str,
    generation: &str,
    input: QueuedRemoteInput,
    require_existing_grant: bool,
) -> Result<Option<String>, PeerErrorCode> {
    execute_input_sync_with_stream_and_lease(
        deps,
        grants,
        source_device_id,
        pane_id,
        agent_id,
        generation,
        input,
        require_existing_grant,
        None,
        None,
        None::<fn() -> Result<(), PeerErrorCode>>,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_input_sync_with_stream_and_lease<F>(
    deps: &NodeExecDeps,
    grants: &RemoteGrantManager,
    source_device_id: &str,
    pane_id: &str,
    agent_id: &str,
    generation: &str,
    input: QueuedRemoteInput,
    require_existing_grant: bool,
    lease: Option<&PendingGrantLease>,
    stream_binding: Option<&RpcStreamBinding>,
    post_write_commit: Option<F>,
) -> Result<Option<String>, PeerErrorCode>
where
    F: FnOnce() -> Result<(), PeerErrorCode>,
{
    check_stream_binding(deps, source_device_id, stream_binding)?;
    let (cfg, _initial_stamp) =
        load_peer_access_with_stamp(&deps.access_dir).map_err(|_| PeerErrorCode::AccessDenied)?;
    check_access(&cfg, source_device_id, agent_id, true)?;
    if let Some(pending_lease) = lease {
        if !grants.is_pending_lease_valid_with_deps(deps, pending_lease) {
            return Err(PeerErrorCode::AccessDenied);
        }
    } else if require_existing_grant
        && !grants.is_granted(source_device_id, pane_id, agent_id, generation)
    {
        return Err(PeerErrorCode::AccessDenied);
    }

    let (body, submit, dedup_key_text) = normalize_input_payload(&input)?;
    let body_text = std::str::from_utf8(&body)
        .map_err(|_| PeerErrorCode::BadRequest)?
        .to_owned();

    let catalog = load_catalog();
    if !catalog.supports_programmatic_input(agent_id) {
        return Err(PeerErrorCode::OutOfScope);
    }

    let Some((domain, writer, alive, fg_fd)) = deps.writers.write_domain(pane_id) else {
        return Err(PeerErrorCode::StaleInstance);
    };
    if !alive.load(Ordering::SeqCst) {
        return Err(PeerErrorCode::StaleInstance);
    }
    if !check_write_budget(&deps.writers, pane_id, DEFAULT_MAX_WRITES_PER_MIN) {
        return Err(PeerErrorCode::Busy);
    }

    #[cfg(test)]
    if let Some(ref hook) = deps.before_acquire_write_domain_hook {
        hook();
    }

    let _pane_guard = domain
        .acquire_until(
            std::time::Instant::now() + crate::interaction_watch_tauri::WRITE_DOMAIN_WAIT,
        )
        .map_err(|_| PeerErrorCode::Busy)?;
    let mut w = writer.lock();

    let recheck =
        || -> Result<(Option<AutomaticWriteCheck>, PeerAccessStamp, u64), PeerErrorCode> {
            if !alive.load(Ordering::SeqCst) {
                return Err(PeerErrorCode::StaleInstance);
            }
            check_stream_binding(deps, source_device_id, stream_binding)?;
            let local_access_epoch = deps.access_epoch.load(Ordering::SeqCst);
            let (latest_cfg, access_stamp) = load_peer_access_with_stamp(&deps.access_dir)
                .map_err(|_| PeerErrorCode::AccessDenied)?;
            check_access(&latest_cfg, source_device_id, agent_id, true)?;
            if let Some(pending_lease) = lease {
                if !grants.is_pending_lease_valid_with_deps(deps, pending_lease) {
                    return Err(PeerErrorCode::AccessDenied);
                }
            } else if require_existing_grant
                && !grants.is_granted(source_device_id, pane_id, agent_id, generation)
            {
                return Err(PeerErrorCode::AccessDenied);
            }
            if !is_live_registry_instance(&deps.state_registry, pane_id, agent_id, generation) {
                return Err(PeerErrorCode::StaleInstance);
            }
            let cont = deps
                .writers
                .automatic_continuation_check(pane_id, generation, &domain, agent_id)
                .map_err(|e| {
                    if e == AUTOMATIC_CONTINUATION_PAUSED {
                        PeerErrorCode::Busy
                    } else {
                        PeerErrorCode::StaleInstance
                    }
                })?;
            if cont.as_ref().is_some_and(|c| !c.is_current()) {
                return Err(PeerErrorCode::Busy);
            }
            verify_foreground_sync(&fg_fd, &catalog, agent_id, generation)?;
            if !deps
                .writers
                .matches_current_writer(pane_id, &domain, &writer)
            {
                return Err(PeerErrorCode::StaleInstance);
            }
            Ok((cont, access_stamp, local_access_epoch))
        };

    let (cont1, stamp1, epoch1) = recheck()?;
    if !check_write_budget(&deps.writers, pane_id, DEFAULT_MAX_WRITES_PER_MIN) {
        return Err(PeerErrorCode::Busy);
    }

    // 只读预检 60s 去重告警；绝不在写前提前插入，避免被拒绝的写入污染去重表。
    let duplicate_warning = {
        let map = deps.write_dedup.lock().unwrap_or_else(|p| p.into_inner());
        let key = (pane_id.to_owned(), format!("peer:{source_device_id}"));
        let now = std::time::Instant::now();
        let dup = map.get(&key).is_some_and(|(prev, at)| {
            prev == &dedup_key_text && now.duration_since(*at) < DUP_WINDOW
        });
        dup.then(|| "duplicate input within 60s".to_owned())
    };
    let record_dedup = || {
        let mut map = deps.write_dedup.lock().unwrap_or_else(|p| p.into_inner());
        let key = (pane_id.to_owned(), format!("peer:{source_device_id}"));
        map.insert(key, (dedup_key_text.clone(), std::time::Instant::now()));
    };

    let retire_tickets = || {
        waiting_tickets()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retire_for_input(pane_id, Some(generation));
    };

    // 声明在 `_pane_guard` 之后：若任一写后步骤（含 `post_write_commit`）失败未解除 `armed`，
    // Rust 逆序 drop 保证先调用 `domain.quarantine_user_input()` 再释放 `_pane_guard`，
    // 排队的本地用户 Enter 绝不可能趁机插入并提交残留远端正文。
    let mut partial = PartialRemoteInput {
        domain: domain.clone(),
        armed: false,
    };

    let fail_ambiguous = || -> PeerErrorCode {
        record_dedup();
        record_write(&deps.writers, pane_id);
        grants.revoke_grant(source_device_id, pane_id, agent_id, generation);
        PeerErrorCode::Ambiguous
    };

    let linearize_write_step = |cont: &Option<AutomaticWriteCheck>,
                                access_stamp: &PeerAccessStamp,
                                expected_local_epoch: u64,
                                mark_lease_started: bool|
     -> Result<(), PeerErrorCode> {
        #[cfg(test)]
        if let Some(ref hook) = deps.before_write_linearize_hook {
            hook();
        }
        // 严格锁序：PaneWriteGuard -> SharedWriter -> agent_streams -> PeerRegistry
        // -> WriteReceiptCache -> AgentStateRegistry -> RemoteGrantManager.state -> waiting_tickets
        let streams = deps.agent_streams.lock();
        if !deps.write_receipts.is_session_live() {
            return Err(PeerErrorCode::StaleInstance);
        }
        if !alive.load(Ordering::SeqCst) {
            return Err(PeerErrorCode::StaleInstance);
        }
        let peer_entry = deps.peer_registry.get(source_device_id);
        if let Some(b) = stream_binding {
            let peer_ok = peer_entry
                .as_ref()
                .is_some_and(|p| p.online && !p.incompatible_version);
            if !peer_ok
                || !streams.matches_open_stream(source_device_id, &b.stream_id)
                || deps.write_receipts.current_epoch(source_device_id) != b.conn_epoch
            {
                return Err(PeerErrorCode::StaleInstance);
            }
        } else if let Some(pending_lease) = lease {
            if let (Some(ref sid), Some(ep)) = (&pending_lease.stream_id, pending_lease.conn_epoch)
            {
                let peer_ok = peer_entry
                    .as_ref()
                    .is_some_and(|p| p.online && !p.incompatible_version);
                if !peer_ok
                    || !streams.matches_open_stream(source_device_id, sid)
                    || deps.write_receipts.current_epoch(source_device_id) != ep
                {
                    return Err(PeerErrorCode::AccessDenied);
                }
            } else if peer_entry
                .as_ref()
                .is_some_and(|p| !p.online || p.incompatible_version)
            {
                return Err(PeerErrorCode::StaleInstance);
            }
        } else if peer_entry
            .as_ref()
            .is_some_and(|p| !p.online || p.incompatible_version)
        {
            return Err(PeerErrorCode::StaleInstance);
        }
        if deps.access_epoch.load(Ordering::SeqCst) != expected_local_epoch
            || !peer_access_stamp_matches(&deps.access_dir, access_stamp)
        {
            return Err(PeerErrorCode::AccessDenied);
        }
        if !is_live_registry_instance(&deps.state_registry, pane_id, agent_id, generation) {
            return Err(PeerErrorCode::StaleInstance);
        }
        if cont.as_ref().is_some_and(|c| !c.is_current()) {
            return Err(PeerErrorCode::Busy);
        }
        if !deps
            .writers
            .matches_current_writer(pane_id, &domain, &writer)
        {
            return Err(PeerErrorCode::StaleInstance);
        }
        if let Some(pending_lease) = lease {
            let lease_ok = if mark_lease_started {
                grants.mark_lease_write_started_if_valid_locked_only(pending_lease)
            } else {
                grants.is_pending_lease_valid(pending_lease)
            };
            if !lease_ok {
                return Err(PeerErrorCode::AccessDenied);
            }
        } else if require_existing_grant
            && !grants.is_granted(source_device_id, pane_id, agent_id, generation)
        {
            return Err(PeerErrorCode::AccessDenied);
        }
        retire_tickets();
        drop(streams);
        Ok(())
    };

    linearize_write_step(&cont1, &stamp1, epoch1, true)?;
    partial.armed = true;

    if !body.is_empty() && w.write_all(&body).and_then(|()| w.flush()).is_err() {
        return Err(fail_ambiguous());
    }
    if submit {
        if !body.is_empty() {
            std::thread::sleep(SUBMIT_KEY_DELAY);
            let (cont2, stamp2, epoch2) = match recheck() {
                Ok(v) => v,
                Err(_) => return Err(fail_ambiguous()),
            };
            if linearize_write_step(&cont2, &stamp2, epoch2, false).is_err() {
                return Err(fail_ambiguous());
            }
        }
        if w.write_all(b"\r").and_then(|()| w.flush()).is_err() {
            return Err(fail_ambiguous());
        }
    }

    // 提交意图且正文非空时，全程持原 writer 与 PaneWriteDomain 等待 VERIFY_DELAY 读屏闭环校验，
    // 仅滞留时在紧密复核与线性化临界区通过后补发一次 \r；任一步失败一律按 Ambiguous 并触发隔离与记账。
    if submit && !body_text.trim().is_empty() {
        std::thread::sleep(VERIFY_DELAY);
        if screen_shows_pending_input(&deps.history, pane_id, &body_text) {
            let (cont3, stamp3, epoch3) = match recheck() {
                Ok(v) => v,
                Err(_) => return Err(fail_ambiguous()),
            };
            if linearize_write_step(&cont3, &stamp3, epoch3, false).is_err() {
                return Err(fail_ambiguous());
            }
            if w.write_all(b"\r").and_then(|()| w.flush()).is_err() {
                return Err(fail_ambiguous());
            }
        }
    }

    // 释放 writer 锁，但继续持有 `_pane_guard` 且保持 `partial.armed == true` 直至 `post_write_commit` 完成。
    drop(w);
    record_dedup();

    if let Some(commit) = post_write_commit {
        if commit().is_err() {
            record_write(&deps.writers, pane_id);
            return Err(PeerErrorCode::Ambiguous);
        }
    }

    partial.armed = false;
    record_write(&deps.writers, pane_id);
    Ok(duplicate_warning)
}

/// 异步派发 `ReadRequest`（不阻塞读循环）。
#[cfg(test)]
pub(crate) fn dispatch_read_request(
    executor: &BoundedPeerExecutor,
    sender: Arc<dyn PeerSender>,
    deps: NodeExecDeps,
    from_device_id: String,
    req: PeerReadRequest,
) {
    dispatch_read_request_bound(executor, sender, deps, from_device_id, req, None);
}

pub(crate) fn dispatch_read_request_bound(
    executor: &BoundedPeerExecutor,
    sender: Arc<dyn PeerSender>,
    deps: NodeExecDeps,
    from_device_id: String,
    req: PeerReadRequest,
    stream_binding: Option<RpcStreamBinding>,
) {
    if !deps.write_receipts.is_session_live() {
        return;
    }

    let reply_err = |code: PeerErrorCode| {
        if !deps.write_receipts.is_session_live() {
            return;
        }
        let _ = sender.send_to_checked(
            &from_device_id,
            PeerFrameV2::ReadReply(PeerReadReply {
                request_id: req.request_id.clone(),
                result: PeerReadResult::Err { code },
            }),
            Some(deps.write_receipts.session_ticket().as_guard()),
        );
    };

    let Ok(permit) = executor.try_acquire(&from_device_id) else {
        reply_err(PeerErrorCode::Busy);
        return;
    };

    tokio::spawn(async move {
        let _permit = permit;
        if !deps.write_receipts.is_session_live() {
            return;
        }
        let (result, captured_token) =
            handle_read_request(&deps, &from_device_id, &req, stream_binding.as_ref()).await;
        if !deps.write_receipts.is_session_live() {
            return;
        }
        match (result, captured_token) {
            (ok_result @ PeerReadResult::Ok { .. }, Some((epoch_before, stamp_before))) => {
                let guard = make_nonblocking_live_guard(
                    &deps,
                    &from_device_id,
                    &req.pane_id,
                    &req.agent_id,
                    &req.generation,
                    epoch_before,
                    stamp_before.clone(),
                    stream_binding
                        .as_ref()
                        .map(|b| (b.stream_id.clone(), b.conn_epoch)),
                );
                let frame = PeerFrameV2::ReadReply(PeerReadReply {
                    request_id: req.request_id.clone(),
                    result: ok_result,
                });
                if sender
                    .send_to_checked_for_pane(
                        &from_device_id,
                        Some(&req.pane_id),
                        frame,
                        Some(guard),
                    )
                    .is_err()
                {
                    if !deps.write_receipts.is_session_live() {
                        return;
                    }
                    // 若发送前 guard 即已拒绝（权限被撤或实例已替换），尽量回传错误码而非悬置。
                    let deps_err = deps.clone();
                    let dev_err = from_device_id.clone();
                    let pane_err = req.pane_id.clone();
                    let agent_err = req.agent_id.clone();
                    let gen_err = req.generation.clone();
                    let binding_err = stream_binding.clone();
                    let err_code = tokio::task::spawn_blocking(move || {
                        if let Err(code) =
                            check_stream_binding(&deps_err, &dev_err, binding_err.as_ref())
                        {
                            return Some(code);
                        }
                        let (cfg_now, stamp_now) =
                            match load_peer_access_with_stamp(&deps_err.access_dir) {
                                Ok(v) => v,
                                Err(_) => return Some(PeerErrorCode::AccessDenied),
                            };
                        match check_access(&cfg_now, &dev_err, &agent_err, false) {
                            Err(code) => Some(code),
                            Ok(_) => match verify_live_instance_sync(
                                &deps_err, &pane_err, &agent_err, &gen_err,
                            ) {
                                Err(code) => Some(code),
                                Ok(_)
                                    if deps_err.access_epoch.load(Ordering::SeqCst)
                                        != epoch_before
                                        || stamp_now != stamp_before =>
                                {
                                    Some(PeerErrorCode::AccessDenied)
                                }
                                Ok(_) => None,
                            },
                        }
                    })
                    .await
                    .ok()
                    .flatten();
                    if !deps.write_receipts.is_session_live() {
                        return;
                    }
                    if let Some(code) = err_code {
                        let _ = sender.send_to_checked(
                            &from_device_id,
                            PeerFrameV2::ReadReply(PeerReadReply {
                                request_id: req.request_id,
                                result: PeerReadResult::Err { code },
                            }),
                            Some(deps.write_receipts.session_ticket().as_guard()),
                        );
                    }
                }
            }
            (err_result, _) => {
                if !deps.write_receipts.is_session_live() {
                    return;
                }
                let _ = sender.send_to_checked(
                    &from_device_id,
                    PeerFrameV2::ReadReply(PeerReadReply {
                        request_id: req.request_id,
                        result: err_result,
                    }),
                    Some(deps.write_receipts.session_ticket().as_guard()),
                );
            }
        }
    });
}

async fn handle_read_request(
    deps: &NodeExecDeps,
    from_device_id: &str,
    req: &PeerReadRequest,
    stream_binding: Option<&RpcStreamBinding>,
) -> (PeerReadResult, Option<(u64, PeerAccessStamp)>) {
    if let Err(code) = validate_target_ids(
        &req.request_id,
        &req.pane_id,
        &req.agent_id,
        &req.generation,
    ) {
        return (PeerReadResult::Err { code }, None);
    }
    if let Err(code) = check_stream_binding(deps, from_device_id, stream_binding) {
        return (PeerReadResult::Err { code }, None);
    }
    let epoch_before = deps.access_epoch.load(Ordering::SeqCst);
    let (cfg, stamp_before) = match load_peer_access_with_stamp(&deps.access_dir) {
        Ok(v) => v,
        Err(_) => {
            return (
                PeerReadResult::Err {
                    code: PeerErrorCode::AccessDenied,
                },
                None,
            )
        }
    };
    if let Err(code) = check_access(&cfg, from_device_id, &req.agent_id, false) {
        return (PeerReadResult::Err { code }, None);
    }

    let deps_verify = deps.clone();
    let pane = req.pane_id.clone();
    let agent = req.agent_id.clone();
    let gen = req.generation.clone();
    let verified = tokio::task::spawn_blocking(move || {
        verify_live_instance_sync(&deps_verify, &pane, &agent, &gen)
    })
    .await;
    let owner_id = match verified {
        Ok(Ok(owner_id)) => owner_id,
        Ok(Err(code)) => return (PeerReadResult::Err { code }, None),
        Err(_) => {
            return (
                PeerReadResult::Err {
                    code: PeerErrorCode::Internal,
                },
                None,
            )
        }
    };

    if !deps.write_receipts.is_session_live() {
        return (
            PeerReadResult::Err {
                code: PeerErrorCode::StaleInstance,
            },
            None,
        );
    }

    let captured = match req.op {
        PeerReadOp::Screen => {
            let history = deps.history.clone();
            let pane = req.pane_id.clone();
            let strict = req.strict_scrub;
            let raw = tokio::task::spawn_blocking(move || live_screen_text(&history, &pane))
                .await
                .ok()
                .flatten();
            let Some(raw_text) = raw else {
                return (
                    PeerReadResult::Err {
                        code: PeerErrorCode::StaleInstance,
                    },
                    None,
                );
            };
            let cap = req.tail_kb.unwrap_or(8).clamp(1, 8) as usize * 1024;
            let (text, truncated) = sanitize_peer_output(&raw_text, cap, strict);
            PeerReadResult::Ok {
                text,
                truncated,
                state: None,
            }
        }
        PeerReadOp::Report => {
            let max_bytes =
                (req.tail_kb.unwrap_or(PEER_REPORT_DEFAULT_KB).clamp(1, 64) as usize) * 1024;
            let max_bytes = max_bytes.min(PEER_REPORT_MAX_BYTES);
            let pane = req.pane_id.clone();
            let gen = req.generation.clone();
            let owner = owner_id.clone();
            let strict = req.strict_scrub;
            let read_res = tokio::task::spawn_blocking(move || {
                crate::pty_tauri::read_scrollback_for_generation(
                    &pane,
                    Some(&owner),
                    &gen,
                    max_bytes.saturating_mul(4),
                )
            })
            .await;
            match read_res {
                Ok(Ok(crate::pty_tauri::GenerationScrollbackRead::NoBaseline)) => {
                    PeerReadResult::Ok {
                        text: PEER_REPORT_EMPTY_HINT.to_owned(),
                        truncated: false,
                        state: None,
                    }
                }
                Ok(Ok(crate::pty_tauri::GenerationScrollbackRead::Content {
                    raw,
                    truncated: io_truncated,
                })) => {
                    if raw.is_empty() {
                        PeerReadResult::Ok {
                            text: PEER_REPORT_EMPTY_HINT.to_owned(),
                            truncated: false,
                            state: None,
                        }
                    } else {
                        let (text, scrub_truncated) = sanitize_peer_report(&raw, max_bytes, strict);
                        if text.trim().is_empty() {
                            PeerReadResult::Ok {
                                text: PEER_REPORT_EMPTY_HINT.to_owned(),
                                truncated: false,
                                state: None,
                            }
                        } else {
                            PeerReadResult::Ok {
                                text,
                                truncated: io_truncated || scrub_truncated,
                                state: None,
                            }
                        }
                    }
                }
                Ok(Err(_)) | Err(_) => {
                    return (
                        PeerReadResult::Err {
                            code: PeerErrorCode::Internal,
                        },
                        None,
                    )
                }
            }
        }
        PeerReadOp::StateSnapshot => {
            let state = deps.state_observer.as_ref().and_then(|observer| {
                observer()
                    .into_iter()
                    .find(|p| {
                        p.identity.pane_id == req.pane_id
                            && p.identity.agent_id == req.agent_id
                            && p.identity.generation.as_deref() == Some(req.generation.as_str())
                    })
                    .map(|p| PeerStateProjection::from(&p))
            });
            PeerReadResult::Ok {
                text: String::new(),
                truncated: false,
                state,
            }
        }
    };

    // 异步捕获完成后、构造/发送成功 ReadReply 前再次核验读权限、跨进程印记、原实例代次、绑定流及访问纪元；
    // 任一失效即返回空正文错误，绝不携带捕获内容。
    let deps_recheck = deps.clone();
    let dev_recheck = from_device_id.to_owned();
    let pane_recheck = req.pane_id.clone();
    let agent_recheck = req.agent_id.clone();
    let gen_recheck = req.generation.clone();
    let binding_recheck = stream_binding.cloned();
    let stamp_expected = stamp_before.clone();
    let owner_expected = owner_id;
    let reverify = tokio::task::spawn_blocking(move || {
        check_stream_binding(&deps_recheck, &dev_recheck, binding_recheck.as_ref())?;
        let (cfg_after, stamp_after) = load_peer_access_with_stamp(&deps_recheck.access_dir)
            .map_err(|_| PeerErrorCode::AccessDenied)?;
        check_access(&cfg_after, &dev_recheck, &agent_recheck, false)?;
        let owner_after =
            verify_live_instance_sync(&deps_recheck, &pane_recheck, &agent_recheck, &gen_recheck)?;
        if owner_after != owner_expected {
            return Err(PeerErrorCode::StaleInstance);
        }
        if deps_recheck.access_epoch.load(Ordering::SeqCst) != epoch_before
            || stamp_after != stamp_expected
            || !peer_access_stamp_matches(&deps_recheck.access_dir, &stamp_after)
        {
            return Err(PeerErrorCode::AccessDenied);
        }
        Ok(stamp_after)
    })
    .await;
    match reverify {
        Ok(Ok(stamp_after)) => (captured, Some((epoch_before, stamp_after))),
        Ok(Err(code)) => (PeerReadResult::Err { code }, None),
        Err(_) => (
            PeerReadResult::Err {
                code: PeerErrorCode::Internal,
            },
            None,
        ),
    }
}

/// 异步派发 `WriteRequest`（不阻塞读循环，带按 `(source_device_id, connection_epoch, request_id)` 去重回执）。
#[cfg(test)]
pub(crate) fn dispatch_write_request<R: Runtime>(
    app: AppHandle<R>,
    executor: &BoundedPeerExecutor,
    sender: Arc<dyn PeerSender>,
    grants: Arc<RemoteGrantManager>,
    deps: NodeExecDeps,
    from_device_id: String,
    req: PeerWriteRequest,
) {
    let conn_epoch = deps.write_receipts.current_epoch(&from_device_id);
    dispatch_write_request_with_epoch(
        app,
        executor,
        sender,
        grants,
        deps,
        from_device_id,
        conn_epoch,
        req,
    );
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_write_request_with_epoch<R: Runtime>(
    app: AppHandle<R>,
    executor: &BoundedPeerExecutor,
    sender: Arc<dyn PeerSender>,
    grants: Arc<RemoteGrantManager>,
    deps: NodeExecDeps,
    from_device_id: String,
    connection_epoch: u64,
    req: PeerWriteRequest,
) {
    dispatch_write_request_bound(
        app,
        executor,
        sender,
        grants,
        deps,
        from_device_id,
        connection_epoch,
        req,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_write_request_bound<R: Runtime>(
    app: AppHandle<R>,
    executor: &BoundedPeerExecutor,
    sender: Arc<dyn PeerSender>,
    grants: Arc<RemoteGrantManager>,
    deps: NodeExecDeps,
    from_device_id: String,
    connection_epoch: u64,
    req: PeerWriteRequest,
    stream_binding: Option<RpcStreamBinding>,
) {
    if !deps.write_receipts.is_session_live() {
        return;
    }

    let reply_result = |result: PeerWriteResult| {
        if !deps.write_receipts.is_session_live() {
            return;
        }
        let _ = sender.send_to_checked(
            &from_device_id,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: req.request_id.clone(),
                result,
            }),
            Some(deps.write_receipts.session_ticket().as_guard()),
        );
    };

    if let Err(code) = validate_target_ids(
        &req.request_id,
        &req.pane_id,
        &req.agent_id,
        &req.generation,
    ) {
        reply_result(PeerWriteResult::Err { code });
        return;
    }

    match deps
        .write_receipts
        .begin(&from_device_id, connection_epoch, &req.request_id)
    {
        WriteReceiptBegin::StaleEpoch => {
            reply_result(PeerWriteResult::Err {
                code: PeerErrorCode::StaleInstance,
            });
            return;
        }
        WriteReceiptBegin::CapacityFull => {
            reply_result(PeerWriteResult::Err {
                code: PeerErrorCode::Busy,
            });
            return;
        }
        WriteReceiptBegin::InFlightSaturated => {
            reply_result(PeerWriteResult::Err {
                code: PeerErrorCode::Ambiguous,
            });
            return;
        }
        WriteReceiptBegin::InFlightAttached(rx) => {
            // 同 request_id 在途重复请求不消耗执行槽，挂接等待原任务结果或回落 Ambiguous。
            let deps_wait = deps.clone();
            let sender_wait = sender.clone();
            let dev_wait = from_device_id.clone();
            let req_id_wait = req.request_id.clone();
            let binding_wait = stream_binding.clone();
            tokio::spawn(async move {
                let res = rx.await;
                if check_stream_binding(&deps_wait, &dev_wait, binding_wait.as_ref()).is_err() {
                    return;
                }
                let result = match res {
                    Ok(recorded) => recorded,
                    Err(_) => PeerWriteResult::Err {
                        code: PeerErrorCode::Ambiguous,
                    },
                };
                if !deps_wait.write_receipts.is_session_live() {
                    return;
                }
                let _ = sender_wait.send_to_checked(
                    &dev_wait,
                    PeerFrameV2::WriteReply(PeerWriteReply {
                        request_id: req_id_wait,
                        result,
                    }),
                    Some(deps_wait.write_receipts.session_ticket().as_guard()),
                );
            });
            return;
        }
        WriteReceiptBegin::Completed(recorded) => {
            reply_result(recorded);
            return;
        }
        WriteReceiptBegin::Acquired => {}
    }

    let Ok(permit) = executor.try_acquire(&from_device_id) else {
        deps.write_receipts
            .remove_inflight(&from_device_id, connection_epoch, &req.request_id);
        reply_result(PeerWriteResult::Err {
            code: PeerErrorCode::Busy,
        });
        return;
    };

    let mut receipt_guard = WriteReceiptGuard {
        cache: deps.write_receipts.clone(),
        source_device_id: from_device_id.clone(),
        connection_epoch,
        request_id: req.request_id.clone(),
        armed: true,
    };

    tokio::spawn(async move {
        let _permit = permit;
        let result = if !deps.write_receipts.is_session_live() {
            PeerWriteResult::Err {
                code: PeerErrorCode::StaleInstance,
            }
        } else {
            handle_write_request(
                &app,
                sender.clone(),
                grants,
                deps.clone(),
                &from_device_id,
                req.clone(),
                stream_binding,
            )
            .await
        };
        deps.write_receipts.complete(
            &from_device_id,
            connection_epoch,
            &req.request_id,
            result.clone(),
        );
        receipt_guard.disarm();
        if !deps.write_receipts.is_session_live() {
            return;
        }
        let _ = sender.send_to_checked(
            &from_device_id,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: req.request_id,
                result,
            }),
            Some(deps.write_receipts.session_ticket().as_guard()),
        );
    });
}

async fn handle_write_request<R: Runtime>(
    app: &AppHandle<R>,
    sender: Arc<dyn PeerSender>,
    grants: Arc<RemoteGrantManager>,
    deps: NodeExecDeps,
    from_device_id: &str,
    req: PeerWriteRequest,
    stream_binding: Option<RpcStreamBinding>,
) -> PeerWriteResult {
    if let Err(code) = validate_target_ids(
        &req.request_id,
        &req.pane_id,
        &req.agent_id,
        &req.generation,
    ) {
        return PeerWriteResult::Err { code };
    }
    if let Err(code) = check_stream_binding(&deps, from_device_id, stream_binding.as_ref()) {
        return PeerWriteResult::Err { code };
    }
    let access_epoch_before = deps.access_epoch.load(Ordering::SeqCst);
    let pane_epoch_before = grants.pane_epoch_for(&req.pane_id);
    let device_epochs_before = grants.device_epochs_for(from_device_id);
    let (cfg, access_stamp_before) = match load_peer_access_with_stamp(&deps.access_dir) {
        Ok(v) => v,
        Err(_) => {
            return PeerWriteResult::Err {
                code: PeerErrorCode::AccessDenied,
            }
        }
    };
    if let Err(code) = check_access(&cfg, from_device_id, &req.agent_id, true) {
        return PeerWriteResult::Err { code };
    }

    match req.op {
        PeerWriteOp::MenuAnswer { key, waiting_token } => {
            if key.len() != 1
                || !key
                    .bytes()
                    .next()
                    .is_some_and(|b| (b'1'..=b'9').contains(&b))
                || waiting_token.trim().is_empty()
                || waiting_token.len() > 128
            {
                return PeerWriteResult::Err {
                    code: PeerErrorCode::BadRequest,
                };
            }
            if !check_write_budget(&deps.writers, &req.pane_id, DEFAULT_MAX_WRITES_PER_MIN) {
                return PeerWriteResult::Err {
                    code: PeerErrorCode::Busy,
                };
            }
            let deps_exec = deps.clone();
            let dev = from_device_id.to_owned();
            let pane = req.pane_id.clone();
            let agent = req.agent_id.clone();
            let gen = req.generation.clone();
            let binding_verify = stream_binding.clone();
            let binding_commit = stream_binding.clone();
            let res = tokio::task::spawn_blocking(move || {
                let catalog = load_catalog();
                let pre_verify = |obs: &kaya_core::pty::interaction_watch::TabObservation| {
                    if obs.agent_id.as_deref() != Some(agent.as_str())
                        || obs.instance_generation.as_deref() != Some(gen.as_str())
                    {
                        return Err("stale_instance".into());
                    }
                    if check_stream_binding(&deps_exec, &dev, binding_verify.as_ref()).is_err() {
                        return Err("stale_instance".into());
                    }
                    let (cfg_now, _stamp) = load_peer_access_with_stamp(&deps_exec.access_dir)
                        .map_err(|_| "access_denied".to_owned())?;
                    if !is_peer_control_allowed(&cfg_now, &dev, &agent) {
                        return Err("access_denied".into());
                    }
                    if !check_write_budget(&deps_exec.writers, &pane, DEFAULT_MAX_WRITES_PER_MIN) {
                        return Err("write_rate_limited".into());
                    }
                    let fp = screen_fingerprint(&obs.frame.tail(OBSERVATION_TAIL_LINES));
                    waiting_tickets()
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .verify(&pane, &agent, &gen, &waiting_token, &fp)
                        .map_err(str::to_owned)
                };
                let pre_write_commit = |obs: &kaya_core::pty::interaction_watch::TabObservation| {
                    if !deps_exec.write_receipts.is_session_live() {
                        return Err("stale_instance".into());
                    }
                    let local_epoch = deps_exec.access_epoch.load(Ordering::SeqCst);
                    let (cfg_now, stamp_now) = load_peer_access_with_stamp(&deps_exec.access_dir)
                        .map_err(|_| "access_denied".to_owned())?;
                    if !is_peer_control_allowed(&cfg_now, &dev, &agent) {
                        return Err("access_denied".into());
                    }
                    // 严格锁序：PaneWriteGuard -> SharedWriter -> agent_streams -> PeerRegistry
                    // -> WriteReceiptCache -> AgentStateRegistry -> waiting_tickets
                    let streams = deps_exec.agent_streams.lock();
                    if !deps_exec.write_receipts.is_session_live() {
                        return Err("stale_instance".into());
                    }
                    if let Some(b) = binding_commit.as_ref() {
                        let peer_ok = deps_exec
                            .peer_registry
                            .get(&dev)
                            .is_some_and(|p| p.online && !p.incompatible_version);
                        if !peer_ok
                            || !streams.matches_open_stream(&dev, &b.stream_id)
                            || deps_exec.write_receipts.current_epoch(&dev) != b.conn_epoch
                        {
                            return Err("stale_instance".into());
                        }
                    } else if deps_exec
                        .peer_registry
                        .get(&dev)
                        .is_some_and(|p| !p.online || p.incompatible_version)
                    {
                        return Err("stale_instance".into());
                    }
                    if deps_exec.access_epoch.load(Ordering::SeqCst) != local_epoch
                        || !peer_access_stamp_matches(&deps_exec.access_dir, &stamp_now)
                    {
                        return Err("access_denied".into());
                    }
                    if !is_live_registry_instance(&deps_exec.state_registry, &pane, &agent, &gen) {
                        return Err("stale_instance".into());
                    }
                    let fp = screen_fingerprint(&obs.frame.tail(OBSERVATION_TAIL_LINES));
                    waiting_tickets()
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .consume(&pane, &agent, &gen, &waiting_token, &fp)
                        .map_err(str::to_owned)
                };
                crate::interaction_watch_tauri::run_interaction_answer_committed(
                    &deps_exec.history,
                    &deps_exec.writers,
                    &pane,
                    &key,
                    ScrubLevel::Strict,
                    crate::interaction_watch_tauri::WRITE_DOMAIN_WAIT,
                    Some(&pre_verify),
                    Some(&pre_write_commit),
                    &catalog,
                )
            })
            .await;
            match res {
                Ok(Ok(_)) => {
                    record_write(&deps.writers, &req.pane_id);
                    PeerWriteResult::Ok {
                        duplicate_warning: None,
                    }
                }
                Ok(Err(msg)) => {
                    if msg.starts_with("write failed:") {
                        record_write(&deps.writers, &req.pane_id);
                        // 票已在 write_all 前消费但写入失败：仅当原实例与权限仍有效时补推无选项状态更新，
                        // 并通过 send_to_checked_for_pane 附带纯内存活体/纪元/跨进程印记守卫出站，绝不裸发敏感 AgentEvent。
                        if deps.peer_sink.is_some() {
                            let deps_r = deps.clone();
                            let sender_r = sender.clone();
                            let pane_r = req.pane_id.clone();
                            let agent_r = req.agent_id.clone();
                            let gen_r = req.generation.clone();
                            let require_open_stream = stream_binding.is_some();
                            let _ = tokio::task::spawn_blocking(move || {
                                if !deps_r.write_receipts.is_session_live() {
                                    return;
                                }
                                let epoch_checked = deps_r.access_epoch.load(Ordering::SeqCst);
                                if verify_live_instance_sync(&deps_r, &pane_r, &agent_r, &gen_r)
                                    .is_err()
                                {
                                    return;
                                }
                                let Ok((cfg_now, stamp_now)) =
                                    load_peer_access_with_stamp(&deps_r.access_dir)
                                else {
                                    return;
                                };
                                if !cfg_now.enabled
                                    || deps_r.access_epoch.load(Ordering::SeqCst) != epoch_checked
                                    || !peer_access_stamp_matches(&deps_r.access_dir, &stamp_now)
                                {
                                    return;
                                }
                                for peer in deps_r.peer_registry.list() {
                                    if !peer.online
                                        || peer.device_id == deps_r.self_device_id
                                        || peer.incompatible_version
                                    {
                                        continue;
                                    }
                                    let peer_stream = deps_r
                                        .agent_streams
                                        .lock()
                                        .open_stream_id(&peer.device_id)
                                        .map(|sid| {
                                            (
                                                sid,
                                                deps_r
                                                    .write_receipts
                                                    .current_epoch(&peer.device_id),
                                            )
                                        });
                                    if require_open_stream && peer_stream.is_none() {
                                        continue;
                                    }
                                    let candidate = with_agent_event_for_tab(
                                        &deps_r.state_registry,
                                        &pane_r,
                                        &cfg_now,
                                        &peer.device_id,
                                        |frame| frame.clone(),
                                    );
                                    if let Some(mut refreshed) = candidate {
                                        if refreshed.agent_id != agent_r
                                            || refreshed.generation != gen_r
                                        {
                                            continue;
                                        }
                                        refreshed.waiting_token = None;
                                        refreshed.options.clear();
                                        let guard = make_nonblocking_live_guard(
                                            &deps_r,
                                            &peer.device_id,
                                            &pane_r,
                                            &agent_r,
                                            &gen_r,
                                            epoch_checked,
                                            stamp_now.clone(),
                                            peer_stream,
                                        );
                                        let _ = sender_r.send_to_checked_for_pane(
                                            &peer.device_id,
                                            Some(&pane_r),
                                            PeerFrameV2::AgentEvent(refreshed),
                                            Some(guard),
                                        );
                                    }
                                }
                            })
                            .await;
                        }
                        return PeerWriteResult::Err {
                            code: PeerErrorCode::Ambiguous,
                        };
                    }
                    let code = if msg == "access_denied" {
                        PeerErrorCode::AccessDenied
                    } else if msg == "write_rate_limited"
                        || msg == crate::interaction_watch_tauri::WRITE_DOMAIN_BUSY
                        || msg == AUTOMATIC_CONTINUATION_PAUSED
                    {
                        PeerErrorCode::Busy
                    } else {
                        PeerErrorCode::StaleInstance
                    };
                    PeerWriteResult::Err { code }
                }
                Err(_) => PeerWriteResult::Err {
                    code: PeerErrorCode::Ambiguous,
                },
            }
        }
        PeerWriteOp::Input {
            text,
            key,
            submit,
            queue_on_grant,
            require_existing_grant,
        } => {
            let input = QueuedRemoteInput { text, key, submit };
            let (_, _, raw_preview) = match normalize_input_payload(&input) {
                Ok(v) => v,
                Err(code) => return PeerWriteResult::Err { code },
            };

            if !grants.is_granted(from_device_id, &req.pane_id, &req.agent_id, &req.generation) {
                if require_existing_grant {
                    return PeerWriteResult::Err {
                        code: PeerErrorCode::AccessDenied,
                    };
                }
                let deps_verify = deps.clone();
                let pane = req.pane_id.clone();
                let agent = req.agent_id.clone();
                let gen = req.generation.clone();
                match tokio::task::spawn_blocking(move || {
                    verify_live_instance_sync(&deps_verify, &pane, &agent, &gen)
                })
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(code)) => return PeerWriteResult::Err { code },
                    Err(_) => {
                        return PeerWriteResult::Err {
                            code: PeerErrorCode::Internal,
                        }
                    }
                }
                #[cfg(test)]
                if let Some(ref hook) = deps.before_create_pending_hook {
                    let hook = hook.clone();
                    let _ = tokio::task::spawn_blocking(move || hook()).await;
                }
                let preview = format_grant_preview(&raw_preview);
                let queued = queue_on_grant.then_some(input);
                // 严格锁序：agent_streams -> PeerRegistry -> WriteReceiptCache -> AgentStateRegistry -> grants.state
                let streams_guard = stream_binding.as_ref().map(|_| deps.agent_streams.lock());
                if !deps.write_receipts.is_session_live() {
                    drop(streams_guard);
                    return PeerWriteResult::Err {
                        code: PeerErrorCode::StaleInstance,
                    };
                }
                if let (Some(ref b), Some(ref streams)) = (&stream_binding, &streams_guard) {
                    let peer_ok = deps
                        .peer_registry
                        .get(from_device_id)
                        .is_some_and(|p| p.online && !p.incompatible_version);
                    let stream_ok = streams.matches_open_stream(from_device_id, &b.stream_id);
                    let conn_ok = deps.write_receipts.current_epoch(from_device_id) == b.conn_epoch;
                    if !peer_ok || !stream_ok || !conn_ok {
                        drop(streams_guard);
                        return PeerWriteResult::Err {
                            code: PeerErrorCode::StaleInstance,
                        };
                    }
                }
                if !is_live_registry_instance(
                    &deps.state_registry,
                    &req.pane_id,
                    &req.agent_id,
                    &req.generation,
                ) {
                    drop(streams_guard);
                    return PeerWriteResult::Err {
                        code: PeerErrorCode::StaleInstance,
                    };
                }
                if deps.access_epoch.load(Ordering::SeqCst) != access_epoch_before
                    || !peer_access_stamp_matches(&deps.access_dir, &access_stamp_before)
                {
                    drop(streams_guard);
                    return PeerWriteResult::Err {
                        code: PeerErrorCode::AccessDenied,
                    };
                }
                let expected_dev_epochs = stream_binding
                    .as_ref()
                    .map(|b| b.grant_device_epochs)
                    .unwrap_or(device_epochs_before);
                let bound_stream_id = stream_binding.as_ref().map(|b| b.stream_id.clone());
                let bound_conn_epoch = stream_binding.as_ref().map(|b| b.conn_epoch);
                let create_out = grants.create_pending_checked_with_access(
                    from_device_id,
                    &req.pane_id,
                    &req.agent_id,
                    &req.generation,
                    &req.request_id,
                    preview.clone(),
                    queued,
                    expected_dev_epochs,
                    pane_epoch_before,
                    bound_stream_id,
                    bound_conn_epoch,
                    &deps.access_epoch,
                    access_epoch_before,
                    &deps.access_dir,
                    &access_stamp_before,
                );
                drop(streams_guard);
                // 即使本次建单因满额/冲突返回 Err(Busy)，也必须先交付已过期的待决终态。
                if !create_out.expired.is_empty() {
                    let outbox_ctx = TerminalGrantOutboxCtx::from_node_deps(&deps);
                    broadcast_expired_pending_with_outbox(
                        Some(app),
                        Some(&sender),
                        Some(&grants),
                        Some(&outbox_ctx),
                        create_out.expired,
                    );
                }
                let item = match create_out.created {
                    Ok(item) => item,
                    Err(code) => return PeerWriteResult::Err { code },
                };
                if grants.is_shutdown() || !deps.write_receipts.is_session_live() {
                    let cancel_sync = PeerGrantSync {
                        grant_id: item.grant_id,
                        pane_id: item.key.pane_id,
                        agent_id: item.key.agent_id,
                        generation: item.key.generation,
                        action: PeerGrantAction::Resolved(PeerGrantResolution::Expired),
                    };
                    let _ = grants.remove_pending_if_matching(
                        Some(from_device_id),
                        &cancel_sync,
                        stream_binding.as_ref().map(|b| b.stream_id.as_str()),
                    );
                    return PeerWriteResult::Err {
                        code: PeerErrorCode::StaleInstance,
                    };
                }
                emit_local_grant_requested(app, &deps.peer_registry, &item);
                return PeerWriteResult::NeedGrant {
                    grant_id: item.grant_id,
                    preview,
                };
            }

            let deps_exec = deps.clone();
            let grants_exec = grants.clone();
            let dev = from_device_id.to_owned();
            let pane = req.pane_id.clone();
            let agent = req.agent_id.clone();
            let gen = req.generation.clone();
            let binding_exec = stream_binding.clone();
            match tokio::task::spawn_blocking(move || {
                execute_input_sync_with_stream_and_lease(
                    &deps_exec,
                    &grants_exec,
                    &dev,
                    &pane,
                    &agent,
                    &gen,
                    input,
                    true,
                    None,
                    binding_exec.as_ref(),
                    None::<fn() -> Result<(), PeerErrorCode>>,
                )
            })
            .await
            {
                Ok(Ok(duplicate_warning)) => PeerWriteResult::Ok { duplicate_warning },
                Ok(Err(code)) => PeerWriteResult::Err { code },
                Err(_) => PeerWriteResult::Err {
                    code: PeerErrorCode::Ambiguous,
                },
            }
        }
    }
}

/// 异步派发 A 端发来的 `GrantSync::Decision`（避免写前校验/补写阻塞读循环）；
/// 执行池满时绝不静默丢弃，立即返回关联 `WriteFailed { code: Busy }` 使发起端闭环收敛。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_grant_decision<R: Runtime>(
    app: AppHandle<R>,
    executor: &BoundedPeerExecutor,
    sender: Arc<dyn PeerSender>,
    grants: Arc<RemoteGrantManager>,
    deps: NodeExecDeps,
    from_device_id: String,
    sync: PeerGrantSync,
) {
    dispatch_grant_decision_bound(
        app,
        executor,
        sender,
        grants,
        deps,
        from_device_id,
        sync,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_grant_decision_bound<R: Runtime>(
    app: AppHandle<R>,
    executor: &BoundedPeerExecutor,
    sender: Arc<dyn PeerSender>,
    grants: Arc<RemoteGrantManager>,
    deps: NodeExecDeps,
    from_device_id: String,
    sync: PeerGrantSync,
    stream_binding: Option<RpcStreamBinding>,
) {
    if grants.is_shutdown() || !deps.write_receipts.is_session_live() {
        return;
    }
    let PeerGrantAction::Decision { approved } = sync.action else {
        return;
    };
    let expected_stream_id = stream_binding.as_ref().map(|b| b.stream_id.clone());
    let expected_conn_epoch = stream_binding.as_ref().map(|b| b.conn_epoch);
    let Ok(permit) = executor.try_acquire(&from_device_id) else {
        if grants.is_shutdown() || !deps.write_receipts.is_session_live() {
            return;
        }
        let resolved_sync = PeerGrantSync {
            grant_id: sync.grant_id,
            pane_id: sync.pane_id,
            agent_id: sync.agent_id,
            generation: sync.generation,
            action: PeerGrantAction::Resolved(PeerGrantResolution::WriteFailed {
                code: PeerErrorCode::Busy,
            }),
        };
        // 仅当原子校验并摘除未开始的 pending 成功（证明零 PTY 写入）时才可发 Busy；
        // 若先前的决策已在途（in_flight），严禁返回伪 Busy 解锁 A 端防重！
        if grants.remove_pending_if_matching(
            Some(&from_device_id),
            &resolved_sync,
            expected_stream_id.as_deref(),
        ) {
            if grants.is_shutdown() || !deps.write_receipts.is_session_live() {
                return;
            }
            emit_local_grant_resolved(&app, &from_device_id, &resolved_sync);
            let outbox_ctx = TerminalGrantOutboxCtx::from_node_deps(&deps);
            grants.send_or_queue_terminal_grant_resolution(
                &sender,
                &outbox_ctx,
                &from_device_id,
                resolved_sync,
                expected_stream_id,
                expected_conn_epoch,
            );
        }
        return;
    };
    tokio::spawn(async move {
        let _permit = permit;
        if check_stream_binding(&deps, &from_device_id, stream_binding.as_ref()).is_err() {
            return;
        }
        let _ = respond_on_executor_bound(
            Some(app),
            sender,
            grants,
            deps,
            Some(&from_device_id),
            &sync.grant_id,
            &sync.pane_id,
            &sync.agent_id,
            &sync.generation,
            approved,
            expected_stream_id.as_deref(),
        )
        .await;
    });
}

pub(crate) const PENDING_GRANT_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// 周期性扫描并主动广播已过期的挂起跨机授权（无需等待后续 `WriteRequest` 才触发回收）。
/// 仅在会话存活且底层连接处于 `Online` 时每 `PENDING_GRANT_SWEEP_INTERVAL` 执行一次清理；
/// 当 `shutdown_rx`、`grants` 或 `session_ticket` 吊销时立即退出，不留后台孤儿任务。
pub(crate) fn spawn_expired_grant_sweeper<R: Runtime>(
    app: AppHandle<R>,
    sender: Arc<dyn PeerSender>,
    grants: Arc<RemoteGrantManager>,
    deps: NodeExecDeps,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    mut status_rx: tokio::sync::watch::Receiver<kaya_core::remote::transport::TransportStatus>,
) -> tokio::task::JoinHandle<()> {
    let session_ticket = deps.write_receipts.session_ticket().clone();
    let mut ticket_rx = session_ticket.subscribe();
    tokio::spawn(async move {
        loop {
            if *shutdown_rx.borrow() || !session_ticket.is_live() || grants.is_shutdown() {
                break;
            }
            if !matches!(
                *status_rx.borrow(),
                kaya_core::remote::transport::TransportStatus::Online
            ) {
                tokio::select! {
                    biased;
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    res = ticket_rx.changed() => {
                        if res.is_err() || !session_ticket.is_live() {
                            break;
                        }
                    }
                    res = status_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                    }
                }
                continue;
            }
            tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = ticket_rx.changed() => {
                    if res.is_err() || !session_ticket.is_live() {
                        break;
                    }
                }
                res = status_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    continue;
                }
                _ = tokio::time::sleep(PENDING_GRANT_SWEEP_INTERVAL) => {}
            }
            if *shutdown_rx.borrow() || !session_ticket.is_live() || grants.is_shutdown() {
                break;
            }
            if !matches!(
                *status_rx.borrow(),
                kaya_core::remote::transport::TransportStatus::Online
            ) {
                continue;
            }
            let expired = grants.prune_expired();
            if !expired.is_empty() {
                let outbox_ctx = TerminalGrantOutboxCtx::from_node_deps(&deps);
                broadcast_expired_pending_with_outbox(
                    Some(&app),
                    Some(&sender),
                    Some(&grants),
                    Some(&outbox_ctx),
                    expired,
                );
            }
        }
    })
}
