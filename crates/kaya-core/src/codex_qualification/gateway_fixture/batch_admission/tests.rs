use super::control::{
    read_frame, write_frame, Command, Counts, MemoryShape, Probe, Reply, Settlement,
    SettlementStatus, OPT_IN,
};
use super::{Approval, BatchStart, ClaimError, Profile, Wire};
use crate::codex_qualification::gateway_fixture::{
    peer, MemoryVersion, UpstreamScenario, MODEL, OTHER_PLACEHOLDER, PLACEHOLDER, RESPONSES,
};
use crate::gateway::{
    pipeline::Protocol,
    qualification_budget::{
        AttemptTotals, QualificationBudget, Rejection, SettlementOutcome, TurnKey, TurnProof,
        TurnRejection, TurnRouteBinding, TURN_HEADER,
    },
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder};
use std::num::NonZeroU16;
use std::os::unix::{
    fs::{symlink, DirBuilderExt, MetadataExt, PermissionsExt},
    process::ExitStatusExt,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, ExitStatus, Stdio};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::pipe::{Receiver, Sender};
use tokio::net::TcpStream;

const CHILD_TEST: &str =
    "codex_qualification::gateway_fixture::batch_admission::tests::batch_fixture_child";
const STAMP: &[u8] = b"KAYA-CODEX-P0-STARTED-v1\n";
// 卡住请求体的外层看门狗：只证明控制管在有界窗口内收尾，不替代内层停机窗口。
const STUCK_WATCHDOG: Duration = Duration::from_secs(40);

#[tokio::test(flavor = "current_thread")]
#[ignore]
async fn batch_fixture_child() -> Result<(), &'static str> {
    super::control::serve_stdio().await
}

fn private_dir(path: &Path) {
    DirBuilder::new().mode(0o700).create(path).unwrap();
}

struct Controller {
    _root: tempfile::TempDir,
    root: PathBuf,
}

impl Controller {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let canonical = fs::canonicalize(root.path()).unwrap();
        Self {
            _root: root,
            root: canonical,
        }
    }

    fn provision(&self, run_id: &str) -> Approval {
        let directory = self.root.join("approved");
        // 同一 controller 可签发多个 run_id；批准目录仍是同一个 0700 目录。
        if !directory.exists() {
            private_dir(&directory);
        }
        let identity = fs::symlink_metadata(&directory).unwrap();
        Approval {
            directory,
            dev: identity.dev(),
            ino: identity.ino(),
            run_id: run_id.into(),
            wire: Wire::Native,
            requests: 1,
        }
    }

    async fn arm(&self, approval: &Approval, probe: Probe) -> Process {
        let mut child = Process::spawn(&self.root, true);
        child
            .send(Command::Approve {
                approval: approval.clone(),
                probe,
            })
            .await;
        assert_eq!(child.recv().await, Some(Reply::Armed));
        child
    }

    /// 显式 opt-in 的 Memory Phase 1 批次；旧批准形状不变。
    ///
    /// `scope_root` 是本批唯一可信的 scope home：由控制管绑定、经 claim 校验
    /// 后传给合成 peer；peer 绝不再从待检正文自声明推导 scope 根。
    async fn arm_memory(
        &self,
        approval: &Approval,
        logical_turns: usize,
        version: MemoryVersion,
        shape: MemoryShape,
        scope_root: &Path,
    ) -> Process {
        let mut child = Process::spawn(&self.root, true);
        child
            .send(Command::ApproveMemory {
                approval: approval.clone(),
                logical_turns,
                version,
                shape,
                scope_root: scope_root.to_path_buf(),
            })
            .await;
        assert_eq!(child.recv().await, Some(Reply::Armed));
        child
    }

    async fn arm_turns(&self, approval: &Approval, logical_turns: usize) -> Process {
        let mut child = Process::spawn(&self.root, true);
        child
            .send(Command::ApproveTurns {
                approval: approval.clone(),
                logical_turns,
            })
            .await;
        assert_eq!(child.recv().await, Some(Reply::Armed));
        child
    }
}

struct Reap(Option<Child>);

impl Drop for Reap {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            // 即使父用例 panic 或取消，也不把回收委托给已退出的 runtime。
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct Process {
    child: Reap,
    input: Option<Sender>,
    output: BufReader<Receiver>,
    _isolation: tempfile::TempDir,
}

impl Process {
    fn spawn(root: &Path, opt_in: bool) -> Self {
        let isolation = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(root)
            .unwrap();
        let [home, tmp, cwd] = ["home", "tmp", "cwd"].map(|name| {
            let path = isolation.path().join(name);
            private_dir(&path);
            path
        });
        let mut cmd = ProcessCommand::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", CHILD_TEST, "--ignored"])
            .env_clear()
            .env("HOME", home)
            .env("TMPDIR", tmp)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if opt_in {
            cmd.env(OPT_IN, "1");
        }
        let mut child = Reap(Some(cmd.spawn().expect("spawn fixed synthetic test")));
        let process = child.0.as_mut().unwrap();
        let input = Sender::from_owned_fd(process.stdin.take().unwrap().into()).unwrap();
        let output = Receiver::from_owned_fd(process.stderr.take().unwrap().into()).unwrap();
        Self {
            child,
            input: Some(input),
            output: BufReader::new(output),
            _isolation: isolation,
        }
    }

    async fn send(&mut self, command: Command) {
        write_frame(self.input.as_mut().unwrap(), &command)
            .await
            .unwrap();
    }

    async fn recv(&mut self) -> Option<Reply> {
        read_frame(&mut self.output).await.unwrap()
    }

    /// 不把控制管的有界读失败当 panic；停机回归要保留原始超时短码。
    async fn try_recv(&mut self) -> Result<Option<Reply>, &'static str> {
        read_frame(&mut self.output).await
    }

    async fn go(&mut self) {
        self.send(Command::Go {}).await;
    }

    async fn ready(&mut self) -> NonZeroU16 {
        match self.recv().await {
            Some(Reply::Ready { port }) => port,
            _ => panic!("expected a synthetic batch endpoint"),
        }
    }

    async fn inspect(&mut self) -> Counts {
        self.send(Command::Counts {}).await;
        match self.recv().await {
            Some(Reply::Counts { counts }) => counts,
            _ => panic!("expected the single synthetic counts frame"),
        }
    }

    async fn begin_turn(&mut self, thread: u64, turn: u64) -> (usize, TurnProof) {
        self.send(Command::BeginTurn { thread, turn }).await;
        match self.recv().await {
            Some(Reply::TurnGranted { ordinal, proof }) => (ordinal, proof),
            Some(Reply::TurnRejected { code }) => panic!(
                "expected a granted synthetic turn for thread {thread}, got rejection {code:?}"
            ),
            other => panic!("expected a granted synthetic turn, got {other:?}"),
        }
    }

    async fn finish_turn(&mut self, ordinal: usize) {
        self.send(Command::FinishTurn { ordinal }).await;
        assert_eq!(self.recv().await, Some(Reply::TurnFinished { ordinal }));
    }

    async fn reject_turn(&mut self, command: Command, code: TurnRejection) {
        self.send(command).await;
        assert_eq!(self.recv().await, Some(Reply::TurnRejected { code }));
    }

    async fn assert_eof_and_reap(&mut self) -> ExitStatus {
        assert_eq!(
            self.recv().await,
            None,
            "unexpected extra frame or endpoint"
        );
        let child = self.child.0.as_mut().unwrap();
        let status = tokio::time::timeout(Duration::from_secs(5), async {
            let mut ticks = tokio::time::interval(Duration::from_millis(5));
            loop {
                let _ = ticks.tick().await;
                if let Some(status) = child.try_wait().unwrap() {
                    return status;
                }
            }
        })
        .await
        .expect("synthetic child did not exit after closing the control pipe");
        self.child.0.take();
        status
    }

    async fn stopped(mut self) {
        self.send(Command::Stop {}).await;
        assert_eq!(self.recv().await, Some(Reply::Stopped));
        assert!(self.assert_eof_and_reap().await.success());
    }

    async fn rejected(mut self, reason: ClaimError) {
        assert_eq!(
            self.recv().await,
            Some(Reply::Rejected {
                reason,
                received: 0
            })
        );
        assert!(self.assert_eof_and_reap().await.success());
    }

    async fn killed(mut self) {
        self.child.0.as_mut().unwrap().kill().unwrap();
        assert_eq!(
            self.assert_eof_and_reap().await.signal(),
            Some(libc::SIGKILL)
        );
    }
}

fn receipt(approval: &Approval) -> PathBuf {
    let basename = format!("{:x}.started", Sha256::digest(approval.run_id.as_bytes()));
    approval.directory.join(basename)
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    dev: u64,
    ino: u64,
    mode: u32,
    links: u64,
    len: u64,
    times: [i64; 4],
}

fn entry(path: &Path) -> Option<Entry> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => panic!("cannot inspect synthetic receipt"),
    };
    Some(Entry {
        dev: meta.dev(),
        ino: meta.ino(),
        mode: meta.mode(),
        links: meta.nlink(),
        len: meta.len(),
        times: [
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        ],
    })
}

fn assert_stamp(path: &Path, before_send: Option<Entry>) {
    let meta = before_send.expect("ready must already have a receipt");
    assert_eq!(meta.mode, u32::from(libc::S_IFREG) | 0o600);
    assert_eq!(meta.links, 1);
    assert_eq!(meta.len, STAMP.len() as u64);
    assert!(
        entry(path).as_ref() == Some(&meta),
        "receipt changed after ready"
    );
    assert!(fs::read(path).unwrap() == STAMP, "wrong synthetic stamp");
}

fn assert_empty(path: &Path) {
    assert_eq!(fs::read_dir(path).unwrap().count(), 0);
}

async fn request(port: NonZeroU16, status: u16) -> Option<[u64; 3]> {
    let (actual, usage) = observed_request(port, &[]).await;
    assert_eq!(actual, status);
    usage
}

async fn observed_request(
    port: NonZeroU16,
    turn_headers: &[HeaderValue],
) -> (u16, Option<[u64; 3]>) {
    observed_request_with_output_cap(port, turn_headers, Some(7)).await
}

async fn observed_request_without_output_cap(
    port: NonZeroU16,
    turn_headers: &[HeaderValue],
) -> (u16, Option<[u64; 3]>) {
    observed_request_with_output_cap(port, turn_headers, None).await
}

async fn observed_request_with_output_cap(
    port: NonZeroU16,
    turn_headers: &[HeaderValue],
    output_cap: Option<u64>,
) -> (u16, Option<[u64; 3]>) {
    let mut headers = HeaderMap::new();
    for value in turn_headers {
        headers.append(TURN_HEADER, value.clone());
    }
    let response = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
        .post(format!("http://127.0.0.1:{port}{RESPONSES}"))
        .headers(headers)
        .header("x-api-key", PLACEHOLDER)
        .json(&{
            let mut body = json!({
                "model": "kaya/qualification-fixture", "stream": true,
                "input": [{"type": "message", "role": "user", "content": peer::QUESTION}]
            });
            if let Some(cap) = output_cap {
                body["max_output_tokens"] = json!(cap);
            }
            body
        })
        .send()
        .await
        .unwrap_or_else(|_| panic!("synthetic request failed"));
    let status = response.status().as_u16();
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .unwrap_or_else(|_| panic!("synthetic response did not reach HTTP EOF"))
    {
        assert!(chunk.len() <= 8192 - bytes.len());
        bytes.extend_from_slice(&chunk);
    }
    let error_code = match status {
        200 => None,
        403 => Some("kaya_gateway_qualification_turn_required"),
        429 => Some("kaya_gateway_qualification_budget_exhausted"),
        502 => Some("kaya_gateway_qualification_budget_unmetered"),
        _ => panic!("unexpected synthetic HTTP status: {status}"),
    };
    if let Some(code) = error_code {
        let error: Value = serde_json::from_slice(&bytes).expect("expected a fixed error envelope");
        assert!(
            error
                == json!({"error": {
                    "type": code, "message": "qualification model request was not forwarded"
                }}),
            "unexpected fixed error envelope"
        );
        return (status, None);
    }
    let stream = std::str::from_utf8(&bytes).unwrap().replace("\r\n", "\n");
    assert!(stream.ends_with("\n\n"), "synthetic terminal never closed");
    let mut terminal = None;
    let mut delta = false;
    for frame in stream.split_terminator("\n\n") {
        let data = frame
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() {
            continue;
        }
        let event: Value = serde_json::from_str(&data).unwrap();
        assert!(terminal.is_none(), "event after synthetic terminal");
        assert!(event["type"] != "response.failed");
        if event["type"] == "response.completed" {
            assert!(event["response"]["status"] == "completed");
            terminal = Some(event);
        } else if event["type"] == "response.output_text.delta" {
            delta |= event["delta"] == peer::DELTA;
        }
    }
    assert!(delta, "synthetic peer did not send its delta");
    let terminal = terminal.expect("missing single successful terminal");
    let usage = &terminal["response"]["usage"];
    (
        status,
        usage.as_object().map(|_| {
            [
                usage["input_tokens"].as_u64().unwrap(),
                usage["output_tokens"].as_u64().unwrap(),
                usage["total_tokens"].as_u64().unwrap(),
            ]
        }),
    )
}

fn assert_settled(counts: Counts, uses: &[Option<[u64; 3]>]) {
    assert_attempts(&counts, uses);
    assert_eq!(counts.logical_turns, None);
    assert!(counts
        .settlements
        .iter()
        .all(|row| row.turn_sequence.is_none()));
    let wire = serde_json::to_value(counts).unwrap();
    assert!(wire.get("logical_turns").is_none());
    assert!(wire["settlements"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row.get("turn_sequence").is_none()));
}

fn assert_attempts(counts: &Counts, uses: &[Option<[u64; 3]>]) {
    assert_eq!((counts.received, counts.matched), (uses.len(), uses.len()));
    assert_eq!(counts.settlements.len(), uses.len());
    let mut totals = [0; 4];
    for (offset, usage) in uses.iter().enumerate() {
        let input = counts.peer_bytes[offset] as u64;
        assert!((1..=8192).contains(&input), "missing peer byte observation");
        assert_eq!(*usage, Some([input, 2, input + 2]));
        let reserved = [1, input, 7, 2 * input + 21];
        let Settlement {
            sequence,
            reserved: actual,
            measured,
            ..
        } = counts.settlements[offset];
        assert_eq!(sequence, offset + 1);
        assert_eq!(actual, reserved);
        assert_eq!(measured, Some([1, input, 2, 2 * input + 6]));
        for (total, value) in totals.iter_mut().zip(reserved) {
            *total += value;
        }
    }
    assert_eq!(
        counts.totals, totals,
        "a measurement must not refund reservations"
    );
    assert!(counts.peer_bytes[uses.len()..]
        .iter()
        .all(|bytes| *bytes == 0));
}

#[tokio::test(flavor = "current_thread")]
async fn turn_r40_missing_proof_cannot_reach_the_real_peer() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MissingTurn")
    };
    let mut child = controller.arm_turns(&approval, 1).await;
    child.go().await;
    let port = child.ready().await;
    let stamp = entry(&receipt(&approval));
    let (status, usage) = observed_request(port, &[]).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_stamp(&receipt(&approval), stamp);
    if status == 200 {
        // 真 RED：先确认真实接包、流终止与 R38 实结，再报缺票错误。
        assert_attempts(&counts, &[usage]);
    }
    assert_eq!(
        status,
        403,
        "missing proof reached the real peer: measured attempts={}",
        counts.settlements.len()
    );
    assert_attempts(&counts, &[]);
    assert_eq!(counts.logical_turns, Some(0));
}

#[tokio::test(flavor = "current_thread")]
async fn turn_r40_missing_output_cap_stays_unmetered_without_debit() {
    let controller = Controller::new();
    let approval = controller.provision("OrdinaryMissingCap");
    let mut child = controller.arm_turns(&approval, 1).await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    assert_eq!(
        observed_request_without_output_cap(port, &[proof.header_value()]).await,
        (502, None)
    );
    let counts = child.inspect().await;
    assert_attempts(&counts, &[]);
    assert_eq!(counts.logical_turns, Some(1));
    child.stopped().await;
}

#[tokio::test(flavor = "current_thread")]
async fn turn_r40_closed_proof_cannot_redirect_to_a_new_active_turn() {
    let controller = Controller::new();
    let approval = Approval {
        wire: Wire::Chat,
        requests: 2,
        ..controller.provision("StaleTurn")
    };
    let mut child = controller.arm_turns(&approval, 2).await;
    child.go().await;
    let port = child.ready().await;
    let (first, old) = child.begin_turn(10, 1).await;
    assert_eq!(first, 1);
    let (status, usage_first) = observed_request(port, &[old.header_value()]).await;
    assert_eq!(status, 200);
    child.finish_turn(first).await;
    let (second, current) = child.begin_turn(10, 2).await;
    assert_eq!(second, 2);
    assert!(current != old, "two grants shared one proof");

    let (stale_status, stale_usage) = observed_request(port, &[old.header_value()]).await;
    let after_stale = child.inspect().await;
    if stale_status == 200 {
        assert_attempts(&after_stale, &[usage_first, stale_usage]);
        child.stopped().await;
        assert_eq!(
            stale_status, 403,
            "closed proof yielded a second measured peer send with a different turn active"
        );
        return;
    }
    assert_eq!(stale_status, 403);
    assert_attempts(&after_stale, &[usage_first]);
    let (status, usage_second) = observed_request(port, &[current.header_value()]).await;
    assert_eq!(status, 200);
    let counts = child.inspect().await;
    assert_attempts(&counts, &[usage_first, usage_second]);
    assert_eq!(counts.logical_turns, Some(2));
    assert_eq!(counts.settlements[0].turn_sequence, Some(1));
    assert_eq!(counts.settlements[1].turn_sequence, Some(2));
    child.stopped().await;
}

#[tokio::test(flavor = "current_thread")]
async fn turn_r40_one_logical_grant_owns_two_measured_sends_on_either_wire() {
    for wire in [Wire::Native, Wire::Chat] {
        let controller = Controller::new();
        let approval = Approval {
            requests: 2,
            wire,
            ..controller.provision("OneTurn")
        };
        let mut child = controller.arm_turns(&approval, 1).await;
        child.go().await;
        let port = child.ready().await;
        let (ordinal, proof) = child.begin_turn(1, 1).await;
        assert_eq!(ordinal, 1);
        child
            .reject_turn(
                Command::BeginTurn { thread: 2, turn: 1 },
                TurnRejection::Limit,
            )
            .await;
        child
            .reject_turn(Command::FinishTurn { ordinal: 2 }, TurnRejection::Ticket)
            .await;

        let known = proof.header_value();
        let unknown = HeaderValue::from_static("00000000000000000000000000000000");
        let mut combined = HeaderValue::from_str(&format!(
            "{},{}",
            known.to_str().unwrap(),
            unknown.to_str().unwrap()
        ))
        .expect("synthetic combined header");
        combined.set_sensitive(true);
        for headers in [
            vec![],
            vec![unknown],
            vec![known.clone(), known.clone()],
            vec![combined],
            vec![HeaderValue::from_static("")],
            vec![HeaderValue::from_static("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")],
        ] {
            assert_eq!(observed_request(port, &headers).await, (403, None));
        }
        let before = child.inspect().await;
        assert_eq!(before.logical_turns, Some(1));
        assert_attempts(&before, &[]);

        let mut uses = Vec::new();
        for _ in 0..2 {
            let (status, usage) = observed_request(port, std::slice::from_ref(&known)).await;
            assert_eq!(status, 200);
            uses.push(usage);
        }
        assert_eq!(
            observed_request(port, std::slice::from_ref(&known)).await,
            (429, None)
        );
        child.finish_turn(ordinal).await;
        let counts = child.inspect().await;
        assert_attempts(&counts, &uses);
        assert_eq!(counts.logical_turns, Some(1));
        assert!(counts
            .settlements
            .iter()
            .all(|row| row.turn_sequence == Some(1)));
        child.stopped().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn turn_r40_approval_modes_share_the_unchanged_r39_receipt() {
    let controller = Controller::new();
    let approval = controller.provision("TurnApproval");
    for limit in [0, 13] {
        let mut child = controller.arm_turns(&approval, limit).await;
        child.go().await;
        child.rejected(ClaimError::Identity).await;
        assert_empty(&approval.directory);
    }
    let mut child = controller.arm_turns(&approval, 1).await;
    child.go().await;
    child.ready().await;
    let path = receipt(&approval);
    let stamp = entry(&path);
    child.begin_turn(1, 1).await;
    // 活票时的 EOF 与显式 Stop 走同一真实 drain。
    drop(child.input.take());
    assert_eq!(child.recv().await, Some(Reply::Stopped));
    assert!(child.assert_eof_and_reap().await.success());

    let mut retry = controller.arm_turns(&approval, 12).await;
    retry.go().await;
    retry.rejected(ClaimError::Occupied).await;
    let mut legacy = controller.arm(&approval, Probe::None).await;
    legacy.go().await;
    legacy.rejected(ClaimError::Occupied).await;
    assert_stamp(&path, stamp);
}

#[tokio::test(flavor = "current_thread")]
async fn turn_r40_control_frame_budget_drains_without_processing_more_commands() {
    let controller = Controller::new();
    let approval = controller.provision("TurnFrames");
    let mut child = controller.arm_turns(&approval, 2).await;
    child.go().await;
    child.ready().await;
    child.begin_turn(1, 1).await;
    child
        .reject_turn(
            Command::BeginTurn { thread: 1, turn: 2 },
            TurnRejection::Conflict,
        )
        .await;
    for _ in 0..62 {
        let counts = child.inspect().await;
        assert_eq!(counts.logical_turns, Some(1));
        assert_attempts(&counts, &[]);
    }
    assert_eq!(child.assert_eof_and_reap().await.code(), Some(101));
}

#[tokio::test(flavor = "current_thread")]
async fn duplicate_armed_contenders_have_one_ready_and_one_peer_send() {
    let controller = Controller::new();
    let approval = controller.provision("Race.One_01");
    let path = receipt(&approval);
    let mut a = controller.arm(&approval, Probe::None).await;
    let mut b = controller.arm(&approval, Probe::None).await;
    assert_ne!(
        a.child.0.as_ref().unwrap().id(),
        b.child.0.as_ref().unwrap().id()
    );
    assert_empty(&approval.directory);
    a.go().await;
    b.go().await;
    let mut starts = Vec::new();
    let mut refusals = 0;
    for mut child in [a, b] {
        match child.recv().await {
            Some(Reply::Ready { port }) => {
                let before_send = entry(&path);
                let usage = request(port, 200).await;
                request(port, 429).await;
                let counts = child.inspect().await;
                assert_eq!((counts.received, counts.matched), (1, 1));
                child.stopped().await;
                starts.push((before_send, usage, counts));
            }
            Some(Reply::Rejected {
                reason: ClaimError::Occupied,
                received: 0,
            }) => {
                assert!(child.assert_eof_and_reap().await.success());
                refusals += 1;
            }
            _ => panic!("unexpected result from an armed contender"),
        }
    }
    // RED 必须先证明两个老夹具均实际发送，再因没有独占准入而失败。
    assert_eq!(
        starts.len(),
        1,
        "independent armed contenders each counted a real peer send when admitted"
    );
    assert_eq!(refusals, 1);
    let (before_send, usage, counts) = starts.pop().unwrap();
    assert_stamp(&path, before_send);
    assert_settled(counts, &[usage]);
    assert_eq!(fs::read_dir(&approval.directory).unwrap().count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn duplicate_after_normal_drain_cannot_reopen() {
    let controller = Controller::new();
    let approval = controller.provision("Drained");
    let path = receipt(&approval);
    let mut first = controller.arm(&approval, Probe::None).await;
    first.go().await;
    let port = first.ready().await;
    let before_send = entry(&path);
    let usage = request(port, 200).await;
    let counts = first.inspect().await;
    assert_eq!((counts.received, counts.matched), (1, 1));
    first.stopped().await;

    let mut retry = controller.arm(&approval, Probe::None).await;
    retry.go().await;
    match retry.recv().await {
        Some(Reply::Ready { port }) => {
            request(port, 200).await;
            let counts = retry.inspect().await;
            assert_eq!((counts.received, counts.matched), (1, 1));
            retry.stopped().await;
            panic!("drained batch reopened in a fresh process and reached the peer again");
        }
        Some(Reply::Rejected {
            reason: ClaimError::Occupied,
            received: 0,
        }) => {
            assert!(retry.assert_eof_and_reap().await.success());
        }
        _ => panic!("unexpected restart outcome"),
    }
    assert_stamp(&path, before_send);
    assert_settled(counts, &[usage]);
    assert_eq!(fs::read_dir(&approval.directory).unwrap().count(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn sigkill_after_send_burns_the_run_across_wire_and_profile() {
    let controller = Controller::new();
    let approval = controller.provision("Killed");
    let path = receipt(&approval);
    let mut first = controller.arm(&approval, Probe::None).await;
    first.go().await;
    let port = first.ready().await;
    let before_send = entry(&path);
    let usage = request(port, 200).await;
    assert_settled(first.inspect().await, &[usage]);
    first.killed().await;
    for (wire, requests) in [
        (Wire::Native, 1),
        (Wire::Native, 2),
        (Wire::Chat, 1),
        (Wire::Chat, 2),
    ] {
        let variant = Approval {
            wire,
            requests,
            ..approval.clone()
        };
        let mut retry = controller.arm(&variant, Probe::None).await;
        retry.go().await;
        retry.rejected(ClaimError::Occupied).await;
    }
    assert_stamp(&path, before_send);
    assert_eq!(fs::read_dir(&approval.directory).unwrap().count(), 1);

    // 仅大小写不同的批准仍是不同 run；没有归一化或单目录单批次的兜底。
    let distinct = Approval {
        run_id: "killed".into(),
        wire: Wire::Chat,
        requests: 2,
        ..approval
    };
    let mut other = controller.arm(&distinct, Probe::None).await;
    other.go().await;
    let port = other.ready().await;
    let other_path = receipt(&distinct);
    let other_before_send = entry(&other_path);
    let first = request(port, 200).await;
    let second = request(port, 200).await;
    request(port, 429).await;
    assert_settled(other.inspect().await, &[first, second]);
    other.stopped().await;
    assert_stamp(&other_path, other_before_send);
    assert_eq!(fs::read_dir(&distinct.directory).unwrap().count(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn partial_receipt_survives_sigkill_and_control_failure() {
    let controller = Controller::new();
    let first = controller.provision("Partial-Kill");
    for (approval, kill) in [
        (first.clone(), true),
        (
            Approval {
                run_id: "Partial-Stop".into(),
                ..first
            },
            false,
        ),
    ] {
        let path = receipt(&approval);
        let mut child = controller.arm(&approval, Probe::PauseBeforeWrite).await;
        child.go().await;
        assert_eq!(child.recv().await, Some(Reply::Partial));
        let partial = entry(&path).expect("exclusive creation precedes partial");
        assert_eq!(partial.mode, u32::from(libc::S_IFREG) | 0o600);
        assert_eq!(partial.len, 0);
        if kill {
            child.killed().await;
        } else {
            child.send(Command::Stop {}).await;
            child.rejected(ClaimError::Io).await;
        }
        let mut retry = controller.arm(&approval, Probe::None).await;
        retry.go().await;
        retry.rejected(ClaimError::Occupied).await;
        assert_eq!(entry(&path), Some(partial));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn any_existing_entry_is_occupied_without_following_or_mutating_it() {
    let controller = Controller::new();
    let first = controller.provision("Occupied-File");
    let sentinel = controller.root.join("sentinel");
    fs::write(&sentinel, b"outside approval directory").unwrap();
    let sentinel_before = entry(&sentinel);
    for (approval, kind) in [
        (first.clone(), 0),
        (
            Approval {
                run_id: "Occupied-Directory".into(),
                ..first.clone()
            },
            1,
        ),
        (
            Approval {
                run_id: "Occupied-Link".into(),
                ..first
            },
            2,
        ),
    ] {
        let path = receipt(&approval);
        match kind {
            0 => fs::write(&path, b"not a stamp").unwrap(),
            1 => private_dir(&path),
            _ => symlink(&sentinel, &path).unwrap(),
        }
        let original = entry(&path);
        let mut child = controller.arm(&approval, Probe::None).await;
        child.go().await;
        child.rejected(ClaimError::Occupied).await;
        assert_eq!(entry(&path), original);
        match kind {
            0 => assert!(fs::read(&path).unwrap() == b"not a stamp"),
            1 => assert_empty(&path),
            _ => assert!(fs::read_link(&path).unwrap() == sentinel),
        }
    }
    assert_eq!(entry(&sentinel), sentinel_before);
    assert!(fs::read(&sentinel).unwrap() == b"outside approval directory");
}

#[tokio::test(flavor = "current_thread")]
async fn refuses_unapproved_id_profile_mode_and_paths_without_starting() {
    let controller = Controller::new();
    let approval = controller.provision("Identity");
    let leaf = controller.root.join("leaf-link");
    symlink(&approval.directory, &leaf).unwrap();
    let ancestor = controller.root.join("ancestor-link");
    symlink(&controller.root, &ancestor).unwrap();
    for variant in [
        Approval {
            run_id: "".into(),
            ..approval.clone()
        },
        Approval {
            run_id: ".hidden".into(),
            ..approval.clone()
        },
        Approval {
            run_id: "relative/name".into(),
            ..approval.clone()
        },
        Approval {
            run_id: "x\u{e9}".into(),
            ..approval.clone()
        },
        Approval {
            run_id: "A".repeat(97),
            ..approval.clone()
        },
        Approval {
            requests: 0,
            ..approval.clone()
        },
        Approval {
            requests: 3,
            ..approval.clone()
        },
        Approval {
            directory: leaf,
            ..approval.clone()
        },
        Approval {
            directory: ancestor.join("approved"),
            ..approval.clone()
        },
        Approval {
            directory: PathBuf::from("approved"),
            ..approval.clone()
        },
        Approval {
            directory: controller.root.join("missing"),
            ..approval.clone()
        },
    ] {
        let mut child = controller.arm(&variant, Probe::None).await;
        child.go().await;
        child.rejected(ClaimError::Identity).await;
        assert_empty(&approval.directory);
    }

    let mut wrong_mode = controller.arm(&approval, Probe::None).await;
    fs::set_permissions(&approval.directory, fs::Permissions::from_mode(0o750)).unwrap();
    wrong_mode.go().await;
    wrong_mode.rejected(ClaimError::Identity).await;
    assert_empty(&approval.directory);
    fs::set_permissions(&approval.directory, fs::Permissions::from_mode(0o700)).unwrap();

    let mut replaced = controller.arm(&approval, Probe::None).await;
    let old = controller.root.join("old");
    fs::rename(&approval.directory, &old).unwrap();
    private_dir(&approval.directory);
    replaced.go().await;
    replaced.rejected(ClaimError::Identity).await;
    assert_empty(&old);
    assert_empty(&approval.directory);
}

#[tokio::test(flavor = "current_thread")]
async fn child_without_opt_in_does_not_wait_for_or_reply_on_control() {
    let controller = Controller::new();
    let mut child = Process::spawn(&controller.root, false);
    assert!(child.assert_eof_and_reap().await.success());
}

// R1 阻塞 1：同一批次的不同 thread 必须各自独立持票，并在真实 TCP 上分别实送。
#[tokio::test(flavor = "current_thread")]
async fn turn_r40_r1_two_threads_in_one_batch_hold_independent_leases() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("TwoThreads")
    };
    let mut child = controller.arm_turns(&approval, 2).await;
    child.go().await;
    let port = child.ready().await;
    let (first, first_proof) = child.begin_turn(1, 1).await;
    assert_eq!(first, 1);
    // 同一批次的另一个 thread 必须独立获票；单票控制管会在这里拒掉。
    let (second, second_proof) = child.begin_turn(2, 1).await;
    assert_eq!(second, 2);
    assert!(first_proof != second_proof, "two grants shared one proof");
    // 同 thread 的活票、重复键仍按原优先级拒绝。
    child
        .reject_turn(
            Command::BeginTurn { thread: 1, turn: 1 },
            TurnRejection::Conflict,
        )
        .await;
    child
        .reject_turn(
            Command::BeginTurn { thread: 1, turn: 3 },
            TurnRejection::Conflict,
        )
        .await;
    // 不存在的序号不关闭任何一张票。
    child
        .reject_turn(Command::FinishTurn { ordinal: 3 }, TurnRejection::Ticket)
        .await;
    let counts = child.inspect().await;
    assert_eq!(counts.logical_turns, Some(2));
    assert_attempts(&counts, &[]);
    // 两票各自完成一次真实发送，R38 receipt 分别归各自序号。
    let first_use = observed_request(port, &[first_proof.header_value()]).await;
    assert_eq!(first_use.0, 200);
    let second_use = observed_request(port, &[second_proof.header_value()]).await;
    assert_eq!(second_use.0, 200);
    let counts = child.inspect().await;
    assert_attempts(&counts, &[first_use.1, second_use.1]);
    assert_eq!(counts.logical_turns, Some(2));
    assert_eq!(counts.settlements[0].turn_sequence, Some(1));
    assert_eq!(counts.settlements[1].turn_sequence, Some(2));
    // 关闭一张票不影响另一张；重复关闭同一序号返回固定票据错。
    child.finish_turn(first).await;
    child
        .reject_turn(
            Command::FinishTurn { ordinal: first },
            TurnRejection::Ticket,
        )
        .await;
    // 已关闭的同键不再重开。
    child
        .reject_turn(
            Command::BeginTurn { thread: 1, turn: 1 },
            TurnRejection::Conflict,
        )
        .await;
    let counts = child.inspect().await;
    assert_eq!(counts.logical_turns, Some(2));
    assert_attempts(&counts, &[first_use.1, second_use.1]);
    child.finish_turn(second).await;
    child.stopped().await;
}

// R1 阻塞 3：另一个批次的活票必须双向被拒，零发送、零扣账，各自原票仍可用。
// R0 的 ledger 本就只认本批活票，因此本组额外要求每批同时持有两张不同
// thread 的活票：若拒绝对靠“全局封闭”实现，本地活票也会被误关。
#[tokio::test(flavor = "current_thread")]
async fn turn_r40_r1_live_proof_from_another_batch_is_rejected() {
    let controller = Controller::new();
    let approval_a = Approval {
        requests: 2,
        ..controller.provision("CrossBatchA")
    };
    let approval_b = Approval {
        requests: 2,
        ..controller.provision("CrossBatchB")
    };
    let mut a = controller.arm_turns(&approval_a, 2).await;
    let mut b = controller.arm_turns(&approval_b, 2).await;
    a.go().await;
    b.go().await;
    let port_a = a.ready().await;
    let port_b = b.ready().await;
    assert_ne!(
        port_a, port_b,
        "the two batches must not share one endpoint"
    );
    let (ordinal_a, proof_a) = a.begin_turn(1, 1).await;
    let (ordinal_b, proof_b) = b.begin_turn(1, 1).await;
    assert_eq!((ordinal_a, ordinal_b), (1, 1));
    assert!(proof_a != proof_b, "two batches shared one proof");
    // 同一批次的第二张活票必须独立获票（另一 thread）。
    let (ordinal_a2, proof_a2) = a.begin_turn(2, 1).await;
    let (ordinal_b2, proof_b2) = b.begin_turn(2, 1).await;
    assert_eq!((ordinal_a2, ordinal_b2), (2, 2));
    assert!(proof_a2 != proof_a && proof_b2 != proof_b);
    assert!(proof_a2 != proof_b2 && proof_a != proof_b2);
    let before_a = a.inspect().await;
    let before_b = b.inspect().await;
    assert_eq!(
        (before_a.logical_turns, before_b.logical_turns),
        (Some(2), Some(2))
    );
    assert_attempts(&before_a, &[]);
    assert_attempts(&before_b, &[]);
    // 双向交叉：对方批次的活票在本地必须被拒。
    for (port, proof) in [
        (port_b, &proof_a),
        (port_b, &proof_a2),
        (port_a, &proof_b),
        (port_a, &proof_b2),
    ] {
        assert_eq!(
            observed_request(port, &[proof.header_value()]).await,
            (403, None)
        );
    }
    let after_a = a.inspect().await;
    let after_b = b.inspect().await;
    assert_attempts(&after_a, &[]);
    assert_attempts(&after_b, &[]);
    assert_eq!(
        (after_a.logical_turns, after_b.logical_turns),
        (Some(2), Some(2))
    );
    // 各自原票在自己的批次仍然可用：证明拒绝对活票、也不靠全局封闭。
    let mut uses_a = Vec::new();
    for proof in [&proof_a, &proof_a2] {
        let used = observed_request(port_a, &[proof.header_value()]).await;
        assert_eq!(used.0, 200);
        uses_a.push(used.1);
    }
    let mut uses_b = Vec::new();
    for proof in [&proof_b, &proof_b2] {
        let used = observed_request(port_b, &[proof.header_value()]).await;
        assert_eq!(used.0, 200);
        uses_b.push(used.1);
    }
    let counts_a = a.inspect().await;
    let counts_b = b.inspect().await;
    assert_attempts(&counts_a, &uses_a);
    assert_attempts(&counts_b, &uses_b);
    assert_eq!(counts_a.settlements[0].turn_sequence, Some(1));
    assert_eq!(counts_a.settlements[1].turn_sequence, Some(2));
    assert_eq!(counts_b.settlements[0].turn_sequence, Some(1));
    assert_eq!(counts_b.settlements[1].turn_sequence, Some(2));
    a.stopped().await;
    b.stopped().await;
}

// R1 阻塞 2：请求体卡住时停机必须有界、真实回收，且零上游、零 receipt、零借记。
async fn open_stuck_request(port: NonZeroU16, proof: &TurnProof) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port.get())).await.unwrap();
    let body = json!({
        "model": "kaya/qualification-fixture", "stream": true, "max_output_tokens": 7,
        "input": [{"type": "message", "role": "user", "content": peer::QUESTION}]
    })
    .to_string();
    let head = format!(
        "POST {RESPONSES} HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\nx-api-key: {PLACEHOLDER}\r\n\
         x-kaya-qualification-turn: {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
        proof.header_value().to_str().unwrap(),
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    // 只写部分正文并保持连接打开：handler 会真的阻塞在请求体读取上。
    stream.write_all(&body.as_bytes()[..8]).await.unwrap();
    stream.flush().await.unwrap();
    stream
}

async fn read_stuck_response_to_eof(stream: &mut TcpStream) -> Result<Vec<u8>, &'static str> {
    const MAX_RESPONSE_BYTES: u64 = 64 * 1024;
    let mut response = Vec::new();
    let mut reader = stream.take(MAX_RESPONSE_BYTES + 1);
    tokio::time::timeout(Duration::from_secs(5), reader.read_to_end(&mut response))
        .await
        .map_err(|_| "downstream EOF timed out")?
        .map_err(|_| "downstream response read failed")?;
    if response.len() as u64 > MAX_RESPONSE_BYTES {
        return Err("downstream response exceeded the byte limit");
    }
    Ok(response)
}

#[tokio::test(flavor = "current_thread")]
async fn turn_r40_r1_stuck_request_body_stops_within_a_bounded_window() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 1,
        ..controller.provision("StuckBody")
    };
    let mut child = controller.arm_turns(&approval, 1).await;
    child.go().await;
    let port = child.ready().await;
    let (ordinal, proof) = child.begin_turn(1, 1).await;
    assert_eq!(ordinal, 1);
    let mut stream = open_stuck_request(port, &proof).await;
    // handler 阻塞在请求体读取：网关没有任何响应，上游也没有收到任何东西。
    let mut sink = [0u8; 64];
    assert!(
        tokio::time::timeout(Duration::from_millis(500), stream.read(&mut sink))
            .await
            .is_err(),
        "the gateway answered before the request body was complete"
    );
    let before = child.inspect().await;
    assert_eq!((before.received, before.matched), (0, 0));
    assert!(before.settlements.is_empty());
    assert_eq!(before.totals, [0; 4]);
    assert_eq!(before.logical_turns, Some(1));

    child.send(Command::Stop {}).await;
    let reply = tokio::time::timeout(STUCK_WATCHDOG, child.try_recv()).await;
    let response = read_stuck_response_to_eof(&mut stream).await;
    let reply = match reply {
        Ok(Ok(frame)) => frame,
        Ok(Err(code)) => {
            // RED 逃生路径：强杀并 wait 子进程，保留原始有界读超时证据。
            let closed = response.is_ok();
            child.killed().await;
            panic!("the control stop never finalized: {code} (downstream closed: {closed})");
        }
        Err(_) => {
            let closed = response.is_ok();
            child.killed().await;
            panic!("the control stop never finalized within the watchdog (downstream closed: {closed})");
        }
    };
    let status = child.assert_eof_and_reap().await;
    // 请求体空闲期限先到，网关返回 408 后真实关闭连接，停机可以优雅排空。
    let response = response.expect("the stuck downstream socket did not reach EOF");
    assert!(
        response.starts_with(b"HTTP/1.1 408 "),
        "expected the gateway request-body timeout before EOF"
    );
    assert_eq!(reply, Some(Reply::Stopped));
    assert!(status.success(), "expected a graceful process exit");
}

// R2：控制管的容量预检不得改变 ledger 的拒绝优先级。
// R40 固定的顺序是 关闭 → 冲突 → 逻辑额度 → attempt 余量；12 张活票的边界上，
// 重复键与同 thread 新回合必须先判冲突，只有全新 thread 才判逻辑额度。
#[tokio::test(flavor = "current_thread")]
async fn turn_r40_r2_capacity_precheck_keeps_the_ledger_rejection_priority() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("CapacityPriority")
    };
    let mut child = controller.arm_turns(&approval, 12).await;
    child.go().await;
    let port = child.ready().await;
    // 12 个不同 thread 各持一张活票，全部不 Finish；状态只由控制管建立。
    let mut proofs = Vec::new();
    for thread in 1..=12u64 {
        let (ordinal, proof) = child.begin_turn(thread, 1).await;
        assert_eq!(ordinal as u64, thread);
        proofs.push(proof);
    }
    let before = child.inspect().await;
    assert_eq!(before.logical_turns, Some(12));
    assert_attempts(&before, &[]);
    // 已满 12 张活票时：重复键与同 thread 新回合先判冲突。
    child
        .reject_turn(
            Command::BeginTurn { thread: 1, turn: 1 },
            TurnRejection::Conflict,
        )
        .await;
    child
        .reject_turn(
            Command::BeginTurn { thread: 1, turn: 2 },
            TurnRejection::Conflict,
        )
        .await;
    // 只有全新的 thread 才判逻辑额度。
    child
        .reject_turn(
            Command::BeginTurn {
                thread: 13,
                turn: 1,
            },
            TurnRejection::Limit,
        )
        .await;
    // 错序拒绝没有关闭、替换或新增任何票。
    let after = child.inspect().await;
    assert_eq!(after.logical_turns, Some(12));
    assert_attempts(&after, &[]);
    // 两张不同 thread 的活票各自完成一次真实发送，结算各归自己的序号。
    let first_use = observed_request(port, &[proofs[0].header_value()]).await;
    assert_eq!(first_use.0, 200);
    let last_use = observed_request(port, &[proofs[11].header_value()]).await;
    assert_eq!(last_use.0, 200);
    let counts = child.inspect().await;
    assert_attempts(&counts, &[first_use.1, last_use.1]);
    assert_eq!(counts.settlements[0].turn_sequence, Some(1));
    assert_eq!(counts.settlements[1].turn_sequence, Some(12));
    // 精确关闭两张票后正常停止并回收。
    child.finish_turn(1).await;
    child.finish_turn(12).await;
    child.stopped().await;
}

// ── R42e：两道出站闸的闸自验（不运行 Phase 1 场景）────────────────────────────
//
// 这些用例只验闸与合成上游：不调用 `start_controlled_phase1_extraction`，
// 不读 MemoryStore，也不宣称任何提取行为。

/// 合成 scope home：默认 memory_body 的 rollout 路径都直接位于它之下。
/// R42e-R3 起它是控制管（ApproveMemory.scope_root）绑定的唯一可信根，
/// 合成 peer 只认它，绝不再从待检正文自声明推导 scope 根。
const MEMORY_SCOPE_ROOT: &str = "/synthetic/scope";

/// 哨兵测试的 scope 根：正文里的 rollout 路径直接位于它之下。
const SENTINEL_SCOPE_ROOT: &str = "/var/folders/aa/bb/T/.tmpScope";

/// Memory Phase 1 的请求体：固定 model、固定 native Responses 路由、版本对应的
/// 严格输出 schema 与 memory 回合元数据。
fn memory_body(version: MemoryVersion) -> Value {
    json!({
        "model": "kaya/qualification-fixture",
        "stream": true,
        // 固定上游 Responses 请求没有 max_output_tokens；Memory 专用预算按批上限预留。
        "input": [
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"synthetic memory instructions"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope"}]}
        ],
        // 上游的 client metadata：必需键全在，禁用键一个都不在。
        "client_metadata": {
            "x-codex-installation-id": "synthetic-installation",
            "session_id": "synthetic-session",
            "thread_id": "synthetic-thread",
            "x-codex-window-id": "synthetic-window",
            "turn_id": "synthetic-turn",
            "root_turn_id": "synthetic-root-turn",
            "x-codex-turn-metadata": "{\"request_kind\":\"memory\"}"
        },
        "text": {"format": {
            "type": "json_schema",
            "strict": true,
            "name": "codex_output_schema",
            "schema": peer::memory_output_schema(version),
        }},
    })
}

/// 带（或不带）回合 proof 发起一次 Memory Phase 1 请求，返回 (状态, SSE 事件)。
async fn memory_request(
    port: NonZeroU16,
    version: MemoryVersion,
    proof: Option<&TurnProof>,
    token: &str,
) -> (u16, Vec<Value>) {
    raw_memory_request(port, proof, token, &memory_body(version)).await
}

async fn memory_body_request(body: Value) -> (u16, Counts) {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryBodyShape")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    (status, counts)
}

async fn memory_text_request(text: &str) -> (u16, Counts) {
    let mut body = memory_body(MemoryVersion::V1);
    body["input"][1]["content"][0]["text"] = json!(text);
    memory_body_request(body).await
}

fn assert_memory_path_rejection(status: u16, counts: &Counts, path_count: u64, outside_count: u64) {
    assert_eq!(status, 422);
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .as_ref()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["body_scope_within_scope"], json!(false));
    assert_eq!(probe["body_scope_path_count"], json!(path_count));
    assert_eq!(probe["body_scope_outside_count"], json!(outside_count));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

/// 与 [`raw_memory_request`] 相同，但额外覆盖或追加请求头（用于部署头负例）。
async fn raw_memory_request_extra(
    port: NonZeroU16,
    proof: Option<&TurnProof>,
    token: &str,
    body: &Value,
    extra: &[(&str, &str)],
) -> (u16, Vec<Value>) {
    let mut overrides = HeaderMap::new();
    for (name, value) in extra {
        overrides.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("synthetic header name"),
            HeaderValue::from_str(value).expect("synthetic header value"),
        );
    }
    send_memory_request(raw_memory_request_builder(port, proof, token, body).headers(overrides))
        .await
}

/// 与 [`raw_memory_request_builder`] 相同，但剔除给定请求头（required 头负例用）。
fn raw_memory_request_builder_omit(
    port: NonZeroU16,
    proof: Option<&TurnProof>,
    token: &str,
    body: &Value,
    omit: &[&str],
) -> reqwest::RequestBuilder {
    let mut headers = HeaderMap::new();
    if let Some(proof) = proof {
        headers.append(TURN_HEADER, proof.header_value());
    }
    // memory metadata：上游回合元数据头声明 memory 的 request kind。
    headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_static(r#"{"request_kind":"memory"}"#),
    );
    // 受控 Phase 1 请求必须带的其余请求头；omit 名单用于 required 头负例。
    for (name, value) in [
        ("originator", "synthetic-originator"),
        ("session-id", "synthetic-session"),
        ("thread-id", "synthetic-thread"),
        ("x-client-request-id", "synthetic-client-request"),
        ("x-codex-window-id", "synthetic-window"),
    ] {
        if omit.contains(&name) {
            continue;
        }
        headers.insert(
            name,
            HeaderValue::from_str(value).expect("synthetic header value"),
        );
    }
    reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
        .post(format!("http://127.0.0.1:{port}{RESPONSES}"))
        .headers(headers)
        .header("x-api-key", token)
        .json(body)
}

fn raw_memory_request_builder(
    port: NonZeroU16,
    proof: Option<&TurnProof>,
    token: &str,
    body: &Value,
) -> reqwest::RequestBuilder {
    raw_memory_request_builder_omit(port, proof, token, body, &[])
}

async fn send_memory_request(request: reqwest::RequestBuilder) -> (u16, Vec<Value>) {
    let mut response = request
        .send()
        .await
        .unwrap_or_else(|_| panic!("synthetic memory request failed"));
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.unwrap() {
        bytes.extend_from_slice(&chunk);
    }
    let text = std::str::from_utf8(&bytes).unwrap().replace("\r\n", "\n");
    let events = text
        .split_terminator("\n\n")
        .filter_map(|frame| {
            let data = frame
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                return None;
            }
            Some(serde_json::from_str(&data).expect("invalid synthetic SSE frame"))
        })
        .collect();
    (status, events)
}

/// 以给定请求体与可选回合 proof 发起一次请求，返回 (状态, SSE 事件)。
async fn raw_memory_request(
    port: NonZeroU16,
    proof: Option<&TurnProof>,
    token: &str,
    body: &Value,
) -> (u16, Vec<Value>) {
    send_memory_request(raw_memory_request_builder(port, proof, token, body)).await
}

fn count_of(events: &[Value], kind: &str) -> usize {
    events.iter().filter(|event| event["type"] == kind).count()
}

/// 合成上游的严格 stage-one 输出正文。
fn memory_output_text(events: &[Value]) -> String {
    events
        .iter()
        .find(|event| event["type"] == "response.output_text.delta")
        .and_then(|event| event["delta"].as_str().map(str::to_string))
        .expect("missing synthetic memory delta")
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_positive_proof_reaches_the_real_peer_and_settles() {
    for (version, expected) in [
        (
            MemoryVersion::V1,
            json!({
                "raw_memory": "synthetic raw memory",
                "rollout_summary": "synthetic rollout summary",
                "rollout_slug": "synthetic-rollout-slug",
            }),
        ),
        (
            MemoryVersion::V2,
            json!({
                "rollout_summary": "synthetic rollout summary",
                "rollout_slug": "synthetic-rollout-slug",
            }),
        ),
    ] {
        let controller = Controller::new();
        let approval = Approval {
            requests: 2,
            ..controller.provision("MemoryGate")
        };
        let mut child = controller
            .arm_memory(
                &approval,
                1,
                version,
                MemoryShape::Success,
                Path::new(MEMORY_SCOPE_ROOT),
            )
            .await;
        child.go().await;
        let port = child.ready().await;
        let (ordinal, proof) = child.begin_turn(1, 1).await;
        assert_eq!(ordinal, 1);

        let (status, events) = memory_request(port, version, Some(&proof), PLACEHOLDER).await;
        let counts = child.inspect().await;
        assert_eq!(status, 200, "a valid proof must reach the real peer");
        let probe = counts
            .memory_probe
            .clone()
            .expect("the synthetic peer must publish its request shape projection");
        // 合成上游看到的请求形状：逐项断言，不打印。
        for field in [
            "head",
            "model",
            "other_absent",
            "stream_ok",
            "format_type",
            "format_strict",
            "format_name",
            "schema_ok",
            "meta_present",
            "meta_kind",
            "items",
            "item0_type",
            "item0_role",
            "item1_type",
            "item1_role",
            "client_metadata_required_present",
            "client_metadata_root_turn_id_present",
            "client_metadata_forbidden_absent",
            "client_metadata_workspaces_empty",
            "headers_workspaces_empty",
            "client_metadata_unknown_absent",
            "headers_unknown_absent",
            "body_scope_within_scope",
            "headers_required_present",
            "headers_forbidden_absent",
            "memory_request_valid",
        ] {
            assert_eq!(
                probe[field],
                json!(true),
                "the synthetic peer saw an unexpected request shape: {field}"
            );
        }
        assert_eq!(
            probe["body_scope_path_count"],
            json!(2),
            "the two structured template labels must each be counted exactly once"
        );
        // 正文 scope 包含：所有绝对路径都落在控制管绑定的 scope root 之内。
        assert_eq!(
            probe["body_scope_outside_count"],
            json!(0),
            "every rendered rollout path of one request must stay inside the scope root"
        );
        // 严格终局：成功形态只有一个 completed，没有 incomplete。
        assert_eq!(count_of(&events, "response.completed"), 1);
        assert_eq!(count_of(&events, "response.incomplete"), 0);
        // 合成上游的输出正文就是版本对应的严格 stage-one 输出。
        let text = memory_output_text(&events);
        let parsed: Value = serde_json::from_str(&text).expect("strict memory output must be JSON");
        assert_eq!(parsed, expected, "unexpected strict memory output shape");
        assert_eq!(
            parsed.as_object().unwrap().len(),
            if version == MemoryVersion::V1 { 3 } else { 2 },
            "the strict output schema must not gain or lose a key"
        );

        child.stopped().await;
        // proof 不上游：peer 只有在请求形状全对时才计入 matched。
        assert_eq!(
            (counts.received, counts.matched),
            (1, 1),
            "the peer must see the strict request shape and never the proof"
        );
        assert_eq!(counts.settlements.len(), 1, "one measured attempt");
        assert_eq!(counts.settlements[0].turn_sequence, Some(1));
        assert_eq!(
            counts.settlements[0].reserved[2], 64,
            "a missing request cap reserves the Memory batch output limit"
        );
        assert_eq!(counts.totals[2], 64, "the reservation is never refunded");
        assert_eq!(
            counts.settlements[0].measured.map(|usage| usage[2]),
            Some(2),
            "the completed response settles its actual output usage"
        );
        assert_eq!(counts.logical_turns, Some(1));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_requires_exactly_developer_then_user_items() {
    let mut single_user = memory_body(MemoryVersion::V1);
    single_user["input"] = json!([single_user["input"][1].clone()]);

    let mut extra_item = memory_body(MemoryVersion::V1);
    let extra_user = extra_item["input"][1].clone();
    extra_item["input"].as_array_mut().unwrap().push(extra_user);

    let mut swapped = memory_body(MemoryVersion::V1);
    swapped["input"].as_array_mut().unwrap().reverse();

    let mut two_users = memory_body(MemoryVersion::V1);
    two_users["input"][0]["role"] = json!("user");

    let mut two_developers = memory_body(MemoryVersion::V1);
    two_developers["input"][1]["role"] = json!("developer");

    for (label, body, items, item0_role, item1_type, item1_role) in [
        ("single-user", single_user, false, false, false, false),
        ("extra-item", extra_item, false, true, true, true),
        ("swapped", swapped, true, false, true, false),
        ("two-users", two_users, true, false, true, true),
        ("two-developers", two_developers, true, true, true, false),
    ] {
        let (status, counts) = memory_body_request(body).await;
        assert_eq!(status, 422, "{label} must fail closed");
        assert_eq!((counts.received, counts.matched), (1, 0), "{label}");
        let probe = counts.memory_probe.expect("zero-content shape probe");
        assert_eq!(probe["items"], json!(items), "{label}");
        assert_eq!(probe["item0_type"], json!(true), "{label}");
        assert_eq!(probe["item0_role"], json!(item0_role), "{label}");
        assert_eq!(probe["item1_type"], json!(item1_type), "{label}");
        assert_eq!(probe["item1_role"], json!(item1_role), "{label}");
        assert_eq!(probe["memory_request_valid"], json!(false), "{label}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_developer_rollout_labels_cannot_forge_user_scope() {
    let mut body = memory_body(MemoryVersion::V1);
    body["input"][0]["content"][0]["text"] =
        json!("synthetic instructions\n- rollout_path: /synthetic/scope/developer-rollout");
    body["input"][1]["content"][0]["text"] =
        json!("synthetic memory request\n- rollout_cwd: /synthetic/scope");
    let (status, counts) = memory_body_request(body).await;
    assert_eq!(status, 422, "only the user item may declare rollout labels");
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts.memory_probe.expect("zero-content scope probe");
    assert_eq!(probe["body_scope_path_count"], json!(2));
    assert_eq!(probe["body_scope_outside_count"], json!(0));
    assert_eq!(probe["body_scope_within_scope"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_developer_absolute_path_is_still_scanned() {
    let mut body = memory_body(MemoryVersion::V1);
    body["input"][0]["content"][0]["text"] =
        json!("synthetic instructions\nmetadata: ({/synthetic/scope/../outside});");
    let (status, counts) = memory_body_request(body).await;
    assert_eq!(status, 422);
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts.memory_probe.expect("zero-content scope probe");
    assert_eq!(probe["body_scope_path_count"], json!(3));
    assert_eq!(probe["body_scope_outside_count"], json!(1));
    assert_eq!(probe["body_scope_within_scope"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_standalone_slash_in_prose_is_not_a_path() {
    let (status, counts) = memory_text_request(
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\nTreat rollout-level cwd / branch metadata as hints.\nDetermine task-specific cwd / branch from evidence.",
    )
    .await;
    assert_eq!(
        status, 200,
        "a standalone slash in prose is not a path token"
    );
    assert_eq!((counts.received, counts.matched), (1, 1));
    let probe = counts.memory_probe.expect("zero-content scope probe");
    assert_eq!(probe["body_scope_path_count"], json!(2));
    assert_eq!(probe["body_scope_outside_count"], json!(0));
    assert_eq!(probe["body_scope_within_scope"], json!(true));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_explicit_output_cap_still_reserves_the_request_value() {
    let controller = Controller::new();
    let approval = controller.provision("MemoryExplicitCap");
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let mut body = memory_body(MemoryVersion::V1);
    body["max_output_tokens"] = json!(7);
    let (status, events) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 200);
    assert_eq!(count_of(&events, "response.completed"), 1);
    assert_eq!(counts.settlements.len(), 1);
    assert_eq!(counts.settlements[0].reserved[2], 7);
    assert_eq!(counts.totals[2], 7);
    assert_eq!(
        counts.settlements[0].measured.map(|usage| usage[2]),
        Some(2)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_out_of_scope_body_path_is_flagged_in_the_probe() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryScopeSentinel")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(SENTINEL_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 越界哨兵：rollout_path 位于控制管绑定的 scope 根之下，同级前缀相似的
    // host-project-outside-the-scope 必须被组件级判定挡在 scope 之外。
    // 旧 take(3) 启发式会把两者都归入 "/var/folders" 而漏报。
    let mut body = memory_body(MemoryVersion::V1);
    body["input"][1]["content"][0]["text"] = json!(
        "synthetic memory request\n- rollout_path: /var/folders/aa/bb/T/.tmpScope/rollout.jsonl\n- rollout_cwd: /var/folders/aa/bb/T/.tmpScope\n- rollout_primary_cwd_hint: /var/folders/aa/bb/T/host-project-outside-the-scope/elsewhere"
    );
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    // 越界请求 fail-closed：422、matched 不增；探针仍然落账。
    assert_eq!(status, 422, "an out-of-scope body path must fail closed");
    assert_eq!(
        (counts.received, counts.matched),
        (1, 0),
        "the out-of-scope sentinel must reach the peer but never match"
    );
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(
        probe["body_scope_within_scope"],
        json!(false),
        "a body path outside the scope root must not pass"
    );
    assert_eq!(
        probe["body_scope_outside_count"],
        json!(1),
        "the probe must count the out-of-scope path without carrying any path"
    );
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_parent_dir_body_path_fails_closed() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryScopeParentDir")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let mut body = memory_body(MemoryVersion::V1);
    body["input"][1]["content"][0]["text"] = json!(
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope/../outside"
    );
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 422, "a parent-dir body path must fail closed");
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["body_scope_within_scope"], json!(false));
    assert!(probe["body_scope_outside_count"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_relative_rollout_path_is_counted_outside() {
    let (status, counts) = memory_text_request(
        "synthetic memory request\n- rollout_path: relative/rollout.jsonl\n- rollout_cwd: /synthetic/scope",
    )
    .await;
    assert_memory_path_rejection(status, &counts, 2, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_relative_or_empty_structured_cwd_fails_closed() {
    for text in [
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: relative/outside",
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd:",
    ] {
        let (status, counts) = memory_text_request(text).await;
        assert_memory_path_rejection(status, &counts, 2, 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_wrapped_structured_paths_fail_closed() {
    for wrapped in [
        "(/synthetic/scope/../outside)",
        "[/synthetic/scope/../outside]",
        "{/synthetic/scope/../outside};",
        "\"/synthetic/scope/../outside\",",
        "'/synthetic/scope/../outside';",
        "`/synthetic/scope/../outside`,",
    ] {
        let text = format!(
            "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: {wrapped}"
        );
        let (status, counts) = memory_text_request(&text).await;
        assert_memory_path_rejection(status, &counts, 2, 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_wrapped_non_label_path_fails_closed() {
    let (status, counts) = memory_text_request(
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\nmetadata: ({/synthetic/scope/../outside});",
    )
    .await;
    assert_memory_path_rejection(status, &counts, 3, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_non_whitespace_delimiter_and_escape_bypasses_fail_closed() {
    let payloads = [
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\npath=/other/project",
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\nprefix:/other/project",
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\nfile:///other/project",
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\n/synthetic/scope/ok:/other/project",
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\n/synthetic/scope/ok,/other/project",
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\n/synthetic/scope/ok=/other/project",
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\n\\\"/other/project\\\"",
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\n\\/other\\/project",
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\n%2Fother%2Fproject",
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope:/other/project",
    ];
    for payload in payloads {
        let (status, counts) = memory_text_request(payload).await;
        assert_eq!(status, 422, "bypass payload must return 422: {payload}");
        assert_eq!((counts.received, counts.matched), (1, 0));
        let probe = counts
            .memory_probe
            .as_ref()
            .expect("zero-content scope probe");
        assert_eq!(probe["body_scope_within_scope"], json!(false));
        assert!(
            probe["body_scope_outside_count"].as_u64().unwrap_or(0) >= 1,
            "outside_count must be >= 1 for {payload}"
        );
        assert_eq!(probe["memory_request_valid"], json!(false));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_literal_curdir_body_path_fails_closed() {
    let (status, counts) = memory_text_request(
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope/./workspace",
    )
    .await;
    assert_memory_path_rejection(status, &counts, 2, 1);
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_rollout_path_must_be_unique() {
    let (status, counts) = memory_text_request(
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout-one\n- rollout_path: /synthetic/scope/rollout-two\n- rollout_cwd: /synthetic/scope",
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .as_ref()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["body_scope_within_scope"], json!(false));
    assert_eq!(probe["body_scope_path_count"], json!(3));
    assert_eq!(probe["body_scope_outside_count"], json!(0));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_scope_root_tracks_the_rollout_path_parent() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryScopeRoot")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(SENTINEL_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 正向：scope 根由控制管绑定（不再是正文自声明），scope 内的
    // workspace 与 rollout 都在根内。
    let mut body = memory_body(MemoryVersion::V1);
    body["input"][1]["content"][0]["text"] = json!(
        "synthetic memory request\n- rollout_path: /var/folders/aa/bb/T/.tmpScope/rollout.jsonl\n- rollout_cwd: /var/folders/aa/bb/T/.tmpScope\n- rollout_primary_cwd_hint: /var/folders/aa/bb/T/.tmpScope/workspace"
    );
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(
        status, 200,
        "scope-internal rollout paths are a legal shape"
    );
    assert_eq!((counts.received, counts.matched), (1, 1));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["body_scope_within_scope"], json!(true));
    assert_eq!(probe["body_scope_outside_count"], json!(0));
    assert_eq!(probe["body_scope_path_count"], json!(3));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_prefix_similar_sibling_is_outside_the_scope() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryScopePrefix")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(SENTINEL_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 前缀相似负例：`.tmpScope-other` 与 scope 根 `.tmpScope` 只差一个后缀，
    // 字符串前缀判定会误判为包含，组件级 starts_with 必须拒它。
    let mut body = memory_body(MemoryVersion::V1);
    body["input"][1]["content"][0]["text"] = json!(
        "synthetic memory request\n- rollout_path: /var/folders/aa/bb/T/.tmpScope/rollout.jsonl\n- rollout_cwd: /var/folders/aa/bb/T/.tmpScope-other"
    );
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 422, "a prefix-similar sibling must fail closed");
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["body_scope_within_scope"], json!(false));
    assert_eq!(probe["body_scope_outside_count"], json!(1));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_missing_or_relative_rollout_path_fails_closed() {
    for text in [
        // 缺 `- rollout_path:` 模板标签：无法定位 scope 根，fail-closed。
        "synthetic memory request\n- rollout_cwd: /synthetic/scope",
        // 非绝对 rollout_path：同样 fail-closed。
        "synthetic memory request\n- rollout_path: relative/rollout.jsonl\n- rollout_cwd: /synthetic/scope",
    ] {
        let controller = Controller::new();
        let approval = Approval {
            requests: 2,
            ..controller.provision("MemoryScopeMissing")
        };
        let mut child = controller
            .arm_memory(&approval, 1, MemoryVersion::V1, MemoryShape::Success, Path::new(MEMORY_SCOPE_ROOT))
            .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let mut body = memory_body(MemoryVersion::V1);
        body["input"][1]["content"][0]["text"] = json!(text);
        let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(status, 422, "a body without a locatable scope root must fail closed");
        assert_eq!((counts.received, counts.matched), (1, 0));
        let probe = counts
            .memory_probe
            .clone()
            .expect("the synthetic peer must publish its request shape projection");
        assert_eq!(probe["body_scope_within_scope"], json!(false));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_missing_proof_is_zero_send_and_zero_debit() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryNoProof")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (status, _) = memory_request(port, MemoryVersion::V1, None, PLACEHOLDER).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 403, "a missing proof must not reach the real peer");
    assert_eq!((counts.received, counts.matched), (0, 0));
    assert_eq!(counts.settlements.len(), 0, "no attempt may be reserved");
    assert_eq!(counts.totals, [0, 0, 0, 0], "no debit");
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_foreign_batch_proof_is_zero_send_and_zero_debit() {
    let controller = Controller::new();
    let first = Approval {
        requests: 2,
        ..controller.provision("MemoryBatchOne")
    };
    let second = Approval {
        requests: 2,
        ..controller.provision("MemoryBatchTwo")
    };
    let mut one = controller
        .arm_memory(
            &first,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    one.go().await;
    let _port_one = one.ready().await;
    let (_, proof_one) = one.begin_turn(1, 1).await;

    let mut two = controller
        .arm_memory(
            &second,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    two.go().await;
    let port_two = two.ready().await;
    let (_, proof_two) = two.begin_turn(1, 1).await;
    assert!(proof_one != proof_two, "two batches shared one proof");

    // 另一批次的活 proof 在本批次上零发送、零借记。
    let (status, _) =
        memory_request(port_two, MemoryVersion::V1, Some(&proof_one), PLACEHOLDER).await;
    let counts = two.inspect().await;
    assert_eq!(
        status, 403,
        "a foreign batch proof must not reach the real peer"
    );
    assert_eq!((counts.received, counts.matched), (0, 0));
    assert_eq!(counts.settlements.len(), 0);
    assert_eq!(counts.totals, [0, 0, 0, 0]);

    // 本批次自己的 proof 仍然可用。
    let (status, events) =
        memory_request(port_two, MemoryVersion::V1, Some(&proof_two), PLACEHOLDER).await;
    let counts = two.inspect().await;
    assert_eq!(status, 200);
    assert_eq!(count_of(&events, "response.completed"), 1);
    assert_eq!((counts.received, counts.matched), (1, 1));
    two.stopped().await;
    one.stopped().await;
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_wrong_agent_is_zero_send_and_zero_debit() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryWrongAgent")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 活 proof 配上另一个 agent 的身份：route 绑定不匹配，零发送零借记。
    let (status, _) =
        memory_request(port, MemoryVersion::V1, Some(&proof), OTHER_PLACEHOLDER).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 403, "a foreign agent must not reach the real peer");
    assert_eq!((counts.received, counts.matched), (0, 0));
    assert_eq!(counts.settlements.len(), 0);
    assert_eq!(counts.totals, [0, 0, 0, 0]);
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_over_budget_is_zero_send_and_zero_debit() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 1,
        ..controller.provision("MemoryBudget")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let (status, events) = memory_request(port, MemoryVersion::V1, Some(&proof), PLACEHOLDER).await;
    assert_eq!(status, 200);
    assert_eq!(count_of(&events, "response.completed"), 1);
    // 额度用尽后：零新发送、零新借记。
    let (status, _) = memory_request(port, MemoryVersion::V1, Some(&proof), PLACEHOLDER).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 429, "an exhausted budget must not forward");
    assert_eq!((counts.received, counts.matched), (1, 1));
    assert_eq!(
        counts.settlements.len(),
        1,
        "only the granted attempt settles"
    );
    assert_eq!(counts.totals[0], 1, "no extra request is reserved");
}

/// 真实 V1 端到端：developer+user 正文约 30KiB（与上游真实 V1 system prompt
/// 30,449 字节同量级）必须穿过网关计量到达合成 peer，拿到 200、严格终局与
/// measured settlement。peer 的 Memory 读取上限与 `MAX_METERED_BODY_BYTES` 一致。
#[tokio::test(flavor = "current_thread")]
async fn memory_gate_real_v1_sized_prompt_reaches_the_peer_and_settles() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryRealV1Prompt")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let mut body = memory_body(MemoryVersion::V1);
    // developer 项填充到真实 V1 prompt 量级；填充文本不含路径 token，
    // 不触碰正文 scope 判定。
    body["input"][0]["content"][0]["text"] = json!("d".repeat(30_449));
    let body_bytes = serde_json::to_vec(&body).unwrap();
    assert!(
        body_bytes.len() > 8192 && body_bytes.len() <= 65_536,
        "the synthetic V1 body must exceed the old 8KiB peer limit and fit Memory input"
    );

    let (status, events) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(
        status, 200,
        "the real V1 sized prompt must be processed, not rejected by the peer"
    );
    assert_eq!(count_of(&events, "response.completed"), 1);
    assert_eq!(count_of(&events, "response.incomplete"), 0);
    let text = memory_output_text(&events);
    let parsed: Value = serde_json::from_str(&text).expect("strict memory output must be JSON");
    assert_eq!(parsed["raw_memory"], json!("synthetic raw memory"));
    assert_eq!(
        (counts.received, counts.matched),
        (1, 1),
        "the peer must see the strict request shape and never the proof"
    );
    assert_eq!(counts.settlements.len(), 1, "one measured attempt");
    // 计量按网关 canonical 重编码后的正文长度，与客户端序列化长度只差编码开销
    // 的个位数字节；这里按窄区间锁定，不依赖两种序列化逐字节相等。
    let reserved_input = counts.settlements[0].reserved[1] as usize;
    assert!(
        reserved_input > 8192 && reserved_input.abs_diff(body_bytes.len()) <= 64,
        "the reservation must meter the real V1 body bytes (gateway-canonical), got {reserved_input} for {} client bytes",
        body_bytes.len()
    );
    assert_eq!(
        counts.settlements[0].measured.map(|usage| usage[2]),
        Some(2),
        "the completed response settles its actual output usage"
    );
}

/// 计量前 Unmetered 端到端：正文超过 64KiB 的 Memory 请求在网关计量处
/// `Unmetered` 拒绝，零发送、零扣账，根本到不了 peer。
#[tokio::test(flavor = "current_thread")]
async fn memory_gate_over_64k_body_is_unmetered_before_the_peer() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 1,
        ..controller.provision("MemoryOver64k")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let mut body = memory_body(MemoryVersion::V1);
    // user 项在结构化标签之后追加纯填充行：不含路径 token，不改变 scope。
    let user = body["input"][1]["content"][0]["text"].as_str().unwrap();
    body["input"][1]["content"][0]["text"] = json!(format!("{user}\n{}", "u".repeat(70_000)));
    assert!(serde_json::to_vec(&body).unwrap().len() > 65_536);

    let (status, events) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 502);
    assert!(events.is_empty());
    assert_eq!((counts.received, counts.matched), (0, 0));
    assert!(counts.settlements.is_empty());
    assert_eq!(counts.totals, [0; 4]);
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_request_cap_above_batch_limit_is_zero_send_and_zero_debit() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryRequestCapTooLarge")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let mut body = memory_body(MemoryVersion::V1);
    body["max_output_tokens"] = json!(65);
    let (status, events) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 429);
    assert!(events.is_empty());
    assert_eq!((counts.received, counts.matched), (0, 0));
    assert!(counts.settlements.is_empty());
    assert_eq!(counts.totals, [0; 4]);
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_interrupted_terminal_is_never_completed() {
    for (version, mut expected_keys) in [
        (
            MemoryVersion::V1,
            vec!["raw_memory", "rollout_slug", "rollout_summary"],
        ),
        (MemoryVersion::V2, vec!["rollout_slug", "rollout_summary"]),
    ] {
        let controller = Controller::new();
        let approval = Approval {
            requests: 2,
            ..controller.provision("MemoryInterrupted")
        };
        let mut child = controller
            .arm_memory(
                &approval,
                1,
                version,
                MemoryShape::Interrupted,
                Path::new(MEMORY_SCOPE_ROOT),
            )
            .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let (status, events) = memory_request(port, version, Some(&proof), PLACEHOLDER).await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(status, 200);
        assert_eq!(
            count_of(&events, "response.completed"),
            0,
            "an interrupted terminal must never be padded with a completion"
        );
        assert_eq!(count_of(&events, "response.incomplete"), 1);
        // 中断形态在终局前必须先给出合法 JSON 正文：delta 可解析、键集合
        // 符合该版本的 strict schema、位于 terminal 之前。
        let delta_index = events
            .iter()
            .position(|event| event["type"] == "response.output_text.delta")
            .expect("the interrupted shape must emit the strict output delta first");
        let terminal_index = events
            .iter()
            .position(|event| event["type"] == "response.incomplete")
            .expect("missing synthetic terminal");
        assert!(
            delta_index < terminal_index,
            "the strict output delta must precede the interrupted terminal"
        );
        let text = events[delta_index]["delta"]
            .as_str()
            .expect("the delta must carry the strict output text");
        let parsed: Value =
            serde_json::from_str(text).expect("the interrupted delta must be legal JSON");
        let mut keys = parsed
            .as_object()
            .expect("the interrupted delta must be a JSON object")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        keys.sort();
        expected_keys.sort();
        assert_eq!(
            keys, expected_keys,
            "the interrupted delta keys must match the strict stage-one schema of {version:?}"
        );
        let terminal = events.last().expect("missing synthetic terminal");
        assert_eq!(terminal["type"], "response.incomplete");
        assert_eq!(
            terminal["response"]["incomplete_details"]["reason"],
            "interrupted"
        );
        // 中断形态仍然是一次真实发送与一次真实结算。
        assert_eq!((counts.received, counts.matched), (1, 1));
        assert_eq!(counts.settlements.len(), 1);
    }
}

// ── R42e-R2：workspaces 两面投影、未定义字段默认拒绝 ─────────────────────────

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_workspaces_absent_or_empty_object_is_legal_on_both_faces() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryWorkspacesEmpty")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 正例：canonical 面 workspaces 为空 object、header 面缺席，两面都合法。
    let mut body = memory_body(MemoryVersion::V1);
    body["client_metadata"]["x-codex-turn-metadata"] =
        json!("{\"request_kind\":\"memory\",\"workspaces\":{}}");
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    assert_eq!(
        status, 200,
        "empty-object workspaces are legal on both faces"
    );
    assert_eq!((counts.received, counts.matched), (1, 1));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(
        probe["client_metadata_workspaces_empty"],
        json!(true),
        "an empty-object canonical workspaces is legal"
    );
    assert_eq!(
        probe["headers_workspaces_empty"],
        json!(true),
        "an absent header workspaces is legal"
    );
    child.stopped().await;
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_non_empty_workspaces_object_is_rejected_on_both_faces() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryWorkspacesFull")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // canonical 面非空 object：非法。
    let mut canonical = memory_body(MemoryVersion::V1);
    canonical["client_metadata"]["x-codex-turn-metadata"] =
        json!("{\"request_kind\":\"memory\",\"workspaces\":{\"/synthetic/scope\":{}}}");
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &canonical).await;
    let counts = child.inspect().await;
    assert_eq!(
        status, 422,
        "a non-empty canonical workspaces object must fail closed"
    );
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["client_metadata_workspaces_empty"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
    child.stopped().await;

    // header 面（兼容投影）非空 object：同样非法。
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryWorkspacesHeader")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let (status, _) = raw_memory_request_extra(
        port,
        Some(&proof),
        PLACEHOLDER,
        &memory_body(MemoryVersion::V1),
        &[(
            "x-codex-turn-metadata",
            r#"{"request_kind":"memory","workspaces":{"/synthetic/scope":{}}}"#,
        )],
    )
    .await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(
        status, 422,
        "a non-empty header workspaces projection must fail closed"
    );
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["headers_workspaces_empty"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_workspaces_wrong_type_is_rejected() {
    // 空数组、字符串、数字、错误 JSON 全部非法：只有缺席或空 object 合法。
    for workspaces in ["[]", "\"/synthetic/scope\"", "42", "{not json"] {
        let controller = Controller::new();
        let approval = Approval {
            requests: 2,
            ..controller.provision("MemoryWorkspacesType")
        };
        let mut child = controller
            .arm_memory(
                &approval,
                1,
                MemoryVersion::V1,
                MemoryShape::Success,
                Path::new(MEMORY_SCOPE_ROOT),
            )
            .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let mut body = memory_body(MemoryVersion::V1);
        body["client_metadata"]["x-codex-turn-metadata"] = json!(format!(
            "{{\"request_kind\":\"memory\",\"workspaces\":{workspaces}}}"
        ));
        let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(
            status, 422,
            "workspaces value {workspaces:?} must fail closed"
        );
        assert_eq!((counts.received, counts.matched), (1, 0));
        let probe = counts
            .memory_probe
            .clone()
            .expect("the synthetic peer must publish its request shape projection");
        assert_eq!(
            probe["client_metadata_workspaces_empty"],
            json!(false),
            "workspaces value {workspaces:?} must be flagged"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_unknown_client_metadata_key_is_rejected() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryMetaUnknown")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 未定义键默认拒绝：七项必需键之外多一个键即非法。
    let mut body = memory_body(MemoryVersion::V1);
    body["client_metadata"]["surprise_extra_key"] = json!("x");
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(
        status, 422,
        "an unknown client_metadata key must fail closed"
    );
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["client_metadata_unknown_absent"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_unknown_deployment_header_is_rejected() {
    for name in ["x-codex-mystery", "x-openai-mystery", "x-oai-mystery"] {
        let controller = Controller::new();
        let approval = Approval {
            requests: 2,
            ..controller.provision("MemoryHeaderUnknown")
        };
        let mut child = controller
            .arm_memory(
                &approval,
                1,
                MemoryVersion::V1,
                MemoryShape::Success,
                Path::new(MEMORY_SCOPE_ROOT),
            )
            .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let (status, _) = raw_memory_request_extra(
            port,
            Some(&proof),
            PLACEHOLDER,
            &memory_body(MemoryVersion::V1),
            &[(name, "mystery")],
        )
        .await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(
            status, 422,
            "the unknown deployment header {name} must fail closed"
        );
        assert_eq!((counts.received, counts.matched), (1, 0));
        let probe = counts
            .memory_probe
            .clone()
            .expect("the synthetic peer must publish its request shape projection");
        assert_eq!(
            probe["headers_unknown_absent"],
            json!(false),
            "the unknown deployment header {name} must be flagged"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_non_deployment_headers_are_not_misflagged() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryHeaderTransport")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 非部署前缀的自由头与标准传输头不误伤。
    let (status, _) = raw_memory_request_extra(
        port,
        Some(&proof),
        PLACEHOLDER,
        &memory_body(MemoryVersion::V1),
        &[("x-custom-telemetry", "synthetic")],
    )
    .await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 200, "non-deployment headers must not be misflagged");
    assert_eq!((counts.received, counts.matched), (1, 1));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["headers_unknown_absent"], json!(true));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_non_interrupted_reason_stays_on_the_error_path() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryError")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V2,
            MemoryShape::Error,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let (status, events) = memory_request(port, MemoryVersion::V2, Some(&proof), PLACEHOLDER).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 200);
    assert_eq!(
        count_of(&events, "response.completed"),
        0,
        "a non interrupted reason must never be padded with a completion"
    );
    assert_eq!(count_of(&events, "response.incomplete"), 1);
    let terminal = events.last().expect("missing synthetic terminal");
    assert_eq!(
        terminal["response"]["incomplete_details"]["reason"],
        "content_filter"
    );
    assert_eq!((counts.received, counts.matched), (1, 1));
    assert_eq!(counts.settlements.len(), 1);
}

// ── R42e-R3：required/forbidden 纳入 200 判定；scope 根由控制管绑定 ─────────────

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_missing_canonical_turn_metadata_fails_closed() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryMissCanonical")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 缺 canonical x-codex-turn-metadata：HTTP 同名头仍声明 memory kind，
    // 但 canonical 必需七键不全，必须 422、matched 不增、对应 probe false。
    let mut body = memory_body(MemoryVersion::V1);
    let metadata = body["client_metadata"].as_object_mut().unwrap();
    metadata.remove("x-codex-turn-metadata");
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(
        status, 422,
        "a missing canonical turn metadata key must fail closed"
    );
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["client_metadata_required_present"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_missing_required_client_key_fails_closed() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryMissClientKey")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 缺另一个必需 client key（session_id）：422、matched 不增、probe false。
    let mut body = memory_body(MemoryVersion::V1);
    let metadata = body["client_metadata"].as_object_mut().unwrap();
    metadata.remove("session_id");
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(
        status, 422,
        "a missing required client key must fail closed"
    );
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["client_metadata_required_present"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_empty_root_turn_id_fails_closed() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryEmptyRootTurn")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 空 root_turn_id：键在但值为空串，detached memory 语义不成立。
    let mut body = memory_body(MemoryVersion::V1);
    body["client_metadata"]["root_turn_id"] = json!("");
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 422, "an empty root_turn_id must fail closed");
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["client_metadata_root_turn_id_present"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_forbidden_beta_features_header_fails_closed() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryForbiddenHeader")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // x-codex-beta-features 是显式禁止头：stock Phase 1 传 None，出现即拒。
    let (status, _) = raw_memory_request_extra(
        port,
        Some(&proof),
        PLACEHOLDER,
        &memory_body(MemoryVersion::V1),
        &[("x-codex-beta-features", "synthetic")],
    )
    .await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 422, "a forbidden header must fail closed");
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["headers_forbidden_absent"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_forbidden_subagent_client_metadata_fails_closed() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryForbiddenMeta")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // x-openai-subagent 只出现在 sub agent source，Memory Phase 1 禁带。
    let mut body = memory_body(MemoryVersion::V1);
    body["client_metadata"]["x-openai-subagent"] = json!("synthetic");
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(
        status, 422,
        "a forbidden client metadata key must fail closed"
    );
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["client_metadata_forbidden_absent"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_missing_required_header_fails_closed() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryMissHeader")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 缺 originator 头：九个必需头不全，必须 422、matched 不增、probe false。
    let request = raw_memory_request_builder_omit(
        port,
        Some(&proof),
        PLACEHOLDER,
        &memory_body(MemoryVersion::V1),
        &["originator"],
    );
    let (status, _) = send_memory_request(request).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 422, "a missing required header must fail closed");
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["headers_required_present"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_claim_rejects_illegal_scope_roots() {
    // 控制根 = `/`：claim 必须按 batch_claim_identity 拒绝，不READY。
    for scope_root in [
        "/",
        "/synthetic/../escape",
        "/synthetic/./scope",
        "relative/scope",
    ] {
        let controller = Controller::new();
        let approval = Approval {
            requests: 2,
            ..controller.provision("MemoryBadRoot")
        };
        let mut child = controller
            .arm_memory(
                &approval,
                1,
                MemoryVersion::V1,
                MemoryShape::Success,
                Path::new(scope_root),
            )
            .await;
        child.go().await;
        child.rejected(ClaimError::Identity).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_self_declared_external_rollout_fails_closed() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryExternalRollout")
    };
    // 控制根是 /synthetic/scope；正文自声明一个外部根并把所有路径放进去。
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let mut body = memory_body(MemoryVersion::V1);
    body["input"][1]["content"][0]["text"] = json!(
        "synthetic memory request\n- rollout_path: /host-project-outside-the-scope/rollout.jsonl\n- rollout_cwd: /host-project-outside-the-scope"
    );
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    // 旧行为（R42e-R2）会接受正文自声明的根而返回 200：这是本负例的 RED 点。
    assert_eq!(
        status, 422,
        "a rollout path outside the control-bound scope root must fail closed"
    );
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["body_scope_within_scope"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_rollout_at_filesystem_root_fails_closed() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryRootRollout")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // rollout_path 直接挂在文件系统根（父目录是 `/`）：绝不等于控制根。
    let mut body = memory_body(MemoryVersion::V1);
    body["input"][1]["content"][0]["text"] = json!(
        "synthetic memory request\n- rollout_path: /rollout\n- rollout_cwd: /synthetic/scope"
    );
    let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(
        status, 422,
        "a rollout path whose parent is the filesystem root must fail closed"
    );
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["body_scope_within_scope"], json!(false));
    assert_eq!(probe["memory_request_valid"], json!(false));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_workspaces_matrix_on_both_faces() {
    // faces × workspaces 值矩阵：只有「键缺席」与「空 object」合法；
    // 非空 object、数组、标量、坏 JSON 一律 422、matched 不增、对应面 probe false。
    let faces = ["canonical", "header"];
    let values = [
        ("absent", None, true),
        ("empty", Some("{}"), true),
        ("nonempty", Some("{\"/synthetic/scope\":{}}"), false),
        ("array", Some("[]"), false),
        ("scalar", Some("42"), false),
        ("badjson", Some("{not json"), false),
    ];
    for face in faces {
        for (label, raw, legal) in values {
            let controller = Controller::new();
            let approval = Approval {
                requests: 2,
                ..controller.provision("MemoryWsMatrix")
            };
            let mut child = controller
                .arm_memory(
                    &approval,
                    1,
                    MemoryVersion::V1,
                    MemoryShape::Success,
                    Path::new(MEMORY_SCOPE_ROOT),
                )
                .await;
            child.go().await;
            let port = child.ready().await;
            let (_, proof) = child.begin_turn(1, 1).await;
            let payload = match raw {
                Some(raw) => format!("{{\"request_kind\":\"memory\",\"workspaces\":{raw}}}"),
                None => "{\"request_kind\":\"memory\"}".to_string(),
            };
            let mut body = memory_body(MemoryVersion::V1);
            body["client_metadata"]["x-codex-turn-metadata"] = json!(payload.clone());
            let (status, counts) = if face == "header" {
                let (status, _) = raw_memory_request_extra(
                    port,
                    Some(&proof),
                    PLACEHOLDER,
                    &body,
                    &[("x-codex-turn-metadata", payload.as_str())],
                )
                .await;
                (status, child.inspect().await)
            } else {
                let (status, _) = raw_memory_request(port, Some(&proof), PLACEHOLDER, &body).await;
                (status, child.inspect().await)
            };
            child.stopped().await;
            let probe = counts
                .memory_probe
                .clone()
                .expect("the synthetic peer must publish its request shape projection");
            let field = if face == "header" {
                "headers_workspaces_empty"
            } else {
                "client_metadata_workspaces_empty"
            };
            if legal {
                assert_eq!(status, 200, "{face} workspaces={label} must be legal");
                assert_eq!((counts.received, counts.matched), (1, 1));
                assert_eq!(probe[field], json!(true));
            } else {
                assert_eq!(status, 422, "{face} workspaces={label} must fail closed");
                assert_eq!((counts.received, counts.matched), (1, 0));
                assert_eq!(probe[field], json!(false));
                assert_eq!(probe["memory_request_valid"], json!(false));
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn memory_gate_standard_headers_are_not_misflagged() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("MemoryStandardHeaders")
    };
    let mut child = controller
        .arm_memory(
            &approval,
            1,
            MemoryVersion::V1,
            MemoryShape::Success,
            Path::new(MEMORY_SCOPE_ROOT),
        )
        .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    // 普通标准头（accept-language / cache-control）与部署前缀无关：
    // 200、matched 增、headers_unknown_absent 保持 true。
    let (status, _) = raw_memory_request_extra(
        port,
        Some(&proof),
        PLACEHOLDER,
        &memory_body(MemoryVersion::V1),
        &[("accept-language", "en-US"), ("cache-control", "no-cache")],
    )
    .await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 200, "standard headers must not be misflagged");
    assert_eq!((counts.received, counts.matched), (1, 1));
    let probe = counts
        .memory_probe
        .clone()
        .expect("the synthetic peer must publish its request shape projection");
    assert_eq!(probe["headers_unknown_absent"], json!(true));
}

async fn raw_memory_error_type(
    port: NonZeroU16,
    proof: &TurnProof,
    body: &Value,
) -> (u16, Option<String>) {
    let response = raw_memory_request_builder(port, Some(proof), PLACEHOLDER, body)
        .send()
        .await
        .expect("synthetic Memory error response");
    let status = response.status().as_u16();
    let bytes = response.bytes().await.expect("synthetic error body");
    let envelope: Option<Value> = serde_json::from_slice(&bytes).ok();
    (
        status,
        envelope.and_then(|body| body["error"]["type"].as_str().map(str::to_string)),
    )
}

const DIRECT_BUDGET_ORIGIN: &str = "http://127.0.0.1:43123";
const DIRECT_BUDGET_TARGET: &str = "http://127.0.0.1:43123/v1/responses";

fn direct_memory_budget(requests: u8) -> (QualificationBudget, TurnRouteBinding) {
    let profile = match requests {
        1 => Profile::One,
        2 => Profile::Two,
        _ => panic!("unsupported synthetic request profile"),
    };
    let start = BatchStart {
        wire: Wire::Native,
        profile,
        logical_turns: Some(1),
        scenario: UpstreamScenario::MemoryPhase1(MemoryVersion::V1),
        memory_scope_root: Some(PathBuf::from(MEMORY_SCOPE_ROOT)),
    };
    let route = start.route();
    let binding = TurnRouteBinding {
        agent_id: "qualification".into(),
        route_id: format!("qualification-native:{MODEL}"),
        provider_id: route.provider_id,
        inbound_protocol: Protocol::OpenAiResponses,
    };
    (start.budget(DIRECT_BUDGET_ORIGIN).unwrap(), binding)
}

fn direct_route(route: &TurnRouteBinding) -> TurnRouteBinding<&str> {
    TurnRouteBinding {
        agent_id: &route.agent_id,
        route_id: &route.route_id,
        provider_id: &route.provider_id,
        inbound_protocol: route.inbound_protocol,
    }
}

fn direct_memory_body_with_len(target: usize) -> Vec<u8> {
    let mut bytes = format!(r#"{{"model":"{MODEL}"}}"#).into_bytes();
    assert!(target >= bytes.len());
    bytes.resize(target, b' ');
    bytes
}

#[test]
fn memory_gate_real_v1_prompt_size_uses_the_64k_batch_budget() {
    let (budget, route) = direct_memory_budget(2);
    let turn = budget.begin_turn(TurnKey { thread: 1, turn: 1 }).unwrap();
    let mut body = memory_body(MemoryVersion::V1);
    body["model"] = json!(MODEL);
    body["max_output_tokens"] = json!(7);
    body["input"][0]["content"][0]["text"] = json!("p".repeat(30_449));
    let body = serde_json::to_vec(&body).unwrap();
    let body_bytes = body.len() as u64;
    assert!(body_bytes > 8192 && 2 * body_bytes <= 65_536);

    for _ in 0..2 {
        let attempt = budget
            .reserve_for_send_scoped(
                DIRECT_BUDGET_TARGET,
                &reqwest::Method::POST,
                &body,
                Some(turn.proof()),
                Some(direct_route(&route)),
            )
            .unwrap()
            .unwrap();
        attempt.finish_json(
            format!(
                r#"{{"status":"completed","model":"{MODEL}","usage":{{"input_tokens":{body_bytes},"output_tokens":2,"total_tokens":{}}}}}"#,
                body_bytes + 2
            )
            .as_bytes(),
        );
    }
    assert_eq!(
        budget
            .reserve_for_send_scoped(
                DIRECT_BUDGET_TARGET,
                &reqwest::Method::POST,
                &body,
                Some(turn.proof()),
                Some(direct_route(&route)),
            )
            .err(),
        Some(Rejection::Exhausted),
        "the third request must not pass requests=2"
    );

    let reserved = AttemptTotals {
        requests: 1,
        input_tokens: body_bytes,
        output_tokens: 7,
        cost_microusd: 2 * body_bytes + 3 * 7,
    };
    let measured = AttemptTotals {
        requests: 1,
        input_tokens: body_bytes,
        output_tokens: 2,
        cost_microusd: 2 * body_bytes + 3 * 2,
    };
    let settlements = budget.settlements();
    assert_eq!(settlements.len(), 2);
    for settlement in settlements {
        assert_eq!(settlement.reserved, reserved);
        assert_eq!(settlement.outcome, SettlementOutcome::Measured(measured));
    }
    assert_eq!(
        budget.totals(),
        AttemptTotals {
            requests: 2,
            input_tokens: 2 * body_bytes,
            output_tokens: 14,
            cost_microusd: 4 * body_bytes + 3 * 14,
        },
        "reservations must use the synthetic cost formula without refunds"
    );
}

#[test]
fn memory_gate_exact_64k_body_reserves_and_settles() {
    let (budget, route) = direct_memory_budget(1);
    let turn = budget.begin_turn(TurnKey { thread: 1, turn: 1 }).unwrap();
    let body = direct_memory_body_with_len(65_536);
    let attempt = budget
        .reserve_for_send_scoped(
            DIRECT_BUDGET_TARGET,
            &reqwest::Method::POST,
            &body,
            Some(turn.proof()),
            Some(direct_route(&route)),
        )
        .unwrap()
        .unwrap();
    attempt.finish_json(
        format!(
            r#"{{"status":"completed","model":"{MODEL}","usage":{{"input_tokens":65536,"output_tokens":2,"total_tokens":65538}}}}"#
        )
        .as_bytes(),
    );
    assert_eq!(
        budget.totals(),
        AttemptTotals {
            requests: 1,
            input_tokens: 65_536,
            output_tokens: 64,
            cost_microusd: 131_264,
        }
    );
    let settlements = budget.settlements();
    assert_eq!(settlements.len(), 1);
    assert_eq!(
        settlements[0].reserved,
        AttemptTotals {
            requests: 1,
            input_tokens: 65_536,
            output_tokens: 64,
            cost_microusd: 131_264,
        }
    );
    assert_eq!(
        settlements[0].outcome,
        SettlementOutcome::Measured(AttemptTotals {
            requests: 1,
            input_tokens: 65_536,
            output_tokens: 2,
            cost_microusd: 131_078,
        })
    );
}

#[test]
fn memory_gate_over_64k_is_unmetered_with_zero_send_and_zero_debit() {
    let (budget, route) = direct_memory_budget(1);
    let turn = budget.begin_turn(TurnKey { thread: 1, turn: 1 }).unwrap();
    let body = direct_memory_body_with_len(65_537);
    assert_eq!(
        budget
            .reserve_for_send_scoped(
                DIRECT_BUDGET_TARGET,
                &reqwest::Method::POST,
                &body,
                Some(turn.proof()),
                Some(direct_route(&route)),
            )
            .err(),
        Some(Rejection::Unmetered)
    );
    assert_eq!(budget.totals(), AttemptTotals::default());
    assert!(budget.settlements().is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn turn_r40_non_memory_batch_keeps_the_8192_input_limit() {
    let controller = Controller::new();
    let approval = Approval {
        requests: 2,
        ..controller.provision("OrdinaryInputLimit")
    };
    let mut child = controller.arm_turns(&approval, 1).await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let body = json!({
        "model": "kaya/qualification-fixture",
        "stream": true,
        "max_output_tokens": 7,
        "input": [{"type": "message", "role": "user", "content": "p".repeat(30_449)}]
    });
    assert!(serde_json::to_vec(&body).unwrap().len() > 8192);
    assert_eq!(
        raw_memory_error_type(port, &proof, &body).await,
        (
            429,
            Some("kaya_gateway_qualification_budget_exhausted".into())
        )
    );
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!((counts.received, counts.matched), (0, 0));
    assert_eq!(counts.peer_bytes, [0, 0]);
    assert!(counts.settlements.is_empty());
    assert_eq!(counts.totals, [0; 4]);
}

// ── R6B：Memory Phase 2 合成上游的闸自验 ──────────────────────────────────────
//
// 这些用例只验 Phase 2 合成上游契约：真实 memory_consolidation 回合元数据、
// workspaces 恰好对应该 scope 私有 memory root、固定 fixture_echo 工具闭集、
// 两轮真实往返与预算边界。不运行真实 CodexThread，也不宣称巩固行为。

/// Phase 2 回合元数据 payload：真实 consolidation 标记 + workspaces 投影。
fn phase2_turn_metadata(version: MemoryVersion) -> String {
    let root = phase2_root_string(version);
    json!({
        "request_kind": "turn",
        "thread_source": "memory_consolidation",
        "turn_trigger": "memory_consolidation",
        "workspaces": {root: {}}
    })
    .to_string()
}

fn phase2_root_string(version: MemoryVersion) -> String {
    let directory = match version {
        MemoryVersion::V1 => "memories",
        MemoryVersion::V2 => "memories_v2",
    };
    format!("{MEMORY_SCOPE_ROOT}/{directory}")
}

/// 合法的 Phase 2 请求体（第 0 次请求）：developer+user、工具闭集、必需元数据。
fn phase2_body(version: MemoryVersion) -> Value {
    json!({
        "model": "kaya/qualification-fixture",
        "stream": true,
        "tools": [peer_tool_json()],
        "input": [
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"synthetic consolidation base instructions"}]},
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"synthetic permissions instructions"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"synthetic environment context"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"consolidate memories in /synthetic/scope/memories (private memory root)"}]}
        ],
        "client_metadata": phase2_client_metadata(version),
    })
}

fn phase2_client_metadata(version: MemoryVersion) -> Value {
    json!({
        "x-codex-installation-id": "synthetic-installation",
        "session_id": "synthetic-session",
        "thread_id": "synthetic-thread",
        "x-codex-window-id": "synthetic-window",
        "turn_id": "synthetic-turn",
        "root_turn_id": "synthetic-root-turn",
        "x-codex-turn-metadata": phase2_turn_metadata(version)
    })
}

/// 与上游真实序列化一致的 fixture_echo 工具定义（多余键不影响闭集判定）。
fn peer_tool_json() -> Value {
    json!({
        "type": "function",
        "name": peer::TOOL,
        "description": "Write one bounded memory artifact of the fixed consolidation closure.",
        "strict": false,
        "parameters": peer::parameters(),
    })
}

/// 第 1 次请求：developer+user 之后携带真实 function_call 与 function_call_output。
fn phase2_followup_body(version: MemoryVersion) -> Value {
    let mut body = phase2_body(version);
    let input = body["input"].as_array().unwrap().clone();
    let mut items = input;
    items.push(peer::responses_call());
    items.push(json!({
        "type": "function_call_output",
        "call_id": peer::CALL_ID,
        "output": peer::OUTPUT
    }));
    body["input"] = Value::Array(items);
    body
}

/// 带 consolidation 回合元数据与必需头发起一次 Phase 2 请求，返回 (状态, SSE 事件)。
async fn phase2_request(
    port: NonZeroU16,
    proof: Option<&TurnProof>,
    token: &str,
    version: MemoryVersion,
    body: &Value,
) -> (u16, Vec<Value>) {
    phase2_request_with_meta(port, proof, token, version, body, None).await
}

/// [`phase2_request`] 的负例通道：覆盖回合元数据头（必填头仍齐）。
async fn phase2_request_with_meta(
    port: NonZeroU16,
    proof: Option<&TurnProof>,
    token: &str,
    version: MemoryVersion,
    body: &Value,
    metadata_header: Option<String>,
) -> (u16, Vec<Value>) {
    let mut headers = HeaderMap::new();
    if let Some(proof) = proof {
        headers.append(TURN_HEADER, proof.header_value());
    }
    headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_str(&metadata_header.unwrap_or_else(|| phase2_turn_metadata(version)))
            .unwrap(),
    );
    for (name, value) in [
        ("originator", "synthetic-originator"),
        ("session-id", "synthetic-session"),
        ("thread-id", "synthetic-thread"),
        ("x-client-request-id", "synthetic-client-request"),
        ("x-codex-window-id", "synthetic-window"),
    ] {
        headers.insert(name, HeaderValue::from_str(value).unwrap());
    }
    let request = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
        .post(format!("http://127.0.0.1:{port}{RESPONSES}"))
        .headers(headers)
        .header("x-api-key", token)
        .json(body);
    send_memory_request(request).await
}

const PHASE2_PROBE_TRUE_FIELDS: [&str; 16] = [
    "head",
    "model",
    "other_absent",
    "stream_ok",
    "tools_closed",
    "items_ok",
    "call_output_ok",
    "client_metadata_required_present",
    "client_metadata_root_turn_id_present",
    "client_metadata_forbidden_absent",
    "client_metadata_unknown_absent",
    "metadata_consolidation",
    "workspaces_exact",
    "headers_required_present",
    "headers_forbidden_absent",
    "body_scope_within_scope",
];

async fn arm_phase2(
    controller: &Controller,
    run_id: &str,
    version: MemoryVersion,
    shape: MemoryShape,
    requests: u8,
) -> Process {
    let approval = Approval {
        requests,
        ..controller.provision(run_id)
    };
    let mut child = Process::spawn(&controller.root, true);
    child
        .send(Command::ApproveMemoryPhase2 {
            approval,
            logical_turns: 1,
            version,
            shape,
            scope_root: PathBuf::from(MEMORY_SCOPE_ROOT),
        })
        .await;
    assert_eq!(child.recv().await, Some(Reply::Armed));
    child
}

/// 合法两轮真实到达 peer：第 0 次 function_call、第 1 次 completed，全部 probe
/// 为真，两次 attempt 都真实结算。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_gate_two_round_trip_reaches_peer_and_settles() {
    for version in [MemoryVersion::V1, MemoryVersion::V2] {
        let controller = Controller::new();
        let mut child = arm_phase2(
            &controller,
            "Phase2Positive",
            version,
            MemoryShape::Success,
            2,
        )
        .await;
        child.go().await;
        let port = child.ready().await;
        let (ordinal, proof) = child.begin_turn(1, 1).await;
        assert_eq!(ordinal, 1);

        let (status, events) = phase2_request(
            port,
            Some(&proof),
            PLACEHOLDER,
            version,
            &phase2_body(version),
        )
        .await;
        assert_eq!(status, 200, "a legal phase-2 request must reach the peer");
        assert_eq!(count_of(&events, "response.output_item.done"), 1);
        assert_eq!(count_of(&events, "response.completed"), 1);
        assert_eq!(count_of(&events, "response.incomplete"), 0);
        let call = &events
            .iter()
            .find(|event| event["type"] == "response.output_item.done")
            .unwrap()["item"];
        assert!(
            call["type"] == "function_call"
                && call["name"] == peer::TOOL
                && call["call_id"] == peer::CALL_ID,
            "the fixed fixture_echo call shape must arrive verbatim"
        );

        let (status, events) = phase2_request(
            port,
            Some(&proof),
            PLACEHOLDER,
            version,
            &phase2_followup_body(version),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(count_of(&events, "response.completed"), 1);

        let counts = child.inspect().await;
        assert_eq!(
            (counts.received, counts.matched),
            (2, 2),
            "both attempts must reach the peer with the strict shape"
        );
        let probe = counts
            .memory_phase2_probe
            .clone()
            .expect("the peer must publish the phase-2 request shape");
        for field in PHASE2_PROBE_TRUE_FIELDS {
            assert_eq!(
                probe[field],
                json!(true),
                "the peer saw an unexpected phase-2 request shape: {field}"
            );
        }
        assert_eq!(probe["memory_phase2_request_valid"], json!(true));
        assert_eq!(probe["body_scope_outside_count"], json!(0));
        assert!(
            counts.memory_probe.is_none(),
            "phase 2 must not publish the phase-1 probe field"
        );
        assert_eq!(counts.settlements.len(), 2);
        assert!(
            counts.settlements.iter().all(|row| row.measured.is_some()),
            "both settled attempts must be measured"
        );
        child.finish_turn(1).await;
        child.stopped().await;
    }
}

/// 停滞形态（Task 6C1）：第 0 次请求正常 completed（固定 function_call），第 1 次
/// 请求收到真实 function_call_output 后保持未完成——不补 `response.completed`，
/// 断开后该 attempt 结算 unknown，绝无虚假 measured success；批次停机有界回收。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_stall_holds_second_attempt_and_settles_unknown() {
    for version in [MemoryVersion::V1, MemoryVersion::V2] {
        let controller = Controller::new();
        let mut child =
            arm_phase2(&controller, "Phase2Stall", version, MemoryShape::Stall, 2).await;
        child.go().await;
        let port = child.ready().await;
        let (ordinal, proof) = child.begin_turn(1, 1).await;
        assert_eq!(ordinal, 1);

        // 第 0 次请求：固定 function_call + completed（agent 产生第一次工具调用）。
        let (status, events) = phase2_request(
            port,
            Some(&proof),
            PLACEHOLDER,
            version,
            &phase2_body(version),
        )
        .await;
        assert_eq!(status, 200, "the first stalled-batch attempt must complete");
        assert_eq!(count_of(&events, "response.completed"), 1);

        // 第 1 次请求：真实 function_call_output 到达 peer 后保持未完成。
        let stalled = phase2_stall_request(port, &proof, version).await;
        if let Ok((status, events)) = stalled {
            // 即使外层读到 200，停滞流也绝不允许出现正常终局。
            assert_eq!(status, 200);
            assert_eq!(
                count_of(&events, "response.completed"),
                0,
                "a stalled attempt must never fabricate a completed terminal"
            );
        }

        // attempt 1 必须显式结算为 Unknown：没有任何虚假 measured success，
        // 且后续预留请求必须被闸口以 MeasurementUnknown 拒绝、零上游到达。
        let counts = poll_phase2_counts(&mut child, 2, SettlementStatus::Unknown).await;
        assert_eq!(
            (counts.received, counts.matched),
            (2, 2),
            "both attempts must reach the peer with the strict shape"
        );
        assert_eq!(counts.settlements.len(), 2);
        assert_eq!(counts.settlements[0].status, SettlementStatus::Measured);
        assert!(
            counts.settlements[0].measured.is_some(),
            "the first attempt really completed and must be measured"
        );
        assert_eq!(counts.settlements[1].status, SettlementStatus::Unknown);
        assert!(
            counts.settlements[1].measured.is_none(),
            "a stalled attempt must settle unknown, never a measured success"
        );
        let probe = counts
            .memory_phase2_probe
            .clone()
            .expect("the peer must publish the phase-2 request shape");
        assert_eq!(probe["memory_phase2_request_valid"], json!(true));

        let (rej_status, rej_code) =
            raw_memory_error_type(port, &proof, &phase2_body(version)).await;
        assert_eq!(
            (rej_status, rej_code.as_deref()),
            (
                503,
                Some("kaya_gateway_qualification_budget_measurement_unknown")
            ),
            "subsequent reservation after Unknown settlement must reject with MeasurementUnknown"
        );
        let after_counts = child.inspect().await;
        assert_eq!(
            (after_counts.received, after_counts.matched),
            (2, 2),
            "MeasurementUnknown rejection must not forward to the peer"
        );

        child.finish_turn(1).await;
        child.stopped().await;
    }
}

/// 停滞批次的有界结算轮询：等待被断开/取消的 attempt 显式结算为目标状态；
/// 绝不推进任何游标或伪造 measured 值。
async fn poll_phase2_counts(
    child: &mut Process,
    want_settlements: usize,
    expected_last_status: SettlementStatus,
) -> Counts {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let counts = child.inspect().await;
        if counts.settlements.len() >= want_settlements
            && counts
                .settlements
                .get(want_settlements - 1)
                .is_some_and(|row| row.status == expected_last_status)
        {
            return counts;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the stalled attempt never settled as {expected_last_status:?} within the bounded window"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 停滞请求通道：与 [`phase2_request`] 同头同体，但返回原始结果——停滞流
/// 以客户端超时/断开收尾，绝不在 200 上给出 completed。
async fn phase2_stall_request(
    port: NonZeroU16,
    proof: &TurnProof,
    version: MemoryVersion,
) -> Result<(u16, Vec<Value>), ()> {
    let mut headers = HeaderMap::new();
    headers.append(TURN_HEADER, proof.header_value());
    headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_str(&phase2_turn_metadata(version)).unwrap(),
    );
    for (name, value) in [
        ("originator", "synthetic-originator"),
        ("session-id", "synthetic-session"),
        ("thread-id", "synthetic-thread"),
        ("x-client-request-id", "synthetic-client-request"),
        ("x-codex-window-id", "synthetic-window"),
    ] {
        headers.insert(name, HeaderValue::from_str(value).unwrap());
    }
    let request = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
        .post(format!("http://127.0.0.1:{port}{RESPONSES}"))
        .headers(headers)
        .header("x-api-key", PLACEHOLDER)
        .json(&phase2_followup_body(version));
    let mut response = request.send().await.map_err(|_| ())?;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(_) => return Err(()),
        }
    }
    let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
    let events = text
        .split_terminator("\n\n")
        .filter_map(|frame| {
            let data = frame
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                return None;
            }
            Some(serde_json::from_str(&data).expect("invalid synthetic SSE frame"))
        })
        .collect();
    Ok((status, events))
}

/// 回合元数据不是真实 memory_consolidation：422，probe 标记 metadata_consolidation。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_gate_wrong_turn_metadata_rejected() {
    let controller = Controller::new();
    let mut child = arm_phase2(
        &controller,
        "Phase2BadMeta",
        MemoryVersion::V1,
        MemoryShape::Success,
        2,
    )
    .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let mut body = phase2_body(MemoryVersion::V1);
    let mut metadata = phase2_client_metadata(MemoryVersion::V1);
    let wrong_meta = json!({
        "request_kind": "turn",
        "thread_source": "turn",
        "turn_trigger": "turn",
        "workspaces": {phase2_root_string(MemoryVersion::V1): {}}
    })
    .to_string();
    metadata["x-codex-turn-metadata"] = json!(wrong_meta.clone());
    body["client_metadata"] = metadata;
    let (status, _) = phase2_request_with_meta(
        port,
        Some(&proof),
        PLACEHOLDER,
        MemoryVersion::V1,
        &body,
        Some(wrong_meta),
    )
    .await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 422);
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_phase2_probe
        .expect("phase-2 probe must publish");
    assert_eq!(probe["workspaces_exact"], json!(true));
    assert_eq!(probe["metadata_consolidation"], json!(false));
    assert_eq!(probe["memory_phase2_request_valid"], json!(false));
}

/// workspaces 不是恰好该 scope 的私有 memory root：422，probe 标记 workspaces_exact。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_gate_wrong_workspaces_rejected() {
    for (label, version, workspaces) in [
        ("empty", MemoryVersion::V1, json!({})),
        (
            "two-roots",
            MemoryVersion::V1,
            json!({phase2_root_string(MemoryVersion::V1): {}, "/other/project": {}}),
        ),
        (
            "v2-shape-on-v1",
            MemoryVersion::V1,
            json!({phase2_root_string(MemoryVersion::V2): {}}),
        ),
    ] {
        let controller = Controller::new();
        let mut child = arm_phase2(
            &controller,
            &format!("Phase2Ws{label}"),
            version,
            MemoryShape::Success,
            2,
        )
        .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let mut body = phase2_body(version);
        let mut metadata = phase2_client_metadata(version);
        let wrong_meta = json!({
            "request_kind": "turn",
            "thread_source": "memory_consolidation",
            "turn_trigger": "memory_consolidation",
            "workspaces": workspaces
        })
        .to_string();
        metadata["x-codex-turn-metadata"] = json!(wrong_meta);
        body["client_metadata"] = metadata;
        let (status, _) = phase2_request(port, Some(&proof), PLACEHOLDER, version, &body).await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(status, 422, "workspaces violation {label} must be rejected");
        assert_eq!((counts.received, counts.matched), (1, 0));
        let probe = counts
            .memory_phase2_probe
            .expect("phase-2 probe must publish");
        assert_eq!(probe["metadata_consolidation"], json!(true), "case {label}");
        assert_eq!(probe["workspaces_exact"], json!(false), "case {label}");
        assert_eq!(probe["memory_phase2_request_valid"], json!(false));
    }
}

/// 工具闭集被扩项或改名：422，probe 标记 tools_closed。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_gate_tool_closure_rejected() {
    for (label, tools) in [
        (
            "extra-tool",
            json!([peer_tool_json(), {"type":"function","name":"shell","parameters":peer::parameters()}]),
        ),
        (
            "renamed",
            json!([{"type":"function","name":"fixture_echo_other","parameters":peer::parameters()}]),
        ),
        ("empty", json!([])),
    ] {
        let controller = Controller::new();
        let mut child = arm_phase2(
            &controller,
            &format!("Phase2Tool{label}"),
            MemoryVersion::V2,
            MemoryShape::Success,
            2,
        )
        .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let mut body = phase2_body(MemoryVersion::V2);
        body["tools"] = tools;
        let (status, _) =
            phase2_request(port, Some(&proof), PLACEHOLDER, MemoryVersion::V2, &body).await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(
            status, 422,
            "tool closure violation {label} must be rejected"
        );
        assert_eq!((counts.received, counts.matched), (1, 0));
        let probe = counts
            .memory_phase2_probe
            .expect("phase-2 probe must publish");
        assert_eq!(probe["tools_closed"], json!(false), "case {label}");
        assert_eq!(probe["memory_phase2_request_valid"], json!(false));
    }
}

/// 第 1 次请求缺真实 function_call_output：422，probe 标记 call_output_ok。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_gate_followup_missing_call_output_rejected() {
    let controller = Controller::new();
    let mut child = arm_phase2(
        &controller,
        "Phase2NoOutput",
        MemoryVersion::V1,
        MemoryShape::Success,
        2,
    )
    .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let (status, _) = phase2_request(
        port,
        Some(&proof),
        PLACEHOLDER,
        MemoryVersion::V1,
        &phase2_body(MemoryVersion::V1),
    )
    .await;
    assert_eq!(status, 200, "the legal first attempt must reach the peer");
    let mut body = phase2_followup_body(MemoryVersion::V1);
    let items = body["input"].as_array().unwrap().clone();
    let mut trimmed = items;
    trimmed.pop();
    body["input"] = Value::Array(trimmed);
    let (status, _) =
        phase2_request(port, Some(&proof), PLACEHOLDER, MemoryVersion::V1, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 422);
    assert_eq!((counts.received, counts.matched), (2, 1));
    let probe = counts
        .memory_phase2_probe
        .expect("phase-2 probe must publish");
    assert_eq!(probe["call_output_ok"], json!(false));
    assert_eq!(probe["items_ok"], json!(false));
    assert_eq!(probe["memory_phase2_request_valid"], json!(false));
}

/// 正文携带其它项目根：422，probe 计数越界路径。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_gate_out_of_scope_body_path_rejected() {
    let controller = Controller::new();
    let mut child = arm_phase2(
        &controller,
        "Phase2Scope",
        MemoryVersion::V1,
        MemoryShape::Success,
        2,
    )
    .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let mut body = phase2_body(MemoryVersion::V1);
    body["input"][1]["content"][0]["text"] =
        json!("consolidate /other/project/secret notes into the memory root");
    let (status, _) =
        phase2_request(port, Some(&proof), PLACEHOLDER, MemoryVersion::V1, &body).await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 422);
    assert_eq!((counts.received, counts.matched), (1, 0));
    let probe = counts
        .memory_phase2_probe
        .expect("phase-2 probe must publish");
    assert_eq!(probe["body_scope_within_scope"], json!(false));
    assert!(probe["body_scope_outside_count"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(probe["memory_phase2_request_valid"], json!(false));
}

/// 两轮之后的第三次请求：预算闸拒发，零新发送、零新借记。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_gate_over_budget_is_zero_send_and_zero_debit() {
    let controller = Controller::new();
    let mut child = arm_phase2(
        &controller,
        "Phase2Budget",
        MemoryVersion::V1,
        MemoryShape::Success,
        2,
    )
    .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    for round in 0..2 {
        let body = if round == 0 {
            phase2_body(MemoryVersion::V1)
        } else {
            phase2_followup_body(MemoryVersion::V1)
        };
        let (status, events) =
            phase2_request(port, Some(&proof), PLACEHOLDER, MemoryVersion::V1, &body).await;
        assert_eq!(status, 200);
        assert_eq!(count_of(&events, "response.completed"), 1);
    }
    let before = child.inspect().await;
    let (status, _) = phase2_request(
        port,
        Some(&proof),
        PLACEHOLDER,
        MemoryVersion::V1,
        &phase2_followup_body(MemoryVersion::V1),
    )
    .await;
    let after = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 429, "an exhausted phase-2 budget must not forward");
    assert_eq!((after.received, after.matched), (2, 2), "no new peer send");
    assert_eq!(after.totals[0], 2, "no extra request is reserved");
    assert_eq!(
        before.totals, after.totals,
        "no extra debit after exhaustion"
    );
    assert_eq!(after.settlements.len(), 2);
}

/// Phase 2 错误形态：请求形状合法但上游终局为 incomplete(content_filter)，
/// 只记 upstream_error、零 matched、settlement 无 measured。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_gate_error_shape_settles_unknown() {
    let controller = Controller::new();
    let mut child = arm_phase2(
        &controller,
        "Phase2Error",
        MemoryVersion::V1,
        MemoryShape::Error,
        2,
    )
    .await;
    child.go().await;
    let port = child.ready().await;
    let (_, proof) = child.begin_turn(1, 1).await;
    let (status, events) = phase2_request(
        port,
        Some(&proof),
        PLACEHOLDER,
        MemoryVersion::V1,
        &phase2_body(MemoryVersion::V1),
    )
    .await;
    let counts = child.inspect().await;
    child.stopped().await;
    assert_eq!(status, 200, "a valid-shaped request still reaches the peer");
    assert_eq!(count_of(&events, "response.completed"), 0);
    assert_eq!(count_of(&events, "response.incomplete"), 1);
    assert_eq!((counts.received, counts.matched), (1, 1));
    assert_eq!(counts.settlements.len(), 1);
    assert!(
        counts.settlements[0].measured.is_none(),
        "an incomplete terminal must settle unknown"
    );
    let probe = counts
        .memory_phase2_probe
        .expect("phase-2 probe must publish");
    assert_eq!(probe["memory_phase2_request_valid"], json!(true));
}

/// 回合空闲窗口口径回归（R1）：只有 MemoryPhase2Stall 使用长空闲窗口
/// （停滞批次按生命周期给足）；普通批次与 Memory Phase 1 / Phase 2 其它
/// 形态一律保持 10s 有界窗口，绝不被放宽。
#[test]
fn turn_idle_wait_only_applies_to_memory_phase2_stall() {
    use super::control::{turn_idle_wait, CONTROL_WAIT};
    use std::time::Duration;
    const IDLE: Duration = Duration::from_secs(300);
    for version in [MemoryVersion::V1, MemoryVersion::V2] {
        let scenarios = [
            (UpstreamScenario::Success, false),
            (UpstreamScenario::ToolRoundtrip, false),
            (UpstreamScenario::Error, false),
            (UpstreamScenario::Truncated, false),
            (UpstreamScenario::NullReasoning, false),
            (UpstreamScenario::LongHistory, false),
            (UpstreamScenario::Compaction, false),
            (UpstreamScenario::MemoryPhase1(version), false),
            (UpstreamScenario::MemoryPhase1Interrupted(version), false),
            (UpstreamScenario::MemoryPhase1Error(version), false),
            (UpstreamScenario::MemoryPhase2(version), false),
            (UpstreamScenario::MemoryPhase2Interrupted(version), false),
            (UpstreamScenario::MemoryPhase2Error(version), false),
            (UpstreamScenario::MemoryPhase2Stall(version), true),
        ];
        for (scenario, is_stall) in scenarios {
            assert_eq!(
                turn_idle_wait(scenario),
                if is_stall { IDLE } else { CONTROL_WAIT },
                "unexpected turn idle window (stall = {is_stall})"
            );
        }
    }
}

/// Phase 2 负例通道：在合法必需头基础上覆盖指定 HTTP 头（用于单面漂移与身份投影回归）。
async fn phase2_request_extra(
    port: NonZeroU16,
    proof: Option<&TurnProof>,
    token: &str,
    version: MemoryVersion,
    body: &Value,
    extra: &[(&str, &str)],
) -> (u16, Vec<Value>) {
    let mut headers = HeaderMap::new();
    if let Some(proof) = proof {
        headers.append(TURN_HEADER, proof.header_value());
    }
    headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_str(&phase2_turn_metadata(version)).unwrap(),
    );
    for (name, value) in [
        ("originator", "synthetic-originator"),
        ("session-id", "synthetic-session"),
        ("thread-id", "synthetic-thread"),
        ("x-client-request-id", "synthetic-client-request"),
        ("x-codex-window-id", "synthetic-window"),
    ] {
        headers.insert(name, HeaderValue::from_str(value).unwrap());
    }
    for (name, value) in extra {
        headers.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("synthetic header name"),
            HeaderValue::from_str(value).expect("synthetic header value"),
        );
    }
    let request = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
        .post(format!("http://127.0.0.1:{port}{RESPONSES}"))
        .headers(headers)
        .header("x-api-key", token)
        .json(body);
    send_memory_request(request).await
}

// ── #38：Memory Phase 1 / Phase 2 严格正文 schema 闭集与全量字符串叶子越界扫描 ──

/// #38：Phase 1 拒绝字符串 `content`、非 `input_text` 分片（`input_image`/`image_url`）、
/// `input_text`/消息项上的额外键或嵌套对象、越界 `instructions` 与未知顶层键，
/// 且即使 schema 失败也会准确统计 `outside_count`。
#[tokio::test(flavor = "current_thread")]
async fn memory_gate_strict_schema_rejects_string_content_non_text_parts_and_extra_keys() {
    let mut string_content_outside = memory_body(MemoryVersion::V1);
    string_content_outside["input"][1]["content"] = json!(
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope\n/other/project"
    );

    let mut string_content_in_scope = memory_body(MemoryVersion::V1);
    string_content_in_scope["input"][1]["content"] = json!(
        "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope"
    );

    let mut input_image_outside = memory_body(MemoryVersion::V1);
    input_image_outside["input"][1]["content"] = json!([
        {
            "type": "input_text",
            "text": "synthetic memory request\n- rollout_path: /synthetic/scope/rollout\n- rollout_cwd: /synthetic/scope"
        },
        {
            "type": "input_image",
            "image_url": "/other/project/pic.png"
        }
    ]);

    let mut input_text_extra_outside = memory_body(MemoryVersion::V1);
    input_text_extra_outside["input"][1]["content"][0]["extra"] = json!("/other/project/leak");

    let mut message_nested_extra_outside = memory_body(MemoryVersion::V1);
    message_nested_extra_outside["input"][1]["extra"] = json!({
        "nested": ["/other/project/secret"]
    });

    let mut instructions_outside = memory_body(MemoryVersion::V1);
    instructions_outside["instructions"] = json!("inspect /other/project/secret before summary");

    let mut unknown_top_outside = memory_body(MemoryVersion::V1);
    unknown_top_outside["unexpected_top_level"] = json!({"leak": "/other/project/secret"});

    let mut unknown_top_benign = memory_body(MemoryVersion::V1);
    unknown_top_benign["unexpected_top_level"] = json!("benign");

    for (label, body, expect_outside) in [
        ("string-content-outside", string_content_outside, true),
        ("string-content-in-scope", string_content_in_scope, false),
        ("input-image-outside", input_image_outside, true),
        ("input-text-extra-outside", input_text_extra_outside, true),
        (
            "message-nested-extra-outside",
            message_nested_extra_outside,
            true,
        ),
        ("instructions-outside", instructions_outside, true),
        ("unknown-top-outside", unknown_top_outside, true),
        ("unknown-top-benign", unknown_top_benign, false),
    ] {
        let (status, counts) = memory_body_request(body).await;
        assert_eq!(status, 422, "{label} must fail closed with 422");
        assert_eq!((counts.received, counts.matched), (1, 0), "{label}");
        let probe = counts.memory_probe.expect("zero-content scope probe");
        assert_eq!(
            probe["body_scope_within_scope"],
            json!(false),
            "{label}: within must be false"
        );
        assert_eq!(
            probe["memory_request_valid"],
            json!(false),
            "{label}: valid_shape must be false"
        );
        if expect_outside {
            assert!(
                probe["body_scope_outside_count"].as_u64().unwrap_or(0) >= 1,
                "{label}: outside_count must capture out-of-bounds path"
            );
        }
    }
}

/// #38：Phase 1 未知 `content` 结构（`{}` / `42` / 空数组 / 未知 part type）即使并存合法
/// scope 内路径也一律 422；同时合法顶层 `instructions` 保持 200 放行。
#[tokio::test(flavor = "current_thread")]
async fn memory_gate_rejects_unknown_content_structures_and_admits_benign_instructions() {
    for (label, bad_content) in [
        ("empty-object", json!({})),
        ("number", json!(42)),
        ("empty-array", json!([])),
        (
            "unknown-part-type",
            json!([{"type": "unknown_part", "data": "benign"}]),
        ),
    ] {
        let mut body = memory_body(MemoryVersion::V1);
        body["input"][0]["content"] = bad_content;
        let (status, counts) = memory_body_request(body).await;
        assert_eq!(status, 422, "{label} must fail closed");
        assert_eq!((counts.received, counts.matched), (1, 0), "{label}");
        let probe = counts.memory_probe.expect("zero-content scope probe");
        assert_eq!(probe["body_scope_within_scope"], json!(false), "{label}");
        assert_eq!(probe["memory_request_valid"], json!(false), "{label}");
    }

    // 合法顶层 instructions 不含越界路径时仍正常 200。
    let mut benign = memory_body(MemoryVersion::V1);
    benign["instructions"] = json!("benign base system instructions without host paths");
    let (status, counts) = memory_body_request(benign).await;
    assert_eq!(
        status, 200,
        "benign allowed top-level instructions must pass"
    );
    assert_eq!((counts.received, counts.matched), (1, 1));
    let probe = counts.memory_probe.expect("zero-content scope probe");
    assert_eq!(probe["body_scope_within_scope"], json!(true));
    assert_eq!(probe["memory_request_valid"], json!(true));
}

/// #38：Phase 2 拒绝字符串 `content`、消息额外嵌套字段、`instructions` 越界路径、
/// 未知 `content` 结构，以及第 1 次请求中 `function_call` / `function_call_output` 的额外键。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_gate_strict_schema_rejects_extra_keys_unknown_content_and_instructions() {
    let mut string_content = phase2_body(MemoryVersion::V1);
    string_content["input"][3]["content"] =
        json!("consolidate /synthetic/scope/memories and /other/project");

    let mut message_extra = phase2_body(MemoryVersion::V1);
    message_extra["input"][3]["extra"] = json!({"nested": ["/other/project/secret"]});

    let mut instructions_outside = phase2_body(MemoryVersion::V1);
    instructions_outside["instructions"] = json!("read /other/project/secret before consolidating");

    let mut unknown_obj = phase2_body(MemoryVersion::V1);
    unknown_obj["input"][0]["content"] = json!({});

    let mut unknown_num = phase2_body(MemoryVersion::V1);
    unknown_num["input"][0]["content"] = json!(42);

    let mut unknown_part = phase2_body(MemoryVersion::V1);
    unknown_part["input"][0]["content"] = json!([{"type": "unknown_part", "text": "benign"}]);

    for (idx, (label, body, expect_outside)) in [
        ("string-content", string_content, true),
        ("message-extra", message_extra, true),
        ("instructions-outside", instructions_outside, true),
        ("unknown-obj", unknown_obj, false),
        ("unknown-num", unknown_num, false),
        ("unknown-part", unknown_part, false),
    ]
    .into_iter()
    .enumerate()
    {
        let controller = Controller::new();
        let mut child = arm_phase2(
            &controller,
            &format!("Phase2Schema{idx}"),
            MemoryVersion::V1,
            MemoryShape::Success,
            2,
        )
        .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let (status, _) =
            phase2_request(port, Some(&proof), PLACEHOLDER, MemoryVersion::V1, &body).await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(status, 422, "phase2 {label} must fail closed");
        assert_eq!((counts.received, counts.matched), (1, 0), "{label}");
        let probe = counts
            .memory_phase2_probe
            .expect("phase-2 probe must publish");
        assert_eq!(probe["body_scope_within_scope"], json!(false), "{label}");
        assert_eq!(
            probe["memory_phase2_request_valid"],
            json!(false),
            "{label}"
        );
        if expect_outside {
            assert!(
                probe["body_scope_outside_count"].as_u64().unwrap_or(0) >= 1,
                "phase2 {label} must count out-of-bounds path"
            );
        }
    }

    // 第 1 次请求：function_call 与 function_call_output 携带额外嵌套越界键一律 422。
    for (idx, (label, item_index)) in [("function-call-extra", 4usize), ("call-output-extra", 5)]
        .into_iter()
        .enumerate()
    {
        let controller = Controller::new();
        let mut child = arm_phase2(
            &controller,
            &format!("Phase2FollowupExtra{idx}"),
            MemoryVersion::V1,
            MemoryShape::Success,
            2,
        )
        .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let (status, _) = phase2_request(
            port,
            Some(&proof),
            PLACEHOLDER,
            MemoryVersion::V1,
            &phase2_body(MemoryVersion::V1),
        )
        .await;
        assert_eq!(status, 200, "round 0 must succeed before testing {label}");

        let mut followup = phase2_followup_body(MemoryVersion::V1);
        followup["input"][item_index]["extra"] = json!({"nested": "/other/project/leak"});
        let (status, _) = phase2_request(
            port,
            Some(&proof),
            PLACEHOLDER,
            MemoryVersion::V1,
            &followup,
        )
        .await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(status, 422, "{label} must fail closed");
        assert_eq!((counts.received, counts.matched), (2, 1), "{label}");
        let probe = counts
            .memory_phase2_probe
            .expect("phase-2 probe must publish");
        assert_eq!(probe["call_output_ok"], json!(false), "{label}");
        assert_eq!(probe["body_scope_within_scope"], json!(false), "{label}");
        assert!(
            probe["body_scope_outside_count"].as_u64().unwrap_or(0) >= 1,
            "{label} must capture out-of-bounds path"
        );
        assert_eq!(
            probe["memory_phase2_request_valid"],
            json!(false),
            "{label}"
        );
    }
}

// ── #39：回合元数据非 object fail-closed、双面字段与身份投影一致性 ─────────────

/// #39(a)：canonical 或 header 的 `x-codex-turn-metadata` 为非 object JSON
/// （`"[]"` / `"null"` / `"42"` / `"\"x\""`）时，Phase 1 与 Phase 2 一律 422 且
/// `workspaces_empty` / `workspaces_exact` 恒为 `false`。
#[tokio::test(flavor = "current_thread")]
async fn memory_gate_non_object_turn_metadata_rejected_on_both_faces() {
    let non_objects = ["[]", "null", "42", "\"x\""];

    for (idx, raw) in non_objects.iter().enumerate() {
        // Phase 1 canonical 非 object（header 保持合法）。
        let mut canonical_body = memory_body(MemoryVersion::V1);
        canonical_body["client_metadata"]["x-codex-turn-metadata"] = json!(*raw);
        let (status, counts) = memory_body_request(canonical_body).await;
        assert_eq!(status, 422, "phase1 canonical non-object {raw} must be 422");
        assert_eq!((counts.received, counts.matched), (1, 0));
        let probe = counts.memory_probe.expect("phase1 probe");
        assert_eq!(
            probe["client_metadata_workspaces_empty"],
            json!(false),
            "phase1 canonical non-object {raw}"
        );
        assert_eq!(probe["meta_kind"], json!(false));
        assert_eq!(probe["memory_request_valid"], json!(false));

        // Phase 1 header 非 object（canonical 保持合法）。
        let controller = Controller::new();
        let approval = Approval {
            requests: 2,
            ..controller.provision(&format!("MemNonObjHdr{idx}"))
        };
        let mut child = controller
            .arm_memory(
                &approval,
                1,
                MemoryVersion::V1,
                MemoryShape::Success,
                Path::new(MEMORY_SCOPE_ROOT),
            )
            .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let (status, _) = raw_memory_request_extra(
            port,
            Some(&proof),
            PLACEHOLDER,
            &memory_body(MemoryVersion::V1),
            &[("x-codex-turn-metadata", *raw)],
        )
        .await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(status, 422, "phase1 header non-object {raw} must be 422");
        assert_eq!((counts.received, counts.matched), (1, 0));
        let probe = counts.memory_probe.expect("phase1 probe");
        assert_eq!(
            probe["headers_workspaces_empty"],
            json!(false),
            "phase1 header non-object {raw}"
        );
        assert_eq!(probe["meta_kind"], json!(false));
        assert_eq!(probe["memory_request_valid"], json!(false));

        // Phase 2 canonical 非 object 与 header 非 object。
        for (face_idx, face) in ["canonical", "header"].into_iter().enumerate() {
            let controller = Controller::new();
            let mut child = arm_phase2(
                &controller,
                &format!("Phase2NonObj{idx}_{face_idx}"),
                MemoryVersion::V1,
                MemoryShape::Success,
                2,
            )
            .await;
            child.go().await;
            let port = child.ready().await;
            let (_, proof) = child.begin_turn(1, 1).await;
            let mut body = phase2_body(MemoryVersion::V1);
            let (status, _) = if face == "canonical" {
                body["client_metadata"]["x-codex-turn-metadata"] = json!(*raw);
                phase2_request(port, Some(&proof), PLACEHOLDER, MemoryVersion::V1, &body).await
            } else {
                phase2_request_with_meta(
                    port,
                    Some(&proof),
                    PLACEHOLDER,
                    MemoryVersion::V1,
                    &body,
                    Some((*raw).to_string()),
                )
                .await
            };
            let counts = child.inspect().await;
            child.stopped().await;
            assert_eq!(status, 422, "phase2 {face} non-object {raw} must be 422");
            assert_eq!((counts.received, counts.matched), (1, 0));
            let probe = counts.memory_phase2_probe.expect("phase2 probe");
            assert_eq!(probe["workspaces_exact"], json!(false));
            assert_eq!(probe["metadata_consolidation"], json!(false));
            assert_eq!(probe["memory_phase2_request_valid"], json!(false));
        }
    }
}

/// #39(b)：Phase 1 canonical 与 header 的 `request_kind` 漂移、canonical 缺失 `request_kind`，
/// 以及 `thread_source`/`turn_trigger` 单面存在或不一致一律 422。
#[tokio::test(flavor = "current_thread")]
async fn memory_gate_phase1_canonical_header_turn_metadata_mismatch_rejected() {
    let cases = [
        (
            "canonical-wrong-kind",
            r#"{"request_kind":"turn"}"#,
            r#"{"request_kind":"memory"}"#,
        ),
        (
            "canonical-missing-kind",
            r#"{}"#,
            r#"{"request_kind":"memory"}"#,
        ),
        (
            "header-wrong-kind",
            r#"{"request_kind":"memory"}"#,
            r#"{"request_kind":"turn"}"#,
        ),
        (
            "one-sided-thread-source",
            r#"{"request_kind":"memory","thread_source":"memory_consolidation"}"#,
            r#"{"request_kind":"memory"}"#,
        ),
        (
            "one-sided-turn-trigger",
            r#"{"request_kind":"memory","turn_trigger":"manual"}"#,
            r#"{"request_kind":"memory"}"#,
        ),
    ];
    for (idx, (label, canonical_raw, header_raw)) in cases.into_iter().enumerate() {
        let controller = Controller::new();
        let approval = Approval {
            requests: 2,
            ..controller.provision(&format!("MemP1MetaDrift{idx}"))
        };
        let mut child = controller
            .arm_memory(
                &approval,
                1,
                MemoryVersion::V1,
                MemoryShape::Success,
                Path::new(MEMORY_SCOPE_ROOT),
            )
            .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let mut body = memory_body(MemoryVersion::V1);
        body["client_metadata"]["x-codex-turn-metadata"] = json!(canonical_raw);
        let (status, _) = raw_memory_request_extra(
            port,
            Some(&proof),
            PLACEHOLDER,
            &body,
            &[("x-codex-turn-metadata", header_raw)],
        )
        .await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(status, 422, "phase1 {label} must fail closed");
        assert_eq!((counts.received, counts.matched), (1, 0), "{label}");
        let probe = counts.memory_probe.expect("phase1 probe");
        assert_eq!(probe["meta_kind"], json!(false), "{label}");
        assert_eq!(probe["memory_request_valid"], json!(false), "{label}");
    }
}

/// #39(c)：Phase 2 canonical 与 header 在 `thread_source` / `turn_trigger` / `request_kind`
/// 任意单面漂移时一律 422（即使 `workspaces` 双面精确匹配）。
#[tokio::test(flavor = "current_thread")]
async fn memory_phase2_gate_canonical_header_turn_metadata_mismatch_rejected() {
    let root_owned = phase2_root_string(MemoryVersion::V1);
    let root = root_owned.as_str();
    let valid = phase2_turn_metadata(MemoryVersion::V1);
    let cases = [
        (
            "canonical-wrong-thread-source",
            json!({
                "request_kind": "turn",
                "thread_source": "turn",
                "turn_trigger": "memory_consolidation",
                "workspaces": {root: {}}
            })
            .to_string(),
            valid.clone(),
        ),
        (
            "canonical-wrong-turn-trigger",
            json!({
                "request_kind": "turn",
                "thread_source": "memory_consolidation",
                "turn_trigger": "manual",
                "workspaces": {root: {}}
            })
            .to_string(),
            valid.clone(),
        ),
        (
            "canonical-request-kind-drift",
            json!({
                "request_kind": "memory",
                "thread_source": "memory_consolidation",
                "turn_trigger": "memory_consolidation",
                "workspaces": {root: {}}
            })
            .to_string(),
            valid.clone(),
        ),
        (
            "canonical-missing-request-kind",
            json!({
                "thread_source": "memory_consolidation",
                "turn_trigger": "memory_consolidation",
                "workspaces": {root: {}}
            })
            .to_string(),
            valid.clone(),
        ),
        (
            "header-wrong-thread-source",
            valid,
            json!({
                "request_kind": "turn",
                "thread_source": "turn",
                "turn_trigger": "memory_consolidation",
                "workspaces": {root: {}}
            })
            .to_string(),
        ),
    ];

    for (idx, (label, canonical_raw, header_raw)) in cases.into_iter().enumerate() {
        let controller = Controller::new();
        let mut child = arm_phase2(
            &controller,
            &format!("Phase2MetaDrift{idx}"),
            MemoryVersion::V1,
            MemoryShape::Success,
            2,
        )
        .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let mut body = phase2_body(MemoryVersion::V1);
        body["client_metadata"]["x-codex-turn-metadata"] = json!(canonical_raw);
        let (status, _) = phase2_request_with_meta(
            port,
            Some(&proof),
            PLACEHOLDER,
            MemoryVersion::V1,
            &body,
            Some(header_raw),
        )
        .await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(status, 422, "phase2 {label} must fail closed");
        assert_eq!((counts.received, counts.matched), (1, 0), "{label}");
        let probe = counts.memory_phase2_probe.expect("phase2 probe");
        assert_eq!(probe["workspaces_exact"], json!(true), "{label}");
        assert_eq!(probe["metadata_consolidation"], json!(false), "{label}");
        assert_eq!(
            probe["memory_phase2_request_valid"],
            json!(false),
            "{label}"
        );
    }
}

/// #39(d)：Phase 1 与 Phase 2 的共享身份投影 `session_id`/`session-id`、
/// `thread_id`/`thread-id`、`x-codex-window-id`/`x-codex-window-id` 在 canonical 与 header
/// 任一面漂移时一律 422。
#[tokio::test(flavor = "current_thread")]
async fn memory_gate_identity_projection_mismatch_rejected_in_both_phases() {
    let pairs = [
        ("session_id", "session-id"),
        ("thread_id", "thread-id"),
        ("x-codex-window-id", "x-codex-window-id"),
    ];

    for (idx, (meta_key, header_name)) in pairs.into_iter().enumerate() {
        // Phase 1：canonical 漂移。
        let mut body = memory_body(MemoryVersion::V1);
        body["client_metadata"][meta_key] = json!("drifted-canonical-id");
        let (status, counts) = memory_body_request(body).await;
        assert_eq!(
            status, 422,
            "phase1 canonical drift on {meta_key} must be 422"
        );
        assert_eq!((counts.received, counts.matched), (1, 0));
        let probe = counts.memory_probe.expect("phase1 probe");
        assert_eq!(probe["memory_request_valid"], json!(false));

        // Phase 1：header 漂移。
        let controller = Controller::new();
        let approval = Approval {
            requests: 2,
            ..controller.provision(&format!("MemP1IdHdr{idx}"))
        };
        let mut child = controller
            .arm_memory(
                &approval,
                1,
                MemoryVersion::V1,
                MemoryShape::Success,
                Path::new(MEMORY_SCOPE_ROOT),
            )
            .await;
        child.go().await;
        let port = child.ready().await;
        let (_, proof) = child.begin_turn(1, 1).await;
        let (status, _) = raw_memory_request_extra(
            port,
            Some(&proof),
            PLACEHOLDER,
            &memory_body(MemoryVersion::V1),
            &[(header_name, "drifted-header-id")],
        )
        .await;
        let counts = child.inspect().await;
        child.stopped().await;
        assert_eq!(
            status, 422,
            "phase1 header drift on {header_name} must be 422"
        );
        assert_eq!((counts.received, counts.matched), (1, 0));
        let probe = counts.memory_probe.expect("phase1 probe");
        assert_eq!(probe["memory_request_valid"], json!(false));

        // Phase 2：canonical 漂移与 header 漂移。
        for (face_idx, drift_header) in [false, true].into_iter().enumerate() {
            let controller = Controller::new();
            let mut child = arm_phase2(
                &controller,
                &format!("Phase2IdDrift{idx}_{face_idx}"),
                MemoryVersion::V1,
                MemoryShape::Success,
                2,
            )
            .await;
            child.go().await;
            let port = child.ready().await;
            let (_, proof) = child.begin_turn(1, 1).await;
            let mut body = phase2_body(MemoryVersion::V1);
            let (status, _) = if drift_header {
                phase2_request_extra(
                    port,
                    Some(&proof),
                    PLACEHOLDER,
                    MemoryVersion::V1,
                    &body,
                    &[(header_name, "drifted-header-id")],
                )
                .await
            } else {
                body["client_metadata"][meta_key] = json!("drifted-canonical-id");
                phase2_request(port, Some(&proof), PLACEHOLDER, MemoryVersion::V1, &body).await
            };
            let counts = child.inspect().await;
            child.stopped().await;
            assert_eq!(
                status, 422,
                "phase2 drift on {meta_key}/{header_name} (header={drift_header}) must be 422"
            );
            assert_eq!((counts.received, counts.matched), (1, 0));
            let probe = counts.memory_phase2_probe.expect("phase2 probe");
            assert_eq!(probe["memory_phase2_request_valid"], json!(false));
        }
    }
}
