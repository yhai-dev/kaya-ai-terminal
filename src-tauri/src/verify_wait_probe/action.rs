//! 仅隔离验收：在原 PTY 写域内发送三个固定按键。
use super::{raw_wait_prompt_details, HiddenFocus};
use kaya_core::pty::{pane_writer::WriteError, screen::ScreenGrid, screen_frame::ScreenFrame};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};
use tauri::Manager;

#[derive(Clone, PartialEq, Eq)]
struct WindowTarget {
    tab: String,
    generation: String,
    session: String,
    writer: String,
    nonce: String,
}

struct Window {
    token: String,
    target: WindowTarget,
    guard: Mutex<Option<kaya_core::pty::PaneWriteGuard>>,
    domain: Arc<kaya_core::pty::PaneWriteDomain>,
    epoch: (u64, u64, u64),
    expires: Instant,
    live: AtomicBool,
    operation: Arc<tokio::sync::Mutex<()>>,
}

impl Window {
    fn new(
        target: WindowTarget,
        guard: kaya_core::pty::PaneWriteGuard,
        domain: Arc<kaya_core::pty::PaneWriteDomain>,
        epoch: (u64, u64, u64),
        expires: Instant,
    ) -> Arc<Self> {
        Arc::new(Self {
            token: uuid::Uuid::new_v4().to_string(),
            target,
            guard: Mutex::new(Some(guard)),
            domain,
            epoch,
            expires,
            live: AtomicBool::new(true),
            operation: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    fn valid(&self) -> bool {
        self.live.load(Ordering::SeqCst) && Instant::now() < self.expires
    }
}

// 异步响应被取消或丢弃时，在释放操作许可前隔离未知写入。
struct PendingOperation {
    window: Arc<Window>,
    _permit: tokio::sync::OwnedMutexGuard<()>,
    classified: bool,
}

impl Drop for PendingOperation {
    fn drop(&mut self) {
        if !self.classified {
            self.window.live.store(false, Ordering::SeqCst);
            self.window.domain.quarantine_user_input();
            windows().finish(&self.window.token);
        }
    }
}

#[derive(Default)]
struct WindowSlot(Mutex<Option<Arc<Window>>>);

impl WindowSlot {
    fn install(&self, window: Arc<Window>) -> bool {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|w| w.valid()) {
            return false;
        }
        if let Some(old) = slot.take() {
            old.live.store(false, Ordering::SeqCst);
            if let Ok(_operation) = old.operation.try_lock() {
                if old.domain.isolated_window_can_release() {
                    old.guard.lock().unwrap_or_else(|e| e.into_inner()).take();
                }
            } else {
                old.domain.quarantine_user_input();
            }
        }
        *slot = Some(window);
        true
    }

    fn get(&self, token: &str, target: &WindowTarget) -> Option<Arc<Window>> {
        let slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .filter(|w| w.valid() && w.token == token && &w.target == target)
            .cloned()
    }

    fn target(&self, token: &str) -> Option<(WindowTarget, Instant)> {
        let slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .filter(|w| w.valid() && w.token == token)
            .map(|w| (w.target.clone(), w.expires))
    }

    fn finish(&self, token: &str) -> bool {
        self.finish_checked(token, |_| true)
    }

    fn finish_checked(&self, token: &str, check: impl FnOnce(&Window) -> bool) -> bool {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(window) = slot.as_ref().cloned() else {
            return false;
        };
        if window.token != token {
            return false;
        }
        let operation = window.operation.try_lock();
        let orderly = window.valid() && operation.is_ok() && check(&window);
        window.live.store(false, Ordering::SeqCst);
        if operation.is_err() {
            window.domain.quarantine_user_input();
        }
        if operation.is_ok() && window.domain.isolated_window_can_release() {
            window
                .guard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
        drop(operation);
        *slot = None;
        orderly
    }
}

fn windows() -> &'static WindowSlot {
    static SLOT: OnceLock<WindowSlot> = OnceLock::new();
    SLOT.get_or_init(WindowSlot::default)
}

fn target_valid(target: &WindowTarget) -> bool {
    super::valid_nonce(&target.nonce)
        && [
            &target.tab,
            &target.generation,
            &target.session,
            &target.writer,
        ]
        .iter()
        .all(|v| !v.is_empty() && v.len() <= 128)
}

#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn verify_kimi_wait_begin<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    expected_generation: String,
    expected_session: String,
    expected_writer: String,
    nonce: String,
) -> Option<String> {
    let target = WindowTarget {
        tab: tab_id,
        generation: expected_generation,
        session: expected_session,
        writer: expected_writer,
        nonce,
    };
    if !scope_allowed(&app.config().identifier) || !target_valid(&target) {
        return None;
    }
    tauri::async_runtime::spawn_blocking(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let writers = pty.terminal_writers.clone();
        let (domain, writer, alive, _) = writers.write_domain(&target.tab)?;
        if !alive.load(Ordering::SeqCst) || domain.registration_id() != target.writer {
            return None;
        }
        let identity = pty.observation_identity(&target.tab)?;
        if identity.session_id != target.session || identity.writer_registration != target.writer {
            return None;
        }
        let guard = domain.try_acquire_empty_queue().ok()?;
        let epoch = domain.isolated_window_stamp()?;
        let sample = crate::agent_runtime_config_tauri::sample_instance_info_singleflight(
            writers.clone(),
            target.tab.clone(),
            kaya_core::agents::catalog::load_catalog(),
            deadline,
        )
        .ok()?;
        let identity = pty.observation_identity(&target.tab)?;
        if Instant::now() >= deadline
            || sample.agent_id != "kimi-code"
            || sample.generation != target.generation
            || identity.session_id != target.session
            || identity.writer_registration != target.writer
            || !alive.load(Ordering::SeqCst)
            || !writers.matches_current_writer(&target.tab, &domain, &writer)
            || domain.isolated_window_stamp() != Some(epoch)
        {
            return None;
        }
        domain.pin_runtime_input_target(target.generation.clone());
        let window = Window::new(
            target,
            guard,
            domain,
            epoch,
            Instant::now() + Duration::from_secs(30),
        );
        let token = window.token.clone();
        if !windows().install(window.clone()) {
            return None;
        }
        let expiry_token = token.clone();
        let expires = window.expires;
        std::thread::spawn(move || {
            std::thread::sleep(expires.saturating_duration_since(Instant::now()));
            windows().finish(&expiry_token);
        });
        Some(token)
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn verify_kimi_wait_finish<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    lease: String,
) -> bool {
    if !scope_allowed(&app.config().identifier) {
        return false;
    }
    let Some((target, expires)) = windows().target(&lease) else {
        return false;
    };
    let deadline = (Instant::now() + Duration::from_secs(8)).min(expires);
    let token = lease.clone();
    let task = tauri::async_runtime::spawn_blocking(move || {
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let writers = pty.terminal_writers.clone();
        let sampled = crate::agent_runtime_config_tauri::sample_instance_info_singleflight(
            writers.clone(),
            target.tab.clone(),
            kaya_core::agents::catalog::load_catalog(),
            deadline,
        );
        let sample_valid = sampled.is_ok_and(|sample| {
            sample.agent_id == "kimi-code" && sample.generation == target.generation
        }) && Instant::now() < deadline;
        windows().finish_checked(&token, |window| {
            if !sample_valid || window.target != target || Instant::now() >= deadline {
                return false;
            }
            let Some(identity) = pty.try_observation_identity(&target.tab) else {
                return false;
            };
            let current = writers.try_matches_domain(&target.tab, &window.domain)
                && identity.session_id == target.session
                && identity.writer_registration == target.writer
                && window.domain.registration_id() == target.writer;
            if !current {
                return false;
            }
            window
                .guard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .is_some_and(|guard| guard.finish_isolated_window(window.epoch, deadline))
        })
    });
    let result = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), task).await;
    let success = Instant::now() < deadline && matches!(result, Ok(Ok(true)));
    if !success {
        windows().finish(&lease);
    }
    success
}

fn action_bytes(action: &str, focus: Option<HiddenFocus>) -> Option<&'static [u8]> {
    match (action, focus) {
        ("down", Some(HiddenFocus::First)) => Some(b"\x1b[B"),
        ("up", Some(HiddenFocus::Second)) => Some(b"\x1b[A"),
        ("cancel", Some(HiddenFocus::First)) => Some(b"\x1b"),
        _ => None,
    }
}

fn challenge_scope(gate: bool, flag: Option<&str>, stages: Option<&[&str]>) -> bool {
    gate && flag == Some("1")
        && stages == Some(&["boot", "gateway", "g2-setup", "g2-wait-probe"][..])
}

fn scope_allowed(identifier: &str) -> bool {
    let gate = crate::isolated_test::in_memory_backend_allowed(
        &crate::verify_webdriver::gate_for_identifier(identifier),
    );
    if !gate {
        return false;
    }
    let flag = std::env::var("KAYA_G2_KIMI_WAIT_CHALLENGE").ok();
    let manifest = std::env::var_os("KAYA_VERIFY_MANIFEST")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    let stages = manifest
        .as_ref()
        .and_then(|v| v.get("scenarios"))
        .and_then(|v| v.as_array())
        .and_then(|v| v.iter().map(|s| s.as_str()).collect::<Option<Vec<_>>>());
    challenge_scope(gate, flag.as_deref(), stages.as_deref())
}

struct PreparedFrame {
    grid: Arc<parking_lot::Mutex<ScreenGrid>>,
    frame: ScreenFrame,
}

fn current_grid(
    history: &kaya_core::pty::TerminalHistoryStore,
    pane: &str,
) -> Option<Arc<parking_lot::Mutex<ScreenGrid>>> {
    let entry = {
        let map = history.try_lock().ok()?;
        map.get(pane)?.clone()
    };
    let grid = entry.try_lock().ok()?.live_grid_handle()?;
    Some(grid)
}

// 末检只用非阻塞内存读，不采样 OS 或等待共享锁。
fn frame_current(
    history: &kaya_core::pty::TerminalHistoryStore,
    pane: &str,
    expected: &PreparedFrame,
    nonce: &str,
    action: &str,
) -> bool {
    let Some(grid) = current_grid(history, pane) else {
        return false;
    };
    if !Arc::ptr_eq(&grid, &expected.grid) {
        return false;
    }
    let Some(mut lock) = grid.try_lock() else {
        return false;
    };
    let current = lock.observation_frame(Instant::now());
    current.text == expected.frame.text
        && current.cursor == expected.frame.cursor
        && current.cursor_hidden == expected.frame.cursor_hidden
        && current.rows == expected.frame.rows
        && current.cols == expected.frame.cols
        && current.resize_generation == expected.frame.resize_generation
        && action_bytes(
            action,
            raw_wait_prompt_details("kimi-code", "input", &current, nonce).1,
        )
        .is_some()
}

fn write_fixed(
    domain: &Arc<kaya_core::pty::PaneWriteDomain>,
    writer: &kaya_core::pty::session::SharedWriter,
    bytes: &[u8],
    target: &str,
    deadline: Instant,
    keepalive: Option<Arc<dyn Send + Sync>>,
    preflight: impl FnOnce() -> Result<(), String> + Send + 'static,
    final_check: impl FnOnce(Arc<kaya_core::pty::pane_writer::WriteAttempt>) -> Result<(), String>
        + Send
        + 'static,
) -> bool {
    let started = Arc::new(AtomicBool::new(false));
    let outcome = domain.write_until_guarded_retained(
        writer,
        bytes,
        target,
        deadline,
        preflight,
        final_check,
        started.clone(),
        keepalive,
    );
    if matches!(outcome, Err(WriteError::Timeout))
        || (outcome.is_err() && started.load(Ordering::SeqCst))
    {
        domain.quarantine_user_input();
    }
    outcome.is_ok()
}

fn key_result(result: Option<bool>, domain: &kaya_core::pty::PaneWriteDomain) -> bool {
    match result {
        Some(success) => success,
        None => {
            domain.quarantine_user_input();
            false
        }
    }
}

#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn verify_kimi_wait_key<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    tab_id: String,
    expected_generation: String,
    expected_session: String,
    expected_writer: String,
    nonce: String,
    action: String,
    lease: String,
) -> bool {
    if !scope_allowed(&app.config().identifier)
        || !super::valid_nonce(&nonce)
        || !["down", "up", "cancel"].contains(&action.as_str())
        || [
            &tab_id,
            &expected_generation,
            &expected_session,
            &expected_writer,
        ]
        .iter()
        .any(|v| v.is_empty() || v.len() > 128)
    {
        return false;
    }
    let target = WindowTarget {
        tab: tab_id.clone(),
        generation: expected_generation.clone(),
        session: expected_session.clone(),
        writer: expected_writer.clone(),
        nonce: nonce.clone(),
    };
    let Some(window) = windows().get(&lease, &target) else {
        return false;
    };
    let timeout_domain = window.domain.clone();
    let deadline = (Instant::now() + Duration::from_secs(8)).min(window.expires);
    let token = lease.clone();
    let Ok(permit) = window.operation.clone().try_lock_owned() else {
        return false;
    };
    if !window.valid() {
        return false;
    }
    let mut pending = PendingOperation {
        window: window.clone(),
        _permit: permit,
        classified: false,
    };
    let task = tauri::async_runtime::spawn_blocking(move || {
        if !window.valid() {
            return false;
        }
        let pty = app.state::<crate::pty_tauri::PtyState>();
        let writers = pty.terminal_writers.clone();
        let history = pty.terminal_history.clone();
        let Some((domain, writer, alive, _)) = writers.write_domain(&tab_id) else {
            return false;
        };
        if !Arc::ptr_eq(&domain, &window.domain)
            || domain.registration_id() != expected_writer
            || !alive.load(Ordering::SeqCst)
        {
            return false;
        }
        let Some(initial) = pty.observation_identity(&tab_id) else {
            return false;
        };
        if initial.session_id != expected_session || initial.writer_registration != expected_writer
        {
            return false;
        }
        if domain.isolated_window_stamp() != Some(window.epoch) {
            return false;
        }
        let catalog = kaya_core::agents::catalog::load_catalog();
        let sample = |deadline| {
            crate::agent_runtime_config_tauri::sample_instance_info_singleflight(
                writers.clone(),
                tab_id.clone(),
                catalog.clone(),
                deadline,
            )
        };
        let Ok(first) = sample(deadline) else {
            return false;
        };
        if first.agent_id != "kimi-code"
            || first.generation != expected_generation
            || !writers.matches_current_writer(&tab_id, &domain, &writer)
        {
            return false;
        }
        domain.pin_runtime_input_target(expected_generation.clone());
        let prepared: Arc<parking_lot::Mutex<Option<PreparedFrame>>> =
            Arc::new(parking_lot::Mutex::new(None));
        let pre_prepared = prepared.clone();
        let pre_app = app.clone();
        let pre_pane = tab_id.clone();
        let pre_gen = expected_generation.clone();
        let pre_session = expected_session.clone();
        let pre_writer_id = expected_writer.clone();
        let pre_writers = writers.clone();
        let pre_domain = domain.clone();
        let pre_writer = writer.clone();
        let pre_history = history.clone();
        let pre_catalog = catalog.clone();
        let pre_nonce = nonce.clone();
        let pre_action = action.clone();
        let final_app = app.clone();
        let final_session = expected_session.clone();
        let final_registration = expected_writer.clone();
        let final_pane = tab_id.clone();
        let final_domain = domain.clone();
        let final_writer = writer.clone();
        let final_nonce = nonce.clone();
        let final_action = action.clone();
        let final_window = window.clone();
        let bytes = match action.as_str() {
            "down" => &b"\x1b[B"[..],
            "up" => &b"\x1b[A"[..],
            "cancel" => &b"\x1b"[..],
            _ => return false,
        };
        write_fixed(
            &domain,
            &writer,
            bytes,
            &expected_generation,
            deadline,
            Some(window.clone()),
            move || {
                let pty = pre_app.state::<crate::pty_tauri::PtyState>();
                let check = || -> Result<(), String> {
                    let identity = pty.observation_identity(&pre_pane).ok_or("identity")?;
                    if identity.session_id != pre_session
                        || identity.writer_registration != pre_writer_id
                        || !pre_writers.matches_current_writer(&pre_pane, &pre_domain, &pre_writer)
                    {
                        return Err("identity".into());
                    }
                    let observed =
                        crate::agent_runtime_config_tauri::sample_instance_info_singleflight(
                            pre_writers.clone(),
                            pre_pane.clone(),
                            pre_catalog.clone(),
                            deadline,
                        )
                        .map_err(|_| "identity")?;
                    if observed.agent_id != "kimi-code" || observed.generation != pre_gen {
                        return Err("identity".into());
                    }
                    let after = pty.observation_identity(&pre_pane).ok_or("identity")?;
                    if after.session_id != pre_session
                        || after.writer_registration != pre_writer_id
                        || !pre_writers.matches_current_writer(&pre_pane, &pre_domain, &pre_writer)
                    {
                        return Err("identity".into());
                    }
                    Ok(())
                };
                check()?;
                let grid = current_grid(&pre_history, &pre_pane).ok_or("grid")?;
                let frame = {
                    let mut lock = grid.try_lock().ok_or("grid")?;
                    lock.observation_frame(Instant::now())
                };
                if action_bytes(
                    &pre_action,
                    raw_wait_prompt_details("kimi-code", "input", &frame, &pre_nonce).1,
                )
                .is_none()
                {
                    return Err("prompt".into());
                }
                check()?;
                *pre_prepared.lock() = Some(PreparedFrame { grid, frame });
                Ok(())
            },
            move |_| {
                if !final_window.valid() {
                    return Err("lease".into());
                }
                let pty = final_app.state::<crate::pty_tauri::PtyState>();
                let current = pty
                    .try_observation_identity(&final_pane)
                    .ok_or("identity")?;
                if current.session_id != final_session
                    || current.writer_registration != final_registration
                {
                    return Err("identity".into());
                }
                if !writers.matches_current_writer(&final_pane, &final_domain, &final_writer) {
                    return Err("writer".into());
                }
                let prepared = prepared.try_lock().ok_or("frame")?;
                let frame = prepared.as_ref().ok_or("frame")?;
                if !frame_current(&history, &final_pane, frame, &final_nonce, &final_action) {
                    return Err("frame".into());
                }
                Ok(())
            },
        )
    });
    let timed = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), task).await;
    let result = if Instant::now() >= deadline {
        None
    } else {
        match timed {
            Ok(Ok(success)) => Some(success),
            Ok(Err(_)) => None,
            Err(_) => None,
        }
    };
    let success = key_result(result, &timeout_domain)
        && pending.window.valid()
        && timeout_domain.isolated_window_stamp() == Some(pending.window.epoch);
    if !success {
        pending.window.live.store(false, Ordering::SeqCst);
    }
    pending.classified = true;
    drop(pending);
    if !success {
        windows().finish(&token);
    }
    success
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_token_binds_every_target_and_expires() {
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let target = WindowTarget {
            tab: "pane".into(),
            generation: "gen".into(),
            session: "session".into(),
            writer: "writer".into(),
            nonce: "nonce".into(),
        };
        let slot = WindowSlot::default();
        let window = Window::new(
            target.clone(),
            domain.try_acquire_empty_queue().unwrap(),
            domain.clone(),
            (0, 0, 0),
            Instant::now() + Duration::from_secs(2),
        );
        let token = window.token.clone();
        assert!(slot.install(window));
        assert!(slot.get(&token, &target).is_some());
        assert!(slot.get("spoof", &target).is_none());
        for index in 0..5 {
            let mut changed = target.clone();
            match index {
                0 => changed.tab.push('x'),
                1 => changed.generation.push('x'),
                2 => changed.session.push('x'),
                3 => changed.writer.push('x'),
                _ => changed.nonce.push('x'),
            }
            assert!(slot.get(&token, &changed).is_none());
        }
        assert!(!slot.finish("spoof"));
        assert!(slot.finish(&token));
        assert!(slot.get(&token, &target).is_none());
        assert!(!slot.finish(&token));
        assert!(domain.try_acquire_empty_queue().is_ok());
    }

    #[test]
    fn finishing_inflight_or_expired_window_seals_without_releasing_live_holder() {
        let target = WindowTarget {
            tab: "p".into(),
            generation: "g".into(),
            session: "s".into(),
            writer: "w".into(),
            nonce: "n".into(),
        };
        let slot = WindowSlot::default();
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let window = Window::new(
            target.clone(),
            domain.try_acquire_empty_queue().unwrap(),
            domain.clone(),
            (0, 0, 0),
            Instant::now() + Duration::from_secs(2),
        );
        let token = window.token.clone();
        assert!(slot.install(window.clone()));
        let operation = window.operation.try_lock().unwrap();
        assert!(!slot.finish(&token));
        assert!(slot.get(&token, &target).is_none());
        assert!(domain.is_quarantined());
        assert!(domain.enqueue_user(1, false).is_err());
        assert!(domain.try_acquire_empty_queue().is_err());
        drop(operation);
        drop(window);
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let guard = domain.try_acquire_empty_queue().unwrap();
        let expired = Window::new(
            target.clone(),
            guard,
            domain.clone(),
            (0, 0, 0),
            Instant::now(),
        );
        let token = expired.token.clone();
        assert!(slot.install(expired.clone()));
        assert!(slot.get(&token, &target).is_none());
        assert!(!slot.finish(&token));
        assert!(domain.try_acquire_empty_queue().is_ok());
        drop(expired);
    }

    #[test]
    fn dropping_unclassified_operation_quarantines_original_domain() {
        let target = WindowTarget {
            tab: "p".into(),
            generation: "g".into(),
            session: "s".into(),
            writer: "w".into(),
            nonce: "n".into(),
        };
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let window = Window::new(
            target,
            domain.try_acquire_empty_queue().unwrap(),
            domain.clone(),
            (0, 0, 0),
            Instant::now() + Duration::from_secs(1),
        );
        let permit = window.operation.clone().try_lock_owned().unwrap();
        drop(PendingOperation {
            window: window.clone(),
            _permit: permit,
            classified: false,
        });
        assert!(!window.valid());
        assert!(domain.is_quarantined());
        assert!(domain.enqueue_user(1, false).is_err());
    }

    #[test]
    fn only_fixed_keys_on_expected_focus_are_allowed() {
        assert_eq!(
            action_bytes("down", Some(HiddenFocus::First)),
            Some(&b"\x1b[B"[..])
        );
        assert_eq!(
            action_bytes("up", Some(HiddenFocus::Second)),
            Some(&b"\x1b[A"[..])
        );
        assert_eq!(
            action_bytes("cancel", Some(HiddenFocus::First)),
            Some(&b"\x1b"[..])
        );
        for (action, focus) in [
            ("down", Some(HiddenFocus::Second)),
            ("up", Some(HiddenFocus::First)),
            ("cancel", Some(HiddenFocus::Second)),
            ("enter", Some(HiddenFocus::First)),
            ("down", None),
        ] {
            assert_eq!(action_bytes(action, focus), None);
        }
    }

    #[test]
    fn only_exact_wait_manifest_and_flag_are_allowed() {
        assert!(challenge_scope(
            true,
            Some("1"),
            Some(&["boot", "gateway", "g2-setup", "g2-wait-probe"])
        ));
        assert!(!challenge_scope(
            false,
            Some("1"),
            Some(&["boot", "gateway", "g2-setup", "g2-wait-probe"])
        ));
        assert!(!challenge_scope(
            true,
            Some("1"),
            Some(&["boot", "gateway", "g2-setup", "g2-wait-probe", "g2-sample"])
        ));
        assert!(!challenge_scope(
            true,
            Some("0"),
            Some(&["boot", "gateway", "g2-setup", "g2-wait-probe"])
        ));
    }
    #[test]
    fn final_frame_change_or_grid_replacement_fails_closed() {
        use kaya_core::pty::history::{new_terminal_history_store, TerminalHistoryEntry};
        let history = new_terminal_history_store();
        let entry = Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(Arc::new(
            AtomicBool::new(true),
        ))));
        history.lock().unwrap().insert("pane".into(), entry.clone());
        entry.lock().unwrap().feed(b"\x1b[?25l");
        let grid = current_grid(&history, "pane").unwrap();
        let panel = "────────────────\r\nquestion\r\n\r\nChoice   Submit\r\n\r\n? Choose g2w-0123456789abcdef?\r\n\r\n→ [1] First\r\nFirst option\r\n[2] Second\r\nSecond option\r\n[3] Other\r\n\r\n↑↓ select  1-3 / ↵ choose  ←/→/tab switch  esc cancel\r\n────────────────";
        grid.lock().feed(panel.as_bytes());
        let frame = grid.lock().observation_frame(Instant::now());
        let prepared = PreparedFrame {
            grid: grid.clone(),
            frame,
        };
        assert!(frame_current(
            &history,
            "pane",
            &prepared,
            "g2w-0123456789abcdef",
            "down"
        ));
        assert!(!frame_current(
            &history,
            "pane",
            &prepared,
            "g2w-0123456789abcdef",
            "up"
        ));
        assert!(!frame_current(
            &history,
            "pane",
            &prepared,
            "g2w-ffffffffffffffff",
            "down"
        ));
        {
            let _held = history.lock().unwrap();
            assert!(!frame_current(
                &history,
                "pane",
                &prepared,
                "g2w-0123456789abcdef",
                "down"
            ));
        }
        {
            let _held = entry.lock().unwrap();
            assert!(!frame_current(
                &history,
                "pane",
                &prepared,
                "g2w-0123456789abcdef",
                "down"
            ));
        }
        {
            let _held = grid.lock();
            assert!(!frame_current(
                &history,
                "pane",
                &prepared,
                "g2w-0123456789abcdef",
                "down"
            ));
        }
        grid.lock().feed(b"changed");
        assert!(!frame_current(
            &history,
            "pane",
            &prepared,
            "g2w-0123456789abcdef",
            "down"
        ));
        let replacement = Arc::new(std::sync::Mutex::new(TerminalHistoryEntry::new(Arc::new(
            AtomicBool::new(true),
        ))));
        replacement.lock().unwrap().feed(panel.as_bytes());
        history.lock().unwrap().insert("pane".into(), replacement);
        assert!(!frame_current(
            &history,
            "pane",
            &prepared,
            "g2w-0123456789abcdef",
            "down"
        ));
    }

    #[test]
    fn guarded_write_sends_only_after_both_checks_and_flushes() {
        use std::io::{self, Write};
        struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let collected = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer: kaya_core::pty::session::SharedWriter =
            Arc::new(parking_lot::Mutex::new(Box::new(Sink(collected.clone()))));
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let _lease = domain.acquire().unwrap();
        domain.pin_runtime_input_target("generation".into());
        let deadline = || Instant::now() + Duration::from_secs(2);
        assert!(!write_fixed(
            &domain,
            &writer,
            b"\x1b[B",
            "generation",
            deadline(),
            None,
            || Err("identity".into()),
            |_| Ok(())
        ));
        assert!(!write_fixed(
            &domain,
            &writer,
            b"\x1b[B",
            "generation",
            deadline(),
            None,
            || Ok(()),
            |_| Err("frame".into())
        ));
        assert!(collected.lock().unwrap().is_empty());
        assert!(write_fixed(
            &domain,
            &writer,
            b"\x1b[B",
            "generation",
            deadline(),
            None,
            || Ok(()),
            |_| Ok(())
        ));
        assert_eq!(*collected.lock().unwrap(), b"\x1b[B");
    }
    #[test]
    fn failed_flush_after_admission_quarantines_domain() {
        use std::io::{self, Write};
        struct BadFlush;
        impl Write for BadFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("failure"))
            }
        }
        let writer: kaya_core::pty::session::SharedWriter =
            Arc::new(parking_lot::Mutex::new(Box::new(BadFlush)));
        let domain = kaya_core::pty::PaneWriteDomain::new();
        let _lease = domain.acquire().unwrap();
        domain.pin_runtime_input_target("generation".into());
        assert!(!write_fixed(
            &domain,
            &writer,
            b"\x1b",
            "generation",
            Instant::now() + Duration::from_secs(2),
            None,
            || Ok(()),
            |_| Ok(())
        ));
        assert!(domain.is_quarantined());
    }

    #[test]
    fn outer_timeout_quarantines_original_domain_but_clean_rejection_does_not() {
        let original = kaya_core::pty::PaneWriteDomain::new();
        let unrelated = kaya_core::pty::PaneWriteDomain::new();
        assert!(!key_result(Some(false), &original));
        assert!(!original.is_quarantined());
        assert!(!key_result(None, &original));
        assert!(original.is_quarantined());
        assert!(!unrelated.is_quarantined());
    }
}
