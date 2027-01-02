use crate::pty_os::{self, ChildState, ZdotdirGuard};
use crate::scrollback::{ScrollbackFile, DEFAULT_SCROLLBACK_CAP_BYTES};
use crate::vt_state::{EventSink, FgCandidate, UiAttachSnapshot, VtState, MIN_COLS, MIN_ROWS};
use kaya_pty_protocol::{
    AgyWireStatus, HostErrorCode, HostEvent, HostSessionId, Osc7501Stripper, PaneId,
    ScrollbackFenceInfo, ScrollbackOffset, ScrollbackRangeChunk, SessionSummary,
};
use parking_lot::Mutex;
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use std::io::{ErrorKind, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

pub struct SpawnSpec {
    pub pane_id: PaneId,
    pub host_session_id: HostSessionId,
    pub shell: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub zdotdir_path: Option<PathBuf>,
    pub cols: u16,
    pub rows: u16,
    pub scrollback_enabled: bool,
    pub scrollback_cap_bytes: Option<u64>,
}

pub struct BackendSeed {
    pub shell_pid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    pub screen_text: String,
    pub has_alt_screen: bool,
    pub offset: ScrollbackOffset,
    pub agy_status: Option<AgyWireStatus>,
}

struct BusyGuard<'a>(&'a AtomicU64);
impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, SeqCst);
    }
}

fn io_err<E>(_: E) -> HostErrorCode {
    HostErrorCode::IoFatal
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

pub struct HostSession {
    pub pane_id: PaneId,
    pub host_session_id: HostSessionId,
    pub shell_pid: Option<u32>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<pty_os::PtyWriter>>,
    wake_tx: Mutex<pty_os::WakeTx>,
    child_state: Mutex<ChildState>,
    alive: AtomicBool,
    reader_busy_seq: AtomicU64,
    enqueued_bytes: AtomicU64,
    flushed_bytes: AtomicU64,
    scrollback: Mutex<(ScrollbackFile, bool)>,
    vt: Mutex<VtState>,
}

impl HostSession {
    pub fn spawn(
        spec: SpawnSpec,
        terminal_dir: PathBuf,
        on_lifecycle: EventSink,
    ) -> Result<Arc<Self>, HostErrorCode> {
        let mut zdot_guard = ZdotdirGuard(spec.zdotdir_path);
        let (cols, rows) = (spec.cols.max(MIN_COLS), spec.rows.max(MIN_ROWS));
        let cap = spec
            .scrollback_cap_bytes
            .unwrap_or(DEFAULT_SCROLLBACK_CAP_BYTES);
        let sb_path = terminal_dir.join(format!("{}.log", spec.pane_id.as_str()));
        let sb = ScrollbackFile::open_with_cap(sb_path, cap).map_err(io_err)?;
        let pair = native_pty_system()
            .openpty(pty_size(cols, rows))
            .map_err(io_err)?;
        let reader = pair.master.try_clone_reader().map_err(io_err)?;
        let poll_fd = pty_os::make_poll_fd(pair.master.as_ref())?;
        let (wake_rx, wake_tx) = pty_os::make_wake_pipe()?;
        let writer = pty_os::make_pty_writer(pair.master.as_ref(), &wake_rx)?;

        let mut cmd = CommandBuilder::new(&spec.shell);
        cmd.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            cmd.cwd(cwd);
        }
        spec.env.iter().for_each(|(k, v)| cmd.env(k, v));
        let child = pair.slave.spawn_command(cmd).map_err(io_err)?;
        drop(pair.slave);

        let session = Arc::new(Self {
            pane_id: spec.pane_id,
            host_session_id: spec.host_session_id,
            shell_pid: child.process_id(),
            master: Mutex::new(Some(pair.master)),
            writer: Mutex::new(Some(writer)),
            wake_tx: Mutex::new(wake_tx),
            child_state: Mutex::new(ChildState {
                child: Some(child),
                zdotdir: zdot_guard.0.take(),
            }),
            alive: AtomicBool::new(true),
            reader_busy_seq: AtomicU64::new(0),
            enqueued_bytes: AtomicU64::new(0),
            flushed_bytes: AtomicU64::new(0),
            scrollback: Mutex::new((sb, spec.scrollback_enabled)),
            vt: Mutex::new(VtState::new(cols, rows)),
        });
        let s = Arc::clone(&session);
        if std::thread::Builder::new()
            .name("pty-host-reader".into())
            .spawn(move || run_reader_loop(s, reader, poll_fd, wake_rx, on_lifecycle))
            .is_err()
        {
            session.close_and_reap(Duration::from_millis(500));
            return Err(HostErrorCode::IoFatal);
        }
        Ok(session)
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(SeqCst)
    }

    pub fn summary(&self) -> SessionSummary {
        let vt = self.vt.lock();
        SessionSummary {
            pane_id: self.pane_id.clone(),
            host_session_id: self.host_session_id.clone(),
            shell_pid: self.shell_pid,
            alive: self.is_alive(),
            cols: vt.cols,
            rows: vt.rows,
            has_alt_screen: vt.alternate_screen(),
        }
    }

    #[cfg(unix)]
    pub fn dup_master_fd(&self) -> Result<std::os::fd::OwnedFd, HostErrorCode> {
        let master = self.master.lock();
        if !self.is_alive() {
            return Err(HostErrorCode::SessionClosed);
        }
        pty_os::make_poll_fd(master.as_deref().ok_or(HostErrorCode::SessionClosed)?)
    }

    pub fn backend_seed(&self) -> BackendSeed {
        let offset = self.scrollback.lock().0.offset();
        let vt = self.vt.lock();
        BackendSeed {
            shell_pid: self.shell_pid,
            cols: vt.cols,
            rows: vt.rows,
            screen_text: vt.screen_text(),
            has_alt_screen: vt.alternate_screen(),
            offset,
            agy_status: vt.agy_status_snapshot(),
        }
    }

    pub fn attach_ui(
        &self,
        cols: u16,
        rows: u16,
        sink: EventSink,
    ) -> Result<(u64, UiAttachSnapshot), HostErrorCode> {
        self.attach_ui_with_hook(cols, rows, sink, |_, _| {})
    }

    pub fn attach_ui_with_hook(
        &self,
        cols: u16,
        rows: u16,
        sink: EventSink,
        on_attached: impl FnOnce(u64, u64),
    ) -> Result<(u64, UiAttachSnapshot), HostErrorCode> {
        let master = self.master.lock();
        let mut vt = self.vt.lock();
        if !self.is_alive() {
            return Err(HostErrorCode::SessionClosed);
        }
        let m = master.as_deref().ok_or(HostErrorCode::SessionClosed)?;
        let (ui_id, snap) = vt.attach_ui(cols, rows, sink);
        if snap.size_changed {
            if let Err(e) = resize_locked(m, &mut vt, cols, rows) {
                vt.detach_ui(ui_id);
                return Err(e);
            }
        }
        on_attached(ui_id, snap.snapshot_seq);
        Ok((ui_id, snap))
    }

    pub fn detach_ui(&self, ui_id: u64) {
        self.vt.lock().detach_ui(ui_id);
    }

    pub fn sync_ui_screen(
        &self,
        uid: u64,
        rebind: Option<EventSink>,
        guard: impl FnOnce() -> bool,
        enqueue: impl FnOnce(u64, HostEvent) -> bool,
    ) -> Option<bool> {
        let off = self.scrollback.lock().0.offset();
        let mut vt = self.vt.lock();
        if !self.is_alive() || !guard() {
            return None;
        }
        let did_rebind = rebind.is_some();
        let (id, ev) = vt.sync_screen_chunk(&self.host_session_id, uid, rebind, off)?;
        let sent = enqueue(id, ev);
        if !sent && did_rebind {
            vt.detach_ui(id);
        }
        Some(sent)
    }

    pub fn write_input(&self, bytes: &[u8]) -> Result<(), HostErrorCode> {
        let mut w = self.writer.lock();
        if !self.is_alive() {
            return Err(HostErrorCode::SessionClosed);
        }
        pty_os::write_pty(w.as_mut().ok_or(HostErrorCode::SessionClosed)?, bytes)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), HostErrorCode> {
        let master = self.master.lock();
        let mut vt = self.vt.lock();
        if !self.is_alive() {
            return Err(HostErrorCode::SessionClosed);
        }
        let m = master.as_deref().ok_or(HostErrorCode::SessionClosed)?;
        resize_locked(m, &mut vt, cols, rows)
    }

    pub fn set_scrollback_persistence(&self, enabled: bool) {
        self.scrollback.lock().1 = enabled;
    }

    pub fn query_scrollback_fence(&self) -> Result<ScrollbackFenceInfo, HostErrorCode> {
        let master = self.master.lock();
        if !self.is_alive() {
            return Err(HostErrorCode::SessionClosed);
        }
        let m = master.as_deref().ok_or(HostErrorCode::SessionClosed)?;
        let b0 = self.reader_busy_seq.load(SeqCst);
        let offset = self.scrollback.lock().0.offset();
        let enqueued_bytes = self.enqueued_bytes.load(SeqCst);
        let flushed_bytes = self.flushed_bytes.load(SeqCst);
        let drained = pty_os::is_pty_drained(m);
        let b1 = self.reader_busy_seq.load(SeqCst);
        if !self.is_alive() {
            return Err(HostErrorCode::SessionClosed);
        }
        Ok(ScrollbackFenceInfo {
            reader_busy_seq: if b0 == b1 && drained { b1 } else { b1 | 1 },
            enqueued_bytes,
            flushed_bytes,
            offset,
        })
    }

    pub fn read_scrollback_range(
        &self,
        baseline: u64,
        max_bytes: usize,
    ) -> Result<ScrollbackRangeChunk, HostErrorCode> {
        self.scrollback
            .lock()
            .0
            .read_range(baseline, max_bytes)
            .map_err(io_err)
    }

    pub fn delete_scrollback(&self) -> Result<(), HostErrorCode> {
        let mut sb = self.scrollback.lock();
        if !self.is_alive() {
            return Err(HostErrorCode::SessionClosed);
        }
        sb.0.delete().map_err(|e| match e.kind() {
            ErrorKind::WouldBlock => HostErrorCode::Busy,
            _ => HostErrorCode::IoFatal,
        })
    }

    pub fn close_and_reap(&self, timeout: Duration) {
        let _ = self.teardown_locked(timeout, true);
    }

    fn teardown_locked(&self, timeout: Duration, explicit_close: bool) -> Option<i32> {
        let mut cs = self.child_state.lock();
        self.alive.store(false, SeqCst);
        let master_owned = self.master.lock().take();
        let fg_pgrp = master_owned.as_deref().and_then(|m| pty_os::fg_pgrp(m));
        if explicit_close {
            let _ = self.vt.lock().take_ui_sink();
        }
        pty_os::trigger_wake(&self.wake_tx);
        *self.writer.lock() = None;
        self.scrollback.lock().0.release_file();
        let code = pty_os::reap_child_locked(
            &mut cs,
            self.shell_pid,
            fg_pgrp,
            master_owned.as_deref(),
            timeout,
            explicit_close,
        );
        drop(master_owned);
        code
    }
}

fn resize_locked(
    m: &(dyn MasterPty + Send),
    vt: &mut VtState,
    cols: u16,
    rows: u16,
) -> Result<(), HostErrorCode> {
    let (c, r) = (cols.max(MIN_COLS), rows.max(MIN_ROWS));
    m.resize(pty_size(c, r)).map_err(io_err)?;
    vt.set_size(c, r);
    Ok(())
}

fn run_reader_loop(
    s: Arc<HostSession>,
    mut reader: Box<dyn Read + Send>,
    poll_fd: pty_os::PollFd,
    wake_rx: pty_os::WakeRx,
    on_lifecycle: EventSink,
) {
    let mut buf = [0u8; 64 * 1024];
    let mut osc = Osc7501Stripper::<FgCandidate>::default();
    while s.is_alive() && pty_os::wait_readable(&poll_fd, &wake_rx) {
        #[cfg(unix)]
        let _busy = {
            s.reader_busy_seq.fetch_add(1, SeqCst);
            BusyGuard(&s.reader_busy_seq)
        };
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
                continue;
            }
            Err(_) => break,
        };
        #[cfg(not(unix))]
        let _busy = {
            s.reader_busy_seq.fetch_add(1, SeqCst);
            BusyGuard(&s.reader_busy_seq)
        };
        if !s.is_alive() {
            break;
        }
        let (visible, osc_events) = osc.strip(&buf[..n], || pty_os::sample_fg(&poll_fd));
        let len = visible.len() as u64;
        let Some(offset) = ({
            let mut sb = s.scrollback.lock();
            if !s.is_alive() {
                None
            } else {
                s.enqueued_bytes.fetch_add(len, SeqCst);
                let enabled = sb.1;
                Some(match sb.0.append(&visible, enabled) {
                    Ok(off) => {
                        s.flushed_bytes.fetch_add(len, SeqCst);
                        off
                    }
                    Err(_) => sb.0.offset(),
                })
            }
        }) else {
            break;
        };
        let (mut ui_slot, out_events) =
            s.vt.lock()
                .ingest(&s.host_session_id, visible, osc_events, offset);
        for ev in out_events {
            match (&ui_slot, matches!(ev, HostEvent::OutputChunk { .. })) {
                (Some((uid, sink)), true) => {
                    if !sink(ev) {
                        s.detach_ui(*uid);
                        ui_slot = None;
                    }
                }
                (Some((uid, sink)), false) => {
                    if !sink(ev.clone()) {
                        s.detach_ui(*uid);
                        ui_slot = None;
                        let _ = on_lifecycle(ev);
                    }
                }
                (None, false) => {
                    let _ = on_lifecycle(ev);
                }
                (None, true) => {}
            }
        }
    }
    drop((reader, poll_fd, wake_rx));
    let exit_code = s.teardown_locked(Duration::from_secs(2), false);
    let exited = HostEvent::SessionExited {
        host_session_id: s.host_session_id.clone(),
        pane_id: s.pane_id.clone(),
        exit_code,
    };
    let ui_sink = s.vt.lock().take_ui_sink();
    if let Some(sink) = ui_sink {
        let _ = sink(exited.clone());
    }
    let _ = on_lifecycle(exited);
}
