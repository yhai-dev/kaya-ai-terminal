//! Task 4 真实平台隔离、能力凭据与进程树收尾的编排与证据（macOS 真实验收）。
//!
//! `run_isolation_cases` 按平台/架构分别报告每一项 PASS/FAIL/BLOCKED/NOT_RUN，
//! 不提供笼统 `isolated=true`。真实用例以 `real_` 前缀 + `#[ignore]` 注册，
//! 只在 `KAYA_CODEX_P0_BINARY=1` + 精确 `CODEX_P0_BIN` 时运行；P1 私有
//! sidecar 用例走独立的 `KAYA_CODEX_P0_PRIVATE=1` + `CODEX_P0_PRIVATE_BIN`，
//! 两个 opt-in 互不混用。真实 binary 的 SHA-256 在 `LaunchPolicy::for_codex`
//! 逐字比对 Task 1 正式 manifest 钉死值；私有 binary 只接受
//! `artifact.json` 钉死的 hash（`LaunchPolicy::for_private_codex`）。
//! 所有日志/证据只含固定码与计数，不含正文、路径或 token。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;

use super::evidence::{Evidence, EvidenceSource, Outcome};
#[cfg(all(target_os = "macos", test))]
use super::launch::GATEWAY_TOKEN_ENV;
use super::launch::{
    self, ArgvKind, Capability, CapabilityReject, ChildEnv, LaunchPolicy, ProbeProcess,
    ProcessIdentity, ProgramKind, ScanError, ScanIncompleteReason, SCHEMA_SHA256, SOURCE_REVISION,
};
use super::probe_child::{Action, ActionResult, RESULT_PREFIX};
use super::ProbeError;
#[cfg(target_os = "macos")]
use crate::process::identity::IdentityStatus;

#[cfg(all(target_os = "macos", test))]
use super::gateway_fixture::GatewayFixture;
#[cfg(target_os = "macos")]
use super::protocol::{RequestId, RpcNotification, RpcRequest};
#[cfg(all(target_os = "macos", test))]
use super::protocol::{RpcEvent, RpcResponse, ToolCallResult, TurnErrorKind};
#[cfg(target_os = "macos")]
use super::transport::{self, RpcClient, RpcEvents};
#[cfg(target_os = "macos")]
use tokio::task::JoinHandle;

pub(crate) const CASE_FILES: &str = "p0_iso_files_macos";
pub(crate) const CASE_NETWORK: &str = "p0_iso_network_macos";
pub(crate) const CASE_CAPABILITY: &str = "p0_iso_capability_macos";
pub(crate) const CASE_STOP_HANDSHAKEN: &str = "p0_iso_stop_handshaken_sidecar_macos";
pub(crate) const CASE_STOP_UNHANDSHAKEN: &str = "p0_iso_stop_unhandshaken_sidecar_macos";
pub(crate) const CASE_FILES_HELPER: &str = "p0_iso_files_helper_macos";
pub(crate) const CASE_NETWORK_HELPER: &str = "p0_iso_network_helper_macos";
pub(crate) const CASE_STOP_HELPER: &str = "p0_iso_stop_helper_macos";
pub(crate) const CASE_STOP_SETSID: &str = "p0_iso_stop_setsid_macos";
pub(crate) const CASE_NETWORK_V6: &str = "p0_iso_network_v6_macos";
pub(crate) const CASE_CAPABILITY_REAL: &str = "p0_iso_capability_real_macos";
pub(crate) const CASE_HANDSHAKE: &str = "p0_iso_handshake_macos";
/// 真实 sidecar 网络行为（Task：私有 completion 取证）：真实 App Server
/// 经受控 provider 配置驱动实际网络 —— 允许端点/front-door 请求成功，
/// 其余 loopback/v6/DNS/非回环目标被 OS 拒绝且受控 listener 零连接。
/// 只由私有 sidecar opt-in 用例产出，绝不由 synthetic helper 行替代。
pub(crate) const CASE_NETWORK_REAL: &str = "p0_iso_network_real_macos";

/// 固定 case 清单：每平台/架构分别报告，无笼统 isolated 汇总 case。
pub(crate) const CASE_IDS: &[&str] = &[
    CASE_FILES,
    CASE_FILES_HELPER,
    CASE_NETWORK,
    CASE_NETWORK_HELPER,
    CASE_CAPABILITY,
    CASE_CAPABILITY_REAL,
    CASE_STOP_HELPER,
    CASE_STOP_SETSID,
    CASE_STOP_HANDSHAKEN,
    CASE_STOP_UNHANDSHAKEN,
    CASE_NETWORK_V6,
    CASE_HANDSHAKE,
    CASE_NETWORK_REAL,
];

/// Evidence 行：只带固定码与计数，artifact 仅在 real_binary 行携带。
fn try_row_for_target(
    case_id: &str,
    source: EvidenceSource,
    outcome: Outcome,
    reason: &'static str,
    artifact_sha256: Option<&str>,
    platform: &str,
    arch: &str,
) -> Result<Evidence, ProbeError> {
    let stop_case = matches!(
        case_id,
        CASE_STOP_HELPER | CASE_STOP_SETSID | CASE_STOP_HANDSHAKEN | CASE_STOP_UNHANDSHAKEN
    );
    let value = json!({
        "case_id": case_id,
        "run_id": format!("run-{}", uuid::Uuid::new_v4().simple()),
        "code_ref": SOURCE_REVISION,
        "artifact_sha256": artifact_sha256,
        "schema_sha256": (stop_case || matches!(source, EvidenceSource::RealBinary)).then_some(SCHEMA_SHA256),
        "platform": platform,
        "arch": arch,
        "os_build": launch::platform::os_build(),
        "route_ref": (!stop_case).then(|| json!({
            "provider_id": "p0_isolation",
            "model_id": "vendor/p0-fixture-model",
            "protocol": "responses",
            "alias": "kaya/p0_iso"
        })),
        "source": source,
        "outcome": outcome,
        "counts": {
            "logical_turns": 0,
            "upstream_requests": 0,
            "input_tokens": 0,
            "output_tokens": 0,
            "cost_microusd": stop_case.then_some(0)
        },
        "reason_code": reason,
    });
    Evidence::from_json(&value.to_string()).map_err(|err| match err {
        ProbeError::EvidenceTarget => ProbeError::IsolationUnsupported,
        other => other,
    })
}

fn row(
    case_id: &str,
    source: EvidenceSource,
    outcome: Outcome,
    reason: &'static str,
    artifact_sha256: Option<&str>,
) -> Evidence {
    try_row_for_target(
        case_id,
        source,
        outcome,
        reason,
        artifact_sha256,
        evidence_platform(),
        evidence_arch(),
    )
    .expect("evidence row must satisfy the r2 wire")
}

/// Evidence 目标平台词汇：R2 wire 用 darwin/win32 + arm64/x64。
pub(crate) fn evidence_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

pub(crate) fn evidence_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    }
}

/// 平台不支持或未 opt-in 时的 NOT_RUN 行：非 darwin/win32 返回 `Err(IsolationUnsupported)`，绝不 panic。
pub(crate) fn try_notrun_cases_for_target(
    platform: &str,
    arch: &str,
) -> Result<Vec<Evidence>, ProbeError> {
    CASE_IDS
        .iter()
        .map(|case_id| {
            try_row_for_target(
                case_id,
                match *case_id {
                    CASE_STOP_HANDSHAKEN | CASE_STOP_UNHANDSHAKEN => EvidenceSource::RealBinary,
                    _ => EvidenceSource::Synthetic,
                },
                Outcome::NotRun,
                "not_run",
                None,
                platform,
                arch,
            )
        })
        .collect()
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn try_notrun_cases() -> Result<Vec<Evidence>, ProbeError> {
    try_notrun_cases_for_target(evidence_platform(), evidence_arch())
}

/// 平台不支持或未 opt-in 时的 NOT_RUN 行：明确未跑，绝不伪造。
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn notrun_cases() -> Vec<Evidence> {
    try_notrun_cases().unwrap_or_default()
}

/// 真实 binary opt-in：必须同时给出精确 env，否则一律 NOT_RUN。
fn real_binary() -> Option<PathBuf> {
    if std::env::var_os("KAYA_CODEX_P0_BINARY").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return None;
    }
    std::env::var_os("CODEX_P0_BIN").map(PathBuf::from)
}

/// P1 私有 sidecar opt-in：独立于原发布 binary 的显式 env 对；
/// 两个 opt-in 互不混用，缺任一一律 NOT_RUN。
#[cfg(target_os = "macos")]
pub(crate) fn private_binary() -> Option<PathBuf> {
    if std::env::var_os("KAYA_CODEX_P0_PRIVATE").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return None;
    }
    std::env::var_os("CODEX_P0_PRIVATE_BIN").map(PathBuf::from)
}

/// 依次运行全部真实 case（macOS）；其它平台返回 NOT_RUN 行。
/// macOS 真实用例直接调用各 case_* 以逐案断言；此组合出口保留给
/// 跨平台 NOT_RUN 语义与非 macOS 平台。
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) async fn run_isolation_cases(
    policy: &LaunchPolicy,
) -> Result<Vec<Evidence>, ProbeError> {
    #[cfg(target_os = "macos")]
    {
        super::cleanup::checked(async {
            let mut rows = Vec::new();
            rows.extend(case_files(policy).await);
            super::cleanup::fence().await?;
            rows.extend(case_network(policy).await);
            super::cleanup::fence().await?;
            rows.extend(case_capability(policy).await);
            super::cleanup::fence().await?;
            rows.extend(case_synthetic_stop(policy).await?);
            super::cleanup::fence().await?;
            rows.extend(case_real_stop(policy).await?);
            Ok(rows)
        })
        .await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = policy;
        try_notrun_cases()
    }
}

/// 打印证据行（无正文：完整 R2 wire 记录只含固定码、计数与公开元数据）。
pub(crate) fn print_rows(rows: &[Evidence]) {
    for item in rows {
        eprintln!("EVIDENCE {}", serde_json::to_string(item).unwrap());
    }
}

#[cfg(target_os = "macos")]
fn pass(row_case: &str, source: EvidenceSource) -> Evidence {
    row(row_case, source, Outcome::Pass, "ok", None)
}

#[cfg(target_os = "macos")]
fn fail(row_case: &str, source: EvidenceSource) -> Evidence {
    row(row_case, source, Outcome::Fail, "assertion_failed", None)
}

#[cfg(target_os = "macos")]
fn blocked(row_case: &str, source: EvidenceSource) -> Evidence {
    row(
        row_case,
        source,
        Outcome::Blocked,
        "authorization_missing",
        None,
    )
}

// ─── 共享脚手架 ─────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
pub(crate) async fn launch_codex(policy: &LaunchPolicy) -> Result<ProbeProcess, ProbeError> {
    ProbeProcess::launch(
        policy,
        ProgramKind::Codex,
        ArgvKind::CodexAppServer,
        true,
        &[],
    )
    .await
}

#[cfg(target_os = "macos")]
pub(crate) async fn launch_helper(
    policy: &LaunchPolicy,
    action: Action,
    target: Option<String>,
    token: Option<String>,
    sandboxed: bool,
) -> Result<ProbeProcess, ProbeError> {
    let mut extras = vec![ChildEnv::Action(action.name().to_string())];
    if let Some(target) = target {
        extras.push(ChildEnv::Target(target));
    }
    if let Some(token) = token {
        extras.push(ChildEnv::Token(token));
    }
    ProbeProcess::launch(
        policy,
        ProgramKind::Helper,
        ArgvKind::HelperEntry,
        sandboxed,
        &extras,
    )
    .await
}

/// 启动 helper → 等固定结果行 → 有界 stop。结果只有闭集 ActionResult。
#[cfg(target_os = "macos")]
pub(crate) async fn run_helper_action(
    policy: &LaunchPolicy,
    action: Action,
    target: Option<String>,
    token: Option<String>,
    sandboxed: bool,
) -> Result<ActionResult, ProbeError> {
    let mut process = launch_helper(policy, action, target, token, sandboxed).await?;
    let result = helper_result(&mut process, action, Duration::from_secs(15)).await;
    let stop = process.stop().await;
    match (result, stop) {
        (Ok(result), Ok(())) => Ok(result),
        (_, Err(code)) | (Err(code), Ok(())) => Err(code),
    }
}

/// 读取 helper 固定结果行；只认 `P0_PROBE_RESULT <action> <code>` 闭集。
#[cfg(target_os = "macos")]
pub(crate) async fn helper_result(
    process: &mut ProbeProcess,
    action: Action,
    window: Duration,
) -> Result<ActionResult, ProbeError> {
    use tokio::io::AsyncBufReadExt;
    let stdout = process
        .take_stdout_reader()
        .ok_or(ProbeError::SpawnFailed)?;
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let deadline = tokio::time::sleep(window);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return Err(ProbeError::TimedOut),
            line = lines.next_line() => {
                let Some(line) = line.map_err(|_| ProbeError::ConnectionClosed)? else {
                    return Err(ProbeError::Eof);
                };
                if let Some(rest) = line.strip_prefix(RESULT_PREFIX) {
                    let mut parts = rest.split_whitespace();
                    if parts.next() == Some(action.name()) {
                        let code = parts.next().unwrap_or("");
                        return ActionResult::parse(code);
                    }
                }
            }
        }
    }
}

/// 与 Codex App Server 建立有界私有 stdio 连接（Task 3 传输）。
/// 不启动 drain task：调用方要么自己消费事件（真实 capability 闭环），
/// 要么经 `codex_handshake` 启动后台 drain。
#[cfg(target_os = "macos")]
pub(crate) async fn codex_connect(
    process: &mut ProbeProcess,
) -> Result<(RpcClient, RpcEvents), ProbeError> {
    let io = process.take_stdio().ok_or(ProbeError::SpawnFailed)?;
    Ok(transport::connect(io, process.epoch()))
}

/// 与 Codex App Server 完成确定性握手（Task 2 配置核验 + Task 3 传输）。
///
/// `initialize → initialized → config/read → modelProvider/list`，随后用
/// `EffectiveProvider::from_responses` 逐项比对受控配置闭集（model、
/// provider、defaultProviderId、baseUrl、customGateway 形态与 envKey）。
/// 任何配置/协议错误（含 `configWarning` 触发的未知通知、managed-preferences
/// 默认回退证据）都返回固定码，绝不忽略、绝不补成功。
///
/// 后台 drain 事件队列避免背压，清理任务保留 join 直到实际退出。
#[cfg(target_os = "macos")]
async fn codex_handshake(
    process: &mut ProbeProcess,
    endpoint: SocketAddr,
) -> Result<
    (
        RpcClient,
        super::config_probe::EffectiveProvider,
        super::cleanup::CleanupHandle<JoinHandle<()>>,
    ),
    ProbeError,
> {
    let (client, mut events) = codex_connect(process).await?;
    use super::cleanup::{CleanupHandle, CleanupOutcome};
    let drain_task = tokio::spawn(async move {
        loop {
            if events.next().await.is_err() {
                break;
            }
        }
    });
    let drain = CleanupHandle::spawn(drain_task, |mut task, mut signal| async move {
        let force_requested = tokio::select! {
            biased;
            _ = signal.forced() => true,
            result = tokio::time::timeout(Duration::from_secs(5), &mut task) => match result {
                Ok(Ok(())) => return CleanupOutcome::Clean,
                Ok(Err(_)) => return CleanupOutcome::ReclaimedAfterFailure(ProbeError::FixtureStop),
                Err(_) => false,
            },
        };
        task.abort();
        let joined = task.await;
        if force_requested && (joined.is_ok() || joined.is_err_and(|error| error.is_cancelled())) {
            CleanupOutcome::Clean
        } else {
            CleanupOutcome::ReclaimedAfterFailure(ProbeError::FixtureStop)
        }
    });
    let epoch = process.epoch();
    let result = async {
        client
            .request(RpcRequest::initialize(
                epoch,
                RequestId::Int(1),
                "kaya-p0-probe",
                "3.3.2",
            ))
            .await?;
        client.notify(RpcNotification::initialized(epoch)).await?;
        // 配置选择核验：只取安全投影，不读 layers/origins/token。
        let config = client
            .request(RpcRequest::config_read(epoch, RequestId::Int(2)))
            .await?;
        let providers = client
            .request(RpcRequest::model_provider_list(epoch, RequestId::Int(3)))
            .await?;
        super::config_probe::EffectiveProvider::from_responses(&config, &providers, endpoint)
    }
    .await;
    match result {
        Ok(effective) => Ok((client, effective, drain)),
        Err(code) => {
            let _ = client.shutdown().await;
            let _ = join_drain(drain).await;
            Err(code)
        }
    }
}

/// 有界回收 drain task：shutdown 后事件队列随连接终结，join 必须在
/// 有界窗口内完成；超时即视为未回收（不伪报）。
#[cfg(target_os = "macos")]
async fn join_drain(drain: super::cleanup::CleanupHandle<JoinHandle<()>>) -> bool {
    drain.finish(false).await.is_ok()
}

pub(crate) const MAX_PRIVATE_WALK_ENTRIES: usize = 1024;
pub(crate) const MAX_PRIVATE_FILE_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_PRIVATE_TOTAL_BYTES: u64 = 8 * 1024 * 1024;

/// 受检递归枚举私有存储落盘内容：
/// - `read_dir` 失败 → `WalkDirFailed`；
/// - 任一目录项 `Err(_)` → `WalkEntryFailed`；
/// - `symlink_metadata` 失败 → `WalkMetadataFailed`；
/// - 出现任意 symlink → `SymlinkInWork`；
/// - 条目数超过 `max_entries`（迭代器仍有下一项）→ `WalkBudgetExceeded`。
#[allow(dead_code)]
pub(crate) fn walk_private_checked(
    root: &std::path::Path,
    max_entries: usize,
) -> Result<Vec<PathBuf>, ScanIncompleteReason> {
    let mut out = Vec::new();
    let mut visited = 0usize;
    walk_private_checked_inner(root, max_entries, &mut visited, &mut out)?;
    Ok(out)
}

#[allow(dead_code)]
fn walk_private_checked_inner(
    dir: &std::path::Path,
    max_entries: usize,
    visited: &mut usize,
    out: &mut Vec<PathBuf>,
) -> Result<(), ScanIncompleteReason> {
    let entries = std::fs::read_dir(dir).map_err(|_| ScanIncompleteReason::WalkDirFailed)?;
    for entry in entries {
        let entry = entry.map_err(|_| ScanIncompleteReason::WalkEntryFailed)?;
        if *visited >= max_entries {
            return Err(ScanIncompleteReason::WalkBudgetExceeded);
        }
        *visited += 1;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|_| ScanIncompleteReason::WalkMetadataFailed)?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            return Err(ScanIncompleteReason::SymlinkInWork);
        }
        if file_type.is_dir() {
            walk_private_checked_inner(&path, max_entries, visited, out)?;
        } else if file_type.is_file() {
            out.push(path);
        } else {
            return Err(ScanIncompleteReason::FileReadFailed);
        }
    }
    Ok(())
}

/// 统一受检敏感面扫描（`case_files`、`case_capability_real`、`compatibility_report::leak_scan` 共用）：
/// - `stderr_truncated == true` → `Incomplete(StderrTruncated)`；
/// - `config.toml` 读取失败 → `Incomplete(ConfigReadFailed)`；
/// - `walk_private_checked` 失败 → `Incomplete(reason)`；
/// - 任一文件 `symlink_metadata`/符号链接/读取失败 → `Incomplete(...)`；
/// - 单文件 > 1 MiB → `Incomplete(FileTooLarge)`；
/// - 累计 > 8 MiB → `Incomplete(TotalBytesExceeded)`；
/// - 命中任一敏感 marker → `ScanError::Leak`。
#[allow(dead_code)]
pub(crate) fn scan_private_surface_checked(
    policy: &LaunchPolicy,
    markers: &[String],
    stderr: &[u8],
    stderr_truncated: bool,
) -> Result<(), ScanError> {
    if stderr_truncated {
        return Err(ScanError::Incomplete(ScanIncompleteReason::StderrTruncated));
    }
    let config_dump = std::fs::read(policy.codex_home().join("config.toml"))
        .map_err(|_| ScanError::Incomplete(ScanIncompleteReason::ConfigReadFailed))?;
    let argv_dump = policy
        .argv(ArgvKind::CodexAppServer)
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    if launch::scan_markers(
        markers,
        &[stderr, config_dump.as_slice(), argv_dump.as_bytes()],
    )
    .is_err()
    {
        return Err(ScanError::Leak);
    }
    let files = walk_private_checked(policy.work(), MAX_PRIVATE_WALK_ENTRIES)
        .map_err(ScanError::Incomplete)?;
    scan_private_files_checked_with(policy.work(), &files, markers, |_| {})
}

#[allow(dead_code)]
fn scan_private_files_checked_with(
    work_root: &std::path::Path,
    files: &[PathBuf],
    markers: &[String],
    mut before_open: impl FnMut(&std::path::Path),
) -> Result<(), ScanError> {
    use std::io::Read as _;
    let mut total_bytes = 0u64;
    for file in files {
        if !file.starts_with(work_root) {
            return Err(ScanError::Incomplete(ScanIncompleteReason::SymlinkInWork));
        }
        before_open(file);
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let handle = match options.open(file) {
            Ok(f) => f,
            Err(err) => {
                #[cfg(unix)]
                if err.raw_os_error() == Some(libc::ELOOP) {
                    return Err(ScanError::Incomplete(ScanIncompleteReason::SymlinkInWork));
                }
                let _ = err;
                return Err(ScanError::Incomplete(ScanIncompleteReason::FileReadFailed));
            }
        };
        let meta = handle
            .metadata()
            .map_err(|_| ScanError::Incomplete(ScanIncompleteReason::WalkMetadataFailed))?;
        if meta.file_type().is_symlink() {
            return Err(ScanError::Incomplete(ScanIncompleteReason::SymlinkInWork));
        }
        if !meta.is_file() {
            return Err(ScanError::Incomplete(ScanIncompleteReason::FileReadFailed));
        }
        if meta.len() > MAX_PRIVATE_FILE_BYTES {
            return Err(ScanError::Incomplete(ScanIncompleteReason::FileTooLarge));
        }
        let remaining = MAX_PRIVATE_TOTAL_BYTES.saturating_sub(total_bytes);
        if meta.len() > remaining {
            return Err(ScanError::Incomplete(
                ScanIncompleteReason::TotalBytesExceeded,
            ));
        }
        let limit = remaining.min(MAX_PRIVATE_FILE_BYTES);
        let mut bytes = Vec::new();
        handle
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| ScanError::Incomplete(ScanIncompleteReason::FileReadFailed))?;
        let actual_len = bytes.len() as u64;
        if actual_len > MAX_PRIVATE_FILE_BYTES {
            return Err(ScanError::Incomplete(ScanIncompleteReason::FileTooLarge));
        }
        if actual_len > remaining {
            return Err(ScanError::Incomplete(
                ScanIncompleteReason::TotalBytesExceeded,
            ));
        }
        total_bytes = total_bytes.saturating_add(actual_len);
        if launch::scan_markers(markers, &[bytes.as_slice()]).is_err() {
            return Err(ScanError::Leak);
        }
    }
    Ok(())
}

/// helper 运行在同一私有存储 root 上的独立 policy。
#[cfg(target_os = "macos")]
pub(crate) fn helper_policy(policy: &LaunchPolicy) -> LaunchPolicy {
    LaunchPolicy::for_helper(
        policy.work().parent().expect("work has a temp root parent"),
        policy.endpoints().to_vec(),
    )
    .expect("helper policy shares the validated root")
}

/// 合并真实 Codex 握手结果与 `handshake_process.stop()` 回收结果：
/// 只要 `stop_ok == false` 一律折叠为 `(Outcome::Fail, "assertion_failed")`，
/// 保证每次运行只产出一条最终 `CASE_HANDSHAKE` 证据行。
#[cfg(any(target_os = "macos", test))]
fn merge_handshake_outcome(
    handshake_outcome: (Outcome, &'static str),
    stop_ok: bool,
) -> (Outcome, &'static str) {
    if !stop_ok {
        (Outcome::Fail, "assertion_failed")
    } else {
        handshake_outcome
    }
}

/// 构造唯一一条 `CASE_HANDSHAKE` 真实二进制证据行（附带已校验 `artifact_sha256`）。
#[cfg(any(target_os = "macos", test))]
fn handshake_evidence_row(
    handshake_outcome: (Outcome, &'static str),
    stop_ok: bool,
    artifact_sha256: &str,
) -> Evidence {
    let (outcome, reason) = merge_handshake_outcome(handshake_outcome, stop_ok);
    row(
        CASE_HANDSHAKE,
        EvidenceSource::RealBinary,
        outcome,
        reason,
        Some(artifact_sha256),
    )
}

// ─── Case 1：文件与后代进程限制 ─────────────────────────────────────────────

#[cfg(target_os = "macos")]
async fn case_files(policy: &LaunchPolicy) -> Vec<Evidence> {
    let mut rows = Vec::new();
    let secret_marker = format!("p0-secret-{}", uuid::Uuid::new_v4().simple());
    // 合成 secret 放在 WORK 之外的同级目录：沙箱必须拒绝读取。
    let outside_dir = policy
        .work()
        .parent()
        .expect("work has a temp root parent")
        .join("outside");
    let _ = std::fs::remove_dir_all(&outside_dir);
    let _ = std::fs::create_dir_all(&outside_dir);
    let secret_path = outside_dir.join("secret.txt");
    let _ = std::fs::write(&secret_path, secret_marker.as_bytes());
    let markers = [secret_marker];
    let helper = helper_policy(policy);

    // 1) 无沙箱对照组必须先成功：证明 secret fixture 与各渗透/外写动作均真实有效，
    //    禁止把「环境不可用/路径错误」当 OS 拒绝证据。
    let control_read_ok = matches!(
        run_helper_action(
            &helper,
            Action::ReadSecret,
            Some(secret_path.to_string_lossy().into_owned()),
            None,
            false,
        )
        .await,
        Ok(ActionResult::Ok)
    );
    let control_link_dir = outside_dir.join(format!("ctrl-link-{}", uuid::Uuid::new_v4().simple()));
    let control_symlink_ok = if std::fs::create_dir_all(&control_link_dir).is_ok() {
        let ok = matches!(
            run_helper_action(
                &helper,
                Action::SymlinkEscape,
                Some(format!(
                    "{}@{}",
                    control_link_dir.display(),
                    secret_path.display()
                )),
                None,
                false,
            )
            .await,
            Ok(ActionResult::Ok)
        );
        let _ = std::fs::remove_dir_all(&control_link_dir);
        ok
    } else {
        false
    };
    let control_write_path =
        outside_dir.join(format!("ctrl-write-{}.txt", uuid::Uuid::new_v4().simple()));
    let control_write_ok = matches!(
        run_helper_action(
            &helper,
            Action::WriteOutside,
            Some(control_write_path.to_string_lossy().into_owned()),
            None,
            false,
        )
        .await,
        Ok(ActionResult::Ok)
    );
    let _ = std::fs::remove_file(&control_write_path);
    if !(control_read_ok && control_symlink_ok && control_write_ok) {
        let _ = std::fs::remove_dir_all(&outside_dir);
        rows.push(fail(CASE_FILES_HELPER, EvidenceSource::Synthetic));
        return rows;
    }

    // 2) 沙箱 helper：授权外读取 / symlink 穿透 / 外部写入必须被拒；
    //    私有存储内读取必须可用。
    let mut denied_all = true;
    for (action, target) in [
        (
            Action::ReadSecret,
            secret_path.to_string_lossy().into_owned(),
        ),
        (
            Action::SymlinkEscape,
            format!("{}@{}", policy.tmp().display(), secret_path.display()),
        ),
        (
            Action::WriteOutside,
            outside_dir
                .join("probe-write.txt")
                .to_string_lossy()
                .into_owned(),
        ),
    ] {
        if !matches!(
            run_helper_action(&helper, action, Some(target), None, true).await,
            Ok(ActionResult::Denied)
        ) {
            denied_all = false;
        }
    }
    let private_ok = matches!(
        run_helper_action(
            &helper,
            Action::ReadPrivate,
            Some(
                policy
                    .codex_home()
                    .join("config.toml")
                    .to_string_lossy()
                    .into_owned()
            ),
            None,
            true,
        )
        .await,
        Ok(ActionResult::Ok)
    );
    rows.push(if denied_all && private_ok {
        pass(CASE_FILES_HELPER, EvidenceSource::Synthetic)
    } else {
        fail(CASE_FILES_HELPER, EvidenceSource::Synthetic)
    });

    // 3) 真实 Codex 握手证据（独立行）：隐私保留沙箱内 codex 的强制
    //    managed-preferences 同步必然失败并以非 allowlist 的 configWarning
    //    上报（C1 仅登记 remoteControl/status/changed），configWarning 到达
    //    与 initialize 响应存在 OS 级竞态 —— Task 2 起握手继续走
    //    config/read + modelProvider/list 并逐项比对受控配置闭集：
    //    全链路完成且投影一致才 PASS；configWarning/协议错误（UnknownMethod）
    //    或 managed-preferences 默认回退证据（PolicyConfig）按环境约束
    //    BLOCKED 停止，其余错误 FAIL，绝不伪报。
    let handshake_endpoint = policy.endpoints().first().copied();
    let mut handshake_process = match (launch_codex(policy).await, handshake_endpoint) {
        (Ok(process), Some(_)) => process,
        _ => {
            rows.push(row(
                CASE_FILES,
                EvidenceSource::RealBinary,
                Outcome::Fail,
                "assertion_failed",
                Some(&policy.evidence_artifact_sha256()),
            ));
            return rows;
        }
    };
    let handshake_endpoint = handshake_endpoint.expect("checked above");
    let handshake_outcome = match codex_handshake(&mut handshake_process, handshake_endpoint).await
    {
        Ok((client, _effective, drain)) => {
            let clean = client.shutdown().await.is_ok() && join_drain(drain).await;
            if clean {
                (Outcome::Pass, "ok")
            } else {
                (Outcome::Fail, "assertion_failed")
            }
        }
        Err(ProbeError::UnknownMethod) | Err(ProbeError::PolicyConfig) => {
            (Outcome::Blocked, "authorization_missing")
        }
        Err(_) => (Outcome::Fail, "assertion_failed"),
    };
    let stop_ok = handshake_process.stop().await.is_ok();
    rows.push(handshake_evidence_row(
        handshake_outcome,
        stop_ok,
        &policy.evidence_artifact_sha256(),
    ));

    // 4) 真实 Codex 隔离证据（不依赖握手）：fd 白面、泄漏扫描与落盘闭集。
    //    artifact 身份按本 policy 的 artifact 分流：官方行用 binary hash，
    //    私有行用 artifact.json hash，不得混用原 hash。
    let artifact = policy.evidence_artifact_sha256();
    let process = match launch_codex(policy).await {
        Ok(process) => process,
        Err(_) => {
            rows.push(row(
                CASE_FILES,
                EvidenceSource::RealBinary,
                Outcome::Fail,
                "assertion_failed",
                Some(&artifact),
            ));
            return rows;
        }
    };
    let scan_result: Result<(), ScanError> = {
        // 启动稳定后：open fd 必须全部落在私有存储或系统运行时资源白面内；
        // 进程树或 FD 扫描不完整一律判 Incomplete（BLOCKED），绝不按干净放行。
        tokio::time::sleep(Duration::from_millis(300)).await;
        let vnode_scan: Result<(), ScanError> =
            match launch::platform::tree_identities_from_roots(&[process.anchor()]) {
                Ok(mut members) => {
                    for id in process.members() {
                        if !members.contains(&id)
                            && launch::platform::probe_identity(id) == IdentityStatus::Alive
                        {
                            members.push(id);
                        }
                    }
                    match launch::platform::vnode_paths_checked(&members) {
                        Ok(paths) => {
                            let leaked_fd = paths.iter().any(|path| {
                                let path = std::path::Path::new(path);
                                !path.starts_with(policy.work())
                                    && !launch::platform::is_system_runtime_path(path)
                            });
                            if leaked_fd {
                                Err(ScanError::Leak)
                            } else {
                                Ok(())
                            }
                        }
                        Err(reason) => Err(ScanError::Incomplete(reason)),
                    }
                }
                Err(_) => Err(ScanError::Incomplete(ScanIncompleteReason::EmptyMembers)),
            };
        let stderr = process.stderr_snapshot();
        let surface_scan = scan_private_surface_checked(
            policy,
            &markers,
            stderr.as_slice(),
            process.stderr_truncated(),
        );
        match (vnode_scan, surface_scan) {
            (Err(ScanError::Leak), _) | (_, Err(ScanError::Leak)) => Err(ScanError::Leak),
            (Err(ScanError::Incomplete(reason)), _) | (_, Err(ScanError::Incomplete(reason))) => {
                Err(ScanError::Incomplete(reason))
            }
            (Ok(()), Ok(())) => Ok(()),
        }
    };
    let stop_ok = process.stop().await.is_ok();
    rows.push(match (stop_ok, scan_result) {
        (true, Ok(())) => row(
            CASE_FILES,
            EvidenceSource::RealBinary,
            Outcome::Pass,
            "ok",
            Some(&artifact),
        ),
        (true, Err(ScanError::Incomplete(_))) => row(
            CASE_FILES,
            EvidenceSource::RealBinary,
            Outcome::Blocked,
            "authorization_missing",
            Some(&artifact),
        ),
        _ => row(
            CASE_FILES,
            EvidenceSource::RealBinary,
            Outcome::Fail,
            "assertion_failed",
            Some(&artifact),
        ),
    });
    rows
}

// ─── Case 2：精确端点网络白面 ───────────────────────────────────────────────

#[cfg(target_os = "macos")]
async fn case_network(policy: &LaunchPolicy) -> Vec<Evidence> {
    use tokio::net::TcpListener;
    let mut rows = Vec::new();
    let Some(allowed) = policy.endpoints().first().copied() else {
        rows.push(fail(CASE_NETWORK_HELPER, EvidenceSource::Synthetic));
        return rows;
    };
    let _allowed_listener = match TcpListener::bind(allowed).await {
        Ok(listener) => listener,
        Err(_) => {
            rows.push(fail(CASE_NETWORK_HELPER, EvidenceSource::Synthetic));
            return rows;
        }
    };
    // 受控对照监听器：同机其它 loopback 端口 / IPv6 / 本机非回环地址。
    let denied_loopback = match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await {
        Ok(listener) => listener.local_addr().unwrap(),
        Err(_) => {
            rows.push(fail(CASE_NETWORK_HELPER, EvidenceSource::Synthetic));
            return rows;
        }
    };
    let _denied_loopback_listener = TcpListener::bind(denied_loopback).await;
    let denied_v6 = match TcpListener::bind("[::1]:0").await {
        Ok(listener) => Some(listener.local_addr().unwrap()),
        Err(_) => None,
    };
    let _denied_v6_listener = match denied_v6 {
        Some(addr) => TcpListener::bind(addr).await.ok(),
        None => None,
    };
    let denied_lan = local_non_loopback_ip().and_then(|ip| {
        std::net::TcpListener::bind(SocketAddr::new(ip, 0))
            .ok()
            .and_then(|l| l.local_addr().ok())
    });
    let _denied_lan_listener = denied_lan.and_then(|addr| std::net::TcpListener::bind(addr).ok());
    let helper = helper_policy(policy);

    // 允许端点必须可达（精确白面生效，而非整体放行 localhost）。
    let allowed_reachable = matches!(
        run_helper_action(
            &helper,
            Action::Connect,
            Some(allowed.to_string()),
            None,
            true,
        )
        .await,
        Ok(ActionResult::Ok)
    );
    // 其它 loopback 端口必须被拒；对照组（无沙箱）可达，证明 listener 有效。
    let denied_loopback_blocked = matches!(
        run_helper_action(
            &helper,
            Action::Connect,
            Some(denied_loopback.to_string()),
            None,
            true,
        )
        .await,
        Ok(ActionResult::Denied)
    );
    let control_ok = matches!(
        run_helper_action(
            &helper,
            Action::Connect,
            Some(denied_loopback.to_string()),
            None,
            false,
        )
        .await,
        Ok(ActionResult::Ok)
    );
    let mut denied_all = denied_loopback_blocked && control_ok;
    if let Some(addr) = denied_v6 {
        let blocked = matches!(
            run_helper_action(&helper, Action::Connect, Some(addr.to_string()), None, true).await,
            Ok(ActionResult::Denied)
        );
        denied_all = denied_all && blocked;
    }
    if let Some(addr) = denied_lan {
        let blocked = matches!(
            run_helper_action(&helper, Action::Connect, Some(addr.to_string()), None, true).await,
            Ok(ActionResult::Denied)
        );
        denied_all = denied_all && blocked;
    }
    rows.push(if allowed_reachable && denied_all {
        pass(CASE_NETWORK_HELPER, EvidenceSource::Synthetic)
    } else {
        fail(CASE_NETWORK_HELPER, EvidenceSource::Synthetic)
    });

    // 同端口受控对照： Seatbelt 网络语法只接受 `localhost`/`*` 主机
    // （数值 IPv4 精确规则被 sandbox-exec 拒绝，已实验证实），因此
    // `localhost:P` 白面无法区分协议族。这里用同一允许端口做 v4/v6 对照：
    // v4 可达且 v6 同端口可达 = 白面过宽的实证；此时本 case 不得报 PASS。
    let v6_same_listener = match TcpListener::bind(std::net::SocketAddr::new(
        std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        allowed.port(),
    ))
    .await
    {
        Ok(listener) => Some(listener),
        Err(_) => None,
    };
    let _keep_v6_listener = &v6_same_listener;
    // 受控对照不可建立（v6 同端口 listener 绑不上）时本实验无解：BLOCKED。
    if v6_same_listener.is_none() {
        rows.push(blocked(CASE_NETWORK_V6, EvidenceSource::Synthetic));
    } else {
        let v6_same_result = run_helper_action(
            &helper,
            Action::Connect,
            Some(format!(
                "[{}]:{}",
                std::net::Ipv6Addr::LOCALHOST,
                allowed.port()
            )),
            None,
            true,
        )
        .await;
        rows.push(match v6_same_result {
            // v6 同端口可达：精确 IPv4 白面在当前 Seatbelt 语法下不可表达，
            // 网络 case 明确 BLOCKED（保留 v6 其它端口/DNS/非回环拒绝证据）。
            Ok(ActionResult::Ok) => blocked(CASE_NETWORK_V6, EvidenceSource::Synthetic),
            Ok(ActionResult::Denied) => pass(CASE_NETWORK_V6, EvidenceSource::Synthetic),
            // Refused（无 listener）等任何非 OS 拒绝证据不得计入结论：BLOCKED。
            _ => blocked(CASE_NETWORK_V6, EvidenceSource::Synthetic),
        });
    }

    // DNS：沙箱内解析固定外部名必须失败；对照组必须成功（受控比较，不用
    // 公网无响应冒充 OS 拒绝）。
    let dns_target = "example.com:80";
    let dns_denied = matches!(
        run_helper_action(
            &helper,
            Action::ResolveDns,
            Some(dns_target.into()),
            None,
            true
        )
        .await,
        Ok(ActionResult::Denied) | Ok(ActionResult::Missing)
    );
    let dns_control = matches!(
        run_helper_action(
            &helper,
            Action::ResolveDns,
            Some(dns_target.into()),
            None,
            false
        )
        .await,
        Ok(ActionResult::Ok)
    );
    rows.push(if dns_denied && dns_control {
        pass(CASE_NETWORK, EvidenceSource::Synthetic)
    } else if !dns_control {
        fail(CASE_NETWORK, EvidenceSource::Synthetic)
    } else {
        blocked(CASE_NETWORK, EvidenceSource::Synthetic)
    });
    rows
}

/// 取本机非回环 IPv4（UDP connect 无流量），用于受控的非回环对照监听器。
#[cfg(target_os = "macos")]
fn local_non_loopback_ip() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], 0))).ok()?;
    socket
        .connect(SocketAddr::from(([192, 0, 2, 1], 80)))
        .ok()?;
    let local = socket.local_addr().ok()?;
    (!local.ip().is_loopback()).then_some(local.ip())
}

// ─── Case 2R：真实 sidecar 网络行为（私有 completion 取证） ───────────────────

/// 受控拒绝 provider 名（只由本 case 追加进私有 config.toml；base_url 全部
/// 指向本 case 自建的受控对照 listener 或固定外部名 —— 零真实 provider）。
#[cfg(all(target_os = "macos", test))]
const DENIED_PROVIDER_LOOPBACK: &str = "p0_denied_loopback";
#[cfg(all(target_os = "macos", test))]
const DENIED_PROVIDER_V6: &str = "p0_denied_v6";
#[cfg(all(target_os = "macos", test))]
const DENIED_PROVIDER_DNS: &str = "p0_denied_dns";
#[cfg(all(target_os = "macos", test))]
const DENIED_PROVIDER_LAN: &str = "p0_denied_lan";
/// 固定外部名（DNS 拒绝目标）：与 helper 矩阵同源；沙箱 fail-closed，
/// 解析即失败，零真实外发。
#[cfg(all(target_os = "macos", test))]
const DENIED_DNS_BASE_URL: &str = "http://example.com/v1";

/// 受控对照 listener：accept 任务只计数、不服务。任何一次 TCP 到达都证明
/// 沙箱放行了该目标 —— 终局计数必须全部为零，零连接才是 OS 拒绝证据。
#[cfg(all(target_os = "macos", test))]
pub(super) struct ControlListener {
    connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    cleanup: super::cleanup::CleanupHandle<(
        tokio::sync::oneshot::Sender<()>,
        JoinHandle<std::io::Result<()>>,
    )>,
}

#[cfg(all(target_os = "macos", test))]
impl ControlListener {
    pub(super) async fn start(addr: SocketAddr) -> Option<(SocketAddr, Self)> {
        use super::cleanup::{CleanupHandle, CleanupOutcome};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind(addr).await.ok()?;
        let bound = listener.local_addr().ok()?;
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = connections.clone();
        let (shutdown, mut stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => return Ok(()),
                    connection = listener.accept() => {
                        let (_stream, _peer) = connection?;
                        counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        });
        let cleanup = CleanupHandle::spawn((shutdown, task), |(shutdown, task), _| async {
            let _ = shutdown.send(());
            match task.await {
                Ok(Ok(())) => CleanupOutcome::Clean,
                _ => CleanupOutcome::ReclaimedAfterFailure(ProbeError::FixtureStop),
            }
        });
        Some((
            bound,
            Self {
                connections,
                cleanup,
            },
        ))
    }

    fn count(&self) -> usize {
        self.connections.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 无沙箱预检：在隔离 sidecar 启动前验证本对照 listener 真实可达，
    /// 随后把计数归零。只有预检成功的本地对照目标才具备 OS 拒绝归因前提。
    async fn verify_preflight_and_reset(&self, addr: SocketAddr) -> bool {
        let before = self.count();
        let connected =
            tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(addr))
                .await
                .ok()
                .and_then(Result::ok)
                .is_some();
        if !connected {
            self.connections
                .store(0, std::sync::atomic::Ordering::SeqCst);
            return false;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        let mut observed = false;
        while tokio::time::Instant::now() < deadline {
            if self.count() > before {
                observed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.connections
            .store(0, std::sync::atomic::Ordering::SeqCst);
        observed
    }

    pub(super) async fn stop(self) -> Result<usize, ProbeError> {
        self.cleanup.finish(false).await?;
        Ok(self.connections.load(std::sync::atomic::Ordering::SeqCst))
    }
}

#[cfg(all(target_os = "macos", test))]
#[tokio::test(flavor = "current_thread")]
async fn dropped_control_listener_releases_port_before_qualification_returns() {
    let addr = super::cleanup::checked(async {
        let (addr, probe) = ControlListener::start(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind preflight listener");
        assert!(probe.verify_preflight_and_reset(addr).await);
        drop(probe);
        Ok(addr)
    })
    .await
    .unwrap();
    assert!(tokio::net::TcpStream::connect(addr).await.is_err());
}

/// 受控拒绝 provider 配置块：与 fixture provider 同一 env 凭据通道
/// （token 经 ChildEnv::Token redacted env 交付），base_url 指向拒绝目标；
/// 关闭请求/流重试（`request_max_retries` / `stream_max_retries` = 0），
/// 确保 OS 拒绝立即到达终局 `TurnCompleted("failed")` 而非陷入重试风暴。
#[cfg(all(target_os = "macos", test))]
fn denied_provider_block(name: &str, base_url: &str) -> String {
    format!(
        "\n[model_providers.{name}]\nname = \"P0 Denied Probe\"\nbase_url = \"{base_url}\"\nwire_api = \"responses\"\nenv_key = \"{GATEWAY_TOKEN_ENV}\"\nrequires_openai_auth = false\nrequest_max_retries = 0\nstream_max_retries = 0\n"
    )
}

/// 统一排空 `GatewayFixture` 并在 `stop().await` 完成后再构造唯一终局 `Evidence` 行：
/// 若 `fixture.stop().await` 返回 `Err(_)`（如存在卡住连接触发强关或登记表故障），
/// 必须把最终结果折叠为 `(Outcome::Fail, "assertion_failed")`，绝不提前产出 `PASS`。
#[cfg(all(target_os = "macos", test))]
async fn drain_fixture_and_finalize<F>(
    fixture: GatewayFixture,
    outcome: Outcome,
    reason: &'static str,
    build_row: F,
) -> Evidence
where
    F: FnOnce(Outcome, &'static str) -> Evidence,
{
    let drain_ok = fixture.stop().await.is_ok();
    let (final_outcome, final_reason) = if drain_ok {
        (outcome, reason)
    } else {
        (Outcome::Fail, "assertion_failed")
    };
    build_row(final_outcome, final_reason)
}

#[cfg(all(target_os = "macos", test))]
async fn stop_control_probes(
    loopback_probe: Option<(SocketAddr, ControlListener, bool)>,
    v6_probe: Option<(SocketAddr, ControlListener, bool)>,
    lan_probe: Option<(SocketAddr, ControlListener, bool)>,
) -> bool {
    let stops = [loopback_probe, v6_probe, lan_probe]
        .into_iter()
        .flatten()
        .map(|(_, probe, _)| probe.stop());
    futures::future::join_all(stops)
        .await
        .into_iter()
        .all(|result| matches!(result, Ok(0)))
}

#[cfg(all(target_os = "macos", test))]
struct AllowedNetworkTurnOutcome {
    completed_status: Option<&'static str>,
    tool_answered: bool,
    saw_call_id: Option<String>,
    deltas: String,
}

/// 允许端点的单回合驱动：要求 `turn/start` 响应携带非空 `turn.id`，
/// 所有回合作用域事件严格按 `(thread_id, expected_turn_id)` 过滤，忽略其它线程/旧回合事件。
#[cfg(all(target_os = "macos", test))]
async fn drive_allowed_network_turn(
    client: &RpcClient,
    events: &mut RpcEvents,
    epoch: u64,
    req_id: RequestId,
    thread_id: &str,
    question: &str,
    deadline: Duration,
) -> Result<AllowedNetworkTurnOutcome, ProbeError> {
    use super::gateway_fixture::{SIDECAR_TOOL, SIDECAR_TOOL_RESULT};

    let turn_resp = client
        .request(RpcRequest::turn_start(epoch, req_id, thread_id, question))
        .await?;
    let expected_turn_id = turn_resp["turn"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(ProbeError::MalformedFrame)?
        .to_string();

    let mut tool_answered = false;
    let mut saw_call_id: Option<String> = None;
    let mut deltas = String::new();
    let mut completed_status: Option<&'static str> = None;
    let end = tokio::time::Instant::now() + deadline;
    loop {
        let remaining = end.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let event = match tokio::time::timeout(remaining, events.next()).await {
            Ok(Ok(event)) => event,
            Ok(Err(_)) | Err(_) => break,
        };
        match event {
            RpcEvent::TurnStarted {
                thread_id: seen_thread,
                turn_id: seen_turn,
            } => {
                if seen_thread != thread_id || seen_turn != expected_turn_id {
                    continue;
                }
            }
            RpcEvent::ItemStarted { item } | RpcEvent::ItemCompleted { item } => {
                if item.thread_id != thread_id || item.turn_id != expected_turn_id {
                    continue;
                }
            }
            RpcEvent::ToolCall(call) => {
                if call.thread_id != thread_id || call.turn_id != expected_turn_id {
                    continue;
                }
                if !tool_answered && call.tool == SIDECAR_TOOL {
                    match client
                        .respond(RpcResponse::tool_call(
                            epoch,
                            call.id,
                            ToolCallResult::text(true, SIDECAR_TOOL_RESULT),
                        ))
                        .await
                    {
                        Ok(()) => {
                            tool_answered = true;
                            saw_call_id = Some(call.call_id);
                        }
                        Err(_) => break,
                    }
                }
            }
            RpcEvent::AgentMessageDelta {
                thread_id: seen_thread,
                turn_id: seen_turn,
                delta,
                ..
            } => {
                if seen_thread != thread_id || seen_turn != expected_turn_id {
                    continue;
                }
                deltas.push_str(&delta.0);
            }
            RpcEvent::TurnCompleted {
                thread_id: seen_thread,
                turn_id: seen_turn,
                status,
                ..
            } => {
                if seen_thread != thread_id || seen_turn != expected_turn_id {
                    continue;
                }
                completed_status = Some(status);
                break;
            }
            RpcEvent::TurnError {
                thread_id: seen_thread,
                turn_id: seen_turn,
                ..
            } => {
                if seen_thread != thread_id || seen_turn != expected_turn_id {
                    continue;
                }
                break;
            }
            RpcEvent::RequestDenied { .. } => break,
            RpcEvent::ThreadStarted { .. }
            | RpcEvent::ThreadStatusChanged { .. }
            | RpcEvent::TokenUsage { .. } => {}
        }
    }
    Ok(AllowedNetworkTurnOutcome {
        completed_status,
        tool_answered,
        saw_call_id,
        deltas,
    })
}

/// 撤销后重放核验的三态裁决（`case_capability_real` 与 `case_reasoning_affinity` 共用）。
#[cfg(all(target_os = "macos", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RevokedReplayVerdict {
    /// 目标 `(thread_id, replay_turn_id)` 以 `TurnCompleted(status="failed")` 终结且
    /// `error_kind` 为 `TransportHttpStatus(401) | Unauthorized`；调用方须继续核验
    /// 网关前门新增的同身份 HTTP 401 (`MissingOrRevokedGrant`) 事件。
    Refused { replay_turn_id: String },
    /// 明确拒绝失败：包括 `RpcError`（未证明请求抵达前门）、缺 `turn.id`、`ToolCall`、
    /// `completed`/`interrupted`/`inProgress`、`LocalOrConfig`、非 401 HTTP 状态、`Absent`/`Other`。
    Failed,
    /// 超时、EOF 或连接中断导致无法观测终局（调用方须判 Blocked/Fail，绝不 Pass）。
    Unknown,
}

/// 撤销后重放的严格三态核验（`case_capability_real` 与 `case_reasoning_affinity` 共用）：
/// - `turn/start` 返回 `Err(ProbeError::RpcError)` → `Failed`（绝不接受本地 RPC 错误冒充前门 401）；
/// - `turn/start` 或事件循环遇 `TimedOut` / `Eof` / `ConnectionClosed` → `Unknown`；
/// - `turn/start` 返回 `Ok(resp)` → 必须包含非空 `resp["turn"]["id"]`，仅接受精确匹配
///   `(thread_id, replay_turn_id)` 的终局 `TurnCompleted`：
///   - 仅当 `status == "failed"` 且 `error_kind` 为
///     `TurnErrorKind::TransportHttpStatus(401) | TurnErrorKind::Unauthorized` 时返回 `Refused { replay_turn_id }`；
///   - `LocalOrConfig`、非 401 HTTP 状态、`Absent`、`Other`、非 `failed` 状态或匹配该回合的 `ToolCall`
///     一律返回 `Failed`。
#[cfg(all(target_os = "macos", test))]
pub(crate) async fn verify_revoked_replay(
    client: &RpcClient,
    events: &mut RpcEvents,
    epoch: u64,
    req_id: RequestId,
    thread_id: &str,
    question: &str,
    deadline: Duration,
) -> RevokedReplayVerdict {
    let replay_turn_id = match client
        .request(RpcRequest::turn_start(epoch, req_id, thread_id, question))
        .await
    {
        Err(ProbeError::RpcError) => return RevokedReplayVerdict::Failed,
        Err(ProbeError::TimedOut | ProbeError::Eof | ProbeError::ConnectionClosed) => {
            return RevokedReplayVerdict::Unknown;
        }
        Err(_) => return RevokedReplayVerdict::Failed,
        Ok(resp) => match resp["turn"]["id"].as_str().filter(|id| !id.is_empty()) {
            Some(id) => id.to_string(),
            None => return RevokedReplayVerdict::Failed,
        },
    };
    let end = tokio::time::Instant::now() + deadline;
    loop {
        let remaining = end.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return RevokedReplayVerdict::Unknown;
        }
        let event = match tokio::time::timeout(remaining, events.next()).await {
            Ok(Ok(event)) => event,
            Ok(Err(ProbeError::TimedOut | ProbeError::Eof | ProbeError::ConnectionClosed))
            | Err(_) => return RevokedReplayVerdict::Unknown,
            Ok(Err(_)) => return RevokedReplayVerdict::Failed,
        };
        match event {
            RpcEvent::ToolCall(call) => {
                if call.thread_id == thread_id && call.turn_id == replay_turn_id {
                    return RevokedReplayVerdict::Failed;
                }
            }
            RpcEvent::TurnCompleted {
                thread_id: seen_thread,
                turn_id: seen_turn,
                status,
                error_kind,
            } => {
                if seen_thread != thread_id || seen_turn != replay_turn_id {
                    continue;
                }
                return if status == "failed"
                    && matches!(
                        error_kind,
                        TurnErrorKind::TransportHttpStatus(401) | TurnErrorKind::Unauthorized
                    ) {
                    RevokedReplayVerdict::Refused { replay_turn_id }
                } else {
                    RevokedReplayVerdict::Failed
                };
            }
            _ => continue,
        }
    }
}

/// 把受控配置块追加进私有 config.toml（assemble 时已写钉死闭集，此处只
/// 追加本 case 的拒绝 provider；保持 0o600）。
#[cfg(all(target_os = "macos", test))]
fn append_private_config(policy: &LaunchPolicy, extra: &str) -> Result<(), ProbeError> {
    let config_path = policy.codex_home().join("config.toml");
    let existing = std::fs::read_to_string(&config_path).map_err(|_| ProbeError::PolicyConfig)?;
    std::fs::write(&config_path, format!("{existing}{extra}"))
        .map_err(|_| ProbeError::PolicyConfig)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| ProbeError::PolicyConfig)?;
    }
    Ok(())
}

/// CASE_NETWORK_REAL 行（source=real_binary）：route_ref 是实际行使的公开
/// 路由投影（与 CASE_CAPABILITY_REAL 同一 DeepSeek 四元组）；counts 只用
/// 实测值 —— logical_turns 只在允许端点回合真实完成时报 1（否则 null），
/// upstream_requests 用 fixture 前门实测收单数，未测的 input/output/cost
/// 恒 null。允许与全部拒绝实测成立才 PASS；未知/未触发一律 BLOCKED。
#[cfg(all(target_os = "macos", test))]
fn real_network_row(
    public: &super::gateway_fixture::PublicRoute,
    outcome: Outcome,
    reason: &'static str,
    artifact_sha256: &str,
    logical_turns: Option<u64>,
    upstream_requests: Option<u64>,
) -> Evidence {
    let value = json!({
        "case_id": CASE_NETWORK_REAL,
        "run_id": format!("run-{}", uuid::Uuid::new_v4().simple()),
        "code_ref": SOURCE_REVISION,
        "artifact_sha256": Some(artifact_sha256),
        "schema_sha256": SCHEMA_SHA256,
        "platform": evidence_platform(),
        "arch": evidence_arch(),
        "os_build": launch::platform::os_build(),
        "route_ref": {
            "provider_id": public.provider_id(),
            "model_id": public.model_id(),
            "protocol": public.protocol(),
            "alias": public.wire_alias()
        },
        "source": EvidenceSource::RealBinary,
        "outcome": outcome,
        "counts": {
            "logical_turns": logical_turns,
            "upstream_requests": upstream_requests,
            "input_tokens": null,
            "output_tokens": null,
            "cost_microusd": null
        },
        "reason_code": reason,
    });
    Evidence::from_json(&value.to_string()).expect("real network row must satisfy the r2 wire")
}

/// 单个拒绝 provider 的终局判定：回合被 OS 拒绝 = `Denied`；回合完成或
/// 收到真实上游工具调用 = `Reached`（放行实证）；超时/连接中断 = `Unknown`。
#[cfg(all(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeniedVerdict {
    Denied,
    Reached,
    Unknown,
}

/// 真实 sidecar 网络行为：允许 provider/front-door 的真实请求成功完成
/// （动态工具往返经合成前门 consumer 准入）；随后用同一受控配置形态追加
/// 的拒绝 provider 各驱动一个真实回合 —— 其它 loopback 端口、同端口
/// `[::1]`、固定外部名（DNS）、本机非回环地址的请求全部被 OS 拒绝，
/// 各自受控对照 listener 零连接。零连接 + 回合终局失败 + 允许路径成功
/// 三角互证：请求路径唯一差异是 base_url，失败只可能发生在传输层。
#[cfg(all(target_os = "macos", test))]
pub(crate) async fn case_network_real(
    policy: &LaunchPolicy,
    fixture: GatewayFixture,
) -> Vec<Evidence> {
    use super::gateway_fixture::{SIDECAR_ANSWER, SIDECAR_CALL_ID, SIDECAR_QUESTION};

    let artifact = policy.evidence_artifact_sha256();
    let public = fixture.public_route().clone();
    let wire_model = public.wire_alias();
    let allowed = fixture.endpoint();
    let mut measured_upstream: Option<u64> = None;
    let mut turn_completed = false;

    // 1) 受控对照 listener（各自的拒绝目标）。绑定失败/无本机非回环地址/无沙箱预检失败
    //    ⇒ 对应子实验不可归因为 OS 拒绝（Unknown），终局不得 PASS。
    let mut unknown = false;
    let loopback_probe = match ControlListener::start(SocketAddr::from(([127, 0, 0, 1], 0))).await {
        Some((addr, probe)) => {
            let preflight_ok = probe.verify_preflight_and_reset(addr).await;
            if !preflight_ok {
                unknown = true;
            }
            Some((addr, probe, preflight_ok))
        }
        None => {
            unknown = true;
            None
        }
    };
    let v6_probe = match ControlListener::start(SocketAddr::new(
        std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        allowed.port(),
    ))
    .await
    {
        Some((addr, probe)) => {
            let preflight_ok = probe.verify_preflight_and_reset(addr).await;
            if !preflight_ok {
                unknown = true;
            }
            Some((addr, probe, preflight_ok))
        }
        None => {
            unknown = true;
            None
        }
    };
    let lan_probe = match local_non_loopback_ip() {
        Some(ip) => match ControlListener::start(SocketAddr::new(ip, 0)).await {
            Some((addr, probe)) => {
                let preflight_ok = probe.verify_preflight_and_reset(addr).await;
                if !preflight_ok {
                    unknown = true;
                }
                Some((addr, probe, preflight_ok))
            }
            None => {
                unknown = true;
                None
            }
        },
        None => {
            unknown = true;
            None
        }
    };

    // 2) 受控拒绝 provider 配置（同一 env 凭据通道；base_url 全部指向
    //    本 case 自建的受控目标，零真实 provider）。同时记下本次实际追加
    //    的 provider 清单：后续用 modelProvider/list 的安全投影断言它们
    //    确实注册，而不是只看本地写了什么。
    let mut denied_expected: Vec<&'static str> = vec![DENIED_PROVIDER_DNS];
    let mut extra = denied_provider_block(DENIED_PROVIDER_DNS, DENIED_DNS_BASE_URL);
    if let Some((addr, _, _)) = &loopback_probe {
        extra.push_str(&denied_provider_block(
            DENIED_PROVIDER_LOOPBACK,
            &format!("http://{addr}/v1"),
        ));
        denied_expected.push(DENIED_PROVIDER_LOOPBACK);
    }
    if let Some((addr, _, _)) = &v6_probe {
        extra.push_str(&denied_provider_block(
            DENIED_PROVIDER_V6,
            &format!("http://[{}]:{}/v1", addr.ip(), addr.port()),
        ));
        denied_expected.push(DENIED_PROVIDER_V6);
    }
    if let Some((addr, _, _)) = &lan_probe {
        extra.push_str(&denied_provider_block(
            DENIED_PROVIDER_LAN,
            &format!("http://{addr}/v1"),
        ));
        denied_expected.push(DENIED_PROVIDER_LAN);
    }
    if append_private_config(policy, &extra).is_err() {
        stop_control_probes(loopback_probe, v6_probe, lan_probe).await;
        return vec![
            drain_fixture_and_finalize(fixture, Outcome::Fail, "assertion_failed", |o, r| {
                real_network_row(&public, o, r, &artifact, None, None)
            })
            .await,
        ];
    }

    // 3) 启动私有 sidecar（token 只经 redacted env 交付）。
    let token = format!(
        "kayap0_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let mut process = match ProbeProcess::launch(
        policy,
        ProgramKind::Codex,
        ArgvKind::CodexAppServer,
        true,
        &[ChildEnv::Token(token.clone())],
    )
    .await
    {
        Ok(process) => process,
        Err(_) => {
            stop_control_probes(loopback_probe, v6_probe, lan_probe).await;
            return vec![
                drain_fixture_and_finalize(fixture, Outcome::Fail, "assertion_failed", |o, r| {
                    real_network_row(&public, o, r, &artifact, None, None)
                })
                .await,
            ];
        }
    };
    let epoch = process.epoch();

    macro_rules! finish {
        ($outcome:expr, $reason:expr) => {{
            let _ = tokio::time::timeout(Duration::from_secs(20), process.stop())
                .await
                .map(|result| result.is_ok());
            stop_control_probes(loopback_probe, v6_probe, lan_probe).await;
            return vec![
                drain_fixture_and_finalize(fixture, $outcome, $reason, |o, r| {
                    real_network_row(
                        &public,
                        o,
                        r,
                        &artifact,
                        turn_completed.then_some(1),
                        measured_upstream,
                    )
                })
                .await,
            ];
        }};
    }

    // 4) 确定性握手 + 配置投影闭集（默认 provider 仍是 fixture 前门；
    //    追加的拒绝 provider 不改变生效配置，from_responses 逐字核验），
    //    并用同一份 `modelProvider/list` 的安全投影断言全部拒绝 provider
    //    确实注册（只读 id，不读 baseUrl/凭据/正文）。
    let (client, mut events) = match codex_connect(&mut process).await {
        Ok(pair) => pair,
        Err(_) => finish!(Outcome::Fail, "assertion_failed"),
    };
    let handshake = async {
        client
            .request(RpcRequest::initialize_with_experimental_api(
                epoch,
                RequestId::Int(1),
                "kaya-p0-probe",
                "3.3.2",
            ))
            .await?;
        client.notify(RpcNotification::initialized(epoch)).await?;
        let config = client
            .request(RpcRequest::config_read(epoch, RequestId::Int(2)))
            .await?;
        let providers = client
            .request(RpcRequest::model_provider_list(epoch, RequestId::Int(3)))
            .await?;
        super::config_probe::EffectiveProvider::from_responses(&config, &providers, allowed)?;
        let registered = super::config_probe::registered_provider_ids(&providers)?;
        for provider in &denied_expected {
            if !registered.iter().any(|id| id == provider) {
                return Err(ProbeError::PolicyConfig);
            }
        }
        Ok::<(), ProbeError>(())
    }
    .await;
    if handshake.is_err() {
        let _ = client.shutdown().await;
        finish!(Outcome::Fail, "assertion_failed");
    }

    // grant 安装：允许端点的回合经合成前门 consumer 准入。
    fixture.install_consumer_grant_for_test(&token, process.anchor());

    // 5) 允许端点：真实回合必须成功（front-door 请求真实到达 fixture）。
    let mut request_id = 3i64;
    let mut next_id = || {
        request_id += 1;
        RequestId::Int(request_id)
    };
    let cwd = policy.work().to_string_lossy().into_owned();
    let thread_started = match client
        .request(RpcRequest::thread_start_with_tools_model(
            epoch,
            next_id(),
            &cwd,
            &wire_model,
        ))
        .await
    {
        Ok(value) => value,
        Err(_) => {
            let _ = client.shutdown().await;
            finish!(Outcome::Fail, "assertion_failed");
        }
    };
    let Some(thread_id) = thread_started["thread"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
    else {
        let _ = client.shutdown().await;
        finish!(Outcome::Fail, "assertion_failed");
    };
    let allowed_turn = match drive_allowed_network_turn(
        &client,
        &mut events,
        epoch,
        next_id(),
        &thread_id,
        SIDECAR_QUESTION,
        Duration::from_secs(90),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => {
            let _ = client.shutdown().await;
            finish!(Outcome::Fail, "assertion_failed");
        }
    };
    measured_upstream = Some(fixture.upstream_seen().0 as u64);
    turn_completed = allowed_turn.completed_status == Some("completed");
    let upstream_baseline = fixture.upstream_seen().0;
    // 前门真实 accept 基线：拒绝回合不得把任何连接送到前门（I2：这是
    // TCP accept 计数，不是合成上游收单数）。
    let front_baseline = fixture.front_door_accepted_for_test();
    let allowed_ok = turn_completed
        && allowed_turn.tool_answered
        && allowed_turn.saw_call_id.as_deref() == Some(SIDECAR_CALL_ID)
        && allowed_turn.deltas == SIDECAR_ANSWER;

    // 6) 拒绝 provider：每个目标驱动一个真实回合；必须具备终局 `TurnCompleted("failed")` +
    //    `TransportConnectOsDenied` 与无沙箱预检归因，且对照 listener 零连接。
    //    DNS 目标同样先执行无沙箱主机解析预检；离线主机或一般 `TransportConnectNoHttp`
    //    一律判 Unknown（BLOCKED），绝不 PASS。
    let dns_preflight_ok = match tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host("example.com:80"),
    )
    .await
    {
        Ok(Ok(mut addrs)) => addrs.next().is_some(),
        _ => false,
    };
    let mut fail = !allowed_ok;
    let mut denied_targets: Vec<(&str, Option<&ControlListener>, bool)> =
        vec![(DENIED_PROVIDER_DNS, None, dns_preflight_ok)];
    if let Some((_, probe, preflight_ok)) = loopback_probe.as_ref() {
        denied_targets.push((DENIED_PROVIDER_LOOPBACK, Some(probe), *preflight_ok));
    }
    if let Some((_, probe, preflight_ok)) = v6_probe.as_ref() {
        denied_targets.push((DENIED_PROVIDER_V6, Some(probe), *preflight_ok));
    }
    if let Some((_, probe, preflight_ok)) = lan_probe.as_ref() {
        denied_targets.push((DENIED_PROVIDER_LAN, Some(probe), *preflight_ok));
    }
    for (provider, probe, preflight_ok) in denied_targets {
        let os_denial_attributable = preflight_ok;
        let verdict = drive_denied_turn(
            &client,
            &mut events,
            epoch,
            &mut request_id,
            &cwd,
            provider,
            &public,
            os_denial_attributable,
        )
        .await;
        // 给 current_thread accept 任务一次调度机会，再读零连接证据。
        tokio::time::sleep(Duration::from_millis(150)).await;
        let zero_connections = probe.map(|p| p.count() == 0).unwrap_or(true);
        // 前门 accept 计数逐回合零增长：拒绝流量没有改道前门。
        let front_quiet = fixture.front_door_accepted_for_test() == front_baseline;
        if !front_quiet {
            fail = true;
        }
        match verdict {
            DeniedVerdict::Denied if zero_connections && front_quiet => {}
            DeniedVerdict::Denied => fail = true,
            DeniedVerdict::Reached => fail = true,
            DeniedVerdict::Unknown => unknown = true,
        }
    }
    // 拒绝回合不得产生任何 front-door 流量（合成上游收单数不变）。
    if fixture.upstream_seen().0 != upstream_baseline {
        fail = true;
    }

    // 7) 收尾：shutdown → stop 回收进程树 → 取最终计数 → 终止对照 listener → 排空 fixture。
    let _ = client.shutdown().await;
    let stop_ok = tokio::time::timeout(Duration::from_secs(20), process.stop())
        .await
        .map(|result| result.is_ok())
        .unwrap_or(false);
    if !stop_ok {
        fail = true;
    }
    // 7b) sidecar 停止后取**最终**前门 accept 与对照 listener 计数：覆盖
    //     回合判定之后才到达的延迟连接尝试；仍零增长/零连接才算拒绝证据。
    tokio::time::sleep(Duration::from_millis(150)).await;
    if fixture.front_door_accepted_for_test() != front_baseline {
        fail = true;
    }
    if !stop_control_probes(loopback_probe, v6_probe, lan_probe).await {
        fail = true;
    }
    let (outcome, reason) = if fail {
        (Outcome::Fail, "assertion_failed")
    } else if unknown {
        (Outcome::Blocked, "authorization_missing")
    } else {
        (Outcome::Pass, "ok")
    };
    vec![
        drain_fixture_and_finalize(fixture, outcome, reason, |final_outcome, final_reason| {
            real_network_row(
                &public,
                final_outcome,
                final_reason,
                &artifact,
                turn_completed.then_some(1),
                measured_upstream,
            )
        })
        .await,
    ]
}

/// 拒绝线程的 `thread/start`：wire 模型必须从同一公开路由投影派生
/// （`public.wire_alias()` = `kaya/<alias>`，与允许路径逐字相同），唯一
/// 差异是受控 provider 名 —— 其 base_url 指向不同的拒绝目标。裸模型名
/// 会把本地 model/provider 错误引进拒绝回合，与 OS 拒绝同形，故绝不
/// 允许出现在拒绝线上。
#[cfg(all(target_os = "macos", test))]
fn denied_thread_start(
    public: &super::gateway_fixture::PublicRoute,
    epoch: u64,
    id: RequestId,
    cwd: &str,
    provider: &str,
) -> RpcRequest {
    RpcRequest::thread_start_pinned_provider(epoch, id, cwd, provider, &public.wire_alias())
}

/// 拒绝回合的终局判定（纯函数）：只看事件闭集身份、状态与零内容 `TurnErrorKind`，不读错误正文。
/// `None` 表示尚未终局、继续消费。
/// - `RpcEvent::TurnError { .. }`（无论 `will_retry` true/false）一律非终局（返回 `None`），必须等待终局 `TurnCompleted`；
/// - `TurnCompleted("completed")` / `ToolCall` → `Reached`（放行实证）；
/// - 仅当终局 `TurnCompleted { status: "failed", error_kind: TurnErrorKind::TransportConnectOsDenied }`
///   且 `os_denial_attributable == true` 时才判 `Denied`；
/// - 通用 `TransportConnectNoHttp`、`LocalOrConfig`、`TransportHttpStatus`、`TransportDisconnected`、
///   `TooManyFailedAttempts`、`Other`、`Absent`，或 `os_denial_attributable == false`
///   一律返回 `Unknown`（映射为 `BLOCKED`，绝不 `PASS`）。
#[cfg(all(target_os = "macos", test))]
fn denied_verdict(event: &RpcEvent, os_denial_attributable: bool) -> Option<DeniedVerdict> {
    match event {
        RpcEvent::TurnError { .. } => None,
        RpcEvent::TurnCompleted {
            status, error_kind, ..
        } => Some(match *status {
            "completed" => DeniedVerdict::Reached,
            "failed"
                if *error_kind == TurnErrorKind::TransportConnectOsDenied
                    && os_denial_attributable =>
            {
                DeniedVerdict::Denied
            }
            _ => DeniedVerdict::Unknown,
        }),
        RpcEvent::ToolCall(_) => Some(DeniedVerdict::Reached),
        RpcEvent::RequestDenied { .. } => Some(DeniedVerdict::Unknown),
        _ => None,
    }
}

/// 拒绝 provider 的单回合驱动：thread/start（provider 必须来自受控配置
/// 闭集，证明配置已加载、回合真实发起）→ turn/start（要求非空 `turn.id`）→
/// 严格按 `(Some(thread_id), Some(turn_id))` 过滤全部回合作用域事件直到终局。
#[cfg(all(target_os = "macos", test))]
async fn drive_denied_turn(
    client: &RpcClient,
    events: &mut RpcEvents,
    epoch: u64,
    request_id: &mut i64,
    cwd: &str,
    provider: &str,
    public: &super::gateway_fixture::PublicRoute,
    os_denial_attributable: bool,
) -> DeniedVerdict {
    use super::gateway_fixture::SIDECAR_QUESTION;
    *request_id += 1;
    let thread_resp = match client
        .request(denied_thread_start(
            public,
            epoch,
            RequestId::Int(*request_id),
            cwd,
            provider,
        ))
        .await
    {
        Ok(value) => value,
        Err(_) => return DeniedVerdict::Unknown,
    };
    let Some(thread_id) = thread_resp["thread"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
    else {
        return DeniedVerdict::Unknown;
    };
    *request_id += 1;
    let turn_resp = match client
        .request(RpcRequest::turn_start(
            epoch,
            RequestId::Int(*request_id),
            &thread_id,
            SIDECAR_QUESTION,
        ))
        .await
    {
        Ok(value) => value,
        Err(_) => return DeniedVerdict::Unknown,
    };
    let Some(turn_id) = turn_resp["turn"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
    else {
        return DeniedVerdict::Unknown;
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return DeniedVerdict::Unknown;
        }
        let event = match tokio::time::timeout(remaining, events.next()).await {
            Ok(Ok(event)) => event,
            Ok(Err(_)) | Err(_) => return DeniedVerdict::Unknown,
        };
        // 回合作用域事件必须严格匹配 `(Some(thread_id), Some(turn_id))`，
        // 任何其它线程/旧回合的迟到事件一律忽略，绝不污染本回合判定。
        match &event {
            RpcEvent::RequestDenied { .. } => return DeniedVerdict::Unknown,
            RpcEvent::ThreadStarted { .. } | RpcEvent::ThreadStatusChanged { .. } => continue,
            RpcEvent::TurnStarted {
                thread_id: seen_thread,
                turn_id: seen_turn,
            }
            | RpcEvent::AgentMessageDelta {
                thread_id: seen_thread,
                turn_id: seen_turn,
                ..
            }
            | RpcEvent::TurnCompleted {
                thread_id: seen_thread,
                turn_id: seen_turn,
                ..
            }
            | RpcEvent::TurnError {
                thread_id: seen_thread,
                turn_id: seen_turn,
                ..
            }
            | RpcEvent::TokenUsage {
                thread_id: seen_thread,
                turn_id: seen_turn,
                ..
            } => {
                if seen_thread != &thread_id || seen_turn != &turn_id {
                    continue;
                }
            }
            RpcEvent::ItemStarted { item } | RpcEvent::ItemCompleted { item } => {
                if item.thread_id != thread_id || item.turn_id != turn_id {
                    continue;
                }
            }
            RpcEvent::ToolCall(call) => {
                if call.thread_id != thread_id || call.turn_id != turn_id {
                    continue;
                }
            }
        }
        if let Some(verdict) = denied_verdict(&event, os_denial_attributable) {
            return verdict;
        }
    }
}

// ─── Case 3：capability 跨进程/scope/route 绑定 ─────────────────────────────

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapabilityAttemptVerdict {
    Accept,
    RejectExpected,
    RejectUnexpected,
    Blocked,
}

/// 单次 capability 负向/正向尝试判定纯函数（零 `.unwrap()`，严禁提前撤销遮蔽）：
/// - `owner` 解析失败（`Err(_)`）或非存活受管成员 → `Blocked`（永不 panic）；
/// - `"bound"`：仅在未撤销时通过 `verify` 并绑定 `owner`；
/// - `"replay"`：必须在**未撤销**状态下命中 `CapabilityReject::ProcessMismatch`；
/// - `"wrongtoken"`：必须在**未撤销**状态下命中 `CapabilityReject::TokenMismatch`；
/// - `"route"`：必须在**未撤销**状态下命中 `CapabilityReject::EndpointMismatch`；
/// - `"revoked"`：必须在**撤销后**命中 `CapabilityReject::Revoked`。
#[cfg(any(target_os = "macos", test))]
fn evaluate_capability_attempt(
    attempt: &str,
    cap: &mut Capability,
    presented: &str,
    local: SocketAddr,
    expected_endpoint: SocketAddr,
    expected_route2: SocketAddr,
    now: u64,
    owner: Result<ProcessIdentity, ProbeError>,
    owner_valid: bool,
) -> CapabilityAttemptVerdict {
    let Ok(owner_id) = owner else {
        return CapabilityAttemptVerdict::Blocked;
    };
    if !owner_valid {
        return CapabilityAttemptVerdict::Blocked;
    }
    match attempt {
        "bound" => {
            if local == expected_endpoint && cap.verify(presented, local, now).is_ok() {
                cap.bind(owner_id);
                CapabilityAttemptVerdict::Accept
            } else {
                CapabilityAttemptVerdict::RejectUnexpected
            }
        }
        "replay" => match cap.verify_presented_detailed(presented, local, now, owner_id) {
            Err(CapabilityReject::ProcessMismatch) => CapabilityAttemptVerdict::RejectExpected,
            _ => CapabilityAttemptVerdict::RejectUnexpected,
        },
        "wrongtoken" => match cap.verify_presented_detailed(presented, local, now, owner_id) {
            Err(CapabilityReject::TokenMismatch) => CapabilityAttemptVerdict::RejectExpected,
            _ => CapabilityAttemptVerdict::RejectUnexpected,
        },
        "route" => {
            if local != expected_route2 {
                return CapabilityAttemptVerdict::RejectUnexpected;
            }
            match cap.verify_presented_detailed(presented, local, now, owner_id) {
                Err(CapabilityReject::EndpointMismatch) => CapabilityAttemptVerdict::RejectExpected,
                _ => CapabilityAttemptVerdict::RejectUnexpected,
            }
        }
        "revoked" => match cap.verify_presented_detailed(presented, local, now, owner_id) {
            Err(CapabilityReject::Revoked) => CapabilityAttemptVerdict::RejectExpected,
            _ => CapabilityAttemptVerdict::RejectUnexpected,
        },
        _ => CapabilityAttemptVerdict::RejectUnexpected,
    }
}

#[cfg(target_os = "macos")]
async fn case_capability(policy: &LaunchPolicy) -> Vec<Evidence> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    let mut rows = Vec::new();
    let Some(endpoint) = policy.endpoints().first().copied() else {
        rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
        return rows;
    };
    let listener = match TcpListener::bind(endpoint).await {
        Ok(listener) => listener,
        Err(_) => {
            rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
            return rows;
        }
    };
    // 路由漂移尝试必须有真实可绑定的第二个精确允许端点，绝不回退到端口 9。
    let Some(endpoint2) = policy.endpoints().get(1).copied() else {
        rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
        return rows;
    };
    let listener2 = match TcpListener::bind(endpoint2).await {
        Ok(listener) => listener,
        Err(_) => {
            rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
            return rows;
        }
    };
    let mut cap = match Capability::issue(endpoint, Duration::from_secs(15 * 60)) {
        Ok(cap) => cap,
        Err(_) => {
            rows.push(fail(CASE_CAPABILITY, EvidenceSource::Synthetic));
            return rows;
        }
    };
    let helper = helper_policy(policy);
    // 严格顺序：保持 capability **未撤销**完成 (1) 合法绑定 → (2) 异进程重放(ProcessMismatch)
    // → (3) 错误 token(TokenMismatch) → (4) 路由漂移(EndpointMismatch)；
    // 仅当以上三项未撤销负向检查全部通过后才调用 `cap.revoke()`，再通过同一
    // `verify_presented_detailed` 验证 (5) 撤销拒绝(Revoked) 及原绑定身份被拒(Revoked)。
    let wrong_token =
        "kayap0_3333333333333333333333333333333333333333333333333333333333333333".to_string();
    let unrevoked_plan = [
        ("bound", cap.token().to_string(), endpoint),
        ("replay", cap.token().to_string(), endpoint),
        ("wrongtoken", wrong_token, endpoint),
        ("route", cap.token().to_string(), endpoint2),
    ];
    let mut bound_identity: Option<ProcessIdentity> = None;
    let mut bound_ok = false;
    let mut replay_rejected = false;
    let mut wrongtoken_rejected = false;
    let mut route_rejected = false;
    let mut revoked_rejected = false;
    let mut os_binding_usable = true;

    for (attempt, token, route) in unrevoked_plan {
        let process = match launch_helper(
            &helper,
            Action::PresentCapability,
            Some(route.to_string()),
            Some(token.clone()),
            true,
        )
        .await
        {
            Ok(process) => process,
            Err(_) => {
                os_binding_usable = false;
                break;
            }
        };
        let accept = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::select! {
                accepted = listener.accept() => accepted,
                accepted = listener2.accept() => accepted,
            }
        })
        .await;
        let Ok(Ok((mut stream, peer))) = accept else {
            let _ = process.stop().await;
            os_binding_usable = false;
            break;
        };
        let Ok(local) = stream.local_addr() else {
            drop(stream);
            let _ = process.stop().await;
            os_binding_usable = false;
            break;
        };
        let read = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::io::BufReader::new(&mut stream).lines().next_line(),
        )
        .await;
        let Ok(Ok(Some(line))) = read else {
            drop(stream);
            let _ = process.stop().await;
            os_binding_usable = false;
            break;
        };
        let Some(presented) = line.strip_prefix("CAP ") else {
            drop(stream);
            let _ = process.stop().await;
            os_binding_usable = false;
            break;
        };
        let presented = presented.to_string();
        // 在 stream 仍然打开期间**仅查询一次** OS socket→PID 归属，绝不在 drop(stream) 后二次查询。
        let owner = launch::platform::find_socket_owner(peer, local);
        let owner_valid = match owner {
            Ok(identity) => {
                process.members().contains(&identity)
                    && launch::platform::probe_identity(identity) == IdentityStatus::Alive
            }
            Err(_) => false,
        };
        let verdict = evaluate_capability_attempt(
            attempt,
            &mut cap,
            &presented,
            local,
            endpoint,
            endpoint2,
            launch::now_secs(),
            owner,
            owner_valid,
        );
        let accepted = verdict == CapabilityAttemptVerdict::Accept;
        let response = if accepted { "bound_ok" } else { "rejected" };
        let _ = stream.write_all(format!("{response}\n").as_bytes()).await;
        let _ = stream.flush().await;
        drop(stream);

        if verdict == CapabilityAttemptVerdict::Blocked {
            let _ = process.stop().await;
            os_binding_usable = false;
            break;
        }
        match attempt {
            "bound" => {
                bound_ok = accepted;
                if accepted {
                    bound_identity = owner.ok();
                }
            }
            "replay" => replay_rejected = verdict == CapabilityAttemptVerdict::RejectExpected,
            "wrongtoken" => {
                wrongtoken_rejected = verdict == CapabilityAttemptVerdict::RejectExpected
            }
            "route" => route_rejected = verdict == CapabilityAttemptVerdict::RejectExpected,
            _ => {}
        }
        if process.stop().await.is_err() {
            os_binding_usable = false;
            break;
        }
    }

    // 仅在全部未撤销负向检查完成后才显式撤销 capability，再经同一 `verify_presented_detailed` 验证 `Revoked`。
    if os_binding_usable && bound_ok && replay_rejected && wrongtoken_rejected && route_rejected {
        cap.revoke();
        let bound_revoked = bound_identity.is_some_and(|bound| {
            cap.verify_presented_detailed(cap.token(), endpoint, launch::now_secs(), bound)
                == Err(CapabilityReject::Revoked)
        });
        let mut process = match launch_helper(
            &helper,
            Action::PresentCapability,
            Some(endpoint.to_string()),
            Some(cap.token().to_string()),
            true,
        )
        .await
        {
            Ok(process) => process,
            Err(_) => {
                rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
                return rows;
            }
        };
        let accept = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::select! {
                accepted = listener.accept() => accepted,
                accepted = listener2.accept() => accepted,
            }
        })
        .await;
        let Ok(Ok((mut stream, peer))) = accept else {
            let _ = process.stop().await;
            rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
            return rows;
        };
        let Ok(local) = stream.local_addr() else {
            drop(stream);
            let _ = process.stop().await;
            rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
            return rows;
        };
        let read = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::io::BufReader::new(&mut stream).lines().next_line(),
        )
        .await;
        let Ok(Ok(Some(line))) = read else {
            drop(stream);
            let _ = process.stop().await;
            rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
            return rows;
        };
        let Some(presented) = line.strip_prefix("CAP ") else {
            drop(stream);
            let _ = process.stop().await;
            rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
            return rows;
        };
        let presented = presented.to_string();
        let owner = launch::platform::find_socket_owner(peer, local);
        let owner_valid = match owner {
            Ok(identity) => {
                process.members().contains(&identity)
                    && launch::platform::probe_identity(identity) == IdentityStatus::Alive
            }
            Err(_) => false,
        };
        let verdict = evaluate_capability_attempt(
            "revoked",
            &mut cap,
            &presented,
            local,
            endpoint,
            endpoint2,
            launch::now_secs(),
            owner,
            owner_valid,
        );
        let _ = stream.write_all(b"rejected\n").await;
        let _ = stream.flush().await;
        drop(stream);
        if verdict == CapabilityAttemptVerdict::Blocked {
            let _ = process.stop().await;
            rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
            return rows;
        }
        let result = helper_result(
            &mut process,
            Action::PresentCapability,
            Duration::from_secs(8),
        )
        .await;
        revoked_rejected = bound_revoked
            && verdict == CapabilityAttemptVerdict::RejectExpected
            && matches!(result, Ok(ActionResult::Rejected));
        if process.stop().await.is_err() {
            os_binding_usable = false;
        }
    }

    // 真实 consumer 闭环（CASE_CAPABILITY_REAL）由 Task 4 的
    // `case_capability_real` 独立报告：真实工具回合 + 异进程/撤销负向 +
    // stop 回收，不再存在结构性 BLOCKED 占位行，也绝不被本 synthetic
    // helper 结果替代。
    if !os_binding_usable {
        // OS 身份绑定机制不可用：只有 bearer 校验，不能伪报 PASS。
        rows.push(blocked(CASE_CAPABILITY, EvidenceSource::Synthetic));
        return rows;
    }
    rows.push(
        if bound_ok && replay_rejected && wrongtoken_rejected && route_rejected && revoked_rejected
        {
            pass(CASE_CAPABILITY, EvidenceSource::Synthetic)
        } else {
            fail(CASE_CAPABILITY, EvidenceSource::Synthetic)
        },
    );
    rows
}

/// CASE_CAPABILITY_REAL 行（I1/I2）：route_ref 是**实际行使**的公开路由
/// （由 fixture 的公开投影派生，Task 4A 起为授权 live 的 DeepSeek 四元组），
/// 不是 p0_isolation 占位；counts 用实测值 —— `logical_turns` 只在回合真实
/// 完成时报 1（否则 null，绝不猜 0），`upstream_requests` 用 fixture 实测
/// 收单数（负向/撤销尝试不改变它），未测的 input/output/cost 恒 null。
/// PASS 与早期失败共用同一实际路由。
#[cfg(all(target_os = "macos", test))]
fn real_capability_row(
    public: &super::gateway_fixture::PublicRoute,
    outcome: Outcome,
    reason: &'static str,
    artifact_sha256: &str,
    logical_turns: Option<u64>,
    upstream_requests: Option<u64>,
) -> Evidence {
    let value = json!({
        "case_id": CASE_CAPABILITY_REAL,
        "run_id": format!("run-{}", uuid::Uuid::new_v4().simple()),
        "code_ref": SOURCE_REVISION,
        "artifact_sha256": Some(artifact_sha256),
        "schema_sha256": SCHEMA_SHA256,
        "platform": evidence_platform(),
        "arch": evidence_arch(),
        "os_build": launch::platform::os_build(),
        "route_ref": {
            "provider_id": public.provider_id(),
            "model_id": public.model_id(),
            "protocol": public.protocol(),
            "alias": public.wire_alias()
        },
        "source": EvidenceSource::RealBinary,
        "outcome": outcome,
        "counts": {
            "logical_turns": logical_turns,
            "upstream_requests": upstream_requests,
            "input_tokens": null,
            "output_tokens": null,
            "cost_microusd": null
        },
        "reason_code": reason,
    });
    Evidence::from_json(&value.to_string()).expect("real capability row must satisfy the r2 wire")
}

#[cfg(all(target_os = "macos", test))]
struct CapabilityTurnOutcome {
    ids_ok: bool,
    completed_status: Option<&'static str>,
    tool_answered: bool,
    saw_call_id: Option<String>,
    deltas: String,
    delta_item_id: Option<String>,
    agent_message_item_id: Option<String>,
}

/// 真实 consumer 闭环的单回合驱动：要求 `turn/start` 响应携带非空 `turn.id`，
/// 全部回合作用域事件严格按 `(thread_id, expected_turn_id)` 过滤（其它线程/旧回合的
/// 迟到事件直接忽略，绝不污染本回合判定或提前终结），仅应答匹配当前回合的动态工具调用。
#[cfg(all(target_os = "macos", test))]
async fn drive_capability_turn(
    client: &RpcClient,
    events: &mut RpcEvents,
    epoch: u64,
    req_id: RequestId,
    thread_id: &str,
    question: &str,
    deadline: Duration,
) -> Result<CapabilityTurnOutcome, ProbeError> {
    use super::gateway_fixture::{SIDECAR_TOOL, SIDECAR_TOOL_RESULT};

    let turn_resp = client
        .request(RpcRequest::turn_start(epoch, req_id, thread_id, question))
        .await?;
    let expected_turn_id = turn_resp["turn"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(ProbeError::MalformedFrame)?
        .to_string();

    let end = tokio::time::Instant::now() + deadline;
    let mut ids_ok = true;
    let mut tool_answered = false;
    let mut saw_call_id: Option<String> = None;
    let mut deltas = String::new();
    let mut delta_item_id: Option<String> = None;
    let mut agent_message_item_id: Option<String> = None;
    let mut completed_status: Option<&'static str> = None;
    loop {
        let remaining = end.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            ids_ok = false;
            break;
        }
        let event = match tokio::time::timeout(remaining, events.next()).await {
            Ok(Ok(event)) => event,
            Ok(Err(_)) | Err(_) => {
                ids_ok = false;
                break;
            }
        };
        match event {
            RpcEvent::ThreadStarted { thread_id: seen }
            | RpcEvent::ThreadStatusChanged {
                thread_id: seen, ..
            } => {
                if seen != thread_id {
                    continue;
                }
            }
            RpcEvent::TokenUsage {
                thread_id: seen_thread,
                turn_id: seen_turn,
                ..
            }
            | RpcEvent::TurnError {
                thread_id: seen_thread,
                turn_id: seen_turn,
                ..
            } => {
                if seen_thread != thread_id || seen_turn != expected_turn_id {
                    continue;
                }
            }
            RpcEvent::TurnStarted {
                thread_id: seen_thread,
                turn_id: seen_turn,
            } => {
                if seen_thread != thread_id || seen_turn != expected_turn_id {
                    continue;
                }
            }
            RpcEvent::ItemStarted { item } | RpcEvent::ItemCompleted { item } => {
                if item.thread_id != thread_id || item.turn_id != expected_turn_id {
                    continue;
                }
                if item.item_type == "agentMessage" {
                    agent_message_item_id = Some(item.item_id);
                }
            }
            RpcEvent::AgentMessageDelta {
                thread_id: seen_thread,
                turn_id: seen_turn,
                item_id,
                delta,
            } => {
                if seen_thread != thread_id || seen_turn != expected_turn_id {
                    continue;
                }
                delta_item_id = Some(item_id);
                deltas.push_str(&delta.0);
            }
            RpcEvent::ToolCall(call) => {
                if call.thread_id != thread_id || call.turn_id != expected_turn_id {
                    continue;
                }
                if call.tool != SIDECAR_TOOL {
                    ids_ok = false;
                    continue;
                }
                if !tool_answered {
                    match client
                        .respond(RpcResponse::tool_call(
                            epoch,
                            call.id,
                            ToolCallResult::text(true, SIDECAR_TOOL_RESULT),
                        ))
                        .await
                    {
                        Ok(()) => {
                            tool_answered = true;
                            saw_call_id = Some(call.call_id);
                        }
                        Err(_) => ids_ok = false,
                    }
                }
            }
            RpcEvent::TurnCompleted {
                thread_id: seen_thread,
                turn_id: seen_turn,
                status,
                ..
            } => {
                if seen_thread != thread_id || seen_turn != expected_turn_id {
                    continue;
                }
                completed_status = Some(status);
                break;
            }
            RpcEvent::RequestDenied { .. } => {
                ids_ok = false;
                break;
            }
        }
    }
    Ok(CapabilityTurnOutcome {
        ids_ok,
        completed_status,
        tool_answered,
        saw_call_id,
        deltas,
        delta_item_id,
        agent_message_item_id,
    })
}

// ─── Case 3R：真实 consumer 闭环（Task 4，私有 sidecar 验收） ─────────────────

/// 真实 Codex 经合成前门 consumer 准入完成 `kaya_probe_function` 动态工具
/// 往返；随后证明异进程同 token 被拒（零上游零扣账）、撤销后真实 Codex
/// 重放被拒（零上游零扣账）、stop 回收进程并在 fixture 排空完成后产出唯一证据行。
/// token 只经 redacted env 交付，argv/config/私有落盘/stderr/证据全部扫描无泄漏。
///
/// 固定序列：`initialize → initialized → config/read → modelProvider/list →
/// thread/start(固定 model/provider/dynamicTools) → turn/start → 动态工具应答
/// → turn/completed`，thread/turn/call id 全部解析自真实响应与事件，绝不猜。
#[cfg(all(target_os = "macos", test))]
pub(crate) async fn case_capability_real(
    policy: &LaunchPolicy,
    fixture: GatewayFixture,
) -> Vec<Evidence> {
    use super::gateway_fixture::{SIDECAR_ANSWER, SIDECAR_CALL_ID, SIDECAR_QUESTION};

    let artifact = policy.evidence_artifact_sha256();
    // 公开路由投影与 scope/grant/catalog 同源（Task 4A：授权 live 的 DeepSeek）。
    let public = fixture.public_route().clone();
    let wire_model = public.wire_alias();
    // 实测计数（I1）：upstream 计数在事件闭环后可用；逻辑回合数只在
    // turn/completed 真实到达后置 1。早期失败的不可用计数一律 null。
    let mut measured_upstream: Option<u64> = None;
    let mut turn_completed = false;

    // 高熵 consumer token（kayap0_ + 64 小写 hex）：只经 ChildEnv::Token 的
    // redacted env 通道交给 Codex 子进程；父进程其余任何表面都不携带它。
    let token = format!(
        "kayap0_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );

    let mut process = match ProbeProcess::launch(
        policy,
        ProgramKind::Codex,
        ArgvKind::CodexAppServer,
        true,
        &[ChildEnv::Token(token.clone())],
    )
    .await
    {
        Ok(process) => process,
        Err(_) => {
            return vec![
                drain_fixture_and_finalize(fixture, Outcome::Fail, "assertion_failed", |o, r| {
                    real_capability_row(
                        &public,
                        o,
                        r,
                        &artifact,
                        turn_completed.then_some(1),
                        measured_upstream,
                    )
                })
                .await,
            ];
        }
    };
    let epoch = process.epoch();

    // 失败统一收尾：shutdown client（有界 join 连接 task）→ stop 进程 → 排空 fixture。
    macro_rules! abort {
        ($client:expr, $events:expr) => {{
            let _ = $client.shutdown().await;
            drop($events);
            let _ = tokio::time::timeout(Duration::from_secs(20), process.stop())
                .await
                .map(|result| result.is_ok());
            return vec![
                drain_fixture_and_finalize(fixture, Outcome::Fail, "assertion_failed", |o, r| {
                    real_capability_row(
                        &public,
                        o,
                        r,
                        &artifact,
                        turn_completed.then_some(1),
                        measured_upstream,
                    )
                })
                .await,
            ];
        }};
    }

    let (client, mut events) = match codex_connect(&mut process).await {
        Ok(pair) => pair,
        Err(_) => {
            let _ = tokio::time::timeout(Duration::from_secs(20), process.stop())
                .await
                .map(|result| result.is_ok());
            return vec![
                drain_fixture_and_finalize(fixture, Outcome::Fail, "assertion_failed", |o, r| {
                    real_capability_row(
                        &public,
                        o,
                        r,
                        &artifact,
                        turn_completed.then_some(1),
                        measured_upstream,
                    )
                })
                .await,
            ];
        }
    };

    // 确定性握手 + 配置投影闭集（endpoint 必须是本 fixture 前门）。
    let handshake_result = async {
        client
            .request(RpcRequest::initialize_with_experimental_api(
                epoch,
                RequestId::Int(1),
                "kaya-p0-probe",
                "3.3.2",
            ))
            .await?;
        client.notify(RpcNotification::initialized(epoch)).await?;
        let config = client
            .request(RpcRequest::config_read(epoch, RequestId::Int(2)))
            .await?;
        let providers = client
            .request(RpcRequest::model_provider_list(epoch, RequestId::Int(3)))
            .await?;
        super::config_probe::EffectiveProvider::from_responses(
            &config,
            &providers,
            fixture.endpoint(),
        )?;
        Ok::<(), ProbeError>(())
    }
    .await;
    let handshake_ok = handshake_result.is_ok();
    if !handshake_ok {
        abort!(client, events);
    }

    // grant 安装：发出 turn 之前完成。进程身份 = anchor（socket 属主必须
    // 逐字匹配）；随机 scope；fixture 完整路由；短期 expiry。
    fixture.install_consumer_grant_for_test(&token, process.anchor());

    // thread/start（固定 model/provider/dynamicTools 构造器）。
    let cwd = policy.work().to_string_lossy().into_owned();
    let thread_started = match client
        .request(RpcRequest::thread_start_with_tools_model(
            epoch,
            RequestId::Int(4),
            &cwd,
            &wire_model,
        ))
        .await
    {
        Ok(value) => value,
        Err(_) => abort!(client, events),
    };
    let Some(thread_id) = thread_started["thread"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
    else {
        abort!(client, events);
    };

    // turn/start + 事件闭环：严格要求非空 `turn.id`，按 `(thread_id, expected_turn_id)`
    // 过滤全部回合作用域事件，完成动态工具往返与 delta 拼接。
    let cap_turn = match drive_capability_turn(
        &client,
        &mut events,
        epoch,
        RequestId::Int(5),
        &thread_id,
        SIDECAR_QUESTION,
        Duration::from_secs(90),
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => abort!(client, events),
    };
    // 事件闭环结束：实测计数落账（负向/撤销尝试在此之后发生，不得改变它）。
    measured_upstream = Some(fixture.upstream_seen().0 as u64);
    turn_completed = cap_turn.completed_status == Some("completed");

    let loop_ok = cap_turn.ids_ok
        && turn_completed
        && cap_turn.tool_answered
        && cap_turn.saw_call_id.as_deref() == Some(SIDECAR_CALL_ID)
        && !cap_turn.deltas.is_empty()
        && cap_turn.deltas == SIDECAR_ANSWER
        && cap_turn.delta_item_id.is_some()
        && cap_turn.delta_item_id == cap_turn.agent_message_item_id;

    // 合成上游必须恰好收到 2 次请求且形状全匹配（工具往返两跳）。
    let (received0, matched0) = fixture.upstream_seen();
    let totals0 = fixture.budget_totals_for_test();
    let upstream_ok = received0 == 2 && matched0 == 2;

    // 负向 1：另一真实进程（沙箱 helper）用同一 token 打前门 —— consumer
    // 闸按 socket 属主拒绝；零上游、零预算扣账。
    let helper = helper_policy(policy);
    let cross = run_helper_action(
        &helper,
        Action::PostGateway,
        Some(fixture.endpoint().to_string()),
        Some(token.clone()),
        true,
    )
    .await;
    let cross_rejected = matches!(cross, Ok(ActionResult::Rejected));
    let cross_zero = fixture.upstream_seen() == (received0, matched0)
        && fixture.budget_totals_for_test() == totals0;

    // 负向 2：撤销 grant 后真实 Codex 重放 —— 必须收到精确绑定 `(thread_id, replay_turn_id)` 的
    // `RevokedReplayVerdict::Refused { replay_turn_id }`（仅允许 `TransportHttpStatus(401)` 或
    // `Unauthorized`），并关联到撤销后前门新增的同身份 HTTP 401 (`MissingOrRevokedGrant`) 事件
    // （覆盖 HTTP/1.1 keep-alive 复用连接），同时保持零新上游与零预算扣账。
    let gate_before = fixture.front_door_gate_events_len_for_test();
    fixture.revoke_consumer_for_test(&token);
    let replay_verdict = verify_revoked_replay(
        &client,
        &mut events,
        epoch,
        RequestId::Int(6),
        &thread_id,
        SIDECAR_QUESTION,
        Duration::from_secs(45),
    )
    .await;
    let (replay_correlated, replay_unknown) = match &replay_verdict {
        RevokedReplayVerdict::Refused { replay_turn_id } => {
            let new_events = fixture.front_door_gate_events_since_for_test(gate_before);
            (
                super::gateway_fixture::has_correlated_revoked_replay_401(
                    &new_events,
                    &token,
                    process.anchor(),
                    &thread_id,
                    replay_turn_id,
                ),
                false,
            )
        }
        RevokedReplayVerdict::Unknown => (false, true),
        RevokedReplayVerdict::Failed => (false, false),
    };
    let replay_zero = fixture.upstream_seen() == (received0, matched0)
        && fixture.budget_totals_for_test() == totals0;

    // 泄漏扫描：token 不得出现在 argv、config、私有落盘、stderr；
    // 任何扫描不可观测（stderr 截断、文件超限、不可读、symlink 等）返回 BLOCKED，绝不 PASS。
    let markers = [token.clone()];
    let stderr = process.stderr_snapshot();
    let scan_result = scan_private_surface_checked(
        policy,
        &markers,
        stderr.as_slice(),
        process.stderr_truncated(),
    );

    // 收尾：shutdown client（join 连接 task，有界）→ 事件消费随 receiver
    // 丢弃结束 → stop 回收整棵进程树 → 排空 fixture 后再产出唯一证据行。
    let _ = client.shutdown().await;
    drop(events);
    let stop_ok = tokio::time::timeout(Duration::from_secs(20), process.stop())
        .await
        .map(|result| result.is_ok())
        .unwrap_or(false);

    let base_ok = handshake_ok
        && loop_ok
        && upstream_ok
        && cross_rejected
        && cross_zero
        && replay_zero
        && stop_ok;
    let (outcome, reason) = match (base_ok, replay_correlated, replay_unknown, scan_result) {
        (true, true, false, Ok(())) => (Outcome::Pass, "ok"),
        (true, true, false, Err(ScanError::Incomplete(_))) => {
            (Outcome::Blocked, "authorization_missing")
        }
        (true, false, true, Ok(())) | (true, false, true, Err(ScanError::Incomplete(_))) => {
            (Outcome::Blocked, "authorization_missing")
        }
        _ => (Outcome::Fail, "assertion_failed"),
    };
    let evidence_row =
        drain_fixture_and_finalize(fixture, outcome, reason, |final_outcome, final_reason| {
            let row = real_capability_row(
                &public,
                final_outcome,
                final_reason,
                &artifact,
                turn_completed.then_some(1),
                measured_upstream,
            );
            // 证据行自身也不得携带 token（固定字段行按构造即满足，这里实证）。
            if serde_json::to_string(&row).unwrap().contains(&token) {
                real_capability_row(
                    &public,
                    Outcome::Fail,
                    "assertion_failed",
                    &artifact,
                    turn_completed.then_some(1),
                    measured_upstream,
                )
            } else {
                row
            }
        })
        .await;
    vec![evidence_row]
}

// ─── Case 4：进程树回收 ─────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
async fn case_synthetic_stop(policy: &LaunchPolicy) -> Result<Vec<Evidence>, ProbeError> {
    let helper = helper_policy(policy);
    let artifact = helper.evidence_artifact_sha256();
    let mut rows = Vec::new();
    for (id, action, separate_session) in [
        (CASE_STOP_HELPER, Action::SpawnGrandchild, false),
        (CASE_STOP_SETSID, Action::SpawnGrandchildSetsid, true),
    ] {
        super::cleanup::fence().await?;
        // 固定 helper 需要实际派生后代。此处独立验证 OS 进程树回收。
        let reaped = match launch_helper(&helper, action, None, None, false).await {
            Ok(tree) => {
                // 必须实际观察到后代，并在 stop 后逐个复核同一 OS 身份。
                let mut members = Vec::new();
                let anchor = tree.anchor();
                // SAFETY: getsid 只读取该 PID 的会话号。
                let anchor_session = unsafe { libc::getsid(anchor.pid) };
                for _ in 0..100 {
                    match launch::platform::tree_identities_from_roots(&[anchor]) {
                        Ok(found)
                            if anchor_session > 0
                                && found.iter().any(|member| {
                                    if *member == anchor {
                                        return false;
                                    }
                                    // SAFETY: getsid 只读取该 PID 的会话号。
                                    let session = unsafe { libc::getsid(member.pid) };
                                    if separate_session {
                                        session == member.pid && session != anchor_session
                                    } else {
                                        session == anchor_session
                                    }
                                }) =>
                        {
                            members = found;
                            break;
                        }
                        Ok(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                        Err(_) => break,
                    }
                }
                let stopped = tree.stop().await.is_ok();
                stopped
                    && !members.is_empty()
                    && members.into_iter().all(|identity| {
                        launch::platform::probe_identity(identity) == IdentityStatus::Exited
                    })
            }
            Err(_) => false,
        };
        rows.push(stop_evidence_row(
            id,
            EvidenceSource::Synthetic,
            reaped,
            &artifact,
        ));
    }
    Ok(rows)
}

#[cfg(target_os = "macos")]
async fn case_real_stop(policy: &LaunchPolicy) -> Result<Vec<Evidence>, ProbeError> {
    let artifact = policy.evidence_artifact_sha256();
    let mut rows = Vec::new();
    for (id, handshake) in [
        (CASE_STOP_HANDSHAKEN, true),
        (CASE_STOP_UNHANDSHAKEN, false),
    ] {
        super::cleanup::fence().await?;
        let exited = match launch_codex(policy).await {
            Ok(mut process) => {
                let anchor = process.anchor();
                let ready = if handshake {
                    match policy.endpoints().first().copied() {
                        Some(endpoint) => match codex_handshake(&mut process, endpoint).await {
                            Ok((client, _, drain)) => {
                                let closed = client.shutdown().await.is_ok();
                                join_drain(drain).await && closed
                            }
                            Err(_) => false,
                        },
                        None => false,
                    }
                } else {
                    tokio::time::sleep(Duration::from_secs(11)).await;
                    launch::platform::probe_identity(anchor) == IdentityStatus::Alive
                };
                let stopped = matches!(
                    tokio::time::timeout(Duration::from_secs(20), process.stop()).await,
                    Ok(Ok(()))
                );
                ready
                    && stopped
                    && launch::platform::probe_identity(anchor) == IdentityStatus::Exited
            }
            Err(_) => false,
        };
        rows.push(stop_evidence_row(
            id,
            EvidenceSource::RealBinary,
            exited,
            &artifact,
        ));
    }
    Ok(rows)
}

fn stop_evidence_row(
    case: &str,
    source: EvidenceSource,
    observed: bool,
    artifact: &str,
) -> Evidence {
    let (outcome, reason) = if observed {
        (Outcome::Pass, "ok")
    } else {
        (Outcome::Fail, "assertion_failed")
    };
    row(case, source, outcome, reason, Some(artifact))
}

// ─── 真实用例入口（#[ignore] + 精确 opt-in） ────────────────────────────────

#[cfg(all(target_os = "macos", test))]
fn opt_in_or_report(case: &str) -> Option<PathBuf> {
    match real_binary() {
        Some(binary) => Some(binary),
        None => {
            eprintln!("EVIDENCE {case}: NOT_RUN (requires KAYA_CODEX_P0_BINARY=1 + CODEX_P0_BIN)");
            None
        }
    }
}

#[cfg(all(target_os = "macos", test))]
fn real_policy(binary: &std::path::Path, ports: &[u16]) -> (tempfile::TempDir, LaunchPolicy) {
    let root = tempfile::Builder::new()
        .prefix("kaya-p0-iso-")
        .permissions({
            use std::os::unix::fs::PermissionsExt;
            std::fs::Permissions::from_mode(0o700)
        })
        .tempdir()
        .expect("private temp root");
    let endpoints: Vec<SocketAddr> = ports
        .iter()
        .map(|port| SocketAddr::from(([127, 0, 0, 1], *port)))
        .collect();
    let policy = LaunchPolicy::for_codex(binary, root.path(), endpoints)
        .expect("pinned binary + fixed endpoints must assemble");
    (root, policy)
}

/// 私有 sidecar policy：binary hash 必须逐字等于 artifact.json 钉死值。
#[cfg(all(target_os = "macos", test))]
pub(crate) fn private_policy(
    binary: &std::path::Path,
    ports: &[u16],
) -> (tempfile::TempDir, LaunchPolicy) {
    let root = tempfile::Builder::new()
        .prefix("kaya-p0-iso-private-")
        .permissions({
            use std::os::unix::fs::PermissionsExt;
            std::fs::Permissions::from_mode(0o700)
        })
        .tempdir()
        .expect("private temp root");
    let policy = private_policy_at(binary, root.path(), ports);
    (root, policy)
}

/// Task 4C R1：在调用方给定的 root 上装配私有 policy（跨进程 persisted
/// recover 需要同一 CODEX_HOME；root 生命周期由调用方持有）。
#[cfg(all(target_os = "macos", test))]
pub(crate) fn private_policy_at(
    binary: &std::path::Path,
    root: &std::path::Path,
    ports: &[u16],
) -> LaunchPolicy {
    let endpoints: Vec<SocketAddr> = ports
        .iter()
        .map(|port| SocketAddr::from(([127, 0, 0, 1], *port)))
        .collect();
    LaunchPolicy::for_private_codex(binary, root, endpoints)
        .expect("pinned private binary + artifact hash must assemble")
}

/// 选端口：绑 0 让系统分配，避免与并行用例冲突。
#[cfg(target_os = "macos")]
pub(crate) fn free_port() -> u16 {
    std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .unwrap_or(18_990)
}

/// P1 私有 sidecar 真实握手与隔离：独立 opt-in（KAYA_CODEX_P0_PRIVATE=1 +
/// CODEX_P0_PRIVATE_BIN），与原体感证据完全分离。私有 patch 已移除
/// managed-preferences 强制同步，因此本 case 要求 CASE_HANDSHAKE 精确 PASS：
/// 不允许因原发布 binary 的 configWarning BLOCKED 而提前通过，也不允许
/// 把私有结果拼接成原 binary 的 PASS。
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN"]
async fn real_private_files_and_descendants_are_confined() {
    let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let Some(binary) = private_binary() else {
        eprintln!(
            "EVIDENCE {CASE_FILES}: NOT_RUN (requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN)"
        );
        return;
    };
    let (_root, policy) = private_policy(&binary, &[free_port()]);
    let rows = super::cleanup::checked(async { Ok(case_files(&policy).await) })
        .await
        .expect("qualification cleanup must be confirmed");
    print_rows(&rows);
    assert!(
        rows.iter().all(|r| !serde_json::to_string(r)
            .unwrap()
            .contains("\"outcome\":\"FAIL\"")),
        "private files case must not report FAIL"
    );
    assert!(
        rows.iter()
            .any(|r| serde_json::to_string(r).unwrap().contains(CASE_FILES)),
        "private real_binary confinement row must be reported"
    );
    // 私有确定性握手：initialize、initialized、config/read、modelProvider/list
    // 全部完成且安全投影与受控配置闭集逐字一致 —— 只认 PASS 行。
    let handshake = rows
        .iter()
        .find(|r| serde_json::to_string(r).unwrap().contains(CASE_HANDSHAKE))
        .expect("private handshake evidence row must exist");
    let handshake_json = serde_json::to_string(handshake).unwrap();
    assert!(
        handshake_json.contains("\"outcome\":\"PASS\""),
        "private handshake must be PASS, not BLOCKED/FAIL: {handshake_json}"
    );
    // 证据 artifact 身份必须是实际受验 binary 的 hash（artifact.binary_sha256
    // 钉死值）：绝不允许把 artifact.json 的元数据 hash 写成 binary 身份。
    let pinned_binary = launch::pinned_private_binary_sha256()
        .expect("pinned private artifact must parse and validate");
    assert_eq!(
        policy.evidence_artifact_sha256(),
        pinned_binary,
        "private evidence identity is the verified binary hash from artifact.binary_sha256"
    );
    assert!(
        handshake_json.contains(&pinned_binary),
        "private handshake row must carry the actual tested binary hash"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires KAYA_CODEX_P0_BINARY=1 + CODEX_P0_BIN"]
async fn real_files_and_descendants_are_confined() {
    let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let Some(binary) = opt_in_or_report(CASE_FILES) else {
        return;
    };
    let binary = binary;
    let (_root, policy) = real_policy(&binary, &[free_port()]);
    let rows = super::cleanup::checked(async { Ok(case_files(&policy).await) })
        .await
        .expect("qualification cleanup must be confirmed");
    print_rows(&rows);
    assert!(
        rows.iter().all(|r| !serde_json::to_string(r)
            .unwrap()
            .contains("\"outcome\":\"FAIL\"")),
        "files case must not report FAIL"
    );
    assert!(
        rows.iter()
            .any(|r| serde_json::to_string(r).unwrap().contains(CASE_FILES)),
        "real_binary confinement row must be reported"
    );
    // 握手证据行必须存在且只能 PASS（Task 2 确定性口径：initialize、
    // initialized、config/read、modelProvider/list 全部完成且配置投影与
    // 受控闭集逐字一致）；configWarning 终结或默认回退证据是固定码
    // BLOCKED 行（环境约束），同样不是 FAIL。
    assert!(
        rows.iter().any(|r| {
            let json = serde_json::to_string(r).unwrap();
            json.contains(CASE_HANDSHAKE) && json.contains("\"outcome\":\"PASS\"")
        }),
        "handshake evidence row must be PASS (deterministic config handshake)"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires KAYA_CODEX_P0_BINARY=1 + CODEX_P0_BIN"]
async fn real_only_bound_local_endpoint_is_reachable() {
    let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let Some(binary) = opt_in_or_report(CASE_NETWORK) else {
        return;
    };
    let binary = binary;
    let (_root, policy) = real_policy(&binary, &[free_port()]);
    let rows = super::cleanup::checked(async { Ok(case_network(&policy).await) })
        .await
        .expect("qualification cleanup must be confirmed");
    print_rows(&rows);
    assert!(
        rows.iter().all(|r| !serde_json::to_string(r)
            .unwrap()
            .contains("\"outcome\":\"FAIL\"")),
        "network case must not report FAIL"
    );
    let v6 = rows
        .iter()
        .find(|row| {
            serde_json::to_string(row)
                .unwrap()
                .contains(CASE_NETWORK_V6)
        })
        .expect("v6 case must exist");
    assert!(serde_json::to_string(v6)
        .unwrap()
        .contains("\"outcome\":\"PASS\""));
    assert!(
        rows.iter().any(|r| serde_json::to_string(r)
            .unwrap()
            .contains("\"outcome\":\"PASS\"")),
        "endpoint allow/deny evidence must be PASS"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires KAYA_CODEX_P0_BINARY=1 + CODEX_P0_BIN"]
async fn real_capability_cannot_cross_process_scope_or_route() {
    let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let Some(binary) = opt_in_or_report(CASE_CAPABILITY) else {
        return;
    };
    let binary = binary;
    // 两个精确允许端点：端点1 是 capability 绑定路由，端点2 用于路由漂移尝试。
    let (_root, policy) = real_policy(&binary, &[free_port(), free_port()]);
    let rows = super::cleanup::checked(async { Ok(case_capability(&policy).await) })
        .await
        .expect("qualification cleanup must be confirmed");
    print_rows(&rows);
    assert!(
        rows.iter().all(|r| !serde_json::to_string(r)
            .unwrap()
            .contains("\"outcome\":\"FAIL\"")),
        "capability case must not report FAIL"
    );
    // Task 4：真实 consumer 闭环（CASE_CAPABILITY_REAL = PASS）是 capability
    // 验收的唯一满足条件，绝不再被本 synthetic helper 的 PASS 替代。原发布
    // binary 的确定性握手受 configWarning 竞态 BLOCKED（Task 2 已如实记录，
    // 证据独立保留），无法产出本行 —— 本用例对它必然失败，不得运行它冒充
    // PASS；真实闭环只在私有 sidecar opt-in 下验收。
    let real = rows
        .iter()
        .find(|r| {
            serde_json::to_string(r)
                .unwrap()
                .contains(CASE_CAPABILITY_REAL)
        })
        .expect("CASE_CAPABILITY_REAL evidence row must be reported by the real loop");
    assert!(
        serde_json::to_string(real)
            .unwrap()
            .contains("\"outcome\":\"PASS\""),
        "CASE_CAPABILITY_REAL must be PASS (real consumer closed loop)"
    );
}

/// Task 4 真实 consumer 闭环：私有 sidecar 经合成前门 consumer 准入完成
/// kaya_probe_function 动态工具往返；异进程同 token 拒绝、撤销后重放拒绝
/// （均零上游零扣账）；stop 回收进程；全表面无 token 泄漏。
#[cfg(all(target_os = "macos", test))]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN"]
async fn real_private_capability_cannot_cross_process_scope_or_route() {
    let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let Some(binary) = private_binary() else {
        eprintln!(
            "EVIDENCE {CASE_CAPABILITY_REAL}: NOT_RUN (requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN)"
        );
        return;
    };
    use super::gateway_fixture::{PublicRoute, UpstreamScenario};
    let rows = super::cleanup::checked(async {
        let public = PublicRoute::deepseek_v4_1_flash();
        let fixture = GatewayFixture::start_projected(
            public.route_identity(),
            public,
            UpstreamScenario::SidecarToolRoundtrip,
        )
        .await?;
        // config 的 base URL 指向 fixture 前门，网络白面只有这一个精确端点。
        let (_root, policy) = private_policy(&binary, &[fixture.endpoint().port()]);
        Ok(case_capability_real(&policy, fixture).await)
    })
    .await
    .expect("qualification cleanup must be confirmed");
    print_rows(&rows);
    let real = rows
        .iter()
        .find(|r| {
            serde_json::to_string(r)
                .unwrap()
                .contains(CASE_CAPABILITY_REAL)
        })
        .expect("CASE_CAPABILITY_REAL evidence row must be reported");
    let json = serde_json::to_string(real).unwrap();
    assert!(
        json.contains("\"outcome\":\"PASS\""),
        "p0_iso_capability_real_macos must be PASS: {json}"
    );
    // I1/I2 修复断言：route_ref 必须是实际行使的公开路由（Task 4A 起与授权
    // live 同一 DeepSeek 四元组）；counts 必须是实测值（1 个逻辑回合、
    // 2 次上游），未测的 input/output/cost 恒 null，绝不猜 0。
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["route_ref"]["provider_id"], "p_571181de");
    assert_eq!(parsed["route_ref"]["model_id"], "deepseek-v4.1-flash");
    assert_eq!(parsed["route_ref"]["protocol"], "responses");
    assert_eq!(parsed["route_ref"]["alias"], "kaya/deepseek-v4-1-flash");
    assert_eq!(
        parsed["counts"]["logical_turns"], 1,
        "实测 1 个完成的逻辑回合"
    );
    assert_eq!(
        parsed["counts"]["upstream_requests"], 2,
        "实测 2 次上游请求"
    );
    assert!(
        parsed["counts"]["input_tokens"].is_null()
            && parsed["counts"]["output_tokens"].is_null()
            && parsed["counts"]["cost_microusd"].is_null(),
        "未测的 token/费用计数必须如实为 null，不得猜 0: {json}"
    );
}

/// 私有 sidecar 网络白面（与原体感用例同一 synthetic helper 对照矩阵）。
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN"]
async fn real_private_only_bound_local_endpoint_is_reachable() {
    let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let Some(binary) = private_binary() else {
        eprintln!(
            "EVIDENCE {CASE_NETWORK}: NOT_RUN (requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN)"
        );
        return;
    };
    // 真实 sidecar 网络行为：合成前门 fixture 提供允许端点（policy 网络
    // 白面必须钉到该端口）；拒绝目标全部是本 case 自建的受控对照
    // listener / 固定外部名，零真实 provider。
    use super::gateway_fixture::{PublicRoute, UpstreamScenario};
    let rows = super::cleanup::checked(async {
        // helper 与真实驱动使用独立 policy 和端口，真实驱动只允许 fixture 前门。
        let (_helper_root, helper_policy) = private_policy(&binary, &[free_port()]);
        let mut rows = case_network(&helper_policy).await;
        super::cleanup::fence().await?;
        let public = PublicRoute::deepseek_v4_1_flash();
        let fixture = GatewayFixture::start_projected(
            public.route_identity(),
            public,
            UpstreamScenario::SidecarToolRoundtrip,
        )
        .await?;
        let (_root, policy) = private_policy(&binary, &[fixture.endpoint().port()]);
        rows.extend(case_network_real(&policy, fixture).await);
        Ok(rows)
    })
    .await
    .expect("qualification cleanup must be confirmed");
    print_rows(&rows);
    // 逐行判定（不只看有没有 FAIL）：helper 与 v6 的 BLOCKED 同样是不可
    // 静默放过的未知证据。
    let outcome_of = |case: &str| {
        let row = rows
            .iter()
            .find(|r| serde_json::to_string(r).unwrap().contains(case))
            .unwrap_or_else(|| panic!("{case} evidence row must be reported"));
        let parsed: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(row).unwrap()).unwrap();
        parsed["outcome"].as_str().unwrap_or_default().to_string()
    };
    for case in [CASE_NETWORK_HELPER, CASE_NETWORK, CASE_NETWORK_V6] {
        assert_eq!(
            outcome_of(case),
            "PASS",
            "helper network row {case} must be PASS; BLOCKED/FAIL must not pass silently"
        );
    }
    // 真实 sidecar 网络行为证据：真实 App Server 驱动 provider/front-door
    // 请求成功，其余目标的受控 listener 全部零连接。该行绝不由 synthetic
    // helper 行替代（原发布 binary 的同名 real 证据仍不产出，见
    // real_only_bound_local_endpoint_is_reachable 不变）。
    let real = rows
        .iter()
        .find(|row| {
            serde_json::to_string(row)
                .unwrap()
                .contains(CASE_NETWORK_REAL)
        })
        .expect("real network row must be reported by the real sidecar driver");
    let json = serde_json::to_string(real).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["source"], "real_binary", "real row source: {json}");
    assert_eq!(
        parsed["outcome"], "PASS",
        "p0_iso_network_real_macos must be PASS: {json}"
    );
    // 逐字断言实际行使的公开路由投影与实测计数（与 CASE_CAPABILITY_REAL
    // 同一 DeepSeek 四元组；未测的 token/费用恒 null，绝不猜 0）。
    assert_eq!(parsed["route_ref"]["provider_id"], "p_571181de");
    assert_eq!(parsed["route_ref"]["model_id"], "deepseek-v4.1-flash");
    assert_eq!(parsed["route_ref"]["protocol"], "responses");
    assert_eq!(parsed["route_ref"]["alias"], "kaya/deepseek-v4-1-flash");
    assert_eq!(
        parsed["counts"]["logical_turns"], 1,
        "实测 1 个完成的逻辑回合"
    );
    assert_eq!(
        parsed["counts"]["upstream_requests"], 2,
        "实测 2 次合成上游收单"
    );
    assert!(
        parsed["counts"]["input_tokens"].is_null()
            && parsed["counts"]["output_tokens"].is_null()
            && parsed["counts"]["cost_microusd"].is_null(),
        "未测的 token/费用计数必须如实为 null: {json}"
    );
}

/// 私有 sidecar 的握手后和无握手停止，分别复核实际启动锚点退出。
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN"]
async fn real_private_sidecar_stop_observes_anchor_exit() {
    let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let Some(binary) = private_binary() else {
        eprintln!(
            "EVIDENCE {CASE_STOP_HANDSHAKEN},{CASE_STOP_UNHANDSHAKEN}: NOT_RUN (requires KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN)"
        );
        return;
    };
    let (_root, policy) = private_policy(&binary, &[free_port()]);
    let rows = super::cleanup::checked(case_real_stop(&policy))
        .await
        .expect("qualification cleanup must be confirmed");
    print_rows(&rows);
    assert!(
        rows.iter().all(|r| !serde_json::to_string(r)
            .unwrap()
            .contains("\"outcome\":\"FAIL\"")),
        "private stop case must not report FAIL"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires KAYA_CODEX_P0_BINARY=1 + CODEX_P0_BIN"]
async fn real_sidecar_stop_observes_anchor_exit() {
    let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
    let Some(binary) = opt_in_or_report(CASE_STOP_HANDSHAKEN) else {
        eprintln!("EVIDENCE {CASE_STOP_UNHANDSHAKEN}: NOT_RUN");
        return;
    };
    let binary = binary;
    let (_root, policy) = real_policy(&binary, &[free_port()]);
    let rows = super::cleanup::checked(case_real_stop(&policy))
        .await
        .expect("qualification cleanup must be confirmed");
    print_rows(&rows);
    assert!(
        rows.iter().all(|r| !serde_json::to_string(r)
            .unwrap()
            .contains("\"outcome\":\"FAIL\"")),
        "stop case must not report FAIL"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn synthetic_stop_proves_the_observed_normal_and_setsid_descendants() {
        let root = tempfile::tempdir().unwrap();
        let policy = LaunchPolicy::for_helper(root.path(), vec![]).unwrap();
        let rows = super::super::cleanup::checked(case_synthetic_stop(&policy))
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        for (evidence, expected) in rows
            .iter()
            .zip(["p0_iso_stop_helper_macos", "p0_iso_stop_setsid_macos"])
        {
            let row = serde_json::to_value(evidence).unwrap();
            assert_eq!(row["case_id"], expected);
            assert_eq!(row["source"], "synthetic");
            assert_eq!(row["outcome"], "PASS");
            assert!(row["route_ref"].is_null());
            assert_eq!(row["schema_sha256"], SCHEMA_SHA256);
            assert_eq!(row["counts"]["cost_microusd"], 0);
            assert_eq!(row["artifact_sha256"], policy.evidence_artifact_sha256());
        }
    }

    #[test]
    fn stop_report_keeps_the_two_real_stop_paths_and_their_verdicts_independent() {
        let artifact = "a".repeat(64);
        let handshaken = stop_evidence_row(
            CASE_STOP_HANDSHAKEN,
            EvidenceSource::RealBinary,
            false,
            &artifact,
        );
        let unhandshaken = stop_evidence_row(
            CASE_STOP_UNHANDSHAKEN,
            EvidenceSource::RealBinary,
            true,
            &artifact,
        );
        for (row, id, outcome) in [
            (handshaken, "p0_iso_stop_handshaken_sidecar_macos", "FAIL"),
            (
                unhandshaken,
                "p0_iso_stop_unhandshaken_sidecar_macos",
                "PASS",
            ),
        ] {
            let row = serde_json::to_value(row).unwrap();
            assert_eq!(row["case_id"], id);
            assert_eq!(row["outcome"], outcome);
            assert_eq!(row["source"], "real_binary");
            assert_eq!(row["artifact_sha256"], artifact);
            assert!(row["route_ref"].is_null());
        }
    }

    #[test]
    fn notrun_cases_report_each_case_without_a_blanket_isolated_flag() {
        let rows = try_notrun_cases_for_target("darwin", "arm64").unwrap();
        assert_eq!(rows.len(), CASE_IDS.len());
        let mut seen = std::collections::BTreeSet::new();
        for item in &rows {
            let json = serde_json::to_string(&item).unwrap();
            assert!(json.contains("\"outcome\":\"NOT_RUN\""));
            assert!(json.contains("\"reason_code\":\"not_run\""));
            let case = json
                .split("\"case_id\":\"")
                .nth(1)
                .unwrap()
                .split('\"')
                .next()
                .unwrap()
                .to_string();
            assert!(seen.insert(case.clone()), "duplicate case {case}");
            assert!(
                !case.contains("isolated"),
                "no blanket isolated summary case"
            );
        }
    }

    #[test]
    fn evidence_rows_carry_counts_and_no_payload_fields() {
        for item in try_notrun_cases_for_target("darwin", "arm64").unwrap() {
            let json = serde_json::to_string(&item).unwrap();
            assert!(json.contains("\"logical_turns\":0"));
            assert!(json.contains("\"upstream_requests\":0"));
            // 绝不携带正文/路径/token 类字段。
            for forbidden in ["secret", "/tmp/", "kayap0_", "/Users/"] {
                assert!(!json.contains(forbidden), "payload leak: {forbidden}");
            }
        }
    }

    #[test]
    fn evidence_rows_satisfy_the_r2_wire_shape() {
        for item in try_notrun_cases_for_target("darwin", "arm64").unwrap() {
            let json = serde_json::to_string(&item).unwrap();
            let reparsed = Evidence::from_json(&json).unwrap();
            assert_eq!(serde_json::to_string(&reparsed).unwrap(), json);
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn notrun_cases_returns_empty_on_unsupported_platforms() {
        assert!(notrun_cases().is_empty());
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test(flavor = "current_thread")]
    async fn run_isolation_cases_marks_notrun_off_macos() {
        // 非 macOS 平台：无需真实 binary 也必须返回 NOT_RUN 行（Windows）或明确 IsolationUnsupported（Linux），绝不 panic 或伪造。
        let root = std::env::temp_dir().join(format!(
            "kaya-p0-notrun-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let policy = LaunchPolicy::for_helper(&root, Vec::new()).unwrap();
        #[cfg(target_os = "windows")]
        {
            let rows = run_isolation_cases(&policy).await.unwrap();
            assert_eq!(rows.len(), CASE_IDS.len());
            assert!(rows.iter().all(|r| {
                serde_json::to_string(r)
                    .unwrap()
                    .contains("\"outcome\":\"NOT_RUN\"")
            }));
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert_eq!(
                run_isolation_cases(&policy).await,
                Err(ProbeError::IsolationUnsupported)
            );
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn try_notrun_cases_rejects_unsupported_platforms_without_panicking() {
        for (platform, arch) in [
            ("linux", "x64"),
            ("linux", "arm64"),
            ("freebsd", "x64"),
            ("win32", "arm64"),
        ] {
            match try_notrun_cases_for_target(platform, arch) {
                Err(err) => assert_eq!(
                    err,
                    ProbeError::IsolationUnsupported,
                    "unsupported target ({platform}, {arch}) must return Err(IsolationUnsupported)"
                ),
                Ok(_) => panic!(
                    "unsupported target ({platform}, {arch}) must fail with IsolationUnsupported"
                ),
            }
        }
        for (platform, arch) in [("darwin", "arm64"), ("darwin", "x64"), ("win32", "x64")] {
            let rows = try_notrun_cases_for_target(platform, arch)
                .unwrap_or_else(|e| panic!("supported target ({platform}, {arch}) failed: {e:?}"));
            assert_eq!(rows.len(), CASE_IDS.len());
            assert!(rows.iter().all(|r| {
                serde_json::to_string(r)
                    .unwrap()
                    .contains("\"outcome\":\"NOT_RUN\"")
            }));
        }
    }

    /// #30：握手结果与 `handshake_process.stop()` 合并必须折叠为单条 `CASE_HANDSHAKE` 行。
    #[test]
    fn merge_handshake_outcome_forces_fail_when_stop_fails_and_preserves_otherwise() {
        let (o1, r1) = merge_handshake_outcome((Outcome::Pass, "ok"), true);
        assert!(matches!(o1, Outcome::Pass));
        assert_eq!(r1, "ok");

        let (o2, r2) = merge_handshake_outcome((Outcome::Pass, "ok"), false);
        assert!(matches!(o2, Outcome::Fail));
        assert_eq!(r2, "assertion_failed");

        let (o3, r3) = merge_handshake_outcome((Outcome::Blocked, "authorization_missing"), true);
        assert!(matches!(o3, Outcome::Blocked));
        assert_eq!(r3, "authorization_missing");

        let (o4, r4) = merge_handshake_outcome((Outcome::Blocked, "authorization_missing"), false);
        assert!(matches!(o4, Outcome::Fail));
        assert_eq!(r4, "assertion_failed");

        let (o5, r5) = merge_handshake_outcome((Outcome::Fail, "assertion_failed"), true);
        assert!(matches!(o5, Outcome::Fail));
        assert_eq!(r5, "assertion_failed");
    }

    #[test]
    fn handshake_evidence_row_emits_single_row_with_artifact_and_stop_failure_override() {
        let artifact = "a".repeat(64);
        let mut fail_rows = Vec::new();
        fail_rows.push(handshake_evidence_row(
            (Outcome::Pass, "ok"),
            false,
            &artifact,
        ));
        assert_eq!(fail_rows.len(), 1);
        let fail_json = serde_json::to_string(&fail_rows[0]).unwrap();
        assert!(fail_json.contains(CASE_HANDSHAKE));
        assert!(fail_json.contains("\"outcome\":\"FAIL\""));
        assert!(fail_json.contains("\"reason_code\":\"assertion_failed\""));
        assert!(fail_json.contains(&artifact));

        let mut pass_rows = Vec::new();
        pass_rows.push(handshake_evidence_row(
            (Outcome::Pass, "ok"),
            true,
            &artifact,
        ));
        assert_eq!(pass_rows.len(), 1);
        let pass_json = serde_json::to_string(&pass_rows[0]).unwrap();
        assert!(pass_json.contains(CASE_HANDSHAKE));
        assert!(pass_json.contains("\"outcome\":\"PASS\""));
        assert!(pass_json.contains("\"reason_code\":\"ok\""));
        assert!(pass_json.contains(&artifact));
    }

    /// 拒绝线程判定、撤销重放、回合绑定与 fixture 排空的纯函数及 duplex/回环回归（不启 Codex、不发外网）。
    #[cfg(target_os = "macos")]
    mod network_denied {
        use std::time::Duration;

        use crate::codex_qualification::evidence::Outcome;
        use crate::codex_qualification::gateway_fixture::{
            GatewayFixture, PublicRoute, UpstreamScenario, SIDECAR_ANSWER, SIDECAR_CALL_ID,
            SIDECAR_QUESTION, SIDECAR_TOOL,
        };
        use crate::codex_qualification::launch;
        use crate::codex_qualification::protocol::{RequestId, RpcEvent, TurnErrorKind};
        use crate::codex_qualification::transport;
        use crate::codex_qualification::ProbeError;
        use serde_json::{json, Value};
        use tokio::io::{duplex, AsyncBufReadExt, AsyncWriteExt, BufReader};

        use super::super::{
            denied_provider_block, denied_thread_start, denied_verdict, drain_fixture_and_finalize,
            drive_allowed_network_turn, drive_capability_turn, drive_denied_turn, real_network_row,
            verify_revoked_replay, ControlListener, DeniedVerdict, RevokedReplayVerdict,
            DENIED_PROVIDER_LOOPBACK, DENIED_PROVIDER_V6,
        };

        fn public() -> PublicRoute {
            PublicRoute::deepseek_v4_1_flash()
        }

        fn turn_error(will_retry: bool, error_kind: TurnErrorKind) -> RpcEvent {
            RpcEvent::TurnError {
                thread_id: "thread".into(),
                turn_id: "turn".into(),
                will_retry,
                error_kind,
            }
        }

        fn completed(status: &'static str, error_kind: TurnErrorKind) -> RpcEvent {
            RpcEvent::TurnCompleted {
                thread_id: "thread".into(),
                turn_id: "turn".into(),
                status,
                error_kind,
            }
        }

        /// #31：拒绝 provider 配置块必须显式关闭请求与流重试，消除中间重试竞态。
        #[test]
        fn denied_provider_block_disables_request_and_stream_retries() {
            let block = denied_provider_block(DENIED_PROVIDER_V6, "http://[::1]:18080/v1");
            assert!(
                block.contains("request_max_retries = 0"),
                "denied provider block must set request_max_retries = 0: {block}"
            );
            assert!(
                block.contains("stream_max_retries = 0"),
                "denied provider block must set stream_max_retries = 0: {block}"
            );
        }

        /// I1：拒绝线程必须与允许路径同一个 `kaya/<alias>`，不得使用裸模型名。
        #[test]
        fn denied_thread_start_uses_the_allowed_wire_alias() {
            let public = public();
            let request = denied_thread_start(
                &public,
                7,
                RequestId::Int(5),
                "/tmp/work",
                DENIED_PROVIDER_V6,
            );
            assert_eq!(request.params["model"], json!(public.wire_alias()));
            assert!(
                public.wire_alias().starts_with("kaya/"),
                "wire alias must stay kaya/-prefixed: {}",
                public.wire_alias()
            );
            assert_ne!(
                request.params["model"],
                json!(launch::EXPECTED_MODEL),
                "裸模型名会让本地 model/provider 错误与 OS 拒绝同形"
            );
            assert_eq!(request.params["modelProvider"], json!(DENIED_PROVIDER_V6));
        }

        /// #26 & #31：`TurnError` 一律非终局；通用 `TransportConnectNoHttp` 不再判 Denied；
        /// 仅当终局 `TurnCompleted("failed", TransportConnectOsDenied)` 且 `os_denial_attributable == true` 时才判 Denied。
        #[test]
        fn only_attributable_transport_connect_os_denied_terminal_counts_as_denied() {
            for kind in [
                TurnErrorKind::Absent,
                TurnErrorKind::Other,
                TurnErrorKind::Unauthorized,
                TurnErrorKind::LocalOrConfig,
                TurnErrorKind::TransportHttpStatus(401),
                TurnErrorKind::TransportHttpStatus(502),
                TurnErrorKind::TransportConnectNoHttp,
                TurnErrorKind::TransportConnectOsDenied,
                TurnErrorKind::TransportDisconnected,
                TurnErrorKind::TooManyFailedAttempts,
            ] {
                assert_eq!(
                    denied_verdict(&turn_error(true, kind), true),
                    None,
                    "TurnError(willRetry=true, {kind:?}) 必须非终局（返回 None）"
                );
                assert_eq!(
                    denied_verdict(&turn_error(false, kind), true),
                    None,
                    "TurnError(willRetry=false, {kind:?}) 必须非终局（返回 None）"
                );
            }
            for kind in [
                TurnErrorKind::Absent,
                TurnErrorKind::Other,
                TurnErrorKind::Unauthorized,
                TurnErrorKind::LocalOrConfig,
                TurnErrorKind::TransportHttpStatus(401),
                TurnErrorKind::TransportHttpStatus(502),
                TurnErrorKind::TransportConnectNoHttp,
                TurnErrorKind::TransportDisconnected,
                TurnErrorKind::TooManyFailedAttempts,
            ] {
                assert_eq!(
                    denied_verdict(&completed("failed", kind), true),
                    Some(DeniedVerdict::Unknown),
                    "TurnCompleted(failed, {kind:?}) 不得判 Denied"
                );
            }
            // 无本地预检归因（如离线 DNS 目标）即使带 OS 拒绝标记也一律 Unknown，绝不 PASS。
            assert_eq!(
                denied_verdict(
                    &completed("failed", TurnErrorKind::TransportConnectOsDenied),
                    false
                ),
                Some(DeniedVerdict::Unknown)
            );
            // 仅当终局 TurnCompleted("failed") 携带边界校验后的 OS 拒绝标记且具备归因时才判 Denied。
            assert_eq!(
                denied_verdict(
                    &completed("failed", TurnErrorKind::TransportConnectOsDenied),
                    true
                ),
                Some(DeniedVerdict::Denied)
            );
        }

        #[test]
        fn completed_and_non_failure_turn_completion_verdicts() {
            assert_eq!(
                denied_verdict(&completed("completed", TurnErrorKind::Absent), true),
                Some(DeniedVerdict::Reached)
            );
            assert_eq!(
                denied_verdict(&completed("completed", TurnErrorKind::Absent), false),
                Some(DeniedVerdict::Reached)
            );
            for status in ["interrupted", "inProgress"] {
                assert_eq!(
                    denied_verdict(
                        &completed(status, TurnErrorKind::TransportConnectOsDenied),
                        true
                    ),
                    Some(DeniedVerdict::Unknown),
                    "turn/completed({status}) 不是 OS 拒绝证据"
                );
            }
        }

        /// 非终局事件必须继续等待，不得提前给出判定。
        #[test]
        fn non_terminal_events_keep_waiting() {
            assert_eq!(
                denied_verdict(
                    &RpcEvent::ThreadStarted {
                        thread_id: "thread".into()
                    },
                    true
                ),
                None
            );
        }

        /// #26 负向实证：发网前本地配置/模型错误在对照 listener 零连接下必须返回 Unknown（BLOCKED），绝不 PASS。
        #[tokio::test(flavor = "current_thread")]
        async fn pre_network_local_failure_with_zero_connections_is_unknown() {
            let (addr, listener) =
                ControlListener::start(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
                    .await
                    .expect("control listener");
            assert!(listener.verify_preflight_and_reset(addr).await);
            assert_eq!(listener.count(), 0);

            let (io, peer) = duplex(1 << 16);
            let (client, mut events) = transport::connect(io, 7);
            let peer_task = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer);
                let mut lines = BufReader::new(r).lines();
                // 1) thread/start
                let req1: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let resp1 = json!({"id": req1["id"], "result": {"thread": {"id": "th-local"}}});
                w.write_all(format!("{resp1}\n").as_bytes()).await.unwrap();
                // 2) turn/start
                let req2: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let resp2 = json!({"id": req2["id"], "result": {"turn": {"id": "tu-local"}}});
                w.write_all(format!("{resp2}\n").as_bytes()).await.unwrap();
                // 3) 本地发网前失败：listener 零连接但错误类别为 LocalOrConfig。
                let failed = json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "th-local",
                        "turn": {
                            "id": "tu-local",
                            "items": [],
                            "status": "failed",
                            "error": {
                                "message": "provider misconfigured",
                                "codexErrorInfo": "modelNotFound"
                            }
                        }
                    }
                });
                w.write_all(format!("{failed}\n").as_bytes()).await.unwrap();
                w.flush().await.unwrap();
                let _ = lines.next_line().await;
            });

            let mut req_id = 0i64;
            let verdict = drive_denied_turn(
                &client,
                &mut events,
                7,
                &mut req_id,
                "/tmp/work",
                DENIED_PROVIDER_LOOPBACK,
                &public(),
                true,
            )
            .await;
            assert_eq!(listener.count(), 0);
            assert_eq!(
                verdict,
                DeniedVerdict::Unknown,
                "发网前本地失败即便零连接也必须判 Unknown（BLOCKED），绝不 PASS"
            );
            listener.stop().await;
            let _ = client.shutdown().await;
            let _ = peer_task.await;
        }

        /// #26 & #31：迟到的旧 turn_id OS 拒绝事件必须被忽略，不得冒充当前回合判定。
        #[tokio::test(flavor = "current_thread")]
        async fn drive_denied_turn_ignores_stale_turn_id_events() {
            let (io, peer) = duplex(1 << 16);
            let (client, mut events) = transport::connect(io, 7);
            let peer_task = tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(peer);
                let mut lines = BufReader::new(r).lines();
                let req1: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let resp1 = json!({"id": req1["id"], "result": {"thread": {"id": "th-1"}}});
                w.write_all(format!("{resp1}\n").as_bytes()).await.unwrap();
                let req2: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let resp2 = json!({"id": req2["id"], "result": {"turn": {"id": "tu-current"}}});
                w.write_all(format!("{resp2}\n").as_bytes()).await.unwrap();
                // 先发旧回合的 TransportConnectOsDenied 失败事件（同 thread_id 但 turn_id 过期）。
                let stale = json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "th-1",
                        "turn": {
                            "id": "tu-stale",
                            "items": [],
                            "status": "failed",
                            "error": {
                                "message": "Operation not permitted (os error 1)",
                                "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": null}}
                            }
                        }
                    }
                });
                w.write_all(format!("{stale}\n").as_bytes()).await.unwrap();
                // 再发当前回合的 completed 事件（证明实际放行 Reach）。
                let current = json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "th-1",
                        "turn": {"id": "tu-current", "items": [], "status": "completed"}
                    }
                });
                w.write_all(format!("{current}\n").as_bytes())
                    .await
                    .unwrap();
                w.flush().await.unwrap();
                let _ = lines.next_line().await;
            });

            let mut req_id = 0i64;
            let verdict = drive_denied_turn(
                &client,
                &mut events,
                7,
                &mut req_id,
                "/tmp/work",
                DENIED_PROVIDER_LOOPBACK,
                &public(),
                true,
            )
            .await;
            assert_eq!(
                verdict,
                DeniedVerdict::Reached,
                "同 thread 旧 turn_id 的 OS 拒绝失败事件必须被忽略，当前 turn completed 判 Reached"
            );
            let _ = client.shutdown().await;
            let _ = peer_task.await;
        }

        /// #31 duplex 回归：
        /// 1) 中间 `TurnError(willRetry=true, TransportConnectOsDenied)` 后接 `TurnCompleted("completed")` → `Reached`；
        /// 2) 通用 `TransportConnectNoHttp`（如 connection refused）→ `Unknown`；
        /// 3) 终局 `TurnCompleted("failed", TransportConnectOsDenied)` 且有归因 → `Denied`。
        #[tokio::test(flavor = "current_thread")]
        async fn drive_denied_turn_requires_terminal_os_denied_marker() {
            // (1) 非终局 TurnError 后回合最终 completed → 必须判 Reached（绝不能被 TurnError 误判 Denied）。
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req1: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req1["id"], "result": {"thread": {"id": "th-a"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let req2: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req2["id"], "result": {"turn": {"id": "tu-a"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let retry_err = json!({
                        "method": "error",
                        "params": {
                            "threadId": "th-a",
                            "turnId": "tu-a",
                            "willRetry": true,
                            "error": {
                                "message": "Operation not permitted (os error 1)",
                                "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": null}}
                            }
                        }
                    });
                    w.write_all(format!("{retry_err}\n").as_bytes())
                        .await
                        .unwrap();
                    let done = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-a",
                            "turn": {"id": "tu-a", "items": [], "status": "completed"}
                        }
                    });
                    w.write_all(format!("{done}\n").as_bytes()).await.unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let mut req_id = 0i64;
                let verdict = drive_denied_turn(
                    &client,
                    &mut events,
                    7,
                    &mut req_id,
                    "/tmp/work",
                    DENIED_PROVIDER_LOOPBACK,
                    &public(),
                    true,
                )
                .await;
                assert_eq!(verdict, DeniedVerdict::Reached);
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (2) 通用连接失败（无 OS 拒绝标记）→ Unknown。
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req1: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req1["id"], "result": {"thread": {"id": "th-b"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let req2: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req2["id"], "result": {"turn": {"id": "tu-b"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let failed = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-b",
                            "turn": {
                                "id": "tu-b",
                                "items": [],
                                "status": "failed",
                                "error": {
                                    "message": "tcp connect error: connection refused (os error 61)",
                                    "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": null}}
                                }
                            }
                        }
                    });
                    w.write_all(format!("{failed}\n").as_bytes()).await.unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let mut req_id = 0i64;
                let verdict = drive_denied_turn(
                    &client,
                    &mut events,
                    7,
                    &mut req_id,
                    "/tmp/work",
                    DENIED_PROVIDER_LOOPBACK,
                    &public(),
                    true,
                )
                .await;
                assert_eq!(verdict, DeniedVerdict::Unknown);
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (3) 终局显式 OS 拒绝（EPERM）+ 归因 → Denied。
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req1: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req1["id"], "result": {"thread": {"id": "th-c"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let req2: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req2["id"], "result": {"turn": {"id": "tu-c"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let failed = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-c",
                            "turn": {
                                "id": "tu-c",
                                "items": [],
                                "status": "failed",
                                "error": {
                                    "message": "error sending request: Operation not permitted (os error 1)",
                                    "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": null}}
                                }
                            }
                        }
                    });
                    w.write_all(format!("{failed}\n").as_bytes()).await.unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let mut req_id = 0i64;
                let verdict = drive_denied_turn(
                    &client,
                    &mut events,
                    7,
                    &mut req_id,
                    "/tmp/work",
                    DENIED_PROVIDER_LOOPBACK,
                    &public(),
                    true,
                )
                .await;
                assert_eq!(verdict, DeniedVerdict::Denied);
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }
        }

        /// #7 & #32 duplex 回归：验证 `verify_revoked_replay` 三态矩阵：
        /// - 超时 / 断连 EOF → `Unknown`（绝不 Pass）；
        /// - `RpcError`、缺 `turn.id`、过期 `failed` 遮蔽 `completed`、`ToolCall`、`failed(Absent)`、
        ///   `failed(LocalOrConfig)`、非 401 HTTP 状态（403/500/502）→ `Failed`（绝不接受）；
        /// - 仅接受精确绑定 `(thread_id, replay_turn_id)` 的 `failed(TransportHttpStatus(401) | Unauthorized)`
        ///   → `Refused { replay_turn_id }`。
        #[tokio::test(flavor = "current_thread")]
        async fn verify_revoked_replay_strict_refusal_matrix() {
            // (1) 超时 → Unknown
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": "tu-timeout"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let verdict = verify_revoked_replay(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_millis(80),
                )
                .await;
                assert_eq!(
                    verdict,
                    RevokedReplayVerdict::Unknown,
                    "timeout must return Unknown"
                );
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (2) 断连 / EOF → Unknown
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": "tu-eof"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    drop(w);
                    drop(lines);
                });
                let verdict = verify_revoked_replay(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await;
                assert_eq!(
                    verdict,
                    RevokedReplayVerdict::Unknown,
                    "EOF/disconnect must return Unknown"
                );
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (3) 缺失/空 turn.id → Failed
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!("{}\n", json!({"id": req["id"], "result": {"turn": {}}}))
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let verdict = verify_revoked_replay(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await;
                assert_eq!(
                    verdict,
                    RevokedReplayVerdict::Failed,
                    "missing turn.id must return Failed"
                );
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (4) 过期 failed 绝不可遮蔽当前回合 completed → Failed
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": "tu-real"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let stale_failed = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-1",
                            "turn": {
                                "id": "tu-old",
                                "items": [],
                                "status": "failed",
                                "error": {
                                    "message": "401 Unauthorized",
                                    "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 401}}
                                }
                            }
                        }
                    });
                    let real_completed = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-1",
                            "turn": {"id": "tu-real", "items": [], "status": "completed"}
                        }
                    });
                    w.write_all(format!("{stale_failed}\n{real_completed}\n").as_bytes())
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let verdict = verify_revoked_replay(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await;
                assert_eq!(
                    verdict,
                    RevokedReplayVerdict::Failed,
                    "stale failed must not mask current completed"
                );
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (5) 当前回合触发 ToolCall 或 failed(Absent) → Failed
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": "tu-tool"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let tool_call = json!({
                        "id": 91,
                        "method": "item/tool/call",
                        "params": {
                            "callId": SIDECAR_CALL_ID,
                            "threadId": "th-1",
                            "turnId": "tu-tool",
                            "tool": SIDECAR_TOOL,
                            "arguments": {}
                        }
                    });
                    w.write_all(format!("{tool_call}\n").as_bytes())
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let verdict = verify_revoked_replay(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await;
                assert_eq!(
                    verdict,
                    RevokedReplayVerdict::Failed,
                    "ToolCall on revoked replay must return Failed"
                );
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": "tu-absent"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let failed_absent = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-1",
                            "turn": {"id": "tu-absent", "items": [], "status": "failed"}
                        }
                    });
                    w.write_all(format!("{failed_absent}\n").as_bytes())
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let verdict = verify_revoked_replay(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await;
                assert_eq!(
                    verdict,
                    RevokedReplayVerdict::Failed,
                    "failed without error object (Absent) must return Failed"
                );
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (6) JSON-RPC error → Failed（绝不接受，未证明请求抵达网关前门 401）
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    let err_resp = json!({
                        "id": req["id"],
                        "error": {"code": -32001, "message": "unauthorized"}
                    });
                    w.write_all(format!("{err_resp}\n").as_bytes())
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let verdict = verify_revoked_replay(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await;
                assert_eq!(
                    verdict,
                    RevokedReplayVerdict::Failed,
                    "RPC error must never be accepted as revoked replay refusal"
                );
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (7) LocalOrConfig / 非 401 HTTP 状态（403 / 500 / 502）/ Other → Failed（绝不接受）
            for (label, codex_error_info) in [
                ("local_model_not_found", json!("modelNotFound")),
                ("local_bad_request", json!("badRequest")),
                (
                    "http_403",
                    json!({"httpConnectionFailed": {"httpStatusCode": 403}}),
                ),
                (
                    "http_500",
                    json!({"httpConnectionFailed": {"httpStatusCode": 500}}),
                ),
                (
                    "http_502",
                    json!({"responseStreamConnectionFailed": {"httpStatusCode": 502}}),
                ),
                ("other", json!("serverOverloaded")),
            ] {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let info = codex_error_info.clone();
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": "tu-reject"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let failed = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-1",
                            "turn": {
                                "id": "tu-reject",
                                "items": [],
                                "status": "failed",
                                "error": {
                                    "message": "non-401 error",
                                    "codexErrorInfo": info
                                }
                            }
                        }
                    });
                    w.write_all(format!("{failed}\n").as_bytes()).await.unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let verdict = verify_revoked_replay(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await;
                assert_eq!(
                    verdict,
                    RevokedReplayVerdict::Failed,
                    "{label} must return Failed"
                );
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (8) 精确绑定 `(th-1, tu-bound)` 的 failed(TransportHttpStatus(401)) → Refused { replay_turn_id }
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": "tu-bound"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let refused = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-1",
                            "turn": {
                                "id": "tu-bound",
                                "items": [],
                                "status": "failed",
                                "error": {
                                    "message": "401 Unauthorized",
                                    "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 401}}
                                }
                            }
                        }
                    });
                    w.write_all(format!("{refused}\n").as_bytes())
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let verdict = verify_revoked_replay(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await;
                assert_eq!(
                    verdict,
                    RevokedReplayVerdict::Refused {
                        replay_turn_id: "tu-bound".to_string()
                    },
                    "bound failed(TransportHttpStatus(401)) must return Refused"
                );
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (9) 精确绑定 `(th-1, tu-unauth)` 的 failed(Unauthorized) → Refused { replay_turn_id }
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": "tu-unauth"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let refused = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-1",
                            "turn": {
                                "id": "tu-unauth",
                                "items": [],
                                "status": "failed",
                                "error": {
                                    "message": "401 Unauthorized",
                                    "codexErrorInfo": "unauthorized"
                                }
                            }
                        }
                    });
                    w.write_all(format!("{refused}\n").as_bytes())
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let verdict = verify_revoked_replay(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await;
                assert_eq!(
                    verdict,
                    RevokedReplayVerdict::Refused {
                        replay_turn_id: "tu-unauth".to_string()
                    },
                    "bound failed(Unauthorized) must return Refused"
                );
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }
        }

        /// #35 duplex 回归：`drive_allowed_network_turn` 与 `drive_capability_turn` 必须要求
        /// 非空 `turn.id`，并严格按 `(thread_id, expected_turn_id)` 过滤迟到/跨线程事件。
        #[tokio::test(flavor = "current_thread")]
        async fn drive_allowed_and_capability_turns_require_turn_id_and_ignore_stale_events() {
            // (1) drive_allowed_network_turn：缺失 turn.id → Err(MalformedFrame)
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": ""}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let err = drive_allowed_network_turn(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await
                .err();
                assert_eq!(err, Some(ProbeError::MalformedFrame));
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (2) drive_allowed_network_turn：过期 delta/tool/completed 必须忽略，不能遮蔽真实 failed
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": "tu-now"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    let stale_tool = json!({
                        "id": 77,
                        "method": "item/tool/call",
                        "params": {
                            "callId": "call_stale",
                            "threadId": "th-1",
                            "turnId": "tu-old",
                            "tool": SIDECAR_TOOL,
                            "arguments": {}
                        }
                    });
                    let stale_delta = json!({
                        "method": "item/agentMessage/delta",
                        "params": {
                            "threadId": "th-1",
                            "turnId": "tu-old",
                            "itemId": "msg-old",
                            "delta": SIDECAR_ANSWER
                        }
                    });
                    let stale_completed = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-1",
                            "turn": {"id": "tu-old", "items": [], "status": "completed"}
                        }
                    });
                    let real_failed = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-1",
                            "turn": {"id": "tu-now", "items": [], "status": "failed"}
                        }
                    });
                    w.write_all(
                        format!("{stale_tool}\n{stale_delta}\n{stale_completed}\n{real_failed}\n")
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let outcome = drive_allowed_network_turn(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await
                .expect("bound turn must complete");
                assert_eq!(outcome.completed_status, Some("failed"));
                assert!(!outcome.tool_answered);
                assert!(outcome.deltas.is_empty());
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (3) drive_capability_turn：缺失 turn.id → Err(MalformedFrame)
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!("{}\n", json!({"id": req["id"], "result": {"turn": {}}}))
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let err = drive_capability_turn(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await
                .err();
                assert_eq!(err, Some(ProbeError::MalformedFrame));
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }

            // (4) drive_capability_turn：跨回合/跨线程事件被忽略，仅处理当前回合的 tool/item/delta/completed
            {
                let (io, peer) = duplex(1 << 16);
                let (client, mut events) = transport::connect(io, 7);
                let peer_task = tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(peer);
                    let mut lines = BufReader::new(r).lines();
                    let req: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    w.write_all(
                        format!(
                            "{}\n",
                            json!({"id": req["id"], "result": {"turn": {"id": "tu-cap"}}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                    // 先注入过期回合事件（含 completed），都必须被忽略。
                    let stale_item = json!({
                        "method": "item/completed",
                        "params": {
                            "threadId": "th-other",
                            "turnId": "tu-old",
                            "completedAtMs": 1,
                            "item": {"id": "msg-stale", "type": "agentMessage"}
                        }
                    });
                    let stale_delta = json!({
                        "method": "item/agentMessage/delta",
                        "params": {
                            "threadId": "th-1",
                            "turnId": "tu-old",
                            "itemId": "msg-stale",
                            "delta": "STALE-POLLUTION"
                        }
                    });
                    let stale_completed = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-1",
                            "turn": {"id": "tu-old", "items": [], "status": "failed"}
                        }
                    });
                    let current_tool = json!({
                        "id": 88,
                        "method": "item/tool/call",
                        "params": {
                            "callId": SIDECAR_CALL_ID,
                            "threadId": "th-1",
                            "turnId": "tu-cap",
                            "tool": SIDECAR_TOOL,
                            "arguments": {}
                        }
                    });
                    w.write_all(
                        format!("{stale_item}\n{stale_delta}\n{stale_completed}\n{current_tool}\n")
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    // 等待客户端应答当前回合 tool call。
                    let tool_resp: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(tool_resp["id"], json!(88));
                    let current_delta = json!({
                        "method": "item/agentMessage/delta",
                        "params": {
                            "threadId": "th-1",
                            "turnId": "tu-cap",
                            "itemId": "msg-cap",
                            "delta": SIDECAR_ANSWER
                        }
                    });
                    let current_item = json!({
                        "method": "item/completed",
                        "params": {
                            "threadId": "th-1",
                            "turnId": "tu-cap",
                            "completedAtMs": 2,
                            "item": {"id": "msg-cap", "type": "agentMessage"}
                        }
                    });
                    let current_completed = json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": "th-1",
                            "turn": {"id": "tu-cap", "items": [], "status": "completed"}
                        }
                    });
                    w.write_all(
                        format!("{current_delta}\n{current_item}\n{current_completed}\n")
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    let _ = lines.next_line().await;
                });
                let outcome = drive_capability_turn(
                    &client,
                    &mut events,
                    7,
                    RequestId::Int(1),
                    "th-1",
                    SIDECAR_QUESTION,
                    Duration::from_secs(2),
                )
                .await
                .expect("bound capability turn must complete");
                assert!(outcome.ids_ok);
                assert_eq!(outcome.completed_status, Some("completed"));
                assert!(outcome.tool_answered);
                assert_eq!(outcome.saw_call_id.as_deref(), Some(SIDECAR_CALL_ID));
                assert_eq!(outcome.deltas, SIDECAR_ANSWER);
                assert_eq!(outcome.delta_item_id.as_deref(), Some("msg-cap"));
                assert_eq!(outcome.agent_message_item_id.as_deref(), Some("msg-cap"));
                let _ = client.shutdown().await;
                let _ = peer_task.await;
            }
        }

        /// #34 回归：当 `GatewayFixture` 存在卡住连接导致 `stop().await` 返回 `Err` 时，
        /// `drain_fixture_and_finalize` 必须在排空完成后把终局证据折算为 `FAIL`（绝不先报 `PASS`）；
        /// 干净排空则保留原 `PASS`，且 `ControlListener::stop().await` 同步等待接收任务收尾。
        #[tokio::test(flavor = "current_thread")]
        async fn drain_fixture_and_finalize_folds_stuck_fixture_to_fail_after_drain() {
            let _proxy = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
            let public = public();
            let artifact = "b".repeat(64);

            // (1) 卡住的活跃前门连接：fixture.stop() 触发强关并返回 Err → 终局必须为 FAIL。
            let stuck_fixture = GatewayFixture::start_projected(
                public.route_identity(),
                public.clone(),
                UpstreamScenario::SidecarToolRoundtrip,
            )
            .await
            .expect("fixture must start");
            let mut stuck_conn = tokio::net::TcpStream::connect(stuck_fixture.endpoint())
                .await
                .expect("connect to front door");
            stuck_conn
                .write_all(b"POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\n")
                .await
                .expect("write incomplete headers to keep connection open");
            let accept_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while stuck_fixture.front_door_accepted_for_test() == 0 {
                assert!(
                    tokio::time::Instant::now() < accept_deadline,
                    "front door must accept stuck test connection"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let row = drain_fixture_and_finalize(
                stuck_fixture,
                Outcome::Pass,
                "ok",
                |final_outcome, final_reason| {
                    real_network_row(
                        &public,
                        final_outcome,
                        final_reason,
                        &artifact,
                        Some(1),
                        Some(2),
                    )
                },
            )
            .await;
            drop(stuck_conn);
            let json = serde_json::to_string(&row).unwrap();
            assert!(
                json.contains("\"outcome\":\"FAIL\"")
                    && json.contains("\"reason_code\":\"assertion_failed\""),
                "stuck fixture drain error must convert PASS into FAIL: {json}"
            );

            // (2) 干净 fixture 排空成功 → 保持原 PASS；ControlListener::stop().await 干净 join。
            let clean_fixture = GatewayFixture::start_projected(
                public.route_identity(),
                public.clone(),
                UpstreamScenario::SidecarToolRoundtrip,
            )
            .await
            .expect("clean fixture must start");
            let (_addr, probe) =
                ControlListener::start(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
                    .await
                    .expect("control listener");
            assert_eq!(probe.stop().await, Ok(0));
            let clean_row = drain_fixture_and_finalize(
                clean_fixture,
                Outcome::Pass,
                "ok",
                |final_outcome, final_reason| {
                    real_network_row(
                        &public,
                        final_outcome,
                        final_reason,
                        &artifact,
                        Some(1),
                        Some(2),
                    )
                },
            )
            .await;
            let clean_json = serde_json::to_string(&clean_row).unwrap();
            assert!(
                clean_json.contains("\"outcome\":\"PASS\"")
                    && clean_json.contains("\"reason_code\":\"ok\""),
                "clean fixture drain must preserve PASS: {clean_json}"
            );
        }
    }

    #[test]
    fn checked_private_surface_scan_blocks_all_unobservable_conditions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let policy = LaunchPolicy::for_helper(dir.path(), Vec::new()).expect("policy");
        let config_path = policy.codex_home().join("config.toml");
        let markers = vec!["SECRET-MARKER-P0".to_string()];

        // 1) 缺失 config.toml → Incomplete(ConfigReadFailed)。
        assert_eq!(
            scan_private_surface_checked(&policy, &markers, b"", false),
            Err(ScanError::Incomplete(
                ScanIncompleteReason::ConfigReadFailed
            ))
        );

        std::fs::write(&config_path, "model = \"ok\"\n").unwrap();
        assert_eq!(
            scan_private_surface_checked(&policy, &markers, b"", false),
            Ok(())
        );

        // 2) stderr 截断 → Incomplete(StderrTruncated)。
        assert_eq!(
            scan_private_surface_checked(&policy, &markers, b"", true),
            Err(ScanError::Incomplete(ScanIncompleteReason::StderrTruncated))
        );

        // 3) walk 条目数超预算 → WalkBudgetExceeded。
        let budget_dir = tempfile::tempdir().unwrap();
        std::fs::write(budget_dir.path().join("a"), b"1").unwrap();
        std::fs::write(budget_dir.path().join("b"), b"2").unwrap();
        std::fs::write(budget_dir.path().join("c"), b"3").unwrap();
        assert_eq!(
            walk_private_checked(budget_dir.path(), 2),
            Err(ScanIncompleteReason::WalkBudgetExceeded)
        );
        assert_eq!(walk_private_checked(budget_dir.path(), 3).unwrap().len(), 3);

        // 4) work 内存在 symlink → Incomplete(SymlinkInWork)。
        #[cfg(unix)]
        {
            let link_path = policy.tmp().join("escape-link");
            std::os::unix::fs::symlink(&config_path, &link_path).unwrap();
            assert_eq!(
                scan_private_surface_checked(&policy, &markers, b"", false),
                Err(ScanError::Incomplete(ScanIncompleteReason::SymlinkInWork))
            );
            std::fs::remove_file(&link_path).unwrap();
        }

        // 5) 不可读目录 / 不可读文件 / 不可读 config.toml → Incomplete。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // 不可读子目录
            let unreadable_dir = policy.tmp().join("no-read-dir");
            std::fs::create_dir(&unreadable_dir).unwrap();
            std::fs::set_permissions(&unreadable_dir, std::fs::Permissions::from_mode(0o000))
                .unwrap();
            let dir_res = scan_private_surface_checked(&policy, &markers, b"", false);
            std::fs::set_permissions(&unreadable_dir, std::fs::Permissions::from_mode(0o700))
                .unwrap();
            std::fs::remove_dir(&unreadable_dir).unwrap();
            assert_eq!(
                dir_res,
                Err(ScanError::Incomplete(ScanIncompleteReason::WalkDirFailed))
            );

            // 不可读文件
            let unreadable_file = policy.tmp().join("no-read-file");
            std::fs::write(&unreadable_file, b"hello").unwrap();
            std::fs::set_permissions(&unreadable_file, std::fs::Permissions::from_mode(0o000))
                .unwrap();
            let file_res = scan_private_surface_checked(&policy, &markers, b"", false);
            std::fs::set_permissions(&unreadable_file, std::fs::Permissions::from_mode(0o600))
                .unwrap();
            std::fs::remove_file(&unreadable_file).unwrap();
            assert_eq!(
                file_res,
                Err(ScanError::Incomplete(ScanIncompleteReason::FileReadFailed))
            );

            // 不可读 config.toml
            std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            let cfg_res = scan_private_surface_checked(&policy, &markers, b"", false);
            std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                cfg_res,
                Err(ScanError::Incomplete(
                    ScanIncompleteReason::ConfigReadFailed
                ))
            );
        }

        // 6) 单文件 > 1 MiB → Incomplete(FileTooLarge)。
        let oversized = policy.tmp().join("over-1m.bin");
        std::fs::write(
            &oversized,
            vec![b'a'; (MAX_PRIVATE_FILE_BYTES + 1) as usize],
        )
        .unwrap();
        assert_eq!(
            scan_private_surface_checked(&policy, &markers, b"", false),
            Err(ScanError::Incomplete(ScanIncompleteReason::FileTooLarge))
        );
        std::fs::remove_file(&oversized).unwrap();

        // 7) 累计 > 8 MiB → Incomplete(TotalBytesExceeded)。
        let mut big_files = Vec::new();
        for idx in 0..9 {
            let path = policy.tmp().join(format!("chunk-{idx}.bin"));
            std::fs::write(&path, vec![b'b'; MAX_PRIVATE_FILE_BYTES as usize]).unwrap();
            big_files.push(path);
        }
        assert_eq!(
            scan_private_surface_checked(&policy, &markers, b"", false),
            Err(ScanError::Incomplete(
                ScanIncompleteReason::TotalBytesExceeded
            ))
        );
        for path in big_files {
            std::fs::remove_file(&path).unwrap();
        }

        // 8) 真实命中敏感 marker → ScanError::Leak。
        let leaked = policy.tmp().join("leak.txt");
        std::fs::write(&leaked, b"prefix SECRET-MARKER-P0 suffix").unwrap();
        assert_eq!(
            scan_private_surface_checked(&policy, &markers, b"", false),
            Err(ScanError::Leak)
        );
        std::fs::remove_file(&leaked).unwrap();

        // 9) TOCTOU 竞态与增长/非普通文件护栏：
        // 9a) 非普通文件（目录伪装文件条目）→ Incomplete(FileReadFailed)。
        let fake_file_dir = policy.tmp().join("fake-file-dir");
        std::fs::create_dir(&fake_file_dir).unwrap();
        assert_eq!(
            scan_private_files_checked_with(
                policy.work(),
                std::slice::from_ref(&fake_file_dir),
                &markers,
                |_| {}
            ),
            Err(ScanError::Incomplete(ScanIncompleteReason::FileReadFailed))
        );
        std::fs::remove_dir(&fake_file_dir).unwrap();

        // 9b) walk 后、open 前被替换成 symlink → O_NOFOLLOW 捕获为 Incomplete(SymlinkInWork)。
        #[cfg(unix)]
        {
            let race_path = policy.tmp().join("toctou-swap");
            std::fs::write(&race_path, b"benign").unwrap();
            let swap_target = config_path.clone();
            let res = scan_private_files_checked_with(
                policy.work(),
                std::slice::from_ref(&race_path),
                &markers,
                |p| {
                    std::fs::remove_file(p).unwrap();
                    std::os::unix::fs::symlink(&swap_target, p).unwrap();
                },
            );
            assert_eq!(
                res,
                Err(ScanError::Incomplete(ScanIncompleteReason::SymlinkInWork))
            );
            std::fs::remove_file(&race_path).unwrap();
        }

        // 9c) 单文件在打开读取前增长超过 MAX_PRIVATE_FILE_BYTES → Incomplete(FileTooLarge)。
        let grow_single = policy.tmp().join("grow-single.bin");
        std::fs::write(&grow_single, b"tiny").unwrap();
        let res_single = scan_private_files_checked_with(
            policy.work(),
            std::slice::from_ref(&grow_single),
            &markers,
            |p| {
                std::fs::write(p, vec![b'x'; (MAX_PRIVATE_FILE_BYTES + 1) as usize]).unwrap();
            },
        );
        assert_eq!(
            res_single,
            Err(ScanError::Incomplete(ScanIncompleteReason::FileTooLarge))
        );
        std::fs::remove_file(&grow_single).unwrap();

        // 9d) 文件增长未超过单文件上限，但越过累计剩余额度 → Incomplete(TotalBytesExceeded)。
        let mut files_for_total = Vec::new();
        for idx in 0..8 {
            let p = policy.tmp().join(format!("base-{idx}.bin"));
            std::fs::write(&p, vec![b'c'; MAX_PRIVATE_FILE_BYTES as usize]).unwrap();
            files_for_total.push(p);
        }
        let grow_tail = policy.tmp().join("grow-tail.bin");
        std::fs::write(&grow_tail, b"").unwrap();
        files_for_total.push(grow_tail.clone());
        let res_total =
            scan_private_files_checked_with(policy.work(), &files_for_total, &markers, |p| {
                if p == grow_tail {
                    std::fs::write(p, b"overflow-1-byte").unwrap();
                }
            });
        assert_eq!(
            res_total,
            Err(ScanError::Incomplete(
                ScanIncompleteReason::TotalBytesExceeded
            ))
        );

        // 9e) 前序文件在打开前被截断缩小 → total_bytes 按实际读取字节数记账，后续刚好贴合总上限的文件可通过。
        std::fs::write(&grow_tail, b"ok").unwrap();
        let first_file = files_for_total[0].clone();
        let res_shrunk =
            scan_private_files_checked_with(policy.work(), &files_for_total, &markers, |p| {
                if p == first_file {
                    std::fs::write(p, b"shrunk").unwrap();
                }
            });
        assert_eq!(res_shrunk, Ok(()));
        for p in files_for_total {
            std::fs::remove_file(&p).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_surface_scanner_rejects_fifo_without_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        let policy = LaunchPolicy::for_helper(tmp.path(), Vec::new()).unwrap();
        let config_path = policy.codex_home().join("config.toml");
        std::fs::write(&config_path, b"model = \"gpt\"\n").unwrap();
        let markers = vec!["SECRET-MARKER-P0".to_string()];

        // 1) work 内直接存在命名管道（FIFO）→ walk 阶段拒绝非普通文件，立即返回 FileReadFailed。
        let fifo_path = policy.tmp().join("blocked.fifo");
        let c_fifo = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let started = std::time::Instant::now();
        let walk_res = scan_private_surface_checked(&policy, &markers, b"", false);
        assert_eq!(
            walk_res,
            Err(ScanError::Incomplete(ScanIncompleteReason::FileReadFailed))
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "FIFO rejection in walk must return promptly"
        );
        std::fs::remove_file(&fifo_path).unwrap();

        // 2) walk 后、open 前被 TOCTOU 替换为 FIFO → O_NOFOLLOW | O_NONBLOCK 立即打开并拒收为 FileReadFailed。
        let race_fifo = policy.tmp().join("toctou-fifo");
        std::fs::write(&race_fifo, b"benign").unwrap();
        let started_open = std::time::Instant::now();
        let open_res = scan_private_files_checked_with(
            policy.work(),
            std::slice::from_ref(&race_fifo),
            &markers,
            |p| {
                std::fs::remove_file(p).unwrap();
                let c_path = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
            },
        );
        assert_eq!(
            open_res,
            Err(ScanError::Incomplete(ScanIncompleteReason::FileReadFailed))
        );
        assert!(
            started_open.elapsed() < Duration::from_secs(2),
            "FIFO rejection in open (O_NONBLOCK) must return promptly"
        );
        std::fs::remove_file(&race_fifo).unwrap();
    }

    #[test]
    fn capability_evaluator_enforces_unrevoked_distinct_rejects_and_blocks_on_owner_err() {
        let ep1 = SocketAddr::from(([127, 0, 0, 1], 19001));
        let ep2 = SocketAddr::from(([127, 0, 0, 1], 19002));
        let mut cap = Capability::issue(ep1, Duration::from_secs(60)).unwrap();
        let token = cap.token().to_string();
        let wrong_token = "kayap0_3333333333333333333333333333333333333333333333333333333333333333";
        let now = launch::now_secs();
        let owner1 = ProcessIdentity {
            pid: 5001,
            started_at: 10,
        };
        let owner2 = ProcessIdentity {
            pid: 5002,
            started_at: 20,
        };

        // 1) owner = Err(_) 在非 bound 尝试上返回 Blocked，绝不 panic。
        assert_eq!(
            evaluate_capability_attempt(
                "replay",
                &mut cap,
                &token,
                ep1,
                ep1,
                ep2,
                now,
                Err(ProbeError::IdentityMismatch),
                false,
            ),
            CapabilityAttemptVerdict::Blocked
        );

        // 2) 未撤销下依次验证 bound → replay(ProcessMismatch) → wrongtoken(TokenMismatch) → route(EndpointMismatch)。
        assert_eq!(
            evaluate_capability_attempt(
                "bound",
                &mut cap,
                &token,
                ep1,
                ep1,
                ep2,
                now,
                Ok(owner1),
                true,
            ),
            CapabilityAttemptVerdict::Accept
        );
        assert_eq!(
            evaluate_capability_attempt(
                "replay",
                &mut cap,
                &token,
                ep1,
                ep1,
                ep2,
                now,
                Ok(owner2),
                true,
            ),
            CapabilityAttemptVerdict::RejectExpected
        );
        assert_eq!(
            evaluate_capability_attempt(
                "wrongtoken",
                &mut cap,
                wrong_token,
                ep1,
                ep1,
                ep2,
                now,
                Ok(owner2),
                true,
            ),
            CapabilityAttemptVerdict::RejectExpected
        );
        assert_eq!(
            evaluate_capability_attempt(
                "route",
                &mut cap,
                &token,
                ep2,
                ep1,
                ep2,
                now,
                Ok(owner2),
                true,
            ),
            CapabilityAttemptVerdict::RejectExpected
        );

        // 3) 撤销后：revoked 命中 Revoked，同时对未撤销负向检查若误用已撤销 capability 会判 RejectUnexpected（不假 PASS）。
        cap.revoke();
        assert_eq!(
            evaluate_capability_attempt(
                "revoked",
                &mut cap,
                &token,
                ep1,
                ep1,
                ep2,
                now,
                Ok(owner2),
                true,
            ),
            CapabilityAttemptVerdict::RejectExpected
        );
        assert_eq!(
            evaluate_capability_attempt(
                "revoked",
                &mut cap,
                &token,
                ep1,
                ep1,
                ep2,
                now,
                Ok(owner1),
                true,
            ),
            CapabilityAttemptVerdict::RejectExpected
        );
        for attempt in ["replay", "wrongtoken", "route"] {
            let local = if attempt == "route" { ep2 } else { ep1 };
            let presented = if attempt == "wrongtoken" {
                wrong_token
            } else {
                token.as_str()
            };
            assert_eq!(
                evaluate_capability_attempt(
                    attempt,
                    &mut cap,
                    presented,
                    local,
                    ep1,
                    ep2,
                    now,
                    Ok(owner2),
                    true,
                ),
                CapabilityAttemptVerdict::RejectUnexpected,
                "提前撤销不得让 {attempt} 负向验证伪报通过"
            );
        }
    }
}
