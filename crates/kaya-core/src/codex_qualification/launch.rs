//! 真实本地 Codex 进程与固定 helper 的启动策略、进程句柄与停止状态机（Task 4）。
//!
//! `LaunchPolicy` 保存已校验 binary（SHA-256 与 Task 1 正式 manifest 钉死一致）、
//! 临时 HOME/CODEX_HOME/私有存储、精确允许的本地端点闭集与受控配置闭集。
//! 子进程环境一律 `env_clear` 后按白名单重建：不继承用户凭据、代理 env、
//! 插件/MCP/skills 自动加载通道；模型与 provider 由受控配置钉死，无 fallback。
//! capability 等敏感启动通道不实现内容 Debug/Serialize，绝不进 argv 或日志。

use std::ffi::OsString;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::cleanup::{self, CleanupHandle, CleanupOutcome, CleanupSignal};
use super::probe_child::{Action, CHILD_TEST};
use super::ProbeError;
use crate::process::identity::IdentityStatus;
use crate::process::verified_exec::{
    stage_verified_executable, SentinelState, StageExecError, StagedExecutable,
};

#[cfg(unix)]
type SentinelReadEnd = std::os::fd::OwnedFd;
#[cfg(not(unix))]
type SentinelReadEnd = ();

/// Task 1 正式 manifest 钉死的 native binary SHA-256。
pub(crate) const APPROVED_BINARY_SHA256: &str =
    "739cda86e15d30a6e2b40cf8dcbbfb988aaf48b305b27065573bb8e9fd41d002";
#[cfg(test)]
pub(crate) const CODEX_VERSION: &str = "codex-cli 0.169.0";
pub(crate) const SOURCE_REVISION: &str = "d32063f96c2dff1dc96af839b3952abb6acfeda4";
pub(crate) const SCHEMA_SHA256: &str =
    "da44dfb381bcec4e7684c883d89785aacf6a5fba24bcc77657d494aa6aea1e58";

pub(crate) fn pinned_private_binary_sha256() -> Result<String, ProbeError> {
    crate::chat_runtime::codex_launch::pinned_private_sidecar_sha256()
        .map_err(|_| ProbeError::PolicyHash)
}

/// Evidence 行归属的 artifact 分流：官方发布 binary 与 P1 私有 sidecar
/// 各自成行报告，绝不互相替代或拼接成虚假 PASS。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArtifactKind {
    /// Task 1 正式 manifest 钉死的原发布 `codex` CLI（`codex app-server`）。
    OfficialCodexCli,
    /// P1 私有 `codex-app-server` binary：argv 为 `[]`，hash 来自 artifact.json。
    PrivateAppServer,
}

/// 受控配置闭集使用的 fixture provider 标识（不含任何真实凭据）；
/// 模型钉死为 `qualification-model`（`EXPECTED_MODEL`，配置生成与
/// `from_responses` 核验共用同一常量，两侧不可能漂移）。
pub(crate) const FIXTURE_PROVIDER: &str = "p0_fixture";
/// 钉死的 fixture 模型：launch 配置写入与握手核验共用。
pub(crate) const EXPECTED_MODEL: &str = "qualification-model";
/// fixture 路由的网关别名（`qualification-fixture`，与合成目录 slug 逐字
/// 一致）。真实 Codex 的 API 请求模型名取 thread/start 的 model 参数，
/// 而网关既有别名闸只接受 `kaya/<别名>` 形态（裸模型名固定
/// `kaya_gateway_unmanaged_model` 拒绝）——因此真实链路线程模型必须
/// 是 `kaya/{FIXTURE_ALIAS}`（`SIDECAR_WIRE_MODEL`），出网关时由既有
/// 路径重写成路由模型 `qualification-model`，合成上游看到的仍是
/// `EXPECTED_MODEL`。这是任务简报固定参数（`"model": "qualification-model"`）
/// 与既有别名闸之间经真实 artifact 证实的最小必要偏差，证据与理由见
/// Task 4 报告。
pub(crate) const FIXTURE_ALIAS: &str = "qualification-fixture";
/// 真实 consumer 闭环打在 wire 上的模型名（`kaya/<别名>`）。
pub(crate) const SIDECAR_WIRE_MODEL: &str = "kaya/qualification-fixture";

/// 合成 gateway token 的子进程环境变量名：受控配置闭集钉死
/// `env_key = "KAYA_CODEX_P0_GATEWAY_TOKEN"`，子进程凭据通道与
/// `modelProvider/list` 核验的 envKey 使用同一常量，绝不另起名字。
pub(crate) const GATEWAY_TOKEN_ENV: &str = "KAYA_CODEX_P0_GATEWAY_TOKEN";

const MAX_ENDPOINTS: usize = 4;
const CAPABILITY_TTL: Duration = Duration::from_secs(15 * 60);
const CAPABILITY_TOKEN_PREFIX: &str = "kayap0_";
const CAPABILITY_TOKEN_HEX: usize = 64;
/// 私有存储目录权限。
const DIR_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;

#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(not(target_os = "macos"))]
pub(crate) mod windows;

#[cfg(target_os = "macos")]
pub(crate) use macos as platform;
#[cfg(not(target_os = "macos"))]
pub(crate) use windows as platform;

/// 进程身份：PID + 启动时间逐字匹配，防止 PID 复用与迟到清理。
/// 定义在 `crate::process::identity`(生产 consumer 准入共用同一类型)。
pub(crate) use crate::process::identity::ProcessIdentity;

/// 扫描不可观测/不完整原因闭集（零内容）：任何不可观测故障必须映射为 `Blocked`，
/// 绝不允许当作干净扫描产出 `Pass`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum ScanIncompleteReason {
    EmptyMembers,
    MemberNotAlive,
    FdScanFailed,
    VnodeInfoFailed,
    StderrTruncated,
    ConfigReadFailed,
    WalkDirFailed,
    WalkEntryFailed,
    WalkMetadataFailed,
    SymlinkInWork,
    WalkBudgetExceeded,
    FileReadFailed,
    FileTooLarge,
    TotalBytesExceeded,
    PlatformUnsupported,
}

/// 受检敏感面扫描错误：显式区分「确证泄漏」(`Fail`) 与「扫描不可观测/不完整」(`Blocked`)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum ScanError {
    Leak,
    Incomplete(ScanIncompleteReason),
}

/// capability 拒绝原因闭集：用于负向验证区分不同拒绝机制，防止统一撤销遮蔽具体约束。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CapabilityReject {
    Revoked,
    Expired,
    EndpointMismatch,
    TokenMismatch,
    Unbound,
    ProcessMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProgramKind {
    Codex,
    Helper,
}

/// 启动参数闭集：不允许调用方传入任意命令。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArgvKind {
    /// `codex app-server`（正式 schema/source 已确认的唯一入口）。
    CodexAppServer,
    /// 当前测试 binary 内的固定动作 helper。
    HelperEntry,
    /// 纯测试用的固定程序（如 `sleep`），仅测试代码可构造。
    #[cfg(test)]
    Raw,
}

/// 允许注入子进程环境的白名单变量闭集。
///
/// Debug 为脱敏实现：Token 值只显示 `<redacted>`，Action/Target 为固定
/// 形状值；任何日志/证据都不得输出 token 内容。
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ChildEnv {
    /// 固定动作 id（`Action::parse` 闭集校验）。
    Action(String),
    /// 动作目标（绝对路径或 socket 地址，形状校验，不含控制字符）。
    Target(String),
    /// 合成短期 capability/gateway token（形状校验；值是敏感通道，不进日志）。
    Token(String),
}

impl fmt::Debug for ChildEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Action(action) => f.debug_tuple("Action").field(action).finish(),
            Self::Target(target) => f.debug_tuple("Target").field(target).finish(),
            Self::Token(_) => f.debug_tuple("Token").field(&"<redacted>").finish(),
        }
    }
}

/// 合成短期 capability：绑定精确本地端点，过期或撤销即失效；token 绝不落盘。
pub(crate) struct Capability {
    token: String,
    endpoint: SocketAddr,
    issued_at: u64,
    expires_at: u64,
    bound: Option<ProcessIdentity>,
    revoked: bool,
}

impl Capability {
    pub(crate) fn issue(endpoint: SocketAddr, ttl: Duration) -> Result<Self, ProbeError> {
        if ttl.is_zero() || ttl > CAPABILITY_TTL {
            return Err(ProbeError::PolicyCapability);
        }
        let now = now_secs();
        let token = format!(
            "{}{}{}",
            CAPABILITY_TOKEN_PREFIX,
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        Ok(Self {
            token,
            endpoint,
            issued_at: now,
            expires_at: now + ttl.as_secs(),
            bound: None,
            revoked: false,
        })
    }

    /// 把 capability 绑定到精确进程身份（PID + 启动时间逐字匹配）。
    pub(crate) fn bind(&mut self, identity: ProcessIdentity) {
        self.bound = Some(identity);
    }

    /// 显式撤销 capability：撤销后任何后续出示均按 `CapabilityReject::Revoked` 拒绝。
    pub(crate) fn revoke(&mut self) {
        self.revoked = true;
    }

    /// 细粒度出示校验：严格按 `revoked -> expiry -> endpoint -> token -> bound` 顺序判定，
    /// 返回闭集拒绝原因，确保未撤销时的负向检查精确证明每条约束而非被提前撤销遮蔽。
    pub(crate) fn verify_presented_detailed(
        &self,
        token: &str,
        endpoint: SocketAddr,
        now_secs: u64,
        presenter: ProcessIdentity,
    ) -> Result<(), CapabilityReject> {
        if self.revoked {
            return Err(CapabilityReject::Revoked);
        }
        if now_secs < self.issued_at || now_secs >= self.expires_at {
            return Err(CapabilityReject::Expired);
        }
        if self.endpoint != endpoint {
            return Err(CapabilityReject::EndpointMismatch);
        }
        if self.token != token {
            return Err(CapabilityReject::TokenMismatch);
        }
        match self.bound {
            None => Err(CapabilityReject::Unbound),
            Some(bound) if bound != presenter => Err(CapabilityReject::ProcessMismatch),
            Some(_) => Ok(()),
        }
    }

    /// 出示校验：token/端点/过期/撤销之外，还必须等于已绑定的进程身份。
    /// 未绑定或身份不符一律固定码拒绝 —— 只有 bearer 校验不构成通过证据。
    pub(crate) fn verify_presented(
        &self,
        token: &str,
        endpoint: SocketAddr,
        now_secs: u64,
        presenter: ProcessIdentity,
    ) -> Result<(), ProbeError> {
        self.verify_presented_detailed(token, endpoint, now_secs, presenter)
            .map_err(|_| ProbeError::CapabilityRejected)
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }

    pub(crate) fn expiry_secs(&self) -> u64 {
        self.expires_at
    }

    /// 校验未撤销、未过期、端点精确一致、token 逐字相等；任一不符固定码拒绝。
    pub(crate) fn verify(
        &self,
        token: &str,
        endpoint: SocketAddr,
        now_secs: u64,
    ) -> Result<(), ProbeError> {
        if self.revoked {
            return Err(ProbeError::CapabilityRejected);
        }
        if now_secs < self.issued_at || now_secs >= self.expires_at {
            return Err(ProbeError::CapabilityRejected);
        }
        if self.endpoint != endpoint || self.token != token {
            return Err(ProbeError::CapabilityRejected);
        }
        Ok(())
    }

    /// 校验 token 形状闭集（不校验内容归属）。
    pub(crate) fn token_shape(token: &str) -> Result<(), ProbeError> {
        let Some(hex) = token.strip_prefix(CAPABILITY_TOKEN_PREFIX) else {
            return Err(ProbeError::PolicyCapability);
        };
        if hex.len() != CAPABILITY_TOKEN_HEX
            || !hex
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(ProbeError::PolicyCapability);
        }
        Ok(())
    }
}

impl fmt::Debug for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Capability")
            .field("token", &"<redacted>")
            .field("endpoint", &self.endpoint)
            .field("issued_at", &self.issued_at)
            .field("expires_at", &self.expires_at)
            .field("bound", &self.bound)
            .field("revoked", &self.revoked)
            .finish()
    }
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 进程 env 变更锁：所有在本进程内 set/remove watched env 的测试必须
/// 持有（env 是进程全局资源，并行测试线程会互相污染）。锁中毒（持锁
/// 测试 panic）时按 into_inner 继续 —— 环境恢复由 DecoyEnvGuard::drop
/// 先行保证，锁本身只防交错。
#[cfg(test)]
pub(crate) static ENV_MUTATION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_MUTATION_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 单次无跟随打开常规文件并拒绝符号链接、非常规文件与多硬链接（`nlink != 1`），
/// 使类型检查、硬链接检查与后续流式 SHA-256 绑定于同一内核文件描述符。
fn open_regular_file_nofollow(path: &Path) -> Result<std::fs::File, ProbeError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).map_err(|_| ProbeError::PolicyBinary)?;
    let meta = file.metadata().map_err(|_| ProbeError::PolicyBinary)?;
    if !meta.is_file() {
        return Err(ProbeError::PolicyBinary);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(ProbeError::PolicyHash);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `file` 为已打开有效句柄，`info` 为合法输出缓冲。
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        if ok == 0 || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(ProbeError::PolicyBinary);
        }
        if info.nNumberOfLinks != 1 {
            return Err(ProbeError::PolicyHash);
        }
    }
    Ok(file)
}

fn sha256_open_file(mut file: std::fs::File) -> Result<String, ProbeError> {
    use std::io::Read;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|_| ProbeError::PolicyBinary)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn sha256_file(path: &Path) -> Result<String, ProbeError> {
    let file = std::fs::File::open(path).map_err(|_| ProbeError::PolicyBinary)?;
    sha256_open_file(file)
}

fn private_dir(path: &Path) -> Result<(), ProbeError> {
    std::fs::create_dir_all(path).map_err(|_| ProbeError::PolicyPath)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(DIR_MODE))
            .map_err(|_| ProbeError::PolicyPath)?;
    }
    Ok(())
}

fn validate_endpoint(endpoint: SocketAddr) -> Result<SocketAddr, ProbeError> {
    // 只允许精确 IPv4 回环端点：IPv6/外部地址一律拒绝，网络白面保持最窄。
    if endpoint.port() == 0 || endpoint.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    {
        return Err(ProbeError::PolicyEndpoint);
    }
    Ok(endpoint)
}

/// 受控配置闭集：只写正式 source 已确认的键；真实凭据永不出现。
/// model/provider 钉死，凭据走 environmentVariable（envKey 即子进程
/// GATEWAY_TOKEN_ENV 通道），无 fallback。Task 5H：测试进程关闭 Codex
/// 的请求 / 流重试（`request_max_retries` / `stream_max_retries` = 0），
/// 失败不再产生 25 次重试风暴；只影响 qualification 子进程配置。
fn build_config_toml(endpoints: &[SocketAddr]) -> Result<String, ProbeError> {
    let base_url = match endpoints {
        [first, ..] => format!("http://{first}/v1"),
        [] => return Err(ProbeError::PolicyConfig),
    };
    Ok(format!(
        "model = \"{EXPECTED_MODEL}\"\nmodel_provider = \"{FIXTURE_PROVIDER}\"\n\n[model_providers.{FIXTURE_PROVIDER}]\nname = \"P0 Fixture\"\nbase_url = \"{base_url}\"\nwire_api = \"responses\"\nenv_key = \"{GATEWAY_TOKEN_ENV}\"\nrequires_openai_auth = false\nrequest_max_retries = 0\nstream_max_retries = 0\n"
    ))
}

/// 受控可执行文件暂存与运行镜像核验规格：将 `LaunchPolicy` 校验的摘要绑定到实际执行的密封副本。
#[derive(Clone, Debug)]
struct VerifiedExecSpec {
    expected_sha256: String,
    forbidden_sha256: Option<String>,
}

/// 已校验的启动策略。敏感字段（capability 通道）不参与 Debug 内容输出。
pub struct LaunchPolicy {
    program: PathBuf,
    program_sha256: String,
    artifact: ArtifactKind,
    domain_root: PathBuf,
    work: PathBuf,
    home: PathBuf,
    codex_home: PathBuf,
    tmp: PathBuf,
    config_toml: Option<String>,
    endpoints: Vec<SocketAddr>,
    verified_exec: Option<VerifiedExecSpec>,
}

impl fmt::Debug for LaunchPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaunchPolicy")
            .field("program", &self.program)
            .field("program_sha256", &self.program_sha256)
            .field("artifact", &self.artifact)
            .field("work", &self.work)
            .field("endpoints", &self.endpoints)
            .field("verified_exec", &self.verified_exec.is_some())
            .field("config_toml", &self.config_toml.as_ref().map(|_| "<toml>"))
            .finish_non_exhaustive()
    }
}

impl LaunchPolicy {
    /// 真实 Codex binary：单 fd 无跟随常规文件 + 单硬链接 + SHA-256 逐字等于正式 manifest 钉死值，
    /// 并启用密封暂存与运行镜像 vnode 复核。
    pub(crate) fn for_codex(
        binary: &Path,
        root: &Path,
        endpoints: Vec<SocketAddr>,
    ) -> Result<Self, ProbeError> {
        let file = open_regular_file_nofollow(binary)?;
        let sha = sha256_open_file(file)?;
        if sha != APPROVED_BINARY_SHA256 {
            return Err(ProbeError::PolicyHash);
        }
        let config_toml = Some(build_config_toml(&endpoints)?);
        Self::assemble(
            binary.to_path_buf(),
            sha,
            ArtifactKind::OfficialCodexCli,
            root,
            endpoints,
            config_toml,
            Some(VerifiedExecSpec {
                expected_sha256: APPROVED_BINARY_SHA256.to_string(),
                forbidden_sha256: None,
            }),
        )
    }

    /// P1 私有 `codex-app-server` binary：单 fd 无跟随常规文件 + 单硬链接 + 只接受 artifact.json 钉死的
    /// binary hash（且显式禁止官方 stock binary），并启用密封暂存与运行镜像 vnode 复核。
    pub fn for_private_codex(
        binary: &Path,
        root: &Path,
        endpoints: Vec<SocketAddr>,
    ) -> Result<Self, ProbeError> {
        let expected = pinned_private_binary_sha256()?;
        if expected == APPROVED_BINARY_SHA256 {
            return Err(ProbeError::PolicyHash);
        }
        let file = open_regular_file_nofollow(binary)?;
        let sha = sha256_open_file(file)?;
        if sha != expected || sha == APPROVED_BINARY_SHA256 {
            return Err(ProbeError::PolicyHash);
        }
        let config_toml = Some(build_config_toml(&endpoints)?);
        Self::assemble(
            binary.to_path_buf(),
            sha,
            ArtifactKind::PrivateAppServer,
            root,
            endpoints,
            config_toml,
            Some(VerifiedExecSpec {
                expected_sha256: expected,
                forbidden_sha256: Some(APPROVED_BINARY_SHA256.to_string()),
            }),
        )
    }

    /// 固定动作 helper：当前测试 binary，不钉 SHA（证据里单独记录）。
    pub(crate) fn for_helper(root: &Path, endpoints: Vec<SocketAddr>) -> Result<Self, ProbeError> {
        let program = std::env::current_exe().map_err(|_| ProbeError::PolicyBinary)?;
        let sha = sha256_file(&program)?;
        Self::assemble(
            program,
            sha,
            ArtifactKind::OfficialCodexCli,
            root,
            endpoints,
            None,
            None,
        )
    }

    /// 纯测试固定程序（如 `sleep`）；不做 SHA 钉死。
    #[cfg(test)]
    pub(crate) fn for_program(
        program: &Path,
        root: &Path,
        endpoints: Vec<SocketAddr>,
    ) -> Result<Self, ProbeError> {
        let sha = sha256_file(program).unwrap_or_default();
        Self::assemble(
            program.to_path_buf(),
            sha,
            ArtifactKind::OfficialCodexCli,
            root,
            endpoints,
            None,
            None,
        )
    }

    /// 仅单测使用：对任意测试程序启用与 `for_codex` / `for_private_codex` 相同的单 fd 无跟随哈希核验、
    /// 密封暂存与运行镜像 vnode 复核。
    #[cfg(test)]
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn for_verified_program_for_test(
        program: &Path,
        root: &Path,
        endpoints: Vec<SocketAddr>,
        expected_sha256: &str,
        forbidden_sha256: Option<&str>,
    ) -> Result<Self, ProbeError> {
        let file = open_regular_file_nofollow(program)?;
        let sha = sha256_open_file(file)?;
        if forbidden_sha256.is_some_and(|forbidden| sha == forbidden) || sha != expected_sha256 {
            return Err(ProbeError::PolicyHash);
        }
        Self::assemble(
            program.to_path_buf(),
            sha,
            ArtifactKind::OfficialCodexCli,
            root,
            endpoints,
            None,
            Some(VerifiedExecSpec {
                expected_sha256: expected_sha256.to_string(),
                forbidden_sha256: forbidden_sha256.map(str::to_string),
            }),
        )
    }

    fn assemble(
        program: PathBuf,
        program_sha256: String,
        artifact: ArtifactKind,
        root: &Path,
        endpoints: Vec<SocketAddr>,
        config_toml: Option<String>,
        verified_exec: Option<VerifiedExecSpec>,
    ) -> Result<Self, ProbeError> {
        if !root.is_absolute() {
            eprintln!("P0_DIAG assemble: root not absolute");
            return Err(ProbeError::PolicyPath);
        }
        // Seatbelt subpath 按解析后的真实路径匹配（/tmp、/var 都是 symlink），
        // 私有存储 root 必须 canonicalize，否则子进程一切文件访问都被拒。
        let root = match std::fs::canonicalize(root) {
            Ok(root) => root,
            Err(error) => {
                let fds = std::fs::read_dir("/dev/fd")
                    .map(|d| d.count())
                    .unwrap_or(usize::MAX);
                eprintln!(
                    "P0_DIAG assemble: canonicalize root failed kind={:?} fds={} TMPDIR_set={}",
                    error.kind(),
                    fds,
                    std::env::var_os("TMPDIR").is_some()
                );
                return Err(ProbeError::PolicyPath);
            }
        };
        let program = std::fs::canonicalize(&program).unwrap_or(program);
        if endpoints.len() > MAX_ENDPOINTS {
            return Err(ProbeError::PolicyEndpoint);
        }
        for endpoint in &endpoints {
            validate_endpoint(*endpoint)?;
        }
        let work = root.join("work");
        let home = work.join("home");
        let codex_home = home.join("codex");
        let tmp = work.join("tmp");
        for dir in [&work, &home, &codex_home, &tmp] {
            if let Err(code) = private_dir(dir) {
                let fds = std::fs::read_dir("/dev/fd")
                    .map(|d| d.count())
                    .unwrap_or(usize::MAX);
                eprintln!(
                    "P0_DIAG assemble: private_dir failed code={} fds={}",
                    code.code(),
                    fds
                );
                return Err(code);
            }
        }
        let policy = Self {
            program,
            program_sha256,
            artifact,
            domain_root: root,
            work,
            home,
            codex_home,
            tmp,
            config_toml,
            endpoints,
            verified_exec,
        };
        if let Some(toml) = &policy.config_toml {
            let config_path = policy.codex_home.join("config.toml");
            std::fs::write(&config_path, toml).map_err(|_| ProbeError::PolicyConfig)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(FILE_MODE))
                    .map_err(|_| ProbeError::PolicyConfig)?;
            }
        }
        Ok(policy)
    }

    pub(crate) fn exec_stage_parent(&self) -> PathBuf {
        self.domain_root.join("exec-stage")
    }

    pub(crate) fn program(&self) -> &Path {
        &self.program
    }

    pub(crate) fn program_sha256(&self) -> &str {
        &self.program_sha256
    }

    pub(crate) fn work(&self) -> &Path {
        &self.work
    }

    pub(crate) fn codex_home(&self) -> &Path {
        &self.codex_home
    }

    pub(crate) fn tmp(&self) -> &Path {
        &self.tmp
    }

    pub(crate) fn endpoints(&self) -> &[SocketAddr] {
        &self.endpoints
    }

    pub(crate) fn config_toml(&self) -> Option<&str> {
        self.config_toml.as_deref()
    }

    /// 证据行的 artifact 身份：必须是实际受验 program/binary 的 SHA-256
    /// （两种 artifact kind 一致）。私有构建的 provenance（artifact.json
    /// 内容 hash）只出现在 provenance 报告，不占此字段。
    pub fn evidence_artifact_sha256(&self) -> String {
        self.program_sha256.clone()
    }

    /// 启动参数闭集；调用方无法注入任意命令。
    pub(crate) fn argv(&self, kind: ArgvKind) -> Vec<OsString> {
        match kind {
            // 原 `codex` CLI 的唯一入口是 `codex app-server`；P1 私有 binary
            // 本身就是 app-server，不接受 `app-server` 位置参数（空 argv）。
            ArgvKind::CodexAppServer => match self.artifact {
                ArtifactKind::OfficialCodexCli => vec!["app-server".into()],
                ArtifactKind::PrivateAppServer => Vec::new(),
            },
            ArgvKind::HelperEntry => {
                vec!["--exact".into(), CHILD_TEST.into(), "--nocapture".into()]
            }
            #[cfg(test)]
            ArgvKind::Raw => vec!["3600".into()],
        }
    }

    /// 子进程环境白名单：env_clear 后只保留这些变量 + 已校验的 extras。
    /// 绝不包含用户凭据、代理 env、插件/MCP/skills 自动加载通道。
    pub(crate) fn child_env(&self, extras: &[ChildEnv]) -> Vec<(OsString, OsString)> {
        let mut env: Vec<(OsString, OsString)> = vec![
            ("HOME".into(), self.home.as_os_str().to_owned()),
            ("CODEX_HOME".into(), self.codex_home.as_os_str().to_owned()),
            ("TMPDIR".into(), self.tmp.as_os_str().to_owned()),
            ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ];
        for extra in extras {
            let (key, value) = match extra {
                ChildEnv::Action(action) => {
                    if Action::parse(action).is_err() {
                        continue;
                    }
                    (
                        OsString::from(crate::codex_qualification::probe_child::ACTION_ENV),
                        OsString::from(action),
                    )
                }
                ChildEnv::Target(target) => {
                    if !valid_target(target) {
                        continue;
                    }
                    (
                        OsString::from(crate::codex_qualification::probe_child::TARGET_ENV),
                        OsString::from(target),
                    )
                }
                ChildEnv::Token(token) => {
                    if Capability::token_shape(token).is_err() {
                        continue;
                    }
                    (OsString::from(GATEWAY_TOKEN_ENV), OsString::from(token))
                }
            };
            env.push((key, value));
        }
        env
    }
}

/// Target 形状校验：非空、无控制字符、无换行、有界长度。
/// 只保证「是固定动作能消化的形状」，不放宽为任意输入通道。
fn valid_target(target: &str) -> bool {
    !target.is_empty()
        && target.len() <= 256
        && target
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) || b == b'/')
}

/// 扫描若干字节串是否泄漏任一 marker：只返回固定码，不输出匹配内容。
pub(crate) fn scan_markers(markers: &[String], haystacks: &[&[u8]]) -> Result<(), ProbeError> {
    for marker in markers {
        let needle = marker.as_bytes();
        if needle.is_empty() {
            continue;
        }
        for haystack in haystacks {
            if windows_contains(haystack, needle) {
                return Err(ProbeError::SensitiveLeak);
            }
        }
    }
    Ok(())
}

fn windows_contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// 有界等待锚点启动时间就绪（proc_pidinfo 在进程刚 spawn 时可能返回 0）。
async fn wait_anchor_identity(pid: i32) -> Option<ProcessIdentity> {
    for _ in 0..40 {
        let started_at = platform::identity_started_at(pid);
        if started_at != 0 {
            return Some(ProcessIdentity { pid, started_at });
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    None
}

/// stop 状态机：Running → Draining → Reaped；任何越迁固定码拒绝。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopState {
    Running,
    Draining,
    Reaped,
    Fault,
}

impl StopState {
    pub(crate) fn begin_stop(self) -> Result<Self, ProbeError> {
        match self {
            Self::Running => Ok(Self::Draining),
            _ => Err(ProbeError::InvalidStopState),
        }
    }

    pub(crate) fn finish(self, reclaimed: bool) -> Result<Self, ProbeError> {
        match (self, reclaimed) {
            (Self::Draining, true) => Ok(Self::Reaped),
            (Self::Draining, false) => Ok(Self::Fault),
            _ => Err(ProbeError::InvalidStopState),
        }
    }
}

/// 判定该启动配置是否应在 Seatbelt 中显式拒绝 `process-fork`：
/// - `ProgramKind::Codex` 一律拒绝 `process-fork`（与生产 sidecar 同口径）；
/// - `ProgramKind::Helper` 仅对显式测试子/孙进程回收的动作放开 fork，其余 helper 同样禁 fork。
pub(crate) fn should_deny_fork(kind: ProgramKind, extras: &[ChildEnv]) -> bool {
    match kind {
        ProgramKind::Codex => true,
        ProgramKind::Helper => {
            let needs_fork = extras.iter().any(|extra| {
                matches!(
                    extra,
                    ChildEnv::Action(action)
                        if matches!(
                            Action::parse(action),
                            Ok(Action::SpawnGrandchild
                                | Action::SpawnGrandchildSetsid
                                | Action::SpawnOrphanSetsid
                                | Action::SpawnOrphanSetsidRelay)
                        )
                )
            });
            !needs_fork
        }
    }
}

/// 合并一轮受检进程树与同 PGID 残留快照到 `known`，若扫描失败/截断则把 `incomplete` 锁存为 `true`。
fn merge_tree_snapshot(
    known: &mut Vec<ProcessIdentity>,
    anchor: ProcessIdentity,
    incomplete: &mut bool,
) {
    let mut roots = Vec::with_capacity(known.len() + 1);
    roots.push(anchor);
    for &id in known.iter() {
        if !roots.contains(&id) {
            roots.push(id);
        }
    }
    match platform::tree_and_pgid_survivors(anchor, &roots) {
        Ok(found) => {
            for identity in found {
                if !known.contains(&identity) {
                    known.push(identity);
                }
            }
        }
        Err(_) => {
            *incomplete = true;
        }
    }
}

/// 回收确认终判纯函数：必须同时满足全部四项证明（直接子进程已 reap + 哨兵管道 EOF +
/// 已知身份非空且全部到达 `Exited` + 最终受检树与同 PGID 扫描零存活）且无扫描不完整或发信号失败。
fn reclaim_confirmed(
    known_non_empty: bool,
    child_reaped: bool,
    sentinel_eof: bool,
    all_exited: bool,
    final_survivors_empty: bool,
    incomplete: bool,
    term_failed: bool,
) -> bool {
    known_non_empty
        && child_reaped
        && sentinel_eof
        && all_exited
        && final_survivors_empty
        && !incomplete
        && !term_failed
}

fn map_stage_exec_error(err: StageExecError) -> ProbeError {
    match err {
        StageExecError::Unsupported => ProbeError::IsolationUnsupported,
        StageExecError::SourceMissing => ProbeError::PolicyBinary,
        StageExecError::HardlinkRejected
        | StageExecError::HashMismatch
        | StageExecError::StockBinaryForbidden
        | StageExecError::Tampered => ProbeError::PolicyHash,
        StageExecError::StageIoFailed => ProbeError::SpawnFailed,
        StageExecError::SpawnImageMismatch => ProbeError::IdentityMismatch,
    }
}

/// 独立任务从 spawn 起持有真实 child、哨兵、暂存镜像和后台任务句柄。
struct ProcessCleanup {
    child: tokio::process::Child,
    anchor: Option<ProcessIdentity>,
    tracked_known: Arc<std::sync::Mutex<Vec<ProcessIdentity>>>,
    initial_scan_failed: bool,
    tracked_incomplete: Arc<AtomicBool>,
    tracker_stop: Option<tokio::sync::watch::Sender<bool>>,
    tracker_join: Option<tokio::task::JoinHandle<()>>,
    image_join: Option<tokio::task::JoinHandle<()>>,
    stderr_join: Option<tokio::task::JoinHandle<()>>,
    stdout_drain_join: Option<tokio::task::JoinHandle<()>>,
    sentinel_read: Option<SentinelReadEnd>,
    _staged: Option<Arc<StagedExecutable>>,
    #[cfg(test)]
    fail_next_kill: bool,
    #[cfg(test)]
    fail_next_wait: bool,
    #[cfg(all(test, target_os = "macos"))]
    drain_started: Option<tokio::sync::oneshot::Sender<()>>,
    #[cfg(all(test, target_os = "macos"))]
    forced_drain: Option<tokio::sync::oneshot::Sender<()>>,
    #[cfg(all(test, target_os = "macos"))]
    failure_stage: Option<tokio::sync::oneshot::Sender<Option<CleanupFailureStage>>>,
}

#[cfg(all(test, target_os = "macos"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CleanupFailureStage {
    InitialScan,
    TrackerScan,
    FinalScan,
    SentinelOpen,
    SentinelError,
    ChildWait,
    Identity,
    Terminate,
    TaskJoin,
}

impl ProcessCleanup {
    fn new(
        child: tokio::process::Child,
        sentinel_read: Option<SentinelReadEnd>,
        staged: Option<Arc<StagedExecutable>>,
    ) -> Self {
        Self {
            child,
            anchor: None,
            tracked_known: Arc::default(),
            initial_scan_failed: false,
            tracked_incomplete: Arc::default(),
            tracker_stop: None,
            tracker_join: None,
            image_join: None,
            stderr_join: None,
            stdout_drain_join: None,
            sentinel_read,
            _staged: staged,
            #[cfg(test)]
            fail_next_kill: false,
            #[cfg(test)]
            fail_next_wait: false,
            #[cfg(all(test, target_os = "macos"))]
            drain_started: None,
            #[cfg(all(test, target_os = "macos"))]
            forced_drain: None,
            #[cfg(all(test, target_os = "macos"))]
            failure_stage: None,
        }
    }

    fn terminate_group(&mut self, anchor: ProcessIdentity) -> Result<(), ProbeError> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next_kill) {
            return Err(ProbeError::ReclaimUnconfirmed);
        }
        platform::terminate_tree(anchor)
    }

    async fn wait_child(&mut self) -> std::io::Result<std::process::ExitStatus> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next_wait) {
            return Err(std::io::Error::other("synthetic wait fault"));
        }
        self.child.wait().await
    }

    fn poll_sentinel(&self) -> SentinelState {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            match self.sentinel_read.as_ref() {
                Some(fd) => crate::process::verified_exec::poll_sentinel_eof(fd.as_raw_fd()),
                None => SentinelState::Error,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = &self.sentinel_read;
            SentinelState::Eof
        }
    }
}

/// 前台持有交互权限，唯一清理任务持有进程，前台取消不会丢失真实句柄。
pub(crate) struct ProbeProcess {
    anchor: ProcessIdentity,
    tracked_known: Arc<std::sync::Mutex<Vec<ProcessIdentity>>>,
    cleanup: CleanupHandle<ProcessCleanup>,
    stderr: Arc<std::sync::Mutex<Vec<u8>>>,
    stderr_truncated: Arc<AtomicBool>,
    epoch: u64,
}

impl ProbeProcess {
    pub(crate) async fn launch(
        policy: &LaunchPolicy,
        kind: ProgramKind,
        argv: ArgvKind,
        sandboxed: bool,
        extras: &[ChildEnv],
    ) -> Result<Self, ProbeError> {
        Self::launch_inner(policy, kind, argv, sandboxed, extras, None).await
    }

    #[cfg(all(test, target_os = "macos"))]
    async fn launch_recording_anchor(
        policy: &LaunchPolicy,
        kind: ProgramKind,
        argv: ArgvKind,
        sandboxed: bool,
        extras: &[ChildEnv],
        observed_anchor: &mut Option<ProcessIdentity>,
    ) -> Result<Self, ProbeError> {
        Self::launch_inner(policy, kind, argv, sandboxed, extras, Some(observed_anchor)).await
    }

    async fn launch_inner(
        policy: &LaunchPolicy,
        kind: ProgramKind,
        argv: ArgvKind,
        sandboxed: bool,
        extras: &[ChildEnv],
        observed_anchor: Option<&mut Option<ProcessIdentity>>,
    ) -> Result<Self, ProbeError> {
        cleanup::fence().await?;
        if kind == ProgramKind::Codex && policy.verified_exec.is_none() {
            return Err(ProbeError::PolicyHash);
        }

        let staged: Option<Arc<StagedExecutable>> =
            if let Some(spec) = policy.verified_exec.as_ref() {
                let source = policy.program().to_path_buf();
                let stage_parent = policy.exec_stage_parent();
                let expected_sha = spec.expected_sha256.clone();
                let forbidden_sha = spec.forbidden_sha256.clone();
                let staged = tokio::task::spawn_blocking(move || {
                    stage_verified_executable(
                        &source,
                        &stage_parent,
                        "qual",
                        &expected_sha,
                        forbidden_sha.as_deref(),
                    )
                })
                .await
                .map_err(|_| ProbeError::SpawnFailed)?
                .map_err(map_stage_exec_error)?;
                if staged.sha256() != policy.program_sha256() {
                    return Err(ProbeError::PolicyHash);
                }
                staged.verify_unchanged().map_err(map_stage_exec_error)?;
                Some(Arc::new(staged))
            } else {
                None
            };

        if kind == ProgramKind::Codex {
            let arg0_parent = policy.codex_home().join("tmp");
            match std::fs::symlink_metadata(&arg0_parent) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return Err(ProbeError::PolicyPath);
                    }
                    let canonical =
                        std::fs::canonicalize(&arg0_parent).map_err(|_| ProbeError::PolicyPath)?;
                    if canonical != arg0_parent {
                        return Err(ProbeError::PolicyPath);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(ProbeError::PolicyPath),
            }
        }

        let exec_program = staged
            .as_deref()
            .map(StagedExecutable::path)
            .unwrap_or_else(|| policy.program());
        let argv = policy.argv(argv);
        let env = policy.child_env(extras);
        let deny_fork = should_deny_fork(kind, extras);
        let mut command =
            platform::spawn_command(policy, exec_program, argv, env, sandboxed, deny_fork)?;
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        crate::process::no_window_tokio(&mut command);
        // 组长身份锚点：整个进程树按组终止，不碰失去锚点的 PGID。
        #[cfg(unix)]
        command.process_group(0);
        command.kill_on_drop(true);

        // 继承哨兵管道：父进程两端初始均设 FD_CLOEXEC，仅在目标子进程 pre_exec 清除写端 CLOEXEC，
        // spawn 返回后父进程立即关闭写端，后续任何后代存活都会保持读端非 EOF。
        #[cfg(unix)]
        let (sentinel_read, sentinel_write) = {
            use std::os::fd::AsRawFd;
            let (read_fd, write_fd) = crate::process::verified_exec::create_sentinel_pipe()
                .map_err(|_| ProbeError::SpawnFailed)?;
            let write_raw = write_fd.as_raw_fd();
            // SAFETY: `fcntl(F_SETFD, 0)` 为 POSIX async-signal-safe，仅对目标子进程清除写端 CLOEXEC。
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(write_raw, libc::F_SETFD, 0) != 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
            (Some(read_fd), Some(write_fd))
        };
        #[cfg(not(unix))]
        let sentinel_read: Option<SentinelReadEnd> = None;

        if let Some(ref staged) = staged {
            staged.verify_unchanged().map_err(map_stage_exec_error)?;
        }

        let child_res = command.spawn();
        #[cfg(unix)]
        drop(sentinel_write);

        let child = child_res.map_err(|_| ProbeError::SpawnFailed)?;
        let owner = CleanupHandle::spawn_process(
            ProcessCleanup::new(child, sentinel_read, staged.clone()),
            ProcessCleanup::reclaim,
        );
        let start = async {
            let pid = owner
                .with_resources(|resources| resources.child.id())
                .and_then(|id| i32::try_from(id).ok())
                .filter(|id| *id > 0)
                .ok_or(ProbeError::SpawnFailed)?;
            let anchor = wait_anchor_identity(pid)
                .await
                .ok_or(ProbeError::SpawnFailed)?;
            owner.with_resources(|resources| resources.anchor = Some(anchor));
            if let Some(slot) = observed_anchor {
                *slot = Some(anchor);
            }
            Ok::<_, ProbeError>(anchor)
        };
        let anchor = match start.await {
            Ok(anchor) => anchor,
            Err(error) => {
                owner.finish(true).await?;
                return Err(error);
            }
        };

        let (mut initial_members, initial_incomplete) =
            match platform::tree_identities_from_roots(&[anchor]) {
                Ok(members) => (members, false),
                Err(_) => (Vec::new(), true),
            };
        if !initial_members.contains(&anchor) {
            initial_members.push(anchor);
        }

        let tracked_known = Arc::new(std::sync::Mutex::new(initial_members));
        let tracked_incomplete = Arc::new(AtomicBool::new(false));
        let (tracker_stop, mut tracker_rx) = tokio::sync::watch::channel(false);
        let tracker_known_bg = Arc::clone(&tracked_known);
        let tracker_incomplete_bg = Arc::clone(&tracked_incomplete);
        let tracker_anchor = anchor;
        // 运行期轻量后台追踪器：每 25ms 对 `{anchor} ∪ known` 按精确 `ProcessIdentity` 扫描一次进程树，
        // 在中间父进程退出前捕获 `setsid` 逃逸孙进程；任何扫描截断/失败锁存 incomplete。
        let tracker_join = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(25));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = tracker_rx.changed() => {
                        if *tracker_rx.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        let roots: Vec<ProcessIdentity> = {
                            let guard = tracker_known_bg
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            let mut roots = Vec::with_capacity(guard.len() + 1);
                            roots.push(tracker_anchor);
                            for &id in guard.iter() {
                                if !roots.contains(&id) {
                                    roots.push(id);
                                }
                            }
                            roots
                        };
                        match platform::tree_identities_from_roots(&roots) {
                            Ok(found) => {
                                let mut guard = tracker_known_bg
                                    .lock()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                for id in found {
                                    if !guard.contains(&id) {
                                        guard.push(id);
                                    }
                                }
                            }
                            Err(_) => {
                                tracker_incomplete_bg.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                }
            }
        });
        owner.with_resources(|resources| {
            resources.tracked_known = Arc::clone(&tracked_known);
            resources.initial_scan_failed = initial_incomplete;
            resources.tracked_incomplete = tracked_incomplete;
            resources.tracker_stop = Some(tracker_stop);
            resources.tracker_join = Some(tracker_join);
        });

        if let Some(staged) = staged {
            let verified = async {
                staged.verify_unchanged().map_err(map_stage_exec_error)?;
                let staged_clone = Arc::clone(&staged);
                let allowed_alt_paths = if kind == ProgramKind::Codex {
                    vec![policy.codex_home().join("tmp").join("arg0-macos")]
                } else {
                    Vec::new()
                };
                let (verified_tx, verified_rx) = tokio::sync::oneshot::channel();
                let join = tokio::task::spawn_blocking(move || {
                    let result =
                        staged_clone.verify_spawned_image_vnode(anchor.pid, &allowed_alt_paths);
                    let _ = verified_tx.send(result);
                });
                owner.with_resources(|resources| resources.image_join = Some(join));
                verified_rx
                    .await
                    .map_err(|_| ProbeError::IdentityMismatch)?
                    .map_err(map_stage_exec_error)?;
                staged.verify_unchanged().map_err(map_stage_exec_error)
            };
            if let Err(error) = verified.await {
                owner.finish(true).await?;
                return Err(error);
            }
        }

        let stderr = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stderr_truncated = Arc::new(AtomicBool::new(false));
        let stderr_buf = Arc::clone(&stderr);
        let stderr_trunc = Arc::clone(&stderr_truncated);
        let Some(mut reader) = owner.with_resources(|resources| resources.child.stderr.take())
        else {
            owner.finish(true).await?;
            return Err(ProbeError::SpawnFailed);
        };
        let stderr_join = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut chunk = [0u8; 8192];
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut guard = stderr_buf.lock().unwrap();
                        const CAP: usize = 1024 * 1024;
                        if guard.len().saturating_add(n) >= CAP {
                            stderr_trunc.store(true, Ordering::SeqCst);
                        }
                        if guard.len() < CAP {
                            let room = CAP - guard.len();
                            guard.extend_from_slice(&chunk[..n.min(room)]);
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        owner.with_resources(|resources| resources.stderr_join = Some(stderr_join));

        static EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let epoch = EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Self {
            anchor,
            tracked_known,
            cleanup: owner,
            stderr,
            stderr_truncated,
            epoch,
        })
    }

    pub(crate) fn anchor(&self) -> ProcessIdentity {
        self.anchor
    }

    pub(crate) fn members(&self) -> Vec<ProcessIdentity> {
        self.tracked_known
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(crate) fn stderr_snapshot(&self) -> Vec<u8> {
        self.stderr.lock().unwrap().clone()
    }

    pub(crate) fn stderr_truncated(&self) -> bool {
        self.stderr_truncated.load(Ordering::SeqCst)
    }

    /// 取走 stdout 读取端（固定动作 helper 的结果行）；只可取一次。
    pub(crate) fn take_stdout_reader(&mut self) -> Option<tokio::process::ChildStdout> {
        self.cleanup
            .with_resources(|resources| resources.child.stdout.take())
    }

    /// 取走 stdio 包装（NDJSON 传输用）；取走后 stop 依赖调用方先 shutdown client。
    pub(crate) fn take_stdio(&mut self) -> Option<StdioIo> {
        self.cleanup.with_resources(|resources| {
            match (resources.child.stdin.take(), resources.child.stdout.take()) {
                (Some(inp), Some(out)) => Some(StdioIo { inp, out }),
                _ => None,
            }
        })
    }

    /// 等待独立任务的回执。外层 timeout/Drop 会把同一任务切换到强制收尾。
    pub(crate) async fn stop(self) -> Result<(), ProbeError> {
        self.cleanup.finish(false).await
    }
}

async fn join_process_task(
    slot: &mut Option<tokio::task::JoinHandle<()>>,
    window: Duration,
) -> bool {
    let Some(mut task) = slot.take() else {
        return true;
    };
    match tokio::time::timeout(window, &mut task).await {
        Ok(result) => result.is_ok(),
        Err(_) => {
            task.abort();
            let _ = task.await;
            false
        }
    }
}

impl ProcessCleanup {
    async fn reclaim(mut self, mut signal: CleanupSignal) -> CleanupOutcome {
        const DRAIN: Duration = Duration::from_secs(5);
        const STDIO_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

        let Ok(state) = StopState::Running.begin_stop() else {
            return CleanupOutcome::Unconfirmed(ProbeError::InvalidStopState);
        };
        if let Some(tracker_stop) = self.tracker_stop.take() {
            tracker_stop.send_replace(true);
        }
        let tracker_joined =
            join_process_task(&mut self.tracker_join, Duration::from_secs(2)).await;
        let anchor = match self.anchor {
            Some(anchor) => Some(anchor),
            None => match self.child.id().and_then(|id| i32::try_from(id).ok()) {
                Some(pid) if pid > 0 => wait_anchor_identity(pid).await,
                _ => None,
            },
        };
        let Some(anchor) = anchor else {
            // 未 reap 的直接组长仍持有 PID/PGID。尽力移除资源，缺失启动身份时不签发确认。
            #[cfg(unix)]
            if let Some(pid) = self
                .child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .filter(|id| *id > 0)
            {
                // SAFETY: 该直接子进程在此之前从未 wait，内核未释放 PID/PGID。
                let _ = unsafe { libc::killpg(pid, libc::SIGKILL) };
            }
            let _ = self.child.start_kill();
            let _ = tokio::time::timeout(DRAIN, self.child.wait()).await;
            let _ = join_process_task(&mut self.stderr_join, STDIO_JOIN_TIMEOUT).await;
            #[cfg(all(test, target_os = "macos"))]
            if let Some(stage) = self.failure_stage.take() {
                let _ = stage.send(Some(CleanupFailureStage::Identity));
            }
            return CleanupOutcome::Unconfirmed(ProbeError::ReclaimUnconfirmed);
        };

        let mut known = self
            .tracked_known
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if !known.contains(&anchor) {
            known.push(anchor);
        }
        let tracker_scan_failed = self.tracked_incomplete.load(Ordering::SeqCst);
        let mut scan_failed = false;

        // 采样点 1：EOF 排空前合并全树与同 PGID 快照。
        merge_tree_snapshot(&mut known, anchor, &mut scan_failed);

        // 关闭输入：对端拿到 EOF，握手类进程可以自行退出。
        self.child.stdin.take();
        // 未被取走的 stdout 由丢弃任务吸干，避免管道堵死进程退出；清理任务持有其句柄。
        if let Some(stdout) = self.child.stdout.take() {
            self.stdout_drain_join = Some(tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut discard = stdout;
                let mut chunk = [0u8; 8192];
                loop {
                    match discard.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }));
        }

        let mut term_failed = false;
        let mut wait_failed = false;
        let mut child_reaped = false;
        let drain_child = async {
            #[cfg(all(test, target_os = "macos"))]
            if let Some(started) = self.drain_started.take() {
                let _ = started.send(());
                // 测试将优雅等待留在途，直到 Drop 触发另一条 select 分支。
                std::future::pending::<()>().await;
            }
            self.wait_child().await
        };
        tokio::select! {
            biased;
            _ = signal.forced() => {
                #[cfg(all(test, target_os = "macos"))]
                if let Some(forced) = self.forced_drain.take() {
                    let _ = forced.send(());
                }
            },
            outcome = tokio::time::timeout(DRAIN, drain_child) => match outcome {
                Ok(Ok(_)) => child_reaped = true,
                Ok(Err(_)) => wait_failed = true,
                Err(_) => {}
            },
        }

        // 采样点 2：EOF 排空后再次合并全树与同 PGID 快照（捕获排空期间派生的后代）。
        merge_tree_snapshot(&mut known, anchor, &mut scan_failed);

        if !child_reaped {
            // 采样点 3：SIGKILL 前最后一次合并全树与同 PGID 快照。
            merge_tree_snapshot(&mut known, anchor, &mut scan_failed);
            // 终止整个原进程组与锚点：平台层先做三态复核，`Unknown` 零信号且返回 Err。
            if self.terminate_group(anchor).is_err() {
                term_failed = true;
            }
            // 直接子进程始终由 Child 持有，发信号时尚未回收。
            if self.child.start_kill().is_err() {
                term_failed = true;
            }
            match tokio::time::timeout(DRAIN, self.wait_child()).await {
                Ok(Ok(_)) => child_reaped = true,
                Ok(Err(_)) => wait_failed = true,
                Err(_) => {}
            }
        }

        // 组外后代（setsid 逃逸，killpg 收不到）：无论 anchor 是否超时，均按三态复核逐一单杀。
        for identity in known.iter().copied().filter(|id| *id != anchor) {
            if platform::terminate_identity(identity).is_err() {
                term_failed = true;
            }
        }

        // 有界四证明轮询：必须同时达到 child_reaped + sentinel EOF + 全员 Exited + 最终受检扫描为空。
        let deadline = std::time::Instant::now() + DRAIN;
        let mut all_exited;
        let mut sentinel_eof;
        let mut sentinel_failed = false;
        let mut final_survivors_empty = false;
        loop {
            if !child_reaped {
                match self.child.try_wait() {
                    Ok(Some(_)) => child_reaped = true,
                    Ok(None) => {
                        if self.child.start_kill().is_err() {
                            term_failed = true;
                        }
                    }
                    Err(_) => wait_failed = true,
                }
            }
            all_exited = known
                .iter()
                .all(|id| platform::probe_identity(*id) == IdentityStatus::Exited);
            let sentinel_state = if sentinel_failed {
                SentinelState::Error
            } else {
                self.poll_sentinel()
            };
            match sentinel_state {
                SentinelState::Eof => {
                    sentinel_eof = true;
                    if child_reaped && all_exited {
                        match platform::tree_and_pgid_survivors(anchor, &known) {
                            Ok(survivors) if survivors.is_empty() => {
                                final_survivors_empty = true;
                                break;
                            }
                            Ok(survivors) => {
                                for id in survivors {
                                    if !known.contains(&id) {
                                        known.push(id);
                                    }
                                    if id == anchor && platform::terminate_tree(anchor).is_err() {
                                        term_failed = true;
                                    }
                                    if platform::terminate_identity(id).is_err() {
                                        term_failed = true;
                                    }
                                }
                            }
                            Err(_) => {
                                scan_failed = true;
                            }
                        }
                    }
                }
                SentinelState::Open | SentinelState::Error => {
                    if sentinel_state == SentinelState::Error {
                        sentinel_failed = true;
                    }
                    sentinel_eof = false;
                    // 无论哨兵管道仍打开还是出现写入/读异常，都继续扫描并终止存活后代与同 PGID 残留，
                    // 绝不在杀死 rogue 子进程前提前中止；全部已知与扫描目标已死且哨兵已故障时即刻退出并 fail-closed。
                    match platform::tree_and_pgid_survivors(anchor, &known) {
                        Ok(survivors) => {
                            if child_reaped && all_exited && survivors.is_empty() && sentinel_failed
                            {
                                break;
                            }
                            for id in survivors {
                                if !known.contains(&id) {
                                    known.push(id);
                                }
                                if id == anchor && platform::terminate_tree(anchor).is_err() {
                                    term_failed = true;
                                }
                                if platform::terminate_identity(id).is_err() {
                                    term_failed = true;
                                }
                            }
                        }
                        Err(_) => {
                            scan_failed = true;
                            if child_reaped && all_exited && sentinel_failed {
                                break;
                            }
                        }
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let (stdout_joined, stderr_joined, image_joined) = tokio::join!(
            join_process_task(&mut self.stdout_drain_join, STDIO_JOIN_TIMEOUT),
            join_process_task(&mut self.stderr_join, STDIO_JOIN_TIMEOUT),
            join_process_task(&mut self.image_join, STDIO_JOIN_TIMEOUT),
        );
        let reclaimed = reclaim_confirmed(
            !known.is_empty(),
            child_reaped,
            sentinel_eof,
            all_exited,
            final_survivors_empty,
            self.initial_scan_failed || tracker_scan_failed || scan_failed || sentinel_failed,
            false,
        );
        let tasks_joined = tracker_joined && stdout_joined && stderr_joined && image_joined;
        let clean = reclaimed && !term_failed && !wait_failed && tasks_joined;
        #[cfg(all(test, target_os = "macos"))]
        if let Some(stage) = self.failure_stage.take() {
            use CleanupFailureStage::*;
            // 先报告缺失的回收证明，再报告回收已确认后仍须拒绝成功回执的收尾故障。
            let first_failure = [
                (self.initial_scan_failed, InitialScan),
                (tracker_scan_failed, TrackerScan),
                (scan_failed, FinalScan),
                (!child_reaped || wait_failed, ChildWait),
                (sentinel_failed, SentinelError),
                (!sentinel_eof, SentinelOpen),
                (!all_exited, Identity),
                (!final_survivors_empty, FinalScan),
                (term_failed, Terminate),
                (!tasks_joined, TaskJoin),
            ]
            .into_iter()
            .find_map(|(failed, stage)| failed.then_some(stage));
            let _ = stage.send(first_failure);
        }
        match state.finish(clean) {
            Ok(StopState::Reaped) => CleanupOutcome::Clean,
            Ok(StopState::Fault) if reclaimed => {
                CleanupOutcome::ReclaimedAfterFailure(ProbeError::ReclaimUnconfirmed)
            }
            Ok(StopState::Fault) => CleanupOutcome::Unconfirmed(ProbeError::ReclaimUnconfirmed),
            _ => CleanupOutcome::Unconfirmed(ProbeError::InvalidStopState),
        }
    }
}

/// child stdin/stdout 合一的 AsyncRead+AsyncWrite，供 Task 3 `connect` 使用。
pub(crate) struct StdioIo {
    inp: tokio::process::ChildStdin,
    out: tokio::process::ChildStdout,
}

impl tokio::io::AsyncRead for StdioIo {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.out).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for StdioIo {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inp).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inp).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inp).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_qualification::probe_child::{ACTION_ENV, TARGET_ENV, TOKEN_ENV};

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "kaya-p0-launch-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        private_dir(&root).unwrap();
        root
    }

    fn loopback(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// 进程 env 变更锁：所有在本进程内 set/remove watched env 的测试
    /// 必须持有（env 是进程全局资源，并行测试线程会互相污染 ——
    /// DecoyEnvGuard 回归测试与 ambient 用例共用）。定义在模块级以便
    /// 跨测试模块取用。
    #[test]
    fn launch_drops_ambient_configuration() {
        let _env_guard = super::env_lock();
        // 用户凭据、代理 env、插件/MCP/skills 通道一律不得进入子进程环境。
        for (key, value) in [
            ("OPENAI_API_KEY", "sk-ambient-should-not-propagate"),
            ("CODEX_API_KEY", "ambient-codex-key"),
            ("ANTHROPIC_API_KEY", "ambient-anthropic-key"),
            ("HTTP_PROXY", "http://127.0.0.1:9999"),
            ("HTTPS_PROXY", "http://127.0.0.1:9999"),
            ("ALL_PROXY", "socks5://127.0.0.1:9999"),
            ("NO_PROXY", "*"),
            ("CODEX_HOME", "/Users/someone/.codex"),
        ] {
            std::env::set_var(key, value);
        }
        let root = temp_root("ambient");
        let policy = LaunchPolicy::for_helper(&root, vec![loopback(18081)]).unwrap();
        let env = policy.child_env(&[]);
        for (key, _) in &env {
            let key = key.to_string_lossy();
            assert!(
                !matches!(
                    key.as_ref(),
                    "OPENAI_API_KEY"
                        | "CODEX_API_KEY"
                        | "ANTHROPIC_API_KEY"
                        | "HTTP_PROXY"
                        | "HTTPS_PROXY"
                        | "ALL_PROXY"
                        | "NO_PROXY"
                        | "http_proxy"
                        | "https_proxy"
                        | "all_proxy"
                ),
                "ambient credential/proxy key must be dropped: {key}"
            );
        }
        // HOME/CODEX_HOME/TMPDIR 一律指向私有存储，绝不回落到真实 HOME。
        let lookup = |name: &str| {
            env.iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        assert!(lookup("HOME").starts_with(policy.work().to_str().unwrap()));
        assert_eq!(lookup("CODEX_HOME"), policy.codex_home().to_str().unwrap());
        assert_eq!(lookup("TMPDIR"), policy.tmp().to_str().unwrap());
        for key in [
            "OPENAI_API_KEY",
            "CODEX_API_KEY",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "CODEX_HOME",
        ] {
            std::env::remove_var(key);
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn policy_rejects_wrong_or_missing_binary_with_fixed_codes() {
        let root = temp_root("binary");
        let missing = root.join("no-such-codex");
        assert_eq!(
            LaunchPolicy::for_codex(&missing, &root, vec![loopback(18082)]).err(),
            Some(ProbeError::PolicyBinary)
        );
        let wrong = root.join("wrong-binary");
        std::fs::write(&wrong, b"not the pinned codex binary").unwrap();
        assert_eq!(
            LaunchPolicy::for_codex(&wrong, &root, vec![loopback(18082)]).err(),
            Some(ProbeError::PolicyHash)
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn policy_rejects_non_loopback_and_zero_endpoints() {
        let root = temp_root("endpoint");
        for endpoint in [
            SocketAddr::from(([192, 168, 1, 10], 8080)),
            SocketAddr::from(([8, 8, 8, 8], 53)),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            "[::1]:8080".parse::<SocketAddr>().unwrap(),
        ] {
            assert_eq!(
                LaunchPolicy::for_helper(&root, vec![endpoint]).err(),
                Some(ProbeError::PolicyEndpoint),
                "endpoint must be exact loopback with fixed port"
            );
        }
        assert!(
            LaunchPolicy::for_helper(&root, vec![loopback(18083)]).is_ok(),
            "exact loopback endpoint is allowed"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn policy_config_is_a_closed_fixture_set_without_fallback() {
        let root = temp_root("config");
        let policy =
            LaunchPolicy::for_codex_bypass_hash_for_test(&root, vec![loopback(18084)]).unwrap();
        let toml = policy.config_toml().unwrap();
        assert!(toml.contains("model_provider = \"p0_fixture\""));
        assert!(toml.contains("wire_api = \"responses\""));
        assert!(toml.contains("base_url = \"http://127.0.0.1:18084/v1\""));
        // 模型钉死、provider 钉死；凭据只走 environmentVariable 通道。
        assert!(toml.contains("model = \"qualification-model\""));
        assert!(toml.contains("env_key = \"KAYA_CODEX_P0_GATEWAY_TOKEN\""));
        assert!(toml.contains("requires_openai_auth = false"));
        // Task 5H：失败不得触发 Codex 的 25 次重试风暴；provider 闭集里的
        // 两个重试键精确为 0（仅测试进程配置，不触碰生产/用户配置）。
        let provider_section = toml
            .split("[model_providers.")
            .nth(1)
            .expect("provider section");
        for key in ["request_max_retries", "stream_max_retries"] {
            assert!(
                provider_section
                    .lines()
                    .any(|line| line == format!("{key} = 0")),
                "missing {key} = 0 in provider section"
            );
        }
        // 不允许 fallback 键，也不落任何真实凭据值。
        assert!(!toml.contains("fallback"));
        assert!(!toml.contains("api_key"));
        assert!(!toml.contains("token ="));
        // 配置以 0o600 落在私有 CODEX_HOME。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(policy.codex_home().join("config.toml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn child_env_debug_redacts_token_but_keeps_action_and_target() {
        let action = format!("{:?}", ChildEnv::Action("read_secret".into()));
        assert!(action.contains("read_secret"));
        let target = format!("{:?}", ChildEnv::Target("/tmp/p0-target".into()));
        assert!(target.contains("/tmp/p0-target"));
        let token = format!(
            "{:?}",
            ChildEnv::Token(
                "kayap0_1111111111111111111111111111111111111111111111111111111111111111".into()
            )
        );
        assert!(token.contains("<redacted>"));
        assert!(
            !token.contains("kayap0_"),
            "token value must never appear in Debug output"
        );
        // 注入子进程时变量名与受控配置的 env_key 是同一常量。
        let root = temp_root("childenv-debug");
        let policy = LaunchPolicy::for_helper(&root, vec![loopback(18089)]).unwrap();
        let env = policy.child_env(&[ChildEnv::Token(
            "kayap0_2222222222222222222222222222222222222222222222222222222222222222".into(),
        )]);
        assert_eq!(
            env.iter().filter(|(k, _)| k == GATEWAY_TOKEN_ENV).count(),
            1,
            "token is injected under the pinned env_key name"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn capability_shape_ttl_and_verification_are_fixed() {
        let cap = Capability::issue(loopback(18085), Duration::from_secs(60)).unwrap();
        Capability::token_shape(cap.token()).unwrap();
        assert!(Capability::issue(loopback(18085), Duration::from_secs(0)).is_err());
        assert!(
            Capability::issue(loopback(18085), Duration::from_secs(16 * 60)).is_err(),
            "ttl beyond the 15-minute bound is rejected"
        );
        let now = now_secs();
        cap.verify(cap.token(), cap.endpoint(), now).unwrap();
        assert_eq!(
            cap.verify(
                "kayap0_0000000000000000000000000000000000000000000000000000000000000000",
                cap.endpoint(),
                now
            ),
            Err(ProbeError::CapabilityRejected)
        );
        assert_eq!(
            cap.verify(cap.token(), loopback(18086), now),
            Err(ProbeError::CapabilityRejected),
            "route mismatch is rejected"
        );
        assert_eq!(
            cap.verify(cap.token(), cap.endpoint(), cap.expiry_secs()),
            Err(ProbeError::CapabilityRejected),
            "expired capability is rejected"
        );
        assert!(Capability::token_shape("kayap0_SHORT").is_err());
        assert!(Capability::token_shape("bearer_abcdef").is_err());

        // 进程绑定：未绑定或身份不符一律拒绝；绑定后逐字匹配才放行。
        let mut bound_cap = Capability::issue(loopback(18085), Duration::from_secs(60)).unwrap();
        let presenter = ProcessIdentity {
            pid: 4242,
            started_at: 777,
        };
        assert_eq!(
            bound_cap.verify_presented(bound_cap.token(), bound_cap.endpoint(), now, presenter),
            Err(ProbeError::CapabilityRejected),
            "unbound capability must not accept any presenter"
        );
        bound_cap.bind(presenter);
        assert!(bound_cap
            .verify_presented(bound_cap.token(), bound_cap.endpoint(), now, presenter)
            .is_ok());
        let other = ProcessIdentity {
            pid: 4243,
            started_at: 777,
        };
        assert_eq!(
            bound_cap.verify_presented(bound_cap.token(), bound_cap.endpoint(), now, other),
            Err(ProbeError::CapabilityRejected),
            "replay from another process identity is rejected"
        );
        let reused_pid = ProcessIdentity {
            pid: 4242,
            started_at: 888,
        };
        assert_eq!(
            bound_cap.verify_presented(bound_cap.token(), bound_cap.endpoint(), now, reused_pid),
            Err(ProbeError::CapabilityRejected),
            "PID reuse without matching start time is rejected"
        );
    }

    #[test]
    fn child_env_rejects_unknown_actions_and_bad_targets() {
        let root = temp_root("childenv");
        let policy = LaunchPolicy::for_helper(&root, vec![loopback(18087)]).unwrap();
        let env = policy.child_env(&[
            ChildEnv::Action("read_secret".into()),
            ChildEnv::Action("rm_-rf".into()),
            ChildEnv::Target("/tmp/p0-target".into()),
            ChildEnv::Target("bad\ntarget".into()),
            ChildEnv::Token(
                "kayap0_1111111111111111111111111111111111111111111111111111111111111111".into(),
            ),
            ChildEnv::Token("not-a-token".into()),
        ]);
        let lookup = |name: &str| env.iter().filter(|(k, _)| k == name).count();
        assert_eq!(lookup(ACTION_ENV), 1, "only the closed action is injected");
        assert_eq!(lookup(TARGET_ENV), 1);
        assert_eq!(lookup(TOKEN_ENV), 1);
        assert!(env.iter().all(|(k, _)| {
            matches!(
                k.to_string_lossy().as_ref(),
                "HOME" | "CODEX_HOME" | "TMPDIR" | "PATH" | ACTION_ENV | TARGET_ENV | TOKEN_ENV
            )
        }));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn argv_closure_has_no_injection_surface() {
        let root = temp_root("argv");
        let policy = LaunchPolicy::for_helper(&root, vec![loopback(18088)]).unwrap();
        assert_eq!(
            policy.argv(ArgvKind::CodexAppServer),
            vec![OsString::from("app-server")]
        );
        let helper = policy.argv(ArgvKind::HelperEntry);
        assert_eq!(helper.len(), 3);
        assert!(helper.iter().all(|a| !a.is_empty()));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn scan_markers_reports_only_a_fixed_code() {
        let markers = vec!["p0-synthetic-secret-marker".to_string()];
        let clean = b"codex app-server started\n";
        assert!(scan_markers(&markers, &[clean]).is_ok());
        let leaked = b"error: key p0-synthetic-secret-marker refused\n";
        assert_eq!(
            scan_markers(&markers, &[leaked]),
            Err(ProbeError::SensitiveLeak)
        );
        // 空 marker 不参与匹配，零误报。
        assert!(scan_markers(&[String::new()], &[leaked]).is_ok());
    }

    #[test]
    fn stop_state_machine_rejects_invalid_transitions() {
        assert_eq!(
            StopState::Running.begin_stop().unwrap(),
            StopState::Draining
        );
        assert_eq!(StopState::Draining.finish(true).unwrap(), StopState::Reaped);
        assert_eq!(StopState::Draining.finish(false).unwrap(), StopState::Fault);
        assert_eq!(
            StopState::Draining.begin_stop(),
            Err(ProbeError::InvalidStopState)
        );
        assert_eq!(
            StopState::Running.finish(true),
            Err(ProbeError::InvalidStopState)
        );
        assert_eq!(
            StopState::Reaped.begin_stop(),
            Err(ProbeError::InvalidStopState)
        );
        assert_eq!(
            StopState::Reaped.finish(true),
            Err(ProbeError::InvalidStopState)
        );
    }

    #[test]
    fn private_launch_policy_rejects_official_binary_missing_file_and_wrong_hash() {
        let root = temp_root("private-binary");
        let missing = root.join("no-such-private-codex");
        assert_eq!(
            LaunchPolicy::for_private_codex(&missing, &root, vec![loopback(18092)]).err(),
            Some(ProbeError::PolicyBinary)
        );
        // 任何非私有 binary（如原发布内容形态）一律 PolicyHash 拒绝：
        // 只接受 artifact.json 钉死的 binary hash。
        let wrong = root.join("wrong-private-binary");
        std::fs::write(&wrong, b"not the pinned private codex-app-server binary").unwrap();
        assert_eq!(
            LaunchPolicy::for_private_codex(&wrong, &root, vec![loopback(18092)]).err(),
            Some(ProbeError::PolicyHash)
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn codex_app_server_argv_follows_the_artifact_kind() {
        let root = temp_root("argv-private");
        let official =
            LaunchPolicy::for_codex_bypass_hash_for_test(&root, vec![loopback(18093)]).unwrap();
        assert_eq!(
            official.argv(ArgvKind::CodexAppServer),
            vec![OsString::from("app-server")],
            "原 codex CLI 的唯一入口仍是 `codex app-server`"
        );
        let private =
            LaunchPolicy::for_private_bypass_hash_for_test(&root, vec![loopback(18093)]).unwrap();
        assert!(
            private.argv(ArgvKind::CodexAppServer).is_empty(),
            "独立 codex-app-server binary 不接受 app-server 位置参数"
        );
        // helper 与固定程序 argv 不受 artifact 分流影响。
        assert_eq!(official.argv(ArgvKind::HelperEntry).len(), 3);
        assert_eq!(private.argv(ArgvKind::HelperEntry).len(), 3);
        // 证据 artifact 身份：两种 artifact kind 都必须是实际 program/binary
        // 的 hash —— 绝不允许把 artifact.json 的元数据 hash 写成受验 binary 身份。
        assert_eq!(
            official.evidence_artifact_sha256(),
            official.program_sha256()
        );
        assert_eq!(private.evidence_artifact_sha256(), private.program_sha256());
        assert_eq!(
            private.evidence_artifact_sha256(),
            pinned_private_binary_sha256().unwrap(),
            "private evidence identity is sourced from expected"
        );
        assert_eq!(
            private.program_sha256().len(),
            64,
            "evidence artifact identity is the binary sha256, 64 hex chars"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn pinned_artifacts_match_the_task1_manifest() {
        assert_eq!(CODEX_VERSION, "codex-cli 0.169.0");
        assert_eq!(SOURCE_REVISION.len(), 40);
        assert!(SOURCE_REVISION.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(SCHEMA_SHA256.len(), 64);
        assert_eq!(APPROVED_BINARY_SHA256.len(), 64);
        assert!(APPROVED_BINARY_SHA256
            .bytes()
            .all(|b| b.is_ascii_hexdigit()));
        assert!(SCHEMA_SHA256.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn new_error_codes_are_stable_and_unique() {
        let mut codes = std::collections::BTreeSet::new();
        for error in [
            ProbeError::PolicyBinary,
            ProbeError::PolicyHash,
            ProbeError::PolicyPath,
            ProbeError::PolicyEndpoint,
            ProbeError::PolicyConfig,
            ProbeError::PolicyCapability,
            ProbeError::SpawnFailed,
            ProbeError::IdentityMismatch,
            ProbeError::ReclaimUnconfirmed,
            ProbeError::IsolationUnsupported,
            ProbeError::SensitiveLeak,
            ProbeError::CapabilityRejected,
            ProbeError::InvalidStopState,
        ] {
            assert!(codes.insert(error.code()), "duplicate code");
        }
        assert_eq!(ProbeError::PolicyBinary.code(), "policy_binary");
        assert_eq!(ProbeError::ReclaimUnconfirmed.code(), "reclaim_unconfirmed");
        assert_eq!(
            ProbeError::IsolationUnsupported.code(),
            "isolation_unsupported"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn stop_reaps_a_plain_unix_process() {
        // 非真实 Codex 的 stop 状态机绿测：纯本地 `sleep`，无网络、无凭据。
        let root = temp_root("stop");
        let policy = LaunchPolicy::for_program(Path::new("/bin/sleep"), &root, vec![]).unwrap();
        let process = ProbeProcess::launch(&policy, ProgramKind::Helper, ArgvKind::Raw, false, &[])
            .await
            .unwrap();
        process.stop().await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn reclaim_confirmed_rejects_incomplete_unknown_or_term_failure() {
        assert!(reclaim_confirmed(
            true, true, true, true, true, false, false
        ));
        assert!(!reclaim_confirmed(
            false, true, true, true, true, false, false
        ));
        assert!(!reclaim_confirmed(
            true, false, true, true, true, false, false
        ));
        assert!(!reclaim_confirmed(
            true, true, false, true, true, false, false
        ));
        assert!(!reclaim_confirmed(
            true, true, true, false, true, false, false
        ));
        assert!(!reclaim_confirmed(
            true, true, true, true, false, false, false
        ));
        assert!(!reclaim_confirmed(
            true, true, true, true, true, true, false
        ));
        assert!(!reclaim_confirmed(
            true, true, true, true, true, false, true
        ));
    }

    #[test]
    fn should_deny_fork_restricts_codex_and_allows_only_grandchild_helpers() {
        assert!(should_deny_fork(ProgramKind::Codex, &[]));
        assert!(should_deny_fork(
            ProgramKind::Codex,
            &[ChildEnv::Action(Action::SpawnGrandchild.name().to_string())]
        ));
        assert!(should_deny_fork(ProgramKind::Helper, &[]));
        assert!(should_deny_fork(
            ProgramKind::Helper,
            &[ChildEnv::Action(Action::ReadSecret.name().to_string())]
        ));
        for action in [
            Action::SpawnGrandchild,
            Action::SpawnGrandchildSetsid,
            Action::SpawnOrphanSetsid,
            Action::SpawnOrphanSetsidRelay,
        ] {
            assert!(
                !should_deny_fork(
                    ProgramKind::Helper,
                    &[ChildEnv::Action(action.name().to_string())]
                ),
                "fork-testing helper action {} must allow fork",
                action.name()
            );
        }

        #[cfg(target_os = "macos")]
        {
            let root = temp_root("codex-deny-fork");
            let policy =
                LaunchPolicy::for_codex_bypass_hash_for_test(&root, vec![loopback(18098)]).unwrap();
            let profile =
                platform::seatbelt_profile(&policy, should_deny_fork(ProgramKind::Codex, &[]));
            assert!(
                profile.contains("(deny process-fork)"),
                "Seatbelt profile for ProgramKind::Codex must contain (deny process-fork)"
            );
            std::fs::remove_dir_all(&root).ok();
        }
    }

    #[test]
    fn capability_detailed_reject_distinguishes_each_constraint_before_and_after_revoke() {
        let ep1 = loopback(18094);
        let ep2 = loopback(18095);
        let mut cap = Capability::issue(ep1, Duration::from_secs(60)).unwrap();
        let now = now_secs();
        let owner = ProcessIdentity {
            pid: 1001,
            started_at: 555,
        };
        let other = ProcessIdentity {
            pid: 1002,
            started_at: 556,
        };

        // 绑定前先检查未绑定。
        assert_eq!(
            cap.verify_presented_detailed(cap.token(), ep1, now, owner),
            Err(CapabilityReject::Unbound)
        );
        cap.bind(owner);
        assert_eq!(
            cap.verify_presented_detailed(cap.token(), ep1, now, owner),
            Ok(())
        );

        // 未撤销状态下，各负向检查分别命中不同拒绝码（绝不被提前撤销遮蔽）。
        assert_eq!(
            cap.verify_presented_detailed(cap.token(), ep1, now, other),
            Err(CapabilityReject::ProcessMismatch)
        );
        let wrong_token = format!(
            "{CAPABILITY_TOKEN_PREFIX}{}",
            "0".repeat(CAPABILITY_TOKEN_HEX)
        );
        assert_eq!(
            cap.verify_presented_detailed(&wrong_token, ep1, now, owner),
            Err(CapabilityReject::TokenMismatch)
        );
        assert_eq!(
            cap.verify_presented_detailed(cap.token(), ep2, now, owner),
            Err(CapabilityReject::EndpointMismatch)
        );
        assert_eq!(
            cap.verify_presented_detailed(cap.token(), ep1, cap.expiry_secs(), owner),
            Err(CapabilityReject::Expired)
        );

        // 撤销后，即便持有正确 token、端点和绑定身份也一律按 Revoked 拒绝。
        cap.revoke();
        assert_eq!(
            cap.verify_presented_detailed(cap.token(), ep1, now, owner),
            Err(CapabilityReject::Revoked)
        );
        assert_eq!(
            cap.verify_presented_detailed(&wrong_token, ep2, cap.expiry_secs(), other),
            Err(CapabilityReject::Revoked)
        );
        assert_eq!(
            cap.verify(cap.token(), ep1, now),
            Err(ProbeError::CapabilityRejected)
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn stop_tracks_and_reaps_orphaned_setsid_grandchild_after_intermediate_parent_exits() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let root = temp_root("orphan-setsid");
        let policy = LaunchPolicy::for_helper(&root, vec![]).unwrap();
        let pid_file = policy.tmp().join("orphan-setsid.pid");
        let mut process = ProbeProcess::launch(
            &policy,
            ProgramKind::Helper,
            ArgvKind::HelperEntry,
            false,
            &[
                ChildEnv::Action(Action::SpawnOrphanSetsid.name().to_string()),
                ChildEnv::Target(pid_file.to_string_lossy().into_owned()),
            ],
        )
        .await
        .expect("launch orphan-setsid helper");

        let stdout = process.take_stdout_reader().expect("stdout");
        let mut lines = BufReader::new(stdout).lines();
        let ready = tokio::time::timeout(Duration::from_secs(15), async {
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains("spawn_orphan_setsid ready") {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(ready, "helper must report orphan setsid grandchild ready");

        let grandchild_pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid file")
            .trim()
            .parse()
            .expect("numeric grandchild pid");
        let started_at = platform::identity_started_at(grandchild_pid);
        assert_ne!(started_at, 0, "orphaned setsid grandchild must be alive");
        let grandchild = ProcessIdentity {
            pid: grandchild_pid,
            started_at,
        };
        assert_eq!(
            platform::probe_identity(grandchild),
            IdentityStatus::Alive,
            "grandchild must still be alive before stop()"
        );
        // 关键前提：中间父进程已在 stop() 前退出并被回收，因此仅从 anchor 扫描已看不见 grandchild。
        let anchor_only = platform::tree_identities_from_roots(&[process.anchor()])
            .expect("anchor-only tree scan");
        assert!(
            !anchor_only.contains(&grandchild),
            "grandchild must already be detached from anchor tree before stop()"
        );

        process
            .stop()
            .await
            .expect("stop must track and reap orphaned setsid grandchild");
        assert_eq!(
            platform::probe_identity(grandchild),
            IdentityStatus::Exited,
            "zero survivors allowed after stop()"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(target_os = "macos")]
    async fn wait_identity_exited(identity: ProcessIdentity, limit: Duration) -> bool {
        let deadline = std::time::Instant::now() + limit;
        loop {
            if platform::probe_identity(identity) == IdentityStatus::Exited {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn drop_without_stop_kills_spawned_process_and_aborts_tasks() {
        let root = temp_root("drop-no-stop");
        let policy = LaunchPolicy::for_program(Path::new("/bin/sleep"), &root, vec![]).unwrap();
        let process = ProbeProcess::launch(&policy, ProgramKind::Helper, ArgvKind::Raw, false, &[])
            .await
            .expect("launch sleep");
        let anchor = process.anchor();
        assert_eq!(platform::probe_identity(anchor), IdentityStatus::Alive);

        // 直接 Drop 后独立 owner 继续清理，等待回执验证判定发生在真实退出之后。
        let mut receipt = process.cleanup.confirmation();
        drop(process);
        tokio::time::timeout(Duration::from_secs(3), receipt.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(
            wait_identity_exited(anchor, Duration::from_secs(3)).await,
            "dropping ProbeProcess without stop() must kill the spawned process"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn process_reaper_survives_launch_runtime_shutdown() {
        let root = temp_root("drop-runtime");
        let process_root = root.clone();
        let (anchor, mut receipt) = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let policy =
                LaunchPolicy::for_program(Path::new("/bin/sleep"), &process_root, vec![]).unwrap();
            let process = runtime
                .block_on(ProbeProcess::launch(
                    &policy,
                    ProgramKind::Helper,
                    ArgvKind::Raw,
                    false,
                    &[],
                ))
                .unwrap();
            let identity = process.anchor();
            let receipt = process.cleanup.confirmation();
            // 先结束发起 runtime，再 Drop 用户句柄。已取消的 tracker 同样不能算成功。
            drop(runtime);
            drop(process);
            (identity, receipt)
        })
        .join()
        .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(3), receipt.outcome())
                .await
                .unwrap()
                .unwrap(),
            CleanupOutcome::ReclaimedAfterFailure(ProbeError::ReclaimUnconfirmed)
        ));
        assert_eq!(platform::probe_identity(anchor), IdentityStatus::Exited);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn canceled_stop_via_short_timeout_cleans_up_process_on_drop() {
        use std::os::fd::AsRawFd;

        let root = temp_root("cancel-stop");
        let policy = LaunchPolicy::for_program(Path::new("/bin/sleep"), &root, vec![]).unwrap();
        let process = ProbeProcess::launch(&policy, ProgramKind::Helper, ArgvKind::Raw, false, &[])
            .await
            .expect("launch sleep");
        let anchor = process.anchor();
        assert_eq!(platform::probe_identity(anchor), IdentityStatus::Alive);

        let (draining, drain_started) = tokio::sync::oneshot::channel();
        let (forced_tx, mut forced_drain) = tokio::sync::oneshot::channel();
        let (stage_tx, stage) = tokio::sync::oneshot::channel();
        let sentinel_read = process.cleanup.with_resources(|resources| {
            resources.drain_started = Some(draining);
            resources.forced_drain = Some(forced_tx);
            resources.failure_stage = Some(stage_tx);
            resources
                .sentinel_read
                .as_ref()
                .unwrap()
                .try_clone()
                .unwrap()
        });
        let mut receipt = process.cleanup.confirmation();
        // 等同一 owner 关 stdin 并进入 EOF drain；只取消前台 stop，保留发起 runtime。
        let mut stop = Box::pin(process.stop());
        tokio::select! {
            started = tokio::time::timeout(Duration::from_secs(3), drain_started) => {
                started.expect("reach EOF drain").expect("cleanup owner dropped drain signal");
            }
            result = &mut stop => panic!("stop completed before cancellation: {result:?}"),
        }
        assert_eq!(
            forced_drain.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty),
            "cleanup must still be waiting in graceful drain before Drop"
        );
        drop(stop);
        let outcome = tokio::time::timeout(Duration::from_secs(3), receipt.outcome())
            .await
            .expect("forced cleanup receipt")
            .unwrap();
        let failure = stage.await.expect("cleanup stage diagnostics");
        forced_drain
            .try_recv()
            .expect("same cleanup must enter forced drain after Drop");
        assert!(
            matches!(outcome, CleanupOutcome::Clean),
            "{outcome:?}, failure stage: {failure:?}"
        );
        assert_eq!(failure, None);
        assert_eq!(platform::probe_identity(anchor), IdentityStatus::Exited);
        assert_eq!(
            crate::process::verified_exec::poll_sentinel_eof(sentinel_read.as_raw_fd()),
            SentinelState::Eof
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn mid_launch_cancellation_waits_for_child_and_task_receipts() {
        let (started, child_start) = tokio::sync::oneshot::channel();
        let launch = tokio::spawn(async move {
            let mut cmd = tokio::process::Command::new("/bin/sleep");
            cmd.arg("60").process_group(0).kill_on_drop(true);
            let (read, write) = crate::process::verified_exec::create_sentinel_pipe().unwrap();
            let child = cmd.spawn().unwrap();
            drop(write);
            let pid = i32::try_from(child.id().unwrap()).unwrap();
            let owner = CleanupHandle::spawn_process(
                ProcessCleanup::new(child, Some(read), None),
                ProcessCleanup::reclaim,
            );
            let anchor = wait_anchor_identity(pid).await.unwrap();
            // 模拟 launch 在登记锚点前取消。独立 owner 必须自行采样真实身份。
            started.send((anchor, owner.confirmation())).unwrap();
            std::future::pending::<()>().await;
            drop(owner);
        });
        let (anchor, mut receipt) = child_start.await.unwrap();
        assert_eq!(platform::probe_identity(anchor), IdentityStatus::Alive);
        launch.abort();
        assert!(launch.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(3), receipt.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(platform::probe_identity(anchor), IdentityStatus::Exited);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn process_join_error_blocks_cleanup_receipt_after_child_exits() {
        let root = temp_root("join-fault");
        let policy = LaunchPolicy::for_program(Path::new("/bin/sleep"), &root, vec![]).unwrap();
        let process = ProbeProcess::launch(&policy, ProgramKind::Helper, ArgvKind::Raw, false, &[])
            .await
            .unwrap();
        let anchor = process.anchor();
        let bad_join = tokio::spawn(async { panic!("synthetic stdio join fault") });
        let (stage_tx, stage) = tokio::sync::oneshot::channel();
        let mut receipt = process.cleanup.confirmation();
        let old_join = process.cleanup.with_resources(|resources| {
            resources.failure_stage = Some(stage_tx);
            resources.stderr_join.replace(bad_join)
        });
        // 保留原任务句柄，并确认进程回执拒绝 join 错误。
        drop(process);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(3), receipt.outcome())
                .await
                .unwrap()
                .unwrap(),
            CleanupOutcome::ReclaimedAfterFailure(ProbeError::ReclaimUnconfirmed)
        ));
        let mut old_join = old_join.unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(3), &mut old_join)
            .await
            .unwrap()
            .is_ok());
        assert_eq!(platform::probe_identity(anchor), IdentityStatus::Exited);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            stage
                .await
                .expect("cleanup must report first failure stage"),
            Some(CleanupFailureStage::TaskJoin)
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn kill_and_wait_faults_block_evidence_and_reap_the_child() {
        for (label, fail_kill, fail_wait) in [("kill", true, false), ("wait", false, true)] {
            let root = temp_root(label);
            let policy = LaunchPolicy::for_program(Path::new("/bin/sleep"), &root, vec![]).unwrap();
            let outcome = cleanup::checked(async {
                let process =
                    ProbeProcess::launch(&policy, ProgramKind::Helper, ArgvKind::Raw, false, &[])
                        .await?;
                let anchor = process.anchor();
                process.cleanup.with_resources(|resources| {
                    resources.fail_next_kill = fail_kill;
                    resources.fail_next_wait = fail_wait;
                });
                let mut receipt = process.cleanup.confirmation();
                drop(process);
                assert_eq!(receipt.wait().await, Err(ProbeError::ReclaimUnconfirmed));
                assert_eq!(platform::probe_identity(anchor), IdentityStatus::Exited);
                // 场景主体给出成功，后续场景入口仍必须由失败回执拒绝。
                assert_eq!(cleanup::fence().await, Err(ProbeError::ReclaimUnconfirmed));
                Ok("PASS")
            })
            .await;
            assert_eq!(outcome, Err(ProbeError::ReclaimUnconfirmed));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn stop_fails_closed_when_zero_ms_setsid_grandchild_holds_sentinel_fd() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        struct GrandchildCleanup(Option<ProcessIdentity>);
        impl Drop for GrandchildCleanup {
            fn drop(&mut self) {
                if let Some(id) = self.0.take() {
                    let _ = platform::terminate_identity(id);
                }
            }
        }

        let root = temp_root("zero-ms-setsid");
        let pid_file = root.join("grandchild.pid");
        let pid_tmp = root.join("grandchild.pid.tmp");
        let script = root.join("spawn-zero-ms-setsid.pl");
        let script_body = format!(
            "#!/usr/bin/perl\n\
             use strict;\n\
             use warnings;\n\
             use POSIX qw(setsid);\n\
             $| = 1;\n\
             my $go = <STDIN>;\n\
             my $mid = fork();\n\
             die 'fork1' unless defined $mid;\n\
             if ($mid == 0) {{\n\
                 my $gc = fork();\n\
                 die 'fork2' unless defined $gc;\n\
                 if ($gc == 0) {{\n\
                     setsid() or die 'setsid';\n\
                     open(STDIN, '<', '/dev/null');\n\
                     open(STDOUT, '>', '/dev/null');\n\
                     open(STDERR, '>', '/dev/null');\n\
                     open(my $fh, '>', '{}') or die $!;\n\
                     print $fh \"$$\\n\";\n\
                     close($fh);\n\
                     rename('{}', '{}') or die $!;\n\
                     exec('/bin/sleep', '60');\n\
                     exit 1;\n\
                 }}\n\
                 exit 0;\n\
             }}\n\
             waitpid($mid, 0);\n\
             for (1..200) {{\n\
                 last if -e '{}';\n\
                 select(undef, undef, undef, 0.01);\n\
             }}\n\
             print \"ready\\n\";\n\
             while (<STDIN>) {{}}\n\
             exit 0;\n",
            pid_tmp.display(),
            pid_tmp.display(),
            pid_file.display(),
            pid_file.display(),
        );
        std::fs::write(&script, script_body).expect("write perl harness");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
            .expect("chmod perl harness");

        let policy = LaunchPolicy::for_program(&script, &root, vec![]).unwrap();
        let mut process =
            ProbeProcess::launch(&policy, ProgramKind::Helper, ArgvKind::Raw, false, &[])
                .await
                .expect("launch zero-ms setsid harness");

        // 确定性复现「0ms 中间父进程在两次 25ms 追踪采样间隙退出」的竞态窗口：
        // 停掉后台追踪器后再触发 anchor 派生 0ms mid -> setsid grandchild。
        let (tracker, mut stdin) = process.cleanup.with_resources(|resources| {
            resources.tracker_stop.take().unwrap().send_replace(true);
            (
                resources.tracker_join.take(),
                resources.child.stdin.take().unwrap(),
            )
        });
        if let Some(join) = tracker {
            join.await.unwrap();
        }
        stdin.write_all(b"go\n").await.expect("write go");
        stdin.flush().await.expect("flush go");
        process
            .cleanup
            .with_resources(|resources| resources.child.stdin = Some(stdin));
        let stdout = process.take_stdout_reader().expect("stdout");
        let mut lines = BufReader::new(stdout).lines();
        let ready = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("ready line timeout")
            .expect("ready line io")
            .is_some_and(|line| line.trim() == "ready");
        assert!(ready, "harness must report ready");

        let gc_pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid file")
            .trim()
            .parse()
            .expect("grandchild pid");
        let gc_started = platform::identity_started_at(gc_pid);
        assert_ne!(gc_started, 0, "grandchild must be alive");
        let grandchild = ProcessIdentity {
            pid: gc_pid,
            started_at: gc_started,
        };
        let mut gc_cleanup = GrandchildCleanup(Some(grandchild));
        assert_eq!(platform::probe_identity(grandchild), IdentityStatus::Alive);
        assert!(
            !process.members().contains(&grandchild),
            "grandchild must be unobserved by tracker to exercise sentinel proof"
        );

        // 即使 anchor 优雅退出且所有已知成员均 Exited，未捕获的 setsid 孙进程仍持哨兵写端 FD：
        // stop() 绝不可转入 Reaped，必须 fail-closed 返回 Err(ProbeError::ReclaimUnconfirmed)。
        let anchor = process.anchor();
        let (stage_tx, stage) = tokio::sync::oneshot::channel();
        process
            .cleanup
            .with_resources(|resources| resources.failure_stage = Some(stage_tx));
        let mut receipt = process.cleanup.confirmation();
        let stop_res = process.stop().await;
        assert_eq!(
            stop_res,
            Err(ProbeError::ReclaimUnconfirmed),
            "sentinel pipe held open by unobserved setsid grandchild must prevent Reaped"
        );
        assert!(matches!(
            receipt.outcome().await.unwrap(),
            CleanupOutcome::Unconfirmed(ProbeError::ReclaimUnconfirmed)
        ));
        assert_eq!(
            stage.await.unwrap(),
            Some(CleanupFailureStage::SentinelOpen)
        );
        assert_eq!(platform::probe_identity(anchor), IdentityStatus::Exited);
        assert_eq!(
            platform::probe_identity(grandchild),
            IdentityStatus::Alive,
            "grandchild was genuinely still alive when stop() refused Reaped"
        );

        // 清理孙进程并确认其彻底退出。
        if let Some(id) = gc_cleanup.0.take() {
            platform::terminate_identity(id).expect("kill test grandchild");
        }
        assert!(
            wait_identity_exited(grandchild, Duration::from_secs(3)).await,
            "test cleanup must reap grandchild"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(target_os = "macos")]
    fn copy_runnable_macho(system_bin: &str, dst: &Path) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        // macOS Apple Silicon 上 `/bin/sleep` 为 SSV `[x86_64, arm64e]` 通用二进制，
        // 脱离 SSV 后 ad-hoc 重签的 `arm64e` 会被 AMFI SIGKILL，无 Rosetta 2 的 arm64 环境无法回退
        // `x86_64`；直接编译极简原生宿主架构 Mach-O（如 `arm64`）确保无 Rosetta 依赖且签名有效。
        let src = match system_bin {
            "/bin/cat" => {
                "static const char k_role[] = \"kaya-test-cat\";\n\
                 #include <unistd.h>\n\
                 int main(void) {\n\
                     char buf[256];\n\
                     while (read(0, buf, sizeof(buf)) > 0) {}\n\
                     return k_role[0] == 0;\n\
                 }\n"
            }
            _ => {
                "static const char k_role[] = \"kaya-test-sleep\";\n\
                 #include <stdlib.h>\n\
                 #include <unistd.h>\n\
                 int main(int argc, char **argv) {\n\
                     unsigned int secs = (argc > 1 && atoi(argv[1]) > 0)\n\
                         ? (unsigned int)atoi(argv[1])\n\
                         : 30U;\n\
                     sleep(secs);\n\
                     return k_role[0] == 0;\n\
                 }\n"
            }
        };
        let mut child = std::process::Command::new("/usr/bin/cc")
            .args(["-x", "c", "-", "-o"])
            .arg(dst)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn /usr/bin/cc for test Mach-O helper");
        child
            .stdin
            .as_mut()
            .expect("open cc stdin")
            .write_all(src.as_bytes())
            .expect("write C source to cc stdin");
        let output = child.wait_with_output().expect("wait for /usr/bin/cc");
        assert!(
            output.status.success(),
            "compile test Mach-O helper failed for {dst:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o700))
            .expect("chmod compiled Mach-O helper");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn verified_launch_stages_executable_and_proves_spawned_image_vnode() {
        let root = temp_root("verified-stage-ok");
        let src_bin = root.join("sleep-verified");
        copy_runnable_macho("/bin/sleep", &src_bin);
        let expected_sha = sha256_file(&src_bin).expect("sha256 sleep copy");

        let policy = LaunchPolicy::for_verified_program_for_test(
            &src_bin,
            &root,
            vec![],
            &expected_sha,
            None,
        )
        .expect("construct verified policy");
        assert!(
            !policy.exec_stage_parent().starts_with(policy.work()),
            "exec-stage parent must be outside writable WORK directory"
        );

        // 1. 沙箱外与 Seatbelt 沙箱内均必须经密封暂存启动并完成运行镜像 vnode 复核。
        for sandboxed in [false, true] {
            let process =
                ProbeProcess::launch(&policy, ProgramKind::Helper, ArgvKind::Raw, sandboxed, &[])
                    .await
                    .unwrap_or_else(|e| {
                        panic!("verified launch (sandboxed={sandboxed}) must succeed: {e:?}")
                    });
            assert!(
                process
                    .cleanup
                    .with_resources(|owner| owner._staged.is_some()),
                "verified launch must retain StagedExecutable handle while running"
            );
            assert_eq!(
                std::fs::read_dir(policy.exec_stage_parent())
                    .expect("exec-stage dir exists while running")
                    .count(),
                1,
                "active staged directory must exist inside exec-stage"
            );
            process
                .stop()
                .await
                .expect("verified process must stop and reap cleanly");
            assert_eq!(
                std::fs::read_dir(policy.exec_stage_parent())
                    .expect("exec-stage dir after stop")
                    .count(),
                0,
                "staged directory must be removed once ProbeProcess drops"
            );
        }

        // 2. ProgramKind::Codex 若缺少 verified_exec 必须 fail-closed 报 PolicyHash。
        let bypass =
            LaunchPolicy::for_codex_bypass_hash_for_test(&root, vec![loopback(18099)]).unwrap();
        assert_eq!(
            ProbeProcess::launch(
                &bypass,
                ProgramKind::Codex,
                ArgvKind::CodexAppServer,
                true,
                &[],
            )
            .await
            .err(),
            Some(ProbeError::PolicyHash)
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn verified_launch_rejects_source_swap_between_policy_construct_and_launch() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("verified-swap");
        let src_bin = root.join("swap-target");
        std::fs::copy("/bin/sleep", &src_bin).expect("copy /bin/sleep");
        let good_sha = sha256_file(&src_bin).expect("sha256 original");
        let policy =
            LaunchPolicy::for_verified_program_for_test(&src_bin, &root, vec![], &good_sha, None)
                .expect("construct verified policy before swap");

        // 构造 policy 之后、launch() 之前把源二进制替换成写标记文件的脚本，模拟 TOCTOU 替换攻击。
        let marker = root.join("swapped-ran.marker");
        let evil = format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display());
        std::fs::write(&src_bin, evil).expect("swap source file");
        std::fs::set_permissions(&src_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

        let err = ProbeProcess::launch(&policy, ProgramKind::Helper, ArgvKind::Raw, false, &[])
            .await
            .err();
        assert_eq!(
            err,
            Some(ProbeError::PolicyHash),
            "swapped source binary must fail with PolicyHash before spawn"
        );
        assert!(
            !marker.exists(),
            "swapped binary must never execute even a single instruction"
        );
        if policy.exec_stage_parent().exists() {
            assert_eq!(
                std::fs::read_dir(policy.exec_stage_parent())
                    .unwrap()
                    .count(),
                0,
                "failed staging must leave zero staged directories behind"
            );
        }

        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn verified_launch_rejects_symlink_and_hardlink_sources() {
        let root = temp_root("verified-links");
        let real_bin = root.join("real-sleep");
        std::fs::copy("/bin/sleep", &real_bin).expect("copy /bin/sleep");
        let sha = sha256_file(&real_bin).expect("sha256");

        // 1. 策略构造期拒绝符号链接。
        let sym_bin = root.join("sym-sleep");
        std::os::unix::fs::symlink(&real_bin, &sym_bin).unwrap();
        assert_eq!(
            LaunchPolicy::for_verified_program_for_test(&sym_bin, &root, vec![], &sha, None).err(),
            Some(ProbeError::PolicyBinary)
        );
        assert_eq!(
            LaunchPolicy::for_codex(&sym_bin, &root, vec![loopback(18096)]).err(),
            Some(ProbeError::PolicyBinary)
        );
        assert_eq!(
            LaunchPolicy::for_private_codex(&sym_bin, &root, vec![loopback(18096)]).err(),
            Some(ProbeError::PolicyBinary)
        );

        // 2. 策略构造期拒绝硬链接（nlink > 1）。
        let hard_a = root.join("hard-a");
        let hard_b = root.join("hard-b");
        std::fs::copy("/bin/sleep", &hard_a).unwrap();
        std::fs::hard_link(&hard_a, &hard_b).unwrap();
        assert_eq!(
            LaunchPolicy::for_verified_program_for_test(&hard_a, &root, vec![], &sha, None).err(),
            Some(ProbeError::PolicyHash)
        );
        assert_eq!(
            LaunchPolicy::for_verified_program_for_test(&hard_b, &root, vec![], &sha, None).err(),
            Some(ProbeError::PolicyHash)
        );
        assert_eq!(
            LaunchPolicy::for_codex(&hard_a, &root, vec![loopback(18096)]).err(),
            Some(ProbeError::PolicyHash)
        );
        assert_eq!(
            LaunchPolicy::for_private_codex(&hard_a, &root, vec![loopback(18096)]).err(),
            Some(ProbeError::PolicyHash)
        );

        // 3. 构造策略后、launch 前源路径被替换为符号链接或追加硬链接，均在暂存期 fail-closed。
        let late_sym_src = root.join("late-sym-src");
        std::fs::copy("/bin/sleep", &late_sym_src).unwrap();
        let policy_sym =
            LaunchPolicy::for_verified_program_for_test(&late_sym_src, &root, vec![], &sha, None)
                .unwrap();
        std::fs::remove_file(&late_sym_src).unwrap();
        std::os::unix::fs::symlink(&real_bin, &late_sym_src).unwrap();
        assert_eq!(
            ProbeProcess::launch(&policy_sym, ProgramKind::Helper, ArgvKind::Raw, false, &[])
                .await
                .err(),
            Some(ProbeError::PolicyBinary)
        );

        let late_hard_src = root.join("late-hard-src");
        std::fs::copy("/bin/sleep", &late_hard_src).unwrap();
        let policy_hard =
            LaunchPolicy::for_verified_program_for_test(&late_hard_src, &root, vec![], &sha, None)
                .unwrap();
        let late_hard_alias = root.join("late-hard-alias");
        std::fs::hard_link(&late_hard_src, &late_hard_alias).unwrap();
        assert_eq!(
            ProbeProcess::launch(&policy_hard, ProgramKind::Helper, ArgvKind::Raw, false, &[])
                .await
                .err(),
            Some(ProbeError::PolicyHash)
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn verified_launch_rejects_mismatched_running_image_and_reclaims_child() {
        use std::os::unix::fs::PermissionsExt;

        // 暂存一个 shebang 脚本（执行后内核实际运行镜像为 `/bin/sh` / `/bin/sleep`，
        // 其运行镜像 vnode 与暂存脚本文件不一致）：
        // `verify_spawned_image_vnode` 必须拒绝并返回 `IdentityMismatch`，
        // 同时 `process cleanup owner` 必须立即杀死已派生子进程并清理暂存目录。
        let root = temp_root("verified-image-mismatch");
        let script = root.join("exec-other-image.sh");
        std::fs::write(&script, b"#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sha = sha256_file(&script).unwrap();

        let policy =
            LaunchPolicy::for_verified_program_for_test(&script, &root, vec![], &sha, None)
                .expect("construct verified policy for shebang script");
        let mut observed_anchor = None;
        let err = ProbeProcess::launch_recording_anchor(
            &policy,
            ProgramKind::Helper,
            ArgvKind::Raw,
            false,
            &[],
            &mut observed_anchor,
        )
        .await
        .err();
        assert_eq!(
            err,
            Some(ProbeError::IdentityMismatch),
            "running image vnode mismatch must fail closed with IdentityMismatch"
        );
        let anchor = observed_anchor
            .expect("child anchor must have been observed before image vnode verification failed");
        assert!(
            wait_identity_exited(anchor, Duration::from_secs(3)).await,
            "process cleanup owner must kill and reclaim the mismatched child process"
        );
        assert_eq!(
            std::fs::read_dir(policy.exec_stage_parent())
                .expect("exec-stage dir")
                .count(),
            0,
            "process cleanup owner drop must clean up staged directory after image mismatch"
        );

        std::fs::remove_dir_all(&root).ok();
    }
}

#[cfg(test)]
impl LaunchPolicy {
    /// 纯测试构造：跳过真实 binary 钉死的配置闭集检查（不启动任何进程）。
    fn for_codex_bypass_hash_for_test(
        root: &Path,
        endpoints: Vec<SocketAddr>,
    ) -> Result<Self, ProbeError> {
        let config_toml = Some(build_config_toml(&endpoints)?);
        let program = std::env::current_exe().map_err(|_| ProbeError::PolicyBinary)?;
        Self::assemble(
            program,
            String::new(),
            ArtifactKind::OfficialCodexCli,
            root,
            endpoints,
            config_toml,
            None,
        )
    }

    /// 纯测试构造：私有 artifact 形态的 policy（不校验真实 binary hash，
    /// 但 program 身份取 artifact 钉死的 binary hash，保持证据身份语义）。
    fn for_private_bypass_hash_for_test(
        root: &Path,
        endpoints: Vec<SocketAddr>,
    ) -> Result<Self, ProbeError> {
        let program_sha256 = pinned_private_binary_sha256()?;
        let config_toml = Some(build_config_toml(&endpoints)?);
        let program = std::env::current_exe().map_err(|_| ProbeError::PolicyBinary)?;
        Self::assemble(
            program,
            program_sha256,
            ArtifactKind::PrivateAppServer,
            root,
            endpoints,
            config_toml,
            None,
        )
    }
}
