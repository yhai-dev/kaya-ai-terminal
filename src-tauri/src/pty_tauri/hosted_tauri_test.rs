use super::*;
use crate::pty_host_client::conn::{write_manifest_atomic, ClientRegLock, DEFAULT_RPC_TIMEOUT};
use crate::pty_host_client::manager::PtyHostPaths;
use crate::pty_host_client::transport::{ensure_dir_0700, recv_frame_with_fd, send_frame};
use crate::pty_host_client::PtyHostArtifact;
use crate::pty_tauri::hosted::{HostedCreateOutcome, HostedRuntime};
use crate::pty_tauri::hosted_create::{
    try_create_or_attach_hosted as create_with_hook, HOOK_AFTER_CREATE,
};
use kaya_core::llm::control_grants;
use kaya_pty_host::server::{HostServer, HostServerConfig, HostServerHandle};
use kaya_pty_protocol::{
    socket_path_for, token_file_path, ControlRequest, ControlResponse, FrameKind, HostId,
    HostRecord, HostRole, PaneId, RegistryManifest, PTY_HOST_PROTOCOL_VERSION,
};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    pred()
}

fn start_host(tmp: &tempfile::TempDir, tag: &str, sha: &str) -> (PtyHostPaths, HostServerHandle) {
    let paths = PtyHostPaths {
        control_dir: tmp.path().join(format!("ctrl-{tag}")),
        runtime_dir: tmp.path().join(format!("rt-{tag}")),
        terminal_dir: tmp.path().join(format!("term-{tag}")),
    };
    let host = HostServer::start(HostServerConfig {
        host_id: HostId::parse(&format!("h-{tag}")).unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha.to_owned(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();
    (paths, host)
}

fn new_rt(paths: PtyHostPaths, sha: &str) -> HostedRuntime {
    HostedRuntime::new_enabled(
        paths,
        Some(PtyHostArtifact {
            source_path: PathBuf::from("/never-spawned"),
            sha256: sha.to_owned(),
            version: "1.2.0".into(),
        }),
        "4.0.0".into(),
    )
}

fn mk_state() -> PtyState {
    PtyState::new(
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
    )
}

fn seed_surviving_pane(paths: &PtyHostPaths, sha: &str, pane_id: &str) {
    let rt0 = new_rt(paths.clone(), sha);
    let core0 = Arc::clone(rt0.core.as_ref().unwrap());
    core0.manager.connect_existing_and_ensure_primary().unwrap();
    let conn = core0.manager.primary_conn().unwrap();
    let _ = conn
        .rpc(
            &ControlRequest::CreateSession {
                pane_id: PaneId::parse(pane_id).unwrap(),
                host_session_id: None,
                shell: "/bin/sh".into(),
                args: vec![],
                cwd: None,
                env: vec![],
                zdotdir_path: None,
                cols: 90,
                rows: 30,
                scrollback_enabled: true,
            },
            DEFAULT_RPC_TIMEOUT,
        )
        .unwrap();
}

#[test]
fn build_hosted_env_enforces_round_127_precedence_and_prepare_params() {
    let _home_lock = crate::HOME_LOCK.lock();
    let zdir = PathBuf::from("/tmp/kaya-zdot-test");
    let mut inherited = HashMap::new();
    inherited.insert("LANG".into(), "zh_CN.UTF-8".into());
    inherited.insert("TERM".into(), "dumb-from-user".into());
    inherited.insert("ZDOTDIR".into(), "/should-be-skipped".into());
    inherited.insert("CUSTOM_TOOL".into(), "ok".into());

    let zsh_env: BTreeMap<String, String> =
        build_hosted_env_with_inherited("/bin/zsh", Some("/tmp"), Some(&zdir), Some(&inherited))
            .into_iter()
            .collect();
    // Round-127 precedence: inherited overrides locale fallback, skips inherited ZDOTDIR,
    // mounts per-session ZDOTDIR, and forces final TERM=xterm-256color.
    assert_eq!(
        zsh_env.get("TERM").map(String::as_str),
        Some("xterm-256color")
    );
    assert_eq!(zsh_env.get("LANG").map(String::as_str), Some("zh_CN.UTF-8"));
    assert_eq!(zsh_env.get("CUSTOM_TOOL").map(String::as_str), Some("ok"));
    assert_eq!(
        zsh_env.get("YUNHOU_TERMINAL").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        zsh_env.get("ZDOTDIR").map(String::as_str),
        Some("/tmp/kaya-zdot-test")
    );
    assert!(zsh_env.contains_key("YH_CWD"));

    // Bash ignores ZDOTDIR and must NOT receive ZDOTDIR (neither inherited nor per-session).
    let bash_env: BTreeMap<String, String> =
        build_hosted_env_with_inherited("/bin/bash", Some("/tmp"), Some(&zdir), Some(&inherited))
            .into_iter()
            .collect();
    assert_eq!(
        bash_env.get("TERM").map(String::as_str),
        Some("xterm-256color")
    );
    assert!(!bash_env.contains_key("ZDOTDIR"));

    // prepare_hosted_params wires bash --rcfile vs zsh ZDOTDIR and creates init_dir.
    let bash_args = CreateSessionArgs {
        launch: None,
        shell: Some("/bin/bash".into()),
        cols: Some(100),
        rows: Some(32),
        cwd: Some("/tmp".into()),
        tab_id: Some("pane-param-bash".into()),
        scrollback_persistence: Some(false),
    };
    let bp = prepare_hosted_params("pane-param-bash", &bash_args, 100, 32).unwrap();
    assert_eq!(bp.cols, 100);
    assert_eq!(bp.rows, 32);
    assert!(!bp.scrollback_enabled);
    assert_eq!(bp.args.first().map(String::as_str), Some("--rcfile"));
    let bdir = PathBuf::from(bp.zdotdir_path.as_ref().unwrap());
    assert!(bdir.exists());
    let _ = std::fs::remove_dir_all(&bdir);

    let zsh_args = CreateSessionArgs {
        launch: None,
        shell: Some("/bin/zsh".into()),
        cols: Some(120),
        rows: Some(40),
        cwd: None,
        tab_id: Some("pane-param-zsh".into()),
        scrollback_persistence: None,
    };
    let zp = prepare_hosted_params("pane-param-zsh", &zsh_args, 120, 40).unwrap();
    assert!(zp.scrollback_enabled);
    assert_eq!(zp.args, vec!["-i", "-l"]);
    let zdir_real = PathBuf::from(zp.zdotdir_path.as_ref().unwrap());
    assert!(zdir_real.exists());
    let _ = std::fs::remove_dir_all(&zdir_real);
}

#[test]
fn b1_same_domain_rotation_preserves_alive_and_grants_while_cross_domain_prunes() {
    let tmp = tempfile::tempdir().unwrap();
    let sha = "a".repeat(64);
    let (paths1, host1) = start_host(&tmp, "d1b-b1-h1", &sha);
    seed_surviving_pane(&paths1, &sha, "pane-rot-1");

    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths1.clone(), &sha));
    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    let attached1 = state.hosted().backend_attach_surviving_sessions(&catalog);
    assert_eq!(attached1.len(), 1);
    let bg_sid = attached1[0].backend_session_id.clone();
    let dom1 = Arc::clone(&attached1[0].domain);
    let alive1 = Arc::clone(&attached1[0].alive);
    install_boot_attached_entries(&state, attached1);

    control_grants::grant(&state.control_grants, "pane-rot-1", "claude".into(), 1001);
    state
        .baked_agy_resume_commands
        .lock()
        .insert(bg_sid.clone(), Some("old-resume".into()));

    // Phase-1 -> Phase-2 same-domain rotation via install_hosted_entry_locked:
    // MUST NOT duplicate PtyEntry, MUST keep alive=true and preserve S2 control_grants.
    let reattach_att = state.hosted().backend_entry_for_pane("pane-rot-1").unwrap();
    assert!(Arc::ptr_eq(&reattach_att.domain, &dom1));
    let gui_sid_1 = "gui-rot-1".to_owned();
    {
        let _el = state.hosted_entries_lock.lock();
        install_hosted_entry_locked(&state, gui_sid_1.clone(), None, reattach_att);
    }
    assert_eq!(state.sessions.lock().len(), 1);
    let obs1 = state.observation_identity_checked("pane-rot-1").unwrap();
    assert_eq!(obs1.session_id, gui_sid_1);
    assert_eq!(obs1.writer_registration, dom1.registration_id());
    assert!(alive1.load(SeqCst));
    assert!(!state.session_histories.lock().contains_key(&bg_sid));
    assert!(state.session_histories.lock().contains_key(&gui_sid_1));
    assert!(!state.baked_agy_resume_commands.lock().contains_key(&bg_sid));
    assert!(
        control_grants::is_granted(&state.control_grants, "pane-rot-1", "claude", 1001),
        "S2 control grant must survive same-domain session rotation"
    );

    // GUI reload rotation gui_sid_1 -> gui_sid_2 on same live domain.
    let reattach_att2 = state.hosted().backend_entry_for_pane("pane-rot-1").unwrap();
    let gui_sid_2 = "gui-rot-2".to_owned();
    {
        let _el = state.hosted_entries_lock.lock();
        install_hosted_entry_locked(&state, gui_sid_2.clone(), None, reattach_att2);
    }
    assert_eq!(state.sessions.lock().len(), 1);
    assert_eq!(
        state
            .observation_identity_checked("pane-rot-1")
            .unwrap()
            .session_id,
        gui_sid_2
    );
    assert!(alive1.load(SeqCst));
    assert!(!state.session_histories.lock().contains_key(&gui_sid_1));
    assert!(control_grants::is_granted(
        &state.control_grants,
        "pane-rot-1",
        "claude",
        1001
    ));

    // [B3] Simulate host #1 disconnect -> pane_domain AND pane_gui_state must both fail closed.
    host1.request_shutdown();
    assert!(wait_until(Duration::from_secs(5), || {
        state.hosted().pane_gui_state("pane-rot-1") == HostedPaneGuiState::Gone
    }));
    assert!(
        state.hosted().pane_domain("pane-rot-1").is_none(),
        "pane_domain must fail closed to None once HostConn disconnects"
    );

    // Cross-domain replacement on host #2 MUST prune dom1, flip alive1=false, and revoke S2 grant.
    let (paths2, host2) = start_host(&tmp, "d1b-b1-h2", &sha);
    seed_surviving_pane(&paths2, &sha, "pane-rot-1");
    state.install_hosted_runtime(new_rt(paths2.clone(), &sha));
    let attached2 = state.hosted().backend_attach_surviving_sessions(&catalog);
    assert_eq!(attached2.len(), 1);
    let dom2 = Arc::clone(&attached2[0].domain);
    assert!(!Arc::ptr_eq(&dom1, &dom2));
    install_boot_attached_entries(&state, attached2);

    assert_eq!(state.sessions.lock().len(), 1);
    let obs2 = state.observation_identity_checked("pane-rot-1").unwrap();
    assert_eq!(obs2.writer_registration, dom2.registration_id());
    assert!(!alive1.load(SeqCst));
    assert!(
        !control_grants::is_granted(&state.control_grants, "pane-rot-1", "claude", 1001),
        "S2 control grant must be revoked on cross-domain replacement"
    );

    let (w2, _, _) = state.terminal_writers.handles("pane-rot-1").unwrap();
    w2.lock().write_all(b"echo D1B_HOST2_OK\n").unwrap();
    let log2 = paths2.terminal_dir.join("pane-rot-1.log");
    assert!(wait_until(Duration::from_secs(3), || {
        std::fs::read_to_string(&log2)
            .map(|s| s.contains("D1B_HOST2_OK"))
            .unwrap_or(false)
    }));

    state.sessions.lock().clear();
    state.terminal_writers.remove("pane-rot-1");
    state.detach_hosted_clients();
    host2.request_shutdown();
}

#[test]
fn b4_boot_attach_rejects_stale_generation_and_skips_in_process_fallback_tab() {
    let tmp = tempfile::tempdir().unwrap();
    let sha = "b".repeat(64);
    let (paths1, host1) = start_host(&tmp, "d1b-b4-h1", &sha);
    seed_surviving_pane(&paths1, &sha, "pane-b4-gen");
    let (paths2, host2) = start_host(&tmp, "d1b-b4-h2", &sha);
    seed_surviving_pane(&paths2, &sha, "pane-b4-gen");
    seed_surviving_pane(&paths2, &sha, "pane-b4-local");

    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    let state = mk_state();

    // Capture stale att_1 from host #1 before state switches to host #2.
    let rt1 = new_rt(paths1, &sha);
    let mut att1_vec = rt1.backend_attach_surviving_sessions(&catalog);
    assert_eq!(att1_vec.len(), 1);
    let stale_att1 = att1_vec.remove(0);

    // Install live host #2 (both pane-b4-gen and pane-b4-local are LiveBackend on host #2).
    state.install_hosted_runtime(new_rt(paths2, &sha));
    let mut att2_vec = state.hosted().backend_attach_surviving_sessions(&catalog);
    att2_vec.sort_by(|a, b| a.pane_id.cmp(&b.pane_id));
    assert_eq!(att2_vec.len(), 2);
    let att2_gen = att2_vec.remove(0);
    let att2_local = att2_vec.remove(0);
    let dom2 = Arc::clone(&att2_gen.domain);

    // Install live host #2 entry for pane-b4-gen.
    install_boot_attached_entries(&state, vec![att2_gen]);
    assert_eq!(
        state
            .observation_identity_checked("pane-b4-gen")
            .unwrap()
            .writer_registration,
        dom2.registration_id()
    );

    // Stale att_1 arrives late while pane-b4-gen is LiveBackend under dom2 -> MUST NOT clobber dom2.
    install_boot_attached_entries(&state, vec![stale_att1]);
    assert_eq!(state.sessions.lock().len(), 1);
    assert_eq!(
        state
            .observation_identity_checked("pane-b4-gen")
            .unwrap()
            .writer_registration,
        dom2.registration_id()
    );

    // Insert an active in-process fallback PtyEntry for pane-b4-local.
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .unwrap();
    let local_writer = pair.master.take_writer().unwrap();
    let local_dom = PaneWriteDomain::new();
    let local_entry = PtyEntry {
        launch: None,
        session: PtySession {
            id: "local-fallback-sid".into(),
            master: pair.master,
            writer: Arc::new(Mutex::new(local_writer)),
            alive: Arc::new(AtomicBool::new(true)),
        },
        agy_display: Arc::new(Mutex::new(kaya_core::pty::agy_status::AgyDisplay::default())),
        tab_id: Some("pane-b4-local".into()),
        scrollback_enabled: Arc::new(AtomicBool::new(true)),
        child: Mutex::new(None),
        zdotdir: Mutex::new(None),
        domain: Arc::clone(&local_dom),
        hosted_shell_pid: None,
        hosted_pane_id: None,
        hosted_fg_fd: None,
    };
    let local_we = make_writer_entry(&local_entry).unwrap();
    state
        .terminal_writers
        .insert("pane-b4-local".into(), local_we);
    state.sessions.lock().push(local_entry);

    // Boot/retry attach for pane-b4-local MUST skip because an in-process tab entry exists.
    install_boot_attached_entries(&state, vec![att2_local]);
    let obs_local = state.observation_identity_checked("pane-b4-local").unwrap();
    assert_eq!(obs_local.session_id, "local-fallback-sid");
    assert_eq!(obs_local.writer_registration, local_dom.registration_id());

    state.sessions.lock().clear();
    state.terminal_writers.remove("pane-b4-gen");
    state.terminal_writers.remove("pane-b4-local");
    drop(rt1);
    state.detach_hosted_clients();
    host1.request_shutdown();
    host2.request_shutdown();
}

#[test]
fn b2_zdotdir_raii_cleans_pre_spawn_rejections_and_preserves_on_unreaped_disconnect_and_post_ack() {
    let tmp = tempfile::tempdir().unwrap();
    let sha = "c".repeat(64);
    let ledger = Arc::new(kaya_core::pty::parser_credit::ParserCreditLedger::production());
    let snaps = crate::pty_tauri::hosted_snapshot::LiveAttachSnapshotStore::new();
    let mk_dir = |name: &str| {
        let d = tmp.path().join(name);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    let mk_params = |pane_id: &str, dir: &std::path::Path| HostedCreateParams {
        pane_id: pane_id.to_owned(),
        shell: "/bin/sh".into(),
        args: vec![],
        cwd: None,
        env: vec![],
        zdotdir_path: Some(dir.to_string_lossy().into_owned()),
        cols: 80,
        rows: 24,
        scrollback_enabled: true,
    };

    // 1. Disabled runtime (FallbackInProcess) & invalid_pane_id both clean zdotdir_path.
    let disabled = HostedRuntime::disabled();
    let d_fb = mk_dir("z-fb");
    assert!(matches!(
        disabled.try_create_or_attach_hosted(
            mk_params("pane-z-fb", &d_fb),
            Arc::clone(&ledger),
            Arc::new(|_| Ok(())),
            &snaps,
        ),
        HostedCreateOutcome::FallbackInProcess
    ));
    assert!(!d_fb.exists(), "FallbackInProcess must clean zdotdir");

    let d_bad = mk_dir("z-bad");
    assert!(matches!(
        disabled.try_create_or_attach_hosted(
            mk_params("../bad", &d_bad),
            Arc::clone(&ledger),
            Arc::new(|_| Ok(())),
            &snaps,
        ),
        HostedCreateOutcome::Error(_)
    ));
    assert!(!d_bad.exists(), "invalid_pane_id must clean zdotdir");

    // 2. Real HostServer: genuine CreateSession Resp::Error(AlreadyExists) from host reserve(),
    //    reattach, and pre-RPC shutting_down all clean zdotdir_path.
    let (paths, host) = start_host(&tmp, "d1b-b2-real", &sha);
    let rt = new_rt(paths.clone(), &sha);
    let core = Arc::clone(rt.core.as_ref().unwrap());
    core.manager.connect_existing_and_ensure_primary().unwrap();
    // Seed pane-z-dup AFTER rt connected so rt's manager has no route and ACTUALLY sends CreateSession,
    // triggering HostServer::handle_create reserve() -> Resp::Error(AlreadyExists)!
    seed_surviving_pane(&paths, &sha, "pane-z-dup");

    let d_dup = mk_dir("z-dup");
    match rt.try_create_or_attach_hosted(
        mk_params("pane-z-dup", &d_dup),
        Arc::clone(&ledger),
        Arc::new(|_| Ok(())),
        &snaps,
    ) {
        HostedCreateOutcome::Error(e) => {
            assert_eq!(e, "pty_host_create_failed:AlreadyExists", "err={e}");
        }
        _ => panic!("expected CreateSession AlreadyExists error"),
    }
    assert!(
        !d_dup.exists(),
        "AlreadyExists rejection must clean zdotdir"
    );

    // Reattach to an existing attached pane must also delete the unused zdotdir_path.
    let d_live = mk_dir("z-live-create");
    assert!(matches!(
        rt.try_create_or_attach_hosted(
            mk_params("pane-z-reattach", &d_live),
            Arc::clone(&ledger),
            Arc::new(|_| Ok(())),
            &snaps,
        ),
        HostedCreateOutcome::Attached(ref o) if !o.reattached
    ));
    assert!(
        d_live.exists(),
        "successful fresh CreateSession hands zdotdir ownership to HostSession"
    );
    let d_re = mk_dir("z-reattach-unused");
    assert!(matches!(
        rt.try_create_or_attach_hosted(
            mk_params("pane-z-reattach", &d_re),
            Arc::clone(&ledger),
            Arc::new(|_| Ok(())),
            &snaps,
        ),
        HostedCreateOutcome::Attached(ref o) if o.reattached
    ));
    assert!(
        !d_re.exists(),
        "reattach must clean unused zdotdir_path automatically"
    );

    // Pre-RPC shutting_down must clean zdotdir immediately.
    core.inner.lock().shutting_down = true;
    let d_sd = mk_dir("z-sd");
    assert!(matches!(
        rt.try_create_or_attach_hosted(
            mk_params("pane-z-sd", &d_sd),
            Arc::clone(&ledger),
            Arc::new(|_| Ok(())),
            &snaps,
        ),
        HostedCreateOutcome::Error(ref e) if e == "pty_host_shutting_down"
    ));
    assert!(!d_sd.exists(), "pre-RPC shutting_down must clean zdotdir");
    drop(rt);
    host.request_shutdown();

    // 3. Mock UDS server tests BOTH:
    //    (a) Resp::Error(SessionClosed) on CreateSession cleans zdotdir_path immediately;
    //    (b) Post-CreateSessionAck commit_err when host cannot be synchronously reaped keeps zdotdir.
    let apaths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-mock-ack"),
        runtime_dir: tmp.path().join("rt-mock-ack"),
        terminal_dir: tmp.path().join("term-mock-ack"),
    };
    ensure_dir_0700(&apaths.control_dir).unwrap();
    ensure_dir_0700(&apaths.runtime_dir).unwrap();
    ensure_dir_0700(&apaths.terminal_dir).unwrap();
    let ahid = HostId::parse("h-mock-ack").unwrap();
    let atok = token_file_path(&apaths.control_dir, &ahid);
    std::fs::write(&atok, "e".repeat(64)).unwrap();
    std::fs::set_permissions(&atok, std::fs::Permissions::from_mode(0o600)).unwrap();
    let asock = socket_path_for(&apaths.runtime_dir, &ahid).unwrap();
    let alistener = UnixListener::bind(&asock).unwrap();
    let apid = std::process::id();
    let astarted = kaya_pty_host::vt_state::process_started_at(apid as i32).max(1);
    {
        let _lk = ClientRegLock::acquire(&apaths.control_dir).unwrap();
        write_manifest_atomic(
            &apaths.control_dir,
            &RegistryManifest {
                schema_version: 1,
                hosts: vec![HostRecord {
                    host_id: ahid.clone(),
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    binary_version: "1.2.0".into(),
                    binary_sha256: sha.clone(),
                    pid: apid,
                    started_at: astarted,
                    socket_path: asock.to_string_lossy().into_owned(),
                    token_file: atok.to_string_lossy().into_owned(),
                    role: HostRole::Primary,
                }],
            },
        )
        .unwrap();
    }
    let ahid_s = ahid.clone();
    let sha_a = sha.clone();
    let asrv = std::thread::spawn(move || {
        if let Ok((stream, _)) = alistener.accept() {
            while let Ok(Some(frame)) = recv_frame_with_fd(&stream) {
                let Ok(req) = serde_json::from_slice::<ControlRequest>(&frame.payload) else {
                    break;
                };
                match req {
                    ControlRequest::Hello { .. } => {
                        let ack = ControlResponse::HelloAck {
                            protocol_version: PTY_HOST_PROTOCOL_VERSION,
                            host_id: ahid_s.clone(),
                            binary_version: "1.2.0".into(),
                            binary_sha256: sha_a.clone(),
                            role: HostRole::Primary,
                            sessions: vec![],
                        };
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&ack).unwrap(),
                        );
                    }
                    ControlRequest::CreateSession { pane_id, .. }
                        if pane_id.as_str() == "pane-z-sc" =>
                    {
                        let err = ControlResponse::Error {
                            code: kaya_pty_protocol::HostErrorCode::SessionClosed,
                            message: "shutting_down".into(),
                        };
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&err).unwrap(),
                        );
                    }
                    ControlRequest::CreateSession {
                        host_session_id, ..
                    } => {
                        let ack = ControlResponse::CreateSessionAck {
                            host_session_id: host_session_id.unwrap(),
                            shell_pid: Some(9999),
                            offset: kaya_pty_protocol::ScrollbackOffset::default(),
                        };
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&ack).unwrap(),
                        );
                    }
                    ControlRequest::CloseSession { .. } => {
                        // Drop socket without reaping so orphan remains live on host.
                        drop(stream);
                        break;
                    }
                    _ => break,
                }
            }
        }
        drop(alistener);
    });
    let rt_ack = new_rt(apaths, &sha);
    let d_sc = mk_dir("z-session-closed");
    match rt_ack.try_create_or_attach_hosted(
        mk_params("pane-z-sc", &d_sc),
        Arc::clone(&ledger),
        Arc::new(|_| Ok(())),
        &snaps,
    ) {
        HostedCreateOutcome::Error(e) => {
            assert_eq!(e, "pty_host_create_failed:SessionClosed", "err={e}");
        }
        _ => panic!("expected CreateSession SessionClosed error"),
    }
    assert!(!d_sc.exists(), "SessionClosed rejection must clean zdotdir");

    let core_ack = Arc::clone(rt_ack.core.as_ref().unwrap());
    let core_c = Arc::clone(&core_ack);
    let d_ack = mk_dir("z-post-ack");
    let mut hook = move |stage: u8, _hid: &HostId, _hs: &kaya_pty_protocol::HostSessionId| {
        if stage == HOOK_AFTER_CREATE {
            core_c.inner.lock().shutting_down = true;
        }
    };
    let cb: &mut dyn FnMut(u8, &HostId, &kaya_pty_protocol::HostSessionId) = &mut hook;
    let out_post_ack = create_with_hook(
        &core_ack,
        PaneId::parse("pane-z-postack").unwrap(),
        mk_params("pane-z-postack", &d_ack),
        Arc::clone(&ledger),
        Arc::new(|_| Ok(())),
        &snaps,
        Some((0, cb)),
    );
    assert!(matches!(out_post_ack, HostedCreateOutcome::Error(_)));
    assert!(
        d_ack.exists(),
        "post-CreateSessionAck failure with un-reaped host session must leave zdotdir for host"
    );
    let _ = asrv.join();
    drop(rt_ack);

    // 4. In-flight CreateSession transport disconnect where host is unreachable (reap == false):
    //    guard MUST be disarmed so client does not delete zdotdir out from under a potentially spawned shell.
    let mpaths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-mock-dc"),
        runtime_dir: tmp.path().join("rt-mock-dc"),
        terminal_dir: tmp.path().join("term-mock-dc"),
    };
    ensure_dir_0700(&mpaths.control_dir).unwrap();
    ensure_dir_0700(&mpaths.runtime_dir).unwrap();
    ensure_dir_0700(&mpaths.terminal_dir).unwrap();
    let mhid = HostId::parse("h-mock-dc").unwrap();
    let tok_path = token_file_path(&mpaths.control_dir, &mhid);
    std::fs::write(&tok_path, "d".repeat(64)).unwrap();
    std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sock_path = socket_path_for(&mpaths.runtime_dir, &mhid).unwrap();
    let listener = UnixListener::bind(&sock_path).unwrap();
    let pid = std::process::id();
    let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
    {
        let _lk = ClientRegLock::acquire(&mpaths.control_dir).unwrap();
        write_manifest_atomic(
            &mpaths.control_dir,
            &RegistryManifest {
                schema_version: 1,
                hosts: vec![HostRecord {
                    host_id: mhid.clone(),
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    binary_version: "1.2.0".into(),
                    binary_sha256: sha.clone(),
                    pid,
                    started_at,
                    socket_path: sock_path.to_string_lossy().into_owned(),
                    token_file: tok_path.to_string_lossy().into_owned(),
                    role: HostRole::Primary,
                }],
            },
        )
        .unwrap();
    }
    let mhid_s = mhid.clone();
    let sha_s = sha.clone();
    let srv = std::thread::spawn(move || {
        // First connection: Hello -> HelloAck, then CreateSession -> drop socket without reply!
        if let Ok((stream, _)) = listener.accept() {
            while let Ok(Some(frame)) = recv_frame_with_fd(&stream) {
                let Ok(req) = serde_json::from_slice::<ControlRequest>(&frame.payload) else {
                    break;
                };
                match req {
                    ControlRequest::Hello { .. } => {
                        let ack = ControlResponse::HelloAck {
                            protocol_version: PTY_HOST_PROTOCOL_VERSION,
                            host_id: mhid_s.clone(),
                            binary_version: "1.2.0".into(),
                            binary_sha256: sha_s.clone(),
                            role: HostRole::Primary,
                            sessions: vec![],
                        };
                        let _ = send_frame(
                            &stream,
                            FrameKind::ControlResp,
                            &serde_json::to_vec(&ack).unwrap(),
                        );
                    }
                    ControlRequest::CreateSession { .. } => {
                        drop(stream);
                        break;
                    }
                    _ => break,
                }
            }
        }
        // Drop listener so dial_manifest_host redial gets ECONNREFUSED (reap == false).
        drop(listener);
    });
    let rt_dc = new_rt(mpaths, &sha);
    let d_dc = mk_dir("z-dc-unreaped");
    let out_dc = rt_dc.try_create_or_attach_hosted(
        mk_params("pane-z-dc", &d_dc),
        Arc::clone(&ledger),
        Arc::new(|_| Ok(())),
        &snaps,
    );
    assert!(matches!(out_dc, HostedCreateOutcome::Error(_)));
    assert!(
        d_dc.exists(),
        "in-flight CreateSession disconnect with un-reaped host must NOT delete zdotdir"
    );
    let _ = srv.join();
    drop(rt_dc);
}

fn sh_params(pane_id: &str) -> HostedCreateParams {
    HostedCreateParams {
        pane_id: pane_id.to_owned(),
        shell: "/bin/sh".into(),
        args: vec![],
        cwd: None,
        env: vec![],
        zdotdir_path: None,
        cols: 90,
        rows: 30,
        scrollback_enabled: true,
    }
}

fn try_create_or_attach_hosted_with_emit(
    state: &PtyState,
    hosted: &Arc<HostedRuntime>,
    pane_id: &str,
    params: HostedCreateParams,
    launch: Option<AgentLaunchIdentity>,
    emit_fn: HostedUiEmitFn,
) -> Option<Result<CreateSessionResult, String>> {
    try_create_or_attach_hosted_with_hook(state, hosted, pane_id, params, launch, emit_fn, || {})
}

fn try_create_or_attach_hosted_with_hook(
    state: &PtyState,
    hosted: &Arc<HostedRuntime>,
    pane_id: &str,
    params: HostedCreateParams,
    launch: Option<AgentLaunchIdentity>,
    emit_fn: HostedUiEmitFn,
    before_commit: impl FnOnce(),
) -> Option<Result<CreateSessionResult, String>> {
    let retry_p = HostedCreateParams {
        zdotdir_path: None,
        ..params.clone()
    };
    match run_hosted_step(
        state,
        hosted,
        pane_id,
        params,
        launch.clone(),
        Arc::clone(&emit_fn),
        true,
        before_commit,
    ) {
        Some(Err(None)) => {
            let cur = state.hosted();
            match run_hosted_step(state, &cur, pane_id, retry_p, launch, emit_fn, false, || {}) {
                Some(Ok(r)) => Some(Ok(r)),
                Some(Err(Some(e))) => Some(Err(e)),
                _ => None,
            }
        }
        other => other.map(|r| r.map_err(|e| e.unwrap_or_default())),
    }
}

fn collector() -> (Arc<std::sync::Mutex<Vec<HostedUiEvent>>>, HostedUiEmitFn) {
    let evs = Arc::new(std::sync::Mutex::new(Vec::<HostedUiEvent>::new()));
    let c = Arc::clone(&evs);
    let emit: HostedUiEmitFn = Arc::new(move |e| {
        c.lock().unwrap().push(e);
        Ok(())
    });
    (evs, emit)
}

fn decoded_stdout(evs: &Arc<std::sync::Mutex<Vec<HostedUiEvent>>>, sid: &str) -> String {
    use base64::Engine as _;
    let mut buf = Vec::new();
    for e in evs.lock().unwrap().iter() {
        if e.session_id == sid && e.kind == "stdout" {
            if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&e.data) {
                buf.extend_from_slice(&raw);
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[test]
fn l5d1c_phase2_reattach_rotation_and_missing_entry_reconstruction_preserve_domain_writer_and_grants(
) {
    let tmp = tempfile::tempdir().unwrap();
    let sha = "d".repeat(64);
    let (paths, host) = start_host(&tmp, "d1c-p2", &sha);
    seed_surviving_pane(&paths, &sha, "pane-d1c-boot");

    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths.clone(), &sha));
    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    let attached = state.hosted().backend_attach_surviving_sessions(&catalog);
    assert_eq!(attached.len(), 1);
    let bg_sid = attached[0].backend_session_id.clone();
    let boot_dom = Arc::clone(&attached[0].domain);
    let boot_writer = Arc::clone(&attached[0].writer);
    install_boot_attached_entries(&state, attached);
    control_grants::grant(
        &state.control_grants,
        "pane-d1c-boot",
        "claude".into(),
        2020,
    );
    state
        .baked_agy_resume_commands
        .lock()
        .insert(bg_sid.clone(), Some("stale-bg-resume".into()));

    let (evs, emit) = collector();
    let res = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        "pane-d1c-boot",
        sh_params("pane-d1c-boot"),
        None,
        emit,
    )
    .unwrap()
    .unwrap();
    assert!(res.reattached);
    assert!(res.live_snapshot_id.is_some());
    assert_eq!(state.sessions.lock().len(), 1);
    assert!(!state.session_histories.lock().contains_key(&bg_sid));
    assert!(state.session_histories.lock().contains_key(&res.session_id));
    assert!(!state.baked_agy_resume_commands.lock().contains_key(&bg_sid));
    assert!(control_grants::is_granted(
        &state.control_grants,
        "pane-d1c-boot",
        "claude",
        2020
    ));
    let id = state.observation_identity_checked("pane-d1c-boot").unwrap();
    assert_eq!(id.session_id, res.session_id);
    assert_eq!(id.writer_registration, boot_dom.registration_id());
    let (w, _, _) = state.terminal_writers.handles("pane-d1c-boot").unwrap();
    assert!(Arc::ptr_eq(&w, &boot_writer));
    w.lock().write_all(b"echo D1C_REATTACH_LIVE\n").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        decoded_stdout(&evs, &res.session_id).contains("D1C_REATTACH_LIVE")
    }));

    // Missing local PtyEntry on subsequent reattach reconstructs from backend_entry_for_pane
    // preserving exact same Arc<PaneWriteDomain> and SharedWriter.
    state.sessions.lock().clear();
    let (_, emit2) = collector();
    let res2 = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        "pane-d1c-boot",
        sh_params("pane-d1c-boot"),
        None,
        emit2,
    )
    .unwrap()
    .unwrap();
    assert!(res2.reattached);
    let id2 = state.observation_identity_checked("pane-d1c-boot").unwrap();
    assert_eq!(id2.session_id, res2.session_id);
    assert_eq!(id2.writer_registration, boot_dom.registration_id());
    let (w2, _, _) = state.terminal_writers.handles("pane-d1c-boot").unwrap();
    assert!(Arc::ptr_eq(&w2, &boot_writer));

    state.sessions.lock().clear();
    state.terminal_writers.remove("pane-d1c-boot");
    state.detach_hosted_clients();
    host.request_shutdown();
}

#[test]
fn l5d1c_commit_races_superseded_detach_gone_runtime_swap_and_fallback_prune() {
    let tmp = tempfile::tempdir().unwrap();
    let sha = "e".repeat(64);
    let (paths, host) = start_host(&tmp, "d1c-races", &sha);
    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths.clone(), &sha));

    // Case 1: Fresh create (Call 1) pauses before commit while Call 2 reattaches and commits first.
    let (_, emit1) = collector();
    let res1 = try_create_or_attach_hosted_with_hook(
        &state,
        &state.hosted(),
        "pane-r-sup",
        sh_params("pane-r-sup"),
        None,
        emit1,
        || {
            let (_, emit2) = collector();
            let res2 = try_create_or_attach_hosted_with_emit(
                &state,
                &state.hosted(),
                "pane-r-sup",
                sh_params("pane-r-sup"),
                None,
                emit2,
            )
            .unwrap()
            .unwrap();
            assert!(res2.reattached);
        },
    )
    .unwrap()
    .unwrap();
    assert!(!res1.reattached);
    assert_eq!(state.sessions.lock().len(), 1);
    let obs_sup = state.observation_identity_checked("pane-r-sup").unwrap();
    assert_ne!(obs_sup.session_id, res1.session_id);

    // Case 2: Fresh create pauses before commit while detach_ui flips pane to LiveBackend
    // -> must install detached-* backend entry so pane stays observable.
    let (_, emit_det) = collector();
    let hosted = state.hosted();
    let _ = try_create_or_attach_hosted_with_hook(
        &state,
        &hosted,
        "pane-r-det",
        sh_params("pane-r-det"),
        None,
        emit_det,
        || {
            if let HostedPaneGuiState::LiveGui(sid) = hosted.pane_gui_state("pane-r-det") {
                assert_eq!(
                    hosted
                        .detach_ui_by_gui_session_id(&sid, &state.live_snapshots)
                        .as_deref(),
                    Some("pane-r-det")
                );
            } else {
                panic!("expected LiveGui before simulated detach");
            }
        },
    )
    .unwrap()
    .unwrap();
    let obs_det = state.observation_identity_checked("pane-r-det").unwrap();
    assert!(obs_det.session_id.starts_with("detached-"));

    // Case 3: Fresh create pauses before commit while pane closes (Gone) -> zero zombie PtyEntry.
    let (_, emit_gone) = collector();
    let hosted_g = state.hosted();
    let _ = try_create_or_attach_hosted_with_hook(
        &state,
        &hosted_g,
        "pane-r-gone",
        sh_params("pane-r-gone"),
        None,
        emit_gone,
        || {
            assert!(hosted_g.close_hosted_session("pane-r-gone", &state.live_snapshots));
        },
    )
    .unwrap()
    .unwrap();
    assert!(state.observation_identity("pane-r-gone").is_none());
    assert!(state.terminal_writers.handles("pane-r-gone").is_none());

    // Case 4 [B3]: Host runtime swapped before commit -> MUST return Err("pty_host_shutting_down"),
    // discard snapshot, detach UI / close parser_ledger, and prune old_rt's stale PtyEntry.
    let (_, emit_swap) = collector();
    let old_rt = state.hosted();
    let swap_out = try_create_or_attach_hosted_with_hook(
        &state,
        &old_rt,
        "pane-r-swap",
        sh_params("pane-r-swap"),
        None,
        emit_swap,
        || {
            state.install_hosted_runtime(HostedRuntime::disabled());
        },
    )
    .unwrap();
    assert_eq!(swap_out.err().as_deref(), Some("pty_host_shutting_down"));
    assert!(state.observation_identity("pane-r-swap").is_none());
    assert_eq!(
        old_rt.pane_gui_state("pane-r-swap"),
        HostedPaneGuiState::LiveBackend
    );

    // Case 5: FallbackInProcess after host crash / disabled runtime prunes stale hosted PtyEntry.
    let (_, emit_fb) = collector();
    assert!(try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        "pane-r-sup",
        sh_params("pane-r-sup"),
        None,
        emit_fb,
    )
    .is_none());
    assert!(state.observation_identity("pane-r-sup").is_none());
    assert!(state.terminal_writers.handles("pane-r-sup").is_none());

    state.sessions.lock().clear();
    state.terminal_writers.remove("pane-r-det");
    old_rt.detach_all_clients();
    drop(old_rt);
    host.request_shutdown();
}

#[test]
fn l5d1c_r2_cross_gen_guard_in_process_takeover_launch_gating_retry_and_pwsh_bypass() {
    let tmp = tempfile::tempdir().unwrap();
    let sha = "f".repeat(64);
    let (paths, host) = start_host(&tmp, "d1c-r2", &sha);
    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths.clone(), &sha));

    // [B5] PowerShell shells bypass hosted path on macOS while POSIX shells use hosted.
    assert!(should_bypass_hosted_for_shell("pwsh"));
    assert!(should_bypass_hosted_for_shell("/opt/homebrew/bin/pwsh"));
    assert!(should_bypass_hosted_for_shell("powershell.exe"));
    assert!(!should_bypass_hosted_for_shell("/bin/zsh"));
    assert!(!should_bypass_hosted_for_shell("/bin/bash"));

    // [B2] In-process -> Hosted takeover reaps in-process PtyEntry AND evicts active scrollback pipe.
    let tab_takeover = "pane-r2-takeover";
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .unwrap();
    let local_writer = pair.master.take_writer().unwrap();
    let local_alive = Arc::new(AtomicBool::new(true));
    let local_dom = PaneWriteDomain::new();
    let local_entry = PtyEntry {
        launch: None,
        session: PtySession {
            id: "local-takeover-sid".into(),
            master: pair.master,
            writer: Arc::new(Mutex::new(local_writer)),
            alive: Arc::clone(&local_alive),
        },
        agy_display: Arc::new(Mutex::new(kaya_core::pty::agy_status::AgyDisplay::default())),
        tab_id: Some(tab_takeover.into()),
        scrollback_enabled: Arc::new(AtomicBool::new(true)),
        child: Mutex::new(None),
        zdotdir: Mutex::new(None),
        domain: Arc::clone(&local_dom),
        hosted_shell_pid: None,
        hosted_pane_id: None,
        hosted_fg_fd: None,
    };
    let local_we = make_writer_entry(&local_entry).unwrap();
    state.terminal_writers.insert(tab_takeover.into(), local_we);
    state.sessions.lock().push(local_entry);
    let old_pipe = Arc::new(super::super::ScrollbackSessionPipe::new(
        tab_takeover.into(),
        local_dom.registration_id().to_owned(),
    ));
    super::super::register_active_scrollback_pipe(Arc::clone(&old_pipe));
    assert!(!old_pipe.closed.load(SeqCst));

    let launch_id: AgentLaunchIdentity = serde_json::from_value(serde_json::json!({
        "attempt_id": uuid::Uuid::new_v4().to_string(),
        "agent_id": "claude",
    }))
    .unwrap();
    let (_, emit_tk) = collector();
    let fresh_res = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        tab_takeover,
        sh_params(tab_takeover),
        Some(launch_id.clone()),
        emit_tk,
    )
    .unwrap()
    .unwrap();
    assert!(!fresh_res.reattached);
    assert!(!local_alive.load(SeqCst), "in-process entry must be reaped");
    assert!(
        old_pipe.closed.load(SeqCst),
        "in-process ACTIVE_SCROLLBACK_PIPES must be closed on hosted takeover"
    );
    let obs_tk = state.observation_identity_checked(tab_takeover).unwrap();
    assert_eq!(obs_tk.session_id, fresh_res.session_id);
    assert!(
        state
            .sessions
            .lock()
            .iter()
            .find(|e| e.session.id == fresh_res.session_id)
            .unwrap()
            .launch
            .is_some(),
        "fresh create must arm AgentLaunchIdentity"
    );

    // [B4] Reattach MUST NOT arm launch (even if caller passes Some(launch)), AND MUST clear any
    // previously unconsumed e.launch while self-healing evicted terminal_writers ([P2]).
    state.terminal_writers.remove(tab_takeover);
    let (_, emit_re) = collector();
    let re_res = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        tab_takeover,
        sh_params(tab_takeover),
        Some(launch_id),
        emit_re,
    )
    .unwrap()
    .unwrap();
    assert!(re_res.reattached);
    assert!(
        state
            .sessions
            .lock()
            .iter()
            .find(|e| e.session.id == re_res.session_id)
            .unwrap()
            .launch
            .is_none(),
        "reattach must clear stale e.launch and never arm launch on surviving shell"
    );
    assert!(
        state.observation_identity_checked(tab_takeover).is_ok(),
        "rotation must self-heal evicted terminal_writers"
    );

    // [B1] Cross-generation guard: stale commit with wrong expected_domain (or None) while live
    // dom2 is in LiveGui or LiveBackend MUST NOT overwrite or rotate dom2's PtyEntry.
    let stale_dom = PaneWriteDomain::new();
    let live_sid_before = re_res.session_id.clone();
    let mk_stale_out = |sid: &str, dom: Option<Arc<PaneWriteDomain>>| {
        super::super::hosted::HostedUiAttachOutcome {
            gui_session_id: sid.into(),
            reattached: true,
            live_snapshot_id: None,
            domain: dom,
            fresh_entry: None,
            previous_gui_session_id: None,
        }
    };
    {
        let _el = state.hosted_entries_lock.lock();
        let h = state.hosted();
        let mut o1 = mk_stale_out("stale-gui-sid", Some(Arc::clone(&stale_dom)));
        commit_attached_locked(&state, &h, tab_takeover, None, &mut o1);
        let mut o2 = mk_stale_out("exited-gui-sid", None);
        commit_attached_locked(&state, &h, tab_takeover, None, &mut o2);
    }
    assert_eq!(
        state
            .observation_identity_checked(tab_takeover)
            .unwrap()
            .session_id,
        live_sid_before
    );
    // Even after live pane detaches to LiveBackend, stale commit with stale_dom must NOT touch it.
    assert_eq!(
        state
            .hosted()
            .detach_ui_by_gui_session_id(&live_sid_before, &state.live_snapshots)
            .as_deref(),
        Some(tab_takeover)
    );
    {
        let _el = state.hosted_entries_lock.lock();
        let h = state.hosted();
        let mut o3 = mk_stale_out("stale-gui-sid", Some(Arc::clone(&stale_dom)));
        commit_attached_locked(&state, &h, tab_takeover, None, &mut o3);
    }
    assert_eq!(
        state
            .observation_identity_checked(tab_takeover)
            .unwrap()
            .session_id,
        live_sid_before
    );

    // [B2] FallbackInProcess racing with runtime recovery / retry_connect retries ONCE and attaches!
    let live_rt = state.hosted();
    let disabled_rt = Arc::new(HostedRuntime::disabled());
    let (_, emit_retry) = collector();
    let retry_res = try_create_or_attach_hosted_with_hook(
        &state,
        &disabled_rt,
        tab_takeover,
        sh_params(tab_takeover),
        None,
        emit_retry,
        || {
            // Simulate retry_connect installing enabled live_rt while FallbackInProcess was in flight.
            let _ = &live_rt;
        },
    )
    .expect("FallbackInProcess must retry when state.hosted() has live pane")
    .unwrap();
    assert!(retry_res.reattached);
    assert_eq!(
        state
            .observation_identity_checked(tab_takeover)
            .unwrap()
            .session_id,
        retry_res.session_id
    );

    // [B2] prune_placeholder_hosted_entries_locked removes hosted-bg-* without flipping shared alive,
    // and preserves live GUI entries.
    let live_alive = Arc::clone(
        &state
            .sessions
            .lock()
            .iter()
            .find(|e| e.session.id == retry_res.session_id)
            .unwrap()
            .session
            .alive,
    );
    {
        let _el = state.hosted_entries_lock.lock();
        prune_placeholder_hosted_entries_locked(&state, tab_takeover);
    }
    assert!(state.observation_identity_checked(tab_takeover).is_ok());
    // Rotate to hosted-bg-* placeholder, then prune_placeholder_hosted_entries_locked removes it
    // without poisoning live_alive.
    state.sessions.lock()[0].session.id = "hosted-bg-test".into();
    {
        let _el = state.hosted_entries_lock.lock();
        prune_placeholder_hosted_entries_locked(&state, tab_takeover);
    }
    assert!(state.sessions.lock().is_empty());
    assert!(
        live_alive.load(SeqCst),
        "pruning placeholder locally must not flip shared HostedPaneState.alive"
    );

    state.terminal_writers.remove(tab_takeover);
    state.detach_hosted_clients();
    host.request_shutdown();
}

#[test]
fn l5d1d_close_shell_session_all_truth_table_cases_and_fd_drop_before_close_rpc() {
    use crate::pty_tauri::close_shell_session;
    use tauri::Manager;

    let tmp = tempfile::tempdir().unwrap();
    let sha = "a".repeat(64);
    let (paths1, host1) = start_host(&tmp, "d1d-h1", &sha);
    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths1.clone(), &sha));

    // Create pane-close-1 (gui_1), grant S2 control.
    let (_, emit1) = collector();
    let r1 = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        "pane-close-1",
        sh_params("pane-close-1"),
        None,
        emit1,
    )
    .unwrap()
    .unwrap();
    control_grants::grant(&state.control_grants, "pane-close-1", "claude".into(), 3001);

    // Reattach pane-close-1 -> gui_2 supersedes gui_1.
    let (_, emit2) = collector();
    let r2 = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        "pane-close-1",
        sh_params("pane-close-1"),
        None,
        emit2,
    )
    .unwrap()
    .unwrap();
    assert!(r2.reattached);
    assert_ne!(r1.session_id, r2.session_id);

    let app = tauri::test::mock_app();
    app.manage(state);
    let st = app.state::<PtyState>();

    // Case 1: Stale close_shell_session(gui_1) while gui_2 is live -> NO-OP!
    tauri::async_runtime::block_on(close_shell_session(st.clone(), r1.session_id.clone())).unwrap();
    assert_eq!(
        st.observation_identity_checked("pane-close-1")
            .unwrap()
            .session_id,
        r2.session_id
    );
    assert!(control_grants::is_granted(
        &st.control_grants,
        "pane-close-1",
        "claude",
        3001
    ));

    // Case 2: Raw close_shell_session(pane_id) while live PtyEntry(gui_2) exists -> refused!
    tauri::async_runtime::block_on(close_shell_session(st.clone(), "pane-close-1".into())).unwrap();
    assert_eq!(
        st.hosted().pane_gui_state("pane-close-1"),
        HostedPaneGuiState::LiveGui(r2.session_id.clone())
    );
    assert_eq!(
        st.observation_identity_checked("pane-close-1")
            .unwrap()
            .session_id,
        r2.session_id
    );

    // Case 3: Detach gui_2 -> LiveBackend, then stale close_shell_session(gui_2) while PtyEntry
    // still holds gui_2 -> NO-OP (preserves PtyEntry, writers, control_grants, and host process)!
    assert_eq!(
        st.hosted()
            .detach_ui_by_gui_session_id(&r2.session_id, &st.live_snapshots)
            .as_deref(),
        Some("pane-close-1")
    );
    assert_eq!(
        st.hosted().pane_gui_state("pane-close-1"),
        HostedPaneGuiState::LiveBackend
    );
    tauri::async_runtime::block_on(close_shell_session(st.clone(), r2.session_id.clone())).unwrap();
    assert_eq!(
        st.hosted().pane_gui_state("pane-close-1"),
        HostedPaneGuiState::LiveBackend
    );
    assert_eq!(
        st.observation_identity_checked("pane-close-1")
            .unwrap()
            .session_id,
        r2.session_id
    );
    assert!(control_grants::is_granted(
        &st.control_grants,
        "pane-close-1",
        "claude",
        3001
    ));

    // Case 4: Rotate to detached-* placeholder, then explicit close_shell_session(detached-*)
    // removes PtyEntry + WriterEntry (dropping ALL client fg_fd copies BEFORE CloseSession) & kills host!
    st.sessions.lock()[0].session.id = "detached-close-test".into();
    tauri::async_runtime::block_on(close_shell_session(
        st.clone(),
        "detached-close-test".into(),
    ))
    .unwrap();
    assert!(st.sessions.lock().is_empty());
    assert!(st.terminal_writers.handles("pane-close-1").is_none());
    assert!(!control_grants::is_granted(
        &st.control_grants,
        "pane-close-1",
        "claude",
        3001
    ));
    assert_eq!(
        st.hosted().pane_gui_state("pane-close-1"),
        HostedPaneGuiState::Gone
    );

    // Case 5: Live GUI close_shell_session(gui_live) drops PtyEntry + WriterEntry before CloseSession
    // and terminates the hosted session cleanly.
    let (_, emit3) = collector();
    let r3 = try_create_or_attach_hosted_with_emit(
        &st,
        &st.hosted(),
        "pane-close-live",
        sh_params("pane-close-live"),
        None,
        emit3,
    )
    .unwrap()
    .unwrap();
    let prep_alive = Arc::clone(&st.sessions.lock()[0].session.alive);
    let prep = prepare_close_hosted_session(&st, &r3.session_id);
    // Immediately after prepare_close_hosted_session (BEFORE close_hosted_session RPC!),
    // BOTH PtyEntry (hosted_fg_fd) and WriterEntry (fg_fd) must already be dropped,
    // AND shared HostedPaneState.alive must NOT be prematurely flipped ([B2]).
    assert!(st.sessions.lock().is_empty());
    assert!(st.terminal_writers.handles("pane-close-live").is_none());
    assert!(
        prep_alive.load(SeqCst),
        "prepare_close_hosted_session must not poison shared HostedPaneState.alive before ui_rpc_lock"
    );
    match prep {
        HostedClosePrep::HostedTarget {
            hosted,
            target,
            mode,
        } => {
            assert_eq!(target, r3.session_id);
            assert!(matches!(mode, HostedCloseMode::GuiOnly));
            assert!(hosted.close_hosted_with_mode(&target, mode, &st.live_snapshots));
        }
        _ => panic!("expected HostedTarget(GuiOnly)"),
    }
    assert_eq!(
        st.hosted().pane_gui_state("pane-close-live"),
        HostedPaneGuiState::Gone
    );

    // Case 6: Stale hosted-bg-* entry while UI already attached (LiveGui) -> NO-OP!
    let (_, emit4) = collector();
    let r4 = try_create_or_attach_hosted_with_emit(
        &st,
        &st.hosted(),
        "pane-close-bg",
        sh_params("pane-close-bg"),
        None,
        emit4,
    )
    .unwrap()
    .unwrap();
    st.sessions.lock()[0].session.id = "hosted-bg-stale".into();
    tauri::async_runtime::block_on(close_shell_session(st.clone(), "hosted-bg-stale".into()))
        .unwrap();
    assert_eq!(
        st.hosted().pane_gui_state("pane-close-bg"),
        HostedPaneGuiState::LiveGui(r4.session_id.clone())
    );
    assert_eq!(st.sessions.lock().len(), 1);

    // Case 7: Cross-domain stale entry (dom1 from host1) closed after host2 has live dom2 on same
    // pane_id -> prunes local dom1 entry WITHOUT killing host2's live dom2!
    let (paths2, host2) = start_host(&tmp, "d1d-h2", &sha);
    seed_surviving_pane(&paths2, &sha, "pane-close-bg");
    st.install_hosted_runtime(new_rt(paths2, &sha));
    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    let _attached2 = st.hosted().backend_attach_surviving_sessions(&catalog);
    assert_eq!(
        st.hosted().pane_gui_state("pane-close-bg"),
        HostedPaneGuiState::LiveBackend
    );
    tauri::async_runtime::block_on(close_shell_session(st.clone(), "hosted-bg-stale".into()))
        .unwrap();
    assert!(
        st.sessions.lock().is_empty(),
        "stale dom1 entry must be pruned"
    );
    assert_eq!(
        st.hosted().pane_gui_state("pane-close-bg"),
        HostedPaneGuiState::LiveBackend,
        "closing stale dom1 must NOT kill host2's live dom2 session"
    );

    st.detach_hosted_clients();
    host1.request_shutdown();
    host2.request_shutdown();
}

#[test]
fn l5d1d_resize_hosted_session_off_lock_updates_host_rejects_zero_and_skips_in_process() {
    use crate::pty_tauri::resize_shell;
    use tauri::Manager;

    let tmp = tempfile::tempdir().unwrap();
    let sha = "b".repeat(64);
    let (paths, host) = start_host(&tmp, "d1d-rsz", &sha);
    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths, &sha));

    let (_, emit) = collector();
    let r = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        "pane-rsz-1",
        sh_params("pane-rsz-1"),
        None,
        emit,
    )
    .unwrap()
    .unwrap();

    // Also push an in-process entry to prove resize_hosted_session_off_lock returns None for it.
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .unwrap();
    let w = pair.master.take_writer().unwrap();
    state.sessions.lock().push(PtyEntry {
        launch: None,
        session: PtySession {
            id: "local-rsz-sid".into(),
            master: pair.master,
            writer: Arc::new(Mutex::new(w)),
            alive: Arc::new(AtomicBool::new(true)),
        },
        agy_display: Arc::new(Mutex::new(kaya_core::pty::agy_status::AgyDisplay::default())),
        tab_id: Some("local-rsz-tab".into()),
        scrollback_enabled: Arc::new(AtomicBool::new(true)),
        child: Mutex::new(None),
        zdotdir: Mutex::new(None),
        domain: PaneWriteDomain::new(),
        hosted_shell_pid: None,
        hosted_pane_id: None,
        hosted_fg_fd: None,
    });

    assert!(resize_hosted_session_off_lock(
        &state,
        &ResizeShellArgs {
            session_id: "local-rsz-sid".into(),
            cols: 100,
            rows: 30,
        }
    )
    .is_none());

    let app = tauri::test::mock_app();
    app.manage(state);
    let st = app.state::<PtyState>();

    // Zero dimensions rejected fail-closed.
    assert!(resize_shell(
        st.clone(),
        ResizeShellArgs {
            session_id: r.session_id.clone(),
            cols: 0,
            rows: 24,
        }
    )
    .is_err());

    // Valid resize succeeds off state.sessions lock and updates cached HostPtyMaster size.
    resize_shell(
        st.clone(),
        ResizeShellArgs {
            session_id: r.session_id.clone(),
            cols: 132,
            rows: 42,
        },
    )
    .unwrap();
    let att = st.hosted().backend_entry_for_pane("pane-rsz-1").unwrap();
    assert_eq!((att.cols, att.rows), (132, 42));
    drop(att);

    // After detach, resize_shell returns Err("session not found: ...").
    assert_eq!(
        st.hosted()
            .detach_ui_by_gui_session_id(&r.session_id, &st.live_snapshots)
            .as_deref(),
        Some("pane-rsz-1")
    );
    let err = resize_shell(
        st.clone(),
        ResizeShellArgs {
            session_id: r.session_id,
            cols: 100,
            rows: 30,
        },
    )
    .unwrap_err();
    assert!(err.contains("session not found"), "err={err}");

    st.sessions.lock().clear();
    st.terminal_writers.remove("pane-rsz-1");
    st.detach_hosted_clients();
    host.request_shutdown();
}

#[test]
fn l5d1d_r2_close_by_pane_id_bg_detached_disconnected_and_guards() {
    use crate::pty_tauri::close_shell_session;
    use tauri::Manager;

    let tmp = tempfile::tempdir().unwrap();
    let sha = "c".repeat(64);
    let (paths, host) = start_host(&tmp, "d1d-r2", &sha);
    seed_surviving_pane(&paths, &sha, "pane-bg-by-pid");
    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths.clone(), &sha));
    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    let attached = state.hosted().backend_attach_surviving_sessions(&catalog);
    install_boot_attached_entries(&state, attached);
    control_grants::grant(
        &state.control_grants,
        "pane-bg-by-pid",
        "claude".into(),
        4001,
    );

    let app = tauri::test::mock_app();
    app.manage(state);
    let st = app.state::<PtyState>();

    // [B1] Direct close_shell_session(pane_id) on Phase-1 hosted-bg-* entry drops local entry +
    // WriterEntry + control_grants AND terminates the hosted session.
    assert!(st.sessions.lock().iter().any(|e| {
        e.hosted_pane_id.as_deref() == Some("pane-bg-by-pid")
            && e.session.id.starts_with("hosted-bg-")
    }));
    tauri::async_runtime::block_on(close_shell_session(st.clone(), "pane-bg-by-pid".into()))
        .unwrap();
    assert!(st.sessions.lock().is_empty());
    assert!(st.terminal_writers.handles("pane-bg-by-pid").is_none());
    assert!(!control_grants::is_granted(
        &st.control_grants,
        "pane-bg-by-pid",
        "claude",
        4001
    ));
    assert_eq!(
        st.hosted().pane_gui_state("pane-bg-by-pid"),
        HostedPaneGuiState::Gone
    );

    // [B1] Direct close_shell_session(pane_id) on UI-detached detached-* entry also works.
    let (_, emit_det) = collector();
    let r_det = try_create_or_attach_hosted_with_emit(
        &st,
        &st.hosted(),
        "pane-det-by-pid",
        sh_params("pane-det-by-pid"),
        None,
        emit_det,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        st.hosted()
            .detach_ui_by_gui_session_id(&r_det.session_id, &st.live_snapshots)
            .as_deref(),
        Some("pane-det-by-pid")
    );
    st.sessions.lock()[0].session.id = "detached-by-pid-test".into();
    tauri::async_runtime::block_on(close_shell_session(st.clone(), "pane-det-by-pid".into()))
        .unwrap();
    assert!(st.sessions.lock().is_empty());
    assert_eq!(
        st.hosted().pane_gui_state("pane-det-by-pid"),
        HostedPaneGuiState::Gone
    );

    // [B2] HostedCloseMode::BackendOnly refuses LiveGui, AttachingUi, and newer dom2;
    // prepare_close_hosted_session rejects AttachingUi and exercises cur != session_id directly;
    // stale GuiOnly after concurrent reattach aborts without harming live gui_2.
    let (_, emit_g) = collector();
    let r_g1 = try_create_or_attach_hosted_with_emit(
        &st,
        &st.hosted(),
        "pane-guards",
        sh_params("pane-guards"),
        None,
        emit_g,
    )
    .unwrap()
    .unwrap();
    let dom_live = st.hosted().pane_domain("pane-guards").unwrap();
    assert!(!st.hosted().close_hosted_with_mode(
        "pane-guards",
        HostedCloseMode::BackendOnly(Some(Arc::clone(&dom_live))),
        &st.live_snapshots
    ));
    assert_eq!(
        st.hosted().pane_gui_state("pane-guards"),
        HostedPaneGuiState::LiveGui(r_g1.session_id.clone())
    );

    // Prepare close for gui_1, then simulate concurrent reattach to gui_2 BEFORE close RPC runs:
    // shared alive stays true, gui_2 stays alive, and stale GuiOnly(gui_1) aborts cleanly!
    let prep_g1 = prepare_close_hosted_session(&st, &r_g1.session_id);
    let (_, emit_g2) = collector();
    let r_g2 = try_create_or_attach_hosted_with_emit(
        &st,
        &st.hosted(),
        "pane-guards",
        sh_params("pane-guards"),
        None,
        emit_g2,
    )
    .unwrap()
    .unwrap();
    assert!(r_g2.reattached);
    assert_ne!(r_g1.session_id, r_g2.session_id);
    tauri::async_runtime::block_on(finish_close_hosted(&st, &r_g1.session_id, prep_g1));
    assert_eq!(
        st.hosted().pane_gui_state("pane-guards"),
        HostedPaneGuiState::LiveGui(r_g2.session_id.clone())
    );
    assert!(st
        .sessions
        .lock()
        .iter()
        .find(|e| e.session.id == r_g2.session_id)
        .unwrap()
        .session
        .alive
        .load(SeqCst));

    // Directly exercise the `cur != session_id` arm with an actual PtyEntry holding old_gui_sid
    // and the live domain while HostedRuntime holds LiveGui(r_g2.session_id).
    let att_dup = st.hosted().backend_entry_for_pane("pane-guards").unwrap();
    let old_gui_sid = "old-gui-sid-same-dom".to_owned();
    st.sessions.lock().push(PtyEntry {
        launch: None,
        session: PtySession {
            id: old_gui_sid.clone(),
            master: att_dup.master,
            writer: att_dup.writer,
            alive: att_dup.alive,
        },
        agy_display: att_dup.agy_display,
        tab_id: Some("pane-guards".into()),
        scrollback_enabled: att_dup.scrollback_enabled,
        child: Mutex::new(None),
        zdotdir: Mutex::new(None),
        domain: att_dup.domain,
        hosted_shell_pid: att_dup.shell_pid,
        hosted_pane_id: Some("pane-guards".into()),
        hosted_fg_fd: att_dup.fg_fd,
    });
    assert!(matches!(
        prepare_close_hosted_session(&st, &old_gui_sid),
        HostedClosePrep::StaleHostedNoop
    ));
    st.sessions.lock().retain(|e| e.session.id != old_gui_sid);
    assert_eq!(
        st.hosted().pane_gui_state("pane-guards"),
        HostedPaneGuiState::LiveGui(r_g2.session_id.clone())
    );

    // Detach gui_2 -> LiveBackend, test wrong-domain BackendOnly abort + AttachingUi guard!
    assert_eq!(
        st.hosted()
            .detach_ui_by_gui_session_id(&r_g2.session_id, &st.live_snapshots)
            .as_deref(),
        Some("pane-guards")
    );
    let wrong_dom = PaneWriteDomain::new();
    assert!(!st.hosted().close_hosted_with_mode(
        "pane-guards",
        HostedCloseMode::BackendOnly(Some(wrong_dom)),
        &st.live_snapshots
    ));
    assert_eq!(
        st.hosted().pane_gui_state("pane-guards"),
        HostedPaneGuiState::LiveBackend
    );
    st.sessions.lock()[0].session.id = "detached-attaching".into();
    {
        let core = st.hosted().core.as_ref().unwrap().clone();
        let pid = PaneId::parse("pane-guards").unwrap();
        core.inner.lock().panes.get_mut(&pid).unwrap().attaching_ui = true;
    }
    assert_eq!(
        st.hosted().pane_gui_state("pane-guards"),
        HostedPaneGuiState::AttachingUi
    );
    assert!(matches!(
        prepare_close_hosted_session(&st, "pane-guards"),
        HostedClosePrep::StaleHostedNoop
    ));
    assert!(matches!(
        prepare_close_hosted_session(&st, "detached-attaching"),
        HostedClosePrep::StaleHostedNoop
    ));
    assert!(!st.hosted().close_hosted_with_mode(
        "pane-guards",
        HostedCloseMode::BackendOnly(None),
        &st.live_snapshots
    ));
    {
        let core = st.hosted().core.as_ref().unwrap().clone();
        let pid = PaneId::parse("pane-guards").unwrap();
        core.inner.lock().panes.get_mut(&pid).unwrap().attaching_ui = false;
    }

    // [B1] Disconnected HostConn cleanup: host stops so conn.is_alive() == false, pane_gui_state()
    // reports Gone, yet pane_close_state() still sees the pane in core.inner.panes and
    // close_shell_session(pane_id) evicts local entry + cleans core.inner.panes!
    host.request_shutdown();
    assert!(wait_until(Duration::from_secs(3), || {
        st.hosted().pane_gui_state("pane-guards") == HostedPaneGuiState::Gone
    }));
    assert!(
        st.hosted().pane_close_state("pane-guards").is_some(),
        "pane_close_state must inspect core.inner.panes even when HostConn is disconnected"
    );
    tauri::async_runtime::block_on(close_shell_session(st.clone(), "pane-guards".into())).unwrap();
    assert!(st.sessions.lock().is_empty());
    assert!(st.hosted().pane_close_state("pane-guards").is_none());

    st.detach_hosted_clients();
}

#[test]
fn l5d1d_r2_resize_dead_session_disconnected_and_off_lock_concurrency() {
    use crate::pty_tauri::{input_receipt, resize_shell};
    use std::sync::mpsc;
    use tauri::Manager;

    let tmp = tempfile::tempdir().unwrap();
    let sha = "d".repeat(64);
    let mpaths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-rsz-blk"),
        runtime_dir: tmp.path().join("rt-rsz-blk"),
        terminal_dir: tmp.path().join("term-rsz-blk"),
    };
    ensure_dir_0700(&mpaths.control_dir).unwrap();
    ensure_dir_0700(&mpaths.runtime_dir).unwrap();
    ensure_dir_0700(&mpaths.terminal_dir).unwrap();
    let hid = HostId::parse("h-rsz-blk").unwrap();
    let tok = token_file_path(&mpaths.control_dir, &hid);
    std::fs::write(&tok, "f".repeat(64)).unwrap();
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sock = socket_path_for(&mpaths.runtime_dir, &hid).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    let pid = std::process::id();
    let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
    {
        let _lk = ClientRegLock::acquire(&mpaths.control_dir).unwrap();
        write_manifest_atomic(
            &mpaths.control_dir,
            &RegistryManifest {
                schema_version: 1,
                hosts: vec![HostRecord {
                    host_id: hid.clone(),
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    binary_version: "1.2.0".into(),
                    binary_sha256: sha.clone(),
                    pid,
                    started_at,
                    socket_path: sock.to_string_lossy().into_owned(),
                    token_file: tok.to_string_lossy().into_owned(),
                    role: HostRole::Primary,
                }],
            },
        )
        .unwrap();
    }
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (hid_s, sha_s) = (hid.clone(), sha.clone());
    let srv = std::thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
            let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                break;
            };
            let resp = match req {
                ControlRequest::Hello { .. } => ControlResponse::HelloAck {
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    host_id: hid_s.clone(),
                    binary_version: "1.2.0".into(),
                    binary_sha256: sha_s.clone(),
                    role: HostRole::Primary,
                    sessions: vec![],
                },
                ControlRequest::CreateSession {
                    host_session_id, ..
                } => {
                    let ack = ControlResponse::CreateSessionAck {
                        host_session_id: host_session_id.unwrap(),
                        shell_pid: Some(6060),
                        offset: kaya_pty_protocol::ScrollbackOffset::default(),
                    };
                    let f = tempfile::tempfile().unwrap();
                    let _ = kaya_pty_host::ipc::send_frame_with_fd(
                        &stream,
                        FrameKind::ControlResp,
                        &serde_json::to_vec(&ack).unwrap(),
                        Some(std::os::fd::AsRawFd::as_raw_fd(&f)),
                    );
                    continue;
                }
                ControlRequest::AttachUi {
                    host_session_id, ..
                } => ControlResponse::AttachUiAck {
                    host_session_id,
                    snapshot_seq: 0,
                    primary_scrollback_tail: vec![],
                    vt_state_snapshot: vec![],
                    agy_status: None,
                },
                ControlRequest::Resize { .. } => {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv_timeout(Duration::from_secs(5));
                    ControlResponse::Ok
                }
                _ => ControlResponse::Ok,
            };
            let _ = send_frame(
                &stream,
                FrameKind::ControlResp,
                &serde_json::to_vec(&resp).unwrap(),
            );
        }
        drop(listener);
    });

    let state = Arc::new(mk_state());
    state.install_hosted_runtime(new_rt(mpaths, &sha));
    let (_, emit) = collector();
    let r = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        "pane-rsz-conc",
        sh_params("pane-rsz-conc"),
        None,
        emit,
    )
    .unwrap()
    .unwrap();

    // [P2] Deterministic off-lock concurrency proof: while Resize RPC is blocked in-flight on the
    // mock UDS server, state.sessions MUST remain unlocked and input_receipt MUST succeed!
    let st_bg = Arc::clone(&state);
    let sid_bg = r.session_id.clone();
    let resize_thread = std::thread::spawn(move || {
        resize_hosted_session_off_lock(
            &st_bg,
            &ResizeShellArgs {
                session_id: sid_bg,
                cols: 120,
                rows: 40,
            },
        )
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("mock host should enter Resize RPC");
    assert!(
        state.sessions.try_lock().is_some(),
        "state.sessions MUST NOT be held while Resize RPC is in-flight"
    );
    assert!(
        input_receipt(&state, &r.session_id).is_ok(),
        "concurrent input_receipt MUST succeed while Resize RPC is in-flight"
    );
    release_tx.send(()).unwrap();
    assert_eq!(resize_thread.join().unwrap(), Some(Ok(())));

    // [B3] Dead hosted PtyEntry returns exact "session_disconnected" via resize_shell command.
    state.sessions.lock()[0].session.alive.store(false, SeqCst);
    let state_owned = Arc::try_unwrap(state).ok().unwrap();
    let app = tauri::test::mock_app();
    app.manage(state_owned);
    let st = app.state::<PtyState>();
    let err = resize_shell(
        st.clone(),
        ResizeShellArgs {
            session_id: r.session_id,
            cols: 90,
            rows: 30,
        },
    )
    .unwrap_err();
    assert_eq!(err, "session_disconnected");

    st.sessions.lock().clear();
    st.terminal_writers.remove("pane-rsz-conc");
    st.detach_hosted_clients();
    let _ = srv.join();
}

struct HomeEnvGuard(Option<std::ffi::OsString>);
impl HomeEnvGuard {
    fn set(path: &std::path::Path) -> Self {
        let prev = std::env::var_os("HOME");
        std::env::set_var("HOME", path);
        Self(prev)
    }
}
impl Drop for HomeEnvGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
    }
}

#[test]
fn l5d2a_hosted_scrollback_baseline_read_owner_mismatch_and_delete() {
    use crate::pty_tauri::{
        close_shell_session, delete_scrollback, delete_scrollback_impl,
        read_scrollback_for_generation, record_generation_scrollback_baseline_for_session,
        DeleteScrollbackArgs, GenerationScrollbackRead,
    };
    use tauri::Manager;

    let _home_lock = crate::HOME_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    let _home = HomeEnvGuard::set(tmp.path());
    let sha = "e".repeat(64);
    let paths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-sb"),
        runtime_dir: tmp.path().join("rt-sb"),
        terminal_dir: tmp.path().join(".kaya").join("terminal"),
    };
    let host = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-d2a-sb").unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();
    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths.clone(), &sha));

    let pid1 = format!(
        "pane-d2a-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let (_, emit1) = collector();
    let r1 = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        &pid1,
        sh_params(&pid1),
        None,
        emit1,
    )
    .unwrap()
    .unwrap();
    let (owner_id, writer, fg_fd) = {
        let g = state.sessions.lock();
        let e = g.iter().find(|e| e.session.id == r1.session_id).unwrap();
        (
            e.domain.registration_id().to_owned(),
            Arc::clone(&e.session.writer),
            e.hosted_fg_fd.as_ref().and_then(|f| f.try_clone()),
        )
    };
    let log_path = paths.terminal_dir.join(format!("{pid1}.log"));
    {
        let mut w = writer.lock();
        w.write_all(b"printf '%s%s\n' PRE_L5D2A _MARKER\n").unwrap();
        let _ = w.flush();
    }
    assert!(wait_until(Duration::from_secs(5), || {
        std::fs::read_to_string(&log_path)
            .map(|s| s.contains("PRE_L5D2A_MARKER"))
            .unwrap_or(false)
    }));

    // Wrong owner and None owner MUST fail-closed (never fall through to in-process!).
    record_generation_scrollback_baseline_for_session(
        &pid1,
        Some("wrong-owner"),
        "gen-d2a-1",
        fg_fd.as_ref(),
    );
    record_generation_scrollback_baseline_for_session(&pid1, None, "gen-d2a-1", fg_fd.as_ref());
    assert_eq!(
        read_scrollback_for_generation(&pid1, Some(&owner_id), "gen-d2a-1", 64 * 1024).unwrap(),
        GenerationScrollbackRead::NoBaseline
    );

    // Matching owner establishes baseline cleanly via hosted fence + kernel drain check.
    assert!(wait_until(Duration::from_secs(5), || {
        record_generation_scrollback_baseline_for_session(
            &pid1,
            Some(&owner_id),
            "gen-d2a-1",
            fg_fd.as_ref(),
        );
        matches!(
            read_scrollback_for_generation(&pid1, Some(&owner_id), "gen-d2a-1", 64 * 1024).unwrap(),
            GenerationScrollbackRead::Content { .. }
        )
    }));

    // Post-baseline output is returned, pre-baseline marker is excluded.
    {
        let mut w = writer.lock();
        w.write_all(b"printf '%s%s\n' POST_L5D2A _MARKER\n")
            .unwrap();
        let _ = w.flush();
    }
    assert!(wait_until(Duration::from_secs(5), || {
        match read_scrollback_for_generation(&pid1, Some(&owner_id), "gen-d2a-1", 64 * 1024)
            .unwrap()
        {
            GenerationScrollbackRead::Content { raw, .. } => {
                raw.contains("POST_L5D2A_MARKER") && !raw.contains("PRE_L5D2A_MARKER")
            }
            _ => false,
        }
    }));

    // Owner mismatch on read MUST return NoBaseline (never fall through to in-process!).
    assert_eq!(
        read_scrollback_for_generation(&pid1, Some("wrong-owner"), "gen-d2a-1", 64 * 1024).unwrap(),
        GenerationScrollbackRead::NoBaseline
    );
    // expected_owner = None succeeds when baseline owner matches active hosted owner...
    assert!(matches!(
        read_scrollback_for_generation(&pid1, None, "gen-d2a-1", 64 * 1024).unwrap(),
        GenerationScrollbackRead::Content { .. }
    ));
    // ...and rejects a synthetic baseline owned by a different owner!
    super::super::GENERATION_SCROLLBACK_BASELINES.lock().insert(
        (log_path.clone(), "gen-d2a-stale".into()),
        super::super::GenerationBaselineEntry {
            owner_id: Some("stale-other-owner".into()),
            state: super::super::BaselineState::Established { offset: 0 },
        },
    );
    assert_eq!(
        read_scrollback_for_generation(&pid1, None, "gen-d2a-stale", 64 * 1024).unwrap(),
        GenerationScrollbackRead::NoBaseline
    );

    // Async delete_scrollback command deletes active hosted log via host RPC + sets tombstone.
    tauri::async_runtime::block_on(delete_scrollback(DeleteScrollbackArgs {
        tab_id: pid1.clone(),
    }))
    .unwrap();
    assert!(!log_path.exists());
    assert_eq!(
        read_scrollback_for_generation(&pid1, Some(&owner_id), "gen-d2a-1", 64 * 1024).unwrap(),
        GenerationScrollbackRead::NoBaseline
    );

    // Close-then-delete sequence: closing retires hosted_scrollback::ACTIVE, then
    // delete_scrollback_impl unlinks residual log via fallback path cleanly.
    let pid2 = format!(
        "pane-d2a-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let (_, emit2) = collector();
    let r2 = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        &pid2,
        sh_params(&pid2),
        None,
        emit2,
    )
    .unwrap()
    .unwrap();
    let log2 = paths.terminal_dir.join(format!("{pid2}.log"));
    {
        let w2 = Arc::clone(
            &state
                .sessions
                .lock()
                .iter()
                .find(|e| e.session.id == r2.session_id)
                .unwrap()
                .session
                .writer,
        );
        let mut g = w2.lock();
        g.write_all(b"echo CLOSE_THEN_DEL\n").unwrap();
        let _ = g.flush();
    }
    assert!(wait_until(Duration::from_secs(5), || log2.exists()));
    let app = tauri::test::mock_app();
    app.manage(state);
    let st = app.state::<PtyState>();
    tauri::async_runtime::block_on(close_shell_session(st.clone(), r2.session_id)).unwrap();
    delete_scrollback_impl(&pid2).unwrap();
    assert!(!log2.exists());

    st.detach_hosted_clients();
    host.request_shutdown();
}

#[test]
fn l5d2a_hosted_scrollback_rpcs_never_hold_scrollback_append_lock() {
    use crate::pty_tauri::{
        delete_scrollback_impl, read_scrollback_for_generation,
        record_generation_scrollback_baseline_for_session,
    };
    use kaya_pty_protocol::{ScrollbackFenceInfo, ScrollbackOffset, ScrollbackRangeChunk};
    use std::sync::mpsc;

    let _home_lock = crate::HOME_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    let _home = HomeEnvGuard::set(tmp.path());
    let sha = "f".repeat(64);
    let mpaths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-sb-blk"),
        runtime_dir: tmp.path().join("rt-sb-blk"),
        terminal_dir: tmp.path().join(".kaya").join("terminal"),
    };
    ensure_dir_0700(&mpaths.control_dir).unwrap();
    ensure_dir_0700(&mpaths.runtime_dir).unwrap();
    ensure_dir_0700(&mpaths.terminal_dir).unwrap();
    let hid = HostId::parse("h-sb-blk").unwrap();
    let tok = token_file_path(&mpaths.control_dir, &hid);
    std::fs::write(&tok, "a".repeat(64)).unwrap();
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sock = socket_path_for(&mpaths.runtime_dir, &hid).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    let pid = std::process::id();
    let started_at = kaya_pty_host::vt_state::process_started_at(pid as i32).max(1);
    {
        let _lk = ClientRegLock::acquire(&mpaths.control_dir).unwrap();
        write_manifest_atomic(
            &mpaths.control_dir,
            &RegistryManifest {
                schema_version: 1,
                hosts: vec![HostRecord {
                    host_id: hid.clone(),
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    binary_version: "1.2.0".into(),
                    binary_sha256: sha.clone(),
                    pid,
                    started_at,
                    socket_path: sock.to_string_lossy().into_owned(),
                    token_file: tok.to_string_lossy().into_owned(),
                    role: HostRole::Primary,
                }],
            },
        )
        .unwrap();
    }
    let (enter_tx, enter_rx) = mpsc::channel::<&'static str>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (hid_s, sha_s) = (hid.clone(), sha.clone());
    let srv = std::thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        let mut fence_blocked = false;
        while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
            let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                break;
            };
            let resp = match req {
                ControlRequest::Hello { .. } => ControlResponse::HelloAck {
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    host_id: hid_s.clone(),
                    binary_version: "1.2.0".into(),
                    binary_sha256: sha_s.clone(),
                    role: HostRole::Primary,
                    sessions: vec![],
                },
                ControlRequest::CreateSession {
                    host_session_id, ..
                } => {
                    let ack = ControlResponse::CreateSessionAck {
                        host_session_id: host_session_id.unwrap(),
                        shell_pid: Some(7070),
                        offset: ScrollbackOffset::default(),
                    };
                    let tf = tempfile::tempfile().unwrap();
                    let _ = kaya_pty_host::ipc::send_frame_with_fd(
                        &stream,
                        FrameKind::ControlResp,
                        &serde_json::to_vec(&ack).unwrap(),
                        Some(std::os::fd::AsRawFd::as_raw_fd(&tf)),
                    );
                    continue;
                }
                ControlRequest::AttachUi {
                    host_session_id, ..
                } => ControlResponse::AttachUiAck {
                    host_session_id,
                    snapshot_seq: 0,
                    primary_scrollback_tail: vec![],
                    vt_state_snapshot: vec![],
                    agy_status: None,
                },
                ControlRequest::QueryScrollbackFence { .. } => {
                    if !fence_blocked {
                        fence_blocked = true;
                        let _ = enter_tx.send("fence");
                        let _ = go_rx.recv_timeout(Duration::from_secs(5));
                    }
                    ControlResponse::ScrollbackFenceAck {
                        fence: ScrollbackFenceInfo {
                            offset: ScrollbackOffset {
                                monotonic_written: 10,
                                file_start_offset: 0,
                            },
                            reader_busy_seq: 2,
                            enqueued_bytes: 10,
                            flushed_bytes: 10,
                        },
                    }
                }
                ControlRequest::ReadScrollbackRange { .. } => {
                    let _ = enter_tx.send("read");
                    let _ = go_rx.recv_timeout(Duration::from_secs(5));
                    ControlResponse::ScrollbackRangeAck {
                        chunk: ScrollbackRangeChunk {
                            data: b"offlock-data".to_vec(),
                            offset: ScrollbackOffset::default(),
                            truncated_before_baseline: false,
                        },
                    }
                }
                ControlRequest::DeleteScrollback { .. } => {
                    let _ = enter_tx.send("delete");
                    let _ = go_rx.recv_timeout(Duration::from_secs(5));
                    ControlResponse::Ok
                }
                _ => ControlResponse::Ok,
            };
            let _ = send_frame(
                &stream,
                FrameKind::ControlResp,
                &serde_json::to_vec(&resp).unwrap(),
            );
        }
        drop(listener);
    });

    let state = mk_state();
    state.install_hosted_runtime(new_rt(mpaths.clone(), &sha));
    let pane = format!(
        "pane-d2a-lk-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let (_, emit) = collector();
    let r = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        &pane,
        sh_params(&pane),
        None,
        emit,
    )
    .unwrap()
    .unwrap();
    let owner_id = state
        .sessions
        .lock()
        .iter()
        .find(|e| e.session.id == r.session_id)
        .unwrap()
        .domain
        .registration_id()
        .to_owned();

    // 1. Baseline query RPC must NOT hold SCROLLBACK_APPEND_LOCK.
    let p_a = pane.clone();
    let o_a = owner_id.clone();
    let t1 = std::thread::spawn(move || {
        record_generation_scrollback_baseline_for_session(&p_a, Some(&o_a), "gen-lk", None);
    });
    assert_eq!(
        enter_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "fence"
    );
    assert!(
        super::super::SCROLLBACK_APPEND_LOCK.try_lock().is_ok(),
        "SCROLLBACK_APPEND_LOCK MUST NOT be held during QueryScrollbackFence RPC"
    );
    go_tx.send(()).unwrap();
    t1.join().unwrap();

    // Seed Established baseline so ReadScrollbackRange RPC executes, and verify off-lock.
    let log_path = mpaths.terminal_dir.join(format!("{pane}.log"));
    super::super::GENERATION_SCROLLBACK_BASELINES.lock().insert(
        (log_path, "gen-lk".into()),
        super::super::GenerationBaselineEntry {
            owner_id: Some(owner_id.clone()),
            state: super::super::BaselineState::Established { offset: 10 },
        },
    );
    let p_b = pane.clone();
    let o_b = owner_id.clone();
    let t2 = std::thread::spawn(move || {
        read_scrollback_for_generation(&p_b, Some(&o_b), "gen-lk", 1024).unwrap()
    });
    assert_eq!(
        enter_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "read"
    );
    assert!(
        super::super::SCROLLBACK_APPEND_LOCK.try_lock().is_ok(),
        "SCROLLBACK_APPEND_LOCK MUST NOT be held during ReadScrollbackRange RPC"
    );
    go_tx.send(()).unwrap();
    assert_eq!(
        t2.join().unwrap(),
        super::super::GenerationScrollbackRead::Content {
            raw: "offlock-data".into(),
            truncated: false,
        }
    );

    // 3. DeleteScrollback RPC must NOT hold SCROLLBACK_APPEND_LOCK.
    let p_c = pane.clone();
    let t3 = std::thread::spawn(move || delete_scrollback_impl(&p_c).unwrap());
    assert_eq!(
        enter_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "delete"
    );
    assert!(
        super::super::SCROLLBACK_APPEND_LOCK.try_lock().is_ok(),
        "SCROLLBACK_APPEND_LOCK MUST NOT be held during DeleteScrollback RPC"
    );
    go_tx.send(()).unwrap();
    t3.join().unwrap();

    state.sessions.lock().clear();
    state.terminal_writers.remove(&pane);
    state.detach_hosted_clients();
    let _ = srv.join();
}

#[test]
fn l5d2a_r2_symlink_home_for_home_parity_retire_purge_and_clear_owner_guard() {
    use crate::pty_tauri::{
        clear_generation_scrollback_baseline_for_owner, delete_scrollback_impl,
        read_scrollback_for_generation, record_generation_scrollback_baseline_for_session,
        GenerationScrollbackRead,
    };

    let _home_lock = crate::HOME_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    let real_home = tmp.path().join("real-home");
    let sym_home = tmp.path().join("sym-home");
    std::fs::create_dir_all(&real_home).unwrap();
    std::os::unix::fs::symlink(&real_home, &sym_home).unwrap();
    let _home = HomeEnvGuard::set(&sym_home);

    // [B1] PtyHostPaths::for_home canonicalizes sym_home -> real_home, while scrollback_path_for_tab
    // uses raw $HOME (sym_home). Every hosted scrollback bridge path MUST still match!
    let sha = "1".repeat(64);
    let paths = PtyHostPaths::for_home(&sym_home, tmp.path());
    let pid = format!(
        "pane-b1-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let raw_log = super::super::scrollback_path_for_tab(&pid);
    let canon_log = paths.terminal_dir.join(format!("{pid}.log"));
    assert_ne!(
        raw_log, canon_log,
        "test precondition: raw $HOME path must differ from canonicalized PtyHostPaths::for_home"
    );

    let host = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-d2a-b1").unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();
    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths.clone(), &sha));

    let (_, emit) = collector();
    let r = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        &pid,
        sh_params(&pid),
        None,
        emit,
    )
    .unwrap()
    .unwrap();
    let (owner_id, writer, fg_fd) = {
        let g = state.sessions.lock();
        let e = g.iter().find(|e| e.session.id == r.session_id).unwrap();
        (
            e.domain.registration_id().to_owned(),
            Arc::clone(&e.session.writer),
            e.hosted_fg_fd.as_ref().and_then(|f| f.try_clone()),
        )
    };
    {
        let mut w = writer.lock();
        w.write_all(b"printf '%s%s\n' SYM_PRE _MARKER\n").unwrap();
        let _ = w.flush();
    }
    assert!(wait_until(Duration::from_secs(5), || {
        std::fs::read_to_string(&canon_log)
            .map(|s| s.contains("SYM_PRE_MARKER"))
            .unwrap_or(false)
    }));

    // [B1] Wrong owner & None fail-closed even across symlinked $HOME!
    record_generation_scrollback_baseline_for_session(
        &pid,
        Some("wrong-sym-owner"),
        "gen-b1",
        fg_fd.as_ref(),
    );
    record_generation_scrollback_baseline_for_session(&pid, None, "gen-b1", fg_fd.as_ref());
    assert_eq!(
        read_scrollback_for_generation(&pid, Some(&owner_id), "gen-b1", 64 * 1024).unwrap(),
        GenerationScrollbackRead::NoBaseline
    );

    // Establish baseline via hosted bridge across symlinked $HOME.
    assert!(wait_until(Duration::from_secs(5), || {
        record_generation_scrollback_baseline_for_session(
            &pid,
            Some(&owner_id),
            "gen-b1",
            fg_fd.as_ref(),
        );
        matches!(
            read_scrollback_for_generation(&pid, Some(&owner_id), "gen-b1", 64 * 1024).unwrap(),
            GenerationScrollbackRead::Content { .. }
        )
    }));
    {
        let mut w = writer.lock();
        w.write_all(b"printf '%s%s\n' SYM_POST _MARKER\n").unwrap();
        let _ = w.flush();
    }
    assert!(wait_until(Duration::from_secs(5), || {
        match read_scrollback_for_generation(&pid, Some(&owner_id), "gen-b1", 64 * 1024).unwrap() {
            GenerationScrollbackRead::Content { raw, .. } => {
                raw.contains("SYM_POST_MARKER") && !raw.contains("SYM_PRE_MARKER")
            }
            _ => false,
        }
    }));

    // [B2] Unowned clear (expected_owner = None) MUST NOT wipe live hosted baseline!
    clear_generation_scrollback_baseline_for_owner(&pid, None, "gen-b1");
    assert!(matches!(
        read_scrollback_for_generation(&pid, Some(&owner_id), "gen-b1", 64 * 1024).unwrap(),
        GenerationScrollbackRead::Content { .. }
    ));

    // [B2] Retire purges GENERATION_SCROLLBACK_BASELINES for owner_id immediately AND blocks
    // post-retire watcher ticks from falling through to synthetic in-process baseline creation!
    super::super::hosted_scrollback::retire_hosted_scrollback(&canon_log, &owner_id);
    assert_eq!(
        read_scrollback_for_generation(&pid, Some(&owner_id), "gen-b1", 64 * 1024).unwrap(),
        GenerationScrollbackRead::NoBaseline
    );
    assert_eq!(
        read_scrollback_for_generation(&pid, None, "gen-b1", 64 * 1024).unwrap(),
        GenerationScrollbackRead::NoBaseline
    );
    record_generation_scrollback_baseline_for_session(
        &pid,
        Some(&owner_id),
        "gen-post-retire",
        fg_fd.as_ref(),
    );
    assert!(
        !super::super::GENERATION_SCROLLBACK_BASELINES
            .lock()
            .contains_key(&(raw_log.clone(), "gen-post-retire".into())),
        "post-retire watcher tick must fail closed and never create synthetic in-process baseline"
    );

    // Delete cleans up residual log via gate even across symlinked $HOME.
    delete_scrollback_impl(&pid).unwrap();
    assert!(!canon_log.exists());

    state.sessions.lock().clear();
    state.terminal_writers.remove(&pid);
    state.detach_hosted_clients();
    host.request_shutdown();
}

#[test]
fn l5d2a_r2_delete_gate_failures_session_closed_replacement_survival_and_post_rpc_read_guard() {
    use crate::pty_tauri::{
        clear_generation_scrollback_baseline_for_owner, delete_scrollback_impl,
        read_scrollback_for_generation, GenerationScrollbackRead,
    };
    use kaya_pty_protocol::{
        HostErrorCode, ScrollbackFenceInfo, ScrollbackOffset, ScrollbackRangeChunk,
    };
    use std::sync::mpsc;

    let _home_lock = crate::HOME_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    let _home = HomeEnvGuard::set(tmp.path());
    let sha = "2".repeat(64);
    let mpaths = PtyHostPaths::for_home(tmp.path(), tmp.path());
    ensure_dir_0700(&mpaths.control_dir).unwrap();
    ensure_dir_0700(&mpaths.runtime_dir).unwrap();
    ensure_dir_0700(&mpaths.terminal_dir).unwrap();
    let hid = HostId::parse("h-d2a-b3").unwrap();
    let tok = token_file_path(&mpaths.control_dir, &hid);
    std::fs::write(&tok, "b".repeat(64)).unwrap();
    std::fs::set_permissions(&tok, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sock = socket_path_for(&mpaths.runtime_dir, &hid).unwrap();
    let listener = UnixListener::bind(&sock).unwrap();
    let proc_pid = std::process::id();
    let started_at = kaya_pty_host::vt_state::process_started_at(proc_pid as i32).max(1);
    {
        let _lk = ClientRegLock::acquire(&mpaths.control_dir).unwrap();
        write_manifest_atomic(
            &mpaths.control_dir,
            &RegistryManifest {
                schema_version: 1,
                hosts: vec![HostRecord {
                    host_id: hid.clone(),
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    binary_version: "1.2.0".into(),
                    binary_sha256: sha.clone(),
                    pid: proc_pid,
                    started_at,
                    socket_path: sock.to_string_lossy().into_owned(),
                    token_file: tok.to_string_lossy().into_owned(),
                    role: HostRole::Primary,
                }],
            },
        )
        .unwrap();
    }

    let p_read = format!(
        "pane-b3r-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let p_surv = format!(
        "pane-b3s-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let p_sc = format!(
        "pane-b3c-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let p_fence = format!(
        "pane-b3f-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let p_stale = format!(
        "pane-b3x-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );

    let (ev_tx, ev_rx) = mpsc::channel::<&'static str>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (hid_s, sha_s, p_surv_s, p_sc_s, p_fence_s) = (
        hid.clone(),
        sha.clone(),
        p_surv.clone(),
        p_sc.clone(),
        p_fence.clone(),
    );
    let srv = std::thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        while let Ok(Some(f)) = recv_frame_with_fd(&stream) {
            let Ok(req) = serde_json::from_slice::<ControlRequest>(&f.payload) else {
                break;
            };
            let resp = match req {
                ControlRequest::Hello { .. } => ControlResponse::HelloAck {
                    protocol_version: PTY_HOST_PROTOCOL_VERSION,
                    host_id: hid_s.clone(),
                    binary_version: "1.2.0".into(),
                    binary_sha256: sha_s.clone(),
                    role: HostRole::Primary,
                    sessions: vec![],
                },
                ControlRequest::CreateSession {
                    host_session_id, ..
                } => {
                    let ack = ControlResponse::CreateSessionAck {
                        host_session_id: host_session_id.unwrap(),
                        shell_pid: Some(8080),
                        offset: ScrollbackOffset::default(),
                    };
                    let tf = tempfile::tempfile().unwrap();
                    let _ = kaya_pty_host::ipc::send_frame_with_fd(
                        &stream,
                        FrameKind::ControlResp,
                        &serde_json::to_vec(&ack).unwrap(),
                        Some(std::os::fd::AsRawFd::as_raw_fd(&tf)),
                    );
                    continue;
                }
                ControlRequest::AttachUi {
                    host_session_id, ..
                } => ControlResponse::AttachUiAck {
                    host_session_id,
                    snapshot_seq: 0,
                    primary_scrollback_tail: vec![],
                    vt_state_snapshot: vec![],
                    agy_status: None,
                },
                ControlRequest::QueryScrollbackFence { .. } => {
                    ControlResponse::ScrollbackFenceAck {
                        fence: ScrollbackFenceInfo {
                            offset: ScrollbackOffset {
                                monotonic_written: 12,
                                file_start_offset: 0,
                            },
                            reader_busy_seq: 2,
                            enqueued_bytes: 12,
                            flushed_bytes: 12,
                        },
                    }
                }
                ControlRequest::ReadScrollbackRange { .. } => {
                    let _ = ev_tx.send("read-entered");
                    let _ = go_rx.recv_timeout(Duration::from_secs(5));
                    ControlResponse::ScrollbackRangeAck {
                        chunk: ScrollbackRangeChunk {
                            data: b"MUST_NOT_LEAK".to_vec(),
                            offset: ScrollbackOffset::default(),
                            truncated_before_baseline: false,
                        },
                    }
                }
                ControlRequest::DeleteScrollback { pane_id } if pane_id.as_str() == p_surv_s => {
                    let _ = ev_tx.send("del-surv-entered");
                    let _ = go_rx.recv_timeout(Duration::from_secs(5));
                    ControlResponse::Ok
                }
                ControlRequest::DeleteScrollback { pane_id } if pane_id.as_str() == p_sc_s => {
                    ControlResponse::Error {
                        code: HostErrorCode::SessionClosed,
                        message: "teardown".into(),
                    }
                }
                ControlRequest::DeleteScrollback { pane_id } if pane_id.as_str() == p_fence_s => {
                    // Drop socket to trigger RPC failure -> installs delete fence!
                    drop(stream);
                    break;
                }
                _ => ControlResponse::Ok,
            };
            let _ = send_frame(
                &stream,
                FrameKind::ControlResp,
                &serde_json::to_vec(&resp).unwrap(),
            );
        }
        drop(listener);
    });

    let state = mk_state();
    state.install_hosted_runtime(new_rt(mpaths.clone(), &sha));

    // Helper to create hosted session on mock server and get its owner_id.
    let mk_hosted = |pane: &str| {
        let (_, em) = collector();
        let res = try_create_or_attach_hosted_with_emit(
            &state,
            &state.hosted(),
            pane,
            sh_params(pane),
            None,
            em,
        )
        .unwrap()
        .unwrap();
        state
            .sessions
            .lock()
            .iter()
            .find(|e| e.session.id == res.session_id)
            .unwrap()
            .domain
            .registration_id()
            .to_owned()
    };

    // 1. [B3] Post-RPC read re-verification: clearing baseline while ReadScrollbackRange is
    // in-flight MUST cause read_scrollback_for_generation to return NoBaseline (never leak!).
    let o_read = mk_hosted(&p_read);
    let raw_read_log = super::super::scrollback_path_for_tab(&p_read);
    super::super::GENERATION_SCROLLBACK_BASELINES.lock().insert(
        (raw_read_log, "gen-r".into()),
        super::super::GenerationBaselineEntry {
            owner_id: Some(o_read.clone()),
            state: super::super::BaselineState::Established { offset: 0 },
        },
    );
    let (pr_t, or_t) = (p_read.clone(), o_read.clone());
    let t_read = std::thread::spawn(move || {
        read_scrollback_for_generation(&pr_t, Some(&or_t), "gen-r", 1024).unwrap()
    });
    assert_eq!(
        ev_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "read-entered"
    );
    clear_generation_scrollback_baseline_for_owner(&p_read, Some(&o_read), "gen-r");
    go_tx.send(()).unwrap();
    assert_eq!(t_read.join().unwrap(), GenerationScrollbackRead::NoBaseline);

    // 2. [B3] Waiting replacement log survival: replacement waits on PATH_LIFECYCLE_GATE during
    // delete_scrollback_impl; after HostDeleted (no redundant post-gate remove_file!), replacement
    // creates its new log and it survives intact!
    let _o_surv = mk_hosted(&p_surv);
    let surv_log = mpaths.terminal_dir.join(format!("{p_surv}.log"));
    std::fs::write(&surv_log, b"OLD_GEN").unwrap();
    let ps_t = p_surv.clone();
    let t_del = std::thread::spawn(move || delete_scrollback_impl(&ps_t));
    assert_eq!(
        ev_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "del-surv-entered"
    );
    let surv_log_r = surv_log.clone();
    let t_repl = std::thread::spawn(move || {
        let _g =
            super::super::hosted_scrollback::try_lock_hosted_scrollback_path(&surv_log_r).unwrap();
        std::fs::write(&surv_log_r, b"NEW_GEN_LOG").unwrap();
    });
    assert!(wait_until(Duration::from_secs(3), || {
        super::super::hosted_scrollback::path_gate_waiters() > 0
    }));
    go_tx.send(()).unwrap();
    t_del.join().unwrap().unwrap();
    t_repl.join().unwrap();
    assert_eq!(std::fs::read(&surv_log).unwrap(), b"NEW_GEN_LOG");

    // 3. [B3] Concurrent SessionClosed during teardown completes local unlink + tombstone cleanly.
    let _o_sc = mk_hosted(&p_sc);
    let sc_log = mpaths.terminal_dir.join(format!("{p_sc}.log"));
    std::fs::write(&sc_log, b"TEARDOWN_LOG").unwrap();
    delete_scrollback_impl(&p_sc).unwrap();
    assert!(!sc_log.exists());

    // 4. [B3] Stale replacement owner: delete_scrollback_impl waits on gate held by CreateSession;
    // when CreateSession registers new session and drops gate, delete aborts with stale_owner!
    let stale_log = mpaths.terminal_dir.join(format!("{p_stale}.log"));
    std::fs::write(&stale_log, b"CREATING_LOG").unwrap();
    let create_gate =
        super::super::hosted_scrollback::try_lock_hosted_scrollback_path(&stale_log).unwrap();
    let px_t = p_stale.clone();
    let t_stale = std::thread::spawn(move || delete_scrollback_impl(&px_t));
    assert!(wait_until(Duration::from_secs(3), || {
        super::super::hosted_scrollback::path_gate_waiters() > 0
    }));
    let mgr = Arc::clone(&state.hosted().core.as_ref().unwrap().manager);
    super::super::hosted_scrollback::register_hosted_scrollback(
        stale_log.clone(),
        "new-gen-owner".into(),
        PaneId::parse(&p_stale).unwrap(),
        hid.clone(),
        kaya_pty_protocol::HostSessionId::parse("hs-new-gen").unwrap(),
        mgr,
    );
    drop(create_gate);
    let stale_err = t_stale.join().unwrap().unwrap_err();
    assert_eq!(stale_err, "hosted_scrollback_stale_owner");
    assert!(
        stale_log.exists(),
        "stale delete must not unlink new session log"
    );
    super::super::hosted_scrollback::retire_hosted_scrollback(&stale_log, "new-gen-owner");

    // 5. [B3] Failed RPC installs delete fence; even after ACTIVE retires, delete_scrollback_impl
    // MUST propagate hosted_scrollback_delete_fenced (never bypass fence via NotHosted!).
    let o_fence = mk_hosted(&p_fence);
    let fence_log = mpaths.terminal_dir.join(format!("{p_fence}.log"));
    std::fs::write(&fence_log, b"FENCED_LOG").unwrap();
    let err1 = delete_scrollback_impl(&p_fence).unwrap_err();
    assert!(
        err1.starts_with("hosted_scrollback_delete_rpc:"),
        "err1={err1}"
    );
    super::super::hosted_scrollback::retire_hosted_scrollback(&fence_log, &o_fence);
    let err2 = delete_scrollback_impl(&p_fence).unwrap_err();
    assert_eq!(err2, "hosted_scrollback_delete_fenced");
    assert!(fence_log.exists(), "fenced delete must not unlink locally");
    super::super::hosted_scrollback::clear_hosted_scrollback_delete_fence(&fence_log, &hid);

    state.sessions.lock().clear();
    state.detach_hosted_clients();
    let _ = srv.join();
}

#[test]
fn l5d2b_real_ipc_wire_contracts_for_all_six_hosted_commands() {
    use base64::Engine as _;
    use tauri::test::{assert_ipc_response, mock_builder, mock_context, noop_assets};
    use tauri::webview::InvokeRequest;
    use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

    let state = mk_state();
    // Insert a snapshot > LIVE_SNAPSHOT_CHUNK_BYTES (256 KiB) to test multi-chunk streaming + auto-evict,
    // plus a second snapshot to test idempotent discard.
    let big = vec![b'A'; 300 * 1024];
    let snap_read = state
        .live_snapshots
        .insert("pane-wire-1".into(), big.clone())
        .unwrap()
        .unwrap();
    let snap_drop = state
        .live_snapshots
        .insert("pane-wire-2".into(), b"drop-me".to_vec())
        .unwrap()
        .unwrap();

    let app = mock_builder()
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            crate::pty_tauri::detach_shell_ui,
            crate::pty_tauri::read_live_attach_snapshot,
            crate::pty_tauri::discard_live_attach_snapshot,
            crate::pty_tauri::pty_host_status,
            crate::pty_tauri::pty_host_shutdown_all,
            crate::pty_tauri::pty_host_retry_connect,
        ])
        .build(mock_context(noop_assets()))
        .expect("build mock app");
    let win = WebviewWindowBuilder::new(&app, "main", WebviewUrl::default())
        .build()
        .expect("build webview");

    // 1. detach_shell_ui MUST accept snake_case `{ session_id }` and REJECT camelCase `{ sessionId }`.
    let resp_snake = tauri::test::get_ipc_response(
        &win,
        InvokeRequest {
            cmd: "detach_shell_ui".into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: serde_json::json!({ "session_id": "nonexistent-sid" }).into(),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.into(),
        },
    );
    assert!(
        resp_snake.is_ok(),
        "snake_case must succeed: {resp_snake:?}"
    );
    let resp_camel = tauri::test::get_ipc_response(
        &win,
        InvokeRequest {
            cmd: "detach_shell_ui".into(),
            callback: tauri::ipc::CallbackFn(2),
            error: tauri::ipc::CallbackFn(3),
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: serde_json::json!({ "sessionId": "nonexistent-sid" }).into(),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.into(),
        },
    );
    assert!(resp_camel.is_err(), "camelCase sessionId must be rejected");

    // 2. read_live_attach_snapshot streams chunks with `{ args: { snapshot_id, offset } }` & auto-evicts.
    let c1: super::super::hosted_snapshot::LiveAttachChunk = serde_json::from_value(
        tauri::test::get_ipc_response(
            &win,
            InvokeRequest {
                cmd: "read_live_attach_snapshot".into(),
                callback: tauri::ipc::CallbackFn(4),
                error: tauri::ipc::CallbackFn(5),
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: serde_json::json!({ "args": { "snapshot_id": snap_read, "offset": 0 } })
                    .into(),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.into(),
            },
        )
        .unwrap()
        .deserialize()
        .unwrap(),
    )
    .unwrap();
    assert!(!c1.done);
    assert_eq!(c1.next_offset, 256 * 1024);

    let c2: super::super::hosted_snapshot::LiveAttachChunk = serde_json::from_value(
        tauri::test::get_ipc_response(
            &win,
            InvokeRequest {
                cmd: "read_live_attach_snapshot".into(),
                callback: tauri::ipc::CallbackFn(6),
                error: tauri::ipc::CallbackFn(7),
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: serde_json::json!({
                    "args": { "snapshot_id": snap_read, "offset": c1.next_offset }
                })
                .into(),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.into(),
            },
        )
        .unwrap()
        .deserialize()
        .unwrap(),
    )
    .unwrap();
    assert!(c2.done);
    let mut decoded = base64::engine::general_purpose::STANDARD
        .decode(&c1.data)
        .unwrap();
    decoded.extend(
        base64::engine::general_purpose::STANDARD
            .decode(&c2.data)
            .unwrap(),
    );
    assert_eq!(decoded, big);
    assert_eq!(app.state::<PtyState>().live_snapshots.len(), 1);

    // 3. discard_live_attach_snapshot removes snapshot and is idempotent.
    for cb in [8u32, 10u32] {
        assert_ipc_response(
            &win,
            InvokeRequest {
                cmd: "discard_live_attach_snapshot".into(),
                callback: tauri::ipc::CallbackFn(cb),
                error: tauri::ipc::CallbackFn(cb + 1),
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: serde_json::json!({ "args": { "snapshot_id": snap_drop } }).into(),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.into(),
            },
            Ok(()),
        );
    }
    assert_eq!(app.state::<PtyState>().live_snapshots.len(), 0);

    // 4. pty_host_status, pty_host_shutdown_all, pty_host_retry_connect wire shapes on disabled runtime.
    let status: super::super::hosted_snapshot::PtyHostStatusDto = serde_json::from_value(
        tauri::test::get_ipc_response(
            &win,
            InvokeRequest {
                cmd: "pty_host_status".into(),
                callback: tauri::ipc::CallbackFn(12),
                error: tauri::ipc::CallbackFn(13),
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: serde_json::json!({}).into(),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.into(),
            },
        )
        .unwrap()
        .deserialize()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        status.mode,
        super::super::hosted_snapshot::PtyHostMode::InProcess
    );
    assert_ipc_response(
        &win,
        InvokeRequest {
            cmd: "pty_host_shutdown_all".into(),
            callback: tauri::ipc::CallbackFn(14),
            error: tauri::ipc::CallbackFn(15),
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: serde_json::json!({}).into(),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.into(),
        },
        Ok(0u32),
    );
    let retried: super::super::hosted_snapshot::PtyHostStatusDto = serde_json::from_value(
        tauri::test::get_ipc_response(
            &win,
            InvokeRequest {
                cmd: "pty_host_retry_connect".into(),
                callback: tauri::ipc::CallbackFn(16),
                error: tauri::ipc::CallbackFn(17),
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: serde_json::json!({}).into(),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.into(),
            },
        )
        .unwrap()
        .deserialize()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        retried.mode,
        super::super::hosted_snapshot::PtyHostMode::InProcess
    );
}

#[test]
fn l5d2b_detach_shell_ui_rotation_zero_eof_overflow_fallback_reattach_and_in_process_guard() {
    use crate::pty_tauri::detach_shell_ui;
    use tauri::Manager;

    let tmp = tempfile::tempdir().unwrap();
    let sha = "3".repeat(64);
    let (paths, host) = start_host(&tmp, "d2b-det", &sha);
    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths, &sha));

    // Push an in-process entry alongside hosted entry to prove detach_shell_ui never touches it.
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .unwrap();
    let local_w = pair.master.take_writer().unwrap();
    state.sessions.lock().push(PtyEntry {
        launch: None,
        session: PtySession {
            id: "local-det-sid".into(),
            master: pair.master,
            writer: Arc::new(Mutex::new(local_w)),
            alive: Arc::new(AtomicBool::new(true)),
        },
        agy_display: Arc::new(Mutex::new(kaya_core::pty::agy_status::AgyDisplay::default())),
        tab_id: Some("local-det-tab".into()),
        scrollback_enabled: Arc::new(AtomicBool::new(true)),
        child: Mutex::new(None),
        zdotdir: Mutex::new(None),
        domain: PaneWriteDomain::new(),
        hosted_shell_pid: None,
        hosted_pane_id: None,
        hosted_fg_fd: None,
    });
    state.parser_ledger.register_session("local-det-sid");
    let _ = state.parser_ledger.reserve("local-det-sid", 64);

    let launch_id: AgentLaunchIdentity = serde_json::from_value(serde_json::json!({
        "attempt_id": uuid::Uuid::new_v4().to_string(),
        "agent_id": "claude",
    }))
    .unwrap();
    let (ev1, emit1) = collector();
    let r1 = try_create_or_attach_hosted_with_emit(
        &state,
        &state.hosted(),
        "pane-d2b-1",
        sh_params("pane-d2b-1"),
        Some(launch_id),
        emit1,
    )
    .unwrap()
    .unwrap();
    control_grants::grant(&state.control_grants, "pane-d2b-1", "claude".into(), 5001);
    let (dom1, writer1) = {
        let g = state.sessions.lock();
        let e = g.iter().find(|e| e.session.id == r1.session_id).unwrap();
        assert!(e.launch.is_some());
        (Arc::clone(&e.domain), Arc::clone(&e.session.writer))
    };

    let app = tauri::test::mock_app();
    app.manage(state);
    let st = app.state::<PtyState>();

    // In-process detach_shell_ui is a no-op and preserves its parser_ledger reservation.
    tauri::async_runtime::block_on(detach_shell_ui(st.clone(), "local-det-sid".into())).unwrap();
    assert_eq!(
        st.parser_ledger
            .snapshot()
            .sessions
            .get("local-det-sid")
            .map(|s| s.outstanding_bytes),
        Some(64)
    );

    // Detach live hosted GUI gui_1: zero EOF, rotates to detached-*, clears e.launch,
    // preserves domain, writer, terminal_writers, terminal_history, S2 grant, and live host!
    tauri::async_runtime::block_on(detach_shell_ui(st.clone(), r1.session_id.clone())).unwrap();
    assert!(
        !ev1.lock().unwrap().iter().any(|p| p.kind == "eof"),
        "detach_shell_ui MUST emit zero EOF"
    );
    assert_eq!(
        st.hosted().pane_gui_state("pane-d2b-1"),
        HostedPaneGuiState::LiveBackend
    );
    let det_sid = {
        let g = st.sessions.lock();
        let e = g
            .iter()
            .find(|e| e.hosted_pane_id.as_deref() == Some("pane-d2b-1"))
            .unwrap();
        assert!(
            e.session.id.starts_with("detached-"),
            "sid={}",
            e.session.id
        );
        assert!(e.launch.is_none(), "detach must clear e.launch");
        assert!(Arc::ptr_eq(&e.domain, &dom1));
        assert!(Arc::ptr_eq(&e.session.writer, &writer1));
        e.session.id.clone()
    };
    assert!(st.session_histories.lock().contains_key(&det_sid));
    assert!(!st.session_histories.lock().contains_key(&r1.session_id));
    assert!(st
        .terminal_writers
        .matches_current_writer("pane-d2b-1", &dom1, &writer1));
    assert!(control_grants::is_granted(
        &st.control_grants,
        "pane-d2b-1",
        "claude",
        5001
    ));

    // Calling detach_shell_ui with placeholder detached-* ID is a no-op (does not churn ID).
    tauri::async_runtime::block_on(detach_shell_ui(st.clone(), det_sid.clone())).unwrap();
    assert!(st.sessions.lock().iter().any(|e| e.session.id == det_sid));

    // Reattach same pane -> fresh gui_2 with reattached == true; stale detach_shell_ui(gui_1) is no-op!
    let (_, emit2) = collector();
    let r2 = try_create_or_attach_hosted_with_emit(
        &st,
        &st.hosted(),
        "pane-d2b-1",
        sh_params("pane-d2b-1"),
        None,
        emit2,
    )
    .unwrap()
    .unwrap();
    assert!(r2.reattached);
    assert_ne!(r2.session_id, r1.session_id);
    tauri::async_runtime::block_on(detach_shell_ui(st.clone(), r1.session_id)).unwrap();
    assert_eq!(
        st.hosted().pane_gui_state("pane-d2b-1"),
        HostedPaneGuiState::LiveGui(r2.session_id.clone())
    );
    assert_eq!(
        st.observation_identity_checked("pane-d2b-1")
            .unwrap()
            .session_id,
        r2.session_id
    );

    // Overflow-detach race: host already detached gui_2 before JS called detach_shell_ui(gui_2);
    // detach_shell_ui(gui_2) MUST still rotate PtyEntry(gui_2) cleanly to detached-*!
    assert_eq!(
        st.hosted()
            .detach_ui_by_gui_session_id(&r2.session_id, &st.live_snapshots)
            .as_deref(),
        Some("pane-d2b-1")
    );
    tauri::async_runtime::block_on(detach_shell_ui(st.clone(), r2.session_id.clone())).unwrap();
    let post_ovf_sid = st
        .sessions
        .lock()
        .iter()
        .find(|e| e.hosted_pane_id.as_deref() == Some("pane-d2b-1"))
        .unwrap()
        .session
        .id
        .clone();
    assert!(
        post_ovf_sid.starts_with("detached-"),
        "post-overflow detach_shell_ui must rotate stale gui_2 to detached-*: {post_ovf_sid}"
    );

    st.sessions.lock().clear();
    st.terminal_writers.remove("pane-d2b-1");
    st.detach_hosted_clients();
    host.request_shutdown();
}

#[test]
fn l5d2b_shutdown_all_drops_fg_fds_preserves_in_process_and_retry_connect_reattaches() {
    use crate::pty_tauri::{pty_host_retry_connect, pty_host_shutdown_all, pty_host_status};
    use tauri::Manager;

    let tmp = tempfile::tempdir().unwrap();
    let sha = "4".repeat(64);
    let (paths1, host1) = start_host(&tmp, "d2b-sd1", &sha);
    let state = mk_state();
    state.install_hosted_runtime(new_rt(paths1, &sha));

    // Seed 2 live hosted panes + 1 in-process pane + S2 grant + live snapshot.
    for pid in ["pane-sd-1", "pane-sd-2"] {
        let (_, em) = collector();
        let _ = try_create_or_attach_hosted_with_emit(
            &state,
            &state.hosted(),
            pid,
            sh_params(pid),
            None,
            em,
        )
        .unwrap()
        .unwrap();
        control_grants::grant(&state.control_grants, pid, "claude".into(), 6001);
        let _ = state
            .live_snapshots
            .insert(pid.into(), b"snap-bytes".to_vec())
            .unwrap();
    }
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .unwrap();
    let local_w = pair.master.take_writer().unwrap();
    state.sessions.lock().push(PtyEntry {
        launch: None,
        session: PtySession {
            id: "local-keep-sid".into(),
            master: pair.master,
            writer: Arc::new(Mutex::new(local_w)),
            alive: Arc::new(AtomicBool::new(true)),
        },
        agy_display: Arc::new(Mutex::new(kaya_core::pty::agy_status::AgyDisplay::default())),
        tab_id: Some("local-keep-tab".into()),
        scrollback_enabled: Arc::new(AtomicBool::new(true)),
        child: Mutex::new(None),
        zdotdir: Mutex::new(None),
        domain: PaneWriteDomain::new(),
        hosted_shell_pid: None,
        hosted_pane_id: None,
        hosted_fg_fd: None,
    });

    let app = tauri::test::mock_app();
    app.manage(state);
    let st = app.state::<PtyState>();

    let before = pty_host_status(st.clone());
    assert_eq!(
        before.mode,
        super::super::hosted_snapshot::PtyHostMode::Hosted
    );
    assert_eq!(before.live_sessions, 2);

    let closed = tauri::async_runtime::block_on(pty_host_shutdown_all(st.clone())).unwrap();
    assert_eq!(closed, 2);
    assert_eq!(st.live_snapshots.len(), 0);
    assert_eq!(st.sessions.lock().len(), 1);
    assert_eq!(st.sessions.lock()[0].session.id, "local-keep-sid");
    for pid in ["pane-sd-1", "pane-sd-2"] {
        assert!(st.terminal_writers.handles(pid).is_none());
        assert!(!control_grants::is_granted(
            &st.control_grants,
            pid,
            "claude",
            6001
        ));
        assert_eq!(st.hosted().pane_gui_state(pid), HostedPaneGuiState::Gone);
    }
    let after = pty_host_status(st.clone());
    assert_eq!(after.live_sessions, 0);

    // Now test pty_host_retry_connect: start a second host with a surviving pane, connect via
    // retry_connect command, verify Hosted status AND hosted-bg-* PtyEntry registered!
    let (paths2, host2) = start_host(&tmp, "d2b-rt2", &sha);
    seed_surviving_pane(&paths2, &sha, "pane-retry-1");
    st.install_hosted_runtime(new_rt(paths2, &sha));
    let retried = tauri::async_runtime::block_on(pty_host_retry_connect(st.clone())).unwrap();
    assert_eq!(
        retried.mode,
        super::super::hosted_snapshot::PtyHostMode::Hosted
    );
    assert!(retried.live_pane_ids.iter().any(|p| p == "pane-retry-1"));
    assert!(st.sessions.lock().iter().any(|e| {
        e.hosted_pane_id.as_deref() == Some("pane-retry-1")
            && e.session.id.starts_with("hosted-bg-")
    }));
    assert!(st.terminal_writers.handles("pane-retry-1").is_some());

    st.sessions.lock().clear();
    st.terminal_writers.remove("pane-retry-1");
    st.detach_hosted_clients();
    host1.request_shutdown();
    host2.request_shutdown();
}

#[test]
fn l5d2b_r2_retry_connect_same_runtime_prunes_dead_reattaches_surviving_and_uses_custom_catalog() {
    use crate::pty_tauri::{pty_host_retry_connect, pty_host_status};
    use tauri::Manager;

    let tmp = tempfile::tempdir().unwrap();
    let sha = "5".repeat(64);
    let paths = PtyHostPaths {
        control_dir: tmp.path().join("ctrl-same-rt"),
        runtime_dir: tmp.path().join("rt-same-rt"),
        terminal_dir: tmp.path().join("term-same-rt"),
    };
    let host1 = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-same-1").unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();

    // [B2] Inject custom catalog matching `sleep` as agent "claude-code" to prove production/override
    // catalog (not bare builtin-only load_catalog_from(None)) drives live_pane_agents on retry.
    let mut custom_catalog = kaya_core::agents::catalog::load_catalog_from(None);
    custom_catalog
        .agents
        .iter_mut()
        .find(|a| a.id == "claude-code")
        .unwrap()
        .extra_commands
        .push("sleep".into());
    let mut state = mk_state();
    state.catalog_override = Some(custom_catalog);
    state.install_hosted_runtime(new_rt(paths.clone(), &sha));

    // Create pane-dead (with S2 grant + unread snapshot) and pane-surv on host1, plus 1 in-process pane.
    for pid in ["pane-dead", "pane-surv"] {
        let (_, em) = collector();
        let _ = try_create_or_attach_hosted_with_emit(
            &state,
            &state.hosted(),
            pid,
            sh_params(pid),
            None,
            em,
        )
        .unwrap()
        .unwrap();
    }
    control_grants::grant(&state.control_grants, "pane-dead", "claude".into(), 7001);
    let _ = state
        .live_snapshots
        .insert("pane-dead".into(), b"stale-snap".to_vec())
        .unwrap();
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .unwrap();
    let local_w = pair.master.take_writer().unwrap();
    state.sessions.lock().push(PtyEntry {
        launch: None,
        session: PtySession {
            id: "local-retry-keep".into(),
            master: pair.master,
            writer: Arc::new(Mutex::new(local_w)),
            alive: Arc::new(AtomicBool::new(true)),
        },
        agy_display: Arc::new(Mutex::new(kaya_core::pty::agy_status::AgyDisplay::default())),
        tab_id: Some("local-retry-tab".into()),
        scrollback_enabled: Arc::new(AtomicBool::new(true)),
        child: Mutex::new(None),
        zdotdir: Mutex::new(None),
        domain: PaneWriteDomain::new(),
        hosted_shell_pid: None,
        hosted_pane_id: None,
        hosted_fg_fd: None,
    });

    let app = tauri::test::mock_app();
    app.manage(state);
    let st = app.state::<PtyState>();

    // Crash/shutdown host1 mid-session -> SAME HostedRuntime enters Degraded mode while stale
    // entries remain in core.inner.panes and PtyState.
    host1.request_shutdown();
    assert!(wait_until(Duration::from_secs(5), || {
        pty_host_status(st.clone()).mode == super::super::hosted_snapshot::PtyHostMode::Degraded
    }));

    // Start host2 in the EXACT SAME PtyHostPaths and seed ONLY pane-surv running foreground `sleep 30`.
    let host2 = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-same-2").unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(30),
        initial_role: HostRole::Primary,
    })
    .unwrap();
    {
        let rt_seed = new_rt(paths.clone(), &sha);
        let core_seed = Arc::clone(rt_seed.core.as_ref().unwrap());
        core_seed
            .manager
            .connect_existing_and_ensure_primary()
            .unwrap();
        let conn = core_seed.manager.primary_conn().unwrap();
        let (resp, _) = conn
            .rpc(
                &ControlRequest::CreateSession {
                    pane_id: PaneId::parse("pane-surv").unwrap(),
                    host_session_id: None,
                    shell: "/bin/sh".into(),
                    args: vec!["-c".into(), "exec sleep 30".into()],
                    cwd: None,
                    env: vec![],
                    zdotdir_path: None,
                    cols: 90,
                    rows: 30,
                    scrollback_enabled: true,
                },
                DEFAULT_RPC_TIMEOUT,
            )
            .unwrap();
        assert!(matches!(resp, ControlResponse::CreateSessionAck { .. }));
    }
    // Give `exec sleep 30` a moment to exec so tcgetpgrp/proc_name sees `sleep`.
    std::thread::sleep(Duration::from_millis(120));

    // [B1] Retry on the SAME HostedRuntime (NO install_hosted_runtime swap!):
    // - pane-dead's stale core.inner.panes + PtyEntry + WriterEntry + S2 grant + snapshot are pruned
    // - pane-surv is re-attached on host2 as hosted-bg-*
    // - [B2] live_pane_agents detects custom-catalog "claude" (from `sleep`)!
    // - in-process entry survives untouched!
    let retried = tauri::async_runtime::block_on(pty_host_retry_connect(st.clone())).unwrap();
    assert_eq!(
        retried.mode,
        super::super::hosted_snapshot::PtyHostMode::Hosted
    );
    assert!(retried.live_pane_ids.iter().any(|p| p == "pane-surv"));
    assert_eq!(
        retried
            .live_pane_agents
            .get("pane-surv")
            .map(String::as_str),
        Some("claude-code"),
        "custom catalog override must drive live_pane_agents on retry_connect: {:?}",
        retried.live_pane_agents
    );
    assert!(st.terminal_writers.handles("pane-dead").is_none());
    assert!(!control_grants::is_granted(
        &st.control_grants,
        "pane-dead",
        "claude",
        7001
    ));
    assert!(st
        .sessions
        .lock()
        .iter()
        .all(|e| e.hosted_pane_id.as_deref() != Some("pane-dead")));
    assert_eq!(st.live_snapshots.len(), 0);
    assert!(st
        .sessions
        .lock()
        .iter()
        .any(|e| e.session.id == "local-retry-keep"));
    assert!(st.sessions.lock().iter().any(|e| {
        e.hosted_pane_id.as_deref() == Some("pane-surv") && e.session.id.starts_with("hosted-bg-")
    }));

    // [B1] Subsequent create_shell_session on pane-dead MUST succeed fresh on host2 (never stuck on
    // Err("pty_host_disconnected") from dead host1)!
    let (_, em_fresh) = collector();
    let fresh = try_create_or_attach_hosted_with_emit(
        &st,
        &st.hosted(),
        "pane-dead",
        sh_params("pane-dead"),
        None,
        em_fresh,
    )
    .unwrap()
    .unwrap();
    assert!(!fresh.reattached);

    st.sessions.lock().clear();
    st.terminal_writers.remove("pane-dead");
    st.terminal_writers.remove("pane-surv");
    st.detach_hosted_clients();
    host2.request_shutdown();
}

#[test]
fn l5d2c_boot_init_rollout_fence_orphan_history_protection_and_lib_wiring_tripwire() {
    use crate::pty_tauri::{init_hosted_pty_at_boot, init_hosted_pty_at_boot_with_artifact};

    let _home_lock = crate::HOME_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    let _home = HomeEnvGuard::set(tmp.path());

    // 1. Explicit disable (`Some(false)`) and `KAYA_VERIFY_MANIFEST` bypass (`verify_manifest_present = true`)
    // MUST return false and leave PtyState in InProcess mode even after L8 enables HOSTED_PTY_ROLLOUT_ENABLED.
    let st_off = mk_state();
    assert!(!init_hosted_pty_at_boot(
        &st_off,
        tmp.path(),
        tmp.path(),
        None,
        Some(false),
        false
    ));
    assert!(!st_off.hosted().is_enabled());
    assert!(!init_hosted_pty_at_boot(
        &st_off,
        tmp.path(),
        tmp.path(),
        None,
        None,
        true
    ));
    assert!(!st_off.hosted().is_enabled());
    #[cfg(not(target_os = "macos"))]
    {
        assert!(!init_hosted_pty_at_boot(
            &st_off,
            tmp.path(),
            tmp.path(),
            None,
            None,
            false
        ));
        assert!(!init_hosted_pty_at_boot(
            &st_off,
            tmp.path(),
            tmp.path(),
            None,
            Some(true),
            false
        ));
    }

    // 2. Explicit rollout_override = Some(true) (macOS):
    //    (a) Missing artifact degrades cleanly without panicking or spawning daemons;
    //    (b) Matching artifact attaches surviving hosted session at boot (zero daemon spawn),
    //        populates live_pane_agents via resume_catalog(state), AND prune_history_orphans
    //        preserves its `.history` file automatically via hosted_live_pane_ids()!
    #[cfg(target_os = "macos")]
    {
        use crate::history_tauri::{prune_history_orphans, PruneHistoryOrphansArgs};
        use tauri::Manager;

        let st_deg = mk_state();
        assert!(init_hosted_pty_at_boot_with_artifact(
            &st_deg,
            tmp.path(),
            tmp.path(),
            || None,
            Some(true),
            false
        ));
        assert!(st_deg.hosted().is_enabled());
        assert_eq!(
            st_deg.hosted().status_dto().mode,
            super::super::hosted_snapshot::PtyHostMode::Degraded
        );
        st_deg.detach_hosted_clients();

        let sha = "6".repeat(64);
        let paths = PtyHostPaths::for_home(tmp.path(), tmp.path());
        let host = HostServer::start(HostServerConfig {
            host_id: HostId::parse("h-d2c-boot").unwrap(),
            binary_version: "1.2.0".into(),
            binary_sha256: sha.clone(),
            control_dir: paths.control_dir.clone(),
            runtime_dir: paths.runtime_dir.clone(),
            terminal_dir: paths.terminal_dir.clone(),
            idle_grace: Duration::from_secs(30),
            initial_role: HostRole::Primary,
        })
        .unwrap();
        {
            let rt_seed = new_rt(paths.clone(), &sha);
            let core_seed = Arc::clone(rt_seed.core.as_ref().unwrap());
            core_seed
                .manager
                .connect_existing_and_ensure_primary()
                .unwrap();
            let conn = core_seed.manager.primary_conn().unwrap();
            let (resp, _) = conn
                .rpc(
                    &ControlRequest::CreateSession {
                        pane_id: PaneId::parse("pane-boot-surv").unwrap(),
                        host_session_id: None,
                        shell: "/bin/sh".into(),
                        args: vec!["-c".into(), "exec sleep 30".into()],
                        cwd: None,
                        env: vec![],
                        zdotdir_path: None,
                        cols: 90,
                        rows: 30,
                        scrollback_enabled: true,
                    },
                    DEFAULT_RPC_TIMEOUT,
                )
                .unwrap();
            assert!(matches!(resp, ControlResponse::CreateSessionAck { .. }));
        }
        std::thread::sleep(Duration::from_millis(120));

        let hist_dir = tmp.path().join(".kaya").join("history");
        std::fs::create_dir_all(&hist_dir).unwrap();
        std::fs::write(hist_dir.join("pane-boot-surv.history"), "echo alive\n").unwrap();
        std::fs::write(hist_dir.join("pane-dead-orphan.history"), "echo dead\n").unwrap();

        let mut custom_catalog = kaya_core::agents::catalog::load_catalog_from(None);
        custom_catalog
            .agents
            .iter_mut()
            .find(|a| a.id == "claude-code")
            .unwrap()
            .extra_commands
            .push("sleep".into());
        let mut state = mk_state();
        state.catalog_override = Some(custom_catalog);
        let art_sha = sha.clone();
        assert!(init_hosted_pty_at_boot_with_artifact(
            &state,
            tmp.path(),
            tmp.path(),
            || {
                Some(PtyHostArtifact {
                    source_path: PathBuf::from("/never-spawned"),
                    sha256: art_sha,
                    version: "1.2.0".into(),
                })
            },
            Some(true),
            false
        ));
        assert!(state.hosted().is_enabled());
        assert_eq!(
            state.hosted().status_dto().mode,
            super::super::hosted_snapshot::PtyHostMode::Hosted
        );
        assert!(state
            .hosted_live_pane_ids()
            .iter()
            .any(|p| p == "pane-boot-surv"));
        assert_eq!(
            state
                .hosted()
                .status_dto()
                .live_pane_agents
                .get("pane-boot-surv")
                .map(String::as_str),
            Some("claude-code")
        );
        assert!(state.sessions.lock().iter().any(|e| {
            e.hosted_pane_id.as_deref() == Some("pane-boot-surv")
                && e.session.id.starts_with("hosted-bg-")
        }));

        let app = tauri::test::mock_app();
        app.manage(state);
        let st = app.state::<PtyState>();
        let deleted = tauri::async_runtime::block_on(prune_history_orphans(
            st.clone(),
            PruneHistoryOrphansArgs {
                keep_tab_ids: vec![],
                preserve_tab_ids: vec![],
            },
        ))
        .unwrap();
        assert_eq!(deleted, 1, "only pane-dead-orphan.history should be pruned");
        assert!(
            hist_dir.join("pane-boot-surv.history").exists(),
            "surviving hosted pane history must be preserved by prune_history_orphans"
        );
        assert!(!hist_dir.join("pane-dead-orphan.history").exists());
        st.detach_hosted_clients();
        host.request_shutdown();
    }

    // 3. lib.rs wiring tripwire: all 6 commands registered, boot hook ordered BEFORE observation
    // feed / interaction watcher, and detach wired in BOTH RunEvent::Exit and app_exit_after_merge!
    let lib_src = include_str!("../lib.rs");
    for needle in [
        "pty_tauri::init_hosted_pty_at_boot(",
        "pty_tauri::detach_shell_ui,",
        "pty_tauri::read_live_attach_snapshot,",
        "pty_tauri::discard_live_attach_snapshot,",
        "pty_tauri::pty_host_status,",
        "pty_tauri::pty_host_shutdown_all,",
        "pty_tauri::pty_host_retry_connect,",
    ] {
        assert!(lib_src.contains(needle), "lib.rs missing wiring: {needle}");
    }
    let boot_pos = lib_src
        .find("pty_tauri::init_hosted_pty_at_boot(")
        .expect("init_hosted_pty_at_boot");
    let feed_pos = lib_src
        .find("agent_observation_commands::start_observation_feed(")
        .expect("start_observation_feed");
    let watch_pos = lib_src
        .find("interaction_watch_tauri::spawn_interaction_watcher(")
        .expect("spawn_interaction_watcher");
    assert!(
        boot_pos < feed_pos && boot_pos < watch_pos,
        "init_hosted_pty_at_boot must run before observation feed and interaction watcher"
    );
    let after_exit_event = lib_src
        .split("if let tauri::RunEvent::Exit = &event {")
        .nth(1)
        .expect("RunEvent::Exit arm");
    assert!(
        after_exit_event
            .split("if let tauri::RunEvent::ExitRequested")
            .next()
            .unwrap()
            .contains("detach_hosted_clients()"),
        "RunEvent::Exit must detach hosted clients"
    );
    let after_merge = lib_src
        .split("pub async fn app_exit_after_merge(")
        .nth(1)
        .expect("app_exit_after_merge fn");
    assert!(
        after_merge
            .split("app.exit(0);")
            .next()
            .unwrap()
            .contains("detach_all_clients()"),
        "app_exit_after_merge must detach hosted clients before app.exit(0)"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn l8_end_to_end_reboot_recovery_through_pty_state_default_rollout() {
    use crate::pty_tauri::hosted_snapshot::PtyHostMode;
    use crate::pty_tauri::{init_hosted_pty_at_boot_with_artifact, CreateSessionArgs};
    use base64::Engine as _;
    use tauri::Listener;

    let _home_lock = crate::HOME_LOCK.lock();
    let tmp = tempfile::tempdir().unwrap();
    let _home = HomeEnvGuard::set(tmp.path());

    let sha = "e".repeat(64);
    let paths = PtyHostPaths::for_home(tmp.path(), tmp.path());
    let host = HostServer::start(HostServerConfig {
        host_id: HostId::parse("h-l8-e2e").unwrap(),
        binary_version: "1.2.0".into(),
        binary_sha256: sha.clone(),
        control_dir: paths.control_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        terminal_dir: paths.terminal_dir.clone(),
        idle_grace: Duration::from_secs(10),
        initial_role: HostRole::Primary,
    })
    .unwrap();
    let artifact = PtyHostArtifact {
        source_path: tmp.path().join("kaya-pty-host-stub"),
        sha256: sha,
        version: "1.2.0".into(),
    };
    let pane_id = "pane-l8-reboot";

    let attach_listener = |app: &tauri::App<tauri::test::MockRuntime>| {
        let evs = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let evs_c = Arc::clone(&evs);
        let id = app.listen("shell:output", move |ev| {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(ev.payload()) {
                evs_c.lock().unwrap().push(v);
            }
        });
        (evs, id)
    };

    // Boot 1: default rollout (`rollout_override = None, verify_manifest_present = false`) MUST enable hosted PTY!
    let app1 = tauri::test::mock_app();
    let (ev1, _l1) = attach_listener(&app1);
    let st1 = mk_state();
    assert!(init_hosted_pty_at_boot_with_artifact(
        &st1,
        tmp.path(),
        tmp.path(),
        || Some(artifact.clone()),
        None,
        false
    ));
    assert_eq!(st1.hosted().status_dto().mode, PtyHostMode::Hosted);

    let create1 = try_create_or_attach_hosted_session(
        &st1,
        app1.handle(),
        &CreateSessionArgs {
            shell: Some("/bin/sh".into()),
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            cols: Some(80),
            rows: Some(24),
            tab_id: Some(pane_id.into()),
            scrollback_persistence: Some(true),
            launch: None,
        },
        80,
        24,
    )
    .expect("hosted create must intercept")
    .unwrap();
    assert!(!create1.reattached);
    assert!(create1.live_snapshot_id.is_none());

    // Emit a marker with shell PID into the live hosted shell.
    {
        let sessions = st1.sessions.lock();
        let entry = sessions
            .iter()
            .find(|e| e.session.id == create1.session_id)
            .expect("gui entry");
        let mut w = entry.session.writer.lock();
        std::io::Write::write_all(&mut *w, b"printf 'L8_PRE_QUIT_PID=%s\\r\\n' \"$$\"\r").unwrap();
        std::io::Write::flush(&mut *w).unwrap();
    }
    assert!(
        wait_until(Duration::from_secs(5), || {
            let decoded: String = ev1
                .lock()
                .unwrap()
                .iter()
                .filter(|v| {
                    v["session_id"].as_str() == Some(create1.session_id.as_str())
                        && v["kind"].as_str() == Some("stdout")
                })
                .filter_map(|v| {
                    base64::engine::general_purpose::STANDARD
                        .decode(v["data"].as_str()?)
                        .ok()
                })
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .collect();
            decoded.contains("L8_PRE_QUIT_PID=")
        }),
        "expected L8_PRE_QUIT_PID= before app quit"
    );

    // Simulate Kaya client quit (`app_exit_after_merge` / `RunEvent::Exit`): detach clients WITHOUT killing host!
    st1.detach_hosted_clients();
    drop(st1);
    drop(app1);

    // Boot 2: brand-new PtyState attaches surviving pane via default rollout (`None, false`).
    let app2 = tauri::test::mock_app();
    let (ev2, _l2) = attach_listener(&app2);
    let st2 = mk_state();
    assert!(init_hosted_pty_at_boot_with_artifact(
        &st2,
        tmp.path(),
        tmp.path(),
        || Some(artifact.clone()),
        None,
        false
    ));
    let boot2_status = st2.hosted().status_dto();
    assert_eq!(boot2_status.mode, PtyHostMode::Hosted);
    assert_eq!(boot2_status.live_pane_ids, vec![pane_id.to_string()]);

    // Phase-2 UI reattach via create_shell_session returns reattached=true + live_snapshot_id!
    let create2 = try_create_or_attach_hosted_session(
        &st2,
        app2.handle(),
        &CreateSessionArgs {
            shell: Some("/bin/sh".into()),
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            cols: Some(80),
            rows: Some(24),
            tab_id: Some(pane_id.into()),
            scrollback_persistence: Some(true),
            launch: None,
        },
        80,
        24,
    )
    .expect("hosted reattach must intercept")
    .unwrap();
    assert!(create2.reattached);
    let snap_id = create2
        .live_snapshot_id
        .expect("reattach must produce live_snapshot_id");

    // Read all snapshot chunks and verify pre-quit output was restored verbatim.
    let mut restored_bytes = Vec::new();
    let mut offset = 0usize;
    loop {
        let chunk = st2.live_snapshots.read_chunk(&snap_id, offset).unwrap();
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&chunk.data)
            .unwrap();
        restored_bytes.extend_from_slice(&raw);
        offset = chunk.next_offset;
        if chunk.done {
            break;
        }
    }
    let mut parser = vt100::Parser::new(24, 80, 1000);
    parser.process(&restored_bytes);
    assert!(
        parser.screen().contents().contains("L8_PRE_QUIT_PID="),
        "restored vt100 screen must contain pre-quit marker: {:?}",
        parser.screen().contents()
    );

    // Post-reattach input flows into the SAME surviving shell and streams back live output.
    {
        let sessions = st2.sessions.lock();
        let entry = sessions
            .iter()
            .find(|e| e.session.id == create2.session_id)
            .expect("reattached gui entry");
        let mut w = entry.session.writer.lock();
        std::io::Write::write_all(&mut *w, b"printf 'L8_POST_REBOOT_%s\\r\\n' 'OK'\r").unwrap();
        std::io::Write::flush(&mut *w).unwrap();
    }
    assert!(
        wait_until(Duration::from_secs(5), || {
            let decoded: String = ev2
                .lock()
                .unwrap()
                .iter()
                .filter(|v| {
                    v["session_id"].as_str() == Some(create2.session_id.as_str())
                        && v["kind"].as_str() == Some("stdout")
                })
                .filter_map(|v| {
                    base64::engine::general_purpose::STANDARD
                        .decode(v["data"].as_str()?)
                        .ok()
                })
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .collect();
            decoded.contains("L8_POST_REBOOT_OK")
        }),
        "expected live output after reattach"
    );

    // Explicit ShutdownAll terminates the surviving hosted shell cleanly.
    let closed = tauri::async_runtime::block_on(pty_host_shutdown_all_impl(&st2)).unwrap();
    assert!(closed >= 1);
    assert_eq!(st2.hosted().status_dto().live_sessions, 0);
    st2.detach_hosted_clients();
    host.request_shutdown();
}

#[test]
fn live_host_auto_reconnects_on_concurrent_write_and_manual_cancel_and_preserves_dead_host_degraded(
) {
    use base64::Engine as _;
    use tauri::Listener;

    let tmp = tempfile::tempdir().unwrap();
    let sha = "e".repeat(64);
    let (paths, host) = start_host(&tmp, "auto-reconn", &sha);

    let app = tauri::test::mock_app();
    let events: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let ev_sink = Arc::clone(&events);
    let _listen = app.listen("shell:output", move |ev| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(ev.payload()) {
            ev_sink.lock().unwrap().push(v);
        }
    });

    let st = mk_state();
    st.install_hosted_runtime(new_rt(paths.clone(), &sha));

    let create_pane = |pane_id: &str| {
        try_create_or_attach_hosted_session(
            &st,
            app.handle(),
            &CreateSessionArgs {
                shell: Some("/bin/sh".into()),
                cwd: Some(tmp.path().to_string_lossy().into_owned()),
                cols: Some(80),
                rows: Some(24),
                tab_id: Some(pane_id.into()),
                scrollback_persistence: Some(true),
                launch: None,
            },
            80,
            24,
        )
        .expect("hosted create")
        .unwrap()
    };
    let c1 = create_pane("pane-auto-rec-1");
    let c2 = create_pane("pane-auto-rec-2");

    let (w1, dom1) = {
        let s = st.sessions.lock();
        let e = s.iter().find(|e| e.session.id == c1.session_id).unwrap();
        (e.session.writer.clone(), Arc::clone(&e.domain))
    };
    let w2 = {
        let s = st.sessions.lock();
        s.iter()
            .find(|e| e.session.id == c2.session_id)
            .unwrap()
            .session
            .writer
            .clone()
    };
    let core = Arc::clone(st.hosted().core.as_ref().unwrap());
    let host_id = host.host_id.clone();

    // 1. Simulate HostConn transport drop while HostServer stays alive.
    core.manager
        .conn_for_host(&host_id)
        .expect("initial conn")
        .close_client();
    assert!(core.manager.conn_for_host(&host_id).is_none());

    // 2. Concurrent WriteInput across two panes must idempotently reconnect ONCE and reattach UI
    //    so both writes succeed AND both panes resume receiving live stdout events.
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let (b1, b2) = (Arc::clone(&barrier), Arc::clone(&barrier));
    let t1 = std::thread::spawn(move || {
        b1.wait();
        let mut guard = w1.lock();
        guard
            .write_all(b"printf 'AUTO_RECONN_P1_OK\\r\\n'\r")
            .and_then(|()| guard.flush())
    });
    let t2 = std::thread::spawn(move || {
        b2.wait();
        let mut guard = w2.lock();
        guard
            .write_all(b"printf 'AUTO_RECONN_P2_OK\\r\\n'\r")
            .and_then(|()| guard.flush())
    });
    t1.join()
        .unwrap()
        .expect("pane 1 write must auto-reconnect");
    t2.join()
        .unwrap()
        .expect("pane 2 write must reuse live conn");

    // Concurrent multi-pane writes must dial ONCE and issue AttachUi ONCE per active pane (zero storm).
    assert_eq!(core.reconnect_dial_count.load(SeqCst), 1);
    assert_eq!(core.reconnect_attach_ui_count.load(SeqCst), 2);
    let restored_conn = core.manager.conn_for_host(&host_id).expect("restored conn");
    let (reused, newly) = core.manager.reconnect_live_host(&host_id).expect("reuse");
    assert!(
        !newly,
        "reconnect_live_host must report newly=false when conn already live"
    );
    assert!(Arc::ptr_eq(&restored_conn, &reused));

    let decoded_for = |sid: &str| -> String {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|v| {
                v["session_id"].as_str() == Some(sid) && v["kind"].as_str() == Some("stdout")
            })
            .filter_map(|v| {
                base64::engine::general_purpose::STANDARD
                    .decode(v["data"].as_str()?)
                    .ok()
            })
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .collect()
    };
    assert!(
        wait_until(Duration::from_secs(5), || {
            decoded_for(&c1.session_id).contains("AUTO_RECONN_P1_OK")
                && decoded_for(&c2.session_id).contains("AUTO_RECONN_P2_OK")
        }),
        "both active UI panes must resume streaming output after live-host auto-reconnect"
    );

    // 3. Quarantined domain + dropped HostConn -> manual_cancel (\x03) auto-reconnects and clears quarantine.
    dom1.quarantine_user_input();
    assert!(dom1.is_quarantined());
    core.manager
        .conn_for_host(&host_id)
        .expect("reconnected conn")
        .close_client();
    assert!(core.manager.conn_for_host(&host_id).is_none());

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut cancel_ticket = dom1.enqueue_user_sequenced(1, true, 0).unwrap();
    let w1_again = {
        let s = st.sessions.lock();
        s.iter()
            .find(|e| e.session.id == c1.session_id)
            .unwrap()
            .session
            .writer
            .clone()
    };
    {
        let _lease = cancel_ticket.acquire_until(deadline).unwrap();
        cancel_ticket
            .write_until(&w1_again, b"\x03", deadline, "1:1")
            .expect("manual Ctrl+C recovery must succeed after live-host reconnect");
    }
    cancel_ticket.finish(true);
    assert!(
        !dom1.is_quarantined(),
        "quarantine must clear once manual Ctrl+C succeeds on reconnected host"
    );

    // 4. Cleared host must NOT auto-reconnect even while HostServer is still alive.
    core.manager
        .conn_for_host(&host_id)
        .expect("conn before clear")
        .close_client();
    core.inner.lock().cleared_hosts.push_front(host_id.clone());
    let cleared_err = w1_again.lock().write_all(b"y").unwrap_err();
    assert!(
        cleared_err.to_string().contains("pty_host_disconnected"),
        "cleared host must refuse reconnect, got: {cleared_err}"
    );
    assert_eq!(core.reconnect_dial_count.load(SeqCst), 2);
    core.inner.lock().cleared_hosts.retain(|h| h != &host_id);

    // 5. Genuinely dead HostServer must NOT fake-reconnect: write fails disconnected and pane_domain stays None.
    host.request_shutdown();
    assert!(wait_until(Duration::from_secs(5), || {
        core.manager.conn_for_host(&host_id).is_none()
    }));
    let dead_err = w1_again.lock().write_all(b"x").unwrap_err();
    assert!(
        dead_err.to_string().contains("pty_host_disconnected"),
        "dead host must fail with pty_host_disconnected, got: {dead_err}"
    );
    assert!(st.hosted().pane_domain("pane-auto-rec-1").is_none());

    st.detach_hosted_clients();
}

#[test]
fn live_host_reconnect_reconciles_exited_eof_unattached_pending_and_pending_orphans() {
    use base64::Engine as _;
    use tauri::Listener;

    let tmp = tempfile::tempdir().unwrap();
    let sha = "a".repeat(64);
    let (paths, host) = start_host(&tmp, "reconn-reconcile", &sha);

    let app = tauri::test::mock_app();
    let events: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let ev_sink = Arc::clone(&events);
    let _listen = app.listen("shell:output", move |ev| {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(ev.payload()) {
            ev_sink.lock().unwrap().push(v);
        }
    });

    let st = mk_state();
    st.install_hosted_runtime(new_rt(paths.clone(), &sha));

    let create_pane = |pane_id: &str| {
        try_create_or_attach_hosted_session(
            &st,
            app.handle(),
            &CreateSessionArgs {
                shell: Some("/bin/sh".into()),
                cwd: Some(tmp.path().to_string_lossy().into_owned()),
                cols: Some(80),
                rows: Some(24),
                tab_id: Some(pane_id.into()),
                scrollback_persistence: Some(true),
                launch: None,
            },
            80,
            24,
        )
        .expect("hosted create")
        .unwrap()
    };
    let c_alive = create_pane("pane-rr-alive");
    let c_exit_ui = create_pane("pane-rr-exit-ui");
    let c_exit_bg = create_pane("pane-rr-exit-bg");
    let _c_orphan = create_pane("pane-rr-orphan");

    let core = Arc::clone(st.hosted().core.as_ref().unwrap());
    let host_id = host.host_id.clone();

    // Detach UI on pane-rr-exit-bg so it sits in LiveBackend (p.ui == None).
    assert_eq!(
        st.hosted()
            .detach_ui_by_gui_session_id(&c_exit_bg.session_id, &st.live_snapshots)
            .as_deref(),
        Some("pane-rr-exit-bg")
    );
    assert_eq!(
        st.hosted().pane_gui_state("pane-rr-exit-bg"),
        HostedPaneGuiState::LiveBackend
    );

    // Seed an unattached surviving session directly on the live HostServer (not in core.inner.panes).
    seed_surviving_pane(&paths, &sha, "pane-rr-unattached");

    // Capture writers & orphan HostSessionId before simulating UDS drop.
    let writer_for = |sid: &str| {
        st.sessions
            .lock()
            .iter()
            .find(|e| e.session.id == sid)
            .unwrap()
            .session
            .writer
            .clone()
    };
    let w_alive = writer_for(&c_alive.session_id);
    let w_exit_ui = writer_for(&c_exit_ui.session_id);
    let w_exit_bg = writer_for(&c_exit_bg.session_id);
    let orphan_hs = {
        let pid = PaneId::parse("pane-rr-orphan").unwrap();
        core.inner
            .lock()
            .panes
            .get(&pid)
            .unwrap()
            .host_session_id
            .clone()
    };

    // Arm gated exits on both pane-rr-exit-ui and pane-rr-exit-bg, wait until armed, then drop UDS.
    let gate = tmp.path().join("exit-during-drop.gate");
    let cmd = format!(
        "while [ ! -f '{}' ]; do sleep 0.02; done; exit 0\r",
        gate.display()
    );
    w_exit_ui.lock().write_all(cmd.as_bytes()).unwrap();
    w_exit_bg.lock().write_all(cmd.as_bytes()).unwrap();

    // Mark pane-rr-orphan as a pending orphan close accumulated before/during disconnect.
    {
        let pid = PaneId::parse("pane-rr-orphan").unwrap();
        let mut g = core.inner.lock();
        g.pending_orphan_closes
            .insert((host_id.clone(), orphan_hs.clone()));
        g.pending_orphan_panes
            .insert((host_id.clone(), orphan_hs.clone()), pid.clone());
    }
    crate::pty_tauri::hosted_attach::cleanup_dead_pane_if_same(
        &core,
        &PaneId::parse("pane-rr-orphan").unwrap(),
        &host_id,
        &orphan_hs,
    );

    // Drop shared HostConn while HostServer stays alive.
    core.manager
        .conn_for_host(&host_id)
        .expect("initial conn")
        .close_client();
    assert!(core.manager.conn_for_host(&host_id).is_none());

    // Let pane-rr-exit-ui and pane-rr-exit-bg exit while UDS is disconnected.
    std::fs::write(&gate, b"go").unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            let Ok(Some(probe)) = core.manager.dial_manifest_host(&host_id) else {
                return false;
            };
            let live: Vec<_> = probe
                .initial_sessions
                .iter()
                .filter(|s| s.alive)
                .map(|s| s.pane_id.as_str().to_owned())
                .collect();
            probe.close_client();
            !live.iter().any(|p| p == "pane-rr-exit-ui")
                && !live.iter().any(|p| p == "pane-rr-exit-bg")
        }),
        "both gated panes must exit on host during disconnect"
    );

    // Trigger write-path auto-reconnect on pane-rr-alive.
    {
        let mut g = w_alive.lock();
        g.write_all(b"printf 'RR_ALIVE_OK\\r\\n'\r")
            .and_then(|()| g.flush())
            .expect("alive pane write must auto-reconnect");
    }

    // [B1] pane-rr-exit-ui MUST receive real kind=="eof" (never silent detach), and both exited
    //      panes (UI + LiveBackend) must become Gone with no lingering core.inner.panes entry.
    assert!(
        wait_until(Duration::from_secs(5), || {
            events.lock().unwrap().iter().any(|v| {
                v["session_id"].as_str() == Some(c_exit_ui.session_id.as_str())
                    && v["kind"].as_str() == Some("eof")
            })
        }),
        "exited UI pane must receive shell:output kind==eof after live-host reconnect"
    );
    assert_eq!(
        st.hosted().pane_gui_state("pane-rr-exit-ui"),
        HostedPaneGuiState::Gone
    );
    assert_eq!(
        st.hosted().pane_gui_state("pane-rr-exit-bg"),
        HostedPaneGuiState::Gone
    );
    assert!(st.hosted().pane_domain("pane-rr-exit-ui").is_none());
    assert!(st.hosted().pane_domain("pane-rr-exit-bg").is_none());

    // [B2] Pending orphan must NOT reappear in live_pane_ids and must be closed on HostServer.
    let live_ids = st.hosted().status_dto().live_pane_ids;
    assert!(
        !live_ids.iter().any(|p| p == "pane-rr-orphan"),
        "pending orphan must not reappear in live_pane_ids: {live_ids:?}"
    );
    assert!(core.inner.lock().pending_orphan_closes.is_empty());
    assert!(
        wait_until(Duration::from_secs(5), || {
            let Ok(Some(probe)) = core.manager.dial_manifest_host(&host_id) else {
                return false;
            };
            let still_there = probe
                .initial_sessions
                .iter()
                .any(|s| s.pane_id.as_str() == "pane-rr-orphan");
            probe.close_client();
            !still_there
        }),
        "pending orphan must be reaped on live host after reconnect"
    );

    // [B2] Unattached surviving session must be restored into manager.pending and attach cleanly.
    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    let newly_attached = st.hosted().backend_attach_surviving_sessions(&catalog);
    assert!(
        newly_attached
            .iter()
            .any(|a| a.pane_id == "pane-rr-unattached"),
        "unattached surviving session must be attachable after reconnect, got: {:?}",
        newly_attached
            .iter()
            .map(|a| a.pane_id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(st.hosted().pane_domain("pane-rr-unattached").is_some());

    // Alive pane still streams stdout normally.
    assert!(
        wait_until(Duration::from_secs(5), || {
            events.lock().unwrap().iter().any(|v| {
                v["session_id"].as_str() == Some(c_alive.session_id.as_str())
                    && v["kind"].as_str() == Some("stdout")
                    && v["data"]
                        .as_str()
                        .and_then(|d| base64::engine::general_purpose::STANDARD.decode(d).ok())
                        .is_some_and(|b| String::from_utf8_lossy(&b).contains("RR_ALIVE_OK"))
            })
        }),
        "alive pane must resume streaming stdout after reconnect"
    );

    st.detach_hosted_clients();
    host.request_shutdown();
}

#[test]
fn same_domain_gui_rotation_resets_high_water_when_clean_and_preserves_quarantine_when_isolated() {
    let tmp = tempfile::tempdir().unwrap();
    let sha = "f".repeat(64);
    let (paths, host) = start_host(&tmp, "rot-seq", &sha);
    seed_surviving_pane(&paths, &sha, "pane-rot-seq");

    let st = mk_state();
    st.install_hosted_runtime(new_rt(paths.clone(), &sha));
    let catalog = kaya_core::agents::catalog::load_catalog_from(None);
    let attached = st.hosted().backend_attach_surviving_sessions(&catalog);
    let dom = Arc::clone(&attached[0].domain);
    install_boot_attached_entries(&st, attached);

    // Phase-1 -> gui-1
    {
        let _el = st.hosted_entries_lock.lock();
        assert!(rotate_existing_domain_entry_locked(
            &st,
            "pane-rot-seq",
            &dom,
            "gui-seq-1"
        ));
    }
    // Advance input_high_water cleanly on gui-1.
    let mut t0 = dom.enqueue_user_sequenced(1, false, 0).unwrap();
    t0.finish(true);
    let mut t1 = dom.enqueue_user_sequenced(1, false, 1).unwrap();
    t1.finish(true);
    assert_eq!(dom.input_high_water(), Some(1));

    // Clean rotation gui-1 -> gui-2 resets input_high_water so gui-2 starting at seq=0 does NOT self-quarantine.
    {
        let _el = st.hosted_entries_lock.lock();
        assert!(rotate_existing_domain_entry_locked(
            &st,
            "pane-rot-seq",
            &dom,
            "gui-seq-2"
        ));
    }
    assert_eq!(dom.input_high_water(), None);
    let mut t_new = dom.enqueue_user_sequenced(1, false, 0).unwrap();
    t_new.finish(true);
    assert!(!dom.is_quarantined());
    assert_eq!(dom.input_high_water(), Some(0));

    // Quarantined rotation gui-2 -> gui-3 MUST preserve quarantine and input_high_water.
    dom.quarantine_user_input();
    {
        let _el = st.hosted_entries_lock.lock();
        assert!(rotate_existing_domain_entry_locked(
            &st,
            "pane-rot-seq",
            &dom,
            "gui-seq-3"
        ));
    }
    assert!(dom.is_quarantined());
    assert_eq!(dom.input_high_water(), Some(0));

    st.detach_hosted_clients();
    host.request_shutdown();
}
