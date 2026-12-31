//! 跨机协同 v2 节点子系统装配与 Tauri IPC 命令壳。
//!
//! - 模块拆分为：`grants`（B 端纯内存逐实例授权台账）、`node`（B 端有界任务池执行器）、
//!   `bridge`（A 端 `RemoteAgentBridge` 与起源台账）、`events`（`PeerPump` 与 `peer:frame` 桥）；
//! - 严格遵循 Contract E + wave2 IPC 对齐契约与 `require_paid_access("remote")` 付费门。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex as FastMutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use tokio::sync::{broadcast, watch};

use kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID;
use kaya_core::llm::state::LLMState;
use kaya_core::pty::interaction_watch::{InteractionWatcher, TabObservation};
use kaya_core::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};
use kaya_core::remote::peer_access::{load_peer_access, save_peer_access, PeerAccessConfig};
use kaya_core::remote::peer_agent_access::{
    PendingPeerRequests, RemoteAgentBridge, RemoteAgentRegistry, RemoteGrantOrigin,
    RemoteWriteInput, RemoteWriteOutcome,
};
use kaya_core::remote::peer_event_stream::{HelloChallengeTracker, PeerEventStreams};
use kaya_core::remote::peer_protocol::{
    is_valid_peer_generation, is_valid_peer_id, PeerAccessMode, PeerErrorCode, PeerWriteResult,
    PEER_WRITE_TEXT_MAX_BYTES,
};
use kaya_core::remote::peer_registry::{PeerInfo, PeerRegistry};
use kaya_core::remote::peer_sender::{
    PeerAgentSink, PeerNativeObserver, PeerSendAck, PeerSender, PeerStateProjectionObserver,
    RelayPeerSender,
};
use kaya_core::remote::relay_client::RelayTransport;
use kaya_core::remote::transport::{RemoteTransport, TransportStatus};

use crate::auth_tauri::{require_paid_access, AuthState};
use crate::pty_tauri::PtyState;
use crate::remote_tauri::RemoteState;

pub mod bridge;
pub(crate) use bridge::SessionRevocationTicket;
pub(crate) mod epoch_table;
pub mod events;
pub mod grants;
pub mod node;
#[cfg(test)]
pub mod tests;

pub(crate) const PEER_FRAME_EVENT: &str = "peer:frame";
pub(crate) const PEER_GRANT_RESOLVED_EVENT: &str = "peer:grant-resolved";
pub(crate) const PEER_SHUTDOWN_BYE_BUDGET: std::time::Duration =
    std::time::Duration::from_millis(250);

pub(crate) type GrantResolvedEmitterFn =
    Arc<dyn Fn(&bridge::PeerGrantResolvedPayload) + Send + Sync>;
pub(crate) type PeerFrameEmitterFn = Arc<dyn Fn(&events::PeerFrameEvent) + Send + Sync>;

/// 跨 `RelayChannel` 启停周期持活的 peer 内存共享态（登出/换号时 `clear_all` 整体清空）。
#[derive(Clone)]
pub(crate) struct PeerShared {
    pub registry: PeerRegistry,
    pub remote_agents: RemoteAgentRegistry,
    pub pending_requests: PendingPeerRequests,
    pub agent_streams: Arc<FastMutex<PeerEventStreams>>,
    pub challenges: Arc<FastMutex<HelloChallengeTracker>>,
    pub grants: Arc<grants::RemoteGrantManager>,
    pub grant_origins: Arc<FastMutex<bridge::GrantOriginLedger>>,
    pub early_grant_resolutions:
        Arc<FastMutex<HashMap<bridge::GrantIdentityKey, bridge::BufferedGrantResolution>>>,
    pub grant_resolved_tx: broadcast::Sender<bridge::RemoteGrantResolvedNotice>,
    pub(crate) grant_resolved_emitter: Arc<FastMutex<Option<GrantResolvedEmitterFn>>>,
    pub(crate) peer_frame_emitter: Arc<FastMutex<Option<PeerFrameEmitterFn>>>,
    pub access_epoch: Arc<AtomicU64>,
    pub write_receipts: node::WriteReceiptCache,
}

impl Default for PeerShared {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(128);
        Self {
            registry: PeerRegistry::new(),
            remote_agents: RemoteAgentRegistry::new(),
            pending_requests: PendingPeerRequests::default(),
            agent_streams: Arc::new(FastMutex::new(PeerEventStreams::default())),
            challenges: Arc::new(FastMutex::new(HelloChallengeTracker::default())),
            grants: Arc::new(grants::RemoteGrantManager::default()),
            grant_origins: Arc::new(FastMutex::new(bridge::GrantOriginLedger::default())),
            early_grant_resolutions: Arc::new(FastMutex::new(HashMap::new())),
            grant_resolved_tx: tx,
            grant_resolved_emitter: Arc::new(FastMutex::new(None)),
            peer_frame_emitter: Arc::new(FastMutex::new(None)),
            access_epoch: Arc::new(AtomicU64::new(0)),
            write_receipts: node::WriteReceiptCache::default(),
        }
    }
}

impl PeerShared {
    pub(crate) fn install_grant_resolved_emitter<R: Runtime>(&self, app: &AppHandle<R>) {
        let app_emit = app.clone();
        *self.grant_resolved_emitter.lock() = Some(Arc::new(move |payload| {
            let _ = app_emit.emit(PEER_GRANT_RESOLVED_EVENT, payload);
        }));
    }

    pub(crate) fn install_peer_frame_emitter<R: Runtime>(&self, app: &AppHandle<R>) {
        let app_emit = app.clone();
        *self.peer_frame_emitter.lock() = Some(Arc::new(move |payload| {
            let _ = app_emit.emit(PEER_FRAME_EVENT, payload);
        }));
    }

    pub fn clear_all(&self) {
        self.access_epoch.fetch_add(1, Ordering::SeqCst);
        self.write_receipts.bump_all_epochs_and_clear_receipts();
        let stamp = {
            let mut streams = self.agent_streams.lock();
            self.registry.clear();
            self.remote_agents.clear();
            streams.clear();
            streams.next_projection_stamp()
        };
        self.pending_requests.clear(PeerErrorCode::StaleInstance);
        self.challenges.lock().clear();
        self.grants.clear();
        self.grant_origins.lock().clear();
        self.early_grant_resolutions.lock().clear();
        let emitter = self.peer_frame_emitter.lock().clone();
        if let (Some(stamp), Some(emit)) = (stamp, emitter) {
            emit(&events::PeerFrameEvent {
                from_device_id: String::new(),
                direction: "local_exec",
                frame: serde_json::json!({
                    "type": "projection_reset",
                    "projection_epoch": stamp.projection_epoch,
                    "projection_revision": stamp.projection_revision,
                }),
            });
        }
    }

    pub fn subscribe_grant_resolved(
        &self,
    ) -> broadcast::Receiver<bridge::RemoteGrantResolvedNotice> {
        self.grant_resolved_tx.subscribe()
    }
}

pub(crate) fn peer_access_dir_for(home: &str) -> PathBuf {
    kaya_core::remote::peer_access::access_dir(Path::new(home))
}

/// 包装 `PeerAgentSink`，同步将 tab 退出、换代与取消授权联动作用于 `RemoteGrantManager`。
pub(crate) struct PeerWatcherSink<R: Runtime> {
    app: AppHandle<R>,
    inner: PeerAgentSink,
    sender: Arc<dyn PeerSender>,
    registry: PeerRegistry,
    grants: Arc<grants::RemoteGrantManager>,
    outbox_ctx: grants::TerminalGrantOutboxCtx,
    access_epoch: Arc<AtomicU64>,
    session_ticket: Arc<SessionRevocationTicket>,
    last_access_cfg: FastMutex<PeerAccessConfig>,
    last_generations: FastMutex<HashMap<String, String>>,
}

fn downgraded_or_revoked_devices(
    prev: &PeerAccessConfig,
    next: &PeerAccessConfig,
    registry: &PeerRegistry,
) -> Vec<String> {
    let mut all_devs: HashSet<String> = registry.list().into_iter().map(|p| p.device_id).collect();
    all_devs.extend(prev.devices.keys().cloned());
    all_devs.extend(next.devices.keys().cloned());

    if !next.enabled {
        return all_devs.into_iter().collect();
    }

    let mut affected = Vec::new();
    for dev in all_devs {
        let prev_p = prev.devices.get(&dev);
        let next_p = next.devices.get(&dev);
        let revoked_or_narrowed = match (prev.enabled, prev_p, next_p) {
            (false, _, _) => false,
            (true, Some(p), None) => p.mode != PeerAccessMode::Off,
            (true, Some(p), Some(n)) => {
                (n.mode == PeerAccessMode::Off && p.mode != PeerAccessMode::Off)
                    || (p.mode == PeerAccessMode::Control && n.mode == PeerAccessMode::Observe)
                    || (n.mode != PeerAccessMode::Off
                        && !n.agents.is_empty()
                        && (p.agents.is_empty() || p.agents.iter().any(|a| !n.agents.contains(a))))
            }
            (true, None, _) => false,
        };
        if revoked_or_narrowed {
            affected.push(dev);
        }
    }
    affected
}

impl<R: Runtime> PeerWatcherSink<R> {
    #[cfg(test)]
    pub fn replay_to_peer(&self, target_device_id: &str) {
        if !self.session_ticket.is_live() {
            return;
        }
        self.inner.replay_to_peer(target_device_id);
    }

    pub fn replay_to_peer_with_check(
        &self,
        target_device_id: &str,
        still_valid: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> bool {
        if !self.session_ticket.is_live() {
            return false;
        }
        let ticket = self.session_ticket.clone();
        let combined: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || ticket.is_live() && still_valid());
        self.inner
            .replay_to_peer_with_check(target_device_id, combined)
    }

    pub fn push_tab_status(&self, tab_id: &str) {
        if !self.session_ticket.is_live() {
            return;
        }
        self.inner.push_tab_status(tab_id);
    }

    pub fn reconcile_access(&self) {
        if !self.session_ticket.is_live() {
            return;
        }
        let cfg = grants::reconcile_grants_with_access_ctx(
            Some(&self.app),
            Some(&self.sender),
            &self.grants,
            Some(&self.outbox_ctx),
            self.inner.access_dir(),
        );
        let prev = {
            let mut guard = self.last_access_cfg.lock();
            std::mem::replace(&mut *guard, cfg.clone())
        };
        let shrunk = downgraded_or_revoked_devices(&prev, &cfg, &self.registry);
        if !shrunk.is_empty() || cfg != prev {
            self.access_epoch.fetch_add(1, Ordering::SeqCst);
        }
        for dev in shrunk {
            self.sender.purge_queued_for(&dev, None);
        }
        self.inner.reconcile_access();
    }

    fn revoke_tab_and_notify(&self, tab_id: &str, keep_generation: Option<&str>) {
        let (changed, revoked) = if let Some(gen) = keep_generation {
            let mut gens = self.last_generations.lock();
            match gens.get(tab_id).cloned() {
                Some(prev) if prev != gen => {
                    gens.insert(tab_id.to_owned(), gen.to_owned());
                    (true, self.grants.revoke_tab(tab_id, Some(&prev)))
                }
                None => {
                    gens.insert(tab_id.to_owned(), gen.to_owned());
                    (false, Vec::new())
                }
                _ => (false, Vec::new()),
            }
        } else {
            let had = self.last_generations.lock().remove(tab_id).is_some();
            let rev = self.grants.revoke_tab(tab_id, None);
            (had || !rev.is_empty(), rev)
        };
        if changed {
            self.access_epoch.fetch_add(1, Ordering::SeqCst);
            for peer in self.registry.list() {
                self.sender.purge_queued_for(&peer.device_id, Some(tab_id));
            }
        }
        grants::broadcast_expired_pending_with_outbox(
            Some(&self.app),
            Some(&self.sender),
            Some(&self.grants),
            Some(&self.outbox_ctx),
            revoked,
        );
    }
}

impl<R: Runtime> AgentStatusSink for PeerWatcherSink<R> {
    fn on_observations(&self, observations: &[TabObservation], watcher: &InteractionWatcher) {
        if !self.session_ticket.is_live() {
            return;
        }
        for obs in observations {
            match (obs.agent_id.as_deref(), obs.instance_generation.as_deref()) {
                (Some(agent), Some(gen)) if agent != ANTIGRAVITY_CLI_ID => {
                    self.revoke_tab_and_notify(&obs.tab_id, Some(gen));
                }
                _ => {
                    self.revoke_tab_and_notify(&obs.tab_id, None);
                }
            }
        }
        self.inner.on_observations(observations, watcher);
    }

    fn on_polled_observations(
        &self,
        observations: &[TabObservation],
        watcher: &InteractionWatcher,
    ) {
        if !self.session_ticket.is_live() {
            return;
        }
        self.inner.on_polled_observations(observations, watcher);
    }

    fn emit(&self, payload: &TuiInteractionPayload) {
        if !self.session_ticket.is_live() {
            return;
        }
        if payload.kind == "agent_exited" {
            self.revoke_tab_and_notify(&payload.tab_id, None);
        }
        self.inner.emit(payload);
    }

    fn on_tabs_exited(&self, tabs: &[(String, String)]) {
        if !self.session_ticket.is_live() {
            return;
        }
        for (tab_id, _) in tabs {
            self.revoke_tab_and_notify(tab_id, None);
        }
        self.inner.on_tabs_exited(tabs);
    }
}

pub(crate) struct PeerAssembly<R: Runtime> {
    pub sink: Arc<PeerWatcherSink<R>>,
    pub sender: Arc<dyn PeerSender>,
    pub bridge: Arc<bridge::PeerBridge>,
    pub node_deps: node::NodeExecDeps,
    pub pump: events::PeerPump<R>,
}

#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble<R: Runtime>(
    app: &AppHandle<R>,
    relay: Arc<RelayTransport>,
    transport: &Arc<dyn RemoteTransport>,
    shared: PeerShared,
    llm: &LLMState,
    pty: &PtyState,
    device_id: &str,
    device_path: PathBuf,
    device_name: &str,
) -> PeerAssembly<R> {
    assemble_with_ticket(
        app,
        relay,
        transport,
        shared,
        llm,
        pty,
        device_id,
        device_path,
        device_name,
        Arc::new(SessionRevocationTicket::always_live()),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble_with_ticket<R: Runtime>(
    app: &AppHandle<R>,
    relay: Arc<RelayTransport>,
    transport: &Arc<dyn RemoteTransport>,
    shared: PeerShared,
    llm: &LLMState,
    pty: &PtyState,
    device_id: &str,
    device_path: PathBuf,
    device_name: &str,
    session_ticket: Arc<SessionRevocationTicket>,
) -> PeerAssembly<R> {
    let sender: Arc<dyn PeerSender> =
        Arc::new(RelayPeerSender::new(relay).with_session_guard(session_ticket.as_guard()));
    assemble_with_sender_and_ticket(
        app,
        sender,
        transport,
        shared,
        llm,
        pty,
        device_id,
        device_path,
        device_name,
        session_ticket,
    )
}

#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble_with_sender<R: Runtime>(
    app: &AppHandle<R>,
    sender: Arc<dyn PeerSender>,
    transport: &Arc<dyn RemoteTransport>,
    shared: PeerShared,
    llm: &LLMState,
    pty: &PtyState,
    device_id: &str,
    device_path: PathBuf,
    device_name: &str,
) -> PeerAssembly<R> {
    assemble_with_sender_and_ticket(
        app,
        sender,
        transport,
        shared,
        llm,
        pty,
        device_id,
        device_path,
        device_name,
        Arc::new(SessionRevocationTicket::always_live()),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble_with_sender_and_ticket<R: Runtime>(
    app: &AppHandle<R>,
    sender: Arc<dyn PeerSender>,
    transport: &Arc<dyn RemoteTransport>,
    shared: PeerShared,
    llm: &LLMState,
    pty: &PtyState,
    device_id: &str,
    device_path: PathBuf,
    device_name: &str,
    session_ticket: Arc<SessionRevocationTicket>,
) -> PeerAssembly<R> {
    let access_dir = peer_access_dir_for(&llm.home);
    let mut agent_sink = PeerAgentSink::new(
        sender.clone(),
        shared.registry.clone(),
        device_id.to_owned(),
        llm.agent_state_registry.clone(),
        access_dir.clone(),
    );
    if let Some(engine) = llm.coordination.clone() {
        let observer: PeerNativeObserver = Arc::new(move |tab, agent, generation| {
            engine.native_observation(&kaya_core::coordination::model::AgentInstanceKey {
                device_id: engine.device_id().to_owned(),
                pane_id: tab.to_owned(),
                agent_id: agent.to_owned(),
                generation: generation.to_owned(),
                native_session_id: None,
            })
        });
        agent_sink = agent_sink.with_native_observer(observer);
    }
    let state_observer: Option<node::StateProjectionObserver> = app
        .try_state::<Arc<crate::agent_observation_commands::AgentObservationState>>()
        .map(|s| {
            let observed = s.inner().clone();
            let obs_fn: PeerStateProjectionObserver = Arc::new(move || {
                observed
                    .state_projection_snapshots(None)
                    .into_iter()
                    .map(|entry| entry.state_projection)
                    .collect()
            });
            obs_fn
        });
    if let Some(ref obs_fn) = state_observer {
        agent_sink = agent_sink.with_state_projection_observer(obs_fn.clone());
    }

    shared.install_grant_resolved_emitter(app);
    shared.install_peer_frame_emitter(app);
    let outbox_ctx = grants::TerminalGrantOutboxCtx::from_shared(&shared);
    let initial_access_cfg = load_peer_access(&access_dir);
    let sink = Arc::new(PeerWatcherSink {
        app: app.clone(),
        inner: agent_sink,
        sender: sender.clone(),
        registry: shared.registry.clone(),
        grants: shared.grants.clone(),
        outbox_ctx,
        access_epoch: shared.access_epoch.clone(),
        session_ticket: session_ticket.clone(),
        last_access_cfg: FastMutex::new(initial_access_cfg),
        last_generations: FastMutex::default(),
    });
    let app_gate = app.clone();
    let paid_gate: bridge::PaidAccessGate = Arc::new(move || {
        let app = app_gate.clone();
        Box::pin(async move {
            let Some(auth) = app.try_state::<AuthState>() else {
                return Err("entitlement: auth state unavailable".to_owned());
            };
            require_paid_access(&auth, "remote").await
        })
    });
    let bridge = Arc::new(
        bridge::PeerBridge::with_paid_gate(
            device_id.to_owned(),
            shared.clone(),
            sender.clone(),
            paid_gate,
        )
        .with_session_ticket(session_ticket.clone()),
    );
    let node_deps = node::NodeExecDeps {
        self_device_id: device_id.to_owned(),
        access_dir,
        history: pty.terminal_history.clone(),
        writers: pty.terminal_writers.clone(),
        state_registry: llm.agent_state_registry.clone(),
        write_dedup: llm.write_dedup.clone(),
        peer_registry: shared.registry.clone(),
        remote_agents: shared.remote_agents.clone(),
        pending_requests: shared.pending_requests.clone(),
        agent_streams: shared.agent_streams.clone(),
        state_observer,
        peer_sink: Some(sink.clone()),
        access_epoch: shared.access_epoch.clone(),
        write_receipts: shared.write_receipts.with_session_ticket(session_ticket),
        grant_origins: shared.grant_origins.clone(),
        early_grant_resolutions: shared.early_grant_resolutions.clone(),
        grant_resolved_tx: shared.grant_resolved_tx.clone(),
        grant_resolved_emitter: shared.grant_resolved_emitter.clone(),
        peer_frame_emitter: shared.peer_frame_emitter.clone(),
        #[cfg(test)]
        before_acquire_write_domain_hook: None,
        #[cfg(test)]
        before_write_linearize_hook: None,
        #[cfg(test)]
        before_commit_grant_hook: None,
        #[cfg(test)]
        before_create_pending_hook: None,
    };
    let (_dummy_tx, dummy_shutdown) = watch::channel(false);
    let status_rx = transport.status();
    let was_online = matches!(*status_rx.borrow(), TransportStatus::Online);
    let pump = events::PeerPump {
        app: app.clone(),
        self_device_id: device_id.to_owned(),
        device_path,
        fallback_device_name: device_name.to_owned(),
        shared,
        sender: sender.clone(),
        node_deps: node_deps.clone(),
        executor: node::BoundedPeerExecutor::default(),
        control_workers: events::PeerControlPool::default(),
        presence_rx: transport.subscribe_presence(),
        status_rx,
        was_online,
        shutdown: dummy_shutdown,
        replay_sink: Some(sink.clone()),
        #[cfg(test)]
        before_control_hello_hook: None,
        #[cfg(test)]
        before_control_replay_hook: None,
    };
    PeerAssembly {
        sink,
        sender,
        bridge,
        node_deps,
        pump,
    }
}

/// 等优雅退出 `Bye(Shutdown)` 在既有绝对截止时刻 `deadline`（自提交发帧瞬间起算）内落定写回执，再关闭底层 transport。
pub(crate) async fn finish_shutdown_byes_until(
    acks: Vec<PeerSendAck>,
    deadline: tokio::time::Instant,
    transport_shutdown: &watch::Sender<bool>,
) {
    if !acks.is_empty() {
        for ack in acks {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let _ = tokio::time::timeout_at(deadline, ack).await;
        }
    }
    let _ = transport_shutdown.send(true);
}

/// 等优雅退出 `Bye(Shutdown)` 在 250ms 有界截止期内落定写回执，再关闭底层 transport。
#[allow(dead_code)]
pub(crate) async fn finish_shutdown_byes(
    acks: Vec<PeerSendAck>,
    budget: std::time::Duration,
    transport_shutdown: &watch::Sender<bool>,
) {
    let deadline = tokio::time::Instant::now() + budget;
    finish_shutdown_byes_until(acks, deadline, transport_shutdown).await;
}

pub(crate) fn peer_error_code_str(code: PeerErrorCode) -> &'static str {
    match code {
        PeerErrorCode::AccessDenied => "access_denied",
        PeerErrorCode::OutOfScope => "out_of_scope",
        PeerErrorCode::StaleInstance => "stale_instance",
        PeerErrorCode::Busy => "busy",
        PeerErrorCode::BadRequest => "bad_request",
        PeerErrorCode::Ambiguous => "ambiguous",
        PeerErrorCode::Internal => "internal",
    }
}

// ─── Tauri IPC 命令（Contract E + #33~#36 对齐）─────────────────────────────

#[derive(Debug, Serialize)]
pub struct PeerReadOutputDto {
    pub text: String,
    pub truncated: bool,
}

#[tauri::command]
pub async fn peer_access_get(llm: State<'_, LLMState>) -> Result<PeerAccessConfig, String> {
    let dir = peer_access_dir_for(&llm.home);
    tokio::task::spawn_blocking(move || load_peer_access(&dir))
        .await
        .map_err(|e| format!("peer_access_get join error: {e}"))
}

#[tauri::command]
pub async fn peer_access_set(
    app: AppHandle,
    remote: State<'_, RemoteState>,
    llm: State<'_, LLMState>,
    config: PeerAccessConfig,
) -> Result<(), String> {
    peer_access_set_inner(&app, &remote, &llm, config).await
}

pub(crate) async fn peer_access_set_inner<R: Runtime>(
    app: &AppHandle<R>,
    remote: &RemoteState,
    llm: &LLMState,
    config: PeerAccessConfig,
) -> Result<(), String> {
    let dir = peer_access_dir_for(&llm.home);
    let dir_write = dir.clone();
    tokio::task::spawn_blocking(move || {
        save_peer_access(&dir_write, &config)
            .map(|_| ())
            .map_err(|e| format!("peer_access_set io error: {e}"))
    })
    .await
    .map_err(|e| format!("peer_access_set join error: {e}"))??;

    // 立即递增访问纪元、清理出站队列并按最新配置收敛已曝光实例/在途授权，再协调 RelayChannel 启停。
    remote
        .peer_shared()
        .access_epoch
        .fetch_add(1, Ordering::SeqCst);
    if let Some((sender, _)) = remote.peer_node_context().await {
        let cfg_now = load_peer_access(&dir);
        if !cfg_now.enabled {
            for peer in remote.peer_shared().registry.list() {
                sender.purge_queued_for(&peer.device_id, None);
            }
            let outbox_ctx = grants::TerminalGrantOutboxCtx::from_shared(remote.peer_shared());
            let _ = grants::reconcile_grants_with_access_ctx(
                Some(app),
                Some(&sender),
                &remote.peer_shared().grants,
                Some(&outbox_ctx),
                &dir,
            );
        }
    }
    remote.reconcile_relay_and_access(app).await;
    Ok(())
}

#[tauri::command]
pub async fn peer_list(remote: State<'_, RemoteState>) -> Result<Vec<PeerInfo>, String> {
    Ok(remote.peer_shared().registry.list())
}

#[tauri::command]
pub async fn peer_agent_snapshot(
    remote: State<'_, RemoteState>,
) -> Result<Vec<events::PeerFrameEvent>, String> {
    Ok(remote.peer_snapshot().await)
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn peer_agent_read(
    app: AppHandle,
    remote: State<'_, RemoteState>,
    device_id: String,
    pane_id: String,
    agent_id: String,
    generation: String,
    mode: String,
    tail_kb: Option<u64>,
) -> Result<PeerReadOutputDto, String> {
    peer_agent_read_inner(
        &app, &remote, device_id, pane_id, agent_id, generation, mode, tail_kb,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn peer_agent_read_inner<R: Runtime>(
    app: &AppHandle<R>,
    remote: &RemoteState,
    device_id: String,
    pane_id: String,
    agent_id: String,
    generation: String,
    mode: String,
    tail_kb: Option<u64>,
) -> Result<PeerReadOutputDto, String> {
    require_paid_access(&app.state::<AuthState>(), "remote").await?;
    if !is_valid_peer_id(&device_id)
        || !kaya_core::history::io::is_valid_tab_id(&pane_id)
        || !is_valid_peer_id(&agent_id)
        || !is_valid_peer_generation(&generation)
    {
        return Err("bad_request".into());
    }
    if agent_id == ANTIGRAVITY_CLI_ID {
        return Err("out_of_scope".into());
    }
    let bridge = remote
        .peer_bridge()
        .await
        .ok_or_else(|| "stale_instance".to_owned())?;
    let entry = bridge
        .list_agents(Some(&device_id))
        .into_iter()
        .find(|e| e.pane_id == pane_id && e.agent_id == agent_id && e.generation == generation)
        .ok_or_else(|| "stale_instance".to_owned())?;
    let out = match mode.as_str() {
        "screen" => bridge.read_screen(&entry, tail_kb, false).await,
        "report" => bridge.read_report(&entry, tail_kb, false).await,
        _ => return Err("bad_request".into()),
    }
    .map_err(peer_error_code_str)?;
    Ok(PeerReadOutputDto {
        text: out.text,
        truncated: out.truncated,
    })
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn peer_agent_write(
    app: AppHandle,
    remote: State<'_, RemoteState>,
    device_id: String,
    pane_id: String,
    agent_id: String,
    generation: String,
    text: Option<String>,
    key: Option<String>,
    submit: bool,
    queue_on_grant: bool,
    origin: RemoteGrantOrigin,
) -> Result<PeerWriteResult, String> {
    peer_agent_write_inner(
        &app,
        &remote,
        device_id,
        pane_id,
        agent_id,
        generation,
        text,
        key,
        submit,
        queue_on_grant,
        origin,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn peer_agent_write_inner<R: Runtime>(
    app: &AppHandle<R>,
    remote: &RemoteState,
    device_id: String,
    pane_id: String,
    agent_id: String,
    generation: String,
    text: Option<String>,
    key: Option<String>,
    submit: bool,
    queue_on_grant: bool,
    origin: RemoteGrantOrigin,
) -> Result<PeerWriteResult, String> {
    require_paid_access(&app.state::<AuthState>(), "remote").await?;
    if !is_valid_peer_id(&device_id)
        || !kaya_core::history::io::is_valid_tab_id(&pane_id)
        || !is_valid_peer_id(&agent_id)
        || !is_valid_peer_generation(&generation)
    {
        return Ok(PeerWriteResult::Err {
            code: PeerErrorCode::BadRequest,
        });
    }
    if agent_id == ANTIGRAVITY_CLI_ID {
        return Ok(PeerWriteResult::Err {
            code: PeerErrorCode::OutOfScope,
        });
    }
    let text = text.map(|t| {
        kaya_core::llm::scrub::scrub_text(&t, kaya_core::llm::scrub::ScrubLevel::Strict).text
    });
    if text
        .as_ref()
        .is_some_and(|t| t.len() > PEER_WRITE_TEXT_MAX_BYTES)
        || (text.is_none() && key.is_none())
        || (text.is_some() && key.is_some())
    {
        return Ok(PeerWriteResult::Err {
            code: PeerErrorCode::BadRequest,
        });
    }

    let Some(bridge) = remote.peer_bridge().await else {
        return Ok(PeerWriteResult::Err {
            code: PeerErrorCode::StaleInstance,
        });
    };
    let Some(entry) = bridge
        .list_agents(Some(&device_id))
        .into_iter()
        .find(|e| e.pane_id == pane_id && e.agent_id == agent_id && e.generation == generation)
    else {
        return Ok(PeerWriteResult::Err {
            code: PeerErrorCode::StaleInstance,
        });
    };

    match bridge
        .write_input(
            &entry,
            RemoteWriteInput {
                text,
                key,
                submit,
                queue_on_grant,
                origin,
            },
        )
        .await
    {
        Ok(RemoteWriteOutcome::Ok { duplicate_warning }) => {
            Ok(PeerWriteResult::Ok { duplicate_warning })
        }
        Ok(RemoteWriteOutcome::NeedGrant {
            grant_id, preview, ..
        }) => Ok(PeerWriteResult::NeedGrant { grant_id, preview }),
        Ok(RemoteWriteOutcome::Denied { code }) | Err(code) => Ok(PeerWriteResult::Err { code }),
    }
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn peer_interaction_answer(
    app: AppHandle,
    remote: State<'_, RemoteState>,
    device_id: String,
    pane_id: String,
    agent_id: String,
    generation: String,
    waiting_token: String,
    key: String,
) -> Result<(), String> {
    peer_interaction_answer_inner(
        &app,
        &remote,
        device_id,
        pane_id,
        agent_id,
        generation,
        waiting_token,
        key,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn peer_interaction_answer_inner<R: Runtime>(
    app: &AppHandle<R>,
    remote: &RemoteState,
    device_id: String,
    pane_id: String,
    agent_id: String,
    generation: String,
    waiting_token: String,
    key: String,
) -> Result<(), String> {
    require_paid_access(&app.state::<AuthState>(), "remote").await?;
    if !is_valid_peer_id(&device_id)
        || !kaya_core::history::io::is_valid_tab_id(&pane_id)
        || !is_valid_peer_id(&agent_id)
        || !is_valid_peer_generation(&generation)
        || waiting_token.trim().is_empty()
        || key.len() != 1
        || !key
            .bytes()
            .next()
            .is_some_and(|b| (b'1'..=b'9').contains(&b))
    {
        return Err("bad_request".into());
    }
    if agent_id == ANTIGRAVITY_CLI_ID {
        return Err("out_of_scope".into());
    }
    let bridge = remote
        .peer_bridge()
        .await
        .ok_or_else(|| "stale_instance".to_owned())?;
    let entry = bridge
        .list_agents(Some(&device_id))
        .into_iter()
        .find(|e| e.pane_id == pane_id && e.agent_id == agent_id && e.generation == generation)
        .ok_or_else(|| "stale_instance".to_owned())?;
    bridge
        .answer_menu(&entry, key, waiting_token)
        .await
        .map_err(peer_error_code_str)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn peer_grant_respond(
    app: AppHandle,
    remote: State<'_, RemoteState>,
    device_id: String,
    grant_id: String,
    pane_id: String,
    agent_id: String,
    generation: String,
    approved: bool,
) -> Result<(), String> {
    peer_grant_respond_inner(
        &app, &remote, device_id, grant_id, pane_id, agent_id, generation, approved,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn peer_grant_respond_inner<R: Runtime>(
    app: &AppHandle<R>,
    remote: &RemoteState,
    device_id: String,
    grant_id: String,
    pane_id: String,
    agent_id: String,
    generation: String,
    approved: bool,
) -> Result<(), String> {
    // 付费门仅拦截批准；降级/登出用户永远允许拒绝待决授权。
    if approved {
        require_paid_access(&app.state::<AuthState>(), "remote").await?;
    }
    let node_ctx = remote.peer_node_context().await;
    let bridge = remote.peer_bridge().await;
    peer_grant_respond_with_context(
        app,
        remote.peer_shared(),
        node_ctx,
        bridge,
        device_id,
        grant_id,
        pane_id,
        agent_id,
        generation,
        approved,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn peer_grant_respond_with_context<R: Runtime>(
    app: &AppHandle<R>,
    shared: &PeerShared,
    node_ctx: Option<(Arc<dyn PeerSender>, node::NodeExecDeps)>,
    bridge: Option<Arc<bridge::PeerBridge>>,
    device_id: String,
    grant_id: String,
    pane_id: String,
    agent_id: String,
    generation: String,
    approved: bool,
) -> Result<(), String> {
    // 付费门仅拦截批准；降级/登出用户永远允许拒绝待决授权。
    if approved {
        require_paid_access(&app.state::<AuthState>(), "remote").await?;
    }
    if !is_valid_peer_id(&device_id)
        || !is_valid_peer_id(&grant_id)
        || !kaya_core::history::io::is_valid_tab_id(&pane_id)
        || !is_valid_peer_id(&agent_id)
        || !is_valid_peer_generation(&generation)
    {
        return Err("bad_request".into());
    }
    if agent_id == ANTIGRAVITY_CLI_ID {
        return Err("out_of_scope".into());
    }

    // 分流：若在本机 B 端待决表内 → 本地直接裁决；否则走 A 端经 bridge 发回执行端。
    if shared.grants.get_pending(&grant_id).is_some() {
        let (sender, node_deps) = node_ctx.ok_or_else(|| "stale_instance".to_owned())?;
        return grants::respond_on_executor(
            Some(app.clone()),
            sender,
            shared.grants.clone(),
            node_deps,
            Some(&device_id),
            &grant_id,
            &pane_id,
            &agent_id,
            &generation,
            approved,
        )
        .await;
    }

    let bridge = bridge.ok_or_else(|| "stale_instance".to_owned())?;
    bridge
        .send_grant_decision(
            &device_id,
            &grant_id,
            &pane_id,
            &agent_id,
            &generation,
            approved,
        )
        .await
}
