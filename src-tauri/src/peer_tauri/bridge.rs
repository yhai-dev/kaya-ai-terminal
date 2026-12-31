//! A 端 `RemoteAgentBridge` 实现与授权起源台账。
//!
//! - 每次远程 Read/Write 使用 `PendingRequestGuard` RAII 占槽，超时或 cancel 自动释放；
//! - 每次 `write_input` 发帧前先在 `GrantOriginLedger` 原子预留起源槽位（受 `OriginReservationGuard` 保护），
//!   槽满直接回 `Busy`、零发帧、零淘汰活跃起源；
//! - `PeerPump` 收到 `WriteReply(NeedGrant)` 时在读循环内同步将预留 1:1 晋升为活跃起源（或对账早到终局），
//!   线性化消除 `NeedGrant` 与紧随 `Bye`/`Offline` 之间的窗口；
//! - `Bye` / 离线 / 断连时批量失败唤醒所有挂起 `oneshot` 并推进设备起源纪元；
//! - 维护 `grant_id -> RemoteGrantOrigin` 内存台账，收到 `GrantSync::Resolved`
//!   后派发 `peer:grant-resolved` 给前端并向 IM 渠道广播 `RemoteGrantResolvedNotice`。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex as FastMutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Runtime};
use tokio::sync::watch;

use kaya_core::agents::catalog::ANTIGRAVITY_CLI_ID;
use kaya_core::agents::state_registry::AgentRunState;
use kaya_core::llm::scrub::{scrub_text, ScrubLevel};
use kaya_core::remote::peer_agent_access::{
    RemoteAgentBridge, RemoteAgentEntry, RemoteGrantOrigin, RemoteReadOutput, RemoteWriteInput,
    RemoteWriteOutcome, TargetResolution, TrackedGrantOriginSnapshot, REQUEST_TIMEOUT,
};
use kaya_core::remote::peer_protocol::{
    is_valid_peer_id, PeerAccessMode, PeerErrorCode, PeerFrameV2, PeerGrantAction,
    PeerGrantResolution, PeerGrantSync, PeerReadOp, PeerReadRequest, PeerReadResult, PeerWriteOp,
    PeerWriteRequest, PeerWriteResult, PEER_WRITE_TEXT_MAX_BYTES,
};
use kaya_core::remote::peer_sender::{PeerSendAck, PeerSender};
use kaya_core::remote::transport::PreSendGuard;

use super::epoch_table::BoundedEpochTable;
use super::{PeerShared, PEER_GRANT_RESOLVED_EVENT};

pub(crate) const ORIGIN_LEDGER_LIMIT: usize = 256;
pub(crate) const ORIGIN_DEVICE_EPOCH_LIMIT: usize = 1024;
pub(crate) const ORIGIN_TTL: Duration = Duration::from_secs(600);
const EARLY_RESOLUTION_LIMIT: usize = 256;
const EARLY_RESOLUTION_TTL: Duration = Duration::from_secs(60);

pub type PaidAccessGate =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

/// 独立于 `runtime` 锁的会话级同步撤销票据（C2）：
/// 登出/切号时 `stop_and_clear_sync` 即使遇 `runtime` 锁忙，也能在叶锁内 O(1) 同步吊销，
/// 立即阻断旧 peer 读/写/菜单/授权与全部 SPA 路径。
#[derive(Clone)]
pub struct SessionRevocationTicket {
    logged_out_epoch: Arc<AtomicU64>,
    captured_logout_epoch: u64,
    revoked: Arc<AtomicBool>,
    revoked_tx: Arc<FastMutex<watch::Sender<bool>>>,
}

impl SessionRevocationTicket {
    /// 始终存活的默认票据（供未挂载 `RemoteState` 的单测直接构造 `PeerBridge` 保持向后兼容）。
    pub fn always_live() -> Self {
        Self::new(Arc::new(AtomicU64::new(0)), 0)
    }

    pub fn new(logged_out_epoch: Arc<AtomicU64>, captured_logout_epoch: u64) -> Self {
        let (tx, _) = watch::channel(false);
        Self {
            logged_out_epoch,
            captured_logout_epoch,
            revoked: Arc::new(AtomicBool::new(false)),
            revoked_tx: Arc::new(FastMutex::new(tx)),
        }
    }

    pub fn is_live(&self) -> bool {
        !self.revoked.load(Ordering::Acquire)
            && self.logged_out_epoch.load(Ordering::Acquire) == self.captured_logout_epoch
    }

    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
        let tx = self.revoked_tx.lock();
        let _ = tx.send(true);
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        let tx = self.revoked_tx.lock();
        let rx = tx.subscribe();
        if !self.is_live() && !*rx.borrow() {
            let _ = tx.send(true);
        }
        rx
    }

    pub fn as_guard(&self) -> PreSendGuard {
        let ticket = self.clone();
        Arc::new(move || ticket.is_live())
    }
}

async fn wait_ticket_revoked(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await
}

fn is_pre_start_send_ack_error(err: &str) -> bool {
    err == "pre_send_guard_rejected"
        || err.starts_with("pre_start_send_failed:")
        || err == "出站队列已关闭"
        || err == "出站缓冲已满,该帧被丢弃"
        || err == "出站敏感内容帧已被撤权/退出清理"
        || err == "spa_revoked"
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GrantIdentityKey {
    pub grant_id: String,
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
}

#[derive(Debug, Clone)]
pub struct BufferedGrantResolution {
    pub payload: PeerGrantResolvedPayload,
    pub received_at: Instant,
}

#[derive(Debug, Clone)]
pub struct TrackedRemoteGrantOrigin {
    pub grant_id: String,
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub origin: RemoteGrantOrigin,
    pub queue_on_grant: bool,
    #[allow(dead_code)]
    pub created_at: Instant,
    pub expires_at: Instant,
}

#[derive(Debug, Clone)]
pub struct PendingOriginReservation {
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub origin: RemoteGrantOrigin,
    pub queue_on_grant: bool,
    pub captured_epoch: u64,
    #[allow(dead_code)]
    pub created_at: Instant,
}

/// 统一管理 A 端活跃起源、发帧前预留槽位、设备断连纪元与唤醒前已结算终态。
/// 所有按授权追踪的映射均按 `(device_id, grant_id)` 复合键严格隔离，避免不同对端同 `grant_id` 碰撞串写。
#[derive(Debug)]
pub struct GrantOriginLedger {
    pub origins: HashMap<(String, String), TrackedRemoteGrantOrigin>,
    pub reservations: HashMap<(String, String), PendingOriginReservation>,
    pub(crate) device_epochs: BoundedEpochTable,
    pub settled_grants: HashMap<(String, String), (PeerGrantResolution, Instant)>,
    pub(crate) pending_wakeup_grants: HashSet<(String, String)>,
}

impl Default for GrantOriginLedger {
    fn default() -> Self {
        Self {
            origins: HashMap::new(),
            reservations: HashMap::new(),
            device_epochs: BoundedEpochTable::new(ORIGIN_DEVICE_EPOCH_LIMIT),
            settled_grants: HashMap::new(),
            pending_wakeup_grants: HashSet::new(),
        }
    }
}

impl GrantOriginLedger {
    pub fn epoch_for(&self, device_id: &str) -> u64 {
        self.device_epochs.get(device_id)
    }

    pub fn bump_device_epoch(&mut self, device_id: &str) -> u64 {
        let active_devs: Vec<String> = self
            .origins
            .iter()
            .flat_map(|((d, _), v)| [d.clone(), v.device_id.clone()])
            .chain(self.reservations.keys().map(|(d, _)| d.clone()))
            .collect();
        self.device_epochs
            .bump_with_pins(device_id, active_devs.iter().map(String::as_str))
    }

    pub fn bump_global_epoch(&mut self) -> u64 {
        self.device_epochs.bump_all_and_clear()
    }

    #[cfg(test)]
    pub(crate) fn device_epoch_len(&self) -> usize {
        self.device_epochs.len()
    }

    #[cfg(test)]
    pub fn insert(
        &mut self,
        key: (String, String),
        entry: TrackedRemoteGrantOrigin,
    ) -> Option<TrackedRemoteGrantOrigin> {
        self.origins.insert(key, entry)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.origins.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.origins.len()
    }

    #[cfg(test)]
    pub fn contains_key(&self, device_id: &str, grant_id: &str) -> bool {
        self.origins
            .contains_key(&(device_id.to_owned(), grant_id.to_owned()))
    }

    pub fn clear(&mut self) {
        self.origins.clear();
        self.reservations.clear();
        self.settled_grants.clear();
        self.pending_wakeup_grants.clear();
        self.bump_global_epoch();
    }

    fn insert_settled_grant(
        &mut self,
        key: (String, String),
        resolution: PeerGrantResolution,
        now: Instant,
    ) {
        if !self.settled_grants.contains_key(&key) {
            while self.settled_grants.len() >= EARLY_RESOLUTION_LIMIT {
                let Some(oldest) = self
                    .settled_grants
                    .iter()
                    .min_by_key(|(_, (_, ts))| *ts)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.settled_grants.remove(&oldest);
            }
        }
        self.settled_grants.insert(key, (resolution, now));
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerGrantResolvedPayload {
    pub grant_id: String,
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub resolution: PeerGrantResolution,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_kind: Option<&'static str>,
}

fn origin_kind_for(origin: Option<&RemoteGrantOrigin>) -> Option<&'static str> {
    match origin {
        Some(RemoteGrantOrigin::Desktop { .. }) => Some("desktop_llm"),
        Some(RemoteGrantOrigin::Feishu { .. }) => Some("im_channel"),
        Some(RemoteGrantOrigin::TodoDock { .. }) => Some("todo_dock"),
        Some(RemoteGrantOrigin::DirectSlash { .. }) => Some("direct_slash"),
        Some(RemoteGrantOrigin::UnsupportedChannel) => Some("unsupported_channel"),
        None => None,
    }
}

#[derive(Debug, Clone)]
pub struct RemoteGrantResolvedNotice {
    pub payload: PeerGrantResolvedPayload,
    pub origin: Option<RemoteGrantOrigin>,
}

#[cfg(test)]
fn default_fail_closed_gate() -> PaidAccessGate {
    Arc::new(|| Box::pin(async { Err("entitlement: paid access gate required".to_owned()) }))
}

struct OriginReservationGuard {
    shared: PeerShared,
    key: (String, String),
    armed: bool,
}

impl OriginReservationGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OriginReservationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.shared
                .grant_origins
                .lock()
                .reservations
                .remove(&self.key);
        }
    }
}

pub(crate) struct PromotedGrantRollback {
    pub device_id: String,
    pub grant_id: String,
    pub stored_in_origins: bool,
    pub stored_in_settled: bool,
}

fn map_early_or_settled_resolution(
    res: PeerGrantResolution,
) -> Result<RemoteWriteOutcome, PeerErrorCode> {
    match res {
        PeerGrantResolution::ApprovedAndExecuted => Ok(RemoteWriteOutcome::Ok {
            duplicate_warning: None,
        }),
        PeerGrantResolution::Denied => Err(PeerErrorCode::AccessDenied),
        PeerGrantResolution::Expired => Err(PeerErrorCode::StaleInstance),
        PeerGrantResolution::WriteFailed { code } => Err(code),
        // `!queue_on_grant` 下授权已生效但未执行写入：不得伪造写入成功，也不得遗留死卡。
        PeerGrantResolution::Approved => Err(PeerErrorCode::Busy),
    }
}

pub struct PeerBridge {
    pub(crate) self_device_id: String,
    pub(crate) shared: PeerShared,
    pub(crate) sender: Arc<dyn PeerSender>,
    paid_gate: PaidAccessGate,
    session_ticket: Arc<SessionRevocationTicket>,
}

impl PeerBridge {
    #[cfg(test)]
    pub fn new(self_device_id: String, shared: PeerShared, sender: Arc<dyn PeerSender>) -> Self {
        Self::with_paid_gate(self_device_id, shared, sender, default_fail_closed_gate())
    }

    pub fn with_paid_gate(
        self_device_id: String,
        shared: PeerShared,
        sender: Arc<dyn PeerSender>,
        paid_gate: PaidAccessGate,
    ) -> Self {
        Self {
            self_device_id,
            shared,
            sender,
            paid_gate,
            session_ticket: Arc::new(SessionRevocationTicket::always_live()),
        }
    }

    pub fn with_session_ticket(mut self, session_ticket: Arc<SessionRevocationTicket>) -> Self {
        self.session_ticket = session_ticket;
        self
    }

    async fn enforce_paid_access(&self) -> Result<(), PeerErrorCode> {
        (self.paid_gate)()
            .await
            .map_err(|_| PeerErrorCode::AccessDenied)
    }

    fn map_try_send_err(&self, target_device_id: &str, err: &str) -> PeerErrorCode {
        if !self.session_ticket.is_live() || err.contains("pre_send_guard_rejected") {
            return PeerErrorCode::StaleInstance;
        }
        let online = self
            .shared
            .registry
            .get(target_device_id)
            .is_some_and(|p| p.online && !p.incompatible_version);
        if !online || err.contains("关闭") || err.contains("closed") || err.contains("offline") {
            PeerErrorCode::StaleInstance
        } else {
            PeerErrorCode::Busy
        }
    }

    fn ensure_target_ready(
        &self,
        target: &RemoteAgentEntry,
        require_control: bool,
    ) -> Result<(), PeerErrorCode> {
        if !self.session_ticket.is_live() {
            return Err(PeerErrorCode::StaleInstance);
        }
        if target.agent_id == ANTIGRAVITY_CLI_ID {
            return Err(PeerErrorCode::OutOfScope);
        }
        if target.device_id == self.self_device_id || target.state == AgentRunState::Exited {
            return Err(PeerErrorCode::StaleInstance);
        }
        let Some(peer) = self.shared.registry.get(&target.device_id) else {
            return Err(PeerErrorCode::StaleInstance);
        };
        if !peer.online || peer.incompatible_version {
            return Err(PeerErrorCode::StaleInstance);
        }
        if target.access_mode == PeerAccessMode::Off {
            return Err(PeerErrorCode::AccessDenied);
        }
        if require_control && target.access_mode != PeerAccessMode::Control {
            return Err(PeerErrorCode::AccessDenied);
        }
        Ok(())
    }

    async fn await_write_reply_with_ack(
        &self,
        mut rx: tokio::sync::oneshot::Receiver<PeerWriteResult>,
        ack_opt: Option<PeerSendAck>,
        mut ticket_rx: watch::Receiver<bool>,
        target_device_id: &str,
        deadline: tokio::time::Instant,
    ) -> Result<PeerWriteResult, PeerErrorCode> {
        // 阶段 1：若有写线回执，先确认帧是“start_send 之前被拒/失败”还是“已进入 start_send/写线”；
        // 在 pre_start_send 未落定前不因本地 pending_requests.clear() 或 ticket_rx 提前误报 Ambiguous。
        if let Some(mut ack_rx) = ack_opt {
            let mut deferred_ambiguous_reply = false;
            loop {
                tokio::select! {
                    biased;
                    ack = &mut ack_rx => {
                        match ack {
                            Ok(Ok(())) => {
                                if deferred_ambiguous_reply {
                                    return Err(PeerErrorCode::Ambiguous);
                                }
                                break;
                            }
                            Ok(Err(err)) => {
                                if is_pre_start_send_ack_error(&err) {
                                    return Err(self.map_try_send_err(target_device_id, &err));
                                }
                                // post_start_send_failed 或未知写线错误：字节可能已离机，必须报 Ambiguous。
                                return Err(PeerErrorCode::Ambiguous);
                            }
                            Err(_) => {
                                return Err(PeerErrorCode::Ambiguous);
                            }
                        }
                    }
                    reply = &mut rx, if !deferred_ambiguous_reply => {
                        match reply {
                            Ok(PeerWriteResult::Err { code: PeerErrorCode::Ambiguous }) | Err(_) => {
                                deferred_ambiguous_reply = true;
                            }
                            Ok(concrete) => {
                                if !self.session_ticket.is_live() {
                                    return Err(PeerErrorCode::Ambiguous);
                                }
                                return Ok(concrete);
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        return Err(PeerErrorCode::Ambiguous);
                    }
                }
            }
        }

        // 阶段 2：start_send 已执行（或无 ack 的同步 mock 已发帧），会话撤销/通道关闭/超时均必须报 Ambiguous。
        if !self.session_ticket.is_live() {
            return Err(PeerErrorCode::Ambiguous);
        }
        tokio::select! {
            biased;
            _ = wait_ticket_revoked(&mut ticket_rx) => Err(PeerErrorCode::Ambiguous),
            reply = &mut rx => {
                if !self.session_ticket.is_live() {
                    return Err(PeerErrorCode::Ambiguous);
                }
                match reply {
                    Ok(res) => Ok(res),
                    Err(_) => Err(PeerErrorCode::Ambiguous),
                }
            }
            _ = tokio::time::sleep_until(deadline) => Err(PeerErrorCode::Ambiguous),
        }
    }

    async fn read_inner(
        &self,
        target: &RemoteAgentEntry,
        op: PeerReadOp,
        tail_kb: Option<u64>,
        strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode> {
        if !self.session_ticket.is_live() {
            return Err(PeerErrorCode::StaleInstance);
        }
        let mut ticket_rx = self.session_ticket.subscribe();
        self.enforce_paid_access().await?;
        self.ensure_target_ready(target, false)?;
        let max_bytes = op.max_bytes_for(tail_kb);
        let request_id = uuid::Uuid::new_v4().to_string();
        let (mut rx, _guard) = self.shared.pending_requests.register_read_with_limit(
            &target.device_id,
            &request_id,
            max_bytes,
        )?;

        let mut ack_opt = match self.sender.send_to_checked_acked(
            &target.device_id,
            PeerFrameV2::ReadRequest(PeerReadRequest {
                request_id,
                pane_id: target.pane_id.clone(),
                agent_id: target.agent_id.clone(),
                generation: target.generation.clone(),
                op,
                tail_kb,
                strict_scrub,
            }),
            Some(self.session_ticket.as_guard()),
        ) {
            Ok(ack) => ack,
            Err(err) => return Err(self.map_try_send_err(&target.device_id, &err)),
        };

        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            if !self.session_ticket.is_live() {
                return Err(PeerErrorCode::StaleInstance);
            }
            let has_ack = ack_opt.is_some();
            let wait_ack = async {
                match ack_opt.as_mut() {
                    Some(ack_rx) => ack_rx.await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = wait_ticket_revoked(&mut ticket_rx) => {
                    return Err(PeerErrorCode::StaleInstance);
                }
                ack = wait_ack, if has_ack => {
                    ack_opt = None;
                    match ack {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            return Err(self.map_try_send_err(&target.device_id, &err));
                        }
                        Err(_) => {
                            return Err(PeerErrorCode::StaleInstance);
                        }
                    }
                }
                reply = &mut rx => {
                    if !self.session_ticket.is_live() {
                        return Err(PeerErrorCode::StaleInstance);
                    }
                    return match reply {
                        Ok(PeerReadResult::Ok {
                            text, truncated, ..
                        }) => {
                            if text.len() > max_bytes {
                                return Err(PeerErrorCode::BadRequest);
                            }
                            Ok(RemoteReadOutput { text, truncated })
                        }
                        Ok(PeerReadResult::Err { code }) => Err(code),
                        Err(_) => Err(PeerErrorCode::StaleInstance),
                    };
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(PeerErrorCode::Internal);
                }
            }
        }
    }
}

#[async_trait]
impl RemoteAgentBridge for PeerBridge {
    fn self_device_id(&self) -> Option<String> {
        Some(self.self_device_id.clone())
    }

    fn list_agents(&self, device_id: Option<&str>) -> Vec<RemoteAgentEntry> {
        if !self.session_ticket.is_live() {
            return Vec::new();
        }
        self.shared.remote_agents.list(device_id)
    }

    fn resolve_remote(&self, pane_id: &str, device_id: Option<&str>) -> TargetResolution {
        if !self.session_ticket.is_live() {
            return TargetResolution::NotFound;
        }
        self.shared.remote_agents.resolve_remote(pane_id, device_id)
    }

    async fn read_screen(
        &self,
        target: &RemoteAgentEntry,
        tail_kb: Option<u64>,
        strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode> {
        self.read_inner(target, PeerReadOp::Screen, tail_kb, strict_scrub)
            .await
    }

    async fn read_report(
        &self,
        target: &RemoteAgentEntry,
        tail_kb: Option<u64>,
        strict_scrub: bool,
    ) -> Result<RemoteReadOutput, PeerErrorCode> {
        self.read_inner(target, PeerReadOp::Report, tail_kb, strict_scrub)
            .await
    }

    async fn write_input(
        &self,
        target: &RemoteAgentEntry,
        input: RemoteWriteInput,
    ) -> Result<RemoteWriteOutcome, PeerErrorCode> {
        if !self.session_ticket.is_live() {
            return Err(PeerErrorCode::StaleInstance);
        }
        let ticket_rx = self.session_ticket.subscribe();
        self.enforce_paid_access().await?;
        self.ensure_target_ready(target, true)?;

        // 权威 A 端出站 Strict 脱敏背书 + 脱敏后字节上限复核（零原文离机）。
        let scrubbed_text = input.text.map(|t| scrub_text(&t, ScrubLevel::Strict).text);
        if scrubbed_text
            .as_ref()
            .is_some_and(|t| t.len() > PEER_WRITE_TEXT_MAX_BYTES)
            || (scrubbed_text.is_none() && input.key.is_none())
        {
            return Err(PeerErrorCode::BadRequest);
        }

        let request_id = uuid::Uuid::new_v4().to_string();
        let queue_on_grant = input.queue_on_grant;
        let require_existing_grant = matches!(input.origin, RemoteGrantOrigin::UnsupportedChannel);
        let reservation_key = (target.device_id.clone(), request_id.clone());

        // 发帧前先原子预留起源槽位（origins + reservations < ORIGIN_LEDGER_LIMIT）；
        // 满载直接回 Busy（零发帧/零 PTY 写），绝不淘汰任何活跃起源。
        let (expired_origins, captured_epoch) = {
            let mut ledger = self.shared.grant_origins.lock();
            let mut early = self.shared.early_grant_resolutions.lock();
            let expired = prune_origin_maps(&mut ledger, &mut early);
            if ledger.origins.len() + ledger.reservations.len() >= ORIGIN_LEDGER_LIMIT {
                (expired, None)
            } else {
                let epoch = ledger.epoch_for(&target.device_id);
                ledger.reservations.insert(
                    reservation_key.clone(),
                    PendingOriginReservation {
                        pane_id: target.pane_id.clone(),
                        agent_id: target.agent_id.clone(),
                        generation: target.generation.clone(),
                        origin: input.origin.clone(),
                        queue_on_grant,
                        captured_epoch: epoch,
                        created_at: Instant::now(),
                    },
                );
                (expired, Some(epoch))
            }
        };
        emit_expired_origins_via_shared(&self.shared, expired_origins);
        let Some(captured_epoch) = captured_epoch else {
            return Err(PeerErrorCode::Busy);
        };
        let mut reservation_guard = OriginReservationGuard {
            shared: self.shared.clone(),
            key: reservation_key.clone(),
            armed: true,
        };

        let (rx, _pending_guard) = self
            .shared
            .pending_requests
            .register_write(&target.device_id, &request_id)?;

        let ack_opt = match self.sender.send_to_checked_acked(
            &target.device_id,
            PeerFrameV2::WriteRequest(PeerWriteRequest {
                request_id: request_id.clone(),
                pane_id: target.pane_id.clone(),
                agent_id: target.agent_id.clone(),
                generation: target.generation.clone(),
                op: PeerWriteOp::Input {
                    text: scrubbed_text,
                    key: input.key,
                    submit: input.submit,
                    queue_on_grant,
                    require_existing_grant,
                },
            }),
            Some(self.session_ticket.as_guard()),
        ) {
            Ok(ack) => ack,
            Err(err) => return Err(self.map_try_send_err(&target.device_id, &err)),
        };

        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        match self
            .await_write_reply_with_ack(rx, ack_opt, ticket_rx, &target.device_id, deadline)
            .await
        {
            Ok(PeerWriteResult::Ok { duplicate_warning }) => {
                Ok(RemoteWriteOutcome::Ok { duplicate_warning })
            }
            Ok(PeerWriteResult::NeedGrant { grant_id, preview }) => {
                if !is_valid_peer_id(&grant_id) {
                    return Err(PeerErrorCode::BadRequest);
                }
                // 严格锁序：先读 PeerRegistry，再锁 grant_origins -> early_grant_resolutions。
                let peer_online = self.session_ticket.is_live()
                    && self
                        .shared
                        .registry
                        .get(&target.device_id)
                        .is_some_and(|p| p.online && !p.incompatible_version);
                let origin_key = (target.device_id.clone(), grant_id.clone());
                let (outcome, expired) = {
                    let mut ledger = self.shared.grant_origins.lock();
                    let mut early = self.shared.early_grant_resolutions.lock();
                    let expired = prune_origin_maps(&mut ledger, &mut early);
                    let residual_res = ledger.reservations.remove(&reservation_key);
                    reservation_guard.disarm();

                    let outcome = if residual_res.is_none() {
                        // 由 PeerPump 同步晋升或被设备断连提前清理的路径。
                        if let Some((res, _)) = ledger.settled_grants.remove(&origin_key) {
                            if ledger.pending_wakeup_grants.remove(&origin_key) {
                                ledger.origins.remove(&origin_key);
                            }
                            map_early_or_settled_resolution(res)
                        } else if ledger.epoch_for(&target.device_id) != captured_epoch
                            || !peer_online
                        {
                            if ledger.pending_wakeup_grants.remove(&origin_key) {
                                ledger.origins.remove(&origin_key);
                            }
                            Err(if queue_on_grant {
                                PeerErrorCode::Ambiguous
                            } else {
                                PeerErrorCode::StaleInstance
                            })
                        } else if ledger.pending_wakeup_grants.remove(&origin_key)
                            && ledger.origins.contains_key(&origin_key)
                        {
                            // PeerPump 已同步完成 1:1 晋升。
                            Ok(RemoteWriteOutcome::NeedGrant {
                                grant_id: grant_id.clone(),
                                device_id: target.device_id.clone(),
                                device_name: target.device_name.clone(),
                                pane_id: target.pane_id.clone(),
                                agent_id: target.agent_id.clone(),
                                generation: target.generation.clone(),
                                preview: preview.clone(),
                            })
                        } else {
                            Err(PeerErrorCode::BadRequest)
                        }
                    } else if ledger.epoch_for(&target.device_id) != captured_epoch || !peer_online
                    {
                        Err(if queue_on_grant {
                            PeerErrorCode::Ambiguous
                        } else {
                            PeerErrorCode::StaleInstance
                        })
                    } else if ledger.origins.contains_key(&origin_key)
                        || ledger.settled_grants.contains_key(&origin_key)
                    {
                        // 拒绝与既有活跃 `(device_id, grant_id)` 碰撞的晋升，绝不覆盖/删改原条目。
                        Err(PeerErrorCode::BadRequest)
                    } else {
                        // 单测直调 pending_requests.resolve_write（未经过 PeerPump）：在此按预留 1:1 晋升。
                        let key = GrantIdentityKey {
                            grant_id: grant_id.clone(),
                            device_id: target.device_id.clone(),
                            pane_id: target.pane_id.clone(),
                            agent_id: target.agent_id.clone(),
                            generation: target.generation.clone(),
                        };
                        if let Some(buffered) = early.remove(&key) {
                            map_early_or_settled_resolution(buffered.payload.resolution)
                        } else {
                            let now = Instant::now();
                            let origin = residual_res
                                .map(|r| r.origin)
                                .unwrap_or_else(|| input.origin.clone());
                            ledger.origins.insert(
                                origin_key,
                                TrackedRemoteGrantOrigin {
                                    grant_id: grant_id.clone(),
                                    device_id: target.device_id.clone(),
                                    pane_id: target.pane_id.clone(),
                                    agent_id: target.agent_id.clone(),
                                    generation: target.generation.clone(),
                                    origin,
                                    queue_on_grant,
                                    created_at: now,
                                    expires_at: now + ORIGIN_TTL,
                                },
                            );
                            Ok(RemoteWriteOutcome::NeedGrant {
                                grant_id: grant_id.clone(),
                                device_id: target.device_id.clone(),
                                device_name: target.device_name.clone(),
                                pane_id: target.pane_id.clone(),
                                agent_id: target.agent_id.clone(),
                                generation: target.generation.clone(),
                                preview: preview.clone(),
                            })
                        }
                    };
                    (outcome, expired)
                };
                emit_expired_origins_via_shared(&self.shared, expired);
                outcome
            }
            Ok(PeerWriteResult::Err { code }) => Err(code),
            Err(code) => Err(code),
        }
    }

    async fn answer_menu(
        &self,
        target: &RemoteAgentEntry,
        key: String,
        waiting_token: String,
    ) -> Result<(), PeerErrorCode> {
        if !self.session_ticket.is_live() {
            return Err(PeerErrorCode::StaleInstance);
        }
        let ticket_rx = self.session_ticket.subscribe();
        self.enforce_paid_access().await?;
        self.ensure_target_ready(target, true)?;
        let request_id = uuid::Uuid::new_v4().to_string();
        let (rx, _guard) = self
            .shared
            .pending_requests
            .register_write(&target.device_id, &request_id)?;

        let ack_opt = match self.sender.send_to_checked_acked(
            &target.device_id,
            PeerFrameV2::WriteRequest(PeerWriteRequest {
                request_id,
                pane_id: target.pane_id.clone(),
                agent_id: target.agent_id.clone(),
                generation: target.generation.clone(),
                op: PeerWriteOp::MenuAnswer { key, waiting_token },
            }),
            Some(self.session_ticket.as_guard()),
        ) {
            Ok(ack) => ack,
            Err(err) => return Err(self.map_try_send_err(&target.device_id, &err)),
        };

        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        match self
            .await_write_reply_with_ack(rx, ack_opt, ticket_rx, &target.device_id, deadline)
            .await
        {
            Ok(PeerWriteResult::Ok { .. }) => Ok(()),
            Ok(PeerWriteResult::Err { code }) => Err(code),
            Ok(PeerWriteResult::NeedGrant { .. }) => Err(PeerErrorCode::Internal),
            Err(code) => Err(code),
        }
    }

    async fn send_grant_decision(
        &self,
        device_id: &str,
        grant_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        approved: bool,
    ) -> Result<(), String> {
        if !self.session_ticket.is_live() {
            return Err("stale_instance".into());
        }
        // 付费门仅拦截批准；降级/过期用户允许拒绝待决授权，但登出/切号后批准与拒绝均必须零出站。
        if approved {
            (self.paid_gate)().await?;
        }
        if !self.session_ticket.is_live() {
            return Err("stale_instance".into());
        }
        let Some(peer) = self.shared.registry.get(device_id) else {
            return Err("device_offline".into());
        };
        if !peer.online || peer.incompatible_version {
            return Err("device_offline".into());
        }
        self.sender.send_to_checked(
            device_id,
            PeerFrameV2::GrantSync(PeerGrantSync {
                grant_id: grant_id.to_owned(),
                pane_id: pane_id.to_owned(),
                agent_id: agent_id.to_owned(),
                generation: generation.to_owned(),
                action: PeerGrantAction::Decision { approved },
            }),
            Some(self.session_ticket.as_guard()),
        )
    }

    async fn check_grant_decision_paid_access(&self, approved: bool) -> Result<(), String> {
        if !self.session_ticket.is_live() {
            return Err("stale_instance".into());
        }
        if approved {
            (self.paid_gate)().await?;
        }
        if !self.session_ticket.is_live() {
            return Err("stale_instance".into());
        }
        Ok(())
    }

    fn try_send_grant_decision_sync(
        &self,
        device_id: &str,
        grant_id: &str,
        pane_id: &str,
        agent_id: &str,
        generation: &str,
        approved: bool,
        extra_guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Option<Result<(), String>> {
        if !self.session_ticket.is_live() {
            return Some(Err("stale_instance".into()));
        }
        if let Some(ref extra) = extra_guard {
            if !extra() {
                return Some(Err("pre_send_guard_rejected".into()));
            }
        }
        let Some(peer) = self.shared.registry.get(device_id) else {
            return Some(Err("device_offline".into()));
        };
        if !peer.online || peer.incompatible_version {
            return Some(Err("device_offline".into()));
        }
        let ticket = self.session_ticket.clone();
        let combined_guard: PreSendGuard = match extra_guard {
            Some(extra) => Arc::new(move || ticket.is_live() && extra()),
            None => ticket.as_guard(),
        };
        Some(self.sender.send_to_checked(
            device_id,
            PeerFrameV2::GrantSync(PeerGrantSync {
                grant_id: grant_id.to_owned(),
                pane_id: pane_id.to_owned(),
                agent_id: agent_id.to_owned(),
                generation: generation.to_owned(),
                action: PeerGrantAction::Decision { approved },
            }),
            Some(combined_guard),
        ))
    }

    fn lookup_grant_origin(
        &self,
        device_id: &str,
        grant_id: &str,
    ) -> Option<TrackedGrantOriginSnapshot> {
        if !self.session_ticket.is_live() {
            return None;
        }
        let ledger = self.shared.grant_origins.lock();
        let item = ledger
            .origins
            .get(&(device_id.to_owned(), grant_id.to_owned()))?;
        if item.device_id != device_id || Instant::now() >= item.expires_at {
            return None;
        }
        Some(TrackedGrantOriginSnapshot {
            grant_id: item.grant_id.clone(),
            device_id: item.device_id.clone(),
            pane_id: item.pane_id.clone(),
            agent_id: item.agent_id.clone(),
            generation: item.generation.clone(),
            origin: item.origin.clone(),
        })
    }
}

fn prune_origin_maps(
    ledger: &mut GrantOriginLedger,
    early: &mut HashMap<GrantIdentityKey, BufferedGrantResolution>,
) -> Vec<TrackedRemoteGrantOrigin> {
    let now = Instant::now();
    let expired_keys: Vec<(String, String)> = ledger
        .origins
        .iter()
        .filter(|(_, v)| now >= v.expires_at)
        .map(|(k, _)| k.clone())
        .collect();
    let mut expired = Vec::with_capacity(expired_keys.len());
    for k in expired_keys {
        let was_pending_wakeup = ledger.pending_wakeup_grants.remove(&k);
        if let Some(item) = ledger.origins.remove(&k) {
            if was_pending_wakeup {
                let res = if item.queue_on_grant {
                    PeerGrantResolution::WriteFailed {
                        code: PeerErrorCode::Ambiguous,
                    }
                } else {
                    PeerGrantResolution::Expired
                };
                ledger.insert_settled_grant(k, res, now);
            } else {
                expired.push(item);
            }
        }
    }
    early.retain(|_, v| now.saturating_duration_since(v.received_at) < EARLY_RESOLUTION_TTL);
    ledger
        .settled_grants
        .retain(|_, (_, ts)| now.saturating_duration_since(*ts) < EARLY_RESOLUTION_TTL);
    expired
}

/// 在 `PeerPump` 收到 `WriteReply(NeedGrant)` 时同步将预留 1:1 晋升为活跃起源（或对账早到终局），
/// 严格在后续 `Bye`/`Presence`/`GrantSync` 之前完成线性化；调用方须已释放 `pending_requests` 锁。
/// 若 `grant_id` 非法或与同设备既有活跃/待唤醒 `(device_id, grant_id)` 碰撞，返回 `Err(BadRequest)` 且绝不覆写原条目。
pub(crate) fn promote_reservation_on_need_grant<R: Runtime>(
    app: &AppHandle<R>,
    shared: &PeerShared,
    from_device_id: &str,
    request_id: &str,
    grant_id: &str,
) -> Result<Option<PromotedGrantRollback>, PeerErrorCode> {
    if !is_valid_peer_id(grant_id) {
        return Err(PeerErrorCode::BadRequest);
    }
    let (result, expired) = {
        let mut ledger = shared.grant_origins.lock();
        let mut early = shared.early_grant_resolutions.lock();
        let expired = prune_origin_maps(&mut ledger, &mut early);

        let key = (from_device_id.to_owned(), request_id.to_owned());
        let result = if let Some(res) = ledger.reservations.remove(&key) {
            if ledger.epoch_for(from_device_id) != res.captured_epoch {
                Ok(None)
            } else {
                let origin_key = (from_device_id.to_owned(), grant_id.to_owned());
                if ledger.origins.contains_key(&origin_key)
                    || ledger.settled_grants.contains_key(&origin_key)
                {
                    Err(PeerErrorCode::BadRequest)
                } else {
                    let now = Instant::now();
                    let ident = GrantIdentityKey {
                        grant_id: grant_id.to_owned(),
                        device_id: from_device_id.to_owned(),
                        pane_id: res.pane_id.clone(),
                        agent_id: res.agent_id.clone(),
                        generation: res.generation.clone(),
                    };
                    if let Some(buffered) = early.remove(&ident) {
                        ledger.insert_settled_grant(origin_key, buffered.payload.resolution, now);
                        Ok(Some(PromotedGrantRollback {
                            device_id: from_device_id.to_owned(),
                            grant_id: grant_id.to_owned(),
                            stored_in_origins: false,
                            stored_in_settled: true,
                        }))
                    } else {
                        ledger.origins.insert(
                            origin_key.clone(),
                            TrackedRemoteGrantOrigin {
                                grant_id: grant_id.to_owned(),
                                device_id: from_device_id.to_owned(),
                                pane_id: res.pane_id,
                                agent_id: res.agent_id,
                                generation: res.generation,
                                origin: res.origin,
                                queue_on_grant: res.queue_on_grant,
                                created_at: now,
                                expires_at: now + ORIGIN_TTL,
                            },
                        );
                        ledger.pending_wakeup_grants.insert(origin_key);
                        Ok(Some(PromotedGrantRollback {
                            device_id: from_device_id.to_owned(),
                            grant_id: grant_id.to_owned(),
                            stored_in_origins: true,
                            stored_in_settled: false,
                        }))
                    }
                }
            }
        } else {
            Ok(None)
        };
        (result, expired)
    };
    emit_expired_origins(app, shared, expired);
    result
}

/// 当 `PeerPump` 经 `tx.send(...)` 投递 `WriteReply(NeedGrant)` 失败（调用方已 cancel/drop）时，
/// 立即回滚刚晋升的起源或已结算条目，避免遗留孤儿。
pub(crate) fn rollback_promoted_grant(shared: &PeerShared, rb: PromotedGrantRollback) {
    let key = (rb.device_id, rb.grant_id);
    let mut ledger = shared.grant_origins.lock();
    if rb.stored_in_origins {
        ledger.origins.remove(&key);
        ledger.pending_wakeup_grants.remove(&key);
    }
    if rb.stored_in_settled {
        ledger.settled_grants.remove(&key);
    }
}

/// A 端收到 `GrantSync::Resolved` 后按 5 元组严格匹配清理起源台账、
/// 缓冲乱序终局帧、派发 `peer:grant-resolved` 并通知 IM 渠道恢复。
pub(crate) fn handle_grant_resolved<R: Runtime>(
    app: &AppHandle<R>,
    shared: &PeerShared,
    from_device_id: &str,
    sync: &PeerGrantSync,
    resolution: PeerGrantResolution,
) -> bool {
    enum MatchOutcome {
        Matched {
            origin: RemoteGrantOrigin,
            was_pending_wakeup: bool,
        },
        Mismatch,
        BufferedEarly,
    }

    let (outcome, expired) = {
        let mut ledger = shared.grant_origins.lock();
        let mut early = shared.early_grant_resolutions.lock();
        let expired = prune_origin_maps(&mut ledger, &mut early);

        let origin_key = (from_device_id.to_owned(), sync.grant_id.clone());
        let outcome = if let Some(existing) = ledger.origins.get(&origin_key) {
            let exact = existing.grant_id == sync.grant_id
                && existing.device_id == from_device_id
                && existing.pane_id == sync.pane_id
                && existing.agent_id == sync.agent_id
                && existing.generation == sync.generation;
            if !exact {
                MatchOutcome::Mismatch
            } else {
                let removed = ledger.origins.remove(&origin_key).expect("checked");
                let was_pending_wakeup = ledger.pending_wakeup_grants.remove(&origin_key);
                if was_pending_wakeup {
                    ledger.insert_settled_grant(origin_key, resolution.clone(), Instant::now());
                }
                MatchOutcome::Matched {
                    origin: removed.origin,
                    was_pending_wakeup,
                }
            }
        } else {
            let early_payload = PeerGrantResolvedPayload {
                grant_id: sync.grant_id.clone(),
                device_id: from_device_id.to_owned(),
                pane_id: sync.pane_id.clone(),
                agent_id: sync.agent_id.clone(),
                generation: sync.generation.clone(),
                resolution: resolution.clone(),
                origin_kind: None,
            };
            while early.len() >= EARLY_RESOLUTION_LIMIT {
                let Some(oldest) = early
                    .iter()
                    .min_by_key(|(_, v)| v.received_at)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                early.remove(&oldest);
            }
            early.insert(
                GrantIdentityKey {
                    grant_id: sync.grant_id.clone(),
                    device_id: from_device_id.to_owned(),
                    pane_id: sync.pane_id.clone(),
                    agent_id: sync.agent_id.clone(),
                    generation: sync.generation.clone(),
                },
                BufferedGrantResolution {
                    payload: early_payload,
                    received_at: Instant::now(),
                },
            );
            MatchOutcome::BufferedEarly
        };
        (outcome, expired)
    };

    emit_expired_origins(app, shared, expired);

    let (origin, suppress_notice) = match outcome {
        MatchOutcome::Matched {
            origin,
            was_pending_wakeup,
        } => (Some(origin), was_pending_wakeup),
        MatchOutcome::BufferedEarly => (None, false),
        MatchOutcome::Mismatch => return false,
    };

    if suppress_notice {
        // `write_input` 尚未唤醒返回 `NeedGrant`，结果已写入 `settled_grants` 将由 `write_input` 直接收敛。
        return true;
    }

    let payload = PeerGrantResolvedPayload {
        grant_id: sync.grant_id.clone(),
        device_id: from_device_id.to_owned(),
        pane_id: sync.pane_id.clone(),
        agent_id: sync.agent_id.clone(),
        generation: sync.generation.clone(),
        resolution,
        origin_kind: origin_kind_for(origin.as_ref()),
    };

    let _ = app.emit(PEER_GRANT_RESOLVED_EVENT, &payload);
    let _ = shared
        .grant_resolved_tx
        .send(RemoteGrantResolvedNotice { payload, origin });
    true
}

fn build_expired_origin_notice(item: TrackedRemoteGrantOrigin) -> RemoteGrantResolvedNotice {
    // `queue_on_grant = true` 的请求在断连 / Bye / 流切换 / 过期淘汰后无法证明 B 端未执行 PTY 写入，
    // 必须上报 `WriteFailed(Ambiguous)` 以锁定状态、严禁按 `Expired` 解锁重派。
    let resolution = if item.queue_on_grant {
        PeerGrantResolution::WriteFailed {
            code: PeerErrorCode::Ambiguous,
        }
    } else {
        PeerGrantResolution::Expired
    };
    let payload = PeerGrantResolvedPayload {
        grant_id: item.grant_id,
        device_id: item.device_id,
        pane_id: item.pane_id,
        agent_id: item.agent_id,
        generation: item.generation,
        resolution,
        origin_kind: origin_kind_for(Some(&item.origin)),
    };
    RemoteGrantResolvedNotice {
        payload,
        origin: Some(item.origin),
    }
}

fn emit_expired_origins_via_shared(shared: &PeerShared, expired: Vec<TrackedRemoteGrantOrigin>) {
    if expired.is_empty() {
        return;
    }
    let emitter = shared.grant_resolved_emitter.lock().clone();
    for item in expired {
        let notice = build_expired_origin_notice(item);
        if let Some(ref emit_fn) = emitter {
            emit_fn(&notice.payload);
        }
        let _ = shared.grant_resolved_tx.send(notice);
    }
}

fn emit_expired_origins<R: Runtime>(
    app: &AppHandle<R>,
    shared: &PeerShared,
    expired: Vec<TrackedRemoteGrantOrigin>,
) {
    for item in expired {
        let notice = build_expired_origin_notice(item);
        let _ = app.emit(PEER_GRANT_RESOLVED_EVENT, &notice.payload);
        let _ = shared.grant_resolved_tx.send(notice);
    }
}

fn drain_failed_origins_for_device(
    grant_origins: &FastMutex<GrantOriginLedger>,
    early_grant_resolutions: &FastMutex<HashMap<GrantIdentityKey, BufferedGrantResolution>>,
    device_id: &str,
) -> Vec<TrackedRemoteGrantOrigin> {
    let mut ledger = grant_origins.lock();
    let mut early = early_grant_resolutions.lock();
    ledger.bump_device_epoch(device_id);
    ledger.reservations.retain(|(d, _), _| d != device_id);
    early.retain(|k, _| k.device_id != device_id);
    let keys: Vec<(String, String)> = ledger
        .origins
        .iter()
        .filter(|((d, _), v)| d == device_id || v.device_id == device_id)
        .map(|(k, _)| k.clone())
        .collect();
    let mut out = Vec::with_capacity(keys.len());
    let now = Instant::now();
    for key in keys {
        let was_pending_wakeup = ledger.pending_wakeup_grants.remove(&key);
        if let Some(item) = ledger.origins.remove(&key) {
            if was_pending_wakeup {
                let res = if item.queue_on_grant {
                    PeerGrantResolution::WriteFailed {
                        code: PeerErrorCode::Ambiguous,
                    }
                } else {
                    PeerGrantResolution::Expired
                };
                ledger.insert_settled_grant(key, res, now);
            } else {
                out.push(item);
            }
        }
    }
    out
}

/// 对端 `Bye` / 离线 / 版本不兼容时立即使该设备在途起源授权失效并推进设备纪元。
pub(crate) fn fail_origins_for_device<R: Runtime>(
    app: &AppHandle<R>,
    shared: &PeerShared,
    device_id: &str,
) {
    let expired = drain_failed_origins_for_device(
        &shared.grant_origins,
        &shared.early_grant_resolutions,
        device_id,
    );
    emit_expired_origins(app, shared, expired);
}

/// 无 `AppHandle` 上下文（如 `TerminalGrantOutboxCtx` 结算）的同口径设备起源失效入口。
pub(crate) fn fail_origins_for_device_with_handles(
    grant_origins: &FastMutex<GrantOriginLedger>,
    early_grant_resolutions: &FastMutex<HashMap<GrantIdentityKey, BufferedGrantResolution>>,
    grant_resolved_tx: &tokio::sync::broadcast::Sender<RemoteGrantResolvedNotice>,
    grant_resolved_emitter: &FastMutex<Option<super::GrantResolvedEmitterFn>>,
    device_id: &str,
) {
    let expired =
        drain_failed_origins_for_device(grant_origins, early_grant_resolutions, device_id);
    if expired.is_empty() {
        return;
    }
    let emitter = grant_resolved_emitter.lock().clone();
    for item in expired {
        let notice = build_expired_origin_notice(item);
        if let Some(ref emit_fn) = emitter {
            emit_fn(&notice.payload);
        }
        let _ = grant_resolved_tx.send(notice);
    }
}

/// 登出/换号全量清空时将尚未结算的起源授权统一下发终态并推进全局纪元。
pub(crate) fn fail_all_remaining_origins<R: Runtime>(app: &AppHandle<R>, shared: &PeerShared) {
    let expired: Vec<TrackedRemoteGrantOrigin> = {
        let mut ledger = shared.grant_origins.lock();
        let mut early = shared.early_grant_resolutions.lock();
        ledger.bump_global_epoch();
        ledger.reservations.clear();
        early.clear();
        let pending_wakeups = std::mem::take(&mut ledger.pending_wakeup_grants);
        let drained = std::mem::take(&mut ledger.origins);
        let now = Instant::now();
        let mut out = Vec::new();
        for (key, item) in drained {
            if pending_wakeups.contains(&key) {
                let res = if item.queue_on_grant {
                    PeerGrantResolution::WriteFailed {
                        code: PeerErrorCode::Ambiguous,
                    }
                } else {
                    PeerGrantResolution::Expired
                };
                ledger.insert_settled_grant(key, res, now);
            } else {
                out.push(item);
            }
        }
        out
    };
    emit_expired_origins(app, shared, expired);
}
