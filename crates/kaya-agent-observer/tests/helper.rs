#![cfg(unix)]
use kaya_agent_observer::{
    native,
    transport::{CollectorEndpoint, MAX_STDIN_BYTES},
};
use std::{
    io::Write,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn command(endpoint: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kaya-agent-observer"));
    command
        .args([
            "--agent",
            "codex",
            "--adapter-schema",
            "2",
            "--installation",
            "test-install",
            "--revision",
            "1",
            "--event",
            "Stop",
            "--endpoint",
        ])
        .arg(endpoint)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[test]
fn real_helper_keeps_os_identity_live_until_ack_and_strips_content() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let endpoint = CollectorEndpoint::bind(root.path(), "test-epoch").unwrap();
    let mut child = command(endpoint.descriptor_path()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(br#"{"session_id":"s-1","turn_id":"t-1","prompt":"SECRET-NEVER-CROSS","tool_input":{"key":"SECRET-NEVER-CROSS"}}"#).unwrap();
    let incoming_result = endpoint.accept_until(Instant::now() + Duration::from_secs(5));
    if incoming_result.is_err() {
        let output = child.wait_with_output().unwrap();
        panic!(
            "helper connection failed: status={:?}, stdout_bytes={}, stderr_bytes={}",
            output.status.code(),
            output.stdout.len(),
            output.stderr.len()
        );
    }
    let mut incoming = incoming_result.unwrap();
    assert_eq!(incoming.peer.identity.pid, child.id());
    // 生产接收窗是 CONNECTION_DEADLINE(100ms)；超时说明客户端在 connect 与 send 之间
    // 被调度/宿主负载卡住，不是 wire 形状问题。保留失败但给出可诊断信息。
    let message = match incoming.receive("test-epoch") {
        Ok(message) => message,
        Err(error) => {
            let output = child.wait_with_output().unwrap();
            panic!(
                "helper did not deliver within the connection budget: {error:?}, status={:?}, stdout_bytes={}, stderr_bytes={}",
                output.status.code(),
                output.stdout.len(),
                output.stderr.len()
            );
        }
    };
    let wire = serde_json::to_value(&message).unwrap();
    assert!(!wire.to_string().contains("SECRET-NEVER-CROSS"));
    // v2 wire 不再携带 Agent 版本；协议号固定。
    assert_eq!(wire["schema_version"], 2);
    assert_eq!(wire["adapter_schema"], 2);
    assert_eq!(wire["contract_revision"], 1);
    assert!(wire.get("agent_version").is_none());
    assert_eq!(wire["event"]["kind"], "stop_candidate");
    assert!(wire.get("rejection").is_none() || wire["rejection"].is_null());
    let chain = native::sample_ancestors(incoming.peer.identity).unwrap();
    assert!(chain.iter().any(|p| p.identity.pid == std::process::id()));
    assert!(child.try_wait().unwrap().is_none());
    incoming.ack(true).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert!(native::sample_ancestors(incoming.peer.identity).is_none());
}

#[test]
fn structural_failure_sends_only_a_fixed_rejection_and_strips_content() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let endpoint = CollectorEndpoint::bind(root.path(), "test-epoch").unwrap();
    let mut child = command(endpoint.descriptor_path()).spawn().unwrap();
    // 结构非法（session_id 不是字符串）且正文含 SECRET：只允许固定拒绝短码过线。
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"session_id":123,"turn_id":"t-1","prompt":"SECRET-NEVER-CROSS","tool_input":{"key":"SECRET-NEVER-CROSS"}}"#,
        )
        .unwrap();
    let mut incoming = endpoint
        .accept_until(Instant::now() + Duration::from_secs(5))
        .unwrap();
    assert_eq!(incoming.peer.identity.pid, child.id());
    let message = incoming.receive("test-epoch").unwrap();
    let wire = serde_json::to_value(&message).unwrap();
    assert_eq!(wire["rejection"], "normalize_rejected");
    assert!(wire.get("event").is_none() || wire["event"].is_null());
    assert!(!wire.to_string().contains("SECRET-NEVER-CROSS"));
    // Collector 只计数并回 ACK；helper 仍静默退出。
    incoming.ack(false).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
}

#[test]
fn legacy_duplicate_and_downgraded_args_never_connect() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let endpoint = CollectorEndpoint::bind(root.path(), "epoch").unwrap();
    let endpoint_arg = endpoint.descriptor_path().display().to_string();
    let v2 = |event_args: &[&str]| -> Vec<String> {
        let mut args = [
            "--agent",
            "codex",
            "--adapter-schema",
            "2",
            "--installation",
            "test-install",
            "--revision",
            "1",
        ]
        .map(str::to_owned)
        .to_vec();
        args.extend(event_args.iter().map(|arg| arg.to_string()));
        args.push("--endpoint".into());
        args.push(endpoint_arg.clone());
        args
    };
    let cases: Vec<Vec<String>> = vec![
        // `observation_install/configuration.rs::args` 的逐字旧版 argv：
        // 含 --agent-version、无 --adapter-schema，顺序与安装器一致。
        [
            "--agent",
            "codex",
            "--agent-version",
            "0.166.0",
            "--installation",
            "test-install",
            "--revision",
            "1",
            "--endpoint",
            endpoint_arg.as_str(),
            "--event",
            "Stop",
        ]
        .map(str::to_owned)
        .to_vec(),
        // 混合形态：v2 参数里夹带已移除的 --agent-version。
        v2(&["--agent-version", "0.166.0", "--event", "Stop"]),
        // 降级 adapter schema 不是合法的固定 Hook 参数。
        {
            let mut args = v2(&["--event", "Stop"]);
            args[3] = "1".into();
            args
        },
        // 重复参数必须静默拒绝。
        v2(&["--event", "Stop", "--event", "Stop"]),
    ];
    for args in cases {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kaya-agent-observer"))
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"session_id":"s-1","turn_id":"t-1"}"#);
        // 有界完成协议：先证明固定观察窗内没有连接，再以宽松上限等进程退出；
        // 不断言执行速度，避免并行负载下的墙钟 flake。
        let (done, done_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let output = child.wait_with_output().unwrap();
            let _ = done.send(output);
        });
        assert!(
            endpoint
                .accept_until(Instant::now() + Duration::from_millis(400))
                .is_err(),
            "invalid fixed args must never connect: {args:?}"
        );
        let output = match done_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(output) => output,
            Err(_) => panic!("helper did not exit within the bounded wait: {args:?}"),
        };
        waiter.join().unwrap();
        assert!(output.status.success(), "{args:?}");
        assert!(
            output.stdout.is_empty() && output.stderr.is_empty(),
            "{args:?}"
        );
    }
}

#[test]
fn opencode_event_name_mismatch_sends_only_a_fixed_rejection() {
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let endpoint = CollectorEndpoint::bind(root.path(), "test-epoch").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_kaya-agent-observer"))
        .args([
            "--agent",
            "opencode",
            "--adapter-schema",
            "2",
            "--installation",
            "test-install",
            "--revision",
            "1",
            "--event",
            "session.status",
            "--endpoint",
        ])
        .arg(endpoint.descriptor_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // payload 试图把固定 Hook 改写成另一种能力，且正文含 SECRET。
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"type":"session.error","properties":{"message":"SECRET-NEVER-CROSS"}}"#)
        .unwrap();
    let mut incoming = endpoint
        .accept_until(Instant::now() + Duration::from_secs(5))
        .unwrap();
    let message = incoming.receive("test-epoch").unwrap();
    let wire = serde_json::to_value(&message).unwrap();
    assert_eq!(wire["agent_id"], "opencode");
    assert_eq!(wire["rejection"], "normalize_rejected");
    assert!(wire.get("event").is_none() || wire["event"].is_null());
    assert!(!wire.to_string().contains("SECRET-NEVER-CROSS"));
    incoming.ack(false).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
}

#[test]
fn stalled_stdin_and_missing_collector_are_silent_and_bounded() {
    let started = Instant::now();
    let mut child = command(std::path::Path::new("/nonexistent/collector.json"))
        .spawn()
        .unwrap();
    // 保留 pipe 写端不发 EOF；进程级 watchdog 必须仍退出。
    let held_input = child.stdin.take().unwrap();
    let output = child.wait_with_output().unwrap();
    drop(held_input);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(output.status.success());
    assert!(output.stdout.is_empty() && output.stderr.is_empty());

    let mut absent = command(std::path::Path::new("/nonexistent/collector.json"))
        .spawn()
        .unwrap();
    absent.stdin.take().unwrap().write_all(b"{}").unwrap();
    let output = absent.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
}

#[test]
fn oversized_input_is_not_forwarded_or_printed() {
    let mut child = command(std::path::Path::new("/nonexistent/collector.json"))
        .spawn()
        .unwrap();
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(&vec![b'x'; MAX_STDIN_BYTES + 1]);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
}
