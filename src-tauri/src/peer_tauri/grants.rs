//! B 端纯内存跨机授权台账与撤权闭环。
//!
//! - 不落盘，重启/关机/断连/退出/换代/降级立即失效；
//! - `queue_on_grant = true` 时**先成功完成 PTY 写入**再写入 `RemoteGrantStore`
//!   并广播 `ApprovedAndExecuted`；写入失败绝不落授权，广播 `WriteFailed { code }`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex as FastMutex;
use tauri::{AppHandle, Emitter, Runtime};
use tokio::sync::watch;

use kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID;
use kaya_core::remote::peer_access::{
    is_peer_control_allowed, load_peer_access, load_peer_access_with_stamp,
    peer_access_stamp_matches, PeerAccessConfig, PeerAccessStamp,
};
use kaya_core::remote::peer_agent_access::{
    CreatePendingOutcome, PendingPeerRequests, PendingRemoteGrant, QueuedRemoteInput,
    RemoteAgentRegistry, RemoteGrantKey, RemoteGrantStore, PENDING_GRANT_TTL,
};
use kaya_core::remote::peer_event_stream::PeerEventStreams;
use kaya_core::remote::peer_protocol::{
    PeerAccessMode, PeerByeReason, PeerByeV2, PeerErrorCode, PeerFrameV2, PeerGrantAction,
    PeerGrantResolution, PeerGrantSync,
};
use kaya_core::remote::peer_registry::PeerRegistry;
use kaya_core::remote::peer_sender::{PeerSendAck, PeerSender};

use super::epoch_table::BoundedEpochTable;
use super::node::{
    execute_input_sync_with_stream_and_lease, verify_live_instance_sync, NodeExecDeps,
    WriteReceiptCache,
};
use super::{PeerShared, PEER_FRAME_EVENT};

pub(crate) const MAX_TERMINAL_GRANT_OUTBOX: usize = 256;
pub(crate) const TERMINAL_GRANT_OUTBOX_TTL: Duration = Duration::from_secs(120);
const TERMINAL_GRANT_RETRY_INITIAL: Duration = Duration::from_millis(25);
const TERMINAL_GRANT_RETRY_MAX: Duration = Duration::from_millis(500);
const TERMINAL_GRANT_MAX_ATTEMPTS: u32 = 20;
const RECENT_REMOVED_BINDINGS_LIMIT: usize = 512;
pub(crate) const GRANT_DEVICE_EPOCH_LIMIT: usize = 1024;
pub(crate) const GRANT_PANE_EPOCH_LIMIT: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GrantEpochs {
    pub grant_epoch: u64,
    pub device_epoch: u64,
    pub pane_epoch: u64,
}

#[derive(Debug, Clone)]
struct PendingMeta {
    epochs: GrantEpochs,
    in_flight: bool,
    write_started: bool,
    stream_id: Option<String>,
    conn_epoch: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingGrantLease {
    pub item: PendingRemoteGrant,
    epochs: GrantEpochs,
    pub stream_id: Option<String>,
    pub conn_epoch: Option<u64>,
}

#[cfg(test)]
impl PendingGrantLease {
    pub(crate) fn epochs(&self) -> GrantEpochs {
        self.epochs
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitPendingOutcome {
    Committed,
    AlreadyRevoked,
    VerificationFailed,
}

#[derive(Debug)]
struct GrantLedgerState {
    store: RemoteGrantStore,
    revoked_grants: HashSet<RemoteGrantKey>,
    grant_epoch: u64,
    device_epochs: BoundedEpochTable,
    pane_epochs: BoundedEpochTable,
    pending_meta: HashMap<String, PendingMeta>,
    recent_removed_bindings: HashMap<String, (Option<String>, Option<u64>)>,
    recent_removed_order: VecDeque<String>,
    last_disallowed_cfg: Option<PeerAccessConfig>,
}

impl Default for GrantLedgerState {
    fn default() -> Self {
        Self {
            store: RemoteGrantStore::default(),
            revoked_grants: HashSet::new(),
            grant_epoch: 0,
            device_epochs: BoundedEpochTable::new(GRANT_DEVICE_EPOCH_LIMIT),
            pane_epochs: BoundedEpochTable::new(GRANT_PANE_EPOCH_LIMIT),
            pending_meta: HashMap::new(),
            recent_removed_bindings: HashMap::new(),
            recent_removed_order: VecDeque::new(),
            last_disallowed_cfg: None,
        }
    }
}

impl GrantLedgerState {
    fn record_removed_binding(&mut self, grant_id: &str, meta: &PendingMeta) {
        if meta.stream_id.is_none() && meta.conn_epoch.is_none() {
            return;
        }
        if self.recent_removed_bindings.contains_key(grant_id) {
            if let Some(pos) = self
                .recent_removed_order
                .iter()
                .position(|id| id == grant_id)
            {
                self.recent_removed_order.remove(pos);
            }
        } else {
            while self.recent_removed_bindings.len() >= RECENT_REMOVED_BINDINGS_LIMIT
                || self.recent_removed_order.len() >= RECENT_REMOVED_BINDINGS_LIMIT
            {
                let Some(oldest) = self.recent_removed_order.pop_front() else {
                    break;
                };
                self.recent_removed_bindings.remove(&oldest);
            }
        }
        self.recent_removed_order.push_back(grant_id.to_owned());
        self.recent_removed_bindings.insert(
            grant_id.to_owned(),
            (meta.stream_id.clone(), meta.conn_epoch),
        );
    }

    fn device_epochs_for(&self, source_device_id: &str) -> (u64, u64) {
        (self.grant_epoch, self.device_epochs.get(source_device_id))
    }

    fn pane_epoch_for(&self, pane_id: &str) -> u64 {
        self.pane_epochs.get(pane_id)
    }

    fn epochs_for(&self, source_device_id: &str, pane_id: &str) -> GrantEpochs {
        GrantEpochs {
            grant_epoch: self.grant_epoch,
            device_epoch: self.device_epochs.get(source_device_id),
            pane_epoch: self.pane_epochs.get(pane_id),
        }
    }

    fn bump_device_epoch(&mut self, device_id: &str) -> u64 {
        let active_devs: Vec<String> = self
            .store
            .list_pending()
            .into_iter()
            .map(|item| item.key.source_device_id)
            .collect();
        self.device_epochs
            .bump_with_pins(device_id, active_devs.iter().map(String::as_str))
    }

    fn bump_pane_epoch(&mut self, pane_id: &str) -> u64 {
        let active_panes: Vec<String> = self
            .store
            .list_pending()
            .into_iter()
            .map(|item| item.key.pane_id)
            .collect();
        self.pane_epochs
            .bump_with_pins(pane_id, active_panes.iter().map(String::as_str))
    }

    fn epochs_match(&self, key: &RemoteGrantKey, expected: GrantEpochs) -> bool {
        self.epochs_for(&key.source_device_id, &key.pane_id) == expected
    }

    /// 清理已从 `store` 摘除的挂起条目元数据，并滤除已进入写阶段的条目
    /// （已进入写阶段的条目绝不可作为普通过期项广播 `Expired`，由在途执行器统一收敛为 `Ambiguous`）。
    fn cleanup_pruned_pending(
        &mut self,
        pruned: Vec<PendingRemoteGrant>,
    ) -> Vec<PendingRemoteGrant> {
        pruned
            .into_iter()
            .filter(|exp| {
                let meta = self.pending_meta.remove(&exp.grant_id);
                let started = meta.as_ref().is_some_and(|m| m.write_started);
                if !started {
                    if let Some(ref m) = meta {
                        self.record_removed_binding(&exp.grant_id, m);
                    }
                }
                !started
            })
            .collect()
    }
}

#[derive(Clone)]
pub(crate) struct TerminalGrantOutboxCtx {
    pub peer_registry: PeerRegistry,
    pub remote_agents: RemoteAgentRegistry,
    pub pending_requests: PendingPeerRequests,
    pub agent_streams: Arc<FastMutex<PeerEventStreams>>,
    pub write_receipts: WriteReceiptCache,
    pub access_epoch: Arc<AtomicU64>,
    pub grant_origins: Arc<FastMutex<super::bridge::GrantOriginLedger>>,
    pub early_grant_resolutions: Arc<
        FastMutex<HashMap<super::bridge::GrantIdentityKey, super::bridge::BufferedGrantResolution>>,
    >,
    pub grant_resolved_tx: tokio::sync::broadcast::Sender<super::bridge::RemoteGrantResolvedNotice>,
    pub grant_resolved_emitter: Arc<FastMutex<Option<super::GrantResolvedEmitterFn>>>,
    pub peer_frame_emitter: Arc<FastMutex<Option<super::PeerFrameEmitterFn>>>,
}

impl TerminalGrantOutboxCtx {
    pub(crate) fn from_node_deps(deps: &NodeExecDeps) -> Self {
        Self {
            peer_registry: deps.peer_registry.clone(),
            remote_agents: deps.remote_agents.clone(),
            pending_requests: deps.pending_requests.clone(),
            agent_streams: deps.agent_streams.clone(),
            write_receipts: deps.write_receipts.clone(),
            access_epoch: deps.access_epoch.clone(),
            grant_origins: deps.grant_origins.clone(),
            early_grant_resolutions: deps.early_grant_resolutions.clone(),
            grant_resolved_tx: deps.grant_resolved_tx.clone(),
            grant_resolved_emitter: deps.grant_resolved_emitter.clone(),
            peer_frame_emitter: deps.peer_frame_emitter.clone(),
        }
    }

    pub(crate) fn from_shared(shared: &PeerShared) -> Self {
        Self {
            peer_registry: shared.registry.clone(),
            remote_agents: shared.remote_agents.clone(),
            pending_requests: shared.pending_requests.clone(),
            agent_streams: shared.agent_streams.clone(),
            write_receipts: shared.write_receipts.clone(),
            access_epoch: shared.access_epoch.clone(),
            grant_origins: shared.grant_origins.clone(),
            early_grant_resolutions: shared.early_grant_resolutions.clone(),
            grant_resolved_tx: shared.grant_resolved_tx.clone(),
            grant_resolved_emitter: shared.grant_resolved_emitter.clone(),
            peer_frame_emitter: shared.peer_frame_emitter.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TerminalGrantOutboxKey {
    target_device_id: String,
    grant_id: String,
}

#[derive(Debug, Clone)]
struct TerminalGrantOutboxEntry {
    target_device_id: String,
    sync: PeerGrantSync,
    expected_stream_id: Option<String>,
    expected_conn_epoch: Option<u64>,
    created_at: Instant,
    attempts: u32,
    in_flight_seq: Option<u64>,
}

#[derive(Debug, Default)]
struct TerminalGrantOutboxState {
    entries: HashMap<TerminalGrantOutboxKey, TerminalGrantOutboxEntry>,
    order: VecDeque<TerminalGrantOutboxKey>,
    driver_running: bool,
}

impl TerminalGrantOutboxState {
    fn remove(&mut self, key: &TerminalGrantOutboxKey) -> Option<TerminalGrantOutboxEntry> {
        let removed = self.entries.remove(key);
        if removed.is_some() {
            if let Some(pos) = self.order.iter().position(|k| k == key) {
                self.order.remove(pos);
            }
        }
        removed
    }

    fn upsert_returning_evicted(
        &mut self,
        key: TerminalGrantOutboxKey,
        entry: TerminalGrantOutboxEntry,
    ) -> Vec<TerminalGrantOutboxEntry> {
        let mut evicted_entries = Vec::new();
        if self.entries.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        } else {
            while self.entries.len() >= MAX_TERMINAL_GRANT_OUTBOX {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                if let Some(ev) = self.entries.remove(&oldest) {
                    evicted_entries.push(ev);
                }
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, entry);
        evicted_entries
    }

    fn prune_expired(&mut self, now: Instant) -> Vec<TerminalGrantOutboxEntry> {
        let stale_keys: Vec<TerminalGrantOutboxKey> = self
            .entries
            .iter()
            .filter(|(_, v)| {
                now.saturating_duration_since(v.created_at) >= TERMINAL_GRANT_OUTBOX_TTL
                    || v.attempts >= TERMINAL_GRANT_MAX_ATTEMPTS
            })
            .map(|(k, _)| k.clone())
            .collect();
        let mut removed = Vec::with_capacity(stale_keys.len());
        for k in stale_keys {
            if let Some(item) = self.remove(&k) {
                removed.push(item);
            }
        }
        removed
    }
}

fn is_outbox_entry_valid_locked(
    streams: &PeerEventStreams,
    ctx: &TerminalGrantOutboxCtx,
    entry: &TerminalGrantOutboxEntry,
) -> bool {
    if !ctx.write_receipts.is_session_live() {
        return false;
    }
    let peer_ok = ctx
        .peer_registry
        .get(&entry.target_device_id)
        .is_some_and(|p| p.online && !p.incompatible_version);
    if !peer_ok {
        return false;
    }
    if let Some(ref sid) = entry.expected_stream_id {
        if !streams.matches_open_stream(&entry.target_device_id, sid) {
            return false;
        }
    }
    if let Some(ep) = entry.expected_conn_epoch {
        if ctx.write_receipts.current_epoch(&entry.target_device_id) != ep {
            return false;
        }
    }
    true
}

fn is_outbox_entry_valid(ctx: &TerminalGrantOutboxCtx, entry: &TerminalGrantOutboxEntry) -> bool {
    if !ctx.write_receipts.is_session_live() {
        return false;
    }
    // 严格锁序：agent_streams -> PeerRegistry -> WriteReceiptCache
    if entry.expected_stream_id.is_some() || entry.expected_conn_epoch.is_some() {
        let streams = ctx.agent_streams.lock();
        is_outbox_entry_valid_locked(&streams, ctx, entry)
    } else {
        ctx.peer_registry
            .get(&entry.target_device_id)
            .is_some_and(|p| p.online && !p.incompatible_version)
    }
}

#[derive(Debug, Default)]
pub struct RemoteGrantManager {
    state: FastMutex<GrantLedgerState>,
    outbox: FastMutex<TerminalGrantOutboxState>,
    shutdown: FastMutex<Option<watch::Receiver<bool>>>,
    next_in_flight_seq: AtomicU64,
}

impl RemoteGrantManager {
    pub fn is_granted(
        &self,
        source_device_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
    ) -> bool {
        if agent_id == ANTIGRAVITY_CLI_ID {
            return false;
        }
        let key = RemoteGrantKey {
            source_device_id: source_device_id.to_owned(),
            pane_id: pane_id.to_owned(),
            agent_id: agent_id.to_owned(),
            generation: generation.to_owned(),
        };
        let state = self.state.lock();
        state.store.is_granted(&key) && !state.revoked_grants.contains(&key)
    }

    #[cfg(test)]
    pub fn grant(&self, source_device_id: &str, pane_id: &str, agent_id: &str, generation: &str) {
        if agent_id == ANTIGRAVITY_CLI_ID {
            return;
        }
        let key = RemoteGrantKey {
            source_device_id: source_device_id.to_owned(),
            pane_id: pane_id.to_owned(),
            agent_id: agent_id.to_owned(),
            generation: generation.to_owned(),
        };
        let mut state = self.state.lock();
        state.revoked_grants.remove(&key);
        state.store.grant(key);
    }

    pub fn revoke_grant(
        &self,
        source_device_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
    ) {
        let mut state = self.state.lock();
        let key = RemoteGrantKey {
            source_device_id: source_device_id.to_owned(),
            pane_id: pane_id.to_owned(),
            agent_id: agent_id.to_owned(),
            generation: generation.to_owned(),
        };
        if state.store.is_granted(&key) {
            state.revoked_grants.insert(key);
        }
        state.bump_device_epoch(source_device_id);
    }

    pub(crate) fn device_epochs_for(&self, source_device_id: &str) -> (u64, u64) {
        self.state.lock().device_epochs_for(source_device_id)
    }

    pub(crate) fn pane_epoch_for(&self, pane_id: &str) -> u64 {
        self.state.lock().pane_epoch_for(pane_id)
    }

    #[cfg(test)]
    pub(crate) fn epoch_table_lens(&self) -> (usize, usize) {
        let state = self.state.lock();
        (state.device_epochs.len(), state.pane_epochs.len())
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn create_pending(
        &self,
        source_device_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        request_id: &str,
        preview: String,
        queued_input: Option<QueuedRemoteInput>,
    ) -> Result<(PendingRemoteGrant, Vec<PendingRemoteGrant>), PeerErrorCode> {
        let out = self.create_pending_inner(
            source_device_id,
            pane_id,
            agent_id,
            generation,
            request_id,
            preview,
            queued_input,
            None,
            None,
            None,
            None,
            None,
        );
        out.created.map(|item| (item, out.expired))
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_pending_bound(
        &self,
        source_device_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        request_id: &str,
        preview: String,
        queued_input: Option<QueuedRemoteInput>,
        expected_device_epochs: (u64, u64),
        stream_id: String,
        conn_epoch: u64,
    ) -> Result<(PendingRemoteGrant, Vec<PendingRemoteGrant>), PeerErrorCode> {
        let out = self.create_pending_inner(
            source_device_id,
            pane_id,
            agent_id,
            generation,
            request_id,
            preview,
            queued_input,
            Some(expected_device_epochs),
            None,
            Some(stream_id),
            Some(conn_epoch),
            None,
        );
        out.created.map(|item| (item, out.expired))
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_pending_checked(
        &self,
        source_device_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        request_id: &str,
        preview: String,
        queued_input: Option<QueuedRemoteInput>,
        expected_device_epochs: (u64, u64),
        expected_pane_epoch: u64,
        stream_id: Option<String>,
        conn_epoch: Option<u64>,
    ) -> Result<(PendingRemoteGrant, Vec<PendingRemoteGrant>), PeerErrorCode> {
        let out = self.create_pending_inner(
            source_device_id,
            pane_id,
            agent_id,
            generation,
            request_id,
            preview,
            queued_input,
            Some(expected_device_epochs),
            Some(expected_pane_epoch),
            stream_id,
            conn_epoch,
            None,
        );
        out.created.map(|item| (item, out.expired))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_pending_checked_with_access(
        &self,
        source_device_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        request_id: &str,
        preview: String,
        queued_input: Option<QueuedRemoteInput>,
        expected_device_epochs: (u64, u64),
        expected_pane_epoch: u64,
        stream_id: Option<String>,
        conn_epoch: Option<u64>,
        access_epoch: &AtomicU64,
        expected_access_epoch: u64,
        access_dir: &Path,
        expected_access_stamp: &PeerAccessStamp,
    ) -> CreatePendingOutcome {
        self.create_pending_inner(
            source_device_id,
            pane_id,
            agent_id,
            generation,
            request_id,
            preview,
            queued_input,
            Some(expected_device_epochs),
            Some(expected_pane_epoch),
            stream_id,
            conn_epoch,
            Some((
                access_epoch,
                expected_access_epoch,
                access_dir,
                expected_access_stamp,
            )),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_pending_inner(
        &self,
        source_device_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        request_id: &str,
        preview: String,
        queued_input: Option<QueuedRemoteInput>,
        expected_device_epochs: Option<(u64, u64)>,
        expected_pane_epoch: Option<u64>,
        stream_id: Option<String>,
        conn_epoch: Option<u64>,
        expected_access: Option<(&AtomicU64, u64, &Path, &PeerAccessStamp)>,
    ) -> CreatePendingOutcome {
        if agent_id == ANTIGRAVITY_CLI_ID {
            return CreatePendingOutcome {
                created: Err(PeerErrorCode::OutOfScope),
                expired: Vec::new(),
            };
        }
        if self.is_shutdown() {
            return CreatePendingOutcome {
                created: Err(PeerErrorCode::StaleInstance),
                expired: Vec::new(),
            };
        }
        let key = RemoteGrantKey {
            source_device_id: source_device_id.to_owned(),
            pane_id: pane_id.to_owned(),
            agent_id: agent_id.to_owned(),
            generation: generation.to_owned(),
        };
        let mut state = self.state.lock();
        if self.is_shutdown() {
            return CreatePendingOutcome {
                created: Err(PeerErrorCode::StaleInstance),
                expired: Vec::new(),
            };
        }
        if let Some((epoch_atom, expected_epoch, access_dir, expected_stamp)) = expected_access {
            if epoch_atom.load(Ordering::SeqCst) != expected_epoch
                || !peer_access_stamp_matches(access_dir, expected_stamp)
            {
                return CreatePendingOutcome {
                    created: Err(PeerErrorCode::AccessDenied),
                    expired: Vec::new(),
                };
            }
        }
        if let Some(expected) = expected_device_epochs {
            if state.device_epochs_for(source_device_id) != expected {
                return CreatePendingOutcome {
                    created: Err(PeerErrorCode::StaleInstance),
                    expired: Vec::new(),
                };
            }
        }
        if let Some(expected_pane) = expected_pane_epoch {
            if state.pane_epoch_for(pane_id) != expected_pane {
                return CreatePendingOutcome {
                    created: Err(PeerErrorCode::StaleInstance),
                    expired: Vec::new(),
                };
            }
        }
        let epochs = state.epochs_for(source_device_id, pane_id);
        let outcome = state.store.create_pending(
            uuid::Uuid::new_v4().to_string(),
            key,
            request_id.to_owned(),
            preview,
            queued_input,
            tokio::time::Instant::now(),
        );
        // 无论本次建单成功或满额/冲突失败，均无条件回收本次清理出的已过期条目元数据并返回广播列表。
        let expired = state.cleanup_pruned_pending(outcome.expired);
        if let Ok(ref item) = outcome.created {
            state.pending_meta.insert(
                item.grant_id.clone(),
                PendingMeta {
                    epochs,
                    in_flight: false,
                    write_started: false,
                    stream_id,
                    conn_epoch,
                },
            );
        }
        CreatePendingOutcome {
            created: outcome.created,
            expired,
        }
    }

    pub fn get_pending(&self, grant_id: &str) -> Option<PendingRemoteGrant> {
        self.state.lock().store.get_pending(grant_id).cloned()
    }

    /// 主动扫描并清理已超过 `PENDING_GRANT_TTL` 的挂起条目；
    /// 经 `cleanup_pruned_pending` 同步回收 `pending_meta`、记录撤除流绑定并过滤已进入写阶段的条目。
    pub(crate) fn prune_expired(&self) -> Vec<PendingRemoteGrant> {
        if self.is_shutdown() {
            return Vec::new();
        }
        let mut state = self.state.lock();
        if self.is_shutdown() {
            return Vec::new();
        }
        let expired = state.store.prune_expired(tokio::time::Instant::now());
        state.cleanup_pruned_pending(expired)
    }

    #[cfg(test)]
    pub(crate) fn pending_count(&self) -> usize {
        self.state.lock().store.list_pending().len()
    }

    #[cfg(test)]
    pub(crate) fn pending_meta_len(&self) -> usize {
        self.state.lock().pending_meta.len()
    }

    /// 两阶段裁决起点：保持条目留在台账并标记 `in_flight = true`，
    /// 使在途异步验证/补写期间的断连、撤权、换代与清理仍能命中该条目并递增 epoch。
    #[cfg(test)]
    pub(crate) fn begin_pending_decision(
        &self,
        grant_id: &str,
        source_device_id: Option<&str>,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
    ) -> Result<Option<PendingGrantLease>, PendingTakeError> {
        self.begin_pending_decision_bound(
            grant_id,
            source_device_id,
            pane_id,
            agent_id,
            generation,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_pending_decision_bound(
        &self,
        grant_id: &str,
        source_device_id: Option<&str>,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        deps: Option<&NodeExecDeps>,
        incoming_stream_id: Option<&str>,
    ) -> Result<Option<PendingGrantLease>, PendingTakeError> {
        if self.is_shutdown() || deps.is_some_and(|d| !d.write_receipts.is_session_live()) {
            return Ok(None);
        }
        // 先在不持 agent_streams 时定位 source_device_id，再按 agent_streams -> write_receipts -> grants 严格锁序执行。
        let target_device_id = if let Some(dev) = source_device_id {
            dev.to_owned()
        } else {
            let state = self.state.lock();
            let Some(existing) = state.store.get_pending(grant_id) else {
                return Ok(None);
            };
            existing.key.source_device_id.clone()
        };
        let streams_guard = deps.map(|d| d.agent_streams.lock());
        let stream_precheck = deps.map(|d| {
            let peer_ok = d
                .peer_registry
                .get(&target_device_id)
                .is_some_and(|p| p.online && !p.incompatible_version);
            let open_stream_id = streams_guard
                .as_ref()
                .and_then(|streams| streams.open_stream_id(&target_device_id));
            let conn_epoch = d.write_receipts.current_epoch(&target_device_id);
            (peer_ok, open_stream_id, conn_epoch)
        });
        let mut state = self.state.lock();
        if self.is_shutdown() || deps.is_some_and(|d| !d.write_receipts.is_session_live()) {
            return Ok(None);
        }
        let Some(existing) = state.store.get_pending(grant_id).cloned() else {
            return Ok(None);
        };
        let dev_ok = source_device_id.is_none_or(|d| existing.key.source_device_id == d);
        if !dev_ok
            || existing.key.pane_id != pane_id
            || existing.key.agent_id != agent_id
            || existing.key.generation != generation
        {
            return Err(PendingTakeError::Mismatch);
        }
        let now = tokio::time::Instant::now();
        let Some(meta) = state.pending_meta.get(grant_id).cloned() else {
            let _ = state.store.take_pending(grant_id, now);
            return Err(PendingTakeError::Expired(Box::new(existing)));
        };
        if meta.in_flight {
            return Err(PendingTakeError::InFlight);
        }
        if now.saturating_duration_since(existing.created_at) >= PENDING_GRANT_TTL {
            if let Some(m) = state.pending_meta.remove(grant_id) {
                state.record_removed_binding(grant_id, &m);
            }
            let _ = state.store.take_pending(grant_id, now);
            return Err(PendingTakeError::Expired(Box::new(existing)));
        }
        let current_epochs =
            state.epochs_for(&existing.key.source_device_id, &existing.key.pane_id);
        if meta.epochs != current_epochs {
            if let Some(m) = state.pending_meta.remove(grant_id) {
                state.record_removed_binding(grant_id, &m);
            }
            let _ = state.store.take_pending(grant_id, now);
            return Err(PendingTakeError::Expired(Box::new(existing)));
        }
        if let (Some((peer_ok, open_sid, cur_epoch)), Some(bound_sid), Some(bound_epoch)) = (
            stream_precheck.as_ref(),
            meta.stream_id.as_deref(),
            meta.conn_epoch,
        ) {
            let stream_ok = open_sid.as_deref() == Some(bound_sid);
            if !*peer_ok || !stream_ok || *cur_epoch != bound_epoch {
                if let Some(m) = state.pending_meta.remove(grant_id) {
                    state.record_removed_binding(grant_id, &m);
                }
                let _ = state.store.take_pending(grant_id, now);
                return Err(PendingTakeError::Expired(Box::new(existing)));
            }
        }
        if let (Some(in_sid), Some(bound_sid)) = (incoming_stream_id, meta.stream_id.as_deref()) {
            if in_sid != bound_sid {
                return Err(PendingTakeError::Mismatch);
            }
        }
        let meta_mut = state.pending_meta.get_mut(grant_id).expect("checked");
        meta_mut.in_flight = true;
        let epochs = meta_mut.epochs;
        let stream_id = meta_mut.stream_id.clone();
        let conn_epoch = meta_mut.conn_epoch;
        Ok(Some(PendingGrantLease {
            item: existing,
            epochs,
            stream_id,
            conn_epoch,
        }))
    }

    pub(crate) fn release_in_flight_on_drop(&self, grant_id: &str, epochs: GrantEpochs) {
        let mut state = self.state.lock();
        if let Some(meta) = state.pending_meta.get_mut(grant_id) {
            if meta.epochs == epochs && meta.in_flight {
                if meta.write_started {
                    // 已开始写 PTY 的 pending 被 cancel/drop 时必须销毁，严禁重置为可重放等待态。
                    state.pending_meta.remove(grant_id);
                    let _ = state
                        .store
                        .take_pending(grant_id, tokio::time::Instant::now());
                } else {
                    meta.in_flight = false;
                }
            }
        }
    }

    pub(crate) fn is_pending_lease_valid(&self, lease: &PendingGrantLease) -> bool {
        let state = self.state.lock();
        Self::is_pending_lease_valid_locked(&state, lease)
    }

    pub(crate) fn is_pending_lease_valid_with_deps(
        &self,
        deps: &NodeExecDeps,
        lease: &PendingGrantLease,
    ) -> bool {
        if self.is_shutdown() || !deps.write_receipts.is_session_live() {
            return false;
        }
        if let (Some(ref sid), Some(ep)) = (&lease.stream_id, lease.conn_epoch) {
            let streams = deps.agent_streams.lock();
            let peer_ok = deps
                .peer_registry
                .get(&lease.item.key.source_device_id)
                .is_some_and(|p| p.online && !p.incompatible_version);
            if !peer_ok
                || !streams.matches_open_stream(&lease.item.key.source_device_id, sid)
                || deps
                    .write_receipts
                    .current_epoch(&lease.item.key.source_device_id)
                    != ep
            {
                return false;
            }
            let state = self.state.lock();
            !self.is_shutdown()
                && deps.write_receipts.is_session_live()
                && Self::is_pending_lease_valid_locked(&state, lease)
        } else {
            let state = self.state.lock();
            !self.is_shutdown()
                && deps.write_receipts.is_session_live()
                && Self::is_pending_lease_valid_locked(&state, lease)
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_lease_write_started_if_valid(
        &self,
        deps: &NodeExecDeps,
        lease: &PendingGrantLease,
    ) -> bool {
        let streams_guard = lease.stream_id.as_ref().map(|_| deps.agent_streams.lock());
        if let (Some(streams), Some(sid), Some(ep)) = (
            streams_guard.as_ref(),
            lease.stream_id.as_deref(),
            lease.conn_epoch,
        ) {
            let peer_ok = deps
                .peer_registry
                .get(&lease.item.key.source_device_id)
                .is_some_and(|p| p.online && !p.incompatible_version);
            if !peer_ok
                || !streams.matches_open_stream(&lease.item.key.source_device_id, sid)
                || deps
                    .write_receipts
                    .current_epoch(&lease.item.key.source_device_id)
                    != ep
            {
                return false;
            }
        }
        self.mark_lease_write_started_if_valid_locked_only(lease)
    }

    /// 供调用方在已持有外层 `agent_streams` 等线性化临界区时仅锁 `self.state` 校验并置位 `write_started`。
    pub(crate) fn mark_lease_write_started_if_valid_locked_only(
        &self,
        lease: &PendingGrantLease,
    ) -> bool {
        let mut state = self.state.lock();
        if !Self::is_pending_lease_valid_locked(&state, lease) {
            return false;
        }
        if let Some(meta) = state.pending_meta.get_mut(&lease.item.grant_id) {
            meta.write_started = true;
            true
        } else {
            false
        }
    }

    fn is_pending_lease_valid_locked(state: &GrantLedgerState, lease: &PendingGrantLease) -> bool {
        state.store.get_pending(&lease.item.grant_id).is_some()
            && state
                .pending_meta
                .get(&lease.item.grant_id)
                .is_some_and(|m| {
                    m.in_flight
                        && m.epochs == lease.epochs
                        && m.stream_id == lease.stream_id
                        && m.conn_epoch == lease.conn_epoch
                })
            && state.epochs_match(&lease.item.key, lease.epochs)
    }

    /// 消费并清理仍在途的租约；返回 `false` 表示该条目已被断连/撤权/换代提前撤销。
    pub(crate) fn abort_pending_lease(&self, lease: &PendingGrantLease) -> bool {
        let mut state = self.state.lock();
        let valid = Self::is_pending_lease_valid_locked(&state, lease);
        if valid {
            state.pending_meta.remove(&lease.item.grant_id);
            let _ = state
                .store
                .take_pending(&lease.item.grant_id, tokio::time::Instant::now());
        }
        valid
    }

    fn cleanup_lease_pending_locked(state: &mut GrantLedgerState, lease: &PendingGrantLease) {
        state.pending_meta.remove(&lease.item.grant_id);
        let _ = state
            .store
            .take_pending(&lease.item.grant_id, tokio::time::Instant::now());
    }

    #[cfg(test)]
    pub(crate) fn commit_pending_with_check(
        &self,
        lease: &PendingGrantLease,
        check: impl FnOnce() -> bool,
    ) -> CommitPendingOutcome {
        let mut state = self.state.lock();
        if !Self::is_pending_lease_valid_locked(&state, lease) {
            Self::cleanup_lease_pending_locked(&mut state, lease);
            return CommitPendingOutcome::AlreadyRevoked;
        }
        let ok = check();
        Self::cleanup_lease_pending_locked(&mut state, lease);
        if !ok {
            return CommitPendingOutcome::VerificationFailed;
        }
        if lease.item.key.agent_id != ANTIGRAVITY_CLI_ID {
            state.revoked_grants.remove(&lease.item.key);
            state.store.grant(lease.item.key.clone());
        }
        CommitPendingOutcome::Committed
    }

    /// 先做无锁快检，再在完全无锁状态下执行慢速外部复验（`peers.json` + 跨进程 `PeerAccessStamp` + 前台实况），
    /// 最后按 `agent_streams -> PeerRegistry -> WriteReceiptCache -> AgentStateRegistry -> grants.state`
    /// 严格锁序纯内存复核并原子核验 `peer_access_stamp_matches` 后落授权。
    pub(crate) fn commit_pending_with_stream_check(
        &self,
        deps: &NodeExecDeps,
        lease: &PendingGrantLease,
        check: impl FnOnce() -> bool,
    ) -> CommitPendingOutcome {
        if !self.is_pending_lease_valid_with_deps(deps, lease) {
            let mut state = self.state.lock();
            Self::cleanup_lease_pending_locked(&mut state, lease);
            return CommitPendingOutcome::AlreadyRevoked;
        }
        let access_epoch_before = deps.access_epoch.load(Ordering::SeqCst);
        let Ok((cfg_after, access_stamp)) = load_peer_access_with_stamp(&deps.access_dir) else {
            let mut state = self.state.lock();
            Self::cleanup_lease_pending_locked(&mut state, lease);
            return CommitPendingOutcome::AlreadyRevoked;
        };
        if !is_peer_control_allowed(
            &cfg_after,
            &lease.item.key.source_device_id,
            &lease.item.key.agent_id,
        ) {
            let mut state = self.state.lock();
            let valid_before_cleanup = Self::is_pending_lease_valid_locked(&state, lease);
            Self::cleanup_lease_pending_locked(&mut state, lease);
            return if valid_before_cleanup {
                CommitPendingOutcome::VerificationFailed
            } else {
                CommitPendingOutcome::AlreadyRevoked
            };
        }
        let ok = check();
        if !ok {
            let mut state = self.state.lock();
            let valid_before_cleanup = Self::is_pending_lease_valid_locked(&state, lease);
            Self::cleanup_lease_pending_locked(&mut state, lease);
            return if valid_before_cleanup {
                CommitPendingOutcome::VerificationFailed
            } else {
                CommitPendingOutcome::AlreadyRevoked
            };
        }
        let streams_guard = lease.stream_id.as_ref().map(|_| deps.agent_streams.lock());
        if let (Some(streams), Some(sid), Some(ep)) = (
            streams_guard.as_ref(),
            lease.stream_id.as_deref(),
            lease.conn_epoch,
        ) {
            let peer_ok = deps
                .peer_registry
                .get(&lease.item.key.source_device_id)
                .is_some_and(|p| p.online && !p.incompatible_version);
            let stream_ok = streams.matches_open_stream(&lease.item.key.source_device_id, sid);
            let epoch_ok = deps
                .write_receipts
                .current_epoch(&lease.item.key.source_device_id)
                == ep;
            if !peer_ok || !stream_ok || !epoch_ok {
                let mut state = self.state.lock();
                Self::cleanup_lease_pending_locked(&mut state, lease);
                return CommitPendingOutcome::AlreadyRevoked;
            }
        }
        if !super::node::is_live_registry_instance(
            &deps.state_registry,
            &lease.item.key.pane_id,
            &lease.item.key.agent_id,
            &lease.item.key.generation,
        ) {
            let mut state = self.state.lock();
            Self::cleanup_lease_pending_locked(&mut state, lease);
            return CommitPendingOutcome::AlreadyRevoked;
        }
        let mut state = self.state.lock();
        if self.is_shutdown()
            || !deps.write_receipts.is_session_live()
            || deps.access_epoch.load(Ordering::SeqCst) != access_epoch_before
            || !peer_access_stamp_matches(&deps.access_dir, &access_stamp)
            || !Self::is_pending_lease_valid_locked(&state, lease)
        {
            Self::cleanup_lease_pending_locked(&mut state, lease);
            return CommitPendingOutcome::AlreadyRevoked;
        }
        Self::cleanup_lease_pending_locked(&mut state, lease);
        if lease.item.key.agent_id != ANTIGRAVITY_CLI_ID {
            state.revoked_grants.remove(&lease.item.key);
            state.store.grant(lease.item.key.clone());
        }
        CommitPendingOutcome::Committed
    }

    pub(crate) fn remove_pending_if_matching(
        &self,
        source_device_id: Option<&str>,
        sync: &PeerGrantSync,
        expected_stream_id: Option<&str>,
    ) -> bool {
        let mut state = self.state.lock();
        let Some(existing) = state.store.get_pending(&sync.grant_id).cloned() else {
            return false;
        };
        let dev_ok = source_device_id.is_none_or(|d| existing.key.source_device_id == d);
        if !dev_ok
            || existing.key.pane_id != sync.pane_id
            || existing.key.agent_id != sync.agent_id
            || existing.key.generation != sync.generation
        {
            return false;
        }
        let Some(meta) = state.pending_meta.get(&sync.grant_id) else {
            return false;
        };
        if meta.in_flight || meta.write_started || !state.epochs_match(&existing.key, meta.epochs) {
            return false;
        }
        if expected_stream_id.is_some() && meta.stream_id.as_deref() != expected_stream_id {
            return false;
        }
        state.pending_meta.remove(&sync.grant_id);
        let _ = state
            .store
            .take_pending(&sync.grant_id, tokio::time::Instant::now());
        true
    }

    pub fn revoke_device(&self, source_device_id: &str) -> Vec<PendingRemoteGrant> {
        let out = {
            let mut state = self.state.lock();
            state.bump_device_epoch(source_device_id);
            state
                .revoked_grants
                .retain(|k| k.source_device_id != source_device_id);
            let revoked = state.store.revoke_device(source_device_id);
            state.cleanup_pruned_pending(revoked)
        };
        self.clear_outbox_for_device(source_device_id);
        out
    }

    pub fn revoke_tab(&self, pane_id: &str, generation: Option<&str>) -> Vec<PendingRemoteGrant> {
        let mut state = self.state.lock();
        state.bump_pane_epoch(pane_id);
        state
            .revoked_grants
            .retain(|k| !(k.pane_id == pane_id && generation.is_none_or(|g| k.generation == g)));
        let revoked = state.store.revoke_tab(pane_id, generation);
        state.cleanup_pruned_pending(revoked)
    }

    pub fn revoke_disallowed(&self, cfg: &PeerAccessConfig) -> Vec<PendingRemoteGrant> {
        let mut state = self.state.lock();
        if !cfg.enabled || cfg.devices.is_empty() {
            state.grant_epoch = state.grant_epoch.saturating_add(1);
            state.device_epochs.bump_all_and_clear();
        } else {
            let mut affected_devs = HashSet::new();
            let mut has_surviving_pending = false;
            let mut surviving_pending_devs = HashSet::new();
            for item in state.store.list_pending() {
                if !is_peer_control_allowed(cfg, &item.key.source_device_id, &item.key.agent_id) {
                    affected_devs.insert(item.key.source_device_id);
                } else {
                    has_surviving_pending = true;
                    surviving_pending_devs.insert(item.key.source_device_id);
                }
            }
            // 非 Control 设备（或无存续 pending 的受限白名单设备）推进其 device_epoch 以拦截在途 create_pending。
            for (dev, pol) in &cfg.devices {
                if pol.mode != PeerAccessMode::Control
                    || (!pol.agents.is_empty() && !surviving_pending_devs.contains(dev))
                {
                    affected_devs.insert(dev.clone());
                }
            }
            if let Some(prev) = state.last_disallowed_cfg.as_ref() {
                for (dev, prev_pol) in &prev.devices {
                    if prev_pol.mode != PeerAccessMode::Control {
                        continue;
                    }
                    let restricted = match cfg.devices.get(dev) {
                        None => true,
                        Some(new_pol) => {
                            new_pol.mode != PeerAccessMode::Control
                                || (!new_pol.agents.is_empty()
                                    && (prev_pol.agents.is_empty()
                                        || prev_pol
                                            .agents
                                            .iter()
                                            .any(|a| !new_pol.agents.contains(a))))
                        }
                    };
                    if restricted {
                        affected_devs.insert(dev.clone());
                    }
                }
            } else if !has_surviving_pending {
                // 首次调用且无现存可保留 pending 时同步推进 grant_epoch，覆盖被整条移出白名单的在途请求。
                state.grant_epoch = state.grant_epoch.saturating_add(1);
            }
            for dev in affected_devs {
                state
                    .device_epochs
                    .bump_with_pins(&dev, surviving_pending_devs.iter().map(String::as_str));
            }
        }
        state.last_disallowed_cfg = Some(cfg.clone());
        let revoked = state.store.revoke_disallowed(cfg);
        state.cleanup_pruned_pending(revoked)
    }

    pub fn clear(&self) -> Vec<PendingRemoteGrant> {
        let out = {
            let mut state = self.state.lock();
            state.grant_epoch = state.grant_epoch.saturating_add(1);
            state.device_epochs.bump_all_and_clear();
            state.pane_epochs.bump_all_and_clear();
            state.revoked_grants.clear();
            state.last_disallowed_cfg = None;
            state.recent_removed_bindings.clear();
            state.recent_removed_order.clear();
            let meta_map = std::mem::take(&mut state.pending_meta);
            state
                .store
                .clear()
                .into_iter()
                .filter(|item| {
                    !meta_map
                        .get(&item.grant_id)
                        .is_some_and(|m| m.write_started)
                })
                .collect()
        };
        self.clear_outbox();
        out
    }

    pub(crate) fn set_shutdown(&self, shutdown: watch::Receiver<bool>) {
        let expired_now = *shutdown.borrow();
        *self.shutdown.lock() = Some(shutdown);
        if expired_now {
            self.clear_outbox();
        }
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        self.shutdown.lock().as_ref().is_some_and(|rx| *rx.borrow())
    }

    pub(crate) fn take_removed_binding(&self, grant_id: &str) -> (Option<String>, Option<u64>) {
        let mut state = self.state.lock();
        if let Some(pos) = state
            .recent_removed_order
            .iter()
            .position(|id| id == grant_id)
        {
            state.recent_removed_order.remove(pos);
        }
        state
            .recent_removed_bindings
            .remove(grant_id)
            .unwrap_or((None, None))
    }

    #[cfg(test)]
    pub(crate) fn removed_bindings_counts(&self) -> (usize, usize) {
        let state = self.state.lock();
        (
            state.recent_removed_bindings.len(),
            state.recent_removed_order.len(),
        )
    }

    #[cfg(test)]
    pub(crate) const fn recent_removed_bindings_limit() -> usize {
        RECENT_REMOVED_BINDINGS_LIMIT
    }

    pub(crate) fn clear_outbox_for_device(&self, target_device_id: &str) {
        let mut ob = self.outbox.lock();
        let keys: Vec<TerminalGrantOutboxKey> = ob
            .entries
            .keys()
            .filter(|k| k.target_device_id == target_device_id)
            .cloned()
            .collect();
        for k in keys {
            ob.remove(&k);
        }
    }

    pub(crate) fn clear_outbox(&self) {
        let mut ob = self.outbox.lock();
        ob.entries.clear();
        ob.order.clear();
    }

    /// 仅当当前激活的 `shutdown` 句柄与 `expected` 为同一通道时清空 outbox，
    /// 防止旧 `PeerPump` 停机收尾误清共享 `PeerShared` 上新 runtime 的活跃终局待发队列。
    pub(crate) fn clear_outbox_if_shutdown_matches(&self, expected: &watch::Receiver<bool>) {
        let matches = self
            .shutdown
            .lock()
            .as_ref()
            .is_some_and(|cur| cur.same_channel(expected));
        if matches {
            self.clear_outbox();
        }
    }

    #[cfg(test)]
    pub(crate) fn outbox_len(&self) -> usize {
        self.outbox.lock().entries.len()
    }

    #[cfg(test)]
    pub(crate) const fn terminal_grant_max_attempts() -> u32 {
        TERMINAL_GRANT_MAX_ATTEMPTS
    }

    fn make_outbox_pre_send_guard(
        &self,
        ctx: &TerminalGrantOutboxCtx,
        entry: &TerminalGrantOutboxEntry,
    ) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let ctx_g = ctx.clone();
        let entry_g = entry.clone();
        let shutdown_g = self.shutdown.lock().clone();
        Arc::new(move || {
            if shutdown_g.as_ref().is_some_and(|rx| *rx.borrow()) {
                return false;
            }
            is_outbox_entry_valid(&ctx_g, &entry_g)
        })
    }

    /// 任一仍有效的终局授权 outbox 条目因容量淘汰、TTL 过期或重试耗尽而被丢弃时，
    /// 绝不重放 PTY 写入，按严格锁序保守关闭该设备会话、清理本端远端投影/待决请求/起源台账、
    /// 派发本地终局与合成 `Bye` 并补发远端 `Bye`，迫使双方保守结算在途状态。
    fn settle_failed_outbox_devices(
        &self,
        sender: &Arc<dyn PeerSender>,
        ctx: &TerminalGrantOutboxCtx,
        devices: HashSet<String>,
    ) {
        if devices.is_empty() || self.is_shutdown() {
            return;
        }
        for dev in devices {
            if self.is_shutdown() {
                return;
            }
            // 严格锁序：agent_streams -> peer_registry -> remote_agents -> pending_requests
            // -> write_receipts -> grants.state -> outbox（绝不持 outbox 跨上述锁；
            // grant_origins 与 UI emit 在释放 agent_streams 后执行，与 PeerPump 逐字一致）。
            let (revoked, bye_stamp) = {
                let mut streams = ctx.agent_streams.lock();
                ctx.peer_registry.mark_offline(&dev);
                ctx.remote_agents.set_device_online(&dev, false);
                ctx.pending_requests
                    .fail_device(&dev, PeerErrorCode::StaleInstance);
                ctx.access_epoch.fetch_add(1, Ordering::SeqCst);
                ctx.write_receipts.bump_device_epoch(&dev);
                let revoked = self.revoke_device(&dev);
                streams.close_device(&dev);
                let stamp = streams.next_projection_stamp();
                (revoked, stamp)
            };
            sender.purge_queued_for(&dev, None);
            sender.send_urgent(
                &dev,
                PeerFrameV2::Bye(PeerByeV2 {
                    reason: PeerByeReason::Shutdown,
                }),
            );
            let frame_emitter = ctx.peer_frame_emitter.lock().clone();
            if let Some(ref emit_frame) = frame_emitter {
                for item in revoked {
                    let sync = PeerGrantSync {
                        grant_id: item.grant_id,
                        pane_id: item.key.pane_id,
                        agent_id: item.key.agent_id,
                        generation: item.key.generation,
                        action: PeerGrantAction::Resolved(PeerGrantResolution::Expired),
                    };
                    emit_frame(&super::events::PeerFrameEvent {
                        from_device_id: item.key.source_device_id,
                        direction: "local_exec",
                        frame: grant_sync_ui_frame(&sync),
                    });
                }
            }
            super::bridge::fail_origins_for_device_with_handles(
                &ctx.grant_origins,
                &ctx.early_grant_resolutions,
                &ctx.grant_resolved_tx,
                &ctx.grant_resolved_emitter,
                &dev,
            );
            if let (Some(stamp), Some(emit_frame)) = (bye_stamp, frame_emitter) {
                emit_frame(&super::events::PeerFrameEvent {
                    from_device_id: dev,
                    direction: "incoming",
                    frame: super::events::synthetic_bye_value("offline", &stamp),
                });
            }
        }
    }

    fn upsert_outbox_entry_with_settlement(
        self: &Arc<Self>,
        sender: &Arc<dyn PeerSender>,
        ctx: &TerminalGrantOutboxCtx,
        key: TerminalGrantOutboxKey,
        entry: TerminalGrantOutboxEntry,
        spawn_driver_if_needed: bool,
    ) -> bool {
        if self.is_shutdown() || !is_outbox_entry_valid(ctx, &entry) {
            self.outbox.lock().remove(&key);
            return false;
        }
        // 绝不在持有 `outbox` 锁期间调用 `is_outbox_entry_valid`、`grants.state` 或 `sender.*`。
        let (expired, candidates_to_validate) = {
            let mut ob = self.outbox.lock();
            let expired = ob.prune_expired(Instant::now());
            let to_validate = if ob.entries.len() >= MAX_TERMINAL_GRANT_OUTBOX
                && !ob.entries.contains_key(&key)
            {
                ob.entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            (expired, to_validate)
        };

        let mut settle_devs: HashSet<String> = HashSet::new();
        for exp in expired {
            if !self.is_shutdown() && is_outbox_entry_valid(ctx, &exp) {
                settle_devs.insert(exp.target_device_id);
            }
        }
        let invalid_keys: Vec<(TerminalGrantOutboxKey, Instant)> = candidates_to_validate
            .into_iter()
            .filter(|(_, e)| !is_outbox_entry_valid(ctx, e))
            .map(|(k, e)| (k, e.created_at))
            .collect();

        // 严格锁序：agent_streams -> peer_registry -> write_receipts -> outbox。
        // 在持有 `agent_streams` 线性化复核新条目仍有效后再入槽/淘汰，确保已断连/失效条目绝不淘汰无辜对端的活跃条目。
        let (evicted, should_spawn, inserted) = {
            let streams = ctx.agent_streams.lock();
            let entry_valid =
                !self.is_shutdown() && is_outbox_entry_valid_locked(&streams, ctx, &entry);
            let mut ob = self.outbox.lock();
            for (ik, created_at) in invalid_keys {
                if ob
                    .entries
                    .get(&ik)
                    .is_some_and(|cur| cur.created_at == created_at)
                {
                    ob.remove(&ik);
                }
            }
            if !entry_valid {
                ob.remove(&key);
                (Vec::new(), false, false)
            } else {
                let evicted = ob.upsert_returning_evicted(key, entry);
                let spawn = if spawn_driver_if_needed && !ob.driver_running {
                    ob.driver_running = true;
                    true
                } else {
                    false
                };
                (evicted, spawn, true)
            }
        };

        for ev in evicted {
            if !self.is_shutdown() && is_outbox_entry_valid(ctx, &ev) {
                settle_devs.insert(ev.target_device_id);
            }
        }
        if !settle_devs.is_empty() {
            self.settle_failed_outbox_devices(sender, ctx, settle_devs);
        }
        if should_spawn {
            self.spawn_outbox_driver(Arc::clone(sender), ctx.clone());
        }
        inserted
    }

    fn handle_ack_failure(
        self: &Arc<Self>,
        sender: &Arc<dyn PeerSender>,
        ctx: &TerminalGrantOutboxCtx,
        key: &TerminalGrantOutboxKey,
        created_at: Instant,
        seq: u64,
    ) {
        let entry_snapshot = {
            let ob = self.outbox.lock();
            ob.entries
                .get(key)
                .filter(|cur| cur.created_at == created_at && cur.in_flight_seq == Some(seq))
                .cloned()
        };
        let Some(entry_snapshot) = entry_snapshot else {
            return;
        };
        let still_valid = !self.is_shutdown() && is_outbox_entry_valid(ctx, &entry_snapshot);
        let (settle_dev, should_spawn) = {
            let mut ob = self.outbox.lock();
            let Some(cur) = ob.entries.get_mut(key) else {
                return;
            };
            if cur.created_at != created_at || cur.in_flight_seq != Some(seq) {
                return;
            }
            cur.in_flight_seq = None;
            if !still_valid {
                ob.remove(key);
                (None, false)
            } else {
                cur.attempts = cur.attempts.saturating_add(1);
                let exhausted = cur.attempts >= TERMINAL_GRANT_MAX_ATTEMPTS
                    || Instant::now().saturating_duration_since(cur.created_at)
                        >= TERMINAL_GRANT_OUTBOX_TTL;
                if exhausted {
                    ob.remove(key);
                    (Some(entry_snapshot.target_device_id), false)
                } else if !ob.driver_running {
                    ob.driver_running = true;
                    (None, true)
                } else {
                    (None, false)
                }
            }
        };
        if let Some(dev) = settle_dev {
            let mut devs = HashSet::new();
            devs.insert(dev);
            self.settle_failed_outbox_devices(sender, ctx, devs);
        } else if should_spawn {
            self.spawn_outbox_driver(Arc::clone(sender), ctx.clone());
        }
    }

    fn spawn_ack_watcher(
        self: &Arc<Self>,
        sender: Arc<dyn PeerSender>,
        ctx: TerminalGrantOutboxCtx,
        key: TerminalGrantOutboxKey,
        created_at: Instant,
        seq: u64,
        ack_rx: PeerSendAck,
    ) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.handle_ack_failure(&sender, &ctx, &key, created_at, seq);
            return;
        };
        let grants = Arc::clone(self);
        handle.spawn(async move {
            match ack_rx.await {
                Ok(Ok(())) => {
                    let mut ob = grants.outbox.lock();
                    if ob.entries.get(&key).is_some_and(|cur| {
                        cur.created_at == created_at && cur.in_flight_seq == Some(seq)
                    }) {
                        ob.remove(&key);
                    }
                }
                Ok(Err(_)) | Err(_) => {
                    grants.handle_ack_failure(&sender, &ctx, &key, created_at, seq);
                }
            }
        });
    }

    pub(crate) fn send_or_queue_terminal_grant_resolution(
        self: &Arc<Self>,
        sender: &Arc<dyn PeerSender>,
        ctx: &TerminalGrantOutboxCtx,
        target_device_id: &str,
        sync: PeerGrantSync,
        expected_stream_id: Option<String>,
        expected_conn_epoch: Option<u64>,
    ) {
        let key = TerminalGrantOutboxKey {
            target_device_id: target_device_id.to_owned(),
            grant_id: sync.grant_id.clone(),
        };
        let mut candidate = TerminalGrantOutboxEntry {
            target_device_id: target_device_id.to_owned(),
            sync,
            expected_stream_id,
            expected_conn_epoch,
            created_at: Instant::now(),
            attempts: 0,
            in_flight_seq: None,
        };
        if self.is_shutdown() || !is_outbox_entry_valid(ctx, &candidate) {
            self.outbox.lock().remove(&key);
            return;
        }
        let guard = self.make_outbox_pre_send_guard(ctx, &candidate);
        match sender.send_to_checked_acked(
            target_device_id,
            PeerFrameV2::GrantSync(candidate.sync.clone()),
            Some(guard),
        ) {
            Ok(None) => {
                self.outbox.lock().remove(&key);
            }
            Ok(Some(ack_rx)) => {
                if self.is_shutdown() || !is_outbox_entry_valid(ctx, &candidate) {
                    self.outbox.lock().remove(&key);
                    return;
                }
                let seq = self.next_in_flight_seq.fetch_add(1, Ordering::SeqCst) + 1;
                let created_at = candidate.created_at;
                candidate.in_flight_seq = Some(seq);
                if self.upsert_outbox_entry_with_settlement(
                    sender,
                    ctx,
                    key.clone(),
                    candidate,
                    false,
                ) {
                    self.spawn_ack_watcher(
                        Arc::clone(sender),
                        ctx.clone(),
                        key,
                        created_at,
                        seq,
                        ack_rx,
                    );
                }
            }
            Err(_) => {
                if self.is_shutdown() || !is_outbox_entry_valid(ctx, &candidate) {
                    self.outbox.lock().remove(&key);
                    return;
                }
                let _ = self.upsert_outbox_entry_with_settlement(sender, ctx, key, candidate, true);
            }
        }
    }

    fn spawn_outbox_driver(
        self: &Arc<Self>,
        sender: Arc<dyn PeerSender>,
        ctx: TerminalGrantOutboxCtx,
    ) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.outbox.lock().driver_running = false;
            return;
        };
        let grants = Arc::clone(self);
        handle.spawn(async move {
            struct DriverResetGuard {
                grants: Arc<RemoteGrantManager>,
                armed: bool,
            }
            impl Drop for DriverResetGuard {
                fn drop(&mut self) {
                    if self.armed {
                        self.grants.outbox.lock().driver_running = false;
                    }
                }
            }
            let mut guard = DriverResetGuard {
                grants: Arc::clone(&grants),
                armed: true,
            };
            let mut backoff = TERMINAL_GRANT_RETRY_INITIAL;
            loop {
                let shutdown_rx = grants.shutdown.lock().clone();
                if let Some(mut rx) = shutdown_rx {
                    if *rx.borrow() {
                        grants.clear_outbox_if_shutdown_matches(&rx);
                        break;
                    }
                    let wait_shutdown = async {
                        while !*rx.borrow() {
                            if rx.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                        }
                    };
                    tokio::select! {
                        biased;
                        _ = wait_shutdown => {
                            grants.clear_outbox_if_shutdown_matches(&rx);
                            break;
                        }
                        _ = tokio::time::sleep(backoff) => {}
                    }
                } else {
                    tokio::time::sleep(backoff).await;
                }
                grants.flush_terminal_grant_outbox_with_ctx(&sender, &ctx);
                {
                    let mut ob = grants.outbox.lock();
                    if ob.entries.is_empty() {
                        ob.driver_running = false;
                        guard.armed = false;
                        break;
                    }
                }
                backoff = (backoff * 2).min(TERMINAL_GRANT_RETRY_MAX);
            }
        });
    }

    pub(crate) fn flush_terminal_grant_outbox(
        self: &Arc<Self>,
        sender: &Arc<dyn PeerSender>,
        deps: &NodeExecDeps,
    ) {
        let ctx = TerminalGrantOutboxCtx::from_node_deps(deps);
        self.flush_terminal_grant_outbox_with_ctx(sender, &ctx);
    }

    pub(crate) fn flush_terminal_grant_outbox_with_ctx(
        self: &Arc<Self>,
        sender: &Arc<dyn PeerSender>,
        ctx: &TerminalGrantOutboxCtx,
    ) {
        if self.is_shutdown() {
            self.clear_outbox();
            return;
        }
        let (expired, snapshot): (
            Vec<TerminalGrantOutboxEntry>,
            Vec<(TerminalGrantOutboxKey, TerminalGrantOutboxEntry)>,
        ) = {
            let mut ob = self.outbox.lock();
            let expired = ob.prune_expired(Instant::now());
            let snap = ob
                .order
                .iter()
                .filter_map(|k| {
                    ob.entries
                        .get(k)
                        .filter(|e| e.in_flight_seq.is_none())
                        .cloned()
                        .map(|e| (k.clone(), e))
                })
                .collect();
            (expired, snap)
        };

        let mut expired_settle_devs: HashSet<String> = HashSet::new();
        for exp in expired {
            if !self.is_shutdown() && is_outbox_entry_valid(ctx, &exp) {
                expired_settle_devs.insert(exp.target_device_id);
            }
        }
        if !expired_settle_devs.is_empty() {
            self.settle_failed_outbox_devices(sender, ctx, expired_settle_devs);
        }

        let mut settle_devs: HashSet<String> = HashSet::new();
        for (key, entry) in snapshot {
            if self.is_shutdown() {
                self.clear_outbox();
                return;
            }
            if !is_outbox_entry_valid(ctx, &entry) {
                let mut ob = self.outbox.lock();
                if ob.entries.get(&key).is_some_and(|cur| {
                    cur.created_at == entry.created_at && cur.in_flight_seq.is_none()
                }) {
                    ob.remove(&key);
                }
                continue;
            }
            let guard = self.make_outbox_pre_send_guard(ctx, &entry);
            match sender.send_to_checked_acked(
                &entry.target_device_id,
                PeerFrameV2::GrantSync(entry.sync.clone()),
                Some(guard),
            ) {
                Ok(None) => {
                    let mut ob = self.outbox.lock();
                    if ob.entries.get(&key).is_some_and(|cur| {
                        cur.created_at == entry.created_at && cur.in_flight_seq.is_none()
                    }) {
                        ob.remove(&key);
                    }
                }
                Ok(Some(ack_rx)) => {
                    let seq = self.next_in_flight_seq.fetch_add(1, Ordering::SeqCst) + 1;
                    let marked = {
                        let mut ob = self.outbox.lock();
                        if let Some(cur) = ob.entries.get_mut(&key) {
                            if cur.created_at == entry.created_at && cur.in_flight_seq.is_none() {
                                cur.in_flight_seq = Some(seq);
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if marked {
                        self.spawn_ack_watcher(
                            Arc::clone(sender),
                            ctx.clone(),
                            key,
                            entry.created_at,
                            seq,
                            ack_rx,
                        );
                    }
                }
                Err(_) => {
                    let still_valid = !self.is_shutdown() && is_outbox_entry_valid(ctx, &entry);
                    let exhausted_dev = {
                        let mut ob = self.outbox.lock();
                        if let Some(cur) = ob.entries.get_mut(&key) {
                            if cur.created_at != entry.created_at || cur.in_flight_seq.is_some() {
                                None
                            } else if !still_valid {
                                ob.remove(&key);
                                None
                            } else {
                                cur.attempts = cur.attempts.saturating_add(1);
                                if cur.attempts >= TERMINAL_GRANT_MAX_ATTEMPTS {
                                    ob.remove(&key);
                                    Some(entry.target_device_id.clone())
                                } else {
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    };
                    if let Some(dev) = exhausted_dev {
                        settle_devs.insert(dev);
                    }
                }
            }
        }
        if !settle_devs.is_empty() {
            self.settle_failed_outbox_devices(sender, ctx, settle_devs);
        }
    }
}

#[derive(Debug)]
pub enum PendingTakeError {
    Mismatch,
    InFlight,
    Expired(Box<PendingRemoteGrant>),
}

struct InFlightPendingGuard {
    grants: Arc<RemoteGrantManager>,
    grant_id: String,
    epochs: GrantEpochs,
    armed: bool,
}

impl InFlightPendingGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InFlightPendingGuard {
    fn drop(&mut self) {
        if self.armed {
            self.grants
                .release_in_flight_on_drop(&self.grant_id, self.epochs);
        }
    }
}

/// 生成供前端 `peerSync.ts` 消费的扁平 `grant_sync` JSON 帧。
pub(crate) fn grant_sync_ui_frame(sync: &PeerGrantSync) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), serde_json::json!("grant_sync"));
    obj.insert("grant_id".into(), serde_json::json!(sync.grant_id));
    obj.insert("pane_id".into(), serde_json::json!(sync.pane_id));
    obj.insert("agent_id".into(), serde_json::json!(sync.agent_id));
    obj.insert("generation".into(), serde_json::json!(sync.generation));
    match &sync.action {
        PeerGrantAction::Decision { approved } => {
            obj.insert("action".into(), serde_json::json!("decision"));
            obj.insert("approved".into(), serde_json::json!(approved));
        }
        PeerGrantAction::Resolved(res) => {
            obj.insert("action".into(), serde_json::json!("resolved"));
            match res {
                PeerGrantResolution::Approved => {
                    obj.insert("status".into(), serde_json::json!("approved"));
                }
                PeerGrantResolution::ApprovedAndExecuted => {
                    obj.insert("status".into(), serde_json::json!("approved_and_executed"));
                }
                PeerGrantResolution::Denied => {
                    obj.insert("status".into(), serde_json::json!("denied"));
                }
                PeerGrantResolution::Expired => {
                    obj.insert("status".into(), serde_json::json!("expired"));
                }
                PeerGrantResolution::WriteFailed { code } => {
                    obj.insert("status".into(), serde_json::json!("write_failed"));
                    obj.insert(
                        "code".into(),
                        serde_json::to_value(code).unwrap_or_default(),
                    );
                }
            }
        }
    }
    serde_json::Value::Object(obj)
}

pub(crate) fn emit_local_grant_requested<R: Runtime>(
    app: &AppHandle<R>,
    registry: &PeerRegistry,
    item: &PendingRemoteGrant,
) {
    let device_name = registry
        .get(&item.key.source_device_id)
        .map(|p| p.device_name)
        .unwrap_or_else(|| item.key.source_device_id.clone());
    let payload = super::events::PeerFrameEvent {
        from_device_id: item.key.source_device_id.clone(),
        direction: "local_exec",
        frame: serde_json::json!({
            "type": "remote_grant_requested",
            "grant_id": item.grant_id,
            "device_id": item.key.source_device_id,
            "device_name": device_name,
            "pane_id": item.key.pane_id,
            "agent_id": item.key.agent_id,
            "generation": item.key.generation,
            "preview": item.preview,
        }),
    };
    let _ = app.emit(PEER_FRAME_EVENT, payload);
}

pub(crate) fn emit_local_grant_resolved<R: Runtime>(
    app: &AppHandle<R>,
    source_device_id: &str,
    sync: &PeerGrantSync,
) {
    let payload = super::events::PeerFrameEvent {
        from_device_id: source_device_id.to_owned(),
        direction: "local_exec",
        frame: grant_sync_ui_frame(sync),
    };
    let _ = app.emit(PEER_FRAME_EVENT, payload);
}

pub(crate) fn broadcast_expired_pending<R: Runtime>(
    app: Option<&AppHandle<R>>,
    sender: Option<&dyn PeerSender>,
    expired: Vec<PendingRemoteGrant>,
) {
    for item in expired {
        let sync = PeerGrantSync {
            grant_id: item.grant_id,
            pane_id: item.key.pane_id,
            agent_id: item.key.agent_id,
            generation: item.key.generation,
            action: PeerGrantAction::Resolved(PeerGrantResolution::Expired),
        };
        if let Some(s) = sender {
            let _ = s.try_send_to(
                &item.key.source_device_id,
                PeerFrameV2::GrantSync(sync.clone()),
            );
        }
        if let Some(a) = app {
            emit_local_grant_resolved(a, &item.key.source_device_id, &sync);
        }
    }
}

pub(crate) fn broadcast_expired_pending_with_outbox<R: Runtime>(
    app: Option<&AppHandle<R>>,
    sender: Option<&Arc<dyn PeerSender>>,
    grants: Option<&Arc<RemoteGrantManager>>,
    ctx: Option<&TerminalGrantOutboxCtx>,
    expired: Vec<PendingRemoteGrant>,
) {
    if grants.is_some_and(|gm| gm.is_shutdown())
        || ctx.is_some_and(|c| !c.write_receipts.is_session_live())
    {
        return;
    }
    for item in expired {
        let sync = PeerGrantSync {
            grant_id: item.grant_id.clone(),
            pane_id: item.key.pane_id,
            agent_id: item.key.agent_id,
            generation: item.key.generation,
            action: PeerGrantAction::Resolved(PeerGrantResolution::Expired),
        };
        match (sender, grants, ctx) {
            (Some(s), Some(gm), Some(outbox_ctx)) => {
                let (bound_sid, bound_ep) = gm.take_removed_binding(&item.grant_id);
                let (expected_stream_id, expected_conn_epoch) =
                    if bound_sid.is_some() || bound_ep.is_some() {
                        (bound_sid, bound_ep)
                    } else {
                        let streams = outbox_ctx.agent_streams.lock();
                        if let Some(sid) = streams.open_stream_id(&item.key.source_device_id) {
                            let ep = outbox_ctx
                                .write_receipts
                                .current_epoch(&item.key.source_device_id);
                            (Some(sid), Some(ep))
                        } else {
                            (None, None)
                        }
                    };
                gm.send_or_queue_terminal_grant_resolution(
                    s,
                    outbox_ctx,
                    &item.key.source_device_id,
                    sync.clone(),
                    expected_stream_id,
                    expected_conn_epoch,
                );
            }
            (Some(s), _, _) => {
                let _ = s.try_send_to(
                    &item.key.source_device_id,
                    PeerFrameV2::GrantSync(sync.clone()),
                );
            }
            (None, _, _) => {}
        }
        if let Some(a) = app {
            emit_local_grant_resolved(a, &item.key.source_device_id, &sync);
        }
    }
}

/// `peers.json` 变更或降级/收紧 `agents` 后立即撤销失效授权与待决请求，并广播 `Expired`。
#[cfg(test)]
pub(crate) fn reconcile_grants_with_access<R: Runtime>(
    app: Option<&AppHandle<R>>,
    sender: Option<&dyn PeerSender>,
    grants: &RemoteGrantManager,
    access_dir: &Path,
) -> PeerAccessConfig {
    let cfg = load_peer_access(access_dir);
    let revoked = grants.revoke_disallowed(&cfg);
    broadcast_expired_pending(app, sender, revoked);
    cfg
}

pub(crate) fn reconcile_grants_with_access_ctx<R: Runtime>(
    app: Option<&AppHandle<R>>,
    sender: Option<&Arc<dyn PeerSender>>,
    grants: &Arc<RemoteGrantManager>,
    ctx: Option<&TerminalGrantOutboxCtx>,
    access_dir: &Path,
) -> PeerAccessConfig {
    let cfg = load_peer_access(access_dir);
    let revoked = grants.revoke_disallowed(&cfg);
    broadcast_expired_pending_with_outbox(app, sender, Some(grants), ctx, revoked);
    cfg
}

/// 在 B 端统一裁决一笔跨机授权（支持 B 端本地点卡或 A 端发来 `GrantSync::Decision`）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn respond_on_executor<R: Runtime>(
    app: Option<AppHandle<R>>,
    sender: Arc<dyn PeerSender>,
    grants: Arc<RemoteGrantManager>,
    deps: NodeExecDeps,
    source_device_id: Option<&str>,
    grant_id: &str,
    pane_id: &str,
    agent_id: &str,
    generation: &str,
    approved: bool,
) -> Result<(), String> {
    respond_on_executor_bound(
        app,
        sender,
        grants,
        deps,
        source_device_id,
        grant_id,
        pane_id,
        agent_id,
        generation,
        approved,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn respond_on_executor_bound<R: Runtime>(
    app: Option<AppHandle<R>>,
    sender: Arc<dyn PeerSender>,
    grants: Arc<RemoteGrantManager>,
    deps: NodeExecDeps,
    source_device_id: Option<&str>,
    grant_id: &str,
    pane_id: &str,
    agent_id: &str,
    generation: &str,
    approved: bool,
    expected_stream_id: Option<&str>,
) -> Result<(), String> {
    if grants.is_shutdown() || !deps.write_receipts.is_session_live() {
        return Err("session_revoked".into());
    }
    let lease = match grants.begin_pending_decision_bound(
        grant_id,
        source_device_id,
        pane_id,
        agent_id,
        generation,
        Some(&deps),
        expected_stream_id,
    ) {
        Ok(Some(lease)) => lease,
        Ok(None) => {
            if grants.is_shutdown() || !deps.write_receipts.is_session_live() {
                return Err("session_revoked".into());
            }
            return Err("grant_not_found".into());
        }
        Err(PendingTakeError::Mismatch) => return Err("bad_request".into()),
        Err(PendingTakeError::InFlight) => return Err("grant_in_flight".into()),
        Err(PendingTakeError::Expired(expired)) => {
            let outbox_ctx = TerminalGrantOutboxCtx::from_node_deps(&deps);
            broadcast_expired_pending_with_outbox(
                app.as_ref(),
                Some(&sender),
                Some(&grants),
                Some(&outbox_ctx),
                vec![*expired],
            );
            return Err("grant_expired".into());
        }
    };

    let mut inflight_guard = InFlightPendingGuard {
        grants: grants.clone(),
        grant_id: lease.item.grant_id.clone(),
        epochs: lease.epochs,
        armed: true,
    };
    let item = lease.item.clone();

    let resolution = if !approved {
        let valid = grants.abort_pending_lease(&lease);
        inflight_guard.disarm();
        if !valid {
            return Err("grant_expired".into());
        }
        PeerGrantResolution::Denied
    } else if let Some(queued) = item.queued_input.clone() {
        let deps_exec = deps.clone();
        let grants_exec = grants.clone();
        let lease_exec = lease.clone();
        let join_res = tokio::task::spawn_blocking(move || {
            let key = &lease_exec.item.key;
            let cfg_ok =
                load_peer_access_with_stamp(&deps_exec.access_dir).is_ok_and(|(cfg, _)| {
                    is_peer_control_allowed(&cfg, &key.source_device_id, &key.agent_id)
                });
            if !cfg_ok || !grants_exec.is_pending_lease_valid_with_deps(&deps_exec, &lease_exec) {
                let _ = grants_exec.abort_pending_lease(&lease_exec);
                return PeerGrantResolution::Expired;
            }
            // 在 `PaneWriteGuard` 仍持有且 `PartialRemoteInput.armed == true` 期间提交授权：
            // 若提交复验失败或已被撤权/断连，返回 Ambiguous 且在释放 `_pane_guard` 之前先触发
            // `domain.quarantine_user_input()`，确保排队的用户 Enter 绝不插队提交残留文本。
            let post_commit = || -> Result<(), PeerErrorCode> {
                #[cfg(test)]
                if let Some(ref hook) = deps_exec.before_commit_grant_hook {
                    hook();
                }
                match grants_exec.commit_pending_with_stream_check(&deps_exec, &lease_exec, || {
                    verify_live_instance_sync(
                        &deps_exec,
                        &key.pane_id,
                        &key.agent_id,
                        &key.generation,
                    )
                    .is_ok()
                }) {
                    CommitPendingOutcome::Committed => Ok(()),
                    CommitPendingOutcome::AlreadyRevoked
                    | CommitPendingOutcome::VerificationFailed => Err(PeerErrorCode::Ambiguous),
                }
            };
            let write_res = execute_input_sync_with_stream_and_lease(
                &deps_exec,
                &grants_exec,
                &key.source_device_id,
                &key.pane_id,
                &key.agent_id,
                &key.generation,
                queued,
                false,
                Some(&lease_exec),
                None,
                Some(post_commit),
            );
            match write_res {
                Ok(_) => PeerGrantResolution::ApprovedAndExecuted,
                Err(PeerErrorCode::Ambiguous) => {
                    let _ = grants_exec.abort_pending_lease(&lease_exec);
                    PeerGrantResolution::WriteFailed {
                        code: PeerErrorCode::Ambiguous,
                    }
                }
                Err(code) => {
                    let cfg_now_ok = load_peer_access_with_stamp(&deps_exec.access_dir).is_ok_and(
                        |(cfg_now, _)| {
                            is_peer_control_allowed(&cfg_now, &key.source_device_id, &key.agent_id)
                        },
                    );
                    let revoked = !grants_exec
                        .is_pending_lease_valid_with_deps(&deps_exec, &lease_exec)
                        || !cfg_now_ok;
                    let _ = grants_exec.abort_pending_lease(&lease_exec);
                    if revoked {
                        PeerGrantResolution::Expired
                    } else {
                        // 写入失败绝不落授权。
                        PeerGrantResolution::WriteFailed { code }
                    }
                }
            }
        })
        .await;
        let res = match join_res {
            Ok(r) => r,
            Err(_) => {
                let _ = grants.abort_pending_lease(&lease);
                PeerGrantResolution::WriteFailed {
                    code: PeerErrorCode::Ambiguous,
                }
            }
        };
        inflight_guard.disarm();
        res
    } else {
        let deps_check = deps.clone();
        let grants_check = grants.clone();
        let lease_check = lease.clone();
        let res = tokio::task::spawn_blocking(move || {
            let key = &lease_check.item.key;
            let cfg_now_ok =
                load_peer_access_with_stamp(&deps_check.access_dir).is_ok_and(|(cfg_now, _)| {
                    is_peer_control_allowed(&cfg_now, &key.source_device_id, &key.agent_id)
                });
            if !cfg_now_ok
                || !grants_check.is_pending_lease_valid_with_deps(&deps_check, &lease_check)
                || verify_live_instance_sync(
                    &deps_check,
                    &key.pane_id,
                    &key.agent_id,
                    &key.generation,
                )
                .is_err()
            {
                let _ = grants_check.abort_pending_lease(&lease_check);
                return PeerGrantResolution::Expired;
            }
            #[cfg(test)]
            if let Some(ref hook) = deps_check.before_commit_grant_hook {
                hook();
            }
            match grants_check.commit_pending_with_stream_check(&deps_check, &lease_check, || {
                verify_live_instance_sync(&deps_check, &key.pane_id, &key.agent_id, &key.generation)
                    .is_ok()
            }) {
                CommitPendingOutcome::Committed => PeerGrantResolution::Approved,
                CommitPendingOutcome::AlreadyRevoked | CommitPendingOutcome::VerificationFailed => {
                    PeerGrantResolution::Expired
                }
            }
        })
        .await
        .map_err(|e| format!("grant verify join error: {e}"))?;
        inflight_guard.disarm();
        res
    };

    if grants.is_shutdown() || !deps.write_receipts.is_session_live() {
        return Err("session_revoked".into());
    }
    let sync = PeerGrantSync {
        grant_id: item.grant_id,
        pane_id: item.key.pane_id,
        agent_id: item.key.agent_id,
        generation: item.key.generation,
        action: PeerGrantAction::Resolved(resolution),
    };
    let outbox_ctx = TerminalGrantOutboxCtx::from_node_deps(&deps);
    grants.send_or_queue_terminal_grant_resolution(
        &sender,
        &outbox_ctx,
        &item.key.source_device_id,
        sync.clone(),
        lease.stream_id.clone(),
        lease.conn_epoch,
    );
    if grants.is_shutdown() || !deps.write_receipts.is_session_live() {
        return Err("session_revoked".into());
    }
    if let Some(a) = app.as_ref() {
        emit_local_grant_resolved(a, &item.key.source_device_id, &sync);
    }
    Ok(())
}
