//! 跨机 v2 帧消费泵（`PeerPump`）、显示事件桥（`peer:frame`）与权威快照（`peer_agent_snapshot`）。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex as FastMutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime};
use tokio::sync::{broadcast, watch, Notify};

use kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID;
use kaya_core::remote::device::load_device;
use kaya_core::remote::peer_event_stream::{PeerEventStreams, PeerProjectionStamp};
use kaya_core::remote::peer_protocol::{
    decode_peer_envelope, is_valid_peer_id, PeerAgentEventKind, PeerByeReason, PeerByeV2,
    PeerDecodeOutcome, PeerErrorCode, PeerFrameV2, PeerGrantAction, PeerHelloV2, PeerReadReply,
    PeerReadResult, PeerWriteReply, PeerWriteResult, PEER_PROTOCOL_VERSION,
};
use kaya_core::remote::peer_registry::sanitize_peer_device_name;
use kaya_core::remote::peer_sender::PeerSender;
use kaya_core::remote::protocol::{AppFrame, PresenceFrame};
use kaya_core::remote::transport::TransportStatus;

use super::bridge::{
    fail_origins_for_device, handle_grant_resolved, promote_reservation_on_need_grant,
    rollback_promoted_grant,
};
use super::grants::{
    broadcast_expired_pending, broadcast_expired_pending_with_outbox, TerminalGrantOutboxCtx,
};
use super::node::{
    dispatch_grant_decision_bound, dispatch_read_request_bound, dispatch_write_request_bound,
    BoundedPeerExecutor, NodeExecDeps, RpcStreamBinding,
};
use super::{PeerShared, PEER_FRAME_EVENT};

pub(crate) const MAX_CONTROL_INFLIGHT_PER_DEVICE: usize = 4;
pub(crate) const MAX_CONTROL_INFLIGHT_GLOBAL: usize = 16;
pub(crate) const MAX_PENDING_CONTROL_DEVICES: usize = 256;
const RESYNC_BATCH_SIZE: usize = MAX_PENDING_CONTROL_DEVICES / 2;
const MAX_RESYNC_ERROR_RETRIES: u32 = 3;
const MAX_CONTROL_RETRY_ATTEMPTS: u32 = 10;
const CONTROL_RETRY_INITIAL: Duration = Duration::from_millis(25);
const CONTROL_RETRY_MAX: Duration = Duration::from_millis(500);

#[cfg(test)]
thread_local! {
    pub(super) static BEFORE_PEER_DISPLAY_UPDATE: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn run_before_peer_display_update_hook() {
    if let Some(hook) = BEFORE_PEER_DISPLAY_UPDATE.take() {
        hook();
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerFrameEvent {
    pub from_device_id: String,
    pub direction: &'static str,
    pub frame: serde_json::Value,
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn attach_projection_stamp(frame: &mut serde_json::Value, stamp: &PeerProjectionStamp) {
    if let Some(obj) = frame.as_object_mut() {
        obj.insert(
            "projection_epoch".into(),
            serde_json::json!(stamp.projection_epoch),
        );
        obj.insert(
            "projection_revision".into(),
            serde_json::json!(stamp.projection_revision),
        );
    }
}

fn attach_stream_meta(
    frame: &mut serde_json::Value,
    stream_id: &str,
    stream_seq: u64,
    stamp: &PeerProjectionStamp,
) {
    attach_projection_stamp(frame, stamp);
    if let Some(obj) = frame.as_object_mut() {
        obj.insert("stream_id".into(), serde_json::json!(stream_id));
        obj.insert(
            "stream_seq".into(),
            serde_json::json!(stream_seq.to_string()),
        );
    }
}

pub(crate) fn synthetic_bye_value(reason: &str, stamp: &PeerProjectionStamp) -> serde_json::Value {
    let mut v = serde_json::json!({
        "type": "bye",
        "reason": reason,
        "synthetic_presence": true,
    });
    attach_projection_stamp(&mut v, stamp);
    v
}

fn close_peer_display_state_locked(
    shared: &PeerShared,
    self_device_id: &str,
    streams: &mut PeerEventStreams,
) -> (
    Vec<String>,
    Vec<kaya_core::remote::peer_agent_access::PendingRemoteGrant>,
    Vec<(String, PeerProjectionStamp)>,
) {
    let flipped = shared.registry.mark_all_offline();
    shared.access_epoch.fetch_add(1, Ordering::SeqCst);
    let mut revoked_all = Vec::new();
    for dev in &flipped {
        if dev == self_device_id {
            continue;
        }
        shared.remote_agents.set_device_online(dev, false);
        shared
            .pending_requests
            .fail_device(dev, PeerErrorCode::StaleInstance);
        shared.write_receipts.bump_device_epoch(dev);
        revoked_all.extend(shared.grants.revoke_device(dev));
    }
    streams.close_all();
    let mut bye_stamps = Vec::new();
    for dev in &flipped {
        if dev == self_device_id {
            continue;
        }
        if let Some(stamp) = streams.next_projection_stamp() {
            bye_stamps.push((dev.clone(), stamp));
        }
    }
    (flipped, revoked_all, bye_stamps)
}

fn emit_closed_peer_display<R: Runtime>(
    app: &AppHandle<R>,
    shared: &PeerShared,
    self_device_id: &str,
    flipped: &[String],
    revoked_all: Vec<kaya_core::remote::peer_agent_access::PendingRemoteGrant>,
    bye_stamps: Vec<(String, PeerProjectionStamp)>,
) {
    broadcast_expired_pending(Some(app), None, revoked_all);
    for dev in flipped {
        if dev == self_device_id {
            continue;
        }
        fail_origins_for_device(app, shared, dev);
    }
    for (dev, stamp) in bye_stamps {
        let _ = app.emit(
            PEER_FRAME_EVENT,
            PeerFrameEvent {
                from_device_id: dev,
                direction: "incoming",
                frame: synthetic_bye_value("offline", &stamp),
            },
        );
    }
}

/// 关闭所有在线对端的显示投影，返回此次实际从 online 翻为 offline 的设备 ID 列表。
///
/// 锁卫生：持 `agent_streams` 锁期间仅完成状态变更、撤权收集与投影水位推进，随后释放锁再执行
/// `broadcast_expired_pending`、`fail_origins_for_device` 与 `app.emit(PEER_FRAME_EVENT, ...)`。
pub(crate) fn close_peer_display_locked<R: Runtime>(
    app: &AppHandle<R>,
    shared: &PeerShared,
    self_device_id: &str,
    streams: &mut parking_lot::MutexGuard<'_, PeerEventStreams>,
) -> Vec<String> {
    let (flipped, revoked_all, bye_stamps) =
        close_peer_display_state_locked(shared, self_device_id, &mut **streams);
    parking_lot::MutexGuard::unlocked(streams, || {
        emit_closed_peer_display(
            app,
            shared,
            self_device_id,
            &flipped,
            revoked_all,
            bye_stamps,
        );
    });
    flipped
}

/// 生成供 `peer_agent_snapshot` 返回的权威投影快照（首帧为 `projection_watermark`）。
pub(crate) fn snapshot_entries(shared: &PeerShared, self_device_id: &str) -> Vec<PeerFrameEvent> {
    let streams = shared.agent_streams.lock();
    let stamp = streams.projection_stamp();
    let mut out = vec![PeerFrameEvent {
        from_device_id: String::new(),
        direction: "incoming",
        frame: serde_json::json!({
            "type": "projection_watermark",
            "projection_epoch": stamp.projection_epoch,
            "projection_revision": stamp.projection_revision,
        }),
    }];

    let peers = shared.registry.list();
    let mut authoritative_online = std::collections::HashSet::new();
    for peer in peers {
        if peer.device_id == self_device_id {
            continue;
        }
        let retired = streams.retired_for(&peer.device_id);
        if peer.incompatible_version {
            let mut v = serde_json::json!({
                "type": "hello",
                "device_name": peer.device_name,
                "protocol_v": peer.protocol_v.unwrap_or(0),
                "retired_stream_ids": retired,
            });
            if let Some((sid, sseq)) = streams.stamp_for(&peer.device_id) {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("stream_id".into(), serde_json::json!(sid));
                    obj.insert("stream_seq".into(), serde_json::json!(sseq));
                }
            }
            out.push(PeerFrameEvent {
                from_device_id: peer.device_id,
                direction: "incoming",
                frame: v,
            });
            continue;
        }
        if peer.online {
            if let Some((sid, sseq)) = streams.stamp_for(&peer.device_id) {
                authoritative_online.insert(peer.device_id.clone());
                out.push(PeerFrameEvent {
                    from_device_id: peer.device_id,
                    direction: "incoming",
                    frame: serde_json::json!({
                        "type": "hello",
                        "device_name": peer.device_name,
                        "protocol_v": peer.protocol_v.unwrap_or(PEER_PROTOCOL_VERSION),
                        "stream_id": sid,
                        "stream_seq": sseq,
                        "retired_stream_ids": retired,
                    }),
                });
            }
        } else {
            out.push(PeerFrameEvent {
                from_device_id: peer.device_id,
                direction: "incoming",
                frame: serde_json::json!({
                    "type": "bye",
                    "reason": "shutdown",
                    "retired_stream_ids": retired,
                }),
            });
        }
    }

    for entry in shared.remote_agents.list(None) {
        if !authoritative_online.contains(&entry.device_id)
            || !streams.snapshot_allowed(&entry.device_id)
        {
            continue;
        }
        let Some((sid, sseq)) = streams.stamp_for(&entry.device_id) else {
            continue;
        };
        let event_kind = match entry.state {
            kaya_core::agents::state_registry::AgentRunState::Waiting => {
                PeerAgentEventKind::Waiting
            }
            kaya_core::agents::state_registry::AgentRunState::Idle => PeerAgentEventKind::Idle,
            kaya_core::agents::state_registry::AgentRunState::Exited => continue,
            kaya_core::agents::state_registry::AgentRunState::Busy
            | kaya_core::agents::state_registry::AgentRunState::Running => PeerAgentEventKind::Busy,
        };
        let mut frame = serde_json::json!({
            "type": "agent_event",
            "pane_id": entry.pane_id,
            "agent_id": entry.agent_id,
            "generation": entry.generation,
            "event_kind": event_kind.as_str(),
            "access_mode": entry.access_mode,
            "stream_id": sid,
            "stream_seq": sseq,
            "native_observation_schema": 1,
            "state_projection_schema": 1,
        });
        if let Some(obj) = frame.as_object_mut() {
            if let Some(n) = entry.instance_number {
                obj.insert("instance_number".into(), serde_json::json!(n));
            }
            if !entry.excerpt.is_empty() {
                obj.insert("excerpt".into(), serde_json::json!(entry.excerpt));
            }
            if let Some(cwd) = entry.cwd {
                obj.insert("cwd".into(), serde_json::json!(cwd));
            }
            if let Some(proj) = entry.project {
                obj.insert("project".into(), serde_json::json!(proj));
            }
            if let Some(repo_key) = entry.repo_key {
                obj.insert("repo_key".into(), serde_json::json!(repo_key));
            }
            if let Some(git_branch) = entry.git_branch {
                obj.insert("git_branch".into(), serde_json::json!(git_branch));
            }
            if !entry.options.is_empty() {
                obj.insert("options".into(), serde_json::json!(entry.options));
            }
            if let Some(tok) = entry.waiting_token {
                obj.insert("waiting_token".into(), serde_json::json!(tok));
            }
            if let Some(st) = entry.status {
                obj.insert("status".into(), serde_json::json!(st));
            }
            if let Some(nat) = entry.native_observation {
                obj.insert("native_observation".into(), serde_json::json!(nat));
            }
            if let Some(sp) = entry.state_projection {
                obj.insert("state_projection".into(), serde_json::json!(sp));
            }
        }
        out.push(PeerFrameEvent {
            from_device_id: entry.device_id,
            direction: "incoming",
            frame,
        });
    }

    out
}

trait ControlReplaySink: Send + Sync {
    fn replay_to_peer_with_check(
        &self,
        target_device_id: &str,
        still_valid: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> bool;
}

impl<R: Runtime> ControlReplaySink for super::PeerWatcherSink<R> {
    fn replay_to_peer_with_check(
        &self,
        target_device_id: &str,
        still_valid: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> bool {
        super::PeerWatcherSink::replay_to_peer_with_check(self, target_device_id, still_valid)
    }
}

#[derive(Clone)]
struct ControlWorkerCtx {
    runtime: tokio::runtime::Handle,
    shutdown: watch::Receiver<bool>,
    self_device_id: String,
    shared: PeerShared,
    device_path: PathBuf,
    fallback_device_name: String,
    sender: Arc<dyn PeerSender>,
    replay_sink: Option<Arc<dyn ControlReplaySink>>,
    #[cfg(test)]
    before_control_hello_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    before_control_replay_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Debug, Clone)]
struct PendingControlIntent {
    target_device_id: String,
    expected_conn_epoch: u64,
    expected_stream_id: Option<String>,
    challenge_nonce: Option<String>,
    ack_nonce: Option<String>,
    need_hello: bool,
    need_replay: bool,
    require_online: bool,
    retry_count: u32,
    in_backoff: bool,
    backoff_token: Option<u64>,
}

#[derive(Default)]
struct ControlPoolCounts {
    hello_global: usize,
    hello_per_device: HashMap<String, usize>,
    replay_global: usize,
    replay_per_device: HashMap<String, usize>,
    active_total: usize,
}

impl ControlPoolCounts {
    fn hello_per_device(&self, device_id: &str) -> usize {
        self.hello_per_device.get(device_id).copied().unwrap_or(0)
    }
}

#[derive(Default)]
struct ControlPoolState {
    counts: ControlPoolCounts,
    pending: HashMap<String, PendingControlIntent>,
    pending_order: VecDeque<String>,
    /// 池满溢出时记录尚未在 `PeerRegistry` 标 online 的未认证 `Hello` 对端（有界，最多 256 项），
    /// 供 resync 补齐握手，避免仅扫描 `registry.online` 漏掉 presence 迟到的未认证对端（#6）。
    overflow_unauth_hellos: HashMap<String, (Option<String>, Option<String>)>,
    overflow_unauth_order: VecDeque<String>,
    next_backoff_token: u64,
    ctx: Option<ControlWorkerCtx>,
    resync_needed: bool,
    resync_in_flight: bool,
    resync_after_device: Option<String>,
    resync_error_retries: u32,
    overflow_events: u64,
    #[cfg(test)]
    resync_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

fn is_drained_locked(state: &ControlPoolState) -> bool {
    state.counts.active_total == 0
        && state.pending.is_empty()
        && state.overflow_unauth_hellos.is_empty()
        && !state.resync_needed
        && !state.resync_in_flight
}

fn clear_pending_and_resync_locked(state: &mut ControlPoolState) {
    state.pending.clear();
    state.pending_order.clear();
    state.overflow_unauth_hellos.clear();
    state.overflow_unauth_order.clear();
    state.resync_needed = false;
    state.resync_after_device = None;
    state.resync_error_retries = 0;
}

fn remove_overflow_unauth_locked(state: &mut ControlPoolState, device_id: &str) {
    if state.overflow_unauth_hellos.remove(device_id).is_some() {
        if let Some(pos) = state
            .overflow_unauth_order
            .iter()
            .position(|d| d == device_id)
        {
            state.overflow_unauth_order.remove(pos);
        }
    }
}

fn finish_failed_resync_locked(
    state: &mut ControlPoolState,
) -> (Option<(ControlWorkerCtx, Option<String>, u64)>, bool) {
    state.resync_in_flight = false;
    if state.ctx.is_none() || state.ctx.as_ref().is_some_and(|c| *c.shutdown.borrow()) {
        clear_pending_and_resync_locked(state);
        return (None, is_drained_locked(state));
    }
    if state.resync_needed {
        if state.resync_error_retries < MAX_RESYNC_ERROR_RETRIES {
            state.resync_error_retries += 1;
            let retry = maybe_start_resync_locked(state);
            return (retry, is_drained_locked(state));
        }
        // 连续异常达到上限：放弃本轮补齐并清空游标，避免死循环并保证排空收敛。
        state.resync_needed = false;
        state.resync_after_device = None;
        state.resync_error_retries = 0;
        state.overflow_unauth_hellos.clear();
        state.overflow_unauth_order.clear();
    }
    (None, is_drained_locked(state))
}

fn log_control_pool_overflow_if_needed(
    runtime: &tokio::runtime::Handle,
    overflow_count: Option<u64>,
) {
    let Some(count) = overflow_count else {
        return;
    };
    if count == 1 || count.is_multiple_of(100) {
        runtime.spawn(async move {
            let _ = kaya_core::app_log::io::append_line(
                "peer",
                "warn",
                serde_json::json!({
                    "event": "peer_control_pool_overflow",
                    "pending_cap": MAX_PENDING_CONTROL_DEVICES,
                    "overflow_count": count,
                }),
            )
            .await;
        });
    }
}

fn maybe_start_resync_locked(
    state: &mut ControlPoolState,
) -> Option<(ControlWorkerCtx, Option<String>, u64)> {
    if !state.resync_needed
        || state.resync_in_flight
        || !state.pending.is_empty()
        || state.counts.active_total > 0
    {
        return None;
    }
    let ctx = state.ctx.clone()?;
    if *ctx.shutdown.borrow() {
        clear_pending_and_resync_locked(state);
        return None;
    }
    state.resync_in_flight = true;
    let cursor = state.resync_after_device.clone();
    let start_overflow_events = state.overflow_events;
    Some((ctx, cursor, start_overflow_events))
}

#[derive(Default)]
struct ControlPoolInner {
    state: FastMutex<ControlPoolState>,
    drained: Notify,
}

/// 专用于控制面 `Hello` 与重放的独立有界任务池（与 RPC `BoundedPeerExecutor` 隔离，
/// 且 `Hello` 与重放各自限流，支持按设备合并挂起意图与背压有界退避重试）。
#[derive(Clone, Default)]
pub(crate) struct PeerControlPool {
    inner: Arc<ControlPoolInner>,
}

pub(crate) struct ControlPoolPermit {
    inner: Arc<ControlPoolInner>,
    device_id: String,
    is_replay: bool,
}

impl Drop for ControlPoolPermit {
    fn drop(&mut self) {
        let (to_spawn, resync, notify) = {
            let mut s = self.inner.state.lock();
            if self.is_replay {
                s.counts.replay_global = s.counts.replay_global.saturating_sub(1);
                if let Some(c) = s.counts.replay_per_device.get_mut(&self.device_id) {
                    *c = c.saturating_sub(1);
                    if *c == 0 {
                        s.counts.replay_per_device.remove(&self.device_id);
                    }
                }
            } else {
                s.counts.hello_global = s.counts.hello_global.saturating_sub(1);
                if let Some(c) = s.counts.hello_per_device.get_mut(&self.device_id) {
                    *c = c.saturating_sub(1);
                    if *c == 0 {
                        s.counts.hello_per_device.remove(&self.device_id);
                    }
                }
            }
            s.counts.active_total = s.counts.active_total.saturating_sub(1);
            let to_spawn = drain_dispatchable_locked(&self.inner, &mut s);
            let resync = maybe_start_resync_locked(&mut s);
            let notify = is_drained_locked(&s);
            (to_spawn, resync, notify)
        };
        for (permit, intent, effective_replay, ctx) in to_spawn {
            spawn_control_worker(
                Arc::clone(&self.inner),
                permit,
                intent,
                effective_replay,
                ctx,
            );
        }
        if let Some((resync_ctx, cursor, start_overflow)) = resync {
            spawn_control_resync(Arc::clone(&self.inner), resync_ctx, cursor, start_overflow);
        }
        if notify {
            self.inner.drained.notify_waiters();
        }
    }
}

fn try_acquire_locked(
    inner: &Arc<ControlPoolInner>,
    counts: &mut ControlPoolCounts,
    device_id: &str,
    want_hello: bool,
    want_replay: bool,
) -> Option<(ControlPoolPermit, bool)> {
    if want_replay {
        let dev_count = counts
            .replay_per_device
            .get(device_id)
            .copied()
            .unwrap_or(0);
        if counts.replay_global < MAX_CONTROL_INFLIGHT_GLOBAL
            && dev_count < MAX_CONTROL_INFLIGHT_PER_DEVICE
        {
            counts.replay_global += 1;
            *counts
                .replay_per_device
                .entry(device_id.to_owned())
                .or_insert(0) += 1;
            counts.active_total += 1;
            return Some((
                ControlPoolPermit {
                    inner: Arc::clone(inner),
                    device_id: device_id.to_owned(),
                    is_replay: true,
                },
                true,
            ));
        }
    }
    if want_hello {
        let dev_count = counts.hello_per_device.get(device_id).copied().unwrap_or(0);
        if counts.hello_global < MAX_CONTROL_INFLIGHT_GLOBAL
            && dev_count < MAX_CONTROL_INFLIGHT_PER_DEVICE
        {
            counts.hello_global += 1;
            *counts
                .hello_per_device
                .entry(device_id.to_owned())
                .or_insert(0) += 1;
            counts.active_total += 1;
            return Some((
                ControlPoolPermit {
                    inner: Arc::clone(inner),
                    device_id: device_id.to_owned(),
                    is_replay: false,
                },
                false,
            ));
        }
    }
    None
}

fn coalesce_pending_locked(
    state: &mut ControlPoolState,
    mut new_intent: PendingControlIntent,
    is_retry: bool,
) -> Option<u64> {
    let dev = new_intent.target_device_id.clone();
    if let Some(old) = state.pending.get_mut(&dev) {
        if new_intent.expected_conn_epoch > old.expected_conn_epoch {
            if !is_retry {
                new_intent.in_backoff = false;
                new_intent.backoff_token = None;
                new_intent.retry_count = 0;
            }
            *old = new_intent;
        } else if new_intent.expected_conn_epoch < old.expected_conn_epoch {
            return None;
        } else {
            old.need_hello |= new_intent.need_hello;
            old.need_replay |= new_intent.need_replay;
            old.require_online |= new_intent.require_online;
            if new_intent.challenge_nonce.is_some() {
                old.challenge_nonce = new_intent.challenge_nonce;
            }
            if new_intent.ack_nonce.is_some() {
                old.ack_nonce = new_intent.ack_nonce;
            }
            if new_intent.expected_stream_id.is_some() {
                old.expected_stream_id = new_intent.expected_stream_id;
            }
            if is_retry {
                old.retry_count = old.retry_count.max(new_intent.retry_count);
                old.in_backoff = true;
                old.backoff_token = new_intent.backoff_token;
            } else {
                old.retry_count = 0;
                old.in_backoff = false;
                old.backoff_token = None;
            }
        }
        remove_overflow_unauth_locked(state, &dev);
        return None;
    }
    if state.pending.len() >= MAX_PENDING_CONTROL_DEVICES {
        // 严禁静默淘汰队列中其他活跃设备的握手/重放意图；标记有界补齐位，待池排空后分批扫描在线对端收敛。
        // 若为尚未标 online 的握手应答或携带 challenge/ack nonce 的 Hello，同时记入有界溢出槽保留 nonce。
        if !new_intent.require_online
            || new_intent.challenge_nonce.is_some()
            || new_intent.ack_nonce.is_some()
        {
            if let Some((ch, ack)) = state.overflow_unauth_hellos.get_mut(&dev) {
                if new_intent.challenge_nonce.is_some() {
                    *ch = new_intent.challenge_nonce;
                }
                if new_intent.ack_nonce.is_some() {
                    *ack = new_intent.ack_nonce;
                }
            } else if state.overflow_unauth_hellos.len() < MAX_PENDING_CONTROL_DEVICES {
                state.overflow_unauth_order.push_back(dev.clone());
                state
                    .overflow_unauth_hellos
                    .insert(dev, (new_intent.challenge_nonce, new_intent.ack_nonce));
            }
        }
        state.resync_needed = true;
        state.resync_after_device = None;
        state.resync_error_retries = 0;
        state.overflow_events = state.overflow_events.saturating_add(1);
        return Some(state.overflow_events);
    }
    remove_overflow_unauth_locked(state, &dev);
    state.pending_order.push_back(dev.clone());
    state.pending.insert(dev, new_intent);
    None
}

fn drain_dispatchable_locked(
    inner: &Arc<ControlPoolInner>,
    state: &mut ControlPoolState,
) -> Vec<(
    ControlPoolPermit,
    PendingControlIntent,
    bool,
    ControlWorkerCtx,
)> {
    let Some(ctx) = state.ctx.clone() else {
        return Vec::new();
    };
    if *ctx.shutdown.borrow() {
        clear_pending_and_resync_locked(state);
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut idx = 0;
    while idx < state.pending_order.len() {
        let dev = state.pending_order[idx].clone();
        let Some(entry) = state.pending.get(&dev).cloned() else {
            state.pending_order.remove(idx);
            continue;
        };
        if !entry.need_hello && !entry.need_replay {
            state.pending_order.remove(idx);
            state.pending.remove(&dev);
            continue;
        }
        if entry.in_backoff {
            idx += 1;
            continue;
        }
        if !entry.need_hello && entry.need_replay && state.counts.hello_per_device(&dev) > 0 {
            idx += 1;
            continue;
        }
        let Some((permit, effective_replay)) = try_acquire_locked(
            inner,
            &mut state.counts,
            &dev,
            entry.need_hello,
            entry.need_replay,
        ) else {
            idx += 1;
            continue;
        };
        if entry.need_hello && entry.need_replay && !effective_replay {
            // 仅获取 Hello 槽位时保留 replay-only 意图在队列中，严禁永久降级丢弃重放。
            let hello_intent = PendingControlIntent {
                need_replay: false,
                ..entry.clone()
            };
            if let Some(cur) = state.pending.get_mut(&dev) {
                cur.need_hello = false;
                cur.challenge_nonce = None;
                cur.ack_nonce = None;
            }
            out.push((permit, hello_intent, false, ctx.clone()));
            idx += 1;
        } else {
            state.pending_order.remove(idx);
            state.pending.remove(&dev);
            out.push((permit, entry, effective_replay, ctx.clone()));
        }
    }
    out
}

fn spawn_control_resync(
    inner: Arc<ControlPoolInner>,
    ctx: ControlWorkerCtx,
    cursor: Option<String>,
    start_overflow_events: u64,
) {
    struct ResyncFlightGuard {
        inner: Arc<ControlPoolInner>,
        armed: bool,
    }
    impl ResyncFlightGuard {
        fn disarm(&mut self) {
            self.armed = false;
        }
    }
    impl Drop for ResyncFlightGuard {
        fn drop(&mut self) {
            if self.armed {
                let (retry, notify) = {
                    let mut s = self.inner.state.lock();
                    finish_failed_resync_locked(&mut s)
                };
                if let Some((resync_ctx, next_cur, next_overflow)) = retry {
                    spawn_control_resync(
                        Arc::clone(&self.inner),
                        resync_ctx,
                        next_cur,
                        next_overflow,
                    );
                }
                if notify {
                    self.inner.drained.notify_waiters();
                }
            }
        }
    }

    let flight_guard = ResyncFlightGuard {
        inner: Arc::clone(&inner),
        armed: true,
    };
    let runtime = ctx.runtime.clone();
    runtime.spawn(async move {
        let mut flight_guard = flight_guard;
        if *ctx.shutdown.borrow() {
            let notify = {
                let mut s = inner.state.lock();
                clear_pending_and_resync_locked(&mut s);
                s.resync_in_flight = false;
                flight_guard.disarm();
                is_drained_locked(&s)
            };
            if notify {
                inner.drained.notify_waiters();
            }
            return;
        }

        let (unauth_snapshot, resync_hook_opt) = {
            let s = inner.state.lock();
            let batch: Vec<(String, Option<String>, Option<String>)> = s
                .overflow_unauth_order
                .iter()
                .take(RESYNC_BATCH_SIZE)
                .filter_map(|dev| {
                    s.overflow_unauth_hellos
                        .get(dev)
                        .map(|(ch, ack)| (dev.clone(), ch.clone(), ack.clone()))
                })
                .collect();
            #[cfg(test)]
            let hook = s.resync_hook.clone();
            #[cfg(not(test))]
            let hook: Option<()> = None;
            (batch, hook)
        };
        #[cfg(not(test))]
        let _ = resync_hook_opt;
        let ctx_scan = ctx.clone();
        let cursor_scan = cursor.clone();
        let scan_res =
            tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(ref hook) = resync_hook_opt {
                    hook();
                }
                if *ctx_scan.shutdown.borrow() {
                    return None;
                }
                let mut peers: Vec<String> = ctx_scan
                    .shared
                    .registry
                    .list()
                    .into_iter()
                    .filter(|p| {
                        p.online
                            && !p.incompatible_version
                            && p.device_id != ctx_scan.self_device_id
                    })
                    .map(|p| p.device_id)
                    .collect();
                peers.sort();
                peers.dedup();

                let remaining: Vec<String> = match cursor_scan.as_deref() {
                    Some(c) => peers.into_iter().filter(|d| d.as_str() > c).collect(),
                    None => peers,
                };
                let has_more = remaining.len() > RESYNC_BATCH_SIZE;
                let batch: Vec<String> = remaining.into_iter().take(RESYNC_BATCH_SIZE).collect();
                let next_cursor = if has_more {
                    batch.last().cloned()
                } else {
                    None
                };

                // 严格锁序：agent_streams -> write_receipts（释放后再进入叶锁 ControlPoolInner::state）。
                let (intents, unauth_intents): (
                    Vec<PendingControlIntent>,
                    Vec<PendingControlIntent>,
                ) = {
                    let streams = ctx_scan.shared.agent_streams.lock();
                    let online_intents = batch
                        .into_iter()
                        .map(|dev| {
                            let expected_stream_id = streams.open_stream_id(&dev);
                            let expected_conn_epoch =
                                ctx_scan.shared.write_receipts.current_epoch(&dev);
                            PendingControlIntent {
                                target_device_id: dev,
                                expected_conn_epoch,
                                expected_stream_id,
                                challenge_nonce: None,
                                ack_nonce: None,
                                need_hello: true,
                                need_replay: true,
                                require_online: true,
                                retry_count: 0,
                                in_backoff: false,
                                backoff_token: None,
                            }
                        })
                        .collect();
                    let unauth_intents = unauth_snapshot
                        .into_iter()
                        .map(|(dev, challenge_nonce, ack_nonce)| {
                            let expected_conn_epoch =
                                ctx_scan.shared.write_receipts.current_epoch(&dev);
                            PendingControlIntent {
                                target_device_id: dev,
                                expected_conn_epoch,
                                expected_stream_id: None,
                                challenge_nonce,
                                ack_nonce,
                                need_hello: true,
                                need_replay: false,
                                require_online: false,
                                retry_count: 0,
                                in_backoff: false,
                                backoff_token: None,
                            }
                        })
                        .collect();
                    (online_intents, unauth_intents)
                };
                Some((intents, unauth_intents, next_cursor, has_more))
            })
            .await;

        let (intents, unauth_intents, next_cursor, has_more) = match scan_res {
            Ok(Some(res)) => res,
            Ok(None) => {
                let notify = {
                    let mut s = inner.state.lock();
                    clear_pending_and_resync_locked(&mut s);
                    s.resync_in_flight = false;
                    flight_guard.disarm();
                    is_drained_locked(&s)
                };
                if notify {
                    inner.drained.notify_waiters();
                }
                return;
            }
            Err(_) => {
                let (retry, notify) = {
                    let mut s = inner.state.lock();
                    flight_guard.disarm();
                    finish_failed_resync_locked(&mut s)
                };
                if let Some((resync_ctx, next_cur, next_overflow)) = retry {
                    spawn_control_resync(Arc::clone(&inner), resync_ctx, next_cur, next_overflow);
                }
                if notify {
                    inner.drained.notify_waiters();
                }
                return;
            }
        };

        let (to_spawn, next_resync, overflow_count, notify) = {
            let mut s = inner.state.lock();
            s.resync_in_flight = false;
            s.resync_error_retries = 0;
            flight_guard.disarm();
            if *ctx.shutdown.borrow() {
                clear_pending_and_resync_locked(&mut s);
                (Vec::new(), None, None, is_drained_locked(&s))
            } else {
                // 以扫描起始时捕获的 `overflow_events` 判定扫描期间是否发生并发溢出，
                // 同时覆盖 Batch 1（`cursor == None`）与后续批次，绝不误清 `resync_needed`（#6）。
                let restarted_during_scan = s.overflow_events != start_overflow_events;
                let mut latest_overflow = None;
                // 先合入未认证溢出 Hello（若扫描期间该设备已被 clear_device 则跳过；若已有更新 nonce 则取最新），
                // 再合入在线对端批次，使期间新上线的对端既保留 challenge/ack nonce 又升级为 Hello+Replay。
                for mut intent in unauth_intents {
                    let dev = intent.target_device_id.clone();
                    if dev == ctx.self_device_id {
                        remove_overflow_unauth_locked(&mut s, &dev);
                        continue;
                    }
                    let Some((latest_ch, latest_ack)) = s.overflow_unauth_hellos.get(&dev).cloned()
                    else {
                        continue;
                    };
                    if latest_ch.is_some() {
                        intent.challenge_nonce = latest_ch;
                    }
                    if latest_ack.is_some() {
                        intent.ack_nonce = latest_ack;
                    }
                    if let Some(c) = coalesce_pending_locked(&mut s, intent, false) {
                        latest_overflow = Some(c);
                    }
                }
                for intent in intents {
                    if let Some(c) = coalesce_pending_locked(&mut s, intent, false) {
                        latest_overflow = Some(c);
                    }
                }
                if latest_overflow.is_some() || restarted_during_scan {
                    s.resync_needed = true;
                    s.resync_after_device = None;
                } else if has_more {
                    s.resync_needed = true;
                    s.resync_after_device = next_cursor;
                } else if !s.overflow_unauth_hellos.is_empty() {
                    s.resync_needed = true;
                    s.resync_after_device = None;
                } else {
                    s.resync_needed = false;
                    s.resync_after_device = None;
                }
                let spawned = drain_dispatchable_locked(&inner, &mut s);
                let next_resync = maybe_start_resync_locked(&mut s);
                let notify = is_drained_locked(&s);
                (spawned, next_resync, latest_overflow, notify)
            }
        };

        log_control_pool_overflow_if_needed(&ctx.runtime, overflow_count);
        for (permit, run_intent, effective_replay, run_ctx) in to_spawn {
            spawn_control_worker(
                Arc::clone(&inner),
                permit,
                run_intent,
                effective_replay,
                run_ctx,
            );
        }
        if let Some((resync_ctx, next_cur, next_overflow)) = next_resync {
            spawn_control_resync(Arc::clone(&inner), resync_ctx, next_cur, next_overflow);
        }
        if notify {
            inner.drained.notify_waiters();
        }
    });
}

fn schedule_control_retry(
    inner: &Arc<ControlPoolInner>,
    ctx: &ControlWorkerCtx,
    mut intent: PendingControlIntent,
) {
    let next_retry = intent.retry_count.saturating_add(1);
    if *ctx.shutdown.borrow() {
        let notify = {
            let mut s = inner.state.lock();
            clear_pending_and_resync_locked(&mut s);
            is_drained_locked(&s)
        };
        if notify {
            inner.drained.notify_waiters();
        }
        return;
    }
    if next_retry > MAX_CONTROL_RETRY_ATTEMPTS {
        let (resync, notify) = {
            let mut s = inner.state.lock();
            // 仅驱逐同 epoch 且仍处于退避态/更旧重试代的意图，避免把并发提交的新同 epoch 意图一并清掉。
            if s.pending.get(&intent.target_device_id).is_some_and(|e| {
                e.expected_conn_epoch == intent.expected_conn_epoch
                    && (e.in_backoff || e.retry_count >= intent.retry_count)
            }) {
                s.pending.remove(&intent.target_device_id);
                if let Some(pos) = s
                    .pending_order
                    .iter()
                    .position(|d| d == &intent.target_device_id)
                {
                    s.pending_order.remove(pos);
                }
            }
            let resync = maybe_start_resync_locked(&mut s);
            let notify = is_drained_locked(&s);
            (resync, notify)
        };
        if let Some((resync_ctx, cursor, start_overflow)) = resync {
            spawn_control_resync(Arc::clone(inner), resync_ctx, cursor, start_overflow);
        }
        if notify {
            inner.drained.notify_waiters();
        }
        return;
    }

    let shift = next_retry.saturating_sub(1).min(5);
    let backoff = CONTROL_RETRY_INITIAL
        .saturating_mul(1u32 << shift)
        .min(CONTROL_RETRY_MAX);
    let target = intent.target_device_id.clone();
    let expected_conn_epoch = intent.expected_conn_epoch;

    let (token_opt, overflow_count, notify_shutdown) = {
        let mut s = inner.state.lock();
        if *ctx.shutdown.borrow() {
            clear_pending_and_resync_locked(&mut s);
            (None, None, is_drained_locked(&s))
        } else {
            s.next_backoff_token = s.next_backoff_token.saturating_add(1);
            let token = s.next_backoff_token;
            intent.retry_count = next_retry;
            intent.in_backoff = true;
            intent.backoff_token = Some(token);
            let overflow = coalesce_pending_locked(&mut s, intent, true);
            (
                if overflow.is_none() {
                    Some(token)
                } else {
                    None
                },
                overflow,
                false,
            )
        }
    };
    if notify_shutdown {
        inner.drained.notify_waiters();
    }
    log_control_pool_overflow_if_needed(&ctx.runtime, overflow_count);
    let Some(token) = token_opt else {
        return;
    };

    let inner_timer = Arc::clone(inner);
    let mut shutdown_rx = ctx.shutdown.clone();
    let runtime = ctx.runtime.clone();
    runtime.spawn(async move {
        if *shutdown_rx.borrow() {
            return;
        }
        let wait_shutdown = async {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            biased;
            _ = wait_shutdown => {
                let notify = {
                    let mut s = inner_timer.state.lock();
                    clear_pending_and_resync_locked(&mut s);
                    is_drained_locked(&s)
                };
                if notify {
                    inner_timer.drained.notify_waiters();
                }
                return;
            }
            _ = tokio::time::sleep(backoff) => {}
        }
        let (to_spawn, resync, notify) = {
            let mut s = inner_timer.state.lock();
            if s.ctx.as_ref().is_some_and(|c| *c.shutdown.borrow()) {
                clear_pending_and_resync_locked(&mut s);
                (Vec::new(), None, is_drained_locked(&s))
            } else if let Some(entry) = s.pending.get_mut(&target) {
                if entry.expected_conn_epoch == expected_conn_epoch
                    && entry.in_backoff
                    && entry.backoff_token == Some(token)
                {
                    entry.in_backoff = false;
                    entry.backoff_token = None;
                    let spawned = drain_dispatchable_locked(&inner_timer, &mut s);
                    let resync = maybe_start_resync_locked(&mut s);
                    let notify = is_drained_locked(&s);
                    (spawned, resync, notify)
                } else {
                    (Vec::new(), None, false)
                }
            } else {
                (Vec::new(), None, false)
            }
        };
        for (permit, run_intent, effective_replay, run_ctx) in to_spawn {
            spawn_control_worker(
                Arc::clone(&inner_timer),
                permit,
                run_intent,
                effective_replay,
                run_ctx,
            );
        }
        if let Some((resync_ctx, cursor, start_overflow)) = resync {
            spawn_control_resync(Arc::clone(&inner_timer), resync_ctx, cursor, start_overflow);
        }
        if notify {
            inner_timer.drained.notify_waiters();
        }
    });
}

fn spawn_control_worker(
    inner: Arc<ControlPoolInner>,
    permit: ControlPoolPermit,
    intent: PendingControlIntent,
    effective_replay: bool,
    ctx: ControlWorkerCtx,
) {
    let runtime = ctx.runtime.clone();
    runtime.spawn(async move {
        let _permit = permit;
        let ctx_exec = ctx.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let target = intent.target_device_id.clone();
            let expected_conn_epoch = intent.expected_conn_epoch;
            let expected_stream_id = intent.expected_stream_id.clone();

            let is_hello_valid = || -> bool {
                if *ctx_exec.shutdown.borrow() {
                    return false;
                }
                if let Some(ref sid) = expected_stream_id {
                    let streams = ctx_exec.shared.agent_streams.lock();
                    if !streams.matches_open_stream(&target, sid) {
                        return false;
                    }
                    if ctx_exec.shared.write_receipts.current_epoch(&target) != expected_conn_epoch
                    {
                        return false;
                    }
                } else if ctx_exec.shared.write_receipts.current_epoch(&target)
                    != expected_conn_epoch
                {
                    return false;
                }
                let peer_opt = ctx_exec.shared.registry.get(&target);
                if peer_opt.as_ref().is_some_and(|p| p.incompatible_version) {
                    return false;
                }
                if intent.require_online && !peer_opt.as_ref().is_some_and(|p| p.online) {
                    return false;
                }
                true
            };

            if intent.need_hello {
                if !is_hello_valid() {
                    return;
                }
                #[cfg(test)]
                if let Some(ref hook) = ctx_exec.before_control_hello_hook {
                    hook();
                }

                let device_name = load_device(&ctx_exec.device_path)
                    .ok()
                    .flatten()
                    .map(|d| d.device_name)
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| ctx_exec.fallback_device_name.clone());

                if !is_hello_valid() {
                    return;
                }
                let hello = PeerHelloV2 {
                    device_name: sanitize_peer_device_name(&device_name, &ctx_exec.self_device_id),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: intent.challenge_nonce.clone(),
                    ack_nonce: intent.ack_nonce.clone(),
                };
                if ctx_exec
                    .sender
                    .try_send_to(&target, PeerFrameV2::Hello(hello))
                    .is_err()
                {
                    if is_hello_valid() {
                        schedule_control_retry(
                            &inner,
                            &ctx_exec,
                            PendingControlIntent {
                                need_hello: true,
                                need_replay: effective_replay,
                                ..intent
                            },
                        );
                    }
                    return;
                }
            }

            if !effective_replay {
                return;
            }
            let Some(ref sink) = ctx_exec.replay_sink else {
                return;
            };

            #[cfg(test)]
            if let Some(ref hook) = ctx_exec.before_control_replay_hook {
                hook();
            }

            let still_valid: Arc<dyn Fn() -> bool + Send + Sync> = {
                let shutdown = ctx_exec.shutdown.clone();
                let shared = ctx_exec.shared.clone();
                let target = target.clone();
                let expected_stream_id = expected_stream_id.clone();
                Arc::new(move || {
                    if *shutdown.borrow() {
                        return false;
                    }
                    if let Some(ref sid) = expected_stream_id {
                        let streams = shared.agent_streams.lock();
                        if !streams.matches_open_stream(&target, sid) {
                            return false;
                        }
                        if shared.write_receipts.current_epoch(&target) != expected_conn_epoch {
                            return false;
                        }
                    } else if shared.write_receipts.current_epoch(&target) != expected_conn_epoch {
                        return false;
                    }
                    shared
                        .registry
                        .get(&target)
                        .is_some_and(|p| p.online && !p.incompatible_version)
                })
            };
            if !still_valid() {
                return;
            }
            let replay_ok = sink.replay_to_peer_with_check(&target, still_valid.clone());
            if !replay_ok && still_valid() {
                schedule_control_retry(
                    &inner,
                    &ctx_exec,
                    PendingControlIntent {
                        need_hello: false,
                        need_replay: true,
                        challenge_nonce: None,
                        ack_nonce: None,
                        ..intent
                    },
                );
            }
        })
        .await;
    });
}

impl PeerControlPool {
    pub(crate) fn clear_device(&self, device_id: &str) {
        let (resync, notify) = {
            let mut s = self.inner.state.lock();
            s.pending.remove(device_id);
            if let Some(pos) = s.pending_order.iter().position(|d| d == device_id) {
                s.pending_order.remove(pos);
            }
            remove_overflow_unauth_locked(&mut s, device_id);
            let resync = maybe_start_resync_locked(&mut s);
            let notify = is_drained_locked(&s);
            (resync, notify)
        };
        if let Some((resync_ctx, cursor, start_overflow)) = resync {
            spawn_control_resync(Arc::clone(&self.inner), resync_ctx, cursor, start_overflow);
        }
        if notify {
            self.inner.drained.notify_waiters();
        }
    }

    pub(crate) fn clear_all(&self) {
        let notify = {
            let mut s = self.inner.state.lock();
            clear_pending_and_resync_locked(&mut s);
            is_drained_locked(&s)
        };
        if notify {
            self.inner.drained.notify_waiters();
        }
    }

    #[cfg(test)]
    pub(crate) fn try_acquire_for_test(
        &self,
        device_id: &str,
        want_replay: bool,
    ) -> Option<(ControlPoolPermit, bool)> {
        let mut s = self.inner.state.lock();
        try_acquire_locked(&self.inner, &mut s.counts, device_id, true, want_replay)
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.inner.state.lock().pending.len()
    }

    #[cfg(test)]
    pub(crate) fn overflow_events(&self) -> u64 {
        self.inner.state.lock().overflow_events
    }

    #[cfg(test)]
    pub(crate) fn set_resync_hook_for_test(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.inner.state.lock().resync_hook = hook;
    }

    #[cfg(test)]
    pub(crate) fn spawn_final_retry_hello_for_test(
        &self,
        pump: &PeerPump<impl Runtime>,
        target_device_id: &str,
        expected_conn_epoch: u64,
        expected_stream_id: Option<String>,
    ) -> bool {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let replay_sink: Option<Arc<dyn ControlReplaySink>> = pump
            .replay_sink
            .as_ref()
            .map(|s| Arc::clone(s) as Arc<dyn ControlReplaySink>);
        let ctx = ControlWorkerCtx {
            runtime: handle,
            shutdown: pump.shutdown.clone(),
            self_device_id: pump.self_device_id.clone(),
            shared: pump.shared.clone(),
            device_path: pump.device_path.clone(),
            fallback_device_name: pump.fallback_device_name.clone(),
            sender: pump.sender.clone(),
            replay_sink,
            before_control_hello_hook: pump.before_control_hello_hook.clone(),
            before_control_replay_hook: pump.before_control_replay_hook.clone(),
        };
        let intent = PendingControlIntent {
            target_device_id: target_device_id.to_owned(),
            expected_conn_epoch,
            expected_stream_id: expected_stream_id.clone(),
            challenge_nonce: None,
            ack_nonce: None,
            need_hello: true,
            need_replay: false,
            require_online: true,
            retry_count: MAX_CONTROL_RETRY_ATTEMPTS,
            in_backoff: false,
            backoff_token: None,
        };
        let permit = {
            let mut s = self.inner.state.lock();
            s.ctx = Some(ctx.clone());
            try_acquire_locked(&self.inner, &mut s.counts, target_device_id, true, false)
        };
        let Some((permit, _)) = permit else {
            return false;
        };
        spawn_control_worker(Arc::clone(&self.inner), permit, intent, false, ctx);
        true
    }

    fn submit_intent(&self, intent: PendingControlIntent, ctx: ControlWorkerCtx) {
        let runtime = ctx.runtime.clone();
        let (to_spawn, resync, overflow_count, notify) = {
            let mut s = self.inner.state.lock();
            let shutdown_now = *ctx.shutdown.borrow();
            s.ctx = Some(ctx);
            if shutdown_now {
                clear_pending_and_resync_locked(&mut s);
                (Vec::new(), None, None, is_drained_locked(&s))
            } else {
                let overflow_count = coalesce_pending_locked(&mut s, intent, false);
                let spawned = drain_dispatchable_locked(&self.inner, &mut s);
                let resync = maybe_start_resync_locked(&mut s);
                let notify = is_drained_locked(&s);
                (spawned, resync, overflow_count, notify)
            }
        };
        log_control_pool_overflow_if_needed(&runtime, overflow_count);
        for (permit, run_intent, effective_replay, run_ctx) in to_spawn {
            spawn_control_worker(
                Arc::clone(&self.inner),
                permit,
                run_intent,
                effective_replay,
                run_ctx,
            );
        }
        if let Some((resync_ctx, cursor, start_overflow)) = resync {
            spawn_control_resync(Arc::clone(&self.inner), resync_ctx, cursor, start_overflow);
        }
        if notify {
            self.inner.drained.notify_waiters();
        }
    }
}

pub(crate) struct PeerPump<R: Runtime> {
    pub app: AppHandle<R>,
    pub self_device_id: String,
    pub device_path: PathBuf,
    pub fallback_device_name: String,
    pub shared: PeerShared,
    pub sender: Arc<dyn PeerSender>,
    pub node_deps: NodeExecDeps,
    pub executor: BoundedPeerExecutor,
    pub control_workers: PeerControlPool,
    pub presence_rx: broadcast::Receiver<PresenceFrame>,
    pub status_rx: watch::Receiver<TransportStatus>,
    pub was_online: bool,
    pub shutdown: watch::Receiver<bool>,
    pub replay_sink: Option<Arc<super::PeerWatcherSink<R>>>,
    #[cfg(test)]
    pub before_control_hello_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub before_control_replay_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl<R: Runtime> Drop for PeerPump<R> {
    fn drop(&mut self) {
        self.control_workers.clear_all();
    }
}

impl<R: Runtime> PeerPump<R> {
    fn is_live(&self) -> bool {
        !*self.shutdown.borrow() && self.node_deps.write_receipts.is_session_live()
    }

    fn lock_live_projection(&self) -> Option<parking_lot::MutexGuard<'_, PeerEventStreams>> {
        // 清态与投影水位都由这把锁排序。已越过入口检查的旧 pump 等锁后须复验会话。
        let streams = self.shared.agent_streams.lock();
        self.is_live().then_some(streams)
    }

    pub fn activate_display(&mut self, shutdown: watch::Receiver<bool>) {
        self.shutdown = shutdown.clone();
        self.shared.grants.set_shutdown(shutdown.clone());
        {
            let mut s = self.control_workers.inner.state.lock();
            if let Some(ref mut ctx) = s.ctx {
                ctx.shutdown = shutdown.clone();
            }
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let pool = self.control_workers.clone();
            let mut rx = shutdown;
            handle.spawn(async move {
                loop {
                    if *rx.borrow() {
                        pool.clear_all();
                        return;
                    }
                    if rx.changed().await.is_err() {
                        return;
                    }
                }
            });
        }
    }

    #[cfg(test)]
    pub async fn drain_control_workers(&self) {
        loop {
            let notified = self.control_workers.inner.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let s = self.control_workers.inner.state.lock();
                if is_drained_locked(&s) {
                    return;
                }
            }
            notified.await;
        }
    }

    #[cfg(test)]
    pub(crate) fn replay_local_agents_to_peer(&self, target_device_id: &str) {
        if let Some(ref sink) = self.replay_sink {
            sink.replay_to_peer(target_device_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_hello_and_replay(
        &self,
        target_device_id: &str,
        expected_conn_epoch: u64,
        expected_stream_id: Option<String>,
        challenge_nonce: Option<String>,
        ack_nonce: Option<String>,
        should_replay: bool,
    ) {
        if !self.is_live() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let replay_sink: Option<Arc<dyn ControlReplaySink>> = self
            .replay_sink
            .as_ref()
            .map(|s| Arc::clone(s) as Arc<dyn ControlReplaySink>);
        let ctx = ControlWorkerCtx {
            runtime: handle,
            shutdown: self.shutdown.clone(),
            self_device_id: self.self_device_id.clone(),
            shared: self.shared.clone(),
            device_path: self.device_path.clone(),
            fallback_device_name: self.fallback_device_name.clone(),
            sender: self.sender.clone(),
            replay_sink,
            #[cfg(test)]
            before_control_hello_hook: self.before_control_hello_hook.clone(),
            #[cfg(test)]
            before_control_replay_hook: self.before_control_replay_hook.clone(),
        };
        let require_online = should_replay || expected_stream_id.is_some();
        let intent = PendingControlIntent {
            target_device_id: target_device_id.to_owned(),
            expected_conn_epoch,
            expected_stream_id,
            challenge_nonce,
            ack_nonce,
            need_hello: true,
            need_replay: should_replay,
            require_online,
            retry_count: 0,
            in_backoff: false,
            backoff_token: None,
        };
        self.control_workers.submit_intent(intent, ctx);
    }

    fn finish_evicted_teardown(
        &self,
        evicted: Option<(
            String,
            Vec<kaya_core::remote::peer_agent_access::PendingRemoteGrant>,
            Option<PeerProjectionStamp>,
        )>,
    ) {
        let Some((ev_dev, revoked_ev, bye_stamp)) = evicted else {
            return;
        };
        self.sender.purge_queued_for(&ev_dev, None);
        broadcast_expired_pending(Some(&self.app), None, revoked_ev);
        fail_origins_for_device(&self.app, &self.shared, &ev_dev);
        if let Some(stamp) = bye_stamp {
            let _ = self.app.emit(
                PEER_FRAME_EVENT,
                PeerFrameEvent {
                    from_device_id: ev_dev,
                    direction: "incoming",
                    frame: synthetic_bye_value("offline", &stamp),
                },
            );
        }
    }

    /// 消费入站 `AppFrame`：返回 `true` 表示为 peer 协议帧（含畸形/不兼容，不再落入 `RemoteInbound`）。
    pub async fn handle_app_frame(&mut self, frame: &AppFrame) -> bool {
        let outcome = decode_peer_envelope(&frame.payload);
        if outcome == PeerDecodeOutcome::NotPeer {
            return false;
        }
        if !self.is_live() {
            self.control_workers.clear_all();
            return true;
        }
        // P0 隔离：peer v2 帧绝不接受 SPA 客户端上行注入。
        if frame.from_client_id.is_some() {
            return true;
        }
        let Some(from_dev) = frame.from_device_id.as_deref() else {
            return true;
        };
        if !is_valid_peer_id(from_dev) || from_dev == self.self_device_id {
            return true;
        }

        #[cfg(test)]
        run_before_peer_display_update_hook();

        match outcome {
            PeerDecodeOutcome::NotPeer => false,
            PeerDecodeOutcome::Malformed => true,
            PeerDecodeOutcome::IncompatibleVersion { v } => {
                let (revoked, device_name, stream_stamp) = {
                    let Some(mut streams) = self.lock_live_projection() else {
                        return true;
                    };
                    self.shared
                        .registry
                        .mark_incompatible(from_dev, v, now_epoch_ms());
                    self.shared.remote_agents.remove_device(from_dev);
                    self.shared
                        .pending_requests
                        .fail_device(from_dev, PeerErrorCode::StaleInstance);
                    streams.close_device(from_dev);
                    self.shared.challenges.lock().clear_device(from_dev);
                    self.shared.access_epoch.fetch_add(1, Ordering::SeqCst);
                    self.shared.write_receipts.bump_device_epoch(from_dev);
                    let revoked = self.shared.grants.revoke_device(from_dev);
                    self.control_workers.clear_device(from_dev);
                    let device_name = self
                        .shared
                        .registry
                        .get(from_dev)
                        .map(|p| p.device_name)
                        .unwrap_or_else(|| from_dev.to_owned());
                    let stamp = streams.next_projection_stamp();
                    (revoked, device_name, stamp)
                };
                self.sender.purge_queued_for(from_dev, None);
                broadcast_expired_pending(Some(&self.app), None, revoked);
                fail_origins_for_device(&self.app, &self.shared, from_dev);
                if let Some(stamp) = stream_stamp {
                    let mut frame = serde_json::json!({
                        "type": "incompatible_version",
                        "protocol_v": v,
                        "device_name": device_name,
                    });
                    attach_projection_stamp(&mut frame, &stamp);
                    let _ = self.app.emit(
                        PEER_FRAME_EVENT,
                        PeerFrameEvent {
                            from_device_id: from_dev.to_owned(),
                            direction: "incoming",
                            frame,
                        },
                    );
                }
                true
            }
            PeerDecodeOutcome::Valid(env) => {
                let is_rpc = matches!(
                    env.frame,
                    PeerFrameV2::ReadRequest(_)
                        | PeerFrameV2::ReadReply(_)
                        | PeerFrameV2::WriteRequest(_)
                        | PeerFrameV2::WriteReply(_)
                        | PeerFrameV2::GrantSync(_)
                );
                if !is_rpc {
                    let Some(mut streams) = self.lock_live_projection() else {
                        return true;
                    };
                    let mut challenges = self.shared.challenges.lock();
                    let Some(need_handshake) = streams.handshake_needed(from_dev, &env) else {
                        return true;
                    };
                    let fresh_ack = if need_handshake {
                        matches!(
                            &env.frame,
                            PeerFrameV2::Hello(h)
                                if challenges.consume_ack(from_dev, h.ack_nonce.as_deref())
                        )
                    } else {
                        false
                    };
                    if need_handshake && !fresh_ack {
                        let issued = challenges.issue_or_cooldown(
                            from_dev,
                            tokio::time::Instant::now(),
                            || uuid::Uuid::new_v4().to_string(),
                        );
                        let ack_challenge = match &env.frame {
                            PeerFrameV2::Hello(h) => h.challenge_nonce.clone(),
                            _ => None,
                        };
                        let expected_conn_epoch =
                            self.shared.write_receipts.current_epoch(from_dev);
                        drop(challenges);
                        drop(streams);
                        // 并发重连双向同时发起 Hello 时，即使本侧处于 2s challenge 冷却期内，
                        // 也必须即刻回填对端携带的 challenge_nonce，避免双边互等死锁。
                        if issued.is_some() || ack_challenge.is_some() {
                            self.spawn_hello_and_replay(
                                from_dev,
                                expected_conn_epoch,
                                None,
                                issued,
                                ack_challenge,
                                false,
                            );
                        }
                        return true;
                    }
                    let Some((stream_switched, evicted_dev)) =
                        streams.accept_authenticated_with_evicted(from_dev, &env, fresh_ack)
                    else {
                        return true;
                    };
                    let evicted_teardown = if let Some(ev) = evicted_dev {
                        challenges.clear_device(&ev);
                        drop(challenges);
                        self.shared.registry.mark_offline(&ev);
                        self.shared.remote_agents.remove_device(&ev);
                        self.shared
                            .pending_requests
                            .fail_device(&ev, PeerErrorCode::StaleInstance);
                        self.shared.access_epoch.fetch_add(1, Ordering::SeqCst);
                        self.shared.write_receipts.bump_device_epoch(&ev);
                        let revoked_ev = self.shared.grants.revoke_device(&ev);
                        self.control_workers.clear_device(&ev);
                        let stamp_ev = streams.next_projection_stamp();
                        Some((ev, revoked_ev, stamp_ev))
                    } else {
                        drop(challenges);
                        None
                    };

                    // 严格线性化：必须在持有 `agent_streams` 期间先完成 `remote_agents` 投影与
                    // 注册表变更，最后再推进 `next_projection_stamp()` 并在释放锁后 emit UI 帧。
                    let mut revoked_on_switch = Vec::new();
                    if stream_switched {
                        self.shared.remote_agents.remove_device(from_dev);
                        self.shared
                            .pending_requests
                            .fail_device(from_dev, PeerErrorCode::StaleInstance);
                        self.shared.access_epoch.fetch_add(1, Ordering::SeqCst);
                        self.shared.write_receipts.bump_device_epoch(from_dev);
                        revoked_on_switch = self.shared.grants.revoke_device(from_dev);
                        self.control_workers.clear_device(from_dev);
                    }

                    match env.frame {
                        PeerFrameV2::Hello(h) => {
                            let prev = self.shared.registry.get(from_dev);
                            let should_reply_hello = h.challenge_nonce.is_some()
                                || prev.is_none_or(|p| !p.online || p.incompatible_version)
                                || stream_switched
                                || fresh_ack;
                            let clean_name =
                                self.shared
                                    .registry
                                    .upsert_hello(from_dev, &h, now_epoch_ms());
                            self.shared.remote_agents.set_device_online(from_dev, true);
                            self.shared
                                .remote_agents
                                .update_device_name(from_dev, &clean_name);
                            let stream_stamp = streams.next_projection_stamp();
                            let expected_conn_epoch =
                                self.shared.write_receipts.current_epoch(from_dev);
                            let expected_stream_id = env.stream_id.clone();
                            drop(streams);

                            self.finish_evicted_teardown(evicted_teardown);
                            if stream_switched {
                                self.sender.purge_queued_for(from_dev, None);
                                let outbox_ctx = TerminalGrantOutboxCtx::from_shared(&self.shared);
                                broadcast_expired_pending_with_outbox(
                                    Some(&self.app),
                                    Some(&self.sender),
                                    Some(&self.shared.grants),
                                    Some(&outbox_ctx),
                                    revoked_on_switch,
                                );
                                fail_origins_for_device(&self.app, &self.shared, from_dev);
                            }
                            if let (Ok(mut v), Some(stamp)) = (
                                serde_json::to_value(PeerFrameV2::Hello(PeerHelloV2 {
                                    device_name: clean_name,
                                    protocol_v: h.protocol_v,
                                    challenge_nonce: h.challenge_nonce.clone(),
                                    ack_nonce: h.ack_nonce.clone(),
                                })),
                                stream_stamp.as_ref(),
                            ) {
                                attach_stream_meta(&mut v, &env.stream_id, env.stream_seq, stamp);
                                let _ = self.app.emit(
                                    PEER_FRAME_EVENT,
                                    PeerFrameEvent {
                                        from_device_id: from_dev.to_owned(),
                                        direction: "incoming",
                                        frame: v,
                                    },
                                );
                            }
                            if should_reply_hello {
                                self.spawn_hello_and_replay(
                                    from_dev,
                                    expected_conn_epoch,
                                    Some(expected_stream_id),
                                    None,
                                    h.challenge_nonce,
                                    true,
                                );
                            }
                        }
                        PeerFrameV2::Bye(b) => {
                            self.shared.registry.mark_offline(from_dev);
                            self.shared.remote_agents.set_device_online(from_dev, false);
                            self.shared
                                .pending_requests
                                .fail_device(from_dev, PeerErrorCode::StaleInstance);
                            self.shared.access_epoch.fetch_add(1, Ordering::SeqCst);
                            self.shared.write_receipts.bump_device_epoch(from_dev);
                            let revoked = self.shared.grants.revoke_device(from_dev);
                            self.control_workers.clear_device(from_dev);
                            let stream_stamp = streams.next_projection_stamp();
                            drop(streams);

                            self.finish_evicted_teardown(evicted_teardown);
                            self.sender.purge_queued_for(from_dev, None);
                            if !revoked_on_switch.is_empty() {
                                broadcast_expired_pending(Some(&self.app), None, revoked_on_switch);
                            }
                            broadcast_expired_pending(Some(&self.app), None, revoked);
                            fail_origins_for_device(&self.app, &self.shared, from_dev);
                            if let (Ok(mut v), Some(stamp)) = (
                                serde_json::to_value(PeerFrameV2::Bye(b)),
                                stream_stamp.as_ref(),
                            ) {
                                attach_stream_meta(&mut v, &env.stream_id, env.stream_seq, stamp);
                                let _ = self.app.emit(
                                    PEER_FRAME_EVENT,
                                    PeerFrameEvent {
                                        from_device_id: from_dev.to_owned(),
                                        direction: "incoming",
                                        frame: v,
                                    },
                                );
                            }
                        }
                        PeerFrameV2::AgentEvent(ev) => {
                            if ev.agent_id == ANTIGRAVITY_CLI_ID {
                                drop(streams);
                                self.finish_evicted_teardown(evicted_teardown);
                                if stream_switched {
                                    self.sender.purge_queued_for(from_dev, None);
                                    let outbox_ctx =
                                        TerminalGrantOutboxCtx::from_shared(&self.shared);
                                    broadcast_expired_pending_with_outbox(
                                        Some(&self.app),
                                        Some(&self.sender),
                                        Some(&self.shared.grants),
                                        Some(&outbox_ctx),
                                        revoked_on_switch,
                                    );
                                    fail_origins_for_device(&self.app, &self.shared, from_dev);
                                }
                                return true;
                            }
                            let device_name = self
                                .shared
                                .registry
                                .get(from_dev)
                                .map(|p| p.device_name)
                                .unwrap_or_else(|| from_dev.to_owned());
                            let applied = self.shared.remote_agents.apply_event(
                                from_dev,
                                &device_name,
                                &ev,
                                now_epoch_ms(),
                            );
                            let stream_stamp = if applied {
                                streams.next_projection_stamp()
                            } else {
                                None
                            };
                            drop(streams);

                            self.finish_evicted_teardown(evicted_teardown);
                            if stream_switched {
                                self.sender.purge_queued_for(from_dev, None);
                                let outbox_ctx = TerminalGrantOutboxCtx::from_shared(&self.shared);
                                broadcast_expired_pending_with_outbox(
                                    Some(&self.app),
                                    Some(&self.sender),
                                    Some(&self.shared.grants),
                                    Some(&outbox_ctx),
                                    revoked_on_switch,
                                );
                                fail_origins_for_device(&self.app, &self.shared, from_dev);
                            }
                            if applied {
                                if let (Ok(mut v), Some(stamp)) = (
                                    serde_json::to_value(PeerFrameV2::AgentEvent(ev)),
                                    stream_stamp.as_ref(),
                                ) {
                                    attach_stream_meta(
                                        &mut v,
                                        &env.stream_id,
                                        env.stream_seq,
                                        stamp,
                                    );
                                    if let Some(obj) = v.as_object_mut() {
                                        obj.insert(
                                            "native_observation_schema".into(),
                                            serde_json::json!(1),
                                        );
                                        obj.insert(
                                            "state_projection_schema".into(),
                                            serde_json::json!(1),
                                        );
                                    }
                                    let _ = self.app.emit(
                                        PEER_FRAME_EVENT,
                                        PeerFrameEvent {
                                            from_device_id: from_dev.to_owned(),
                                            direction: "incoming",
                                            frame: v,
                                        },
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                    return true;
                }

                // 所有入站 RPC 帧（Read/Write/GrantSync）必须持有 `agent_streams` 锁校验绑定开放流 + 在线兼容，
                // 并原子捕获 `(expected_stream_id, expected_conn_epoch, expected_grant_device_epochs)`。
                let (stream_ok, reply_stale, binding) = {
                    let Some(streams) = self.lock_live_projection() else {
                        return true;
                    };
                    let peer_online = self
                        .shared
                        .registry
                        .get(from_dev)
                        .is_some_and(|p| p.online && !p.incompatible_version);
                    if streams.matches_open_stream(from_dev, &env.stream_id) && peer_online {
                        let conn_epoch = self.shared.write_receipts.current_epoch(from_dev);
                        let grant_device_epochs = self.shared.grants.device_epochs_for(from_dev);
                        (
                            true,
                            false,
                            Some(RpcStreamBinding {
                                stream_id: env.stream_id.clone(),
                                conn_epoch,
                                grant_device_epochs,
                            }),
                        )
                    } else {
                        let retired = streams.retired_for(from_dev).contains(&env.stream_id);
                        (false, peer_online || retired, None)
                    }
                };

                if !stream_ok {
                    if reply_stale {
                        match env.frame {
                            PeerFrameV2::ReadRequest(req) => {
                                let _ = self.sender.try_send_to(
                                    from_dev,
                                    PeerFrameV2::ReadReply(PeerReadReply {
                                        request_id: req.request_id,
                                        result: PeerReadResult::Err {
                                            code: PeerErrorCode::StaleInstance,
                                        },
                                    }),
                                );
                            }
                            PeerFrameV2::WriteRequest(req) => {
                                let _ = self.sender.try_send_to(
                                    from_dev,
                                    PeerFrameV2::WriteReply(PeerWriteReply {
                                        request_id: req.request_id,
                                        result: PeerWriteResult::Err {
                                            code: PeerErrorCode::StaleInstance,
                                        },
                                    }),
                                );
                            }
                            _ => {}
                        }
                    }
                    return true;
                }

                let Some(binding) = binding else {
                    return true;
                };

                match env.frame {
                    PeerFrameV2::ReadRequest(req) => {
                        dispatch_read_request_bound(
                            &self.executor,
                            self.sender.clone(),
                            self.node_deps.clone(),
                            from_dev.to_owned(),
                            req,
                            Some(binding),
                        );
                    }
                    PeerFrameV2::ReadReply(rep) => {
                        let _ = self.shared.pending_requests.resolve_read(
                            from_dev,
                            &rep.request_id,
                            rep.result,
                        );
                    }
                    PeerFrameV2::WriteRequest(req) => {
                        let conn_epoch = binding.conn_epoch;
                        dispatch_write_request_bound(
                            self.app.clone(),
                            &self.executor,
                            self.sender.clone(),
                            self.shared.grants.clone(),
                            self.node_deps.clone(),
                            from_dev.to_owned(),
                            conn_epoch,
                            req,
                            Some(binding),
                        );
                    }
                    PeerFrameV2::WriteReply(rep) => {
                        let Some(tx) = self
                            .shared
                            .pending_requests
                            .take_write(from_dev, &rep.request_id)
                        else {
                            return true;
                        };
                        // `pending_requests` 锁已释放，绝不与 `grant_origins` 嵌套。
                        if tx.is_closed() {
                            return true;
                        }
                        let (result, promoted) = match rep.result {
                            PeerWriteResult::NeedGrant { grant_id, preview } => {
                                if !is_valid_peer_id(&grant_id) {
                                    (
                                        PeerWriteResult::Err {
                                            code: PeerErrorCode::BadRequest,
                                        },
                                        None,
                                    )
                                } else {
                                    match promote_reservation_on_need_grant(
                                        &self.app,
                                        &self.shared,
                                        from_dev,
                                        &rep.request_id,
                                        &grant_id,
                                    ) {
                                        Ok(promoted) => (
                                            PeerWriteResult::NeedGrant { grant_id, preview },
                                            promoted,
                                        ),
                                        Err(code) => (PeerWriteResult::Err { code }, None),
                                    }
                                }
                            }
                            other => (other, None),
                        };
                        if tx.send(result).is_err() {
                            if let Some(rb) = promoted {
                                rollback_promoted_grant(&self.shared, rb);
                            }
                        }
                    }
                    PeerFrameV2::GrantSync(gs) => match &gs.action {
                        PeerGrantAction::Decision { .. } => {
                            dispatch_grant_decision_bound(
                                self.app.clone(),
                                &self.executor,
                                self.sender.clone(),
                                self.shared.grants.clone(),
                                self.node_deps.clone(),
                                from_dev.to_owned(),
                                gs,
                                Some(binding),
                            );
                        }
                        PeerGrantAction::Resolved(res) => {
                            if handle_grant_resolved(
                                &self.app,
                                &self.shared,
                                from_dev,
                                &gs,
                                res.clone(),
                            ) {
                                let _ = self.app.emit(
                                    PEER_FRAME_EVENT,
                                    PeerFrameEvent {
                                        from_device_id: from_dev.to_owned(),
                                        direction: "incoming",
                                        frame: super::grants::grant_sync_ui_frame(&gs),
                                    },
                                );
                            }
                        }
                    },
                    PeerFrameV2::Hello(_) | PeerFrameV2::Bye(_) | PeerFrameV2::AgentEvent(_) => {}
                }
                true
            }
        }
    }

    pub fn handle_presence(&mut self, p: &PresenceFrame) {
        if !self.is_live() {
            self.control_workers.clear_all();
            return;
        }
        if !is_valid_peer_id(&p.device_id) || p.device_id == self.self_device_id {
            return;
        }
        #[cfg(test)]
        run_before_peer_display_update_hook();

        if p.online {
            let device_name = p.meta.as_ref().map(|m| m.device_name.as_str());
            let expected_conn_epoch = {
                let Some(_streams) = self.lock_live_projection() else {
                    return;
                };
                let prev = self.shared.registry.mark_online(&p.device_id, device_name);
                (prev != Some(true)).then(|| self.shared.write_receipts.current_epoch(&p.device_id))
            };
            if let Some(expected_conn_epoch) = expected_conn_epoch {
                self.spawn_hello_and_replay(
                    &p.device_id,
                    expected_conn_epoch,
                    None,
                    None,
                    None,
                    true,
                );
            }
        } else {
            let (revoked, stamp) = {
                let Some(mut streams) = self.lock_live_projection() else {
                    return;
                };
                self.shared.registry.mark_offline(&p.device_id);
                self.shared
                    .remote_agents
                    .set_device_online(&p.device_id, false);
                self.shared
                    .pending_requests
                    .fail_device(&p.device_id, PeerErrorCode::StaleInstance);
                self.shared.access_epoch.fetch_add(1, Ordering::SeqCst);
                self.shared.write_receipts.bump_device_epoch(&p.device_id);
                let revoked = self.shared.grants.revoke_device(&p.device_id);
                self.control_workers.clear_device(&p.device_id);
                streams.close_device(&p.device_id);
                let stamp = streams.next_projection_stamp();
                (revoked, stamp)
            };
            self.sender.purge_queued_for(&p.device_id, None);
            broadcast_expired_pending(Some(&self.app), None, revoked);
            fail_origins_for_device(&self.app, &self.shared, &p.device_id);
            if let Some(stamp) = stamp {
                let _ = self.app.emit(
                    PEER_FRAME_EVENT,
                    PeerFrameEvent {
                        from_device_id: p.device_id.clone(),
                        direction: "incoming",
                        frame: synthetic_bye_value("offline", &stamp),
                    },
                );
            }
        }
    }

    pub fn handle_status_change(&mut self, status: &TransportStatus) {
        if !self.is_live() {
            self.control_workers.clear_all();
            self.shared
                .grants
                .clear_outbox_if_shutdown_matches(&self.shutdown);
            return;
        }
        #[cfg(test)]
        run_before_peer_display_update_hook();

        let now_online = matches!(status, TransportStatus::Online);
        if self.was_online && !now_online {
            self.control_workers.clear_all();
            let (flipped, revoked_all, bye_stamps) = {
                let Some(mut streams) = self.lock_live_projection() else {
                    return;
                };
                close_peer_display_state_locked(&self.shared, &self.self_device_id, &mut streams)
            };
            emit_closed_peer_display(
                &self.app,
                &self.shared,
                &self.self_device_id,
                &flipped,
                revoked_all,
                bye_stamps,
            );
        } else if !self.was_online && now_online {
            for peer in self.shared.registry.list() {
                if peer.online
                    && peer.device_id != self.self_device_id
                    && !peer.incompatible_version
                {
                    let (expected_stream_id, expected_conn_epoch) = {
                        let Some(streams) = self.lock_live_projection() else {
                            return;
                        };
                        (
                            streams.open_stream_id(&peer.device_id),
                            self.shared.write_receipts.current_epoch(&peer.device_id),
                        )
                    };
                    self.spawn_hello_and_replay(
                        &peer.device_id,
                        expected_conn_epoch,
                        expected_stream_id,
                        None,
                        None,
                        true,
                    );
                }
            }
            self.shared
                .grants
                .flush_terminal_grant_outbox(&self.sender, &self.node_deps);
        }
        self.was_online = now_online;
    }
}

/// 生成向对端发送优雅退出的 `Bye(Shutdown)` acks（须在 transport shutdown 前入队）。
pub(crate) fn send_shutdown_bye_to_peers(
    sender: &Arc<dyn PeerSender>,
    flipped: &[String],
    self_device_id: &str,
) -> Vec<kaya_core::remote::peer_sender::PeerSendAck> {
    let mut acks = Vec::new();
    for dev in flipped {
        if dev == self_device_id {
            continue;
        }
        if let Some(ack) = sender.send_urgent_acked(
            dev,
            PeerFrameV2::Bye(PeerByeV2 {
                reason: PeerByeReason::Shutdown,
            }),
        ) {
            acks.push(ack);
        }
    }
    acks
}
