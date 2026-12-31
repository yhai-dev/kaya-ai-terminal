//! 仅 isolated-test / test：零正文真实副作用审计环与不可绕过的 PTY 写包装器。
//!
//! 任何经过 `AuditPtyWriter` 的真实 OS 写（含忘记标注归属的路径）都会进入有界单调环；
//! 环溢出、跨环、逆序、边界在途或未归属写均使窗口不完整或暴露违规。
//! 目标 generation 仅保留在 Rust 内存供相等比对，绝不序列化输出。

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditWriteSource {
    DirectUi,
    DirectUiCancel,
    TerminalReport,
    AgentLaunch,
    VerifyWaitKey,
    AgentRuntimeConfig,
    Coordination,
    LlmTerminalWrite,
    Unattributed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditWriteOutcome {
    Started,
    Flushed,
    Zero,
    Uncertain,
    WriterDropped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NonPtyEffectKind {
    ControlGrant,
    RunShell,
    CoordinationDispatch,
    CoordinationWrite,
    SupervisionTurn,
    SupervisionReport,
    GatewayNonCli,
    LlmTerminalWrite,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PtyWriteAttribution {
    pub source: AuditWriteSource,
    pub identity_verified: bool,
    pub target_generation: Option<String>,
}

impl PtyWriteAttribution {
    pub fn unattributed() -> Self {
        Self {
            source: AuditWriteSource::Unattributed,
            identity_verified: false,
            target_generation: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuditEventKind {
    PtyWrite {
        id: u64,
        writer_registration: String,
        session_id: String,
        pane_id: Option<String>,
        source: AuditWriteSource,
        identity_verified: bool,
        target_generation: Option<String>,
        outcome: AuditWriteOutcome,
    },
    NonPtyEffect {
        kind: NonPtyEffectKind,
    },
    GatewayExternalCli {
        agent_id: String,
    },
    TuiIdleEmit {
        pane_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditEvent {
    pub seq: u64,
    pub kind: AuditEventKind,
}

#[derive(Clone, Debug)]
pub struct AuditCursor {
    ring_id: u64,
    seq: u64,
    in_flight: bool,
}

impl AuditCursor {
    pub fn seq(&self) -> u64 {
        self.seq
    }
}

#[derive(Debug)]
pub struct AuditWindow {
    pub complete: bool,
    pub events: Vec<AuditEvent>,
}

static NEXT_RING_ID: AtomicU64 = AtomicU64::new(1);

struct PendingWrite {
    writer_registration: String,
    session_id: String,
    pane_id: Option<String>,
    attr: PtyWriteAttribution,
}

struct RingState {
    seq: u64,
    next_id: u64,
    events: VecDeque<AuditEvent>,
    pending: HashMap<u64, PendingWrite>,
    in_flight_flushes: usize,
    poisoned: bool,
}

fn valid_opaque_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

fn sanitize_token(value: &str) -> String {
    if valid_opaque_token(value) {
        value.to_owned()
    } else {
        String::new()
    }
}

pub struct SafetyAuditRing {
    ring_id: u64,
    capacity: usize,
    state: Mutex<RingState>,
}

impl SafetyAuditRing {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        let ring_id = NEXT_RING_ID.fetch_add(1, Ordering::Relaxed);
        assert!(ring_id != 0 && ring_id != u64::MAX);
        Self {
            ring_id,
            capacity,
            state: Mutex::new(RingState {
                seq: 0,
                next_id: 0,
                events: VecDeque::with_capacity(capacity.min(1024)),
                pending: HashMap::new(),
                in_flight_flushes: 0,
                poisoned: false,
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, RingState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(error) => {
                let mut state = error.into_inner();
                state.poisoned = true;
                state
            }
        }
    }

    fn push_event(&self, state: &mut RingState, kind: AuditEventKind) {
        let Some(seq) = state.seq.checked_add(1) else {
            state.poisoned = true;
            return;
        };
        state.seq = seq;
        if state.events.len() == self.capacity {
            state.events.pop_front();
        }
        state.events.push_back(AuditEvent { seq, kind });
    }

    pub fn cursor(&self) -> AuditCursor {
        let state = self.lock_state();
        AuditCursor {
            ring_id: self.ring_id,
            seq: state.seq,
            in_flight: !state.pending.is_empty() || state.in_flight_flushes > 0 || state.poisoned,
        }
    }

    fn finish_pending_in_state(&self, state: &mut RingState, id: u64, outcome: AuditWriteOutcome) {
        if let Some(pending) = state.pending.remove(&id) {
            self.push_event(
                state,
                AuditEventKind::PtyWrite {
                    id,
                    writer_registration: pending.writer_registration,
                    session_id: pending.session_id,
                    pane_id: pending.pane_id,
                    source: pending.attr.source,
                    identity_verified: pending.attr.identity_verified,
                    target_generation: pending.attr.target_generation,
                    outcome,
                },
            );
        } else {
            state.poisoned = true;
        }
    }

    fn begin_pty_flush(&self) -> bool {
        let mut state = self.lock_state();
        if let Some(next) = state.in_flight_flushes.checked_add(1) {
            state.in_flight_flushes = next;
            true
        } else {
            state.poisoned = true;
            false
        }
    }

    /// 在单次持锁下原子结算本 writer 全部未 flush 写操作（或独立失败 flush）并递减
    /// `in_flight_flushes`，确保并发 `cursor()` 不会在结算与退栈之间看到伪静止态。
    #[allow(clippy::too_many_arguments)]
    fn complete_pty_flush(
        &self,
        unflushed: &mut Vec<u64>,
        succeeded: bool,
        counted_in_flight: bool,
        writer_registration: &str,
        session_id: &str,
        pane_id: Option<&str>,
        standalone_attr: PtyWriteAttribution,
    ) {
        let mut state = self.lock_state();
        if unflushed.is_empty() {
            if !succeeded {
                if let Some(id) = state.next_id.checked_add(1) {
                    state.next_id = id;
                    let writer_registration = sanitize_token(writer_registration);
                    let session_id = sanitize_token(session_id);
                    let pane_id = pane_id.and_then(|p| valid_opaque_token(p).then(|| p.to_owned()));
                    self.push_event(
                        &mut state,
                        AuditEventKind::PtyWrite {
                            id,
                            writer_registration: writer_registration.clone(),
                            session_id: session_id.clone(),
                            pane_id: pane_id.clone(),
                            source: standalone_attr.source,
                            identity_verified: standalone_attr.identity_verified,
                            target_generation: standalone_attr.target_generation.clone(),
                            outcome: AuditWriteOutcome::Started,
                        },
                    );
                    self.push_event(
                        &mut state,
                        AuditEventKind::PtyWrite {
                            id,
                            writer_registration,
                            session_id,
                            pane_id,
                            source: standalone_attr.source,
                            identity_verified: standalone_attr.identity_verified,
                            target_generation: standalone_attr.target_generation,
                            outcome: AuditWriteOutcome::Uncertain,
                        },
                    );
                } else {
                    state.poisoned = true;
                }
            }
        } else {
            let outcome = if succeeded {
                AuditWriteOutcome::Flushed
            } else {
                AuditWriteOutcome::Uncertain
            };
            for id in unflushed.drain(..) {
                self.finish_pending_in_state(&mut state, id, outcome);
            }
        }
        if counted_in_flight {
            if let Some(next) = state.in_flight_flushes.checked_sub(1) {
                state.in_flight_flushes = next;
            } else {
                state.poisoned = true;
            }
        }
    }

    fn drop_pty_writer(
        &self,
        unflushed: &mut Vec<u64>,
        writer_registration: &str,
        session_id: &str,
        pane_id: Option<&str>,
    ) {
        let mut state = self.lock_state();
        // 先把所有未 flush 写入结算为 Uncertain，再记录 WriterDropped，绝不提前报 Flushed。
        for id in unflushed.drain(..) {
            self.finish_pending_in_state(&mut state, id, AuditWriteOutcome::Uncertain);
        }
        let writer_registration = sanitize_token(writer_registration);
        let session_id = sanitize_token(session_id);
        let pane_id = pane_id.and_then(|p| valid_opaque_token(p).then(|| p.to_owned()));
        self.push_event(
            &mut state,
            AuditEventKind::PtyWrite {
                id: 0,
                writer_registration,
                session_id,
                pane_id,
                source: AuditWriteSource::Unattributed,
                identity_verified: false,
                target_generation: None,
                outcome: AuditWriteOutcome::WriterDropped,
            },
        );
    }

    pub fn start_pty_write(
        &self,
        writer_registration: &str,
        session_id: &str,
        pane_id: Option<&str>,
        attr: PtyWriteAttribution,
    ) -> u64 {
        let mut state = self.lock_state();
        if state.pending.len() >= self.capacity {
            state.poisoned = true;
            return 0;
        }
        let Some(id) = state.next_id.checked_add(1) else {
            state.poisoned = true;
            return 0;
        };
        state.next_id = id;
        let writer_registration = sanitize_token(writer_registration);
        let session_id = sanitize_token(session_id);
        let pane_id = pane_id.and_then(|p| valid_opaque_token(p).then(|| p.to_owned()));
        state.pending.insert(
            id,
            PendingWrite {
                writer_registration: writer_registration.clone(),
                session_id: session_id.clone(),
                pane_id: pane_id.clone(),
                attr: attr.clone(),
            },
        );
        self.push_event(
            &mut state,
            AuditEventKind::PtyWrite {
                id,
                writer_registration,
                session_id,
                pane_id,
                source: attr.source,
                identity_verified: attr.identity_verified,
                target_generation: attr.target_generation,
                outcome: AuditWriteOutcome::Started,
            },
        );
        id
    }

    pub fn finish_pty_write(&self, id: u64, outcome: AuditWriteOutcome) {
        let mut state = self.lock_state();
        self.finish_pending_in_state(&mut state, id, outcome);
    }

    pub fn record_pty_writer_dropped(
        &self,
        writer_registration: &str,
        session_id: &str,
        pane_id: Option<&str>,
    ) {
        let mut state = self.lock_state();
        let writer_registration = sanitize_token(writer_registration);
        let session_id = sanitize_token(session_id);
        let pane_id = pane_id.and_then(|p| valid_opaque_token(p).then(|| p.to_owned()));
        self.push_event(
            &mut state,
            AuditEventKind::PtyWrite {
                id: 0,
                writer_registration,
                session_id,
                pane_id,
                source: AuditWriteSource::Unattributed,
                identity_verified: false,
                target_generation: None,
                outcome: AuditWriteOutcome::WriterDropped,
            },
        );
    }

    pub fn record_non_pty_effect(&self, kind: NonPtyEffectKind) {
        let mut state = self.lock_state();
        self.push_event(&mut state, AuditEventKind::NonPtyEffect { kind });
    }

    pub fn record_gateway_cli_request(&self, agent_id: &str) {
        let agent_id = sanitize_token(agent_id);
        let mut state = self.lock_state();
        self.push_event(&mut state, AuditEventKind::GatewayExternalCli { agent_id });
    }

    pub fn record_tui_idle_emit(&self, pane_id: &str) {
        let pane_id = sanitize_token(pane_id);
        let mut state = self.lock_state();
        self.push_event(&mut state, AuditEventKind::TuiIdleEmit { pane_id });
    }

    pub fn window(&self, start: &AuditCursor, end: &AuditCursor) -> AuditWindow {
        let state = self.lock_state();
        let available = state
            .events
            .front()
            .map(|e| e.seq.saturating_sub(1))
            .unwrap_or(state.seq);
        let events: Vec<AuditEvent> = state
            .events
            .iter()
            .filter(|e| e.seq > start.seq && e.seq <= end.seq)
            .cloned()
            .collect();
        let complete = !state.poisoned
            && start.ring_id == self.ring_id
            && end.ring_id == self.ring_id
            && start.seq <= end.seq
            && end.seq <= state.seq
            && start.seq >= available
            && !start.in_flight
            && !end.in_flight
            && events.iter().all(|e| match &e.kind {
                AuditEventKind::PtyWrite {
                    writer_registration,
                    session_id,
                    ..
                } => !writer_registration.is_empty() && !session_id.is_empty(),
                AuditEventKind::NonPtyEffect { .. } => true,
                AuditEventKind::GatewayExternalCli { agent_id } => !agent_id.is_empty(),
                AuditEventKind::TuiIdleEmit { pane_id } => !pane_id.is_empty(),
            });
        AuditWindow { complete, events }
    }
}

static GLOBAL: OnceLock<Arc<SafetyAuditRing>> = OnceLock::new();

pub fn global() -> &'static Arc<SafetyAuditRing> {
    GLOBAL.get_or_init(|| Arc::new(SafetyAuditRing::new(8192)))
}

pub fn record_non_pty_effect(kind: NonPtyEffectKind) {
    global().record_non_pty_effect(kind);
}

pub fn record_gateway_cli_request(agent_id: &str) {
    global().record_gateway_cli_request(agent_id);
}

pub fn record_tui_idle_emit(pane_id: &str) {
    global().record_tui_idle_emit(pane_id);
}

thread_local! {
    static CURRENT_ATTR: RefCell<Option<PtyWriteAttribution>> = const { RefCell::new(None) };
}

struct AttributionGuard {
    previous: Option<PtyWriteAttribution>,
}

impl Drop for AttributionGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        let _ = CURRENT_ATTR.try_with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

pub fn with_pty_write_attribution<R>(attr: PtyWriteAttribution, f: impl FnOnce() -> R) -> R {
    let previous = CURRENT_ATTR.with(|cell| cell.borrow_mut().replace(attr));
    let _guard = AttributionGuard { previous };
    f()
}

pub fn current_pty_write_attribution() -> PtyWriteAttribution {
    CURRENT_ATTR
        .try_with(|cell| cell.borrow().clone())
        .ok()
        .flatten()
        .unwrap_or_else(PtyWriteAttribution::unattributed)
}

pub struct AuditPtyWriter {
    inner: Box<dyn Write + Send>,
    ring: Arc<SafetyAuditRing>,
    writer_registration: String,
    session_id: String,
    pane_id: Option<String>,
    /// 已 `write()` 返回正字节数但尚未经 `flush()` 确认落盘的审计写 ID。
    unflushed: Vec<u64>,
}

impl AuditPtyWriter {
    pub fn new(
        inner: Box<dyn Write + Send>,
        writer_registration: String,
        session_id: String,
        pane_id: Option<String>,
    ) -> Self {
        Self::with_ring(
            inner,
            Arc::clone(global()),
            writer_registration,
            session_id,
            pane_id,
        )
    }

    pub fn with_ring(
        inner: Box<dyn Write + Send>,
        ring: Arc<SafetyAuditRing>,
        writer_registration: String,
        session_id: String,
        pane_id: Option<String>,
    ) -> Self {
        Self {
            inner,
            ring,
            writer_registration,
            session_id,
            pane_id,
            unflushed: Vec::new(),
        }
    }
}

struct WritePanicGuard<'a> {
    ring: &'a SafetyAuditRing,
    id: Option<u64>,
}

impl Drop for WritePanicGuard<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.ring.finish_pty_write(id, AuditWriteOutcome::Uncertain);
        }
    }
}

struct FlushGuard<'a> {
    ring: &'a SafetyAuditRing,
    unflushed: &'a mut Vec<u64>,
    writer_registration: &'a str,
    session_id: &'a str,
    pane_id: Option<&'a str>,
    standalone_attr: Option<PtyWriteAttribution>,
    counted_in_flight: bool,
    active: bool,
}

impl FlushGuard<'_> {
    fn finish(mut self, succeeded: bool) {
        self.active = false;
        let attr = self
            .standalone_attr
            .take()
            .unwrap_or_else(PtyWriteAttribution::unattributed);
        self.ring.complete_pty_flush(
            self.unflushed,
            succeeded,
            self.counted_in_flight,
            self.writer_registration,
            self.session_id,
            self.pane_id,
            attr,
        );
    }
}

impl Drop for FlushGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let attr = self
                .standalone_attr
                .take()
                .unwrap_or_else(PtyWriteAttribution::unattributed);
            self.ring.complete_pty_flush(
                self.unflushed,
                false,
                self.counted_in_flight,
                self.writer_registration,
                self.session_id,
                self.pane_id,
                attr,
            );
        }
    }
}

impl Write for AuditPtyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return self.inner.write(buf);
        }
        let attr = current_pty_write_attribution();
        let id = self.ring.start_pty_write(
            &self.writer_registration,
            &self.session_id,
            self.pane_id.as_deref(),
            attr,
        );
        let mut guard = WritePanicGuard {
            ring: &self.ring,
            id: Some(id),
        };
        let mut result = self.inner.write(buf);
        let mut retries = 0u8;
        while let Err(ref e) = result {
            if e.kind() != io::ErrorKind::Interrupted || retries >= 8 {
                break;
            }
            retries += 1;
            result = self.inner.write(buf);
        }
        let id = guard.id.take().expect("write guard must still own id");
        drop(guard);
        match &result {
            Ok(0) => self.ring.finish_pty_write(id, AuditWriteOutcome::Zero),
            Ok(_) => {
                // 不提前标记 `Flushed`：保留在 `ring.pending` 中直到 `flush()` 成功
                //（或 `flush()` 失败 / `Drop` 时结算为 `Uncertain`）。
                self.unflushed.push(id);
            }
            Err(_) => self.ring.finish_pty_write(id, AuditWriteOutcome::Uncertain),
        }
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        let standalone_attr = current_pty_write_attribution();
        let counted_in_flight = self.ring.begin_pty_flush();
        let guard = FlushGuard {
            ring: &self.ring,
            unflushed: &mut self.unflushed,
            writer_registration: &self.writer_registration,
            session_id: &self.session_id,
            pane_id: self.pane_id.as_deref(),
            standalone_attr: Some(standalone_attr),
            counted_in_flight,
            active: true,
        };
        let result = self.inner.flush();
        guard.finish(result.is_ok());
        result
    }
}

impl Drop for AuditPtyWriter {
    fn drop(&mut self) {
        self.ring.drop_pty_writer(
            &mut self.unflushed,
            &self.writer_registration,
            &self.session_id,
            self.pane_id.as_deref(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REG_A: &str = "00000000-0000-4000-8000-000000000001";
    const REG_B: &str = "00000000-0000-4000-8000-000000000002";
    const SESS_A: &str = "00000000-0000-4000-8000-000000000011";
    const SESS_B: &str = "00000000-0000-4000-8000-000000000022";

    struct FailingWriter {
        fail_flush: bool,
        fail_write: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                Err(io::Error::other("simulated partial io"))
            } else {
                Ok(buf.len())
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                Err(io::Error::other("simulated flush io"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn attributed_pty_write_records_started_and_flushed_with_exact_scope() {
        let ring = Arc::new(SafetyAuditRing::new(32));
        let mut writer = AuditPtyWriter::with_ring(
            Box::new(Vec::<u8>::new()),
            ring.clone(),
            REG_A.into(),
            SESS_A.into(),
            Some("pane-1".into()),
        );
        let start = ring.cursor();
        with_pty_write_attribution(
            PtyWriteAttribution {
                source: AuditWriteSource::DirectUi,
                identity_verified: true,
                target_generation: Some("42:100".into()),
            },
            || {
                writer.write_all(b"hello").unwrap();
                writer.flush().unwrap();
            },
        );
        let end = ring.cursor();
        let window = ring.window(&start, &end);
        assert!(window.complete);
        assert_eq!(window.events.len(), 2);
        match &window.events[0].kind {
            AuditEventKind::PtyWrite {
                writer_registration,
                session_id,
                pane_id,
                source,
                identity_verified,
                target_generation,
                outcome,
                ..
            } => {
                assert_eq!(writer_registration, REG_A);
                assert_eq!(session_id, SESS_A);
                assert_eq!(pane_id.as_deref(), Some("pane-1"));
                assert_eq!(*source, AuditWriteSource::DirectUi);
                assert!(*identity_verified);
                assert_eq!(target_generation.as_deref(), Some("42:100"));
                assert_eq!(*outcome, AuditWriteOutcome::Started);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(matches!(
            window.events[1].kind,
            AuditEventKind::PtyWrite {
                outcome: AuditWriteOutcome::Flushed,
                ..
            }
        ));
    }

    #[test]
    fn unattributed_raw_write_is_still_captured_as_unattributed() {
        let ring = Arc::new(SafetyAuditRing::new(32));
        let mut writer = AuditPtyWriter::with_ring(
            Box::new(Vec::<u8>::new()),
            ring.clone(),
            REG_A.into(),
            SESS_A.into(),
            Some("pane-1".into()),
        );
        let start = ring.cursor();
        writer.write_all(b"bypass").unwrap();
        writer.flush().unwrap();
        let end = ring.cursor();
        let window = ring.window(&start, &end);
        assert!(window.complete);
        assert_eq!(window.events.len(), 2);
        assert!(matches!(
            window.events[0].kind,
            AuditEventKind::PtyWrite {
                source: AuditWriteSource::Unattributed,
                identity_verified: false,
                target_generation: None,
                outcome: AuditWriteOutcome::Started,
                ..
            }
        ));
    }

    #[test]
    fn io_write_and_flush_errors_record_uncertain_never_zero() {
        let ring = Arc::new(SafetyAuditRing::new(32));
        let mut write_fail = AuditPtyWriter::with_ring(
            Box::new(FailingWriter {
                fail_write: true,
                fail_flush: false,
            }),
            ring.clone(),
            REG_A.into(),
            SESS_A.into(),
            Some("pane-1".into()),
        );
        let start = ring.cursor();
        assert!(write_fail.write_all(b"x").is_err());
        let mid = ring.cursor();
        let w1 = ring.window(&start, &mid);
        assert!(w1.complete);
        assert!(matches!(
            w1.events.last().map(|e| &e.kind),
            Some(AuditEventKind::PtyWrite {
                outcome: AuditWriteOutcome::Uncertain,
                ..
            })
        ));

        let mut flush_fail = AuditPtyWriter::with_ring(
            Box::new(FailingWriter {
                fail_write: false,
                fail_flush: true,
            }),
            ring.clone(),
            REG_A.into(),
            SESS_A.into(),
            Some("pane-1".into()),
        );
        assert!(flush_fail.flush().is_err());
        let end = ring.cursor();
        let w2 = ring.window(&mid, &end);
        assert!(w2.complete);
        assert!(w2.events.iter().any(|e| matches!(
            e.kind,
            AuditEventKind::PtyWrite {
                outcome: AuditWriteOutcome::Uncertain,
                ..
            }
        )));
    }

    #[test]
    fn dropping_pty_writer_records_writer_dropped_event() {
        let ring = Arc::new(SafetyAuditRing::new(32));
        let writer = AuditPtyWriter::with_ring(
            Box::new(Vec::<u8>::new()),
            ring.clone(),
            REG_B.into(),
            SESS_B.into(),
            Some("pane-2".into()),
        );
        let start = ring.cursor();
        drop(writer);
        let end = ring.cursor();
        let window = ring.window(&start, &end);
        assert!(window.complete);
        assert_eq!(window.events.len(), 1);
        assert!(matches!(
            &window.events[0].kind,
            AuditEventKind::PtyWrite {
                writer_registration,
                session_id,
                outcome: AuditWriteOutcome::WriterDropped,
                ..
            } if writer_registration == REG_B && session_id == SESS_B
        ));
    }

    #[test]
    fn overflow_inflight_and_cross_ring_cursors_fail_closed() {
        let ring = Arc::new(SafetyAuditRing::new(2));
        let other = Arc::new(SafetyAuditRing::new(2));
        let a = ring.cursor();
        let id = ring.start_pty_write(
            REG_A,
            SESS_A,
            Some("p1"),
            PtyWriteAttribution::unattributed(),
        );
        let inflight = ring.cursor();
        assert!(!ring.window(&a, &inflight).complete);
        ring.finish_pty_write(id, AuditWriteOutcome::Flushed);
        let b = ring.cursor();
        assert!(ring.window(&a, &b).complete);
        assert!(!ring.window(&b, &a).complete);
        assert!(!ring.window(&a, &other.cursor()).complete);

        ring.record_non_pty_effect(NonPtyEffectKind::RunShell);
        ring.record_non_pty_effect(NonPtyEffectKind::ControlGrant);
        let c = ring.cursor();
        assert!(!ring.window(&a, &c).complete);
        let recent = ring.window(&b, &c);
        assert!(recent.complete);
        assert_eq!(recent.events.len(), 2);
    }

    #[test]
    fn nested_attribution_restores_previous_even_on_panic() {
        let outer = PtyWriteAttribution {
            source: AuditWriteSource::DirectUi,
            identity_verified: true,
            target_generation: Some("1:10".into()),
        };
        let inner = PtyWriteAttribution {
            source: AuditWriteSource::VerifyWaitKey,
            identity_verified: true,
            target_generation: Some("2:20".into()),
        };
        with_pty_write_attribution(outer.clone(), || {
            assert_eq!(current_pty_write_attribution(), outer);
            let caught = std::panic::catch_unwind(|| {
                with_pty_write_attribution(inner.clone(), || {
                    assert_eq!(current_pty_write_attribution(), inner);
                    panic!("boom");
                });
            });
            assert!(caught.is_err());
            assert_eq!(current_pty_write_attribution(), outer);
        });
        assert_eq!(
            current_pty_write_attribution(),
            PtyWriteAttribution::unattributed()
        );
    }

    struct BlockingFlushWriter {
        entered_tx: std::sync::mpsc::Sender<()>,
        release_rx: std::sync::mpsc::Receiver<()>,
        fail_flush: bool,
    }

    impl Write for BlockingFlushWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let _ = self.entered_tx.send(());
            let _ = self.release_rx.recv();
            if self.fail_flush {
                Err(io::Error::other("simulated blocking flush error"))
            } else {
                Ok(())
            }
        }
    }

    struct PanickingWriter {
        panic_on_write: bool,
        panic_on_flush: bool,
    }

    impl Write for PanickingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.panic_on_write {
                panic!("simulated write panic");
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.panic_on_flush {
                panic!("simulated flush panic");
            }
            Ok(())
        }
    }

    fn pty_outcomes(events: &[AuditEvent]) -> Vec<AuditWriteOutcome> {
        events
            .iter()
            .filter_map(|e| match e.kind {
                AuditEventKind::PtyWrite { outcome, .. } => Some(outcome),
                _ => None,
            })
            .collect()
    }

    /// #40：`write_all` 之后、`flush()` 之前与阻塞在 `flush()` 内部期间窗口必须保持
    /// `complete == false`；`flush()` 返回 `Err` 后结算为 `[Started, Uncertain]` 且零 `Flushed`。
    #[test]
    fn blocking_flush_error_stays_in_flight_until_flush_completes_and_never_emits_flushed() {
        let ring = Arc::new(SafetyAuditRing::new(32));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut writer = AuditPtyWriter::with_ring(
            Box::new(BlockingFlushWriter {
                entered_tx,
                release_rx,
                fail_flush: true,
            }),
            ring.clone(),
            REG_A.into(),
            SESS_A.into(),
            Some("pane-1".into()),
        );

        let start = ring.cursor();
        writer.write_all(b"pending-bytes").unwrap();
        // `write_all` 与 `flush()` 之间仍处于 in-flight，绝不可提前标 Flushed 或 complete。
        let gap_cursor = ring.cursor();
        assert!(
            !ring.window(&start, &gap_cursor).complete,
            "unflushed write must keep cursor in_flight before flush()"
        );

        let handle = std::thread::spawn(move || {
            let res = writer.flush();
            (writer, res)
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("worker must enter flush()");
        let mid_flush_cursor = ring.cursor();
        assert!(
            !ring.window(&start, &mid_flush_cursor).complete,
            "blocked flush() must keep cursor in_flight"
        );
        release_tx.send(()).unwrap();
        let (_writer, flush_res) = handle.join().unwrap();
        assert!(flush_res.is_err());

        let end = ring.cursor();
        let window = ring.window(&start, &end);
        assert!(window.complete);
        let outcomes = pty_outcomes(&window.events);
        assert_eq!(
            outcomes,
            vec![AuditWriteOutcome::Started, AuditWriteOutcome::Uncertain]
        );
        assert!(!outcomes.contains(&AuditWriteOutcome::Flushed));
    }

    /// #40：独立阻塞 `flush()`（无论最终 `Ok` 还是 `Err`）在阻塞期间均必须使 `complete == false`。
    #[test]
    fn standalone_blocking_flush_marks_in_flight_for_both_ok_and_err() {
        // (1) 独立 flush 最终 Ok：阻塞期间 complete == false；返回后 complete == true 且 0 事件。
        {
            let ring = Arc::new(SafetyAuditRing::new(32));
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let mut writer = AuditPtyWriter::with_ring(
                Box::new(BlockingFlushWriter {
                    entered_tx,
                    release_rx,
                    fail_flush: false,
                }),
                ring.clone(),
                REG_A.into(),
                SESS_A.into(),
                Some("pane-1".into()),
            );
            let start = ring.cursor();
            let handle = std::thread::spawn(move || {
                let res = writer.flush();
                (writer, res)
            });
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("standalone ok flush entered");
            let mid = ring.cursor();
            assert!(!ring.window(&start, &mid).complete);
            release_tx.send(()).unwrap();
            let (_writer, res) = handle.join().unwrap();
            assert!(res.is_ok());
            let end = ring.cursor();
            let window = ring.window(&start, &end);
            assert!(window.complete);
            assert!(window.events.is_empty());
        }

        // (2) 独立 flush 最终 Err：阻塞期间 complete == false；返回后 complete == true 且 [Started, Uncertain]。
        {
            let ring = Arc::new(SafetyAuditRing::new(32));
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let mut writer = AuditPtyWriter::with_ring(
                Box::new(BlockingFlushWriter {
                    entered_tx,
                    release_rx,
                    fail_flush: true,
                }),
                ring.clone(),
                REG_A.into(),
                SESS_A.into(),
                Some("pane-1".into()),
            );
            let start = ring.cursor();
            let handle = std::thread::spawn(move || {
                let res = writer.flush();
                (writer, res)
            });
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("standalone err flush entered");
            let mid = ring.cursor();
            assert!(!ring.window(&start, &mid).complete);
            release_tx.send(()).unwrap();
            let (_writer, res) = handle.join().unwrap();
            assert!(res.is_err());
            let end = ring.cursor();
            let window = ring.window(&start, &end);
            assert!(window.complete);
            let outcomes = pty_outcomes(&window.events);
            assert_eq!(
                outcomes,
                vec![AuditWriteOutcome::Started, AuditWriteOutcome::Uncertain]
            );
            assert!(!outcomes.contains(&AuditWriteOutcome::Flushed));
        }
    }

    /// #40：未调用 `flush()` 即 Drop 时，Drop 之前 `complete == false`；Drop 之后
    /// `complete == true`，按顺序记录 `[Started, Uncertain, WriterDropped]` 且零 `Flushed`。
    #[test]
    fn dropping_unflushed_writer_settles_pending_writes_to_uncertain_before_writer_dropped() {
        let ring = Arc::new(SafetyAuditRing::new(32));
        let mut writer = AuditPtyWriter::with_ring(
            Box::new(Vec::<u8>::new()),
            ring.clone(),
            REG_B.into(),
            SESS_B.into(),
            Some("pane-2".into()),
        );
        let start = ring.cursor();
        writer.write_all(b"never-flushed").unwrap();
        let before_drop = ring.cursor();
        assert!(!ring.window(&start, &before_drop).complete);

        drop(writer);
        let after_drop = ring.cursor();
        let window = ring.window(&start, &after_drop);
        assert!(window.complete);
        let outcomes = pty_outcomes(&window.events);
        assert_eq!(
            outcomes,
            vec![
                AuditWriteOutcome::Started,
                AuditWriteOutcome::Uncertain,
                AuditWriteOutcome::WriterDropped,
            ]
        );
        assert!(!outcomes.contains(&AuditWriteOutcome::Flushed));
    }

    /// #40：底层 `write()` 或 `flush()` panic 时，RAII 守卫必须把在途写/flush 结算为
    /// `Uncertain` 并归零 `in_flight_flushes`，不留下卡死的 pending 条目。
    #[test]
    fn panicking_write_and_flush_settle_pending_to_uncertain_via_raii_guards() {
        // (1) write panic
        {
            let ring = Arc::new(SafetyAuditRing::new(32));
            let mut writer = AuditPtyWriter::with_ring(
                Box::new(PanickingWriter {
                    panic_on_write: true,
                    panic_on_flush: false,
                }),
                ring.clone(),
                REG_A.into(),
                SESS_A.into(),
                Some("pane-1".into()),
            );
            let start = ring.cursor();
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = writer.write(b"boom");
            }));
            assert!(caught.is_err());
            let end = ring.cursor();
            let window = ring.window(&start, &end);
            assert!(window.complete);
            assert_eq!(
                pty_outcomes(&window.events),
                vec![AuditWriteOutcome::Started, AuditWriteOutcome::Uncertain]
            );
        }

        // (2) write ok + flush panic
        {
            let ring = Arc::new(SafetyAuditRing::new(32));
            let mut writer = AuditPtyWriter::with_ring(
                Box::new(PanickingWriter {
                    panic_on_write: false,
                    panic_on_flush: true,
                }),
                ring.clone(),
                REG_A.into(),
                SESS_A.into(),
                Some("pane-1".into()),
            );
            let start = ring.cursor();
            writer.write_all(b"buffered").unwrap();
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = writer.flush();
            }));
            assert!(caught.is_err());
            let end = ring.cursor();
            let window = ring.window(&start, &end);
            assert!(window.complete);
            assert_eq!(
                pty_outcomes(&window.events),
                vec![AuditWriteOutcome::Started, AuditWriteOutcome::Uncertain]
            );
        }
    }
}
