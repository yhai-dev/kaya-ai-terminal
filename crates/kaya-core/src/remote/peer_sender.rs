//! device↔device peer v2 帧出站端口 + watcher 状态跨机扇出 + 隐私脱敏/有界截断。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};

use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
use crate::agents::observation::NativeObservation;
use crate::agents::state_projection::AgentStateProjection;
use crate::agents::state_registry::{
    entry_snapshot, AgentInstanceState, AgentRunState, AgentStateRegistry,
};
use crate::history::io::is_valid_tab_id;
use crate::llm::scrub::{self, ScrubLevel};
use crate::pty::history::clean_terminal_text;
use crate::pty::interaction_watch::{
    AgentUiStatus, InteractionWatcher, MenuOption, TabObservation, OBSERVATION_TAIL_LINES,
};
use crate::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};

use super::peer_access::{
    access_mode_for, load_peer_access_with_stamp, peer_access_stamp_matches, PeerAccessConfig,
    PeerAccessStamp,
};
use super::peer_agent_access::{screen_fingerprint, waiting_tickets, PROJECTION_LIMIT};
use super::peer_protocol::{
    encode_peer_envelope, is_valid_peer_generation, is_valid_peer_id, PeerAccessMode,
    PeerAgentEventKind, PeerAgentEventV2, PeerEnvelopeV2, PeerFrameV2, PeerNativeObservation,
    PeerReadResult, PeerStateProjection, PEER_REPORT_MAX_BYTES, PEER_SCREEN_MAX_BYTES,
};
use super::peer_registry::PeerRegistry;
use super::protocol::{AppFrame, PROTOCOL_VERSION};
use super::transport::{OutboundFrameMeta, PreSendGuard, RemoteTransport};

pub type PeerSendAck = tokio::sync::oneshot::Receiver<Result<(), String>>;

const TRUNCATION_NOTICE: &str = "[…earlier output truncated]\n";
const STATUS_FIELD_MAX_BYTES: usize = 256;
const METADATA_FIELD_MAX_BYTES: usize = 4 * 1024;

/// 稳态投影心跳刷新间隔（远低于接收端 30s 过期阈值），确保长时静默任务不因接收端 TTL 失效，
/// 同时在 P2 队列入队后遭覆盖淘汰时提供有界自愈。
pub const PROJECTION_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const PROJECTION_RETRY_BASE: Duration = Duration::from_secs(2);
const PROJECTION_RETRY_MAX: Duration = Duration::from_secs(16);
const PROJECTION_MAX_CONSECUTIVE_RETRIES: u32 = 4;
/// 连续突发重试耗尽后退化为低频恢复探针间隔（> PROJECTION_RETRY_MAX 且 < 接收端 30s 过期阈值），
/// 既防止背压期间热重试风暴，又绝不永久饿死稳态心跳与恢复收敛。
const PROJECTION_RECOVERY_PROBE_INTERVAL: Duration = Duration::from_secs(20);

/// peer v2 帧出站端口：同步非阻塞进入传输层三级优先级队列。
pub trait PeerSender: Send + Sync + 'static {
    fn send_to(&self, target_device_id: &str, frame: PeerFrameV2);

    /// 可观测入队失败的非阻塞发送；默认实现回退到 `send_to` 以兼容测试桩。
    fn try_send_to(&self, target_device_id: &str, frame: PeerFrameV2) -> Result<(), String> {
        self.send_to(target_device_id, frame);
        Ok(())
    }

    /// 带发送前实时校验闭包的可失败发送：即使帧在队列等待期间，底层在真正写出 socket 前
    /// 也会再次调用 `guard()`，返回 `false` 即静默丢弃并绝不写出。
    fn send_to_checked(
        &self,
        target_device_id: &str,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), String> {
        if let Some(ref g) = guard {
            if !g() {
                return Err("pre_send_guard_rejected".to_string());
            }
        }
        self.try_send_to(target_device_id, frame)
    }

    /// 同 `send_to_checked`，但允许为 wire 本身不携带 `pane_id` 的帧（如 `ReadReply`）显式标注
    /// `pane_id`，确保 `purge_queued_for(target, Some(pane_id))` 在实例退出/撤权时立即驱逐在途读回执。
    fn send_to_checked_for_pane(
        &self,
        target_device_id: &str,
        pane_id: Option<&str>,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), String> {
        let _ = pane_id;
        self.send_to_checked(target_device_id, frame, guard)
    }

    /// 同 `send_to_checked_for_pane`，但强制该帧不可被 P2 遥测挤掉（路由至 P1 非可丢通道），
    /// 用于 `Control <-> Observe` 权限变更通知等控制态更新。
    fn send_to_checked_non_droppable_for_pane(
        &self,
        target_device_id: &str,
        pane_id: Option<&str>,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), String> {
        self.send_to_checked_for_pane(target_device_id, pane_id, frame, guard)
    }

    /// 带发送前实时守卫与真实写线回执的发送；默认实现委托 `send_to_checked` 并返回 `Ok(None)`。
    fn send_to_checked_acked(
        &self,
        target_device_id: &str,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<Option<PeerSendAck>, String> {
        self.send_to_checked(target_device_id, frame, guard)
            .map(|()| None)
    }

    /// 权限撤销或实例退出时，立即清空出站队列中发往目标设备（可选限定 `pane_id`）的待发敏感内容帧。
    fn purge_queued_for(&self, _target_device_id: &str, _pane_id: Option<&str>) {}

    /// 登出/切号时立即清空出站队列中全部非 `Bye` 的待发 peer 业务帧（默认空操作以兼容外部 mock）。
    fn purge_peer_queued_all(&self) {}

    fn send_to_acked(&self, target_device_id: &str, frame: PeerFrameV2) -> Option<PeerSendAck> {
        self.send_to(target_device_id, frame);
        None
    }

    fn send_urgent(&self, target_device_id: &str, frame: PeerFrameV2) {
        self.send_to(target_device_id, frame);
    }

    fn send_urgent_acked(&self, target_device_id: &str, frame: PeerFrameV2) -> Option<PeerSendAck> {
        self.send_urgent(target_device_id, frame);
        None
    }
}

// ─── 出站脱敏与保留尾部的有界截断 ───────────────────────────────────────────

pub fn scrub_outgoing(text: &str) -> String {
    scrub_outgoing_with_level(text, ScrubLevel::Balanced)
}

pub fn scrub_outgoing_with_level(text: &str, level: ScrubLevel) -> String {
    let cleaned = clean_terminal_text(text);
    scrub::scrub_text(&cleaned, level).text
}

/// UTF-8 char-boundary 保留尾行的有界截断：总字节（含前缀截断提示）严格 `<= max_bytes`，绝不砍掉最新尾行。
pub fn truncate_tail_with_notice(text: &str, max_bytes: usize, notice: &str) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    if max_bytes == 0 {
        return (String::new(), true);
    }
    if notice.len() >= max_bytes {
        let mut start = text.len() - max_bytes;
        while start < text.len() && !text.is_char_boundary(start) {
            start += 1;
        }
        return (text[start..].to_owned(), true);
    }
    let tail_budget = max_bytes - notice.len();
    let mut start = text.len() - tail_budget;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (format!("{notice}{}", &text[start..]), true)
}

pub fn sanitize_peer_output(raw: &str, max_bytes: usize, strict_scrub: bool) -> (String, bool) {
    let level = if strict_scrub {
        ScrubLevel::Strict
    } else {
        ScrubLevel::Balanced
    };
    let scrubbed = scrub_outgoing_with_level(raw, level);
    truncate_tail_with_notice(&scrubbed, max_bytes, TRUNCATION_NOTICE)
}

pub fn sanitize_peer_screen(raw: &str, strict_scrub: bool) -> (String, bool) {
    sanitize_peer_output(raw, PEER_SCREEN_MAX_BYTES, strict_scrub)
}

pub fn sanitize_peer_report(raw: &str, max_bytes: usize, strict_scrub: bool) -> (String, bool) {
    sanitize_peer_output(raw, max_bytes.clamp(1, PEER_REPORT_MAX_BYTES), strict_scrub)
}

/// 兼容单输出接口：过行覆写还原 + Balanced 脱敏 + 保留尾行截断（含提示总字节严格 `<= 8 KiB`）。
pub fn sanitize_peer_text(text: &str) -> String {
    sanitize_peer_screen(text, false).0
}

pub fn sanitize_excerpt(text: &str) -> String {
    sanitize_peer_screen(text, false).0
}

fn sanitize_metadata_text(raw: &str) -> String {
    let scrubbed = scrub_outgoing(raw);
    truncate_tail_with_notice(&scrubbed, METADATA_FIELD_MAX_BYTES, "").0
}

fn sanitize_status_field(raw: &str) -> Option<String> {
    let scrubbed = scrub_outgoing(raw);
    let trimmed = scrubbed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bounded = truncate_tail_with_notice(trimmed, STATUS_FIELD_MAX_BYTES, "").0;
    Some(bounded)
}

/// 逐字段清洗状态栏文本，防模型/思考/权限/上下文明细夹带环境或密钥片段。
pub fn sanitize_agent_ui_status(status: &AgentUiStatus) -> Option<AgentUiStatus> {
    let cleaned = AgentUiStatus {
        model: status.model.as_deref().and_then(sanitize_status_field),
        thinking: status.thinking.as_deref().and_then(sanitize_status_field),
        permission: status.permission.as_deref().and_then(sanitize_status_field),
        context_pct: status.context_pct,
        context_detail: status
            .context_detail
            .as_deref()
            .and_then(sanitize_status_field),
    };
    (!cleaned.is_empty()).then_some(cleaned)
}

// ─── RelayPeerSender（无 300s 阻塞重试 worker，直接进三级优先级队列）─────────

pub struct RelayPeerSender<T: RemoteTransport + 'static> {
    transport: Arc<T>,
    stream_id: String,
    stream_seq: AtomicU64,
    send_failures: Arc<AtomicU64>,
    seq_lock: Mutex<()>,
    session_guard: Option<PreSendGuard>,
}

impl<T: RemoteTransport + 'static> RelayPeerSender<T> {
    pub fn new(transport: Arc<T>) -> Self {
        Self {
            transport,
            stream_id: uuid::Uuid::new_v4().to_string(),
            stream_seq: AtomicU64::new(0),
            send_failures: Arc::new(AtomicU64::new(0)),
            seq_lock: Mutex::new(()),
            session_guard: None,
        }
    }

    /// 绑定会话级发送守卫：对所有非 `Bye` 帧既在入队前同步校验，也组合进底层 `PreSendGuard`
    /// 以阻断已在 `OutboundQueue` 中等待写出的旧帧；`Bye` 帧跳过守卫确保优雅退场仍可送达。
    pub fn with_session_guard(mut self, guard: PreSendGuard) -> Self {
        self.session_guard = Some(guard);
        self
    }

    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    pub fn send_failure_count(&self) -> u64 {
        self.send_failures.load(Ordering::Relaxed)
    }

    fn frame_outbound_meta(
        target_device_id: &str,
        pane_id: Option<&str>,
        frame: &PeerFrameV2,
        force_non_droppable: bool,
    ) -> OutboundFrameMeta {
        let sensitive_peer_content = match frame {
            PeerFrameV2::AgentEvent(ev) => ev.event_kind != PeerAgentEventKind::Exited,
            PeerFrameV2::ReadReply(rep) => matches!(rep.result, PeerReadResult::Ok { .. }),
            PeerFrameV2::Bye(_)
            | PeerFrameV2::Hello(_)
            | PeerFrameV2::ReadRequest(_)
            | PeerFrameV2::WriteRequest(_)
            | PeerFrameV2::WriteReply(_)
            | PeerFrameV2::GrantSync(_) => false,
        };
        OutboundFrameMeta {
            peer_target_device_id: Some(target_device_id.to_owned()),
            peer_pane_id: pane_id
                .filter(|p| !p.is_empty())
                .or_else(|| frame.pane_id())
                .map(str::to_owned),
            sensitive_peer_content,
            force_non_droppable,
            spa_epoch: None,
        }
    }

    fn dispatch_checked(
        &self,
        target_device_id: &str,
        pane_id: Option<&str>,
        frame: PeerFrameV2,
        want_ack: bool,
        guard: Option<PreSendGuard>,
    ) -> Result<Option<PeerSendAck>, String> {
        self.dispatch_checked_with_options(target_device_id, pane_id, frame, want_ack, guard, false)
    }

    fn dispatch_checked_with_options(
        &self,
        target_device_id: &str,
        pane_id: Option<&str>,
        frame: PeerFrameV2,
        want_ack: bool,
        guard: Option<PreSendGuard>,
        force_non_droppable: bool,
    ) -> Result<Option<PeerSendAck>, String> {
        if !is_valid_peer_id(target_device_id) {
            self.send_failures.fetch_add(1, Ordering::Relaxed);
            return Err("无效的 target_device_id".into());
        }

        let is_bye = matches!(frame, PeerFrameV2::Bye(_));
        let effective_guard: Option<PreSendGuard> = if !is_bye {
            if let Some(ref sg) = self.session_guard {
                if !sg() {
                    self.send_failures.fetch_add(1, Ordering::Relaxed);
                    return Err("pre_send_guard_rejected".into());
                }
                match guard {
                    Some(caller) => {
                        let sg = sg.clone();
                        Some(Arc::new(move || sg() && caller()))
                    }
                    None => Some(sg.clone()),
                }
            } else {
                guard
            }
        } else {
            guard
        };

        let meta =
            Self::frame_outbound_meta(target_device_id, pane_id, &frame, force_non_droppable);
        let env = PeerEnvelopeV2::new(self.stream_id.clone(), 0, frame);
        let payload = match encode_peer_envelope(&env) {
            Ok(v) => v,
            Err(e) => {
                self.send_failures.fetch_add(1, Ordering::Relaxed);
                return Err(format!("peer v2 信封序列化失败: {e}"));
            }
        };
        let mut app = AppFrame {
            v: PROTOCOL_VERSION,
            target_device_id: Some(target_device_id.to_owned()),
            from_device_id: None,
            from_client_id: None,
            payload,
        };

        // RelayTransport 路径：`stream_seq` 由 OutboundQueue 在**实际出队写 wire 前**
        // 单调分配，避免优先重排 / P2 合并引起接收端 `stream_seq` 倒挂丢帧。
        if let Some(res) =
            self.transport
                .try_send_checked_acked(app.clone(), meta, effective_guard.clone())
        {
            return match res {
                Ok(rx) => Ok(if want_ack {
                    Some(rx)
                } else {
                    drop(rx);
                    None
                }),
                Err(e) => {
                    let failure_num = self.send_failures.fetch_add(1, Ordering::Relaxed);
                    let err = format!("peer 帧入队被拒: {e}");
                    // 严禁在发送热路径同步阻塞落盘；仅在有 tokio runtime 时节流异步写日志。
                    if !cfg!(test) && (failure_num == 0 || failure_num.is_multiple_of(100)) {
                        if let Ok(handle) = tokio::runtime::Handle::try_current() {
                            let target = target_device_id.to_owned();
                            let err_msg = err.clone();
                            handle.spawn(async move {
                                let _ = crate::app_log::io::append_line(
                                    "peer",
                                    "warn",
                                    serde_json::json!({
                                        "event": "peer_send_failed",
                                        "target_device_id": target,
                                        "error": err_msg,
                                    }),
                                )
                                .await;
                            });
                        }
                    }
                    Err(err)
                }
            };
        }

        if let Some(ref check) = effective_guard {
            if !check() {
                self.send_failures.fetch_add(1, Ordering::Relaxed);
                return Err("pre_send_guard_rejected".into());
            }
        }

        // 仅非 RelayTransport 的测试 mock：直接在此单调赋值后 async send_acked。
        let _seq_guard = self.seq_lock.lock();
        let seq = self.stream_seq.fetch_add(1, Ordering::Relaxed) + 1;
        app.payload["stream_seq"] = serde_json::Value::String(seq.to_string());
        drop(_seq_guard);

        // 仅非 RelayTransport 的测试 mock 回退 async send_acked（无 300s 阻塞重试循环）。
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.send_failures.fetch_add(1, Ordering::Relaxed);
            return Err("无可用 tokio runtime".into());
        };
        let transport = self.transport.clone();
        let failures = self.send_failures.clone();
        let guard_for_task = effective_guard;
        let (tx, rx) = tokio::sync::oneshot::channel();
        handle.spawn(async move {
            let outcome = if guard_for_task.as_ref().is_some_and(|check| !check()) {
                Err("pre_send_guard_rejected".into())
            } else {
                match transport.send_acked(app).await {
                    Ok(inner_rx) => inner_rx
                        .await
                        .unwrap_or_else(|_| Err("传输层回执通道已关闭".into())),
                    Err(e) => Err(e.to_string()),
                }
            };
            if outcome.is_err() {
                failures.fetch_add(1, Ordering::Relaxed);
            }
            if want_ack {
                let _ = tx.send(outcome);
            }
        });
        Ok(want_ack.then_some(rx))
    }
}

fn resolved_err_ack(msg: String) -> PeerSendAck {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let _ = tx.send(Err(msg));
    rx
}

impl<T: RemoteTransport + 'static> PeerSender for RelayPeerSender<T> {
    fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
        let _ = self.dispatch_checked(target_device_id, None, frame, false, None);
    }

    fn try_send_to(&self, target_device_id: &str, frame: PeerFrameV2) -> Result<(), String> {
        self.dispatch_checked(target_device_id, None, frame, false, None)
            .map(|_| ())
    }

    fn send_to_checked(
        &self,
        target_device_id: &str,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), String> {
        self.dispatch_checked(target_device_id, None, frame, false, guard)
            .map(|_| ())
    }

    fn send_to_checked_for_pane(
        &self,
        target_device_id: &str,
        pane_id: Option<&str>,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), String> {
        self.dispatch_checked(target_device_id, pane_id, frame, false, guard)
            .map(|_| ())
    }

    fn send_to_checked_non_droppable_for_pane(
        &self,
        target_device_id: &str,
        pane_id: Option<&str>,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), String> {
        self.dispatch_checked_with_options(target_device_id, pane_id, frame, false, guard, true)
            .map(|_| ())
    }

    fn send_to_checked_acked(
        &self,
        target_device_id: &str,
        frame: PeerFrameV2,
        guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<Option<PeerSendAck>, String> {
        self.dispatch_checked(target_device_id, None, frame, true, guard)
    }

    fn purge_queued_for(&self, target_device_id: &str, pane_id: Option<&str>) {
        self.transport.purge_peer_queued(target_device_id, pane_id);
    }

    fn purge_peer_queued_all(&self) {
        self.transport.purge_peer_queued_all();
    }

    fn send_to_acked(&self, target_device_id: &str, frame: PeerFrameV2) -> Option<PeerSendAck> {
        match self.dispatch_checked(target_device_id, None, frame, true, None) {
            Ok(ack) => ack,
            Err(msg) => Some(resolved_err_ack(msg)),
        }
    }

    fn send_urgent(&self, target_device_id: &str, frame: PeerFrameV2) {
        let _ = self.dispatch_checked(target_device_id, None, frame, false, None);
    }

    fn send_urgent_acked(&self, target_device_id: &str, frame: PeerFrameV2) -> Option<PeerSendAck> {
        match self.dispatch_checked(target_device_id, None, frame, true, None) {
            Ok(ack) => ack,
            Err(msg) => Some(resolved_err_ack(msg)),
        }
    }
}

// ─── 事件构帧与权限过滤扇出 ────────────────────────────────────────────────

pub type PeerNativeObserver =
    Arc<dyn Fn(&str, &str, &str) -> Option<NativeObservation> + Send + Sync>;
pub type PeerStateProjectionObserver = Arc<dyn Fn() -> Vec<AgentStateProjection> + Send + Sync>;

fn parse_event_kind(raw: &str) -> Option<PeerAgentEventKind> {
    match raw {
        "agent_appeared" | "appeared" => Some(PeerAgentEventKind::Appeared),
        "agent_exited" | "exited" => Some(PeerAgentEventKind::Exited),
        "waiting" => Some(PeerAgentEventKind::Waiting),
        "idle" => Some(PeerAgentEventKind::Idle),
        "busy" => Some(PeerAgentEventKind::Busy),
        "resolved" => Some(PeerAgentEventKind::Resolved),
        "status_update" => Some(PeerAgentEventKind::StatusUpdate),
        _ => None,
    }
}

fn matching_state_projection(
    snapshots: &[AgentStateProjection],
    tab: &str,
    agent: &str,
    generation: &str,
) -> Option<PeerStateProjection> {
    snapshots
        .iter()
        .find(|p| {
            p.identity.pane_id == tab
                && p.identity.agent_id == agent
                && p.identity.generation.as_deref() == Some(generation)
        })
        .map(PeerStateProjection::from)
}

fn attach_waiting_projection(frame: &mut PeerAgentEventV2) {
    if frame.event_kind != PeerAgentEventKind::Waiting {
        return;
    }
    let tickets = waiting_tickets().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(ticket) = tickets.projection(&frame.pane_id, &frame.agent_id, &frame.generation) {
        frame.waiting_token = Some(ticket.token.clone());
        frame.options = ticket.options.clone();
        if !ticket.excerpt.is_empty() {
            frame.excerpt = Some(ticket.excerpt.clone());
        }
    }
}

/// 严格脱敏短元数据（repo_key / git_branch）出站净化。
fn sanitize_git_meta(raw: &str, max_bytes: usize) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let scrubbed = scrub::scrub_text(raw, ScrubLevel::Strict).text;
    let trimmed = scrubbed.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut cut = max_bytes;
    while !trimmed.is_char_boundary(cut) {
        cut -= 1;
    }
    trimmed[..cut].to_string()
}

pub fn agent_event_v2_from_state_with_kind(
    tab_id: &str,
    entry: &AgentInstanceState,
    event_kind: PeerAgentEventKind,
    access_mode: PeerAccessMode,
) -> Option<PeerAgentEventV2> {
    if entry.agent_id == ANTIGRAVITY_CLI_ID || access_mode == PeerAccessMode::Off {
        return None;
    }
    let generation = entry
        .observed_instance_generation
        .as_deref()
        .filter(|g| is_valid_peer_generation(g))?
        .to_owned();
    let owner_ok = entry.matches_cwd_owner(&entry.agent_id, &generation);
    let cwd = if owner_ok {
        Some(sanitize_metadata_text(
            entry.cwd.as_deref().unwrap_or_default(),
        ))
    } else {
        Some(String::new())
    };
    let project = Some(sanitize_metadata_text(
        entry.project.as_deref().unwrap_or_default(),
    ));
    let repo_key = Some(if owner_ok {
        sanitize_git_meta(entry.repo_key.as_deref().unwrap_or_default(), 256)
    } else {
        String::new()
    });
    let git_branch = Some(if owner_ok {
        sanitize_git_meta(entry.git_branch.as_deref().unwrap_or_default(), 128)
    } else {
        String::new()
    });
    let mut frame = PeerAgentEventV2 {
        pane_id: tab_id.to_owned(),
        agent_id: entry.agent_id.clone(),
        generation,
        event_kind,
        access_mode,
        instance_number: entry.instance_number,
        excerpt: (!entry.excerpt.is_empty()).then(|| sanitize_excerpt(&entry.excerpt)),
        cwd,
        project,
        repo_key,
        git_branch,
        options: Vec::new(),
        waiting_token: None,
        status: entry.ui_status.as_ref().and_then(sanitize_agent_ui_status),
        native_observation: None,
        state_projection: None,
    };
    attach_waiting_projection(&mut frame);
    Some(frame)
}

/// 按 `peers.json` v2 权限筛选后定向扇出给已授权在线对端；未开总开关/非白名单/Off/圈定外/AGY 一律零出站。
pub fn fanout_agent_event_authorized(
    sender: &dyn PeerSender,
    peers: &PeerRegistry,
    access_cfg: &PeerAccessConfig,
    self_device_id: &str,
    base_frame: &PeerAgentEventV2,
) {
    if base_frame.agent_id == ANTIGRAVITY_CLI_ID || !access_cfg.enabled {
        return;
    }
    for peer in peers.list() {
        if !peer.online || peer.device_id == self_device_id || peer.incompatible_version {
            continue;
        }
        let mode = access_mode_for(access_cfg, &peer.device_id, &base_frame.agent_id);
        if mode == PeerAccessMode::Off {
            continue;
        }
        let mut frame = base_frame.clone();
        frame.access_mode = mode;
        sender.send_to(&peer.device_id, PeerFrameV2::AgentEvent(frame));
    }
}

/// hello 回放专用：单 tab 持锁取条目 → 构 v2 帧，同时严格验证 `peers.json` 准入，
/// 杜绝向未授权/Off 设备回放本机实例。
pub fn with_agent_event_for_tab<R>(
    registry: &AgentStateRegistry,
    tab_id: &str,
    access_cfg: &PeerAccessConfig,
    target_device_id: &str,
    f: impl FnOnce(&PeerAgentEventV2) -> R,
) -> Option<R> {
    if !access_cfg.enabled {
        return None;
    }
    let map = registry.lock();
    let entry = map.get(tab_id)?;
    let mode = access_mode_for(access_cfg, target_device_id, &entry.agent_id);
    if mode == PeerAccessMode::Off {
        return None;
    }
    let event_kind = match entry.state {
        AgentRunState::Waiting => PeerAgentEventKind::Waiting,
        AgentRunState::Idle => PeerAgentEventKind::Idle,
        AgentRunState::Exited => return None,
        AgentRunState::Busy | AgentRunState::Running => PeerAgentEventKind::Busy,
    };
    let frame = agent_event_v2_from_state_with_kind(tab_id, entry, event_kind, mode)?;
    Some(f(&frame))
}

#[derive(Debug, Clone)]
struct ExposedPane {
    agent_id: String,
    generation: String,
    access_mode: PeerAccessMode,
    fence: Arc<AtomicU64>,
    expected_epoch: u64,
}

#[derive(Debug)]
struct PreparedExposed {
    fence: Arc<AtomicU64>,
    expected_epoch: u64,
    already_committed: bool,
    replaced: bool,
}

/// 有界暴露台账：满容时由调用方先通过 `ensure_exposed_capacity` 预驱逐并确认 `Exited` 入队，
/// 绝不 `clear()` 清空全部可撤权身份，并维护 per-`(device_id, pane_id)` 原子围栏与已退出实例代次围栏。
#[derive(Debug, Default)]
struct ExposedTable {
    entries: HashMap<(String, String), ExposedPane>,
    order: VecDeque<(String, String)>,
    fences: HashMap<(String, String), Arc<AtomicU64>>,
    exited: HashSet<(String, String, String)>,
    exited_order: VecDeque<(String, String, String)>,
}

impl ExposedTable {
    fn bump_fence(&mut self, key: &(String, String)) -> (Arc<AtomicU64>, u64) {
        if !self.fences.contains_key(key) && self.fences.len() >= PROJECTION_LIMIT * 4 {
            let entries = &self.entries;
            self.fences
                .retain(|k, v| entries.contains_key(k) || Arc::strong_count(v) > 1);
        }
        let fence = self
            .fences
            .entry(key.clone())
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone();
        let epoch = fence.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        (fence, epoch)
    }

    fn touch_order(&mut self, key: &(String, String)) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
    }

    fn mark_exited(&mut self, pane_id: &str, agent_id: &str, generation: &str) {
        if generation.is_empty() {
            return;
        }
        let key = (
            pane_id.to_owned(),
            agent_id.to_owned(),
            generation.to_owned(),
        );
        if self.exited.contains(&key) {
            if let Some(pos) = self.exited_order.iter().position(|k| k == &key) {
                self.exited_order.remove(pos);
            }
            self.exited_order.push_back(key);
            return;
        }
        let cap = PROJECTION_LIMIT * 2;
        while self.exited.len() >= cap {
            let Some(oldest) = self.exited_order.pop_front() else {
                break;
            };
            self.exited.remove(&oldest);
        }
        self.exited.insert(key.clone());
        self.exited_order.push_back(key);
    }

    fn is_exited(&self, pane_id: &str, agent_id: &str, generation: &str) -> bool {
        self.exited.contains(&(
            pane_id.to_owned(),
            agent_id.to_owned(),
            generation.to_owned(),
        ))
    }

    fn generation_for_tab(&self, tab_id: &str, agent_id: Option<&str>) -> Option<String> {
        if let Some(agent) = agent_id {
            if let Some(found) = self
                .entries
                .iter()
                .find(|((_, tab), exp)| tab == tab_id && exp.agent_id == agent)
                .map(|(_, exp)| exp.generation.clone())
            {
                return Some(found);
            }
        }
        self.entries
            .iter()
            .find(|((_, tab), _)| tab == tab_id)
            .map(|(_, exp)| exp.generation.clone())
    }

    fn remove_any(&mut self, key: &(String, String)) -> Option<ExposedPane> {
        let removed = self.entries.remove(key)?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        let _ = self.bump_fence(key);
        Some(removed)
    }

    fn matching_entry(
        &self,
        key: &(String, String),
        agent_id: &str,
        generation: &str,
    ) -> Option<&ExposedPane> {
        let prev = self.entries.get(key)?;
        (prev.agent_id == agent_id && (generation.is_empty() || prev.generation == generation))
            .then_some(prev)
    }

    fn remove_matching(
        &mut self,
        key: &(String, String),
        agent_id: &str,
        generation: &str,
    ) -> Option<ExposedPane> {
        self.matching_entry(key, agent_id, generation)?;
        self.remove_any(key)
    }

    /// 阶段 1（只读准备 + 仅推进原子围栏，不写 `entries`/`order`/`exited`、不做 LRU 淘汰）。
    fn prepare_active(
        &mut self,
        key: &(String, String),
        agent_id: &str,
        generation: &str,
        access_mode: PeerAccessMode,
    ) -> PreparedExposed {
        if let Some(existing) = self.entries.get(key) {
            if existing.agent_id == agent_id && existing.generation == generation {
                if existing.access_mode == access_mode
                    && existing.fence.load(Ordering::Acquire) == existing.expected_epoch
                {
                    return PreparedExposed {
                        fence: existing.fence.clone(),
                        expected_epoch: existing.expected_epoch,
                        already_committed: true,
                        replaced: false,
                    };
                }
                let (fence, expected_epoch) = self.bump_fence(key);
                return PreparedExposed {
                    fence,
                    expected_epoch,
                    already_committed: false,
                    replaced: false,
                };
            }
            let (fence, expected_epoch) = self.bump_fence(key);
            return PreparedExposed {
                fence,
                expected_epoch,
                already_committed: false,
                replaced: true,
            };
        }
        let (fence, expected_epoch) = self.bump_fence(key);
        PreparedExposed {
            fence,
            expected_epoch,
            already_committed: false,
            replaced: false,
        }
    }

    /// 阶段 3（仅在预驱逐确认容量充足且可靠入队返回 `Ok(())` 后提交 `entries` / `order` / `exited`）。
    fn commit_active(
        &mut self,
        key: (String, String),
        agent_id: String,
        generation: String,
        access_mode: PeerAccessMode,
        prep: PreparedExposed,
    ) {
        if prep.already_committed {
            self.touch_order(&key);
            return;
        }

        if let Some(existing) = self.entries.get(&key) {
            if existing.agent_id == agent_id && existing.generation == generation {
                if let Some(slot) = self.entries.get_mut(&key) {
                    slot.access_mode = access_mode;
                    slot.fence = prep.fence;
                    slot.expected_epoch = prep.expected_epoch;
                }
                self.touch_order(&key);
                return;
            }
        }

        if let Some(prev) = self.entries.remove(&key) {
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
            self.mark_exited(&key.1, &prev.agent_id, &prev.generation);
        }

        self.entries.insert(
            key.clone(),
            ExposedPane {
                agent_id,
                generation,
                access_mode,
                fence: prep.fence,
                expected_epoch: prep.expected_epoch,
            },
        );
        self.order.push_back(key);
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct AuthorizedSendSummary {
    attempted_peers: usize,
    succeeded_peers: usize,
    failed_peers: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectionSnapshot {
    generation: String,
    native: Option<PeerNativeObservation>,
    state: Option<PeerStateProjection>,
    peers_gen: u64,
}

#[derive(Debug, Clone)]
struct ConfirmedProjection {
    snapshot: ProjectionSnapshot,
    confirmed_at: tokio::time::Instant,
}

#[derive(Debug, Clone)]
struct ProjectionRetryState {
    target: ProjectionSnapshot,
    consecutive_failures: u32,
    next_retry_at: tokio::time::Instant,
}

#[derive(Debug, Default, Clone)]
struct TabProjectionState {
    confirmed: Option<ConfirmedProjection>,
    retry: Option<ProjectionRetryState>,
}

/// 按 tab 维护有界已确认投影与失败退避状态（仅在全部目标对端成功入队后才推进 `confirmed`）。
#[derive(Debug, Default)]
struct BoundedProjectionMap {
    map: HashMap<String, TabProjectionState>,
    order: VecDeque<String>,
}

impl BoundedProjectionMap {
    fn remove(&mut self, key: &str) {
        self.map.remove(key);
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
    }

    fn should_emit(
        &self,
        key: &str,
        target: &ProjectionSnapshot,
        now: tokio::time::Instant,
    ) -> bool {
        let slot = self.map.get(key);
        let confirmed = slot.and_then(|s| s.confirmed.as_ref());
        let retry = slot.and_then(|s| s.retry.as_ref());

        let has_payload = target.native.is_some() || target.state.is_some();
        let changed_or_new = match confirmed {
            None => true,
            Some(c) => c.snapshot != *target,
        };
        let heartbeat_due = match confirmed {
            Some(c) if has_payload => {
                now.saturating_duration_since(c.confirmed_at) >= PROJECTION_HEARTBEAT_INTERVAL
            }
            _ => false,
        };
        if !(changed_or_new || heartbeat_due) {
            return false;
        }
        match retry {
            Some(r) if r.target == *target => now >= r.next_retry_at,
            _ => true,
        }
    }

    fn ensure_slot(&mut self, key: &str) -> &mut TabProjectionState {
        if self.map.contains_key(key) {
            if let Some(pos) = self.order.iter().position(|k| k == key) {
                self.order.remove(pos);
            }
            self.order.push_back(key.to_owned());
        } else {
            while self.map.len() >= PROJECTION_LIMIT {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.map.remove(&oldest);
            }
            self.map
                .insert(key.to_owned(), TabProjectionState::default());
            self.order.push_back(key.to_owned());
        }
        self.map.get_mut(key).expect("slot just inserted")
    }

    fn record_confirmed(
        &mut self,
        key: &str,
        snapshot: ProjectionSnapshot,
        now: tokio::time::Instant,
    ) {
        let slot = self.ensure_slot(key);
        slot.confirmed = Some(ConfirmedProjection {
            snapshot,
            confirmed_at: now,
        });
        slot.retry = None;
    }

    fn record_failure(&mut self, key: &str, target: ProjectionSnapshot, now: tokio::time::Instant) {
        let slot = self.ensure_slot(key);
        let consecutive_failures = match slot.retry.as_ref() {
            Some(prev) if prev.target == target => prev.consecutive_failures.saturating_add(1),
            _ => 1,
        };
        let backoff = if consecutive_failures > PROJECTION_MAX_CONSECUTIVE_RETRIES {
            // 突发重试次数耗尽后不再永久禁发，而是退化为低频恢复探针周期（20s < 30s 接收端过期阈值），
            // 确保背压解除后无需依赖状态变更即可自愈并恢复 10s 稳态心跳。
            PROJECTION_RECOVERY_PROBE_INTERVAL
        } else {
            let shift = consecutive_failures.saturating_sub(1).min(16);
            PROJECTION_RETRY_BASE
                .checked_mul(1u32 << shift)
                .unwrap_or(PROJECTION_RETRY_MAX)
                .min(PROJECTION_RETRY_MAX)
        };
        slot.retry = Some(ProjectionRetryState {
            target,
            consecutive_failures,
            next_retry_at: now + backoff,
        });
    }
}

#[derive(Debug, Default)]
struct ProjectionPeersState {
    last_peers: Vec<(String, i64)>,
    peers_gen: u64,
}

fn is_instance_live(
    registry: &AgentStateRegistry,
    tab_id: &str,
    agent_id: &str,
    generation: &str,
) -> bool {
    let map = registry.lock();
    let Some(entry) = map.get(tab_id) else {
        return false;
    };
    entry.state != AgentRunState::Exited
        && entry.agent_id == agent_id
        && entry.observed_instance_generation.as_deref() == Some(generation)
}

fn exited_event_frame(
    pane_id: &str,
    agent_id: &str,
    generation: &str,
    access_mode: PeerAccessMode,
) -> PeerAgentEventV2 {
    PeerAgentEventV2 {
        pane_id: pane_id.to_owned(),
        agent_id: agent_id.to_owned(),
        generation: generation.to_owned(),
        event_kind: PeerAgentEventKind::Exited,
        access_mode,
        instance_number: None,
        excerpt: None,
        cwd: None,
        project: None,
        repo_key: None,
        git_branch: None,
        options: Vec::new(),
        waiting_token: None,
        status: None,
        native_observation: None,
        state_projection: None,
    }
}

#[derive(Clone)]
struct CachedPeerAccess {
    cfg: PeerAccessConfig,
    stamp: Option<PeerAccessStamp>,
}

fn load_cached_peer_access(dir: &Path) -> CachedPeerAccess {
    match load_peer_access_with_stamp(dir) {
        Ok((cfg, stamp)) => CachedPeerAccess {
            cfg,
            stamp: Some(stamp),
        },
        Err(_) => CachedPeerAccess {
            cfg: PeerAccessConfig::default(),
            stamp: None,
        },
    }
}

pub struct PeerAgentSink {
    sender: Arc<dyn PeerSender>,
    peers: PeerRegistry,
    self_device_id: String,
    registry: AgentStateRegistry,
    access_dir: PathBuf,
    access_cache: Arc<RwLock<CachedPeerAccess>>,
    access_refresh_lock: Mutex<()>,
    exposed: Mutex<ExposedTable>,
    native_observer: Option<PeerNativeObserver>,
    state_observer: Option<PeerStateProjectionObserver>,
    sent_projections: Mutex<BoundedProjectionMap>,
    peers_state: Mutex<ProjectionPeersState>,
}

impl PeerAgentSink {
    pub fn new(
        sender: Arc<dyn PeerSender>,
        peers: PeerRegistry,
        self_device_id: String,
        registry: AgentStateRegistry,
        access_dir: PathBuf,
    ) -> Self {
        let access_cache = Arc::new(RwLock::new(load_cached_peer_access(&access_dir)));
        Self {
            sender,
            peers,
            self_device_id,
            registry,
            access_dir,
            access_cache,
            access_refresh_lock: Mutex::default(),
            exposed: Mutex::default(),
            native_observer: None,
            state_observer: None,
            sent_projections: Mutex::default(),
            peers_state: Mutex::default(),
        }
    }

    pub fn access_dir(&self) -> &Path {
        &self.access_dir
    }

    /// 串行重读 `peers.json` 并刷新内存策略缓存及跨进程撤权印记，确保旧读取不会覆盖更新的策略写入。
    pub fn refresh_access_cache(&self) -> PeerAccessConfig {
        let _serial = self.access_refresh_lock.lock();
        let cached = load_cached_peer_access(&self.access_dir);
        let cfg = cached.cfg.clone();
        *self.access_cache.write() = cached;
        cfg
    }

    pub fn with_native_observer(mut self, observer: PeerNativeObserver) -> Self {
        self.native_observer = Some(observer);
        self
    }

    pub fn with_state_projection_observer(mut self, observer: PeerStateProjectionObserver) -> Self {
        self.state_observer = Some(observer);
        self
    }

    fn native_for(
        &self,
        tab: &str,
        agent: &str,
        generation: &str,
    ) -> Option<PeerNativeObservation> {
        let observer = self.native_observer.as_ref()?;
        let native = observer(tab, agent, generation)?;
        Some((&native).into())
    }

    fn state_for(&self, tab: &str, agent: &str, generation: &str) -> Option<PeerStateProjection> {
        let observer = self.state_observer.as_ref()?;
        let snapshots = observer();
        matching_state_projection(&snapshots, tab, agent, generation)
    }

    fn build_state_event(
        &self,
        tab_id: &str,
        entry: &AgentInstanceState,
        event_kind: PeerAgentEventKind,
        mode: PeerAccessMode,
        state_snapshots: Option<&[AgentStateProjection]>,
    ) -> Option<PeerAgentEventV2> {
        let mut frame = agent_event_v2_from_state_with_kind(tab_id, entry, event_kind, mode)?;
        if event_kind != PeerAgentEventKind::Exited {
            frame.native_observation = self.native_for(tab_id, &entry.agent_id, &frame.generation);
            frame.state_projection = state_snapshots.and_then(|snaps| {
                matching_state_projection(snaps, tab_id, &entry.agent_id, &frame.generation)
            });
        }
        Some(frame)
    }

    #[allow(clippy::too_many_arguments)]
    fn make_live_guard(
        &self,
        target_device_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        expected_mode: PeerAccessMode,
        fence: Arc<AtomicU64>,
        expected_epoch: u64,
    ) -> PreSendGuard {
        let target_device_id = target_device_id.to_owned();
        let pane_id = pane_id.to_owned();
        let agent_id = agent_id.to_owned();
        let generation = generation.to_owned();
        let peers = self.peers.clone();
        let self_device_id = self.self_device_id.clone();
        let registry = self.registry.clone();
        let access_cache = self.access_cache.clone();
        let access_dir = self.access_dir.clone();
        Arc::new(move || {
            if expected_mode == PeerAccessMode::Off {
                return false;
            }
            if fence.load(Ordering::Acquire) != expected_epoch {
                return false;
            }
            if target_device_id == self_device_id
                || !peers
                    .get(&target_device_id)
                    .is_some_and(|p| p.online && !p.incompatible_version)
            {
                return false;
            }
            if !is_instance_live(&registry, &pane_id, &agent_id, &generation) {
                return false;
            }
            // 无锁校验：读取内存态缓存并做无文件锁的跨进程印记核验（不获取 `peers.lock`）。
            let (mode_now, stamp) = {
                let cached = access_cache.read();
                let mode = if !cached.cfg.enabled {
                    PeerAccessMode::Off
                } else {
                    access_mode_for(&cached.cfg, &target_device_id, &agent_id)
                };
                (mode, cached.stamp.clone())
            };
            if mode_now != expected_mode {
                return false;
            }
            stamp.is_some_and(|s| peer_access_stamp_matches(&access_dir, &s))
        })
    }

    /// 发送新活跃实例前的预驱逐容量保证：
    /// 1) 目标 key 已存在或未满容时直接放行；
    /// 2) 满容时先清理离线对端条目并清队列；
    /// 3) 仍满容则按 LRU 窥视最旧条目、推进围栏、清队列并 `try_send_to(Exited)`：
    ///    仅当 `Exited` 入队成功或该对端已离线时才移除；若对端仍在线且 `Exited` 遭背压失败，
    ///    保留旧条目在 `exposed` 中、中止发送新帧并返回 `false`。
    fn ensure_exposed_capacity(&self, exposed: &mut ExposedTable, key: &(String, String)) -> bool {
        if exposed.entries.contains_key(key) || exposed.entries.len() < PROJECTION_LIMIT {
            return true;
        }
        let offline_keys: Vec<(String, String)> = exposed
            .entries
            .keys()
            .filter(|(dev, _)| {
                dev == &self.self_device_id
                    || !self
                        .peers
                        .get(dev)
                        .is_some_and(|p| p.online && !p.incompatible_version)
            })
            .cloned()
            .collect();
        for off_key in offline_keys {
            if exposed.remove_any(&off_key).is_some() {
                self.sender.purge_queued_for(&off_key.0, Some(&off_key.1));
            }
        }
        while exposed.entries.len() >= PROJECTION_LIMIT {
            let Some(oldest_key) = exposed.order.front().cloned() else {
                let Some(fallback_key) = exposed.entries.keys().next().cloned() else {
                    break;
                };
                exposed.order.push_back(fallback_key);
                continue;
            };
            let Some(ev_pane) = exposed.entries.get(&oldest_key).cloned() else {
                exposed.order.pop_front();
                continue;
            };
            let (ev_dev, ev_tab) = &oldest_key;
            let _ = exposed.bump_fence(&oldest_key);
            self.sender.purge_queued_for(ev_dev, Some(ev_tab));
            let peer_still_online = ev_dev != &self.self_device_id
                && self
                    .peers
                    .get(ev_dev)
                    .is_some_and(|p| p.online && !p.incompatible_version);
            if !peer_still_online {
                exposed.remove_any(&oldest_key);
                continue;
            }
            let sent_ok = self
                .sender
                .try_send_to(
                    ev_dev,
                    PeerFrameV2::AgentEvent(exited_event_frame(
                        ev_tab,
                        &ev_pane.agent_id,
                        &ev_pane.generation,
                        PeerAccessMode::Off,
                    )),
                )
                .is_ok();
            let peer_still_online_after = ev_dev != &self.self_device_id
                && self
                    .peers
                    .get(ev_dev)
                    .is_some_and(|p| p.online && !p.incompatible_version);
            if sent_ok || !peer_still_online_after {
                exposed.remove_any(&oldest_key);
            } else {
                return false;
            }
        }
        true
    }

    /// 握手/上线重放当前活跃非 AGY 实例至指定对端，统一登记 `self.exposed` 并附带观察/投影快照。
    pub fn replay_to_peer(&self, target_device_id: &str) {
        let _ = self.replay_to_peer_with_check(target_device_id, Arc::new(|| true));
    }

    /// 带连接/授权代际前置复验的异步友好重放：在读取磁盘与发布前均复验 `still_valid`，
    /// 并将其并入逐帧纯内存 `PreSendGuard`，防止断连/换代/撤权后迟到重放泄出陈旧状态。
    ///
    /// 返回 `true` 表示所有合资格帧已入队或因 `!still_valid()`/对端离线/总开关关闭 cleanly 中止；
    /// 返回 `false` 表示仍在活跃期时有帧遭出站背压拒绝（调用方可据此调度重试）。
    pub fn replay_to_peer_with_check(
        &self,
        target_device_id: &str,
        still_valid: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> bool {
        if !still_valid() {
            return true;
        }
        if target_device_id == self.self_device_id || target_device_id.trim().is_empty() {
            return true;
        }
        if !self
            .peers
            .get(target_device_id)
            .is_some_and(|p| p.online && !p.incompatible_version)
        {
            return true;
        }
        let cfg = self.refresh_access_cache();
        if !cfg.enabled || !still_valid() {
            return true;
        }
        let mut entries: Vec<(String, AgentInstanceState)> = {
            let map = self.registry.lock();
            map.iter()
                .filter(|(_, e)| {
                    e.state != AgentRunState::Exited && e.agent_id != ANTIGRAVITY_CLI_ID
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        if entries.is_empty() {
            return true;
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let authorized: Vec<(
            String,
            AgentInstanceState,
            PeerAccessMode,
            PeerAgentEventKind,
        )> = {
            let exposed = self.exposed.lock();
            entries
                .into_iter()
                .filter_map(|(tab_id, entry)| {
                    let generation = entry
                        .observed_instance_generation
                        .as_deref()
                        .filter(|g| is_valid_peer_generation(g))?;
                    if exposed.is_exited(&tab_id, &entry.agent_id, generation) {
                        return None;
                    }
                    let mode = access_mode_for(&cfg, target_device_id, &entry.agent_id);
                    if mode == PeerAccessMode::Off {
                        return None;
                    }
                    let kind = match entry.state {
                        AgentRunState::Waiting => PeerAgentEventKind::Waiting,
                        AgentRunState::Idle => PeerAgentEventKind::Idle,
                        AgentRunState::Running | AgentRunState::Busy => PeerAgentEventKind::Busy,
                        AgentRunState::Exited => return None,
                    };
                    Some((tab_id, entry, mode, kind))
                })
                .collect()
        };
        if authorized.is_empty() || !still_valid() {
            return true;
        }

        let state_snapshots = self.state_observer.as_ref().map(|observer| observer());
        let mut outbound = Vec::with_capacity(authorized.len());
        for (tab_id, entry, mode, kind) in authorized {
            if !still_valid() {
                return true;
            }
            if let Some(frame) =
                self.build_state_event(&tab_id, &entry, kind, mode, state_snapshots.as_deref())
            {
                outbound.push((tab_id, frame));
            }
        }
        if outbound.is_empty() || !still_valid() {
            return true;
        }

        let _ = self.refresh_access_cache();
        let mut exposed = self.exposed.lock();
        if !still_valid()
            || !self
                .peers
                .get(target_device_id)
                .is_some_and(|p| p.online && !p.incompatible_version)
        {
            return true;
        }
        let cfg_now = self.access_cache.read().cfg.clone();
        if !cfg_now.enabled {
            return true;
        }
        let mut all_ok = true;
        for (tab_id, mut frame) in outbound {
            if !still_valid() {
                break;
            }
            let mode = access_mode_for(&cfg_now, target_device_id, &frame.agent_id);
            if mode == PeerAccessMode::Off {
                continue;
            }
            if exposed.is_exited(&tab_id, &frame.agent_id, &frame.generation)
                || !is_instance_live(&self.registry, &tab_id, &frame.agent_id, &frame.generation)
            {
                continue;
            }
            if !still_valid() {
                break;
            }
            frame.access_mode = mode;
            let key = (target_device_id.to_owned(), tab_id.clone());
            if !self.ensure_exposed_capacity(&mut exposed, &key) {
                all_ok = false;
                continue;
            }
            let prep = exposed.prepare_active(&key, &frame.agent_id, &frame.generation, mode);
            if prep.replaced {
                self.sender
                    .purge_queued_for(target_device_id, Some(&tab_id));
            }
            let live_guard = self.make_live_guard(
                target_device_id,
                &tab_id,
                &frame.agent_id,
                &frame.generation,
                mode,
                prep.fence.clone(),
                prep.expected_epoch,
            );
            let valid_check = still_valid.clone();
            let combined_guard: PreSendGuard = Arc::new(move || valid_check() && live_guard());
            // 重放快照每一帧均属初始曝光/状态收敛，不可被 P2 遥测静默挤丢。
            match self.sender.send_to_checked_non_droppable_for_pane(
                target_device_id,
                Some(&tab_id),
                PeerFrameV2::AgentEvent(frame.clone()),
                Some(combined_guard),
            ) {
                Ok(()) => {
                    exposed.commit_active(key, frame.agent_id, frame.generation, mode, prep);
                }
                Err(_) => {
                    let clean_stop = !still_valid()
                        || !self
                            .peers
                            .get(target_device_id)
                            .is_some_and(|p| p.online && !p.incompatible_version)
                        || !self.access_cache.read().cfg.enabled;
                    if clean_stop {
                        break;
                    }
                    if is_instance_live(&self.registry, &tab_id, &frame.agent_id, &frame.generation)
                    {
                        all_ok = false;
                    }
                }
            }
        }
        all_ok
    }

    /// cwd / 项目标签等元信息变化后的定向补推，统一走 `self.exposed` 并附带观察/投影快照。
    pub fn push_tab_status(&self, tab_id: &str) {
        if !is_valid_tab_id(tab_id) {
            return;
        }
        let Some(entry) = entry_snapshot(&self.registry, tab_id) else {
            return;
        };
        if entry.state == AgentRunState::Exited || entry.agent_id == ANTIGRAVITY_CLI_ID {
            return;
        }
        if let Some(gen) = entry.observed_instance_generation.as_deref() {
            if self.exposed.lock().is_exited(tab_id, &entry.agent_id, gen) {
                return;
            }
        }
        let state_snapshots = self.state_observer.as_ref().map(|observer| observer());
        let Some(frame) = self.build_state_event(
            tab_id,
            &entry,
            PeerAgentEventKind::StatusUpdate,
            PeerAccessMode::Observe,
            state_snapshots.as_deref(),
        ) else {
            return;
        };
        self.send_authorized_event(&frame);
    }

    /// 对照最新 `peers.json` 立即收敛全量已曝光与新获授权面板：
    /// - 撤权/关闭总开关/降级为 `Off`/缩窄 `agents` → 立即清理在途队列并向该设备发 `Exited` 且摘除；
    /// - `Observe <-> Control` 切换 → 立即发 `StatusUpdate` 刷新权限等级；
    /// - `Off -> Observe/Control` 或扩宽 `agents` → 对在线兼容设备补登记 `exposed` 并定向推送当前状态。
    pub fn reconcile_access(&self) {
        let _ = self.refresh_access_cache();
        let all_peers = self.peers.list();
        let online_map: HashMap<String, bool> = all_peers
            .iter()
            .filter(|p| p.device_id != self.self_device_id && !p.incompatible_version)
            .map(|p| (p.device_id.clone(), p.online))
            .collect();
        let online_compat: Vec<String> = all_peers
            .into_iter()
            .filter(|p| p.online && p.device_id != self.self_device_id && !p.incompatible_version)
            .map(|p| p.device_id)
            .collect();

        {
            let mut exposed = self.exposed.lock();
            let cfg_locked = self.access_cache.read().cfg.clone();
            if !cfg_locked.enabled {
                for dev_id in &online_compat {
                    self.sender.purge_queued_for(dev_id, None);
                }
            } else {
                for dev_id in &online_compat {
                    if cfg_locked
                        .devices
                        .get(dev_id)
                        .is_none_or(|policy| policy.mode == PeerAccessMode::Off)
                    {
                        self.sender.purge_queued_for(dev_id, None);
                    }
                }
            }

            let keys: Vec<(String, String)> = exposed.entries.keys().cloned().collect();
            for key in keys {
                let Some(prev) = exposed.entries.get(&key).cloned() else {
                    continue;
                };
                let (ref dev_id, ref tab_id) = key;
                let is_online = online_map.get(dev_id).copied().unwrap_or(false);
                if !is_online {
                    exposed.remove_any(&key);
                    self.sender.purge_queued_for(dev_id, Some(tab_id));
                    continue;
                }
                let next_mode = access_mode_for(&cfg_locked, dev_id, &prev.agent_id);
                let still_live = !exposed.is_exited(tab_id, &prev.agent_id, &prev.generation)
                    && is_instance_live(&self.registry, tab_id, &prev.agent_id, &prev.generation);
                if next_mode == PeerAccessMode::Off || !still_live {
                    let _ = exposed.bump_fence(&key);
                    self.sender.purge_queued_for(dev_id, Some(tab_id));
                    let peer_still_online = self
                        .peers
                        .get(dev_id)
                        .is_some_and(|p| p.online && !p.incompatible_version);
                    let sent_ok = self
                        .sender
                        .try_send_to(
                            dev_id,
                            PeerFrameV2::AgentEvent(exited_event_frame(
                                tab_id,
                                &prev.agent_id,
                                &prev.generation,
                                PeerAccessMode::Off,
                            )),
                        )
                        .is_ok();
                    if sent_ok || !peer_still_online {
                        exposed.remove_any(&key);
                    }
                } else if next_mode != prev.access_mode {
                    let (fence, expected_epoch) = exposed.bump_fence(&key);
                    let guard = self.make_live_guard(
                        dev_id,
                        tab_id,
                        &prev.agent_id,
                        &prev.generation,
                        next_mode,
                        fence.clone(),
                        expected_epoch,
                    );
                    let status_frame = PeerAgentEventV2 {
                        pane_id: tab_id.clone(),
                        agent_id: prev.agent_id,
                        generation: prev.generation,
                        event_kind: PeerAgentEventKind::StatusUpdate,
                        access_mode: next_mode,
                        instance_number: None,
                        excerpt: None,
                        cwd: None,
                        project: None,
                        repo_key: None,
                        git_branch: None,
                        options: Vec::new(),
                        waiting_token: None,
                        status: None,
                        native_observation: None,
                        state_projection: None,
                    };
                    if self
                        .sender
                        .send_to_checked_non_droppable_for_pane(
                            dev_id,
                            Some(tab_id),
                            PeerFrameV2::AgentEvent(status_frame),
                            Some(guard),
                        )
                        .is_ok()
                    {
                        if let Some(slot) = exposed.entries.get_mut(&key) {
                            slot.access_mode = next_mode;
                            slot.fence = fence;
                            slot.expected_epoch = expected_epoch;
                        }
                    }
                }
            }
        }

        let cfg = self.access_cache.read().cfg.clone();
        if cfg.enabled && !online_compat.is_empty() {
            let entries: Vec<(String, AgentInstanceState)> = {
                let map = self.registry.lock();
                map.iter()
                    .filter(|(_, e)| {
                        e.state != AgentRunState::Exited && e.agent_id != ANTIGRAVITY_CLI_ID
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            };
            let pending: Vec<(
                String,
                String,
                AgentInstanceState,
                PeerAccessMode,
                PeerAgentEventKind,
            )> = if entries.is_empty() {
                Vec::new()
            } else {
                let exposed = self.exposed.lock();
                let cfg_pending = self.access_cache.read().cfg.clone();
                let mut list = Vec::new();
                for dev_id in &online_compat {
                    for (tab_id, entry) in &entries {
                        let Some(gen) = entry
                            .observed_instance_generation
                            .as_deref()
                            .filter(|g| is_valid_peer_generation(g))
                        else {
                            continue;
                        };
                        if exposed.is_exited(tab_id, &entry.agent_id, gen) {
                            continue;
                        }
                        if exposed
                            .entries
                            .contains_key(&(dev_id.clone(), tab_id.clone()))
                        {
                            continue;
                        }
                        let mode = access_mode_for(&cfg_pending, dev_id, &entry.agent_id);
                        if mode == PeerAccessMode::Off {
                            continue;
                        }
                        let kind = match entry.state {
                            AgentRunState::Waiting => PeerAgentEventKind::Waiting,
                            AgentRunState::Idle => PeerAgentEventKind::Idle,
                            AgentRunState::Running | AgentRunState::Busy => {
                                PeerAgentEventKind::Busy
                            }
                            AgentRunState::Exited => continue,
                        };
                        list.push((dev_id.clone(), tab_id.clone(), entry.clone(), mode, kind));
                    }
                }
                list
            };

            if !pending.is_empty() {
                let state_snapshots = self.state_observer.as_ref().map(|observer| observer());
                let mut built = Vec::with_capacity(pending.len());
                for (dev_id, tab_id, entry, mode, kind) in pending {
                    if let Some(frame) = self.build_state_event(
                        &tab_id,
                        &entry,
                        kind,
                        mode,
                        state_snapshots.as_deref(),
                    ) {
                        built.push((dev_id, tab_id, frame));
                    }
                }
                if !built.is_empty() {
                    let _ = self.refresh_access_cache();
                    let mut exposed = self.exposed.lock();
                    let cfg_now = self.access_cache.read().cfg.clone();
                    if !cfg_now.enabled {
                        return;
                    }
                    for (dev_id, tab_id, mut frame) in built {
                        let key = (dev_id.clone(), tab_id.clone());
                        if !self
                            .peers
                            .get(&dev_id)
                            .is_some_and(|p| p.online && !p.incompatible_version)
                        {
                            continue;
                        }
                        let mode_now = access_mode_for(&cfg_now, &dev_id, &frame.agent_id);
                        if mode_now == PeerAccessMode::Off {
                            continue;
                        }
                        if exposed.is_exited(&tab_id, &frame.agent_id, &frame.generation)
                            || !is_instance_live(
                                &self.registry,
                                &tab_id,
                                &frame.agent_id,
                                &frame.generation,
                            )
                        {
                            continue;
                        }
                        if exposed.entries.get(&key).is_some_and(|cur| {
                            cur.agent_id == frame.agent_id && cur.generation == frame.generation
                        }) {
                            continue;
                        }
                        frame.access_mode = mode_now;
                        if !self.ensure_exposed_capacity(&mut exposed, &key) {
                            continue;
                        }
                        let prep = exposed.prepare_active(
                            &key,
                            &frame.agent_id,
                            &frame.generation,
                            mode_now,
                        );
                        if prep.replaced {
                            self.sender.purge_queued_for(&dev_id, Some(&tab_id));
                        }
                        let guard = self.make_live_guard(
                            &dev_id,
                            &tab_id,
                            &frame.agent_id,
                            &frame.generation,
                            mode_now,
                            prep.fence.clone(),
                            prep.expected_epoch,
                        );
                        // 新增授权或扩权面板的首次收敛帧不可走可丢弃 P2 通道。
                        if self
                            .sender
                            .send_to_checked_non_droppable_for_pane(
                                &dev_id,
                                Some(&tab_id),
                                PeerFrameV2::AgentEvent(frame.clone()),
                                Some(guard),
                            )
                            .is_ok()
                        {
                            exposed.commit_active(
                                key,
                                frame.agent_id,
                                frame.generation,
                                mode_now,
                                prep,
                            );
                        }
                    }
                }
            }
        }
    }

    fn send_authorized_event(&self, frame: &PeerAgentEventV2) -> AuthorizedSendSummary {
        let mut summary = AuthorizedSendSummary::default();
        if frame.agent_id == ANTIGRAVITY_CLI_ID {
            return summary;
        }
        let _ = self.refresh_access_cache();
        let online_peers: Vec<String> = self
            .peers
            .list()
            .into_iter()
            .filter(|p| p.online && p.device_id != self.self_device_id && !p.incompatible_version)
            .map(|p| p.device_id)
            .collect();

        // 在同一 `self.exposed` 锁内读取内存态 `access_cache` 与更新/入队守卫，
        // 避免锁前读旧 `Control` 帧在并发 `reconcile_access` 降级 `Observe` 后倒灌覆盖或写出。
        let mut exposed = self.exposed.lock();
        let cfg = self.access_cache.read().cfg.clone();
        if frame.event_kind == PeerAgentEventKind::Exited {
            exposed.mark_exited(&frame.pane_id, &frame.agent_id, &frame.generation);
            for dev_id in &online_peers {
                self.sender.purge_queued_for(dev_id, Some(&frame.pane_id));
                let key = (dev_id.clone(), frame.pane_id.clone());
                let mode = access_mode_for(&cfg, dev_id, &frame.agent_id);
                let Some(prev) = exposed
                    .matching_entry(&key, &frame.agent_id, &frame.generation)
                    .cloned()
                else {
                    continue;
                };
                let _ = exposed.bump_fence(&key);
                if mode != PeerAccessMode::Off || !prev.generation.is_empty() {
                    let gen = if frame.generation.is_empty() {
                        prev.generation.clone()
                    } else {
                        frame.generation.clone()
                    };
                    let peer_still_online = self
                        .peers
                        .get(dev_id)
                        .is_some_and(|p| p.online && !p.incompatible_version);
                    let sent_ok = self
                        .sender
                        .try_send_to(
                            dev_id,
                            PeerFrameV2::AgentEvent(exited_event_frame(
                                &frame.pane_id,
                                &frame.agent_id,
                                &gen,
                                mode,
                            )),
                        )
                        .is_ok();
                    if sent_ok || !peer_still_online {
                        exposed.remove_matching(&key, &frame.agent_id, &frame.generation);
                    }
                } else {
                    exposed.remove_matching(&key, &frame.agent_id, &frame.generation);
                }
            }
            return summary;
        }

        if exposed.is_exited(&frame.pane_id, &frame.agent_id, &frame.generation)
            || !is_instance_live(
                &self.registry,
                &frame.pane_id,
                &frame.agent_id,
                &frame.generation,
            )
        {
            return summary;
        }

        for dev_id in &online_peers {
            let key = (dev_id.clone(), frame.pane_id.clone());
            let mode = access_mode_for(&cfg, dev_id, &frame.agent_id);
            if mode == PeerAccessMode::Off {
                self.sender.purge_queued_for(dev_id, Some(&frame.pane_id));
                if let Some(prev) = exposed.entries.get(&key).cloned() {
                    let _ = exposed.bump_fence(&key);
                    let peer_still_online = self
                        .peers
                        .get(dev_id)
                        .is_some_and(|p| p.online && !p.incompatible_version);
                    let sent_ok = self
                        .sender
                        .try_send_to(
                            dev_id,
                            PeerFrameV2::AgentEvent(exited_event_frame(
                                &frame.pane_id,
                                &prev.agent_id,
                                &prev.generation,
                                PeerAccessMode::Off,
                            )),
                        )
                        .is_ok();
                    if sent_ok || !peer_still_online {
                        exposed.remove_any(&key);
                    }
                }
                continue;
            }

            summary.attempted_peers += 1;

            let need_appeared = exposed.entries.get(&key).is_none_or(|prev| {
                prev.agent_id != frame.agent_id || prev.generation != frame.generation
            }) && frame.event_kind != PeerAgentEventKind::Appeared;

            if !self.ensure_exposed_capacity(&mut exposed, &key) {
                summary.failed_peers += 1;
                continue;
            }
            let prep = exposed.prepare_active(&key, &frame.agent_id, &frame.generation, mode);
            if prep.replaced {
                self.sender.purge_queued_for(dev_id, Some(&frame.pane_id));
            }
            let guard = self.make_live_guard(
                dev_id,
                &frame.pane_id,
                &frame.agent_id,
                &frame.generation,
                mode,
                prep.fence.clone(),
                prep.expected_epoch,
            );

            if need_appeared {
                let mut appeared = frame.clone();
                appeared.event_kind = PeerAgentEventKind::Appeared;
                appeared.access_mode = mode;
                appeared.options.clear();
                appeared.waiting_token = None;
                // 首次实例曝光必须不可丢弃，确保不会在 P2 饱和下被静默驱逐。
                if self
                    .sender
                    .send_to_checked_non_droppable_for_pane(
                        dev_id,
                        Some(&frame.pane_id),
                        PeerFrameV2::AgentEvent(appeared),
                        Some(guard.clone()),
                    )
                    .is_err()
                {
                    summary.failed_peers += 1;
                    continue;
                }
                // Appeared 已成功入队：立即登记 exposed，确保即便紧随的 directed 事件遭遇背压失败，
                // 已发出的 Appeared 实例仍在台账内以供后续 Exited / 撤权回收。
                exposed.commit_active(
                    key.clone(),
                    frame.agent_id.clone(),
                    frame.generation.clone(),
                    mode,
                    prep,
                );
                let mut directed = frame.clone();
                directed.access_mode = mode;
                if self
                    .sender
                    .send_to_checked_for_pane(
                        dev_id,
                        Some(&frame.pane_id),
                        PeerFrameV2::AgentEvent(directed),
                        Some(guard),
                    )
                    .is_ok()
                {
                    exposed.touch_order(&key);
                    summary.succeeded_peers += 1;
                } else {
                    summary.failed_peers += 1;
                }
                continue;
            }

            let mut directed = frame.clone();
            directed.access_mode = mode;
            // 首次曝光、同 pane 换代或 access_mode 变更 (!already_committed) 必须走非可丢弃 P1，
            // 仅同实例同权限的稳态遥测保持可合并/可丢弃 P2。
            let sent = if !prep.already_committed {
                self.sender.send_to_checked_non_droppable_for_pane(
                    dev_id,
                    Some(&frame.pane_id),
                    PeerFrameV2::AgentEvent(directed),
                    Some(guard),
                )
            } else {
                self.sender.send_to_checked_for_pane(
                    dev_id,
                    Some(&frame.pane_id),
                    PeerFrameV2::AgentEvent(directed),
                    Some(guard),
                )
            };
            if sent.is_ok() {
                exposed.commit_active(
                    key,
                    frame.agent_id.clone(),
                    frame.generation.clone(),
                    mode,
                    prep,
                );
                summary.succeeded_peers += 1;
            } else {
                summary.failed_peers += 1;
            }
        }
        summary
    }

    fn emit_with_state_snapshot(
        &self,
        payload: &TuiInteractionPayload,
        state_snapshots: Option<&[AgentStateProjection]>,
    ) -> AuthorizedSendSummary {
        self.emit_with_snapshots(payload, state_snapshots, None)
    }

    fn emit_with_snapshots(
        &self,
        payload: &TuiInteractionPayload,
        state_snapshots: Option<&[AgentStateProjection]>,
        native_override: Option<Option<PeerNativeObservation>>,
    ) -> AuthorizedSendSummary {
        let Some(event_kind) = parse_event_kind(payload.kind) else {
            return AuthorizedSendSummary::default();
        };
        if !is_valid_tab_id(&payload.tab_id) {
            return AuthorizedSendSummary::default();
        }
        let entry = entry_snapshot(&self.registry, &payload.tab_id);

        let agent = if payload.agent_id.is_empty() {
            entry
                .as_ref()
                .map(|e| e.agent_id.clone())
                .unwrap_or_default()
        } else {
            payload.agent_id.clone()
        };
        if agent.is_empty() || agent == ANTIGRAVITY_CLI_ID || !is_valid_peer_id(&agent) {
            return AuthorizedSendSummary::default();
        }

        let entry = entry.filter(|e| e.agent_id != ANTIGRAVITY_CLI_ID);
        let generation = if event_kind == PeerAgentEventKind::Exited {
            let exposed_gen = self
                .exposed
                .lock()
                .generation_for_tab(&payload.tab_id, Some(&agent));
            exposed_gen.or_else(|| {
                entry
                    .as_ref()
                    .and_then(|e| e.observed_instance_generation.clone())
            })
        } else {
            waiting_tickets()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .generation(&payload.tab_id, &agent)
                .or_else(|| {
                    entry
                        .as_ref()
                        .and_then(|e| e.observed_instance_generation.clone())
                })
        };

        let Some(generation) = generation.filter(|g| is_valid_peer_generation(g)) else {
            return AuthorizedSendSummary::default();
        };

        if event_kind == PeerAgentEventKind::Exited {
            self.sent_projections.lock().remove(&payload.tab_id);
        } else {
            if self
                .exposed
                .lock()
                .is_exited(&payload.tab_id, &agent, &generation)
            {
                return AuthorizedSendSummary::default();
            }
            if !entry.as_ref().is_some_and(|e| {
                e.state != AgentRunState::Exited
                    && e.agent_id == agent
                    && e.observed_instance_generation.as_deref() == Some(generation.as_str())
            }) {
                return AuthorizedSendSummary::default();
            }
        }

        let location = entry.as_ref().filter(|e| {
            event_kind != PeerAgentEventKind::Exited
                && e.agent_id == agent
                && e.state != AgentRunState::Exited
        });
        let cwd = location.map(|e| {
            let val = e
                .matches_cwd_owner(&agent, &generation)
                .then_some(e.cwd.as_deref())
                .flatten()
                .unwrap_or_default();
            sanitize_metadata_text(val)
        });
        let repo_key = location.map(|e| {
            let val = e
                .matches_cwd_owner(&agent, &generation)
                .then_some(e.repo_key.as_deref())
                .flatten()
                .unwrap_or_default();
            sanitize_git_meta(val, 256)
        });
        let git_branch = location.map(|e| {
            let val = e
                .matches_cwd_owner(&agent, &generation)
                .then_some(e.git_branch.as_deref())
                .flatten()
                .unwrap_or_default();
            sanitize_git_meta(val, 128)
        });
        let project =
            location.map(|e| sanitize_metadata_text(e.project.as_deref().unwrap_or_default()));

        let native_observation = if event_kind != PeerAgentEventKind::Exited {
            match native_override {
                Some(override_val) => override_val,
                None if self.native_observer.is_some() => {
                    self.native_for(&payload.tab_id, &agent, &generation)
                }
                None => None,
            }
        } else {
            None
        };
        let state_projection =
            if event_kind != PeerAgentEventKind::Exited && self.state_observer.is_some() {
                match state_snapshots {
                    Some(snaps) => {
                        matching_state_projection(snaps, &payload.tab_id, &agent, &generation)
                    }
                    None => self.state_for(&payload.tab_id, &agent, &generation),
                }
            } else {
                None
            };

        let is_exited = event_kind == PeerAgentEventKind::Exited;
        let mut frame = PeerAgentEventV2 {
            pane_id: payload.tab_id.clone(),
            agent_id: agent,
            generation,
            event_kind,
            access_mode: PeerAccessMode::Observe, // 按目标设备逐台填充
            instance_number: if is_exited {
                None
            } else {
                entry.as_ref().and_then(|e| e.instance_number)
            },
            excerpt: (!is_exited && !payload.excerpt.is_empty())
                .then(|| sanitize_excerpt(&payload.excerpt)),
            cwd: if is_exited { None } else { cwd },
            project: if is_exited { None } else { project },
            repo_key: if is_exited { None } else { repo_key },
            git_branch: if is_exited { None } else { git_branch },
            options: Vec::new(),
            waiting_token: None,
            status: if is_exited {
                None
            } else {
                payload.status.as_ref().and_then(sanitize_agent_ui_status)
            },
            native_observation: if is_exited { None } else { native_observation },
            state_projection: if is_exited { None } else { state_projection },
        };
        attach_waiting_projection(&mut frame);
        self.send_authorized_event(&frame)
    }

    fn refresh_native(&self, observations: &[TabObservation]) {
        self.refresh_native_at(observations, tokio::time::Instant::now());
    }

    fn refresh_native_at(&self, observations: &[TabObservation], now: tokio::time::Instant) {
        self.reconcile_access();
        if self.native_observer.is_none() && self.state_observer.is_none() {
            return;
        }
        let cfg = self.refresh_access_cache();
        if !cfg.enabled {
            let mut state = self.peers_state.lock();
            if !state.last_peers.is_empty() {
                state.last_peers.clear();
                state.peers_gen = state.peers_gen.wrapping_add(1);
            }
            return;
        }
        let mut peers: Vec<_> = self
            .peers
            .list()
            .into_iter()
            .filter(|p| {
                p.online
                    && p.device_id != self.self_device_id
                    && !p.incompatible_version
                    && cfg
                        .devices
                        .get(&p.device_id)
                        .is_some_and(|d| d.mode != PeerAccessMode::Off)
            })
            .map(|p| (p.device_id, p.last_seen_ms))
            .collect();
        peers.sort();
        if peers.is_empty() {
            // 对端全部下线或失权时清空缓存，保证对端回连后 `peers_gen` 递增触发补发。
            let mut state = self.peers_state.lock();
            if !state.last_peers.is_empty() {
                state.last_peers.clear();
                state.peers_gen = state.peers_gen.wrapping_add(1);
            }
            return;
        }
        let peers_gen = {
            let mut state = self.peers_state.lock();
            if state.last_peers != peers {
                state.last_peers = peers;
                state.peers_gen = state.peers_gen.wrapping_add(1);
            }
            state.peers_gen
        };
        // 每次 refresh_native 严格只调用一次 state_observer()，且绝不跨 sent_projections / peers_state 持锁。
        let state_snapshots = self.state_observer.as_ref().map(|observer| observer());
        let mut pending: Vec<(String, String, ProjectionSnapshot)> = Vec::new();
        for observation in observations {
            let (Some(agent), Some(generation)) =
                (&observation.agent_id, &observation.instance_generation)
            else {
                continue;
            };
            if observation.fg_unknown.is_some()
                || agent == ANTIGRAVITY_CLI_ID
                || !is_valid_peer_generation(generation)
            {
                continue;
            }
            if !is_instance_live(&self.registry, &observation.tab_id, agent, generation)
                || self
                    .exposed
                    .lock()
                    .is_exited(&observation.tab_id, agent, generation)
            {
                continue;
            }
            let native = if self.native_observer.is_some() {
                self.native_for(&observation.tab_id, agent, generation)
            } else {
                None
            };
            let state = if self.state_observer.is_some() {
                state_snapshots.as_deref().and_then(|snaps| {
                    matching_state_projection(snaps, &observation.tab_id, agent, generation)
                })
            } else {
                None
            };
            let target = ProjectionSnapshot {
                generation: generation.clone(),
                native,
                state,
                peers_gen,
            };
            let should_emit =
                self.sent_projections
                    .lock()
                    .should_emit(&observation.tab_id, &target, now);
            if should_emit {
                pending.push((observation.tab_id.clone(), agent.clone(), target));
            }
        }
        for (tab_id, agent_id, target) in pending {
            let native_override = if self.native_observer.is_some() {
                Some(target.native.clone())
            } else {
                None
            };
            let summary = self.emit_with_snapshots(
                &TuiInteractionPayload {
                    kind: "status_update",
                    tab_id: tab_id.clone(),
                    agent_id: agent_id.clone(),
                    excerpt: String::new(),
                    status: None,
                    options: vec![],
                },
                state_snapshots.as_deref(),
                native_override,
            );
            if summary.attempted_peers > 0 && summary.failed_peers == 0 {
                let still_active =
                    !self
                        .exposed
                        .lock()
                        .is_exited(&tab_id, &agent_id, &target.generation);
                if still_active {
                    self.sent_projections
                        .lock()
                        .record_confirmed(&tab_id, target, now);
                }
            } else if summary.failed_peers > 0 {
                let still_active =
                    !self
                        .exposed
                        .lock()
                        .is_exited(&tab_id, &agent_id, &target.generation);
                if still_active {
                    self.sent_projections
                        .lock()
                        .record_failure(&tab_id, target, now);
                }
            }
        }
    }

    pub fn on_observations_inner(
        &self,
        observations: &[TabObservation],
        watcher: &InteractionWatcher,
    ) {
        self.reconcile_access();
        let mut changed = Vec::new();
        {
            let mut tickets = waiting_tickets().lock().unwrap_or_else(|p| p.into_inner());
            let targets: HashSet<(String, String)> = observations
                .iter()
                .filter_map(|o| {
                    let agent = o
                        .agent_id
                        .as_ref()
                        .filter(|agent| *agent != ANTIGRAVITY_CLI_ID)?;
                    Some((o.tab_id.clone(), agent.clone()))
                })
                .collect();
            let unknown: HashSet<String> = observations
                .iter()
                .filter(|o| o.fg_unknown.is_some())
                .map(|o| o.tab_id.clone())
                .collect();
            tickets.retain_observed(&targets, &unknown);

            for obs in observations {
                let Some(agent) = obs
                    .agent_id
                    .as_ref()
                    .filter(|agent| *agent != ANTIGRAVITY_CLI_ID)
                else {
                    continue;
                };
                let old_token = obs
                    .instance_generation
                    .as_deref()
                    .and_then(|g| tickets.projection(&obs.tab_id, agent, g))
                    .map(|t| t.token.clone());
                if watcher.is_waiting(agent, &obs.frame) {
                    let tail = obs.frame.tail(OBSERVATION_TAIL_LINES);
                    let options = watcher
                        .menu_options(agent, &obs.frame)
                        .into_iter()
                        .take(9)
                        .map(|o| MenuOption {
                            key: o.key,
                            label: sanitize_peer_screen(
                                &scrub::scrub_text(&o.label, ScrubLevel::Strict).text,
                                true,
                            )
                            .0,
                        })
                        .collect();
                    let (strict_excerpt, _) = sanitize_peer_screen(&tail, true);
                    tickets.observe_screen(
                        &obs.tab_id,
                        agent,
                        obs.instance_generation.as_deref(),
                        &screen_fingerprint(&tail),
                        options,
                        &strict_excerpt,
                    );
                    let token = obs
                        .instance_generation
                        .as_deref()
                        .and_then(|g| tickets.projection(&obs.tab_id, agent, g))
                        .map(|t| t.token.clone());
                    if token != old_token {
                        changed.push((obs.tab_id.clone(), agent.clone()));
                    }
                } else {
                    tickets.observe(&obs.tab_id, agent, obs.instance_generation.as_deref(), None);
                }
            }
        }
        for (tab_id, agent_id) in changed {
            self.emit(&TuiInteractionPayload {
                kind: "waiting",
                tab_id,
                agent_id,
                excerpt: String::new(),
                status: None,
                options: vec![],
            });
        }
    }
}

impl AgentStatusSink for PeerAgentSink {
    fn on_observations(&self, observations: &[TabObservation], watcher: &InteractionWatcher) {
        self.on_observations_inner(observations, watcher);
    }

    fn on_polled_observations(
        &self,
        observations: &[TabObservation],
        _watcher: &InteractionWatcher,
    ) {
        self.refresh_native(observations);
    }

    fn emit(&self, payload: &TuiInteractionPayload) {
        self.emit_with_state_snapshot(payload, None);
    }

    fn on_tabs_exited(&self, tabs: &[(String, String)]) {
        for (tab_id, agent_id) in tabs {
            self.sent_projections.lock().remove(tab_id);
            if agent_id == ANTIGRAVITY_CLI_ID {
                continue;
            }
            let exposed_gen = self
                .exposed
                .lock()
                .generation_for_tab(tab_id, Some(agent_id));
            let entry =
                entry_snapshot(&self.registry, tab_id).filter(|e| e.agent_id != ANTIGRAVITY_CLI_ID);
            let generation = exposed_gen.or_else(|| {
                entry
                    .as_ref()
                    .and_then(|e| e.observed_instance_generation.clone())
            });
            let Some(generation) = generation.filter(|g| is_valid_peer_generation(g)) else {
                continue;
            };
            let frame = exited_event_frame(tab_id, agent_id, &generation, PeerAccessMode::Off);
            self.send_authorized_event(&frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::agents::state_registry::new_agent_state_registry;
    use crate::remote::mock_relay::{MockEvent, MockRelay};
    use crate::remote::peer_access::{save_peer_access, PeerDevicePolicy};
    use crate::remote::peer_protocol::{
        decode_peer_envelope, PeerByeReason, PeerByeV2, PeerDecodeOutcome, PeerHelloV2,
        PEER_PROTOCOL_VERSION,
    };
    use crate::remote::relay_client::{RelayTransport, RelayTransportConfig, TokenProvider};

    #[derive(Default)]
    struct CaptureSender {
        sent: Mutex<Vec<(String, PeerFrameV2)>>,
    }

    impl CaptureSender {
        fn snapshot(&self) -> Vec<(String, PeerFrameV2)> {
            self.sent.lock().clone()
        }
    }

    impl PeerSender for CaptureSender {
        fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
            self.sent.lock().push((target_device_id.to_owned(), frame));
        }
    }

    fn setup_registry_entry(
        registry: &AgentStateRegistry,
        tab: &str,
        agent: &str,
        generation: &str,
    ) {
        use crate::agents::state_registry::{apply_payload, reconcile_observed_instance};
        let mut map = registry.lock();
        apply_payload(
            &mut map,
            &TuiInteractionPayload {
                kind: "busy",
                tab_id: tab.into(),
                agent_id: agent.into(),
                excerpt: "working".into(),
                status: None,
                options: vec![],
            },
            std::time::SystemTime::now(),
        );
        drop(map);
        reconcile_observed_instance(registry, tab, agent, Some(generation));
    }

    #[test]
    fn sanitize_peer_text_preserves_tail_within_exact_byte_caps_and_handles_cr_overwrite() {
        // 1) \r 行覆写先还原，再脱敏，再保留尾行且总长含提示严格 <= 8 KiB。
        let line_tail = "TAIL_LINE_MUST_SURVIVE";
        let bearer_secret = "sk-1234567890abcdef1234567890abcdef";
        let big = format!(
            "{}prefix\rAuthorization: Bearer {bearer_secret}\n{}",
            "HEAD_NOISE\n".repeat(1200),
            line_tail
        );
        let screen_out = sanitize_peer_text(&big);
        assert!(
            screen_out.len() <= PEER_SCREEN_MAX_BYTES,
            "Screen 输出含提示必须 <= 8 KiB, got {}",
            screen_out.len()
        );
        assert!(
            screen_out.ends_with(line_tail),
            "Screen 截断必须保留尾行, got tail: {:?}",
            &screen_out[screen_out.len().saturating_sub(80)..]
        );
        assert!(!screen_out.contains(bearer_secret));
        assert!(
            screen_out.contains("[REDACTED:"),
            "脱敏占位符必须出现在输出中: {screen_out}"
        );
        assert!(
            !screen_out.contains("prefix"),
            "\\r 行覆写必须覆盖掉 prefix 残留: {screen_out}"
        );

        // 2) Report 64 KiB 上限验证 + UTF-8 中文多字节边界安全。
        let big_report = format!("{}中文尾巴_OK", "行日志数据\n".repeat(8000));
        let (rep_out, truncated) = sanitize_peer_report(&big_report, PEER_REPORT_MAX_BYTES, true);
        assert!(truncated);
        assert!(rep_out.len() <= PEER_REPORT_MAX_BYTES);
        assert!(rep_out.ends_with("中文尾巴_OK"));

        // 3) AgentUiStatus 全部 4 个字符串字段注入不同合法全长密钥，逐字段验证密钥消失且含 [REDACTED:。
        let model_secret = "sk-ant-api03-1234567890abcdef1234567890abcdef12";
        let thinking_secret = "tok_9876543210fedcba9876543210fedcba";
        let perm_secret = "ghp_1234567890abcdef1234567890abcdef1234";
        let detail_secret = "sec_abcdef1234567890abcdef1234567890";
        let dirty = AgentUiStatus {
            model: Some(format!("claude {model_secret}")),
            thinking: Some(format!("Authorization: Bearer {thinking_secret}")),
            permission: Some(format!("auto {perm_secret}")),
            context_pct: Some(50),
            context_detail: Some(format!("API_KEY={detail_secret}")),
        };
        let cleaned = sanitize_agent_ui_status(&dirty).unwrap();

        let model_out = cleaned.model.as_deref().expect("model 应保留脱敏后文本");
        assert!(!model_out.contains(model_secret));
        assert!(model_out.contains("[REDACTED:"), "model={model_out:?}");

        let thinking_out = cleaned
            .thinking
            .as_deref()
            .expect("thinking 应保留脱敏后文本");
        assert!(!thinking_out.contains(thinking_secret));
        assert!(
            thinking_out.contains("[REDACTED:"),
            "thinking={thinking_out:?}"
        );

        let perm_out = cleaned
            .permission
            .as_deref()
            .expect("permission 应保留脱敏后文本");
        assert!(!perm_out.contains(perm_secret));
        assert!(perm_out.contains("[REDACTED:"), "permission={perm_out:?}");

        let detail_out = cleaned
            .context_detail
            .as_deref()
            .expect("context_detail 应保留脱敏后文本");
        assert!(!detail_out.contains(detail_secret));
        assert!(
            detail_out.contains("[REDACTED:"),
            "context_detail={detail_out:?}"
        );
    }

    #[test]
    fn unauthorized_or_off_or_agy_emits_zero_agent_events_and_revocation_emits_exited() {
        let dir = tempfile::tempdir().unwrap();
        let peers = PeerRegistry::new();
        peers.upsert_hello(
            "dev-a",
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_registry_entry(&registry, "pane-1", "codex", "10:1");
        setup_registry_entry(&registry, "pane-agy", ANTIGRAVITY_CLI_ID, "11:1");

        let sender = Arc::new(CaptureSender::default());
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers.clone(),
            "dev-self".into(),
            registry.clone(),
            dir.path().to_path_buf(),
        );

        // 1) 未开启总开关时：零出站！
        sink.emit(&TuiInteractionPayload {
            kind: "busy",
            tab_id: "pane-1".into(),
            agent_id: "codex".into(),
            excerpt: "working".into(),
            status: None,
            options: vec![],
        });
        assert!(
            sender.snapshot().is_empty(),
            "peers.enabled=false 必须零出站 AgentEvent"
        );

        // 2) 开启总开关并授予 Control（仅 codex）；AGY 仍绝对零出站。
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            "dev-a".into(),
            PeerDevicePolicy {
                device_name: "A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        sink.emit(&TuiInteractionPayload {
            kind: "busy",
            tab_id: "pane-1".into(),
            agent_id: "codex".into(),
            excerpt: "working".into(),
            status: None,
            options: vec![],
        });
        sink.emit(&TuiInteractionPayload {
            kind: "busy",
            tab_id: "pane-agy".into(),
            agent_id: ANTIGRAVITY_CLI_ID.into(),
            excerpt: "secret".into(),
            status: None,
            options: vec![],
        });

        let sent1 = sender.snapshot();
        assert_eq!(sent1.len(), 2, "首次 busy 应先补 appeared 再发 busy");
        assert!(matches!(
            &sent1[0].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-1" && ev.event_kind == PeerAgentEventKind::Appeared && ev.access_mode == PeerAccessMode::Control
        ));
        assert!(matches!(
            &sent1[1].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-1" && ev.event_kind == PeerAgentEventKind::Busy && ev.access_mode == PeerAccessMode::Control
        ));

        // 3) 权限降级 Control -> Observe：reconcile_access 立即推送 StatusUpdate(Observe)。
        cfg.devices.get_mut("dev-a").unwrap().mode = PeerAccessMode::Observe;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();
        let sent2 = sender.snapshot();
        assert!(matches!(
            &sent2.last().unwrap().1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-1" && ev.event_kind == PeerAgentEventKind::StatusUpdate && ev.access_mode == PeerAccessMode::Observe
        ));

        // 4) 撤权（mode = Off 或收窄 agents 不含 codex）：reconcile_access 立即补发 Exited 摘卡。
        cfg.devices.get_mut("dev-a").unwrap().mode = PeerAccessMode::Off;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();
        let sent3 = sender.snapshot();
        assert!(matches!(
            &sent3.last().unwrap().1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-1" && ev.event_kind == PeerAgentEventKind::Exited
        ));
    }

    #[tokio::test]
    async fn relay_peer_sender_enqueues_v2_envelope_and_resolves_ack_without_worker_blocking() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let relay = MockRelay::start().await;
        let provider: TokenProvider =
            Arc::new(|_force| Box::pin(async { Ok("ticket-1".to_string()) }));
        let mut cfg = RelayTransportConfig::new(
            relay.url().to_string(),
            "dev-self".into(),
            "Self".into(),
            "3.3.6".into(),
            provider,
        );
        cfg.reconnect_min = Duration::from_millis(20);
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let (transport, _handle) = RelayTransport::start(cfg, rx);
        let transport = Arc::new(transport);
        let sender = RelayPeerSender::new(transport.clone());

        relay
            .wait_event(|e| matches!(e, MockEvent::Hello(..)))
            .await;

        let ack = sender
            .send_urgent_acked(
                "dev-b",
                PeerFrameV2::Bye(PeerByeV2 {
                    reason: PeerByeReason::Shutdown,
                }),
            )
            .unwrap();
        match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
            MockEvent::App(_, f) => {
                assert_eq!(f.target_device_id.as_deref(), Some("dev-b"));
                match decode_peer_envelope(&f.payload) {
                    PeerDecodeOutcome::Valid(env) => {
                        assert_eq!(env.v, 2);
                        assert_eq!(env.stream_seq, 1);
                        assert!(matches!(env.frame, PeerFrameV2::Bye(_)));
                    }
                    other => panic!("期望有效 v2 信封: {other:?}"),
                }
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(ack.await, Ok(Ok(()))));
    }

    #[test]
    fn exited_event_strips_all_stale_payload_fields_after_active_state() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: [(
                "dev-a".into(),
                PeerDevicePolicy {
                    device_name: "Peer A".into(),
                    mode: PeerAccessMode::Control,
                    agents: vec!["codex".into()],
                },
            )]
            .into(),
        };
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            "dev-a",
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_registry_entry(&registry, "pane-exit", "codex", "9:1");
        setup_registry_entry(&registry, "pane-tab-exit", "codex", "10:1");

        let sender = Arc::new(CaptureSender::default());
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            "dev-self".into(),
            registry.clone(),
            dir.path().to_path_buf(),
        );

        let active_payload = TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-exit".into(),
            agent_id: "codex".into(),
            excerpt: "need approval".into(),
            status: Some(AgentUiStatus {
                model: Some("gpt-5".into()),
                thinking: None,
                permission: None,
                context_pct: None,
                context_detail: None,
            }),
            options: vec![crate::pty::interaction_watch::MenuOption {
                key: "1".into(),
                label: "Approve".into(),
            }],
        };
        sink.emit_with_state_snapshot(&active_payload, None);
        sink.emit_with_state_snapshot(
            &TuiInteractionPayload {
                kind: "busy",
                tab_id: "pane-tab-exit".into(),
                agent_id: "codex".into(),
                excerpt: "working".into(),
                status: None,
                options: vec![],
            },
            None,
        );

        let exited_payload = TuiInteractionPayload {
            kind: "exited",
            tab_id: "pane-exit".into(),
            agent_id: "codex".into(),
            excerpt: "leftover-excerpt".into(),
            status: Some(AgentUiStatus {
                model: Some("leftover-model".into()),
                thinking: None,
                permission: None,
                context_pct: None,
                context_detail: None,
            }),
            options: vec![crate::pty::interaction_watch::MenuOption {
                key: "1".into(),
                label: "Approve".into(),
            }],
        };
        sink.emit_with_state_snapshot(&exited_payload, None);
        sink.on_tabs_exited(&[("pane-tab-exit".into(), "codex".into())]);

        let sent = sender.snapshot();
        assert_eq!(sent.len(), 6);
        assert!(matches!(
            &sent[1].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-exit"
                    && ev.event_kind == PeerAgentEventKind::Waiting
                    && ev.excerpt.as_deref() == Some("need approval")
                    && ev.status.is_some()
                    && ev.cwd.is_some()
                    && ev.project.is_some()
        ));
        for (_, frame) in &sent[4..] {
            match frame {
                PeerFrameV2::AgentEvent(ev) => {
                    assert_eq!(ev.event_kind, PeerAgentEventKind::Exited);
                    assert_eq!(ev.excerpt, None);
                    assert_eq!(ev.status, None);
                    assert_eq!(ev.instance_number, None);
                    assert_eq!(ev.cwd, None);
                    assert_eq!(ev.project, None);
                    assert!(ev.options.is_empty());
                    assert_eq!(ev.waiting_token, None);
                    assert_eq!(ev.native_observation, None);
                    assert_eq!(ev.state_projection, None);
                }
                other => panic!("期望 Exited AgentEvent, got {other:?}"),
            }
        }
    }

    fn setup_idle_registry_entry(
        registry: &AgentStateRegistry,
        tab: &str,
        agent: &str,
        generation: &str,
    ) {
        use crate::agents::state_registry::{apply_payload, reconcile_observed_instance};
        let mut map = registry.lock();
        apply_payload(
            &mut map,
            &TuiInteractionPayload {
                kind: "idle",
                tab_id: tab.into(),
                agent_id: agent.into(),
                excerpt: "idle prompt".into(),
                status: None,
                options: vec![],
            },
            std::time::SystemTime::now(),
        );
        drop(map);
        reconcile_observed_instance(registry, tab, agent, Some(generation));
    }

    fn sample_state_projection(tab: &str, agent: &str, generation: &str) -> AgentStateProjection {
        use crate::agents::observation::{BackgroundCompleteness, PendingState};
        use crate::agents::state_projection::{
            ActivityProjection, AgentProjectionIdentity, BackgroundProjection, ChannelHealth,
            EvidenceHealth, FieldFact, PendingProjection, PendingSlotProjection, ProjectedActivity,
            ProjectedTurn, ProjectionSource, RuntimeProjection,
        };
        AgentStateProjection {
            identity: AgentProjectionIdentity {
                agent_id: agent.into(),
                pane_id: tab.into(),
                generation: Some(generation.into()),
                writer_epoch: None,
            },
            activity: ActivityProjection {
                effective_value: ProjectedActivity::IdleCandidate,
                native_activity: None,
                screen_activity: crate::agents::observation::screen::ScreenActivity::IdleCandidate,
                source: Some(ProjectionSource::Screen),
                confidence: None,
                observed_at_ms: Some(1),
                health: EvidenceHealth::Fresh,
                conflict: false,
            },
            turn: ProjectedTurn::Unknown,
            pending: PendingProjection {
                permission: PendingSlotProjection {
                    count: 0,
                    state: PendingState::Unknown,
                    health: EvidenceHealth::Unknown,
                    observed_at_ms: None,
                },
                input: PendingSlotProjection {
                    count: 0,
                    state: PendingState::Unknown,
                    health: EvidenceHealth::Unknown,
                    observed_at_ms: None,
                },
                conflict: false,
            },
            background: BackgroundProjection {
                known_count: 0,
                completeness: BackgroundCompleteness::Unknown,
                health: EvidenceHealth::Unknown,
                observed_at_ms: None,
            },
            runtime: RuntimeProjection {
                model: FieldFact::unknown(),
                thinking: FieldFact::unknown(),
                permission: FieldFact::unknown(),
                context: FieldFact::unknown(),
            },
            compatibility: None,
            channel_health: ChannelHealth {
                screen: EvidenceHealth::Fresh,
                native_hook: EvidenceHealth::Unknown,
            },
            pattern_health: vec![],
        }
    }

    #[test]
    fn replay_to_peer_tracks_exposed_and_revocation_emits_exited() {
        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_idle_registry_entry(&registry, "pane-idle", "codex", "12:1");
        setup_registry_entry(&registry, "pane-agy", ANTIGRAVITY_CLI_ID, "13:1");

        let sender = Arc::new(CaptureSender::default());
        let reg_ref = registry.clone();
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            peer_self.into(),
            registry,
            dir.path().to_path_buf(),
        )
        .with_state_projection_observer(Arc::new(move || {
            assert!(
                reg_ref.try_lock().is_some(),
                "observer 必须在 registry 锁外调用"
            );
            vec![sample_state_projection("pane-idle", "codex", "12:1")]
        }));

        sink.replay_to_peer(peer_a);
        let sent1 = sender.snapshot();
        assert_eq!(sent1.len(), 1);
        assert!(matches!(
            &sent1[0].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-idle"
                    && ev.event_kind == PeerAgentEventKind::Idle
                    && ev.access_mode == PeerAccessMode::Control
                    && ev.state_projection.is_some()
        ));

        // 1) 缩窄 agents 不含 codex -> reconcile_access 必须发 Exited
        cfg.devices.get_mut(peer_a).unwrap().agents = vec!["claude-code".into()];
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();
        let sent2 = sender.snapshot();
        assert_eq!(sent2.len(), 2);
        assert!(matches!(
            &sent2[1].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-idle" && ev.event_kind == PeerAgentEventKind::Exited
        ));

        // 恢复授权并通过 replay_to_peer 重放 -> 再关全局 peers.enabled=false -> 必发 Exited
        cfg.devices.get_mut(peer_a).unwrap().agents = vec!["codex".into()];
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.replay_to_peer(peer_a);
        assert_eq!(sender.snapshot().len(), 3);

        cfg.enabled = false;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();
        let sent4 = sender.snapshot();
        assert_eq!(sent4.len(), 4);
        assert!(matches!(
            &sent4[3].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-idle" && ev.event_kind == PeerAgentEventKind::Exited
        ));
    }

    #[test]
    fn replay_to_peer_tracks_exposed_and_exit_or_tab_close_emits_exited() {
        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "A".into(),
                mode: PeerAccessMode::Observe,
                agents: vec![],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_idle_registry_entry(&registry, "pane-exit-1", "codex", "21:1");
        setup_idle_registry_entry(&registry, "pane-exit-2", "kimi-code", "22:1");

        let sender = Arc::new(CaptureSender::default());
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            peer_self.into(),
            registry.clone(),
            dir.path().to_path_buf(),
        );

        sink.replay_to_peer(peer_a);
        assert_eq!(sender.snapshot().len(), 2);

        sink.emit(&TuiInteractionPayload {
            kind: "agent_exited",
            tab_id: "pane-exit-1".into(),
            agent_id: "codex".into(),
            excerpt: String::new(),
            status: None,
            options: vec![],
        });
        sink.on_tabs_exited(&[("pane-exit-2".into(), "kimi-code".into())]);

        let sent = sender.snapshot();
        assert_eq!(sent.len(), 4);
        assert!(matches!(
            &sent[2].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-exit-1" && ev.event_kind == PeerAgentEventKind::Exited
        ));
        assert!(matches!(
            &sent[3].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-exit-2" && ev.event_kind == PeerAgentEventKind::Exited
        ));
    }

    #[test]
    fn reconcile_access_pushes_newly_authorized_idle_panes_on_upgrade_from_off() {
        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "A".into(),
                mode: PeerAccessMode::Off,
                agents: vec![],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_idle_registry_entry(&registry, "pane-idle-up", "codex", "31:1");
        setup_registry_entry(&registry, "pane-agy-up", ANTIGRAVITY_CLI_ID, "32:1");

        let sender = Arc::new(CaptureSender::default());
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            peer_self.into(),
            registry.clone(),
            dir.path().to_path_buf(),
        )
        .with_state_projection_observer(Arc::new(|| {
            vec![sample_state_projection("pane-idle-up", "codex", "31:1")]
        }));

        // Off 状态下 reconcile 零出站
        sink.reconcile_access();
        assert!(sender.snapshot().is_empty());

        // 升级到 Observe：必须补推已在运行/空闲的非 AGY 实例并附带 state_projection
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Observe;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();

        let sent = sender.snapshot();
        assert_eq!(sent.len(), 1);
        assert!(matches!(
            &sent[0].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-idle-up"
                    && ev.event_kind == PeerAgentEventKind::Idle
                    && ev.access_mode == PeerAccessMode::Observe
                    && ev.state_projection.is_some()
        ));

        // 再次 reconcile 无新增、无重复推送
        sink.reconcile_access();
        assert_eq!(sender.snapshot().len(), 1);
    }

    #[test]
    fn peer_agent_event_gates_repo_key_and_branch_on_cwd_owner() {
        use crate::agents::state_registry::{
            entry_snapshot, observed_cwd_snapshot, reconcile_observed_instance, seed,
            set_observed_git_identity, update_observed_cwd,
        };
        let reg = new_agent_state_registry();
        seed(
            &reg,
            "t1",
            "claude-code",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        // 未通过 reconcile_observed_instance 核验（observed_instance_checked=false）时，
        // 即使强行写入 generation / repo_key / git_branch 也不得外发。
        {
            let mut map = reg.lock();
            let e = map.get_mut("t1").unwrap();
            e.observed_instance_generation = Some("42:1".into());
            e.observed_instance_checked = false;
            e.repo_key = Some("github.com/org/kaya".into());
            e.git_branch = Some("main".into());
        }
        let unverified = agent_event_v2_from_state_with_kind(
            "t1",
            &entry_snapshot(&reg, "t1").unwrap(),
            PeerAgentEventKind::StatusUpdate,
            PeerAccessMode::Observe,
        )
        .unwrap();
        assert_eq!(unverified.repo_key.as_deref(), Some(""));
        assert_eq!(unverified.git_branch.as_deref(), Some(""));

        // 核验 owner + cwd 后允许外发
        reconcile_observed_instance(&reg, "t1", "claude-code", Some("42:1"));
        assert!(update_observed_cwd(
            &reg,
            "t1",
            "claude-code",
            "42:1",
            1,
            Some("/work/kaya"),
        ));
        let (_, _, rev, _) = observed_cwd_snapshot(&reg, "t1").unwrap();
        assert!(set_observed_git_identity(
            &reg,
            "t1",
            "claude-code",
            "42:1",
            rev,
            Some("github.com/org/kaya".into()),
            Some("feat/project-list".into()),
        ));
        let verified = agent_event_v2_from_state_with_kind(
            "t1",
            &entry_snapshot(&reg, "t1").unwrap(),
            PeerAgentEventKind::StatusUpdate,
            PeerAccessMode::Observe,
        )
        .unwrap();
        assert_eq!(verified.repo_key.as_deref(), Some("github.com/org/kaya"));
        assert_eq!(verified.git_branch.as_deref(), Some("feat/project-list"));
    }

    #[tokio::test]
    async fn relay_peer_sender_try_send_checked_and_purge_enforce_errors_and_preserve_control() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use tokio::sync::watch;

        use crate::remote::peer_protocol::{
            PeerByeReason, PeerByeV2, PeerGrantAction, PeerGrantResolution, PeerGrantSync,
        };

        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let (_gate_tx, gate_rx) = watch::channel(false);
        let provider: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok("ticket-never".to_string())
            })
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut cfg = RelayTransportConfig::new(
            "ws://127.0.0.1:9".into(),
            "dev-self".into(),
            "Self".into(),
            "3.3.6".into(),
            provider,
        );
        cfg.outbound_capacity = 3;
        let (transport, handle) = RelayTransport::start(cfg, shutdown_rx);
        let transport = Arc::new(transport);
        let sender = RelayPeerSender::new(transport.clone());

        let allow = Arc::new(AtomicBool::new(false));
        let allow_c = allow.clone();
        let guard: PreSendGuard = Arc::new(move || allow_c.load(AtomicOrdering::Acquire));

        let waiting = PeerFrameV2::AgentEvent(PeerAgentEventV2 {
            pane_id: "pane-1".into(),
            agent_id: "codex".into(),
            generation: "10:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            instance_number: None,
            excerpt: Some("SECRET_EXCERPT".into()),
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

        // 1) guard=false 时 send_to_checked 明确返回 Err。
        assert!(sender
            .send_to_checked("dev-a", waiting.clone(), Some(guard.clone()))
            .is_err());

        // 2) guard=true 时入队成功；同 pane 敏感事件可被 purge_queued_for 清除，
        //    但 GrantSync 与 Exited 必须保留。
        allow.store(true, AtomicOrdering::Release);
        sender
            .send_to_checked("dev-a", waiting.clone(), Some(guard.clone()))
            .unwrap();
        let grant_sync = PeerFrameV2::GrantSync(PeerGrantSync {
            grant_id: "g-1".into(),
            pane_id: "pane-1".into(),
            agent_id: "codex".into(),
            generation: "10:1".into(),
            action: PeerGrantAction::Resolved(PeerGrantResolution::Approved),
        });
        let exited = PeerFrameV2::AgentEvent(exited_event_frame(
            "pane-1",
            "codex",
            "10:1",
            PeerAccessMode::Off,
        ));
        sender.try_send_to("dev-a", grant_sync.clone()).unwrap();
        sender.try_send_to("dev-a", exited).unwrap();

        // 队列容量 3 已满且全是不可丢帧：再发不可丢帧 try_send_to 必须返回 Err(BufferFull)。
        assert!(sender.try_send_to("dev-a", grant_sync.clone()).is_err());

        // purge_queued_for 清掉 waiting 腾出 1 槽，grant_sync 与 exited 保留。
        sender.purge_queued_for("dev-a", Some("pane-1"));
        sender.try_send_to("dev-a", grant_sync.clone()).unwrap();
        // 此时容量 3 已满（2x GrantSync + Exited），再发 GrantSync 必须返回 Err(BufferFull)。
        assert!(sender.try_send_to("dev-a", grant_sync).is_err());

        // 设备级全量 purge 同样不得清掉 Exited / GrantSync（之后再发 Bye 会因果驱逐 Exited 占满 3 槽，
        // 再做一次全量 purge 后 Bye 与两张 GrantSync 依然全部保留，第 2 个 Bye 返回 Err）。
        sender.purge_queued_for("dev-a", None);
        sender
            .try_send_to(
                "dev-a",
                PeerFrameV2::Bye(PeerByeV2 {
                    reason: PeerByeReason::Shutdown,
                }),
            )
            .unwrap();
        sender.purge_queued_for("dev-a", None);
        assert!(sender
            .try_send_to(
                "dev-a",
                PeerFrameV2::Bye(PeerByeV2 {
                    reason: PeerByeReason::Shutdown
                })
            )
            .is_err());

        // 3) transport 关闭后 try_send_to 返回 Err(Closed)。
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("supervisor 收敛")
            .expect("supervisor panic");
        assert!(sender.try_send_to("dev-a", waiting).is_err());
    }

    #[tokio::test]
    async fn peer_agent_sink_revocation_and_replacement_while_queued_block_socket_emission() {
        use tokio::sync::watch;

        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let relay = MockRelay::start().await;
        let (gate_tx, gate_rx) = watch::channel(false);
        let provider: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok("ticket-rev".to_string())
            })
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (transport, handle) = RelayTransport::start(
            RelayTransportConfig::new(
                relay.url().to_string(),
                "dev-self".into(),
                "Self".into(),
                "3.3.6".into(),
                provider,
            ),
            shutdown_rx,
        );
        let transport = Arc::new(transport);
        let sender = Arc::new(RelayPeerSender::new(transport.clone()));

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "Peer A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_registry_entry(&registry, "pane-1", "codex", "10:1");
        setup_registry_entry(&registry, "pane-2", "codex", "20:1");

        let sink = PeerAgentSink::new(
            sender,
            peers,
            "dev-self".into(),
            registry.clone(),
            dir.path().to_path_buf(),
        );

        let secret = "sk-ant-api03-1234567890abcdef1234567890";
        // 正向基线：确认测试密钥本身会被脱敏或作为敏感内容区分，这里通过非规则标识验证是否出站。
        sink.emit(&TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-1".into(),
            agent_id: "codex".into(),
            excerpt: format!("SECRET_MARKER_10_1 {secret}"),
            status: None,
            options: vec![],
        });
        sink.emit(&TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-2".into(),
            agent_id: "codex".into(),
            excerpt: "SECRET_MARKER_PANE_2".into(),
            status: None,
            options: vec![],
        });

        // 1) 实例替换：pane-1 从 10:1 换代到 10:2，必须清理并拦截排队中的 10:1 帧。
        setup_registry_entry(&registry, "pane-1", "codex", "10:2");
        sink.emit(&TuiInteractionPayload {
            kind: "busy",
            tab_id: "pane-1".into(),
            agent_id: "codex".into(),
            excerpt: "LIVE_10_2".into(),
            status: None,
            options: vec![],
        });

        // 2) 仅写磁盘撤销 dev-a 对 codex 的权限（模拟即使 reconcile_access 尚未调用，
        //    pane-2 的 pre-send guard 也会在写 socket 前拦住）；随后调用 reconcile_access()
        //    清理排队内容并发出 Exited。
        cfg.devices.get_mut(peer_a).unwrap().agents = vec!["claude-code".into()];
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();

        // 放行连接：MockRelay 仅可收到 Exited 通知，绝不能收到任何敏感 Waiting/Busy/Appeared 内容！
        gate_tx.send(true).unwrap();
        match relay
            .wait_event(|e| matches!(e, MockEvent::Hello(..)))
            .await
        {
            MockEvent::Hello(..) => {}
            other => panic!("{other:?}"),
        }

        let mut received = Vec::new();
        for _ in 0..2 {
            match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
                MockEvent::App(_, f) => match decode_peer_envelope(&f.payload) {
                    PeerDecodeOutcome::Valid(env) => received.push(env),
                    other => panic!("期望有效 v2 信封: {other:?}"),
                },
                other => panic!("{other:?}"),
            }
        }
        relay.expect_no_event(Duration::from_millis(120)).await;

        assert_eq!(received.len(), 2);
        for env in &received {
            match &env.frame {
                PeerFrameV2::AgentEvent(ev) => {
                    assert_eq!(ev.event_kind, PeerAgentEventKind::Exited);
                    assert!(ev.excerpt.is_none());
                }
                other => panic!("撤权后只允许 Exited 出站: {other:?}"),
            }
        }

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("supervisor 收敛超时")
            .expect("supervisor panic");
    }

    #[tokio::test]
    async fn peer_agent_sink_pre_send_guard_blocks_queued_frame_even_without_reconcile() {
        use tokio::sync::watch;

        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let relay = MockRelay::start().await;
        let (gate_tx, gate_rx) = watch::channel(false);
        let provider: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok("ticket-guard".to_string())
            })
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (transport, handle) = RelayTransport::start(
            RelayTransportConfig::new(
                relay.url().to_string(),
                "dev-self".into(),
                "Self".into(),
                "3.3.6".into(),
                provider,
            ),
            shutdown_rx,
        );
        let sender = Arc::new(RelayPeerSender::new(Arc::new(transport)));

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "Peer A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into(), "claude-code".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_registry_entry(&registry, "pane-reg", "claude-code", "55:1");
        setup_registry_entry(&registry, "pane-cache", "codex", "56:1");
        setup_registry_entry(&registry, "pane-ok", "claude-code", "57:1");

        let sink = PeerAgentSink::new(
            sender,
            peers,
            "dev-self".into(),
            registry.clone(),
            dir.path().to_path_buf(),
        );
        for (tab, agent, excerpt) in [
            ("pane-reg", "claude-code", "REPLACED_IN_MEM_MUST_NOT_SEND"),
            ("pane-cache", "codex", "CACHE_REVOKED_MUST_NOT_SEND"),
            ("pane-ok", "claude-code", "LIVE_OK_BASELINE"),
        ] {
            sink.emit(&TuiInteractionPayload {
                kind: "waiting",
                tab_id: tab.into(),
                agent_id: agent.into(),
                excerpt: excerpt.into(),
                status: None,
                options: vec![],
            });
        }

        // 不调 reconcile_access（保留在途队列不 purge），测试 writer loop 无锁 guard：
        // 1) registry 换代（55:1 -> 55:2）立即在内存拦住 pane-reg；
        setup_registry_entry(&registry, "pane-reg", "claude-code", "55:2");
        // 2) 写盘撤销 codex 并刷新 access_cache（更新 cfg 与 PeerAccessStamp），
        //    pane-cache 被立即拦截，同时 stamp 匹配且仍获授权的 pane-ok 正常送达。
        let mut revoked_cfg = cfg.clone();
        revoked_cfg.devices.get_mut(peer_a).unwrap().agents = vec!["claude-code".into()];
        save_peer_access(dir.path(), &revoked_cfg).unwrap();
        sink.refresh_access_cache();

        gate_tx.send(true).unwrap();
        relay
            .wait_event(|e| matches!(e, MockEvent::Hello(..)))
            .await;

        let mut received = Vec::new();
        for _ in 0..2 {
            match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
                MockEvent::App(_, f) => match decode_peer_envelope(&f.payload) {
                    PeerDecodeOutcome::Valid(env) => received.push(env),
                    other => panic!("期望有效 v2 信封: {other:?}"),
                },
                other => panic!("{other:?}"),
            }
        }
        relay.expect_no_event(Duration::from_millis(150)).await;

        assert!(received.iter().all(|env| matches!(
            &env.frame,
            PeerFrameV2::AgentEvent(ev) if ev.pane_id == "pane-ok" && ev.generation == "57:1"
        )));
        assert!(received.iter().any(|env| matches!(
            &env.frame,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-ok"
                    && ev.event_kind == PeerAgentEventKind::Waiting
                    && ev.excerpt.as_deref() == Some("LIVE_OK_BASELINE")
        )));

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("supervisor 收敛超时")
            .expect("supervisor panic");
    }

    #[test]
    fn exposed_table_does_not_clear_at_projection_limit_losing_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        let total = PROJECTION_LIMIT + 5;
        for i in 0..total {
            setup_registry_entry(&registry, &format!("pane-{i}"), "codex", &format!("{i}:1"));
        }

        let sender = Arc::new(CaptureSender::default());
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            "dev-self".into(),
            registry,
            dir.path().to_path_buf(),
        );

        for i in 0..total {
            sink.emit(&TuiInteractionPayload {
                kind: "busy",
                tab_id: format!("pane-{i}"),
                agent_id: "codex".into(),
                excerpt: "run".into(),
                status: None,
                options: vec![],
            });
        }

        let pre_revoke = sender.snapshot();
        let evicted_exited: Vec<String> = pre_revoke
            .iter()
            .filter_map(|(_, f)| match f {
                PeerFrameV2::AgentEvent(ev) if ev.event_kind == PeerAgentEventKind::Exited => {
                    Some(ev.pane_id.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            evicted_exited,
            vec!["pane-0", "pane-1", "pane-2", "pane-3", "pane-4"],
            "超限只允许逐条 LRU 淘汰并即时补发 Exited，绝不整表 clear()"
        );

        // 全局撤权：剩余 PROJECTION_LIMIT 个存活暴露身份必须全部收到 Exited。
        let before_len = pre_revoke.len();
        cfg.enabled = false;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();

        let after_revoke = sender.snapshot();
        let revoked_exited: HashSet<String> = after_revoke[before_len..]
            .iter()
            .filter_map(|(_, f)| match f {
                PeerFrameV2::AgentEvent(ev) if ev.event_kind == PeerAgentEventKind::Exited => {
                    Some(ev.pane_id.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(revoked_exited.len(), PROJECTION_LIMIT);
        assert!(revoked_exited.contains("pane-5"));
        assert!(revoked_exited.contains(&format!("pane-{}", total - 1)));
    }

    #[test]
    fn exited_agent_cannot_be_resurrected_by_late_replay_or_stale_observations() {
        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: [(
                peer_a.into(),
                PeerDevicePolicy {
                    device_name: "A".into(),
                    mode: PeerAccessMode::Control,
                    agents: vec!["codex".into(), "kimi-code".into()],
                },
            )]
            .into(),
        };
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_idle_registry_entry(&registry, "pane-1", "codex", "10:1");
        setup_idle_registry_entry(&registry, "pane-2", "kimi-code", "20:1");

        let sender = Arc::new(CaptureSender::default());
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            "dev-self".into(),
            registry.clone(),
            dir.path().to_path_buf(),
        )
        .with_state_projection_observer(Arc::new(|| {
            vec![
                sample_state_projection("pane-1", "codex", "10:1"),
                sample_state_projection("pane-2", "kimi-code", "20:1"),
            ]
        }));

        sink.replay_to_peer(peer_a);
        assert_eq!(sender.snapshot().len(), 2);

        // 即使 registry 尚未摘除（仅 PeerAgentSink 先收到退出通知），Exited 之后任何重放/状态均不得复活！
        sink.emit(&TuiInteractionPayload {
            kind: "agent_exited",
            tab_id: "pane-1".into(),
            agent_id: "codex".into(),
            excerpt: String::new(),
            status: None,
            options: vec![],
        });
        sink.on_tabs_exited(&[("pane-2".into(), "kimi-code".into())]);
        let count_after_exit = sender.snapshot().len();
        assert_eq!(count_after_exit, 4);

        // 迟到的 replay_to_peer / push_tab_status / reconcile_access / on_polled_observations / busy / appeared
        sink.replay_to_peer(peer_a);
        sink.push_tab_status("pane-1");
        sink.reconcile_access();
        let (watcher, _) = InteractionWatcher::new(&crate::agents::catalog::Catalog::default());
        sink.on_polled_observations(
            &[TabObservation::from_frame(
                "pane-1".into(),
                Some("codex".into()),
                crate::pty::screen_frame::ScreenFrame::for_test("stale", 0),
                Some("10:1".into()),
                None,
            )],
            &watcher,
        );
        sink.emit(&TuiInteractionPayload {
            kind: "busy",
            tab_id: "pane-1".into(),
            agent_id: "codex".into(),
            excerpt: "resurrected?".into(),
            status: None,
            options: vec![],
        });
        sink.emit(&TuiInteractionPayload {
            kind: "agent_appeared",
            tab_id: "pane-1".into(),
            agent_id: "codex".into(),
            excerpt: "resurrected?".into(),
            status: None,
            options: vec![],
        });

        assert_eq!(
            sender.snapshot().len(),
            count_after_exit,
            "Exited 后同一实例 (pane, agent, generation) 绝不可被任何迟到重放/状态事件复活"
        );

        // 但同 pane 启动新实例（新代次 10:2）必须正常工作。
        setup_registry_entry(&registry, "pane-1", "codex", "10:2");
        sink.emit(&TuiInteractionPayload {
            kind: "agent_appeared",
            tab_id: "pane-1".into(),
            agent_id: "codex".into(),
            excerpt: "fresh 10:2".into(),
            status: None,
            options: vec![],
        });
        let sent_final = sender.snapshot();
        assert_eq!(sent_final.len(), count_after_exit + 1);
        assert!(matches!(
            &sent_final.last().unwrap().1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-1"
                    && ev.generation == "10:2"
                    && ev.event_kind == PeerAgentEventKind::Appeared
        ));
    }

    #[tokio::test]
    async fn relay_peer_sender_send_to_checked_for_pane_tags_read_reply_for_purge() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use tokio::sync::watch;

        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let relay = MockRelay::start().await;
        let (gate_tx, gate_rx) = watch::channel(false);
        let provider: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok("ticket-read-purge".to_string())
            })
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (transport, handle) = RelayTransport::start(
            RelayTransportConfig::new(
                relay.url().to_string(),
                "dev-self".into(),
                "Self".into(),
                "3.3.6".into(),
                provider,
            ),
            shutdown_rx,
        );
        let sender = RelayPeerSender::new(Arc::new(transport));

        let read_p1 = PeerFrameV2::ReadReply(crate::remote::peer_protocol::PeerReadReply {
            request_id: "req-1".into(),
            result: PeerReadResult::Ok {
                text: "SECRET_PANE_1".into(),
                truncated: false,
                state: None,
            },
        });
        let read_p2 = PeerFrameV2::ReadReply(crate::remote::peer_protocol::PeerReadReply {
            request_id: "req-2".into(),
            result: PeerReadResult::Ok {
                text: "KEEP_PANE_2".into(),
                truncated: false,
                state: None,
            },
        });
        let grant_sync = PeerFrameV2::GrantSync(crate::remote::peer_protocol::PeerGrantSync {
            grant_id: "g-1".into(),
            pane_id: "pane-1".into(),
            agent_id: "codex".into(),
            generation: "10:1".into(),
            action: crate::remote::peer_protocol::PeerGrantAction::Resolved(
                crate::remote::peer_protocol::PeerGrantResolution::Expired,
            ),
        });
        let exited = PeerFrameV2::AgentEvent(exited_event_frame(
            "pane-1",
            "codex",
            "10:1",
            PeerAccessMode::Off,
        ));

        let reject_guard: PreSendGuard = Arc::new(|| false);
        assert!(sender
            .send_to_checked_for_pane("dev-a", Some("pane-1"), read_p1.clone(), Some(reject_guard))
            .is_err());

        let allow = Arc::new(AtomicBool::new(true));
        let allow_c = allow.clone();
        let live_guard: PreSendGuard = Arc::new(move || allow_c.load(AtomicOrdering::Acquire));

        sender
            .send_to_checked_for_pane("dev-a", Some("pane-1"), read_p1, Some(live_guard.clone()))
            .unwrap();
        sender
            .send_to_checked_for_pane("dev-a", Some("pane-2"), read_p2, Some(live_guard))
            .unwrap();
        sender.try_send_to("dev-a", grant_sync).unwrap();
        sender.try_send_to("dev-a", exited).unwrap();

        // 对 pane-1 撤权清理：必须立即驱逐 ReadReply(pane-1)，同时保留 ReadReply(pane-2) 与控制帧。
        sender.purge_queued_for("dev-a", Some("pane-1"));

        gate_tx.send(true).unwrap();
        relay
            .wait_event(|e| matches!(e, MockEvent::Hello(..)))
            .await;

        let mut received = Vec::new();
        for _ in 0..3 {
            match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
                MockEvent::App(_, f) => match decode_peer_envelope(&f.payload) {
                    PeerDecodeOutcome::Valid(env) => received.push(env.frame),
                    other => panic!("期望有效 v2 信封: {other:?}"),
                },
                other => panic!("{other:?}"),
            }
        }
        relay.expect_no_event(Duration::from_millis(120)).await;

        assert!(
            received
                .iter()
                .all(|f| !matches!(f, PeerFrameV2::ReadReply(r) if r.request_id == "req-1")),
            "pane-1 的在途 ReadReply 必须已被 purge_queued_for 清除: {received:?}"
        );
        assert!(received.iter().any(|f| matches!(
            f,
            PeerFrameV2::ReadReply(r)
                if r.request_id == "req-2"
                    && matches!(&r.result, PeerReadResult::Ok { text, .. } if text == "KEEP_PANE_2")
        )));
        assert!(received
            .iter()
            .any(|f| matches!(f, PeerFrameV2::GrantSync(_))));
        assert!(received.iter().any(|f| matches!(
            f,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-1" && ev.event_kind == PeerAgentEventKind::Exited
        )));

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("supervisor 收敛超时")
            .expect("supervisor panic");
    }

    #[tokio::test]
    async fn control_to_observe_downgrade_prevents_stale_control_overwrite_and_emission() {
        use tokio::sync::watch;

        // 1) 在途队列级：Control 帧入队后发生 Control -> Observe 降级并调用 reconcile_access，
        //    guard(expected_mode == Control) 必须拦下所有旧 Control 帧，仅 Observe 状态更新出站。
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let relay = MockRelay::start().await;
        let (gate_tx, gate_rx) = watch::channel(false);
        let provider: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok("ticket-downgrade".to_string())
            })
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (transport, handle) = RelayTransport::start(
            RelayTransportConfig::new(
                relay.url().to_string(),
                "dev-self".into(),
                "Self".into(),
                "3.3.6".into(),
                provider,
            ),
            shutdown_rx,
        );
        let relay_sender = Arc::new(RelayPeerSender::new(Arc::new(transport)));

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "Peer A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_registry_entry(&registry, "pane-down", "codex", "88:1");

        let sink = PeerAgentSink::new(
            relay_sender,
            peers.clone(),
            "dev-self".into(),
            registry.clone(),
            dir.path().to_path_buf(),
        );
        sink.emit(&TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-down".into(),
            agent_id: "codex".into(),
            excerpt: "CONTROL_FRAME_MUST_NOT_LEAK".into(),
            status: None,
            options: vec![],
        });

        // 降级 Control -> Observe 并收敛：StatusUpdate(Observe) 入队，旧 Control guard 失效。
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Observe;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();

        gate_tx.send(true).unwrap();
        relay
            .wait_event(|e| matches!(e, MockEvent::Hello(..)))
            .await;

        let mut received = Vec::new();
        match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
            MockEvent::App(_, f) => match decode_peer_envelope(&f.payload) {
                PeerDecodeOutcome::Valid(env) => received.push(env.frame),
                other => panic!("期望有效 v2 信封: {other:?}"),
            },
            other => panic!("{other:?}"),
        }
        relay.expect_no_event(Duration::from_millis(120)).await;

        assert_eq!(received.len(), 1);
        assert!(matches!(
            &received[0],
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-down"
                    && ev.event_kind == PeerAgentEventKind::StatusUpdate
                    && ev.access_mode == PeerAccessMode::Observe
        ));

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("supervisor 收敛超时")
            .expect("supervisor panic");

        // 2) 并发竞态压力：高频 emit 与 Control -> Observe reconcile_access 并发交错，
        //    exposed.access_mode 与收敛后出站绝不倒灌回 Control。
        let cap_sender = Arc::new(CaptureSender::default());
        let race_dir = tempfile::tempdir().unwrap();
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Control;
        save_peer_access(race_dir.path(), &cfg).unwrap();
        let race_registry = new_agent_state_registry();
        setup_registry_entry(&race_registry, "pane-race", "codex", "99:1");
        let race_sink = Arc::new(PeerAgentSink::new(
            cap_sender.clone(),
            peers,
            "dev-self".into(),
            race_registry,
            race_dir.path().to_path_buf(),
        ));
        race_sink.emit(&TuiInteractionPayload {
            kind: "busy",
            tab_id: "pane-race".into(),
            agent_id: "codex".into(),
            excerpt: "init".into(),
            status: None,
            options: vec![],
        });

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_t = stop.clone();
        let sink_t = race_sink.clone();
        let emitter = std::thread::spawn(move || {
            while !stop_t.load(std::sync::atomic::Ordering::Acquire) {
                sink_t.emit(&TuiInteractionPayload {
                    kind: "waiting",
                    tab_id: "pane-race".into(),
                    agent_id: "codex".into(),
                    excerpt: "race".into(),
                    status: None,
                    options: vec![],
                });
            }
        });

        std::thread::sleep(Duration::from_millis(10));
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Observe;
        save_peer_access(race_dir.path(), &cfg).unwrap();
        race_sink.reconcile_access();

        std::thread::sleep(Duration::from_millis(15));
        stop.store(true, std::sync::atomic::Ordering::Release);
        emitter.join().unwrap();

        let after_mode = race_sink
            .exposed
            .lock()
            .entries
            .get(&(peer_a.to_owned(), "pane-race".to_owned()))
            .map(|e| e.access_mode);
        assert_eq!(after_mode, Some(PeerAccessMode::Observe));

        let before_settle_check = cap_sender.snapshot().len();
        race_sink.reconcile_access();
        assert_eq!(
            cap_sender.snapshot().len(),
            before_settle_check,
            "exposed 未被旧 Control 倒灌覆盖时，二次 reconcile_access 不应补发重复降级"
        );
    }

    #[test]
    fn replay_to_peer_with_check_aborts_without_mutation_when_invalidated() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let initial_cfg = PeerAccessConfig {
            version: 2,
            enabled: false,
            devices: BTreeMap::new(),
        };
        save_peer_access(dir.path(), &initial_cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_idle_registry_entry(&registry, "pane-1", "codex", "10:1");
        setup_idle_registry_entry(&registry, "pane-2", "codex", "20:1");

        let sender = Arc::new(CaptureSender::default());
        let valid_flag = Arc::new(AtomicBool::new(false));
        let observer_calls = Arc::new(AtomicUsize::new(0));
        let valid_for_obs = valid_flag.clone();
        let obs_calls_clone = observer_calls.clone();
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            peer_self.into(),
            registry,
            dir.path().to_path_buf(),
        )
        .with_state_projection_observer(Arc::new(move || {
            obs_calls_clone.fetch_add(1, AtomicOrdering::SeqCst);
            // 模拟在首次读盘之后、写入 exposed 之前失效
            valid_for_obs.store(false, AtomicOrdering::SeqCst);
            vec![sample_state_projection("pane-1", "codex", "10:1")]
        }));

        // 把磁盘 peers.json 改成 enabled=true，验证入口 still_valid=false 时连读盘也不触发
        let mut enabled_cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        enabled_cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &enabled_cfg).unwrap();

        let vf1 = valid_flag.clone();
        sink.replay_to_peer_with_check(peer_a, Arc::new(move || vf1.load(AtomicOrdering::Acquire)));
        assert!(
            !sink.access_cache.read().cfg.enabled,
            "入口 still_valid=false 时不得触发读盘刷新 access_cache"
        );
        assert!(sink.exposed.lock().entries.is_empty());
        assert!(sender.snapshot().is_empty());
        assert_eq!(observer_calls.load(AtomicOrdering::SeqCst), 0);

        // 2) 入口为 true，但在首次读盘之后 / state_observer 阶段翻转为 false：不得变更 exposed，零发帧
        valid_flag.store(true, AtomicOrdering::SeqCst);
        let vf2 = valid_flag.clone();
        sink.replay_to_peer_with_check(peer_a, Arc::new(move || vf2.load(AtomicOrdering::Acquire)));
        assert_eq!(observer_calls.load(AtomicOrdering::SeqCst), 1);
        assert!(
            sink.exposed.lock().entries.is_empty(),
            "读盘后失效不得写入 exposed"
        );
        assert!(sender.snapshot().is_empty(), "读盘后失效不得发送任何帧");

        // 3) 二次读盘后 / 写入 exposed 前（按调用次数模拟）翻转为 false：同样零变更零发帧
        let checks = Arc::new(AtomicUsize::new(0));
        let checks_c = checks.clone();
        // replay_to_peer_with_check 在入口(0)、首轮读盘后(1)、authorized 后(2)、
        // observer 循环(3,4)、outbound 后(5)、exposed 锁内(6) 校验；
        // 让第 6 次（进入 exposed 变更前）返回 false
        let sink_plain = PeerAgentSink::new(
            sender.clone(),
            PeerRegistry::new(),
            peer_self.into(),
            new_agent_state_registry(),
            dir.path().to_path_buf(),
        );
        sink_plain.peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        setup_idle_registry_entry(&sink_plain.registry, "pane-a", "codex", "30:1");
        setup_idle_registry_entry(&sink_plain.registry, "pane-b", "codex", "31:1");
        sink_plain.replay_to_peer_with_check(
            peer_a,
            Arc::new(move || checks_c.fetch_add(1, AtomicOrdering::SeqCst) < 6),
        );
        assert!(
            checks.load(AtomicOrdering::SeqCst) >= 7,
            "应执行至 exposed 锁内前置复验站点"
        );
        assert!(
            sink_plain.exposed.lock().entries.is_empty(),
            "locked exposed 校验失败不得写入 exposed"
        );
        assert!(sender.snapshot().is_empty(), "不得发送任何帧");

        // 4) 同步 pre-send guard（经 CaptureSender 默认 send_to_checked_for_pane）在第 1 帧写前拒收，
        //    后续第 2 帧在 per-frame 检查点提前中止且不进入 exposed
        let fc = Arc::new(AtomicUsize::new(0));
        let fc_c = fc.clone();
        // 放行前 9 次校验（到达第 1 帧 combined_guard），第 1 帧 combined_guard 与第 2 帧循环检查均返回 false
        let sink_pre = PeerAgentSink::new(
            sender.clone(),
            PeerRegistry::new(),
            peer_self.into(),
            new_agent_state_registry(),
            dir.path().to_path_buf(),
        );
        sink_pre.peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        setup_idle_registry_entry(&sink_pre.registry, "pane-c", "codex", "32:1");
        setup_idle_registry_entry(&sink_pre.registry, "pane-d", "codex", "33:1");
        let pre_ok = sink_pre.replay_to_peer_with_check(
            peer_a,
            Arc::new(move || fc_c.fetch_add(1, AtomicOrdering::SeqCst) < 9),
        );
        assert!(pre_ok, "因 !still_valid() 中止应返回 true");
        let frame_checks = fc.load(AtomicOrdering::SeqCst);
        assert!(frame_checks >= 10);
        assert!(
            sink_pre.exposed.lock().entries.is_empty(),
            "第 1 帧写前拒收且第 2 帧在 per-frame 校验处中止，exposed 必须保持全空"
        );
        assert!(
            sender.snapshot().is_empty(),
            "pre-send guard 返回 false 时不得发送任何帧"
        );

        // 5) 顺序无关的逐项中止：第 1 帧发送成功后立即将 still_valid 翻转为 false，
        //    读取实际发出的 pane_id，验证 exposed 仅包含该已发 pane_id 且不含另一 pane。
        struct FlipAfterFirstSender {
            sent: Mutex<Vec<(String, PeerFrameV2)>>,
            valid: Arc<AtomicBool>,
        }

        impl PeerSender for FlipAfterFirstSender {
            fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
                self.sent.lock().push((target_device_id.to_owned(), frame));
                self.valid.store(false, AtomicOrdering::SeqCst);
            }
        }

        let per_item_valid = Arc::new(AtomicBool::new(true));
        let per_item_sender = Arc::new(FlipAfterFirstSender {
            sent: Mutex::new(Vec::new()),
            valid: per_item_valid.clone(),
        });
        let sink_item = PeerAgentSink::new(
            per_item_sender.clone(),
            PeerRegistry::new(),
            peer_self.into(),
            new_agent_state_registry(),
            dir.path().to_path_buf(),
        );
        sink_item.peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        setup_idle_registry_entry(&sink_item.registry, "pane-c", "codex", "32:1");
        setup_idle_registry_entry(&sink_item.registry, "pane-d", "codex", "33:1");
        let vf_item = per_item_valid.clone();
        assert!(sink_item.replay_to_peer_with_check(
            peer_a,
            Arc::new(move || vf_item.load(AtomicOrdering::Acquire)),
        ));
        let emitted = per_item_sender.sent.lock().clone();
        assert_eq!(emitted.len(), 1, "第 1 帧发出后失效，第 2 帧必须中止");
        let emitted_pane = match &emitted[0].1 {
            PeerFrameV2::AgentEvent(ev) => ev.pane_id.clone(),
            other => panic!("期望 AgentEvent, got {other:?}"),
        };
        assert!(emitted_pane == "pane-c" || emitted_pane == "pane-d");
        let other_pane = if emitted_pane == "pane-c" {
            "pane-d"
        } else {
            "pane-c"
        };
        let exposed = sink_item.exposed.lock();
        assert_eq!(exposed.entries.len(), 1);
        assert!(exposed
            .entries
            .contains_key(&(peer_a.to_owned(), emitted_pane)));
        assert!(!exposed
            .entries
            .contains_key(&(peer_a.to_owned(), other_pane.to_owned())));
    }

    #[test]
    fn backpressure_prevents_exposed_mutation_and_allows_recovery_across_replay_reconcile_and_emit()
    {
        use std::collections::VecDeque as StdVecDeque;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        struct ControllableSender {
            sent: Mutex<Vec<(String, PeerFrameV2)>>,
            reject_all: AtomicBool,
            scripted: Mutex<StdVecDeque<Result<(), String>>>,
        }

        impl ControllableSender {
            fn new(reject_all: bool) -> Arc<Self> {
                Arc::new(Self {
                    sent: Mutex::new(Vec::new()),
                    reject_all: AtomicBool::new(reject_all),
                    scripted: Mutex::new(StdVecDeque::new()),
                })
            }

            fn next_outcome(&self) -> Result<(), String> {
                if let Some(res) = self.scripted.lock().pop_front() {
                    return res;
                }
                if self.reject_all.load(AtomicOrdering::Acquire) {
                    Err("queue_full".into())
                } else {
                    Ok(())
                }
            }
        }

        impl PeerSender for ControllableSender {
            fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
                self.sent.lock().push((target_device_id.to_owned(), frame));
            }

            fn try_send_to(
                &self,
                target_device_id: &str,
                frame: PeerFrameV2,
            ) -> Result<(), String> {
                self.next_outcome()?;
                self.sent.lock().push((target_device_id.to_owned(), frame));
                Ok(())
            }

            fn send_to_checked(
                &self,
                target_device_id: &str,
                frame: PeerFrameV2,
                guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
            ) -> Result<(), String> {
                if let Some(ref g) = guard {
                    if !g() {
                        return Err("pre_send_guard_rejected".into());
                    }
                }
                self.try_send_to(target_device_id, frame)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_idle_registry_entry(&registry, "pane-bp", "codex", "40:1");

        let sender = ControllableSender::new(true);
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            peer_self.into(),
            registry.clone(),
            dir.path().to_path_buf(),
        );

        // 1) replay_to_peer_with_check 遇背压：不得写 exposed、返回 false；恢复后成功登记并发送。
        assert!(
            !sink.replay_to_peer_with_check(peer_a, Arc::new(|| true)),
            "活跃期遇背压拒收必须返回 false"
        );
        assert!(sink.exposed.lock().entries.is_empty());
        assert!(sender.sent.lock().is_empty());

        sender.reject_all.store(false, AtomicOrdering::Release);
        assert!(sink.replay_to_peer_with_check(peer_a, Arc::new(|| true)));
        assert_eq!(sender.sent.lock().len(), 1);
        assert_eq!(
            sink.exposed
                .lock()
                .entries
                .get(&(peer_a.to_owned(), "pane-bp".to_owned()))
                .map(|e| e.access_mode),
            Some(PeerAccessMode::Control)
        );

        // 1b) reconcile_access Off -> Control 遇背压：不得登记 exposed；恢复后补发并登记。
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Off;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();
        assert!(sink.exposed.lock().entries.is_empty());

        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Control;
        save_peer_access(dir.path(), &cfg).unwrap();
        sender.reject_all.store(true, AtomicOrdering::Release);
        sink.reconcile_access();
        assert!(sink.exposed.lock().entries.is_empty());
        assert_eq!(sender.sent.lock().len(), 2);

        sender.reject_all.store(false, AtomicOrdering::Release);
        sink.reconcile_access();
        assert_eq!(sender.sent.lock().len(), 3);
        assert_eq!(
            sink.exposed
                .lock()
                .entries
                .get(&(peer_a.to_owned(), "pane-bp".to_owned()))
                .map(|e| e.access_mode),
            Some(PeerAccessMode::Control)
        );

        // 2) reconcile_access Control -> Observe 遇背压：exposed 保持 Control；恢复后重试并更新为 Observe。
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Observe;
        save_peer_access(dir.path(), &cfg).unwrap();
        sender.reject_all.store(true, AtomicOrdering::Release);
        sink.reconcile_access();
        assert_eq!(sender.sent.lock().len(), 3);
        assert_eq!(
            sink.exposed
                .lock()
                .entries
                .get(&(peer_a.to_owned(), "pane-bp".to_owned()))
                .map(|e| e.access_mode),
            Some(PeerAccessMode::Control)
        );

        sender.reject_all.store(false, AtomicOrdering::Release);
        sink.reconcile_access();
        assert_eq!(sender.sent.lock().len(), 4);
        assert!(matches!(
            &sender.sent.lock()[3].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.event_kind == PeerAgentEventKind::StatusUpdate
                    && ev.access_mode == PeerAccessMode::Observe
        ));
        assert_eq!(
            sink.exposed
                .lock()
                .entries
                .get(&(peer_a.to_owned(), "pane-bp".to_owned()))
                .map(|e| e.access_mode),
            Some(PeerAccessMode::Observe)
        );

        // 3) reconcile_access 撤权发送 Exited 遇背压：保留 exposed 条目；恢复后重试 Exited 并摘除。
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Off;
        save_peer_access(dir.path(), &cfg).unwrap();
        sender.reject_all.store(true, AtomicOrdering::Release);
        sink.reconcile_access();
        assert_eq!(sender.sent.lock().len(), 4);
        assert!(sink
            .exposed
            .lock()
            .entries
            .contains_key(&(peer_a.to_owned(), "pane-bp".to_owned())));

        sender.reject_all.store(false, AtomicOrdering::Release);
        sink.reconcile_access();
        assert_eq!(sender.sent.lock().len(), 5);
        assert!(matches!(
            &sender.sent.lock()[4].1,
            PeerFrameV2::AgentEvent(ev) if ev.event_kind == PeerAgentEventKind::Exited
        ));
        assert!(sink.exposed.lock().entries.is_empty());

        // 4) send_authorized_event (need_appeared)：
        //    (a) Appeared 失败 -> 不发 follow-up 且不登记 exposed；
        //    (b) Appeared 成功但 follow-up 失败 -> 必须立即登记 exposed，确保后续撤权/退出必发 Exited。
        registry.lock().remove("pane-bp");
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Control;
        save_peer_access(dir.path(), &cfg).unwrap();
        let _ = sink.refresh_access_cache();
        setup_registry_entry(&registry, "pane-bp-2", "codex", "41:1");

        sender.scripted.lock().push_back(Err("queue_full".into()));
        sink.emit(&TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-bp-2".into(),
            agent_id: "codex".into(),
            excerpt: "need".into(),
            status: None,
            options: vec![],
        });
        assert_eq!(
            sender.sent.lock().len(),
            5,
            "Appeared 失败时不得发送后续 Waiting 帧"
        );
        assert!(sink.exposed.lock().entries.is_empty());

        sender.scripted.lock().push_back(Ok(()));
        sender.scripted.lock().push_back(Err("queue_full".into()));
        sink.emit(&TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-bp-2".into(),
            agent_id: "codex".into(),
            excerpt: "need".into(),
            status: None,
            options: vec![],
        });
        assert_eq!(sender.sent.lock().len(), 6);
        assert!(matches!(
            &sender.sent.lock()[5].1,
            PeerFrameV2::AgentEvent(ev) if ev.event_kind == PeerAgentEventKind::Appeared
        ));
        assert!(
            sink.exposed
                .lock()
                .entries
                .contains_key(&(peer_a.to_owned(), "pane-bp-2".to_owned())),
            "Appeared 已发出后即便 follow-up 失败也必须立即登记 exposed，避免撤权漏发 Exited"
        );

        // 随后撤权：必须基于已登记的 exposed 发出 Exited 并摘除条目。
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Off;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();
        assert_eq!(sender.sent.lock().len(), 7);
        assert!(matches!(
            &sender.sent.lock()[6].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-bp-2" && ev.event_kind == PeerAgentEventKind::Exited
        ));
        assert!(sink.exposed.lock().entries.is_empty());
    }

    #[test]
    fn same_mode_events_recover_after_backpressure_failed_mode_change_or_exited_revoke() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        struct GuardAwareSender {
            sent: Mutex<Vec<(String, PeerFrameV2)>>,
            reject_all: AtomicBool,
            guard_rejections: AtomicU64,
        }

        impl GuardAwareSender {
            fn new() -> Arc<Self> {
                Arc::new(Self {
                    sent: Mutex::new(Vec::new()),
                    reject_all: AtomicBool::new(false),
                    guard_rejections: AtomicU64::new(0),
                })
            }
        }

        impl PeerSender for GuardAwareSender {
            fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
                self.sent.lock().push((target_device_id.to_owned(), frame));
            }

            fn try_send_to(
                &self,
                target_device_id: &str,
                frame: PeerFrameV2,
            ) -> Result<(), String> {
                if self.reject_all.load(AtomicOrdering::Acquire) {
                    return Err("queue_full".into());
                }
                self.sent.lock().push((target_device_id.to_owned(), frame));
                Ok(())
            }

            fn send_to_checked(
                &self,
                target_device_id: &str,
                frame: PeerFrameV2,
                guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
            ) -> Result<(), String> {
                if let Some(ref g) = guard {
                    if !g() {
                        self.guard_rejections.fetch_add(1, AtomicOrdering::Relaxed);
                        return Err("pre_send_guard_rejected".into());
                    }
                }
                self.try_send_to(target_device_id, frame)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_idle_registry_entry(&registry, "pane-rec", "codex", "50:1");

        let sender = GuardAwareSender::new();
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            peer_self.into(),
            registry,
            dir.path().to_path_buf(),
        );

        // 0) 初始上线重放，pane-rec 以 Control 登记，fence == expected_epoch == 1。
        assert!(sink.replay_to_peer_with_check(peer_a, Arc::new(|| true)));
        assert_eq!(sender.sent.lock().len(), 1);
        let epoch_0 = sink
            .exposed
            .lock()
            .entries
            .get(&(peer_a.to_owned(), "pane-rec".to_owned()))
            .unwrap()
            .expected_epoch;

        // 1) Control -> Observe 遇背压失败：bump_fence 使实际 fence > expected_epoch，而 entry 仍保留 Control。
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Observe;
        save_peer_access(dir.path(), &cfg).unwrap();
        sender.reject_all.store(true, AtomicOrdering::Release);
        sink.reconcile_access();
        assert_eq!(sender.sent.lock().len(), 1);
        {
            let exposed = sink.exposed.lock();
            let entry = exposed
                .entries
                .get(&(peer_a.to_owned(), "pane-rec".to_owned()))
                .unwrap();
            assert_eq!(entry.access_mode, PeerAccessMode::Control);
            assert_eq!(entry.expected_epoch, epoch_0);
            assert!(entry.fence.load(AtomicOrdering::Acquire) > epoch_0);
        }

        // 策略改回 Control；若恢复期间仍遇背压，exposed 不得变更且 guard 不误拒；队列恢复后同模式事件正常发出。
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Control;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.emit(&TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-rec".into(),
            agent_id: "codex".into(),
            excerpt: "still-full".into(),
            status: None,
            options: vec![],
        });
        assert_eq!(sender.guard_rejections.load(AtomicOrdering::Acquire), 0);
        assert_eq!(
            sink.exposed
                .lock()
                .entries
                .get(&(peer_a.to_owned(), "pane-rec".to_owned()))
                .unwrap()
                .expected_epoch,
            epoch_0
        );

        sender.reject_all.store(false, AtomicOrdering::Release);
        sink.emit(&TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-rec".into(),
            agent_id: "codex".into(),
            excerpt: "recovered-control-1".into(),
            status: None,
            options: vec![],
        });
        assert_eq!(sender.guard_rejections.load(AtomicOrdering::Acquire), 0);
        assert_eq!(sender.sent.lock().len(), 2);
        assert!(matches!(
            &sender.sent.lock()[1].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-rec"
                    && ev.event_kind == PeerAgentEventKind::Waiting
                    && ev.access_mode == PeerAccessMode::Control
                    && ev.excerpt.as_deref() == Some("recovered-control-1")
        ));
        let epoch_1 = {
            let exposed = sink.exposed.lock();
            let entry = exposed
                .entries
                .get(&(peer_a.to_owned(), "pane-rec".to_owned()))
                .unwrap();
            assert_eq!(
                entry.fence.load(AtomicOrdering::Acquire),
                entry.expected_epoch
            );
            assert!(entry.expected_epoch > epoch_0);
            entry.expected_epoch
        };

        // 2) Control -> Off 发送 Exited 遇背压失败：bump_fence 后 entry 仍保留 Control；
        //    立即切回 Control 后，后续同模式 live 事件与 replay 均不得被旧 expected_epoch 永久黑洞。
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Off;
        save_peer_access(dir.path(), &cfg).unwrap();
        sender.reject_all.store(true, AtomicOrdering::Release);
        sink.reconcile_access();
        assert_eq!(sender.sent.lock().len(), 2);
        {
            let exposed = sink.exposed.lock();
            let entry = exposed
                .entries
                .get(&(peer_a.to_owned(), "pane-rec".to_owned()))
                .unwrap();
            assert_eq!(entry.access_mode, PeerAccessMode::Control);
            assert_eq!(entry.expected_epoch, epoch_1);
            assert!(entry.fence.load(AtomicOrdering::Acquire) > epoch_1);
        }

        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Control;
        save_peer_access(dir.path(), &cfg).unwrap();
        sender.reject_all.store(false, AtomicOrdering::Release);
        sink.emit(&TuiInteractionPayload {
            kind: "busy",
            tab_id: "pane-rec".into(),
            agent_id: "codex".into(),
            excerpt: "recovered-control-2".into(),
            status: None,
            options: vec![],
        });
        assert!(sink.replay_to_peer_with_check(peer_a, Arc::new(|| true)));
        assert_eq!(sender.guard_rejections.load(AtomicOrdering::Acquire), 0);
        assert_eq!(sender.sent.lock().len(), 4);
        assert!(matches!(
            &sender.sent.lock()[2].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-rec"
                    && ev.event_kind == PeerAgentEventKind::Busy
                    && ev.access_mode == PeerAccessMode::Control
                    && ev.excerpt.as_deref() == Some("recovered-control-2")
        ));
        assert!(matches!(
            &sender.sent.lock()[3].1,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-rec"
                    && ev.event_kind == PeerAgentEventKind::Idle
                    && ev.access_mode == PeerAccessMode::Control
        ));
        let exposed = sink.exposed.lock();
        let entry = exposed
            .entries
            .get(&(peer_a.to_owned(), "pane-rec".to_owned()))
            .unwrap();
        assert_eq!(
            entry.fence.load(AtomicOrdering::Acquire),
            entry.expected_epoch
        );
        assert!(entry.expected_epoch > epoch_1);
    }

    #[tokio::test]
    async fn replay_to_peer_with_check_pre_send_guard_blocks_queued_emission_when_invalidated() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use tokio::sync::watch;

        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let relay = MockRelay::start().await;
        let (gate_tx, gate_rx) = watch::channel(false);
        let provider: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok("ticket-replay-guard".to_string())
            })
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (transport, handle) = RelayTransport::start(
            RelayTransportConfig::new(
                relay.url().to_string(),
                "dev-self".into(),
                "Self".into(),
                "3.3.6".into(),
                provider,
            ),
            shutdown_rx,
        );
        let sender = Arc::new(RelayPeerSender::new(Arc::new(transport)));

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "Peer A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_idle_registry_entry(&registry, "pane-replay-1", "codex", "70:1");

        let sink = PeerAgentSink::new(
            sender,
            peers,
            "dev-self".into(),
            registry,
            dir.path().to_path_buf(),
        );
        let still_valid = Arc::new(AtomicBool::new(true));
        let check_flag = still_valid.clone();
        sink.replay_to_peer_with_check(
            peer_a,
            Arc::new(move || check_flag.load(AtomicOrdering::Acquire)),
        );

        // 在出队写 socket 前置为 false：pre-send guard 必须拦住已入队的重放帧，零出站
        still_valid.store(false, AtomicOrdering::Release);
        gate_tx.send(true).unwrap();
        relay
            .wait_event(|e| matches!(e, MockEvent::Hello(..)))
            .await;
        relay.expect_no_event(Duration::from_millis(150)).await;

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("supervisor 收敛超时")
            .expect("supervisor panic");
    }

    #[tokio::test]
    async fn peer_agent_sink_pre_send_guard_blocks_after_unrefreshed_save_and_cross_process_revocation(
    ) {
        use tokio::sync::watch;

        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let relay = MockRelay::start().await;
        let (gate_tx, gate_rx) = watch::channel(false);
        let provider: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok("ticket-xproc-guard".to_string())
            })
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (transport, handle) = RelayTransport::start(
            RelayTransportConfig::new(
                relay.url().to_string(),
                "dev-self".into(),
                "Self".into(),
                "3.3.6".into(),
                provider,
            ),
            shutdown_rx,
        );
        let sender = Arc::new(RelayPeerSender::new(Arc::new(transport)));

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "Peer A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_registry_entry(&registry, "pane-xproc", "codex", "61:1");

        let sink = PeerAgentSink::new(
            sender,
            peers,
            "dev-self".into(),
            registry,
            dir.path().to_path_buf(),
        );
        sink.emit(&TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-xproc".into(),
            agent_id: "codex".into(),
            excerpt: "MUST_BLOCK_WITHOUT_REFRESH".into(),
            status: None,
            options: vec![],
        });

        // 1) 不调用 refresh_access_cache() 或 reconcile_access()，直接执行 save_peer_access 撤销权限：
        //    PeerAccessStamp 立即失效，writer loop 发送前守卫拦住全部已入队帧。
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Off;
        save_peer_access(dir.path(), &cfg).unwrap();

        gate_tx.send(true).unwrap();
        relay
            .wait_event(|e| matches!(e, MockEvent::Hello(..)))
            .await;
        relay.expect_no_event(Duration::from_millis(150)).await;

        // 2) 再模拟纯跨进程落盘（不走本进程 save_peer_access，不推进本进程 AtomicU64）：
        //    恢复授权并刷新缓存后，直接模拟另一进程覆写 peers.rev + peers.json，
        //    待发帧的 guard 同样在无锁路径下立即拦截。
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Control;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.refresh_access_cache();

        let (gate_tx2, gate_rx2) = watch::channel(false);
        let provider2: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx2.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok("ticket-xproc-guard-2".to_string())
            })
        });
        let (shutdown_tx2, shutdown_rx2) = watch::channel(false);
        let relay2 = MockRelay::start().await;
        let (transport2, handle2) = RelayTransport::start(
            RelayTransportConfig::new(
                relay2.url().to_string(),
                "dev-self".into(),
                "Self".into(),
                "3.3.6".into(),
                provider2,
            ),
            shutdown_rx2,
        );
        let sender2 = Arc::new(RelayPeerSender::new(Arc::new(transport2)));
        let peers2 = PeerRegistry::new();
        peers2.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let reg2 = new_agent_state_registry();
        setup_registry_entry(&reg2, "pane-xproc-2", "codex", "62:1");
        let sink2 = PeerAgentSink::new(
            sender2,
            peers2,
            "dev-self".into(),
            reg2,
            dir.path().to_path_buf(),
        );
        sink2.emit(&TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-xproc-2".into(),
            agent_id: "codex".into(),
            excerpt: "MUST_BLOCK_ON_CROSS_PROC_DISK_REV".into(),
            status: None,
            options: vec![],
        });
        // 模拟另一进程更新磁盘 peers.rev（跳过当前进程 AtomicU64）：
        std::fs::write(dir.path().join("peers.rev"), b"999").unwrap();
        gate_tx2.send(true).unwrap();
        relay2
            .wait_event(|e| matches!(e, MockEvent::Hello(..)))
            .await;
        relay2.expect_no_event(Duration::from_millis(150)).await;

        shutdown_tx.send(true).unwrap();
        shutdown_tx2.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("supervisor 1 收敛超时")
            .expect("supervisor 1 panic");
        tokio::time::timeout(Duration::from_secs(5), handle2)
            .await
            .expect("supervisor 2 收敛超时")
            .expect("supervisor 2 panic");
    }

    #[tokio::test]
    async fn relay_peer_sender_send_to_checked_acked_resolves_guard_reject_and_wire_ok() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use tokio::sync::watch;

        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let relay = MockRelay::start().await;
        let (gate_tx, gate_rx) = watch::channel(false);
        let provider: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok("ticket-checked-acked".to_string())
            })
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (transport, handle) = RelayTransport::start(
            RelayTransportConfig::new(
                relay.url().to_string(),
                "dev-self".into(),
                "Self".into(),
                "3.3.6".into(),
                provider,
            ),
            shutdown_rx,
        );
        let sender = RelayPeerSender::new(Arc::new(transport));

        let frame_blocked = PeerFrameV2::AgentEvent(PeerAgentEventV2 {
            pane_id: "pane-blk".into(),
            agent_id: "codex".into(),
            generation: "1:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            instance_number: None,
            excerpt: Some("secret".into()),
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
        let frame_ok = PeerFrameV2::AgentEvent(PeerAgentEventV2 {
            pane_id: "pane-ok".into(),
            agent_id: "codex".into(),
            generation: "2:1".into(),
            event_kind: PeerAgentEventKind::Waiting,
            access_mode: PeerAccessMode::Control,
            instance_number: None,
            excerpt: Some("deliver".into()),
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

        // 1) 入队即 guard=false -> 立即 Err
        assert!(sender
            .send_to_checked_acked("dev-a", frame_blocked.clone(), Some(Arc::new(|| false)))
            .is_err());

        // 2) 入队时 guard=true，放行连接前翻为 false -> ack 收口 pre_send_guard_rejected 且零写出
        let allow_blocked = Arc::new(AtomicBool::new(true));
        let ab = allow_blocked.clone();
        let ack_blocked = sender
            .send_to_checked_acked(
                "dev-a",
                frame_blocked,
                Some(Arc::new(move || ab.load(AtomicOrdering::Acquire))),
            )
            .unwrap()
            .expect("RelayPeerSender 必须返回 Some(PeerSendAck)");
        let ack_ok = sender
            .send_to_checked_acked("dev-a", frame_ok, Some(Arc::new(|| true)))
            .unwrap()
            .expect("RelayPeerSender 必须返回 Some(PeerSendAck)");

        allow_blocked.store(false, AtomicOrdering::Release);
        gate_tx.send(true).unwrap();
        relay
            .wait_event(|e| matches!(e, MockEvent::Hello(..)))
            .await;

        assert_eq!(
            ack_blocked.await.unwrap(),
            Err("pre_send_guard_rejected".into())
        );
        assert_eq!(ack_ok.await.unwrap(), Ok(()));
        match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
            MockEvent::App(_, f) => match decode_peer_envelope(&f.payload) {
                PeerDecodeOutcome::Valid(env) => assert!(matches!(
                    env.frame,
                    PeerFrameV2::AgentEvent(ev) if ev.pane_id == "pane-ok"
                )),
                other => panic!("unexpected envelope: {other:?}"),
            },
            other => panic!("{other:?}"),
        }
        relay.expect_no_event(Duration::from_millis(120)).await;

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("supervisor 收敛超时")
            .expect("supervisor panic");
    }

    #[tokio::test]
    async fn reconcile_access_permission_downgrade_survives_p2_telemetry_saturation() {
        use tokio::sync::watch;

        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let relay = MockRelay::start().await;
        let (gate_tx, gate_rx) = watch::channel(false);
        let provider: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok("ticket-perm-p1".to_string())
            })
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut tcfg = RelayTransportConfig::new(
            relay.url().to_string(),
            "dev-self".into(),
            "Self".into(),
            "3.3.6".into(),
            provider,
        );
        // 极小队列：先用 P2 遥测填满，再触发 Control -> Observe 降级 StatusUpdate。
        tcfg.outbound_capacity = 2;
        let (transport, handle) = RelayTransport::start(tcfg, shutdown_rx);
        let sender = Arc::new(RelayPeerSender::new(Arc::new(transport)));

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "Peer A".into(),
                mode: PeerAccessMode::Control,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        setup_registry_entry(&registry, "pane-perm", "codex", "90:1");
        setup_registry_entry(&registry, "pane-noise-1", "codex", "91:1");
        setup_registry_entry(&registry, "pane-noise-2", "codex", "92:1");

        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            "dev-self".into(),
            registry,
            dir.path().to_path_buf(),
        );
        // 用 Appeared 先建立 pane-perm 暴露记录（清理掉排队帧后，用 2 条 P2 Busy 塞满容量 2）。
        sink.emit(&TuiInteractionPayload {
            kind: "agent_appeared",
            tab_id: "pane-perm".into(),
            agent_id: "codex".into(),
            excerpt: "init".into(),
            status: None,
            options: vec![],
        });
        sender.purge_queued_for(peer_a, Some("pane-perm"));

        // 塞入 2 条其他 pane 的 P2 Busy 占满队列容量 2。
        for (pane, gen) in [("pane-noise-1", "91:1"), ("pane-noise-2", "92:1")] {
            sender
                .try_send_to(
                    peer_a,
                    PeerFrameV2::AgentEvent(PeerAgentEventV2 {
                        pane_id: pane.into(),
                        agent_id: "codex".into(),
                        generation: gen.into(),
                        event_kind: PeerAgentEventKind::Busy,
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
                    }),
                )
                .unwrap();
        }

        // Control -> Observe 降级：force_non_droppable=true 必须挤掉最旧 P2 并优先在 P1 出站！
        cfg.devices.get_mut(peer_a).unwrap().mode = PeerAccessMode::Observe;
        save_peer_access(dir.path(), &cfg).unwrap();
        sink.reconcile_access();

        gate_tx.send(true).unwrap();
        relay
            .wait_event(|e| matches!(e, MockEvent::Hello(..)))
            .await;

        let first = match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
            MockEvent::App(_, f) => match decode_peer_envelope(&f.payload) {
                PeerDecodeOutcome::Valid(env) => env.frame,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        };
        assert!(matches!(
            first,
            PeerFrameV2::AgentEvent(ev)
                if ev.pane_id == "pane-perm"
                    && ev.event_kind == PeerAgentEventKind::StatusUpdate
                    && ev.access_mode == PeerAccessMode::Observe
        ));

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("supervisor 收敛超时")
            .expect("supervisor panic");
    }

    #[test]
    fn ensure_exposed_capacity_retains_oldest_and_aborts_new_frame_when_exited_fails() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        struct FailExitedSender {
            sent: Mutex<Vec<(String, PeerFrameV2)>>,
            fail_exited: AtomicBool,
        }

        impl PeerSender for FailExitedSender {
            fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
                self.sent.lock().push((target_device_id.to_owned(), frame));
            }

            fn try_send_to(
                &self,
                target_device_id: &str,
                frame: PeerFrameV2,
            ) -> Result<(), String> {
                if self.fail_exited.load(AtomicOrdering::Acquire)
                    && matches!(
                        &frame,
                        PeerFrameV2::AgentEvent(ev) if ev.event_kind == PeerAgentEventKind::Exited
                    )
                {
                    return Err("queue_full".into());
                }
                self.sent.lock().push((target_device_id.to_owned(), frame));
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: [(
                peer_a.into(),
                PeerDevicePolicy {
                    device_name: "A".into(),
                    mode: PeerAccessMode::Control,
                    agents: vec!["codex".into()],
                },
            )]
            .into(),
        };
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        let registry = new_agent_state_registry();
        for i in 0..PROJECTION_LIMIT {
            setup_idle_registry_entry(
                &registry,
                &format!("pane-{i:04}"),
                "codex",
                &format!("{i}:1"),
            );
        }

        let sender = Arc::new(FailExitedSender {
            sent: Mutex::new(Vec::new()),
            fail_exited: AtomicBool::new(false),
        });
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers,
            "dev-self".into(),
            registry.clone(),
            dir.path().to_path_buf(),
        );
        assert!(sink.replay_to_peer_with_check(peer_a, Arc::new(|| true)));
        assert_eq!(sink.exposed.lock().entries.len(), PROJECTION_LIMIT);

        // 新增第 PROJECTION_LIMIT + 1 个面板，同时注入 Exited 发送失败：
        // - pane-0000（最旧）必须保留在 exposed，绝不丢失可撤权追踪；
        // - 新面板 pane-extra 绝不能发出，且 replay_to_peer_with_check 返回 false！
        setup_idle_registry_entry(&registry, "pane-extra", "codex", "9999:1");
        sender.fail_exited.store(true, AtomicOrdering::Release);
        let before_emit_len = sender.sent.lock().len();
        sink.emit(&TuiInteractionPayload {
            kind: "waiting",
            tab_id: "pane-extra".into(),
            agent_id: "codex".into(),
            excerpt: "must-abort".into(),
            status: None,
            options: vec![],
        });
        assert_eq!(
            sender.sent.lock().len(),
            before_emit_len,
            "预驱逐 Exited 失败时不得发出新面板帧"
        );
        assert!(sink
            .exposed
            .lock()
            .entries
            .contains_key(&(peer_a.to_owned(), "pane-0000".to_owned())));
        assert!(!sink
            .exposed
            .lock()
            .entries
            .contains_key(&(peer_a.to_owned(), "pane-extra".to_owned())));

        assert!(
            !sink.replay_to_peer_with_check(peer_a, Arc::new(|| true)),
            "预驱逐失败时 replay_to_peer_with_check 必须返回 false"
        );
        assert!(sink
            .exposed
            .lock()
            .entries
            .contains_key(&(peer_a.to_owned(), "pane-0000".to_owned())));
        assert!(!sink
            .exposed
            .lock()
            .entries
            .contains_key(&(peer_a.to_owned(), "pane-extra".to_owned())));

        // 恢复 Exited 发送能力后，再次重放成功驱逐 pane-0000 并接纳 pane-extra。
        sender.fail_exited.store(false, AtomicOrdering::Release);
        assert!(sink.replay_to_peer_with_check(peer_a, Arc::new(|| true)));
        assert!(!sink
            .exposed
            .lock()
            .entries
            .contains_key(&(peer_a.to_owned(), "pane-0000".to_owned())));
        assert!(sink
            .exposed
            .lock()
            .entries
            .contains_key(&(peer_a.to_owned(), "pane-extra".to_owned())));
    }

    async fn start_gated_relay_transport(
        outbound_capacity: usize,
        ticket: &'static str,
    ) -> (
        MockRelay,
        Arc<RelayTransport>,
        Arc<RelayPeerSender<RelayTransport>>,
        tokio::sync::watch::Sender<bool>,
        tokio::sync::watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
    ) {
        let relay = MockRelay::start().await;
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
        let provider: TokenProvider = Arc::new(move |_force| {
            let mut rx = gate_rx.clone();
            Box::pin(async move {
                let _ = rx.wait_for(|v| *v).await;
                Ok(ticket.to_string())
            })
        });
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut tcfg = RelayTransportConfig::new(
            relay.url().to_string(),
            "dev-self".into(),
            "Self".into(),
            "3.3.6".into(),
            provider,
        );
        tcfg.outbound_capacity = outbound_capacity;
        let (transport, handle) = RelayTransport::start(tcfg, shutdown_rx);
        let transport = Arc::new(transport);
        let sender = Arc::new(RelayPeerSender::new(transport.clone()));
        (relay, transport, sender, gate_tx, shutdown_tx, handle)
    }

    async fn send_spa_p2_delta(transport: &RelayTransport, delta: &str) {
        use crate::llm::events::LlmEvent;
        use crate::remote::protocol::{AppFrame, DownPayload, EventPayload, PROTOCOL_VERSION};

        let payload = serde_json::to_value(DownPayload::Event(EventPayload {
            conversation_id: "conv-noise".into(),
            generation: 1,
            event: LlmEvent::TextDelta {
                conversation_id: "conv-noise".into(),
                message_id: "m-noise".into(),
                delta: delta.into(),
                turn_id: None,
                turn_origin: None,
                inline_optimize_attempt_id: None,
                ts: 0,
            },
        }))
        .unwrap();
        transport
            .send(AppFrame {
                v: PROTOCOL_VERSION,
                target_device_id: None,
                from_device_id: None,
                from_client_id: None,
                payload,
            })
            .await
            .unwrap();
    }

    fn p1_noise_agent_event(pane: &str, generation: &str) -> PeerFrameV2 {
        PeerFrameV2::AgentEvent(PeerAgentEventV2 {
            pane_id: pane.into(),
            agent_id: "codex".into(),
            generation: generation.into(),
            event_kind: PeerAgentEventKind::Busy,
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
        })
    }

    fn dummy_ui_status(detail: &str) -> crate::pty::interaction_watch::AgentUiStatus {
        crate::pty::interaction_watch::AgentUiStatus {
            model: Some("gpt-5".into()),
            thinking: None,
            permission: None,
            context_pct: None,
            context_detail: Some(detail.into()),
        }
    }

    async fn drain_wire_events(
        relay: &MockRelay,
        expected_count: usize,
    ) -> (Vec<PeerAgentEventV2>, Vec<String>) {
        let mut peer_events = Vec::new();
        let mut deltas = Vec::new();
        for _ in 0..expected_count {
            match relay.wait_event(|e| matches!(e, MockEvent::App(..))).await {
                MockEvent::App(_, frame) => {
                    if frame.payload.get("kind").and_then(|v| v.as_str()) == Some("peer") {
                        match decode_peer_envelope(&frame.payload) {
                            PeerDecodeOutcome::Valid(env) => match env.frame {
                                PeerFrameV2::AgentEvent(ev) => peer_events.push(ev),
                                other => panic!("期望 AgentEvent, got {other:?}"),
                            },
                            other => panic!("unexpected peer decode: {other:?}"),
                        }
                    } else if frame.payload.get("kind").and_then(|v| v.as_str()) == Some("event")
                        && frame.payload["event"]["kind"] == "text_delta"
                    {
                        deltas.push(frame.payload["event"]["delta"].as_str().unwrap().to_owned());
                    } else {
                        panic!("unexpected app payload: {:?}", frame.payload);
                    }
                }
                other => panic!("unexpected mock event: {other:?}"),
            }
        }
        relay.expect_no_event(Duration::from_millis(120)).await;
        (peer_events, deltas)
    }

    fn setup_online_peer(
        dir: &std::path::Path,
        peer_id: &str,
        cfg: &PeerAccessConfig,
    ) -> PeerRegistry {
        save_peer_access(dir, cfg).unwrap();
        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_id,
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        peers
    }

    #[tokio::test]
    async fn replay_and_reconcile_initial_exposure_use_non_droppable_p1_and_respect_buffer_full() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";

        // 1) replay_to_peer_with_check：g.p2 满载 + 后续 P2 text_delta 突发下，Idle/Busy 初始曝光落 P1 必达。
        {
            let (relay, transport, sender, gate_tx, shutdown_tx, handle) =
                start_gated_relay_transport(3, "ticket-replay-p1").await;
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = PeerAccessConfig {
                version: 2,
                enabled: true,
                devices: BTreeMap::new(),
            };
            cfg.devices.insert(
                peer_a.into(),
                PeerDevicePolicy {
                    device_name: "Peer A".into(),
                    mode: PeerAccessMode::Control,
                    agents: vec!["codex".into()],
                },
            );
            let peers = setup_online_peer(dir.path(), peer_a, &cfg);
            let registry = new_agent_state_registry();
            setup_idle_registry_entry(&registry, "pane-replay-idle", "codex", "10:1");
            setup_registry_entry(&registry, "pane-replay-busy", "codex", "11:1");
            let sink = PeerAgentSink::new(
                sender,
                peers,
                "dev-self".into(),
                registry,
                dir.path().to_path_buf(),
            );

            for d in ["d1", "d2", "d3"] {
                send_spa_p2_delta(&transport, d).await;
            }
            assert!(sink.replay_to_peer_with_check(peer_a, Arc::new(|| true)));
            assert_eq!(transport.dropped_outbound(), 2);
            for d in ["d4", "d5"] {
                send_spa_p2_delta(&transport, d).await;
            }
            assert_eq!(transport.dropped_outbound(), 4);

            gate_tx.send(true).unwrap();
            relay
                .wait_event(|e| matches!(e, MockEvent::Hello(..)))
                .await;
            let (peer_events, deltas) = drain_wire_events(&relay, 3).await;
            assert!(peer_events.iter().any(|ev| {
                ev.pane_id == "pane-replay-idle" && ev.event_kind == PeerAgentEventKind::Idle
            }));
            assert!(peer_events.iter().any(|ev| {
                ev.pane_id == "pane-replay-busy" && ev.event_kind == PeerAgentEventKind::Busy
            }));
            assert_eq!(deltas, vec!["d5"]);

            shutdown_tx.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("supervisor 收敛超时")
                .expect("supervisor panic");
        }

        // 2) reconcile_access 新增授权面板：g.p2 满载 + 后续 P2 text_delta 突发下，Idle/Busy 初始曝光落 P1 必达。
        {
            let (relay, transport, sender, gate_tx, shutdown_tx, handle) =
                start_gated_relay_transport(3, "ticket-reconcile-init-p1").await;
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = PeerAccessConfig {
                version: 2,
                enabled: true,
                devices: BTreeMap::new(),
            };
            cfg.devices.insert(
                peer_a.into(),
                PeerDevicePolicy {
                    device_name: "Peer A".into(),
                    mode: PeerAccessMode::Control,
                    agents: Vec::new(),
                },
            );
            let peers = setup_online_peer(dir.path(), peer_a, &cfg);
            let registry = new_agent_state_registry();
            setup_idle_registry_entry(&registry, "pane-rec-idle", "codex", "20:1");
            setup_registry_entry(&registry, "pane-rec-busy", "codex", "21:1");
            let sink = PeerAgentSink::new(
                sender,
                peers,
                "dev-self".into(),
                registry,
                dir.path().to_path_buf(),
            );
            assert!(sink.exposed.lock().entries.is_empty());

            for d in ["r1", "r2", "r3"] {
                send_spa_p2_delta(&transport, d).await;
            }
            cfg.devices.get_mut(peer_a).unwrap().agents = vec!["codex".into()];
            save_peer_access(dir.path(), &cfg).unwrap();
            sink.reconcile_access();
            assert_eq!(sink.exposed.lock().entries.len(), 2);
            assert_eq!(transport.dropped_outbound(), 2);
            for d in ["r4", "r5"] {
                send_spa_p2_delta(&transport, d).await;
            }
            assert_eq!(transport.dropped_outbound(), 4);

            gate_tx.send(true).unwrap();
            relay
                .wait_event(|e| matches!(e, MockEvent::Hello(..)))
                .await;
            let (peer_events, deltas) = drain_wire_events(&relay, 3).await;
            assert!(peer_events.iter().any(|ev| {
                ev.pane_id == "pane-rec-idle" && ev.event_kind == PeerAgentEventKind::Idle
            }));
            assert!(peer_events.iter().any(|ev| {
                ev.pane_id == "pane-rec-busy" && ev.event_kind == PeerAgentEventKind::Busy
            }));
            assert_eq!(deltas, vec!["r5"]);

            shutdown_tx.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("supervisor 收敛超时")
                .expect("supervisor panic");
        }

        // 3) g.p2 为空且 P1 达到容量上限时，BufferFull 不得提交 exposed，且 replay 返回 false。
        {
            let (_relay, _transport, sender, gate_tx, shutdown_tx, handle) =
                start_gated_relay_transport(2, "ticket-p1-buffer-full").await;
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = PeerAccessConfig {
                version: 2,
                enabled: true,
                devices: BTreeMap::new(),
            };
            cfg.devices.insert(
                peer_a.into(),
                PeerDevicePolicy {
                    device_name: "Peer A".into(),
                    mode: PeerAccessMode::Control,
                    agents: vec!["codex".into()],
                },
            );
            let peers = setup_online_peer(dir.path(), peer_a, &cfg);
            let registry = new_agent_state_registry();
            setup_idle_registry_entry(&registry, "pane-full", "codex", "30:1");
            let sink = PeerAgentSink::new(
                sender.clone(),
                peers,
                "dev-self".into(),
                registry,
                dir.path().to_path_buf(),
            );

            // 纯 P1 占满容量 2（g.p2 为空）。
            sender
                .send_to_checked_non_droppable_for_pane(
                    "dev-other",
                    Some("pane-fill-1"),
                    p1_noise_agent_event("pane-fill-1", "1:1"),
                    None,
                )
                .unwrap();
            sender
                .send_to_checked_non_droppable_for_pane(
                    "dev-other",
                    Some("pane-fill-2"),
                    p1_noise_agent_event("pane-fill-2", "2:1"),
                    None,
                )
                .unwrap();

            assert!(
                !sink.replay_to_peer_with_check(peer_a, Arc::new(|| true)),
                "g.p2 为空且 P1 满容时 replay 必须返回 false"
            );
            assert!(
                sink.exposed.lock().entries.is_empty(),
                "BufferFull 时 replay 不得提前 commit exposed"
            );

            sink.reconcile_access();
            assert!(
                sink.exposed.lock().entries.is_empty(),
                "BufferFull 时 reconcile_access 不得提前 commit exposed"
            );

            let _ = gate_tx.send(true);
            shutdown_tx.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("supervisor 收敛超时")
                .expect("supervisor panic");
        }
    }

    #[tokio::test]
    async fn send_authorized_event_mode_transition_and_need_appeared_survive_p2_saturation() {
        let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";

        // 1) need_appeared（首次直接以 Busy 触发曝光）在 g.p2 满载及后续 P2 突发下必达，
        //    伴随的可丢弃 directed Busy 仍可被 P2 拥塞逐出。
        {
            let (relay, transport, sender, gate_tx, shutdown_tx, handle) =
                start_gated_relay_transport(4, "ticket-need-appeared-p1").await;
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = PeerAccessConfig {
                version: 2,
                enabled: true,
                devices: BTreeMap::new(),
            };
            cfg.devices.insert(
                peer_a.into(),
                PeerDevicePolicy {
                    device_name: "Peer A".into(),
                    mode: PeerAccessMode::Control,
                    agents: vec!["codex".into()],
                },
            );
            let peers = setup_online_peer(dir.path(), peer_a, &cfg);
            let registry = new_agent_state_registry();
            setup_registry_entry(&registry, "pane-need", "codex", "40:1");
            let sink = PeerAgentSink::new(
                sender,
                peers,
                "dev-self".into(),
                registry,
                dir.path().to_path_buf(),
            );

            for d in ["n1", "n2", "n3", "n4"] {
                send_spa_p2_delta(&transport, d).await;
            }
            sink.emit(&TuiInteractionPayload {
                kind: "busy",
                tab_id: "pane-need".into(),
                agent_id: "codex".into(),
                excerpt: "busy-need".into(),
                status: None,
                options: vec![],
            });
            for d in ["n5", "n6", "n7", "n8"] {
                send_spa_p2_delta(&transport, d).await;
            }

            gate_tx.send(true).unwrap();
            relay
                .wait_event(|e| matches!(e, MockEvent::Hello(..)))
                .await;
            let (peer_events, deltas) = drain_wire_events(&relay, 4).await;
            assert!(peer_events.iter().any(|ev| {
                ev.pane_id == "pane-need"
                    && ev.event_kind == PeerAgentEventKind::Appeared
                    && ev.access_mode == PeerAccessMode::Control
            }));
            assert!(
                !peer_events
                    .iter()
                    .any(|ev| ev.event_kind == PeerAgentEventKind::Busy),
                "伴随的可丢弃 Busy 应按预期被后续 P2 突发挤掉: {peer_events:?}"
            );
            assert_eq!(deltas, vec!["n6", "n7", "n8"]);

            shutdown_tx.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("supervisor 收敛超时")
                .expect("supervisor panic");
        }

        // 2) Control <-> Observe 权限变化（Busy / Idle / StatusUpdate）走非可丢弃 P1，
        //    而同模式稳态 StatusUpdate 保持可丢弃 P2 并会被后续 P2 突发驱逐。
        async fn assert_mode_transition_non_droppable(
            peer_a: &str,
            from_mode: PeerAccessMode,
            to_mode: PeerAccessMode,
            ticket: &'static str,
        ) {
            let (relay, transport, sender, gate_tx, shutdown_tx, handle) =
                start_gated_relay_transport(5, ticket).await;
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = PeerAccessConfig {
                version: 2,
                enabled: true,
                devices: BTreeMap::new(),
            };
            cfg.devices.insert(
                peer_a.into(),
                PeerDevicePolicy {
                    device_name: "Peer A".into(),
                    mode: from_mode,
                    agents: vec!["codex".into()],
                },
            );
            let peers = setup_online_peer(dir.path(), peer_a, &cfg);
            let registry = new_agent_state_registry();
            setup_registry_entry(&registry, "pane-busy", "codex", "50:1");
            setup_idle_registry_entry(&registry, "pane-idle", "codex", "51:1");
            setup_registry_entry(&registry, "pane-status-trans", "codex", "52:1");
            setup_registry_entry(&registry, "pane-status-steady", "codex", "53:1");
            let sink = PeerAgentSink::new(
                sender.clone(),
                peers,
                "dev-self".into(),
                registry,
                dir.path().to_path_buf(),
            );

            for pane in ["pane-busy", "pane-idle", "pane-status-trans"] {
                sink.emit(&TuiInteractionPayload {
                    kind: "agent_appeared",
                    tab_id: pane.into(),
                    agent_id: "codex".into(),
                    excerpt: "init".into(),
                    status: None,
                    options: vec![],
                });
                sender.purge_queued_for(peer_a, Some(pane));
            }

            // 切换到目标权限模式并提前曝光稳态对照组 pane-status-steady，保证在途帧守卫均匹配最终模式。
            cfg.devices.get_mut(peer_a).unwrap().mode = to_mode;
            save_peer_access(dir.path(), &cfg).unwrap();
            sink.refresh_access_cache();
            sink.emit(&TuiInteractionPayload {
                kind: "agent_appeared",
                tab_id: "pane-status-steady".into(),
                agent_id: "codex".into(),
                excerpt: "init-steady".into(),
                status: None,
                options: vec![],
            });
            sender.purge_queued_for(peer_a, Some("pane-status-steady"));

            for d in ["m1", "m2", "m3", "m4", "m5"] {
                send_spa_p2_delta(&transport, d).await;
            }

            sink.emit(&TuiInteractionPayload {
                kind: "busy",
                tab_id: "pane-busy".into(),
                agent_id: "codex".into(),
                excerpt: "mode-busy".into(),
                status: None,
                options: vec![],
            });
            sink.emit(&TuiInteractionPayload {
                kind: "idle",
                tab_id: "pane-idle".into(),
                agent_id: "codex".into(),
                excerpt: "mode-idle".into(),
                status: None,
                options: vec![],
            });
            sink.emit(&TuiInteractionPayload {
                kind: "status_update",
                tab_id: "pane-status-trans".into(),
                agent_id: "codex".into(),
                excerpt: String::new(),
                status: Some(dummy_ui_status("42k/200k")),
                options: vec![],
            });
            sink.emit(&TuiInteractionPayload {
                kind: "status_update",
                tab_id: "pane-status-steady".into(),
                agent_id: "codex".into(),
                excerpt: String::new(),
                status: Some(dummy_ui_status("11k/200k")),
                options: vec![],
            });

            // 再发 2 条 P2 text_delta（m6, m7）：先后挤掉 m5 与稳态 P2 StatusUpdate。
            for d in ["m6", "m7"] {
                send_spa_p2_delta(&transport, d).await;
            }

            gate_tx.send(true).unwrap();
            relay
                .wait_event(|e| matches!(e, MockEvent::Hello(..)))
                .await;
            let (peer_events, deltas) = drain_wire_events(&relay, 5).await;

            assert!(
                peer_events.iter().any(|ev| {
                    ev.pane_id == "pane-busy"
                        && ev.event_kind == PeerAgentEventKind::Busy
                        && ev.access_mode == to_mode
                }),
                "缺少 pane-busy P1 Busy: peer_events={peer_events:?}, deltas={deltas:?}"
            );
            assert!(
                peer_events.iter().any(|ev| {
                    ev.pane_id == "pane-idle"
                        && ev.event_kind == PeerAgentEventKind::Idle
                        && ev.access_mode == to_mode
                }),
                "缺少 pane-idle P1 Idle: peer_events={peer_events:?}, deltas={deltas:?}"
            );
            assert!(
                peer_events.iter().any(|ev| {
                    ev.pane_id == "pane-status-trans"
                        && ev.event_kind == PeerAgentEventKind::StatusUpdate
                        && ev.access_mode == to_mode
                        && ev.status.as_ref().and_then(|s| s.context_detail.as_deref())
                            == Some("42k/200k")
                }),
                "缺少 pane-status-trans P1 StatusUpdate: peer_events={peer_events:?}, deltas={deltas:?}"
            );
            assert!(
                !peer_events.iter().any(|ev| {
                    ev.pane_id == "pane-status-steady"
                        || ev.status.as_ref().and_then(|s| s.context_detail.as_deref())
                            == Some("11k/200k")
                }),
                "稳态同模式 StatusUpdate 应留在 P2 并被 P2 突发挤掉: {peer_events:?}"
            );
            assert_eq!(deltas, vec!["m6", "m7"]);

            shutdown_tx.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("supervisor 收敛超时")
                .expect("supervisor panic");
        }

        assert_mode_transition_non_droppable(
            peer_a,
            PeerAccessMode::Control,
            PeerAccessMode::Observe,
            "ticket-mode-c2o-p1",
        )
        .await;
        assert_mode_transition_non_droppable(
            peer_a,
            PeerAccessMode::Observe,
            PeerAccessMode::Control,
            "ticket-mode-o2c-p1",
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn steady_state_projection_heartbeat_refreshes_at_10s_and_skips_empty_tabs() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let dir = tempfile::tempdir().unwrap();
        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAB";
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            peer_a.into(),
            PeerDevicePolicy {
                device_name: "Peer A".into(),
                mode: PeerAccessMode::Observe,
                agents: vec!["codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let peers = PeerRegistry::new();
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );

        let registry = new_agent_state_registry();
        setup_idle_registry_entry(&registry, "pane-active", "codex", "10:1");
        setup_idle_registry_entry(&registry, "pane-empty", "codex", "11:1");

        let sender = Arc::new(CaptureSender::default());
        let observer_calls = Arc::new(AtomicUsize::new(0));
        let calls_c = observer_calls.clone();
        let sink = PeerAgentSink::new(
            sender.clone(),
            peers.clone(),
            peer_self.into(),
            registry,
            dir.path().to_path_buf(),
        )
        .with_state_projection_observer(Arc::new(move || {
            calls_c.fetch_add(1, AtomicOrdering::SeqCst);
            // 仅 pane-active 有有效投影；pane-empty 无 native 也无 state 投影。
            vec![sample_state_projection("pane-active", "codex", "10:1")]
        }));

        // 先完成初始曝光，使稳态轮询中 reconcile_access 无 pending。
        sink.replay_to_peer(peer_a);
        sender.sent.lock().clear();
        observer_calls.store(0, AtomicOrdering::SeqCst);

        let observations = vec![
            TabObservation::from_frame(
                "pane-active".into(),
                Some("codex".into()),
                crate::pty::screen_frame::ScreenFrame::for_test("idle", 0),
                Some("10:1".into()),
                None,
            ),
            TabObservation::from_frame(
                "pane-empty".into(),
                Some("codex".into()),
                crate::pty::screen_frame::ScreenFrame::for_test("empty", 0),
                Some("11:1".into()),
                None,
            ),
        ];

        // t=0: 首次发送
        sink.refresh_native(&observations);
        assert_eq!(
            observer_calls.load(AtomicOrdering::SeqCst),
            1,
            "每次 refresh_native 必须严格调用一次 state_observer"
        );
        let initial_active: Vec<_> = sender
            .snapshot()
            .into_iter()
            .filter_map(|(_, f)| match f {
                PeerFrameV2::AgentEvent(ev)
                    if ev.pane_id == "pane-active"
                        && ev.event_kind == PeerAgentEventKind::StatusUpdate =>
                {
                    Some(ev.state_projection)
                }
                _ => None,
            })
            .collect();
        assert_eq!(initial_active.len(), 1);
        let expected_proj = initial_active[0].clone();
        assert!(expected_proj.is_some());

        // t=2s / 4s / 8s: 全部去重，零发送；每次仍严格 1 次 observer 调用
        for delta_secs in [2u64, 2, 4] {
            sender.sent.lock().clear();
            tokio::time::advance(Duration::from_secs(delta_secs)).await;
            let before = observer_calls.load(AtomicOrdering::SeqCst);
            sink.refresh_native(&observations);
            assert_eq!(observer_calls.load(AtomicOrdering::SeqCst), before + 1);
            assert!(sender.snapshot().is_empty(), "10s 心跳周期内同状态必须去重");
        }

        // t=10s & t=20s: pane-active 稳态心跳重发相同 state_projection；pane-empty 绝不发送空心跳
        for step in [2u64, 10] {
            sender.sent.lock().clear();
            tokio::time::advance(Duration::from_secs(step)).await;
            let before = observer_calls.load(AtomicOrdering::SeqCst);
            sink.refresh_native(&observations);
            assert_eq!(observer_calls.load(AtomicOrdering::SeqCst), before + 1);
            let sent = sender.snapshot();
            assert_eq!(
                sent.len(),
                1,
                "到期心跳应仅重发有载荷的 pane-active，不刷空心跳: {sent:?}"
            );
            assert!(matches!(
                &sent[0].1,
                PeerFrameV2::AgentEvent(ev)
                    if ev.pane_id == "pane-active"
                        && ev.event_kind == PeerAgentEventKind::StatusUpdate
                        && ev.state_projection == expected_proj
            ));
        }

        // 附加验证：对端全员离线（peers.is_empty()）后以相同 last_seen_ms 回连，必须递增 peers_gen 立刻补发
        sender.sent.lock().clear();
        peers.mark_offline(peer_a);
        sink.refresh_native(&observations);
        peers.upsert_hello(
            peer_a,
            &PeerHelloV2 {
                device_name: "Peer A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            },
            100,
        );
        // 先经 replay_to_peer 恢复 exposed，再清空并推进 2s（远小于 10s 心跳）验证 peers_gen 触发补发
        sink.replay_to_peer(peer_a);
        sender.sent.lock().clear();
        tokio::time::advance(Duration::from_secs(2)).await;
        sink.refresh_native(&observations);
        assert!(
            sender.snapshot().iter().any(|(_, f)| matches!(
                f,
                PeerFrameV2::AgentEvent(ev)
                    if ev.pane_id == "pane-active"
                        && ev.event_kind == PeerAgentEventKind::StatusUpdate
                        && ev.state_projection == expected_proj
            )),
            "peers.is_empty() 清空缓存后，回连对端即便 last_seen_ms 不变也必须触发补发"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn projection_confirmed_advance_backpressure_recovery_bounded_retry_and_partial_peer_convergence(
    ) {
        use crate::agents::state_projection::ProjectedActivity;

        #[derive(Default)]
        struct ScriptedPeerSender {
            failing_peers: Mutex<HashSet<String>>,
            attempts: Mutex<Vec<(tokio::time::Instant, String, PeerFrameV2)>>,
            delivered: Mutex<Vec<(String, PeerFrameV2)>>,
        }

        impl ScriptedPeerSender {
            fn set_failing(&self, peer: &str, fail: bool) {
                let mut set = self.failing_peers.lock();
                if fail {
                    set.insert(peer.to_owned());
                } else {
                    set.remove(peer);
                }
            }

            fn record_send(&self, target: &str, frame: PeerFrameV2) -> Result<(), String> {
                self.attempts.lock().push((
                    tokio::time::Instant::now(),
                    target.to_owned(),
                    frame.clone(),
                ));
                if self.failing_peers.lock().contains(target) {
                    return Err("simulated_backpressure".into());
                }
                self.delivered.lock().push((target.to_owned(), frame));
                Ok(())
            }
        }

        impl PeerSender for ScriptedPeerSender {
            fn send_to(&self, target_device_id: &str, frame: PeerFrameV2) {
                let _ = self.record_send(target_device_id, frame);
            }
            fn try_send_to(
                &self,
                target_device_id: &str,
                frame: PeerFrameV2,
            ) -> Result<(), String> {
                self.record_send(target_device_id, frame)
            }
            fn send_to_checked(
                &self,
                target_device_id: &str,
                frame: PeerFrameV2,
                _guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
            ) -> Result<(), String> {
                self.record_send(target_device_id, frame)
            }
            fn send_to_checked_for_pane(
                &self,
                target_device_id: &str,
                _pane_id: Option<&str>,
                frame: PeerFrameV2,
                _guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
            ) -> Result<(), String> {
                self.record_send(target_device_id, frame)
            }
            fn send_to_checked_non_droppable_for_pane(
                &self,
                target_device_id: &str,
                _pane_id: Option<&str>,
                frame: PeerFrameV2,
                _guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
            ) -> Result<(), String> {
                self.record_send(target_device_id, frame)
            }
        }

        let peer_a = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAC";
        let peer_self = "01ARZ3NDEKTSV4RRFFQ69G5FAB";

        // ─── 场景 1：背压失败不推进 confirmed，恢复后重发完全相同的 state_projection ───
        {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = PeerAccessConfig {
                version: 2,
                enabled: true,
                devices: BTreeMap::new(),
            };
            cfg.devices.insert(
                peer_a.into(),
                PeerDevicePolicy {
                    device_name: "A".into(),
                    mode: PeerAccessMode::Observe,
                    agents: vec!["codex".into()],
                },
            );
            save_peer_access(dir.path(), &cfg).unwrap();
            let peers = PeerRegistry::new();
            peers.upsert_hello(
                peer_a,
                &PeerHelloV2 {
                    device_name: "A".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                },
                100,
            );
            let registry = new_agent_state_registry();
            setup_idle_registry_entry(&registry, "pane-bp", "codex", "20:1");

            let sender = Arc::new(ScriptedPeerSender::default());
            let expected_proj: PeerStateProjection =
                (&sample_state_projection("pane-bp", "codex", "20:1")).into();
            let sink = PeerAgentSink::new(
                sender.clone(),
                peers,
                peer_self.into(),
                registry,
                dir.path().to_path_buf(),
            )
            .with_state_projection_observer(Arc::new(|| {
                vec![sample_state_projection("pane-bp", "codex", "20:1")]
            }));
            sink.replay_to_peer(peer_a);
            sender.attempts.lock().clear();
            sender.delivered.lock().clear();

            let obs = vec![TabObservation::from_frame(
                "pane-bp".into(),
                Some("codex".into()),
                crate::pty::screen_frame::ScreenFrame::for_test("idle", 0),
                Some("20:1".into()),
                None,
            )];

            // t=0 失败：不得推进 confirmed
            sender.set_failing(peer_a, true);
            sink.refresh_native(&obs);
            assert_eq!(sender.attempts.lock().len(), 1);
            assert!(sender.delivered.lock().is_empty());

            // t=1s 处于 2s 退避窗内：不得尝试
            tokio::time::advance(Duration::from_secs(1)).await;
            sink.refresh_native(&obs);
            assert_eq!(sender.attempts.lock().len(), 1);

            // t=2s 解除故障：重试并送达完全相同的 state_projection
            sender.set_failing(peer_a, false);
            tokio::time::advance(Duration::from_secs(1)).await;
            sink.refresh_native(&obs);
            assert_eq!(sender.attempts.lock().len(), 2);
            let delivered = sender.delivered.lock().clone();
            assert_eq!(delivered.len(), 1);
            assert!(matches!(
                &delivered[0].1,
                PeerFrameV2::AgentEvent(ev)
                    if ev.pane_id == "pane-bp"
                        && ev.event_kind == PeerAgentEventKind::StatusUpdate
                        && ev.state_projection.as_ref() == Some(&expected_proj)
            ));

            // t=4s 已确认：去重零发送
            tokio::time::advance(Duration::from_secs(2)).await;
            sink.refresh_native(&obs);
            assert_eq!(sender.attempts.lock().len(), 2);
        }

        // ─── 场景 2：持续失败跨越 15 次轮询，严格封顶 4 次重试且间隔为 2s/4s/8s/16s；状态变化重置预算 ───
        {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = PeerAccessConfig {
                version: 2,
                enabled: true,
                devices: BTreeMap::new(),
            };
            cfg.devices.insert(
                peer_a.into(),
                PeerDevicePolicy {
                    device_name: "A".into(),
                    mode: PeerAccessMode::Observe,
                    agents: vec!["codex".into()],
                },
            );
            save_peer_access(dir.path(), &cfg).unwrap();
            let peers = PeerRegistry::new();
            peers.upsert_hello(
                peer_a,
                &PeerHelloV2 {
                    device_name: "A".into(),
                    protocol_v: PEER_PROTOCOL_VERSION,
                    challenge_nonce: None,
                    ack_nonce: None,
                },
                100,
            );
            let registry = new_agent_state_registry();
            setup_idle_registry_entry(&registry, "pane-cap", "codex", "21:1");

            let activity = Arc::new(Mutex::new(ProjectedActivity::IdleCandidate));
            let activity_c = activity.clone();
            let sender = Arc::new(ScriptedPeerSender::default());
            let sink = PeerAgentSink::new(
                sender.clone(),
                peers,
                peer_self.into(),
                registry,
                dir.path().to_path_buf(),
            )
            .with_state_projection_observer(Arc::new(move || {
                let mut proj = sample_state_projection("pane-cap", "codex", "21:1");
                proj.activity.effective_value = *activity_c.lock();
                vec![proj]
            }));
            sink.replay_to_peer(peer_a);
            sender.attempts.lock().clear();
            sender.delivered.lock().clear();

            let obs = vec![TabObservation::from_frame(
                "pane-cap".into(),
                Some("codex".into()),
                crate::pty::screen_frame::ScreenFrame::for_test("idle", 0),
                Some("21:1".into()),
                None,
            )];

            sender.set_failing(peer_a, true);
            let start = tokio::time::Instant::now();
            // 突发重试窗口 0s..46s：1 次首发(0s) + 4 次指数退避(2s/6s/14s/30s)，46s 仍处 20s 低频探针冷却内
            let poll_offsets_secs = [0u64, 2, 4, 6, 8, 10, 12, 14, 16, 20, 24, 28, 30, 32, 46];
            for offset in poll_offsets_secs {
                let target = start + Duration::from_secs(offset);
                let now = tokio::time::Instant::now();
                if target > now {
                    tokio::time::advance(target - now).await;
                }
                sink.refresh_native(&obs);
            }

            let attempt_times: Vec<Duration> = sender
                .attempts
                .lock()
                .iter()
                .map(|(ts, _, _)| ts.saturating_duration_since(start))
                .collect();
            assert_eq!(
                attempt_times.len(),
                1 + PROJECTION_MAX_CONSECUTIVE_RETRIES as usize,
                "突发重试窗内总发送须封顶 1 次首发 + {PROJECTION_MAX_CONSECUTIVE_RETRIES} 次重试: {attempt_times:?}"
            );
            let spacings: Vec<u64> = attempt_times
                .windows(2)
                .map(|w| w[1].saturating_sub(w[0]).as_secs())
                .collect();
            assert_eq!(
                spacings,
                vec![2, 4, 8, 16],
                "指数退避间隔必须严格为 2s/4s/8s/16s: {attempt_times:?}"
            );

            // t=50s（30s + 20s）：第 5 次失败后不永久禁发，发出 1 次低频恢复探针（此时仍故障 -> 再冷却 20s）
            let t50 = start + Duration::from_secs(50);
            tokio::time::advance(t50 - tokio::time::Instant::now()).await;
            sink.refresh_native(&obs);
            assert_eq!(
                sender.attempts.lock().len(),
                6,
                "耗尽突发重试后须在 20s 探针周期做 1 次有界探测"
            );
            // t=60s 处于 20s 探针冷却内：0 次发送
            tokio::time::advance(Duration::from_secs(10)).await;
            sink.refresh_native(&obs);
            assert_eq!(sender.attempts.lock().len(), 6);

            // 背压解除后，即使状态值完全未变，到达下一低频探针点（t=70s）必须自愈送达并恢复 10s 稳态心跳
            sender.set_failing(peer_a, false);
            tokio::time::advance(Duration::from_secs(10)).await;
            sink.refresh_native(&obs);
            assert_eq!(
                sender.delivered.lock().len(),
                1,
                "连续 5+ 次失败后背压解除，无需状态变更也必须经低频探针自愈送达"
            );
            // 自愈后 10s 稳态心跳恢复工作
            tokio::time::advance(PROJECTION_HEARTBEAT_INTERVAL).await;
            sink.refresh_native(&obs);
            assert_eq!(
                sender.delivered.lock().len(),
                2,
                "自愈确认后 10s 稳态心跳必须恢复正常周期刷新"
            );

            // 投影值变化后（即使刚连续失败）仍必须立即重置重试预算并补发
            sender.set_failing(peer_a, true);
            *activity.lock() = ProjectedActivity::Running;
            sink.refresh_native(&obs);
            let delivered_before_change = sender.delivered.lock().len();
            *activity.lock() = ProjectedActivity::WaitingPermission;
            sender.set_failing(peer_a, false);
            tokio::time::advance(Duration::from_secs(1)).await;
            sink.refresh_native(&obs);
            assert_eq!(
                sender.delivered.lock().len(),
                delivered_before_change + 1,
                "投影变化后必须立即重置重试预算并送达新状态"
            );
            assert!(matches!(
                &sender.delivered.lock().last().unwrap().1,
                PeerFrameV2::AgentEvent(ev)
                    if ev.state_projection.as_ref().is_some_and(|s| s.activity == ProjectedActivity::WaitingPermission)
            ));
        }

        // ─── 场景 3：多对端部分失败（A 成功、B 失败）不得推进 confirmed，恢复后重试直至 B 收敛 ───
        {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = PeerAccessConfig {
                version: 2,
                enabled: true,
                devices: BTreeMap::new(),
            };
            for (peer, name) in [(peer_a, "A"), (peer_b, "B")] {
                cfg.devices.insert(
                    peer.into(),
                    PeerDevicePolicy {
                        device_name: name.into(),
                        mode: PeerAccessMode::Observe,
                        agents: vec!["codex".into()],
                    },
                );
            }
            save_peer_access(dir.path(), &cfg).unwrap();
            let peers = PeerRegistry::new();
            for (peer, name) in [(peer_a, "A"), (peer_b, "B")] {
                peers.upsert_hello(
                    peer,
                    &PeerHelloV2 {
                        device_name: name.into(),
                        protocol_v: PEER_PROTOCOL_VERSION,
                        challenge_nonce: None,
                        ack_nonce: None,
                    },
                    100,
                );
            }
            let registry = new_agent_state_registry();
            setup_idle_registry_entry(&registry, "pane-multi", "codex", "22:1");

            let sender = Arc::new(ScriptedPeerSender::default());
            let sink = PeerAgentSink::new(
                sender.clone(),
                peers,
                peer_self.into(),
                registry,
                dir.path().to_path_buf(),
            )
            .with_state_projection_observer(Arc::new(|| {
                vec![sample_state_projection("pane-multi", "codex", "22:1")]
            }));
            sink.replay_to_peer(peer_a);
            sink.replay_to_peer(peer_b);
            sender.attempts.lock().clear();
            sender.delivered.lock().clear();

            let obs = vec![TabObservation::from_frame(
                "pane-multi".into(),
                Some("codex".into()),
                crate::pty::screen_frame::ScreenFrame::for_test("idle", 0),
                Some("22:1".into()),
                None,
            )];

            // t=0: A 成功，B 失败 -> 不得推进 confirmed
            sender.set_failing(peer_b, true);
            sink.refresh_native(&obs);
            assert_eq!(
                sender
                    .delivered
                    .lock()
                    .iter()
                    .filter(|(p, _)| p == peer_a)
                    .count(),
                1
            );
            assert_eq!(
                sender
                    .delivered
                    .lock()
                    .iter()
                    .filter(|(p, _)| p == peer_b)
                    .count(),
                0
            );

            // t=2s: B 恢复 -> 重试并送达 B，随后推进 confirmed
            sender.set_failing(peer_b, false);
            tokio::time::advance(Duration::from_secs(2)).await;
            sink.refresh_native(&obs);
            assert_eq!(
                sender
                    .delivered
                    .lock()
                    .iter()
                    .filter(|(p, _)| p == peer_b)
                    .count(),
                1,
                "部分失败后重试必须使 B 收敛"
            );

            // t=4s: 全部收敛后去重，不再发帧
            let total_attempts = sender.attempts.lock().len();
            tokio::time::advance(Duration::from_secs(2)).await;
            sink.refresh_native(&obs);
            assert_eq!(sender.attempts.lock().len(), total_attempts);
        }
    }

    #[tokio::test]
    async fn relay_peer_sender_session_guard_blocks_non_bye_allows_bye_and_delegates_purge_all() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        use super::super::peer_protocol::{
            PeerByeReason, PeerByeV2, PeerGrantAction, PeerGrantSync, PeerReadOp, PeerReadReply,
            PeerReadRequest, PeerReadResult, PeerWriteReply, PeerWriteResult,
        };
        use super::super::transport::{RemoteError, TransportStatus, TransportWriteAck};

        struct SpyTransport {
            sent: Mutex<Vec<AppFrame>>,
            purge_all_calls: AtomicUsize,
            inbound_tx: tokio::sync::broadcast::Sender<AppFrame>,
            presence_tx: tokio::sync::broadcast::Sender<super::super::protocol::PresenceFrame>,
            status_tx: tokio::sync::watch::Sender<TransportStatus>,
        }

        impl SpyTransport {
            fn new() -> Self {
                Self {
                    sent: Mutex::new(Vec::new()),
                    purge_all_calls: AtomicUsize::new(0),
                    inbound_tx: tokio::sync::broadcast::channel(8).0,
                    presence_tx: tokio::sync::broadcast::channel(8).0,
                    status_tx: tokio::sync::watch::channel(TransportStatus::Online).0,
                }
            }
        }

        #[async_trait::async_trait]
        impl RemoteTransport for SpyTransport {
            async fn send(&self, frame: AppFrame) -> Result<(), RemoteError> {
                self.sent.lock().push(frame);
                Ok(())
            }

            fn try_send_acked(
                &self,
                frame: AppFrame,
            ) -> Option<Result<TransportWriteAck, RemoteError>> {
                self.sent.lock().push(frame);
                let (tx, rx) = tokio::sync::oneshot::channel();
                let _ = tx.send(Ok(()));
                Some(Ok(rx))
            }

            fn purge_peer_queued_all(&self) {
                self.purge_all_calls.fetch_add(1, Ordering::SeqCst);
            }

            fn subscribe(&self) -> tokio::sync::broadcast::Receiver<AppFrame> {
                self.inbound_tx.subscribe()
            }

            fn subscribe_presence(
                &self,
            ) -> tokio::sync::broadcast::Receiver<super::super::protocol::PresenceFrame>
            {
                self.presence_tx.subscribe()
            }

            fn status(&self) -> tokio::sync::watch::Receiver<TransportStatus> {
                self.status_tx.subscribe()
            }
        }

        let peer_b = "01ARZ3NDEKTSV4RRFFQ69G5FAA";
        let live = Arc::new(AtomicBool::new(true));
        let live_guard_flag = live.clone();
        let transport = Arc::new(SpyTransport::new());
        let sender = RelayPeerSender::new(transport.clone())
            .with_session_guard(Arc::new(move || live_guard_flag.load(Ordering::SeqCst)));

        // 1. 存活期：非 Bye 帧正常送出
        let read_req = PeerFrameV2::ReadRequest(PeerReadRequest {
            request_id: "r1".into(),
            pane_id: "tab-1".into(),
            agent_id: "kimi-code".into(),
            generation: "1:1".into(),
            op: PeerReadOp::Screen,
            tail_kb: Some(4),
            strict_scrub: true,
        });
        assert!(sender.try_send_to(peer_b, read_req.clone()).is_ok());
        assert_eq!(transport.sent.lock().len(), 1);

        // 2. purge_peer_queued_all 必须委托底层 transport
        sender.purge_peer_queued_all();
        assert_eq!(transport.purge_all_calls.load(Ordering::SeqCst), 1);

        // 3. 守卫翻 false 后：全部非 Bye 帧（ReadRequest / ReadReply / WriteReply / GrantSync / Hello）一律拒收
        live.store(false, Ordering::SeqCst);
        let non_bye_frames = vec![
            read_req,
            PeerFrameV2::ReadReply(PeerReadReply {
                request_id: "r1".into(),
                result: PeerReadResult::Ok {
                    text: "secret".into(),
                    truncated: false,
                    state: None,
                },
            }),
            PeerFrameV2::WriteReply(PeerWriteReply {
                request_id: "w1".into(),
                result: PeerWriteResult::Ok {
                    duplicate_warning: None,
                },
            }),
            PeerFrameV2::GrantSync(PeerGrantSync {
                grant_id: "g1".into(),
                pane_id: "tab-1".into(),
                agent_id: "kimi-code".into(),
                generation: "1:1".into(),
                action: PeerGrantAction::Decision { approved: true },
            }),
            PeerFrameV2::Hello(PeerHelloV2 {
                device_name: "A".into(),
                protocol_v: PEER_PROTOCOL_VERSION,
                challenge_nonce: None,
                ack_nonce: None,
            }),
        ];
        for frame in non_bye_frames {
            assert!(
                sender.try_send_to(peer_b, frame.clone()).is_err(),
                "session_guard 失效后非 Bye 帧必须被拒: {frame:?}"
            );
            sender.send_to(peer_b, frame.clone());
            assert!(sender
                .send_to_checked(peer_b, frame, Some(Arc::new(|| true)))
                .is_err());
        }
        assert_eq!(
            transport.sent.lock().len(),
            1,
            "session_guard 失效后绝不得送出任何非 Bye 帧"
        );

        // 4. Bye 优雅退场帧在守卫失效后仍允许送出
        let bye = PeerFrameV2::Bye(PeerByeV2 {
            reason: PeerByeReason::Shutdown,
        });
        assert!(
            sender.try_send_to(peer_b, bye.clone()).is_ok(),
            "session_guard 失效后 Bye 帧仍须放行"
        );
        let ack = sender
            .send_urgent_acked(peer_b, bye)
            .expect("Bye 应返回 ack");
        assert!(ack.await.unwrap().is_ok());
        assert_eq!(transport.sent.lock().len(), 3);
    }
}
