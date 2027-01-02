#![allow(dead_code)]
//! L5b1 契约底座：无误杀托管 PTY UI 输出派发器与可取消 EOF 排空句柄。
//!
//! 跨平台纯逻辑模块：与后端 `PtyEntry.session.alive` 彻底解耦，确保 `detach_shell_ui`
//! 静默释放信用且零 `"eof"`，真实 `SessionExited` 排空尾帧并在消费者失联时可取消唤醒。

use base64::Engine as _;
use kaya_core::pty::agy_status::AgyQueryIdentity;
use kaya_core::pty::dispatcher::{run_dispatcher_gated, CreditGate};
use kaya_core::pty::parser_credit::ParserCreditLedger;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Condvar, Mutex};

#[derive(Clone)]
pub(crate) struct UiActivationGate(Arc<(Mutex<u8>, Condvar)>);
impl UiActivationGate {
    fn new(v: u8) -> Self {
        Self(Arc::new((Mutex::new(v), Condvar::new())))
    }
    pub(crate) fn activate(&self) -> bool {
        let mut s = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
        if *s == 0 {
            *s = 1;
            self.0 .1.notify_all();
        }
        *s == 1
    }
    pub(crate) fn cancel(&self) {
        *self.0 .0.lock().unwrap_or_else(|e| e.into_inner()) = 2;
        self.0 .1.notify_all();
    }
    pub(crate) fn is_active(&self) -> bool {
        *self.0 .0.lock().unwrap_or_else(|e| e.into_inner()) == 1
    }
    pub(crate) fn is_cancelled(&self) -> bool {
        *self.0 .0.lock().unwrap_or_else(|e| e.into_inner()) == 2
    }
    fn wait_active(&self) -> bool {
        let mut s = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
        while *s == 0 {
            s = self.0 .1.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        *s == 1
    }
}

/// 跨进程输出帧发送端抽象（生产绑定 `AppHandle::emit("shell:output", ...)`，单测可注入收集器）。
#[derive(Clone)]
pub(crate) struct HostedUiEvent {
    pub session_id: String,
    pub kind: String,
    pub data: String,
    pub seq: Option<String>,
    pub raw_bytes: Option<String>,
    pub agy_query: Option<AgyQueryIdentity>,
}

pub(crate) type HostedUiEmitFn = Arc<dyn Fn(HostedUiEvent) -> Result<(), ()> + Send + Sync>;
pub(crate) const HOSTED_UI_CHANNEL_BOUND: usize = 256;

/// `finish_eof()` 后可取消的排空句柄：正常消费排空发 `"eof"`，失联时 `cancel()`/drop 立即清账唤醒。
pub(crate) struct HostedUiDrainHandle {
    gui_session_id: String,
    detached: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    gate: UiActivationGate,
    ledger: Arc<ParserCreditLedger>,
    #[cfg(test)]
    worker: Option<std::thread::JoinHandle<()>>,
}

impl HostedUiDrainHandle {
    pub(crate) fn is_finished(&self) -> bool {
        self.finished.load(SeqCst)
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.gate.is_cancelled()
    }

    pub(crate) fn cancel(mut self) {
        self.cancel_in_place();
    }

    fn cancel_in_place(&mut self) {
        if !self.finished.load(SeqCst) {
            self.detached.store(true, SeqCst);
            self.gate.cancel();
            self.ledger.close_session(&self.gui_session_id);
        }
    }

    #[cfg(test)]
    pub(crate) fn join_worker(mut self) {
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }

    #[cfg(test)]
    pub(crate) fn cancel_and_join(mut self) {
        self.cancel_in_place();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for HostedUiDrainHandle {
    fn drop(&mut self) {
        self.cancel_in_place();
    }
}

/// 单次 `AttachUi` 的有界 UI 派发通道：独立 `ui_alive`/`detached` 与后端存活解耦。
pub(crate) struct HostedUiDispatcher {
    pub gui_session_id: String,
    pub min_host_seq: u64,
    generation: u64,
    tx: Option<mpsc::SyncSender<Vec<u8>>>,
    detached: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    gate: UiActivationGate,
    handed_off: bool,
    ledger: Arc<ParserCreditLedger>,
    emit_fn: HostedUiEmitFn,
    #[cfg(test)]
    worker: Option<std::thread::JoinHandle<()>>,
}

impl HostedUiDispatcher {
    pub(crate) fn spawn(
        gui_session_id: String,
        min_host_seq: u64,
        ledger: Arc<ParserCreditLedger>,
        emit_fn: HostedUiEmitFn,
    ) -> Result<Self, String> {
        Self::spawn_with_bound(
            gui_session_id,
            min_host_seq,
            HOSTED_UI_CHANNEL_BOUND,
            ledger,
            emit_fn,
        )
    }

    pub(crate) fn spawn_with_bound(
        gui_session_id: String,
        min_host_seq: u64,
        bound: usize,
        ledger: Arc<ParserCreditLedger>,
        emit_fn: HostedUiEmitFn,
    ) -> Result<Self, String> {
        Self::spawn_opt(gui_session_id, min_host_seq, bound, false, ledger, emit_fn)
    }

    pub(crate) fn spawn_staged_with_bound(
        sid: String,
        min_seq: u64,
        bound: usize,
        ledger: Arc<ParserCreditLedger>,
        emit: HostedUiEmitFn,
    ) -> Result<Self, String> {
        Self::spawn_opt(sid, min_seq, bound, true, ledger, emit)
    }

    fn spawn_opt(
        sid: String,
        min_seq: u64,
        bound: usize,
        staged: bool,
        ledger: Arc<ParserCreditLedger>,
        emit: HostedUiEmitFn,
    ) -> Result<Self, String> {
        Self::spawn_with_spawner(sid, min_seq, bound, staged, ledger, emit, |f| {
            std::thread::Builder::new()
                .name("pty-host-ui-disp".into())
                .spawn(f)
        })
    }

    fn spawn_with_spawner(
        gui_session_id: String,
        min_host_seq: u64,
        bound: usize,
        staged: bool,
        ledger: Arc<ParserCreditLedger>,
        emit_fn: HostedUiEmitFn,
        spawner: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>>,
    ) -> Result<Self, String> {
        let generation = ledger.begin_dispatcher_generation(&gui_session_id);
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(bound.max(1));
        let detached = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let gate = UiActivationGate::new(u8::from(!staged));
        let (det_d, fin_d, gate_d, sid_d, led_d, emit_d) = (
            Arc::clone(&detached),
            Arc::clone(&finished),
            gate.clone(),
            gui_session_id.clone(),
            Arc::clone(&ledger),
            Arc::clone(&emit_fn),
        );
        let handle = match spawner(Box::new(move || {
            if !gate_d.wait_active() {
                led_d.close_session_if_generation(&sid_d, generation);
                fin_d.store(true, SeqCst);
                return;
            }
            let ui_alive = Arc::new(AtomicBool::new(true));
            run_dispatcher_gated(
                rx,
                ui_alive,
                CreditGate::SuspendableLedger {
                    ledger: led_d,
                    session_id: sid_d.clone(),
                    generation,
                },
                |chunk, kind, credit| {
                    if det_d.load(SeqCst) {
                        return Ok(());
                    }
                    emit_d(HostedUiEvent {
                        session_id: sid_d.clone(),
                        kind: kind.to_owned(),
                        data: base64::engine::general_purpose::STANDARD.encode(chunk),
                        seq: credit.map(|c| c.seq.to_string()),
                        raw_bytes: credit.map(|c| c.raw_bytes.to_string()),
                        agy_query: None,
                    })
                },
            );
            fin_d.store(true, SeqCst);
        })) {
            Ok(h) => h,
            Err(_) => {
                ledger.close_session_if_generation(&gui_session_id, generation);
                return Err("hosted_ui_dispatcher_spawn_failed".to_owned());
            }
        };
        #[cfg(not(test))]
        drop(handle);
        Ok(Self {
            gui_session_id,
            min_host_seq,
            generation,
            tx: Some(tx),
            detached,
            finished,
            gate,
            handed_off: false,
            ledger,
            emit_fn,
            #[cfg(test)]
            worker: Some(handle),
        })
    }

    pub(crate) fn activation_gate(&self) -> UiActivationGate {
        self.gate.clone()
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished.load(SeqCst)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.gate.is_active()
    }

    /// 非阻塞投递实时输出；返回 `false` 表示通道满/已闭，调用方应对本窗格非破坏性 UI 解绑。
    pub(crate) fn push_output(&self, host_seq: u64, data: Vec<u8>) -> bool {
        if host_seq <= self.min_host_seq || data.is_empty() || self.detached.load(SeqCst) {
            return true;
        }
        self.tx.as_ref().is_some_and(|tx| tx.try_send(data).is_ok())
    }

    /// Fresh-create 初始输出帧（绕过 `min_host_seq` 过滤，用于 `CreateSession -> AttachUi`
    /// 间隙已产生的提示符字节优先送达新 UI）。
    pub(crate) fn push_initial_bytes(&self, data: Vec<u8>) -> bool {
        if data.is_empty() || self.detached.load(SeqCst) {
            return true;
        }
        self.tx.as_ref().is_some_and(|tx| tx.try_send(data).is_ok())
    }

    pub(crate) fn emit_agy_query(&self, query: AgyQueryIdentity) {
        if self.detached.load(SeqCst) || !self.gate.is_active() {
            return;
        }
        let _ = (self.emit_fn)(HostedUiEvent {
            session_id: self.gui_session_id.clone(),
            kind: "agy_query".to_owned(),
            data: String::new(),
            seq: None,
            raw_bytes: None,
            agy_query: Some(query),
        });
    }

    /// 主动解绑 UI（`detach_shell_ui` / 重连替换）：静默终止派发器、归还全部信用、零 `"eof"`。
    pub(crate) fn detach(mut self) {
        self.detach_in_place();
    }

    /// 溢出临时挂起 UI：仅挂起本代次派发器并释放未决信用，保留 `ParserCreditLedger` 单调 `next_seq` 与 `consumer`。
    pub(crate) fn detach_preserving_ledger_seq(
        mut self,
    ) -> (String, Arc<ParserCreditLedger>, HostedUiEmitFn) {
        self.handed_off = true;
        self.detached.store(true, SeqCst);
        self.ledger
            .suspend_generation(&self.gui_session_id, self.generation);
        self.gate.cancel();
        drop(self.tx.take());
        #[cfg(test)]
        drop(self.worker.take());
        (
            std::mem::take(&mut self.gui_session_id),
            Arc::clone(&self.ledger),
            Arc::clone(&self.emit_fn),
        )
    }

    fn detach_in_place(&mut self) {
        self.handed_off = true;
        self.detached.store(true, SeqCst);
        self.gate.cancel();
        self.ledger.close_session(&self.gui_session_id);
        drop(self.tx.take());
    }

    #[cfg(test)]
    pub(crate) fn detach_and_join(mut self) {
        self.detach_in_place();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }

    /// 宿主会话真实退出（`SessionExited`）：放行尾帧排空与 `"eof"`，返回可取消句柄防止卡死。
    pub(crate) fn finish_eof(mut self) -> HostedUiDrainHandle {
        self.handed_off = true;
        drop(self.tx.take());
        HostedUiDrainHandle {
            gui_session_id: self.gui_session_id.clone(),
            detached: Arc::clone(&self.detached),
            finished: Arc::clone(&self.finished),
            gate: self.gate.clone(),
            ledger: Arc::clone(&self.ledger),
            #[cfg(test)]
            worker: self.worker.take(),
        }
    }
}

impl Drop for HostedUiDispatcher {
    fn drop(&mut self) {
        if !self.handed_off {
            self.detach_in_place();
        }
    }
}

#[cfg(test)]
#[path = "hosted_ui_test.rs"]
mod tests;
