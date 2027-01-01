#![allow(dead_code)]
//! L5d1b 契约接线底座：托管 PTY 环境变量/启动参数构造、陈旧条目清理与 Phase-1 启动附着登记。
//! 锁序：绝不持 `hosted_entries_lock` / `PtyState::sessions` 跨 UDS RPC；
//! `begin_observation_source_update` 严格包在 `hosted_entries_lock` 外；
//! 同域轮换（Phase-1 -> Phase-2 / GUI 轮换）平滑摘除旧 `PtyEntry` 而不翻转共享 `alive` 或撤销 S2 授权，
//! 跨代替换则走 `prune_stale_hosted_entries_locked` 彻底清理旧域资源。

use super::agent_launch::{self, AgentLaunchIdentity};
use super::hosted::{
    HostedBackendAttached, HostedCloseMode, HostedCreateOutcome, HostedCreateParams,
    HostedPaneGuiState, HostedRuntime,
};
use super::hosted_ui::{HostedUiEmitFn, HostedUiEvent};
use super::{
    cleanup_removed_session_resources, evict_in_process_scrollback_for_tab, install_session_bashrc,
    install_session_zshrc, make_writer_entry, CreateSessionArgs, CreateSessionResult, PtyEntry,
    PtySession, PtyState, ResizeShellArgs, ShellOutputPayload,
};
use kaya_core::pty::PaneWriteDomain;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

pub(crate) enum HostedClosePrep {
    StaleHostedNoop,
    HostedTarget {
        hosted: Arc<HostedRuntime>,
        target: String,
        mode: HostedCloseMode,
    },
    FallthroughInProcess {
        unmatched_hosted: Option<Arc<HostedRuntime>>,
    },
}

pub(crate) fn is_backend_placeholder_sid(sid: &str) -> bool {
    sid.starts_with("hosted-bg-") || sid.starts_with("detached-")
}

pub(crate) fn build_hosted_env(
    shell: &str,
    cwd: Option<&str>,
    zdotdir: Option<&PathBuf>,
) -> Vec<(String, String)> {
    let inherited = kaya_core::pty::env::inherited_env();
    build_hosted_env_with_inherited(shell, cwd, zdotdir, inherited.as_deref())
}

fn build_hosted_env_with_inherited(
    shell: &str,
    cwd: Option<&str>,
    zdotdir: Option<&PathBuf>,
    inherited: Option<&HashMap<String, String>>,
) -> Vec<(String, String)> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    #[cfg(unix)]
    {
        let env_nonempty = |k| std::env::var(k).ok().filter(|v| !v.is_empty());
        map.insert(
            "TERM".into(),
            env_nonempty("TERM").unwrap_or_else(|| "xterm-256color".into()),
        );
        let loc = env_nonempty("LC_ALL")
            .or_else(|| env_nonempty("LANG"))
            .unwrap_or_else(|| "en_US.UTF-8".into());
        for k in ["LC_ALL", "LANG", "LC_CTYPE"] {
            map.insert(k.into(), loc.clone());
        }
    }
    map.insert("YUNHOU_TERMINAL".into(), "1".into());
    map.insert("YH_CWD".into(), kaya_core::pty::resolve_yh_cwd(cwd));
    if let Some(inherited) = inherited {
        for (k, v) in inherited.iter().filter(|(k, _)| k.as_str() != "ZDOTDIR") {
            map.insert(k.clone(), v.clone());
        }
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        map.remove("KAYA_MANAGED_CODEX_BIN");
        if let Some(bin) = kaya_core::agents::detect::installed_managed_codex_bin_dir() {
            map.insert("PATH".into(), kaya_core::agents::detect::runtime_path());
            let is_zsh = std::path::Path::new(shell)
                .file_name()
                .is_some_and(|n| n == "zsh");
            if kaya_core::pty::is_bash_name(shell) || is_zsh {
                map.insert(
                    "KAYA_MANAGED_CODEX_BIN".into(),
                    bin.to_string_lossy().into_owned(),
                );
            }
        }
    }
    if let Some(dir) = zdotdir.filter(|_| !kaya_core::pty::is_bash_name(shell)) {
        map.insert("ZDOTDIR".into(), dir.to_string_lossy().into_owned());
    }
    #[cfg(unix)]
    map.insert("TERM".into(), "xterm-256color".into());
    map.into_iter().collect()
}

pub(crate) fn prepare_hosted_params(
    pane_id: &str,
    args: &CreateSessionArgs,
    cols: u16,
    rows: u16,
) -> Result<HostedCreateParams, String> {
    let shell = kaya_core::pty::resolve_session_shell(args.shell.clone());
    let (sh_args, init_dir) = if kaya_core::pty::is_bash_name(&shell) {
        let dir = install_session_bashrc(pane_id)
            .map_err(|e| format!("install_session_bashrc failed: {e}"))?;
        let rc = dir.join("kaya-rc.bash").to_string_lossy().into_owned();
        (vec!["--rcfile".into(), rc, "-i".into()], Some(dir))
    } else {
        let dir = install_session_zshrc(pane_id)
            .map_err(|e| format!("round-82 install_session_zshrc failed: {e}"))?;
        (vec!["-i".into(), "-l".into()], Some(dir))
    };
    let env = build_hosted_env(&shell, args.cwd.as_deref(), init_dir.as_ref());
    let cwd = args
        .cwd
        .as_deref()
        .map(|c| kaya_core::pty::resolve_yh_cwd(Some(c)));
    let zdotdir_path = init_dir.as_ref().map(|d| d.to_string_lossy().into_owned());
    Ok(HostedCreateParams {
        pane_id: pane_id.to_owned(),
        shell,
        args: sh_args,
        cwd,
        env,
        zdotdir_path,
        cols,
        rows,
        scrollback_enabled: args.scrollback_persistence.unwrap_or(true),
    })
}

pub(crate) fn prune_stale_hosted_entries_locked(
    state: &PtyState,
    pane_id: &str,
    keep_domain: Option<&Arc<PaneWriteDomain>>,
    prune_unmatched_live: bool,
) {
    let mut removed = Vec::new();
    state.sessions.lock().retain(|e| {
        let same_pane = e.hosted_pane_id.as_deref() == Some(pane_id);
        let stale = same_pane
            && (!e.session.alive.load(SeqCst)
                || (prune_unmatched_live
                    && keep_domain.is_none_or(|d| !Arc::ptr_eq(&e.domain, d))));
        if stale {
            e.session.alive.store(false, SeqCst);
            removed.push((
                e.session.id.clone(),
                e.domain.registration_id().to_owned(),
                Arc::clone(&e.domain),
                e.session.writer.clone(),
            ));
            false
        } else {
            true
        }
    });
    for (sid, owner_id, domain, writer) in removed {
        state.parser_ledger.close_session(&sid);
        let hist = state.session_histories.lock().remove(&sid);
        state.baked_agy_resume_commands.lock().remove(&sid);
        cleanup_removed_session_resources(
            state,
            pane_id,
            &owner_id,
            &domain,
            &writer,
            hist.as_ref(),
        );
    }
}

pub(crate) fn install_hosted_entry_locked(
    state: &PtyState,
    sid: String,
    launch: Option<AgentLaunchIdentity>,
    att: HostedBackendAttached,
) {
    let pane_id = att.pane_id;
    prune_stale_hosted_entries_locked(state, &pane_id, Some(&att.domain), true);
    // [B1] 同一 live domain 轮换 session_id（如 hosted-bg-* -> gui_sid 或 gui_sid_1 -> gui_sid_2）：
    // 摘除旧 PtyEntry 与索引，严禁翻转共享 alive 或撤销 S2 control_grants，且仅在 old_sid != sid 时清账。
    let mut rotated_sids = Vec::new();
    state.sessions.lock().retain(|e| {
        let same_domain = e.hosted_pane_id.as_deref() == Some(pane_id.as_str())
            && Arc::ptr_eq(&e.domain, &att.domain);
        if same_domain {
            rotated_sids.push(e.session.id.clone());
            false
        } else {
            true
        }
    });
    let same_sid_reinstall = rotated_sids.iter().any(|old| old == &sid);
    for old_sid in rotated_sids {
        state.session_histories.lock().remove(&old_sid);
        state.baked_agy_resume_commands.lock().remove(&old_sid);
        if old_sid != sid {
            state.parser_ledger.close_session(&old_sid);
        }
    }
    if !same_sid_reinstall && !is_backend_placeholder_sid(&sid) {
        att.domain.reset_input_sequence_for_session_rotation();
    }
    if let Ok(mut hist) = state.terminal_history.lock() {
        hist.insert(pane_id.clone(), Arc::clone(&att.history_entry));
    }
    state
        .session_histories
        .lock()
        .insert(sid.clone(), att.history_entry);
    let entry = PtyEntry {
        launch: launch.and_then(agent_launch::Attempt::prepare),
        session: PtySession {
            id: sid,
            master: att.master,
            writer: att.writer,
            alive: att.alive,
        },
        agy_display: att.agy_display,
        tab_id: Some(pane_id.clone()),
        scrollback_enabled: att.scrollback_enabled,
        child: Mutex::new(None),
        zdotdir: Mutex::new(None),
        domain: att.domain,
        hosted_shell_pid: att.shell_pid,
        hosted_pane_id: Some(pane_id.clone()),
        #[cfg(unix)]
        hosted_fg_fd: att.fg_fd,
    };
    evict_in_process_scrollback_for_tab(&pane_id);
    let writer_entry = make_writer_entry(&entry);
    state.sessions.lock().push(entry);
    if let Some(we) = writer_entry {
        state.terminal_writers.insert(pane_id, we);
    }
}

fn evict_entries_locked(
    state: &PtyState,
    pane_id: &str,
    flip_alive: bool,
    mut pred: impl FnMut(&PtyEntry) -> bool,
) {
    let mut removed = Vec::new();
    state.sessions.lock().retain(|e| {
        if !pred(e) {
            return true;
        }
        if flip_alive {
            e.session.alive.store(false, SeqCst);
        }
        removed.push((
            e.session.id.clone(),
            e.domain.registration_id().to_owned(),
            Arc::clone(&e.domain),
            e.session.writer.clone(),
            e.child.lock().take(),
            e.zdotdir.lock().take(),
        ));
        false
    });
    for (sid, oid, dom, w, child, zdot) in removed {
        state.parser_ledger.close_session(&sid);
        let hist = state.session_histories.lock().remove(&sid);
        state.baked_agy_resume_commands.lock().remove(&sid);
        cleanup_removed_session_resources(state, pane_id, &oid, &dom, &w, hist.as_ref());
        if child.is_some() || zdot.is_some() {
            std::thread::spawn(move || {
                let (mut child, dir) = (child, zdot);
                let _ = child.as_mut().map(|c| c.kill());
                let _ = dir.map(std::fs::remove_dir_all);
                let _ = child.map(|mut c| c.wait());
            });
        }
    }
}

pub(crate) fn prune_placeholder_hosted_entries_locked(state: &PtyState, tab_id: &str) {
    evict_entries_locked(state, tab_id, false, |e| {
        e.hosted_pane_id.as_deref() == Some(tab_id)
            && (!e.session.alive.load(SeqCst) || is_backend_placeholder_sid(&e.session.id))
    });
}

pub(crate) fn has_live_domain_entry(
    state: &PtyState,
    pane_id: &str,
    domain: &Arc<PaneWriteDomain>,
) -> bool {
    state.sessions.lock().iter().any(|e| {
        e.hosted_pane_id.as_deref() == Some(pane_id)
            && Arc::ptr_eq(&e.domain, domain)
            && e.session.alive.load(SeqCst)
    })
}

pub(crate) fn has_in_process_tab_entry(state: &PtyState, pane_id: &str) -> bool {
    state
        .sessions
        .lock()
        .iter()
        .any(|e| e.hosted_pane_id.is_none() && e.tab_id.as_deref() == Some(pane_id))
}

/// Phase-1 启动/重连附着：为每个存活托管会话建立 `hosted-bg-*` 后端 `PtyEntry`、
/// `terminal_history` 与 `terminal_writers` 登记，保证重启后 LLM/感知/写入立即可见。
pub(crate) fn install_boot_attached_entries(
    state: &PtyState,
    attached: Vec<HostedBackendAttached>,
) {
    for att in attached {
        let obs = state.begin_observation_source_update();
        {
            let _el = state.hosted_entries_lock.lock();
            let hosted = state.hosted();
            let same_live_backend = hosted.pane_gui_state(&att.pane_id)
                == HostedPaneGuiState::LiveBackend
                && hosted
                    .pane_domain(&att.pane_id)
                    .is_some_and(|d| Arc::ptr_eq(&d, &att.domain));
            if same_live_backend
                && !has_live_domain_entry(state, &att.pane_id, &att.domain)
                && !has_in_process_tab_entry(state, &att.pane_id)
            {
                let sid = att.backend_session_id.clone();
                install_hosted_entry_locked(state, sid, None, att);
            }
        }
        if let Some(u) = obs {
            u.finish(vec![]);
        }
    }
}

pub(crate) fn should_bypass_hosted_for_shell(shell: &str) -> bool {
    kaya_core::pty::is_powershell_name(shell)
}

pub(crate) fn try_create_or_attach_hosted_session<R: tauri::Runtime>(
    state: &PtyState,
    app: &AppHandle<R>,
    args: &CreateSessionArgs,
    cols: u16,
    rows: u16,
) -> Option<Result<CreateSessionResult, String>> {
    let pane_id = args.tab_id.as_deref()?;
    if should_bypass_hosted_for_shell(&kaya_core::pty::resolve_session_shell(args.shell.clone())) {
        return None;
    }
    let app_emit = app.clone();
    let emit_fn: HostedUiEmitFn = Arc::new(move |ev: HostedUiEvent| {
        let p = ShellOutputPayload {
            session_id: ev.session_id,
            kind: ev.kind,
            data: ev.data,
            seq: ev.seq,
            raw_bytes: ev.raw_bytes,
            agy_query: ev.agy_query,
        };
        app_emit.emit("shell:output", p).map_err(|_| ())
    });
    for attempt in 0..2 {
        let hosted = state.hosted();
        if !hosted.is_enabled() {
            return None;
        }
        let params = match prepare_hosted_params(pane_id, args, cols, rows) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        match run_hosted_step(
            state,
            &hosted,
            pane_id,
            params,
            args.launch.clone(),
            Arc::clone(&emit_fn),
            attempt == 0,
            || {},
        ) {
            Some(Err(None)) => continue,
            other => return other.map(|r| r.map_err(|e| e.unwrap_or_default())),
        }
    }
    None
}

/// `Some(Ok(r))`=成功，`Some(Err(Some(e)))`=错误，`Some(Err(None))`=重试，`None`=回落进程内。
#[allow(clippy::too_many_arguments)]
fn run_hosted_step(
    state: &PtyState,
    hosted: &Arc<HostedRuntime>,
    pane_id: &str,
    params: HostedCreateParams,
    launch: Option<AgentLaunchIdentity>,
    emit_fn: HostedUiEmitFn,
    allow_retry: bool,
    before_commit: impl FnOnce(),
) -> Option<Result<CreateSessionResult, Option<String>>> {
    match hosted.try_create_or_attach_hosted(
        params,
        Arc::clone(&state.parser_ledger),
        emit_fn,
        &state.live_snapshots,
    ) {
        HostedCreateOutcome::FallbackInProcess => {
            before_commit();
            let obs = state.begin_observation_source_update();
            let retry = {
                let _el = state.hosted_entries_lock.lock();
                let cur = state.hosted();
                let go = allow_retry
                    && ((!Arc::ptr_eq(&cur, hosted) && cur.is_enabled())
                        || cur.pane_domain(pane_id).is_some());
                if !go {
                    prune_stale_hosted_entries_locked(state, pane_id, None, true);
                }
                go
            };
            if let Some(u) = obs {
                u.finish(vec![]);
            }
            retry.then_some(Err(None))
        }
        HostedCreateOutcome::Error(e) => Some(Err(Some(e))),
        HostedCreateOutcome::Attached(mut out) => {
            before_commit();
            let obs = state.begin_observation_source_update();
            let swapped = {
                let _el = state.hosted_entries_lock.lock();
                let cur = state.hosted();
                if Arc::ptr_eq(&cur, hosted) {
                    commit_attached_locked(state, hosted, pane_id, launch, &mut out);
                    false
                } else {
                    let keep = cur.pane_domain(pane_id);
                    prune_stale_hosted_entries_locked(state, pane_id, keep.as_ref(), true);
                    true
                }
            };
            if let Some(u) = obs {
                u.finish(vec![]);
            }
            if swapped {
                if let Some(id) = out.live_snapshot_id.as_deref() {
                    state.live_snapshots.discard(id);
                }
                let _ =
                    hosted.detach_ui_by_gui_session_id(&out.gui_session_id, &state.live_snapshots);
                state.parser_ledger.close_session(&out.gui_session_id);
                return Some(Err(Some("pty_host_shutting_down".to_owned())));
            }
            Some(Ok(CreateSessionResult {
                session_id: out.gui_session_id,
                reattached: out.reattached,
                live_snapshot_id: out.live_snapshot_id,
            }))
        }
    }
}

fn rotate_existing_domain_entry_locked(
    state: &PtyState,
    pane_id: &str,
    expected_domain: &Arc<PaneWriteDomain>,
    new_sid: &str,
) -> bool {
    let mut repair_writer = None;
    let rotated = state
        .sessions
        .lock()
        .iter_mut()
        .find(|e| {
            e.hosted_pane_id.as_deref() == Some(pane_id)
                && Arc::ptr_eq(&e.domain, expected_domain)
                && e.session.alive.load(SeqCst)
        })
        .map(|e| {
            e.launch = None;
            if !state
                .terminal_writers
                .matches_current_writer(pane_id, &e.domain, &e.session.writer)
            {
                repair_writer = make_writer_entry(e);
            }
            std::mem::replace(&mut e.session.id, new_sid.to_owned())
        });
    let Some(old_sid) = rotated else {
        return false;
    };
    if let Some(we) = repair_writer {
        state.terminal_writers.insert(pane_id.to_owned(), we);
    }
    let hist = state.session_histories.lock().remove(&old_sid);
    if let Some(h) = hist {
        state
            .session_histories
            .lock()
            .insert(new_sid.to_owned(), Arc::clone(&h));
        if let Ok(mut th) = state.terminal_history.lock() {
            th.insert(pane_id.to_owned(), h);
        }
    }
    state.baked_agy_resume_commands.lock().remove(&old_sid);
    if old_sid != new_sid {
        state.parser_ledger.close_session(&old_sid);
        if !is_backend_placeholder_sid(new_sid) {
            expected_domain.reset_input_sequence_for_session_rotation();
        }
    }
    true
}

fn commit_attached_locked(
    state: &PtyState,
    hosted: &HostedRuntime,
    pane_id: &str,
    launch: Option<AgentLaunchIdentity>,
    out: &mut super::hosted::HostedUiAttachOutcome,
) {
    let Some((cur_dom, gui_state)) = hosted.pane_state_snapshot(pane_id) else {
        prune_stale_hosted_entries_locked(state, pane_id, None, true);
        return;
    };
    prune_stale_hosted_entries_locked(state, pane_id, Some(&cur_dom), true);
    if !out
        .domain
        .as_ref()
        .is_some_and(|d| Arc::ptr_eq(&cur_dom, d))
    {
        return;
    }
    let takeover = || {
        evict_entries_locked(state, pane_id, true, |e| {
            e.hosted_pane_id.is_none() && e.tab_id.as_deref() == Some(pane_id)
        });
        evict_in_process_scrollback_for_tab(pane_id);
    };
    let eff_launch = (!out.reattached).then_some(launch).flatten();
    match gui_state {
        HostedPaneGuiState::LiveGui(ref cur) if cur == &out.gui_session_id => {
            takeover();
            let sid = &out.gui_session_id;
            if out.reattached {
                if !rotate_existing_domain_entry_locked(state, pane_id, &cur_dom, sid) {
                    if let Some(a) = hosted
                        .backend_entry_for_pane(pane_id)
                        .filter(|a| Arc::ptr_eq(&a.domain, &cur_dom))
                    {
                        install_hosted_entry_locked(state, sid.clone(), None, a);
                    }
                }
            } else if let Some(f) = out
                .fresh_entry
                .take()
                .filter(|f| Arc::ptr_eq(&f.domain, &cur_dom))
            {
                install_hosted_entry_locked(state, sid.clone(), eff_launch, f);
            }
        }
        HostedPaneGuiState::LiveBackend => {
            takeover();
            let det = format!("detached-{}", uuid::Uuid::new_v4());
            if has_live_domain_entry(state, pane_id, &cur_dom) {
                let needs_rot = state.sessions.lock().iter().any(|e| {
                    e.hosted_pane_id.as_deref() == Some(pane_id)
                        && Arc::ptr_eq(&e.domain, &cur_dom)
                        && !is_backend_placeholder_sid(&e.session.id)
                });
                if needs_rot {
                    let _ = rotate_existing_domain_entry_locked(state, pane_id, &cur_dom, &det);
                }
            } else if let Some(a) = out
                .fresh_entry
                .take()
                .or_else(|| hosted.backend_entry_for_pane(pane_id))
                .filter(|a| Arc::ptr_eq(&a.domain, &cur_dom))
            {
                install_hosted_entry_locked(state, det, None, a);
            }
        }
        HostedPaneGuiState::LiveGui(_)
        | HostedPaneGuiState::AttachingUi
        | HostedPaneGuiState::Gone => {}
    }
}

/// 原子判定并摘除托管 `PtyEntry`（释放客户端全部 `fg_fd` 副本后再由调用方锁外发 `CloseSession`）。
/// 绝不提前翻转共享 `HostedPaneState.alive`（仅跨代失效条目翻 `alive`）；支持按 `pane_id` 关闭
/// Phase-1 `hosted-bg-*` 与 UI 解绑的 `detached-*` 后台窗格，同时禁止绕过活跃/附着中 GUI。
pub(crate) fn prepare_close_hosted_session(state: &PtyState, session_id: &str) -> HostedClosePrep {
    let obs = state.begin_observation_source_update();
    let prep = {
        let _el = state.hosted_entries_lock.lock();
        let hosted = state.hosted();
        let found = state
            .sessions
            .lock()
            .iter()
            .find(|e| e.session.id == session_id)
            .map(|e| (e.hosted_pane_id.clone(), Arc::clone(&e.domain)));
        match found {
            Some((Some(pid), entry_dom)) => {
                let close_st = hosted.pane_close_state(&pid);
                let is_bg = is_backend_placeholder_sid(session_id);
                let stale = match close_st {
                    Some((ref live_dom, _)) if !Arc::ptr_eq(live_dom, &entry_dom) => {
                        evict_entries_locked(state, &pid, true, |e| {
                            e.session.id == session_id && Arc::ptr_eq(&e.domain, &entry_dom)
                        });
                        true
                    }
                    Some((_, HostedPaneGuiState::AttachingUi)) => true,
                    Some((_, HostedPaneGuiState::LiveGui(ref cur))) => is_bg || cur != session_id,
                    Some((_, HostedPaneGuiState::LiveBackend)) => !is_bg,
                    Some((_, HostedPaneGuiState::Gone)) | None => false,
                };
                if stale {
                    HostedClosePrep::StaleHostedNoop
                } else {
                    evict_entries_locked(state, &pid, false, |e| {
                        e.session.id == session_id && Arc::ptr_eq(&e.domain, &entry_dom)
                    });
                    if !hosted.is_enabled() || hosted.is_stopping() {
                        HostedClosePrep::StaleHostedNoop
                    } else if is_bg {
                        HostedClosePrep::HostedTarget {
                            hosted,
                            target: pid,
                            mode: HostedCloseMode::BackendOnly(Some(entry_dom)),
                        }
                    } else {
                        HostedClosePrep::HostedTarget {
                            hosted,
                            target: session_id.to_owned(),
                            mode: HostedCloseMode::GuiOnly,
                        }
                    }
                }
            }
            Some((None, _)) => HostedClosePrep::FallthroughInProcess {
                unmatched_hosted: None,
            },
            None => {
                // 未按 session.id 命中：检查调用方是否直接以 pane_id 关闭 hosted-bg-*/detached-* 窗格。
                let pane_entries: Vec<bool> = state
                    .sessions
                    .lock()
                    .iter()
                    .filter(|e| e.hosted_pane_id.as_deref() == Some(session_id))
                    .map(|e| is_backend_placeholder_sid(&e.session.id))
                    .collect();
                if pane_entries.is_empty() {
                    HostedClosePrep::FallthroughInProcess {
                        unmatched_hosted: hosted.is_enabled().then_some(hosted),
                    }
                } else if pane_entries.iter().any(|&is_bg| !is_bg) {
                    HostedClosePrep::StaleHostedNoop
                } else {
                    let close_st = hosted.pane_close_state(session_id);
                    if matches!(
                        close_st,
                        Some((
                            _,
                            HostedPaneGuiState::LiveGui(_) | HostedPaneGuiState::AttachingUi
                        ))
                    ) {
                        HostedClosePrep::StaleHostedNoop
                    } else {
                        evict_entries_locked(state, session_id, false, |e| {
                            e.hosted_pane_id.as_deref() == Some(session_id)
                                && is_backend_placeholder_sid(&e.session.id)
                        });
                        if hosted.is_enabled() && !hosted.is_stopping() {
                            HostedClosePrep::HostedTarget {
                                hosted,
                                target: session_id.to_owned(),
                                mode: HostedCloseMode::BackendOnly(close_st.map(|(d, _)| d)),
                            }
                        } else {
                            HostedClosePrep::StaleHostedNoop
                        }
                    }
                }
            }
        }
    };
    if let Some(u) = obs {
        u.finish(vec![]);
    }
    prep
}

pub(crate) async fn finish_close_hosted(state: &PtyState, session_id: &str, prep: HostedClosePrep) {
    state.parser_ledger.close_session(session_id);
    let snaps = Arc::clone(&state.live_snapshots);
    let (hosted, target, mode) = match prep {
        HostedClosePrep::HostedTarget {
            hosted,
            target,
            mode,
        } if hosted.is_enabled() => (hosted, target, mode),
        HostedClosePrep::FallthroughInProcess {
            unmatched_hosted: Some(hosted),
        } if hosted.is_enabled() => (
            hosted,
            session_id.to_owned(),
            HostedCloseMode::GuiOrUnattached,
        ),
        _ => return,
    };
    let _ = tauri::async_runtime::spawn_blocking(move || {
        hosted.close_hosted_with_mode(&target, mode, &snaps)
    })
    .await;
}

/// 锁外执行托管窗格 `Resize` RPC（严禁持 `state.sessions` 锁跨 UDS RPC）。
pub(crate) fn resize_hosted_session_off_lock(
    state: &PtyState,
    args: &ResizeShellArgs,
) -> Option<Result<(), String>> {
    let alive = {
        let sessions = state.sessions.lock();
        let entry = sessions.iter().find(|e| e.session.id == args.session_id)?;
        if entry.hosted_pane_id.is_none() {
            return None;
        }
        entry.session.alive.load(SeqCst)
    };
    if !alive {
        return Some(Err("session_disconnected".into()));
    }
    let out = if args.cols == 0 || args.rows == 0 {
        Err("invalid terminal size: cols and rows must be > 0".into())
    } else {
        match state
            .hosted()
            .resize_hosted_pane(&args.session_id, args.cols, args.rows)
        {
            Ok(true) => Ok(()),
            Ok(false) => return Some(Err(format!("session not found: {}", args.session_id))),
            Err(e) if e == "session is not alive" => {
                return Some(Err("session_disconnected".into()));
            }
            Err(e) => Err(e),
        }
    };
    let payload = serde_json::json!({
        "session_id": args.session_id,
        "requested_cols": args.cols, "requested_rows": args.rows,
        "actual_cols": out.is_ok().then_some(args.cols),
        "actual_rows": out.is_ok().then_some(args.rows),
        "error_stage": out.is_err().then_some("hosted_resize"),
        "result": if out.is_ok() { "confirmed" } else { "failed" },
    });
    let level = if out.is_ok() { "debug" } else { "warn" };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tauri::async_runtime::spawn(async move {
            let _ = kaya_core::app_log::io::append_line("pty-resize", level, payload).await;
        });
    }));
    Some(out)
}

#[cfg(unix)]
mod hosted_sb {
    use super::super::hosted_scrollback::*;
    use super::super::{
        check_kernel_pty_drain, BaselineState, GenerationBaselineEntry, GenerationScrollbackRead,
        KernelDrainCheck, GENERATION_SCROLLBACK_BASELINES, SCROLLBACK_APPEND_LOCK,
        SCROLLBACK_TOMBSTONES,
    };
    use std::path::{Path, PathBuf};

    fn lock_sb() -> std::sync::MutexGuard<'static, ()> {
        SCROLLBACK_APPEND_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
    fn tombstoned(tab_id: &str) -> bool {
        SCROLLBACK_TOMBSTONES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(tab_id)
    }
    pub(crate) fn normalize_scrollback_key(path: &Path) -> PathBuf {
        normalize_scrollback_path(path)
    }
    pub(crate) fn has_active_hosted_scrollback_norm(norm: &Path) -> bool {
        lookup_hosted_scrollback_norm(norm, None).is_some()
    }
    pub(crate) fn record_hosted_scrollback_baseline(
        tab_id: &str,
        path: &Path,
        owner_id: Option<&str>,
        generation: &str,
        fg_fd: Option<&kaya_core::pty::FgDetectFd>,
    ) -> bool {
        let norm = normalize_scrollback_path(path);
        let Some(h) = lookup_hosted_scrollback_norm(&norm, None) else {
            return owner_id.is_some_and(is_retired_hosted_owner);
        };
        if owner_id != Some(h.owner_id.as_str()) {
            return true;
        }
        let key = (path.to_path_buf(), generation.to_owned());
        {
            let _g = lock_sb();
            if tombstoned(tab_id) {
                return true;
            }
            let mut b = GENERATION_SCROLLBACK_BASELINES.lock();
            if lookup_hosted_scrollback_norm(&norm, Some(&h.owner_id)).is_none() {
                return true;
            }
            b.retain(|(p, g), e| {
                p != path || (g == generation && e.owner_id.as_deref() == Some(h.owner_id.as_str()))
            });
            if matches!(
                b.get(&key).map(|e| &e.state),
                Some(BaselineState::Established { .. })
            ) {
                return true;
            }
        }
        let (f1, kc, f2) = (
            query_hosted_fence_off_lock(&h),
            check_kernel_pty_drain(fg_fd),
            query_hosted_fence_off_lock(&h),
        );
        let next = match (f1, f2) {
            (Some(a), Some(b))
                if (a.reader_busy_seq & 1) == 0
                    && (b.reader_busy_seq & 1) == 0
                    && a.reader_busy_seq == b.reader_busy_seq
                    && b.flushed_bytes >= b.enqueued_bytes
                    && a.offset.monotonic_written == b.offset.monotonic_written
                    && kc == KernelDrainCheck::ConfirmedZero =>
            {
                BaselineState::Established {
                    offset: b.offset.monotonic_written,
                }
            }
            _ => BaselineState::AwaitingDrain {
                observed_stall_epoch: 0,
            },
        };
        let _g = lock_sb();
        if tombstoned(tab_id) {
            return true;
        }
        let mut b = GENERATION_SCROLLBACK_BASELINES.lock();
        if lookup_hosted_scrollback_norm(&norm, Some(&h.owner_id)).is_none() {
            return true;
        }
        let eff = Some(h.owner_id);
        b.retain(|(p, g), e| p != path || (g == generation && e.owner_id == eff));
        if !matches!(
            b.get(&key).map(|e| &e.state),
            Some(BaselineState::Established { .. })
        ) {
            b.insert(
                key,
                GenerationBaselineEntry {
                    owner_id: eff,
                    state: next,
                },
            );
        }
        true
    }
    pub(crate) fn read_hosted_scrollback_for_generation(
        tab_id: &str,
        path: &Path,
        expected_owner: Option<&str>,
        generation: &str,
        max_raw_bytes: usize,
    ) -> Option<Result<GenerationScrollbackRead, String>> {
        use GenerationScrollbackRead::{Content, NoBaseline};
        let norm = normalize_scrollback_path(path);
        let Some(h) = lookup_hosted_scrollback_norm(&norm, None) else {
            return expected_owner
                .is_some_and(is_retired_hosted_owner)
                .then_some(Ok(NoBaseline));
        };
        if expected_owner.is_some_and(|o| o != h.owner_id)
            || is_delete_inflight_or_fenced_norm(&norm)
        {
            return Some(Ok(NoBaseline));
        }
        let key = (path.to_path_buf(), generation.to_owned());
        let check_offset = |want: Option<u64>| {
            let _g = lock_sb();
            if tombstoned(tab_id) {
                return None;
            }
            let b = GENERATION_SCROLLBACK_BASELINES.lock();
            if lookup_hosted_scrollback_norm(&norm, Some(&h.owner_id)).is_none() {
                return None;
            }
            match b.get(&key) {
                Some(GenerationBaselineEntry {
                    owner_id: Some(o),
                    state: BaselineState::Established { offset },
                }) if o == &h.owner_id && want.is_none_or(|w| w == *offset) => Some(*offset),
                _ => None,
            }
        };
        let Some(offset) = check_offset(None) else {
            return Some(Ok(NoBaseline));
        };
        match read_hosted_range_off_lock(&h, offset, max_raw_bytes) {
            Ok((raw, truncated)) => {
                let ok = !is_delete_inflight_or_fenced_norm(&norm)
                    && check_offset(Some(offset)).is_some();
                Some(Ok(if ok {
                    Content { raw, truncated }
                } else {
                    NoBaseline
                }))
            }
            Err(e) if e == "hosted_scrollback_stale_owner" => Some(Ok(NoBaseline)),
            Err(e) => Some(Err(e)),
        }
    }
    pub(crate) fn begin_delete_hosted_scrollback(
        path: &Path,
    ) -> Result<(bool, HostedScrollbackPathGuard), String> {
        match delete_scrollback_under_gate(path, None) {
            HostedGateDeleteStep::HostDeleted(g) => Ok((false, g)),
            HostedGateDeleteStep::LocalUnlink(g) => Ok((true, g)),
            HostedGateDeleteStep::Failed(e) => Err(e),
        }
    }
}
#[cfg(not(unix))]
mod hosted_sb {
    use std::path::{Path, PathBuf};
    pub(crate) fn normalize_scrollback_key(p: &Path) -> PathBuf {
        p.to_path_buf()
    }
    pub(crate) fn has_active_hosted_scrollback_norm(_: &Path) -> bool {
        false
    }
    pub(crate) fn record_hosted_scrollback_baseline(
        _: &str,
        _: &Path,
        _: Option<&str>,
        _: &str,
        _: Option<&kaya_core::pty::FgDetectFd>,
    ) -> bool {
        false
    }
    pub(crate) fn read_hosted_scrollback_for_generation(
        _: &str,
        _: &Path,
        _: Option<&str>,
        _: &str,
        _: usize,
    ) -> Option<Result<super::super::GenerationScrollbackRead, String>> {
        None
    }
    pub(crate) fn begin_delete_hosted_scrollback(_: &Path) -> Result<(bool, ()), String> {
        Ok((true, ()))
    }
}
pub(crate) use hosted_sb::*;

const HOSTED_SHUTDOWN_ALL_TIMEOUT_MS: u64 = 5_000;

/// 静默解绑前端 UI（零 `"eof"`、不杀宿主进程、保留 `PaneWriteDomain` / `SharedWriter` / S2 授权），
/// 并将后端 `PtyEntry.session.id` 轮换为 `detached-<uuid>` 供后台观测与下次重连复用。
pub(crate) async fn detach_shell_ui_impl(state: &PtyState, session_id: &str) -> Result<(), String> {
    if state
        .sessions
        .lock()
        .iter()
        .any(|e| e.session.id == session_id && e.hosted_pane_id.is_none())
    {
        return Ok(());
    }
    let hosted = state.hosted();
    if !hosted.is_enabled() {
        state.parser_ledger.close_session(session_id);
        return Ok(());
    }
    let snaps = Arc::clone(&state.live_snapshots);
    let h_bg = Arc::clone(&hosted);
    let sid_bg = session_id.to_owned();
    let detached_pane = tauri::async_runtime::spawn_blocking(move || {
        h_bg.detach_ui_by_gui_session_id(&sid_bg, &snaps)
    })
    .await
    .map_err(|e| format!("detach_shell_ui join error: {e}"))?;
    state.parser_ledger.close_session(session_id);
    if detached_pane.is_none() && is_backend_placeholder_sid(session_id) {
        return Ok(());
    }
    let obs = state.begin_observation_source_update();
    {
        let _el = state.hosted_entries_lock.lock();
        if Arc::ptr_eq(&state.hosted(), &hosted) {
            let from_fallback = detached_pane.is_none();
            let pane_id = detached_pane.or_else(|| {
                state
                    .sessions
                    .lock()
                    .iter()
                    .find(|e| e.session.id == session_id)
                    .and_then(|e| e.hosted_pane_id.clone())
            });
            if let Some(pid) = pane_id {
                if let Some((cur_dom, HostedPaneGuiState::LiveBackend)) =
                    hosted.pane_close_state(&pid)
                {
                    let det = format!("detached-{}", uuid::Uuid::new_v4());
                    let matches_sid = state.sessions.lock().iter().any(|e| {
                        e.session.id == session_id
                            && e.hosted_pane_id.as_deref() == Some(pid.as_str())
                            && Arc::ptr_eq(&e.domain, &cur_dom)
                            && e.session.alive.load(SeqCst)
                    });
                    if matches_sid {
                        let _ = rotate_existing_domain_entry_locked(state, &pid, &cur_dom, &det);
                        if from_fallback {
                            state.live_snapshots.discard_for_pane(&pid);
                        }
                    } else if !has_live_domain_entry(state, &pid, &cur_dom) {
                        if let Some(a) = hosted
                            .backend_entry_for_pane(&pid)
                            .filter(|a| Arc::ptr_eq(&a.domain, &cur_dom))
                        {
                            install_hosted_entry_locked(state, det, None, a);
                        }
                    }
                }
            }
        }
    }
    if let Some(u) = obs {
        u.finish(vec![]);
    }
    Ok(())
}

fn evict_hosted_entries_locked(
    state: &PtyState,
    flip_alive: bool,
    mut pred: impl FnMut(&PtyEntry) -> bool,
) {
    let mut removed = Vec::new();
    state.sessions.lock().retain(|e| {
        let Some(pid) = e.hosted_pane_id.as_ref() else {
            return true;
        };
        if !pred(e) {
            return true;
        }
        if flip_alive {
            e.session.alive.store(false, SeqCst);
        }
        removed.push((
            e.session.id.clone(),
            pid.clone(),
            e.domain.registration_id().to_owned(),
            Arc::clone(&e.domain),
            e.session.writer.clone(),
        ));
        false
    });
    for (sid, pid, oid, dom, w) in removed {
        state.parser_ledger.close_session(&sid);
        let hist = state.session_histories.lock().remove(&sid);
        state.baked_agy_resume_commands.lock().remove(&sid);
        cleanup_removed_session_resources(state, &pid, &oid, &dom, &w, hist.as_ref());
        state.live_snapshots.discard_for_pane(&pid);
    }
}

/// 显式结束全部后台托管终端：先摘除所有客户端 `PtyEntry` / `WriterEntry` 释放全部 `fg_fd` 副本，
/// 再锁外下发 `ShutdownAll` RPC，最后清扫窗口内竞态残留的失效条目。
pub(crate) async fn pty_host_shutdown_all_impl(state: &PtyState) -> Result<u32, String> {
    let _sd_gate = state.hosted_shutdown_gate.lock().await;
    let obs = state.begin_observation_source_update();
    let hosted = {
        let _el = state.hosted_entries_lock.lock();
        let h = state.hosted();
        if !h.is_enabled() || h.is_stopping() {
            None
        } else {
            evict_hosted_entries_locked(state, false, |_| true);
            Some(h)
        }
    };
    if let Some(u) = obs {
        u.finish(vec![]);
    }
    let Some(hosted) = hosted else {
        return Ok(0);
    };
    let snaps = Arc::clone(&state.live_snapshots);
    let closed = tauri::async_runtime::spawn_blocking(move || {
        hosted.shutdown_all(&snaps, HOSTED_SHUTDOWN_ALL_TIMEOUT_MS)
    })
    .await
    .map_err(|e| format!("pty_host_shutdown_all join error: {e}"))?;
    let obs2 = state.begin_observation_source_update();
    {
        let _el = state.hosted_entries_lock.lock();
        let cur = state.hosted();
        if !cur.is_stopping() {
            evict_hosted_entries_locked(state, true, |e| {
                e.hosted_pane_id.as_deref().is_some_and(|pid| {
                    cur.pane_close_state(pid)
                        .is_none_or(|(d, _)| !Arc::ptr_eq(&d, &e.domain))
                })
            });
        }
    }
    if let Some(u) = obs2 {
        u.finish(vec![]);
    }
    Ok(closed)
}

/// 降级后手动重试连接 `kaya-pty-host`、清理已断连旧宿主的失效窗格并重新登记全部存活后端窗格。
pub(crate) async fn pty_host_retry_connect_impl(
    state: &PtyState,
) -> Result<super::hosted_snapshot::PtyHostStatusDto, String> {
    let hosted = state.hosted();
    if !hosted.is_enabled() {
        return Ok(hosted.status_dto());
    }
    #[cfg(test)]
    let catalog_override = state.catalog_override.clone();
    let h_bg = Arc::clone(&hosted);
    let snaps = Arc::clone(&state.live_snapshots);
    let attached = tauri::async_runtime::spawn_blocking(move || {
        #[cfg(test)]
        let catalog =
            catalog_override.unwrap_or_else(|| kaya_core::agents::catalog::load_catalog_from(None));
        #[cfg(not(test))]
        let catalog = kaya_core::agents::catalog::load_catalog();
        h_bg.retry_connect_with_snapshots(&catalog, &snaps).1
    })
    .await
    .map_err(|e| format!("pty_host_retry_connect join error: {e}"))?;
    install_boot_attached_entries(state, attached);
    let obs = state.begin_observation_source_update();
    {
        let _el = state.hosted_entries_lock.lock();
        let cur = state.hosted();
        if Arc::ptr_eq(&cur, &hosted) && !cur.is_stopping() {
            evict_hosted_entries_locked(state, true, |e| {
                e.hosted_pane_id.as_deref().is_some_and(|pid| {
                    cur.pane_close_state(pid)
                        .is_none_or(|(d, _)| !Arc::ptr_eq(&d, &e.domain))
                })
            });
        }
    }
    if let Some(u) = obs {
        u.finish(vec![]);
    }
    Ok(state.hosted().status_dto())
}

#[cfg(all(test, unix))]
#[path = "hosted_tauri_test.rs"]
mod tests;
