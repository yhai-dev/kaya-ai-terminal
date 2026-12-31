use super::{GatewayFixture, ProbeError, RouteIdentity, UpstreamScenario, WireProtocol, MODEL};
use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{io::Read, net::SocketAddr};
use tokio::io::{self, AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const FRAME_LIMIT: usize = 512;

#[derive(Clone, Copy, Debug)]
enum ControlError {
    Frame,
    Sequence,
    Identity,
    ReadIo,
    WriteIo,
    FixtureStart,
    FixtureStop,
}

impl ControlError {
    fn code(self) -> &'static str {
        match self {
            Self::Frame => "fixture_control_frame",
            Self::Sequence => "fixture_control_sequence",
            Self::Identity => "fixture_control_identity",
            Self::ReadIo | Self::WriteIo => "fixture_control_io",
            Self::FixtureStart => ProbeError::FixtureStart.code(),
            Self::FixtureStop => ProbeError::FixtureStop.code(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Start {
        run_id: String,
        artifact_sha256: String,
        scenario: UpstreamScenario,
    },
    Stop {},
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Reply<'a> {
    Ready {
        run_id: &'a str,
        artifact_sha256: &'a str,
        endpoint: SocketAddr,
    },
    Stopped {
        reason: StopReason,
    },
    Error {
        code: &'static str,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum StopReason {
    Requested,
    ControlEof,
}

pub(super) async fn serve_stdio() -> Result<(), &'static str> {
    if std::env::var("KAYA_CODEX_P0_MEMORY_FIXTURE").as_deref() != Ok("1") {
        return Ok(());
    }
    let approved = std::env::var("KAYA_CODEX_P0_MEMORY_RUN_ID").ok();
    let _proxy = ProxyRuntimeTestGuard::new();
    // 直接使用私有 stdio，不经过 libtest 的 print 捕获。
    let mut input = io::BufReader::with_capacity(FRAME_LIMIT, io::stdin());
    run(
        &mut input,
        &mut io::stderr(),
        approved.as_deref(),
        current_artifact_sha256,
    )
    .await
    .map_err(ControlError::code)
}

fn valid_run_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 96
        && bytes
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

fn current_artifact_sha256() -> Result<String, ControlError> {
    let exe = std::env::current_exe().map_err(|_| ControlError::Identity)?;
    let mut file = std::fs::File::open(exe).map_err(|_| ControlError::Identity)?;
    let mut hasher = Sha256::new();
    let mut buf = [0; 32 * 1024];
    loop {
        let read = file.read(&mut buf).map_err(|_| ControlError::Identity)?;
        if read == 0 {
            return Ok(format!("{:x}", hasher.finalize()));
        }
        hasher.update(&buf[..read]);
    }
}

async fn read_command(
    input: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<Command>, ControlError> {
    let mut frame = Vec::new();
    input
        .take(FRAME_LIMIT as u64)
        .read_until(b'\n', &mut frame)
        .await
        .map_err(|_| ControlError::ReadIo)?;
    if frame.is_empty() {
        return Ok(None);
    }
    let json = frame
        .strip_suffix(b"\n")
        .filter(|json| !json.ends_with(b"\r"))
        .and_then(|json| std::str::from_utf8(json).ok())
        .filter(|json| json.trim_start().starts_with('{'))
        .ok_or(ControlError::Frame)?;
    serde_json::from_str(json)
        .map(Some)
        .map_err(|_| ControlError::Frame)
}

async fn send(
    output: &mut (impl AsyncWrite + Unpin),
    reply: Reply<'_>,
) -> Result<(), ControlError> {
    let mut frame = serde_json::to_vec(&reply).map_err(|_| ControlError::WriteIo)?;
    frame.push(b'\n');
    output
        .write_all(&frame)
        .await
        .map_err(|_| ControlError::WriteIo)?;
    output.flush().await.map_err(|_| ControlError::WriteIo)
}

async fn run(
    input: &mut (impl AsyncBufRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    approved: Option<&str>,
    artifact: impl FnOnce() -> Result<String, ControlError>,
) -> Result<(), ControlError> {
    let result = async {
        let approved = approved
            .filter(|id| valid_run_id(id))
            .ok_or(ControlError::Identity)?;
        let (fixture, actual) = start(input, approved, artifact).await?;
        serve_started(input, output, fixture, approved, &actual).await
    }
    .await;
    if let Err(error) = result {
        // 写失败可能已留下半帧，不能再拼接一个错误帧。
        if !matches!(error, ControlError::WriteIo) {
            send(output, Reply::Error { code: error.code() }).await?;
        }
    }
    result
}

async fn start(
    input: &mut (impl AsyncBufRead + Unpin),
    approved: &str,
    artifact: impl FnOnce() -> Result<String, ControlError>,
) -> Result<(GatewayFixture, String), ControlError> {
    let Some(Command::Start {
        run_id,
        artifact_sha256,
        scenario,
    }) = read_command(input).await?
    else {
        return Err(ControlError::Sequence);
    };
    if run_id != approved
        || artifact_sha256.len() != 64
        || !artifact_sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(ControlError::Identity);
    }
    let actual = artifact()?;
    if artifact_sha256 != actual {
        return Err(ControlError::Identity);
    }
    let route = RouteIdentity {
        provider_id: "qualification-native".into(),
        model_id: MODEL.into(),
        protocol: WireProtocol::Responses,
    };
    let fixture = GatewayFixture::start(route, scenario)
        .await
        .map_err(|_| ControlError::FixtureStart)?;
    Ok((fixture, actual))
}

async fn serve_started(
    input: &mut (impl AsyncBufRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
    fixture: GatewayFixture,
    approved: &str,
    actual: &str,
) -> Result<(), ControlError> {
    let next = async {
        send(
            output,
            Reply::Ready {
                run_id: approved,
                artifact_sha256: actual,
                endpoint: fixture.endpoint(),
            },
        )
        .await?;
        match read_command(input).await? {
            Some(Command::Stop {}) => Ok(StopReason::Requested),
            None => Ok(StopReason::ControlEof),
            Some(Command::Start { .. }) => Err(ControlError::Sequence),
        }
    }
    .await;
    // ready 写失败、非法控制帧与正常退出走同一真实 drain；
    // 若在 `next` 或 `stop()` 途中被外层取消或 panic，`fixture` 持有的
    // `FixtureCleanupOwner::drop` 会立即强关活跃连接并中止后台 serve 任务。
    let drained = fixture.stop().await.map_err(|_| ControlError::FixtureStop);
    let reason = next?;
    drained?;
    send(output, Reply::Stopped { reason }).await
}

mod tests;
