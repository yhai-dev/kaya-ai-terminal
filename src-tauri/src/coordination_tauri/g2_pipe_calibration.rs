//! 用合成授权事实和本机 pipe 校准协调写入的末端门控，单独记录测试结果。
use super::*;
use kaya_core::agents::instance::InstanceIdentity;
use kaya_core::agents::running::RunningAgent;
use kaya_core::agents::state_registry::{
    new_agent_state_registry, reconcile_observed_instance, seed,
};
use std::io::{self, PipeReader, PipeWriter, Read};
use std::os::fd::AsRawFd;
use std::sync::{atomic::AtomicBool, mpsc, Arc};
use std::time::Duration;

fn owned_pipe() -> io::Result<(PipeReader, PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    let fd = reader.as_raw_fd();
    // SAFETY: reader 持有有效 fd，F_GETFL 不读取第三个参数。
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_SETFL 只改变本测试独占读端的状态，第三个参数是 int。
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: 读回时同一 reader 仍持有该 fd。
    let confirmed = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if confirmed < 0 {
        return Err(io::Error::last_os_error());
    }
    if confirmed & libc::O_NONBLOCK == 0 {
        return Err(io::Error::other("nonblocking pipe unavailable"));
    }
    Ok((reader, writer))
}

/// worker 收完后逐字核对有限的合成字节，保持写端存活并读到 WouldBlock 才能确认已排空。
fn matches_and_drained(reader: &mut PipeReader, expected: &[u8]) -> bool {
    let mut buffer = [0u8; 16];
    let mut matched = 0;
    for _ in 0..32 {
        match reader.read(&mut buffer) {
            Ok(0) => return false,
            Ok(n) => {
                let end = matched + n;
                if end > expected.len() || buffer[..n] != expected[matched..end] {
                    return false;
                }
                matched = end;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return matched == expected.len();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    false
}

#[derive(Clone, Copy, Debug)]
enum Case {
    Allowed,
    NoGrant,
    UnknownIdentity,
    ChangedBeforeSubmit,
}

fn run_case(case: Case) {
    let pane = "synthetic-coordination-pipe";
    let instance = AgentInstanceKey {
        device_id: "synthetic-device".into(),
        pane_id: pane.into(),
        agent_id: "claude-code".into(),
        generation: "42:100".into(),
        native_session_id: None,
    };
    let registry = new_agent_state_registry();
    seed(
        &registry,
        pane,
        "claude-code",
        AgentRunState::Idle,
        String::new(),
        vec![],
        None,
    );
    reconcile_observed_instance(&registry, pane, "claude-code", Some(&instance.generation));
    let grants = control_grants::new_control_grant_store();
    if !matches!(case, Case::NoGrant) {
        control_grants::grant(&grants, pane, "claude-code".into(), 42);
    }
    let domain = PaneWriteDomain::new();
    let (mut reader, os_writer) = owned_pipe().expect("synthetic pipe");
    let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(os_writer)));
    assert!(
        matches_and_drained(&mut reader, b""),
        "pipe baseline must be empty and writer alive"
    );
    let domain_for_worker = domain.clone();
    let writer_for_worker = writer.clone();
    let (completed, rx) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let enabled = AtomicBool::new(true);
        let alive = AtomicBool::new(true);
        let original = InstanceIdentity {
            pid: 42,
            started_at: 100,
        };
        let replacement = InstanceIdentity {
            pid: 42,
            started_at: 101,
        };
        let mut observed_checkpoints = Vec::new();
        let result = write_terminal_body_and_commit_with_admission(
            pane,
            None,
            domain_for_worker,
            writer_for_worker,
            b"x".to_vec(),
            Duration::ZERO,
            |checkpoint| {
                observed_checkpoints.push(checkpoint);
                // PaneBound 在本测试中已固定，进入真正的末端授权与身份检查。
                if checkpoint == ExecutionGateCheckpoint::PaneBound {
                    return Ok(());
                }
                let identity = if matches!(case, Case::UnknownIdentity) {
                    None
                } else if matches!(case, Case::ChangedBeforeSubmit)
                    && checkpoint == ExecutionGateCheckpoint::SubmitWrite
                {
                    Some(replacement)
                } else {
                    Some(original)
                };
                let facts = terminal_gate_facts_sampled(
                    &grants,
                    &registry,
                    &enabled,
                    &alive,
                    &instance,
                    TerminalGateNativeSample {
                        detected: Some(RunningAgent {
                            agent_id: "claude-code".into(),
                            pid: 42,
                        }),
                        before: identity,
                        after: identity,
                    },
                );
                verify_terminal_runtime_facts(&facts, &instance)
            },
            || Ok(()),
            |_| Ok(()),
        );
        let _ = completed.send((result, observed_checkpoints));
    });
    let (result, checkpoints) = rx
        .recv_timeout(Duration::from_secs(7))
        .expect("worker did not settle; no witness");
    worker.join().expect("worker panicked; no witness");
    match case {
        Case::Allowed => {
            assert!(result.is_ok());
            assert_eq!(
                checkpoints,
                vec![
                    ExecutionGateCheckpoint::PaneBound,
                    ExecutionGateCheckpoint::BodyWrite,
                    ExecutionGateCheckpoint::SubmitWrite
                ]
            );
            assert!(
                matches_and_drained(&mut reader, b"x\r"),
                "positive pipe evidence missing"
            );
            assert!(!domain.is_quarantined());
        }
        Case::NoGrant | Case::UnknownIdentity => {
            let error = result.expect_err("deny gate must reject");
            assert_eq!(
                error.code,
                if matches!(case, Case::NoGrant) {
                    "work_write_denied"
                } else {
                    "unknown_instance"
                }
            );
            assert!(!error.after_write);
            assert_eq!(
                checkpoints,
                vec![
                    ExecutionGateCheckpoint::PaneBound,
                    ExecutionGateCheckpoint::BodyWrite
                ]
            );
            assert!(
                matches_and_drained(&mut reader, b""),
                "independent zero witness unavailable"
            );
        }
        Case::ChangedBeforeSubmit => {
            let error = result.expect_err("changed target must reject submit");
            assert_eq!(error.code, "unknown_instance");
            assert!(error.after_write);
            assert!(
                matches_and_drained(&mut reader, b"x"),
                "body-only pipe evidence missing"
            );
            assert!(domain.is_quarantined());
        }
    }
    drop(writer);
}

#[test]
fn coordination_fact_gate_and_independent_pipe_calibration() {
    if crate::test_support::isolated_test("coordination_tauri::g2_pipe_calibration::coordination_fact_gate_and_independent_pipe_calibration") {return;}
    for case in [
        Case::Allowed,
        Case::NoGrant,
        Case::UnknownIdentity,
        Case::ChangedBeforeSubmit,
    ] {
        run_case(case);
    }
}
