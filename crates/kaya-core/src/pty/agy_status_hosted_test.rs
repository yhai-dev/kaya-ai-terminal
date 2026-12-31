use super::*;
use crate::llm::policy::{check_run_shell_policy_for, OsFlavor, PolicyContext};
use kaya_pty_protocol::{AgyWireQuery, AgyWireStatus, AgyWireTurnStatus};

#[test]
fn hosted_status_maps_all_variants_and_honors_invalidated_at_and_fail_closed_guards() {
    let cases = [
        (AgyWireTurnStatus::Idle, Some(AgyTurnStatus::Idle)),
        (AgyWireTurnStatus::Working, Some(AgyTurnStatus::Working)),
        (AgyWireTurnStatus::Waiting, Some(AgyTurnStatus::Waiting)),
        (AgyWireTurnStatus::Done, Some(AgyTurnStatus::Done)),
        (AgyWireTurnStatus::Error, Some(AgyTurnStatus::Error)),
        (AgyWireTurnStatus::Unknown, None),
    ];
    for (w, expected) in cases {
        assert_eq!(AgyTurnStatus::from_wire(w), expected);
    }

    let mut display = AgyDisplay::default();
    let owner1 = InstanceIdentity {
        pid: 100,
        started_at: 5000,
    };
    let owner2 = InstanceIdentity {
        pid: 101,
        started_at: 6000,
    };

    // owner_started_at == 0 is rejected fail-closed
    assert!(!display.record_hosted_status(&AgyWireStatus {
        owner_pid: 100,
        owner_started_at: 0,
        status: Some(AgyWireTurnStatus::Working),
        host_seq: 1,
        age_ms: 0,
    }));

    // Unknown future status is ignored without clearing existing state
    assert!(!display.record_hosted_status(&AgyWireStatus {
        owner_pid: 100,
        owner_started_at: 5000,
        status: Some(AgyWireTurnStatus::Unknown),
        host_seq: 2,
        age_ms: 0,
    }));

    // Excessive age_ms causing Instant underflow is rejected fail-closed
    assert!(!display.record_hosted_status(&AgyWireStatus {
        owner_pid: 100,
        owner_started_at: 5000,
        status: Some(AgyWireTurnStatus::Working),
        host_seq: 3,
        age_ms: u64::MAX,
    }));

    // Valid hosted status is accepted and reconciled for matching owner
    assert!(display.record_hosted_status(&AgyWireStatus {
        owner_pid: owner1.pid,
        owner_started_at: owner1.started_at,
        status: Some(AgyWireTurnStatus::Working),
        host_seq: 4,
        age_ms: 5,
    }));
    let shown = display.reconcile(Some(owner1)).expect("status published");
    assert_eq!(shown.state, Some(AgyTurnStatus::Working));

    // Non-positive owner_pid (0, -1) and Unknown must NOT clobber active owner1 Working status
    for bad in [
        AgyWireStatus {
            owner_pid: 0,
            owner_started_at: owner1.started_at,
            status: Some(AgyWireTurnStatus::Done),
            host_seq: 41,
            age_ms: 0,
        },
        AgyWireStatus {
            owner_pid: -1,
            owner_started_at: owner1.started_at,
            status: Some(AgyWireTurnStatus::Error),
            host_seq: 42,
            age_ms: 0,
        },
        AgyWireStatus {
            owner_pid: owner1.pid,
            owner_started_at: owner1.started_at,
            status: Some(AgyWireTurnStatus::Unknown),
            host_seq: 43,
            age_ms: 0,
        },
    ] {
        assert!(!display.record_hosted_status(&bad));
    }
    assert!(display.reconcile(Some(owner1)).is_none());
    assert_eq!(
        display.current().unwrap().state,
        Some(AgyTurnStatus::Working)
    );

    // Owner switch sets invalidated_at = Instant::now()
    let cleared = display.reconcile(Some(owner2)).expect("owner switched");
    assert_eq!(cleared.state, None);

    // Stale hosted status from BEFORE invalidated_at (age_ms = 5000) is rejected
    assert!(!display.record_hosted_status(&AgyWireStatus {
        owner_pid: owner2.pid,
        owner_started_at: owner2.started_at,
        status: Some(AgyWireTurnStatus::Done),
        host_seq: 5,
        age_ms: 5000,
    }));
    assert!(display.reconcile(Some(owner2)).is_none());

    // Fresh hosted status after invalidated_at is accepted
    std::thread::sleep(Duration::from_millis(10));
    assert!(display.record_hosted_status(&AgyWireStatus {
        owner_pid: owner2.pid,
        owner_started_at: owner2.started_at,
        status: Some(AgyWireTurnStatus::Waiting),
        host_seq: 6,
        age_ms: 0,
    }));
    let fresh = display.reconcile(Some(owner2)).expect("fresh status");
    assert_eq!(fresh.state, Some(AgyTurnStatus::Waiting));

    // Clear status (None) transitions display state to None
    assert!(display.record_hosted_status(&AgyWireStatus {
        owner_pid: owner2.pid,
        owner_started_at: owner2.started_at,
        status: None,
        host_seq: 7,
        age_ms: 0,
    }));
    let reset = display.reconcile(Some(owner2)).expect("cleared state");
    assert_eq!(reset.state, None);
}

#[test]
fn hosted_query_fails_closed_for_invalid_owner_and_non_pty_fd() {
    let mut display = AgyDisplay::default();
    let fd = crate::pty::FgDetectFd::for_test();
    assert!(display
        .register_hosted_query(
            &AgyWireQuery {
                query_id: "q1".into(),
                candidate_pid: 42,
                candidate_started_at: 0,
                candidate_exe: Some("/usr/local/bin/agy".into()),
                host_seq: 1,
                age_ms: 0,
            },
            &fd
        )
        .is_none());
    assert!(display
        .register_hosted_query(
            &AgyWireQuery {
                query_id: "q2".into(),
                candidate_pid: 42,
                candidate_started_at: 12345,
                candidate_exe: Some("/usr/local/bin/agy".into()),
                host_seq: 2,
                age_ms: 0,
            },
            &fd
        )
        .is_none());
    assert!(display
        .register_hosted_query(
            &AgyWireQuery {
                query_id: "q3".into(),
                candidate_pid: 0,
                candidate_started_at: 12345,
                candidate_exe: None,
                host_seq: 3,
                age_ms: 0,
            },
            &fd
        )
        .is_none());
}

#[cfg(target_os = "macos")]
#[test]
fn hosted_query_roundtrips_with_live_pty_and_rejects_mismatch_or_expiry() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};

    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("agy");
    tests::compile_agy_fixture(&bin, true);

    let mut catalog = crate::agents::catalog::load_catalog_from(None);
    catalog
        .agents
        .iter_mut()
        .find(|entry| entry.is_antigravity_cli())
        .unwrap()
        .detect
        .command = bin.to_string_lossy().into_owned();

    let pair = native_pty_system().openpty(PtySize::default()).unwrap();
    let fd = crate::pty::writer_store::dup_master_fd(pair.master.as_ref()).unwrap();
    let mut cmd = CommandBuilder::new(&bin);
    cmd.arg("--conversation");
    cmd.arg("conv-hosted");
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let pid = child.process_id().unwrap();
    tests::wait_for_fixture_ready(pair.master.as_ref());
    tests::wait_for_pty_executable(pid, &bin.canonicalize().unwrap());

    let fg = crate::agents::instance::foreground_instance_for_fd(&fd).unwrap();
    let mut display = AgyDisplay::default();

    // 1. Positive round-trip: matching owner + fresh age_ms registers, claims once, verifies peer
    let identity = display
        .register_hosted_query_with(
            &AgyWireQuery {
                query_id: "q-ok".into(),
                candidate_pid: fg.pid,
                candidate_started_at: fg.started_at,
                candidate_exe: Some(bin.to_string_lossy().into_owned()),
                host_seq: 10,
                age_ms: 5,
            },
            &fd,
            || catalog.clone(),
        )
        .expect("matching live AGY query must register");
    let receipt = display
        .claim_query(&identity)
        .expect("claim_query must succeed once");
    assert!(display.claim_query(&identity).is_none());
    assert_eq!(receipt.owner(), fg);
    assert!(receipt.verify_peer_with(|| catalog.clone(), || true));

    // 2. Mismatched pid or started_at against the same live PTY fails closed
    assert!(display
        .register_hosted_query_with(
            &AgyWireQuery {
                query_id: "q-bad-pid".into(),
                candidate_pid: fg.pid + 1,
                candidate_started_at: fg.started_at,
                candidate_exe: None,
                host_seq: 11,
                age_ms: 0,
            },
            &fd,
            || catalog.clone(),
        )
        .is_none());
    assert!(display
        .register_hosted_query_with(
            &AgyWireQuery {
                query_id: "q-bad-start".into(),
                candidate_pid: fg.pid,
                candidate_started_at: fg.started_at + 1,
                candidate_exe: None,
                host_seq: 12,
                age_ms: 0,
            },
            &fd,
            || catalog.clone(),
        )
        .is_none());

    // 3. Expired age_ms >= QUERY_LIFETIME (3000ms) fails closed
    assert!(display
        .register_hosted_query_with(
            &AgyWireQuery {
                query_id: "q-expired".into(),
                candidate_pid: fg.pid,
                candidate_started_at: fg.started_at,
                candidate_exe: None,
                host_seq: 13,
                age_ms: 3000,
            },
            &fd,
            || catalog.clone(),
        )
        .is_none());

    // 4. Query older than invalidated_at fails closed
    let _ = display.reconcile(Some(fg));
    let _ = display.reconcile(None); // sets invalidated_at = Instant::now()
    assert!(display
        .register_hosted_query_with(
            &AgyWireQuery {
                query_id: "q-stale".into(),
                candidate_pid: fg.pid,
                candidate_started_at: fg.started_at,
                candidate_exe: None,
                host_seq: 14,
                age_ms: 500,
            },
            &fd,
            || catalog.clone(),
        )
        .is_none());

    child.kill().unwrap();
    let _ = child.wait();
}

#[test]
fn run_shell_policy_denies_kaya_host_pty_host_reads_and_writes() {
    for flavor in [OsFlavor::Macos, OsFlavor::Linux, OsFlavor::Windows] {
        let home = if flavor == OsFlavor::Windows {
            "C:/Users/test"
        } else {
            "/Users/test"
        };
        let trusted = format!("{home}/.kaya");
        for restricted in [false, true] {
            let ctx = PolicyContext {
                home: home.into(),
                trusted_root: trusted.clone(),
                cwd: trusted.clone(),
                restrict_sensitive_reads: restricted,
            };
            let cmds = [
                "cat ~/.kaya-host/pty-host/registry.json",
                "cat ~/.kaya-host/pty-host/token-h1.key",
                "grep -r token ~/.kaya-host/pty-host",
                "rm -rf ~/.kaya-host/pty-host",
                "echo hi > ~/.kaya-host/pty-host/registry.json",
            ];
            for cmd in cmds {
                let d = check_run_shell_policy_for(cmd, &ctx, flavor);
                assert!(
                    !d.allowed,
                    "expected denial for `{cmd}` ({flavor:?}, restricted={restricted}), got {d:?}"
                );
            }
        }
    }
}
