use kaya_pty_protocol::{
    AgyWireQuery, AgyWireStatus, HostEvent, HostSessionId, Osc7501Event, ScrollbackOffset,
};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Instant;

pub const VT_SCROLLBACK_ROWS: usize = 1000;
pub const DETACHED_RING_CAP_BYTES: usize = 2 * 1024 * 1024;
pub const PRIMARY_SNAPSHOT_CAP_BYTES: usize = 512 * 1024;
pub const MIN_COLS: u16 = 10;
pub const MIN_ROWS: u16 = 5;

pub type EventSink = Arc<dyn Fn(HostEvent) -> bool + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FgCandidate {
    pub pid: i32,
    pub started_at: u64,
    pub exe: Option<String>,
}

pub struct UiAttachSnapshot {
    pub snapshot_seq: u64,
    pub primary_scrollback_tail: Vec<u8>,
    pub vt_state_snapshot: Vec<u8>,
    pub agy_status: Option<AgyWireStatus>,
    pub size_changed: bool,
}

struct UiSlot {
    id: u64,
    sink: EventSink,
}

pub struct VtState {
    parser: vt100::Parser,
    pub cols: u16,
    pub rows: u16,
    pub host_seq: u64,
    detached_ring: VecDeque<u8>,
    agy_status: Option<(AgyWireStatus, Instant)>,
    ui: Option<UiSlot>,
    next_ui_id: u64,
    #[cfg(test)]
    inject_ingest_panic: bool,
    #[cfg(test)]
    inject_attach_panic: bool,
}

impl VtState {
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(MIN_COLS);
        let rows = rows.max(MIN_ROWS);
        Self {
            parser: vt100::Parser::new(rows, cols, VT_SCROLLBACK_ROWS),
            cols,
            rows,
            host_seq: 0,
            detached_ring: VecDeque::new(),
            agy_status: None,
            ui: None,
            next_ui_id: 1,
            #[cfg(test)]
            inject_ingest_panic: false,
            #[cfg(test)]
            inject_attach_panic: false,
        }
    }

    pub fn alternate_screen(&self) -> bool {
        self.parser.screen().alternate_screen()
    }

    pub fn screen_text(&self) -> String {
        self.parser.screen().contents()
    }

    pub fn agy_status_snapshot(&self) -> Option<AgyWireStatus> {
        self.agy_status.as_ref().map(|(s, at)| {
            let mut copy = s.clone();
            copy.age_ms = at.elapsed().as_millis() as u64;
            copy
        })
    }

    pub fn set_size(&mut self, cols: u16, rows: u16) {
        self.cols = cols.max(MIN_COLS);
        self.rows = rows.max(MIN_ROWS);
        self.parser.screen_mut().set_size(self.rows, self.cols);
    }

    fn reset_parser(&mut self) {
        self.parser = vt100::Parser::new(self.rows, self.cols, VT_SCROLLBACK_ROWS);
    }

    pub fn ingest(
        &mut self,
        host_session_id: &HostSessionId,
        visible: Vec<u8>,
        osc_events: Vec<Osc7501Event<FgCandidate>>,
        offset: ScrollbackOffset,
    ) -> (Option<(u64, EventSink)>, Vec<HostEvent>) {
        let mut out = Vec::new();
        if !visible.is_empty() {
            self.host_seq += 1;
            let seq = self.host_seq;
            #[cfg(test)]
            let force_panic = std::mem::take(&mut self.inject_ingest_panic);
            #[cfg(not(test))]
            let force_panic = false;
            let res = catch_unwind(AssertUnwindSafe(|| {
                assert!(!force_panic, "injected ingest panic");
                self.parser.process(&visible);
            }));
            if res.is_err() {
                self.reset_parser();
            }
            if self.ui.is_none() {
                push_bounded_ring(&mut self.detached_ring, &visible, DETACHED_RING_CAP_BYTES);
            } else {
                out.push(HostEvent::OutputChunk {
                    host_session_id: host_session_id.clone(),
                    host_seq: seq,
                    data: visible,
                    offset,
                });
            }
        }
        for ev in osc_events {
            self.host_seq += 1;
            let seq = self.host_seq;
            match ev {
                Osc7501Event::Status { candidate, status } => {
                    let wire = AgyWireStatus {
                        owner_pid: candidate.pid,
                        owner_started_at: candidate.started_at,
                        status,
                        host_seq: seq,
                        age_ms: 0,
                    };
                    self.agy_status = Some((wire.clone(), Instant::now()));
                    out.push(HostEvent::AgyStatus {
                        host_session_id: host_session_id.clone(),
                        status: wire,
                    });
                }
                Osc7501Event::Query { candidate } => {
                    out.push(HostEvent::AgyQuery {
                        host_session_id: host_session_id.clone(),
                        query: AgyWireQuery {
                            query_id: uuid::Uuid::new_v4().to_string(),
                            candidate_pid: candidate.pid,
                            candidate_started_at: candidate.started_at,
                            candidate_exe: candidate.exe,
                            host_seq: seq,
                            age_ms: 0,
                        },
                    });
                }
            }
        }
        let slot = self.ui.as_ref().map(|u| (u.id, Arc::clone(&u.sink)));
        (slot, out)
    }

    pub fn attach_ui(&mut self, cols: u16, rows: u16, sink: EventSink) -> (u64, UiAttachSnapshot) {
        self.attach_ui_with_cap(cols, rows, sink, PRIMARY_SNAPSHOT_CAP_BYTES)
    }

    pub(crate) fn attach_ui_with_cap(
        &mut self,
        cols: u16,
        rows: u16,
        sink: EventSink,
        primary_cap_bytes: usize,
    ) -> (u64, UiAttachSnapshot) {
        let cols = cols.max(MIN_COLS);
        let rows = rows.max(MIN_ROWS);
        let snapshot_seq = self.host_seq;
        #[cfg(test)]
        let force_panic = std::mem::take(&mut self.inject_attach_panic);
        #[cfg(not(test))]
        let force_panic = false;
        let snap_res = catch_unwind(AssertUnwindSafe(|| {
            if force_panic {
                self.parser.screen_mut().set_scrollback(usize::MAX);
                panic!("injected attach panic");
            }
            let primary =
                extract_primary_scrollback_tail(&mut self.parser, rows, primary_cap_bytes);
            let screen = self.parser.screen();
            let mut vt_snap = screen.state_formatted();
            if screen.alternate_screen() {
                vt_snap.splice(0..0, *b"\x1b[?1049h");
            }
            (primary, vt_snap)
        }));
        let (primary_scrollback_tail, vt_state_snapshot) = match snap_res {
            Ok(pair) => pair,
            Err(_) => {
                self.reset_parser();
                (Vec::new(), Vec::new())
            }
        };
        let agy_status = self.agy_status_snapshot();
        let id = self.next_ui_id;
        self.next_ui_id += 1;
        self.ui = Some(UiSlot { id, sink });
        self.detached_ring.clear();
        let size_changed = self.cols != cols || self.rows != rows;
        (
            id,
            UiAttachSnapshot {
                snapshot_seq,
                primary_scrollback_tail,
                vt_state_snapshot,
                agy_status,
                size_changed,
            },
        )
    }

    pub fn detach_ui(&mut self, ui_id: u64) {
        if self.ui.as_ref().is_some_and(|u| u.id == ui_id) {
            self.ui = None;
        }
    }

    pub fn sync_screen_chunk(
        &mut self,
        hs_id: &HostSessionId,
        uid: u64,
        rebind: Option<EventSink>,
        offset: ScrollbackOffset,
        enqueue: impl FnOnce(u64, HostEvent) -> bool,
    ) -> Option<bool> {
        let target_id = match (self.ui.as_ref().map(|u| u.id), &rebind) {
            (Some(cur), None) if cur == uid => cur,
            (None, Some(_)) if self.next_ui_id == uid.saturating_add(1) => self.next_ui_id,
            _ => return None,
        };
        let data = catch_unwind(AssertUnwindSafe(|| {
            let s = self.parser.screen();
            let mut v = s.state_formatted();
            let p: &[u8] = if s.alternate_screen() {
                b"\x1b[?1049h"
            } else {
                b"\x1b[?1049l"
            };
            v.splice(0..0, p.iter().copied());
            v
        }))
        .unwrap_or_else(|_| {
            self.reset_parser();
            b"\x1b[?1049l\x1b[2J\x1b[H".to_vec()
        });
        let next_seq = self.host_seq + 1;
        let ev = HostEvent::OutputChunk {
            host_session_id: hs_id.clone(),
            host_seq: next_seq,
            data,
            offset,
        };
        if !enqueue(target_id, ev) {
            return Some(false);
        }
        self.host_seq = next_seq;
        self.detached_ring.clear();
        if let Some(sink) = rebind {
            self.next_ui_id = target_id + 1;
            self.ui = Some(UiSlot {
                id: target_id,
                sink,
            });
        }
        Some(true)
    }

    pub fn take_ui_sink(&mut self) -> Option<EventSink> {
        self.ui.take().map(|u| u.sink)
    }

    #[cfg(test)]
    pub(crate) fn detached_ring_bytes(&self) -> Vec<u8> {
        self.detached_ring.iter().copied().collect()
    }

    #[cfg(test)]
    pub(crate) fn arm_ingest_panic(&mut self) {
        self.inject_ingest_panic = true;
    }

    #[cfg(test)]
    pub(crate) fn arm_attach_panic(&mut self) {
        self.inject_attach_panic = true;
    }

    #[cfg(test)]
    pub(crate) fn parser_scrollback_offset(&self) -> usize {
        self.parser.screen().scrollback()
    }
}

fn push_bounded_ring(ring: &mut VecDeque<u8>, bytes: &[u8], cap: usize) {
    if bytes.len() >= cap {
        ring.clear();
        ring.extend(&bytes[bytes.len() - cap..]);
    } else {
        let total = ring.len() + bytes.len();
        if total > cap {
            ring.drain(..(total - cap));
        }
        ring.extend(bytes);
    }
}

fn extract_primary_scrollback_tail(
    parser: &mut vt100::Parser,
    target_rows: u16,
    cap_bytes: usize,
) -> Vec<u8> {
    let pad = usize::from(target_rows.saturating_sub(1));
    if parser.screen().alternate_screen() || cap_bytes <= pad {
        return Vec::new();
    }
    let cols = parser.screen().size().1;
    parser.screen_mut().set_scrollback(usize::MAX);
    let total = parser.screen().scrollback();
    let row_budget = cap_bytes - pad;
    let mut rows_rev: Vec<(Vec<u8>, bool)> = Vec::new();
    let mut used = 0usize;
    for offset in 1..=total {
        parser.screen_mut().set_scrollback(offset);
        if let Some(row) = parser.screen().rows_formatted(0, cols).next() {
            let has_sgr = row.contains(&0x1b);
            let need = row.len() + if has_sgr { 5 } else { 2 };
            if used + need > row_budget {
                break;
            }
            used += need;
            rows_rev.push((row, has_sgr));
        }
    }
    parser.screen_mut().set_scrollback(0);
    if rows_rev.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(used + pad);
    for (row, has_sgr) in rows_rev.into_iter().rev() {
        out.extend_from_slice(&row);
        out.extend_from_slice(if has_sgr { b"\x1b[m\r\n" } else { b"\r\n" });
    }
    out.resize(out.len() + pad, b'\n');
    out
}

#[cfg(target_os = "macos")]
pub fn process_started_at(pid: i32) -> u64 {
    if pid <= 0 {
        return 0;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let rc = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut _,
            size,
        )
    };
    if rc == size {
        (info.pbi_start_tvsec << 20) | (info.pbi_start_tvusec / 1000)
    } else {
        0
    }
}

#[cfg(not(target_os = "macos"))]
pub fn process_started_at(_pid: i32) -> u64 {
    0
}

#[cfg(unix)]
pub(crate) fn sample_fg_candidate_with(
    mut read_pgrp: impl FnMut() -> i32,
    mut read_started_at: impl FnMut(i32) -> u64,
    mut read_exe: impl FnMut(i32) -> Option<String>,
) -> Option<FgCandidate> {
    let pid = read_pgrp();
    if pid <= 0 {
        return None;
    }
    let started_at = read_started_at(pid);
    if started_at == 0 {
        return None;
    }
    let exe = read_exe(pid);
    // TOCTOU 复核：采完 exe 后再次确认前台进程组与启动时间未切换。
    if read_pgrp() != pid || read_started_at(pid) != started_at {
        return None;
    }
    Some(FgCandidate {
        pid,
        started_at,
        exe,
    })
}

#[cfg(unix)]
pub fn sample_fg_candidate(raw_fd: Option<std::os::fd::RawFd>) -> Option<FgCandidate> {
    let fd = raw_fd.filter(|&fd| fd >= 0)?;
    sample_fg_candidate_with(
        || unsafe { libc::tcgetpgrp(fd) },
        process_started_at,
        |pid| {
            #[cfg(target_os = "macos")]
            {
                let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
                let n = unsafe {
                    libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut _, buf.len() as u32)
                };
                if n <= 0 || (n as usize) > buf.len() {
                    return None;
                }
                let slice = &buf[..n as usize];
                let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                (end > 0).then(|| String::from_utf8_lossy(&slice[..end]).into_owned())
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = pid;
                None
            }
        },
    )
}
