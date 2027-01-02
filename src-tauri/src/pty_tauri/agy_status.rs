//! 桌面端每条 PTY 的 AGY 只读展示出口。

use super::{
    classify_dispatch_outcome, input_reply, recovery_flag, InputDeliveryError, InputReceipt,
    PtyEntry, PtyState, TerminalInputSource, UserInputResult, WriteToShellArgs,
    USER_WRITE_DOMAIN_BUSY_CODE,
};
use kaya_core::agents::instance::InstanceIdentity;
use kaya_core::pty::agy_status::{
    AgyDisplayStatus, AgyOscCandidate, AgyQueryReceipt, AgyTurnStatus, TERMINAL_REPLY,
};
use kaya_core::pty::pane_writer::{UserInputTicket, WriteError};
use kaya_core::pty::TerminalWriterStore;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AgyStatus {
    session_id: String,
    generation: Option<String>,
    revision: String,
    state: Option<AgyTurnStatus>,
}

impl AgyStatus {
    fn new(session_id: &str, status: AgyDisplayStatus) -> Self {
        Self {
            session_id: session_id.to_owned(),
            generation: status.owner.map(|owner| owner.generation()),
            revision: status.revision.to_string(),
            state: status.state,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AgyStatusEvent {
    tab_id: String,
    #[serde(flatten)]
    status: AgyStatus,
}

impl AgyStatusEvent {
    pub(crate) fn tab_id(&self) -> &str {
        &self.tab_id
    }

    pub(crate) fn state(&self) -> Option<kaya_core::pty::agy_status::AgyTurnStatus> {
        self.status.state
    }
}

#[cfg(unix)]
fn current_fd(
    writers: &TerminalWriterStore,
    tab_id: &str,
    alive: &Arc<AtomicBool>,
) -> Option<kaya_core::pty::FgDetectFd> {
    let (_, registered, fd) = writers.handles(tab_id)?;
    (Arc::ptr_eq(alive, &registered) && alive.load(Ordering::SeqCst)).then_some(fd)
}

pub(super) fn sample_candidate(
    writers: &TerminalWriterStore,
    tab_id: &str,
    alive: &Arc<AtomicBool>,
) -> Option<AgyOscCandidate> {
    #[cfg(unix)]
    return kaya_core::pty::agy_status::sample_osc7501_candidate(&current_fd(
        writers, tab_id, alive,
    )?);
    // ConPTY 目前无法证明接收报文时的真实前台。
    #[cfg(not(unix))]
    {
        let _ = (writers, tab_id, alive);
        None
    }
}

#[cfg(unix)]
fn sample_owner(
    writers: &TerminalWriterStore,
    tab_id: &str,
    alive: &Arc<AtomicBool>,
) -> Option<InstanceIdentity> {
    kaya_core::pty::agy_status::sample_osc7501_owner(&current_fd(writers, tab_id, alive)?)
}

/// 使用原 session 的 FIFO 票；最终身份校验发生在实际写线程的 writer 锁内。
#[allow(clippy::too_many_arguments)]
pub(super) fn deliver_reply(
    state: &PtyState,
    receipt: InputReceipt,
    mut ticket: UserInputTicket,
    args: WriteToShellArgs,
    completion: tauri::ipc::Channel<UserInputResult>,
    _sequence: u64,
    deadline: Instant,
) {
    let correct_shape = args.terminal_report
        && args.input_source == Some(TerminalInputSource::XtermReply)
        && args.launch.is_none()
        && !args.manual_cancel
        && !args.require_shell_idle
        && args.data == TERMINAL_REPLY;
    let query = args
        .agy_query
        .as_ref()
        .filter(|_| correct_shape)
        .and_then(|identity| receipt.agy_display.try_lock()?.claim_query(identity));
    #[cfg(all(test, unix))]
    let test_sample = state.input_sample_override.clone();
    #[cfg(all(test, unix))]
    let test_peer = test_sample.is_some();
    #[cfg(not(all(test, unix)))]
    let test_peer = false;
    let same_peer = move |query: &AgyQueryReceipt, fd: &kaya_core::pty::FgDetectFd| {
        #[cfg(all(test, unix))]
        if let Some(test_sample) = &test_sample {
            return test_sample(_sequence, false) == Some((query.owner(), false));
        }
        query.matches_foreground(fd)
    };
    let domain = receipt.domain.clone();
    let expected = query.as_ref().and_then(|query| {
        (receipt.alive.load(Ordering::SeqCst) && same_peer(query, &receipt.fd))
            .then(|| ticket.input_target(Some(Some(query.owner().generation()))))
            .flatten()
    });
    let (Some(query), Some(expected)) = (query, expected) else {
        ticket.finish_rejected_without_quarantine();
        let code = USER_WRITE_DOMAIN_BUSY_CODE;
        let _ = completion.send(input_reply(
            Some(&domain),
            code,
            recovery_flag(code, Some(&domain)),
        ));
        return;
    };
    let writers = state.terminal_writers.clone();
    let cancellation = ticket.cancellation();
    tauri::async_runtime::spawn(async move {
        let task = tauri::async_runtime::spawn_blocking(move || {
            let current = || {
                receipt.alive.load(Ordering::SeqCst)
                    && receipt.agy_display.lock().query_is_current(&query)
            };
            if !current()
                || (!test_peer
                    && !query.verify_peer(|| current() && same_peer(&query, &receipt.fd)))
                || !current()
            {
                ticket.finish_rejected_without_quarantine();
                return Err(InputDeliveryError::RejectedBeforeWrite);
            }
            let _lease = ticket
                .acquire_until(deadline)
                .map_err(|_| InputDeliveryError::Busy)?;
            let owner = receipt.clone();
            let result = ticket.write_checked_terminal_report(
                &receipt.writer,
                TERMINAL_REPLY.as_bytes(),
                deadline,
                &expected,
                move || {
                    same_peer(&query, &owner.fd)
                        && owner
                            .agy_display
                            .try_lock()
                            .is_some_and(|slot| slot.query_is_current(&query))
                        && owner.alive.load(Ordering::SeqCst)
                        && owner.tab_id.as_deref().is_some_and(|pane| {
                            writers.try_matches_current_writer(pane, &owner.domain, &owner.writer)
                                == Some(true)
                        })
                },
            );
            match result {
                Ok(()) => {
                    ticket.finish(true);
                    Ok(())
                }
                Err(WriteError::TerminalReportRejected) => {
                    ticket.finish_rejected_without_quarantine();
                    Err(InputDeliveryError::RejectedBeforeWrite)
                }
                Err(_) => {
                    ticket.finish(false);
                    Err(InputDeliveryError::Busy)
                }
            }
        });
        let (code, quarantine) = classify_dispatch_outcome(
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), task).await,
        );
        if quarantine {
            cancellation.cancel();
        }
        let _ = completion.send(input_reply(
            Some(&domain),
            code,
            recovery_flag(code, Some(&domain)),
        ));
    });
}

// ConPTY 当前只提供会话进程树，无法证明收到报文时的真实前台。
#[cfg(not(unix))]
pub(super) fn sample_owner(
    _writers: &TerminalWriterStore,
    _tab_id: &str,
    _alive: &Arc<AtomicBool>,
) -> Option<InstanceIdentity> {
    None
}

fn current_entries(entries: &[PtyEntry]) -> impl Iterator<Item = (&str, &PtyEntry)> {
    let mut seen = HashSet::new();
    entries.iter().rev().filter_map(move |entry| {
        let pane_id = entry.tab_id.as_deref()?;
        seen.insert(pane_id).then_some((pane_id, entry))
    })
}

impl PtyState {
    pub(crate) fn agy_status_snapshot(&self) -> HashMap<String, AgyStatus> {
        current_entries(&self.sessions.lock())
            .filter(|(_, entry)| entry.session.alive.load(Ordering::SeqCst))
            .filter_map(|(tab_id, entry)| {
                let slot = entry.agy_display.lock().current()?;
                Some((tab_id.to_owned(), AgyStatus::new(&entry.session.id, slot)))
            })
            .collect()
    }

    pub(crate) fn reconcile_agy_status<'a>(
        &self,
        confirmed: impl IntoIterator<Item = (&'a str, &'a str, &'a Arc<AtomicBool>)>,
    ) -> Vec<AgyStatusEvent> {
        self.reconcile_agy_status_with(confirmed, |tab, alive| {
            sample_owner(&self.terminal_writers, tab, alive)
        })
    }

    pub(crate) fn reconcile_agy_status_with<'a>(
        &self,
        confirmed: impl IntoIterator<Item = (&'a str, &'a str, &'a Arc<AtomicBool>)>,
        mut owner_for: impl FnMut(&str, &Arc<AtomicBool>) -> Option<InstanceIdentity>,
    ) -> Vec<AgyStatusEvent> {
        let owners: HashMap<_, _> = confirmed
            .into_iter()
            .filter_map(|(tab, generation, alive)| {
                let owner = owner_for(tab, alive)?;
                (owner.generation() == generation).then_some((tab, (owner, alive)))
            })
            .collect();
        // 结构锁只用于对账和内存发布；OS 采样和 Tauri emit 均在外侧。
        current_entries(&self.sessions.lock())
            .filter_map(|(tab_id, entry)| {
                let owner = owners
                    .get(tab_id)
                    .filter(|(_, alive)| {
                        Arc::ptr_eq(alive, &entry.session.alive)
                            && entry.session.alive.load(Ordering::SeqCst)
                    })
                    .map(|(owner, _)| *owner);
                let status = entry.agy_display.lock().reconcile(owner)?;
                Some(AgyStatusEvent {
                    tab_id: tab_id.to_owned(),
                    status: AgyStatus::new(&entry.session.id, status),
                })
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "agy_status_test.rs"]
mod test_support;

#[cfg(test)]
mod tests {
    use super::*;
    use kaya_core::pty::agy_status::AgyOscFilter;
    use kaya_core::pty::{PaneWriteDomain, PtySession};
    use parking_lot::Mutex;
    use portable_pty::{native_pty_system, PtySize};

    fn add_pty(
        state: &PtyState,
        pane_id: &str,
        session_id: &str,
    ) -> Arc<Mutex<kaya_core::pty::agy_status::AgyDisplay>> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let writer = pair.master.take_writer().unwrap();
        let agy_display = Arc::new(Mutex::new(Default::default()));
        state.sessions.lock().push(PtyEntry {
            launch: None,
            session: PtySession {
                id: session_id.into(),
                master: pair.master,
                writer: Arc::new(Mutex::new(writer)),
                alive: Arc::new(AtomicBool::new(true)),
            },
            agy_display: agy_display.clone(),
            tab_id: Some(pane_id.into()),
            scrollback_enabled: Arc::new(AtomicBool::new(false)),
            child: Mutex::new(None),
            zdotdir: Mutex::new(None),
            domain: PaneWriteDomain::new(),
            hosted_shell_pid: None,
            hosted_pane_id: None,
            #[cfg(unix)]
            hosted_fg_fd: None,
        });
        agy_display
    }

    #[test]
    fn snapshot_and_clear_event_only_serialize_the_current_pty_status() {
        let state = PtyState::default();
        let record = |slot: &Mutex<kaya_core::pty::agy_status::AgyDisplay>, data: &[u8]| {
            let owner = InstanceIdentity {
                pid: 120,
                started_at: 901,
            };
            let (_, report) = AgyOscFilter::default().strip(data, || Some(owner));
            let mut slot = slot.lock();
            slot.record(report.unwrap());
            slot.reconcile(Some(owner));
        };
        let old = add_pty(&state, "pane", "old");
        let other = add_pty(&state, "other", "other-session");
        record(&old, b"\x1b]7501;state=done:msg=NoWire\x07");
        record(&other, b"\x1b]7501;state=working\x07");
        assert_eq!(
            serde_json::to_value(&state.agy_status_snapshot()["pane"]).unwrap(),
            serde_json::json!({"session_id": "old", "generation": "120:901", "revision": "1", "state": "done"}),
        );
        let new = add_pty(&state, "pane", "new");
        record(&old, b"\x1b]7501;state=error\x07"); // 旧 reader 仍在收尾时绝不串入。
        assert!(!state.agy_status_snapshot().contains_key("pane"));
        record(&new, b"\x1b]7501;state=blocked\x07");
        let snapshot = state.agy_status_snapshot();
        assert_eq!(snapshot["pane"].state, Some(AgyTurnStatus::Waiting));
        assert_eq!(snapshot["pane"].session_id, "new");
        assert_eq!(snapshot["other"].state, Some(AgyTurnStatus::Working));

        let events = state.reconcile_agy_status([]);
        let clear = events.iter().find(|event| event.tab_id == "pane").unwrap();
        assert_eq!(
            serde_json::to_value(clear).unwrap(),
            serde_json::json!({"tab_id": "pane", "session_id": "new", "generation": null, "revision": "2", "state": null}),
        );
    }
}
