//! 私有合成子测试控制管；不会回显批准正文或请求数据。

use super::super::{peer, GatewayFixture, MemoryVersion, UpstreamScenario};
use super::{claim, Approval, ClaimError};
use crate::gateway::qualification_budget::{
    AttemptTotals, SettlementOutcome, TurnKey, TurnLease, TurnProof, TurnRejection,
};
use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::num::NonZeroU16;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::{atomic::Ordering::Relaxed, Arc};
use std::time::Duration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::unix::pipe::{Receiver, Sender};

pub(super) const OPT_IN: &str = "KAYA_CODEX_P0_SYNTHETIC_BATCH_FIXTURE";
const FRAME_LIMIT: usize = 1024;
const TURN_FRAME_LIMIT: usize = 64;
pub(super) const CONTROL_WAIT: Duration = Duration::from_secs(10);
/// 回合服务循环的命令空闲窗口（**仅 MemoryPhase2Stall**）：真实停滞批次
/// （线程搭建 + 第一次工具往返 + 第二次请求停滞到取消/停机）是合法的长
/// 耗时批次，空闲窗口按批次生命周期给足；其它批次一律保持 [`CONTROL_WAIT`]
/// 有界窗口，不放宽（见 [`turn_idle_wait`]）。
const TURN_IDLE_WAIT: Duration = Duration::from_secs(300);

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Approve {
        approval: Approval,
        probe: Probe,
    },
    ApproveTurns {
        approval: Approval,
        logical_turns: usize,
    },
    /// 显式 opt-in 的 Memory Phase 1 批次；旧批准形状不变，版本随命令携带。
    ///
    /// `scope_root` 是本批唯一可信的 scope home：由控制管绑定，peer 只认它，
    /// 绝不从待检正文自声明推导。只进批次票与 peer 判定，不进 counts/probe/日志。
    ApproveMemory {
        approval: Approval,
        logical_turns: usize,
        version: MemoryVersion,
        shape: MemoryShape,
        scope_root: PathBuf,
    },
    /// 显式 opt-in 的 Memory Phase 2 批次（真实 CodexThread 巩固、固定 fixture_echo
    /// 工具往返）；形状与 Phase 1 批次平行，`scope_root` 绑定口径相同。
    ApproveMemoryPhase2 {
        approval: Approval,
        logical_turns: usize,
        version: MemoryVersion,
        shape: MemoryShape,
        scope_root: PathBuf,
    },
    Go {},
    Counts {},
    Stop {},
    BeginTurn {
        thread: u64,
        turn: u64,
    },
    FinishTurn {
        ordinal: usize,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Probe {
    None,
    PauseBeforeWrite,
}

/// Memory Phase 1 合成上游的终局形态。
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MemoryShape {
    /// 成功终局：严格 stage-one 输出。
    Success,
    /// 中断终局：`response.incomplete` 且 reason 为 interrupted。
    Interrupted,
    /// 非 interrupted reason 的原 Err 对照。
    Error,
    /// 停滞终局（Task 6C1，仅 Memory Phase 2）：第一次请求返回固定 function_call，
    /// 第二次请求收到真实 function_call_output 后保持未完成直到取消/停机。
    Stall,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Reply {
    Armed,
    Partial,
    #[serde(rename = "READY")]
    Ready {
        port: NonZeroU16,
    },
    Rejected {
        reason: ClaimError,
        received: usize,
    },
    Counts {
        counts: Counts,
    },
    TurnGranted {
        ordinal: usize,
        proof: TurnProof,
    },
    TurnFinished {
        ordinal: usize,
    },
    TurnRejected {
        code: TurnRejection,
    },
    Stopped,
    StopFailed {
        code: StopFailure,
    },
}

/// 停机失败的固定码；真实回收完成后由控制协议明确收尾，绝不冒充成功。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum StopFailure {
    #[serde(rename = "fixture_stop")]
    FixtureStop,
}

type Totals = [u64; 4];

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Counts {
    pub(super) received: usize,
    pub(super) matched: usize,
    pub(super) peer_bytes: [usize; 2],
    pub(super) totals: Totals,
    pub(super) settlements: Vec<Settlement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) logical_turns: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) memory_probe: Option<serde_json::Value>,
    /// Memory Phase 2 独立 probe：与 Phase 1 `memory_probe` 字段分离，零正文。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) memory_phase2_probe: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum SettlementStatus {
    Pending,
    Measured,
    Unknown,
    Failed,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Settlement {
    pub(super) sequence: usize,
    pub(super) status: SettlementStatus,
    pub(super) reserved: Totals,
    pub(super) measured: Option<Totals>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) turn_sequence: Option<usize>,
}

fn totals(value: AttemptTotals) -> Totals {
    [
        value.requests as u64,
        value.input_tokens,
        value.output_tokens,
        value.cost_microusd,
    ]
}

fn counts(fixture: &GatewayFixture) -> Result<Counts, &'static str> {
    let budget = fixture
        .state
        .qualification_budget()
        .ok_or("batch_control_budget")?;
    let (logical_turns, reserved, settlements) = budget.control_snapshot();
    Ok(Counts {
        received: fixture.seen.received.load(Relaxed),
        matched: fixture.seen.matched.load(Relaxed),
        peer_bytes: std::array::from_fn(|i| fixture.seen.batch_input_bytes[i].load(Relaxed)),
        totals: totals(reserved),
        logical_turns,
        memory_probe: fixture
            .seen
            .memory_probe
            .lock()
            .ok()
            .and_then(|p| p.clone()),
        memory_phase2_probe: fixture
            .seen
            .memory_phase2_probe
            .lock()
            .ok()
            .and_then(|p| p.clone()),
        settlements: settlements
            .into_iter()
            .map(|row| Settlement {
                sequence: row.sequence,
                turn_sequence: row.turn_sequence,
                status: match row.outcome {
                    SettlementOutcome::Pending => SettlementStatus::Pending,
                    SettlementOutcome::Measured(_) => SettlementStatus::Measured,
                    SettlementOutcome::Unknown => SettlementStatus::Unknown,
                    SettlementOutcome::Failed(_) => SettlementStatus::Failed,
                },
                reserved: totals(row.reserved),
                measured: match row.outcome {
                    SettlementOutcome::Measured(value) => Some(totals(value)),
                    _ => None,
                },
            })
            .collect(),
    })
}

pub(super) async fn read_frame<T: DeserializeOwned>(
    input: &mut (impl AsyncBufRead + Unpin),
) -> Result<Option<T>, &'static str> {
    read_frame_in(input, CONTROL_WAIT).await
}

/// 回合服务循环专用读帧：窗口按批次生命周期给足（见 [`TURN_IDLE_WAIT`]）。
async fn read_frame_turn<T: DeserializeOwned>(
    input: &mut (impl AsyncBufRead + Unpin),
    idle_wait: Duration,
) -> Result<Option<T>, &'static str> {
    read_frame_in(input, idle_wait).await
}

async fn read_frame_in<T: DeserializeOwned>(
    input: &mut (impl AsyncBufRead + Unpin),
    wait: Duration,
) -> Result<Option<T>, &'static str> {
    let mut frame = Vec::new();
    tokio::time::timeout(
        wait,
        input
            .take(FRAME_LIMIT as u64 + 1)
            .read_until(b'\n', &mut frame),
    )
    .await
    .map_err(|_| "batch_control_timeout")?
    .map_err(|_| "batch_control_io")?;
    if frame.is_empty() {
        return Ok(None);
    }
    let payload = frame
        .strip_suffix(b"\n")
        .filter(|json| frame.len() <= FRAME_LIMIT && json.starts_with(b"{"))
        .ok_or("batch_control_frame")?;
    serde_json::from_slice(payload)
        .map(Some)
        .map_err(|_| "batch_control_frame")
}

pub(super) async fn write_frame(
    output: &mut (impl AsyncWrite + Unpin),
    value: &impl Serialize,
) -> Result<(), &'static str> {
    let mut frame = serde_json::to_vec(value).map_err(|_| "batch_control_frame")?;
    if frame.len() >= FRAME_LIMIT {
        return Err("batch_control_frame");
    }
    frame.push(b'\n');
    tokio::time::timeout(CONTROL_WAIT, async {
        output.write_all(&frame).await?;
        output.flush().await
    })
    .await
    .map_err(|_| "batch_control_timeout")?
    .map_err(|_| "batch_control_io")
}

pub(super) async fn serve_stdio() -> Result<(), &'static str> {
    if std::env::var(OPT_IN).as_deref() != Ok("1") {
        return Ok(());
    }
    // 非阻塞 pipe 可取消限时读，避免 stdin 的后台阻塞线程拖住 runtime 退出。
    let stdin = std::io::stdin().as_fd().try_clone_to_owned();
    let stderr = std::io::stderr().as_fd().try_clone_to_owned();
    let mut input = BufReader::new(
        stdin
            .and_then(Receiver::from_owned_fd)
            .map_err(|_| "batch_control_io")?,
    );
    let mut output = stderr
        .and_then(Sender::from_owned_fd)
        .map_err(|_| "batch_control_io")?;
    let _proxy = ProxyRuntimeTestGuard::new();
    serve(&mut input, &mut output).await
}

async fn serve(
    input: &mut (impl AsyncBufRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
) -> Result<(), &'static str> {
    let seen = Arc::<peer::Seen>::default();
    let (approval, probe, logical_turns, scenario, scope_root) = match read_frame(input).await {
        Ok(Some(Command::Approve { approval, probe })) => {
            (approval, probe, None, UpstreamScenario::Success, None)
        }
        Ok(Some(Command::ApproveTurns {
            approval,
            logical_turns,
        })) => (
            approval,
            Probe::None,
            Some(logical_turns),
            UpstreamScenario::Success,
            None,
        ),
        Ok(Some(Command::ApproveMemory {
            approval,
            logical_turns,
            version,
            shape,
            scope_root,
        })) => (
            approval,
            Probe::None,
            Some(logical_turns),
            match shape {
                MemoryShape::Success => UpstreamScenario::MemoryPhase1(version),
                MemoryShape::Interrupted => UpstreamScenario::MemoryPhase1Interrupted(version),
                MemoryShape::Error => UpstreamScenario::MemoryPhase1Error(version),
                // 停滞形态是 Memory Phase 2 专属（Task 6C1）；Phase 1 批次
                // 显式拒绝，绝不静默降级成其它终局形态。
                MemoryShape::Stall => return Err("batch_control_shape"),
            },
            Some(scope_root),
        ),
        Ok(Some(Command::ApproveMemoryPhase2 {
            approval,
            logical_turns,
            version,
            shape,
            scope_root,
        })) => (
            approval,
            Probe::None,
            Some(logical_turns),
            match shape {
                MemoryShape::Success => UpstreamScenario::MemoryPhase2(version),
                MemoryShape::Interrupted => UpstreamScenario::MemoryPhase2Interrupted(version),
                MemoryShape::Error => UpstreamScenario::MemoryPhase2Error(version),
                MemoryShape::Stall => UpstreamScenario::MemoryPhase2Stall(version),
            },
            Some(scope_root),
        ),
        Err("batch_control_frame") => return rejected(output, ClaimError::Identity, &seen).await,
        Err(err) => return Err(err),
        _ => return Err("batch_control_sequence"),
    };
    write_frame(output, &Reply::Armed).await?;
    if !matches!(read_frame(input).await?, Some(Command::Go {})) {
        return Err("batch_control_sequence");
    }
    let start = claim(approval, logical_turns, scenario, scope_root, async || {
        if let Probe::PauseBeforeWrite = probe {
            if write_frame(output, &Reply::Partial).await.is_ok() {
                // 无论停止、断管还是超时，停点都不会续写或发票。
                let _ = read_frame::<Command>(input).await;
            }
            return Err(ClaimError::Io);
        }
        Ok(())
    })
    .await;
    let ticket = match start {
        Ok(ticket) => ticket,
        Err(reason) => return rejected(output, reason, &seen).await,
    };
    let fixture = GatewayFixture::start_batch(ticket, seen)
        .await
        .map_err(|err| err.code())?;
    let next = async {
        let port = NonZeroU16::new(fixture.endpoint().port()).ok_or("batch_control_port")?;
        write_frame(output, &Reply::Ready { port }).await?;
        if logical_turns.is_some() {
            return serve_turns(&fixture, scenario, input, output).await;
        }
        let mut command = read_frame(input).await?;
        if matches!(command, Some(Command::Counts {})) {
            write_frame(
                output,
                &Reply::Counts {
                    counts: counts(&fixture)?,
                },
            )
            .await?;
            command = read_frame(input).await?;
        }
        match command {
            None | Some(Command::Stop {}) => Ok(()),
            _ => Err("batch_control_sequence"),
        }
    }
    .await;
    // 若在 `next`（含 `serve_turns`）或 `stop()` 途中被外层取消或 panic，
    // `fixture` 持有的 `FixtureCleanupOwner::drop` 会立即强关活跃连接并中止后台 serve 任务。
    let drained = fixture.stop().await;
    next?;
    match drained {
        Ok(()) => write_frame(output, &Reply::Stopped).await,
        Err(_) => {
            // 真实回收已完成；用固定失败码明确收尾，不把强杀当成功。
            write_frame(
                output,
                &Reply::StopFailed {
                    code: StopFailure::FixtureStop,
                },
            )
            .await?;
            Err("batch_control_stop_failed")
        }
    }
}

/// 回合服务循环的命令空闲窗口：只有停滞形态（`MemoryPhase2Stall`）按批次
/// 生命周期给足长窗口；其余批次（普通、Memory Phase 1、Phase 2 成功/错误/
/// 中断形态）一律保持 [`CONTROL_WAIT`] 的 10s 有界窗口，绝不被放宽。
pub(super) fn turn_idle_wait(scenario: UpstreamScenario) -> Duration {
    match scenario {
        UpstreamScenario::MemoryPhase2Stall(_) => TURN_IDLE_WAIT,
        _ => CONTROL_WAIT,
    }
}

async fn serve_turns(
    fixture: &GatewayFixture,
    scenario: UpstreamScenario,
    input: &mut (impl AsyncBufRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
) -> Result<(), &'static str> {
    let budget = fixture
        .state
        .qualification_budget()
        .ok_or("batch_control_budget")?;
    // 控制管按精确序号持有有界活票集合：不同 thread 可同时持票；
    // 同 thread 活票、重复键与已关闭同键仍由 ledger 原优先级拒绝。
    // 所有退出路径先释放全部余票，再由外层排空真实网关。
    let mut active: Vec<(usize, TurnLease)> = Vec::new();
    let idle_wait = turn_idle_wait(scenario);
    for _ in 0..TURN_FRAME_LIMIT {
        let reply = match read_frame_turn(input, idle_wait).await? {
            None | Some(Command::Stop {}) => return Ok(()),
            Some(Command::Counts {}) => Reply::Counts {
                counts: counts(fixture)?,
            },
            Some(Command::BeginTurn { thread, turn }) => {
                let key = TurnKey { thread, turn };
                // 一律由 ledger 裁决：关闭 → 冲突 → 逻辑额度 → attempt 余量。
                // 控制管不再自带容量预检，否则会改写 ledger 的拒绝优先级。
                match budget.begin_turn(key) {
                    Ok(lease) => {
                        let granted = Reply::TurnGranted {
                            ordinal: lease.ordinal(),
                            proof: lease.proof().clone(),
                        };
                        active.push((lease.ordinal(), lease));
                        granted
                    }
                    Err(code) => Reply::TurnRejected { code },
                }
            }
            Some(Command::FinishTurn { ordinal }) => {
                match active.iter().position(|(held, _)| *held == ordinal) {
                    Some(index) => {
                        // 只关闭该序号；不存在、已关闭或别的序号不误关其他票。
                        let (_, lease) = active.remove(index);
                        drop(lease);
                        Reply::TurnFinished { ordinal }
                    }
                    None => Reply::TurnRejected {
                        code: TurnRejection::Ticket,
                    },
                }
            }
            _ => return Err("batch_control_sequence"),
        };
        write_frame(output, &reply).await?;
    }
    Err("batch_control_frame_limit")
}

async fn rejected(
    output: &mut (impl AsyncWrite + Unpin),
    reason: ClaimError,
    seen: &peer::Seen,
) -> Result<(), &'static str> {
    write_frame(
        output,
        &Reply::Rejected {
            reason,
            received: seen.received.load(Relaxed),
        },
    )
    .await
}
