use super::*;
use kaya_core::agents::{
    catalog::Catalog,
    instance::{input_instance_for_fd, process_started_at, InstanceIdentity},
    running::{foreground_agent_outcome, DetectOutcome},
};
use kaya_core::pty::{FgDetectFd, PaneWriteDomain, TerminalWriterStore};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(20);
const PREPARED_WINDOW: Duration = Duration::from_secs(60);
pub(super) const NOT_SENT: &str = "agent_launch_not_sent";

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AgentLaunchIdentity {
    attempt_id: String,
    agent_id: String,
}

impl AgentLaunchIdentity {
    fn is_valid(&self) -> bool {
        uuid::Uuid::parse_str(&self.attempt_id)
            .is_ok_and(|id| !id.is_nil() && id.to_string() == self.attempt_id)
            && self.agent_id.len() <= 64
            && !self.agent_id.is_empty()
    }

    pub(super) fn permits(&self, catalog: &Catalog, bytes: &[u8]) -> bool {
        let Some(agent) = catalog
            .agents
            .iter()
            .find(|agent| agent.id == self.agent_id)
        else {
            return false;
        };
        let command = agent.effective_launch_command();
        let Some(token) = crate::agents_tauri::launch_token(&command) else {
            return false;
        };
        bytes.strip_suffix(b"\r") == Some(command.as_bytes())
            && (!agent.is_antigravity_cli()
                || kaya_core::agents::detect::find_agent_runtime_binary(
                    agent,
                    token,
                    &kaya_core::agents::detect::runtime_path(),
                )
                .is_some())
    }
}

pub(super) fn is_terminal_report(data: &str) -> bool {
    if data.len() > 96 {
        return false;
    }
    if matches!(data, "\x1b[I" | "\x1b[O" | "\x1b]7501;?\x1b\\") {
        return true;
    }
    if let Some(body) = data.strip_prefix("\x1b[") {
        let Some((last, params)) = body.as_bytes().split_last() else {
            return false;
        };
        let prefix = params.first().copied().filter(|b| matches!(b, b'?' | b'>'));
        let params = if prefix.is_some() {
            &params[1..]
        } else {
            params
        };
        let params = if *last == b'y' {
            params.strip_suffix(b"$").unwrap_or_default()
        } else {
            params
        };
        let numeric = |part: &[u8]| {
            !part.is_empty() && part.len() <= 5 && part.iter().all(u8::is_ascii_digit)
        };
        let mut numbers = params.split(|b| *b == b';');
        let first = numbers.next().filter(|part| numeric(part));
        let second = numbers.next().filter(|part| numeric(part));
        if params.is_empty() || !params.split(|b| *b == b';').all(numeric) {
            return false;
        }
        // 只承认完整的协商应答；不把通用 CSI 按键、粘贴或 CR 排除出归因。
        return match (*last, prefix) {
            (b'c' | b'y', _) => true,
            (b'u', Some(b'?')) => second.is_none(),
            (b'n', None) => params == b"0",
            (b'n', Some(b'?')) => matches!(params, b"997;1" | b"997;2"),
            (b'R', None | Some(b'?')) => {
                first.is_some() && second.is_some() && numbers.next().is_none()
            }
            _ => false,
        };
    }
    if let Some(body) = data
        .strip_prefix("\x1b]")
        .and_then(|s| s.strip_suffix("\x1b\\"))
    {
        let Some((target, color)) = body.split_once(";rgb:") else {
            return false;
        };
        let valid_target = matches!(target, "10" | "11" | "12")
            || target
                .strip_prefix("4;")
                .is_some_and(|n| n.parse::<u8>().is_ok());
        return valid_target
            && color.split('/').count() == 3
            && color
                .split('/')
                .all(|s| s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    data.strip_prefix("\x1bP>|xterm.js(")
        .and_then(|s| s.strip_suffix(")\x1b\\"))
        .is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        })
}

pub(super) type LaunchRecord = Arc<Mutex<Attempt>>;

pub(super) struct Attempt {
    identity: AgentLaunchIdentity,
    created: Instant,
    state: Status,
}

#[derive(Clone, Copy)]
enum Status {
    Pending,
    Registered,
    Rejected,
    Sent {
        until: Instant,
        observed: Option<InstanceIdentity>,
    },
    Exited(InstanceIdentity),
}

impl Attempt {
    pub(super) fn prepare(identity: AgentLaunchIdentity) -> Option<LaunchRecord> {
        identity.is_valid().then(|| {
            Arc::new(Mutex::new(Self {
                identity,
                created: Instant::now(),
                state: Status::Pending,
            }))
        })
    }

    // 保持原启动记录的首次 observed 状态；只有当前 writer 可证时提示扫描。
    fn accept_observed(
        &mut self,
        until: Instant,
        identity: InstanceIdentity,
        hint: &AtomicBool,
        writer_current: bool,
    ) -> bool {
        self.accept_observed_at(Instant::now(), until, identity, hint, writer_current)
    }

    fn accept_observed_at(
        &mut self,
        now: Instant,
        until: Instant,
        identity: InstanceIdentity,
        hint: &AtomicBool,
        writer_current: bool,
    ) -> bool {
        if now >= until
            || !matches!(self.state, Status::Sent { until: active, observed: None } if active == until)
        {
            return false;
        }
        self.state = Status::Sent {
            until,
            observed: Some(identity),
        };
        if writer_current {
            hint.store(true, Ordering::SeqCst);
        }
        true
    }

    pub(super) fn register(&mut self, identity: &AgentLaunchIdentity) -> bool {
        if &self.identity != identity
            || !matches!(self.state, Status::Pending)
            || self.created.elapsed() > PREPARED_WINDOW
        {
            return false;
        }
        self.state = Status::Registered;
        true
    }
}

#[derive(Serialize)]
pub struct LaunchObservation {
    state: &'static str,
    generation: Option<String>,
}

impl LaunchObservation {
    const UNKNOWN: Self = Self {
        state: "unknown",
        generation: None,
    };
}

pub(super) fn current_pane(
    writers: &TerminalWriterStore,
    pane: &str,
    domain: &Arc<PaneWriteDomain>,
    alive: &AtomicBool,
) -> bool {
    alive.load(Ordering::SeqCst)
        && writers
            .write_domain(pane)
            .is_some_and(|(current, _, _, _)| Arc::ptr_eq(&current, domain))
}

struct Sample {
    foreground: InstanceIdentity,
    agent: Option<(String, InstanceIdentity)>,
}

fn sample(fd: &FgDetectFd, catalog: &Catalog) -> Option<Sample> {
    let before = input_instance_for_fd(fd, catalog)?;
    let agent = match foreground_agent_outcome(fd, catalog) {
        DetectOutcome::Agent(agent) => {
            let started_at = process_started_at(agent.pid);
            if started_at == 0 {
                return None;
            }
            Some((
                agent.agent_id,
                InstanceIdentity {
                    pid: agent.pid,
                    started_at,
                },
            ))
        }
        DetectOutcome::NoAgent => None,
        DetectOutcome::Unavailable => return None,
    };
    let after = input_instance_for_fd(fd, catalog)?;
    if before != after
        || agent
            .as_ref()
            .is_some_and(|(_, id)| process_started_at(id.pid) != id.started_at)
    {
        return None;
    }
    Some(Sample {
        foreground: after,
        agent,
    })
}

fn exited(identity: InstanceIdentity) -> bool {
    #[cfg(unix)]
    {
        // Signal 0 does not send anything; ESRCH is a positive absence result.
        (unsafe { libc::kill(identity.pid, 0) == -1 })
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = identity;
        false
    }
}

pub(super) fn stable_original_shell(
    session: &InputReceipt,
    expected: &str,
    catalog: &Catalog,
) -> bool {
    let identity_is_shell = || {
        input_instance_for_fd(&session.fd, catalog).is_some_and(|identity| {
            Some(identity.pid as u32) == session.shell_pid && identity.generation() == expected
        })
    };
    identity_is_shell()
        && shell_is_idle(
            &session.fd,
            session.shell_pid,
            &kaya_core::llm::driving_roster::ps_snapshot(),
        )
        && identity_is_shell()
}

pub(super) fn observe(
    record: LaunchRecord,
    pane: String,
    session: InputReceipt,
    writers: TerminalWriterStore,
    catalog: Catalog,
    launch_scan_hint: Arc<AtomicBool>,
) {
    let until = Instant::now() + WINDOW;
    record.lock().state = Status::Sent {
        until,
        observed: None,
    };
    tauri::async_runtime::spawn(async move {
        // The real PTY receipt and registered writer stay fixed across samples.
        let runner = Arc::new((record, pane, session, writers, catalog, launch_scan_hint));
        loop {
            let input = runner.clone();
            let more = tauri::async_runtime::spawn_blocking(move || {
                let (record, pane, session, writers, catalog, launch_scan_hint) = &*input;
                let current = || current_pane(writers, pane, &session.domain, &session.alive);
                let Some((_, _, _, fd)) = writers.write_domain(pane) else {
                    return false;
                };
                if !current() {
                    return false;
                }
                let before = record.lock().state;
                let Status::Sent { until, observed } = before else {
                    return false;
                };
                if Instant::now() >= until {
                    return false;
                }
                let observation = sample(&fd, catalog);
                if !current() {
                    return false;
                }
                let mut entry = record.lock();
                if let Some(observed) = observed {
                    if observation.as_ref().is_some_and(|now| {
                        now.foreground != observed
                            && now.agent.as_ref().is_none_or(|(_, id)| *id != observed)
                    }) && exited(observed)
                    {
                        entry.state = Status::Exited(observed);
                        return false;
                    }
                } else if !session.domain.launch_observation_uncontested() {
                    entry.state = Status::Rejected;
                    return false;
                } else if let Some((_, identity)) = observation
                    .and_then(|proof| proof.agent)
                    .filter(|(id, _)| id == &entry.identity.agent_id)
                    .filter(|(_, identity)| Some(identity.pid as u32) != session.shell_pid)
                {
                    let writer_current =
                        writers.current_writer_state(pane, &session.domain, &session.writer)
                            == kaya_core::pty::writer_store::CurrentWriterState::Current;
                    entry.accept_observed(until, identity, launch_scan_hint, writer_current);
                }
                true
            })
            .await
            .unwrap_or(false);
            if !more {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });
}

#[tauri::command]
pub fn agent_launch_observation(
    state: State<'_, PtyState>,
    pane_id: String,
    session_id: String,
    agent_id: String,
    attempt_id: String,
) -> LaunchObservation {
    let Ok(session) = input_receipt(&state, &session_id) else {
        return LaunchObservation::UNKNOWN;
    };
    if session.tab_id.as_deref() != Some(pane_id.as_str())
        || !current_pane(
            &state.terminal_writers,
            &pane_id,
            &session.domain,
            &session.alive,
        )
    {
        return LaunchObservation::UNKNOWN;
    }
    let Some(record) = session.launch else {
        return LaunchObservation::UNKNOWN;
    };
    let record = record.lock();
    if record.identity.agent_id != agent_id || record.identity.attempt_id != attempt_id {
        return LaunchObservation::UNKNOWN;
    }
    match record.state {
        Status::Sent {
            observed: Some(id), ..
        } => LaunchObservation {
            state: "observed",
            generation: Some(id.generation()),
        },
        Status::Exited(id) => LaunchObservation {
            state: "exited",
            generation: Some(id.generation()),
        },
        _ => LaunchObservation::UNKNOWN,
    }
}

/// 仅供隔离测试读取的启动绑定候选；本回执不授权关闭或终止进程。
#[cfg(feature = "isolated-test")]
#[derive(Serialize)]
pub(crate) struct LaunchCleanupBinding {
    pane_id: String,
    agent_id: String,
    generation: String,
    session_id: String,
    writer: String,
    attempt_id: String,
}

#[cfg(feature = "isolated-test")]
fn cleanup_launch_matches(
    record: &LaunchRecord,
    agent: &str,
    attempt: &str,
    generation: &str,
) -> bool {
    let record = record.lock();
    record.identity.agent_id == agent
        && record.identity.attempt_id == attempt
        && matches!(record.state, Status::Sent { observed: Some(id), .. } if id.generation() == generation)
}

/// 不读 observation feed；只采样已观察过的原启动票和当前 PTY/OS 身份。
/// 双采样不是关闭时的原子保证，也不改变正常关闭行为。
#[cfg(feature = "isolated-test")]
#[tauri::command]
pub(crate) async fn verify_launch_cleanup_binding<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    pane_id: String,
    agent_id: String,
    expected_generation: String,
    attempt_id: String,
) -> Option<LaunchCleanupBinding> {
    use tauri::Manager;
    let valid = |s: &str| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
    };
    if !crate::isolated_test::in_memory_backend_allowed(
        &crate::verify_webdriver::gate_for_identifier(&app.config().identifier),
    ) || !["kimi-code", "codex", "claude-code", "opencode"].contains(&agent_id.as_str())
        || !valid(&pane_id)
        || !valid(&expected_generation)
        || !uuid::Uuid::parse_str(&attempt_id)
            .is_ok_and(|id| !id.is_nil() && id.to_string() == attempt_id)
    {
        return None;
    }
    let task = tauri::async_runtime::spawn_blocking(move || {
        let pty = app.state::<PtyState>();
        let catalog = kaya_core::agents::catalog::load_catalog();
        let deadline = Instant::now() + Duration::from_secs(4);
        let before = pty.observation_identity(&pane_id)?;
        let first_receipt = input_receipt(&pty, &before.session_id).ok()?;
        if first_receipt.tab_id.as_deref() != Some(pane_id.as_str()) {
            return None;
        }
        let record = first_receipt.launch.as_ref()?;
        if !cleanup_launch_matches(record, &agent_id, &attempt_id, &expected_generation) {
            return None;
        }
        let first = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &pane_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let last = crate::agent_runtime_config_tauri::sample_instance_info(
            &pty.terminal_writers,
            &pane_id,
            &catalog,
            deadline,
        )
        .ok()?;
        let second_receipt = input_receipt(&pty, &before.session_id).ok()?;
        let after = pty.observation_identity(&pane_id)?;
        if first.tab_id != pane_id
            || last.tab_id != pane_id
            || first.agent_id != agent_id
            || last.agent_id != agent_id
            || first.generation != expected_generation
            || last.generation != expected_generation
            || second_receipt.tab_id.as_deref() != Some(pane_id.as_str())
            || before != after
            || !Arc::ptr_eq(&first_receipt.domain, &second_receipt.domain)
            || !Arc::ptr_eq(&first_receipt.writer, &second_receipt.writer)
            || !second_receipt
                .launch
                .as_ref()
                .is_some_and(|last| Arc::ptr_eq(record, last))
            || !cleanup_launch_matches(record, &agent_id, &attempt_id, &expected_generation)
        {
            return None;
        }
        Some(LaunchCleanupBinding {
            pane_id,
            agent_id,
            generation: expected_generation,
            session_id: before.session_id,
            writer: before.writer_registration,
            attempt_id,
        })
    });
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .ok()?
        .ok()?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "isolated-test")]
    #[test]
    fn cleanup_binding_accepts_only_exact_observed_attempt_and_generation() {
        let id = AgentLaunchIdentity {
            attempt_id: "01234567-89ab-4cde-8f01-23456789abcd".into(),
            agent_id: "codex".into(),
        };
        let record = Attempt::prepare(id.clone()).unwrap();
        let observed = InstanceIdentity {
            pid: 42,
            started_at: 100,
        };
        let generation = observed.generation();
        assert!(!cleanup_launch_matches(
            &record,
            "codex",
            &id.attempt_id,
            &generation
        ));
        record.lock().state = Status::Sent {
            until: Instant::now(),
            observed: Some(observed),
        };
        assert!(cleanup_launch_matches(
            &record,
            "codex",
            &id.attempt_id,
            &generation
        ));
        assert!(!cleanup_launch_matches(
            &record,
            "kimi-code",
            &id.attempt_id,
            &generation
        ));
        assert!(!cleanup_launch_matches(
            &record,
            "codex",
            "11111111-1111-1111-1111-111111111111",
            &generation
        ));
        assert!(!cleanup_launch_matches(
            &record,
            "codex",
            &id.attempt_id,
            "42:101"
        ));
        record.lock().state = Status::Exited(observed);
        assert!(!cleanup_launch_matches(
            &record,
            "codex",
            &id.attempt_id,
            &generation
        ));
    }

    fn hint_attempt(state: Status) -> Attempt {
        Attempt {
            identity: AgentLaunchIdentity {
                attempt_id: "01234567-89ab-4cde-8f01-23456789abcd".into(),
                agent_id: "codex".into(),
            },
            created: Instant::now(),
            state,
        }
    }

    #[test]
    fn first_observed_sets_hint_once_without_reassert_after_consumption() {
        let until = Instant::now() + Duration::from_secs(10);
        let id = InstanceIdentity {
            pid: 42,
            started_at: 7,
        };
        let hint = AtomicBool::new(false);
        let mut attempt = hint_attempt(Status::Sent {
            until,
            observed: None,
        });
        assert!(attempt.accept_observed(until, id, &hint, true));
        assert!(hint.swap(false, Ordering::SeqCst));
        assert!(!attempt.accept_observed(until, id, &hint, true));
        assert!(!hint.load(Ordering::SeqCst));
    }

    #[test]
    fn expired_first_observation_never_sets_observed_or_hint() {
        let until = Instant::now() - Duration::from_secs(1);
        let identity = InstanceIdentity {
            pid: 42,
            started_at: 7,
        };
        for current in [false, true] {
            let hint = AtomicBool::new(false);
            let mut attempt = hint_attempt(Status::Sent {
                until,
                observed: None,
            });
            assert!(!attempt.accept_observed(until, identity, &hint, current));
            assert!(matches!(attempt.state, Status::Sent { observed: None, .. }));
            assert!(!hint.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn first_observation_deadline_equality_fails_while_one_tick_before_succeeds() {
        let now = Instant::now();
        let identity = InstanceIdentity {
            pid: 42,
            started_at: 7,
        };
        let hint = AtomicBool::new(false);
        let mut expired = hint_attempt(Status::Sent {
            until: now,
            observed: None,
        });
        assert!(!expired.accept_observed_at(now, now, identity, &hint, true));
        assert!(matches!(expired.state, Status::Sent { observed: None, .. }));
        assert!(!hint.load(Ordering::SeqCst));
        let until = now + Duration::from_nanos(1);
        let mut in_time = hint_attempt(Status::Sent {
            until,
            observed: None,
        });
        assert!(in_time.accept_observed_at(now, until, identity, &hint, true));
        assert!(hint.load(Ordering::SeqCst));
    }

    #[test]
    fn changed_or_rejected_record_does_not_retrigger_hint() {
        let until = Instant::now() + Duration::from_secs(10);
        let id = InstanceIdentity {
            pid: 42,
            started_at: 7,
        };
        let hint = AtomicBool::new(false);
        for state in [
            Status::Pending,
            Status::Registered,
            Status::Rejected,
            Status::Exited(id),
            Status::Sent {
                until,
                observed: Some(id),
            },
            Status::Sent {
                until: until + Duration::from_secs(1),
                observed: None,
            },
        ] {
            let mut attempt = hint_attempt(state);
            assert!(!attempt.accept_observed(until, id, &hint, true));
            assert!(!hint.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn noncurrent_writer_does_not_emit_or_later_reassert_hint() {
        let until = Instant::now() + Duration::from_secs(10);
        let id = InstanceIdentity {
            pid: 42,
            started_at: 7,
        };
        let hint = AtomicBool::new(false);
        let mut attempt = hint_attempt(Status::Sent {
            until,
            observed: None,
        });
        assert!(attempt.accept_observed(until, id, &hint, false));
        assert!(!hint.load(Ordering::SeqCst));
        assert!(!attempt.accept_observed(until, id, &hint, true));
        assert!(!hint.load(Ordering::SeqCst));
    }

    #[test]
    fn new_attempt_after_hint_consumption_is_not_lost() {
        let until = Instant::now() + Duration::from_secs(10);
        let id = InstanceIdentity {
            pid: 42,
            started_at: 7,
        };
        let hint = AtomicBool::new(false);
        let mut first = hint_attempt(Status::Sent {
            until,
            observed: None,
        });
        let mut second = hint_attempt(Status::Sent {
            until,
            observed: None,
        });
        assert!(first.accept_observed(until, id, &hint, true));
        assert!(hint.swap(false, Ordering::SeqCst));
        assert!(second.accept_observed(until, id, &hint, true));
        assert!(hint.load(Ordering::SeqCst));
    }

    #[test]
    fn distinct_attempts_coalesce_and_state_owns_the_hint() {
        let first = PtyState::default();
        let second = PtyState::default();
        let hint = first.launch_scan_hint();
        assert!(Arc::ptr_eq(&hint, &first.launch_scan_hint()));
        assert!(!Arc::ptr_eq(&hint, &second.launch_scan_hint()));
        let until = Instant::now() + Duration::from_secs(10);
        let id = InstanceIdentity {
            pid: 42,
            started_at: 7,
        };
        let mut a = hint_attempt(Status::Sent {
            until,
            observed: None,
        });
        let mut b = hint_attempt(Status::Sent {
            until,
            observed: None,
        });
        assert!(a.accept_observed(until, id, &hint, true));
        assert!(b.accept_observed(until, id, &hint, true));
        assert!(hint.swap(false, Ordering::SeqCst));
        assert!(!second.launch_scan_hint().load(Ordering::SeqCst));
    }

    #[test]
    fn only_complete_terminal_reports_are_exempt_from_launch_attribution() {
        for data in [
            "\x1b[I",
            "\x1b[?1;2c",
            "\x1b[?0u",
            "\x1b[?2026;2$y",
            "\x1b[1;1R",
            "\x1b[?24;80R",
            "\x1b[0n",
            "\x1b]10;rgb:aaaa/bbbb/cccc\x1b\\",
            "\x1b]7501;?\x1b\\",
        ] {
            assert!(is_terminal_report(data));
        }
        for data in [
            "x",
            "\r",
            "\x03",
            "\x1b[A",
            "\x1b[?1;2c\r",
            "\x1b[200~",
            "\x1b]10;rgb:aaaa/bbbb/xxxx\x1b\\",
            "\x1b]7501;?\x1b\\\r",
            "\x1b]7501;state=done\x1b\\",
            "\x1b]7501;?\x07",
        ] {
            assert!(!is_terminal_report(data));
        }
    }

    #[test]
    fn launch_identity_is_single_use_and_accepts_only_the_catalog_bytes() {
        let identity = AgentLaunchIdentity {
            attempt_id: uuid::Uuid::new_v4().to_string(),
            agent_id: "codex".into(),
        };
        let catalog = load_catalog_from_fixture();
        assert!(identity.permits(&catalog, b"codex --profile kaya\r"));
        assert!(!identity.permits(&catalog, b"codex\r"));
        assert!(!identity.permits(&catalog, b"codex --profile kaya\r\r"));
        let record = Attempt::prepare(identity.clone()).unwrap();
        let mut different = identity.clone();
        different.attempt_id = uuid::Uuid::new_v4().to_string();
        assert!(!record.lock().register(&different));
        assert!(record.lock().register(&identity));
        assert!(!record.lock().register(&identity));
    }

    fn load_catalog_from_fixture() -> Catalog {
        kaya_core::agents::catalog::load_catalog_from(None)
    }
}
