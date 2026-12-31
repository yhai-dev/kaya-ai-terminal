use super::{run, serve_started, start, ControlError};
use crate::codex_qualification::gateway_fixture::{
    peer, GatewayFixture, ALIAS, PLACEHOLDER, RESPONSES,
};
use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
use futures::FutureExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::panic::{resume_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use tokio::io::{duplex, AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::time::timeout;

const RUN: &str = "R16.synthetic_1";
const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const STOP: &[u8] = b"{\"op\":\"stop\"}\n";
const DEADLINE: Duration = Duration::from_secs(10);

fn start_frame(run_id: &str, hash: &str, scenario: &str) -> Vec<u8> {
    let frame = json!({
        "op": "start", "run_id": run_id, "artifact_sha256": hash, "scenario": scenario
    });
    format!("{frame}\n").into_bytes()
}

fn synthetic_artifact() -> Result<String, ControlError> {
    Ok(HASH.to_owned())
}

fn assert_error(code: &str, result: Result<(), ControlError>, output: &[u8]) {
    assert_eq!(result.err().map(ControlError::code), Some(code));
    let expected = json!({"status":"error","code":code});
    assert!(
        output == format!("{expected}\n").as_bytes()
            || output == format!("{{\"status\":\"error\",\"code\":\"{code}\"}}\n").as_bytes(),
        "expected only the fixed error frame"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn memory_control_rejects_bad_approval_and_artifact() {
    let valid = start_frame(RUN, HASH, "success");
    for approved in [
        None,
        Some(""),
        Some(".invalid"),
        Some("bad/id"),
        Some("\u{e9}"),
    ] {
        let mut output = Vec::new();
        let result = run(&mut valid.as_slice(), &mut output, approved, || {
            panic!("invalid approval must not read the artifact")
        })
        .await;
        assert_error("fixture_control_identity", result, &output);
    }
    let mut output = Vec::new();
    let wrong = start_frame("r16.synthetic_1", HASH, "success");
    let result = run(&mut wrong.as_slice(), &mut output, Some(RUN), || {
        panic!("run id mismatch must precede artifact reads")
    })
    .await;
    assert_error("fixture_control_identity", result, &output);

    for wrong in [
        "f".repeat(64),
        HASH.to_ascii_uppercase(),
        "short".to_owned(),
    ] {
        let mut output = Vec::new();
        let frame = start_frame(RUN, &wrong, "success");
        let result = run(
            &mut frame.as_slice(),
            &mut output,
            Some(RUN),
            synthetic_artifact,
        )
        .await;
        assert_error("fixture_control_identity", result, &output);
    }
    let mut output = Vec::new();
    let long = "a".repeat(97);
    let result = run(&mut valid.as_slice(), &mut output, Some(&long), || {
        panic!("overlong approval must not read the artifact")
    })
    .await;
    assert_error("fixture_control_identity", result, &output);
}

#[tokio::test(flavor = "current_thread")]
async fn memory_control_rejects_malformed_frames_without_echo() {
    let valid = start_frame(RUN, HASH, "success");
    let object = std::str::from_utf8(&valid).unwrap().trim_end();
    let frame = |extra: &str| format!("{},{extra}}}\n", &object[..object.len() - 1]);
    let url = frame(r#""url":"https://fixture.invalid/forbidden""#);
    let duplicate_run = frame(r#""run_id":"R16.synthetic_1""#);
    let duplicate_op = frame(r#""op":"start""#);
    let unknown_scenario = start_frame(RUN, HASH, "not_approved");
    let wide = [vec![b' '; 512], valid.clone()].concat();
    let crlf = format!("{object}\r\n");
    for input in [
        url.as_bytes(),
        duplicate_run.as_bytes(),
        duplicate_op.as_bytes(),
        unknown_scenario.as_slice(),
        wide.as_slice(),
        &valid[..valid.len() - 1],
        crlf.as_bytes(),
        b"\n",
        b"{\"op\":\"\xff\"}\n",
        b"[]\n",
        b"{\"op\":\"other\"}\n",
        b"{\"op\":\"stop\",\"route\":\"forbidden\"}\n",
    ] {
        let mut output = Vec::new();
        let result = run(&mut &*input, &mut output, Some(RUN), || {
            panic!("malformed frame must not read the artifact")
        })
        .await;
        assert_error("fixture_control_frame", result, &output);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_control_rejects_handshake_eof_and_stop_before_start() {
    for input in [STOP, b""] {
        let mut output = Vec::new();
        let result = run(&mut &*input, &mut output, Some(RUN), || {
            panic!("invalid control sequence must not read the artifact")
        })
        .await;
        assert_error("fixture_control_sequence", result, &output);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_control_rejects_full_unterminated_frame_without_waiting_for_eof() {
    let (mut send, input) = duplex(512);
    send.write_all(&[b' '; 512])
        .await
        .expect("fill control pipe");
    let mut output = Vec::new();
    let result = timeout(
        DEADLINE,
        run(&mut BufReader::new(input), &mut output, Some(RUN), || {
            panic!("unterminated frame must not read the artifact")
        }),
    )
    .await
    .expect("full frame must reject while input is still open");
    drop(send);
    assert_error("fixture_control_frame", result, &output);
}

async fn read_reply(input: &mut (impl AsyncBufRead + Unpin)) -> Option<Value> {
    let mut frame = Vec::new();
    timeout(DEADLINE, input.take(512).read_until(b'\n', &mut frame))
        .await
        .expect("control reply deadline")
        .expect("control reply read");
    if frame.is_empty() {
        return None;
    }
    assert_eq!(frame.last(), Some(&b'\n'), "incomplete control reply");
    Some(serde_json::from_slice(&frame).unwrap_or_else(|_| panic!("non-JSON control reply")))
}

fn ready_endpoint(value: Option<Value>, run_id: &str, hash: &str) -> SocketAddr {
    let value = value.expect("ready frame missing");
    let endpoint = value["endpoint"]
        .as_str()
        .and_then(|addr| addr.parse::<SocketAddr>().ok())
        .expect("ready endpoint missing or invalid");
    assert_eq!(endpoint.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(endpoint.port(), 0);
    assert!(
        value
            == json!({
                "status":"ready", "run_id":run_id, "artifact_sha256":hash, "endpoint":endpoint.to_string()
            }),
        "ready must carry only the approved identity and gateway endpoint"
    );
    endpoint
}

async fn assert_released(address: SocketAddr) {
    assert!(
        TcpListener::bind(address).await.is_ok(),
        "synthetic listener still bound"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn memory_control_accepts_segmented_max_size_start_and_requested_stop() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let run_id = format!("0{}", "A_.-".repeat(24));
    let run_id = &run_id[..96];
    let mut frame = start_frame(run_id, HASH, "success");
    frame.splice(..0, std::iter::repeat_n(b' ', 512 - frame.len()));
    let (mut send, input) = duplex(7);
    let (output, receive) = duplex(7);
    let mut input = BufReader::new(input);
    let mut output = output;
    let mut receive = BufReader::new(receive);
    let (result, control) = tokio::join!(
        run(&mut input, &mut output, Some(run_id), synthetic_artifact),
        AssertUnwindSafe(timeout(DEADLINE, async move {
            send.write_all(&frame[..200])
                .await
                .expect("write first segment");
            tokio::task::yield_now().await;
            send.write_all(&frame[200..])
                .await
                .expect("write final segment");
            let endpoint = ready_endpoint(read_reply(&mut receive).await, run_id, HASH);
            send.write_all(STOP).await.expect("write stop");
            assert!(
                read_reply(&mut receive).await
                    == Some(json!({
                        "status":"stopped", "reason":"requested"
                    }))
            );
            assert_released(endpoint).await;
        }))
        .catch_unwind()
    );
    result.expect("control session failed");
    check_controller(control, "in-process controller deadline");
}

fn check_controller(
    control: std::thread::Result<Result<(), tokio::time::error::Elapsed>>,
    deadline: &str,
) {
    match control {
        Ok(result) => result.expect(deadline),
        Err(panic) => resume_unwind(panic),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_control_drains_after_invalid_running_commands() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let valid = start_frame(RUN, HASH, "success");
    for (next, code) in [
        (valid.as_slice(), "fixture_control_sequence"),
        (&b"{\"op\":\"unknown\"}\n"[..], "fixture_control_frame"),
        (&STOP[..STOP.len() - 1], "fixture_control_frame"),
    ] {
        let wire = [valid.as_slice(), next].concat();
        let mut output = Vec::new();
        let result = run(
            &mut wire.as_slice(),
            &mut output,
            Some(RUN),
            synthetic_artifact,
        )
        .await;
        let mut frames = output.as_slice();
        let endpoint = ready_endpoint(read_reply(&mut frames).await, RUN, HASH);
        assert_error(code, result, frames);
        assert_released(endpoint).await;
    }
}

fn request(marker: &str) -> Value {
    json!({"model":format!("kaya/{ALIAS}"),"input":[peer::message("user",marker)],"stream":true})
}

async fn pending_request(fixture: &GatewayFixture) -> TcpStream {
    timeout(DEADLINE, async {
        let endpoint = fixture.endpoint();
        let mut socket = TcpStream::connect(endpoint).await.expect("connect");
        let body = request(peer::PENDING).to_string();
        let wire = format!(
            "POST {RESPONSES} HTTP/1.1\r\nHost: {endpoint}\r\nx-api-key: {PLACEHOLDER}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(wire.as_bytes()).await.expect("write request");
        while !fixture.seen.waiting_for_headers.load(Relaxed) {
            tokio::task::yield_now().await;
        }
        assert_eq!(fixture.seen.matched.load(Relaxed), 1);
        assert!(
            matches!(socket.try_read(&mut [0]), Err(err) if err.kind() == io::ErrorKind::WouldBlock),
            "response headers arrived before control shutdown"
        );
        socket
    })
    .await
    .expect("peer pending headers deadline")
}

async fn assert_complete_503(socket: TcpStream) {
    let mut bytes = Vec::new();
    timeout(DEADLINE, socket.take(4096).read_to_end(&mut bytes))
        .await
        .expect("downstream EOF deadline")
        .expect("downstream read");
    assert!(bytes.len() < 4096, "downstream exceeded response limit");
    let boundary = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("complete 503 headers");
    let headers = std::str::from_utf8(&bytes[..boundary]).expect("synthetic headers UTF-8");
    assert!(headers.starts_with("HTTP/1.1 503 "));
    let content_length = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length").then(|| {
            value
                .trim()
                .parse::<usize>()
                .expect("synthetic content length")
        })
    });
    assert_eq!(content_length, Some(bytes.len() - boundary - 4));
}

async fn with_pending_fixture(
    test: impl AsyncFnOnce(GatewayFixture, String, TcpStream, [SocketAddr; 2]),
) {
    let frame = start_frame(RUN, HASH, "truncated");
    let (fixture, hash) = start(&mut frame.as_slice(), RUN, synthetic_artifact)
        .await
        .expect("start the truncated fixture");
    let addresses = [fixture.endpoint(), fixture.peer_addr];
    let pending = AssertUnwindSafe(pending_request(&fixture))
        .catch_unwind()
        .await;
    match pending {
        Ok(socket) => test(fixture, hash, socket, addresses).await,
        Err(panic) => {
            fixture.stop().await.expect("drain after setup failure");
            resume_unwind(panic);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_control_eof_drains_pending_request_before_stopped_reply() {
    let _proxy = ProxyRuntimeTestGuard::new();
    with_pending_fixture(async |fixture, hash, socket, addresses| {
        let seen = fixture.seen.clone();
        let (send, input) = duplex(8);
        // stopped 的首字节可见时，写方仍无法写完剩余帧。
        let (mut output, receive) = duplex(1);
        let mut input = BufReader::new(input);
        let (result, control) = tokio::join!(
            serve_started(&mut input, &mut output, fixture, RUN, &hash),
            AssertUnwindSafe(timeout(DEADLINE, async move {
                let mut receive = BufReader::new(receive);
                let endpoint = ready_endpoint(read_reply(&mut receive).await, RUN, HASH);
                assert_eq!(endpoint, addresses[0]);
                assert!(seen.waiting_for_headers.load(Relaxed));
                drop(send);
                assert!(!receive
                    .fill_buf()
                    .await
                    .expect("read stopped prefix")
                    .is_empty());
                assert!(
                    !seen.waiting_for_headers.load(Relaxed),
                    "reply preceded drain"
                );
                for address in addresses {
                    assert_released(address).await;
                }
                assert_complete_503(socket).await;
                assert!(
                    read_reply(&mut receive).await
                        == Some(json!({
                            "status":"stopped", "reason":"control_eof"
                        }))
                );
            }))
            .catch_unwind()
        );
        result.expect("EOF control session failed");
        check_controller(control, "pending-request EOF controller deadline");
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn memory_control_ready_write_failure_still_drains_pending_request() {
    let _proxy = ProxyRuntimeTestGuard::new();
    with_pending_fixture(async |fixture, hash, socket, addresses| {
        let seen = fixture.seen.clone();
        let (mut output, receive) = duplex(1);
        let (send, input) = duplex(1);
        drop(receive);
        let mut input = BufReader::new(input);
        let session = serve_started(&mut input, &mut output, fixture, RUN, &hash);
        tokio::pin!(session);
        let result = timeout(DEADLINE, &mut session).await;
        drop(send);
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                let _ = session.await;
                panic!("failed ready writer must not wait for input");
            }
        };
        assert_eq!(
            result.err().map(ControlError::code),
            Some("fixture_control_io")
        );
        assert!(!seen.waiting_for_headers.load(Relaxed));
        assert_complete_503(socket).await;
        for address in addresses {
            assert_released(address).await;
        }
    })
    .await;
}

fn binary_hash(path: &Path) -> String {
    let mut file = std::fs::File::open(path).expect("open current test executable");
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).expect("hash current test executable");
    format!("{:x}", hasher.finalize())
}

fn private_home() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir().expect("private helper directory")
}

fn spawn_helper(exe: &Path, home: &Path, opt_in: Option<&str>, run_id: &str) -> Child {
    let mut command = Command::new(exe);
    command
        .args([
            "--ignored",
            "--exact",
            "codex_qualification::gateway_fixture::serve_memory_fixture",
            "--test-threads=1",
        ])
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("KAYA_CODEX_P0_MEMORY_RUN_ID", run_id)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(value) = opt_in {
        command.env("KAYA_CODEX_P0_MEMORY_FIXTURE", value);
    }
    command.spawn().expect("spawn current test executable")
}

async fn with_helper(
    exe: &Path,
    home: &Path,
    opt_in: Option<&str>,
    run_id: &str,
    test: impl AsyncFnOnce(&mut Child),
) {
    let mut child = spawn_helper(exe, home, opt_in, run_id);
    let outcome = AssertUnwindSafe(async { timeout(3 * DEADLINE, test(&mut child)).await })
        .catch_unwind()
        .await;
    // controller 丢管后才强制清理；超时或强杀绝不算 graceful。
    drop(child.stdin.take());
    drop(child.stderr.take());
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.start_kill();
        timeout(DEADLINE, child.wait())
            .await
            .expect("reap killed helper deadline")
            .expect("reap killed helper");
    }
    check_controller(outcome, "helper controller deadline");
}

async fn assert_successful_responses(endpoint: SocketAddr) {
    let mut response = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(DEADLINE)
        .build()
        .unwrap_or_else(|_| panic!("build synthetic HTTP client"))
        .post(format!("http://{endpoint}{RESPONSES}"))
        .header("x-api-key", PLACEHOLDER)
        .json(&request(peer::QUESTION))
        .send()
        .await
        .unwrap_or_else(|_| panic!("send synthetic Responses request"));
    assert_eq!(response.status(), 200);
    assert!(response.headers()["content-type"] == "text/event-stream");
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .unwrap_or_else(|_| panic!("read Responses body"))
    {
        assert!(
            chunk.len() <= 16384 - body.len(),
            "oversized Responses body"
        );
        body.extend_from_slice(&chunk);
    }
    let body = std::str::from_utf8(&body)
        .expect("synthetic SSE UTF-8")
        .replace("\r\n", "\n");
    let mut completed = 0;
    let mut last_completed = false;
    for frame in body.split_inclusive("\n\n") {
        assert!(frame.ends_with("\n\n"), "incomplete SSE event");
        let event = frame
            .lines()
            .find_map(|line| line.strip_prefix("event:"))
            .map(str::trim);
        let data = frame
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .collect::<Vec<_>>()
            .join("\n");
        let value: Value =
            serde_json::from_str(&data).unwrap_or_else(|_| panic!("invalid SSE data"));
        assert!(event.is_some() && event == value["type"].as_str());
        assert_ne!(event, Some("response.failed"));
        last_completed = event == Some("response.completed");
        if last_completed {
            assert!(value["response"]["status"] == "completed");
            completed += 1;
        }
    }
    assert!(
        last_completed && completed == 1,
        "missing unique final Responses completion"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn memory_helper_stops_on_control_eof() {
    let _proxy = ProxyRuntimeTestGuard::new();
    let exe = std::env::current_exe().expect("current test executable");
    let hash = binary_hash(&exe);
    let home = private_home();
    with_helper(&exe, home.path(), Some("1"), RUN, async |child| {
        let mut input = child.stdin.take().expect("private helper stdin");
        let mut output = BufReader::new(child.stderr.take().expect("private helper stderr"));
        timeout(
            DEADLINE,
            input.write_all(&start_frame(RUN, &hash, "success")),
        )
        .await
        .expect("start write deadline")
        .expect("write start");
        let endpoint = ready_endpoint(read_reply(&mut output).await, RUN, &hash);
        assert_successful_responses(endpoint).await;
        drop(input);
        assert!(
            read_reply(&mut output).await
                == Some(json!({
                    "status":"stopped", "reason":"control_eof"
                }))
        );
        assert!(
            read_reply(&mut output).await.is_none(),
            "unexpected trailing control output"
        );
        assert!(
            timeout(DEADLINE, child.wait())
                .await
                .expect("exit deadline")
                .expect("reap helper")
                .success(),
            "helper did not exit successfully after acknowledged drain"
        );
        assert_released(endpoint).await;
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn memory_helper_requires_opt_in_and_exits_failed_for_explicit_refusal() {
    let exe = std::env::current_exe().expect("current test executable");
    let home = private_home();
    for opt_in in [None, Some("0"), Some("1")] {
        with_helper(&exe, home.path(), opt_in, ".invalid", async |child| {
            let mut output = BufReader::new(child.stderr.take().expect("private helper stderr"));
            let enabled = opt_in == Some("1");
            if enabled {
                assert!(
                    read_reply(&mut output).await
                        == Some(json!({
                            "status":"error", "code":"fixture_control_identity"
                        }))
                );
            }
            assert!(
                read_reply(&mut output).await.is_none(),
                "unexpected control output"
            );
            let exit = timeout(DEADLINE, child.wait())
                .await
                .expect("exit deadline")
                .expect("reap helper");
            assert_eq!(exit.success(), !enabled);
        })
        .await;
    }
}

/// #37(c)：`memory_control::serve_started` 在挂起连接在途时被中途取消，不经 `stop()`
/// 也必须由 `GatewayFixture` 的 `FixtureCleanupOwner::drop` 强关连接、归零并释放端口。
#[tokio::test(flavor = "current_thread")]
async fn memory_control_cancelled_mid_run_cleans_up_pending_connection_and_ports() {
    let _proxy = ProxyRuntimeTestGuard::new();
    with_pending_fixture(async |fixture, hash, socket, addresses| {
        let front_active = fixture.front_door_active_counter_for_test();
        let peer_active = fixture.peer_active_counter_for_test();
        let seen = fixture.seen.clone();
        assert!(
            front_active.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "expected an active front-door connection before cancellation"
        );
        assert!(
            peer_active.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "expected an active peer connection before cancellation"
        );

        let (_send, input) = duplex(8);
        let (mut output, receive) = duplex(512);
        let mut input = BufReader::new(input);
        let mut receive = BufReader::new(receive);

        // 读到 Ready 后直接离开作用域取消 serve_started Future（不发 stop、不断开控制管）。
        {
            let serve = serve_started(&mut input, &mut output, fixture, RUN, &hash);
            tokio::pin!(serve);
            let endpoint = tokio::select! {
                result = &mut serve => {
                    panic!("serve_started unexpectedly finished before cancellation: {result:?}");
                }
                reply = read_reply(&mut receive) => {
                    ready_endpoint(reply, RUN, HASH)
                }
            };
            assert_eq!(endpoint, addresses[0]);
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline
            && (front_active.load(std::sync::atomic::Ordering::SeqCst) != 0
                || peer_active.load(std::sync::atomic::Ordering::SeqCst) != 0
                || seen.waiting_for_headers.load(Relaxed))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            front_active.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "front-door active connections must drop to 0 after serve_started cancellation"
        );
        assert_eq!(
            peer_active.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "peer active connections must drop to 0 after serve_started cancellation"
        );
        assert!(
            !seen.waiting_for_headers.load(Relaxed),
            "pending peer handler must exit after serve_started cancellation"
        );

        let mut buf = Vec::new();
        let read = timeout(
            Duration::from_secs(2),
            socket.take(4096).read_to_end(&mut buf),
        )
        .await;
        assert!(
            read.is_ok(),
            "pending downstream socket must close after serve_started cancellation"
        );

        for address in addresses {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if TcpListener::bind(address).await.is_ok() {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "listener {address} was not released after serve_started cancellation"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await;
}
