//! 跨机协同 v2 节点子系统单元测试与集成测试。

use std::collections::{BTreeMap, HashMap};
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex as FastMutex;
use tauri::{Listener, Manager};
use tokio::sync::{broadcast, watch, Mutex};

#[cfg(unix)]
use kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID;
use kaya_core::agents::state_registry::{
    new_agent_state_registry, reconcile_observed_instance, seed, AgentRunState,
};
use kaya_core::pty::history::new_terminal_history_store;
#[cfg(unix)]
use kaya_core::pty::history::TerminalHistoryEntry;
use kaya_core::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};
use kaya_core::pty::writer_store::TerminalWriterStore;
#[cfg(unix)]
use kaya_core::pty::writer_store::{dup_master_fd_for_shell, WriterEntry};
use kaya_core::remote::peer_access::{
    save_peer_access, PeerAccessConfig, PeerDevicePolicy, PEER_ACCESS_SCHEMA_VERSION,
};
#[cfg(unix)]
use kaya_core::remote::peer_agent_access::{screen_fingerprint, waiting_tickets};
use kaya_core::remote::peer_agent_access::{
    RemoteAgentBridge, RemoteAgentEntry, RemoteGrantOrigin, RemoteWriteInput, RemoteWriteOutcome,
};
use kaya_core::remote::peer_protocol::{
    encode_peer_envelope, PeerAccessMode, PeerAgentEventKind, PeerAgentEventV2, PeerEnvelopeV2,
    PeerErrorCode, PeerFrameV2, PeerGrantAction, PeerGrantResolution, PeerGrantSync, PeerHelloV2,
    PeerReadOp, PeerReadReply, PeerReadRequest, PeerReadResult, PeerWriteOp, PeerWriteReply,
    PeerWriteRequest, PeerWriteResult, PEER_PROTOCOL_VERSION,
};
use kaya_core::remote::peer_sender::{PeerAgentSink, PeerSender};
use kaya_core::remote::protocol::{AppFrame, PresenceFrame, PresenceMeta, PROTOCOL_VERSION};
use kaya_core::remote::transport::TransportStatus;

use crate::auth_state::{EntitlementSnapshot, Plan, Status};
use crate::auth_tauri::AuthState;
use crate::channel_tauri::{
    dispatch_card_action_with_remote, resolve_remote_card_notice, CardActionDedup,
    RemoteCardPendingMap,
};
#[cfg(unix)]
use crate::interaction_watch_tauri::run_interaction_answer_committed;
use crate::interaction_watch_tauri::{
    clear_generation_scrollback_baseline, generation_scrollback_baseline,
    record_generation_scrollback_baseline, AgentStatusSinkRegistry,
};
use crate::pty_tauri::{
    append_scrollback_impl, delete_scrollback_impl, read_scrollback_after_baseline,
    scrollback_monotonic_offset, scrollback_path_for_tab, PtyState, SCROLLBACK_LOG_MAX_BYTES,
};
use crate::remote_tauri::{remote_disable_inner, RemoteState};

use super::grants::{
    grant_sync_ui_frame, reconcile_grants_with_access, respond_on_executor, RemoteGrantManager,
};
#[cfg(unix)]
use super::node::dispatch_write_request;
use super::node::{
    dispatch_read_request, BoundedPeerExecutor, NodeExecDeps, MAX_INFLIGHT_GLOBAL,
    MAX_INFLIGHT_PER_DEVICE,
};
use super::{
    peer_access_dir_for, peer_access_set_inner, peer_agent_read_inner, peer_agent_write_inner,
    peer_grant_respond_inner, peer_interaction_answer_inner, PeerShared, PEER_FRAME_EVENT,
    PEER_GRANT_RESOLVED_EVENT,
};

type GuardedSendEntry = (String, PeerFrameV2, Arc<dyn Fn() -> bool + Send + Sync>);

#[derive(Default)]
struct RecordingPeerSender {
    sent: FastMutex<Vec<(String, PeerFrameV2)>>,
    guards: FastMutex<Vec<GuardedSendEntry>>,
    checked_panes: FastMutex<Vec<(String, Option<String>, PeerFrameV2)>>,
    purged: FastMutex<Vec<(String, Option<String>)>>,
    fail_try_send: FastMutex<Option<String>>,
    scripted_acks: FastMutex<
        std::collections::VecDeque<
            Result<Option<kaya_core::remote::peer_sender::PeerSendAck>, String>,
        >,
    >,
    urgent_acks: FastMutex<std::collections::VecDeque<kaya_core::remote::peer_sender::PeerSendAck>>,
    notify: tokio::sync::Notify,
}

impl RecordingPeerSender {
    fn drain(&self) -> Vec<(String, PeerFrameV2)> {
        std::mem::take(&mut *self.sent.lock())
    }

    fn drain_purged(&self) -> Vec<(String, Option<String>)> {
        std::mem::take(&mut *self.purged.lock())
    }

    fn drain_guards(&self) -> Vec<GuardedSendEntry> {
        std::mem::take(&mut *self.guards.lock())
    }

    fn drain_checked_panes(&self) -> Vec<(String, Option<String>, PeerFrameV2)> {
        std::mem::take(&mut *self.checked_panes.lock())
    }

    fn set_fail_try_send(&self, err: Option<&str>) {
        *self.fail_try_send.lock() = err.map(str::to_owned);
    }

    fn push_script(
        &self,
        item: Result<Option<kaya_core::remote::peer_sender::PeerSendAck>, String>,
    ) {
        self.scripted_acks.lock().push_back(item);
    }

    #[cfg(unix)]
    fn push_urgent_ack(&self, ack: kaya_core::remote::peer_sender::PeerSendAck) {
        self.urgent_acks.lock().push_back(ack);
    }

    async fn wait_matching<T>(
        &self,
        mut pred: impl FnMut(&(String, PeerFrameV2)) -> Option<T>,
    ) -> T {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut sent = self.sent.lock();
                if let Some((idx, val)) = sent
                    .iter()
                    .enumerate()
                    .find_map(|(i, item)| pred(item).map(|v| (i, v)))
                {
                    sent.remove(idx);
                    return val;
                }
            }
            notified.await;
        }
    }

    async fn wait_for_write_request(&self) -> PeerWriteRequest {
        tokio::time::timeout(
            Duration::from_secs(3),
            self.wait_matching(|(_, f)| match f {
                PeerFrameV2::WriteRequest(r) => Some(r.clone()),
                _ => None,
            }),
        )
        .await
        .expect("timed out waiting for WriteRequest")
    }

    async fn wait_for_read_reply_ok(&self, expected_request_id: &str) -> (String, bool) {
        let req_id = expected_request_id.to_owned();
        tokio::time::timeout(
            Duration::from_secs(3),
            self.wait_matching(|(_, f)| match f {
                PeerFrameV2::ReadReply(PeerReadReply { request_id, result })
                    if request_id == &req_id =>
                {
                    match result {
                        PeerReadResult::Ok {
                            text, truncated, ..
                        } => Some((text.clone(), *truncated)),
                        PeerReadResult::Err { code } => {
                            panic!("expected ReadReply::Ok for {req_id}, got Err({code:?})")
                        }
                    }
                }
                _ => None,
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for ReadReply::Ok({expected_request_id})"))
    }
}

impl PeerSender for RecordingPeerSender {
    fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
        self.sent.lock().push((target_device_id.to_owned(), frame));
        self.notify.notify_waiters();
    }

    fn try_send_to(&self, target_device_id: &str, frame: PeerFrameV2) -> Result<(), String> {
        if let Some(err) = self.fail_try_send.lock().clone() {
            return Err(err);
        }
        self.sent.lock().push((target_device_id.to_owned(), frame));
        self.notify.notify_waiters();
        Ok(())
    }

    fn send_to_checked(
        &self,
        target_device_id: &str,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), String> {
        self.send_to_checked_for_pane(target_device_id, None, frame, guard)
    }

    fn send_to_checked_for_pane(
        &self,
        target_device_id: &str,
        pane_id: Option<&str>,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), String> {
        if let Some(ref g) = guard {
            if !g() {
                return Err("pre_send_guard_rejected".to_string());
            }
        }
        if let Some(err) = self.fail_try_send.lock().clone() {
            return Err(err);
        }
        self.checked_panes.lock().push((
            target_device_id.to_owned(),
            pane_id.map(str::to_owned),
            frame.clone(),
        ));
        if let Some(g) = guard {
            self.guards
                .lock()
                .push((target_device_id.to_owned(), frame.clone(), g));
        }
        self.sent.lock().push((target_device_id.to_owned(), frame));
        self.notify.notify_waiters();
        Ok(())
    }

    fn send_to_checked_acked(
        &self,
        target_device_id: &str,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<Option<kaya_core::remote::peer_sender::PeerSendAck>, String> {
        if let Some(next) = self.scripted_acks.lock().pop_front() {
            if let Some(ref g) = guard {
                if !g() {
                    return Err("pre_send_guard_rejected".to_string());
                }
            }
            return match next {
                Ok(ack) => {
                    self.sent.lock().push((target_device_id.to_owned(), frame));
                    self.notify.notify_waiters();
                    Ok(ack)
                }
                Err(e) => Err(e),
            };
        }
        self.send_to_checked(target_device_id, frame, guard)
            .map(|()| None)
    }

    fn send_urgent_acked(
        &self,
        target_device_id: &str,
        frame: PeerFrameV2,
    ) -> Option<kaya_core::remote::peer_sender::PeerSendAck> {
        self.send_urgent(target_device_id, frame);
        self.urgent_acks.lock().pop_front()
    }

    fn purge_queued_for(&self, target_device_id: &str, pane_id: Option<&str>) {
        self.purged
            .lock()
            .push((target_device_id.to_owned(), pane_id.map(str::to_owned)));
    }
}

fn allow_paid_gate() -> super::bridge::PaidAccessGate {
    Arc::new(|| Box::pin(async { Ok(()) }))
}

fn paid_snapshot() -> EntitlementSnapshot {
    EntitlementSnapshot {
        user_id: "u1".into(),
        provider: "yunhou".into(),
        nickname: Some("test".into()),
        email: Some("u1@example.com".into()),
        plan: Plan::Monthly,
        status: Status::Active,
        has_access: true,
        trial_started_at: None,
        trial_expires_at: None,
        subscription_expires_at: Some(chrono::Utc::now() + chrono::Duration::days(30)),
        verified_at: chrono::Utc::now(),
    }
}

fn expired_snapshot() -> EntitlementSnapshot {
    let mut s = paid_snapshot();
    s.status = Status::Expired;
    s.subscription_expires_at = Some(chrono::Utc::now() - chrono::Duration::days(5));
    s
}

struct PeerFixture {
    _dir: tempfile::TempDir,
    app: tauri::App<tauri::test::MockRuntime>,
    home: String,
    llm_writers: TerminalWriterStore,
    llm_history: kaya_core::pty::history::TerminalHistoryStore,
    agent_registry: kaya_core::agents::state_registry::AgentStateRegistry,
}

fn peer_fixture() -> PeerFixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_string_lossy().into_owned();
    let kaya = dir.path().join(".kaya");
    std::fs::create_dir_all(&kaya).unwrap();

    let app = tauri::test::mock_app();
    let kaya_str = kaya.to_string_lossy().into_owned();
    let llm = kaya_core::llm::state::LLMState::new(
        kaya_core::llm::conversation::ConversationStore::new(),
        kaya_core::llm::tool_registry::ToolRegistry::new(),
        Arc::new(Mutex::new(kaya_core::llm::scrub::ScrubLevel::Balanced)),
        kaya_str.clone(),
        home.clone(),
        Arc::new(parking_lot::RwLock::new(
            kaya_core::llm::search_config::SearchProvidersConfig::default(),
        )),
        None,
        kaya_core::llm::policy::PolicyContext {
            home: home.clone(),
            cwd: kaya_str.clone(),
            trusted_root: kaya_str.clone(),
            restrict_sensitive_reads: false,
        },
        kaya_str,
        "/bin/zsh".into(),
        8,
        102_400,
        Arc::new(HashMap::new()),
        kaya_core::pty::new_terminal_history_store(),
        kaya_core::pty::TerminalWriterStore::new(),
        kaya_core::llm::control_grants::new_control_grant_store(),
        kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
    );
    let llm_writers = llm.terminal_writers.clone();
    let llm_history = llm.terminal_history.clone();
    let agent_registry = llm.agent_state_registry.clone();
    let pty = PtyState::new(
        llm.terminal_history.clone(),
        llm.terminal_writers.clone(),
        llm.control_grants.clone(),
        llm.config_edit_grants.clone(),
    );
    let auth = AuthState::new(false);
    *auth.snapshot.try_write().expect("uncontested") = Some(paid_snapshot());

    app.manage(std::sync::Arc::new(
        crate::agent_observation_commands::AgentObservationState::with_root(
            kaya,
            &llm.terminal_writers,
        ),
    ));
    app.manage(llm);
    app.manage(pty);
    app.manage(auth);
    app.manage(RemoteState::new());
    app.manage(Arc::new(AgentStatusSinkRegistry::new()));
    PeerFixture {
        _dir: dir,
        app,
        home,
        llm_writers,
        llm_history,
        agent_registry,
    }
}

#[cfg(unix)]
struct PtyRecorder {
    writer: Box<dyn Write + Send>,
    written: Arc<FastMutex<Vec<u8>>>,
}

#[cfg(unix)]
impl Write for PtyRecorder {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.writer.write(buf)?;
        self.written.lock().extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

#[cfg(unix)]
struct ChildGuard(Box<dyn portable_pty::Child + Send + Sync>);

#[cfg(unix)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
struct LiveAgentPane {
    _child: ChildGuard,
    // portable-pty 的 UnixMasterWriter 析构时会写换行和 VEOF。注入故障 writer
    // 替换注册项时仍须保活原 writer，否则假 agent 的 getchar 会提前读到 EOF。
    _writer: kaya_core::pty::session::SharedWriter,
    _master: Box<dyn portable_pty::MasterPty + Send>,
    _dir: tempfile::TempDir,
    tab_id: String,
    agent_id: String,
    generation: String,
    written: Arc<FastMutex<Vec<u8>>>,
}

#[cfg(unix)]
fn spawn_fake_agent_pane(
    agent_id: &str,
    writers: &TerminalWriterStore,
    history: &kaya_core::pty::history::TerminalHistoryStore,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    screen_seed: &[u8],
) -> LiveAgentPane {
    let dir = tempfile::tempdir().unwrap();
    let exe_name = match agent_id {
        "claude-code" => "claude",
        "kimi-code" => "kimi",
        "codex" => "codex",
        id if id == ANTIGRAVITY_CLI_ID => "agy",
        other => other,
    };
    let bin = dir.path().join(exe_name);
    let src = dir.path().join("agent.c");
    std::fs::write(
        &src,
        r#"#include <stdio.h>
#include <string.h>
int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--help") == 0) {
        puts("agent");
        return 0;
    }
    while (getchar() != EOF) { }
    return 0;
}"#,
    )
    .unwrap();
    let status = std::process::Command::new("cc")
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .unwrap();
    assert!(status.success());

    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = portable_pty::CommandBuilder::new(bin.as_os_str());
    cmd.env_clear();
    cmd.cwd(dir.path());
    let child = ChildGuard(pair.slave.spawn_command(cmd).unwrap());
    let pid = child.0.process_id().unwrap();
    drop(pair.slave);

    let tab_id = format!("pane-{}", uuid::Uuid::new_v4().simple());
    let alive = Arc::new(AtomicBool::new(true));
    let written = Arc::new(FastMutex::new(Vec::new()));
    let fd = dup_master_fd_for_shell(pair.master.as_ref(), Some(pid)).unwrap();
    let catalog = kaya_core::agents::catalog::load_catalog();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let generation = loop {
        let matched = matches!(
            kaya_core::agents::running::foreground_agent_outcome(&fd, &catalog),
            kaya_core::agents::running::DetectOutcome::Agent(ref a) if a.agent_id == agent_id
        );
        if matched {
            if let Some(identity) =
                kaya_core::agents::instance::input_instance_for_fd(&fd, &catalog)
            {
                break identity.generation();
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for fake agent pane {agent_id} (pid={pid}) to become foreground"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let writer: kaya_core::pty::session::SharedWriter =
        Arc::new(FastMutex::new(Box::new(PtyRecorder {
            writer: pair.master.take_writer().unwrap(),
            written: written.clone(),
        })));
    writers.insert(
        tab_id.clone(),
        WriterEntry {
            writer: writer.clone(),
            alive: alive.clone(),
            fg_fd: fd,
            domain: kaya_core::pty::PaneWriteDomain::new(),
        },
    );
    let mut entry = TerminalHistoryEntry::new(alive);
    entry.set_size(24, 80);
    entry.feed(screen_seed);
    history
        .lock()
        .unwrap()
        .insert(tab_id.clone(), Arc::new(std::sync::Mutex::new(entry)));

    seed(
        registry,
        &tab_id,
        agent_id,
        AgentRunState::Idle,
        "ready".into(),
        vec![],
        None,
    );
    reconcile_observed_instance(registry, &tab_id, agent_id, Some(&generation));

    LiveAgentPane {
        _child: child,
        _writer: writer,
        _master: pair.master,
        _dir: dir,
        tab_id,
        agent_id: agent_id.to_owned(),
        generation,
        written,
    }
}

fn node_deps_for(
    fx: &PeerFixture,
    peer_registry: kaya_core::remote::peer_registry::PeerRegistry,
) -> NodeExecDeps {
    let (grant_resolved_tx, _) = tokio::sync::broadcast::channel(128);
    NodeExecDeps {
        self_device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
        access_dir: peer_access_dir_for(&fx.home),
        history: fx.llm_history.clone(),
        writers: fx.llm_writers.clone(),
        state_registry: fx.agent_registry.clone(),
        write_dedup: fx
            .app
            .state::<kaya_core::llm::state::LLMState>()
            .write_dedup
            .clone(),
        peer_registry,
        remote_agents: kaya_core::remote::peer_agent_access::RemoteAgentRegistry::new(),
        pending_requests: kaya_core::remote::peer_agent_access::PendingPeerRequests::default(),
        agent_streams: Arc::new(FastMutex::new(
            kaya_core::remote::peer_event_stream::PeerEventStreams::default(),
        )),
        state_observer: None,
        peer_sink: None,
        access_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        write_receipts: super::node::WriteReceiptCache::default(),
        grant_origins: Arc::new(FastMutex::new(super::bridge::GrantOriginLedger::default())),
        early_grant_resolutions: Arc::new(FastMutex::new(HashMap::new())),
        grant_resolved_tx,
        grant_resolved_emitter: Arc::new(FastMutex::new(None)),
        peer_frame_emitter: Arc::new(FastMutex::new(None)),
        before_acquire_write_domain_hook: None,
        before_write_linearize_hook: None,
        before_commit_grant_hook: None,
        before_create_pending_hook: None,
    }
}

fn node_deps_for_shared(fx: &PeerFixture, shared: &PeerShared) -> NodeExecDeps {
    let mut deps = node_deps_for(fx, shared.registry.clone());
    deps.remote_agents = shared.remote_agents.clone();
    deps.pending_requests = shared.pending_requests.clone();
    deps.agent_streams = shared.agent_streams.clone();
    deps.access_epoch = shared.access_epoch.clone();
    deps.write_receipts = shared.write_receipts.clone();
    deps.grant_origins = shared.grant_origins.clone();
    deps.early_grant_resolutions = shared.early_grant_resolutions.clone();
    deps.grant_resolved_tx = shared.grant_resolved_tx.clone();
    deps.grant_resolved_emitter = shared.grant_resolved_emitter.clone();
    deps.peer_frame_emitter = shared.peer_frame_emitter.clone();
    deps
}

fn access_cfg_for(dev_id: &str, mode: PeerAccessMode, agents: Vec<&str>) -> PeerAccessConfig {
    let mut devices = BTreeMap::new();
    devices.insert(
        dev_id.to_owned(),
        PeerDevicePolicy {
            device_name: dev_id.to_owned(),
            mode,
            agents: agents.into_iter().map(str::to_owned).collect(),
        },
    );
    PeerAccessConfig {
        version: PEER_ACCESS_SCHEMA_VERSION,
        enabled: true,
        devices,
    }
}

#[test]
fn grant_sync_ui_frame_is_flattened_matching_frontend_schema() {
    let resolved = PeerGrantSync {
        grant_id: "grant-1".into(),
        pane_id: "tab-1".into(),
        agent_id: "claude-code".into(),
        generation: "10:1".into(),
        action: PeerGrantAction::Resolved(PeerGrantResolution::WriteFailed {
            code: PeerErrorCode::StaleInstance,
        }),
    };
    let val = grant_sync_ui_frame(&resolved);
    assert_eq!(val["type"], "grant_sync");
    assert_eq!(val["action"], "resolved");
    assert_eq!(val["status"], "write_failed");
    assert_eq!(val["code"], "stale_instance");
    assert_eq!(val["grant_id"], "grant-1");

    let decision = PeerGrantSync {
        grant_id: "grant-2".into(),
        pane_id: "tab-1".into(),
        agent_id: "claude-code".into(),
        generation: "10:1".into(),
        action: PeerGrantAction::Decision { approved: true },
    };
    let val2 = grant_sync_ui_frame(&decision);
    assert_eq!(val2["type"], "grant_sync");
    assert_eq!(val2["action"], "decision");
    assert_eq!(val2["approved"], true);
}

#[tokio::test]
async fn grant_reconcile_revokes_on_access_downgrade_or_agent_narrowing_and_emits_exited() {
    let fx = peer_fixture();
    let dir = peer_access_dir_for(&fx.home);
    let grants = Arc::new(RemoteGrantManager::default());
    let sender = Arc::new(RecordingPeerSender::default());
    let peers = kaya_core::remote::peer_registry::PeerRegistry::new();
    peers.upsert_hello(
        "dev-a",
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    seed(
        &fx.agent_registry,
        "tab-1",
        "claude-code",
        AgentRunState::Idle,
        "idle".into(),
        vec![],
        None,
    );
    reconcile_observed_instance(&fx.agent_registry, "tab-1", "claude-code", Some("11:1"));

    save_peer_access(
        &dir,
        &access_cfg_for("dev-a", PeerAccessMode::Control, vec!["claude-code"]),
    )
    .unwrap();
    let sink = PeerAgentSink::new(
        sender.clone(),
        peers.clone(),
        "dev-self".into(),
        fx.agent_registry.clone(),
        dir.clone(),
    );
    sink.emit(&TuiInteractionPayload {
        kind: "busy",
        tab_id: "tab-1".into(),
        agent_id: "claude-code".into(),
        excerpt: "running".into(),
        options: vec![],
        status: None,
    });
    let _ = sender.drain();

    grants.grant("dev-a", "tab-1", "claude-code", "11:1");
    let (pending, _) = grants
        .create_pending(
            "dev-a",
            "tab-1",
            "claude-code",
            "11:1",
            "req-1",
            "hi".into(),
            None,
        )
        .unwrap();
    assert!(grants.is_granted("dev-a", "tab-1", "claude-code", "11:1"));

    // 收紧 agents 剔除 claude-code -> 立即撤权 + 终止 pending + 补发 AgentEvent(Exited)
    save_peer_access(
        &dir,
        &access_cfg_for("dev-a", PeerAccessMode::Control, vec!["codex"]),
    )
    .unwrap();
    sink.reconcile_access();
    reconcile_grants_with_access(Some(fx.app.handle()), Some(sender.as_ref()), &grants, &dir);

    assert!(!grants.is_granted("dev-a", "tab-1", "claude-code", "11:1"));
    assert!(grants.get_pending(&pending.grant_id).is_none());
    let frames = sender.drain();
    assert!(frames.iter().any(|(d, f)| d == "dev-a"
        && matches!(f, PeerFrameV2::GrantSync(gs) if gs.grant_id == pending.grant_id && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::Expired)))));
    assert!(frames.iter().any(|(d, f)| d == "dev-a"
        && matches!(f, PeerFrameV2::AgentEvent(ev) if ev.pane_id == "tab-1" && ev.event_kind == PeerAgentEventKind::Exited)));
}

#[tokio::test]
async fn queue_on_grant_executes_write_before_persisting_grant_and_rolls_back_on_error() {
    let fx = peer_fixture();
    let sender = Arc::new(RecordingPeerSender::default());
    let peers = kaya_core::remote::peer_registry::PeerRegistry::new();
    peers.mark_online("dev-a", Some("A"));
    let deps = node_deps_for(&fx, peers);
    let grants = Arc::new(RemoteGrantManager::default());
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for("dev-a", PeerAccessMode::Control, vec![]),
    )
    .unwrap();

    // Case 1: queued write fails (missing writer) -> WriteFailed & grant MUST NOT persist
    let (p_fail, _) = grants
        .create_pending(
            "dev-a",
            "missing-pane",
            "claude-code",
            "999:1",
            "r1",
            "echo hi".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("echo hi".into()),
                key: None,
                submit: true,
            }),
        )
        .unwrap();
    respond_on_executor(
        Some(fx.app.handle().clone()),
        sender.clone(),
        grants.clone(),
        deps.clone(),
        Some("dev-a"),
        &p_fail.grant_id,
        "missing-pane",
        "claude-code",
        "999:1",
        true,
    )
    .await
    .unwrap();
    assert!(!grants.is_granted("dev-a", "missing-pane", "claude-code", "999:1"));
    let frames = sender.drain();
    assert!(frames.iter().any(|(_, f)| matches!(
        f,
        PeerFrameV2::GrantSync(gs)
            if gs.grant_id == p_fail.grant_id
                && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::WriteFailed { .. }))
    )));

    // Case 2: queued write succeeds -> grant persists & ApprovedAndExecuted broadcast
    #[cfg(unix)]
    {
        let pane = spawn_fake_agent_pane(
            "kimi-code",
            &deps.writers,
            &deps.history,
            &deps.state_registry,
            b"> ",
        );
        let (p_ok, _) = grants
            .create_pending(
                "dev-a",
                &pane.tab_id,
                &pane.agent_id,
                &pane.generation,
                "r2",
                "hello".into(),
                Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                    text: Some("hello".into()),
                    key: None,
                    submit: false,
                }),
            )
            .unwrap();
        respond_on_executor(
            Some(fx.app.handle().clone()),
            sender.clone(),
            grants.clone(),
            deps.clone(),
            Some("dev-a"),
            &p_ok.grant_id,
            &pane.tab_id,
            &pane.agent_id,
            &pane.generation,
            true,
        )
        .await
        .unwrap();
        assert!(grants.is_granted("dev-a", &pane.tab_id, &pane.agent_id, &pane.generation));
        assert_eq!(pane.written.lock().as_slice(), b"hello");
        let frames = sender.drain();
        assert!(frames.iter().any(|(_, f)| matches!(
            f,
            PeerFrameV2::GrantSync(gs)
                if gs.grant_id == p_ok.grant_id
                    && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted))
        )));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn b_node_works_with_coding_mode_false_and_enforces_peers_json_and_agy_exclusion() {
    let fx = peer_fixture();
    let peers = kaya_core::remote::peer_registry::PeerRegistry::new();
    let deps = node_deps_for(&fx, peers);
    let grants = Arc::new(RemoteGrantManager::default());
    let sender = Arc::new(RecordingPeerSender::default());
    let exec = BoundedPeerExecutor::default();

    let injected_api_key = "sk-ant-api03-1234567890abcdef1234567890abcdef";
    let injected_email = "ops-secret@internal.example.com";
    let raw_seed = format!("KEY={injected_api_key} email={injected_email}\n> ");
    // 正向基线：未脱敏画面确实包含完整敏感凭据与严格档 PII，且 Strict 脱敏能够命中两者。
    assert!(raw_seed.contains(injected_api_key));
    assert!(raw_seed.contains(injected_email));
    let baseline_scrub =
        kaya_core::llm::scrub::scrub_text(&raw_seed, kaya_core::llm::scrub::ScrubLevel::Strict);
    assert!(baseline_scrub.had_redactions);
    assert!(!baseline_scrub.text.contains(injected_api_key));
    assert!(!baseline_scrub.text.contains(injected_email));

    let pane = spawn_fake_agent_pane(
        "claude-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        raw_seed.as_bytes(),
    );
    {
        let h = deps.history.lock().unwrap();
        let entry = h.get(&pane.tab_id).unwrap().lock().unwrap();
        let grid_text = entry.live_grid_handle().unwrap().lock().snapshot().text;
        assert!(
            grid_text.contains(injected_api_key) && grid_text.contains(injected_email),
            "正向基线失败，live grid 未含注入凭据: {grid_text:?}"
        );
    }
    let agy_tab_id = format!("pane-agy-{}", uuid::Uuid::new_v4().simple());
    let agy_generation = "999:1".to_string();
    {
        let mut entry = TerminalHistoryEntry::new(Arc::new(AtomicBool::new(true)));
        entry.set_size(24, 80);
        entry.feed(b"agy private screen");
        deps.history
            .lock()
            .unwrap()
            .insert(agy_tab_id.clone(), Arc::new(std::sync::Mutex::new(entry)));
        seed(
            &deps.state_registry,
            &agy_tab_id,
            ANTIGRAVITY_CLI_ID,
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(
            &deps.state_registry,
            &agy_tab_id,
            ANTIGRAVITY_CLI_ID,
            Some(&agy_generation),
        );
    }

    async fn wait_for_frame(
        sender: &RecordingPeerSender,
        desc: &str,
        pred: fn(&PeerFrameV2) -> bool,
    ) -> (String, PeerFrameV2) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let sent = sender.drain();
            if let Some(found) = sent.into_iter().find(|(_, f)| pred(f)) {
                return found;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for frame: {desc}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    // 1. peers.json Observe-only allows ReadRequest, denies WriteRequest
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for("dev-a", PeerAccessMode::Observe, vec![]),
    )
    .unwrap();
    dispatch_read_request(
        &exec,
        sender.clone(),
        deps.clone(),
        "dev-a".into(),
        PeerReadRequest {
            request_id: "read-1".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerReadOp::Screen,
            tail_kb: None,
            strict_scrub: true,
        },
    );
    let (_, read1_frame) = wait_for_frame(&sender, "read-1 ok scrubbed", |f| {
        matches!(
            f,
            PeerFrameV2::ReadReply(PeerReadReply {
                request_id,
                ..
            }) if request_id == "read-1"
        )
    })
    .await;
    match read1_frame {
        PeerFrameV2::ReadReply(PeerReadReply {
            result: PeerReadResult::Ok { text, .. },
            ..
        }) => {
            assert!(
                !text.contains(injected_api_key),
                "注入的精确 API Key 不得泄露: {text}"
            );
            assert!(
                !text.contains(injected_email),
                "注入的严格档 PII 不得泄露: {text}"
            );
            assert!(text.contains("[REDACTED:"), "必须落入脱敏占位符: {text}");
            assert!(text.contains("> "), "常规终端内容应保留: {text}");
        }
        other => panic!("unexpected read-1 reply: {other:?}"),
    }

    // Write denied under Observe
    dispatch_write_request(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        grants.clone(),
        deps.clone(),
        "dev-a".into(),
        PeerWriteRequest {
            request_id: "write-deny".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("ls".into()),
                key: None,
                submit: true,
                queue_on_grant: false,
                require_existing_grant: false,
            },
        },
    );
    wait_for_frame(&sender, "write-deny access_denied", |f| {
        matches!(
            f,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id,
                result: PeerWriteResult::Err {
                    code: PeerErrorCode::AccessDenied
                }
            }) if request_id == "write-deny"
        )
    })
    .await;

    // 2. Control mode works with zero coding_mode dependency once granted
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for("dev-a", PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    grants.grant("dev-a", &pane.tab_id, &pane.agent_id, &pane.generation);
    dispatch_write_request(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        grants.clone(),
        deps.clone(),
        "dev-a".into(),
        PeerWriteRequest {
            request_id: "write-ok".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("hi".into()),
                key: None,
                submit: false,
                queue_on_grant: false,
                require_existing_grant: false,
            },
        },
    );
    wait_for_frame(&sender, "write-ok", |f| {
        matches!(
            f,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id,
                result: PeerWriteResult::Ok { .. }
            }) if request_id == "write-ok"
        )
    })
    .await;
    assert_eq!(pane.written.lock().as_slice(), b"hi");

    // 3. AGY always OutOfScope on Read and Write
    dispatch_read_request(
        &exec,
        sender.clone(),
        deps.clone(),
        "dev-a".into(),
        PeerReadRequest {
            request_id: "read-agy".into(),
            pane_id: agy_tab_id.clone(),
            agent_id: ANTIGRAVITY_CLI_ID.into(),
            generation: agy_generation.clone(),
            op: PeerReadOp::Screen,
            tail_kb: None,
            strict_scrub: true,
        },
    );
    wait_for_frame(&sender, "read-agy out_of_scope", |f| {
        matches!(
            f,
            PeerFrameV2::ReadReply(PeerReadReply {
                request_id,
                result: PeerReadResult::Err {
                    code: PeerErrorCode::OutOfScope
                }
            }) if request_id == "read-agy"
        )
    })
    .await;
    dispatch_write_request(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        grants.clone(),
        deps.clone(),
        "dev-a".into(),
        PeerWriteRequest {
            request_id: "write-agy".into(),
            pane_id: agy_tab_id.clone(),
            agent_id: ANTIGRAVITY_CLI_ID.into(),
            generation: agy_generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("hi".into()),
                key: None,
                submit: false,
                queue_on_grant: false,
                require_existing_grant: false,
            },
        },
    );
    wait_for_frame(&sender, "write-agy out_of_scope", |f| {
        matches!(
            f,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id,
                result: PeerWriteResult::Err {
                    code: PeerErrorCode::OutOfScope
                }
            }) if request_id == "write-agy"
        )
    })
    .await;
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn cross_generation_and_post_rotation_scrollback_baseline_isolates_history() {
    let _lock = crate::HOME_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    let prev_home = std::env::var("HOME").ok();
    let prev_up = std::env::var("USERPROFILE").ok();
    std::env::set_var("HOME", tmp.path());
    std::env::set_var("USERPROFILE", tmp.path());

    let tab = format!("iso-tab-{}", uuid::Uuid::new_v4().simple());
    let gen_id = "4242:100";
    let pre_secret = "PRE_AGENT_SECRET_DO_NOT_LEAK_XYZ";
    append_scrollback_impl(&tab, format!("{pre_secret}\n").as_bytes()).unwrap();
    let base_before = scrollback_monotonic_offset(&tab);
    assert!(base_before > 0);

    // 记录代次基线后先测试无新增字节 -> 空文本
    record_generation_scrollback_baseline(&tab, gen_id);
    let baseline = generation_scrollback_baseline(&tab, gen_id).unwrap();
    assert_eq!(baseline, base_before);
    let (empty_after, _) = read_scrollback_after_baseline(&tab, Some(baseline), 64 * 1024).unwrap();
    assert!(empty_after.is_empty());

    // 写入足够多的字节触发 log rotation，随后再写入 post-agent 行
    let big_chunk = format!("{}\n", "Z".repeat((SCROLLBACK_LOG_MAX_BYTES as usize) / 2));
    append_scrollback_impl(&tab, big_chunk.as_bytes()).unwrap();
    append_scrollback_impl(&tab, big_chunk.as_bytes()).unwrap();
    append_scrollback_impl(&tab, b"POST_AGENT_LINE_VISIBLE\n").unwrap();
    assert!(
        crate::pty_tauri::wait_for_scrollback_rotation_idle(Duration::from_secs(3)),
        "scrollback rotation must complete within 3s"
    );
    let scrollback_path = scrollback_path_for_tab(&tab);
    let disk_len = std::fs::metadata(&scrollback_path).unwrap().len();
    let monotonic_after = scrollback_monotonic_offset(&tab);
    let file_start_offset = monotonic_after.saturating_sub(disk_len);
    assert!(
        file_start_offset > 0,
        "rotation 后 file_start_offset 必须大于 0: monotonic={monotonic_after}, disk_len={disk_len}"
    );
    assert!(
        disk_len < monotonic_after && disk_len <= SCROLLBACK_LOG_MAX_BYTES,
        "rotation 后磁盘文件长度必须收缩: disk_len={disk_len}, monotonic={monotonic_after}"
    );

    let (text, truncated) = read_scrollback_after_baseline(&tab, Some(baseline), 4096).unwrap();
    assert!(truncated, "rotation 跨过基线后 truncated 标记必须为 true");
    assert!(!text.contains(pre_secret), "基线前旧历史不得泄露: {text}");
    assert!(
        text.contains("POST_AGENT_LINE_VISIBLE"),
        "rotation 后仍须准确返回基线之后新增内容: {text}"
    );

    clear_generation_scrollback_baseline(&tab);
    assert!(generation_scrollback_baseline(&tab, gen_id).is_none());
    delete_scrollback_impl(&tab).unwrap();

    match prev_home {
        Some(v) => std::env::set_var("HOME", v),
        None => std::env::remove_var("HOME"),
    }
    match prev_up {
        Some(v) => std::env::set_var("USERPROFILE", v),
        None => std::env::remove_var("USERPROFILE"),
    }
}

#[cfg(unix)]
#[test]
fn menu_answer_consumes_waiting_token_only_right_before_write_all() {
    let writers = TerminalWriterStore::new();
    let history = new_terminal_history_store();
    let registry = new_agent_state_registry();
    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    let (watcher, _) = kaya_core::pty::interaction_watch::InteractionWatcher::new(&catalog);
    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &writers,
        &history,
        &registry,
        "  ▶ Run this command?\r\n   ▶ 1. Approve once\r\n     2. Reject\r\n".as_bytes(),
    );

    let obs = crate::interaction_watch_tauri::collect_observations(&history, &writers, &catalog)
        .into_iter()
        .find(|o| o.tab_id == pane.tab_id)
        .unwrap();
    let fp = screen_fingerprint(
        &obs.frame
            .tail(kaya_core::pty::interaction_watch::OBSERVATION_TAIL_LINES),
    );
    let options = watcher.menu_options(&pane.agent_id, &obs.frame);
    assert!(
        options.len() >= 2,
        "options={options:?} screen={:?}",
        obs.frame.text
    );
    waiting_tickets().lock().unwrap().observe_screen(
        &pane.tab_id,
        &pane.agent_id,
        Some(&pane.generation),
        &fp,
        options,
        "Run this command?",
    );
    let tok1 = waiting_tickets()
        .lock()
        .unwrap()
        .projection(&pane.tab_id, &pane.agent_id, &pane.generation)
        .unwrap()
        .token
        .clone();

    // 1. key 超出菜单选项个数 -> 校验失败，waiting_token 不得被消费！
    let err = run_interaction_answer_committed(
        &history,
        &writers,
        &pane.tab_id,
        "9",
        kaya_core::llm::scrub::ScrubLevel::Balanced,
        Duration::from_secs(1),
        None,
        Some(&|obs| {
            let obs_fp = screen_fingerprint(
                &obs.frame
                    .tail(kaya_core::pty::interaction_watch::OBSERVATION_TAIL_LINES),
            );
            waiting_tickets()
                .lock()
                .unwrap()
                .consume(
                    &pane.tab_id,
                    &pane.agent_id,
                    &pane.generation,
                    &tok1,
                    &obs_fp,
                )
                .map_err(str::to_owned)
        }),
        &catalog,
    )
    .unwrap_err();
    assert!(!err.is_empty());

    // 同一个 tok1 在失败后仍然有效，正常 key='1' 才真正消费并写入
    let label = run_interaction_answer_committed(
        &history,
        &writers,
        &pane.tab_id,
        "1",
        kaya_core::llm::scrub::ScrubLevel::Balanced,
        Duration::from_secs(1),
        None,
        Some(&|obs| {
            let obs_fp = screen_fingerprint(
                &obs.frame
                    .tail(kaya_core::pty::interaction_watch::OBSERVATION_TAIL_LINES),
            );
            waiting_tickets()
                .lock()
                .unwrap()
                .consume(
                    &pane.tab_id,
                    &pane.agent_id,
                    &pane.generation,
                    &tok1,
                    &obs_fp,
                )
                .map_err(str::to_owned)
        }),
        &catalog,
    )
    .unwrap();
    assert!(!label.is_empty());
    assert!(pane.written.lock().contains(&b'1'));

    // 二次使用同 tok1 被拒
    assert!(waiting_tickets()
        .lock()
        .unwrap()
        .consume(&pane.tab_id, &pane.agent_id, &pane.generation, &tok1, &fp)
        .is_err());
}

#[tokio::test]
async fn bounded_executor_rejects_above_8_per_device_and_32_global_with_busy() {
    let exec = BoundedPeerExecutor::default();
    let mut permits_dev_a = Vec::new();
    for _ in 0..MAX_INFLIGHT_PER_DEVICE {
        permits_dev_a.push(exec.try_acquire("dev-a").expect("<=8 per device"));
    }
    assert!(exec.try_acquire("dev-a").is_err(), "第 9 条同设备必须 Busy");

    // 其他设备可填满全局 32
    let mut other_permits = Vec::new();
    for idx in 1.. {
        if exec.inflight_global() >= MAX_INFLIGHT_GLOBAL {
            break;
        }
        let dev = format!("dev-{idx}");
        if let Ok(p) = exec.try_acquire(&dev) {
            other_permits.push(p);
        }
    }
    assert_eq!(exec.inflight_global(), MAX_INFLIGHT_GLOBAL);
    assert!(
        exec.try_acquire("dev-fresh").is_err(),
        "第 33 条全局必须 Busy"
    );

    drop(permits_dev_a.pop());
    assert!(exec.try_acquire("dev-a").is_ok());
    drop(permits_dev_a);
    drop(other_permits);

    // Verify dispatch_read_request immediately replies Busy on saturated device without awaiting
    let fx = peer_fixture();
    let mut dev_b_permits = Vec::new();
    for _ in 0..MAX_INFLIGHT_PER_DEVICE {
        dev_b_permits.push(exec.try_acquire("dev-b").unwrap());
    }
    let sender = Arc::new(RecordingPeerSender::default());
    let peers = kaya_core::remote::peer_registry::PeerRegistry::new();
    dispatch_read_request(
        &exec,
        sender.clone(),
        node_deps_for(&fx, peers),
        "dev-b".into(),
        PeerReadRequest {
            request_id: "r-busy".into(),
            pane_id: "t1".into(),
            agent_id: "claude-code".into(),
            generation: "1:1".into(),
            op: PeerReadOp::Screen,
            tail_kb: None,
            strict_scrub: false,
        },
    );
    let sent = sender.drain();
    assert!(matches!(
        &sent[0].1,
        PeerFrameV2::ReadReply(PeerReadReply {
            request_id,
            result: PeerReadResult::Err { code: PeerErrorCode::Busy }
        }) if request_id == "r-busy"
    ));
}

#[tokio::test]
async fn bridge_raii_drop_frees_pending_and_pump_handles_offline_challenge_and_incompatible_v() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let (presence_tx, presence_rx) = broadcast::channel::<PresenceFrame>(16);
    let (_status_tx, status_rx) = watch::channel(TransportStatus::Online);
    let (_shut_tx, shut_rx) = watch::channel(false);

    let deps = node_deps_for_shared(&fx, &shared);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "本机".into(),
        shared: shared.clone(),
        sender: sender.clone(),
        node_deps: deps.clone(),
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx,
        status_rx,
        was_online: true,
        shutdown: shut_rx,
        replay_sink: None,
        before_control_hello_hook: None,
        before_control_replay_hook: None,
    };

    let emitted_frames = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let ef = emitted_frames.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str(e.payload()) {
            ef.lock().push(v);
        }
    });

    // 1. 不兼容协议版本 (v=1) -> incompatible_version = true + 派发 incompatible_version 帧
    let bad_v = AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAB".into()),
        target_device_id: None,
        from_client_id: None,
        payload: serde_json::json!({
            "kind": "peer",
            "v": 1,
            "stream_id": "s1",
            "stream_seq": "1",
            "frame": { "type": "hello", "device_name": "Old" }
        }),
    };
    assert!(pump.handle_app_frame(&bad_v).await);
    let p = shared
        .registry
        .get("01ARZ3NDEKTSV4RRFFQ69G5FAB")
        .expect("incompatible peer recorded");
    assert!(p.incompatible_version);
    assert!(emitted_frames.lock().iter().any(|v| {
        v["from_device_id"] == "01ARZ3NDEKTSV4RRFFQ69G5FAB"
            && v["frame"]["type"] == "incompatible_version"
            && v["frame"]["protocol_v"] == 1
    }));

    // 2. Presence 上线 dev-c -> upsert + 走 HelloChallenge 握手续期 (2s 冷却不泛洪)
    let p_online = PresenceFrame {
        v: 1,
        device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAC".into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "Mac-C".into(),
            app_version: "3.3.6".into(),
        }),
    };
    pump.handle_presence(&p_online);
    pump.drain_control_workers().await;
    let _ = sender.drain();

    // 首条 stream-c 建立连接；随后换流 stream-c2 时触发 hello_challenge + 2s 冷却不泛洪
    let hello_init = AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAC".into()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-c",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Mac-C".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .unwrap(),
    };
    assert!(pump.handle_app_frame(&hello_init).await);
    pump.drain_control_workers().await;
    let _ = sender.drain();

    let hello_switch = AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAC".into()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-c2",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Mac-C".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .unwrap(),
    };
    assert!(pump.handle_app_frame(&hello_switch).await);
    pump.drain_control_workers().await;
    let nonce = sender
        .drain()
        .into_iter()
        .find_map(|(_, f)| match f {
            PeerFrameV2::Hello(h) => h.challenge_nonce,
            _ => None,
        })
        .expect("切换未认证流必须下发 challenge_nonce");
    assert!(pump.handle_app_frame(&hello_switch).await);
    pump.drain_control_workers().await;
    assert!(sender.drain().is_empty(), "2s 冷却期内不得重复发 challenge");

    // 回传 ack_nonce 完成新流认证
    let hello_ack = AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAC".into()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-c2",
            2,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Mac-C".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: Some(nonce),
            }),
        ))
        .unwrap(),
    };
    assert!(pump.handle_app_frame(&hello_ack).await);
    pump.drain_control_workers().await;
    assert!(
        shared
            .registry
            .get("01ARZ3NDEKTSV4RRFFQ69G5FAC")
            .unwrap()
            .online
    );

    // 3. Drop cancelled read_screen frees PendingPeerRequests slot
    let bridge = super::bridge::PeerBridge::with_paid_gate(
        "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    );
    let target = RemoteAgentEntry {
        device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAC".into(),
        device_name: "Mac-C".into(),
        pane_id: "tab-c".into(),
        agent_id: "claude-code".into(),
        generation: "10:1".into(),
        state: AgentRunState::Idle,
        access_mode: PeerAccessMode::Control,
        excerpt: String::new(),
        cwd: None,
        project: None,
        repo_key: None,
        git_branch: None,
        instance_number: None,
        options: vec![],
        waiting_token: None,
        status: None,
        native_observation: None,
        state_projection: None,
        updated_at_ms: 1,
    };
    shared.remote_agents.apply_event(
        "01ARZ3NDEKTSV4RRFFQ69G5FAC",
        "Mac-C",
        &PeerAgentEventV2 {
            pane_id: "tab-c".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Appeared,
            access_mode: PeerAccessMode::Control,
            excerpt: Some(String::new()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    {
        let read_fut = bridge.read_screen(&target, None, false);
        tokio::pin!(read_fut);
        assert!(futures::poll!(read_fut.as_mut()).is_pending());
    }

    // 4. Finding #5：开放认证流上的 GrantSync::Resolved(Approved) 正常放行；
    //    对端离线/关流后迟到或未认证的 GrantSync 必须静默丢弃（不覆盖 Expired 也不污染 early cache）。
    let resolved_events = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let re = resolved_events.clone();
    fx.app.listen(PEER_GRANT_RESOLVED_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str(e.payload()) {
            re.lock().push(v);
        }
    });
    let write_open_fut = tokio::spawn({
        let b_sender = sender.clone();
        let b_shared = shared.clone();
        let t = target.clone();
        async move {
            let b = super::bridge::PeerBridge::with_paid_gate(
                "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
                b_shared,
                b_sender,
                allow_paid_gate(),
            );
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("hi-open".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-open".into(),
                    },
                },
            )
            .await
        }
    });
    let open_req_id = sender.wait_for_write_request().await.request_id;
    assert!(
        pump.handle_app_frame(&AppFrame {
            v: PROTOCOL_VERSION,
            from_device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAC".into()),
            target_device_id: None,
            from_client_id: None,
            payload: encode_peer_envelope(&PeerEnvelopeV2::new(
                "stream-c2",
                3,
                PeerFrameV2::WriteReply(PeerWriteReply {
                    request_id: open_req_id,
                    result: PeerWriteResult::NeedGrant {
                        grant_id: "grant-open".into(),
                        preview: "hi-open".into(),
                    },
                }),
            ))
            .unwrap(),
        })
        .await
    );
    assert!(matches!(
        write_open_fut.await.unwrap().unwrap(),
        RemoteWriteOutcome::NeedGrant { ref grant_id, .. } if grant_id == "grant-open"
    ));
    assert!(
        pump.handle_app_frame(&AppFrame {
            v: PROTOCOL_VERSION,
            from_device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAC".into()),
            target_device_id: None,
            from_client_id: None,
            payload: encode_peer_envelope(&PeerEnvelopeV2::new(
                "stream-c2",
                4,
                PeerFrameV2::GrantSync(PeerGrantSync {
                    grant_id: "grant-open".into(),
                    pane_id: "tab-c".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    action: PeerGrantAction::Resolved(PeerGrantResolution::Approved),
                }),
            ))
            .unwrap(),
        })
        .await
    );
    {
        let events = resolved_events.lock();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["grant_id"], "grant-open");
        assert_eq!(events[0]["origin_kind"], "desktop_llm");
        assert_eq!(
            events[0]["resolution"],
            serde_json::to_value(PeerGrantResolution::Approved).unwrap()
        );
    }

    let write_fut = tokio::spawn({
        let b_sender = sender.clone();
        let b_shared = shared.clone();
        let t = target.clone();
        async move {
            let b = super::bridge::PeerBridge::with_paid_gate(
                "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
                b_shared,
                b_sender,
                allow_paid_gate(),
            );
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("hi".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-x".into(),
                    },
                },
            )
            .await
        }
    });
    let write_req_id = sender.wait_for_write_request().await.request_id;
    let need_grant_frame = AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAC".into()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-c2",
            5,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: write_req_id,
                result: PeerWriteResult::NeedGrant {
                    grant_id: "grant-live".into(),
                    preview: "hi".into(),
                },
            }),
        ))
        .unwrap(),
    };
    assert!(pump.handle_app_frame(&need_grant_frame).await);
    assert!(matches!(
        write_fut.await.unwrap().unwrap(),
        RemoteWriteOutcome::NeedGrant { ref grant_id, .. } if grant_id == "grant-live"
    ));

    // 先把对端置为 offline（关闭 stream-c2 并触发 Expired），再投递 GrantSync::Resolved -> 必须静默丢弃！
    pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAC".into(),
        online: false,
        meta: None,
    });
    let grant_resolved = AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAC".into()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            "stream-c2",
            6,
            PeerFrameV2::GrantSync(PeerGrantSync {
                grant_id: "grant-live".into(),
                pane_id: "tab-c".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                action: PeerGrantAction::Resolved(PeerGrantResolution::Approved),
            }),
        ))
        .unwrap(),
    };
    assert!(pump.handle_app_frame(&grant_resolved).await);
    {
        let events = resolved_events.lock();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["grant_id"], "grant-live");
        assert_eq!(
            events[1]["resolution"],
            serde_json::to_value(PeerGrantResolution::Expired).unwrap()
        );
    }
    assert!(shared.early_grant_resolutions.lock().is_empty());
    drop(presence_tx);
}

#[tokio::test]
async fn paid_gate_enforced_on_read_write_answer_grant_approve_and_bypassed_on_deny_access_disable()
{
    let fx = peer_fixture();
    *fx.app.state::<AuthState>().snapshot.try_write().unwrap() = Some(expired_snapshot());
    let app = fx.app.handle();
    let remote = fx.app.state::<RemoteState>();
    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();

    // Paid actions MUST reject expired subscription
    let err_read = peer_agent_read_inner(
        app,
        &remote,
        "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
        "tab-1".into(),
        "claude-code".into(),
        "1:1".into(),
        "screen".into(),
        None,
    )
    .await
    .unwrap_err();
    assert!(err_read.starts_with("entitlement:"), "got {err_read}");

    let err_write = peer_agent_write_inner(
        app,
        &remote,
        "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
        "tab-1".into(),
        "claude-code".into(),
        "1:1".into(),
        Some("x".into()),
        None,
        false,
        false,
        RemoteGrantOrigin::Desktop {
            conversation_id: "c1".into(),
        },
    )
    .await
    .unwrap_err();
    assert!(err_write.starts_with("entitlement:"), "got {err_write}");

    let err_ans = peer_interaction_answer_inner(
        app,
        &remote,
        "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
        "tab-1".into(),
        "claude-code".into(),
        "1:1".into(),
        "tok-1".into(),
        "1".into(),
    )
    .await
    .unwrap_err();
    assert!(err_ans.starts_with("entitlement:"), "got {err_ans}");

    let err_approve = peer_grant_respond_inner(
        app,
        &remote,
        "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
        "grant-1".into(),
        "tab-1".into(),
        "claude-code".into(),
        "1:1".into(),
        true,
    )
    .await
    .unwrap_err();
    assert!(err_approve.starts_with("entitlement:"), "got {err_approve}");

    // Free / safety actions MUST succeed (or proceed past gate without entitlement error)
    peer_access_set_inner(app, &remote, &llm, PeerAccessConfig::default())
        .await
        .expect("peer_access_set 不得受付费门阻塞");
    remote_disable_inner(&remote, app)
        .await
        .expect("remote_disable 永远放行");

    let err_deny = peer_grant_respond_inner(
        app,
        &remote,
        "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
        "grant-1".into(),
        "tab-1".into(),
        "claude-code".into(),
        "1:1".into(),
        false,
    )
    .await
    .unwrap_err();
    assert!(
        !err_deny.starts_with("entitlement:"),
        "approved=false 不得被付费门拦截: {err_deny}"
    );
}

#[tokio::test]
async fn feishu_remote_card_action_never_writes_local_grants_and_resolves_card_plus_resume() {
    use async_trait::async_trait;
    use kaya_core::channels::outbound::{ChannelTransport, TaggedUpdate};
    use kaya_core::channels::CardAction;

    struct FakeTransport {
        pushed: FastMutex<Vec<(String, String)>>,
        patched: FastMutex<Vec<(String, String, String)>>,
    }
    #[async_trait]
    impl ChannelTransport for FakeTransport {
        async fn send_update(&self, _chat_id: &str, _update: &TaggedUpdate) -> Result<(), String> {
            Ok(())
        }
        async fn push_text(&self, chat_id: &str, text: &str) -> Result<(), String> {
            self.pushed.lock().push((chat_id.into(), text.into()));
            Ok(())
        }
        async fn resolve_card_action(
            &self,
            chat_id: &str,
            message_id: &str,
            resolved_text: &str,
        ) -> Result<(), String> {
            self.patched
                .lock()
                .push((chat_id.into(), message_id.into(), resolved_text.into()));
            Ok(())
        }
    }

    struct FakeBridge {
        decisions: FastMutex<Vec<(String, String, bool)>>,
    }
    #[async_trait]
    impl RemoteAgentBridge for FakeBridge {
        fn self_device_id(&self) -> Option<String> {
            Some("self".into())
        }
        fn list_agents(&self, _d: Option<&str>) -> Vec<RemoteAgentEntry> {
            vec![]
        }
        fn resolve_remote(
            &self,
            _p: &str,
            _d: Option<&str>,
        ) -> kaya_core::remote::peer_agent_access::TargetResolution {
            kaya_core::remote::peer_agent_access::TargetResolution::NotFound
        }
        async fn read_screen(
            &self,
            _t: &RemoteAgentEntry,
            _tail: Option<u64>,
            _strict: bool,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn read_report(
            &self,
            _t: &RemoteAgentEntry,
            _tail: Option<u64>,
            _strict: bool,
        ) -> Result<kaya_core::remote::peer_agent_access::RemoteReadOutput, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn write_input(
            &self,
            _t: &RemoteAgentEntry,
            _i: RemoteWriteInput,
        ) -> Result<RemoteWriteOutcome, PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn answer_menu(
            &self,
            _t: &RemoteAgentEntry,
            _k: String,
            _w: String,
        ) -> Result<(), PeerErrorCode> {
            Err(PeerErrorCode::Internal)
        }
        async fn send_grant_decision(
            &self,
            device_id: &str,
            grant_id: &str,
            _pane_id: &str,
            _agent_id: &str,
            _generation: &str,
            approved: bool,
        ) -> Result<(), String> {
            self.decisions
                .lock()
                .push((device_id.into(), grant_id.into(), approved));
            Ok(())
        }
    }

    let local_grants = kaya_core::llm::control_grants::new_control_grant_store();
    let cfg_grants = kaya_core::llm::config_edit_grants::new_config_edit_grant_store();
    let writers = TerminalWriterStore::new();
    let transport_concrete = Arc::new(FakeTransport {
        pushed: FastMutex::new(vec![]),
        patched: FastMutex::new(vec![]),
    });
    let transport: Arc<dyn ChannelTransport> = transport_concrete.clone();
    let card_dedup = Arc::new(FastMutex::new(CardActionDedup::default()));
    let remote_pending: RemoteCardPendingMap = Arc::new(FastMutex::new(HashMap::new()));
    // 模拟发卡阶段已由 FeishuRemoteGrantCardHook 登记的待批卡片上下文（#18b/#18c）
    remote_pending.lock().insert(
        "01ARZ3NDEKTSV4RRFFQ69G5FAB:g-feishu-1".into(),
        crate::channel_tauri::PendingRemoteCardContext {
            grant_id: "g-feishu-1".into(),
            device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
            pane_id: "tab-9".into(),
            agent_id: "claude-code".into(),
            generation: "55:1".into(),
            chat_id: Some("oc_chat1".into()),
            expected_conversation_id: None,
            open_message_id: Some("om_123".into()),
            operator_open_id: String::new(),
            summary: "remote terminal_write claude-code @ tab-9 (01ARZ3NDEKTSV4RRFFQ69G5FAB#55:1)"
                .into(),
            created_at: std::time::Instant::now(),
        },
    );
    let bridge = FakeBridge {
        decisions: FastMutex::new(vec![]),
    };

    let iat = chrono::Utc::now().timestamp();
    let fp = serde_json::json!({
        "t": "tw",
        "grant_id": "g-feishu-1",
        "device_id": "01ARZ3NDEKTSV4RRFFQ69G5FAB",
        "pane_id": "tab-9",
        "agent_id": "claude-code",
        "generation": "55:1",
        "d": "allow",
        "iat": iat
    })
    .to_string();
    let action = CardAction {
        token: Some("tok-c1".into()),
        open_message_id: Some("om_123".into()),
        open_chat_id: Some("oc_chat1".into()),
        operator_open_id: "ou_owner".into(),
        fingerprint: fp,
    };

    // 1. 卡片回调只发送远端决策、绝不写本机 ControlGrantStore、暂不发 CardGrantResume
    let immediate = dispatch_card_action_with_remote(
        action,
        &["ou_owner".into()],
        "zh-CN",
        None,
        &local_grants,
        &cfg_grants,
        &writers,
        &transport,
        &card_dedup,
        Some(&bridge),
        Some(&remote_pending),
    )
    .await;
    assert!(immediate.is_none());
    assert!(!kaya_core::llm::control_grants::is_granted(
        &local_grants,
        "tab-9",
        "claude-code",
        0
    ));
    assert_eq!(bridge.decisions.lock().len(), 1);

    // 2. 收到 B 端回传 GrantSync::Resolved(Approved) -> PATCH 卡片并触发 CardGrantResume
    let resume = resolve_remote_card_notice(
        super::bridge::RemoteGrantResolvedNotice {
            payload: super::bridge::PeerGrantResolvedPayload {
                grant_id: "g-feishu-1".into(),
                device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
                pane_id: "tab-9".into(),
                agent_id: "claude-code".into(),
                generation: "55:1".into(),
                resolution: PeerGrantResolution::Approved,
                origin_kind: Some("im_channel"),
            },
            origin: Some(RemoteGrantOrigin::Feishu {
                conversation_id: "feishu:oc_chat1".into(),
                chat_id: "oc_chat1".into(),
            }),
        },
        &["ou_owner".into()],
        "zh-CN",
        None,
        &transport,
        &remote_pending,
    )
    .await
    .expect("Approved 必须触发 CardGrantResume");
    assert_eq!(resume.chat_id, "oc_chat1");
    assert!(resume.write_watch.is_none());
    assert_eq!(transport_concrete.patched.lock().len(), 1);
    assert!(transport_concrete.patched.lock()[0].2.contains("已批准"));
    assert_eq!(transport_concrete.pushed.lock().len(), 1);
}

#[test]
fn peer_pump_replay_registers_exposed_so_revoke_or_exit_emits_exited() {
    use kaya_core::agents::state_registry::apply_payload;

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: true,
            devices: [(
                peer_b.into(),
                PeerDevicePolicy {
                    device_name: "B".into(),
                    mode: PeerAccessMode::Observe,
                    agents: vec!["codex".into()],
                },
            )]
            .into(),
        },
    )
    .unwrap();
    shared.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    {
        let mut map = llm.agent_state_registry.lock();
        apply_payload(
            &mut map,
            &TuiInteractionPayload {
                kind: "idle",
                tab_id: "tab-replay".into(),
                agent_id: "codex".into(),
                excerpt: "ready".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
    }
    reconcile_observed_instance(
        &llm.agent_state_registry,
        "tab-replay",
        "codex",
        Some("77:1"),
    );

    let (_status_tx, status_rx) = watch::channel(TransportStatus::Online);
    struct DummyTransport(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for DummyTransport {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(
            &self,
            _frame: kaya_core::remote::protocol::AppFrame,
        ) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<kaya_core::remote::protocol::AppFrame> {
            let (_tx, rx) = broadcast::channel(4);
            rx
        }
        fn subscribe_presence(
            &self,
        ) -> broadcast::Receiver<kaya_core::remote::protocol::PresenceFrame> {
            let (_tx, rx) = broadcast::channel(4);
            rx
        }
    }
    let transport: Arc<dyn kaya_core::remote::transport::RemoteTransport> =
        Arc::new(DummyTransport(status_rx));
    let assembled = super::assemble_with_sender(
        fx.app.handle(),
        sender.clone(),
        &transport,
        shared,
        &llm,
        &pty,
        peer_a,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Mac-A",
    );

    assembled.pump.replay_local_agents_to_peer(peer_b);
    let initial = sender.drain();
    assert!(initial.iter().any(|(d, f)| {
        d == peer_b
            && matches!(
                f,
                PeerFrameV2::AgentEvent(ev)
                    if ev.pane_id == "tab-replay"
                        && ev.event_kind == PeerAgentEventKind::Idle
            )
    }));

    // 撤权后调用 reconcile_access 必须立即发出 Exited
    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: false,
            devices: BTreeMap::new(),
        },
    )
    .unwrap();
    assembled.sink.reconcile_access();
    let revoked = sender.drain();
    assert!(revoked.iter().any(|(d, f)| {
        d == peer_b
            && matches!(
                f,
                PeerFrameV2::AgentEvent(ev)
                    if ev.pane_id == "tab-replay"
                        && ev.event_kind == PeerAgentEventKind::Exited
            )
    }));
    let purged = sender.drain_purged();
    assert!(
        purged.iter().any(|(d, pane)| d == peer_b && pane.is_none()),
        "撤权后必须调用 purge_queued_for 清理在途敏感帧: {purged:?}"
    );
}

#[tokio::test]
async fn issue_6_peer_bridge_enforces_paid_gate_on_read_write_menu_approve_but_allows_deny() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    shared.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    shared.remote_agents.apply_event(
        peer_b,
        "B",
        &PeerAgentEventV2 {
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("menu".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: Some("wt-1".into()),
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let target = shared.remote_agents.list(Some(peer_b)).remove(0);

    let paid_flag = Arc::new(AtomicBool::new(false));
    let paid_flag_cb = paid_flag.clone();
    let gate: super::bridge::PaidAccessGate = Arc::new(move || {
        let allowed = paid_flag_cb.load(Ordering::SeqCst);
        Box::pin(async move {
            if allowed {
                Ok(())
            } else {
                Err("entitlement: subscription required".to_owned())
            }
        })
    });
    let bridge = super::bridge::PeerBridge::with_paid_gate(
        "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
        shared.clone(),
        sender.clone(),
        gate,
    );

    // 未付费/过期时：read_screen / read_report / write_input / answer_menu / grant approve 全部拒绝且零出站
    assert_eq!(
        bridge.read_screen(&target, None, true).await.unwrap_err(),
        PeerErrorCode::AccessDenied
    );
    assert_eq!(
        bridge
            .read_report(&target, Some(4), true)
            .await
            .unwrap_err(),
        PeerErrorCode::AccessDenied
    );
    assert_eq!(
        bridge
            .write_input(
                &target,
                RemoteWriteInput {
                    text: Some("hi".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "c1".into(),
                    },
                },
            )
            .await
            .unwrap_err(),
        PeerErrorCode::AccessDenied
    );
    assert_eq!(
        bridge
            .answer_menu(&target, "1".into(), "wt-1".into())
            .await
            .unwrap_err(),
        PeerErrorCode::AccessDenied
    );
    let approve_err = bridge
        .send_grant_decision(peer_b, "g-1", "tab-1", "claude-code", "10:1", true)
        .await
        .unwrap_err();
    assert!(approve_err.starts_with("entitlement:"), "{approve_err}");
    assert!(sender.drain().is_empty(), "未付费被拒路径不得发送任何帧");

    // Fail-safe 例外：即使付费门失效，approved=false（拒绝授权）仍必须永远放行！
    bridge
        .send_grant_decision(peer_b, "g-1", "tab-1", "claude-code", "10:1", false)
        .await
        .expect("approved=false 必须绕过付费门放行");
    let sent = sender.drain();
    assert_eq!(sent.len(), 1);
    assert!(matches!(
        &sent[0].1,
        PeerFrameV2::GrantSync(gs) if gs.grant_id == "g-1" && matches!(gs.action, PeerGrantAction::Decision { approved: false })
    ));

    // 默认 PeerBridge::new 未传 gate 时必须 fail-closed 拒绝所有付费能力
    let default_bridge = super::bridge::PeerBridge::new(
        "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
        shared.clone(),
        sender.clone(),
    );
    assert_eq!(
        default_bridge
            .read_screen(&target, None, true)
            .await
            .unwrap_err(),
        PeerErrorCode::AccessDenied
    );
    assert!(default_bridge
        .send_grant_decision(peer_b, "g-0", "tab-1", "claude-code", "10:1", true)
        .await
        .is_err());

    // 恢复付费后，approved=true 正常放行
    paid_flag.store(true, Ordering::SeqCst);
    bridge
        .send_grant_decision(peer_b, "g-2", "tab-1", "claude-code", "10:1", true)
        .await
        .unwrap();
    assert_eq!(sender.drain().len(), 1);
}

#[tokio::test]
async fn issue_7_bridge_maps_pre_send_failure_fast_and_post_send_timeout_or_drop_to_ambiguous() {
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    shared.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    shared.remote_agents.apply_event(
        peer_b,
        "B",
        &PeerAgentEventV2 {
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("menu".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: Some("wt-1".into()),
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let target = shared.remote_agents.list(Some(peer_b)).remove(0);
    let bridge = super::bridge::PeerBridge::with_paid_gate(
        "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    );

    // 1. try_send_to 在入传输前失败 -> fail fast (Busy / StaleInstance)，绝不是 Ambiguous
    sender.set_fail_try_send(Some("queue full"));
    assert_eq!(
        bridge
            .write_input(
                &target,
                RemoteWriteInput {
                    text: Some("hi".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "c1".into(),
                    },
                },
            )
            .await
            .unwrap_err(),
        PeerErrorCode::Busy
    );
    assert_eq!(
        bridge
            .answer_menu(&target, "1".into(), "wt-1".into())
            .await
            .unwrap_err(),
        PeerErrorCode::Busy
    );
    sender.set_fail_try_send(None);

    // 2. try_send_to 成功后，若 timeout 触发 -> 写操作必须返回 Ambiguous（而非 Internal）
    tokio::time::pause();
    let err_timeout_write = bridge
        .write_input(
            &target,
            RemoteWriteInput {
                text: Some("ls".into()),
                key: None,
                submit: true,
                queue_on_grant: false,
                origin: RemoteGrantOrigin::Desktop {
                    conversation_id: "c1".into(),
                },
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err_timeout_write, PeerErrorCode::Ambiguous);
    let err_timeout_menu = bridge
        .answer_menu(&target, "1".into(), "wt-1".into())
        .await
        .unwrap_err();
    assert_eq!(err_timeout_menu, PeerErrorCode::Ambiguous);
    tokio::time::resume();

    // 3. try_send_to 成功后，若 oneshot 在断连/清表时被关闭（Ok(Err(_)) 或 Err 回调）-> 返回 Ambiguous
    let write_fut = tokio::spawn({
        let b = super::bridge::PeerBridge::with_paid_gate(
            "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
            shared.clone(),
            sender.clone(),
            allow_paid_gate(),
        );
        let t = target.clone();
        async move {
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("echo 1".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "c2".into(),
                    },
                },
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    // 直接清空 pending（模拟连接断开导致 oneshot 关闭）
    shared.pending_requests.clear(PeerErrorCode::Ambiguous);
    assert_eq!(
        write_fut.await.unwrap().unwrap_err(),
        PeerErrorCode::Ambiguous
    );
}

#[tokio::test]
async fn issue_9_out_of_order_grant_resolution_identity_matching_send_err_and_busy_closure() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_other = "01ARZ3NDEKTSV4RRFFQ69G5FAC";
    shared.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    shared.remote_agents.apply_event(
        peer_b,
        "B",
        &PeerAgentEventV2 {
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Idle,
            access_mode: PeerAccessMode::Control,
            excerpt: None,
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let target = shared.remote_agents.list(Some(peer_b)).remove(0);

    // 1. 错误设备 / 错误 5 元组不得消费或删除既有 grant_origins
    shared.grant_origins.lock().insert(
        (peer_b.into(), "g-match".into()),
        super::bridge::TrackedRemoteGrantOrigin {
            grant_id: "g-match".into(),
            device_id: peer_b.into(),
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::Desktop {
                conversation_id: "conv-1".into(),
            },
            queue_on_grant: false,
            created_at: std::time::Instant::now(),
            expires_at: std::time::Instant::now() + super::bridge::ORIGIN_TTL,
        },
    );
    // 按 (device_id, grant_id) 隔离后，peer_other 的 Resolved 只进入 peer_other 自身早到缓冲，绝不触碰 peer_b 起源台账。
    let _ = super::bridge::handle_grant_resolved(
        fx.app.handle(),
        &shared,
        peer_other,
        &PeerGrantSync {
            grant_id: "g-match".into(),
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::Denied),
        },
        PeerGrantResolution::Denied,
    );
    assert!(
        shared.grant_origins.lock().contains_key(peer_b, "g-match"),
        "错源设备的伪造 Resolved 不得消费合法起源台账"
    );
    super::bridge::fail_origins_for_device(fx.app.handle(), &shared, peer_other);
    assert!(!super::bridge::handle_grant_resolved(
        fx.app.handle(),
        &shared,
        peer_b,
        &PeerGrantSync {
            grant_id: "g-match".into(),
            pane_id: "tab-wrong".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::Denied),
        },
        PeerGrantResolution::Denied,
    ));
    assert!(
        shared.grant_origins.lock().contains_key(peer_b, "g-match"),
        "错 pane_id 的 Resolved 不得消费合法起源台账"
    );
    assert!(super::bridge::handle_grant_resolved(
        fx.app.handle(),
        &shared,
        peer_b,
        &PeerGrantSync {
            grant_id: "g-match".into(),
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::Approved),
        },
        PeerGrantResolution::Approved,
    ));
    assert!(!shared.grant_origins.lock().contains_key(peer_b, "g-match"));

    // 2. 乱序到达：GrantSync::Resolved 早于 write_input 收到 WriteReply::NeedGrant
    //    -> 必须在 write_input 返回值直接收敛全部 5 类终态，绝不发射 NeedGrant 卡片或在 grant_origins 留孤儿
    let bridge = Arc::new(super::bridge::PeerBridge::with_paid_gate(
        "01ARZ3NDEKTSV4RRFFQ69G5FAA".into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    ));
    let early_cases = [
        (
            "g-ooo-exec",
            true,
            PeerGrantResolution::ApprovedAndExecuted,
            Ok(RemoteWriteOutcome::Ok {
                duplicate_warning: None,
            }),
        ),
        (
            "g-ooo-deny",
            true,
            PeerGrantResolution::Denied,
            Err(PeerErrorCode::AccessDenied),
        ),
        (
            "g-ooo-exp",
            true,
            PeerGrantResolution::Expired,
            Err(PeerErrorCode::StaleInstance),
        ),
        (
            "g-ooo-fail",
            true,
            PeerGrantResolution::WriteFailed {
                code: PeerErrorCode::Ambiguous,
            },
            Err(PeerErrorCode::Ambiguous),
        ),
        (
            "g-ooo-appr",
            false,
            PeerGrantResolution::Approved,
            Err(PeerErrorCode::Busy),
        ),
    ];
    for (gid, queue_on_grant, resolution, expected) in early_cases {
        assert!(super::bridge::handle_grant_resolved(
            fx.app.handle(),
            &shared,
            peer_b,
            &PeerGrantSync {
                grant_id: gid.into(),
                pane_id: "tab-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                action: PeerGrantAction::Resolved(resolution.clone()),
            },
            resolution,
        ));
        let write_task = tokio::spawn({
            let b = bridge.clone();
            let t = target.clone();
            async move {
                b.write_input(
                    &t,
                    RemoteWriteInput {
                        text: Some("hi".into()),
                        key: None,
                        submit: false,
                        queue_on_grant,
                        origin: RemoteGrantOrigin::Feishu {
                            conversation_id: "feishu:oc_1".into(),
                            chat_id: "oc_1".into(),
                        },
                    },
                )
                .await
            }
        });
        let req_id = sender.wait_for_write_request().await.request_id;
        assert!(shared.pending_requests.resolve_write(
            peer_b,
            &req_id,
            PeerWriteResult::NeedGrant {
                grant_id: gid.into(),
                preview: "hi".into(),
            },
        ));
        let outcome = write_task.await.unwrap();
        let matched = match (&outcome, &expected) {
            (
                Ok(RemoteWriteOutcome::Ok {
                    duplicate_warning: a,
                }),
                Ok(RemoteWriteOutcome::Ok {
                    duplicate_warning: b,
                }),
            ) => a == b,
            (Err(a), Err(b)) => a == b,
            _ => false,
        };
        assert!(
            matched,
            "乱序终局帧({gid})必须在 write_input 返回值直接收敛，绝不返回 NeedGrant: got={outcome:?}, expected={expected:?}"
        );
        assert!(
            !shared.grant_origins.lock().contains_key(peer_b, gid),
            "乱序终局帧({gid})对账后不得在 grant_origins 留下孤儿条目"
        );
        assert!(shared.early_grant_resolutions.lock().is_empty());
    }

    // 2b. fail_origins_for_device 必须同步清理对应设备的 early_grant_resolutions（不影响其他设备）
    assert!(super::bridge::handle_grant_resolved(
        fx.app.handle(),
        &shared,
        peer_b,
        &PeerGrantSync {
            grant_id: "g-disc-b".into(),
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted),
        },
        PeerGrantResolution::ApprovedAndExecuted,
    ));
    assert!(super::bridge::handle_grant_resolved(
        fx.app.handle(),
        &shared,
        peer_other,
        &PeerGrantSync {
            grant_id: "g-keep-c".into(),
            pane_id: "tab-2".into(),
            agent_id: "claude-code".into(),
            generation: "20:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted),
        },
        PeerGrantResolution::ApprovedAndExecuted,
    ));
    assert_eq!(shared.early_grant_resolutions.lock().len(), 2);
    super::bridge::fail_origins_for_device(fx.app.handle(), &shared, peer_b);
    {
        let remaining_early = shared.early_grant_resolutions.lock();
        assert_eq!(remaining_early.len(), 1);
        assert!(remaining_early
            .keys()
            .all(|k| k.device_id == peer_other && k.grant_id == "g-keep-c"));
    }

    // 3. send_grant_decision 在 try_send_to 入队失败时必须快速返回 Err
    sender.set_fail_try_send(Some("queue full"));
    assert!(bridge
        .send_grant_decision(peer_b, "g-err", "tab-1", "claude-code", "10:1", true)
        .await
        .is_err());
    sender.set_fail_try_send(None);

    // 4. B 端 dispatch_grant_decision 在执行池满时，若命中未开始的 pending grant 则原子摘除并回传 WriteFailed(Busy)
    let (p_busy, _) = shared
        .grants
        .create_pending(
            peer_b,
            "tab-1",
            "claude-code",
            "10:1",
            "req-busy",
            "cmd".into(),
            None,
        )
        .unwrap();
    let exec = BoundedPeerExecutor::default();
    let mut full_permits = Vec::new();
    for _ in 0..MAX_INFLIGHT_PER_DEVICE {
        full_permits.push(exec.try_acquire(peer_b).unwrap());
    }
    let deps = node_deps_for(&fx, shared.registry.clone());
    super::node::dispatch_grant_decision(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps,
        peer_b.into(),
        PeerGrantSync {
            grant_id: p_busy.grant_id.clone(),
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Decision { approved: true },
        },
    );
    assert!(shared.grants.get_pending(&p_busy.grant_id).is_none());
    let busy_frames = sender.drain();
    assert!(busy_frames.iter().any(|(d, f)| d == peer_b
        && matches!(
            f,
            PeerFrameV2::GrantSync(gs)
                if gs.grant_id == p_busy.grant_id
                    && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::WriteFailed { code: PeerErrorCode::Busy }))
        )));
    drop(full_permits);
}

#[tokio::test]
async fn issue_12_projection_linearization_and_simultaneous_hello_handshake_converge() {
    let fx_a = peer_fixture();
    let fx_b = peer_fixture();
    let id_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let id_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let shared_a = PeerShared::default();
    let shared_b = PeerShared::default();
    let sender_a = Arc::new(RecordingPeerSender::default());
    let sender_b = Arc::new(RecordingPeerSender::default());
    let (_pa_tx, pa_rx) = broadcast::channel::<PresenceFrame>(8);
    let (_sa_tx, sa_rx) = watch::channel(TransportStatus::Online);
    let (_sha_tx, sha_rx) = watch::channel(false);
    let (_pb_tx, pb_rx) = broadcast::channel::<PresenceFrame>(8);
    let (_sb_tx, sb_rx) = watch::channel(TransportStatus::Online);
    let (_shb_tx, shb_rx) = watch::channel(false);

    let mut pump_a = super::events::PeerPump {
        app: fx_a.app.handle().clone(),
        self_device_id: id_a.into(),
        device_path: std::path::PathBuf::from(&fx_a.home).join("device.json"),
        fallback_device_name: "NodeA".into(),
        shared: shared_a.clone(),
        sender: sender_a.clone(),
        node_deps: node_deps_for_shared(&fx_a, &shared_a),
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx: pa_rx,
        status_rx: sa_rx,
        was_online: true,
        shutdown: sha_rx,
        replay_sink: None,
        before_control_hello_hook: None,
        before_control_replay_hook: None,
    };
    let mut pump_b = super::events::PeerPump {
        app: fx_b.app.handle().clone(),
        self_device_id: id_b.into(),
        device_path: std::path::PathBuf::from(&fx_b.home).join("device.json"),
        fallback_device_name: "NodeB".into(),
        shared: shared_b.clone(),
        sender: sender_b.clone(),
        node_deps: node_deps_for_shared(&fx_b, &shared_b),
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx: pb_rx,
        status_rx: sb_rx,
        was_online: true,
        shutdown: shb_rx,
        replay_sink: None,
        before_control_hello_hook: None,
        before_control_replay_hook: None,
    };

    // 1. 双方先在旧流 sA1 / sB1 建连
    let mk_frame = |from: &str, stream: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some(from.to_owned()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(stream, seq, frame)).unwrap(),
    };
    assert!(
        pump_b
            .handle_app_frame(&mk_frame(
                id_a,
                "sA1",
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "NodeA".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                })
            ))
            .await
    );
    assert!(
        pump_a
            .handle_app_frame(&mk_frame(
                id_b,
                "sB1",
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "NodeB".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                })
            ))
            .await
    );
    pump_a.drain_control_workers().await;
    pump_b.drain_control_workers().await;
    let _ = sender_a.drain();
    let _ = sender_b.drain();

    // 2. 双方同时切换新流 sA2 / sB2 并发起 Hello（并发重连交叉递送，处于 2s challenge 冷却窗口内）
    let mut seq_a = 1u64;
    let mut seq_b = 1u64;
    let init_a = mk_frame(
        id_a,
        "sA2",
        seq_a,
        PeerFrameV2::Hello(PeerHelloV2 {
            device_name: "NodeA".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        }),
    );
    let init_b = mk_frame(
        id_b,
        "sB2",
        seq_b,
        PeerFrameV2::Hello(PeerHelloV2 {
            device_name: "NodeB".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        }),
    );
    assert!(pump_b.handle_app_frame(&init_a).await);
    assert!(pump_a.handle_app_frame(&init_b).await);
    pump_a.drain_control_workers().await;
    pump_b.drain_control_workers().await;

    // 交换双方产生的 Hello 帧，验证 10 轮内必然收敛且无死锁/无限循环
    for _ in 0..10 {
        pump_a.drain_control_workers().await;
        pump_b.drain_control_workers().await;
        let out_a = sender_a.drain();
        let out_b = sender_b.drain();
        if out_a.is_empty() && out_b.is_empty() {
            break;
        }
        for (_, f) in out_a {
            seq_a += 1;
            let app_f = mk_frame(id_a, "sA2", seq_a, f);
            assert!(pump_b.handle_app_frame(&app_f).await);
        }
        for (_, f) in out_b {
            seq_b += 1;
            let app_f = mk_frame(id_b, "sB2", seq_b, f);
            assert!(pump_a.handle_app_frame(&app_f).await);
        }
    }
    assert_eq!(
        shared_a
            .agent_streams
            .lock()
            .stamp_for(id_b)
            .map(|(s, _)| s),
        Some("sB2".to_owned()),
        "并发重连后 A 侧必须完成对 B 新流 sB2 的握手认证"
    );
    assert_eq!(
        shared_b
            .agent_streams
            .lock()
            .stamp_for(id_a)
            .map(|(s, _)| s),
        Some("sA2".to_owned()),
        "并发重连后 B 侧必须完成对 A 新流 sA2 的握手认证"
    );

    // 3. 投影线性化：AGY 过滤帧不得推进 watermark；合法 AgentEvent 应用后才可见并推进 watermark
    let emitted = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let em_clone = emitted.clone();
    fx_a.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str(e.payload()) {
            em_clone.lock().push(v);
        }
    });
    let rev_before = shared_a
        .agent_streams
        .lock()
        .projection_stamp()
        .projection_revision;
    seq_b += 1;
    let agy_ev = mk_frame(
        id_b,
        "sB2",
        seq_b,
        PeerFrameV2::AgentEvent(PeerAgentEventV2 {
            pane_id: "tab-agy".into(),
            agent_id: kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID.into(),
            generation: "1:1".into(),
            event_kind: PeerAgentEventKind::Appeared,
            access_mode: PeerAccessMode::Observe,
            excerpt: None,
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        }),
    );
    assert!(pump_a.handle_app_frame(&agy_ev).await);
    assert_eq!(
        shared_a
            .agent_streams
            .lock()
            .projection_stamp()
            .projection_revision,
        rev_before,
        "被过滤事件不得推进 projection_revision"
    );

    seq_b += 1;
    let valid_ev = mk_frame(
        id_b,
        "sB2",
        seq_b,
        PeerFrameV2::AgentEvent(PeerAgentEventV2 {
            pane_id: "tab-lin".into(),
            agent_id: "codex".into(),
            generation: "20:1".into(),
            event_kind: PeerAgentEventKind::Appeared,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("ready".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        }),
    );
    assert!(pump_a.handle_app_frame(&valid_ev).await);
    let snap = super::events::snapshot_entries(&shared_a, id_a);
    assert!(snap.iter().any(|e| e.frame["pane_id"] == "tab-lin"));
    let ev_frame = emitted
        .lock()
        .iter()
        .find(|v| v["frame"]["pane_id"] == "tab-lin")
        .cloned()
        .expect("应发射 UI agent_event");
    assert_eq!(
        ev_frame["frame"]["projection_revision"],
        snap[0].frame["projection_revision"]
    );
}

#[tokio::test]
async fn issue_2_inflight_grant_decision_aborts_on_disconnect_revocation_and_tab_exit() {
    let fx = peer_fixture();
    let sender = Arc::new(RecordingPeerSender::default());
    let peers = kaya_core::remote::peer_registry::PeerRegistry::new();
    peers.mark_online("dev-a", Some("A"));
    let deps = node_deps_for(&fx, peers);
    let grants = Arc::new(RemoteGrantManager::default());
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for("dev-a", PeerAccessMode::Control, vec![]),
    )
    .unwrap();

    // Case A: 在途 begin_pending_decision 期间发生设备断连 (revoke_device) -> pending 仍可被命中撤销，不得落 grant
    let (p1, _) = grants
        .create_pending(
            "dev-a",
            "tab-1",
            "claude-code",
            "10:1",
            "r1",
            "hi".into(),
            None,
        )
        .unwrap();
    let lease1 = grants
        .begin_pending_decision(&p1.grant_id, Some("dev-a"), "tab-1", "claude-code", "10:1")
        .unwrap()
        .expect("lease1");
    assert!(
        grants.get_pending(&p1.grant_id).is_some(),
        "在途期间 pending 必须保留在台账中"
    );
    let revoked = grants.revoke_device("dev-a");
    assert_eq!(revoked.len(), 1);
    assert!(!grants.is_pending_lease_valid(&lease1));
    assert_eq!(
        grants.commit_pending_with_check(&lease1, || true),
        super::grants::CommitPendingOutcome::AlreadyRevoked
    );
    assert!(!grants.is_granted("dev-a", "tab-1", "claude-code", "10:1"));

    // Case B: 在途期间发生 peers.json 降级 (revoke_disallowed) -> 立即拦截提交
    let (p2, _) = grants
        .create_pending(
            "dev-a",
            "tab-1",
            "claude-code",
            "10:2",
            "r2",
            "hi".into(),
            None,
        )
        .unwrap();
    let lease2 = grants
        .begin_pending_decision(&p2.grant_id, Some("dev-a"), "tab-1", "claude-code", "10:2")
        .unwrap()
        .expect("lease2");
    let down_cfg = access_cfg_for("dev-a", PeerAccessMode::Observe, vec![]);
    let revoked2 = grants.revoke_disallowed(&down_cfg);
    assert_eq!(revoked2.len(), 1);
    assert_eq!(
        grants.commit_pending_with_check(&lease2, || true),
        super::grants::CommitPendingOutcome::AlreadyRevoked
    );
    assert!(!grants.is_granted("dev-a", "tab-1", "claude-code", "10:2"));

    // Case C: 在途期间发生 tab 换代退出 (revoke_tab) -> 即使无 pending 外部撤销也通过 pane_epoch + check 拒绝
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for("dev-a", PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    let (p3, _) = grants
        .create_pending(
            "dev-a",
            "tab-2",
            "claude-code",
            "10:3",
            "r3",
            "hi".into(),
            None,
        )
        .unwrap();
    let lease3 = grants
        .begin_pending_decision(&p3.grant_id, Some("dev-a"), "tab-2", "claude-code", "10:3")
        .unwrap()
        .expect("lease3");
    let _ = grants.revoke_tab("tab-2", Some("10:3"));
    assert_eq!(
        grants.commit_pending_with_check(&lease3, || true),
        super::grants::CommitPendingOutcome::AlreadyRevoked
    );
    assert!(!grants.is_granted("dev-a", "tab-2", "claude-code", "10:3"));

    // Case D: respond_on_executor 在实例未存活时必须广播 Expired 且绝不写入/授权
    let (p4, _) = grants
        .create_pending(
            "dev-a",
            "tab-missing",
            "claude-code",
            "10:4",
            "r4",
            "hi".into(),
            None,
        )
        .unwrap();
    respond_on_executor(
        Some(fx.app.handle().clone()),
        sender.clone(),
        grants.clone(),
        deps,
        Some("dev-a"),
        &p4.grant_id,
        "tab-missing",
        "claude-code",
        "10:4",
        true,
    )
    .await
    .unwrap();
    assert!(!grants.is_granted("dev-a", "tab-missing", "claude-code", "10:4"));
    assert!(sender.drain().iter().any(|(_, f)| matches!(
        f,
        PeerFrameV2::GrantSync(gs)
            if gs.grant_id == p4.grant_id
                && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::Expired))
    )));
}

#[cfg(unix)]
#[tokio::test]
async fn issue_1_read_rechecks_post_capture_attaches_guard_and_purges_on_revoke_or_exit() {
    let fx = peer_fixture();
    let peers = kaya_core::remote::peer_registry::PeerRegistry::new();
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    peers.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    let deps = node_deps_for(&fx, peers.clone());
    let sender = Arc::new(RecordingPeerSender::default());
    let exec = BoundedPeerExecutor::default();
    let secret = "sk-ant-api03-1234567890abcdef1234567890abcdef";
    let pane = spawn_fake_agent_pane(
        "claude-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        format!("KEY={secret}\n> ").as_bytes(),
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();

    // 1. 成功读返回时必须通过 send_to_checked 附带实时复核 guard
    dispatch_read_request(
        &exec,
        sender.clone(),
        deps.clone(),
        peer_a.into(),
        PeerReadRequest {
            request_id: "r-guard".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerReadOp::Screen,
            tail_kb: None,
            strict_scrub: true,
        },
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let (_, _, guard) = loop {
        if let Some(item) = sender.drain_guards().into_iter().next() {
            break item;
        }
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    let checked_panes = sender.drain_checked_panes();
    assert!(
        checked_panes.iter().any(|(d, p, f)| d == peer_a
            && p.as_deref() == Some(pane.tab_id.as_str())
            && matches!(f, PeerFrameV2::ReadReply(_))),
        "ReadReply 必须通过 send_to_checked_for_pane 显式携带 pane_id: {checked_panes:?}"
    );
    assert!(guard(), "合法状态下纯内存非阻塞 guard 必须放行");

    // a) 替换注册表代次 -> 纯内存 guard 立即拒绝（零磁盘 I/O / OS syscall）
    reconcile_observed_instance(
        &deps.state_registry,
        &pane.tab_id,
        &pane.agent_id,
        Some("99999:1"),
    );
    assert!(!guard(), "实例换代后纯内存 guard 必须阻止旧内容出站");

    // b) 恢复代次但标记对端离线 -> guard 立即拒绝；恢复在线 -> guard 再次放行
    reconcile_observed_instance(
        &deps.state_registry,
        &pane.tab_id,
        &pane.agent_id,
        Some(&pane.generation),
    );
    assert!(guard());
    peers.mark_offline(peer_a);
    assert!(!guard(), "对端离线后 guard 必须立即拒绝");
    peers.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    assert!(guard());

    // 2. PeerWatcherSink 在 reconcile_access / agent_exited 时必须推进 access_epoch 使 guard 失效并 purge_queued_for
    let shared = PeerShared {
        access_epoch: deps.access_epoch.clone(),
        registry: peers,
        ..PeerShared::default()
    };
    let (_st_tx, st_rx) = watch::channel(TransportStatus::Online);
    struct DummyT(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for DummyT {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(
            &self,
            _: kaya_core::remote::protocol::AppFrame,
        ) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<kaya_core::remote::protocol::AppFrame> {
            broadcast::channel(4).1
        }
        fn subscribe_presence(
            &self,
        ) -> broadcast::Receiver<kaya_core::remote::protocol::PresenceFrame> {
            broadcast::channel(4).1
        }
    }
    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    let t: Arc<dyn kaya_core::remote::transport::RemoteTransport> = Arc::new(DummyT(st_rx));
    let assembled = super::assemble_with_sender(
        fx.app.handle(),
        sender.clone(),
        &t,
        shared,
        &llm,
        &pty,
        "01ARZ3NDEKTSV4RRFFQ69G5FAB",
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "B",
    );
    let _ = sender.drain_purged();
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Off, vec![]),
    )
    .unwrap();
    assembled.sink.reconcile_access();
    assert!(
        !guard(),
        "reconcile_access 撤权推进 access_epoch 后 guard 必须立即拒绝"
    );
    let purged_revoke = sender.drain_purged();
    assert!(
        purged_revoke
            .iter()
            .any(|(d, p)| d == peer_a && p.is_none()),
        "reconcile_access 撤权必须触发 purge_queued_for(peer, None): {purged_revoke:?}"
    );

    assembled.sink.emit(&TuiInteractionPayload {
        kind: "agent_exited",
        tab_id: pane.tab_id.clone(),
        agent_id: pane.agent_id.clone(),
        excerpt: String::new(),
        options: vec![],
        status: None,
    });
    let purged = sender.drain_purged();
    assert!(
        purged
            .iter()
            .any(|(d, p)| d == peer_a && p.as_deref() == Some(pane.tab_id.as_str())),
        "agent_exited 必须触发 purge_queued_for(peer, Some(tab_id)): {purged:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn issue_3_and_8_tight_cr_check_ambiguous_partial_write_quarantine_and_shared_rate_limit() {
    use kaya_core::llm::tools::terminal_write::DEFAULT_MAX_WRITES_PER_MIN;
    use kaya_core::pty::writer_store::{check_write_budget, record_write};

    let fx = peer_fixture();
    let peers = kaya_core::remote::peer_registry::PeerRegistry::new();
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let deps = node_deps_for(&fx, peers);
    let grants = Arc::new(RemoteGrantManager::default());
    save_peer_access(
        &deps.access_dir,
        &PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: true,
            devices: [
                (
                    peer_a.into(),
                    PeerDevicePolicy {
                        device_name: "A".into(),
                        mode: PeerAccessMode::Control,
                        agents: vec![],
                    },
                ),
                (
                    peer_b.into(),
                    PeerDevicePolicy {
                        device_name: "B".into(),
                        mode: PeerAccessMode::Control,
                        agents: vec![],
                    },
                ),
            ]
            .into(),
        },
    )
    .unwrap();

    // Part 1: 注入第 2 次写（SUBMIT_KEY_DELAY 后的 \r）及第 3 次写（VERIFY_DELAY 补发 \r）失败
    struct NthFailWriter {
        writes_seen: Arc<FastMutex<usize>>,
        fail_on_write_idx: usize,
        written: Arc<FastMutex<Vec<u8>>>,
    }
    impl Write for NthFailWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut count = self.writes_seen.lock();
            *count += 1;
            if *count == self.fail_on_write_idx {
                return Err(std::io::Error::other("injected write error"));
            }
            self.written.lock().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let pane = spawn_fake_agent_pane(
        "claude-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"pending_cmd\n",
    );
    let (domain, _, alive, fg_fd) = deps.writers.write_domain(&pane.tab_id).unwrap();
    let writes_seen = Arc::new(FastMutex::new(0usize));
    let captured = Arc::new(FastMutex::new(Vec::new()));
    deps.writers.insert(
        pane.tab_id.clone(),
        WriterEntry {
            writer: Arc::new(FastMutex::new(Box::new(NthFailWriter {
                writes_seen: writes_seen.clone(),
                fail_on_write_idx: 3, // 第 1 次 body, 第 2 次 \r, 第 3 次 VERIFY_DELAY 补发 \r 失败!
                written: captured.clone(),
            }))),
            alive: alive.clone(),
            fg_fd: fg_fd.try_clone().unwrap(),
            domain: domain.clone(),
        },
    );
    grants.grant(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation);
    let err = super::node::execute_input_sync(
        &deps,
        &grants,
        peer_a,
        &pane.tab_id,
        &pane.agent_id,
        &pane.generation,
        kaya_core::remote::peer_agent_access::QueuedRemoteInput {
            text: Some("pending_cmd".into()),
            key: None,
            submit: true,
        },
        true,
    )
    .unwrap_err();
    assert_eq!(
        err,
        PeerErrorCode::Ambiguous,
        "VERIFY_DELAY 补发 \\r 失败绝不可吞错，必须返回 Ambiguous"
    );
    assert!(domain.is_quarantined(), "部分写入后必须隔离该 pane");
    assert!(
        !grants.is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation),
        "Ambiguous 部分写入后必须收回该单笔授权"
    );

    // Part 2: 共享每 pane 速率限制（本机 + 多远端共享 30/min），预写拒绝不记账，部分失败必须记账
    let pane2 = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    // 先模拟本机消耗 27 次（总共 30 次上限）
    for _ in 0..(DEFAULT_MAX_WRITES_PER_MIN - 3) {
        record_write(&deps.writers, &pane2.tab_id);
    }
    // 未授权预写拒绝不得消耗速率额度
    assert_eq!(
        super::node::execute_input_sync(
            &deps,
            &grants,
            peer_a,
            &pane2.tab_id,
            &pane2.agent_id,
            &pane2.generation,
            kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("nope".into()),
                key: None,
                submit: false,
            },
            true,
        )
        .unwrap_err(),
        PeerErrorCode::AccessDenied
    );

    grants.grant(peer_a, &pane2.tab_id, &pane2.agent_id, &pane2.generation);
    grants.grant(peer_b, &pane2.tab_id, &pane2.agent_id, &pane2.generation);
    // 第 28 次（设备 A 成功）
    super::node::execute_input_sync(
        &deps,
        &grants,
        peer_a,
        &pane2.tab_id,
        &pane2.agent_id,
        &pane2.generation,
        kaya_core::remote::peer_agent_access::QueuedRemoteInput {
            text: Some("a1".into()),
            key: None,
            submit: false,
        },
        true,
    )
    .unwrap();
    // 第 29 次（设备 B 成功）
    super::node::execute_input_sync(
        &deps,
        &grants,
        peer_b,
        &pane2.tab_id,
        &pane2.agent_id,
        &pane2.generation,
        kaya_core::remote::peer_agent_access::QueuedRemoteInput {
            text: Some("b1".into()),
            key: None,
            submit: false,
        },
        true,
    )
    .unwrap();
    // 第 30 次：模拟部分写失败（第 1 次写就失败）也必须计入速率预算，达到 30/30 上限
    let (domain2, _, alive2, fg2) = deps.writers.write_domain(&pane2.tab_id).unwrap();
    deps.writers.insert(
        pane2.tab_id.clone(),
        WriterEntry {
            writer: Arc::new(FastMutex::new(Box::new(NthFailWriter {
                writes_seen: Arc::new(FastMutex::new(0)),
                fail_on_write_idx: 1,
                written: Arc::new(FastMutex::new(Vec::new())),
            }))),
            alive: alive2,
            fg_fd: fg2.try_clone().unwrap(),
            domain: domain2,
        },
    );
    assert_eq!(
        super::node::execute_input_sync(
            &deps,
            &grants,
            peer_a,
            &pane2.tab_id,
            &pane2.agent_id,
            &pane2.generation,
            kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("partial".into()),
                key: None,
                submit: false,
            },
            true,
        )
        .unwrap_err(),
        PeerErrorCode::Ambiguous
    );
    assert!(
        !check_write_budget(&deps.writers, &pane2.tab_id, DEFAULT_MAX_WRITES_PER_MIN),
        "部分失败写入也必须消耗额度，防止失败洪水绕过限流"
    );
    assert_eq!(
        super::node::execute_input_sync(
            &deps,
            &grants,
            peer_b,
            &pane2.tab_id,
            &pane2.agent_id,
            &pane2.generation,
            kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("over".into()),
                key: None,
                submit: false,
            },
            true,
        )
        .unwrap_err(),
        PeerErrorCode::Busy
    );
}

#[cfg(unix)]
#[tokio::test]
async fn issue_7_write_request_replay_idempotency_and_retired_stream_rejection() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let deps = node_deps_for_shared(&fx, &shared);
    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();

    let (_p_tx, p_rx) = broadcast::channel::<PresenceFrame>(4);
    let (_s_tx, s_rx) = watch::channel(TransportStatus::Online);
    let (_sh_tx, sh_rx) = watch::channel(false);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "B".into(),
        shared: shared.clone(),
        sender: sender.clone(),
        node_deps: deps.clone(),
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx: p_rx,
        status_rx: s_rx,
        was_online: true,
        shutdown: sh_rx,
        replay_sink: None,
        before_control_hello_hook: None,
        before_control_replay_hook: None,
    };

    // 建流 stream-1（首次建流会清理历史会话遗留授权，之后再授予本会话实例权限）
    let mk = |stream: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some(peer_a.into()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(stream, seq, frame)).unwrap(),
    };
    assert!(
        pump.handle_app_frame(&mk(
            "stream-1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    let _ = sender.drain();
    shared
        .grants
        .grant(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation);

    // 首次 WriteRequest(req-dup) -> 写一次 PTY
    let write_req = PeerWriteRequest {
        request_id: "req-dup".into(),
        pane_id: pane.tab_id.clone(),
        agent_id: pane.agent_id.clone(),
        generation: pane.generation.clone(),
        op: PeerWriteOp::Input {
            text: Some("once".into()),
            key: None,
            submit: false,
            queue_on_grant: false,
            require_existing_grant: false,
        },
    };
    assert!(
        pump.handle_app_frame(&mk(
            "stream-1",
            2,
            PeerFrameV2::WriteRequest(write_req.clone())
        ))
        .await
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut seen = Vec::new();
    loop {
        seen.extend(sender.drain());
        if seen.iter().any(|(_, f)| {
            matches!(f, PeerFrameV2::WriteReply(r) if r.request_id == "req-dup" && matches!(r.result, PeerWriteResult::Ok { .. }))
        }) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for req-dup Ok; seen={seen:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(pane.written.lock().as_slice(), b"once");

    // 同连接重放同 request_id -> 幂等返回原回执且绝不二次写入 PTY!
    assert!(
        pump.handle_app_frame(&mk("stream-1", 3, PeerFrameV2::WriteRequest(write_req)))
            .await
    );
    tokio::time::sleep(Duration::from_millis(30)).await;
    let replay_frames = sender.drain();
    assert!(replay_frames.iter().any(|(_, f)| {
        matches!(f, PeerFrameV2::WriteReply(r) if r.request_id == "req-dup" && matches!(r.result, PeerWriteResult::Ok { .. }))
    }));
    assert_eq!(
        pane.written.lock().as_slice(),
        b"once",
        "重放 WriteRequest 绝不可二次写入 PTY"
    );

    // 切换至 stream-2 令 stream-1 退役后，来自已退役 stream-1 的 WriteRequest 必须立即被拒
    assert!(
        pump.handle_app_frame(&mk(
            "stream-2",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    let challenge_nonce = sender
        .drain()
        .into_iter()
        .find_map(|(_, f)| match f {
            PeerFrameV2::Hello(h) => h.challenge_nonce,
            _ => None,
        })
        .unwrap();
    assert!(
        pump.handle_app_frame(&mk(
            "stream-2",
            2,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: Some(challenge_nonce),
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    let _ = sender.drain();

    assert!(
        pump.handle_app_frame(&mk(
            "stream-1",
            4,
            PeerFrameV2::WriteRequest(PeerWriteRequest {
                request_id: "req-retired".into(),
                pane_id: pane.tab_id.clone(),
                agent_id: pane.agent_id.clone(),
                generation: pane.generation.clone(),
                op: PeerWriteOp::Input {
                    text: Some("stale".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    require_existing_grant: false,
                },
            })
        ))
        .await
    );
    let retired_reply = sender.drain();
    assert!(retired_reply.iter().any(|(_, f)| {
        matches!(
            f,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id,
                result: PeerWriteResult::Err {
                    code: PeerErrorCode::StaleInstance
                }
            }) if request_id == "req-retired"
        )
    }));
    assert_eq!(pane.written.lock().as_slice(), b"once");

    // 同一 connection_epoch 下在途重放（InFlight 期间收到相同 request_id）必须返回 Busy 且不双写
    shared
        .grants
        .grant(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation);
    let exec2 = BoundedPeerExecutor::default();
    let _domain_hold = deps
        .writers
        .write_domain(&pane.tab_id)
        .unwrap()
        .0
        .acquire_until(std::time::Instant::now() + Duration::from_secs(2))
        .unwrap();
    let inflight_req = PeerWriteRequest {
        request_id: "req-inflight".into(),
        pane_id: pane.tab_id.clone(),
        agent_id: pane.agent_id.clone(),
        generation: pane.generation.clone(),
        op: PeerWriteOp::Input {
            text: Some("hold".into()),
            key: None,
            submit: false,
            queue_on_grant: false,
            require_existing_grant: false,
        },
    };
    let inflight_epoch = deps.write_receipts.current_epoch(peer_a);
    super::node::dispatch_write_request_with_epoch(
        fx.app.handle().clone(),
        &exec2,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        inflight_epoch,
        inflight_req.clone(),
    );
    // 第 1 条已在等待 PaneWriteDomain 成为 InFlight，立即重放第 2 条 -> 挂接等待原结果，绝不抢先返回 Busy
    super::node::dispatch_write_request_with_epoch(
        fx.app.handle().clone(),
        &exec2,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        inflight_epoch,
        inflight_req,
    );
    tokio::task::yield_now().await;
    let premature = sender.drain();
    assert!(
        !premature.iter().any(|(_, f)| matches!(
            f,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id,
                result: PeerWriteResult::Err {
                    code: PeerErrorCode::Busy
                }
            }) if request_id == "req-inflight"
        )),
        "在途重放绝不可提前返回可解锁防重的 Busy: {premature:?}"
    );
    drop(_domain_hold);
    let deadline2 = std::time::Instant::now() + Duration::from_secs(3);
    let mut ok_count = 0usize;
    loop {
        for (_, f) in sender.drain() {
            if matches!(
                f,
                PeerFrameV2::WriteReply(PeerWriteReply {
                    ref request_id,
                    result: PeerWriteResult::Ok { .. }
                }) if request_id == "req-inflight"
            ) {
                ok_count += 1;
            }
        }
        if ok_count >= 2 {
            break;
        }
        assert!(std::time::Instant::now() < deadline2);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        pane.written.lock().as_slice() == b"oncehold",
        "在途重放绝不可造成二次写入"
    );

    // queue_on_grant 在途撤权：respond_on_executor 执行前/期间被撤权时不得写入也不得落授权
    let _ = shared.grants.revoke_device(peer_a);
    assert!(!shared
        .grants
        .is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation));
    let (p_queued, _) = shared
        .grants
        .create_pending(
            peer_a,
            &pane.tab_id,
            &pane.agent_id,
            &pane.generation,
            "r-q-revoke",
            "should-not-write".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("should-not-write".into()),
                key: None,
                submit: false,
            }),
        )
        .unwrap();
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();
    respond_on_executor(
        Some(fx.app.handle().clone()),
        sender.clone(),
        shared.grants.clone(),
        deps,
        Some(peer_a),
        &p_queued.grant_id,
        &pane.tab_id,
        &pane.agent_id,
        &pane.generation,
        true,
    )
    .await
    .unwrap();
    assert!(!shared
        .grants
        .is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation));
    assert_eq!(
        pane.written.lock().as_slice(),
        b"oncehold",
        "权限降级后 queue_on_grant 不得执行任何写入"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn issue_1_post_capture_access_epoch_or_revoke_drops_captured_payload_with_zero_text() {
    let fx = peer_fixture();
    let peers = kaya_core::remote::peer_registry::PeerRegistry::new();
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let mut deps = node_deps_for(&fx, peers);
    let pane = spawn_fake_agent_pane(
        "claude-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();

    // 在 state_observer 捕获回调中模拟异步读捕获窗口内发生撤权/epoch 变化
    let epoch_clone = deps.access_epoch.clone();
    let dir_clone = deps.access_dir.clone();
    let pane_id_obs = pane.tab_id.clone();
    let reg_obs = deps.state_registry.clone();
    deps.state_observer = Some(Arc::new(move || {
        epoch_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        save_peer_access(
            &dir_clone,
            &access_cfg_for(peer_a, PeerAccessMode::Off, vec![]),
        )
        .unwrap();
        let instance = kaya_core::agents::state_registry::entry_snapshot(&reg_obs, &pane_id_obs)
            .expect("instance seeded");
        vec![kaya_core::agents::state_projection::project_instance(
            kaya_core::agents::state_projection::ProjectionInput {
                pane_id: pane_id_obs.clone(),
                instance,
                native: None,
                writer_epoch: None,
                now_ms: 1,
                compatibility: None,
            },
        )]
    }));

    let sender = Arc::new(RecordingPeerSender::default());
    let exec = BoundedPeerExecutor::default();
    dispatch_read_request(
        &exec,
        sender.clone(),
        deps,
        peer_a.into(),
        PeerReadRequest {
            request_id: "r-post-revoke".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerReadOp::StateSnapshot,
            tail_kb: None,
            strict_scrub: true,
        },
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let frame = loop {
        if let Some((_, f)) = sender.drain().into_iter().next() {
            break f;
        }
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    assert!(
        matches!(
            frame,
            PeerFrameV2::ReadReply(PeerReadReply {
                ref request_id,
                result: PeerReadResult::Err {
                    code: PeerErrorCode::AccessDenied
                }
            }) if request_id == "r-post-revoke"
        ),
        "捕获窗口期撤权必须返回 AccessDenied 且零数据: {frame:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn issue_5_remote_screen_read_enforces_requested_tail_kb_on_b_side() {
    let fx = peer_fixture();
    let peers = kaya_core::remote::peer_registry::PeerRegistry::new();
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    peers.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    let deps = node_deps_for(&fx, peers);
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();

    let pane = spawn_fake_agent_pane(
        "claude-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"init\n",
    );
    // 扩大虚拟屏尺寸并用空格分词文本写入 ~12 KiB（避免长连续字母数字串触发 Strict 密钥脱敏收缩）
    let entry = kaya_core::pty::get_history_entry(&deps.history, &pane.tab_id).unwrap();
    let mut big_screen = String::from("HEAD_MARKER_SHOULD_TRUNCATE\r\n");
    for idx in 0..130 {
        big_screen.push_str(&format!(
            "row {idx:03} sample terminal screen line alpha beta gamma delta epsilon zeta eta theta iota kappa\r\n"
        ));
    }
    big_screen.push_str("TAIL_MARKER_MUST_SURVIVE\r\n");
    {
        let mut e = entry.lock().unwrap();
        e.set_size(140, 110);
        e.feed(big_screen.as_bytes());
    }

    let sender = Arc::new(RecordingPeerSender::default());
    let exec = BoundedPeerExecutor::default();
    dispatch_read_request(
        &exec,
        sender.clone(),
        deps.clone(),
        peer_a.into(),
        PeerReadRequest {
            request_id: "r-screen-1kb".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerReadOp::Screen,
            tail_kb: Some(1),
            strict_scrub: true,
        },
    );
    let (text_1kb, truncated_1kb) = sender.wait_for_read_reply_ok("r-screen-1kb").await;
    assert!(truncated_1kb, "1 KiB 截断标记必须为 true");
    assert!(
        text_1kb.len() <= 1024,
        "B 端 ReadOp::Screen 必须严格按 tail_kb=1 限制到 <= 1024 字节，实际={}",
        text_1kb.len()
    );
    assert!(!text_1kb.contains("HEAD_MARKER_SHOULD_TRUNCATE"));
    assert!(text_1kb.contains("TAIL_MARKER_MUST_SURVIVE"));

    dispatch_read_request(
        &exec,
        sender.clone(),
        deps,
        peer_a.into(),
        PeerReadRequest {
            request_id: "r-screen-clamped-8kb".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerReadOp::Screen,
            tail_kb: Some(64),
            strict_scrub: true,
        },
    );
    let (text_8kb, truncated_8kb) = sender.wait_for_read_reply_ok("r-screen-clamped-8kb").await;
    assert!(truncated_8kb);
    assert!(
        text_8kb.len() <= 8192 && text_8kb.len() > 2048,
        "tail_kb=64 必须 clamp 到 8 KiB，实际={}",
        text_8kb.len()
    );
    assert!(text_8kb.contains("TAIL_MARKER_MUST_SURVIVE"));
}

#[cfg(unix)]
#[tokio::test]
async fn issue_6_menu_answer_write_failure_uses_checked_send_for_pane_and_blocks_on_revoke() {
    use kaya_core::remote::peer_agent_access::{screen_fingerprint, waiting_tickets};

    struct AlwaysFailWriter(Arc<FastMutex<usize>>);
    impl Write for AlwaysFailWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            *self.0.lock() += 1;
            Err(std::io::Error::other("injected menu write failure"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("injected menu flush failure"))
        }
    }

    struct NoopSink;
    impl AgentStatusSink for NoopSink {
        fn emit(&self, _: &TuiInteractionPayload) {}
    }

    async fn wait_for_reply(
        sender: &RecordingPeerSender,
        req_id: &str,
    ) -> (Vec<(String, PeerFrameV2)>, PeerWriteResult) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut seen = Vec::new();
        loop {
            let batch = sender.drain();
            let hit = batch.iter().find_map(|(_, f)| match f {
                PeerFrameV2::WriteReply(PeerWriteReply { request_id, result })
                    if request_id == req_id =>
                {
                    Some(result.clone())
                }
                _ => None,
            });
            seen.extend(batch);
            if let Some(res) = hit {
                return (seen, res);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for WriteReply({req_id}), seen={seen:?}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    shared.registry.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    let mut deps = node_deps_for(&fx, shared.registry.clone());
    deps.peer_sink = Some(Arc::new(NoopSink));
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();

    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        "  ▶ Run this command?\r\n   ▶ 1. Approve once\r\n     2. Reject\r\n".as_bytes(),
    );
    let (domain, _, alive, fg_fd) = deps.writers.write_domain(&pane.tab_id).unwrap();
    let writes = Arc::new(FastMutex::new(0));
    deps.writers.insert(
        pane.tab_id.clone(),
        WriterEntry {
            writer: Arc::new(FastMutex::new(Box::new(AlwaysFailWriter(writes.clone())))),
            alive,
            fg_fd: fg_fd.try_clone().unwrap(),
            domain,
        },
    );

    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    let (watcher, _) = kaya_core::pty::interaction_watch::InteractionWatcher::new(&catalog);
    let obs = crate::interaction_watch_tauri::collect_observations(
        &deps.history,
        &deps.writers,
        &catalog,
    )
    .into_iter()
    .find(|o| o.tab_id == pane.tab_id)
    .expect("menu observation");
    let fp = screen_fingerprint(
        &obs.frame
            .tail(kaya_core::pty::interaction_watch::OBSERVATION_TAIL_LINES),
    );
    let options = watcher.menu_options(&pane.agent_id, &obs.frame);
    waiting_tickets().lock().unwrap().observe_screen(
        &pane.tab_id,
        &pane.agent_id,
        Some(&pane.generation),
        &fp,
        options.clone(),
        "Run this command?",
    );
    let wt = waiting_tickets()
        .lock()
        .unwrap()
        .projection(&pane.tab_id, &pane.agent_id, &pane.generation)
        .unwrap()
        .token
        .clone();

    let sender = Arc::new(RecordingPeerSender::default());
    let exec = BoundedPeerExecutor::default();
    super::node::dispatch_write_request(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        PeerWriteRequest {
            request_id: "w-menu-fail-1".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerWriteOp::MenuAnswer {
                key: "1".into(),
                waiting_token: wt,
            },
        },
    );

    let (seen_1, res_1) = wait_for_reply(&sender, "w-menu-fail-1").await;
    assert_eq!(*writes.lock(), 1, "必须实际触发一次菜单写入失败");
    assert!(
        matches!(
            res_1,
            PeerWriteResult::Err {
                code: PeerErrorCode::Ambiguous
            }
        ),
        "写入失败应返回 Ambiguous，实际为 {res_1:?}"
    );
    assert!(seen_1
        .iter()
        .any(|(_, f)| matches!(f, PeerFrameV2::AgentEvent(_))));

    let checked = sender.drain_checked_panes();
    let (_, checked_pane, ev_frame) = checked
        .into_iter()
        .find(|(_, _, f)| matches!(f, PeerFrameV2::AgentEvent(_)))
        .expect("MenuAnswer write failed 必须走 send_to_checked_for_pane 补发 AgentEvent");
    assert_eq!(checked_pane.as_deref(), Some(pane.tab_id.as_str()));
    assert!(matches!(
        ev_frame,
        PeerFrameV2::AgentEvent(ref ev)
            if ev.pane_id == pane.tab_id
                && ev.waiting_token.is_none()
                && ev.options.is_empty()
    ));

    let (_, _, guard) = sender
        .drain_guards()
        .into_iter()
        .find(|(_, f, _)| matches!(f, PeerFrameV2::AgentEvent(_)))
        .expect("MenuAnswer write failed 补发 AgentEvent 必须附带 guard");
    assert!(guard());

    // 若随后发生撤权或实例换代，纯内存 guard 必须立即拒绝发送该敏感状态帧
    reconcile_observed_instance(
        &deps.state_registry,
        &pane.tab_id,
        &pane.agent_id,
        Some("99999:1"),
    );
    assert!(!guard(), "实例换代后 MenuAnswer 补推 guard 必须拒绝");
    reconcile_observed_instance(
        &deps.state_registry,
        &pane.tab_id,
        &pane.agent_id,
        Some(&pane.generation),
    );
    assert!(guard());
    deps.access_epoch
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert!(
        !guard(),
        "access_epoch 推进后 MenuAnswer 补推 guard 必须拒绝"
    );

    // 负向用例：若 write_all 失败窗口期同时发生 peers.json 撤权，不得发出任何 AgentEvent
    struct RevokeDuringWriteWriter {
        writes: Arc<FastMutex<usize>>,
        access_dir: std::path::PathBuf,
        peer_id: String,
    }
    impl Write for RevokeDuringWriteWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            save_peer_access(
                &self.access_dir,
                &access_cfg_for(&self.peer_id, PeerAccessMode::Off, vec![]),
            )
            .unwrap();
            *self.writes.lock() += 1;
            Err(std::io::Error::other("injected write failure after revoke"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("injected flush failure"))
        }
    }
    let pane2 = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        "  ▶ Run this command?\r\n   ▶ 1. Approve once\r\n     2. Reject\r\n".as_bytes(),
    );
    let revoked_writes = Arc::new(FastMutex::new(0));
    let (domain2, _, alive2, fg_fd2) = deps.writers.write_domain(&pane2.tab_id).unwrap();
    deps.writers.insert(
        pane2.tab_id.clone(),
        WriterEntry {
            writer: Arc::new(FastMutex::new(Box::new(RevokeDuringWriteWriter {
                writes: revoked_writes.clone(),
                access_dir: deps.access_dir.clone(),
                peer_id: peer_a.to_owned(),
            }))),
            alive: alive2,
            fg_fd: fg_fd2.try_clone().unwrap(),
            domain: domain2,
        },
    );
    let obs2 = crate::interaction_watch_tauri::collect_observations(
        &deps.history,
        &deps.writers,
        &catalog,
    )
    .into_iter()
    .find(|o| o.tab_id == pane2.tab_id)
    .expect("menu observation 2");
    let fp2 = screen_fingerprint(
        &obs2
            .frame
            .tail(kaya_core::pty::interaction_watch::OBSERVATION_TAIL_LINES),
    );
    let options2 = watcher.menu_options(&pane2.agent_id, &obs2.frame);
    waiting_tickets().lock().unwrap().observe_screen(
        &pane2.tab_id,
        &pane2.agent_id,
        Some(&pane2.generation),
        &fp2,
        options2,
        "Run this command?",
    );
    let wt2 = waiting_tickets()
        .lock()
        .unwrap()
        .projection(&pane2.tab_id, &pane2.agent_id, &pane2.generation)
        .unwrap()
        .token
        .clone();
    let _ = sender.drain();
    let _ = sender.drain_checked_panes();
    let _ = sender.drain_guards();
    super::node::dispatch_write_request(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps,
        peer_a.into(),
        PeerWriteRequest {
            request_id: "w-menu-fail-2".into(),
            pane_id: pane2.tab_id.clone(),
            agent_id: pane2.agent_id.clone(),
            generation: pane2.generation.clone(),
            op: PeerWriteOp::MenuAnswer {
                key: "1".into(),
                waiting_token: wt2,
            },
        },
    );
    let (seen_2, res_2) = wait_for_reply(&sender, "w-menu-fail-2").await;
    assert_eq!(*revoked_writes.lock(), 1, "必须实际触发一次写入中撤权");
    assert!(
        matches!(
            res_2,
            PeerWriteResult::Err {
                code: PeerErrorCode::Ambiguous
            }
        ),
        "expected Ambiguous for w-menu-fail-2, got {res_2:?}"
    );
    let checked_2 = sender.drain_checked_panes();
    assert!(
        !seen_2
            .iter()
            .any(|(_, f)| matches!(f, PeerFrameV2::AgentEvent(_)))
            && !checked_2
                .iter()
                .any(|(_, pane_id, f)| pane_id.is_some() || matches!(f, PeerFrameV2::AgentEvent(_)))
            && checked_2.iter().all(|(_, pane_id, f)| {
                pane_id.is_none()
                    && matches!(
                        f,
                        PeerFrameV2::WriteReply(PeerWriteReply { request_id, .. })
                            if request_id == "w-menu-fail-2"
                    )
            }),
        "写入失败窗口期已被撤权时绝不可补发任何 AgentEvent（仅允许带会话守卫的 WriteReply）: checked_2={checked_2:?}"
    );
}

#[cfg(unix)]
struct HookGate {
    entered: std::sync::atomic::AtomicBool,
    entered_notify: tokio::sync::Notify,
    released: std::sync::Mutex<bool>,
    released_cv: std::sync::Condvar,
}

#[cfg(unix)]
impl HookGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: std::sync::atomic::AtomicBool::new(false),
            entered_notify: tokio::sync::Notify::new(),
            released: std::sync::Mutex::new(false),
            released_cv: std::sync::Condvar::new(),
        })
    }

    fn notify_only_hook(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let g = self.clone();
        Arc::new(move || {
            g.entered.store(true, std::sync::atomic::Ordering::SeqCst);
            g.entered_notify.notify_waiters();
        })
    }

    fn pause_hook(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let g = self.clone();
        Arc::new(move || {
            g.entered.store(true, std::sync::atomic::Ordering::SeqCst);
            g.entered_notify.notify_waiters();
            let mut guard = g.released.lock().unwrap();
            while !*guard {
                guard = g.released_cv.wait(guard).unwrap();
            }
        })
    }

    async fn wait_entered(&self) {
        let notified = self.entered_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.entered.load(std::sync::atomic::Ordering::SeqCst) {
            notified.await;
        }
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.released_cv.notify_all();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn critical_gap_queued_write_blocked_on_write_domain_aborts_on_downgrade_disconnect_and_generation_change(
) {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let mut deps = node_deps_for_shared(&fx, &shared);

    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    let (domain, _, _, _) = deps.writers.write_domain(&pane.tab_id).unwrap();

    // (a) Observe 降级 + reconcile_grants_with_access
    {
        save_peer_access(
            &deps.access_dir,
            &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
        )
        .unwrap();
        let (pending, _) = shared
            .grants
            .create_pending(
                peer_a,
                &pane.tab_id,
                &pane.agent_id,
                &pane.generation,
                "req-gap-a",
                "cmd-a".into(),
                Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                    text: Some("cmd-a".into()),
                    key: None,
                    submit: false,
                }),
            )
            .unwrap();
        let gate = HookGate::new();
        deps.before_acquire_write_domain_hook = Some(gate.notify_only_hook());
        let domain_hold = domain
            .acquire_until(std::time::Instant::now() + Duration::from_secs(5))
            .unwrap();
        let exec_fut = tokio::spawn({
            let app = fx.app.handle().clone();
            let sender = sender.clone();
            let grants = shared.grants.clone();
            let deps = deps.clone();
            let tab_id = pane.tab_id.clone();
            let agent_id = pane.agent_id.clone();
            let generation = pane.generation.clone();
            let grant_id = pending.grant_id.clone();
            async move {
                respond_on_executor(
                    Some(app),
                    sender,
                    grants,
                    deps,
                    Some(peer_a),
                    &grant_id,
                    &tab_id,
                    &agent_id,
                    &generation,
                    true,
                )
                .await
            }
        });
        gate.wait_entered().await;
        save_peer_access(
            &deps.access_dir,
            &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
        )
        .unwrap();
        reconcile_grants_with_access(
            Some(fx.app.handle()),
            Some(sender.as_ref()),
            &shared.grants,
            &deps.access_dir,
        );
        drop(domain_hold);
        tokio::time::timeout(Duration::from_secs(5), exec_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            pane.written.lock().is_empty(),
            "降级后不得写入任何 PTY 字节"
        );
        assert!(!shared
            .grants
            .is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation));
        let frames = sender.drain();
        assert!(frames.iter().any(|(_, f)| matches!(
            f,
            PeerFrameV2::GrantSync(gs)
                if gs.grant_id == pending.grant_id
                    && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::Expired))
        )));
    }

    // (b) 断连（close_device + bump_device_epoch + revoke_device）
    {
        save_peer_access(
            &deps.access_dir,
            &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
        )
        .unwrap();
        shared.registry.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            1,
        );
        {
            let mut streams = shared.agent_streams.lock();
            let env = PeerEnvelopeV2::new(
                "stream-gap-b",
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "A".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            );
            assert_eq!(streams.accept_authenticated(peer_a, &env, true), Some(true));
        }
        let conn_epoch = shared.write_receipts.current_epoch(peer_a);
        let dev_epochs = shared.grants.device_epochs_for(peer_a);
        let (pending, _) = shared
            .grants
            .create_pending_bound(
                peer_a,
                &pane.tab_id,
                &pane.agent_id,
                &pane.generation,
                "req-gap-b",
                "cmd-b".into(),
                Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                    text: Some("cmd-b".into()),
                    key: None,
                    submit: false,
                }),
                dev_epochs,
                "stream-gap-b".into(),
                conn_epoch,
            )
            .unwrap();
        let gate = HookGate::new();
        deps.before_acquire_write_domain_hook = Some(gate.notify_only_hook());
        let domain_hold = domain
            .acquire_until(std::time::Instant::now() + Duration::from_secs(5))
            .unwrap();
        let exec_fut = tokio::spawn({
            let app = fx.app.handle().clone();
            let sender = sender.clone();
            let grants = shared.grants.clone();
            let deps = deps.clone();
            let tab_id = pane.tab_id.clone();
            let agent_id = pane.agent_id.clone();
            let generation = pane.generation.clone();
            let grant_id = pending.grant_id.clone();
            async move {
                respond_on_executor(
                    Some(app),
                    sender,
                    grants,
                    deps,
                    Some(peer_a),
                    &grant_id,
                    &tab_id,
                    &agent_id,
                    &generation,
                    true,
                )
                .await
            }
        });
        gate.wait_entered().await;
        {
            let mut streams = shared.agent_streams.lock();
            streams.close_device(peer_a);
            shared.registry.mark_offline(peer_a);
            shared.write_receipts.bump_device_epoch(peer_a);
            let _ = shared.grants.revoke_device(peer_a);
        }
        drop(domain_hold);
        tokio::time::timeout(Duration::from_secs(5), exec_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            pane.written.lock().is_empty(),
            "断连后不得写入任何 PTY 字节"
        );
        assert!(!shared
            .grants
            .is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation));
        // #6 守卫首跳：对端已断连且流已关闭，严禁把旧流终局 GrantSync 泄漏到网络或滞留 outbox
        assert!(sender.drain().is_empty());
        assert_eq!(shared.grants.outbox_len(), 0);
    }

    // (c) 代次变更（state_registry respawn + revoke_tab）
    {
        shared.registry.mark_online(peer_a, Some("A"));
        let (pending, _) = shared
            .grants
            .create_pending(
                peer_a,
                &pane.tab_id,
                &pane.agent_id,
                &pane.generation,
                "req-gap-c",
                "cmd-c".into(),
                Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                    text: Some("cmd-c".into()),
                    key: None,
                    submit: false,
                }),
            )
            .unwrap();
        let gate = HookGate::new();
        deps.before_acquire_write_domain_hook = Some(gate.notify_only_hook());
        let domain_hold = domain
            .acquire_until(std::time::Instant::now() + Duration::from_secs(5))
            .unwrap();
        let exec_fut = tokio::spawn({
            let app = fx.app.handle().clone();
            let sender = sender.clone();
            let grants = shared.grants.clone();
            let deps = deps.clone();
            let tab_id = pane.tab_id.clone();
            let agent_id = pane.agent_id.clone();
            let generation = pane.generation.clone();
            let grant_id = pending.grant_id.clone();
            async move {
                respond_on_executor(
                    Some(app),
                    sender,
                    grants,
                    deps,
                    Some(peer_a),
                    &grant_id,
                    &tab_id,
                    &agent_id,
                    &generation,
                    true,
                )
                .await
            }
        });
        gate.wait_entered().await;
        reconcile_observed_instance(
            &deps.state_registry,
            &pane.tab_id,
            &pane.agent_id,
            Some("99999:1"),
        );
        let _ = shared
            .grants
            .revoke_tab(&pane.tab_id, Some(&pane.generation));
        drop(domain_hold);
        tokio::time::timeout(Duration::from_secs(5), exec_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            pane.written.lock().is_empty(),
            "换代后不得写入任何 PTY 字节"
        );
        assert!(!shared
            .grants
            .is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation));
        let frames = sender.drain();
        assert!(frames.iter().any(|(_, f)| matches!(
            f,
            PeerFrameV2::GrantSync(gs)
                if gs.grant_id == pending.grant_id
                    && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::Expired))
        )));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn critical_gap_non_queued_grant_paused_before_commit_aborts_on_revoke_disconnect_and_gen_change(
) {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let mut deps = node_deps_for_shared(&fx, &shared);

    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );

    // (a) Observe 降级
    {
        save_peer_access(
            &deps.access_dir,
            &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
        )
        .unwrap();
        let (pending, _) = shared
            .grants
            .create_pending(
                peer_a,
                &pane.tab_id,
                &pane.agent_id,
                &pane.generation,
                "req-nq-a",
                "hi".into(),
                None,
            )
            .unwrap();
        let gate = HookGate::new();
        deps.before_commit_grant_hook = Some(gate.pause_hook());
        let exec_fut = tokio::spawn({
            let app = fx.app.handle().clone();
            let sender = sender.clone();
            let grants = shared.grants.clone();
            let deps = deps.clone();
            let tab_id = pane.tab_id.clone();
            let agent_id = pane.agent_id.clone();
            let generation = pane.generation.clone();
            let grant_id = pending.grant_id.clone();
            async move {
                respond_on_executor(
                    Some(app),
                    sender,
                    grants,
                    deps,
                    Some(peer_a),
                    &grant_id,
                    &tab_id,
                    &agent_id,
                    &generation,
                    true,
                )
                .await
            }
        });
        gate.wait_entered().await;
        save_peer_access(
            &deps.access_dir,
            &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
        )
        .unwrap();
        reconcile_grants_with_access(
            Some(fx.app.handle()),
            Some(sender.as_ref()),
            &shared.grants,
            &deps.access_dir,
        );
        gate.release();
        tokio::time::timeout(Duration::from_secs(5), exec_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!shared
            .grants
            .is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation));
        assert!(pane.written.lock().is_empty());
        assert!(sender.drain().iter().any(|(_, f)| matches!(
            f,
            PeerFrameV2::GrantSync(gs)
                if gs.grant_id == pending.grant_id
                    && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::Expired))
        )));
    }

    // (b) 断连
    {
        save_peer_access(
            &deps.access_dir,
            &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
        )
        .unwrap();
        shared.registry.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            1,
        );
        {
            let mut streams = shared.agent_streams.lock();
            let env = PeerEnvelopeV2::new(
                "stream-nq-b",
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "A".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            );
            assert_eq!(streams.accept_authenticated(peer_a, &env, true), Some(true));
        }
        let conn_epoch = shared.write_receipts.current_epoch(peer_a);
        let dev_epochs = shared.grants.device_epochs_for(peer_a);
        let (pending, _) = shared
            .grants
            .create_pending_bound(
                peer_a,
                &pane.tab_id,
                &pane.agent_id,
                &pane.generation,
                "req-nq-b",
                "hi".into(),
                None,
                dev_epochs,
                "stream-nq-b".into(),
                conn_epoch,
            )
            .unwrap();
        let gate = HookGate::new();
        deps.before_commit_grant_hook = Some(gate.pause_hook());
        let exec_fut = tokio::spawn({
            let app = fx.app.handle().clone();
            let sender = sender.clone();
            let grants = shared.grants.clone();
            let deps = deps.clone();
            let tab_id = pane.tab_id.clone();
            let agent_id = pane.agent_id.clone();
            let generation = pane.generation.clone();
            let grant_id = pending.grant_id.clone();
            async move {
                respond_on_executor(
                    Some(app),
                    sender,
                    grants,
                    deps,
                    Some(peer_a),
                    &grant_id,
                    &tab_id,
                    &agent_id,
                    &generation,
                    true,
                )
                .await
            }
        });
        gate.wait_entered().await;
        {
            let mut streams = shared.agent_streams.lock();
            streams.close_device(peer_a);
            shared.registry.mark_offline(peer_a);
            shared.write_receipts.bump_device_epoch(peer_a);
            let _ = shared.grants.revoke_device(peer_a);
        }
        gate.release();
        tokio::time::timeout(Duration::from_secs(5), exec_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!shared
            .grants
            .is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation));
        assert!(pane.written.lock().is_empty());
        // #6 守卫首跳：对端已断连且流已关闭，严禁把旧流终局 GrantSync 泄漏到网络或滞留 outbox
        assert!(sender.drain().is_empty());
        assert_eq!(shared.grants.outbox_len(), 0);
    }

    // (c) 代次变更
    {
        shared.registry.mark_online(peer_a, Some("A"));
        let (pending, _) = shared
            .grants
            .create_pending(
                peer_a,
                &pane.tab_id,
                &pane.agent_id,
                &pane.generation,
                "req-nq-c",
                "hi".into(),
                None,
            )
            .unwrap();
        let gate = HookGate::new();
        deps.before_commit_grant_hook = Some(gate.pause_hook());
        let exec_fut = tokio::spawn({
            let app = fx.app.handle().clone();
            let sender = sender.clone();
            let grants = shared.grants.clone();
            let deps = deps.clone();
            let tab_id = pane.tab_id.clone();
            let agent_id = pane.agent_id.clone();
            let generation = pane.generation.clone();
            let grant_id = pending.grant_id.clone();
            async move {
                respond_on_executor(
                    Some(app),
                    sender,
                    grants,
                    deps,
                    Some(peer_a),
                    &grant_id,
                    &tab_id,
                    &agent_id,
                    &generation,
                    true,
                )
                .await
            }
        });
        gate.wait_entered().await;
        reconcile_observed_instance(
            &deps.state_registry,
            &pane.tab_id,
            &pane.agent_id,
            Some("88888:1"),
        );
        let _ = shared
            .grants
            .revoke_tab(&pane.tab_id, Some(&pane.generation));
        gate.release();
        tokio::time::timeout(Duration::from_secs(5), exec_fut)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!shared
            .grants
            .is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation));
        assert!(pane.written.lock().is_empty());
        assert!(sender.drain().iter().any(|(_, f)| matches!(
            f,
            PeerFrameV2::GrantSync(gs)
                if gs.grant_id == pending.grant_id
                    && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::Expired))
        )));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn finding_1_post_write_revocation_before_commit_returns_ambiguous_never_expired_and_join_err_returns_ambiguous(
) {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let mut deps = node_deps_for_shared(&fx, &shared);

    let local_frames = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let lf = local_frames.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str(e.payload()) {
            lf.lock().push(v);
        }
    });

    // (a) 写完成后、commit 前 Observe 降级 + reconcile_grants_with_access -> 绝不落授权且返回 WriteFailed(Ambiguous)，严禁 Expired！
    shared.registry.mark_online(peer_a, Some("A"));
    let pane1 = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    let (p1, _) = shared
        .grants
        .create_pending(
            peer_a,
            &pane1.tab_id,
            &pane1.agent_id,
            &pane1.generation,
            "req-f1-a",
            "cmd1".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("cmd1".into()),
                key: None,
                submit: false,
            }),
        )
        .unwrap();
    let gate1 = HookGate::new();
    deps.before_commit_grant_hook = Some(gate1.pause_hook());
    let fut1 = tokio::spawn({
        let app = fx.app.handle().clone();
        let sender = sender.clone();
        let grants = shared.grants.clone();
        let deps = deps.clone();
        let tab_id = pane1.tab_id.clone();
        let agent_id = pane1.agent_id.clone();
        let generation = pane1.generation.clone();
        let grant_id = p1.grant_id.clone();
        async move {
            respond_on_executor(
                Some(app),
                sender,
                grants,
                deps,
                Some(peer_a),
                &grant_id,
                &tab_id,
                &agent_id,
                &generation,
                true,
            )
            .await
        }
    });
    gate1.wait_entered().await;
    assert_eq!(pane1.written.lock().as_slice(), b"cmd1");
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();
    reconcile_grants_with_access(
        Some(fx.app.handle()),
        Some(sender.as_ref()),
        &shared.grants,
        &deps.access_dir,
    );
    gate1.release();
    tokio::time::timeout(Duration::from_secs(5), fut1)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(pane1.written.lock().as_slice(), b"cmd1");
    assert!(!shared
        .grants
        .is_granted(peer_a, &pane1.tab_id, &pane1.agent_id, &pane1.generation));
    let sent1 = sender.drain();
    assert!(sent1.iter().any(|(_, f)| matches!(
        f,
        PeerFrameV2::GrantSync(gs)
            if gs.grant_id == p1.grant_id
                && matches!(
                    gs.action,
                    PeerGrantAction::Resolved(PeerGrantResolution::WriteFailed {
                        code: PeerErrorCode::Ambiguous
                    })
                )
    )));
    assert!(
        !sent1.iter().any(|(_, f)| matches!(
            f,
            PeerFrameV2::GrantSync(gs)
                if gs.grant_id == p1.grant_id
                    && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::Expired))
        )),
        "写后撤权绝不可发 Expired: {sent1:?}"
    );
    assert!(local_frames.lock().iter().any(|v| {
        v["frame"]["grant_id"] == p1.grant_id
            && v["frame"]["status"] == "write_failed"
            && v["frame"]["code"] == "ambiguous"
    }));
    assert!(!local_frames
        .lock()
        .iter()
        .any(|v| { v["frame"]["grant_id"] == p1.grant_id && v["frame"]["status"] == "expired" }));

    // (b) 写完成后、commit 前断连/关闭流 -> 同样返回 WriteFailed(Ambiguous) 且绝不落授权
    let pane2 = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    shared.registry.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    {
        let mut streams = shared.agent_streams.lock();
        let env = PeerEnvelopeV2::new(
            "stream-f1-b",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(streams.accept_authenticated(peer_a, &env, true), Some(true));
    }
    let conn_epoch = shared.write_receipts.current_epoch(peer_a);
    let dev_epochs = shared.grants.device_epochs_for(peer_a);
    let (p2, _) = shared
        .grants
        .create_pending_bound(
            peer_a,
            &pane2.tab_id,
            &pane2.agent_id,
            &pane2.generation,
            "req-f1-b",
            "cmd2".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("cmd2".into()),
                key: None,
                submit: false,
            }),
            dev_epochs,
            "stream-f1-b".into(),
            conn_epoch,
        )
        .unwrap();
    let gate2 = HookGate::new();
    deps.before_commit_grant_hook = Some(gate2.pause_hook());
    let fut2 = tokio::spawn({
        let app = fx.app.handle().clone();
        let sender = sender.clone();
        let grants = shared.grants.clone();
        let deps = deps.clone();
        let tab_id = pane2.tab_id.clone();
        let agent_id = pane2.agent_id.clone();
        let generation = pane2.generation.clone();
        let grant_id = p2.grant_id.clone();
        async move {
            respond_on_executor(
                Some(app),
                sender,
                grants,
                deps,
                Some(peer_a),
                &grant_id,
                &tab_id,
                &agent_id,
                &generation,
                true,
            )
            .await
        }
    });
    gate2.wait_entered().await;
    assert_eq!(pane2.written.lock().as_slice(), b"cmd2");
    {
        let mut streams = shared.agent_streams.lock();
        streams.close_device(peer_a);
        shared.registry.mark_offline(peer_a);
        shared.write_receipts.bump_device_epoch(peer_a);
        let _ = shared.grants.revoke_device(peer_a);
    }
    gate2.release();
    tokio::time::timeout(Duration::from_secs(5), fut2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(pane2.written.lock().as_slice(), b"cmd2");
    assert!(!shared
        .grants
        .is_granted(peer_a, &pane2.tab_id, &pane2.agent_id, &pane2.generation));
    // #6 守卫首跳：对端已断连且流已关闭，严禁向死流发 GrantSync，仅在本机 UI 发射 Ambiguous 收敛
    assert!(sender.drain().is_empty());
    assert_eq!(shared.grants.outbox_len(), 0);
    assert!(local_frames.lock().iter().any(|v| {
        v["frame"]["grant_id"] == p2.grant_id
            && v["frame"]["status"] == "write_failed"
            && v["frame"]["code"] == "ambiguous"
    }));
    assert!(!local_frames
        .lock()
        .iter()
        .any(|v| { v["frame"]["grant_id"] == p2.grant_id && v["frame"]["status"] == "expired" }));

    // (c) execute_input_sync 在 spawn_blocking panic（JoinError）时返回 Ambiguous（绝不返回 Internal）
    struct PanicWriter;
    impl Write for PanicWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            panic!("simulated panic during PTY write");
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    deps.before_commit_grant_hook = None;
    let pane3 = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    let (dom3, _, alive3, fg3) = deps.writers.write_domain(&pane3.tab_id).unwrap();
    deps.writers.insert(
        pane3.tab_id.clone(),
        WriterEntry {
            writer: Arc::new(FastMutex::new(Box::new(PanicWriter))),
            alive: alive3,
            fg_fd: fg3.try_clone().unwrap(),
            domain: dom3,
        },
    );
    shared.registry.mark_online(peer_a, Some("A"));
    shared
        .grants
        .grant(peer_a, &pane3.tab_id, &pane3.agent_id, &pane3.generation);
    let exec = BoundedPeerExecutor::default();
    dispatch_write_request(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps,
        peer_a.into(),
        PeerWriteRequest {
            request_id: "req-panic-amb".into(),
            pane_id: pane3.tab_id.clone(),
            agent_id: pane3.agent_id.clone(),
            generation: pane3.generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("boom".into()),
                key: None,
                submit: false,
                queue_on_grant: false,
                require_existing_grant: false,
            },
        },
    );
    let wait_done = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((_, PeerFrameV2::WriteReply(rep))) = sender.drain().into_iter().find(
                |(_, f)| matches!(f, PeerFrameV2::WriteReply(r) if r.request_id == "req-panic-amb"),
            ) {
                break rep;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        wait_done.result,
        PeerWriteResult::Err {
            code: PeerErrorCode::Ambiguous
        }
    );
}

#[cfg(unix)]
#[tokio::test]
async fn finding_5_rpc_inbound_and_pending_creation_bound_to_open_stream_and_epoch() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let mut deps = node_deps_for_shared(&fx, &shared);

    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();

    let grant_req_events = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let gre = grant_req_events.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e.payload()) {
            if v["frame"]["type"] == "remote_grant_requested" {
                gre.lock().push(v);
            }
        }
    });

    let hook_gate = HookGate::new();
    deps.before_create_pending_hook = Some(hook_gate.pause_hook());

    let (_p_tx, p_rx) = broadcast::channel::<PresenceFrame>(8);
    let (_s_tx, s_rx) = watch::channel(TransportStatus::Online);
    let (_sh_tx, sh_rx) = watch::channel(false);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "B".into(),
        shared: shared.clone(),
        sender: sender.clone(),
        node_deps: deps.clone(),
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx: p_rx,
        status_rx: s_rx,
        was_online: true,
        shutdown: sh_rx,
        replay_sink: None,
        before_control_hello_hook: None,
        before_control_replay_hook: None,
    };

    let mk = |stream: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some(peer_a.into()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(stream, seq, frame)).unwrap(),
    };

    // 1. 未认证设备的 WriteRequest / ReadRequest / GrantSync 全部静默丢弃且零副作用
    assert!(
        pump.handle_app_frame(&mk(
            "unauth-s0",
            1,
            PeerFrameV2::ReadRequest(PeerReadRequest {
                request_id: "r-unauth".into(),
                pane_id: pane.tab_id.clone(),
                agent_id: pane.agent_id.clone(),
                generation: pane.generation.clone(),
                op: PeerReadOp::Screen,
                tail_kb: None,
                strict_scrub: true,
            })
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            "unauth-s0",
            2,
            PeerFrameV2::WriteRequest(PeerWriteRequest {
                request_id: "w-unauth".into(),
                pane_id: pane.tab_id.clone(),
                agent_id: pane.agent_id.clone(),
                generation: pane.generation.clone(),
                op: PeerWriteOp::Input {
                    text: Some("unauth".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    require_existing_grant: false,
                },
            })
        ))
        .await
    );
    assert!(sender.drain().is_empty(), "未认证设备 RPC 必须静默丢弃");
    assert!(grant_req_events.lock().is_empty());

    // 2. 建流 s1
    assert!(
        pump.handle_app_frame(&mk(
            "s1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    let _ = sender.drain();

    // 不匹配流 s-wrong 的 ReadRequest / WriteRequest / ReadReply / WriteReply / GrantSync 被拦截
    assert!(
        pump.handle_app_frame(&mk(
            "s-wrong",
            1,
            PeerFrameV2::ReadRequest(PeerReadRequest {
                request_id: "r-wrong".into(),
                pane_id: pane.tab_id.clone(),
                agent_id: pane.agent_id.clone(),
                generation: pane.generation.clone(),
                op: PeerReadOp::Screen,
                tail_kb: None,
                strict_scrub: true,
            })
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            "s-wrong",
            2,
            PeerFrameV2::WriteRequest(PeerWriteRequest {
                request_id: "w-wrong".into(),
                pane_id: pane.tab_id.clone(),
                agent_id: pane.agent_id.clone(),
                generation: pane.generation.clone(),
                op: PeerWriteOp::Input {
                    text: Some("wrong".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    require_existing_grant: false,
                },
            })
        ))
        .await
    );
    let wrong_replies = sender.drain();
    assert!(wrong_replies.iter().any(|(_, f)| matches!(
        f,
        PeerFrameV2::ReadReply(r) if r.request_id == "r-wrong" && matches!(r.result, PeerReadResult::Err { code: PeerErrorCode::StaleInstance })
    )));
    assert!(wrong_replies.iter().any(|(_, f)| matches!(
        f,
        PeerFrameV2::WriteReply(r) if r.request_id == "w-wrong" && matches!(r.result, PeerWriteResult::Err { code: PeerErrorCode::StaleInstance })
    )));
    assert!(grant_req_events.lock().is_empty());

    // 错流 ReadReply / WriteReply / GrantSync::Resolved 必须静默丢弃（不得污染 pending_requests 或 early_grant_resolutions）
    let (mut read_rx, _rg) = shared
        .pending_requests
        .register_read(peer_a, "p-read-1")
        .unwrap();
    let (mut write_rx, _wg) = shared
        .pending_requests
        .register_write(peer_a, "p-write-1")
        .unwrap();
    assert!(
        pump.handle_app_frame(&mk(
            "s-wrong",
            3,
            PeerFrameV2::ReadReply(PeerReadReply {
                request_id: "p-read-1".into(),
                result: PeerReadResult::Ok {
                    text: "spoof".into(),
                    truncated: false,
                    state: None,
                },
            })
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            "s-wrong",
            4,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: "p-write-1".into(),
                result: PeerWriteResult::Ok {
                    duplicate_warning: None,
                },
            })
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            "s-wrong",
            5,
            PeerFrameV2::GrantSync(PeerGrantSync {
                grant_id: "g-spoof".into(),
                pane_id: pane.tab_id.clone(),
                agent_id: pane.agent_id.clone(),
                generation: pane.generation.clone(),
                action: PeerGrantAction::Resolved(PeerGrantResolution::Approved),
            })
        ))
        .await
    );
    assert!(shared.early_grant_resolutions.lock().is_empty());
    assert!(matches!(
        read_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        write_rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    // 正向基线：在当前开放流 s1 上投递匹配的 ReadReply / WriteReply，必须正常解包并解析为 Ok
    assert!(
        pump.handle_app_frame(&mk(
            "s1",
            2,
            PeerFrameV2::ReadReply(PeerReadReply {
                request_id: "p-read-1".into(),
                result: PeerReadResult::Ok {
                    text: "valid".into(),
                    truncated: false,
                    state: None,
                },
            })
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            "s1",
            3,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: "p-write-1".into(),
                result: PeerWriteResult::Ok {
                    duplicate_warning: None,
                },
            })
        ))
        .await
    );
    assert!(matches!(
        read_rx.await,
        Ok(PeerReadResult::Ok {
            ref text,
            truncated: false,
            state: None
        }) if text == "valid"
    ));
    assert!(matches!(
        write_rx.await,
        Ok(PeerWriteResult::Ok {
            duplicate_warning: None
        })
    ));
    drop(_rg);
    drop(_wg);

    // 3. s1 上的 WriteRequest 在 before_create_pending_hook 暂停 -> 对端断连并重连到 s2 -> 释放 hook ->
    //    必须返回 WriteReply(Err(StaleInstance))、0 pending grants、0 remote_grant_requested！
    assert!(
        pump.handle_app_frame(&mk(
            "s1",
            2,
            PeerFrameV2::WriteRequest(PeerWriteRequest {
                request_id: "w-race".into(),
                pane_id: pane.tab_id.clone(),
                agent_id: pane.agent_id.clone(),
                generation: pane.generation.clone(),
                op: PeerWriteOp::Input {
                    text: Some("raced".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: true,
                    require_existing_grant: false,
                },
            })
        ))
        .await
    );
    hook_gate.wait_entered().await;

    // 断连（Bye）并重连至新流 s2
    assert!(
        pump.handle_app_frame(&mk(
            "s1",
            3,
            PeerFrameV2::Bye(kaya_core::remote::peer_protocol::PeerByeV2 {
                reason: kaya_core::remote::peer_protocol::PeerByeReason::Shutdown,
            })
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            "s2",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    let c_nonce = sender
        .drain()
        .into_iter()
        .find_map(|(_, f)| match f {
            PeerFrameV2::Hello(h) => h.challenge_nonce,
            _ => None,
        })
        .unwrap();
    assert!(
        pump.handle_app_frame(&mk(
            "s2",
            2,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: Some(c_nonce),
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    let _ = sender.drain();

    hook_gate.release();
    let race_reply =
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some((_, PeerFrameV2::WriteReply(rep))) = sender.drain().into_iter().find(
                    |(_, f)| matches!(f, PeerFrameV2::WriteReply(r) if r.request_id == "w-race"),
                ) {
                    break rep;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    assert_eq!(
        race_reply.result,
        PeerWriteResult::Err {
            code: PeerErrorCode::StaleInstance
        }
    );
    assert!(
        grant_req_events.lock().is_empty(),
        "陈旧流竞态不得发射任何 remote_grant_requested"
    );
    assert!(
        shared.grants.revoke_device(peer_a).is_empty(),
        "陈旧流竞态不得创建任何 pending grant"
    );

    // 4. 在开放流 s2 上投递 GrantSync::Decision，若目标 grant 绑定了旧流 s1，必须被拒绝、本机收口过期且绝不向新流 s2 泄漏旧流终局帧！
    let dev_epochs_s1 = shared.grants.device_epochs_for(peer_a);
    let (bound_s1, _) = shared
        .grants
        .create_pending_bound(
            peer_a,
            &pane.tab_id,
            &pane.agent_id,
            &pane.generation,
            "w-bound-s1",
            "should-not-exec".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("should-not-exec".into()),
                key: None,
                submit: false,
            }),
            dev_epochs_s1,
            "s1".into(),
            0,
        )
        .unwrap();
    let local_grant_frames = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let lgf = local_grant_frames.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e.payload()) {
            if v["direction"] == "local_exec" && v["frame"]["type"] == "grant_sync" {
                lgf.lock().push(v);
            }
        }
    });
    let _ = sender.drain();
    assert!(
        pump.handle_app_frame(&mk(
            "s2",
            3,
            PeerFrameV2::GrantSync(PeerGrantSync {
                grant_id: bound_s1.grant_id.clone(),
                pane_id: pane.tab_id.clone(),
                agent_id: pane.agent_id.clone(),
                generation: pane.generation.clone(),
                action: PeerGrantAction::Decision { approved: true },
            })
        ))
        .await
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if local_grant_frames.lock().iter().any(|v| {
                v["frame"]["grant_id"] == bound_s1.grant_id && v["frame"]["status"] == "expired"
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        sender.drain().is_empty(),
        "绑定旧流 s1 的过期终局帧绝不可被发往新流 s2"
    );
    assert_eq!(shared.grants.outbox_len(), 0);
    assert!(shared.grants.get_pending(&bound_s1.grant_id).is_none());
    assert!(!shared
        .grants
        .is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation));
    assert!(
        pane.written.lock().is_empty(),
        "跨流 GrantSync::Decision 绝不得向 PTY 写入"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn finding_10_control_workers_do_not_block_pump_and_stale_replay_publishes_zero_frames() {
    use kaya_core::agents::state_registry::apply_payload;

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &pty.terminal_writers,
        &pty.terminal_history,
        &llm.agent_state_registry,
        b"> ",
    );
    {
        let mut map = llm.agent_state_registry.lock();
        apply_payload(
            &mut map,
            &TuiInteractionPayload {
                kind: "idle",
                tab_id: pane.tab_id.clone(),
                agent_id: pane.agent_id.clone(),
                excerpt: "ready".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
    }
    reconcile_observed_instance(
        &llm.agent_state_registry,
        &pane.tab_id,
        &pane.agent_id,
        Some(&pane.generation),
    );
    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &access_cfg_for(peer_b, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();

    let (_status_tx, status_rx) = watch::channel(TransportStatus::Online);
    struct DummyT(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for DummyT {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(
            &self,
            _: kaya_core::remote::protocol::AppFrame,
        ) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<kaya_core::remote::protocol::AppFrame> {
            broadcast::channel(4).1
        }
        fn subscribe_presence(
            &self,
        ) -> broadcast::Receiver<kaya_core::remote::protocol::PresenceFrame> {
            broadcast::channel(4).1
        }
    }
    let transport: Arc<dyn kaya_core::remote::transport::RemoteTransport> =
        Arc::new(DummyT(status_rx));
    let mut assembled = super::assemble_with_sender(
        fx.app.handle(),
        sender.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Mac-Self",
    );

    // Part A: 慢 replay 阻塞在 before_control_replay_hook，不阻塞同 pump 处理并发 RPC 与离线切换，且断连后陈旧重放零发帧
    let replay_gate = HookGate::new();
    assembled.pump.before_control_replay_hook = Some(replay_gate.pause_hook());
    assert!(
        assembled
            .pump
            .handle_app_frame(&AppFrame {
                v: PROTOCOL_VERSION,
                from_device_id: Some(peer_b.into()),
                target_device_id: None,
                from_client_id: None,
                payload: encode_peer_envelope(&PeerEnvelopeV2::new(
                    "s-replay-1",
                    1,
                    PeerFrameV2::Hello(PeerHelloV2 {
                        device_name: "B".into(),
                        protocol_v: PEER_PROTOCOL_VERSION,
                        challenge_nonce: None,
                        ack_nonce: None,
                    }),
                ))
                .unwrap(),
            })
            .await
    );
    replay_gate.wait_entered().await;
    let _ = sender.drain(); // 清掉刚发出的 Hello，专门验证后续陈旧重放零 AgentEvent

    // 在 replay worker 阻塞期间，主泵仍能立即处理并发 ReadRequest RPC
    assert!(
        assembled
            .pump
            .handle_app_frame(&AppFrame {
                v: PROTOCOL_VERSION,
                from_device_id: Some(peer_b.into()),
                target_device_id: None,
                from_client_id: None,
                payload: encode_peer_envelope(&PeerEnvelopeV2::new(
                    "s-replay-1",
                    2,
                    PeerFrameV2::ReadRequest(PeerReadRequest {
                        request_id: "r-concurrent".into(),
                        pane_id: pane.tab_id.clone(),
                        agent_id: pane.agent_id.clone(),
                        generation: pane.generation.clone(),
                        op: PeerReadOp::Screen,
                        tail_kb: None,
                        strict_scrub: true,
                    }),
                ))
                .unwrap(),
            })
            .await
    );
    let read_reply = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((_, PeerFrameV2::ReadReply(r))) = sender.drain().into_iter().find(|(_, f)| {
                matches!(f, PeerFrameV2::ReadReply(rep) if rep.request_id == "r-concurrent")
            }) {
                break r;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(read_reply.result, PeerReadResult::Ok { .. }));

    // 触发断连（离线）推进 conn_epoch 并关流，再放行陈旧 replay worker -> 必须零 AgentEvent 发帧！
    assembled.pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: peer_b.into(),
        online: false,
        meta: None,
    });
    let _ = sender.drain();
    replay_gate.release();
    assembled.pump.drain_control_workers().await;
    let stale_after_replay = sender.drain();
    assert!(
        !stale_after_replay
            .iter()
            .any(|(_, f)| matches!(f, PeerFrameV2::AgentEvent(_))),
        "断连/换代后陈旧重放不得发布任何 AgentEvent: {stale_after_replay:?}"
    );

    // Part B: 慢 Hello（load_device 前暂停）同样不阻塞后续离线事件，且离线后零 Hello/AgentEvent 发出
    assembled.pump.before_control_replay_hook = None;
    let hello_gate = HookGate::new();
    assembled.pump.before_control_hello_hook = Some(hello_gate.pause_hook());
    assembled.pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: peer_b.into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "B".into(),
            app_version: "3.3.6".into(),
        }),
    });
    hello_gate.wait_entered().await;
    assembled.pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: peer_b.into(),
        online: false,
        meta: None,
    });
    let _ = sender.drain();
    hello_gate.release();
    assembled.pump.drain_control_workers().await;
    assert!(
        sender.drain().is_empty(),
        "离线后陈旧 Hello/Replay worker 必须零发帧"
    );
}

#[test]
fn finding_12_grant_resolved_payload_maps_origin_kind_for_all_variants() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let mut rx = shared.subscribe_grant_resolved();

    let cases = [
        (
            "g-desk",
            RemoteGrantOrigin::Desktop {
                conversation_id: "c1".into(),
            },
            "desktop_llm",
        ),
        (
            "g-im",
            RemoteGrantOrigin::Feishu {
                conversation_id: "c2".into(),
                chat_id: "oc_1".into(),
            },
            "im_channel",
        ),
        (
            "g-todo",
            RemoteGrantOrigin::TodoDock {
                todo_id: "todo-1".into(),
            },
            "todo_dock",
        ),
        (
            "g-slash",
            RemoteGrantOrigin::DirectSlash {
                conversation_id: Some("c3".into()),
            },
            "direct_slash",
        ),
    ];

    for (gid, origin, expected_kind) in cases {
        shared.grant_origins.lock().insert(
            (peer_b.into(), gid.into()),
            super::bridge::TrackedRemoteGrantOrigin {
                grant_id: gid.into(),
                device_id: peer_b.into(),
                pane_id: "tab-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                origin,
                queue_on_grant: false,
                created_at: std::time::Instant::now(),
                expires_at: std::time::Instant::now() + super::bridge::ORIGIN_TTL,
            },
        );
        assert!(super::bridge::handle_grant_resolved(
            fx.app.handle(),
            &shared,
            peer_b,
            &PeerGrantSync {
                grant_id: gid.into(),
                pane_id: "tab-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                action: PeerGrantAction::Resolved(PeerGrantResolution::Approved),
            },
            PeerGrantResolution::Approved,
        ));
        let notice = rx.try_recv().unwrap();
        assert_eq!(notice.payload.origin_kind, Some(expected_kind));
        let json = serde_json::to_value(&notice.payload).unwrap();
        assert_eq!(json["origin_kind"], expected_kind);
    }

    assert!(super::bridge::handle_grant_resolved(
        fx.app.handle(),
        &shared,
        peer_b,
        &PeerGrantSync {
            grant_id: "g-unmatched".into(),
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::Approved),
        },
        PeerGrantResolution::Approved,
    ));
    let unmatched = rx.try_recv().unwrap();
    assert_eq!(unmatched.payload.origin_kind, None);
    let unmatched_json = serde_json::to_value(&unmatched.payload).unwrap();
    assert!(unmatched_json.get("origin_kind").is_none());
}

#[tokio::test]
async fn round2_fix1_bridge_queue_on_grant_emits_ambiguous_on_disconnect_and_expired_otherwise() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let mut rx = shared.subscribe_grant_resolved();

    // Part A: fail_origins_for_device 与 fail_all_remaining_origins 对 queue_on_grant=true 返回 Ambiguous，false 返回 Expired
    let origin_cases = [
        (
            "g-todo-q",
            RemoteGrantOrigin::TodoDock {
                todo_id: "todo-1".into(),
            },
            true,
            PeerGrantResolution::WriteFailed {
                code: PeerErrorCode::Ambiguous,
            },
            "todo_dock",
        ),
        (
            "g-slash-q",
            RemoteGrantOrigin::DirectSlash {
                conversation_id: Some("c-slash".into()),
            },
            true,
            PeerGrantResolution::WriteFailed {
                code: PeerErrorCode::Ambiguous,
            },
            "direct_slash",
        ),
        (
            "g-desk-nq",
            RemoteGrantOrigin::Desktop {
                conversation_id: "c-desk".into(),
            },
            false,
            PeerGrantResolution::Expired,
            "desktop_llm",
        ),
        (
            "g-im-nq",
            RemoteGrantOrigin::Feishu {
                conversation_id: "c-im".into(),
                chat_id: "oc_1".into(),
            },
            false,
            PeerGrantResolution::Expired,
            "im_channel",
        ),
    ];

    for (gid, origin, queue_on_grant, _, _) in &origin_cases {
        shared.grant_origins.lock().insert(
            (peer_b.into(), (*gid).into()),
            super::bridge::TrackedRemoteGrantOrigin {
                grant_id: (*gid).into(),
                device_id: peer_b.into(),
                pane_id: "tab-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                origin: origin.clone(),
                queue_on_grant: *queue_on_grant,
                created_at: std::time::Instant::now(),
                expires_at: std::time::Instant::now() + super::bridge::ORIGIN_TTL,
            },
        );
    }
    super::bridge::fail_origins_for_device(fx.app.handle(), &shared, peer_b);
    let mut got_a = HashMap::new();
    while let Ok(n) = rx.try_recv() {
        got_a.insert(n.payload.grant_id.clone(), n.payload);
    }
    for (gid, _, _, expected_res, expected_kind) in &origin_cases {
        let p = got_a
            .get(*gid)
            .expect("notice present for fail_origins_for_device");
        assert_eq!(&p.resolution, expected_res);
        assert_eq!(p.origin_kind, Some(*expected_kind));
    }

    for (gid, origin, queue_on_grant, _, _) in &origin_cases {
        shared.grant_origins.lock().insert(
            (peer_b.into(), (*gid).into()),
            super::bridge::TrackedRemoteGrantOrigin {
                grant_id: (*gid).into(),
                device_id: peer_b.into(),
                pane_id: "tab-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                origin: origin.clone(),
                queue_on_grant: *queue_on_grant,
                created_at: std::time::Instant::now(),
                expires_at: std::time::Instant::now() + super::bridge::ORIGIN_TTL,
            },
        );
    }
    super::bridge::fail_all_remaining_origins(fx.app.handle(), &shared);
    let mut got_b = HashMap::new();
    while let Ok(n) = rx.try_recv() {
        got_b.insert(n.payload.grant_id.clone(), n.payload);
    }
    for (gid, _, _, expected_res, expected_kind) in &origin_cases {
        let p = got_b
            .get(*gid)
            .expect("notice present for fail_all_remaining_origins");
        assert_eq!(&p.resolution, expected_res);
        assert_eq!(p.origin_kind, Some(*expected_kind));
    }

    // Part B: 端到端 PeerBridge::write_input(queue_on_grant=true/false) -> NeedGrant -> 断连
    shared.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    shared.remote_agents.apply_event(
        peer_b,
        "B",
        &PeerAgentEventV2 {
            pane_id: "tab-e2e".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("ready".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let target = shared.remote_agents.list(Some(peer_b)).remove(0);
    let bridge = Arc::new(super::bridge::PeerBridge::with_paid_gate(
        peer_a.into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    ));

    for (gid, queue_on_grant, origin, expected_res, expected_kind) in [
        (
            "g-e2e-q",
            true,
            RemoteGrantOrigin::TodoDock {
                todo_id: "t-e2e".into(),
            },
            PeerGrantResolution::WriteFailed {
                code: PeerErrorCode::Ambiguous,
            },
            "todo_dock",
        ),
        (
            "g-e2e-nq",
            false,
            RemoteGrantOrigin::Desktop {
                conversation_id: "c-e2e".into(),
            },
            PeerGrantResolution::Expired,
            "desktop_llm",
        ),
    ] {
        let _ = sender.drain();
        let write_fut = tokio::spawn({
            let bridge = bridge.clone();
            let target = target.clone();
            async move {
                bridge
                    .write_input(
                        &target,
                        RemoteWriteInput {
                            text: Some("ls".into()),
                            key: None,
                            submit: true,
                            queue_on_grant,
                            origin,
                        },
                    )
                    .await
            }
        });
        let req_id = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some((_, PeerFrameV2::WriteRequest(req))) = sender
                    .drain()
                    .into_iter()
                    .find(|(_, f)| matches!(f, PeerFrameV2::WriteRequest(_)))
                {
                    break req.request_id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(shared.pending_requests.resolve_write(
            peer_b,
            &req_id,
            PeerWriteResult::NeedGrant {
                grant_id: gid.into(),
                preview: "ls".into(),
            },
        ));
        let outcome = write_fut.await.unwrap().unwrap();
        assert!(matches!(outcome, RemoteWriteOutcome::NeedGrant { .. }));

        super::bridge::fail_origins_for_device(fx.app.handle(), &shared, peer_b);
        let notice = rx.try_recv().unwrap();
        assert_eq!(notice.payload.grant_id, gid);
        assert_eq!(notice.payload.resolution, expected_res);
        assert_eq!(notice.payload.origin_kind, Some(expected_kind));
    }
}

#[tokio::test]
async fn round2_fix2_write_started_never_emits_expired_on_ttl_clear_or_drop() {
    tokio::time::pause();
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let deps = node_deps_for_shared(&fx, &shared);

    // 1. clear() 绝不把 write_started 条目当作过期项返回，且已写条目随后提交返回 AlreadyRevoked
    let (p_started, _) = shared
        .grants
        .create_pending(
            peer_a,
            "tab-c",
            "claude-code",
            "10:1",
            "req-c1",
            "cmd".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("cmd".into()),
                key: None,
                submit: false,
            }),
        )
        .unwrap();
    let (p_unstarted, _) = shared
        .grants
        .create_pending(
            peer_a,
            "tab-c2",
            "claude-code",
            "10:2",
            "req-c2",
            "cmd2".into(),
            None,
        )
        .unwrap();
    let lease_started = shared
        .grants
        .begin_pending_decision(
            &p_started.grant_id,
            Some(peer_a),
            "tab-c",
            "claude-code",
            "10:1",
        )
        .unwrap()
        .expect("lease_started");
    assert!(shared
        .grants
        .mark_lease_write_started_if_valid(&deps, &lease_started));
    let cleared = shared.grants.clear();
    assert_eq!(
        cleared
            .iter()
            .map(|g| g.grant_id.as_str())
            .collect::<Vec<_>>(),
        vec![p_unstarted.grant_id.as_str()],
        "clear() 绝不能返回 write_started 条目用于广播 Expired"
    );
    assert_eq!(
        shared
            .grants
            .commit_pending_with_stream_check(&deps, &lease_started, || true),
        super::grants::CommitPendingOutcome::AlreadyRevoked
    );
    assert!(!shared
        .grants
        .is_granted(peer_a, "tab-c", "claude-code", "10:1"));

    // 2. create_pending() TTL 清理同样不得把 write_started 条目当作 expired 返回
    let (p_ttl, _) = shared
        .grants
        .create_pending(
            peer_a,
            "tab-ttl",
            "claude-code",
            "10:3",
            "req-ttl",
            "cmd3".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("cmd3".into()),
                key: None,
                submit: false,
            }),
        )
        .unwrap();
    let lease_ttl = shared
        .grants
        .begin_pending_decision(
            &p_ttl.grant_id,
            Some(peer_a),
            "tab-ttl",
            "claude-code",
            "10:3",
        )
        .unwrap()
        .expect("lease_ttl");
    assert!(shared
        .grants
        .mark_lease_write_started_if_valid(&deps, &lease_ttl));
    tokio::time::advance(
        kaya_core::remote::peer_agent_access::PENDING_GRANT_TTL + Duration::from_secs(1),
    )
    .await;
    let (_p_fresh, expired) = shared
        .grants
        .create_pending(
            peer_a,
            "tab-fresh",
            "claude-code",
            "10:4",
            "req-fresh",
            "cmd4".into(),
            None,
        )
        .unwrap();
    assert!(
        expired.is_empty(),
        "TTL 清理绝不能把 write_started 条目纳入 expired 列表: {expired:?}"
    );
    assert_eq!(
        shared
            .grants
            .commit_pending_with_stream_check(&deps, &lease_ttl, || true),
        super::grants::CommitPendingOutcome::AlreadyRevoked
    );

    // 3. write_started 条目上的 InFlightPendingGuard drop 时必须直接销毁 pending，绝不 reset 为可重入状态
    let (p_drop, _) = shared
        .grants
        .create_pending(
            peer_a,
            "tab-drop",
            "claude-code",
            "10:5",
            "req-drop",
            "cmd5".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("cmd5".into()),
                key: None,
                submit: false,
            }),
        )
        .unwrap();
    let lease_drop = shared
        .grants
        .begin_pending_decision(
            &p_drop.grant_id,
            Some(peer_a),
            "tab-drop",
            "claude-code",
            "10:5",
        )
        .unwrap()
        .expect("lease_drop");
    assert!(shared
        .grants
        .mark_lease_write_started_if_valid(&deps, &lease_drop));
    shared
        .grants
        .release_in_flight_on_drop(&p_drop.grant_id, lease_drop.epochs());
    assert!(shared.grants.get_pending(&p_drop.grant_id).is_none());
    assert!(shared
        .grants
        .begin_pending_decision(
            &p_drop.grant_id,
            Some(peer_a),
            "tab-drop",
            "claude-code",
            "10:5",
        )
        .unwrap()
        .is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn round2_fix3_create_pending_bound_rejects_zero_pending_downgrade_and_tab_exit_race() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let mut deps = node_deps_for_shared(&fx, &shared);

    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();

    let grant_req_events = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let gre = grant_req_events.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e.payload()) {
            if v["frame"]["type"] == "remote_grant_requested" {
                gre.lock().push(v);
            }
        }
    });

    let hook_gate = HookGate::new();
    deps.before_create_pending_hook = Some(hook_gate.pause_hook());

    let (_p_tx, p_rx) = broadcast::channel::<PresenceFrame>(8);
    let (_s_tx, s_rx) = watch::channel(TransportStatus::Online);
    let (_sh_tx, sh_rx) = watch::channel(false);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAB".into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "B".into(),
        shared: shared.clone(),
        sender: sender.clone(),
        node_deps: deps.clone(),
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx: p_rx,
        status_rx: s_rx,
        was_online: true,
        shutdown: sh_rx,
        replay_sink: None,
        before_control_hello_hook: None,
        before_control_replay_hook: None,
    };

    let mk = |stream: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some(peer_a.into()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(stream, seq, frame)).unwrap(),
    };

    // 建流 s1
    assert!(
        pump.handle_app_frame(&mk(
            "s1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    let _ = sender.drain();

    // (a) 0 个既有 pending 时，WriteRequest 停在 before_create_pending_hook 期间 Control -> Observe 降级
    assert_eq!(shared.grants.pending_count(), 0);
    assert!(
        pump.handle_app_frame(&mk(
            "s1",
            2,
            PeerFrameV2::WriteRequest(PeerWriteRequest {
                request_id: "w-zero-down".into(),
                pane_id: pane.tab_id.clone(),
                agent_id: pane.agent_id.clone(),
                generation: pane.generation.clone(),
                op: PeerWriteOp::Input {
                    text: Some("down".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: true,
                    require_existing_grant: false,
                },
            })
        ))
        .await
    );
    hook_gate.wait_entered().await;
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();
    reconcile_grants_with_access(
        Some(fx.app.handle()),
        Some(sender.as_ref()),
        &shared.grants,
        &deps.access_dir,
    );
    hook_gate.release();

    let down_reply = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((_, PeerFrameV2::WriteReply(rep))) = sender.drain().into_iter().find(
                |(_, f)| matches!(f, PeerFrameV2::WriteReply(r) if r.request_id == "w-zero-down"),
            ) {
                break rep;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        down_reply.result,
        PeerWriteResult::Err {
            code: PeerErrorCode::AccessDenied
        }
    );
    assert_eq!(shared.grants.pending_count(), 0);
    assert!(grant_req_events.lock().is_empty());

    // (b) 恢复 Control 后新 pane 请求停在 before_create_pending_hook 期间 tab 退出/换代
    let pane2 = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    let gate2 = HookGate::new();
    pump.node_deps.before_create_pending_hook = Some(gate2.pause_hook());
    assert!(
        pump.handle_app_frame(&mk(
            "s1",
            3,
            PeerFrameV2::WriteRequest(PeerWriteRequest {
                request_id: "w-tab-exit".into(),
                pane_id: pane2.tab_id.clone(),
                agent_id: pane2.agent_id.clone(),
                generation: pane2.generation.clone(),
                op: PeerWriteOp::Input {
                    text: Some("exit".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: true,
                    require_existing_grant: false,
                },
            })
        ))
        .await
    );
    gate2.wait_entered().await;
    reconcile_observed_instance(&deps.state_registry, &pane2.tab_id, &pane2.agent_id, None);
    let _ = shared
        .grants
        .revoke_tab(&pane2.tab_id, Some(&pane2.generation));
    gate2.release();

    let exit_reply = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((_, PeerFrameV2::WriteReply(rep))) = sender.drain().into_iter().find(
                |(_, f)| matches!(f, PeerFrameV2::WriteReply(r) if r.request_id == "w-tab-exit"),
            ) {
                break rep;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        exit_reply.result,
        PeerWriteResult::Err {
            code: PeerErrorCode::StaleInstance
        }
    );
    assert_eq!(shared.grants.pending_count(), 0);
    assert!(grant_req_events.lock().is_empty());
}

// ─── PR #223 Round-3 回归测试（#1 / #8 / #9 / #10）───────────────────────────

#[cfg(unix)]
#[tokio::test]
async fn round3_finding1a_duplicate_inflight_write_request_waits_for_original_and_never_unlocks_busy(
) {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let mut deps = node_deps_for_shared(&fx, &shared);

    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    shared
        .grants
        .grant(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation);

    shared.registry.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    {
        let mut streams = shared.agent_streams.lock();
        let env = PeerEnvelopeV2::new(
            "s-dup-1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(streams.accept_authenticated(peer_a, &env, true), Some(true));
    }

    let gate = HookGate::new();
    deps.before_acquire_write_domain_hook = Some(gate.pause_hook());
    let executor = BoundedPeerExecutor::default();
    let binding = super::node::RpcStreamBinding {
        stream_id: "s-dup-1".into(),
        conn_epoch: shared.write_receipts.current_epoch(peer_a),
        grant_device_epochs: shared.grants.device_epochs_for(peer_a),
    };

    let req = PeerWriteRequest {
        request_id: "w-dup-inflight".into(),
        pane_id: pane.tab_id.clone(),
        agent_id: pane.agent_id.clone(),
        generation: pane.generation.clone(),
        op: PeerWriteOp::Input {
            text: Some("hello-once".into()),
            key: None,
            submit: false,
            queue_on_grant: true,
            require_existing_grant: false,
        },
    };

    // 1. 原始 WriteRequest 在 before_acquire_write_domain_hook 暂停
    super::node::dispatch_write_request_bound(
        fx.app.handle().clone(),
        &executor,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        binding.conn_epoch,
        req.clone(),
        Some(binding.clone()),
    );
    gate.wait_entered().await;

    // 2. 注入 1..=MAX_RECEIPT_WAITERS_PER_KEY(4) 个同 request_id 重复请求：绝不返回 Busy，且不占 executor 槽位
    for _ in 0..super::node::MAX_RECEIPT_WAITERS_PER_KEY {
        super::node::dispatch_write_request_bound(
            fx.app.handle().clone(),
            &executor,
            sender.clone(),
            shared.grants.clone(),
            deps.clone(),
            peer_a.into(),
            binding.conn_epoch,
            req.clone(),
            Some(binding.clone()),
        );
    }
    assert_eq!(executor.inflight_global(), 1);
    tokio::task::yield_now().await;
    assert!(
        sender.drain().is_empty(),
        "在途等待的同 request_id 重复请求绝不可抢先返回 Busy"
    );

    // 3. 第 5 个超过 waiter 上限的同 request_id 重复请求必须返回 Ambiguous（绝不返回 Busy）
    super::node::dispatch_write_request_bound(
        fx.app.handle().clone(),
        &executor,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        binding.conn_epoch,
        req.clone(),
        Some(binding.clone()),
    );
    let sat_replies = sender.drain();
    assert_eq!(sat_replies.len(), 1);
    assert!(matches!(
        &sat_replies[0].1,
        PeerFrameV2::WriteReply(r)
            if r.request_id == "w-dup-inflight"
                && r.result == PeerWriteResult::Err { code: PeerErrorCode::Ambiguous }
    ));

    // 4. 放行原始执行：PTY 只写入一次，且原始请求与 4 个挂接等待者全部收到 Ok
    gate.release();
    let expected_replies = 1 + super::node::MAX_RECEIPT_WAITERS_PER_KEY;
    let mut collected = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while collected.len() < expected_replies {
            for (_, f) in sender.drain() {
                if let PeerFrameV2::WriteReply(r) = f {
                    if r.request_id == "w-dup-inflight" {
                        collected.push(r.result);
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(collected.len(), expected_replies);
    assert!(collected
        .iter()
        .all(|r| matches!(r, PeerWriteResult::Ok { .. })));
    assert_eq!(pane.written.lock().as_slice(), b"hello-once");

    // 5. 基线：WriteReceiptCache 被其他 request_id 的在途条目占满时返回 Busy（零执行、零挂起）。
    let mut full_deps = deps.clone();
    full_deps.write_receipts = super::node::WriteReceiptCache::default();
    for i in 0..super::node::WRITE_RECEIPT_LIMIT {
        full_deps
            .write_receipts
            .seed_inflight_for_test(peer_a, 0, &format!("cap-{i}"));
    }
    let _ = sender.drain();
    let mut overflow_req = req.clone();
    overflow_req.request_id = "w-cap-overflow".into();
    super::node::dispatch_write_request_bound(
        fx.app.handle().clone(),
        &BoundedPeerExecutor::default(),
        sender.clone(),
        shared.grants.clone(),
        full_deps,
        peer_a.into(),
        0,
        overflow_req,
        None,
    );
    let cap_reply = sender.drain();
    assert!(cap_reply.iter().any(|(_, f)| matches!(
        f,
        PeerFrameV2::WriteReply(r)
            if r.request_id == "w-cap-overflow"
                && r.result == PeerWriteResult::Err { code: PeerErrorCode::Busy }
    )));
}

#[tokio::test]
async fn round3_finding1a_write_receipt_remove_inflight_clear_and_stream_change_semantics() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let deps = node_deps_for_shared(&fx, &shared);
    let exec = BoundedPeerExecutor::default();

    shared.registry.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    {
        let mut streams = shared.agent_streams.lock();
        let env = PeerEnvelopeV2::new(
            "s-wrc-1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(streams.accept_authenticated(peer_a, &env, true), Some(true));
    }
    let conn_epoch = shared.write_receipts.current_epoch(peer_a);
    let binding = super::node::RpcStreamBinding {
        stream_id: "s-wrc-1".into(),
        conn_epoch,
        grant_device_epochs: shared.grants.device_epochs_for(peer_a),
    };

    let mk_req = |req_id: &str| PeerWriteRequest {
        request_id: req_id.into(),
        pane_id: "pane-wrc".into(),
        agent_id: "kimi-code".into(),
        generation: "10:1".into(),
        op: kaya_core::remote::peer_protocol::PeerWriteOp::Input {
            text: Some("hi".into()),
            key: None,
            submit: false,
            queue_on_grant: true,
            require_existing_grant: false,
        },
    };

    // 1. remove_inflight（原始请求在 try_acquire 阶段失败前退回）-> 挂接等待者收到 Busy
    deps.write_receipts
        .seed_inflight_for_test(peer_a, conn_epoch, "w-rm-1");
    super::node::dispatch_write_request_bound(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        conn_epoch,
        mk_req("w-rm-1"),
        Some(binding.clone()),
    );
    deps.write_receipts
        .remove_inflight_for_test(peer_a, conn_epoch, "w-rm-1");
    let rm_reply = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::WriteReply(r))) = sender.drain().into_iter().find(
                |(_, f)| matches!(f, PeerFrameV2::WriteReply(rep) if rep.request_id == "w-rm-1"),
            ) {
                break r;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        rm_reply.result,
        PeerWriteResult::Err {
            code: PeerErrorCode::Busy
        }
    );

    // 2. bump_all_epochs_and_clear_receipts 清空在途表时，无流绑定（或仍同流）等待者收到 Ambiguous
    deps.write_receipts
        .seed_inflight_for_test(peer_a, 99, "w-clr-1");
    super::node::dispatch_write_request_bound(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        99,
        mk_req("w-clr-1"),
        None,
    );
    deps.write_receipts.bump_all_epochs_and_clear_receipts();
    let clr_reply = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::WriteReply(r))) = sender.drain().into_iter().find(
                |(_, f)| matches!(f, PeerFrameV2::WriteReply(rep) if rep.request_id == "w-clr-1"),
            ) {
                break r;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        clr_reply.result,
        PeerWriteResult::Err {
            code: PeerErrorCode::Ambiguous
        }
    );

    // 3. 流已关闭/切换后等待者醒来：静默退出且绝不向新流/已断开流补发旧回复
    let epoch_now = deps.write_receipts.current_epoch(peer_a);
    let binding_now = super::node::RpcStreamBinding {
        stream_id: "s-wrc-1".into(),
        conn_epoch: epoch_now,
        grant_device_epochs: shared.grants.device_epochs_for(peer_a),
    };
    deps.write_receipts
        .seed_inflight_for_test(peer_a, epoch_now, "w-stale-wait");
    super::node::dispatch_write_request_bound(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        epoch_now,
        mk_req("w-stale-wait"),
        Some(binding_now),
    );
    {
        let mut streams = shared.agent_streams.lock();
        streams.close_device(peer_a);
        shared.write_receipts.bump_device_epoch(peer_a);
    }
    deps.write_receipts.bump_all_epochs_and_clear_receipts();
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(
        !sender.drain().iter().any(|(_, f)| matches!(
            f,
            PeerFrameV2::WriteReply(r) if r.request_id == "w-stale-wait"
        )),
        "流关闭后陈旧等待者不得补发 WriteReply"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn round3_finding1b_duplicate_grant_decision_never_emits_busy_while_inflight_and_emits_when_not_inflight(
) {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let mut deps = node_deps_for_shared(&fx, &shared);

    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    shared.registry.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    {
        let mut streams = shared.agent_streams.lock();
        let env = PeerEnvelopeV2::new(
            "s-gd-1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(streams.accept_authenticated(peer_a, &env, true), Some(true));
    }

    let local_events = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let le = local_events.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e.payload()) {
            if v["direction"] == "local_exec" && v["frame"]["type"] == "grant_sync" {
                le.lock().push(v);
            }
        }
    });

    let conn_epoch = shared.write_receipts.current_epoch(peer_a);
    let dev_epochs = shared.grants.device_epochs_for(peer_a);
    let (pending1, _) = shared
        .grants
        .create_pending_bound(
            peer_a,
            &pane.tab_id,
            &pane.agent_id,
            &pane.generation,
            "req-gd-1",
            "cmd-gd-1".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("cmd-gd-1".into()),
                key: None,
                submit: false,
            }),
            dev_epochs,
            "s-gd-1".into(),
            conn_epoch,
        )
        .unwrap();

    let gate = HookGate::new();
    deps.before_acquire_write_domain_hook = Some(gate.pause_hook());
    let executor = BoundedPeerExecutor::default();
    let binding = super::node::RpcStreamBinding {
        stream_id: "s-gd-1".into(),
        conn_epoch,
        grant_device_epochs: dev_epochs,
    };

    // 1. 首笔 Decision 进入执行器并暂停在 before_acquire_write_domain_hook（此时 grant 已 in_flight）
    let decision1 = PeerGrantSync {
        grant_id: pending1.grant_id.clone(),
        pane_id: pane.tab_id.clone(),
        agent_id: pane.agent_id.clone(),
        generation: pane.generation.clone(),
        action: PeerGrantAction::Decision { approved: true },
    };
    super::node::dispatch_grant_decision_bound(
        fx.app.handle().clone(),
        &executor,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        decision1.clone(),
        Some(binding.clone()),
    );
    gate.wait_entered().await;
    assert_eq!(executor.inflight_global(), 1);

    // 2. 占满 peer_a 剩余执行槽位，再投递重复 Decision：因 grant 已 in_flight，严禁返回 WriteFailed(Busy)！
    let mut held_permits = Vec::new();
    for _ in 1..MAX_INFLIGHT_PER_DEVICE {
        held_permits.push(executor.try_acquire(peer_a).unwrap());
    }
    assert!(executor.try_acquire(peer_a).is_err());

    let _ = sender.drain();
    local_events.lock().clear();
    super::node::dispatch_grant_decision_bound(
        fx.app.handle().clone(),
        &executor,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        decision1.clone(),
        Some(binding.clone()),
    );
    assert!(
        sender.drain().is_empty(),
        "已有 in_flight 决策时，执行池满的重复 Decision 绝不可发送伪 Busy"
    );
    assert!(
        local_events.lock().is_empty(),
        "已有 in_flight 决策时，严禁向本地 UI 发伪 write_failed(busy)"
    );
    assert!(shared.grants.get_pending(&pending1.grant_id).is_some());

    // 3. 放行首笔决策：正常完成 PTY 写入并下发权威终局 ApprovedAndExecuted
    gate.release();
    let resolved1 = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((_, PeerFrameV2::GrantSync(gs))) = sender.drain().into_iter().find(
                |(_, f)| matches!(f, PeerFrameV2::GrantSync(g) if g.grant_id == pending1.grant_id),
            ) {
                break gs;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        resolved1.action,
        PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted)
    ));
    assert_eq!(pane.written.lock().as_slice(), b"cmd-gd-1");

    // 4. 正向基线（同一夹具）：若 grant 尚未 in_flight 且执行池已满，remove_pending_if_matching 返回 true，
    //    立即移除 pending、零 PTY 写入，并发送 WriteFailed(Busy)！
    let extra_permit = executor.try_acquire(peer_a).unwrap();
    assert!(executor.try_acquire(peer_a).is_err());
    let dev_epochs2 = shared.grants.device_epochs_for(peer_a);
    let (pending2, _) = shared
        .grants
        .create_pending_bound(
            peer_a,
            &pane.tab_id,
            &pane.agent_id,
            &pane.generation,
            "req-gd-2",
            "cmd-gd-2".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("cmd-gd-2".into()),
                key: None,
                submit: false,
            }),
            dev_epochs2,
            "s-gd-1".into(),
            conn_epoch,
        )
        .unwrap();
    let _ = sender.drain();
    local_events.lock().clear();
    super::node::dispatch_grant_decision_bound(
        fx.app.handle().clone(),
        &executor,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        PeerGrantSync {
            grant_id: pending2.grant_id.clone(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            action: PeerGrantAction::Decision { approved: true },
        },
        Some(binding),
    );
    assert!(shared.grants.get_pending(&pending2.grant_id).is_none());
    let busy_sent = sender.drain();
    assert!(busy_sent.iter().any(|(_, f)| matches!(
        f,
        PeerFrameV2::GrantSync(gs)
            if gs.grant_id == pending2.grant_id
                && matches!(
                    gs.action,
                    PeerGrantAction::Resolved(PeerGrantResolution::WriteFailed {
                        code: PeerErrorCode::Busy
                    })
                )
    )));
    assert!(local_events.lock().iter().any(|v| {
        v["frame"]["grant_id"] == pending2.grant_id
            && v["frame"]["status"] == "write_failed"
            && v["frame"]["code"] == "busy"
    }));
    assert_eq!(pane.written.lock().as_slice(), b"cmd-gd-1");
    drop(extra_permit);
    drop(held_permits);
}

#[tokio::test]
async fn round3_finding8_evicted_device_teardown_blocks_old_rpc_and_requires_fresh_challenge_ack() {
    let fx = peer_fixture();
    let shared = PeerShared {
        agent_streams: Arc::new(FastMutex::new(
            kaya_core::remote::peer_event_stream::PeerEventStreams::with_device_limit(2),
        )),
        ..Default::default()
    };
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_d = "01ARZ3NDEKTSV4RRFFQ69G5FAD";
    let peer_e = "01ARZ3NDEKTSV4RRFFQ69G5FAE";
    let peer_f = "01ARZ3NDEKTSV4RRFFQ69G5FAF";
    let deps = node_deps_for_shared(&fx, &shared);

    let ui_frames = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let uf = ui_frames.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e.payload()) {
            uf.lock().push(v);
        }
    });
    let mut origin_rx = shared.subscribe_grant_resolved();

    let (_p_tx, p_rx) = broadcast::channel::<PresenceFrame>(8);
    let (_s_tx, s_rx) = watch::channel(TransportStatus::Online);
    let (_sh_tx, sh_rx) = watch::channel(false);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: peer_self.into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "Self".into(),
        shared: shared.clone(),
        sender: sender.clone(),
        node_deps: deps,
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx: p_rx,
        status_rx: s_rx,
        was_online: true,
        shutdown: sh_rx,
        replay_sink: None,
        #[cfg(test)]
        before_control_hello_hook: None,
        #[cfg(test)]
        before_control_replay_hook: None,
    };

    let mk = |dev: &str, stream: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some(dev.into()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(stream, seq, frame)).unwrap(),
    };

    // 1. 设备 D 建立 s1，注入远端 Agent 投影、B 端 pending grant 与 A 端起源台账
    assert!(
        pump.handle_app_frame(&mk(
            peer_d,
            "s1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Device-D".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            })
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            peer_d,
            "s1",
            2,
            PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                pane_id: "pane-d1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                event_kind: PeerAgentEventKind::Waiting,
                access_mode: PeerAccessMode::Control,
                excerpt: Some("wait".into()),
                cwd: None,
                project: None,
                repo_key: None,
                git_branch: None,
                instance_number: None,
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    assert_eq!(shared.remote_agents.list(Some(peer_d)).len(), 1);
    let d_epochs = shared.grants.device_epochs_for(peer_d);
    let d_conn_epoch_before = shared.write_receipts.current_epoch(peer_d);
    let (d_pending, _) = shared
        .grants
        .create_pending_checked(
            peer_d,
            "pane-d1",
            "claude-code",
            "10:1",
            "req-d1",
            "cmd".into(),
            None,
            d_epochs,
            shared.grants.pane_epoch_for("pane-d1"),
            Some("s1".into()),
            Some(d_conn_epoch_before),
        )
        .unwrap();
    shared.grant_origins.lock().insert(
        (peer_d.into(), "orig-d1".into()),
        super::bridge::TrackedRemoteGrantOrigin {
            grant_id: "orig-d1".into(),
            device_id: peer_d.into(),
            pane_id: "pane-d1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::TodoDock {
                todo_id: "todo-d1".into(),
            },
            queue_on_grant: true,
            created_at: std::time::Instant::now(),
            expires_at: std::time::Instant::now() + super::bridge::ORIGIN_TTL,
        },
    );

    // 两个新设备 E、F 连入，淘汰容量上限为 2 的 D
    for (dev, sid, name) in [(peer_e, "se-1", "Device-E"), (peer_f, "sf-1", "Device-F")] {
        assert!(
            pump.handle_app_frame(&mk(
                dev,
                sid,
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: name.into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                })
            ))
            .await
        );
    }
    pump.drain_control_workers().await;

    // 断言 D 已被完整清理（offline、远端 Agent 移除、pending 撤消、epoch 推进、origin 结算、合成 bye 发射）
    assert!(shared.registry.get(peer_d).is_some_and(|p| !p.online));
    assert!(shared.remote_agents.list(Some(peer_d)).is_empty());
    assert!(shared.grants.get_pending(&d_pending.grant_id).is_none());
    assert!(shared.write_receipts.current_epoch(peer_d) > d_conn_epoch_before);
    assert!(shared.grant_origins.lock().is_empty());
    let origin_notice = origin_rx.try_recv().unwrap();
    assert_eq!(origin_notice.payload.grant_id, "orig-d1");
    assert_eq!(
        origin_notice.payload.resolution,
        PeerGrantResolution::WriteFailed {
            code: PeerErrorCode::Ambiguous
        }
    );
    assert!(ui_frames.lock().iter().any(|v| {
        v["from_device_id"] == peer_d
            && v["frame"]["type"] == "bye"
            && v["frame"]["synthetic_presence"] == true
    }));
    assert!(!shared
        .agent_streams
        .lock()
        .matches_open_stream(peer_d, "s1"));

    // 2. D 携带旧流 s1 的 ReadRequest 被拒绝（matches_open_stream 为 false）
    let _ = sender.drain();
    assert!(
        pump.handle_app_frame(&mk(
            peer_d,
            "s1",
            3,
            PeerFrameV2::ReadRequest(PeerReadRequest {
                request_id: "r-evicted".into(),
                pane_id: "pane-d1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                op: PeerReadOp::Screen,
                tail_kb: None,
                strict_scrub: true,
            })
        ))
        .await
    );
    tokio::task::yield_now().await;
    assert!(!sender.drain().iter().any(|(_, f)| matches!(
        f,
        PeerFrameV2::ReadReply(r) if r.request_id == "r-evicted" && matches!(r.result, PeerReadResult::Ok { .. })
    )));

    // 3. 无 fresh_ack 重放旧 Hello(s1) 绝不建流（同/低 seq 丢弃；高 seq 仅发 challenge 不开门）
    assert!(
        pump.handle_app_frame(&mk(
            peer_d,
            "s1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Device-D".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    assert!(!shared
        .agent_streams
        .lock()
        .matches_open_stream(peer_d, "s1"));
    assert!(shared.registry.get(peer_d).is_some_and(|p| !p.online));

    // 4. 合法重连 Hello(s2, seq=1) -> 收到 challenge_nonce -> 回填 ack_nonce -> 干净建流 s2
    let _ = sender.drain();
    assert!(
        pump.handle_app_frame(&mk(
            peer_d,
            "s2",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Device-D".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    let challenge = sender
        .drain()
        .into_iter()
        .find_map(|(dev, f)| match f {
            PeerFrameV2::Hello(h) if dev == peer_d => h.challenge_nonce,
            _ => None,
        })
        .expect("evicted 设备重连必须收到 challenge_nonce");
    assert!(!shared
        .agent_streams
        .lock()
        .matches_open_stream(peer_d, "s2"));

    assert!(
        pump.handle_app_frame(&mk(
            peer_d,
            "s2",
            2,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Device-D".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: Some(challenge),
            })
        ))
        .await
    );
    pump.drain_control_workers().await;
    assert!(shared
        .agent_streams
        .lock()
        .matches_open_stream(peer_d, "s2"));
    assert!(shared.registry.get(peer_d).is_some_and(|p| p.online));
}

#[cfg(unix)]
#[tokio::test]
async fn round3_finding9a_terminal_grant_outbox_recovers_without_rewrite_and_drops_when_stale() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let sender_dyn: Arc<dyn PeerSender> = sender.clone();
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let deps = node_deps_for_shared(&fx, &shared);

    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    shared.registry.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    {
        let mut streams = shared.agent_streams.lock();
        let env = PeerEnvelopeV2::new(
            "s-out-1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(streams.accept_authenticated(peer_a, &env, true), Some(true));
    }

    // 1. B 端 PTY 写入成功后 GrantSync::Resolved 发送受背压失败 -> 进入 outbox，恢复后补发且绝不重放 PTY 写入
    let conn_epoch = shared.write_receipts.current_epoch(peer_a);
    let dev_epochs = shared.grants.device_epochs_for(peer_a);
    let (pending, _) = shared
        .grants
        .create_pending_bound(
            peer_a,
            &pane.tab_id,
            &pane.agent_id,
            &pane.generation,
            "req-out-1",
            "once-only".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("once-only".into()),
                key: None,
                submit: false,
            }),
            dev_epochs,
            "s-out-1".into(),
            conn_epoch,
        )
        .unwrap();

    sender.set_fail_try_send(Some("queue_full"));
    super::grants::respond_on_executor_bound(
        Some(fx.app.handle().clone()),
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        Some(peer_a),
        &pending.grant_id,
        &pane.tab_id,
        &pane.agent_id,
        &pane.generation,
        true,
        Some("s-out-1"),
    )
    .await
    .unwrap();
    assert_eq!(pane.written.lock().as_slice(), b"once-only");
    assert_eq!(shared.grants.outbox_len(), 1);
    assert!(sender.drain().is_empty());

    // 恢复发送能力后自动退避或 flush 立即送达终局帧，且 PTY 写入仍只有 1 次
    sender.set_fail_try_send(None);
    shared
        .grants
        .flush_terminal_grant_outbox(&sender_dyn, &deps);
    let delivered = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::GrantSync(gs))) = sender.drain().into_iter().find(
                |(_, f)| matches!(f, PeerFrameV2::GrantSync(g) if g.grant_id == pending.grant_id),
            ) {
                break gs;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        delivered.action,
        PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted)
    ));
    assert_eq!(shared.grants.outbox_len(), 0);
    assert_eq!(pane.written.lock().as_slice(), b"once-only");

    // 2. 若在 retry 送达前对端切换流 / 推进 conn_epoch，陈旧 outbox 条目必须立即丢弃，绝不投递到新流
    let (pending2, _) = shared
        .grants
        .create_pending_bound(
            peer_a,
            &pane.tab_id,
            &pane.agent_id,
            &pane.generation,
            "req-out-2",
            "stale-out".into(),
            None,
            shared.grants.device_epochs_for(peer_a),
            "s-out-1".into(),
            conn_epoch,
        )
        .unwrap();
    sender.set_fail_try_send(Some("queue_full"));
    super::grants::respond_on_executor_bound(
        Some(fx.app.handle().clone()),
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        Some(peer_a),
        &pending2.grant_id,
        &pane.tab_id,
        &pane.agent_id,
        &pane.generation,
        false,
        Some("s-out-1"),
    )
    .await
    .unwrap();
    assert_eq!(shared.grants.outbox_len(), 1);

    // 切换到新流 s-out-2 并推进 conn_epoch
    {
        let mut streams = shared.agent_streams.lock();
        let env2 = PeerEnvelopeV2::new(
            "s-out-2",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(
            streams.accept_authenticated(peer_a, &env2, true),
            Some(true)
        );
        shared.write_receipts.bump_device_epoch(peer_a);
    }
    sender.set_fail_try_send(None);
    let _ = sender.drain();
    shared
        .grants
        .flush_terminal_grant_outbox(&sender_dyn, &deps);
    assert_eq!(shared.grants.outbox_len(), 0);
    assert!(
        !sender.drain().iter().any(|(_, f)| matches!(
            f,
            PeerFrameV2::GrantSync(gs) if gs.grant_id == pending2.grant_id
        )),
        "换流后旧会话终局 GrantSync 绝不可被补发到新流"
    );
}

#[tokio::test]
async fn round3_finding9b_origin_ledger_ttl_expiry_capacity_reject_and_race_eviction() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    shared.install_grant_resolved_emitter(fx.app.handle());
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let mut rx = shared.subscribe_grant_resolved();
    let emitted_events = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let ee = emitted_events.clone();
    fx.app.listen(PEER_GRANT_RESOLVED_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e.payload()) {
            ee.lock().push(v);
        }
    });

    shared.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    shared.remote_agents.apply_event(
        peer_b,
        "B",
        &PeerAgentEventV2 {
            pane_id: "tab-9b".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("ready".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let target = shared.remote_agents.list(Some(peer_b)).remove(0);
    let bridge = Arc::new(super::bridge::PeerBridge::with_paid_gate(
        peer_a.into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    ));

    // 1. TTL 过期起源绝不静默丢弃：queue_on_grant=true -> WriteFailed(Ambiguous)，false -> Expired
    let expired_at = std::time::Instant::now();
    shared.grant_origins.lock().insert(
        (peer_b.into(), "g-ttl-q".into()),
        super::bridge::TrackedRemoteGrantOrigin {
            grant_id: "g-ttl-q".into(),
            device_id: peer_b.into(),
            pane_id: "tab-9b".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::TodoDock {
                todo_id: "todo-ttl".into(),
            },
            queue_on_grant: true,
            created_at: expired_at,
            expires_at: expired_at,
        },
    );
    shared.grant_origins.lock().insert(
        (peer_b.into(), "g-ttl-nq".into()),
        super::bridge::TrackedRemoteGrantOrigin {
            grant_id: "g-ttl-nq".into(),
            device_id: peer_b.into(),
            pane_id: "tab-9b".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::Desktop {
                conversation_id: "c-ttl".into(),
            },
            queue_on_grant: false,
            created_at: expired_at,
            expires_at: expired_at,
        },
    );
    let _ = sender.drain();
    let fut_ok = tokio::spawn({
        let bridge = bridge.clone();
        let target = target.clone();
        async move {
            bridge
                .write_input(
                    &target,
                    RemoteWriteInput {
                        text: Some("hi".into()),
                        key: None,
                        submit: false,
                        queue_on_grant: true,
                        origin: RemoteGrantOrigin::TodoDock {
                            todo_id: "todo-fresh".into(),
                        },
                    },
                )
                .await
        }
    });
    let req_id_ok = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::WriteRequest(req))) = sender
                .drain()
                .into_iter()
                .find(|(_, f)| matches!(f, PeerFrameV2::WriteRequest(_)))
            {
                break req.request_id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut ttl_notices = HashMap::new();
    while let Ok(n) = rx.try_recv() {
        ttl_notices.insert(n.payload.grant_id.clone(), n.payload.resolution.clone());
    }
    assert_eq!(
        ttl_notices.get("g-ttl-q"),
        Some(&PeerGrantResolution::WriteFailed {
            code: PeerErrorCode::Ambiguous
        })
    );
    assert_eq!(
        ttl_notices.get("g-ttl-nq"),
        Some(&PeerGrantResolution::Expired)
    );
    assert!(emitted_events
        .lock()
        .iter()
        .any(|v| v["grant_id"] == "g-ttl-q" && v["resolution"]["code"] == "ambiguous"));
    assert!(shared.pending_requests.resolve_write(
        peer_b,
        &req_id_ok,
        PeerWriteResult::NeedGrant {
            grant_id: "g-fresh-1".into(),
            preview: "hi".into(),
        },
    ));
    assert!(matches!(
        fut_ok.await.unwrap().unwrap(),
        RemoteWriteOutcome::NeedGrant { .. }
    ));

    // 2. 台账满载（256 条活跃）时，新 write_input 立即拒绝（Busy）且零发帧、零淘汰现有起源
    emitted_events.lock().clear();
    let _ = sender.drain();
    {
        let mut origins = shared.grant_origins.lock();
        origins.clear();
        let now = std::time::Instant::now();
        for i in 0..super::bridge::ORIGIN_LEDGER_LIMIT {
            let gid = format!("g-cap-{i:03}");
            origins.insert(
                (peer_b.into(), gid.clone()),
                super::bridge::TrackedRemoteGrantOrigin {
                    grant_id: gid,
                    device_id: peer_b.into(),
                    pane_id: "tab-9b".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    origin: RemoteGrantOrigin::TodoDock {
                        todo_id: format!("t-{i}"),
                    },
                    queue_on_grant: true,
                    created_at: now + Duration::from_millis(i as u64),
                    expires_at: now + super::bridge::ORIGIN_TTL + Duration::from_millis(i as u64),
                },
            );
        }
    }
    let reject = bridge
        .write_input(
            &target,
            RemoteWriteInput {
                text: Some("blocked".into()),
                key: None,
                submit: false,
                queue_on_grant: true,
                origin: RemoteGrantOrigin::TodoDock {
                    todo_id: "todo-blocked".into(),
                },
            },
        )
        .await;
    assert_eq!(reject.unwrap_err(), PeerErrorCode::Busy);
    assert!(sender.drain().is_empty());
    assert_eq!(
        shared.grant_origins.lock().len(),
        super::bridge::ORIGIN_LEDGER_LIMIT
    );

    // 3. 发帧前预留槽位防并发竞态：240 条活跃起源 + 16 笔并发在途 write_input 占满 256 上限后，
    //    第 257 笔直接被拒（Busy）且零发帧、零淘汰活跃起源；在途 16 笔收到 NeedGrant 后 1:1 晋升无一淘汰。
    shared.grant_origins.lock().clear();
    let _ = sender.drain();
    let inflight_n = 16usize;
    let seed_n = super::bridge::ORIGIN_LEDGER_LIMIT - inflight_n;
    {
        let mut origins = shared.grant_origins.lock();
        let now = std::time::Instant::now();
        for i in 0..seed_n {
            let gid = format!("g-race-{i:03}");
            origins.insert(
                (peer_b.into(), gid.clone()),
                super::bridge::TrackedRemoteGrantOrigin {
                    grant_id: gid,
                    device_id: peer_b.into(),
                    pane_id: "tab-9b".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    origin: RemoteGrantOrigin::TodoDock {
                        todo_id: format!("t-race-{i}"),
                    },
                    queue_on_grant: true,
                    created_at: now + Duration::from_millis(i as u64),
                    expires_at: now + super::bridge::ORIGIN_TTL + Duration::from_millis(i as u64),
                },
            );
        }
    }
    let mut race_futs = Vec::with_capacity(inflight_n);
    for i in 0..inflight_n {
        let bridge = bridge.clone();
        let target = target.clone();
        race_futs.push(tokio::spawn(async move {
            bridge
                .write_input(
                    &target,
                    RemoteWriteInput {
                        text: Some(format!("race-{i}")),
                        key: None,
                        submit: false,
                        queue_on_grant: true,
                        origin: RemoteGrantOrigin::TodoDock {
                            todo_id: format!("todo-race-{i}"),
                        },
                    },
                )
                .await
        }));
    }
    let mut req_ids = Vec::with_capacity(inflight_n);
    tokio::time::timeout(Duration::from_secs(3), async {
        while req_ids.len() < inflight_n {
            for (_, frame) in sender.drain() {
                if let PeerFrameV2::WriteRequest(req) = frame {
                    req_ids.push(req.request_id);
                }
            }
            if req_ids.len() < inflight_n {
                tokio::task::yield_now().await;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(shared.grant_origins.lock().reservations.len(), inflight_n);
    // 第 257 笔（超出 origins + reservations = 256）必须立即被拒且零发帧、零淘汰活跃起源
    let overflow = bridge
        .write_input(
            &target,
            RemoteWriteInput {
                text: Some("overflow".into()),
                key: None,
                submit: false,
                queue_on_grant: true,
                origin: RemoteGrantOrigin::TodoDock {
                    todo_id: "todo-overflow".into(),
                },
            },
        )
        .await;
    assert_eq!(overflow.unwrap_err(), PeerErrorCode::Busy);
    assert!(sender.drain().is_empty());
    assert!(rx.try_recv().is_err(), "预留拒绝绝不淘汰任何活跃起源");

    for (idx, req_id) in req_ids.into_iter().enumerate() {
        assert!(shared.pending_requests.resolve_write(
            peer_b,
            &req_id,
            PeerWriteResult::NeedGrant {
                grant_id: format!("g-race-winner-{idx:02}"),
                preview: "race".into(),
            },
        ));
    }
    for fut in race_futs {
        assert!(matches!(
            fut.await.unwrap().unwrap(),
            RemoteWriteOutcome::NeedGrant { .. }
        ));
    }
    assert_eq!(
        shared.grant_origins.lock().len(),
        super::bridge::ORIGIN_LEDGER_LIMIT
    );
    assert!(shared.grant_origins.lock().reservations.is_empty());
    assert!(shared
        .grant_origins
        .lock()
        .contains_key(peer_b, "g-race-000"));
    assert!(shared
        .grant_origins
        .lock()
        .contains_key(peer_b, "g-race-winner-00"));
    assert!(rx.try_recv().is_err(), "1:1 预留晋升后零活跃起源被淘汰");
}

#[tokio::test]
async fn round3_finding10_control_pool_coalescing_split_recovery_and_backpressure_retry() {
    use kaya_core::agents::state_registry::apply_payload;

    struct LocalPauseGate {
        entered: std::sync::atomic::AtomicBool,
        entered_notify: tokio::sync::Notify,
        released: std::sync::Mutex<bool>,
        released_cv: std::sync::Condvar,
    }
    impl LocalPauseGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: std::sync::atomic::AtomicBool::new(false),
                entered_notify: tokio::sync::Notify::new(),
                released: std::sync::Mutex::new(false),
                released_cv: std::sync::Condvar::new(),
            })
        }
        fn pause_hook(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
            let g = self.clone();
            Arc::new(move || {
                g.entered.store(true, std::sync::atomic::Ordering::SeqCst);
                g.entered_notify.notify_waiters();
                let mut guard = g.released.lock().unwrap();
                while !*guard {
                    guard = g.released_cv.wait(guard).unwrap();
                }
            })
        }
        async fn wait_entered(&self) {
            let notified = self.entered_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.entered.load(std::sync::atomic::Ordering::SeqCst) {
                notified.await;
            }
        }
        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.released_cv.notify_all();
        }
    }

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_c = "01ARZ3NDEKTSV4RRFFQ69G5FAC";

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    {
        let mut map = llm.agent_state_registry.lock();
        apply_payload(
            &mut map,
            &TuiInteractionPayload {
                kind: "idle",
                tab_id: "pane-c10".into(),
                agent_id: "claude-code".into(),
                excerpt: "ready".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
    }
    reconcile_observed_instance(
        &llm.agent_state_registry,
        "pane-c10",
        "claude-code",
        Some("10:1"),
    );
    let mut cfg = access_cfg_for(peer_b, PeerAccessMode::Observe, vec![]);
    cfg.devices.insert(
        peer_c.into(),
        PeerDevicePolicy {
            device_name: "C".into(),
            mode: PeerAccessMode::Observe,
            agents: vec![],
        },
    );
    save_peer_access(&peer_access_dir_for(&fx.home), &cfg).unwrap();

    let (_status_tx, status_rx) = watch::channel(TransportStatus::Online);
    struct DummyT(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for DummyT {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(
            &self,
            _: kaya_core::remote::protocol::AppFrame,
        ) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<kaya_core::remote::protocol::AppFrame> {
            broadcast::channel(4).1
        }
        fn subscribe_presence(
            &self,
        ) -> broadcast::Receiver<kaya_core::remote::protocol::PresenceFrame> {
            broadcast::channel(4).1
        }
    }
    let transport: Arc<dyn kaya_core::remote::transport::RemoteTransport> =
        Arc::new(DummyT(status_rx));
    let mut assembled = super::assemble_with_sender(
        fx.app.handle(),
        sender.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Mac-Self",
    );

    // 1. 控制池完全饱和（4 replay + 4 hello）-> 合并排队；仅释放 hello 槽位时先发 Hello 并保留 replay-only 意图；
    //    随后释放 replay 槽位才补齐 AgentEvent（绝不丢弃、绝不永久降级）
    let mut replay_permits = Vec::new();
    let mut hello_permits = Vec::new();
    for _ in 0..super::events::MAX_CONTROL_INFLIGHT_PER_DEVICE {
        let (rp, is_rep) = assembled
            .pump
            .control_workers
            .try_acquire_for_test(peer_b, true)
            .unwrap();
        assert!(is_rep);
        replay_permits.push(rp);
    }
    for _ in 0..super::events::MAX_CONTROL_INFLIGHT_PER_DEVICE {
        let (hp, is_rep) = assembled
            .pump
            .control_workers
            .try_acquire_for_test(peer_b, false)
            .unwrap();
        assert!(!is_rep);
        hello_permits.push(hp);
    }
    assembled.pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: peer_b.into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "B".into(),
            app_version: "3.3.6".into(),
        }),
    });
    assert_eq!(assembled.pump.control_workers.pending_len(), 1);
    assert!(sender.drain().is_empty());

    // 释放 hello 槽位（仍占住全部 replay 槽位）-> Hello 发出，且 pending 中仍保留 replay 意图
    drop(hello_permits);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if sender
                .drain()
                .iter()
                .any(|(d, f)| d == peer_b && matches!(f, PeerFrameV2::Hello(_)))
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(assembled.pump.control_workers.pending_len(), 1);

    // 释放 replay 槽位 -> 自动驱动待决 replay 并发出 AgentEvent
    drop(replay_permits);
    assembled.pump.drain_control_workers().await;
    assert_eq!(assembled.pump.control_workers.pending_len(), 0);
    assert!(sender.drain().iter().any(|(d, f)| d == peer_b
        && matches!(f, PeerFrameV2::AgentEvent(ev) if ev.pane_id == "pane-c10")));

    // 2. 出站背压导致 Hello 发送失败 -> 自动退避重试，恢复后同时送达 Hello 与 AgentEvent
    sender.set_fail_try_send(Some("queue_full"));
    assembled.pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: peer_c.into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "C".into(),
            app_version: "3.3.6".into(),
        }),
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if assembled.pump.control_workers.pending_len() > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    sender.set_fail_try_send(None);
    assembled.pump.drain_control_workers().await;
    let recovered_c = sender.drain();
    assert!(recovered_c
        .iter()
        .any(|(d, f)| d == peer_c && matches!(f, PeerFrameV2::Hello(_))));
    assert!(recovered_c.iter().any(|(d, f)| d == peer_c
        && matches!(f, PeerFrameV2::AgentEvent(ev) if ev.pane_id == "pane-c10")));

    // 3. Hello 成功但 replay_to_peer_with_check 因背压返回 false -> 仅补发 replay（不重复发 Hello），
    //    并在断连/epoch 变更时立即中止重试（零冗余帧）
    let sender_hook = sender.clone();
    let replay_gate = LocalPauseGate::new();
    assembled.pump.before_control_replay_hook = Some(replay_gate.pause_hook());
    let _ = sender.drain();
    // 经新流 Hello 触发一次 Hello + Replay，Replay 暂停在 hook 前注入发送失败
    assert!(
        assembled
            .pump
            .handle_app_frame(&AppFrame {
                v: PROTOCOL_VERSION,
                from_device_id: Some(peer_c.into()),
                target_device_id: None,
                from_client_id: None,
                payload: encode_peer_envelope(&PeerEnvelopeV2::new(
                    "sc-10",
                    1,
                    PeerFrameV2::Hello(PeerHelloV2 {
                        device_name: "C".into(),
                        protocol_v: PEER_PROTOCOL_VERSION,
                        challenge_nonce: None,
                        ack_nonce: None,
                    }),
                ))
                .unwrap(),
            })
            .await
    );
    replay_gate.wait_entered().await;
    // 此时 Hello 已成功发出，清掉记录后注入背压再放行 Replay
    let first_hello_count = sender
        .drain()
        .into_iter()
        .filter(|(d, f)| d == peer_c && matches!(f, PeerFrameV2::Hello(_)))
        .count();
    assert_eq!(first_hello_count, 1);
    assembled.pump.before_control_replay_hook = None;
    sender_hook.set_fail_try_send(Some("queue_full"));
    replay_gate.release();

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if assembled.pump.control_workers.pending_len() > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    sender_hook.set_fail_try_send(None);
    assembled.pump.drain_control_workers().await;
    let replay_only_recovered = sender.drain();
    assert!(
        !replay_only_recovered
            .iter()
            .any(|(d, f)| d == peer_c && matches!(f, PeerFrameV2::Hello(_))),
        "replay-only 背压恢复不应重复补发冗余 Hello: {replay_only_recovered:?}"
    );
    assert!(replay_only_recovered.iter().any(|(d, f)| d == peer_c
        && matches!(f, PeerFrameV2::AgentEvent(ev) if ev.pane_id == "pane-c10")));

    // 4. 背压重试途中对端离线：立即取消并清空 pending，恢复发送器后零发帧
    sender.set_fail_try_send(Some("queue_full"));
    let peer_d = "01ARZ3NDEKTSV4RRFFQ69G5FAD";
    assembled.pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: peer_d.into(),
        online: true,
        meta: None,
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if assembled.pump.control_workers.pending_len() > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assembled.pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: peer_d.into(),
        online: false,
        meta: None,
    });
    assert_eq!(assembled.pump.control_workers.pending_len(), 0);
    sender.set_fail_try_send(None);
    assembled.pump.drain_control_workers().await;
    assert!(
        !sender.drain().iter().any(|(d, _)| d == peer_d),
        "离线后取消的背压重试绝不得发帧"
    );

    // 5. 同设备同/新 epoch 合并：pool 饱和期间先入旧 epoch 意图，再推高 epoch 意图 -> 仅执行新 epoch，旧意图不覆盖或发送
    let mut r_permits = Vec::new();
    let mut h_permits = Vec::new();
    for _ in 0..super::events::MAX_CONTROL_INFLIGHT_PER_DEVICE {
        r_permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(peer_b, true)
                .unwrap()
                .0,
        );
        h_permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(peer_b, false)
                .unwrap()
                .0,
        );
    }
    // epoch N: presence offline -> online
    assembled.pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: peer_b.into(),
        online: false,
        meta: None,
    });
    assembled.pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: peer_b.into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "B".into(),
            app_version: "3.3.6".into(),
        }),
    });
    // 在队列饱和时又发生新 Hello（含 challenge_nonce）-> 同 epoch 合并保留 ack_nonce 与 replay
    assert!(
        assembled
            .pump
            .handle_app_frame(&AppFrame {
                v: PROTOCOL_VERSION,
                from_device_id: Some(peer_b.into()),
                target_device_id: None,
                from_client_id: None,
                payload: encode_peer_envelope(&PeerEnvelopeV2::new(
                    "sb-coalesce",
                    1,
                    PeerFrameV2::Hello(PeerHelloV2 {
                        device_name: "B".into(),
                        protocol_v: PEER_PROTOCOL_VERSION,
                        challenge_nonce: Some("nonce-coalesce".into()),
                        ack_nonce: None,
                    }),
                ))
                .unwrap(),
            })
            .await
    );
    assert_eq!(assembled.pump.control_workers.pending_len(), 1);
    let _ = sender.drain();
    drop(h_permits);
    drop(r_permits);
    assembled.pump.drain_control_workers().await;
    let coalesced = sender.drain();
    assert!(coalesced.iter().any(|(d, f)| d == peer_b
        && matches!(f, PeerFrameV2::Hello(h) if h.ack_nonce.as_deref() == Some("nonce-coalesce"))));
    assert!(coalesced.iter().any(|(d, f)| d == peer_b
        && matches!(f, PeerFrameV2::AgentEvent(ev) if ev.pane_id == "pane-c10")));
}

#[tokio::test]
async fn round3_finding9a_outbox_reconcile_busy_and_status_online_flush() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let sender_dyn: Arc<dyn PeerSender> = sender.clone();
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let deps = node_deps_for_shared(&fx, &shared);

    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    shared.registry.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    {
        let mut streams = shared.agent_streams.lock();
        let env = PeerEnvelopeV2::new(
            "s-rec-1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(streams.accept_authenticated(peer_a, &env, true), Some(true));
    }

    let conn_epoch = shared.write_receipts.current_epoch(peer_a);
    let dev_epochs = shared.grants.device_epochs_for(peer_a);
    let (pending_busy, _) = shared
        .grants
        .create_pending_bound(
            peer_a,
            "pane-nb",
            "claude-code",
            "10:1",
            "req-busy-out",
            "cmd".into(),
            None,
            dev_epochs,
            "s-rec-1".into(),
            conn_epoch,
        )
        .unwrap();

    // 1. dispatch_grant_decision_bound 槽满回 Busy 时发送失败 -> 进 outbox，传输恢复上线时由 handle_status_change 冲刷送达
    let exec = BoundedPeerExecutor::default();
    let mut held = Vec::new();
    for _ in 0..MAX_INFLIGHT_PER_DEVICE {
        held.push(exec.try_acquire(peer_a).unwrap());
    }
    sender.set_fail_try_send(Some("queue_full"));
    super::node::dispatch_grant_decision_bound(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        PeerGrantSync {
            grant_id: pending_busy.grant_id.clone(),
            pane_id: "pane-nb".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Decision { approved: true },
        },
        Some(super::node::RpcStreamBinding {
            stream_id: "s-rec-1".into(),
            conn_epoch,
            grant_device_epochs: dev_epochs,
        }),
    );
    assert_eq!(shared.grants.outbox_len(), 1);
    drop(held);

    // 模拟 PeerPump status 从 Offline -> Online（注意 offline 会清空显示，此处先直接构建 was_online=false 的 pump 测 Online 触发冲刷）
    let (_p_tx, p_rx) = broadcast::channel::<PresenceFrame>(8);
    let (_s_tx, s_rx) = watch::channel(TransportStatus::Offline {
        reason: "test".into(),
    });
    let (_sh_tx, sh_rx) = watch::channel(false);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: peer_self.into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "Self".into(),
        shared: shared.clone(),
        sender: sender.clone(),
        node_deps: deps.clone(),
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx: p_rx,
        status_rx: s_rx,
        was_online: false,
        shutdown: sh_rx,
        replay_sink: None,
        #[cfg(test)]
        before_control_hello_hook: None,
        #[cfg(test)]
        before_control_replay_hook: None,
    };
    sender.set_fail_try_send(None);
    pump.handle_status_change(&TransportStatus::Online);
    assert_eq!(shared.grants.outbox_len(), 0);
    assert!(sender.drain().iter().any(|(_, f)| matches!(
        f,
        PeerFrameV2::GrantSync(gs)
            if gs.grant_id == pending_busy.grant_id
                && matches!(
                    gs.action,
                    PeerGrantAction::Resolved(PeerGrantResolution::WriteFailed {
                        code: PeerErrorCode::Busy
                    })
                )
    )));
    pump.drain_control_workers().await;

    // 2. reconcile_grants_with_access_ctx 广播 Expired 遇到背压 -> 进 outbox，恢复后补发
    let (pending_exp, _) = shared
        .grants
        .create_pending_bound(
            peer_a,
            "pane-nb",
            "claude-code",
            "10:1",
            "req-exp-out",
            "cmd2".into(),
            None,
            shared.grants.device_epochs_for(peer_a),
            "s-rec-1".into(),
            conn_epoch,
        )
        .unwrap();
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();
    sender.set_fail_try_send(Some("queue_full"));
    let outbox_ctx = super::grants::TerminalGrantOutboxCtx::from_shared(&shared);
    super::grants::reconcile_grants_with_access_ctx(
        Some(fx.app.handle()),
        Some(&sender_dyn),
        &shared.grants,
        Some(&outbox_ctx),
        &deps.access_dir,
    );
    assert_eq!(shared.grants.outbox_len(), 1);
    sender.set_fail_try_send(None);
    shared
        .grants
        .flush_terminal_grant_outbox(&sender_dyn, &deps);
    assert_eq!(shared.grants.outbox_len(), 0);
    assert!(sender.drain().iter().any(|(_, f)| matches!(
        f,
        PeerFrameV2::GrantSync(gs)
            if gs.grant_id == pending_exp.grant_id
                && matches!(gs.action, PeerGrantAction::Resolved(PeerGrantResolution::Expired))
    )));
}

#[tokio::test]
async fn round3_p1_removed_bindings_order_stays_bounded_across_revoke_and_take_cycles() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let sender_dyn: Arc<dyn PeerSender> = sender.clone();
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let limit = super::grants::RemoteGrantManager::recent_removed_bindings_limit();
    let total_cycles = limit + 128;

    shared.registry.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    {
        let mut streams = shared.agent_streams.lock();
        let env = PeerEnvelopeV2::new(
            "s-bound-1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(streams.accept_authenticated(peer_a, &env, true), Some(true));
    }

    // 1. >512 次 revoke + broadcast_expired_pending_with_outbox(take_removed_binding)：order 与 map 均同步清理并保持为 0
    let outbox_ctx = super::grants::TerminalGrantOutboxCtx::from_shared(&shared);
    for i in 0..total_cycles {
        let pane_id = format!("pane-cycle-{i}");
        let dev_epochs = shared.grants.device_epochs_for(peer_a);
        let pane_epoch = shared.grants.pane_epoch_for(&pane_id);
        let conn_epoch = shared.write_receipts.current_epoch(peer_a);
        let (_item, _) = shared
            .grants
            .create_pending_checked(
                peer_a,
                &pane_id,
                "claude-code",
                "10:1",
                &format!("req-cycle-{i}"),
                "cmd".into(),
                None,
                dev_epochs,
                pane_epoch,
                Some("s-bound-1".into()),
                Some(conn_epoch),
            )
            .unwrap();
        let revoked = shared.grants.revoke_tab(&pane_id, Some("10:1"));
        assert_eq!(revoked.len(), 1);
        super::grants::broadcast_expired_pending_with_outbox(
            Some(fx.app.handle()),
            Some(&sender_dyn),
            Some(&shared.grants),
            Some(&outbox_ctx),
            revoked,
        );
        let (map_len, order_len) = shared.grants.removed_bindings_counts();
        assert!(map_len <= limit && order_len <= limit);
    }
    assert_eq!(shared.grants.removed_bindings_counts(), (0, 0));

    // 2. 不消费直接累计 >512 次撤消：map 与 order 均严格受限为 RECENT_REMOVED_BINDINGS_LIMIT
    for i in 0..total_cycles {
        let pane_id = format!("pane-unconsumed-{i}");
        let dev_epochs = shared.grants.device_epochs_for(peer_a);
        let pane_epoch = shared.grants.pane_epoch_for(&pane_id);
        let conn_epoch = shared.write_receipts.current_epoch(peer_a);
        let _ = shared
            .grants
            .create_pending_checked(
                peer_a,
                &pane_id,
                "claude-code",
                "10:1",
                &format!("req-unc-{i}"),
                "cmd".into(),
                None,
                dev_epochs,
                pane_epoch,
                Some("s-bound-1".into()),
                Some(conn_epoch),
            )
            .unwrap();
        let _ = shared.grants.revoke_tab(&pane_id, Some("10:1"));
    }
    assert_eq!(shared.grants.removed_bindings_counts(), (limit, limit));
}

#[tokio::test]
async fn round3_p2_final_retry_exhaustion_preserves_concurrent_fresh_same_epoch_intent() {
    use kaya_core::agents::state_registry::apply_payload;

    struct LocalPauseGate {
        entered: std::sync::atomic::AtomicBool,
        entered_notify: tokio::sync::Notify,
        released: std::sync::Mutex<bool>,
        released_cv: std::sync::Condvar,
    }
    impl LocalPauseGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: std::sync::atomic::AtomicBool::new(false),
                entered_notify: tokio::sync::Notify::new(),
                released: std::sync::Mutex::new(false),
                released_cv: std::sync::Condvar::new(),
            })
        }
        fn pause_hook(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
            let g = self.clone();
            Arc::new(move || {
                g.entered.store(true, std::sync::atomic::Ordering::SeqCst);
                g.entered_notify.notify_waiters();
                let mut guard = g.released.lock().unwrap();
                while !*guard {
                    guard = g.released_cv.wait(guard).unwrap();
                }
            })
        }
        async fn wait_entered(&self) {
            let notified = self.entered_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.entered.load(std::sync::atomic::Ordering::SeqCst) {
                notified.await;
            }
        }
        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.released_cv.notify_all();
        }
    }

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_c = "01ARZ3NDEKTSV4RRFFQ69G5FAC";

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    {
        let mut map = llm.agent_state_registry.lock();
        apply_payload(
            &mut map,
            &TuiInteractionPayload {
                kind: "idle",
                tab_id: "pane-p2".into(),
                agent_id: "claude-code".into(),
                excerpt: "ready".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
    }
    reconcile_observed_instance(
        &llm.agent_state_registry,
        "pane-p2",
        "claude-code",
        Some("10:1"),
    );
    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &access_cfg_for(peer_b, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();

    let (_status_tx, status_rx) = watch::channel(TransportStatus::Online);
    struct DummyT(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for DummyT {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(
            &self,
            _: kaya_core::remote::protocol::AppFrame,
        ) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<kaya_core::remote::protocol::AppFrame> {
            broadcast::channel(4).1
        }
        fn subscribe_presence(
            &self,
        ) -> broadcast::Receiver<kaya_core::remote::protocol::PresenceFrame> {
            broadcast::channel(4).1
        }
    }
    let transport: Arc<dyn kaya_core::remote::transport::RemoteTransport> =
        Arc::new(DummyT(status_rx));
    let mut assembled = super::assemble_with_sender(
        fx.app.handle(),
        sender.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Mac-Self",
    );

    // 1. 构造已处于最终重试代次（MAX_CONTROL_RETRY_ATTEMPTS）的 worker 暂停在 gate1，期间注入并发新同 epoch 意图
    shared.registry.mark_online(peer_b, Some("B"));
    let conn_epoch = shared.write_receipts.current_epoch(peer_b);
    let gate1 = LocalPauseGate::new();
    let gate2 = LocalPauseGate::new();
    assembled.pump.before_control_hello_hook = Some(gate1.pause_hook());
    sender.set_fail_try_send(Some("queue_full"));

    assert!(assembled
        .pump
        .control_workers
        .spawn_final_retry_hello_for_test(&assembled.pump, peer_b, conn_epoch, None));
    gate1.wait_entered().await;

    // 占满 peer_b 剩余 hello 与 replay 槽位，使新同 epoch 意图落入 pending（in_backoff = false, retry_count = 0）
    let mut h_permits = Vec::new();
    for _ in 1..super::events::MAX_CONTROL_INFLIGHT_PER_DEVICE {
        h_permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(peer_b, false)
                .unwrap()
                .0,
        );
    }
    let mut r_permits = Vec::new();
    for _ in 0..super::events::MAX_CONTROL_INFLIGHT_PER_DEVICE {
        r_permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(peer_b, true)
                .unwrap()
                .0,
        );
    }

    assembled.pump.before_control_hello_hook = Some(gate2.pause_hook());
    assert!(
        assembled
            .pump
            .handle_app_frame(&AppFrame {
                v: PROTOCOL_VERSION,
                from_device_id: Some(peer_b.into()),
                target_device_id: None,
                from_client_id: None,
                payload: encode_peer_envelope(&PeerEnvelopeV2::new(
                    "sb-fresh",
                    1,
                    PeerFrameV2::Hello(PeerHelloV2 {
                        device_name: "B".into(),
                        protocol_v: PEER_PROTOCOL_VERSION,
                        challenge_nonce: Some("fresh-after-exhaustion".into()),
                        ack_nonce: None,
                    }),
                ))
                .unwrap(),
            })
            .await
    );
    assert_eq!(assembled.pump.control_workers.pending_len(), 1);

    // 放行最终重试 worker：发送失败并耗尽重试上限，绝不可驱逐并发写入的新同 epoch 意图！
    gate1.release();
    tokio::time::timeout(Duration::from_secs(3), gate2.wait_entered())
        .await
        .expect("并发同 epoch 新意图不得被耗尽清理驱逐，必须接管槽位执行");

    // 放行并恢复发送：新同 epoch 意图成功送达 Hello 与 AgentEvent
    assembled.pump.before_control_hello_hook = None;
    sender.set_fail_try_send(None);
    gate2.release();
    drop(h_permits);
    drop(r_permits);
    assembled.pump.drain_control_workers().await;

    let sent_b = sender.drain();
    assert!(sent_b.iter().any(|(d, f)| d == peer_b
        && matches!(f, PeerFrameV2::Hello(h) if h.ack_nonce.as_deref() == Some("fresh-after-exhaustion"))));
    assert!(sent_b
        .iter()
        .any(|(d, f)| d == peer_b
            && matches!(f, PeerFrameV2::AgentEvent(ev) if ev.pane_id == "pane-p2")));

    // 2. 负向/清理基线：若 pending 中仅存在退避态意图（非并发 fresh），最终重试耗尽应正常清理
    sender.set_fail_try_send(Some("queue_full"));
    assembled.pump.handle_presence(&PresenceFrame {
        v: 1,
        device_id: peer_c.into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "C".into(),
            app_version: "3.3.6".into(),
        }),
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if assembled.pump.control_workers.pending_len() > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let gate3 = LocalPauseGate::new();
    assembled.pump.before_control_hello_hook = Some(gate3.pause_hook());
    let epoch_c = shared.write_receipts.current_epoch(peer_c);
    assert!(assembled
        .pump
        .control_workers
        .spawn_final_retry_hello_for_test(&assembled.pump, peer_c, epoch_c, None));
    gate3.wait_entered().await;
    assembled.pump.before_control_hello_hook = None;
    gate3.release();
    assembled.pump.drain_control_workers().await;
    assert_eq!(assembled.pump.control_workers.pending_len(), 0);
}

// ─── PR #223 Review #6144001908 Batch 4 回归测试 ─────────────────────────────

#[cfg(unix)]
#[tokio::test]
async fn pr223_fix2_cross_process_peer_access_stamp_blocks_queued_read_pending_write_and_commit() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let deps = node_deps_for_shared(&fx, &shared);
    shared.registry.mark_online(peer_a, Some("A"));
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();

    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"secret-screen-line\n> ",
    );
    let epoch_before = deps.access_epoch.load(std::sync::atomic::Ordering::SeqCst);

    // (a) 排队中的 ReadReply：跨进程 save_peer_access 撤权（不递增本进程 deps.access_epoch）
    //     -> make_nonblocking_live_guard 必须经无锁 peer_access_stamp_matches 立即返回 false！
    let exec = BoundedPeerExecutor::default();
    dispatch_read_request(
        &exec,
        sender.clone(),
        deps.clone(),
        peer_a.into(),
        PeerReadRequest {
            request_id: "r-xproc-1".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerReadOp::Screen,
            tail_kb: Some(4),
            strict_scrub: true,
        },
    );
    let guard = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, _, g)) = sender.drain_guards().into_iter().next() {
                break g;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(guard(), "撤权前排队 ReadReply 守卫必须放行");
    // 模拟另一进程直接 save_peer_access 降级为 Off（绝不触碰 deps.access_epoch）
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Off, vec![]),
    )
    .unwrap();
    assert_eq!(
        deps.access_epoch.load(std::sync::atomic::Ordering::SeqCst),
        epoch_before
    );
    assert!(
        !guard(),
        "跨进程 save_peer_access 撤权后（零本进程 access_epoch 递增），排队 ReadReply 守卫必须立即返回 false"
    );

    // (b) create_pending_checked 之前：暂停在 before_create_pending_hook 期间跨进程撤权 -> AccessDenied 且零 pending
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    let gate_pending = HookGate::new();
    let mut deps_pending = deps.clone();
    deps_pending.before_create_pending_hook = Some(gate_pending.pause_hook());
    let _ = sender.drain();
    dispatch_write_request(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps_pending,
        peer_a.into(),
        PeerWriteRequest {
            request_id: "w-xproc-pending".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("ls".into()),
                key: None,
                submit: false,
                queue_on_grant: true,
                require_existing_grant: false,
            },
        },
    );
    gate_pending.wait_entered().await;
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();
    assert_eq!(
        deps.access_epoch.load(std::sync::atomic::Ordering::SeqCst),
        epoch_before
    );
    gate_pending.release();
    let pending_reply = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::WriteReply(rep))) = sender.drain().into_iter().find(
                |(_, f)| matches!(f, PeerFrameV2::WriteReply(r) if r.request_id == "w-xproc-pending"),
            ) {
                break rep;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        pending_reply.result,
        PeerWriteResult::Err {
            code: PeerErrorCode::AccessDenied
        }
    );
    assert_eq!(shared.grants.pending_count(), 0);

    // (c) 紧邻 write_all 线性化临界区前：跨进程撤权（零本进程 access_epoch 递增）
    //     -> AccessDenied、零 PTY 写入、不隔离域、不污染 write_dedup！
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    shared
        .grants
        .grant(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation);
    let gate_lin = HookGate::new();
    let mut deps_lin = deps.clone();
    deps_lin.before_write_linearize_hook = Some(gate_lin.pause_hook());
    let exec_lin = tokio::task::spawn_blocking({
        let deps_lin = deps_lin.clone();
        let grants = shared.grants.clone();
        let tab_id = pane.tab_id.clone();
        let agent_id = pane.agent_id.clone();
        let generation = pane.generation.clone();
        move || {
            super::node::execute_input_sync(
                &deps_lin,
                &grants,
                peer_a,
                &tab_id,
                &agent_id,
                &generation,
                kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                    text: Some("never-land".into()),
                    key: None,
                    submit: false,
                },
                true,
            )
        }
    });
    gate_lin.wait_entered().await;
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();
    assert_eq!(
        deps.access_epoch.load(std::sync::atomic::Ordering::SeqCst),
        epoch_before
    );
    gate_lin.release();
    let lin_res = tokio::time::timeout(Duration::from_secs(3), exec_lin)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lin_res.unwrap_err(), PeerErrorCode::AccessDenied);
    assert!(pane.written.lock().is_empty(), "线性化拒绝不得写入任何字节");
    let (domain, _, _, _) = deps.writers.write_domain(&pane.tab_id).unwrap();
    assert!(!domain.is_quarantined(), "写前线性化拒绝不得隔离域");
    assert!(
        deps.write_dedup
            .lock()
            .unwrap()
            .get(&(pane.tab_id.clone(), format!("peer:{peer_a}")))
            .is_none(),
        "写前被拒的输入绝不可提前污染 write_dedup"
    );

    // (d) commit_pending_with_stream_check 最终锁内：在 check() 期间跨进程撤权（不碰 access_epoch）
    //     -> commit 返回 AlreadyRevoked 且不落授权！
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    shared.grants.clear();
    let (p_commit, _) = shared
        .grants
        .create_pending(
            peer_a,
            &pane.tab_id,
            &pane.agent_id,
            &pane.generation,
            "req-xproc-commit",
            "ok".into(),
            None,
        )
        .unwrap();
    let lease_commit = shared
        .grants
        .begin_pending_decision(
            &p_commit.grant_id,
            Some(peer_a),
            &pane.tab_id,
            &pane.agent_id,
            &pane.generation,
        )
        .unwrap()
        .expect("lease_commit");
    let access_dir_for_check = deps.access_dir.clone();
    let outcome = shared
        .grants
        .commit_pending_with_stream_check(&deps, &lease_commit, move || {
            // 在外层 check() 执行期间发生跨进程 save_peer_access 降级（未触发本进程 access_epoch）
            save_peer_access(
                &access_dir_for_check,
                &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
            )
            .unwrap();
            true
        });
    assert_eq!(
        outcome,
        super::grants::CommitPendingOutcome::AlreadyRevoked,
        "commit 最终锁内的 peer_access_stamp_matches 必须捕获 check() 期间的跨进程撤权"
    );
    assert!(!shared
        .grants
        .is_granted(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation));
}

#[cfg(unix)]
#[tokio::test]
async fn pr223_fix3_post_write_commit_quarantines_before_releasing_domain_and_remote_respects_user_fifo(
) {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let mut deps = node_deps_for_shared(&fx, &shared);
    shared.registry.mark_online(peer_a, Some("A"));
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();

    // (a) 队列写（submit: false）写入正文后，在 before_commit_grant_hook 暂停期间：
    //     1) 排队一张本地用户 Enter 票等待 PaneWriteDomain；
    //     2) 撤权使 commit 失败；
    //     -> respond_on_executor 返回 WriteFailed(Ambiguous) 且在释放 PaneWriteGuard 前已先触发隔离，
    //        排队的本地用户 Enter 立即被拒（零 `\r` 字节落入 PTY）！
    let pane1 = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    let (domain1, writer1, _, _) = deps.writers.write_domain(&pane1.tab_id).unwrap();
    let (p1, _) = shared
        .grants
        .create_pending(
            peer_a,
            &pane1.tab_id,
            &pane1.agent_id,
            &pane1.generation,
            "req-fix3-a",
            "rm -rf /tmp/foo".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("rm -rf /tmp/foo".into()),
                key: None,
                submit: false,
            }),
        )
        .unwrap();
    let gate = HookGate::new();
    deps.before_commit_grant_hook = Some(gate.pause_hook());
    let exec_fut = tokio::spawn({
        let app = fx.app.handle().clone();
        let sender = sender.clone();
        let grants = shared.grants.clone();
        let deps = deps.clone();
        let tab_id = pane1.tab_id.clone();
        let agent_id = pane1.agent_id.clone();
        let generation = pane1.generation.clone();
        let grant_id = p1.grant_id.clone();
        async move {
            respond_on_executor(
                Some(app),
                sender,
                grants,
                deps,
                Some(peer_a),
                &grant_id,
                &tab_id,
                &agent_id,
                &generation,
                true,
            )
            .await
        }
    });
    gate.wait_entered().await;
    assert_eq!(pane1.written.lock().as_slice(), b"rm -rf /tmp/foo");

    // 排入本地用户 Enter 票并在阻塞线程等待获取写域
    let mut enter_ticket = domain1.enqueue_user(1, false).expect("enqueue user enter");
    let enter_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let enter_started_bg = enter_started.clone();
    let enter_task = tokio::task::spawn_blocking(move || {
        enter_started_bg.store(true, std::sync::atomic::Ordering::SeqCst);
        let acq = enter_ticket.acquire_until(std::time::Instant::now() + Duration::from_secs(3));
        match acq {
            Ok(_g) => {
                let _ = enter_ticket.write_until(
                    &writer1,
                    b"\r",
                    std::time::Instant::now() + Duration::from_secs(1),
                    "agent",
                );
                enter_ticket.finish(true);
                true
            }
            Err(_) => {
                enter_ticket.finish_rejected_without_quarantine();
                false
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !enter_started.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    })
    .await
    .unwrap();
    assert!(
        !enter_task.is_finished(),
        "commit 尚未结束前 PaneWriteGuard 必须持续持有，阻止用户 Enter 抢先落盘"
    );

    // 撤权并放行 commit hook
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();
    let _ = shared.grants.revoke_device(peer_a);
    gate.release();

    tokio::time::timeout(Duration::from_secs(5), exec_fut)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let enter_wrote = tokio::time::timeout(Duration::from_secs(5), enter_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !enter_wrote,
        "commit 失败必须在释放 PaneWriteGuard 前隔离域，排队的本地用户 Enter 绝不可写入"
    );
    assert!(
        domain1.is_quarantined(),
        "commit 失败后 PaneWriteDomain 必须处于 quarantined 状态"
    );
    assert_eq!(
        pane1.written.lock().as_slice(),
        b"rm -rf /tmp/foo",
        "PTY 中严禁出现任何排队用户 Enter(\\r) 字节"
    );
    assert!(!shared
        .grants
        .is_granted(peer_a, &pane1.tab_id, &pane1.agent_id, &pane1.generation));
    assert!(
        sender.drain().into_iter().any(|(_, f)| matches!(
            f,
            PeerFrameV2::GrantSync(gs)
                if gs.grant_id == p1.grant_id
                    && matches!(
                        gs.action,
                        PeerGrantAction::Resolved(PeerGrantResolution::WriteFailed {
                            code: PeerErrorCode::Ambiguous
                        })
                    )
        )),
        "commit 失败必须发出 WriteFailed(Ambiguous)"
    );

    // (b) 正常远端写 vs 已登记活跃 UserInputTicket：远端写必须等待在先登记的全部用户 FIFO 票完成，
    //     绝不可插队到用户正文与用户 Enter 之间！
    let pane2 = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    deps.before_commit_grant_hook = None;
    shared
        .grants
        .grant(peer_a, &pane2.tab_id, &pane2.agent_id, &pane2.generation);
    let (domain2, writer2, _, _) = deps.writers.write_domain(&pane2.tab_id).unwrap();

    // 先登记两张顺序用户票：t1("user") 和 t2("\r")
    let mut t1 = domain2.enqueue_user(4, false).expect("t1");
    let mut t2 = domain2.enqueue_user(1, false).expect("t2");
    let g1 = t1
        .acquire_until(std::time::Instant::now() + Duration::from_secs(2))
        .expect("acquire t1");

    let remote_task = tokio::task::spawn_blocking({
        let deps = deps.clone();
        let grants = shared.grants.clone();
        let tab_id = pane2.tab_id.clone();
        let agent_id = pane2.agent_id.clone();
        let generation = pane2.generation.clone();
        move || {
            super::node::execute_input_sync(
                &deps,
                &grants,
                peer_a,
                &tab_id,
                &agent_id,
                &generation,
                kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                    text: Some("remote".into()),
                    key: None,
                    submit: false,
                },
                true,
            )
        }
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!remote_task.is_finished());

    // 完成 t1（写 "user" 并释放 g1），此时 t2("\r") 仍登记在用户 FIFO 中（尚未 acquire）
    domain2.write_blocking(&writer2, b"user").unwrap();
    drop(g1);
    t1.finish(true);
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !remote_task.is_finished(),
        "t2 仍在用户 FIFO 队列中，远端写绝不可越过 t2 插队"
    );
    assert_eq!(pane2.written.lock().as_slice(), b"user");

    // 完成 t2（写 "\r" 并 finish），随后远端写才可进入并写 "remote"
    let g2 = t2
        .acquire_until(std::time::Instant::now() + Duration::from_secs(2))
        .expect("acquire t2");
    domain2.write_blocking(&writer2, b"\r").unwrap();
    drop(g2);
    t2.finish(true);

    tokio::time::timeout(Duration::from_secs(5), remote_task)
        .await
        .unwrap()
        .unwrap()
        .expect("远端写在全部在先用户票完成后正常执行");
    assert_eq!(
        pane2.written.lock().as_slice(),
        b"user\rremote",
        "远端写必须严格排在已登记用户正文与用户 Enter 之后"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn pr223_fix4_write_reply_need_grant_followed_immediately_by_bye_or_resolved_before_wakeup() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    shared.install_grant_resolved_emitter(fx.app.handle());
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let deps = node_deps_for_shared(&fx, &shared);

    let (_p_tx, p_rx) = broadcast::channel::<PresenceFrame>(8);
    let (_s_tx, s_rx) = watch::channel(TransportStatus::Online);
    let (_sh_tx, sh_rx) = watch::channel(false);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: peer_a.into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "A".into(),
        shared: shared.clone(),
        sender: sender.clone(),
        node_deps: deps,
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx: p_rx,
        status_rx: s_rx,
        was_online: true,
        shutdown: sh_rx,
        replay_sink: None,
        #[cfg(test)]
        before_control_hello_hook: None,
        #[cfg(test)]
        before_control_replay_hook: None,
    };
    let mk_b = |sid: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some(peer_b.into()),
        target_device_id: Some(peer_a.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(sid, seq, frame)).unwrap(),
    };
    let bridge = Arc::new(super::bridge::PeerBridge::with_paid_gate(
        peer_a.into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    ));

    // (a) 分别验证 queue_on_grant=true (-> Ambiguous) 与 false (-> StaleInstance)：
    //     WriteReply(NeedGrant) 在 PeerPump 上紧随 Bye 到达，且两帧均在 bridge.rs:298 唤醒前处理完毕！
    for (idx, (queue_on_grant, expected_err)) in [
        (true, PeerErrorCode::Ambiguous),
        (false, PeerErrorCode::StaleInstance),
    ]
    .into_iter()
    .enumerate()
    {
        let sid = format!("sb-fix4-{idx}");
        let _ = sender.drain();
        assert!(
            pump.handle_app_frame(&mk_b(
                &sid,
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "B".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
        );
        pump.drain_control_workers().await;
        if let Some(challenge_nonce) = sender.drain().into_iter().find_map(|(_, f)| match f {
            PeerFrameV2::Hello(h) => h.challenge_nonce,
            _ => None,
        }) {
            assert!(
                pump.handle_app_frame(&mk_b(
                    &sid,
                    2,
                    PeerFrameV2::Hello(PeerHelloV2 {
                        device_name: "B".into(),
                        protocol_v: PEER_PROTOCOL_VERSION,
                        challenge_nonce: None,
                        ack_nonce: Some(challenge_nonce),
                    }),
                ))
                .await
            );
            pump.drain_control_workers().await;
        } else {
            assert_eq!(idx, 0, "切换新流必须下发 challenge_nonce");
        }
        shared.remote_agents.apply_event(
            peer_b,
            "B",
            &PeerAgentEventV2 {
                pane_id: "tab-fix4".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                event_kind: PeerAgentEventKind::Waiting,
                access_mode: PeerAccessMode::Control,
                excerpt: Some("ready".into()),
                cwd: None,
                project: None,
                repo_key: None,
                git_branch: None,
                instance_number: None,
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
            },
            1,
        );
        let target = shared.remote_agents.list(Some(peer_b)).remove(0);
        let _ = sender.drain();

        let write_fut = tokio::spawn({
            let bridge = bridge.clone();
            let target = target.clone();
            async move {
                bridge
                    .write_input(
                        &target,
                        RemoteWriteInput {
                            text: Some("hi".into()),
                            key: None,
                            submit: false,
                            queue_on_grant,
                            origin: RemoteGrantOrigin::TodoDock {
                                todo_id: format!("todo-fix4-{idx}"),
                            },
                        },
                    )
                    .await
            }
        });
        let req_id = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some((_, PeerFrameV2::WriteRequest(req))) = sender
                    .drain()
                    .into_iter()
                    .find(|(_, f)| matches!(f, PeerFrameV2::WriteRequest(_)))
                {
                    break req.request_id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        // 在同一 current_thread turn 连续同步处理 WriteReply(NeedGrant) 与 Bye，
        // 确保 write_fut 尚未获得调度前两者已顺序线性化！
        let gid = format!("g-fix4-bye-{idx}");
        assert!(
            pump.handle_app_frame(&mk_b(
                &sid,
                3,
                PeerFrameV2::WriteReply(PeerWriteReply {
                    request_id: req_id,
                    result: PeerWriteResult::NeedGrant {
                        grant_id: gid.clone(),
                        preview: "hi".into(),
                    },
                }),
            ))
            .await
        );
        assert!(
            pump.handle_app_frame(&mk_b(
                &sid,
                4,
                PeerFrameV2::Bye(kaya_core::remote::peer_protocol::PeerByeV2 {
                    reason: kaya_core::remote::peer_protocol::PeerByeReason::Shutdown,
                }),
            ))
            .await
        );

        let res = write_fut.await.unwrap();
        assert_eq!(
            res.unwrap_err(),
            expected_err,
            "NeedGrant 紧随 Bye 绝不可返回死 NeedGrant 卡，必须收敛为 {expected_err:?}"
        );
        let ledger = shared.grant_origins.lock();
        assert!(ledger.origins.is_empty(), "不得遗留任何孤儿起源");
        assert!(ledger.reservations.is_empty(), "不得遗留任何预留槽位");
        assert!(
            ledger.pending_wakeup_grants.is_empty(),
            "不得遗留 pending_wakeup 标记"
        );
    }

    // (b) WriteReply(NeedGrant) 紧随 GrantSync::Resolved(ApprovedAndExecuted) 在唤醒前到达
    //     -> write_input 直接返回 Ok，零死卡、零孤儿！
    let _ = sender.drain();
    assert!(
        pump.handle_app_frame(&mk_b(
            "sb-fix4-res",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .await
    );
    pump.drain_control_workers().await;
    let challenge_nonce = sender
        .drain()
        .into_iter()
        .find_map(|(_, f)| match f {
            PeerFrameV2::Hello(h) => h.challenge_nonce,
            _ => None,
        })
        .expect("重新握手必须下发 challenge_nonce");
    assert!(
        pump.handle_app_frame(&mk_b(
            "sb-fix4-res",
            2,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: Some(challenge_nonce),
            }),
        ))
        .await
    );
    pump.drain_control_workers().await;
    shared.remote_agents.apply_event(
        peer_b,
        "B",
        &PeerAgentEventV2 {
            pane_id: "tab-fix4".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("ready".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let target = shared.remote_agents.list(Some(peer_b)).remove(0);
    let _ = sender.drain();
    let write_fut = tokio::spawn({
        let bridge = bridge.clone();
        let target = target.clone();
        async move {
            bridge
                .write_input(
                    &target,
                    RemoteWriteInput {
                        text: Some("hi".into()),
                        key: None,
                        submit: false,
                        queue_on_grant: true,
                        origin: RemoteGrantOrigin::Feishu {
                            conversation_id: "feishu:oc_fix4".into(),
                            chat_id: "oc_fix4".into(),
                        },
                    },
                )
                .await
        }
    });
    let req_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::WriteRequest(req))) = sender
                .drain()
                .into_iter()
                .find(|(_, f)| matches!(f, PeerFrameV2::WriteRequest(_)))
            {
                break req.request_id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        pump.handle_app_frame(&mk_b(
            "sb-fix4-res",
            3,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: req_id,
                result: PeerWriteResult::NeedGrant {
                    grant_id: "g-fix4-settled".into(),
                    preview: "hi".into(),
                },
            }),
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk_b(
            "sb-fix4-res",
            4,
            PeerFrameV2::GrantSync(PeerGrantSync {
                grant_id: "g-fix4-settled".into(),
                pane_id: "tab-fix4".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                action: PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted),
            }),
        ))
        .await
    );
    assert!(matches!(
        write_fut.await.unwrap().unwrap(),
        RemoteWriteOutcome::Ok { .. }
    ));
    assert!(shared.grant_origins.lock().is_empty());
    assert!(shared.grant_origins.lock().reservations.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn pr223_fix5_write_receipt_cache_never_evicts_unexpired_completed_receipts() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let deps = node_deps_for_shared(&fx, &shared);
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    shared
        .grants
        .grant(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation);
    let exec = BoundedPeerExecutor::default();
    let conn_epoch = deps.write_receipts.current_epoch(peer_a);

    // 第 1 条真实写入执行并写入 Completed 回执
    super::node::dispatch_write_request_with_epoch(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        conn_epoch,
        PeerWriteRequest {
            request_id: "req-fix5-000".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("first".into()),
                key: None,
                submit: false,
                queue_on_grant: false,
                require_existing_grant: false,
            },
        },
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if sender.drain().iter().any(|(_, f)| {
                matches!(
                    f,
                    PeerFrameV2::WriteReply(r)
                        if r.request_id == "req-fix5-000"
                            && matches!(r.result, PeerWriteResult::Ok { .. })
                )
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(pane.written.lock().as_slice(), b"first");

    // 填满剩余 511 条未过期 Completed 回执（共 WRITE_RECEIPT_LIMIT = 512）
    for i in 1..super::node::WRITE_RECEIPT_LIMIT {
        deps.write_receipts.seed_completed_for_test(
            peer_a,
            conn_epoch,
            &format!("req-fix5-{i:03}"),
            PeerWriteResult::Ok {
                duplicate_warning: None,
            },
        );
    }

    // 第 513 条新 request_id 必须 fail-closed 返回 Busy 且零 PTY 执行，绝不淘汰未过期 Completed 回执！
    let _ = sender.drain();
    super::node::dispatch_write_request_with_epoch(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        conn_epoch,
        PeerWriteRequest {
            request_id: "req-fix5-overflow".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("overflow".into()),
                key: None,
                submit: false,
                queue_on_grant: false,
                require_existing_grant: false,
            },
        },
    );
    let overflow_rep = sender
        .drain()
        .into_iter()
        .find_map(|(_, f)| match f {
            PeerFrameV2::WriteReply(r) if r.request_id == "req-fix5-overflow" => Some(r),
            _ => None,
        })
        .expect("513th request must reply Busy synchronously");
    assert_eq!(
        overflow_rep.result,
        PeerWriteResult::Err {
            code: PeerErrorCode::Busy
        }
    );
    assert_eq!(pane.written.lock().as_slice(), b"first");

    // 重放第 1 条 req-fix5-000：必须直接命中未淘汰的缓存回执，绝不二次写 PTY！
    super::node::dispatch_write_request_with_epoch(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        conn_epoch,
        PeerWriteRequest {
            request_id: "req-fix5-000".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("first".into()),
                key: None,
                submit: false,
                queue_on_grant: false,
                require_existing_grant: false,
            },
        },
    );
    let replay_rep = sender
        .drain()
        .into_iter()
        .find_map(|(_, f)| match f {
            PeerFrameV2::WriteReply(r) if r.request_id == "req-fix5-000" => Some(r),
            _ => None,
        })
        .expect("replay of req-fix5-000 must hit cached Completed receipt");
    assert!(matches!(replay_rep.result, PeerWriteResult::Ok { .. }));
    assert_eq!(
        pane.written.lock().as_slice(),
        b"first",
        "重放未过期回执绝不可再次向 PTY 写入"
    );

    // 推进 device_epoch 后旧纪元 Completed 回执立即被清理，新纪元写入恢复可用
    let next_epoch = deps.write_receipts.bump_device_epoch(peer_a);
    super::node::dispatch_write_request_with_epoch(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        next_epoch,
        PeerWriteRequest {
            request_id: "req-fix5-new-epoch".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("second".into()),
                key: None,
                submit: false,
                queue_on_grant: false,
                require_existing_grant: false,
            },
        },
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if sender.drain().iter().any(|(_, f)| {
                matches!(
                    f,
                    PeerFrameV2::WriteReply(r)
                        if r.request_id == "req-fix5-new-epoch"
                            && matches!(r.result, PeerWriteResult::Ok { .. })
                )
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(pane.written.lock().as_slice(), b"firstsecond");
}

#[tokio::test]
async fn pr223_fix6_guarded_initial_send_wire_ack_retry_and_conservative_settlement() {
    use kaya_core::remote::peer_sender::PeerSendAck;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct AckScriptedSender {
        sent: FastMutex<Vec<(String, PeerFrameV2)>>,
        purged: FastMutex<Vec<(String, Option<String>)>>,
        scripted_acks: FastMutex<VecDeque<Result<Option<PeerSendAck>, String>>>,
    }

    impl AckScriptedSender {
        fn push_script(&self, item: Result<Option<PeerSendAck>, String>) {
            self.scripted_acks.lock().push_back(item);
        }
        fn drain(&self) -> Vec<(String, PeerFrameV2)> {
            std::mem::take(&mut *self.sent.lock())
        }
        fn drain_purged(&self) -> Vec<(String, Option<String>)> {
            std::mem::take(&mut *self.purged.lock())
        }
    }

    impl PeerSender for AckScriptedSender {
        fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
            self.sent.lock().push((target_device_id.to_owned(), frame));
        }

        fn send_to_checked_acked(
            &self,
            target_device_id: &str,
            frame: PeerFrameV2,
            guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
        ) -> Result<Option<PeerSendAck>, String> {
            if let Some(ref g) = guard {
                if !g() {
                    return Err("pre_send_guard_rejected".to_string());
                }
            }
            let next = self.scripted_acks.lock().pop_front().unwrap_or(Ok(None));
            match next {
                Ok(ack) => {
                    self.sent.lock().push((target_device_id.to_owned(), frame));
                    Ok(ack)
                }
                Err(e) => Err(e),
            }
        }

        fn purge_queued_for(&self, target_device_id: &str, pane_id: Option<&str>) {
            self.purged
                .lock()
                .push((target_device_id.to_owned(), pane_id.map(str::to_owned)));
        }
    }

    let shared = PeerShared::default();
    let sender = Arc::new(AckScriptedSender::default());
    let sender_dyn: Arc<dyn PeerSender> = sender.clone();
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let open_stream = |dev: &str, sid: &str| {
        shared.registry.upsert_hello(
            dev,
            &PeerHelloV2 {
                device_name: dev.into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            1,
        );
        let mut streams = shared.agent_streams.lock();
        let env = PeerEnvelopeV2::new(
            sid,
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: dev.into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(streams.accept_authenticated(dev, &env, true), Some(true));
    };
    open_stream(peer_a, "s-fix6-a");
    let ep_a = shared.write_receipts.current_epoch(peer_a);
    let ctx = super::grants::TerminalGrantOutboxCtx::from_shared(&shared);
    let mk_sync = |gid: &str| PeerGrantSync {
        grant_id: gid.into(),
        pane_id: "pane-6".into(),
        agent_id: "claude-code".into(),
        generation: "10:1".into(),
        action: PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted),
    };

    // (a) 首次发送必须经流/纪元守卫拦截：不匹配的 stream_id 或 conn_epoch 零发帧、零入 outbox
    shared.grants.send_or_queue_terminal_grant_resolution(
        &sender_dyn,
        &ctx,
        peer_a,
        mk_sync("g-mismatch-stream"),
        Some("s-wrong".into()),
        Some(ep_a),
    );
    shared.grants.send_or_queue_terminal_grant_resolution(
        &sender_dyn,
        &ctx,
        peer_a,
        mk_sync("g-mismatch-epoch"),
        Some("s-fix6-a".into()),
        Some(ep_a + 99),
    );
    assert!(sender.drain().is_empty());
    assert_eq!(shared.grants.outbox_len(), 0);

    // (b) 入队成功但 wire ack 失败 -> 条目留在 outbox，被在途 seq 去重保护，失败后自动重试至 wire ack Ok
    let (ack1_tx, ack1_rx) = tokio::sync::oneshot::channel();
    let (ack2_tx, ack2_rx) = tokio::sync::oneshot::channel();
    sender.push_script(Ok(Some(ack1_rx)));
    sender.push_script(Ok(Some(ack2_rx)));
    shared.grants.send_or_queue_terminal_grant_resolution(
        &sender_dyn,
        &ctx,
        peer_a,
        mk_sync("g-wire-ack"),
        Some("s-fix6-a".into()),
        Some(ep_a),
    );
    assert_eq!(shared.grants.outbox_len(), 1);
    assert_eq!(sender.drain().len(), 1);
    // ack 尚在途时手工 flush 必须跳过该条目（不重复发帧）
    shared
        .grants
        .flush_terminal_grant_outbox_with_ctx(&sender_dyn, &ctx);
    assert!(sender.drain().is_empty());

    // 第 1 次 wire 写失败 -> ack watcher 清理 in_flight_seq 并启动重试驱动
    let _ = ack1_tx.send(Err("ws write broken".into()));
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if sender.drain().iter().any(
                |(_, f)| matches!(f, PeerFrameV2::GrantSync(gs) if gs.grant_id == "g-wire-ack"),
            ) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // 第 2 次 wire 写成功 -> 条目从 outbox 移除
    let _ = ack2_tx.send(Ok(()));
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if shared.grants.outbox_len() == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // (c) 重试耗尽 -> 触发保守按设备结算（关流、标离线、推进 access_epoch & conn_epoch、撤销授权、purge 并补发 Bye）
    shared.grants.grant(peer_a, "pane-6", "claude-code", "10:1");
    let access_epoch_before = shared
        .access_epoch
        .load(std::sync::atomic::Ordering::SeqCst);
    for _ in 0..=super::grants::RemoteGrantManager::terminal_grant_max_attempts() {
        sender.push_script(Err("queue_full".into()));
    }
    shared.grants.send_or_queue_terminal_grant_resolution(
        &sender_dyn,
        &ctx,
        peer_a,
        mk_sync("g-exhaust"),
        Some("s-fix6-a".into()),
        Some(ep_a),
    );
    for _ in 0..super::grants::RemoteGrantManager::terminal_grant_max_attempts() {
        shared
            .grants
            .flush_terminal_grant_outbox_with_ctx(&sender_dyn, &ctx);
    }
    assert_eq!(shared.grants.outbox_len(), 0);
    assert!(!shared
        .grants
        .is_granted(peer_a, "pane-6", "claude-code", "10:1"));
    assert!(shared.agent_streams.lock().open_stream_id(peer_a).is_none());
    assert!(!shared.registry.get(peer_a).unwrap().online);
    assert!(shared.write_receipts.current_epoch(peer_a) > ep_a);
    assert!(
        shared
            .access_epoch
            .load(std::sync::atomic::Ordering::SeqCst)
            > access_epoch_before
    );
    assert!(sender
        .drain_purged()
        .iter()
        .any(|(d, p)| d == peer_a && p.is_none()));
    assert!(sender
        .drain()
        .iter()
        .any(|(d, f)| { d == peer_a && matches!(f, PeerFrameV2::Bye(_)) }));

    // (d) 容量满载淘汰仍有效条目 -> 先清无效条目，仍满时淘汰最旧有效条目并触发该设备的保守结算（Bye + 撤权 + 关流）
    open_stream(peer_a, "s-fix6-a2");
    open_stream(peer_b, "s-fix6-b");
    let ep_a2 = shared.write_receipts.current_epoch(peer_a);
    let ep_b = shared.write_receipts.current_epoch(peer_b);
    shared.grants.grant(peer_a, "pane-6", "claude-code", "10:1");
    let _ = sender.drain();
    // 第 1 条属于 peer_a（将成为最旧有效条目）
    sender.push_script(Err("queue_full".into()));
    shared.grants.send_or_queue_terminal_grant_resolution(
        &sender_dyn,
        &ctx,
        peer_a,
        mk_sync("g-cap-oldest-a"),
        Some("s-fix6-a2".into()),
        Some(ep_a2),
    );
    // 再塞入 MAX_TERMINAL_GRANT_OUTBOX - 1 条属于 peer_b 的有效条目（达上限 256）
    for i in 1..super::grants::MAX_TERMINAL_GRANT_OUTBOX {
        sender.push_script(Err("queue_full".into()));
        shared.grants.send_or_queue_terminal_grant_resolution(
            &sender_dyn,
            &ctx,
            peer_b,
            mk_sync(&format!("g-cap-b-{i:03}")),
            Some("s-fix6-b".into()),
            Some(ep_b),
        );
    }
    assert_eq!(
        shared.grants.outbox_len(),
        super::grants::MAX_TERMINAL_GRANT_OUTBOX
    );
    // 第 257 条入队 -> 淘汰 peer_a 的最旧有效条目并保守结算 peer_a（不误杀 peer_b）
    sender.push_script(Err("queue_full".into()));
    shared.grants.send_or_queue_terminal_grant_resolution(
        &sender_dyn,
        &ctx,
        peer_b,
        mk_sync("g-cap-b-overflow"),
        Some("s-fix6-b".into()),
        Some(ep_b),
    );
    assert!(!shared
        .grants
        .is_granted(peer_a, "pane-6", "claude-code", "10:1"));
    assert!(shared.agent_streams.lock().open_stream_id(peer_a).is_none());
    assert!(shared.registry.get(peer_b).unwrap().online);
    assert!(sender
        .drain()
        .iter()
        .any(|(d, f)| { d == peer_a && matches!(f, PeerFrameV2::Bye(_)) }));
}

#[tokio::test]
async fn pr223_fix14_incompatible_version_advances_projection_watermark_and_stamps_event() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_bad = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let deps = node_deps_for_shared(&fx, &shared);

    let (_p_tx, p_rx) = broadcast::channel::<PresenceFrame>(8);
    let (_s_tx, s_rx) = watch::channel(TransportStatus::Online);
    let (_sh_tx, sh_rx) = watch::channel(false);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: peer_self.into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "Self".into(),
        shared: shared.clone(),
        sender,
        node_deps: deps,
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx: p_rx,
        status_rx: s_rx,
        was_online: true,
        shutdown: sh_rx,
        replay_sink: None,
        #[cfg(test)]
        before_control_hello_hook: None,
        #[cfg(test)]
        before_control_replay_hook: None,
    };

    let received = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let rec = received.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e.payload()) {
            rec.lock().push(v);
        }
    });

    let snap_before = super::events::snapshot_entries(&shared, peer_self);
    let rev_before: u64 = snap_before[0].frame["projection_revision"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    assert!(
        pump.handle_app_frame(&AppFrame {
            v: PROTOCOL_VERSION,
            from_device_id: Some(peer_bad.into()),
            target_device_id: Some(peer_self.into()),
            from_client_id: None,
            payload: serde_json::json!({
                "kind": "peer",
                "v": 99,
                "stream_id": "s-future",
                "stream_seq": "1",
                "frame": { "type": "hello" }
            }),
        })
        .await
    );

    let snap_after = super::events::snapshot_entries(&shared, peer_self);
    let epoch_after = snap_after[0].frame["projection_epoch"]
        .as_str()
        .unwrap()
        .to_owned();
    let rev_after_str = snap_after[0].frame["projection_revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let rev_after: u64 = rev_after_str.parse().unwrap();
    assert!(
        rev_after > rev_before,
        "IncompatibleVersion 必须严格推进 projection_revision: before={rev_before}, after={rev_after}"
    );
    let ev = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(found) = received
                .lock()
                .iter()
                .find(|v| v["frame"]["type"] == "incompatible_version")
                .cloned()
            {
                break found;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(ev["frame"]["projection_epoch"], epoch_after);
    assert_eq!(ev["frame"]["projection_revision"], rev_after_str);
}

#[tokio::test]
async fn pr223_fix15_outbound_strict_scrub_on_peer_agent_write_and_bridge() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    shared.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    shared.remote_agents.apply_event(
        peer_b,
        "B",
        &PeerAgentEventV2 {
            pane_id: "tab-15".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("ready".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let target = shared.remote_agents.list(Some(peer_b)).remove(0);
    let bridge = Arc::new(super::bridge::PeerBridge::with_paid_gate(
        peer_a.into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    ));

    let raw_secret = "sk-proj-abcdefghijklmnopqrstuvwxyz1234567890";
    let raw_email = "alice.secret@example.com";
    let payload = format!("run with key {raw_secret} and contact {raw_email}");

    let fut = tokio::spawn({
        let bridge = bridge.clone();
        let target = target.clone();
        let payload = payload.clone();
        async move {
            bridge
                .write_input(
                    &target,
                    RemoteWriteInput {
                        text: Some(payload),
                        key: None,
                        submit: false,
                        queue_on_grant: false,
                        origin: RemoteGrantOrigin::Desktop {
                            conversation_id: "c15".into(),
                        },
                    },
                )
                .await
        }
    });
    let (req_id, wire_text) = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::WriteRequest(req))) = sender
                .drain()
                .into_iter()
                .find(|(_, f)| matches!(f, PeerFrameV2::WriteRequest(_)))
            {
                let text = match req.op {
                    PeerWriteOp::Input { text, .. } => text.unwrap_or_default(),
                    _ => String::new(),
                };
                break (req.request_id, text);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        !wire_text.contains(raw_secret) && !wire_text.contains(raw_email),
        "A 端 PeerBridge::write_input 必须做权威 Strict 脱敏，严禁明文离机: {wire_text}"
    );
    assert!(
        wire_text.contains("[REDACTED:"),
        "脱敏占位符必须生效: {wire_text}"
    );
    assert!(shared.pending_requests.resolve_write(
        peer_b,
        &req_id,
        PeerWriteResult::Ok {
            duplicate_warning: None,
        },
    ));
    assert!(matches!(
        fut.await.unwrap().unwrap(),
        RemoteWriteOutcome::Ok { .. }
    ));

    // 超过 PEER_WRITE_TEXT_MAX_BYTES（含脱敏后超限）直接返回 BadRequest 且零发帧
    let oversized = "a".repeat(kaya_core::remote::peer_protocol::PEER_WRITE_TEXT_MAX_BYTES + 1);
    let over_res = bridge
        .write_input(
            &target,
            RemoteWriteInput {
                text: Some(oversized.clone()),
                key: None,
                submit: false,
                queue_on_grant: false,
                origin: RemoteGrantOrigin::Desktop {
                    conversation_id: "c15-over".into(),
                },
            },
        )
        .await;
    assert_eq!(over_res.unwrap_err(), PeerErrorCode::BadRequest);
    assert!(sender.drain().is_empty());

    // peer_agent_write_inner 同样在长度校验前完成 Strict 脱敏（超限时直接返回 BadRequest）
    let remote = fx.app.state::<RemoteState>();
    let ipc_over = peer_agent_write_inner(
        fx.app.handle(),
        &remote,
        peer_b.into(),
        "tab-15".into(),
        "claude-code".into(),
        "10:1".into(),
        Some(oversized),
        None,
        false,
        false,
        RemoteGrantOrigin::Desktop {
            conversation_id: "c15-ipc".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        ipc_over,
        PeerWriteResult::Err {
            code: PeerErrorCode::BadRequest
        }
    );
}

#[tokio::test]
async fn pr223_fix16_read_inner_enforces_tail_kb_max_bytes_fail_closed() {
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    shared.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    shared.remote_agents.apply_event(
        peer_b,
        "B",
        &PeerAgentEventV2 {
            pane_id: "tab-16".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Idle,
            access_mode: PeerAccessMode::Observe,
            excerpt: Some("ready".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let target = shared.remote_agents.list(Some(peer_b)).remove(0);
    let bridge = Arc::new(super::bridge::PeerBridge::with_paid_gate(
        peer_a.into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    ));

    // (a) Screen(tail_kb = 2) 收到 3 KiB 超限回包 -> BadRequest
    let fut1 = tokio::spawn({
        let b = bridge.clone();
        let t = target.clone();
        async move { b.read_screen(&t, Some(2), false).await }
    });
    let req1 = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::ReadRequest(r))) = sender
                .drain()
                .into_iter()
                .find(|(_, f)| matches!(f, PeerFrameV2::ReadRequest(_)))
            {
                break r.request_id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(shared.pending_requests.resolve_read(
        peer_b,
        &req1,
        PeerReadResult::Ok {
            text: "x".repeat(3 * 1024),
            truncated: false,
            state: None,
        },
    ));
    assert_eq!(fut1.await.unwrap().unwrap_err(), PeerErrorCode::BadRequest);

    // (b) Screen(tail_kb = None, 默认 8 KiB) 收到 10 KiB 超限回包 -> BadRequest
    let fut2 = tokio::spawn({
        let b = bridge.clone();
        let t = target.clone();
        async move { b.read_screen(&t, None, false).await }
    });
    let req2 = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::ReadRequest(r))) = sender
                .drain()
                .into_iter()
                .find(|(_, f)| matches!(f, PeerFrameV2::ReadRequest(_)))
            {
                break r.request_id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(shared.pending_requests.resolve_read(
        peer_b,
        &req2,
        PeerReadResult::Ok {
            text: "y".repeat(10 * 1024),
            truncated: false,
            state: None,
        },
    ));
    assert_eq!(fut2.await.unwrap().unwrap_err(), PeerErrorCode::BadRequest);

    // (c) Report(tail_kb = 4) 收到 5 KiB 超限回包 -> BadRequest
    let fut3 = tokio::spawn({
        let b = bridge.clone();
        let t = target.clone();
        async move { b.read_report(&t, Some(4), false).await }
    });
    let req3 = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::ReadRequest(r))) = sender
                .drain()
                .into_iter()
                .find(|(_, f)| matches!(f, PeerFrameV2::ReadRequest(_)))
            {
                break r.request_id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(shared.pending_requests.resolve_read(
        peer_b,
        &req3,
        PeerReadResult::Ok {
            text: "z".repeat(5 * 1024),
            truncated: false,
            state: None,
        },
    ));
    assert_eq!(fut3.await.unwrap().unwrap_err(), PeerErrorCode::BadRequest);

    // (d) Screen(tail_kb = 2) 收到恰好 2 KiB 合法回包 -> Ok
    let fut4 = tokio::spawn({
        let b = bridge.clone();
        let t = target.clone();
        async move { b.read_screen(&t, Some(2), false).await }
    });
    let req4 = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::ReadRequest(r))) = sender
                .drain()
                .into_iter()
                .find(|(_, f)| matches!(f, PeerFrameV2::ReadRequest(_)))
            {
                break r.request_id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(shared.pending_requests.resolve_read(
        peer_b,
        &req4,
        PeerReadResult::Ok {
            text: "k".repeat(2 * 1024),
            truncated: false,
            state: None,
        },
    ));
    assert_eq!(fut4.await.unwrap().unwrap().text.len(), 2 * 1024);
}

#[cfg(unix)]
#[tokio::test]
async fn pr223_fix18_unsupported_channel_require_existing_grant_and_lookup_origin() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let deps = node_deps_for_shared(&fx, &shared);

    shared.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    shared.remote_agents.apply_event(
        peer_b,
        "B",
        &PeerAgentEventV2 {
            pane_id: "tab-18".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("ready".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let target = shared.remote_agents.list(Some(peer_b)).remove(0);
    let bridge = Arc::new(super::bridge::PeerBridge::with_paid_gate(
        peer_a.into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    ));

    // (a) A 端 UnsupportedChannel 必须在 wire 上置位 require_existing_grant = true
    let fut = tokio::spawn({
        let b = bridge.clone();
        let t = target.clone();
        async move {
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("hi".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: true,
                    origin: RemoteGrantOrigin::UnsupportedChannel,
                },
            )
            .await
        }
    });
    let (req_id, wire_req_existing) = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::WriteRequest(req))) = sender
                .drain()
                .into_iter()
                .find(|(_, f)| matches!(f, PeerFrameV2::WriteRequest(_)))
            {
                let flag = match req.op {
                    PeerWriteOp::Input {
                        require_existing_grant,
                        ..
                    } => require_existing_grant,
                    _ => false,
                };
                break (req.request_id, flag);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        wire_req_existing,
        "RemoteGrantOrigin::UnsupportedChannel 必须置位 require_existing_grant=true"
    );
    assert!(shared.pending_requests.resolve_write(
        peer_b,
        &req_id,
        PeerWriteResult::Err {
            code: PeerErrorCode::AccessDenied,
        },
    ));
    assert_eq!(fut.await.unwrap().unwrap_err(), PeerErrorCode::AccessDenied);

    // (b) B 端收到 require_existing_grant=true：
    //     未授权时直接返回 AccessDenied、零 pending、零弹窗事件；
    //     已授权时正常执行 PTY 写入！
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    let pane = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    let popups = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let pop = popups.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e.payload()) {
            if v["frame"]["type"] == "remote_grant_requested" {
                pop.lock().push(v);
            }
        }
    });
    let exec = BoundedPeerExecutor::default();
    let _ = sender.drain();
    dispatch_write_request(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        PeerWriteRequest {
            request_id: "w-18-ungranted".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("no-popup".into()),
                key: None,
                submit: false,
                queue_on_grant: true,
                require_existing_grant: true,
            },
        },
    );
    let ungranted_rep = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::WriteReply(r))) = sender.drain().into_iter().find(
                |(_, f)| matches!(f, PeerFrameV2::WriteReply(r) if r.request_id == "w-18-ungranted"),
            ) {
                break r;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        ungranted_rep.result,
        PeerWriteResult::Err {
            code: PeerErrorCode::AccessDenied
        }
    );
    assert_eq!(shared.grants.pending_count(), 0);
    assert!(
        popups.lock().is_empty(),
        "未授权 require_existing_grant 不得闪现 B 端弹窗"
    );
    assert!(pane.written.lock().is_empty());

    // 已授权时 require_existing_grant=true 正常写入
    shared
        .grants
        .grant(peer_a, &pane.tab_id, &pane.agent_id, &pane.generation);
    dispatch_write_request(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.into(),
        PeerWriteRequest {
            request_id: "w-18-granted".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            op: PeerWriteOp::Input {
                text: Some("yes-ok".into()),
                key: None,
                submit: false,
                queue_on_grant: true,
                require_existing_grant: true,
            },
        },
    );
    let granted_rep = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::WriteReply(r))) = sender.drain().into_iter().find(
                |(_, f)| matches!(f, PeerFrameV2::WriteReply(r) if r.request_id == "w-18-granted"),
            ) {
                break r;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(granted_rep.result, PeerWriteResult::Ok { .. }));
    assert_eq!(pane.written.lock().as_slice(), b"yes-ok");

    // (c) lookup_grant_origin：匹配设备与未过期返回快照，错误设备或已过期返回 None
    let now = std::time::Instant::now();
    shared.grant_origins.lock().insert(
        (peer_b.into(), "g-lookup-live".into()),
        super::bridge::TrackedRemoteGrantOrigin {
            grant_id: "g-lookup-live".into(),
            device_id: peer_b.into(),
            pane_id: "tab-18".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::Feishu {
                conversation_id: "feishu:oc_18".into(),
                chat_id: "oc_18".into(),
            },
            queue_on_grant: true,
            created_at: now,
            expires_at: now + super::bridge::ORIGIN_TTL,
        },
    );
    shared.grant_origins.lock().insert(
        (peer_b.into(), "g-lookup-expired".into()),
        super::bridge::TrackedRemoteGrantOrigin {
            grant_id: "g-lookup-expired".into(),
            device_id: peer_b.into(),
            pane_id: "tab-18".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::UnsupportedChannel,
            queue_on_grant: false,
            created_at: now,
            expires_at: now,
        },
    );
    assert_eq!(
        bridge.lookup_grant_origin(peer_b, "g-lookup-live"),
        Some(
            kaya_core::remote::peer_agent_access::TrackedGrantOriginSnapshot {
                grant_id: "g-lookup-live".into(),
                device_id: peer_b.into(),
                pane_id: "tab-18".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                origin: RemoteGrantOrigin::Feishu {
                    conversation_id: "feishu:oc_18".into(),
                    chat_id: "oc_18".into(),
                },
            }
        )
    );
    assert!(bridge
        .lookup_grant_origin(peer_a, "g-lookup-live")
        .is_none());
    assert!(bridge
        .lookup_grant_origin(peer_b, "g-lookup-expired")
        .is_none());
    assert!(bridge.lookup_grant_origin(peer_b, "g-missing").is_none());
}

fn cancelled_snapshot() -> EntitlementSnapshot {
    let mut s = paid_snapshot();
    s.status = Status::Cancelled;
    s.has_access = false;
    s
}

fn spawn_real_peer_pump(
    mut pump: super::events::PeerPump<tauri::test::MockRuntime>,
    transport: &Arc<dyn kaya_core::remote::transport::RemoteTransport>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    pump.activate_display(shutdown_rx.clone());
    let mut inbound_rx = transport.subscribe();
    tokio::spawn(async move {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                changed = pump.status_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                    let st = pump.status_rx.borrow().clone();
                    pump.handle_status_change(&st);
                }
                item = inbound_rx.recv() => match item {
                    Ok(frame) => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        let _ = pump.handle_app_frame(&frame).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                p = pump.presence_rx.recv() => match p {
                    Ok(p) => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        pump.handle_presence(&p);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
    })
}

#[tokio::test(flavor = "current_thread")]
async fn pr223_fix22_real_mock_relay_outbox_retries_across_disconnect_reconnect() {
    use kaya_core::remote::mock_relay::{MockEvent, MockRelay};
    use kaya_core::remote::peer_protocol::{decode_peer_envelope, PeerDecodeOutcome};
    use kaya_core::remote::relay_client::{RelayTransport, RelayTransportConfig, TokenProvider};
    use kaya_core::remote::transport::RemoteTransport;

    let _proxy_guard = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let token_provider: TokenProvider =
        Arc::new(|_| Box::pin(async { Ok("mock-ticket".to_owned()) }));
    let mut cfg = RelayTransportConfig::new(
        relay.url().to_owned(),
        peer_self.to_owned(),
        "B-Node".to_owned(),
        "3.3.6".to_owned(),
        token_provider,
    );
    cfg.outbound_capacity = 1;
    cfg.rate_limit_per_sec = 4;
    cfg.rate_limit_burst = 1;
    cfg.reconnect_min = Duration::from_millis(50);
    cfg.reconnect_max = Duration::from_millis(100);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (relay_transport, sup_join) = RelayTransport::start(cfg, shutdown_rx.clone());
    let relay_transport = Arc::new(relay_transport);
    let transport: Arc<dyn RemoteTransport> = relay_transport.clone();

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    let assembled = super::assemble(
        fx.app.handle(),
        relay_transport.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "B-Node",
    );
    // 驱动真实 `assembled.pump`（消费 inbound/presence/status 与 activate_display）。
    let pump_join = spawn_real_peer_pump(assembled.pump, &transport, shutdown_rx);

    let wait_online = |transport: &Arc<dyn RemoteTransport>| {
        let mut st_rx = transport.status();
        async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !matches!(*st_rx.borrow(), TransportStatus::Online) {
                    st_rx.changed().await.unwrap();
                }
            })
            .await
            .expect("等待 TransportStatus::Online 超时");
        }
    };

    // 1) 在线背压 outbox 恢复：真实建连 -> 真实 PeerFrameV2::Hello 经过 assembled.pump ->
    //    在限流窗口内用 P0 读请求占满 OutboundQueue(cap=1) -> 终局 GrantSync 命中真实 BufferFull 入 outbox ->
    //    在同条在线连接上经 outbox 驱动重试成功送达 MockRelay 且 outbox 归零。
    relay
        .wait_event(|ev| matches!(ev, MockEvent::Hello(1, _)))
        .await;
    wait_online(&transport).await;

    let hello_1 = encode_peer_envelope(&PeerEnvelopeV2::new(
        "s-mock-1",
        1,
        PeerFrameV2::Hello(PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        }),
    ))
    .unwrap();
    relay.send_app_from_device(hello_1, peer_a);
    relay
        .wait_event(|ev| {
            matches!(
                ev,
                MockEvent::App(1, f)
                    if f.target_device_id.as_deref() == Some(peer_a)
                        && matches!(
                            decode_peer_envelope(&f.payload),
                            PeerDecodeOutcome::Valid(env)
                                if matches!(env.frame, PeerFrameV2::Hello(_))
                        )
            )
        })
        .await;
    assert!(shared.registry.get(peer_a).is_some_and(|p| p.online));
    assert_eq!(
        shared
            .agent_streams
            .lock()
            .open_stream_id(peer_a)
            .as_deref(),
        Some("s-mock-1")
    );
    let conn_epoch_1 = shared.write_receipts.current_epoch(peer_a);

    // 紧接 pump 发出 Hello 后（已消耗 1 个 burst 令牌，进入 250ms 限流冷却），同步塞入 P0 读请求占满 cap=1 队列。
    assembled
        .sender
        .try_send_to(
            peer_a,
            PeerFrameV2::ReadRequest(PeerReadRequest {
                request_id: "r-fill-online".into(),
                pane_id: "pane-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                op: PeerReadOp::Screen,
                tail_kb: Some(1),
                strict_scrub: true,
            }),
        )
        .expect("在线 P0 占位帧应成功入队");

    let outbox_ctx = super::grants::TerminalGrantOutboxCtx::from_shared(&shared);
    shared.grants.send_or_queue_terminal_grant_resolution(
        &assembled.sender,
        &outbox_ctx,
        peer_a,
        PeerGrantSync {
            grant_id: "g-online-retry".into(),
            pane_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted),
        },
        Some("s-mock-1".into()),
        Some(conn_epoch_1),
    );
    assert_eq!(
        shared.grants.outbox_len(),
        1,
        "在线背压命中真实 BufferFull 时终局 GrantSync 必须进入 outbox"
    );

    relay
        .wait_event(|ev| match ev {
            MockEvent::App(1, app_frame) => matches!(
                decode_peer_envelope(&app_frame.payload),
                PeerDecodeOutcome::Valid(env)
                    if matches!(
                        env.frame,
                        PeerFrameV2::GrantSync(ref gs)
                            if gs.grant_id == "g-online-retry"
                                && matches!(
                                    gs.action,
                                    PeerGrantAction::Resolved(
                                        PeerGrantResolution::ApprovedAndExecuted
                                    )
                                )
                    )
            ),
            _ => false,
        })
        .await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while shared.grants.outbox_len() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("在线 outbox 送达后必须归零");

    // 2) 真实断连 + 重连（真实 assembled.pump 运行）：
    //    在线背压再次把陈旧终局 GrantSync 入 outbox -> drop_connection ->
    //    assembled.pump::handle_status_change(Offline) 立即清空陈旧 outbox、标记离线并关流 ->
    //    conn #2 重连后零陈旧 GrantSync 泄露 -> peer_a 完成 challenge/ack 重握手 -> 新鲜 GrantSync 正常送达。
    assembled
        .sender
        .try_send_to(
            peer_a,
            PeerFrameV2::ReadRequest(PeerReadRequest {
                request_id: "r-fill-disc".into(),
                pane_id: "pane-1".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                op: PeerReadOp::Screen,
                tail_kb: Some(1),
                strict_scrub: true,
            }),
        )
        .expect("断连前 P0 占位帧应成功入队");
    shared.grants.send_or_queue_terminal_grant_resolution(
        &assembled.sender,
        &outbox_ctx,
        peer_a,
        PeerGrantSync {
            grant_id: "g-stale-disc".into(),
            pane_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted),
        },
        Some("s-mock-1".into()),
        Some(conn_epoch_1),
    );
    assert_eq!(shared.grants.outbox_len(), 1);

    relay.drop_connection();
    relay
        .wait_event(|ev| matches!(ev, MockEvent::Disconnected(1)))
        .await;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let offline_now = shared.registry.get(peer_a).is_some_and(|p| !p.online);
            let stream_closed = shared.agent_streams.lock().open_stream_id(peer_a).is_none();
            if shared.grants.outbox_len() == 0 && offline_now && stream_closed {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("真实 PeerPump 收到 Offline 后必须清空陈旧 outbox、标离线并关流");

    relay
        .wait_event(|ev| matches!(ev, MockEvent::Hello(2, _)))
        .await;
    wait_online(&transport).await;

    // peer_a 在 conn #2 发起重新握手（无 ack -> 收 challenge -> 回填 ack_nonce），同时全程断言 0 条 g-stale-disc 泄露。
    let assert_no_stale_grant = |ev: &MockEvent| {
        if let MockEvent::App(serial, app_frame) = ev {
            if *serial >= 2 {
                if let PeerDecodeOutcome::Valid(env) = decode_peer_envelope(&app_frame.payload) {
                    if let PeerFrameV2::GrantSync(ref gs) = env.frame {
                        assert_ne!(
                            gs.grant_id, "g-stale-disc",
                            "断连重连后 conn #2 严禁泄露旧连接陈旧 GrantSync"
                        );
                    }
                }
            }
        }
    };

    let hello_2_unauth = encode_peer_envelope(&PeerEnvelopeV2::new(
        "s-mock-2",
        1,
        PeerFrameV2::Hello(PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        }),
    ))
    .unwrap();
    relay.send_app_from_device(hello_2_unauth, peer_a);

    let challenge_nonce = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = relay.next_event().await;
            assert_no_stale_grant(&ev);
            if let MockEvent::App(serial, app_frame) = ev {
                if serial >= 2 && app_frame.target_device_id.as_deref() == Some(peer_a) {
                    if let PeerDecodeOutcome::Valid(env) = decode_peer_envelope(&app_frame.payload)
                    {
                        if let PeerFrameV2::Hello(h) = env.frame {
                            if let Some(nonce) = h.challenge_nonce {
                                return nonce;
                            }
                        }
                    }
                }
            }
        }
    })
    .await
    .expect("重连未认证 Hello 必须触发 challenge_nonce");

    let hello_2_acked = encode_peer_envelope(&PeerEnvelopeV2::new(
        "s-mock-2",
        2,
        PeerFrameV2::Hello(PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: Some(challenge_nonce),
        }),
    ))
    .unwrap();
    relay.send_app_from_device(hello_2_acked, peer_a);

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = relay.next_event().await;
            assert_no_stale_grant(&ev);
            if let MockEvent::App(serial, app_frame) = ev {
                if serial >= 2 && app_frame.target_device_id.as_deref() == Some(peer_a) {
                    if let PeerDecodeOutcome::Valid(env) = decode_peer_envelope(&app_frame.payload)
                    {
                        if let PeerFrameV2::Hello(h) = env.frame {
                            if h.challenge_nonce.is_none() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    })
    .await
    .expect("重连带正确 ack_nonce 的 Hello 必须完成握手并回发 Hello");

    assert!(shared.registry.get(peer_a).is_some_and(|p| p.online));
    assert_eq!(
        shared
            .agent_streams
            .lock()
            .open_stream_id(peer_a)
            .as_deref(),
        Some("s-mock-2")
    );
    let conn_epoch_2 = shared.write_receipts.current_epoch(peer_a);
    assert!(conn_epoch_2 > conn_epoch_1);

    shared.grants.send_or_queue_terminal_grant_resolution(
        &assembled.sender,
        &outbox_ctx,
        peer_a,
        PeerGrantSync {
            grant_id: "g-fresh-conn2".into(),
            pane_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted),
        },
        Some("s-mock-2".into()),
        Some(conn_epoch_2),
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = relay.next_event().await;
            assert_no_stale_grant(&ev);
            if let MockEvent::App(serial, app_frame) = ev {
                if serial >= 2 {
                    if let PeerDecodeOutcome::Valid(env) = decode_peer_envelope(&app_frame.payload)
                    {
                        if matches!(
                            env.frame,
                            PeerFrameV2::GrantSync(ref gs)
                                if gs.grant_id == "g-fresh-conn2"
                                    && matches!(
                                        gs.action,
                                        PeerGrantAction::Resolved(
                                            PeerGrantResolution::ApprovedAndExecuted
                                        )
                                    )
                        ) {
                            break;
                        }
                    }
                }
            }
        }
    })
    .await
    .expect("conn #2 重握手后的新鲜 GrantSync 必须干净送达");

    tokio::time::timeout(Duration::from_secs(3), async {
        while shared.grants.outbox_len() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("conn #2 新鲜 GrantSync 送达后 outbox 必须归零");

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), pump_join).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), sup_join).await;
}

#[tokio::test(flavor = "current_thread")]
async fn pr223_fix22_real_outbound_queue_p2_backpressure_does_not_commit_exposed() {
    use kaya_core::agents::state_registry::apply_payload;
    use kaya_core::remote::mock_relay::{HelloAction, MockEvent, MockRelay};
    use kaya_core::remote::peer_protocol::{decode_peer_envelope, PeerDecodeOutcome};
    use kaya_core::remote::relay_client::{RelayTransport, RelayTransportConfig, TokenProvider};
    use kaya_core::remote::transport::RemoteTransport;

    let _proxy_guard = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    // 挂起首次 WS 握手（HelloAction::Ignore），让真实 OutboundQueue 不消费，从而构造确定的 P2 BufferFull 背压！
    relay.set_hello_action(HelloAction::Ignore);

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let token_provider: TokenProvider =
        Arc::new(|_| Box::pin(async { Ok("mock-ticket".to_owned()) }));
    let mut cfg = RelayTransportConfig::new(
        relay.url().to_owned(),
        peer_self.to_owned(),
        "Self".to_owned(),
        "3.3.6".to_owned(),
        token_provider,
    );
    cfg.outbound_capacity = 2;
    cfg.reconnect_min = Duration::from_millis(50);
    cfg.reconnect_max = Duration::from_millis(100);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (relay_transport, sup_join) = RelayTransport::start(cfg, shutdown_rx);
    let relay_transport = Arc::new(relay_transport);
    let transport: Arc<dyn RemoteTransport> = relay_transport.clone();

    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &access_cfg_for(peer_b, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();
    shared.registry.upsert_hello(
        peer_b,
        &PeerHelloV2 {
            device_name: "B".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    let assembled = super::assemble(
        fx.app.handle(),
        relay_transport.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Self",
    );

    relay
        .wait_event(|ev| matches!(ev, MockEvent::Hello(1, _)))
        .await;

    // 往容量为 2 的真实 OutboundQueue 塞满 2 条 P0 帧（g.p2 为空，total_len == 2）
    for i in 0..2 {
        assembled
            .sender
            .try_send_to(
                peer_b,
                PeerFrameV2::ReadRequest(PeerReadRequest {
                    request_id: format!("p0-fill-{i}"),
                    pane_id: "pane-p2".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    op: PeerReadOp::Screen,
                    tail_kb: Some(1),
                    strict_scrub: true,
                }),
            )
            .expect("P0 占槽成功");
    }

    // 登记本地 agent 并触发可丢弃 P2 遥测事件（Busy）：真实 OutboundQueue 必返 Err(BufferFull)，
    // PeerAgentSink 绝不可把未发出的实例提交进 exposed！
    {
        let mut map = llm.agent_state_registry.lock();
        apply_payload(
            &mut map,
            &TuiInteractionPayload {
                kind: "busy",
                tab_id: "pane-p2".into(),
                agent_id: "claude-code".into(),
                excerpt: "working".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
    }
    reconcile_observed_instance(
        &llm.agent_state_registry,
        "pane-p2",
        "claude-code",
        Some("10:1"),
    );
    // 通过 replay_to_peer_with_check 推送首次曝光帧（非可丢 P1）至已被 P0 占满的真实 OutboundQueue：
    // 真实队列必返 Err(BufferFull)（非可丢 P1 拒收不计入 P2 静默丢帧），PeerAgentSink 必返回 false 且绝不提交 exposed！
    assert!(
        !assembled
            .sink
            .replay_to_peer_with_check(peer_b, Arc::new(|| true)),
        "真实 OutboundQueue 满容拒收首次曝光帧时 replay 必须返回 false 且不提交 exposed"
    );
    assert_eq!(
        relay_transport.dropped_outbound(),
        0,
        "首次曝光帧升级为非可丢 P1，满容时应直接返 BufferFull 而非计入可丢 P2 丢帧"
    );
    // 同时验证真正的可丢 P2 遥测帧在满容时仍记录 dropped_outbound >= 1 且返回 Err(BufferFull)
    assert!(
        assembled
            .sender
            .send_to_checked_for_pane(
                peer_b,
                Some("pane-p2"),
                PeerFrameV2::AgentEvent(kaya_core::remote::peer_protocol::PeerAgentEventV2 {
                    pane_id: "pane-p2".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    event_kind: PeerAgentEventKind::StatusUpdate,
                    access_mode: PeerAccessMode::Observe,
                    instance_number: Some(1),
                    excerpt: Some("telemetry".into()),
                    cwd: None,
                    project: None,
                    repo_key: None,
                    git_branch: None,
                    options: vec![],
                    waiting_token: None,
                    status: None,
                    native_observation: None,
                    state_projection: None,
                }),
                None,
            )
            .is_err(),
        "满容且 g.p2 为空时可丢 P2 遥测帧也必须返回 Err(BufferFull)"
    );
    assert!(
        relay_transport.dropped_outbound() >= 1,
        "真实 OutboundQueue 必须记录可丢 P2 背压丢帧"
    );

    // 恢复 MockRelay 接受连接，释放队列后再做一次撤权 reconcile_access：
    // 因为之前 P2 Busy 被真实队列拒收、exposed 未提交，所以绝不应对从未曝光的 pane-p2 发射幽灵 Exited！
    relay.set_hello_action(HelloAction::Accept);
    relay.drop_connection();
    relay
        .wait_event(|ev| matches!(ev, MockEvent::Hello(2, _)))
        .await;
    // 等 2 条占位 P0 帧冲刷完毕
    relay
        .wait_event(|ev| {
            matches!(ev, MockEvent::App(2, f) if matches!(
                decode_peer_envelope(&f.payload),
                PeerDecodeOutcome::Valid(env) if env.frame.request_id() == Some("p0-fill-1")
            ))
        })
        .await;

    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &access_cfg_for(peer_b, PeerAccessMode::Off, vec![]),
    )
    .unwrap();
    assembled.sink.reconcile_access();
    relay.expect_no_event(Duration::from_millis(120)).await;

    // 再恢复 Observe 并在队列空闲时重新推送 -> 现在真实发出 AgentEvent(Busy) 并提交 exposed，
    // 随后再撤权即可观测到真实 Exited 帧送达 MockRelay！
    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &access_cfg_for(peer_b, PeerAccessMode::Observe, vec![]),
    )
    .unwrap();
    assembled.sink.reconcile_access();
    assembled.sink.emit(&TuiInteractionPayload {
        kind: "busy",
        tab_id: "pane-p2".into(),
        agent_id: "claude-code".into(),
        excerpt: "working-now".into(),
        options: vec![],
        status: None,
    });
    relay
        .wait_event(|ev| {
            matches!(ev, MockEvent::App(2, f) if matches!(
                decode_peer_envelope(&f.payload),
                PeerDecodeOutcome::Valid(env) if matches!(
                    env.frame,
                    PeerFrameV2::AgentEvent(ref a)
                        if a.pane_id == "pane-p2" && a.event_kind == PeerAgentEventKind::Busy
                )
            ))
        })
        .await;

    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &access_cfg_for(peer_b, PeerAccessMode::Off, vec![]),
    )
    .unwrap();
    assembled.sink.reconcile_access();
    relay
        .wait_event(|ev| {
            matches!(ev, MockEvent::App(2, f) if matches!(
                decode_peer_envelope(&f.payload),
                PeerDecodeOutcome::Valid(env) if matches!(
                    env.frame,
                    PeerFrameV2::AgentEvent(ref a)
                        if a.pane_id == "pane-p2" && a.event_kind == PeerAgentEventKind::Exited
                )
            ))
        })
        .await;

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), sup_join).await;
}

#[tokio::test(flavor = "current_thread")]
async fn pr223_fix22_all_three_non_paid_auth_states_block_approve_and_allow_deny_on_mock_relay() {
    use kaya_core::remote::mock_relay::{MockEvent, MockRelay};
    use kaya_core::remote::peer_protocol::{decode_peer_envelope, PeerDecodeOutcome};
    use kaya_core::remote::relay_client::{RelayTransport, RelayTransportConfig, TokenProvider};
    use kaya_core::remote::transport::RemoteTransport;

    let _proxy_guard = crate::test_support::ProxyRuntimeTestGuard::direct();
    let relay = MockRelay::start().await;
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_other = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let token_provider: TokenProvider =
        Arc::new(|_| Box::pin(async { Ok("mock-ticket".to_owned()) }));
    let cfg = RelayTransportConfig::new(
        relay.url().to_owned(),
        peer_self.to_owned(),
        "Self".to_owned(),
        "3.3.6".to_owned(),
        token_provider,
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (relay_transport, sup_join) = RelayTransport::start(cfg, shutdown_rx);
    let relay_transport = Arc::new(relay_transport);
    let transport: Arc<dyn RemoteTransport> = relay_transport.clone();

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    let assembled = super::assemble(
        fx.app.handle(),
        relay_transport.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Self",
    );

    relay
        .wait_event(|ev| matches!(ev, MockEvent::Hello(1, _)))
        .await;

    shared.registry.upsert_hello(
        peer_other,
        &PeerHelloV2 {
            device_name: "Other".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    {
        let mut streams = shared.agent_streams.lock();
        let env = PeerEnvelopeV2::new(
            "s-auth-1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Other".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(
            streams.accept_authenticated(peer_other, &env, true),
            Some(true)
        );
    }
    let conn_epoch = shared.write_receipts.current_epoch(peer_other);

    let non_paid_states: [(&str, Option<EntitlementSnapshot>); 3] = [
        ("logged_out_none", None),
        ("status_expired", Some(expired_snapshot())),
        ("status_cancelled", Some(cancelled_snapshot())),
    ];
    let remote = fx.app.state::<RemoteState>();

    for (idx, (label, snap)) in non_paid_states.into_iter().enumerate() {
        *fx.app.state::<AuthState>().snapshot.write().await = snap;

        // 0) 直接验证 peer_grant_respond_inner 在 RemoteState 入口也拦截所有 3 种非付费态的 approve
        let err_ipc = peer_grant_respond_inner(
            fx.app.handle(),
            &remote,
            peer_other.into(),
            format!("g-ipc-{idx}"),
            "tab-auth".into(),
            "claude-code".into(),
            "10:1".into(),
            true,
        )
        .await
        .unwrap_err();
        assert!(
            err_ipc.starts_with("entitlement:"),
            "{label}: peer_grant_respond_inner(true) must fail with entitlement:, got {err_ipc}"
        );

        // 1) A 端（本机无待决 grant）：approve=true 必报 entitlement: 且 0 帧送达 MockRelay；
        //    approve=false 必返回 Ok(()) 且向 MockRelay 送达 GrantSync::Decision { approved: false }！
        let a_gid = format!("g-a-side-{idx}");
        let err_a = super::peer_grant_respond_with_context(
            fx.app.handle(),
            &shared,
            Some((assembled.sender.clone(), assembled.node_deps.clone())),
            Some(assembled.bridge.clone()),
            peer_other.into(),
            a_gid.clone(),
            "tab-auth".into(),
            "claude-code".into(),
            "10:1".into(),
            true,
        )
        .await
        .unwrap_err();
        assert!(
            err_a.starts_with("entitlement:"),
            "{label}: A-side approve must fail with entitlement:, got {err_a}"
        );
        relay.expect_no_event(Duration::from_millis(80)).await;

        super::peer_grant_respond_with_context(
            fx.app.handle(),
            &shared,
            Some((assembled.sender.clone(), assembled.node_deps.clone())),
            Some(assembled.bridge.clone()),
            peer_other.into(),
            a_gid.clone(),
            "tab-auth".into(),
            "claude-code".into(),
            "10:1".into(),
            false,
        )
        .await
        .unwrap_or_else(|e| panic!("{label}: A-side deny must succeed, got {e}"));
        relay
            .wait_event(|ev| {
                matches!(ev, MockEvent::App(1, f) if matches!(
                    decode_peer_envelope(&f.payload),
                    PeerDecodeOutcome::Valid(env) if matches!(
                        env.frame,
                        PeerFrameV2::GrantSync(ref gs)
                            if gs.grant_id == a_gid
                                && matches!(gs.action, PeerGrantAction::Decision { approved: false })
                    )
                ))
            })
            .await;

        // 2) B 端（本机存在待决 grant）：approve=true 必报 entitlement: 且 0 帧送达 MockRelay；
        //    approve=false 必返回 Ok(()) 且向 MockRelay 送达 GrantSync::Resolved(Denied)！
        let dev_epochs = shared.grants.device_epochs_for(peer_other);
        let (pending_b, _) = shared
            .grants
            .create_pending_bound(
                peer_other,
                "tab-auth",
                "claude-code",
                "10:1",
                &format!("req-b-{idx}"),
                "echo hi".into(),
                None,
                dev_epochs,
                "s-auth-1".into(),
                conn_epoch,
            )
            .unwrap();
        let b_gid = pending_b.grant_id.clone();

        let err_b = super::peer_grant_respond_with_context(
            fx.app.handle(),
            &shared,
            Some((assembled.sender.clone(), assembled.node_deps.clone())),
            Some(assembled.bridge.clone()),
            peer_other.into(),
            b_gid.clone(),
            "tab-auth".into(),
            "claude-code".into(),
            "10:1".into(),
            true,
        )
        .await
        .unwrap_err();
        assert!(
            err_b.starts_with("entitlement:"),
            "{label}: B-side approve must fail with entitlement:, got {err_b}"
        );
        assert!(
            shared.grants.get_pending(&b_gid).is_some(),
            "{label}: blocked approve must not remove pending grant"
        );
        relay.expect_no_event(Duration::from_millis(80)).await;

        super::peer_grant_respond_with_context(
            fx.app.handle(),
            &shared,
            Some((assembled.sender.clone(), assembled.node_deps.clone())),
            Some(assembled.bridge.clone()),
            peer_other.into(),
            b_gid.clone(),
            "tab-auth".into(),
            "claude-code".into(),
            "10:1".into(),
            false,
        )
        .await
        .unwrap_or_else(|e| panic!("{label}: B-side deny must succeed, got {e}"));
        assert!(shared.grants.get_pending(&b_gid).is_none());
        relay
            .wait_event(|ev| {
                matches!(ev, MockEvent::App(1, f) if matches!(
                    decode_peer_envelope(&f.payload),
                    PeerDecodeOutcome::Valid(env) if matches!(
                        env.frame,
                        PeerFrameV2::GrantSync(ref gs)
                            if gs.grant_id == b_gid
                                && matches!(
                                    gs.action,
                                    PeerGrantAction::Resolved(PeerGrantResolution::Denied)
                                )
                    )
                ))
            })
            .await;
    }

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), sup_join).await;
}

#[tokio::test(flavor = "current_thread")]
async fn p1_rs2_peer_c_colliding_grant_id_cannot_overwrite_delete_or_steal_peer_b_origin() {
    use kaya_core::remote::peer_protocol::{encode_peer_envelope, PeerByeReason, PeerByeV2};
    use kaya_core::remote::protocol::AppFrame;

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_c = "01ARZ3NDEKTSV4RRFFQ69G5FAC";

    let deps = node_deps_for_shared(&fx, &shared);
    let (_pres_tx, presence_rx) = tokio::sync::broadcast::channel(8);
    let (_st_tx, status_rx) = watch::channel(kaya_core::remote::transport::TransportStatus::Online);
    let (_sd_tx, shutdown_rx) = watch::channel(false);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: peer_self.into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "Self".into(),
        shared: shared.clone(),
        sender: sender.clone(),
        node_deps: deps,
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx,
        status_rx,
        was_online: true,
        shutdown: shutdown_rx,
        replay_sink: None,
        before_control_hello_hook: None,
        before_control_replay_hook: None,
    };

    let mk = |from: &str, sid: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(from.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(sid, seq, frame)).unwrap(),
    };

    // 建流并注册 B 与 C 的可控 Agent
    for (dev, sid, name, pane) in [
        (peer_b, "sb-col-1", "Peer-B", "tab-b"),
        (peer_c, "sc-col-1", "Peer-C", "tab-c"),
    ] {
        assert!(
            pump.handle_app_frame(&mk(
                dev,
                sid,
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: name.into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
        );
        shared.remote_agents.apply_event(
            dev,
            name,
            &PeerAgentEventV2 {
                pane_id: pane.into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                event_kind: PeerAgentEventKind::Waiting,
                access_mode: PeerAccessMode::Control,
                excerpt: Some("ready".into()),
                cwd: None,
                project: None,
                repo_key: None,
                git_branch: None,
                instance_number: None,
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
            },
            1,
        );
    }
    pump.drain_control_workers().await;

    let target_b = shared.remote_agents.list(Some(peer_b)).remove(0);
    let target_c = shared.remote_agents.list(Some(peer_c)).remove(0);
    let bridge = Arc::new(super::bridge::PeerBridge::with_paid_gate(
        peer_self.into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    ));

    let next_req_id = |target_dev: &str| {
        let sender = sender.clone();
        let target_dev = target_dev.to_owned();
        async move {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    for (dev, frame) in sender.drain() {
                        if dev == target_dev {
                            if let PeerFrameV2::WriteRequest(req) = frame {
                                return req.request_id;
                            }
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap()
        }
    };

    // 1) Peer B 创建活跃起源 (peer_b, "g-collide")
    let _ = sender.drain();
    let wb = tokio::spawn({
        let b = bridge.clone();
        let t = target_b.clone();
        async move {
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("for-b".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: true,
                    origin: RemoteGrantOrigin::TodoDock {
                        todo_id: "todo-b".into(),
                    },
                },
            )
            .await
        }
    });
    let req_b = next_req_id(peer_b).await;
    assert!(
        pump.handle_app_frame(&mk(
            peer_b,
            "sb-col-1",
            2,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: req_b,
                result: PeerWriteResult::NeedGrant {
                    grant_id: "g-collide".into(),
                    preview: "for-b".into(),
                },
            }),
        ))
        .await
    );
    assert!(matches!(
        wb.await.unwrap().unwrap(),
        RemoteWriteOutcome::NeedGrant { ref grant_id, .. } if grant_id == "g-collide"
    ));

    // 2) Peer C 返回同名 grant_id="g-collide" -> 隔离在 (peer_c, "g-collide")，绝不覆盖 B 的起源
    let wc = tokio::spawn({
        let b = bridge.clone();
        let t = target_c.clone();
        async move {
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("for-c".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-c".into(),
                    },
                },
            )
            .await
        }
    });
    let req_c = next_req_id(peer_c).await;
    assert!(
        pump.handle_app_frame(&mk(
            peer_c,
            "sc-col-1",
            2,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: req_c,
                result: PeerWriteResult::NeedGrant {
                    grant_id: "g-collide".into(),
                    preview: "for-c".into(),
                },
            }),
        ))
        .await
    );
    assert!(matches!(
        wc.await.unwrap().unwrap(),
        RemoteWriteOutcome::NeedGrant { ref grant_id, .. } if grant_id == "g-collide"
    ));
    assert_eq!(
        bridge
            .lookup_grant_origin(peer_b, "g-collide")
            .unwrap()
            .origin,
        RemoteGrantOrigin::TodoDock {
            todo_id: "todo-b".into()
        }
    );
    assert_eq!(
        bridge
            .lookup_grant_origin(peer_c, "g-collide")
            .unwrap()
            .origin,
        RemoteGrantOrigin::Desktop {
            conversation_id: "conv-c".into()
        }
    );

    // 3) Peer C 随后发 Bye 断连：只清理 (peer_c, "g-collide")，绝不能删除 Peer B 的活跃起源
    assert!(
        pump.handle_app_frame(&mk(
            peer_c,
            "sc-col-1",
            3,
            PeerFrameV2::Bye(PeerByeV2 {
                reason: PeerByeReason::Shutdown,
            }),
        ))
        .await
    );
    assert!(bridge.lookup_grant_origin(peer_c, "g-collide").is_none());
    assert_eq!(
        bridge
            .lookup_grant_origin(peer_b, "g-collide")
            .unwrap()
            .origin,
        RemoteGrantOrigin::TodoDock {
            todo_id: "todo-b".into()
        },
        "Peer C 断连绝不得删除 Peer B 的同名活跃起源"
    );

    // 4) Peer C 重连后亦不得经 settled_grants 窃取 Peer B 尚待唤醒的写请求结算
    assert!(
        pump.handle_app_frame(&mk(
            peer_c,
            "sc-col-2",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Peer-C".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .await
    );
    pump.drain_control_workers().await;
    let challenge_c = sender
        .drain()
        .into_iter()
        .find_map(|(dev, f)| match f {
            PeerFrameV2::Hello(h) if dev == peer_c => h.challenge_nonce,
            _ => None,
        })
        .expect("Peer C reconnect requires challenge");
    assert!(
        pump.handle_app_frame(&mk(
            peer_c,
            "sc-col-2",
            2,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Peer-C".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: Some(challenge_c),
            }),
        ))
        .await
    );
    pump.drain_control_workers().await;
    shared.remote_agents.apply_event(
        peer_c,
        "Peer-C",
        &PeerAgentEventV2 {
            pane_id: "tab-c".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("ready".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        2,
    );
    let target_c2 = shared.remote_agents.list(Some(peer_c)).remove(0);

    let _ = sender.drain();
    let wb2 = tokio::spawn({
        let b = bridge.clone();
        let t = target_b.clone();
        async move {
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("b-steal-check".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: true,
                    origin: RemoteGrantOrigin::TodoDock {
                        todo_id: "todo-b2".into(),
                    },
                },
            )
            .await
        }
    });
    let wc2 = tokio::spawn({
        let b = bridge.clone();
        let t = target_c2.clone();
        async move {
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("c-steal-attempt".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-c2".into(),
                    },
                },
            )
            .await
        }
    });
    let mut req_b2 = None;
    let mut req_c2 = None;
    tokio::time::timeout(Duration::from_secs(3), async {
        while req_b2.is_none() || req_c2.is_none() {
            for (dev, frame) in sender.drain() {
                if let PeerFrameV2::WriteRequest(req) = frame {
                    if dev == peer_b {
                        req_b2 = Some(req.request_id);
                    } else if dev == peer_c {
                        req_c2 = Some(req.request_id);
                    }
                }
            }
            if req_b2.is_none() || req_c2.is_none() {
                tokio::task::yield_now().await;
            }
        }
    })
    .await
    .unwrap();
    // 在 current_thread 下顺序把 B 的 NeedGrant 与 C 的 NeedGrant + Bye 全部推进，再唤醒两任务：
    // C 写入 settled_grants[(peer_c, "g-steal")] 绝不能劫持 B 的 (peer_b, "g-steal")！
    assert!(
        pump.handle_app_frame(&mk(
            peer_b,
            "sb-col-1",
            3,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: req_b2.unwrap(),
                result: PeerWriteResult::NeedGrant {
                    grant_id: "g-steal".into(),
                    preview: "b".into(),
                },
            }),
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            peer_c,
            "sc-col-2",
            3,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: req_c2.unwrap(),
                result: PeerWriteResult::NeedGrant {
                    grant_id: "g-steal".into(),
                    preview: "c".into(),
                },
            }),
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            peer_c,
            "sc-col-2",
            4,
            PeerFrameV2::Bye(PeerByeV2 {
                reason: PeerByeReason::Shutdown,
            }),
        ))
        .await
    );
    assert!(matches!(
        wb2.await.unwrap().unwrap(),
        RemoteWriteOutcome::NeedGrant { ref grant_id, .. } if grant_id == "g-steal"
    ));
    assert_eq!(
        wc2.await.unwrap().unwrap_err(),
        PeerErrorCode::StaleInstance
    );
    assert_eq!(
        bridge
            .lookup_grant_origin(peer_b, "g-steal")
            .unwrap()
            .origin,
        RemoteGrantOrigin::TodoDock {
            todo_id: "todo-b2".into()
        }
    );

    // 5) 同设备 B 对已占用的活跃 (peer_b, "g-collide") 重复返回碰撞 grant_id -> 拒绝 BadRequest，原条目完好
    let _ = sender.drain();
    let wb_dup = tokio::spawn({
        let b = bridge.clone();
        let t = target_b.clone();
        async move {
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("dup-b".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-dup".into(),
                    },
                },
            )
            .await
        }
    });
    let req_b_dup = next_req_id(peer_b).await;
    assert!(
        pump.handle_app_frame(&mk(
            peer_b,
            "sb-col-1",
            4,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: req_b_dup,
                result: PeerWriteResult::NeedGrant {
                    grant_id: "g-collide".into(),
                    preview: "dup-b".into(),
                },
            }),
        ))
        .await
    );
    assert_eq!(
        wb_dup.await.unwrap().unwrap_err(),
        PeerErrorCode::BadRequest
    );
    assert_eq!(
        bridge
            .lookup_grant_origin(peer_b, "g-collide")
            .unwrap()
            .origin,
        RemoteGrantOrigin::TodoDock {
            todo_id: "todo-b".into()
        },
        "同设备碰撞晋升被拒后绝不可覆盖原活跃起源"
    );

    // 6) 非法 grant_id（不满足 is_valid_peer_id）经 PeerPump 与直调 resolve_write 均被拒绝 BadRequest
    let wb_bad_pump = tokio::spawn({
        let b = bridge.clone();
        let t = target_b.clone();
        async move {
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("bad-gid-pump".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-bad-1".into(),
                    },
                },
            )
            .await
        }
    });
    let req_bad_pump = next_req_id(peer_b).await;
    assert!(
        pump.handle_app_frame(&mk(
            peer_b,
            "sb-col-1",
            5,
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: req_bad_pump,
                result: PeerWriteResult::NeedGrant {
                    grant_id: "bad/grant id".into(),
                    preview: "x".into(),
                },
            }),
        ))
        .await
    );
    assert_eq!(
        wb_bad_pump.await.unwrap().unwrap_err(),
        PeerErrorCode::BadRequest
    );

    let wb_bad_direct = tokio::spawn({
        let b = bridge.clone();
        let t = target_b.clone();
        async move {
            b.write_input(
                &t,
                RemoteWriteInput {
                    text: Some("bad-gid-direct".into()),
                    key: None,
                    submit: false,
                    queue_on_grant: false,
                    origin: RemoteGrantOrigin::Desktop {
                        conversation_id: "conv-bad-2".into(),
                    },
                },
            )
            .await
        }
    });
    let req_bad_direct = next_req_id(peer_b).await;
    assert!(shared.pending_requests.resolve_write(
        peer_b,
        &req_bad_direct,
        PeerWriteResult::NeedGrant {
            grant_id: "../bad".into(),
            preview: "x".into(),
        },
    ));
    assert_eq!(
        wb_bad_direct.await.unwrap().unwrap_err(),
        PeerErrorCode::BadRequest
    );
    assert!(shared.grant_origins.lock().reservations.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn p2_rs5_dead_outbox_entry_cannot_evict_live_and_settlement_cleans_full_device_state() {
    use kaya_core::remote::peer_sender::PeerSendAck;
    use kaya_core::remote::transport::PreSendGuard;

    struct HookedAckSender {
        inner: RecordingPeerSender,
        on_send: FastMutex<Option<Box<dyn Fn(&str) + Send>>>,
    }

    impl PeerSender for HookedAckSender {
        fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
            self.inner.send_to(target_device_id, frame);
        }
        fn try_send_to(&self, target_device_id: &str, frame: PeerFrameV2) -> Result<(), String> {
            self.inner.try_send_to(target_device_id, frame)
        }
        fn send_to_checked_acked(
            &self,
            target_device_id: &str,
            frame: PeerFrameV2,
            guard: Option<PreSendGuard>,
        ) -> Result<Option<PeerSendAck>, String> {
            let res = self
                .inner
                .send_to_checked_acked(target_device_id, frame, guard);
            if let Some(cb) = self.on_send.lock().take() {
                cb(target_device_id);
            }
            res
        }
        fn send_urgent(&self, target_device_id: &str, frame: PeerFrameV2) {
            self.inner.send_urgent(target_device_id, frame);
        }
        fn purge_queued_for(&self, target_device_id: &str, tab_id: Option<&str>) {
            self.inner.purge_queued_for(target_device_id, tab_id);
        }
    }

    let fx = peer_fixture();
    let shared = PeerShared::default();
    shared.install_grant_resolved_emitter(fx.app.handle());
    shared.install_peer_frame_emitter(fx.app.handle());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let open_stream = |dev: &str, sid: &str| {
        shared.registry.upsert_hello(
            dev,
            &PeerHelloV2 {
                device_name: dev.into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            1,
        );
        let mut streams = shared.agent_streams.lock();
        let env = PeerEnvelopeV2::new(
            sid,
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: dev.into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        assert_eq!(streams.accept_authenticated(dev, &env, true), Some(true));
    };
    open_stream(peer_a, "s-p2rs5-a");
    open_stream(peer_b, "s-p2rs5-b");
    let ep_a = shared.write_receipts.current_epoch(peer_a);
    let ep_b = shared.write_receipts.current_epoch(peer_b);
    let ctx = super::grants::TerminalGrantOutboxCtx::from_shared(&shared);

    let sender = Arc::new(HookedAckSender {
        inner: RecordingPeerSender::default(),
        on_send: FastMutex::new(None),
    });
    let sender_dyn: Arc<dyn PeerSender> = sender.clone();

    let mk_sync = |gid: &str| PeerGrantSync {
        grant_id: gid.into(),
        pane_id: "pane-ob".into(),
        agent_id: "claude-code".into(),
        generation: "10:1".into(),
        action: PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted),
    };

    // Part A: 用无辜对端 peer_b 的活跃条目填满 MAX_TERMINAL_GRANT_OUTBOX(256)
    sender.inner.set_fail_try_send(Some("queue_full"));
    for i in 0..super::grants::MAX_TERMINAL_GRANT_OUTBOX {
        shared.grants.send_or_queue_terminal_grant_resolution(
            &sender_dyn,
            &ctx,
            peer_b,
            mk_sync(&format!("g-b-live-{i:03}")),
            Some("s-p2rs5-b".into()),
            Some(ep_b),
        );
    }
    assert_eq!(
        shared.grants.outbox_len(),
        super::grants::MAX_TERMINAL_GRANT_OUTBOX
    );

    // peer_a 进入 Ok(Some(ack_rx)) 分支，且在发送返回瞬间 peer_a 断连（流关闭 + 标离线）：
    // 失效的 peer_a 条目绝不可插入 outbox 或淘汰任何 peer_b 活跃条目！
    sender.inner.set_fail_try_send(None);
    let (_ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    sender.inner.push_script(Ok(Some(ack_rx)));
    let shared_for_hook = shared.clone();
    *sender.on_send.lock() = Some(Box::new(move |dev: &str| {
        let mut streams = shared_for_hook.agent_streams.lock();
        streams.close_device(dev);
        shared_for_hook.registry.mark_offline(dev);
    }));
    shared.grants.send_or_queue_terminal_grant_resolution(
        &sender_dyn,
        &ctx,
        peer_a,
        mk_sync("g-a-dead"),
        Some("s-p2rs5-a".into()),
        Some(ep_a),
    );
    assert_eq!(
        shared.grants.outbox_len(),
        super::grants::MAX_TERMINAL_GRANT_OUTBOX
    );
    assert!(
        shared.registry.get(peer_b).is_some_and(|p| p.online),
        "已断连 peer_a 的条目绝不可淘汰无辜 peer_b 并触发 peer_b 结算"
    );
    assert!(
        !sender
            .inner
            .drain()
            .iter()
            .any(|(dev, f)| dev == peer_b && matches!(f, PeerFrameV2::Bye(_))),
        "无辜 peer_b 不得收到任何 Bye"
    );

    // Part B: 完整结算验证 — 重试耗尽触发 settle_failed_outbox_devices：
    // 清空 outbox、重新激活 peer_a，并同时预置 B 端 pending grant、A 端 remote_agents、
    // pending_requests 与 grant_origins，监听前端事件与广播通道。
    shared.grants.clear_outbox();
    open_stream(peer_a, "s-p2rs5-a2");
    let ep_a2 = shared.write_receipts.current_epoch(peer_a);
    let (pending_b, _) = shared
        .grants
        .create_pending_bound(
            peer_a,
            "pane-pend",
            "claude-code",
            "10:1",
            "req-pend-a",
            "cmd".into(),
            None,
            shared.grants.device_epochs_for(peer_a),
            "s-p2rs5-a2".into(),
            ep_a2,
        )
        .unwrap();
    shared.remote_agents.apply_event(
        peer_a,
        "Peer-A",
        &PeerAgentEventV2 {
            pane_id: "pane-remote-a".into(),
            agent_id: "claude-code".into(),
            generation: "20:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("wait".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let (rx_read, _g_read) = shared
        .pending_requests
        .register_read(peer_a, "req-out-r")
        .unwrap();
    let (rx_write, _g_write) = shared
        .pending_requests
        .register_write(peer_a, "req-out-w")
        .unwrap();
    let now = std::time::Instant::now();
    shared.grant_origins.lock().insert(
        (peer_a.into(), "g-orig-a".into()),
        super::bridge::TrackedRemoteGrantOrigin {
            grant_id: "g-orig-a".into(),
            device_id: peer_a.into(),
            pane_id: "pane-remote-a".into(),
            agent_id: "claude-code".into(),
            generation: "20:1".into(),
            origin: RemoteGrantOrigin::TodoDock {
                todo_id: "todo-a".into(),
            },
            queue_on_grant: true,
            created_at: now,
            expires_at: now + super::bridge::ORIGIN_TTL,
        },
    );

    let mut notice_rx = shared.subscribe_grant_resolved();
    let ui_peer_frames = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let ui_grant_resolved = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let uf = ui_peer_frames.clone();
    fx.app.listen(super::PEER_FRAME_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e.payload()) {
            uf.lock().push(v);
        }
    });
    let ug = ui_grant_resolved.clone();
    fx.app.listen(PEER_GRANT_RESOLVED_EVENT, move |e| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(e.payload()) {
            ug.lock().push(v);
        }
    });

    sender.inner.set_fail_try_send(Some("queue_full"));
    shared.grants.send_or_queue_terminal_grant_resolution(
        &sender_dyn,
        &ctx,
        peer_a,
        mk_sync("g-exhaust-a"),
        Some("s-p2rs5-a2".into()),
        Some(ep_a2),
    );
    for _ in 0..super::grants::RemoteGrantManager::terminal_grant_max_attempts() {
        shared
            .grants
            .flush_terminal_grant_outbox_with_ctx(&sender_dyn, &ctx);
    }

    assert!(shared.registry.get(peer_a).is_some_and(|p| !p.online));
    assert!(shared.remote_agents.list(Some(peer_a)).is_empty());
    assert!(shared.grants.get_pending(&pending_b.grant_id).is_none());
    assert!(!shared.grant_origins.lock().contains_key(peer_a, "g-orig-a"));
    assert_eq!(
        rx_read.await.unwrap(),
        PeerReadResult::Err {
            code: PeerErrorCode::StaleInstance
        }
    );
    assert_eq!(
        rx_write.await.unwrap(),
        PeerWriteResult::Err {
            code: PeerErrorCode::Ambiguous
        }
    );
    let notice = notice_rx.try_recv().unwrap();
    assert_eq!(notice.payload.device_id, peer_a);
    assert_eq!(notice.payload.grant_id, "g-orig-a");
    assert_eq!(
        notice.payload.resolution,
        PeerGrantResolution::WriteFailed {
            code: PeerErrorCode::Ambiguous
        }
    );
    assert!(
        ui_grant_resolved
            .lock()
            .iter()
            .any(|v| v["device_id"] == peer_a && v["grant_id"] == "g-orig-a"),
        "必须向前端派发 peer:grant-resolved: {:?}",
        *ui_grant_resolved.lock()
    );
    assert!(
        ui_peer_frames.lock().iter().any(|v| {
            v["from_device_id"] == peer_a
                && v["direction"] == "local_exec"
                && v["frame"]["type"] == "grant_sync"
                && v["frame"]["grant_id"] == pending_b.grant_id
                && v["frame"]["status"] == "expired"
        }),
        "必须向 B 端前端派发被撤待决授权的本地 Expired 终局帧: {:?}",
        *ui_peer_frames.lock()
    );
    assert!(
        ui_peer_frames.lock().iter().any(|v| {
            v["from_device_id"] == peer_a
                && v["direction"] == "incoming"
                && v["frame"]["type"] == "bye"
                && v["frame"]["synthetic_presence"] == true
        }),
        "必须向 B 端前端补发合成 Bye 帧收敛侧栏投影: {:?}",
        *ui_peer_frames.lock()
    );
    assert!(
        sender
            .inner
            .drain()
            .iter()
            .any(|(dev, f)| dev == peer_a && matches!(f, PeerFrameV2::Bye(_))),
        "必须向对端补发远端 Bye 帧"
    );
}

#[tokio::test]
async fn round5_peer_event_streams_256_lru_eviction_bounds_device_epochs_and_blocks_aba() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    shared.install_grant_resolved_emitter(fx.app.handle());
    shared.install_peer_frame_emitter(fx.app.handle());
    let sender = Arc::new(RecordingPeerSender::default());
    let deps = node_deps_for_shared(&fx, &shared);
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";

    let (_p_tx, p_rx) = broadcast::channel::<PresenceFrame>(8);
    let (_s_tx, s_rx) = watch::channel(TransportStatus::Online);
    let (_sh_tx, sh_rx) = watch::channel(false);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: peer_self.into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "Self".into(),
        shared: shared.clone(),
        sender: sender.clone(),
        node_deps: deps.clone(),
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx: p_rx,
        status_rx: s_rx,
        was_online: true,
        shutdown: sh_rx,
        replay_sink: None,
        #[cfg(test)]
        before_control_hello_hook: None,
        #[cfg(test)]
        before_control_replay_hook: None,
    };

    let mk = |dev: &str, stream: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some(dev.into()),
        target_device_id: Some(peer_self.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(stream, seq, frame)).unwrap(),
    };

    async fn authenticate_device<R: tauri::Runtime>(
        pump: &mut super::events::PeerPump<R>,
        sender: &RecordingPeerSender,
        peer_self: &str,
        dev: &str,
        sid: &str,
    ) {
        let mk_hello = |seq: u64, ack_nonce: Option<String>| AppFrame {
            v: PROTOCOL_VERSION,
            from_device_id: Some(dev.into()),
            target_device_id: Some(peer_self.into()),
            from_client_id: None,
            payload: encode_peer_envelope(&PeerEnvelopeV2::new(
                sid,
                seq,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: dev.into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce,
                }),
            ))
            .unwrap(),
        };
        let _ = sender.drain();
        assert!(pump.handle_app_frame(&mk_hello(1, None)).await);
        pump.drain_control_workers().await;
        if let Some(challenge) = sender.drain().into_iter().find_map(|(d, f)| match f {
            PeerFrameV2::Hello(h) if d == dev => h.challenge_nonce,
            _ => None,
        }) {
            assert!(pump.handle_app_frame(&mk_hello(2, Some(challenge))).await);
            pump.drain_control_workers().await;
        }
    }

    // 1. 首个设备 dev_0 建立流并捕获预淘汰票据；同时保留一个长活活跃设备 dev_pin。
    let dev_0 = "peer-lru-0000";
    let sid_0 = "stream-lru-0000";
    authenticate_device(&mut pump, &sender, peer_self, dev_0, sid_0).await;
    assert!(shared
        .agent_streams
        .lock()
        .matches_open_stream(dev_0, sid_0));
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(dev_0, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    let d0_conn_epoch = shared.write_receipts.current_epoch(dev_0);
    let d0_grant_epochs = shared.grants.device_epochs_for(dev_0);
    let d0_pane_epoch = shared.grants.pane_epoch_for("pane-lru-0");
    let d0_origin_epoch = shared.grant_origins.lock().epoch_for(dev_0);

    let (d0_pending, _) = shared
        .grants
        .create_pending_checked(
            dev_0,
            "pane-lru-0",
            "claude-code",
            "10:1",
            "req-d0-live",
            "cmd".into(),
            None,
            d0_grant_epochs,
            d0_pane_epoch,
            Some(sid_0.into()),
            Some(d0_conn_epoch),
        )
        .unwrap();
    shared.grant_origins.lock().insert(
        (dev_0.into(), "g-d0-live".into()),
        super::bridge::TrackedRemoteGrantOrigin {
            grant_id: "g-d0-live".into(),
            device_id: dev_0.into(),
            pane_id: "pane-lru-0".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::TodoDock {
                todo_id: "todo-d0".into(),
            },
            queue_on_grant: true,
            created_at: std::time::Instant::now(),
            expires_at: std::time::Instant::now() + super::bridge::ORIGIN_TTL,
        },
    );

    let dev_pin = "peer-lru-pinned";
    let sid_pin = "stream-lru-pinned";
    authenticate_device(&mut pump, &sender, peer_self, dev_pin, sid_pin).await;
    let pin_conn_epoch = shared.write_receipts.current_epoch(dev_pin);
    let pin_grant_epochs = shared.grants.device_epochs_for(dev_pin);
    let pin_pane_epoch = shared.grants.pane_epoch_for("pane-lru-pin");
    let pin_origin_epoch = shared.grant_origins.lock().epoch_for(dev_pin);
    shared.write_receipts.seed_completed_for_test(
        dev_pin,
        pin_conn_epoch,
        "req-pin-receipt",
        PeerWriteResult::Ok {
            duplicate_warning: None,
        },
    );
    let (pin_pending, _) = shared
        .grants
        .create_pending_checked(
            dev_pin,
            "pane-lru-pin",
            "claude-code",
            "10:1",
            "req-pin-grant",
            "cmd".into(),
            None,
            pin_grant_epochs,
            pin_pane_epoch,
            Some(sid_pin.into()),
            Some(pin_conn_epoch),
        )
        .unwrap();
    shared.grant_origins.lock().reservations.insert(
        (dev_pin.into(), "req-pin-orig".into()),
        super::bridge::PendingOriginReservation {
            pane_id: "pane-lru-pin".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::TodoDock {
                todo_id: "todo-pin".into(),
            },
            queue_on_grant: true,
            captured_epoch: pin_origin_epoch,
            created_at: std::time::Instant::now(),
        },
    );

    // 2. 通过真实 PeerPump 涌入 1,400 台不同设备，持续触发 256-LRU 淘汰并反复超出 1,024 纪元表上限。
    let mut pin_seq = 3u64;
    for i in 1..1_400usize {
        if i % 128 == 0 {
            // 保持 dev_pin 处于 256-LRU 活跃窗口内
            assert!(
                pump.handle_app_frame(&mk(
                    dev_pin,
                    sid_pin,
                    pin_seq,
                    PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                        pane_id: "pane-lru-pin".into(),
                        agent_id: "claude-code".into(),
                        generation: "10:1".into(),
                        event_kind: PeerAgentEventKind::Busy,
                        access_mode: PeerAccessMode::Control,
                        excerpt: None,
                        cwd: None,
                        project: None,
                        repo_key: None,
                        git_branch: None,
                        instance_number: None,
                        options: vec![],
                        waiting_token: None,
                        status: None,
                        native_observation: None,
                        state_projection: None,
                    }),
                ))
                .await
            );
            pin_seq += 1;
        }

        let dev_i = format!("peer-lru-{i:04}");
        let sid_i = format!("stream-lru-{i:04}");
        authenticate_device(&mut pump, &sender, peer_self, &dev_i, &sid_i).await;
    }

    assert!(
        shared.write_receipts.device_epoch_len() <= super::node::WRITE_RECEIPT_DEVICE_EPOCH_LIMIT
    );
    assert!(
        shared.grant_origins.lock().device_epoch_len() <= super::bridge::ORIGIN_DEVICE_EPOCH_LIMIT
    );
    assert!(shared.grants.epoch_table_lens().0 <= super::grants::GRANT_DEVICE_EPOCH_LIMIT);

    // dev_0 已在淘汰 + 退休后永久失去旧纪元（zero ABA）
    assert!(shared.grants.get_pending(&d0_pending.grant_id).is_none());
    assert!(!shared.grant_origins.lock().contains_key(dev_0, "g-d0-live"));
    assert!(shared.write_receipts.current_epoch(dev_0) > d0_conn_epoch);
    assert!(shared.grants.device_epochs_for(dev_0).1 > d0_grant_epochs.1);
    assert!(shared.grant_origins.lock().epoch_for(dev_0) > d0_origin_epoch);

    let exec = BoundedPeerExecutor::default();
    let _ = sender.drain();
    super::node::dispatch_write_request_with_epoch(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        dev_0.into(),
        d0_conn_epoch,
        PeerWriteRequest {
            request_id: "req-d0-aba-write".into(),
            pane_id: "pane-lru-0".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            op: PeerWriteOp::Input {
                text: Some("stale".into()),
                key: None,
                submit: false,
                queue_on_grant: false,
                require_existing_grant: false,
            },
        },
    );
    let aba_write_rep = sender
        .drain()
        .into_iter()
        .find_map(|(d, f)| match f {
            PeerFrameV2::WriteReply(r) if d == dev_0 && r.request_id == "req-d0-aba-write" => {
                Some(r)
            }
            _ => None,
        })
        .expect("evicted+retired device stale epoch write must synchronously return StaleInstance");
    assert_eq!(
        aba_write_rep.result,
        PeerWriteResult::Err {
            code: PeerErrorCode::StaleInstance
        }
    );
    assert!(
        shared.write_receipts.device_epoch_len() <= super::node::WRITE_RECEIPT_DEVICE_EPOCH_LIMIT
    );

    let aba_grant_err = shared
        .grants
        .create_pending_checked(
            dev_0,
            "pane-lru-0",
            "claude-code",
            "10:1",
            "req-d0-aba-grant",
            "cmd".into(),
            None,
            d0_grant_epochs,
            d0_pane_epoch,
            Some(sid_0.into()),
            Some(d0_conn_epoch),
        )
        .unwrap_err();
    assert_eq!(aba_grant_err, PeerErrorCode::StaleInstance);

    shared.grant_origins.lock().reservations.insert(
        (dev_0.into(), "req-d0-aba-orig".into()),
        super::bridge::PendingOriginReservation {
            pane_id: "pane-lru-0".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            origin: RemoteGrantOrigin::TodoDock {
                todo_id: "todo-aba".into(),
            },
            queue_on_grant: true,
            captured_epoch: d0_origin_epoch,
            created_at: std::time::Instant::now(),
        },
    );
    let promoted_aba = super::bridge::promote_reservation_on_need_grant(
        fx.app.handle(),
        &shared,
        dev_0,
        "req-d0-aba-orig",
        "g-d0-aba-orig",
    )
    .unwrap();
    assert!(
        promoted_aba.is_none(),
        "stale pre-eviction origin reservation must not promote after retirement"
    );
    assert!(!shared
        .grant_origins
        .lock()
        .contains_key(dev_0, "g-d0-aba-orig"));

    // 活跃设备 dev_pin 全程免受无关淘汰影响
    assert_eq!(shared.write_receipts.current_epoch(dev_pin), pin_conn_epoch);
    assert_eq!(shared.grants.device_epochs_for(dev_pin), pin_grant_epochs);
    assert_eq!(
        shared.grant_origins.lock().epoch_for(dev_pin),
        pin_origin_epoch
    );
    let pin_lease = shared
        .grants
        .begin_pending_decision(
            &pin_pending.grant_id,
            Some(dev_pin),
            "pane-lru-pin",
            "claude-code",
            "10:1",
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        shared.grants.commit_pending_with_check(&pin_lease, || true),
        super::grants::CommitPendingOutcome::Committed
    );
    let promoted_pin = super::bridge::promote_reservation_on_need_grant(
        fx.app.handle(),
        &shared,
        dev_pin,
        "req-pin-orig",
        "g-pin-live",
    )
    .unwrap();
    assert!(promoted_pin.is_some());
    assert!(shared
        .grant_origins
        .lock()
        .contains_key(dev_pin, "g-pin-live"));
}

#[test]
fn round5_pane_epoch_churn_bounds_table_blocks_aba_and_preserves_active_pane() {
    let shared = PeerShared::default();
    let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let dev_epochs = shared.grants.device_epochs_for(dev_a);

    // 1. 活跃 pane-active 持有 PendingRemoteGrant，记录其初始 pane_epoch
    let active_pane = "pane-active";
    let active_pane_epoch_before = shared.grants.pane_epoch_for(active_pane);
    let (active_pending, _) = shared
        .grants
        .create_pending_checked(
            dev_a,
            active_pane,
            "claude-code",
            "10:1",
            "req-pane-active",
            "cmd".into(),
            None,
            dev_epochs,
            active_pane_epoch_before,
            None,
            None,
        )
        .unwrap();
    let active_lease = shared
        .grants
        .begin_pending_decision(
            &active_pending.grant_id,
            Some(dev_a),
            active_pane,
            "claude-code",
            "10:1",
        )
        .unwrap()
        .unwrap();

    // 2. pane-revoked 捕获旧 pane_epoch 后被 revoke_tab 关闭
    let revoked_pane = "pane-revoked";
    let revoked_pane_epoch_before = shared.grants.pane_epoch_for(revoked_pane);
    let _ = shared.grants.revoke_tab(revoked_pane, None);

    // 3. 大量无关标签页连续关闭（>1,500 次 revoke_tab）
    for i in 0..1_600usize {
        let _ = shared
            .grants
            .revoke_tab(&format!("pane-churn-{i:04}"), None);
    }

    let (_, pane_table_len) = shared.grants.epoch_table_lens();
    assert!(pane_table_len <= super::grants::GRANT_PANE_EPOCH_LIMIT);
    assert!(shared.grants.pane_epoch_for(revoked_pane) > revoked_pane_epoch_before);

    // pane-revoked 的旧纪元票据在淘汰退休后仍必须被严格拒绝（zero ABA）
    let stale_err = shared
        .grants
        .create_pending_checked(
            dev_a,
            revoked_pane,
            "claude-code",
            "10:1",
            "req-pane-aba",
            "cmd".into(),
            None,
            dev_epochs,
            revoked_pane_epoch_before,
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(stale_err, PeerErrorCode::StaleInstance);

    // 活跃 pane-active 全程保持精确旧 pane_epoch 并顺利落授权
    assert_eq!(
        shared.grants.pane_epoch_for(active_pane),
        active_pane_epoch_before
    );
    assert_eq!(
        shared
            .grants
            .commit_pending_with_check(&active_lease, || true),
        super::grants::CommitPendingOutcome::Committed
    );
    assert!(shared
        .grants
        .is_granted(dev_a, active_pane, "claude-code", "10:1"));
}

#[cfg(unix)]
#[tokio::test]
async fn round5_active_device_protected_under_churn_and_concurrent_stale_rejected() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    shared.install_grant_resolved_emitter(fx.app.handle());
    let sender = Arc::new(RecordingPeerSender::default());
    let deps = node_deps_for_shared(&fx, &shared);

    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let dev_active = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let dev_revoked = "01ARZ3NDEKTSV4RRFFQ69G5FAC";

    let pane_completed = spawn_fake_agent_pane(
        "kimi-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );
    let pane_pending = spawn_fake_agent_pane(
        "claude-code",
        &deps.writers,
        &deps.history,
        &deps.state_registry,
        b"> ",
    );

    let mut devices = BTreeMap::new();
    for d in [dev_active, dev_revoked] {
        devices.insert(
            d.to_owned(),
            PeerDevicePolicy {
                device_name: d.to_owned(),
                mode: PeerAccessMode::Control,
                agents: vec![],
            },
        );
    }
    save_peer_access(
        &deps.access_dir,
        &PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: true,
            devices,
        },
    )
    .unwrap();

    // 1) dev_active 持有未过期 Completed 写回执（pane_completed）
    shared.grants.grant(
        dev_active,
        &pane_completed.tab_id,
        &pane_completed.agent_id,
        &pane_completed.generation,
    );
    let exec = BoundedPeerExecutor::default();
    let active_conn_epoch = shared.write_receipts.current_epoch(dev_active);
    let completed_req = PeerWriteRequest {
        request_id: "req-active-completed".into(),
        pane_id: pane_completed.tab_id.clone(),
        agent_id: pane_completed.agent_id.clone(),
        generation: pane_completed.generation.clone(),
        op: PeerWriteOp::Input {
            text: Some("once".into()),
            key: None,
            submit: false,
            queue_on_grant: false,
            require_existing_grant: false,
        },
    };
    super::node::dispatch_write_request_with_epoch(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        dev_active.into(),
        active_conn_epoch,
        completed_req.clone(),
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if sender.drain().into_iter().any(|(_, f)| {
                matches!(
                    f,
                    PeerFrameV2::WriteReply(r)
                        if r.request_id == "req-active-completed"
                            && matches!(r.result, PeerWriteResult::Ok { .. })
                )
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(pane_completed.written.lock().as_slice(), b"once");

    // 2) dev_active 持有活跃 PendingRemoteGrant（pane_pending）
    let active_grant_epochs = shared.grants.device_epochs_for(dev_active);
    let active_pane_epoch = shared.grants.pane_epoch_for(&pane_pending.tab_id);
    let (active_pending, _) = shared
        .grants
        .create_pending_checked(
            dev_active,
            &pane_pending.tab_id,
            &pane_pending.agent_id,
            &pane_pending.generation,
            "req-active-pending",
            "approved-after-churn".into(),
            Some(kaya_core::remote::peer_agent_access::QueuedRemoteInput {
                text: Some("approved-after-churn".into()),
                key: None,
                submit: false,
            }),
            active_grant_epochs,
            active_pane_epoch,
            None,
            None,
        )
        .unwrap();

    // 3) dev_active 持有活跃 PendingOriginReservation（通过真实 PeerBridge::write_input 挂起在途请求）
    shared.registry.upsert_hello(
        dev_active,
        &PeerHelloV2 {
            device_name: "Active".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    shared.remote_agents.apply_event(
        dev_active,
        "Active",
        &PeerAgentEventV2 {
            pane_id: "pane-remote-active".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            excerpt: Some("ready".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            instance_number: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        },
        1,
    );
    let active_target = shared.remote_agents.list(Some(dev_active)).remove(0);
    let bridge = Arc::new(super::bridge::PeerBridge::with_paid_gate(
        peer_self.into(),
        shared.clone(),
        sender.clone(),
        allow_paid_gate(),
    ));
    let _ = sender.drain();
    let active_origin_fut = tokio::spawn({
        let bridge = bridge.clone();
        async move {
            bridge
                .write_input(
                    &active_target,
                    RemoteWriteInput {
                        text: Some("hi".into()),
                        key: None,
                        submit: false,
                        queue_on_grant: true,
                        origin: RemoteGrantOrigin::TodoDock {
                            todo_id: "todo-active".into(),
                        },
                    },
                )
                .await
        }
    });
    let origin_req_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some((_, PeerFrameV2::WriteRequest(req))) = sender
                .drain()
                .into_iter()
                .find(|(_, f)| matches!(f, PeerFrameV2::WriteRequest(_)))
            {
                break req.request_id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // 4) dev_revoked 在撤权前捕获旧票据，随后立即撤权
    let rev_conn_epoch = shared.write_receipts.current_epoch(dev_revoked);
    let rev_grant_epochs = shared.grants.device_epochs_for(dev_revoked);
    let rev_pane_epoch = shared.grants.pane_epoch_for(&pane_completed.tab_id);
    let rev_origin_epoch = shared.grant_origins.lock().epoch_for(dev_revoked);
    shared.write_receipts.bump_device_epoch(dev_revoked);
    let _ = shared.grants.revoke_device(dev_revoked);
    super::bridge::fail_origins_for_device(fx.app.handle(), &shared, dev_revoked);

    // 5) 并发执行 >1,500 次无关设备抖动与针对 dev_revoked 旧票据的延迟并发重放
    let mut churn_tasks = Vec::new();
    for worker in 0..4usize {
        let app_h = fx.app.handle().clone();
        let shared_w = shared.clone();
        let sender_w = sender.clone();
        let deps_w = deps.clone();
        let exec_w = exec.clone();
        let pane_id_w = pane_completed.tab_id.clone();
        let agent_id_w = pane_completed.agent_id.clone();
        let gen_w = pane_completed.generation.clone();
        churn_tasks.push(tokio::spawn(async move {
            let start = worker * 400;
            let end = start + 400;
            for i in start..end {
                let d = format!("peer-churn-{i:04}");
                shared_w.write_receipts.bump_device_epoch(&d);
                let _ = shared_w.grants.revoke_device(&d);
                super::bridge::fail_origins_for_device(&app_h, &shared_w, &d);

                if i % 40 == 0 {
                    // 并发尝试使用 dev_revoked 撤权前旧票据，每次都必须严格拒绝
                    let stale_req_id = format!("req-rev-concurrent-{i}");
                    super::node::dispatch_write_request_with_epoch(
                        app_h.clone(),
                        &exec_w,
                        sender_w.clone(),
                        shared_w.grants.clone(),
                        deps_w.clone(),
                        dev_revoked.into(),
                        rev_conn_epoch,
                        PeerWriteRequest {
                            request_id: stale_req_id.clone(),
                            pane_id: pane_id_w.clone(),
                            agent_id: agent_id_w.clone(),
                            generation: gen_w.clone(),
                            op: PeerWriteOp::Input {
                                text: Some("evil".into()),
                                key: None,
                                submit: false,
                                queue_on_grant: false,
                                require_existing_grant: false,
                            },
                        },
                    );
                    let err = shared_w
                        .grants
                        .create_pending_checked(
                            dev_revoked,
                            &pane_id_w,
                            &agent_id_w,
                            &gen_w,
                            &format!("g-rev-{i}"),
                            "cmd".into(),
                            None,
                            rev_grant_epochs,
                            rev_pane_epoch,
                            None,
                            None,
                        )
                        .unwrap_err();
                    assert_eq!(err, PeerErrorCode::StaleInstance);

                    let orig_req = format!("orig-rev-{i}");
                    shared_w.grant_origins.lock().reservations.insert(
                        (dev_revoked.into(), orig_req.clone()),
                        super::bridge::PendingOriginReservation {
                            pane_id: pane_id_w.clone(),
                            agent_id: agent_id_w.clone(),
                            generation: gen_w.clone(),
                            origin: RemoteGrantOrigin::TodoDock {
                                todo_id: format!("todo-rev-{i}"),
                            },
                            queue_on_grant: true,
                            captured_epoch: rev_origin_epoch,
                            created_at: std::time::Instant::now(),
                        },
                    );
                    let res = super::bridge::promote_reservation_on_need_grant(
                        &app_h,
                        &shared_w,
                        dev_revoked,
                        &orig_req,
                        &format!("grant-rev-{i}"),
                    )
                    .unwrap();
                    assert!(res.is_none());
                    shared_w
                        .grant_origins
                        .lock()
                        .reservations
                        .remove(&(dev_revoked.into(), orig_req));
                }
                if i % 50 == 0 {
                    tokio::task::yield_now().await;
                }
            }
        }));
    }
    for t in churn_tasks {
        t.await.unwrap();
    }

    assert!(
        shared.write_receipts.device_epoch_len() <= super::node::WRITE_RECEIPT_DEVICE_EPOCH_LIMIT
    );
    assert!(
        shared.grant_origins.lock().device_epoch_len() <= super::bridge::ORIGIN_DEVICE_EPOCH_LIMIT
    );
    assert!(shared.grants.epoch_table_lens().0 <= super::grants::GRANT_DEVICE_EPOCH_LIMIT);

    // 所有并发投递的 dev_revoked WriteRequest 都必须返回 StaleInstance，绝不写 PTY
    let drained_replies = sender.drain();
    let rev_replies: Vec<_> = drained_replies
        .iter()
        .filter_map(|(d, f)| match f {
            PeerFrameV2::WriteReply(r)
                if d == dev_revoked && r.request_id.starts_with("req-rev-concurrent-") =>
            {
                Some(&r.result)
            }
            _ => None,
        })
        .collect();
    assert!(!rev_replies.is_empty());
    assert!(rev_replies.iter().all(|r| {
        **r == PeerWriteResult::Err {
            code: PeerErrorCode::StaleInstance,
        }
    }));

    // 6) 验证 dev_active 的三项在途/未过期状态均安然存活：
    // (a) 重放 Completed 写回执 -> 命中缓存 Ok，绝不二次写 PTY
    super::node::dispatch_write_request_with_epoch(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        dev_active.into(),
        active_conn_epoch,
        completed_req,
    );
    let replay_ok = sender
        .drain()
        .into_iter()
        .find_map(|(d, f)| match f {
            PeerFrameV2::WriteReply(r)
                if d == dev_active && r.request_id == "req-active-completed" =>
            {
                Some(r)
            }
            _ => None,
        })
        .expect("active device replay must still hit cached Completed receipt");
    assert!(matches!(replay_ok.result, PeerWriteResult::Ok { .. }));
    assert_eq!(pane_completed.written.lock().as_slice(), b"once");

    // (b) 批准 PendingRemoteGrant -> 成功写入 pane_pending 并授权
    respond_on_executor(
        Some(fx.app.handle().clone()),
        sender.clone(),
        shared.grants.clone(),
        deps.clone(),
        Some(dev_active),
        &active_pending.grant_id,
        &pane_pending.tab_id,
        &pane_pending.agent_id,
        &pane_pending.generation,
        true,
    )
    .await
    .unwrap();
    assert!(shared.grants.is_granted(
        dev_active,
        &pane_pending.tab_id,
        &pane_pending.agent_id,
        &pane_pending.generation
    ));
    assert_eq!(
        pane_pending.written.lock().as_slice(),
        b"approved-after-churn"
    );

    // (c) 推进 PendingOriginReservation -> 正常晋升 NeedGrant
    assert!(shared.pending_requests.resolve_write(
        dev_active,
        &origin_req_id,
        PeerWriteResult::NeedGrant {
            grant_id: "g-active-survived".into(),
            preview: "hi".into(),
        },
    ));
    let origin_outcome = active_origin_fut.await.unwrap().unwrap();
    assert!(matches!(
        origin_outcome,
        RemoteWriteOutcome::NeedGrant { ref grant_id, .. } if grant_id == "g-active-survived"
    ));
    assert!(shared
        .grant_origins
        .lock()
        .contains_key(dev_active, "g-active-survived"));
}

#[tokio::test]
async fn round5_clear_empties_all_four_epoch_tables_and_rejects_pre_clear_tickets_concurrently() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let deps = node_deps_for_shared(&fx, &shared);

    // 先往 4 张纪元表写入大量记录，并同时捕获已 bump 键与未 bump 键（隐式停在 floor）的清零前票据
    for i in 0..600usize {
        let dev = format!("peer-preclear-{i:04}");
        let pane = format!("pane-preclear-{i:04}");
        shared.write_receipts.bump_device_epoch(&dev);
        shared.grant_origins.lock().bump_device_epoch(&dev);
        let _ = shared.grants.revoke_device(&dev);
        let _ = shared.grants.revoke_tab(&pane, None);
    }

    let dev_explicit = "peer-preclear-0010";
    let dev_implicit = "01ARZ3NDEKTSV4RRFFQ69G5FAD";
    let pane_explicit = "pane-preclear-0010";
    let pane_implicit = "pane-preclear-implicit";

    let pre_tickets =
        [(dev_explicit, pane_explicit), (dev_implicit, pane_implicit)].map(|(d, p)| {
            (
                d.to_owned(),
                p.to_owned(),
                shared.write_receipts.current_epoch(d),
                shared.grants.device_epochs_for(d),
                shared.grants.pane_epoch_for(p),
                shared.grant_origins.lock().epoch_for(d),
            )
        });

    // 还持有一个清零前建立的在途租约
    let (pre_pending, _) = shared
        .grants
        .create_pending_checked(
            dev_implicit,
            pane_implicit,
            "claude-code",
            "10:1",
            "req-preclear-lease",
            "cmd".into(),
            None,
            pre_tickets[1].3,
            pre_tickets[1].4,
            None,
            None,
        )
        .unwrap();
    let pre_lease = shared
        .grants
        .begin_pending_decision(
            &pre_pending.grant_id,
            Some(dev_implicit),
            pane_implicit,
            "claude-code",
            "10:1",
        )
        .unwrap()
        .unwrap();

    // 触发全量清空（写回执、授权台账、起源台账）
    shared.clear_all();

    assert_eq!(shared.write_receipts.device_epoch_len(), 0);
    assert_eq!(shared.grant_origins.lock().device_epoch_len(), 0);
    assert_eq!(shared.grants.epoch_table_lens(), (0, 0));
    assert_eq!(
        shared.grants.commit_pending_with_check(&pre_lease, || true),
        super::grants::CommitPendingOutcome::AlreadyRevoked
    );

    // 多任务并发验证：清零前所有旧票据无论是否曾显式入表，全部严格被拒；清零后新纪元票据正常工作
    let exec = BoundedPeerExecutor::default();
    let mut tasks = Vec::new();
    for (idx, (dev, pane, old_conn, old_gdev, old_gpane, old_orig)) in
        pre_tickets.into_iter().enumerate()
    {
        for round in 0..8usize {
            let app_h = fx.app.handle().clone();
            let shared_t = shared.clone();
            let sender_t = sender.clone();
            let deps_t = deps.clone();
            let exec_t = exec.clone();
            let dev_t = dev.clone();
            let pane_t = pane.clone();
            tasks.push(tokio::spawn(async move {
                assert!(shared_t.write_receipts.current_epoch(&dev_t) > old_conn);
                assert!(shared_t.grants.device_epochs_for(&dev_t).1 > old_gdev.1);
                assert!(shared_t.grants.pane_epoch_for(&pane_t) > old_gpane);
                assert!(shared_t.grant_origins.lock().epoch_for(&dev_t) > old_orig);

                let req_id = format!("req-preclear-w-{idx}-{round}");
                super::node::dispatch_write_request_with_epoch(
                    app_h.clone(),
                    &exec_t,
                    sender_t.clone(),
                    shared_t.grants.clone(),
                    deps_t,
                    dev_t.clone(),
                    old_conn,
                    PeerWriteRequest {
                        request_id: req_id.clone(),
                        pane_id: pane_t.clone(),
                        agent_id: "claude-code".into(),
                        generation: "10:1".into(),
                        op: PeerWriteOp::Input {
                            text: Some("stale".into()),
                            key: None,
                            submit: false,
                            queue_on_grant: false,
                            require_existing_grant: false,
                        },
                    },
                );
                assert!(sender_t.drain().into_iter().any(|(d, f)| matches!(
                    f,
                    PeerFrameV2::WriteReply(r)
                        if d == dev_t
                            && r.request_id == req_id
                            && r.result == PeerWriteResult::Err { code: PeerErrorCode::StaleInstance }
                )));

                assert_eq!(
                    shared_t
                        .grants
                        .create_pending_checked(
                            &dev_t,
                            &pane_t,
                            "claude-code",
                            "10:1",
                            &format!("req-preclear-g-{idx}-{round}"),
                            "cmd".into(),
                            None,
                            old_gdev,
                            old_gpane,
                            None,
                            None,
                        )
                        .unwrap_err(),
                    PeerErrorCode::StaleInstance
                );

                let orig_req = format!("orig-preclear-{idx}-{round}");
                shared_t.grant_origins.lock().reservations.insert(
                    (dev_t.clone(), orig_req.clone()),
                    super::bridge::PendingOriginReservation {
                        pane_id: pane_t,
                        agent_id: "claude-code".into(),
                        generation: "10:1".into(),
                        origin: RemoteGrantOrigin::TodoDock {
                            todo_id: format!("todo-pc-{idx}-{round}"),
                        },
                        queue_on_grant: true,
                        captured_epoch: old_orig,
                        created_at: std::time::Instant::now(),
                    },
                );
                let promoted = super::bridge::promote_reservation_on_need_grant(
                    &app_h,
                    &shared_t,
                    &dev_t,
                    &orig_req,
                    &format!("g-pc-{idx}-{round}"),
                )
                .unwrap();
                assert!(promoted.is_none());
                shared_t
                    .grant_origins
                    .lock()
                    .reservations
                    .remove(&(dev_t, orig_req));
            }));
        }
    }
    for t in tasks {
        t.await.unwrap();
    }

    // 清零后新纪元可正常建授权
    let post_dev_epochs = shared.grants.device_epochs_for(dev_implicit);
    let post_pane_epoch = shared.grants.pane_epoch_for(pane_implicit);
    assert!(shared
        .grants
        .create_pending_checked(
            dev_implicit,
            pane_implicit,
            "claude-code",
            "10:1",
            "req-postclear-ok",
            "cmd".into(),
            None,
            post_dev_epochs,
            post_pane_epoch,
            None,
            None,
        )
        .is_ok());
}

/// 回归锁（#1 + C1/#13 B 端闭环）：`dispatch_read_request(Report)` 在以下三种空场景下均须返回
/// `PEER_REPORT_EMPTY_HINT`（含 `"terminal_read"`、≤ 1024 字节、零基线前 secret 泄露）：
/// 1. 缺失基线（或 owner 不匹配）；
/// 2. 基线已建立但基线后 0 字节新增（磁盘上已有基线前 secret）；
/// 3. 基线后仅有纯 ANSI / 空白字节（清洗后为空）。
#[cfg(unix)]
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn dispatch_read_request_report_returns_terminal_read_hint_when_empty_or_unestablished() {
    use kaya_core::remote::peer_protocol::PEER_REPORT_EMPTY_HINT;

    struct HomeRestore {
        prev_home: Option<String>,
        prev_up: Option<String>,
    }
    impl Drop for HomeRestore {
        fn drop(&mut self) {
            match &self.prev_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.prev_up {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
    }

    struct ChannelPeerSender {
        tx: tokio::sync::mpsc::UnboundedSender<(String, PeerFrameV2)>,
    }
    impl PeerSender for ChannelPeerSender {
        fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
            let _ = self.try_send_to(target_device_id, frame);
        }
        fn try_send_to(&self, target_device_id: &str, frame: PeerFrameV2) -> Result<(), String> {
            self.tx
                .send((target_device_id.to_owned(), frame))
                .map_err(|e| e.to_string())
        }
        fn send_to_checked(
            &self,
            target_device_id: &str,
            frame: PeerFrameV2,
            guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
        ) -> Result<(), String> {
            if let Some(g) = guard {
                if !g() {
                    return Err("pre_send_guard_rejected".into());
                }
            }
            self.try_send_to(target_device_id, frame)
        }
        fn purge_queued_for(&self, _target_device_id: &str, _pane_id: Option<&str>) {}
    }

    let _home_lock = crate::HOME_LOCK.lock();
    let fx = peer_fixture();
    let _restore = HomeRestore {
        prev_home: std::env::var("HOME").ok(),
        prev_up: std::env::var("USERPROFILE").ok(),
    };
    std::env::set_var("HOME", &fx.home);
    std::env::set_var("USERPROFILE", &fx.home);

    let dev_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_reg = kaya_core::remote::peer_registry::PeerRegistry::new();
    let deps = node_deps_for(&fx, peer_reg);
    save_peer_access(
        &deps.access_dir,
        &access_cfg_for(dev_a, PeerAccessMode::Observe, vec!["claude-code"]),
    )
    .unwrap();

    let pane = spawn_fake_agent_pane(
        "claude-code",
        &fx.llm_writers,
        &fx.llm_history,
        &fx.agent_registry,
        b"claude ready\r\n",
    );
    let owner_id = fx
        .llm_writers
        .write_domain(&pane.tab_id)
        .expect("writer entry exists")
        .0
        .registration_id()
        .to_owned();

    let pre_secret = "PRE_BASELINE_SECRET_DO_NOT_LEAK_998877";
    append_scrollback_impl(&pane.tab_id, format!("{pre_secret}\n").as_bytes()).unwrap();

    let executor = Arc::new(BoundedPeerExecutor::default());
    let (frame_tx, frame_rx) = tokio::sync::mpsc::unbounded_channel();
    let sender = Arc::new(ChannelPeerSender { tx: frame_tx });
    let frame_rx = Arc::new(tokio::sync::Mutex::new(frame_rx));

    let fetch_report = |req_id: &str| {
        let executor = executor.clone();
        let sender = sender.clone();
        let frame_rx = frame_rx.clone();
        let deps = deps.clone();
        let pane_id = pane.tab_id.clone();
        let agent_id = pane.agent_id.clone();
        let generation = pane.generation.clone();
        let req_id_owned = req_id.to_owned();
        async move {
            dispatch_read_request(
                &executor,
                sender,
                deps,
                dev_a.into(),
                PeerReadRequest {
                    request_id: req_id_owned.clone(),
                    pane_id,
                    agent_id,
                    generation,
                    op: PeerReadOp::Report,
                    tail_kb: Some(1),
                    strict_scrub: true,
                },
            );
            let mut rx = frame_rx.lock().await;
            let frame = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let (_, f) = rx.recv().await.expect("sender closed before reply");
                    if matches!(&f, PeerFrameV2::ReadReply(r) if r.request_id == req_id_owned) {
                        return f;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for ReadReply {req_id_owned}"));
            match frame {
                PeerFrameV2::ReadReply(PeerReadReply {
                    result:
                        PeerReadResult::Ok {
                            text, truncated, ..
                        },
                    ..
                }) => (text, truncated),
                other => panic!("expected ReadReply::Ok for {req_id_owned}, got {other:?}"),
            }
        }
    };

    // 1. 缺失基线 -> 返回 PEER_REPORT_EMPTY_HINT（含 terminal_read，<=1024B，零 secret）。
    let (text1, trunc1) = fetch_report("rep-no-baseline").await;
    assert_eq!(text1, PEER_REPORT_EMPTY_HINT);
    assert!(text1.contains("terminal_read"));
    assert!(text1.len() <= 1024);
    assert!(!text1.contains(pre_secret));
    assert!(!trunc1);

    // 2. owner 不匹配 -> 同样 fail-closed 返回 PEER_REPORT_EMPTY_HINT，零 secret。
    crate::interaction_watch_tauri::record_generation_scrollback_baseline_for_session(
        &pane.tab_id,
        Some("foreign-owner-id"),
        &pane.generation,
        None,
    );
    let (text_mismatch, trunc_mismatch) = fetch_report("rep-owner-mismatch").await;
    assert_eq!(text_mismatch, PEER_REPORT_EMPTY_HINT);
    assert!(!text_mismatch.contains(pre_secret));
    assert!(!trunc_mismatch);

    // 3. 正确 owner 建立基线但基线后 0 字节 -> 返回 PEER_REPORT_EMPTY_HINT，零 secret。
    crate::interaction_watch_tauri::record_generation_scrollback_baseline_for_session(
        &pane.tab_id,
        Some(&owner_id),
        &pane.generation,
        None,
    );
    let (text2, trunc2) = fetch_report("rep-zero-bytes").await;
    assert_eq!(text2, PEER_REPORT_EMPTY_HINT);
    assert!(text2.contains("terminal_read"));
    assert!(text2.len() <= 1024);
    assert!(!text2.contains(pre_secret));
    assert!(!trunc2);

    // 4. 基线后仅有纯 ANSI / 空白字节 -> 清洗后为空，返回 PEER_REPORT_EMPTY_HINT，零 secret。
    append_scrollback_impl(&pane.tab_id, b"\x1b[32m\x1b[0m   \r\n").unwrap();
    let (text3, trunc3) = fetch_report("rep-ansi-only").await;
    assert_eq!(text3, PEER_REPORT_EMPTY_HINT);
    assert!(text3.contains("terminal_read"));
    assert!(text3.len() <= 1024);
    assert!(!text3.contains(pre_secret));
    assert!(!trunc3);

    // 5. 正向对照：基线后真实输出正常返回且绝不包含基线前 secret。
    append_scrollback_impl(&pane.tab_id, b"POST_BASELINE_REAL_LINE\n").unwrap();
    let (text4, _) = fetch_report("rep-real-line").await;
    assert!(text4.contains("POST_BASELINE_REAL_LINE"), "{text4}");
    assert!(!text4.contains(pre_secret), "{text4}");

    clear_generation_scrollback_baseline(&pane.tab_id);
    delete_scrollback_impl(&pane.tab_id).unwrap();
}

/// 回归锁（#3）：跨设备待决单满额创建返回 `Err(Busy)` 时，仍必须回收已过期条目的 `pending_meta`
/// 并通过 outbox 链路向对应对端与本地 UI 广播 `GrantSync::Resolved(Expired)`，同时绝不对
/// `write_started == true` 的过期条目误报 `Expired`。
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn pr223_fix3_full_capacity_write_request_still_delivers_expired_grants_and_cleans_meta() {
    use kaya_core::remote::peer_agent_access::{MAX_GRANTS_PER_DEVICE, PENDING_GRANT_TTL};

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAC";
    let peer_c = "01ARZ3NDEKTSV4RRFFQ69G5FAD";

    let mut devices = BTreeMap::new();
    for (id, name) in [(peer_a, "A"), (peer_b, "B"), (peer_c, "C")] {
        devices.insert(
            id.to_owned(),
            PeerDevicePolicy {
                device_name: name.to_owned(),
                mode: PeerAccessMode::Control,
                agents: vec![],
            },
        );
    }
    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: true,
            devices,
        },
    )
    .unwrap();

    let pane = spawn_fake_agent_pane(
        "claude-code",
        &fx.llm_writers,
        &fx.llm_history,
        &fx.agent_registry,
        b"ready\r\n",
    );

    let ui_events: Arc<FastMutex<Vec<serde_json::Value>>> = Arc::new(FastMutex::new(Vec::new()));
    let ui_cap = ui_events.clone();
    let _unlisten = fx.app.listen(PEER_FRAME_EVENT, move |ev| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(ev.payload()) {
            ui_cap.lock().push(v);
        }
    });

    let (_pres_tx, presence_rx) = broadcast::channel(8);
    let (_st_tx, status_rx) = watch::channel(TransportStatus::Online);
    let (_sd_tx, shutdown_rx) = watch::channel(false);
    let mut pump = super::events::PeerPump {
        app: fx.app.handle().clone(),
        self_device_id: peer_self.into(),
        device_path: std::path::PathBuf::from(&fx.home).join("device.json"),
        fallback_device_name: "Self".into(),
        shared: shared.clone(),
        sender: sender.clone(),
        node_deps: node_deps_for_shared(&fx, &shared),
        executor: BoundedPeerExecutor::default(),
        control_workers: super::events::PeerControlPool::default(),
        presence_rx,
        status_rx,
        was_online: true,
        shutdown: shutdown_rx.clone(),
        replay_sink: None,
        before_control_hello_hook: None,
        before_control_replay_hook: None,
    };
    pump.activate_display(shutdown_rx);

    let mk = |from: &str, sid: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(from.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(sid, seq, frame)).unwrap(),
    };

    for (dev, sid, name) in [
        (peer_a, "sA", "Peer-A"),
        (peer_b, "sB", "Peer-B"),
        (peer_c, "sC", "Peer-C"),
    ] {
        assert!(
            pump.handle_app_frame(&mk(
                dev,
                sid,
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: name.into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
        );
    }
    pump.drain_control_workers().await;
    let _ = sender.drain();
    ui_events.lock().clear();

    async fn submit_write(
        pump: &mut super::events::PeerPump<tauri::test::MockRuntime>,
        sender: &Arc<RecordingPeerSender>,
        pane: &LiveAgentPane,
        dev: &str,
        sid: &str,
        seq: u64,
        req_id: &str,
    ) -> PeerWriteResult {
        let frame = AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: None,
            from_device_id: Some(dev.to_owned()),
            from_client_id: None,
            payload: encode_peer_envelope(&PeerEnvelopeV2::new(
                sid,
                seq,
                PeerFrameV2::WriteRequest(PeerWriteRequest {
                    request_id: req_id.to_owned(),
                    pane_id: pane.tab_id.clone(),
                    agent_id: pane.agent_id.clone(),
                    generation: pane.generation.clone(),
                    op: PeerWriteOp::Input {
                        text: Some(format!("cmd-{req_id}")),
                        key: None,
                        submit: false,
                        queue_on_grant: false,
                        require_existing_grant: false,
                    },
                }),
            ))
            .unwrap(),
        };
        assert!(pump.handle_app_frame(&frame).await);
        sender
            .wait_matching(|(d, f)| match f {
                PeerFrameV2::WriteReply(r) if d == dev && r.request_id == req_id => {
                    Some(r.result.clone())
                }
                _ => None,
            })
            .await
    }

    // 1) peer_b 创建 g-b-exp，peer_c 创建 g-c-started 并标记 write_started = true。
    let g_b_exp = match submit_write(&mut pump, &sender, &pane, peer_b, "sB", 2, "req-b-exp").await
    {
        PeerWriteResult::NeedGrant { grant_id, .. } => grant_id,
        other => panic!("expected NeedGrant for peer_b, got {other:?}"),
    };
    let g_c_started =
        match submit_write(&mut pump, &sender, &pane, peer_c, "sC", 2, "req-c-started").await {
            PeerWriteResult::NeedGrant { grant_id, .. } => grant_id,
            other => panic!("expected NeedGrant for peer_c, got {other:?}"),
        };
    let lease_c = shared
        .grants
        .begin_pending_decision_bound(
            &g_c_started,
            Some(peer_c),
            &pane.tab_id,
            &pane.agent_id,
            &pane.generation,
            Some(&pump.node_deps),
            Some("sC"),
        )
        .unwrap()
        .expect("lease for peer_c must exist");
    assert!(shared
        .grants
        .mark_lease_write_started_if_valid(&pump.node_deps, &lease_c));

    // 2) 推进至 PENDING_GRANT_TTL - 10s，填满 peer_a 的 MAX_GRANTS_PER_DEVICE（16 条），
    //    再推进 15s 使 B 与 C 过期、而 A 的 16 条仍存活。
    tokio::time::advance(PENDING_GRANT_TTL - Duration::from_secs(10)).await;
    for i in 0..MAX_GRANTS_PER_DEVICE {
        let res = submit_write(
            &mut pump,
            &sender,
            &pane,
            peer_a,
            "sA",
            (i as u64) + 2,
            &format!("req-a-{i}"),
        )
        .await;
        assert!(
            matches!(res, PeerWriteResult::NeedGrant { .. }),
            "slot {i} should succeed: {res:?}"
        );
    }
    assert_eq!(shared.grants.pending_count(), MAX_GRANTS_PER_DEVICE + 2);
    assert_eq!(shared.grants.pending_meta_len(), MAX_GRANTS_PER_DEVICE + 2);
    let _ = sender.drain();
    ui_events.lock().clear();

    tokio::time::advance(Duration::from_secs(15)).await;

    // 3) 注入一次 BufferFull 覆盖 outbox 入队路径，再提交 peer_a 第 17 条 WriteRequest。
    sender.push_script(Err("buffer_full".into()));
    let over_res = submit_write(
        &mut pump,
        &sender,
        &pane,
        peer_a,
        "sA",
        (MAX_GRANTS_PER_DEVICE as u64) + 2,
        "req-a-17th",
    )
    .await;
    assert_eq!(
        over_res,
        PeerWriteResult::Err {
            code: PeerErrorCode::Busy
        }
    );

    // 命中 BufferFull 的 peer_b 过期通知已进入 outbox，且本地 UI 已即时收到 local_exec grant_sync(expired)。
    assert_eq!(
        shared.grants.outbox_len(),
        1,
        "BufferFull 时 peer_b 的 Expired 终态必须进入 outbox 等待重试"
    );
    {
        let emitted = ui_events.lock();
        assert!(
            emitted.iter().any(|ev| {
                ev["from_device_id"] == peer_b
                    && ev["direction"] == "local_exec"
                    && ev["frame"]["type"] == "grant_sync"
                    && ev["frame"]["grant_id"] == g_b_exp
                    && ev["frame"]["action"] == "resolved"
                    && ev["frame"]["status"] == "expired"
            }),
            "本地 UI 必须收到 peer_b 的 grant_sync(expired): {emitted:?}"
        );
        assert!(
            !emitted.iter().any(|ev| {
                ev["frame"]["type"] == "grant_sync" && ev["frame"]["grant_id"] == g_c_started
            }),
            "write_started 条目绝不可向本地 UI 广播 Expired: {emitted:?}"
        );
    }

    // 推进暂停时钟驱动 outbox 重试送达 peer_b，并校验 outbox 归零、peer_c 零 Expired、pending_meta 零泄漏。
    tokio::time::advance(Duration::from_millis(50)).await;
    let exp_sync = sender
        .wait_matching(|(d, f)| match f {
            PeerFrameV2::GrantSync(gs) if d == peer_b && gs.grant_id == g_b_exp => Some(gs.clone()),
            _ => None,
        })
        .await;
    assert!(matches!(
        exp_sync.action,
        PeerGrantAction::Resolved(PeerGrantResolution::Expired)
    ));
    assert_eq!(shared.grants.outbox_len(), 0);

    let leftover = sender.drain();
    assert!(
        !leftover.iter().any(|(d, f)| {
            d == peer_c
                && matches!(
                    f,
                    PeerFrameV2::GrantSync(gs) if gs.grant_id == g_c_started
                )
        }),
        "write_started 条目绝不可向对端广播 Expired: {leftover:?}"
    );
    assert_eq!(shared.grants.pending_count(), MAX_GRANTS_PER_DEVICE);
    assert_eq!(shared.grants.pending_meta_len(), MAX_GRANTS_PER_DEVICE);
}

/// 跨平台回归锁（#3 / Windows CI）：无需伪 PTY，直接校验 `create_pending_checked_with_access`
/// 满额返回 `Busy` 时仍原子清理已过期条目与 `pending_meta`，并静默已 `write_started` 条目。
#[tokio::test(start_paused = true)]
async fn pr223_fix3_create_pending_checked_with_access_busy_cleans_expired_and_pending_meta() {
    use kaya_core::remote::peer_access::load_peer_access_with_stamp;
    use kaya_core::remote::peer_agent_access::{MAX_GRANTS_PER_DEVICE, PENDING_GRANT_TTL};
    use std::sync::atomic::AtomicU64;

    let dir = tempfile::tempdir().unwrap();
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_c = "01ARZ3NDEKTSV4RRFFQ69G5FAC";

    let mut devices = BTreeMap::new();
    for dev in [peer_a, peer_b, peer_c] {
        devices.insert(
            dev.to_owned(),
            PeerDevicePolicy {
                device_name: dev.to_owned(),
                mode: PeerAccessMode::Control,
                agents: vec![],
            },
        );
    }
    save_peer_access(
        dir.path(),
        &PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: true,
            devices,
        },
    )
    .unwrap();
    let (_cfg, stamp) = load_peer_access_with_stamp(dir.path()).unwrap();
    let access_epoch = AtomicU64::new(0);
    let grants = RemoteGrantManager::default();
    let pane_epoch = grants.pane_epoch_for("tab-xp");

    let g_b_exp = grants
        .create_pending_checked_with_access(
            peer_b,
            "tab-xp",
            "claude-code",
            "10:1",
            "req-b-xp",
            "cmd-b".into(),
            None,
            grants.device_epochs_for(peer_b),
            pane_epoch,
            Some("sB".into()),
            Some(1),
            &access_epoch,
            0,
            dir.path(),
            &stamp,
        )
        .created
        .expect("peer_b pending grant")
        .grant_id;
    let g_c_started = grants
        .create_pending_checked_with_access(
            peer_c,
            "tab-xp",
            "claude-code",
            "10:1",
            "req-c-xp",
            "cmd-c".into(),
            None,
            grants.device_epochs_for(peer_c),
            pane_epoch,
            Some("sC".into()),
            Some(1),
            &access_epoch,
            0,
            dir.path(),
            &stamp,
        )
        .created
        .expect("peer_c pending grant")
        .grant_id;
    let lease_c = grants
        .begin_pending_decision(&g_c_started, Some(peer_c), "tab-xp", "claude-code", "10:1")
        .unwrap()
        .expect("lease for peer_c");
    assert!(grants.mark_lease_write_started_if_valid_locked_only(&lease_c));

    tokio::time::advance(PENDING_GRANT_TTL - Duration::from_secs(10)).await;
    for i in 0..MAX_GRANTS_PER_DEVICE {
        let out = grants.create_pending_checked_with_access(
            peer_a,
            "tab-xp",
            "claude-code",
            "10:1",
            &format!("req-a-xp-{i}"),
            format!("cmd-a-{i}"),
            None,
            grants.device_epochs_for(peer_a),
            pane_epoch,
            Some("sA".into()),
            Some(1),
            &access_epoch,
            0,
            dir.path(),
            &stamp,
        );
        assert!(
            out.created.is_ok(),
            "slot {i} must succeed: {:?}",
            out.created
        );
    }
    assert_eq!(grants.pending_count(), MAX_GRANTS_PER_DEVICE + 2);
    assert_eq!(grants.pending_meta_len(), MAX_GRANTS_PER_DEVICE + 2);

    tokio::time::advance(Duration::from_secs(15)).await;
    let busy_out = grants.create_pending_checked_with_access(
        peer_a,
        "tab-xp",
        "claude-code",
        "10:1",
        "req-a-xp-overflow",
        "cmd-overflow".into(),
        None,
        grants.device_epochs_for(peer_a),
        pane_epoch,
        Some("sA".into()),
        Some(1),
        &access_epoch,
        0,
        dir.path(),
        &stamp,
    );
    assert_eq!(busy_out.created, Err(PeerErrorCode::Busy));
    assert_eq!(busy_out.expired.len(), 1);
    assert_eq!(busy_out.expired[0].grant_id, g_b_exp);
    assert_eq!(grants.pending_count(), MAX_GRANTS_PER_DEVICE);
    assert_eq!(grants.pending_meta_len(), MAX_GRANTS_PER_DEVICE);
}

/// 回归锁（#6）：控制池 pending 达到 256 上限时绝不静默淘汰已有设备的握手/nonce 意图，
/// 而是标记有界 `resync_needed` 并在排空后分批补齐全部 300 台在线对端的 `Hello` 与 `AgentEvent`。
#[tokio::test]
async fn pr223_fix6_control_pool_overflow_preserves_pending_and_converges_all_300_peers() {
    use std::collections::HashSet;

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let total_peers = super::events::MAX_PENDING_CONTROL_DEVICES + 44;

    let mut devices = BTreeMap::new();
    for i in 0..total_peers {
        let dev = format!("dev-{i:03}");
        devices.insert(
            dev.clone(),
            PeerDevicePolicy {
                device_name: dev,
                mode: PeerAccessMode::Observe,
                agents: vec![],
            },
        );
    }
    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: true,
            devices,
        },
    )
    .unwrap();

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    seed(
        &llm.agent_state_registry,
        "pane-cap",
        "claude-code",
        AgentRunState::Idle,
        "ready".into(),
        vec![],
        None,
    );
    reconcile_observed_instance(
        &llm.agent_state_registry,
        "pane-cap",
        "claude-code",
        Some("10:1"),
    );

    let (_st_tx, status_rx) = watch::channel(TransportStatus::Online);
    struct DummyT(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for DummyT {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(&self, _: AppFrame) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
            broadcast::channel(4).1
        }
        fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame> {
            broadcast::channel(4).1
        }
    }
    let transport: Arc<dyn kaya_core::remote::transport::RemoteTransport> =
        Arc::new(DummyT(status_rx));
    let mut assembled = super::assemble_with_sender(
        fx.app.handle(),
        sender.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Self",
    );

    // 占满全部 16 个全局 replay 槽位与 16 个全局 hello 槽位，使后续入队意图停留在 pending 中。
    let mut permits = Vec::new();
    for i in 0..super::events::MAX_CONTROL_INFLIGHT_GLOBAL {
        permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(&format!("hold-r-{i}"), true)
                .expect("acquire global replay slot"),
        );
    }
    for i in 0..super::events::MAX_CONTROL_INFLIGHT_GLOBAL {
        permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(&format!("hold-h-{i}"), false)
                .expect("acquire global hello slot"),
        );
    }

    // dev-000 最先以携带 challenge_nonce 的显式 Hello 入队（排在队列最前端，验证溢出绝不淘汰该握手意图）。
    let dev0_hello = AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some("dev-000".into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            "s-dev-000",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "dev-000".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: Some("nonce-dev-000".into()),
                ack_nonce: None,
            }),
        ))
        .unwrap(),
    };
    assert!(assembled.pump.handle_app_frame(&dev0_hello).await);

    for i in 1..total_peers {
        let dev = format!("dev-{i:03}");
        assembled.pump.handle_presence(&PresenceFrame {
            v: PROTOCOL_VERSION,
            device_id: dev.clone(),
            online: true,
            meta: Some(PresenceMeta {
                device_name: dev,
                app_version: "3.3.6".into(),
            }),
        });
    }

    assert_eq!(
        assembled.pump.control_workers.pending_len(),
        super::events::MAX_PENDING_CONTROL_DEVICES
    );
    assert_eq!(assembled.pump.control_workers.overflow_events(), 44);

    // 释放所有槽位并等待控制池 + 有界分批 resync 全部排空收敛。
    drop(permits);
    tokio::time::timeout(
        // 每台设备都必须真实读取策略并重放；全量测试并发时为磁盘竞争留出余量。
        Duration::from_secs(30),
        assembled.pump.drain_control_workers(),
    )
    .await
    .expect("控制池与 resync 应在有限时间内完全排空");

    let frames = sender.drain();
    let mut hello_devs = HashSet::new();
    let mut replay_devs = HashSet::new();
    let mut dev0_got_ack = false;
    for (dev, frame) in frames {
        match frame {
            PeerFrameV2::Hello(h) => {
                if dev == "dev-000" && h.ack_nonce.as_deref() == Some("nonce-dev-000") {
                    dev0_got_ack = true;
                }
                hello_devs.insert(dev);
            }
            PeerFrameV2::AgentEvent(ev) if ev.pane_id == "pane-cap" => {
                replay_devs.insert(dev);
            }
            _ => {}
        }
    }

    assert!(
        dev0_got_ack,
        "队首 dev-000 的 challenge_nonce 必须保留并回填 ack_nonce"
    );
    assert_eq!(hello_devs.len(), total_peers);
    assert_eq!(replay_devs.len(), total_peers);
    for i in 0..total_peers {
        let dev = format!("dev-{i:03}");
        assert!(hello_devs.contains(&dev), "{dev} 缺失 Hello");
        assert!(
            replay_devs.contains(&dev),
            "{dev} 缺失 AgentEvent(pane-cap)"
        );
    }
    assert_eq!(assembled.pump.control_workers.pending_len(), 0);
}

/// 回归锁（#6）：控制池发生溢出标记 `resync_needed = true` 后触发 `shutdown = true`，
/// 释放槽位后 `drain_control_workers()` 立即返回且零 resync/hello/replay 帧发出。
#[tokio::test]
async fn pr223_fix6_control_pool_shutdown_during_pending_resync_emits_zero_frames() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    let (_st_tx, status_rx) = watch::channel(TransportStatus::Online);
    struct DummyT(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for DummyT {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(&self, _: AppFrame) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
            broadcast::channel(4).1
        }
        fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame> {
            broadcast::channel(4).1
        }
    }
    let transport: Arc<dyn kaya_core::remote::transport::RemoteTransport> =
        Arc::new(DummyT(status_rx));
    let mut assembled = super::assemble_with_sender(
        fx.app.handle(),
        sender.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Self",
    );
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    assembled.pump.activate_display(shutdown_rx);

    let mut permits = Vec::new();
    for i in 0..super::events::MAX_CONTROL_INFLIGHT_GLOBAL {
        permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(&format!("shut-r-{i}"), true)
                .unwrap(),
        );
        permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(&format!("shut-h-{i}"), false)
                .unwrap(),
        );
    }

    for i in 0..(super::events::MAX_PENDING_CONTROL_DEVICES + 20) {
        let dev = format!("dev-sd-{i:03}");
        assembled.pump.handle_presence(&PresenceFrame {
            v: PROTOCOL_VERSION,
            device_id: dev.clone(),
            online: true,
            meta: Some(PresenceMeta {
                device_name: dev,
                app_version: "3.3.6".into(),
            }),
        });
    }
    assert_eq!(
        assembled.pump.control_workers.pending_len(),
        super::events::MAX_PENDING_CONTROL_DEVICES
    );
    assert_eq!(assembled.pump.control_workers.overflow_events(), 20);
    assert!(sender.drain().is_empty());

    // 停机后释放所有槽位：必须立即排空且零出站帧。
    let _ = shutdown_tx.send(true);
    drop(permits);
    tokio::time::timeout(
        Duration::from_secs(2),
        assembled.pump.drain_control_workers(),
    )
    .await
    .expect("shutdown 后 drain_control_workers 必须立即返回");
    assert_eq!(assembled.pump.control_workers.pending_len(), 0);
    assert!(
        sender.drain().is_empty(),
        "shutdown 后严禁发出任何 resync 或残留控制帧"
    );
}

fn assemble_test_peer(
    fx: &PeerFixture,
    sender: Arc<RecordingPeerSender>,
    shared: PeerShared,
    self_device_id: &str,
    device_name: &str,
) -> super::PeerAssembly<tauri::test::MockRuntime> {
    struct StaticOnlineTransport(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for StaticOnlineTransport {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(&self, _: AppFrame) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
            broadcast::channel(4).1
        }
        fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame> {
            broadcast::channel(4).1
        }
    }
    let (_st_tx, status_rx) = watch::channel(TransportStatus::Online);
    let transport: Arc<dyn kaya_core::remote::transport::RemoteTransport> =
        Arc::new(StaticOnlineTransport(status_rx));
    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    super::assemble_with_sender(
        fx.app.handle(),
        sender,
        &transport,
        shared,
        &llm,
        &pty,
        self_device_id,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        device_name,
    )
}

#[tokio::test]
async fn peer_hello_rejects_invalid_device_names_before_model_and_im_outputs() {
    use kaya_core::channels::{ChannelEventSink, OutboundUpdate};
    use kaya_core::llm::agent_events::LlmEventSink;
    use kaya_core::llm::agent_situation::{
        inject_situation_with_coordination_and_remote, new_situation_fingerprint_store,
    };
    use kaya_core::llm::events::LlmEvent;
    use kaya_core::llm::locale::Locale;

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_b = "peer-b";
    let mut assembled = assemble_test_peer(&fx, sender, shared.clone(), "peer-a", "Local Mac");
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    assembled.pump.activate_display(shutdown_rx);

    let inbound = |seq, frame| AppFrame {
        v: PROTOCOL_VERSION,
        from_device_id: Some(peer_b.into()),
        target_device_id: None,
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new("stream-b", seq, frame)).unwrap(),
    };
    let hello = |device_name| {
        PeerFrameV2::Hello(PeerHelloV2 {
            device_name,
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        })
    };
    let fixture_token = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
    let valid_name = format!("Studio Mac {fixture_token}");
    let oversized_name = format!("{} {fixture_token}", "机".repeat(108));
    let appeared = PeerFrameV2::AgentEvent(PeerAgentEventV2 {
        pane_id: "pane-b".into(),
        agent_id: "claude-code".into(),
        generation: "10:1".into(),
        event_kind: PeerAgentEventKind::Appeared,
        access_mode: PeerAccessMode::Control,
        instance_number: None,
        excerpt: None,
        cwd: None,
        project: None,
        repo_key: None,
        git_branch: None,
        options: vec![],
        waiting_token: None,
        status: None,
        native_observation: None,
        state_projection: None,
    });
    for frame in [
        inbound(1, hello(valid_name.clone())),
        inbound(2, appeared),
        inbound(3, hello(oversized_name)),
        inbound(4, hello("Studio Mac\nAPI_TOKEN=fixture".into())),
    ] {
        assert!(assembled.pump.handle_app_frame(&frame).await);
    }
    assembled.pump.drain_control_workers().await;

    let prompt = inject_situation_with_coordination_and_remote(
        &fx.agent_registry,
        &new_situation_fingerprint_store(),
        "peer-name-test",
        &[],
        "check status",
        Locale::En,
        None,
        Some(assembled.bridge.as_ref()),
    );
    let entry = assembled.bridge.list_agents(Some(peer_b)).pop().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    ChannelEventSink::new(tx).emit(LlmEvent::TuiControlGrantRequested {
        conversation_id: "peer-name-test".into(),
        tab_id: entry.pane_id,
        agent_id: entry.agent_id,
        pid: 0,
        ts: 123,
        grant_id: Some("grant-b".into()),
        device_id: Some(entry.device_id),
        device_name: Some(entry.device_name),
        generation: Some(entry.generation),
        preview: None,
    });
    let OutboundUpdate::GrantRequest { detail, .. } = rx.try_recv().unwrap().update else {
        panic!("应生成远程授权卡");
    };
    assert_eq!(
        (prompt.contains("ghp_"), detail.contains("ghp_")),
        (false, false),
        "模型态势与 IM 授权卡均不得保留凭据片段"
    );
    for output in [&prompt, &detail] {
        assert!(output.contains("Studio Mac [REDACTED:github-pat-classic]"));
        assert!(output.contains(peer_b));
    }
    assert_eq!(shared.registry.get(peer_b).unwrap().device_name, valid_name);
}

#[test]
fn clearing_peer_state_publishes_a_new_projection_watermark() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    shared.install_peer_frame_emitter(fx.app.handle());
    shared.registry.mark_online("peer-old", Some("旧账号设备"));
    shared.registry.mark_offline("peer-old");
    let before = shared.agent_streams.lock().projection_stamp();

    let frames = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let sent = frames.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |event| {
        sent.lock()
            .push(serde_json::from_str(event.payload()).unwrap());
    });
    shared.clear_all();

    assert!(shared.registry.list().is_empty());
    let after = shared.agent_streams.lock().projection_stamp();
    assert_ne!(after.projection_revision, before.projection_revision);
    assert_eq!(
        frames.lock().as_slice(),
        &[serde_json::json!({
            "from_device_id": "",
            "direction": "local_exec",
            "frame": {
                "type": "projection_reset",
                "projection_epoch": after.projection_epoch,
                "projection_revision": after.projection_revision,
            }
        })]
    );
}

#[tokio::test]
async fn peer_display_update_after_account_clear_keeps_new_projection() {
    use super::events::BEFORE_PEER_DISPLAY_UPDATE;

    #[derive(Clone, Copy, Debug)]
    enum Update {
        Hello,
        IncompatibleVersion,
        PresenceOnline,
        PresenceOffline,
        TransportOffline,
    }

    let fx = peer_fixture();
    let ui_frames = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let received = ui_frames.clone();
    fx.app.listen(PEER_FRAME_EVENT, move |event| {
        received
            .lock()
            .push(serde_json::from_str(event.payload()).unwrap());
    });

    for (update, revoke_ticket_only) in [
        (Update::Hello, false),
        (Update::IncompatibleVersion, true),
        (Update::PresenceOnline, true),
        (Update::PresenceOffline, false),
        (Update::TransportOffline, true),
    ] {
        ui_frames.lock().clear();
        let shared = PeerShared::default();
        shared.install_peer_frame_emitter(fx.app.handle());
        let mut assembled = assemble_test_peer(
            &fx,
            Arc::new(RecordingPeerSender::default()),
            shared.clone(),
            "self-device",
            "Local Mac",
        );
        let (shutdown, shutdown_rx) = watch::channel(false);
        assembled.pump.activate_display(shutdown_rx);
        shared.registry.mark_online("old-peer", Some("Old Mac"));
        let ticket = assembled
            .pump
            .node_deps
            .write_receipts
            .session_ticket()
            .clone();
        let during_update = shared.clone();

        // 入站已经越过早期检查。在线性化锁可用前，旧 runtime 被撤销且账号清空完成。
        // 新账号也可能已经发现对端，迟到的 Offline 帧仍须保留这台设备。
        BEFORE_PEER_DISPLAY_UPDATE.set(Some(Box::new(move || {
            if revoke_ticket_only {
                ticket.revoke();
            } else {
                shutdown.send(true).unwrap();
            }
            during_update.clear_all();
            during_update
                .registry
                .mark_online("new-peer", Some("New Mac"));
        })));
        let pump = &mut assembled.pump;
        match update {
            Update::Hello | Update::IncompatibleVersion => {
                let mut envelope = PeerEnvelopeV2::new(
                    "stream-old",
                    1,
                    PeerFrameV2::Hello(PeerHelloV2 {
                        device_name: "Old Mac".into(),
                        protocol_v: PEER_PROTOCOL_VERSION,
                        challenge_nonce: None,
                        ack_nonce: None,
                    }),
                );
                if matches!(update, Update::IncompatibleVersion) {
                    envelope.v = 1;
                }
                assert!(
                    pump.handle_app_frame(&AppFrame {
                        v: PROTOCOL_VERSION,
                        target_device_id: Some("self-device".into()),
                        from_device_id: Some("old-peer".into()),
                        from_client_id: None,
                        payload: encode_peer_envelope(&envelope).unwrap(),
                    })
                    .await
                );
            }
            Update::PresenceOnline | Update::PresenceOffline => {
                pump.handle_presence(&PresenceFrame {
                    v: PROTOCOL_VERSION,
                    device_id: "old-peer".into(),
                    online: matches!(update, Update::PresenceOnline),
                    meta: None,
                });
            }
            Update::TransportOffline => pump.handle_status_change(&TransportStatus::Offline {
                reason: "old transport closed".into(),
            }),
        }

        assert!(shared.registry.get("old-peer").is_none(), "{update:?}");
        assert!(
            shared.registry.get("new-peer").unwrap().online,
            "{update:?}"
        );
        let frames = ui_frames.lock();
        assert_eq!(frames.len(), 1, "{update:?}: {frames:?}");
        assert_eq!(frames[0]["frame"]["type"], "projection_reset");
        assert_eq!(
            shared
                .agent_streams
                .lock()
                .projection_stamp()
                .projection_revision,
            frames[0]["frame"]["projection_revision"].as_str().unwrap(),
            "{update:?}"
        );
    }
}

/// 回归锁（#6 P2）：`spawn_control_resync` 遇到瞬态 `JoinError`（如 blocking 任务 panic）时
/// 必须重置 `resync_in_flight` 并有界重试收敛；若持续异常达到重试上限（3 次）则停止重试、
/// 清空补齐位并令 `drain_control_workers` 干净返回，绝不死锁或无限循环。
#[tokio::test]
async fn pr223_fix6_resync_join_error_recovers_transient_and_caps_persistent_panics() {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let total_peers = super::events::MAX_PENDING_CONTROL_DEVICES + 44;
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";

    // (a) 瞬态 panic（第 1 次阻塞扫描 panic，后续正常）→ 重试成功且 300 台设备全部收敛。
    {
        let fx = peer_fixture();
        let shared = PeerShared::default();
        let sender = Arc::new(RecordingPeerSender::default());
        let mut devices = BTreeMap::new();
        for i in 0..total_peers {
            let dev = format!("dev-tr-{i:03}");
            devices.insert(
                dev.clone(),
                PeerDevicePolicy {
                    device_name: dev,
                    mode: PeerAccessMode::Observe,
                    agents: vec![],
                },
            );
        }
        save_peer_access(
            &peer_access_dir_for(&fx.home),
            &PeerAccessConfig {
                version: PEER_ACCESS_SCHEMA_VERSION,
                enabled: true,
                devices,
            },
        )
        .unwrap();
        seed(
            &fx.agent_registry,
            "pane-tr",
            "claude-code",
            AgentRunState::Idle,
            "ready".into(),
            vec![],
            None,
        );
        reconcile_observed_instance(&fx.agent_registry, "pane-tr", "claude-code", Some("10:1"));

        let mut assembled = assemble_test_peer(&fx, sender.clone(), shared, peer_self, "Self");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        assembled
            .pump
            .control_workers
            .set_resync_hook_for_test(Some(Arc::new(move || {
                if calls_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("injected transient resync scan panic");
                }
            })));

        let mut permits = Vec::new();
        for i in 0..super::events::MAX_CONTROL_INFLIGHT_GLOBAL {
            permits.push(
                assembled
                    .pump
                    .control_workers
                    .try_acquire_for_test(&format!("tr-r-{i}"), true)
                    .unwrap(),
            );
            permits.push(
                assembled
                    .pump
                    .control_workers
                    .try_acquire_for_test(&format!("tr-h-{i}"), false)
                    .unwrap(),
            );
        }
        for i in 0..total_peers {
            let dev = format!("dev-tr-{i:03}");
            assembled.pump.handle_presence(&PresenceFrame {
                v: PROTOCOL_VERSION,
                device_id: dev.clone(),
                online: true,
                meta: Some(PresenceMeta {
                    device_name: dev,
                    app_version: "3.3.6".into(),
                }),
            });
        }
        drop(permits);

        tokio::time::timeout(
            // 这里也要求 300 台设备真实重放，避免全量测试的磁盘竞争误报。
            Duration::from_secs(30),
            assembled.pump.drain_control_workers(),
        )
        .await
        .expect("瞬态 JoinError 后 resync 必须自动重试并排空");
        assert!(calls.load(Ordering::SeqCst) >= 2);

        let frames = sender.drain();
        let hello_devs: HashSet<String> = frames
            .iter()
            .filter_map(|(d, f)| matches!(f, PeerFrameV2::Hello(_)).then(|| d.clone()))
            .collect();
        let replay_devs: HashSet<String> = frames
            .iter()
            .filter_map(|(d, f)| match f {
                PeerFrameV2::AgentEvent(ev) if ev.pane_id == "pane-tr" => Some(d.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(hello_devs.len(), total_peers);
        assert_eq!(replay_devs.len(), total_peers);
        assert_eq!(assembled.pump.control_workers.pending_len(), 0);
    }

    // (b) 持续 panic → 严格受限于 1 次初次 + 3 次重试 = 4 次，随后排空收敛而不死锁。
    {
        let fx = peer_fixture();
        let shared = PeerShared::default();
        let sender = Arc::new(RecordingPeerSender::default());
        let mut assembled = assemble_test_peer(&fx, sender.clone(), shared, peer_self, "Self");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_hook = Arc::clone(&calls);
        assembled
            .pump
            .control_workers
            .set_resync_hook_for_test(Some(Arc::new(move || {
                calls_hook.fetch_add(1, Ordering::SeqCst);
                panic!("injected persistent resync scan panic");
            })));

        let mut permits = Vec::new();
        for i in 0..super::events::MAX_CONTROL_INFLIGHT_GLOBAL {
            permits.push(
                assembled
                    .pump
                    .control_workers
                    .try_acquire_for_test(&format!("pr-r-{i}"), true)
                    .unwrap(),
            );
            permits.push(
                assembled
                    .pump
                    .control_workers
                    .try_acquire_for_test(&format!("pr-h-{i}"), false)
                    .unwrap(),
            );
        }
        for i in 0..total_peers {
            let dev = format!("dev-pr-{i:03}");
            assembled.pump.handle_presence(&PresenceFrame {
                v: PROTOCOL_VERSION,
                device_id: dev.clone(),
                online: true,
                meta: Some(PresenceMeta {
                    device_name: dev,
                    app_version: "3.3.6".into(),
                }),
            });
        }
        drop(permits);

        tokio::time::timeout(
            Duration::from_secs(10),
            assembled.pump.drain_control_workers(),
        )
        .await
        .expect("持续 JoinError 达到重试上限后 drain_control_workers 必须干净收敛");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "1 次初次扫描 + 3 次有界重试后必须停止"
        );
        assert_eq!(assembled.pump.control_workers.pending_len(), 0);
    }
}

/// 回归锁（#6 P2 锁卫生）：`handle_status_change(Offline)` 与 `close_peer_display_locked`
/// 触发 `PEER_FRAME_EVENT`（含撤权 `grant_sync` 与合成 `bye`）时均不得持有 `agent_streams` 锁，
/// 同步监听器内调用 `try_lock()` 与 `snapshot_entries()` 必须零死锁成功。
#[tokio::test(start_paused = true)]
async fn pr223_fix6_close_peer_display_emits_without_holding_agent_streams_lock() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let mut assembled = assemble_test_peer(&fx, sender.clone(), shared.clone(), peer_self, "Self");
    let (_sd_tx, shutdown_rx) = watch::channel(false);
    assembled.pump.activate_display(shutdown_rx);

    let shared_for_cb = shared.clone();
    let observed_unlocked = Arc::new(FastMutex::new(Vec::<(String, bool, usize)>::new()));
    let observed_cb = Arc::clone(&observed_unlocked);
    let _unlisten = fx.app.listen(PEER_FRAME_EVENT, move |ev| {
        let unlocked = shared_for_cb.agent_streams.try_lock().is_some();
        let snap_len = if unlocked {
            super::events::snapshot_entries(&shared_for_cb, peer_self).len()
        } else {
            0
        };
        let frame_type = serde_json::from_str::<serde_json::Value>(ev.payload())
            .ok()
            .and_then(|v| v["frame"]["type"].as_str().map(str::to_owned))
            .unwrap_or_default();
        observed_cb.lock().push((frame_type, unlocked, snap_len));
    });

    let mk_hello = |sid: &str, seq: u64, ack: Option<String>| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(peer_b.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            sid,
            seq,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: ack,
            }),
        ))
        .unwrap(),
    };

    // 1) handle_status_change(Offline) 路径
    assert!(
        assembled
            .pump
            .handle_app_frame(&mk_hello("s1", 1, None))
            .await
    );
    let _ = shared
        .grants
        .create_pending(
            peer_b,
            "tab-1",
            "claude-code",
            "10:1",
            "req-1",
            "hi".into(),
            None,
        )
        .unwrap();
    assembled.pump.drain_control_workers().await;
    let _ = sender.drain();
    observed_unlocked.lock().clear();

    assembled
        .pump
        .handle_status_change(&TransportStatus::Offline {
            reason: "link_down".into(),
        });
    {
        let obs = observed_unlocked.lock();
        assert!(obs.iter().any(|(t, _, _)| t == "grant_sync"));
        assert!(obs.iter().any(|(t, _, _)| t == "bye"));
        assert!(
            obs.iter()
                .all(|(_, unlocked, snap_len)| *unlocked && *snap_len >= 1),
            "handle_status_change(Offline) emit 期间不得持有 agent_streams 锁: {obs:?}"
        );
    }

    // 2) close_peer_display_locked 路径（带 MutexGuard::unlocked）
    assert!(
        assembled
            .pump
            .handle_app_frame(&mk_hello("s2", 1, None))
            .await
    );
    assembled.pump.drain_control_workers().await;
    let nonce = sender
        .drain()
        .into_iter()
        .find_map(|(d, f)| match f {
            PeerFrameV2::Hello(h) if d == peer_b => h.challenge_nonce,
            _ => None,
        })
        .expect("s2 challenge nonce");
    assert!(
        assembled
            .pump
            .handle_app_frame(&mk_hello("s2", 2, Some(nonce)))
            .await
    );
    let _ = shared
        .grants
        .create_pending(
            peer_b,
            "tab-2",
            "claude-code",
            "10:1",
            "req-2",
            "hi2".into(),
            None,
        )
        .unwrap();
    assembled.pump.drain_control_workers().await;
    let _ = sender.drain();
    observed_unlocked.lock().clear();

    {
        let mut streams = shared.agent_streams.lock();
        let flipped = super::events::close_peer_display_locked(
            fx.app.handle(),
            &shared,
            peer_self,
            &mut streams,
        );
        assert_eq!(flipped, vec![peer_b.to_owned()]);
        // close_peer_display_locked 返回后仍持有有效 streams 锁，后续流状态可读。
        assert!(streams.open_stream_id(peer_b).is_none());
    }
    {
        let obs = observed_unlocked.lock();
        assert!(obs.iter().any(|(t, _, _)| t == "grant_sync"));
        assert!(obs.iter().any(|(t, _, _)| t == "bye"));
        assert!(
            obs.iter()
                .all(|(_, unlocked, snap_len)| *unlocked && *snap_len >= 1),
            "close_peer_display_locked emit 期间不得持有 agent_streams 锁: {obs:?}"
        );
    }
}

/// 回归锁（#27 场景 1）：单边短断线后原 sender 流经 challenge/ack 重开而不被永久退休，
/// 未认证事件与旧序事件严格被拒，重开后新序事件正常应用。
#[tokio::test(start_paused = true)]
async fn pr223_fix27_s1_unilateral_short_disconnect_resumes_same_sender_stream() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let mut assembled = assemble_test_peer(&fx, sender.clone(), shared.clone(), peer_self, "Self");
    let (_sd_tx, shutdown_rx) = watch::channel(false);
    assembled.pump.activate_display(shutdown_rx);
    let pump = &mut assembled.pump;

    let mk = |sid: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(peer_b.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(sid, seq, frame)).unwrap(),
    };
    let mk_agent = |pane: &str| {
        PeerFrameV2::AgentEvent(PeerAgentEventV2 {
            pane_id: pane.into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Appeared,
            access_mode: PeerAccessMode::Control,
            instance_number: Some(1),
            excerpt: Some("ready".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        })
    };

    // 1) 建立 sB1 并应用初始 AgentEvent
    assert!(
        pump.handle_app_frame(&mk(
            "sB1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk("sB1", 2, mk_agent("tab-1")))
            .await
    );
    assert_eq!(shared.remote_agents.list(Some(peer_b)).len(), 1);
    pump.drain_control_workers().await;
    let _ = sender.drain();

    // 2) Presence(B, false) 清理 B 并关闭 sB1（不退休）
    pump.handle_presence(&PresenceFrame {
        v: PROTOCOL_VERSION,
        device_id: peer_b.into(),
        online: false,
        meta: None,
    });
    assert!(!shared.registry.get(peer_b).unwrap().online);
    assert!(shared.remote_agents.list(Some(peer_b)).is_empty());
    assert!(shared.agent_streams.lock().open_stream_id(peer_b).is_none());

    // 3) 关流后的未认证 AgentEvent(sB1, 3) 必须被拒
    assert!(
        pump.handle_app_frame(&mk("sB1", 3, mk_agent("tab-unauth")))
            .await
    );
    assert!(shared.remote_agents.list(Some(peer_b)).is_empty());

    // 4) Hello(sB1, 4, ack=None) 触发 challenge
    assert!(
        pump.handle_app_frame(&mk(
            "sB1",
            4,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .await
    );
    pump.drain_control_workers().await;
    let nonce = sender
        .drain()
        .into_iter()
        .find_map(|(d, f)| match f {
            PeerFrameV2::Hello(h) if d == peer_b => h.challenge_nonce,
            _ => None,
        })
        .expect("短断线重连无 ack Hello 必须收到 challenge_nonce");
    assert!(shared.agent_streams.lock().open_stream_id(peer_b).is_none());

    // 5) Hello(sB1, 5, ack=Some(nonce)) 原流重开且 sB1 未进入 retired
    assert!(
        pump.handle_app_frame(&mk(
            "sB1",
            5,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: Some(nonce),
            }),
        ))
        .await
    );
    assert!(shared.registry.get(peer_b).unwrap().online);
    assert_eq!(
        shared
            .agent_streams
            .lock()
            .open_stream_id(peer_b)
            .as_deref(),
        Some("sB1")
    );
    assert!(!shared
        .agent_streams
        .lock()
        .retired_for(peer_b)
        .contains(&"sB1".to_owned()));

    // 6) 新序 AgentEvent(sB1, 6) 生效，陈旧 AgentEvent(sB1, 4) 被拒
    assert!(
        pump.handle_app_frame(&mk("sB1", 6, mk_agent("tab-resumed")))
            .await
    );
    assert!(
        pump.handle_app_frame(&mk("sB1", 4, mk_agent("tab-stale")))
            .await
    );
    let panes: Vec<String> = shared
        .remote_agents
        .list(Some(peer_b))
        .into_iter()
        .map(|e| e.pane_id)
        .collect();
    assert_eq!(panes, vec!["tab-resumed".to_owned()]);
}

/// 回归锁（#27 场景 2）：双方同时关流（原流恢复与新流切换两种形态）并发重连，
/// 双方通过 `assemble_with_sender` 装配真实 `PeerWatcherSink` 并注册已授权本机 Agent，
/// 握手必须在 ≤ 12 轮内提前收敛、每侧 Hello ≤ 4，且真实重放的双向 `AgentEvent` 同步收敛。
#[tokio::test(start_paused = true)]
async fn pr223_fix27_s2_both_sides_close_streams_converge_boundedly() {
    use kaya_core::remote::peer_protocol::{PeerByeReason, PeerByeV2};

    let fx_a = peer_fixture();
    let fx_b = peer_fixture();
    let id_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let id_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let shared_a = PeerShared::default();
    let shared_b = PeerShared::default();
    let sender_a = Arc::new(RecordingPeerSender::default());
    let sender_b = Arc::new(RecordingPeerSender::default());

    save_peer_access(
        &peer_access_dir_for(&fx_a.home),
        &access_cfg_for(id_b, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    save_peer_access(
        &peer_access_dir_for(&fx_b.home),
        &access_cfg_for(id_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    seed(
        &fx_a.agent_registry,
        "local-a-1",
        "codex",
        AgentRunState::Idle,
        "ready-a".into(),
        vec![],
        None,
    );
    reconcile_observed_instance(&fx_a.agent_registry, "local-a-1", "codex", Some("10:1"));
    seed(
        &fx_b.agent_registry,
        "local-b-1",
        "claude-code",
        AgentRunState::Waiting,
        "ready-b".into(),
        vec![],
        None,
    );
    reconcile_observed_instance(
        &fx_b.agent_registry,
        "local-b-1",
        "claude-code",
        Some("20:1"),
    );

    let mut assembled_a =
        assemble_test_peer(&fx_a, sender_a.clone(), shared_a.clone(), id_a, "NodeA");
    let mut assembled_b =
        assemble_test_peer(&fx_b, sender_b.clone(), shared_b.clone(), id_b, "NodeB");
    let (_sd_a_tx, sd_a_rx) = watch::channel(false);
    let (_sd_b_tx, sd_b_rx) = watch::channel(false);
    assembled_a.pump.activate_display(sd_a_rx);
    assembled_b.pump.activate_display(sd_b_rx);
    let pump_a = &mut assembled_a.pump;
    let pump_b = &mut assembled_b.pump;

    let mk = |from: &str, sid: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(from.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(sid, seq, frame)).unwrap(),
    };
    let mk_agent = |pane: &str| {
        PeerFrameV2::AgentEvent(PeerAgentEventV2 {
            pane_id: pane.into(),
            agent_id: "codex".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Appeared,
            access_mode: PeerAccessMode::Control,
            instance_number: Some(1),
            excerpt: Some("live".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        })
    };

    // 初始建流 (sA1, sB1)
    let mut seq_a = 1u64;
    let mut seq_b = 1u64;
    assert!(
        pump_b
            .handle_app_frame(&mk(
                id_a,
                "sA1",
                seq_a,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "NodeA".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
    );
    assert!(
        pump_a
            .handle_app_frame(&mk(
                id_b,
                "sB1",
                seq_b,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "NodeB".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
    );
    pump_a.drain_control_workers().await;
    pump_b.drain_control_workers().await;
    let _ = sender_a.drain();
    let _ = sender_b.drain();

    // (a) 双方同时经 Presence(offline) 关流，随后并发重连复用原 sender 流 (sA1, sB1)
    pump_a.handle_presence(&PresenceFrame {
        v: PROTOCOL_VERSION,
        device_id: id_b.into(),
        online: false,
        meta: None,
    });
    pump_b.handle_presence(&PresenceFrame {
        v: PROTOCOL_VERSION,
        device_id: id_a.into(),
        online: false,
        meta: None,
    });
    pump_a.handle_presence(&PresenceFrame {
        v: PROTOCOL_VERSION,
        device_id: id_b.into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "NodeB".into(),
            app_version: "3.3.6".into(),
        }),
    });
    pump_b.handle_presence(&PresenceFrame {
        v: PROTOCOL_VERSION,
        device_id: id_a.into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "NodeA".into(),
            app_version: "3.3.6".into(),
        }),
    });

    let mut converged_same = false;
    let mut hellos_a = 0usize;
    let mut hellos_b = 0usize;
    let mut replays_a = 0usize;
    let mut replays_b = 0usize;
    for _round in 1..=12 {
        pump_a.drain_control_workers().await;
        pump_b.drain_control_workers().await;
        let out_a = sender_a.drain();
        let out_b = sender_b.drain();
        if out_a.is_empty() && out_b.is_empty() {
            converged_same = true;
            break;
        }
        for (_, f) in out_a {
            match &f {
                PeerFrameV2::Hello(_) => hellos_a += 1,
                PeerFrameV2::AgentEvent(ev) if ev.pane_id == "local-a-1" => replays_a += 1,
                _ => {}
            }
            seq_a += 1;
            assert!(pump_b.handle_app_frame(&mk(id_a, "sA1", seq_a, f)).await);
        }
        for (_, f) in out_b {
            match &f {
                PeerFrameV2::Hello(_) => hellos_b += 1,
                PeerFrameV2::AgentEvent(ev) if ev.pane_id == "local-b-1" => replays_b += 1,
                _ => {}
            }
            seq_b += 1;
            assert!(pump_a.handle_app_frame(&mk(id_b, "sB1", seq_b, f)).await);
        }
    }
    assert!(converged_same, "同流双方关流重连必须在 12 轮内收敛");
    assert!(
        hellos_a <= 4 && hellos_b <= 4,
        "hello_a={hellos_a}, hello_b={hellos_b}"
    );
    assert!(
        replays_a >= 1 && replays_b >= 1,
        "同流重连握手必须触发真实 PeerWatcherSink 双向重放: replays_a={replays_a}, replays_b={replays_b}"
    );
    assert_eq!(
        shared_b
            .agent_streams
            .lock()
            .open_stream_id(id_a)
            .as_deref(),
        Some("sA1")
    );
    assert_eq!(
        shared_a
            .agent_streams
            .lock()
            .open_stream_id(id_b)
            .as_deref(),
        Some("sB1")
    );
    assert!(
        shared_b
            .remote_agents
            .list(Some(id_a))
            .iter()
            .any(|e| e.pane_id == "local-a-1" && e.agent_id == "codex"),
        "同流重连收敛后 B 必须通过真实重放恢复 A 的 local-a-1"
    );
    assert!(
        shared_a
            .remote_agents
            .list(Some(id_b))
            .iter()
            .any(|e| e.pane_id == "local-b-1" && e.agent_id == "claude-code"),
        "同流重连收敛后 A 必须通过真实重放恢复 B 的 local-b-1"
    );
    seq_a += 1;
    seq_b += 1;
    assert!(
        pump_b
            .handle_app_frame(&mk(id_a, "sA1", seq_a, mk_agent("tab-a1")))
            .await
    );
    assert!(
        pump_a
            .handle_app_frame(&mk(id_b, "sB1", seq_b, mk_agent("tab-b1")))
            .await
    );
    assert!(shared_b
        .remote_agents
        .list(Some(id_a))
        .iter()
        .any(|e| e.pane_id == "tab-a1"));
    assert!(shared_a
        .remote_agents
        .list(Some(id_b))
        .iter()
        .any(|e| e.pane_id == "tab-b1"));

    // (b) 双方同时经 Bye 关流，随后并发切换到全新流 (sA2, sB2)
    seq_a += 1;
    seq_b += 1;
    assert!(
        pump_b
            .handle_app_frame(&mk(
                id_a,
                "sA1",
                seq_a,
                PeerFrameV2::Bye(PeerByeV2 {
                    reason: PeerByeReason::Shutdown,
                }),
            ))
            .await
    );
    assert!(
        pump_a
            .handle_app_frame(&mk(
                id_b,
                "sB1",
                seq_b,
                PeerFrameV2::Bye(PeerByeV2 {
                    reason: PeerByeReason::Shutdown,
                }),
            ))
            .await
    );
    pump_a.drain_control_workers().await;
    pump_b.drain_control_workers().await;
    let _ = sender_a.drain();
    let _ = sender_b.drain();
    assert!(shared_b.remote_agents.list(Some(id_a)).is_empty());
    assert!(shared_a.remote_agents.list(Some(id_b)).is_empty());

    let mut seq_a2 = 1u64;
    let mut seq_b2 = 1u64;
    assert!(
        pump_b
            .handle_app_frame(&mk(
                id_a,
                "sA2",
                seq_a2,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "NodeA".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
    );
    assert!(
        pump_a
            .handle_app_frame(&mk(
                id_b,
                "sB2",
                seq_b2,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "NodeB".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
    );

    let mut converged_fresh = false;
    let mut hellos_a2 = 1usize;
    let mut hellos_b2 = 1usize;
    let mut replays_a2 = 0usize;
    let mut replays_b2 = 0usize;
    for _round in 1..=12 {
        pump_a.drain_control_workers().await;
        pump_b.drain_control_workers().await;
        let out_a = sender_a.drain();
        let out_b = sender_b.drain();
        if out_a.is_empty() && out_b.is_empty() {
            converged_fresh = true;
            break;
        }
        for (_, f) in out_a {
            match &f {
                PeerFrameV2::Hello(_) => hellos_a2 += 1,
                PeerFrameV2::AgentEvent(ev) if ev.pane_id == "local-a-1" => replays_a2 += 1,
                _ => {}
            }
            seq_a2 += 1;
            assert!(pump_b.handle_app_frame(&mk(id_a, "sA2", seq_a2, f)).await);
        }
        for (_, f) in out_b {
            match &f {
                PeerFrameV2::Hello(_) => hellos_b2 += 1,
                PeerFrameV2::AgentEvent(ev) if ev.pane_id == "local-b-1" => replays_b2 += 1,
                _ => {}
            }
            seq_b2 += 1;
            assert!(pump_a.handle_app_frame(&mk(id_b, "sB2", seq_b2, f)).await);
        }
    }
    assert!(converged_fresh, "新流双方关流重连必须在 12 轮内收敛");
    assert!(
        hellos_a2 <= 4 && hellos_b2 <= 4,
        "hello_a2={hellos_a2}, hello_b2={hellos_b2}"
    );
    assert!(
        replays_a2 >= 1 && replays_b2 >= 1,
        "新流重连握手必须触发真实 PeerWatcherSink 双向重放: replays_a2={replays_a2}, replays_b2={replays_b2}"
    );
    assert!(shared_b.registry.get(id_a).unwrap().online);
    assert!(shared_a.registry.get(id_b).unwrap().online);
    assert_eq!(
        shared_b
            .agent_streams
            .lock()
            .open_stream_id(id_a)
            .as_deref(),
        Some("sA2")
    );
    assert_eq!(
        shared_a
            .agent_streams
            .lock()
            .open_stream_id(id_b)
            .as_deref(),
        Some("sB2")
    );
    assert!(
        shared_b
            .remote_agents
            .list(Some(id_a))
            .iter()
            .any(|e| e.pane_id == "local-a-1" && e.agent_id == "codex"),
        "新流重连收敛后 B 必须通过真实重放恢复 A 的 local-a-1"
    );
    assert!(
        shared_a
            .remote_agents
            .list(Some(id_b))
            .iter()
            .any(|e| e.pane_id == "local-b-1" && e.agent_id == "claude-code"),
        "新流重连收敛后 A 必须通过真实重放恢复 B 的 local-b-1"
    );

    seq_a2 += 1;
    seq_b2 += 1;
    assert!(
        pump_b
            .handle_app_frame(&mk(id_a, "sA2", seq_a2, mk_agent("tab-a2")))
            .await
    );
    assert!(
        pump_a
            .handle_app_frame(&mk(id_b, "sB2", seq_b2, mk_agent("tab-b2")))
            .await
    );
    assert!(shared_b
        .remote_agents
        .list(Some(id_a))
        .iter()
        .any(|e| e.pane_id == "tab-a2"));
    assert!(shared_a
        .remote_agents
        .list(Some(id_b))
        .iter()
        .any(|e| e.pane_id == "tab-b2"));
}

/// 回归锁（#27 场景 3）：未见旧/伪造 sender 的 `Hello`（无 ack 或错误 ack）与 `AgentEvent`
/// 绝不能抢占活跃流 `sLive`，也不得动摇远端投影、待决授权、`conn_epoch` 或投影水位。
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn pr223_fix27_s3_unseen_stale_hello_cannot_hijack_live_sender() {
    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &access_cfg_for(peer_b, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    let local_pane = spawn_fake_agent_pane(
        "claude-code",
        &fx.llm_writers,
        &fx.llm_history,
        &fx.agent_registry,
        b"live-screen-ok\r\n",
    );

    let mut assembled = assemble_test_peer(&fx, sender.clone(), shared.clone(), peer_self, "Self");
    let (_sd_tx, shutdown_rx) = watch::channel(false);
    assembled.pump.activate_display(shutdown_rx);
    let pump = &mut assembled.pump;

    let mk = |sid: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(peer_b.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(sid, seq, frame)).unwrap(),
    };
    let mk_agent = |pane: &str, kind: PeerAgentEventKind| {
        PeerFrameV2::AgentEvent(PeerAgentEventV2 {
            pane_id: pane.into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            event_kind: kind,
            access_mode: PeerAccessMode::Control,
            instance_number: Some(1),
            excerpt: Some("ok".into()),
            cwd: None,
            project: None,
            repo_key: None,
            git_branch: None,
            options: vec![],
            waiting_token: None,
            status: None,
            native_observation: None,
            state_projection: None,
        })
    };

    assert!(
        pump.handle_app_frame(&mk(
            "sLive",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            "sLive",
            2,
            mk_agent("tab-live", PeerAgentEventKind::Appeared),
        ))
        .await
    );
    let epoch_before = shared.write_receipts.current_epoch(peer_b);
    let dev_epochs = shared.grants.device_epochs_for(peer_b);
    let (pending, _) = shared
        .grants
        .create_pending_bound(
            peer_b,
            &local_pane.tab_id,
            &local_pane.agent_id,
            &local_pane.generation,
            "req-live-grant",
            "cmd".into(),
            None,
            dev_epochs,
            "sLive".into(),
            epoch_before,
        )
        .unwrap();
    let stamp_before = shared.agent_streams.lock().projection_stamp();
    pump.drain_control_workers().await;
    let _ = sender.drain();

    // 注入未见 sender `sHijack` 的无 ack Hello、错误 ack Hello 与 AgentEvent。
    assert!(
        pump.handle_app_frame(&mk(
            "sHijack",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Evil".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            "sHijack",
            2,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Evil".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: Some("wrong-nonce".into()),
            }),
        ))
        .await
    );
    assert!(
        pump.handle_app_frame(&mk(
            "sHijack",
            3,
            mk_agent("tab-hijack", PeerAgentEventKind::Appeared),
        ))
        .await
    );
    pump.drain_control_workers().await;

    assert_eq!(
        shared
            .agent_streams
            .lock()
            .open_stream_id(peer_b)
            .as_deref(),
        Some("sLive")
    );
    assert!(!shared
        .agent_streams
        .lock()
        .matches_open_stream(peer_b, "sHijack"));
    assert_eq!(shared.remote_agents.list(Some(peer_b)).len(), 1);
    assert_eq!(
        shared.remote_agents.list(Some(peer_b))[0].pane_id,
        "tab-live"
    );
    assert!(shared.grants.get_pending(&pending.grant_id).is_some());
    assert_eq!(shared.write_receipts.current_epoch(peer_b), epoch_before);
    assert_eq!(shared.agent_streams.lock().projection_stamp(), stamp_before);

    // 后续 sLive 上的 AgentEvent 与 ReadRequest 均正常生效。
    assert!(
        pump.handle_app_frame(&mk(
            "sLive",
            3,
            mk_agent("tab-live", PeerAgentEventKind::Idle),
        ))
        .await
    );
    assert_eq!(
        shared.remote_agents.list(Some(peer_b))[0].state,
        AgentRunState::Idle
    );
    assert!(
        pump.handle_app_frame(&mk(
            "sLive",
            4,
            PeerFrameV2::ReadRequest(PeerReadRequest {
                request_id: "r-live-ok".into(),
                pane_id: local_pane.tab_id.clone(),
                agent_id: local_pane.agent_id.clone(),
                generation: local_pane.generation.clone(),
                op: PeerReadOp::Screen,
                tail_kb: Some(1),
                strict_scrub: true,
            }),
        ))
        .await
    );
    let read_res = sender
        .wait_matching(|(d, f)| match f {
            PeerFrameV2::ReadReply(r) if d == peer_b && r.request_id == "r-live-ok" => {
                Some(r.result.clone())
            }
            _ => None,
        })
        .await;
    assert!(
        matches!(read_res, PeerReadResult::Ok { ref text, .. } if text.contains("live-screen-ok")),
        "sLive ReadRequest 必须成功返回屏幕内容: {read_res:?}"
    );
}

/// 回归锁（#27 场景 4）：冷空快照、真实 Hello、真实 AgentEvent、合成 Presence(offline)、
/// 换流重连 Hello（含 `retired_stream_ids`）与真实 Bye 全生命周期投影水位严格单调对齐。
#[tokio::test(start_paused = true)]
async fn pr223_fix27_s4_projection_watermark_tracks_cold_real_synthetic_and_bye() {
    use kaya_core::remote::peer_protocol::{PeerByeReason, PeerByeV2};

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let ui_events: Arc<FastMutex<Vec<serde_json::Value>>> = Arc::new(FastMutex::new(Vec::new()));
    let ui_cap = ui_events.clone();
    let _unlisten = fx.app.listen(PEER_FRAME_EVENT, move |ev| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(ev.payload()) {
            ui_cap.lock().push(v);
        }
    });

    let mut assembled = assemble_test_peer(&fx, sender.clone(), shared.clone(), peer_self, "Self");
    let (_sd_tx, shutdown_rx) = watch::channel(false);
    assembled.pump.activate_display(shutdown_rx);
    let pump = &mut assembled.pump;

    let mk = |sid: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(peer_b.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(sid, seq, frame)).unwrap(),
    };

    // (a) 冷空快照：仅 1 条 projection_watermark，revision == "0"
    let snap0 = super::events::snapshot_entries(&shared, peer_self);
    assert_eq!(snap0.len(), 1);
    assert_eq!(snap0[0].frame["type"], "projection_watermark");
    assert_eq!(snap0[0].frame["projection_revision"], "0");
    let epoch = snap0[0].frame["projection_epoch"]
        .as_str()
        .unwrap()
        .to_owned();

    // (b) 真实 Hello(s1, 1) -> rev == 1 == snap[0]
    assert!(
        pump.handle_app_frame(&mk(
            "s1",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .await
    );
    let ev1 = ui_events.lock().pop().expect("Hello UI frame");
    assert_eq!(ev1["frame"]["type"], "hello");
    assert_eq!(ev1["frame"]["projection_epoch"], epoch);
    assert_eq!(ev1["frame"]["projection_revision"], "1");
    let snap1 = super::events::snapshot_entries(&shared, peer_self);
    assert_eq!(snap1[0].frame["projection_revision"], "1");
    pump.drain_control_workers().await;
    let _ = sender.drain();

    // (c) 真实 AgentEvent(s1, 2) -> rev == 2 == snap[0]
    assert!(
        pump.handle_app_frame(&mk(
            "s1",
            2,
            PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                pane_id: "tab-w".into(),
                agent_id: "claude-code".into(),
                generation: "10:1".into(),
                event_kind: PeerAgentEventKind::Appeared,
                access_mode: PeerAccessMode::Control,
                instance_number: Some(1),
                excerpt: Some("hi".into()),
                cwd: None,
                project: None,
                repo_key: None,
                git_branch: None,
                options: vec![],
                waiting_token: None,
                status: None,
                native_observation: None,
                state_projection: None,
            }),
        ))
        .await
    );
    let ev2 = ui_events.lock().pop().expect("AgentEvent UI frame");
    assert_eq!(ev2["frame"]["type"], "agent_event");
    assert_eq!(ev2["frame"]["projection_revision"], "2");
    let snap2 = super::events::snapshot_entries(&shared, peer_self);
    assert_eq!(snap2[0].frame["projection_revision"], "2");

    // (d) 合成 Presence(offline) -> rev == 3 (synthetic_presence: true) == snap[0]，0 个 agent
    pump.handle_presence(&PresenceFrame {
        v: PROTOCOL_VERSION,
        device_id: peer_b.into(),
        online: false,
        meta: None,
    });
    let ev3 = ui_events.lock().pop().expect("synthetic bye UI frame");
    assert_eq!(ev3["frame"]["type"], "bye");
    assert_eq!(ev3["frame"]["synthetic_presence"], true);
    assert_eq!(ev3["frame"]["projection_revision"], "3");
    let snap3 = super::events::snapshot_entries(&shared, peer_self);
    assert_eq!(snap3[0].frame["projection_revision"], "3");
    assert!(!snap3.iter().any(|e| e.frame["type"] == "agent_event"));
    assert!(shared.remote_agents.list(None).is_empty());

    // (e) 重连 Hello(s2, 1) 带 ack -> rev == 4，retired_stream_ids: ["s1"]
    assert!(
        pump.handle_app_frame(&mk(
            "s2",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .await
    );
    pump.drain_control_workers().await;
    let nonce = sender
        .drain()
        .into_iter()
        .find_map(|(d, f)| match f {
            PeerFrameV2::Hello(h) if d == peer_b => h.challenge_nonce,
            _ => None,
        })
        .expect("s2 首次无 ack Hello 必须签发 challenge");
    assert!(
        pump.handle_app_frame(&mk(
            "s2",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "B".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: Some(nonce),
            }),
        ))
        .await
    );
    let ev4 = ui_events.lock().pop().expect("reconnect hello UI frame");
    assert_eq!(ev4["frame"]["type"], "hello");
    assert_eq!(ev4["frame"]["projection_revision"], "4");
    assert_eq!(ev4["frame"]["stream_id"], "s2");
    let snap4 = super::events::snapshot_entries(&shared, peer_self);
    assert_eq!(snap4[0].frame["projection_revision"], "4");
    let snap4_hello = snap4
        .iter()
        .find(|e| e.from_device_id == peer_b && e.frame["type"] == "hello")
        .expect("snap4 应包含 peer_b hello");
    assert_eq!(
        snap4_hello.frame["retired_stream_ids"],
        serde_json::json!(["s1"])
    );

    // (f) 真实 Bye(s2, 3) -> rev == 5（不含 synthetic_presence）== snap[0]，0 个 agent
    assert!(
        pump.handle_app_frame(&mk(
            "s2",
            3,
            PeerFrameV2::Bye(PeerByeV2 {
                reason: PeerByeReason::Shutdown,
            }),
        ))
        .await
    );
    let ev5 = ui_events.lock().pop().expect("real bye UI frame");
    assert_eq!(ev5["frame"]["type"], "bye");
    assert!(ev5["frame"].get("synthetic_presence").is_none());
    assert_eq!(ev5["frame"]["projection_revision"], "5");
    let snap5 = super::events::snapshot_entries(&shared, peer_self);
    assert_eq!(snap5[0].frame["projection_revision"], "5");
    assert!(!snap5.iter().any(|e| e.frame["type"] == "agent_event"));
    assert!(shared.remote_agents.list(None).is_empty());
}

/// 回归锁（#27 场景 5）：两台在线设备同时断连时（`handle_status_change(Offline)` 与
/// `close_peer_display_locked`），各自合成 `bye` 必须携带同 `projection_epoch` 且严格不同的
/// `{rev_before + 1, rev_before + 2}`，快照水位同步推进至 `rev_before + 2`。
#[tokio::test(start_paused = true)]
async fn pr223_fix27_s5_two_online_peers_get_distinct_bye_revisions_on_disconnect() {
    use std::collections::HashSet;

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_c = "01ARZ3NDEKTSV4RRFFQ69G5FAC";

    let ui_events: Arc<FastMutex<Vec<serde_json::Value>>> = Arc::new(FastMutex::new(Vec::new()));
    let ui_cap = ui_events.clone();
    let _unlisten = fx.app.listen(PEER_FRAME_EVENT, move |ev| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(ev.payload()) {
            ui_cap.lock().push(v);
        }
    });

    let mut assembled = assemble_test_peer(&fx, sender.clone(), shared.clone(), peer_self, "Self");
    let (_sd_tx, shutdown_rx) = watch::channel(false);
    assembled.pump.activate_display(shutdown_rx);
    let pump = &mut assembled.pump;

    let mk_hello = |from: &str, sid: &str, seq: u64, ack: Option<String>| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(from.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            sid,
            seq,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: from.into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: ack,
            }),
        ))
        .unwrap(),
    };

    assert!(
        pump.handle_app_frame(&mk_hello(peer_b, "sB1", 1, None))
            .await
    );
    assert!(
        pump.handle_app_frame(&mk_hello(peer_c, "sC1", 1, None))
            .await
    );
    pump.drain_control_workers().await;
    let _ = sender.drain();
    ui_events.lock().clear();

    // (a) handle_status_change(Offline)
    let stamp1 = shared.agent_streams.lock().projection_stamp();
    let rev1: u64 = stamp1.projection_revision.parse().unwrap();
    pump.handle_status_change(&TransportStatus::Offline {
        reason: "link_down".into(),
    });
    let byes1: Vec<serde_json::Value> = std::mem::take(&mut *ui_events.lock());
    assert_eq!(byes1.len(), 2);
    let devs1: HashSet<String> = byes1
        .iter()
        .map(|v| v["from_device_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(devs1, HashSet::from([peer_b.to_owned(), peer_c.to_owned()]));
    let revs1: HashSet<u64> = byes1
        .iter()
        .map(|v| {
            assert_eq!(v["frame"]["type"], "bye");
            assert_eq!(v["frame"]["synthetic_presence"], true);
            assert_eq!(v["frame"]["projection_epoch"], stamp1.projection_epoch);
            v["frame"]["projection_revision"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
        })
        .collect();
    assert_eq!(revs1, HashSet::from([rev1 + 1, rev1 + 2]));
    let snap1 = super::events::snapshot_entries(&shared, peer_self);
    assert_eq!(
        snap1[0].frame["projection_revision"],
        (rev1 + 2).to_string()
    );

    // (b) 重新上线两设备后直接验证 close_peer_display_locked 具备同样唯一 revision 语义
    for (dev, sid) in [(peer_b, "sB2"), (peer_c, "sC2")] {
        assert!(pump.handle_app_frame(&mk_hello(dev, sid, 1, None)).await);
    }
    pump.drain_control_workers().await;
    let nonces: HashMap<String, String> = sender
        .drain()
        .into_iter()
        .filter_map(|(d, f)| match f {
            PeerFrameV2::Hello(h) => h.challenge_nonce.map(|n| (d, n)),
            _ => None,
        })
        .collect();
    for (dev, sid) in [(peer_b, "sB2"), (peer_c, "sC2")] {
        let ack = nonces.get(dev).cloned().expect("challenge nonce");
        assert!(
            pump.handle_app_frame(&mk_hello(dev, sid, 2, Some(ack)))
                .await
        );
    }
    pump.drain_control_workers().await;
    let _ = sender.drain();
    ui_events.lock().clear();

    let stamp2 = shared.agent_streams.lock().projection_stamp();
    let rev2: u64 = stamp2.projection_revision.parse().unwrap();
    {
        let mut streams = shared.agent_streams.lock();
        let flipped = super::events::close_peer_display_locked(
            fx.app.handle(),
            &shared,
            peer_self,
            &mut streams,
        );
        assert_eq!(flipped.len(), 2);
    }
    let byes2: Vec<serde_json::Value> = std::mem::take(&mut *ui_events.lock());
    assert_eq!(byes2.len(), 2);
    let revs2: HashSet<u64> = byes2
        .iter()
        .map(|v| {
            assert_eq!(v["frame"]["type"], "bye");
            assert_eq!(v["frame"]["synthetic_presence"], true);
            assert_eq!(v["frame"]["projection_epoch"], stamp2.projection_epoch);
            v["frame"]["projection_revision"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
        })
        .collect();
    assert_eq!(revs2, HashSet::from([rev2 + 1, rev2 + 2]));
    let snap2 = super::events::snapshot_entries(&shared, peer_self);
    assert_eq!(
        snap2[0].frame["projection_revision"],
        (rev2 + 2).to_string()
    );
}

/// 回归锁（#27 场景 6 + `events.rs:1734` bonus bug）：已停机旧 `pump1` 与活跃新 `pump2` 共享同一
/// `PeerShared` 时，向旧 `pump1` 喂入任意帧、`Presence` 或 `handle_status_change(Offline)` 均不得
/// 污染新 runtime 的在线状态、投影、水位或活跃 outbox 条目，且零发帧、零 UI emit。
#[tokio::test(start_paused = true)]
async fn pr223_fix27_s6_stopped_old_pump_cannot_pollute_new_runtime_or_outbox() {
    use kaya_core::remote::peer_protocol::{PeerByeReason, PeerByeV2};

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender1 = Arc::new(RecordingPeerSender::default());
    let sender2 = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    let ui_events: Arc<FastMutex<Vec<serde_json::Value>>> = Arc::new(FastMutex::new(Vec::new()));
    let ui_cap = ui_events.clone();
    let _unlisten = fx.app.listen(PEER_FRAME_EVENT, move |ev| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(ev.payload()) {
            ui_cap.lock().push(v);
        }
    });

    let (shut1_tx, shut1_rx) = watch::channel(false);
    let (_shut2_tx, shut2_rx) = watch::channel(false);
    let mut assembled1 =
        assemble_test_peer(&fx, sender1.clone(), shared.clone(), peer_self, "Self");
    let mut assembled2 =
        assemble_test_peer(&fx, sender2.clone(), shared.clone(), peer_self, "Self");
    assembled1.pump.activate_display(shut1_rx);
    let _ = shut1_tx.send(true);
    assembled2.pump.activate_display(shut2_rx);
    let pump1 = &mut assembled1.pump;
    let pump2 = &mut assembled2.pump;

    let mk = |sid: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(peer_b.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(sid, seq, frame)).unwrap(),
    };

    // 新 runtime（pump2）建立活跃会话、投影与 1 条在途 outbox。
    assert!(
        pump2
            .handle_app_frame(&mk(
                "s-new-1",
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "Peer-B".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
    );
    assert!(
        pump2
            .handle_app_frame(&mk(
                "s-new-1",
                2,
                PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                    pane_id: "tab-new".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    event_kind: PeerAgentEventKind::Appeared,
                    access_mode: PeerAccessMode::Control,
                    instance_number: Some(1),
                    excerpt: Some("new".into()),
                    cwd: None,
                    project: None,
                    repo_key: None,
                    git_branch: None,
                    options: vec![],
                    waiting_token: None,
                    status: None,
                    native_observation: None,
                    state_projection: None,
                }),
            ))
            .await
    );
    let conn_epoch = shared.write_receipts.current_epoch(peer_b);
    let outbox_ctx = super::grants::TerminalGrantOutboxCtx::from_shared(&shared);
    sender2.push_script(Err("buffer_full".into()));
    let sender2_dyn: Arc<dyn PeerSender> = sender2.clone();
    shared.grants.send_or_queue_terminal_grant_resolution(
        &sender2_dyn,
        &outbox_ctx,
        peer_b,
        PeerGrantSync {
            grant_id: "g-live-outbox".into(),
            pane_id: "tab-new".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::Approved),
        },
        Some("s-new-1".into()),
        Some(conn_epoch),
    );
    assert_eq!(shared.grants.outbox_len(), 1);
    pump2.drain_control_workers().await;
    let _ = sender1.drain();
    let _ = sender2.drain();
    ui_events.lock().clear();

    let stamp_before = shared.agent_streams.lock().projection_stamp();

    // 向已停机旧 pump1 喂入全套污染事件（含 handle_status_change(Offline) 回归锁）。
    assert!(
        pump1
            .handle_app_frame(&mk(
                "s-old-evil",
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "Evil".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
    );
    assert!(
        pump1
            .handle_app_frame(&mk(
                "s-new-1",
                3,
                PeerFrameV2::Bye(PeerByeV2 {
                    reason: PeerByeReason::Shutdown,
                }),
            ))
            .await
    );
    assert!(
        pump1
            .handle_app_frame(&mk(
                "s-new-1",
                4,
                PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                    pane_id: "tab-evil".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    event_kind: PeerAgentEventKind::Appeared,
                    access_mode: PeerAccessMode::Control,
                    instance_number: Some(2),
                    excerpt: Some("evil".into()),
                    cwd: None,
                    project: None,
                    repo_key: None,
                    git_branch: None,
                    options: vec![],
                    waiting_token: None,
                    status: None,
                    native_observation: None,
                    state_projection: None,
                }),
            ))
            .await
    );
    let incompat = AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(peer_b.into()),
        from_client_id: None,
        payload: serde_json::json!({
            "kind": "peer",
            "v": 99,
            "stream_id": "s-new-1",
            "stream_seq": "5",
            "frame": { "type": "hello", "device_name": "Evil", "protocol_v": 99 }
        }),
    };
    assert!(pump1.handle_app_frame(&incompat).await);
    pump1.handle_presence(&PresenceFrame {
        v: PROTOCOL_VERSION,
        device_id: peer_b.into(),
        online: false,
        meta: None,
    });
    pump1.handle_status_change(&TransportStatus::Offline {
        reason: "old_pump_offline".into(),
    });

    let info = shared.registry.get(peer_b).expect("peer_b must remain");
    assert!(info.online && !info.incompatible_version);
    assert_eq!(
        shared
            .agent_streams
            .lock()
            .open_stream_id(peer_b)
            .as_deref(),
        Some("s-new-1")
    );
    let panes: Vec<String> = shared
        .remote_agents
        .list(None)
        .into_iter()
        .map(|e| e.pane_id)
        .collect();
    assert_eq!(panes, vec!["tab-new".to_owned()]);
    assert_eq!(shared.agent_streams.lock().projection_stamp(), stamp_before);
    assert_eq!(
        shared.grants.outbox_len(),
        1,
        "旧 pump1 停机收尾绝不可误清共享 PeerShared 上新 runtime 的活跃 outbox"
    );
    assert!(sender1.drain().is_empty());
    assert!(ui_events.lock().is_empty());
}

/// 回归锁（#27 场景 7）：Phase 1 停机落定 `shutdown = true` 后、暂停于 `finish_shutdown_byes`
/// 等待 Bye 写回执窗口内（`transport_shutdown == false`），注入全部 v2 业务与 outbox 入口
/// 均必须零复活、零发帧、零写 PTY、零 UI emit，回执落定后 `transport_shutdown` 立刻翻为 `true`。
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn pr223_fix27_s7_bye_ack_window_prevents_all_v2_resurrection() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    use kaya_core::remote::peer_protocol::{PeerByeReason, PeerByeV2};

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &access_cfg_for(peer_b, PeerAccessMode::Control, vec![]),
    )
    .unwrap();

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    let pane = spawn_fake_agent_pane(
        "claude-code",
        &pty.terminal_writers,
        &pty.terminal_history,
        &llm.agent_state_registry,
        b"pane-1-ready\r\n",
    );

    let ui_events: Arc<FastMutex<Vec<serde_json::Value>>> = Arc::new(FastMutex::new(Vec::new()));
    let ui_cap = ui_events.clone();
    let _unlisten = fx.app.listen(PEER_FRAME_EVENT, move |ev| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(ev.payload()) {
            ui_cap.lock().push(v);
        }
    });

    let (_st_tx, status_rx) = watch::channel(TransportStatus::Online);
    struct DummyT(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for DummyT {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(&self, _: AppFrame) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
            broadcast::channel(4).1
        }
        fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame> {
            broadcast::channel(4).1
        }
    }
    let transport: Arc<dyn kaya_core::remote::transport::RemoteTransport> =
        Arc::new(DummyT(status_rx));
    let mut assembled = super::assemble_with_sender(
        fx.app.handle(),
        sender.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Self",
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (transport_shutdown_tx, transport_shutdown_rx) = watch::channel(false);
    assembled.pump.activate_display(shutdown_rx.clone());

    let mk = |sid: &str, seq: u64, frame: PeerFrameV2| AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(peer_b.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(sid, seq, frame)).unwrap(),
    };

    // 先建立在线会话 s1
    assert!(
        assembled
            .pump
            .handle_app_frame(&mk(
                "s1",
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "B".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
    );
    let conn_epoch = shared.write_receipts.current_epoch(peer_b);
    assembled.pump.drain_control_workers().await;
    let _ = sender.drain();
    ui_events.lock().clear();

    // Phase 1 停机：关闭显示 -> 提交带挂起 oneshot ACK 的 Bye(Shutdown) -> 落定 shutdown = true
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    sender.push_urgent_ack(ack_rx);
    let bye_acks = {
        let mut streams = shared.agent_streams.lock();
        let flipped = super::events::close_peer_display_locked(
            fx.app.handle(),
            &shared,
            peer_self,
            &mut streams,
        );
        assert_eq!(flipped, vec![peer_b.to_owned()]);
        let acks =
            super::events::send_shutdown_bye_to_peers(&assembled.sender, &flipped, peer_self);
        let _ = shutdown_tx.send(true);
        acks
    };
    assert_eq!(bye_acks.len(), 1);

    // 暂停在 finish_shutdown_byes 内（Poll::Pending，shutdown == true，transport_shutdown == false）
    let bye_fut = super::finish_shutdown_byes(
        bye_acks,
        super::PEER_SHUTDOWN_BYE_BUDGET,
        &transport_shutdown_tx,
    );
    tokio::pin!(bye_fut);
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(bye_fut.as_mut().poll(&mut cx), Poll::Pending));
    assert!(*shutdown_rx.borrow());
    assert!(!*transport_shutdown_rx.borrow());

    let bye_frames = sender.drain();
    assert!(bye_frames.iter().any(|(d, f)| {
        d == peer_b
            && matches!(
                f,
                PeerFrameV2::Bye(PeerByeV2 {
                    reason: PeerByeReason::Shutdown
                })
            )
    }));
    ui_events.lock().clear();

    // 在 Bye ACK 窗口内注入全部 7 类 v2 业务与 outbox 调用
    assembled.pump.handle_presence(&PresenceFrame {
        v: PROTOCOL_VERSION,
        device_id: peer_b.into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "B".into(),
            app_version: "3.3.6".into(),
        }),
    });
    assert!(
        assembled
            .pump
            .handle_app_frame(&mk(
                "s2",
                1,
                PeerFrameV2::Hello(PeerHelloV2 {
                    device_name: "B".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                }),
            ))
            .await
    );
    assert!(
        assembled
            .pump
            .handle_app_frame(&mk(
                "s2",
                2,
                PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                    pane_id: "tab-zombie".into(),
                    agent_id: "claude-code".into(),
                    generation: "10:1".into(),
                    event_kind: PeerAgentEventKind::Appeared,
                    access_mode: PeerAccessMode::Control,
                    instance_number: Some(1),
                    excerpt: Some("zombie".into()),
                    cwd: None,
                    project: None,
                    repo_key: None,
                    git_branch: None,
                    options: vec![],
                    waiting_token: None,
                    status: None,
                    native_observation: None,
                    state_projection: None,
                }),
            ))
            .await
    );
    assert!(
        assembled
            .pump
            .handle_app_frame(&mk(
                "s2",
                3,
                PeerFrameV2::ReadRequest(PeerReadRequest {
                    request_id: "r-zombie".into(),
                    pane_id: pane.tab_id.clone(),
                    agent_id: pane.agent_id.clone(),
                    generation: pane.generation.clone(),
                    op: PeerReadOp::Screen,
                    tail_kb: Some(1),
                    strict_scrub: true,
                }),
            ))
            .await
    );
    assert!(
        assembled
            .pump
            .handle_app_frame(&mk(
                "s2",
                4,
                PeerFrameV2::WriteRequest(PeerWriteRequest {
                    request_id: "w-zombie".into(),
                    pane_id: pane.tab_id.clone(),
                    agent_id: pane.agent_id.clone(),
                    generation: pane.generation.clone(),
                    op: PeerWriteOp::Input {
                        text: Some("zombie".into()),
                        key: None,
                        submit: true,
                        queue_on_grant: false,
                        require_existing_grant: false,
                    },
                }),
            ))
            .await
    );
    assert!(
        assembled
            .pump
            .handle_app_frame(&mk(
                "s2",
                5,
                PeerFrameV2::GrantSync(PeerGrantSync {
                    grant_id: "g-zombie".into(),
                    pane_id: pane.tab_id.clone(),
                    agent_id: pane.agent_id.clone(),
                    generation: pane.generation.clone(),
                    action: PeerGrantAction::Decision { approved: true },
                }),
            ))
            .await
    );
    let outbox_ctx = super::grants::TerminalGrantOutboxCtx::from_shared(&shared);
    shared.grants.send_or_queue_terminal_grant_resolution(
        &assembled.sender,
        &outbox_ctx,
        peer_b,
        PeerGrantSync {
            grant_id: "g-zombie-outbox".into(),
            pane_id: pane.tab_id.clone(),
            agent_id: pane.agent_id.clone(),
            generation: pane.generation.clone(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::ApprovedAndExecuted),
        },
        Some("s1".into()),
        Some(conn_epoch),
    );
    // 同步覆盖传输状态跳变（Offline / Online 含 was_online=false 分支）：绝不复活、发帧或 emit UI。
    assembled
        .pump
        .handle_status_change(&TransportStatus::Offline {
            reason: "bye_window_offline".into(),
        });
    assembled
        .pump
        .handle_status_change(&TransportStatus::Online);
    assembled.pump.was_online = false;
    assembled
        .pump
        .handle_status_change(&TransportStatus::Online);
    assembled.pump.drain_control_workers().await;
    tokio::task::yield_now().await;

    assert!(!shared.registry.get(peer_b).unwrap().online);
    assert!(shared.remote_agents.list(None).is_empty());
    assert_eq!(shared.grants.pending_count(), 0);
    assert_eq!(shared.grants.outbox_len(), 0);
    assert!(sender.drain().is_empty());
    assert!(pane.written.lock().is_empty());
    assert!(ui_events.lock().is_empty());
    assert!(!*transport_shutdown_rx.borrow());

    // 释放 Bye ACK，finish_shutdown_byes 立即收尾并置位 transport_shutdown = true。
    ack_tx.send(Ok(())).unwrap();
    bye_fut.await;
    assert!(*transport_shutdown_rx.borrow());
}

/// 回归锁（#6）：
/// 1) Batch 1（`cursor == None`）扫描阻塞期间触发并发溢出时，`resync_needed` 不得被误清，新增溢出对端必须收敛；
/// 2) 尚未在 `PeerRegistry` 标 online 的未认证 `Hello` 对端在 `pending >= 256` 溢出后，必须经有界未认证队列恢复并回填 `ack_nonce`。
#[tokio::test]
async fn pr223_fix6_batch1_concurrent_overflow_and_unauth_hello_overflow_converge() {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};

    let fx = peer_fixture();
    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let cap = super::events::MAX_PENDING_CONTROL_DEVICES;

    let mut devices = BTreeMap::new();
    // 填充设备仍通过真实 presence 进入队列，但无需授权 replay：仅为下方断言
    // 关注的设备配置策略，避免每个 worker 串行重读并克隆数百条无关策略。
    for extra in ["dev-ovf-0", "dev-late-batch1", "dev-unauth-ovf"] {
        devices.insert(
            extra.into(),
            PeerDevicePolicy {
                device_name: extra.into(),
                mode: PeerAccessMode::Observe,
                agents: vec![],
            },
        );
    }
    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: true,
            devices,
        },
    )
    .unwrap();

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    seed(
        &llm.agent_state_registry,
        "pane-b1",
        "claude-code",
        AgentRunState::Idle,
        "ready".into(),
        vec![],
        None,
    );
    reconcile_observed_instance(
        &llm.agent_state_registry,
        "pane-b1",
        "claude-code",
        Some("10:1"),
    );

    let (_st_tx, status_rx) = watch::channel(TransportStatus::Online);
    struct DummyT(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for DummyT {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(&self, _: AppFrame) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
            broadcast::channel(4).1
        }
        fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame> {
            broadcast::channel(4).1
        }
    }
    let transport: Arc<dyn kaya_core::remote::transport::RemoteTransport> =
        Arc::new(DummyT(status_rx));
    let mut assembled = super::assemble_with_sender(
        fx.app.handle(),
        sender.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Self",
    );

    // ─── Part A：未认证 Hello 溢出 + Batch 1 扫描期间并发溢出 ───
    // 先让 dev-unauth-ovf 建流后 Bye 下线，使其处于「offline 且切新流须 challenge-response 握手」态。
    let prev_hello = AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some("dev-unauth-ovf".into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            "s-unauth-old",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "dev-unauth-ovf".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .unwrap(),
    };
    assert!(assembled.pump.handle_app_frame(&prev_hello).await);
    let prev_bye = AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some("dev-unauth-ovf".into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            "s-unauth-old",
            2,
            PeerFrameV2::Bye(kaya_core::remote::peer_protocol::PeerByeV2 {
                reason: kaya_core::remote::peer_protocol::PeerByeReason::Shutdown,
            }),
        ))
        .unwrap(),
    };
    assert!(assembled.pump.handle_app_frame(&prev_bye).await);
    assembled.pump.drain_control_workers().await;
    let _ = sender.drain();
    assert!(
        shared
            .registry
            .get("dev-unauth-ovf")
            .is_some_and(|p| !p.online),
        "dev-unauth-ovf Bye 后必须处于 offline"
    );

    let mut permits = Vec::new();
    for i in 0..super::events::MAX_CONTROL_INFLIGHT_GLOBAL {
        permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(&format!("hold-r-{i}"), true)
                .expect("acquire replay slot"),
        );
        permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(&format!("hold-h-{i}"), false)
                .expect("acquire hello slot"),
        );
    }

    // 1. 填满 256 个 pending 槽位（但 registry 尚未登记为 online 的第 257 个未认证 Hello + 1 个 online 溢出）
    for i in 0..cap {
        let dev = format!("dev-{i:03}");
        assembled.pump.handle_presence(&PresenceFrame {
            v: PROTOCOL_VERSION,
            device_id: dev.clone(),
            online: true,
            meta: Some(PresenceMeta {
                device_name: dev,
                app_version: "3.3.6".into(),
            }),
        });
    }
    // 溢出 1：online 对端 dev-ovf-0
    assembled.pump.handle_presence(&PresenceFrame {
        v: PROTOCOL_VERSION,
        device_id: "dev-ovf-0".into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "dev-ovf-0".into(),
            app_version: "3.3.6".into(),
        }),
    });
    // 溢出 2：未在 PeerRegistry 标 online 的未认证 Hello 对端 dev-unauth-ovf（带 challenge_nonce）
    let unauth_hello = AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some("dev-unauth-ovf".into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            "s-unauth-ovf",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "dev-unauth-ovf".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: Some("nonce-unauth-257".into()),
                ack_nonce: None,
            }),
        ))
        .unwrap(),
    };
    assert!(assembled.pump.handle_app_frame(&unauth_hello).await);
    assert!(
        shared
            .registry
            .get("dev-unauth-ovf")
            .is_none_or(|p| !p.online),
        "dev-unauth-ovf 尚未收到 presence，此时不得已标 online"
    );

    // 2. 挂一次性 Batch-1 resync hook：进入 Batch 1（cursor==None）扫描时先阻塞，
    //    在主线程占回槽位并再触发一次并发溢出（新上线 dev-late-batch1），再放行扫描。
    let hook_fired = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let entered_tx = Arc::new(std::sync::Mutex::new(entered_tx));
    {
        let fired = hook_fired.clone();
        let entered_tx = entered_tx.clone();
        let release_rx = release_rx.clone();
        assembled
            .pump
            .control_workers
            .set_resync_hook_for_test(Some(Arc::new(move || {
                if !fired.swap(true, Ordering::SeqCst) {
                    let _ = entered_tx.lock().unwrap().send(());
                    let _ = release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5));
                }
            })));
    }

    // 释放初始 permits，待 pending 排空触发 Batch 1 resync 并停在 hook 上。
    drop(permits);
    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Batch 1 resync 应进入 hook");
    })
    .await
    .unwrap();

    // 在 Batch 1 扫描期间重新占满槽位 + 塞满 pending + 触发 dev-late-batch1 并发溢出！
    let mut batch1_permits = Vec::new();
    for i in 0..super::events::MAX_CONTROL_INFLIGHT_GLOBAL {
        batch1_permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(&format!("b1-r-{i}"), true)
                .expect("reacquire replay slot"),
        );
        batch1_permits.push(
            assembled
                .pump
                .control_workers
                .try_acquire_for_test(&format!("b1-h-{i}"), false)
                .expect("reacquire hello slot"),
        );
    }
    for i in 0..cap {
        let dev = format!("dev-b1-{i:03}");
        assembled.pump.handle_presence(&PresenceFrame {
            v: PROTOCOL_VERSION,
            device_id: dev.clone(),
            online: true,
            meta: Some(PresenceMeta {
                device_name: dev,
                app_version: "3.3.6".into(),
            }),
        });
    }
    let ovf_before_late = assembled.pump.control_workers.overflow_events();
    assembled.pump.handle_presence(&PresenceFrame {
        v: PROTOCOL_VERSION,
        device_id: "dev-late-batch1".into(),
        online: true,
        meta: Some(PresenceMeta {
            device_name: "dev-late-batch1".into(),
            app_version: "3.3.6".into(),
        }),
    });
    assert!(
        assembled.pump.control_workers.overflow_events() > ovf_before_late,
        "Batch 1 期间必须确实触发并发溢出"
    );

    // 放行 Batch 1 扫描并释放槽位，等待完整排空收敛。
    let _ = release_tx.send(());
    drop(batch1_permits);
    tokio::time::timeout(
        Duration::from_secs(10),
        assembled.pump.drain_control_workers(),
    )
    .await
    .expect("Batch 1 并发溢出与未认证溢出均应排空收敛");

    let frames = sender.drain();
    let mut hello_devs = HashSet::new();
    let mut replay_devs = HashSet::new();
    let mut unauth_got_ack = false;
    for (dev, frame) in frames {
        match frame {
            PeerFrameV2::Hello(h) => {
                if dev == "dev-unauth-ovf" && h.ack_nonce.as_deref() == Some("nonce-unauth-257") {
                    unauth_got_ack = true;
                }
                hello_devs.insert(dev);
            }
            PeerFrameV2::AgentEvent(ev) if ev.pane_id == "pane-b1" => {
                replay_devs.insert(dev);
            }
            _ => {}
        }
    }

    assert!(
        unauth_got_ack,
        "未在 PeerRegistry 标 online 的溢出 Hello 对端必须恢复并回填 challenge_nonce"
    );
    assert!(
        hello_devs.contains("dev-ovf-0") && replay_devs.contains("dev-ovf-0"),
        "初始溢出对端 dev-ovf-0 必须收敛"
    );
    assert!(
        hello_devs.contains("dev-late-batch1") && replay_devs.contains("dev-late-batch1"),
        "Batch 1 期间并发溢出的 dev-late-batch1 绝不得被漏扫"
    );
}

/// 回归锁（C2）：会话票据 `session_ticket.revoke()` 立即阻断所有执行端授权裁决（含无 `queued_input` 纯授权、
/// 以及执行池满 Busy 拒绝分支）：零落权、零写 PTY、零发帧、零发 UI 事件。
#[tokio::test]
async fn pr223_c2_revoked_session_blocks_grant_decision_commit_and_emissions() {
    use super::bridge::SessionRevocationTicket;
    use kaya_core::remote::peer_access::load_peer_access_with_stamp;
    use std::sync::atomic::AtomicU64;

    let fx = peer_fixture();
    let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let dir = peer_access_dir_for(&fx.home);
    let mut devices = BTreeMap::new();
    devices.insert(
        peer_a.to_string(),
        PeerDevicePolicy {
            device_name: "Peer A".into(),
            mode: PeerAccessMode::Control,
            agents: vec!["claude-code".into()],
        },
    );
    save_peer_access(
        &dir,
        &PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: true,
            devices,
        },
    )
    .unwrap();

    let logout_epoch = Arc::new(AtomicU64::new(0));
    let ticket = Arc::new(SessionRevocationTicket::new(logout_epoch.clone(), 0));
    let shared = PeerShared::default();
    let recording_sender = Arc::new(RecordingPeerSender::default());
    let sender_dyn: Arc<dyn PeerSender> = recording_sender.clone();

    let llm = fx.app.state::<kaya_core::llm::state::LLMState>();
    let pty = fx.app.state::<PtyState>();
    seed(
        &llm.agent_state_registry,
        "tab-c2-grant",
        "claude-code",
        AgentRunState::Waiting,
        "confirm?".into(),
        vec![],
        None,
    );
    reconcile_observed_instance(
        &llm.agent_state_registry,
        "tab-c2-grant",
        "claude-code",
        Some("10:1"),
    );

    let (_st_tx, status_rx) = watch::channel(TransportStatus::Online);
    struct DummyT(watch::Receiver<TransportStatus>);
    #[async_trait::async_trait]
    impl kaya_core::remote::transport::RemoteTransport for DummyT {
        fn status(&self) -> watch::Receiver<TransportStatus> {
            self.0.clone()
        }
        async fn send(&self, _: AppFrame) -> Result<(), kaya_core::remote::transport::RemoteError> {
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<AppFrame> {
            broadcast::channel(4).1
        }
        fn subscribe_presence(&self) -> broadcast::Receiver<PresenceFrame> {
            broadcast::channel(4).1
        }
    }
    let transport: Arc<dyn kaya_core::remote::transport::RemoteTransport> =
        Arc::new(DummyT(status_rx));
    let mut assembled = super::assemble_with_sender_and_ticket(
        fx.app.handle(),
        recording_sender.clone(),
        &transport,
        shared.clone(),
        &llm,
        &pty,
        peer_self,
        std::path::PathBuf::from(&fx.home).join("device.json"),
        "Self",
        ticket.clone(),
    );

    // 打开 peer_a 在线态与 stream "s-c2-grant"
    let hello_frame = AppFrame {
        v: PROTOCOL_VERSION,
        target_device_id: None,
        from_device_id: Some(peer_a.into()),
        from_client_id: None,
        payload: encode_peer_envelope(&PeerEnvelopeV2::new(
            "s-c2-grant",
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ))
        .unwrap(),
    };
    assert!(assembled.pump.handle_app_frame(&hello_frame).await);
    assembled.pump.drain_control_workers().await;
    let _ = recording_sender.drain();

    let stream_id = "s-c2-grant".to_string();
    let deps = assembled.node_deps.clone();
    let conn_epoch = deps.write_receipts.current_epoch(peer_a);

    let ui_events = Arc::new(FastMutex::new(Vec::<serde_json::Value>::new()));
    let ui_capture = ui_events.clone();
    let _listener = fx.app.listen(PEER_FRAME_EVENT, move |ev| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(ev.payload()) {
            ui_capture.lock().push(v);
        }
    });

    let (_, stamp) = load_peer_access_with_stamp(&dir).unwrap();
    let access_epoch_now = shared
        .access_epoch
        .load(std::sync::atomic::Ordering::SeqCst);
    let g_no_queue = shared
        .grants
        .create_pending_checked_with_access(
            peer_a,
            "tab-c2-grant",
            "claude-code",
            "10:1",
            "req-no-queue",
            "cmd".into(),
            None,
            shared.grants.device_epochs_for(peer_a),
            shared.grants.pane_epoch_for("tab-c2-grant"),
            Some(stream_id.clone()),
            Some(conn_epoch),
            &shared.access_epoch,
            access_epoch_now,
            &dir,
            &stamp,
        )
        .created
        .unwrap();
    let g_busy = shared
        .grants
        .create_pending_checked_with_access(
            peer_a,
            "tab-c2-grant",
            "claude-code",
            "10:1",
            "req-busy",
            "cmd2".into(),
            None,
            shared.grants.device_epochs_for(peer_a),
            shared.grants.pane_epoch_for("tab-c2-grant"),
            Some(stream_id.clone()),
            Some(conn_epoch),
            &shared.access_epoch,
            access_epoch_now,
            &dir,
            &stamp,
        )
        .created
        .unwrap();

    // 模拟登出在 runtime 锁忙时仅吊销 session_ticket（不调用 clear_all）。
    ticket.revoke();

    // 1) 无 queued_input 的纯授权裁决：必须返回 session_revoked、零落权、零发帧、零 UI 事件。
    let err = super::grants::respond_on_executor_bound(
        Some(fx.app.handle().clone()),
        sender_dyn.clone(),
        shared.grants.clone(),
        deps.clone(),
        Some(peer_a),
        &g_no_queue.grant_id,
        "tab-c2-grant",
        "claude-code",
        "10:1",
        true,
        Some(&stream_id),
    )
    .await
    .expect_err("已撤销会话的授权裁决必须被拒绝");
    assert_eq!(err, "session_revoked");
    assert!(
        !shared
            .grants
            .is_granted(peer_a, "tab-c2-grant", "claude-code", "10:1"),
        "已撤销会话绝不得落授权"
    );

    // 2) 执行池满分支（dispatch_grant_decision_bound）：同样零发帧、零 UI 事件。
    let executor = super::node::BoundedPeerExecutor::default();
    let mut busy_permits = Vec::new();
    while let Ok(p) = executor.try_acquire(peer_a) {
        busy_permits.push(p);
    }
    assert!(!busy_permits.is_empty());
    super::node::dispatch_grant_decision_bound(
        fx.app.handle().clone(),
        &executor,
        sender_dyn.clone(),
        shared.grants.clone(),
        deps.clone(),
        peer_a.to_string(),
        PeerGrantSync {
            grant_id: g_busy.grant_id.clone(),
            pane_id: "tab-c2-grant".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Decision { approved: true },
        },
        Some(super::node::RpcStreamBinding {
            stream_id: stream_id.clone(),
            conn_epoch,
            grant_device_epochs: shared.grants.device_epochs_for(peer_a),
        }),
    );

    assert!(
        recording_sender.drain().is_empty(),
        "撤销后任何授权裁决路径均不得发送 wire 帧"
    );
    assert!(
        ui_events.lock().is_empty(),
        "撤销后任何授权裁决路径均不得发出 UI grant_sync 事件"
    );
}

/// L353 回归锁：挂起授权超过 `PENDING_GRANT_TTL` 后，即便没有任何后续 `WriteRequest` /
/// `create_pending` 调用，后台周期清理任务也必须主动清理台账并向对端与本地 UI 广播
/// `GrantSync::Resolved(Expired)`（已进入 `write_started` 的条目仍静默排除），
/// 并在 `shutdown_rx` / `session_ticket` 吊销时立即退出。
#[tokio::test(start_paused = true)]
async fn proactive_expired_grant_sweeper_delivers_expired_with_zero_followup_requests() {
    use kaya_core::remote::peer_access::load_peer_access_with_stamp;
    use kaya_core::remote::peer_agent_access::PENDING_GRANT_TTL;
    use std::sync::atomic::AtomicU64;

    let fx = peer_fixture();
    let shared = PeerShared::default();
    shared.install_peer_frame_emitter(fx.app.handle());
    let sender = Arc::new(RecordingPeerSender::default());
    let sender_dyn: Arc<dyn PeerSender> = sender.clone();

    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAC";
    let mut devices = BTreeMap::new();
    for (id, name) in [(peer_a, "A"), (peer_b, "B")] {
        devices.insert(
            id.to_owned(),
            PeerDevicePolicy {
                device_name: name.to_owned(),
                mode: PeerAccessMode::Control,
                agents: vec![],
            },
        );
    }
    let access_dir = peer_access_dir_for(&fx.home);
    save_peer_access(
        &access_dir,
        &PeerAccessConfig {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: true,
            devices,
        },
    )
    .unwrap();
    let (_cfg, stamp) = load_peer_access_with_stamp(&access_dir).unwrap();
    let access_epoch = AtomicU64::new(0);

    for (dev, name, sid) in [(peer_a, "Peer-A", "sA"), (peer_b, "Peer-B", "sB")] {
        shared.registry.upsert_hello(
            dev,
            &PeerHelloV2 {
                device_name: name.into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            1,
        );
        let env = PeerEnvelopeV2::new(
            sid,
            1,
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: name.into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        );
        let mut streams = shared.agent_streams.lock();
        assert!(streams
            .accept_authenticated_with_evicted(dev, &env, true)
            .is_some());
    }

    let ui_events: Arc<FastMutex<Vec<serde_json::Value>>> = Arc::new(FastMutex::new(Vec::new()));
    let ui_cap = ui_events.clone();
    let _unlisten = fx.app.listen(PEER_FRAME_EVENT, move |ev| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(ev.payload()) {
            ui_cap.lock().push(v);
        }
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (_status_tx, status_rx) = watch::channel(TransportStatus::Online);
    shared.grants.set_shutdown(shutdown_rx.clone());
    let deps = node_deps_for_shared(&fx, &shared);

    let pane_epoch = shared.grants.pane_epoch_for("tab-sweep");
    let g_exp = shared
        .grants
        .create_pending_checked_with_access(
            peer_a,
            "tab-sweep",
            "claude-code",
            "10:1",
            "req-sweep-exp",
            "cmd-exp".into(),
            None,
            shared.grants.device_epochs_for(peer_a),
            pane_epoch,
            Some("sA".into()),
            Some(shared.write_receipts.current_epoch(peer_a)),
            &access_epoch,
            0,
            &access_dir,
            &stamp,
        )
        .created
        .expect("pending grant for peer_a")
        .grant_id;
    let g_started = shared
        .grants
        .create_pending_checked_with_access(
            peer_b,
            "tab-sweep",
            "claude-code",
            "10:1",
            "req-sweep-started",
            "cmd-started".into(),
            None,
            shared.grants.device_epochs_for(peer_b),
            pane_epoch,
            Some("sB".into()),
            Some(shared.write_receipts.current_epoch(peer_b)),
            &access_epoch,
            0,
            &access_dir,
            &stamp,
        )
        .created
        .expect("pending grant for peer_b")
        .grant_id;
    let lease_b = shared
        .grants
        .begin_pending_decision(&g_started, Some(peer_b), "tab-sweep", "claude-code", "10:1")
        .unwrap()
        .expect("lease for peer_b");
    assert!(shared
        .grants
        .mark_lease_write_started_if_valid_locked_only(&lease_b));

    let sweeper = super::node::spawn_expired_grant_sweeper(
        fx.app.handle().clone(),
        sender_dyn.clone(),
        shared.grants.clone(),
        deps.clone(),
        shutdown_rx.clone(),
        status_rx.clone(),
    );

    // 让后台 sweeper 先进入首个 sleep 周期，再推进虚拟时钟越过 PENDING_GRANT_TTL + 扫频周期。
    tokio::task::yield_now().await;
    tokio::time::advance(PENDING_GRANT_TTL + super::node::PENDING_GRANT_SWEEP_INTERVAL).await;

    let exp_sync = tokio::time::timeout(
        Duration::from_secs(3),
        sender.wait_matching(|(d, f)| match f {
            PeerFrameV2::GrantSync(gs) if d == peer_a && gs.grant_id == g_exp => Some(gs.clone()),
            _ => None,
        }),
    )
    .await
    .expect("sweeper must proactively send GrantSync::Expired");
    assert!(matches!(
        exp_sync.action,
        PeerGrantAction::Resolved(PeerGrantResolution::Expired)
    ));

    let leftover = sender.drain();
    assert!(
        !leftover.iter().any(|(d, f)| {
            d == peer_b && matches!(f, PeerFrameV2::GrantSync(gs) if gs.grant_id == g_started)
        }),
        "write_started 条目绝不可广播 Expired: {leftover:?}"
    );
    assert_eq!(shared.grants.pending_count(), 0);
    assert_eq!(shared.grants.pending_meta_len(), 0);
    {
        let emitted = ui_events.lock();
        assert!(emitted.iter().any(|ev| {
            ev["from_device_id"] == peer_a
                && ev["direction"] == "local_exec"
                && ev["frame"]["type"] == "grant_sync"
                && ev["frame"]["grant_id"] == g_exp
                && ev["frame"]["action"] == "resolved"
                && ev["frame"]["status"] == "expired"
        }));
        assert!(!emitted.iter().any(|ev| {
            ev["frame"]["type"] == "grant_sync" && ev["frame"]["grant_id"] == g_started
        }));
    }

    // 1) shutdown_rx 置位后 sweeper 立即退出。
    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), sweeper)
        .await
        .expect("sweeper must exit on shutdown")
        .expect("sweeper join");

    // 2) session_ticket 吊销同样立即终止 sweeper。
    let (_sd2_tx, sd2_rx) = watch::channel(false);
    let ticket = Arc::new(super::SessionRevocationTicket::always_live());
    let shared2 = PeerShared::default();
    let mut deps2 = node_deps_for_shared(&fx, &shared2);
    deps2.write_receipts = shared2.write_receipts.with_session_ticket(ticket.clone());
    let sweeper2 = super::node::spawn_expired_grant_sweeper(
        fx.app.handle().clone(),
        sender_dyn,
        shared2.grants.clone(),
        deps2,
        sd2_rx,
        status_rx,
    );
    ticket.revoke();
    tokio::time::timeout(Duration::from_secs(1), sweeper2)
        .await
        .expect("sweeper must exit on session_ticket revoke")
        .expect("sweeper2 join");
}

/// L378 回归锁：同时携带 `text` 与 `key`（`(Some(_), Some(_))`）必须在
/// `normalize_input_payload`、`dispatch_write_request` 与 `peer_agent_write_inner` 均被拒绝为 `BadRequest`。
#[tokio::test]
async fn simultaneous_text_and_key_rejected_as_bad_request() {
    use kaya_core::remote::peer_agent_access::QueuedRemoteInput;

    for text in [Some("hello".into()), Some(String::new())] {
        assert_eq!(
            super::node::normalize_input_payload(&QueuedRemoteInput {
                text,
                key: Some("enter".into()),
                submit: false,
            }),
            Err(PeerErrorCode::BadRequest)
        );
    }
    assert!(super::node::normalize_input_payload(&QueuedRemoteInput {
        text: Some("hello".into()),
        key: None,
        submit: false,
    })
    .is_ok());
    assert!(super::node::normalize_input_payload(&QueuedRemoteInput {
        text: None,
        key: Some("enter".into()),
        submit: false,
    })
    .is_ok());

    let fx = peer_fixture();
    let remote = fx.app.state::<RemoteState>();
    let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
    for text in [Some("hello".into()), Some(String::new())] {
        let res = peer_agent_write_inner(
            fx.app.handle(),
            &remote,
            peer_b.into(),
            "tab-1".into(),
            "claude-code".into(),
            "10:1".into(),
            text,
            Some("enter".into()),
            false,
            false,
            RemoteGrantOrigin::Desktop {
                conversation_id: "c-mutex".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            PeerWriteResult::Err {
                code: PeerErrorCode::BadRequest
            }
        );
    }
    // 对照组：仅传 key 时不触发互斥 BadRequest，继续进入后续路由校验。
    let key_only_res = peer_agent_write_inner(
        fx.app.handle(),
        &remote,
        peer_b.into(),
        "tab-1".into(),
        "claude-code".into(),
        "10:1".into(),
        None,
        Some("enter".into()),
        false,
        false,
        RemoteGrantOrigin::Desktop {
            conversation_id: "c-key-only".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        key_only_res,
        PeerWriteResult::Err {
            code: PeerErrorCode::StaleInstance
        }
    );

    let shared = PeerShared::default();
    let sender = Arc::new(RecordingPeerSender::default());
    let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
    save_peer_access(
        &peer_access_dir_for(&fx.home),
        &access_cfg_for(peer_a, PeerAccessMode::Control, vec![]),
    )
    .unwrap();
    shared.registry.upsert_hello(
        peer_a,
        &PeerHelloV2 {
            device_name: "A".into(),
            protocol_v: PEER_PROTOCOL_VERSION,
            challenge_nonce: None,
            ack_nonce: None,
        },
        1,
    );
    let deps = node_deps_for_shared(&fx, &shared);
    let exec = BoundedPeerExecutor::default();
    super::node::dispatch_write_request(
        fx.app.handle().clone(),
        &exec,
        sender.clone(),
        shared.grants.clone(),
        deps,
        peer_a.into(),
        PeerWriteRequest {
            request_id: "w-mutex".into(),
            pane_id: "tab-1".into(),
            agent_id: "claude-code".into(),
            generation: "10:1".into(),
            op: PeerWriteOp::Input {
                text: Some("hello".into()),
                key: Some("enter".into()),
                submit: false,
                queue_on_grant: false,
                require_existing_grant: false,
            },
        },
    );
    let reply = tokio::time::timeout(
        Duration::from_secs(3),
        sender.wait_matching(|(d, f)| match f {
            PeerFrameV2::WriteReply(r) if d == peer_a && r.request_id == "w-mutex" => {
                Some(r.result.clone())
            }
            _ => None,
        }),
    )
    .await
    .expect("WriteReply for simultaneous text+key");
    assert_eq!(
        reply,
        PeerWriteResult::Err {
            code: PeerErrorCode::BadRequest
        }
    );
    assert_eq!(shared.grants.pending_count(), 0);
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn peer_authority_ignores_chat_workspace_and_rejects_redirected_host() {
    use kaya_core::remote::peer_access::{
        load_peer_access, load_peer_access_with_stamp, peer_access_stamp_matches, save_peer_access,
        PeerAccessConfig,
    };
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let workspace = home.join(".kaya/remote");
    let dir = peer_access_dir_for(home.to_str().unwrap());
    let grant = PeerAccessConfig {
        enabled: true,
        ..Default::default()
    };
    save_peer_access(&workspace, &grant).unwrap();
    assert!(!load_peer_access(&dir).enabled);
    assert_eq!(dir, home.join(".kaya-host/remote-access"));
    save_peer_access(&dir, &grant).unwrap();
    let (current, stamp) = load_peer_access_with_stamp(&dir).unwrap();
    assert!(current.enabled);
    assert!(peer_access_stamp_matches(&dir, &stamp));
    std::fs::rename(home.join(".kaya-host"), home.join("original")).unwrap();
    symlink(home.join("original"), home.join(".kaya-host")).unwrap();
    assert!(!peer_access_stamp_matches(&dir, &stamp));
    assert!(!load_peer_access(&dir).enabled);
    assert!(load_peer_access_with_stamp(&dir).is_err());
    assert!(save_peer_access(&dir, &grant).is_err());
    std::fs::remove_file(home.join(".kaya-host")).unwrap();
    std::fs::rename(home.join("original"), home.join(".kaya-host")).unwrap();
    std::fs::hard_link(dir.join("peers.json"), workspace.join("alias")).unwrap();
    assert!(!load_peer_access(&dir).enabled);
    assert!(load_peer_access_with_stamp(&dir).is_err());
    assert!(!peer_access_stamp_matches(&dir, &stamp));
}
