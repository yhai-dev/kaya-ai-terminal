//! 系统 Codex 与冻结 sidecar 的校验、隔离域启动策略和进程生命周期管理。
//!
//! 关键安全不变量：
//! - 系统入口核验运行时 PATH 选中的官方程序，冻结入口仅接受内嵌摘要，二者不互相回退。
//! - 同一配置的普通 Chat 在独占锁内共用持久 CODEX_HOME。临时会话使用隔离目录。
//! - 仅 `macos/aarch64` 允许真实启动，其余平台（含 Windows 与 `macos/x86_64`）
//!   一律 fail-closed 返回 `RuntimeError::PlatformUnsupported`；
//! - 隔离域目录（`work/`、`work/home/`、`work/home/codex/`、`work/tmp/`）在 Unix 下
//!   以 `0o700` 创建，`config.toml` 以 `0o600` 落盘且绝不含任何凭据或 token；
//! - 子进程环境 `env_clear` 后按白名单注入，持久工作区额外限制 Git 配置与协议。其中
//!   `KAYA_CODEX_GATEWAY_TOKEN` 启动前校验 `kayacp_` + 64 位小写 hex 形状；
//! - `Debug` 与错误码严格零内容（不输出 token、本机路径、`config.toml` 正文或 stderr）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use parking_lot::Mutex;
#[cfg(test)]
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

use crate::chat_runtime::codex_ecosystem_config::{
    build_native_shared_config, build_trusted_native_shared_config, is_protected_host_control_path,
    resolve_authorized_project_root, validate_endpoint_and_model, EcosystemMergeOptions,
};
use crate::chat_runtime::codex_native_guard::TrustIsolationTier;
use crate::chat_runtime::RuntimeError;
use crate::gateway::consumer_capability::validate_production_token;
use crate::process::identity::ProcessIdentity;
use crate::process::verified_exec::{
    sha256_reader, stage_verified_executable, stage_verified_executable_matching_source,
    SourceFileIdentity, StageExecError, StagedExecutable,
};

#[cfg(unix)]
pub(crate) type SentinelReadEnd = std::os::fd::OwnedFd;
#[cfg(not(unix))]
pub(crate) type SentinelReadEnd = ();

#[cfg(target_os = "macos")]
#[path = "codex_launch_macos.rs"]
pub(crate) mod codex_launch_macos;

#[cfg(any(test, not(target_os = "macos")))]
#[path = "codex_launch_unsupported.rs"]
pub(crate) mod codex_launch_unsupported;

#[cfg(target_os = "macos")]
use codex_launch_macos as platform;
#[cfg(not(target_os = "macos"))]
use codex_launch_unsupported as platform;

/// 进程树回收四阶段超时预算（供 sidecar 回收与桌面 `DesktopShellTool` 共享）。
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReclaimTimeouts {
    pub(crate) eof_drain: Duration,
    pub(crate) sigterm_grace: Duration,
    pub(crate) sigkill_reap: Duration,
    pub(crate) poll_interval: Duration,
}
impl ReclaimTimeouts {
    const fn ms(eof: u64, term: u64, kill: u64) -> Self {
        let m = Duration::from_millis;
        Self {
            eof_drain: m(eof),
            sigterm_grace: m(term),
            sigkill_reap: m(kill),
            poll_interval: m(25),
        }
    }
    pub(crate) const DEFAULT: Self = Self::ms(2_000, 2_000, 5_000);
    /// 桌面 `DesktopShellTool` 短超时回收预算（总计 ≤ 2.5s < 3s < `TOOL_SETTLE_TIMEOUT = 5s`）。
    #[allow(dead_code)]
    pub(crate) const DESKTOP_SHELL: Self = Self::ms(500, 500, 1_500);
}
#[cfg(target_os = "macos")]
#[allow(unused_imports)]
pub(crate) use codex_launch_macos::escape_sbpl_literal;
#[allow(unused_imports)]
pub(crate) use platform::{
    identity_started_at, kill_best_effort, reclaim_tree_with_timeouts, tree_identities_checked,
};

/// 生产 sidecar 注入本地网关短期 capability token 的环境变量名。
pub const PROD_GATEWAY_TOKEN_ENV: &str = "KAYA_CODEX_GATEWAY_TOKEN";
/// 生产 sidecar 受控 `config.toml` 钉死的 model_provider 标识。
pub const PROD_PROVIDER_ID: &str = "kaya_gateway";
/// 钉死的私有 sidecar 版本号。
pub const PINNED_SIDECAR_VERSION: &str = "codex-cli 0.169.0+kaya.p0.1";
/// 钉死的 Codex 0.169.0 协议 schema SHA-256。
pub const PINNED_SCHEMA_SHA256: &str =
    "da44dfb381bcec4e7684c883d89785aacf6a5fba24bcc77657d494aa6aea1e58";

/// 官方 stock `codex` CLI 的已知 SHA-256：防御性二次拦截，绝不允许放行。
const OFFICIAL_STOCK_CODEX_SHA256: &str =
    "739cda86e15d30a6e2b40cf8dcbbfb988aaf48b305b27065573bb8e9fd41d002";

const MAX_WIRE_MODEL_LEN: usize = 256;
const MAX_STDERR_BYTES: usize = 1024 * 1024;
const ANCHOR_POLL_ATTEMPTS: usize = 40;
const ANCHOR_POLL_INTERVAL: Duration = Duration::from_millis(25);
const STDERR_CHUNK_BYTES: usize = 8192;
const STDERR_SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_millis(200);
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;

/// 单调进程代次编号，供上层 transport / host 拒绝旧代次迟到事件。
static NEXT_SIDECAR_EPOCH: AtomicU64 = AtomicU64::new(1);

/// 仅用于隔离验证中显式提供的冻结样本。不随应用构建或分发。
pub fn pinned_private_sidecar_sha256() -> Result<String, RuntimeError> {
    #[cfg(any(test, feature = "qualification", feature = "isolated-test"))]
    return Ok("7207e8f19b88fa04a78b36e269d5b9c66e4359e54d0e0d2f38dac8977390aa7c".into());
    #[cfg(not(any(test, feature = "qualification", feature = "isolated-test")))]
    Err(RuntimeError::PlatformUnsupported)
}

fn is_lowercase_hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// 当前宿主机是否具备生产级 Codex sidecar OS 隔离能力（仅 `macos/aarch64`）。
pub fn platform_isolation_supported() -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
}

/// 沿用新终端的登录环境，优先运行时 PATH 并在未命中时回退到与 Agent 管理一致的扩展搜索路径，解析真实 Codex 文件。npm shim 本身不进入受控宿主。
pub fn resolve_system_codex() -> Result<PathBuf, RuntimeError> {
    use crate::agents::{catalog::load_catalog, detect};

    if !platform_isolation_supported() {
        return Err(RuntimeError::PlatformUnsupported);
    }
    let catalog = load_catalog();
    let entry = catalog
        .agents
        .iter()
        .find(|entry| entry.id == "codex")
        .ok_or(RuntimeError::SidecarMissing)?;
    let launcher = match detect::resolve_codex_launch_binary(entry) {
        detect::CodexBinaryResolution::Found(launcher) => launcher,
        detect::CodexBinaryResolution::Blocked => return Err(RuntimeError::CodexPathBlocked),
        detect::CodexBinaryResolution::Missing => return Err(RuntimeError::SidecarMissing),
    };
    resolve_codex_launcher(&launcher)
}

fn resolve_codex_launcher(launcher: &Path) -> Result<PathBuf, RuntimeError> {
    let launcher = std::fs::canonicalize(launcher).map_err(|_| RuntimeError::SidecarMissing)?;
    if let Some(native) = crate::agents::detect::codex_npm_native(&launcher) {
        if !crate::agents::detect::is_executable(&native) {
            return Err(RuntimeError::SidecarHashMismatch);
        }
        let resolved =
            std::fs::canonicalize(native).map_err(|_| RuntimeError::SidecarHashMismatch)?;
        if !crate::agents::detect::outside_chat_data(&resolved) {
            return Err(RuntimeError::CodexPathBlocked);
        }
        return Ok(resolved);
    }
    Ok(launcher)
}

/// 已选系统安装的文件身份，用于复用热进程和绑定冷启动校验。
#[derive(Clone, PartialEq, Eq)]
pub(super) struct SystemCodexProgram {
    path: PathBuf,
    pub(super) len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    device_inode: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

impl SystemCodexProgram {
    pub(super) fn resolve() -> Result<Self, RuntimeError> {
        let path = resolve_system_codex()?;
        let metadata =
            std::fs::symlink_metadata(&path).map_err(|_| RuntimeError::SidecarMissing)?;
        Self::from_metadata(path, &metadata)
    }

    fn from_metadata(path: PathBuf, metadata: &std::fs::Metadata) -> Result<Self, RuntimeError> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        if !metadata.is_file() {
            return Err(RuntimeError::SidecarMissing);
        }
        Ok(Self {
            path,
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            device_inode: (metadata.dev(), metadata.ino()),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    fn require_identity(&self, observed: Self) -> Result<(), RuntimeError> {
        (*self == observed)
            .then_some(())
            .ok_or(RuntimeError::LaunchFailed)
    }

    fn verify_identity(&self) -> Result<SourceFileIdentity, RuntimeError> {
        let file = open_regular_file_nofollow(&self.path)?;
        let metadata = file.metadata().map_err(|_| RuntimeError::SidecarMissing)?;
        self.require_identity(Self::from_metadata(self.path.clone(), &metadata)?)?;
        SourceFileIdentity::from_metadata(&metadata).ok_or(RuntimeError::SidecarMissing)
    }

    #[cfg(test)]
    fn verify_digest(&self) -> Result<String, RuntimeError> {
        let file = open_regular_file_nofollow(&self.path)?;
        let metadata = file.metadata().map_err(|_| RuntimeError::SidecarMissing)?;
        self.require_identity(Self::from_metadata(self.path.clone(), &metadata)?)?;
        sha256_open_file(file)
    }

    pub(super) fn confirm_installation(&self) -> Result<(), RuntimeError> {
        self.require_identity(Self::resolve()?)
    }

    #[cfg(test)]
    pub(super) fn synthetic_for_test(len: u64) -> Self {
        Self {
            path: PathBuf::from("/usr/local/bin/codex-synthetic"),
            len,
            modified: None,
            #[cfg(unix)]
            device_inode: (1, len),
            #[cfg(unix)]
            changed: (0, 0),
        }
    }
}

pub fn verify_system_codex(path: &Path) -> Result<(String, String), RuntimeError> {
    let (version, hash, _) = verify_system_codex_with_metadata(path)?;
    Ok((version, hash))
}

/// 摘要只绑定选中的安装与实际执行镜像。发行方身份由 Apple 的代码签名链验证。
pub fn verify_system_codex_with_metadata(
    path: &Path,
) -> Result<(String, String, std::fs::Metadata), RuntimeError> {
    if !platform_isolation_supported() {
        return Err(RuntimeError::PlatformUnsupported);
    }
    let file = open_regular_file_nofollow(path)?;
    let metadata = file.metadata().map_err(|_| RuntimeError::SidecarMissing)?;
    let source_identity =
        SourceFileIdentity::from_metadata(&metadata).ok_or(RuntimeError::SidecarMissing)?;
    drop(file);
    // 不在用户可替换的 PATH 上执行 --version。单次暂存并计算硬件 SHA-256，验签与版本查询共用密封副本。
    let probe = tempfile::tempdir().map_err(|_| RuntimeError::LaunchFailed)?;
    let staged = stage_verified_executable_matching_source(
        path,
        &probe.path().join("stage"),
        "codex",
        source_identity,
        None,
    )
    .map_err(map_stage_error)?;
    let hash = staged.sha256().to_owned();
    verify_openai_signature(&staged)?;
    let version = run_probe(
        std::process::Command::new(staged.path()).arg("--version"),
        probe.path(),
    )?;
    staged.verify_unchanged().map_err(map_stage_error)?;
    let version = std::str::from_utf8(&version)
        .ok()
        .and_then(|s| s.trim().strip_prefix("codex-cli "))
        .filter(|s| !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(RuntimeError::ProtocolError)?;
    Ok((version.to_owned(), hash, metadata))
}

fn verify_openai_signature(staged: &StagedExecutable) -> Result<(), RuntimeError> {
    // 官方 CLI 的 designated requirement。必须同时匹配签名链、开发者团队与程序身份。
    const REQUIREMENT: &str = r#"-R=identifier codex and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "2DC432GLL2""#;
    run_probe(
        std::process::Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict", "--all-architectures", REQUIREMENT])
            .arg(staged.path()),
        staged.path().parent().ok_or(RuntimeError::LaunchFailed)?,
    )?;
    staged.verify_unchanged().map_err(map_stage_error)
}

// 仅在阻塞线程上探测。隔离 HOME、凭据、工作目录及诊断输出，超时回收子进程。
fn run_probe(command: &mut std::process::Command, home: &Path) -> Result<Vec<u8>, RuntimeError> {
    use std::process::Stdio;
    let mut child = command
        .env_clear()
        .env("HOME", home)
        .env("CODEX_HOME", home)
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| RuntimeError::LaunchFailed)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let mut bytes = Vec::new();
                child
                    .stdout
                    .take()
                    .ok_or(RuntimeError::LaunchFailed)?
                    .take(512)
                    .read_to_end(&mut bytes)
                    .map_err(|_| RuntimeError::LaunchFailed)?;
                return Ok(bytes);
            }
            Ok(Some(_)) => return Err(RuntimeError::SidecarHashMismatch),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RuntimeError::LaunchFailed);
            }
        }
    }
}

/// 核验候选 sidecar 二进制：必须是常规文件且流式 SHA-256 逐字等于钉死私有哈希。
///
/// - 缺失、不可打开、末级为符号链接（Unix `O_NOFOLLOW`）或非常规文件（如目录）返回
///   `RuntimeError::SidecarMissing`；
/// - 任何哈希不符（含官方 stock `codex`）返回 `RuntimeError::SidecarHashMismatch`。
///
/// 文件只打开一次：类型校验与流式哈希都作用于同一已打开描述符，
/// 不存在「先 `metadata` 后 `open`」的路径级 TOCTOU 切换窗口。
pub fn verify_sidecar_binary(path: &Path) -> Result<String, RuntimeError> {
    verify_sidecar_binary_with_expected(path, None)
}

/// 校验 sidecar 二进制；当 `bundled_expected_sha256` 为 `Some(sha)` 时，要求二进制哈希
/// 逐字等于该编译期由签名打包清单注入的 SHA-256（仅用于受控 bundle 资源路径，且绝不接受
/// 官方 stock 哈希或非法格式）；为 `None` 时严格比对 隔离测试样本哈希。
pub fn verify_sidecar_binary_with_expected(
    path: &Path,
    bundled_expected_sha256: Option<&str>,
) -> Result<String, RuntimeError> {
    let file = open_regular_file_nofollow(path)?;
    let expected = match bundled_expected_sha256 {
        Some(sha) => {
            if !is_lowercase_hex64(sha) || sha == OFFICIAL_STOCK_CODEX_SHA256 {
                return Err(RuntimeError::SidecarHashMismatch);
            }
            sha.to_string()
        }
        None => pinned_private_sidecar_sha256()?,
    };
    let actual = sha256_open_file(file)?;
    if actual != expected || actual == OFFICIAL_STOCK_CODEX_SHA256 {
        return Err(RuntimeError::SidecarHashMismatch);
    }
    Ok(actual)
}

/// 以只读 + `O_NOFOLLOW`（Unix）打开文件，并在**已打开描述符**上校验常规文件类型。
fn open_regular_file_nofollow(path: &Path) -> Result<std::fs::File, RuntimeError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK 防止被替换为 FIFO 时 open 永久阻塞；常规文件读取不受其影响。
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| RuntimeError::SidecarMissing)?;
    let meta = file.metadata().map_err(|_| RuntimeError::SidecarMissing)?;
    if !meta.is_file() {
        return Err(RuntimeError::SidecarMissing);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(RuntimeError::SidecarHashMismatch);
        }
    }
    Ok(file)
}

fn sha256_open_file(mut file: std::fs::File) -> Result<String, RuntimeError> {
    sha256_reader(&mut file).map_err(|_| RuntimeError::LaunchFailed)
}

fn validate_gateway_endpoint(endpoint: SocketAddr) -> Result<SocketAddr, RuntimeError> {
    if endpoint.port() == 0 || endpoint.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        return Err(RuntimeError::GatewayUnavailable);
    }
    Ok(endpoint)
}

fn validate_wire_model(wire_model: &str) -> Result<(), RuntimeError> {
    if wire_model.is_empty() || wire_model.len() > MAX_WIRE_MODEL_LEN {
        return Err(RuntimeError::LaunchFailed);
    }
    if !wire_model
        .bytes()
        .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\' | b'\''))
    {
        return Err(RuntimeError::LaunchFailed);
    }
    Ok(())
}

/// 校验路径不含控制字符（Unix 下额外禁止引号与反斜杠，彻底杜绝 SBPL 注入）。
pub(crate) fn validate_safe_path(path: &Path) -> Result<(), RuntimeError> {
    let Some(text) = path.to_str() else {
        return Err(RuntimeError::LaunchFailed);
    };
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(RuntimeError::LaunchFailed);
    }
    #[cfg(unix)]
    if text.bytes().any(|b| matches!(b, b'"' | b'\\')) {
        return Err(RuntimeError::LaunchFailed);
    }
    Ok(())
}

fn validate_gateway_token(token: &str) -> Result<(), RuntimeError> {
    validate_production_token(token).map_err(|_| RuntimeError::LaunchFailed)
}

/// 在 Unix 上经 `O_NOFOLLOW | O_DIRECTORY` 句柄做 fd 级 `fchmod(0o700)`，消除路径级 chmod TOCTOU。
#[cfg(unix)]
fn chmod_dir_nofollow(path: &Path) -> Result<(), RuntimeError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let dir_fd = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
        .map_err(|_| RuntimeError::LaunchFailed)?;
    dir_fd
        .set_permissions(std::fs::Permissions::from_mode(PRIVATE_DIR_MODE))
        .map_err(|_| RuntimeError::LaunchFailed)?;
    Ok(())
}

/// 准备域根目录（允许祖先路径如 macOS `/var -> /private/var`，但拒绝叶目录本身为符号链接），
/// 并返回其规范化绝对路径。
fn ensure_domain_root(domain_root: &Path) -> Result<PathBuf, RuntimeError> {
    match std::fs::symlink_metadata(domain_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(RuntimeError::LaunchFailed);
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(PRIVATE_DIR_MODE);
                builder
                    .create(domain_root)
                    .map_err(|_| RuntimeError::LaunchFailed)?;
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(domain_root).map_err(|_| RuntimeError::LaunchFailed)?;
            }
        }
        Err(_) => return Err(RuntimeError::LaunchFailed),
    }

    let meta = std::fs::symlink_metadata(domain_root).map_err(|_| RuntimeError::LaunchFailed)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(RuntimeError::LaunchFailed);
    }
    #[cfg(unix)]
    chmod_dir_nofollow(domain_root)?;

    let canonical_root =
        std::fs::canonicalize(domain_root).map_err(|_| RuntimeError::LaunchFailed)?;
    validate_safe_path(&canonical_root)?;
    Ok(canonical_root)
}

/// 在已规范化的父目录下逐级创建/复核单个隔离域子目录：
/// - 绝不递归跨越未知父链，且通过 `symlink_metadata` 拒绝任何符号链接或非目录；
/// - 校验 `canonicalize(&expected) == expected`，阻断复用域目录时经父目录符号链接逃逸；
/// - Unix 下以 `O_NOFOLLOW | O_DIRECTORY` 句柄执行 fd 级 `0o700` 权限收敛。
fn ensure_isolated_subdir(parent_canonical: &Path, name: &str) -> Result<PathBuf, RuntimeError> {
    let expected = parent_canonical.join(name);
    match std::fs::symlink_metadata(&expected) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(RuntimeError::LaunchFailed);
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = std::fs::DirBuilder::new();
                builder.mode(PRIVATE_DIR_MODE);
                builder
                    .create(&expected)
                    .map_err(|_| RuntimeError::LaunchFailed)?;
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir(&expected).map_err(|_| RuntimeError::LaunchFailed)?;
            }
        }
        Err(_) => return Err(RuntimeError::LaunchFailed),
    }

    let meta = std::fs::symlink_metadata(&expected).map_err(|_| RuntimeError::LaunchFailed)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(RuntimeError::LaunchFailed);
    }
    let canonical = std::fs::canonicalize(&expected).map_err(|_| RuntimeError::LaunchFailed)?;
    if canonical != expected {
        return Err(RuntimeError::LaunchFailed);
    }
    #[cfg(unix)]
    chmod_dir_nofollow(&expected)?;

    Ok(canonical)
}

fn ensure_optional_dir_not_symlink(dir: &Path) -> Result<(), RuntimeError> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(RuntimeError::LaunchFailed);
            }
            let canonical = std::fs::canonicalize(dir).map_err(|_| RuntimeError::LaunchFailed)?;
            if canonical != dir {
                return Err(RuntimeError::LaunchFailed);
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(RuntimeError::LaunchFailed),
    }
}

#[cfg(unix)]
fn write_private_file(path: &Path, content: &str) -> Result<(), RuntimeError> {
    use std::ffi::{CStr, CString};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;

    struct TempUnlinkGuard<'a> {
        dir_fd: RawFd,
        name: &'a CStr,
        armed: bool,
    }

    impl TempUnlinkGuard<'_> {
        fn disarm(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for TempUnlinkGuard<'_> {
        fn drop(&mut self) {
            if self.armed {
                // SAFETY: `dir_fd` 仍由调用栈持有，`name` 为有效 NUL 结尾文件名。
                let _ = unsafe { libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0) };
            }
        }
    }

    fn fstat_fd(fd: RawFd) -> Result<libc::stat, RuntimeError> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `st` 为有效 `libc::stat` 缓冲，返回 0 时由内核完整填充。
        if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
            return Err(RuntimeError::LaunchFailed);
        }
        Ok(unsafe { st.assume_init() })
    }

    fn check_existing_target(
        dir_fd: RawFd,
        c_name: &CStr,
        euid: libc::uid_t,
    ) -> Result<(), RuntimeError> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `AT_SYMLINK_NOFOLLOW` 不跟随符号链接且不打开/截断目标（FIFO 亦不阻塞）。
        let rc = unsafe {
            libc::fstatat(
                dir_fd,
                c_name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc == 0 {
            let st = unsafe { st.assume_init() };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != euid || st.st_nlink != 1
            {
                return Err(RuntimeError::LaunchFailed);
            }
            Ok(())
        } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
            Ok(())
        } else {
            Err(RuntimeError::LaunchFailed)
        }
    }

    let parent = path.parent().ok_or(RuntimeError::LaunchFailed)?;
    let file_name = path.file_name().ok_or(RuntimeError::LaunchFailed)?;
    let name_str = file_name.to_str().ok_or(RuntimeError::LaunchFailed)?;
    if name_str.is_empty() {
        return Err(RuntimeError::LaunchFailed);
    }
    let c_parent =
        CString::new(parent.as_os_str().as_bytes()).map_err(|_| RuntimeError::LaunchFailed)?;
    let c_name = CString::new(file_name.as_bytes()).map_err(|_| RuntimeError::LaunchFailed)?;

    // 1. 无跟随打开父目录并校验属主与 0o700 权限。
    // SAFETY: `c_parent` 为有效 NUL 结尾路径。
    let dir_raw = unsafe {
        libc::open(
            c_parent.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dir_raw < 0 {
        return Err(RuntimeError::LaunchFailed);
    }
    let dir_fd = unsafe { OwnedFd::from_raw_fd(dir_raw) };
    // SAFETY: `geteuid` 无副作用且恒安全。
    let euid = unsafe { libc::geteuid() };
    let dir_st = fstat_fd(dir_fd.as_raw_fd())?;
    if (dir_st.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || dir_st.st_uid != euid
        || (u32::from(dir_st.st_mode) & 0o7777) != PRIVATE_DIR_MODE
    {
        return Err(RuntimeError::LaunchFailed);
    }

    // 2. 写前预检目标（不打开、不截断、不阻塞）：若已存在必须是当前用户单硬链接常规文件。
    check_existing_target(dir_fd.as_raw_fd(), &c_name, euid)?;

    // 3. 在同一父目录创建独占临时文件并挂载 RAII 清理守卫。
    let tmp_name = format!(".{name_str}.tmp.{}", uuid::Uuid::new_v4().simple());
    let c_tmp = CString::new(tmp_name.as_bytes()).map_err(|_| RuntimeError::LaunchFailed)?;
    // SAFETY: `dir_fd` 有效，`c_tmp` 以 NUL 结尾，`O_CREAT | O_EXCL | O_NOFOLLOW` 独占创建。
    let tmp_raw = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            PRIVATE_FILE_MODE as libc::c_uint,
        )
    };
    if tmp_raw < 0 {
        return Err(RuntimeError::LaunchFailed);
    }
    let mut unlink_guard = TempUnlinkGuard {
        dir_fd: dir_fd.as_raw_fd(),
        name: &c_tmp,
        armed: true,
    };
    let mut tmp_file = unsafe { std::fs::File::from_raw_fd(tmp_raw) };

    if unsafe { libc::fchmod(tmp_file.as_raw_fd(), PRIVATE_FILE_MODE as libc::mode_t) } != 0 {
        return Err(RuntimeError::LaunchFailed);
    }
    let tmp_st = fstat_fd(tmp_file.as_raw_fd())?;
    if (tmp_st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || tmp_st.st_uid != euid
        || tmp_st.st_nlink != 1
        || (u32::from(tmp_st.st_mode) & 0o7777) != PRIVATE_FILE_MODE
    {
        return Err(RuntimeError::LaunchFailed);
    }
    let tmp_dev = tmp_st.st_dev;
    let tmp_ino = tmp_st.st_ino;

    tmp_file
        .write_all(content.as_bytes())
        .map_err(|_| RuntimeError::LaunchFailed)?;
    tmp_file
        .sync_all()
        .map_err(|_| RuntimeError::LaunchFailed)?;
    drop(tmp_file);

    // 4. `renameat` 前二次预检目标，随后原子替换并解除临时文件清理守卫。
    check_existing_target(dir_fd.as_raw_fd(), &c_name, euid)?;
    // SAFETY: `dir_fd` 有效，`c_tmp` 与 `c_name` 均为有效 NUL 结尾文件名。
    let rc = unsafe {
        libc::renameat(
            dir_fd.as_raw_fd(),
            c_tmp.as_ptr(),
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
        )
    };
    if rc != 0 {
        return Err(RuntimeError::LaunchFailed);
    }
    unlink_guard.disarm();

    // 5. 替换后校验目录项精确落到刚写入的临时 inode 且权限/硬链接/属主完好。
    let mut final_st = MaybeUninit::<libc::stat>::uninit();
    if unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            final_st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(RuntimeError::LaunchFailed);
    }
    let final_st = unsafe { final_st.assume_init() };
    if final_st.st_dev != tmp_dev
        || final_st.st_ino != tmp_ino
        || (final_st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || final_st.st_uid != euid
        || final_st.st_nlink != 1
        || (u32::from(final_st.st_mode) & 0o7777) != PRIVATE_FILE_MODE
    {
        return Err(RuntimeError::LaunchFailed);
    }

    // best-effort 目录落盘，确保目录项持久化。
    let _ = unsafe { libc::fsync(dir_fd.as_raw_fd()) };
    Ok(())
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, content: &str) -> Result<(), RuntimeError> {
    struct PathTempGuard {
        path: PathBuf,
        armed: bool,
    }

    impl PathTempGuard {
        fn disarm(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for PathTempGuard {
        fn drop(&mut self) {
            if self.armed {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    fn check_existing_target_non_unix(path: &Path) -> Result<(), RuntimeError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(RuntimeError::LaunchFailed);
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    use std::os::windows::io::AsRawHandle;
                    use windows_sys::Win32::Storage::FileSystem::{
                        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
                        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
                        FILE_READ_ATTRIBUTES,
                    };
                    let existing = std::fs::OpenOptions::new()
                        .access_mode(FILE_READ_ATTRIBUTES)
                        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                        .open(path)
                        .map_err(|_| RuntimeError::LaunchFailed)?;
                    let existing_meta = existing
                        .metadata()
                        .map_err(|_| RuntimeError::LaunchFailed)?;
                    if !existing_meta.is_file() {
                        return Err(RuntimeError::LaunchFailed);
                    }
                    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
                    // SAFETY: `existing` 为有效打开句柄，`info` 为合法输出缓冲。
                    let ok =
                        unsafe { GetFileInformationByHandle(existing.as_raw_handle(), &mut info) };
                    if ok == 0
                        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                        || info.nNumberOfLinks != 1
                    {
                        return Err(RuntimeError::LaunchFailed);
                    }
                }
                Ok(())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(RuntimeError::LaunchFailed),
        }
    }

    let parent = path.parent().ok_or(RuntimeError::LaunchFailed)?;
    let name_str = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(RuntimeError::LaunchFailed)?;
    if name_str.is_empty() {
        return Err(RuntimeError::LaunchFailed);
    }

    check_existing_target_non_unix(path)?;

    let tmp_path = parent.join(format!(".{name_str}.tmp.{}", uuid::Uuid::new_v4().simple()));
    let mut tmp_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|_| RuntimeError::LaunchFailed)?;
    let mut guard = PathTempGuard {
        path: tmp_path.clone(),
        armed: true,
    };
    tmp_file
        .write_all(content.as_bytes())
        .map_err(|_| RuntimeError::LaunchFailed)?;
    tmp_file
        .sync_all()
        .map_err(|_| RuntimeError::LaunchFailed)?;
    drop(tmp_file);

    check_existing_target_non_unix(path)?;
    std::fs::rename(&tmp_path, path).map_err(|_| RuntimeError::LaunchFailed)?;
    guard.disarm();
    Ok(())
}

/// 生成受控、零凭据 `config.toml`，并用 `toml` 解析二次验形，确保无注入面。
///
/// 锁定版自定义 provider 对连接失败与 HTTP 5xx 最多重试一次，429 交给调用方处理。
/// 禁止流重放与默认启用的无界连接重试。压缩用 Codex 内建摘要回合经普通 Responses 发起。
fn build_config_toml(
    endpoint: SocketAddr,
    wire_model: &str,
    system_codex: bool,
) -> Result<String, RuntimeError> {
    let endpoint = validate_gateway_endpoint(endpoint)?;
    validate_wire_model(wire_model)?;
    let base_url = format!("http://{endpoint}/v1");
    let mut rendered = format!(
        "model = \"{wire_model}\"\n\
         model_provider = \"{PROD_PROVIDER_ID}\"\n\
         \n\
         [model_providers.{PROD_PROVIDER_ID}]\n\
         name = \"Kaya Local Gateway\"\n\
         base_url = \"{base_url}\"\n\
         wire_api = \"responses\"\n\
         env_key = \"{PROD_GATEWAY_TOKEN_ENV}\"\n\
         requires_openai_auth = false\n\
         request_max_retries = 1\n\
         stream_max_retries = 0\n\
         \n\
         [model_providers.{PROD_PROVIDER_ID}.capabilities]\n\
         remote_compaction = \"unsupported\"\n\
         \n\
         [features]\n\
         unbounded_connection_retries = false\n"
    );
    if !system_codex {
        rendered.push_str(
            "memories = false\n\n[memories]\ngenerate_memories = false\nuse_memories = false\n",
        );
    }
    let parsed: toml::Value = toml::from_str(&rendered).map_err(|_| RuntimeError::LaunchFailed)?;
    if parsed.get("model").and_then(toml::Value::as_str) != Some(wire_model)
        || parsed.get("model_provider").and_then(toml::Value::as_str) != Some(PROD_PROVIDER_ID)
        || (!system_codex
            && (parsed
                .get("features")
                .and_then(|v| v.get("memories"))
                .and_then(toml::Value::as_bool)
                != Some(false)
                || parsed
                    .get("memories")
                    .and_then(|v| v.get("generate_memories"))
                    .and_then(toml::Value::as_bool)
                    != Some(false)
                || parsed
                    .get("memories")
                    .and_then(|v| v.get("use_memories"))
                    .and_then(toml::Value::as_bool)
                    != Some(false)))
    {
        return Err(RuntimeError::LaunchFailed);
    }
    Ok(rendered)
}

/// 普通持久线程启用记忆，临时线程禁用。重建全部受管配置，不能继承前一次路由或用户自行追加的 provider。
fn apply_system_memory_config(enabled: bool, wire_model: &str, config: &mut String) {
    // 关掉 Codex 的远端搜索能力，避免绕过需要逐次确认的 GitHub 访问。
    // 模型调用使用宿主发给 App Server 的临时凭据，命令进程不继承这份环境。
    config.insert_str(0, "web_search = \"disabled\"\nallow_login_shell = false\n");
    config.push_str(&format!(
        "memories = {enabled}\n\n[memories]\nuse_memories = {enabled}\ngenerate_memories = {enabled}\n\
         extract_model = \"{wire_model}\"\nconsolidation_model = \"{wire_model}\"\n\
         [shell_environment_policy]\ninherit = \"none\"\n\
         set = {{PATH = \"/bin:/usr/bin\", GIT_ALLOW_PROTOCOL = \"\", GIT_CONFIG_NOSYSTEM = \"1\"}}\n"
    ));
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LaunchIsolationMode {
    #[default]
    TemporarySeatbelt,
    ReadOnlySeatbelt,
    NativeDirect,
}

#[derive(Clone, Debug, Default)]
pub(super) struct NativeLaunchRequest {
    pub isolation_mode: LaunchIsolationMode,
    pub allow_external_ecosystem: bool,
    pub user_codex_config: Option<PathBuf>,
    pub user_home: Option<PathBuf>,
    pub trusted_native_direct: bool,
    pub writable_native_mode: bool,
    pub desktop_env_snapshot: Option<Arc<HashMap<String, String>>>,
}

#[derive(Clone, Debug, Default)]
struct NativeLaunchState {
    isolation_mode: LaunchIsolationMode,
    trusted_native_direct: bool,
    cli_override_args: Vec<String>,
    authorized_writable_roots: Vec<PathBuf>,
    read_only_workspace_root: Option<PathBuf>,
    user_config_fingerprint: Option<String>,
    native_user_home: Option<PathBuf>,
    native_tmpdir: Option<PathBuf>,
    desktop_env_snapshot: Option<Arc<HashMap<String, String>>>,
}

const NATIVE_ENV_ALLOW: &str = "USER,LOGNAME,SHELL,LANG,LC_ALL,LC_CTYPE,TERM,COLORTERM,SSH_AUTH_SOCK,XDG_CONFIG_HOME,XDG_CACHE_HOME,XDG_DATA_HOME";
const NATIVE_FALLBACK_PATH: &str =
    "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// 按 `TrustIsolationTier` 生成最高优先级 CLI `-c` 覆盖参数：`TrustedNativeDirect` 允许空根只读、开放网络与 `/tmp` 且锁死 `kaya_gateway`。
pub fn native_cli_override_args_for_tier(
    endpoint: SocketAddr,
    wire_model: &str,
    mode: LaunchIsolationMode,
    tier: TrustIsolationTier,
    allow_ext: bool,
    roots: &[PathBuf],
) -> Result<Vec<String>, RuntimeError> {
    if tier == TrustIsolationTier::UntrustedIsolatedSeatbelt {
        return native_cli_override_args(endpoint, wire_model, mode, allow_ext, roots);
    }
    if mode != LaunchIsolationMode::NativeDirect {
        return Err(RuntimeError::PermissionDenied);
    }
    build_native_cli_args(endpoint, wire_model, mode, true, allow_ext, roots)
}

/// 生成原生共享主槽启动期最高优先级 CLI `-c` 覆盖参数，防止任何配置文件漂移网关/审批/外部生态。
pub fn native_cli_override_args(
    endpoint: SocketAddr,
    wire_model: &str,
    mode: LaunchIsolationMode,
    allow_ext: bool,
    roots: &[PathBuf],
) -> Result<Vec<String>, RuntimeError> {
    build_native_cli_args(endpoint, wire_model, mode, false, allow_ext, roots)
}

fn build_native_cli_args(
    endpoint: SocketAddr,
    wire_model: &str,
    mode: LaunchIsolationMode,
    trusted: bool,
    allow_ext: bool,
    roots: &[PathBuf],
) -> Result<Vec<String>, RuntimeError> {
    if mode == LaunchIsolationMode::TemporarySeatbelt {
        return Err(RuntimeError::LaunchFailed);
    }
    let ep = validate_endpoint_and_model(endpoint, wire_model)?;
    let writable = mode == LaunchIsolationMode::NativeDirect;
    if (!trusted && writable != !roots.is_empty()) || roots.iter().any(|r| !r.is_absolute()) {
        return Err(RuntimeError::PermissionDenied);
    }
    roots.iter().try_for_each(|r| validate_safe_path(r))?;
    let r_toml = toml::Value::Array(
        roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned().into())
            .collect(),
    );
    let m_toml = toml::Value::String(wire_model.to_owned());
    let (net, ex_tmp) = (trusted, !trusted);
    let mut exprs: Vec<String> = format!(
        "model_provider=\"{PROD_PROVIDER_ID}\"\nmodel={m_toml}\n\
         model_providers.{PROD_PROVIDER_ID}.name=\"Kaya Local Gateway\"\n\
         model_providers.{PROD_PROVIDER_ID}.base_url=\"http://{ep}/v1\"\n\
         model_providers.{PROD_PROVIDER_ID}.wire_api=\"responses\"\n\
         model_providers.{PROD_PROVIDER_ID}.env_key=\"{PROD_GATEWAY_TOKEN_ENV}\"\n\
         model_providers.{PROD_PROVIDER_ID}.requires_openai_auth=false\n\
         approvals_reviewer=\"user\"\nprojects={{}}\n\
         sandbox_workspace_write.network_access={net}\n\
         sandbox_workspace_write.exclude_slash_tmp={ex_tmp}\n\
         sandbox_workspace_write.exclude_tmpdir_env_var={ex_tmp}\n\
         sandbox_workspace_write.writable_roots={r_toml}"
    )
    .lines()
    .map(str::to_owned)
    .collect();
    if !trusted && !writable {
        exprs.push("web_search=\"disabled\"".into());
    }
    if !allow_ext || (!trusted && !writable) {
        exprs.extend(["mcp_servers={}", "plugins={}", "marketplaces={}"].map(str::to_owned));
    }
    Ok(exprs.into_iter().flat_map(|e| ["-c".into(), e]).collect())
}

#[cfg(unix)]
pub(crate) fn ensure_no_codex_auth_file(codex_home: &Path) -> Result<(), RuntimeError> {
    use std::os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    };
    let err = RuntimeError::LaunchFailed;
    let c_dir = std::ffi::CString::new(codex_home.as_os_str().as_bytes()).map_err(|_| err)?;
    let raw = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    let fd = (raw >= 0)
        .then(|| unsafe { OwnedFd::from_raw_fd(raw) })
        .ok_or(err)?;
    let (euid, mut st) = (
        unsafe { libc::geteuid() },
        std::mem::MaybeUninit::<libc::stat>::uninit(),
    );
    let d_ok = unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) } == 0 && {
        let d = unsafe { st.assume_init() };
        (d.st_mode & libc::S_IFMT) == libc::S_IFDIR && d.st_uid == euid
    };
    if !d_ok {
        return Err(err);
    }
    let name = b"auth.json\0".as_ptr().cast::<libc::c_char>();
    let enoent = || std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT);
    if unsafe {
        libc::fstatat(
            fd.as_raw_fd(),
            name,
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return enoent().then_some(()).ok_or(err);
    }
    let f = unsafe { st.assume_init() };
    if (f.st_mode & libc::S_IFMT) != libc::S_IFREG || f.st_uid != euid || f.st_nlink != 1 {
        return Err(err);
    }
    (unsafe { libc::unlinkat(fd.as_raw_fd(), name, 0) } == 0 || enoent())
        .then_some(())
        .ok_or(err)
}

#[cfg(not(unix))]
pub(crate) fn ensure_no_codex_auth_file(codex_home: &Path) -> Result<(), RuntimeError> {
    let auth = codex_home.join("auth.json");
    match std::fs::symlink_metadata(&auth) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(m) if !m.file_type().is_symlink() && m.file_type().is_file() => {
            std::fs::remove_file(&auth).map_err(|_| RuntimeError::LaunchFailed)
        }
        _ => Err(RuntimeError::LaunchFailed),
    }
}

pub(crate) fn native_direct_env_from_iter<I: IntoIterator<Item = (OsString, OsString)>>(
    parent_env: I,
    user_home: &Path,
    codex_home: &Path,
    tmp: &Path,
    gateway_token: &str,
) -> Result<Vec<(OsString, OsString)>, RuntimeError> {
    validate_gateway_token(gateway_token)?;
    validate_safe_path(user_home)?;
    let clean = |v: &std::ffi::OsStr| {
        v.to_str()
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .map(OsString::from)
    };
    let (mut path_val, mut env) = (None, Vec::with_capacity(18));
    for (k, v) in parent_env {
        let Some(ks) = k.to_str() else { continue };
        if ks == "PATH" {
            path_val = clean(&v).or(path_val);
        } else if NATIVE_ENV_ALLOW.split(',').any(|a| a == ks) {
            env.extend(clean(&v).map(|val| (OsString::from(ks), val)));
        }
    }
    env.extend([
        (
            "PATH".into(),
            path_val.unwrap_or_else(|| NATIVE_FALLBACK_PATH.into()),
        ),
        ("HOME".into(), user_home.as_os_str().to_owned()),
        ("CODEX_HOME".into(), codex_home.as_os_str().to_owned()),
        ("TMPDIR".into(), tmp.as_os_str().to_owned()),
        (PROD_GATEWAY_TOKEN_ENV.into(), gateway_token.into()),
    ]);
    Ok(env)
}

/// 合并桌面登录 Shell `PATH`、宿主进程 `PATH` 与系统诊断工具链兜底路径（按顺序去重并过滤控制字符）。
pub fn merge_desktop_path(snapshot_path: Option<&str>, parent_path: Option<&str>) -> String {
    let sep = if cfg!(windows) { ';' } else { ':' };
    let (mut seen, mut out) = (HashSet::new(), Vec::new());
    let fb = (!cfg!(windows)).then_some(NATIVE_FALLBACK_PATH);
    for p in [snapshot_path, parent_path, fb]
        .into_iter()
        .flatten()
        .flat_map(|s| s.split(sep).map(str::trim))
    {
        if !p.is_empty() && !p.chars().any(char::is_control) && seen.insert(p) {
            out.push(p);
        }
    }
    out.join(&sep.to_string())
}

/// 合并登录环境快照与白名单宿主环境变量供 `TrustedNativeDirect` 使用（严禁透传任何上游密钥与代理变量）。
pub fn native_direct_env_with_snapshot<I: IntoIterator<Item = (OsString, OsString)>>(
    parent_env: I,
    snapshot: Option<&HashMap<String, String>>,
    user_home: &Path,
    codex_home: &Path,
    tmp: &Path,
    gateway_token: &str,
) -> Result<Vec<(OsString, OsString)>, RuntimeError> {
    validate_gateway_token(gateway_token)?;
    for p in [user_home, codex_home, tmp] {
        validate_safe_path(p)?;
    }
    let is_clean = |s: &str| !s.is_empty() && !s.chars().any(char::is_control);
    let allow = |k: &str| NATIVE_ENV_ALLOW.split(',').any(|a| a == k);
    let (mut parent_path, mut snap_path, mut kept) = (None, None, BTreeMap::new());
    let mut ingest = |k: &str, v: &str, is_snap: bool| {
        if !is_clean(v) {
            return;
        }
        if k == "PATH" {
            let slot = if is_snap {
                &mut snap_path
            } else {
                &mut parent_path
            };
            *slot = Some(v.to_owned());
        } else if allow(k) {
            kept.insert(k.to_owned(), OsString::from(v));
        }
    };
    for (k, v) in parent_env {
        if let (Some(ks), Some(vs)) = (k.to_str(), v.to_str()) {
            ingest(ks, vs, false);
        }
    }
    for (k, v) in snapshot.into_iter().flatten() {
        ingest(k, v, true);
    }
    let mut env: Vec<_> = kept
        .into_iter()
        .map(|(k, v)| (OsString::from(k), v))
        .collect();
    let path = merge_desktop_path(snap_path.as_deref(), parent_path.as_deref());
    env.extend([
        ("PATH".into(), path.into()),
        ("HOME".into(), user_home.as_os_str().to_owned()),
        ("CODEX_HOME".into(), codex_home.as_os_str().to_owned()),
        ("TMPDIR".into(), tmp.as_os_str().to_owned()),
        (PROD_GATEWAY_TOKEN_ENV.into(), gateway_token.into()),
    ]);
    Ok(env)
}

/// 解析位于宿主控制面之外的规范化外部 `TMPDIR`（优先 `std::env::temp_dir()`，回退 `/private/tmp` / `/tmp`）。
pub fn resolve_native_direct_tmpdir(
    kaya: &Path,
    home: Option<&Path>,
) -> Result<PathBuf, RuntimeError> {
    let ok = |c: &Path| {
        c.is_dir()
            && validate_safe_path(c).is_ok()
            && !is_protected_host_control_path(c, kaya, home)
    };
    [
        std::env::temp_dir(),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/tmp"),
    ]
    .into_iter()
    .filter_map(|p| std::fs::canonicalize(p).ok())
    .find(|c| ok(c))
    .ok_or(RuntimeError::LaunchFailed)
}

/// 核验工作区根与隔离域目录关系：`allow_ancestor_workspace == true` 时单向放行 `$HOME` 祖先目录，仅拒绝落入域内。
pub fn check_no_domain_overlap_for_roots(
    writable_roots: &[PathBuf],
    read_only_root: Option<&Path>,
    domain: &Path,
    allow_ancestor_workspace: bool,
) -> Result<(), RuntimeError> {
    let norm = |p: &Path| {
        let (mut cur, mut tail) = (p, Vec::new());
        let res = loop {
            if let Ok(c) = std::fs::canonicalize(cur) {
                break tail.into_iter().rev().fold(c, |acc, s| acc.join(s));
            }
            let (Some(parent), Some(name)) = (cur.parent(), cur.file_name()) else {
                break p.to_path_buf();
            };
            tail.push(name);
            cur = parent;
        };
        if cfg!(target_os = "macos") {
            PathBuf::from(res.to_string_lossy().to_lowercase())
        } else {
            res
        }
    };
    let nd = norm(domain);
    let hit = |r: &Path| {
        let nr = norm(r);
        nr.starts_with(&nd) || (!allow_ancestor_workspace && nd.starts_with(&nr))
    };
    let clash = writable_roots.iter().any(|r| hit(r)) || read_only_root.is_some_and(hit);
    (!clash).then_some(()).ok_or(RuntimeError::PermissionDenied)
}

fn check_no_domain_overlap(state: &NativeLaunchState, domain: &Path) -> Result<(), RuntimeError> {
    check_no_domain_overlap_for_roots(
        &state.authorized_writable_roots,
        state.read_only_workspace_root.as_deref(),
        domain,
        state.trusted_native_direct,
    )
}

#[derive(Clone)]
pub(super) enum SystemMemoryPolicy {
    Temporary,
    Shared {
        kaya_root: PathBuf,
        project_root: Option<PathBuf>,
        erasure_epoch: u64,
        enabled: bool,
    },
}

/// 进程 stdio 读写桥接，可直接传入 `codex_transport::connect_stdio`。
pub struct SidecarStdio {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
}

impl fmt::Debug for SidecarStdio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SidecarStdio")
            .field("stdin", &"<pipe>")
            .field("stdout", &"<pipe>")
            .finish()
    }
}

impl AsyncRead for SidecarStdio {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for SidecarStdio {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

/// 进程停机状态机：`Running -> Draining -> Reaped | Fault`，任何越迁固定拒绝。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopState {
    Running,
    Draining,
    Reaped,
    Fault,
}

impl StopState {
    pub fn begin_stop(self) -> Result<Self, RuntimeError> {
        match self {
            Self::Running => Ok(Self::Draining),
            Self::Draining | Self::Reaped | Self::Fault => Err(RuntimeError::InternalError),
        }
    }

    pub fn finish(self, reclaimed: bool) -> Result<Self, RuntimeError> {
        match (self, reclaimed) {
            (Self::Draining, true) => Ok(Self::Reaped),
            (Self::Draining, false) => Ok(Self::Fault),
            _ => Err(RuntimeError::InternalError),
        }
    }
}

/// 已核验的隔离域启动策略：封装二进制身份、规范化域目录与零凭据配置。
pub struct SidecarLaunchPolicy {
    program: PathBuf,
    program_sha256: String,
    source_identity: Option<SourceFileIdentity>,
    domain_root: PathBuf,
    work: PathBuf,
    thread_cwd: PathBuf,
    home: PathBuf,
    codex_home: PathBuf,
    tmp: PathBuf,
    gateway_endpoint: SocketAddr,
    config_toml: String,
    system_codex: bool,
    native: NativeLaunchState,
    #[cfg(unix)]
    home_lock: Option<Arc<std::fs::File>>,
    #[cfg(unix)]
    temporary_home: Option<PathBuf>,
}

impl fmt::Debug for SidecarLaunchPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SidecarLaunchPolicy")
            .field("program_sha256", &self.program_sha256)
            .field("gateway_port", &self.gateway_endpoint.port())
            .field("isolation_mode", &self.native.isolation_mode)
            .field(
                "writable_roots",
                &self.native.authorized_writable_roots.len(),
            )
            .field("config_toml", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl SidecarLaunchPolicy {
    /// 为目标隔离域校验私有 sidecar 二进制并准备 `0o700` 目录与 `0o600` `config.toml`。
    pub fn for_domain(
        binary: &Path,
        domain_root: &Path,
        gateway_endpoint: SocketAddr,
        wire_model: &str,
    ) -> Result<Self, RuntimeError> {
        Self::for_domain_with_expected_sha256(
            binary,
            None,
            domain_root,
            gateway_endpoint,
            wire_model,
        )
    }

    /// 同 `for_domain`，并允许受控 bundle 路径传入编译期签名的 `bundled_expected_sha256`。
    pub fn for_domain_with_expected_sha256(
        binary: &Path,
        bundled_expected_sha256: Option<&str>,
        domain_root: &Path,
        gateway_endpoint: SocketAddr,
        wire_model: &str,
    ) -> Result<Self, RuntimeError> {
        let gateway_endpoint = validate_gateway_endpoint(gateway_endpoint)?;
        validate_wire_model(wire_model)?;
        if !domain_root.is_absolute() {
            return Err(RuntimeError::LaunchFailed);
        }
        let meta = std::fs::metadata(binary).map_err(|_| RuntimeError::SidecarMissing)?;
        if !meta.is_file() {
            return Err(RuntimeError::SidecarMissing);
        }
        // 先解析规范路径再按该路径做流式 SHA-256 校验，闭合 symlink 切换窗口。
        let program = std::fs::canonicalize(binary).map_err(|_| RuntimeError::SidecarMissing)?;
        let program_sha256 =
            verify_sidecar_binary_with_expected(&program, bundled_expected_sha256)?;
        Self::assemble(
            program,
            program_sha256,
            None,
            domain_root,
            gateway_endpoint,
            wire_model,
            None,
        )
    }

    pub(super) fn for_system_codex(
        program: &SystemCodexProgram,
        domain_root: &Path,
        gateway_endpoint: SocketAddr,
        wire_model: &str,
        memory: SystemMemoryPolicy,
    ) -> Result<Self, RuntimeError> {
        let gateway_endpoint = validate_gateway_endpoint(gateway_endpoint)?;
        validate_wire_model(wire_model)?;
        if !domain_root.is_absolute() {
            return Err(RuntimeError::LaunchFailed);
        }
        // 只接纳同一次安装探测选中的文件；暂存阶段在克隆前后双检源身份并单次计算硬件 SHA-256。
        let source_identity = program.verify_identity()?;
        Self::assemble(
            program.path.clone(),
            String::new(),
            Some(source_identity),
            domain_root,
            gateway_endpoint,
            wire_model,
            Some(memory),
        )
    }

    /// 构造共享持久主槽的原生隔离启动策略（`ReadOnlySeatbelt` 或 `NativeDirect`）。
    pub(super) fn for_system_codex_native(
        program: &SystemCodexProgram,
        domain_root: &Path,
        gateway_endpoint: SocketAddr,
        wire_model: &str,
        memory: SystemMemoryPolicy,
        req: NativeLaunchRequest,
    ) -> Result<Self, RuntimeError> {
        let SystemMemoryPolicy::Shared {
            kaya_root,
            project_root,
            enabled,
            ..
        } = &memory
        else {
            return Err(RuntimeError::LaunchFailed);
        };
        let (mode, is_direct, trusted) = (
            req.isolation_mode,
            req.isolation_mode == LaunchIsolationMode::NativeDirect,
            req.trusted_native_direct,
        );
        if trusted && !is_direct {
            return Err(RuntimeError::PermissionDenied);
        }
        if mode == LaunchIsolationMode::TemporarySeatbelt
            || !domain_root.is_absolute()
            || domain_root
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(RuntimeError::LaunchFailed);
        }
        let canon_home = match req.user_home.as_deref() {
            Some(raw) => {
                let h = std::fs::canonicalize(raw)
                    .ok()
                    .filter(|h| h.is_dir())
                    .ok_or(RuntimeError::LaunchFailed)?;
                validate_safe_path(&h)?;
                Some(h)
            }
            None if is_direct || project_root.is_some() => {
                return Err(RuntimeError::PermissionDenied)
            }
            None => None,
        };
        let home_ref = canon_home.as_deref();
        let read_only_workspace_root = match project_root.as_deref().filter(|_| !is_direct) {
            Some(p) => {
                let ok = resolve_authorized_project_root(p, kaya_root, home_ref)?;
                validate_safe_path(&ok)?;
                Some(ok)
            }
            None => None,
        };
        let writable = if trusted {
            req.writable_native_mode
        } else {
            is_direct
        };
        let allow_ext = req.allow_external_ecosystem && (trusted || writable);
        let merge_opts = EcosystemMergeOptions {
            endpoint: gateway_endpoint,
            wire_model: wire_model.to_owned(),
            memory_enabled: *enabled,
            kaya_root: kaya_root.clone(),
            project_root: project_root.clone(),
            effective_allow_external_ecosystem: allow_ext,
            writable_native_mode: writable,
        };
        let builder = if trusted {
            build_trusted_native_shared_config
        } else {
            build_native_shared_config
        };
        let s = builder(&merge_opts, req.user_codex_config.as_deref(), home_ref)?;
        let cli_override_args = build_native_cli_args(
            gateway_endpoint,
            wire_model,
            mode,
            trusted,
            allow_ext,
            &s.authorized_writable_roots,
        )?;
        let native_tmpdir = trusted
            .then(|| resolve_native_direct_tmpdir(kaya_root, home_ref))
            .transpose()?;
        let state = NativeLaunchState {
            isolation_mode: mode,
            trusted_native_direct: trusted,
            cli_override_args,
            authorized_writable_roots: s.authorized_writable_roots,
            read_only_workspace_root,
            user_config_fingerprint: s.user_config_fingerprint,
            native_user_home: is_direct.then_some(()).and(canon_home),
            native_tmpdir,
            desktop_env_snapshot: req.desktop_env_snapshot,
        };
        check_no_domain_overlap(&state, domain_root)?;
        let mut policy =
            Self::for_system_codex(program, domain_root, gateway_endpoint, wire_model, memory)?;
        check_no_domain_overlap(&state, &policy.domain_root)?;
        write_private_file(&policy.codex_home.join("config.toml"), &s.config_toml)?;
        policy.config_toml = s.config_toml;
        policy.native = state;
        Ok(policy)
    }

    /// 仅单测使用：复用全部校验、目录创建与 `0o600` 配置落盘逻辑，跳过 321 MiB 二进制哈希比对。
    #[cfg(test)]
    pub(crate) fn for_domain_for_test(
        binary: &Path,
        domain_root: &Path,
        gateway_endpoint: SocketAddr,
        wire_model: &str,
    ) -> Result<Self, RuntimeError> {
        let gateway_endpoint = validate_gateway_endpoint(gateway_endpoint)?;
        validate_wire_model(wire_model)?;
        if !domain_root.is_absolute() {
            return Err(RuntimeError::LaunchFailed);
        }
        let program_sha256 = pinned_private_sidecar_sha256()?;
        let program = std::fs::canonicalize(binary).map_err(|_| RuntimeError::SidecarMissing)?;
        Self::assemble(
            program,
            program_sha256,
            None,
            domain_root,
            gateway_endpoint,
            wire_model,
            None,
        )
    }

    fn assemble(
        program: PathBuf,
        program_sha256: String,
        source_identity: Option<SourceFileIdentity>,
        domain_root: &Path,
        gateway_endpoint: SocketAddr,
        wire_model: &str,
        memory: Option<SystemMemoryPolicy>,
    ) -> Result<Self, RuntimeError> {
        let system_codex = memory.is_some();
        let temporary = matches!(memory, Some(SystemMemoryPolicy::Temporary));
        validate_safe_path(&program)?;
        // 先核验并规范化域根目录，再逐级非递归核验/创建每个子目录，杜绝父目录符号链接逃逸。
        let canonical_root = ensure_domain_root(domain_root)?;
        #[cfg(unix)]
        let home_lock = match &memory {
            Some(SystemMemoryPolicy::Temporary) => {
                let lock = lock_system_codex_home(&canonical_root)?;
                register_system_codex_home(&canonical_root, &Default::default(), true)?;
                Some(Arc::new(lock))
            }
            Some(SystemMemoryPolicy::Shared {
                kaya_root,
                erasure_epoch,
                ..
            }) => {
                let lock = lock_shared_profile(kaya_root)?;
                let path = kaya_root.join("codex");
                reconcile_shared_home(&canonical_root, &path, *erasure_epoch)?;
                Some(Arc::new(lock))
            }
            None => None,
        };
        #[cfg(not(unix))]
        let _ = temporary;
        let work = ensure_isolated_subdir(&canonical_root, "work")?;
        let home = ensure_isolated_subdir(&work, "home")?;
        let mut thread_cwd = work.clone();
        let codex_home = if let Some(SystemMemoryPolicy::Shared {
            kaya_root,
            project_root,
            ..
        }) = &memory
        {
            let root = kaya_root
                .canonicalize()
                .map_err(|_| RuntimeError::LaunchFailed)?;
            thread_cwd = match project_root {
                Some(project) => {
                    let actual = project
                        .canonicalize()
                        .map_err(|_| RuntimeError::RouteRevoked)?;
                    if !actual.is_dir() || actual != *project {
                        return Err(RuntimeError::RouteRevoked);
                    }
                    actual
                }
                None => root.clone(),
            };
            validate_safe_path(&thread_cwd)?;
            ensure_isolated_subdir(&root, "codex")?
        } else {
            ensure_isolated_subdir(&home, "codex")?
        };
        let tmp = ensure_isolated_subdir(&work, "tmp")?;
        if system_codex {
            ensure_no_codex_auth_file(&codex_home)?;
        }

        let mut config_toml = build_config_toml(gateway_endpoint, wire_model, system_codex)?;
        let config_path = codex_home.join("config.toml");
        if system_codex {
            let enabled = matches!(
                memory,
                Some(SystemMemoryPolicy::Shared { enabled: true, .. })
            );
            apply_system_memory_config(enabled, wire_model, &mut config_toml);
        }
        write_private_file(&config_path, &config_toml)?;

        Ok(Self {
            #[cfg(unix)]
            temporary_home: temporary.then(|| canonical_root.clone()),
            program,
            program_sha256,
            source_identity,
            domain_root: canonical_root,
            work,
            thread_cwd,
            home,
            codex_home,
            tmp,
            gateway_endpoint,
            config_toml,
            system_codex,
            native: NativeLaunchState::default(),
            #[cfg(unix)]
            home_lock,
        })
    }

    pub(crate) fn exec_stage_parent(&self) -> PathBuf {
        self.domain_root.join("exec-stage")
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub(crate) fn is_system_codex(&self) -> bool {
        self.system_codex
    }

    pub(crate) fn has_shared_home(&self) -> bool {
        self.system_codex && !self.codex_home.starts_with(&self.work)
    }

    pub fn program_sha256(&self) -> &str {
        &self.program_sha256
    }

    pub fn work(&self) -> &Path {
        &self.work
    }

    pub fn codex_home(&self) -> &Path {
        &self.codex_home
    }

    pub fn tmp(&self) -> &Path {
        &self.tmp
    }
    pub fn thread_cwd(&self) -> &Path {
        &self.thread_cwd
    }
    pub fn is_trusted_native_direct(&self) -> bool {
        self.native.trusted_native_direct
    }

    pub fn gateway_endpoint(&self) -> SocketAddr {
        self.gateway_endpoint
    }

    pub fn config_toml(&self) -> &str {
        &self.config_toml
    }

    pub fn isolation_mode(&self) -> LaunchIsolationMode {
        self.native.isolation_mode
    }
    pub fn cli_override_args(&self) -> &[String] {
        &self.native.cli_override_args
    }
    pub fn authorized_writable_roots(&self) -> &[PathBuf] {
        &self.native.authorized_writable_roots
    }
    pub fn user_config_fingerprint(&self) -> Option<&str> {
        self.native.user_config_fingerprint.as_deref()
    }
    pub(crate) fn read_only_workspace_root(&self) -> Option<&Path> {
        self.native.read_only_workspace_root.as_deref()
    }

    /// 生成严格白名单子进程环境变量：`NativeDirect` 透传安全终端/工具链基线并剥离上游 LLM 密钥与代理；
    /// `TemporarySeatbelt`/`ReadOnlySeatbelt` 保持严格最小隔离环境。
    pub fn child_env(
        &self,
        gateway_token: &str,
    ) -> Result<Vec<(OsString, OsString)>, RuntimeError> {
        if self.native.isolation_mode == LaunchIsolationMode::NativeDirect {
            let user_home = self
                .native
                .native_user_home
                .as_deref()
                .ok_or(RuntimeError::LaunchFailed)?;
            if self.native.trusted_native_direct {
                let tmp = self.native.native_tmpdir.as_deref().unwrap_or(&self.tmp);
                return native_direct_env_with_snapshot(
                    std::env::vars_os(),
                    self.native.desktop_env_snapshot.as_deref(),
                    user_home,
                    &self.codex_home,
                    tmp,
                    gateway_token,
                );
            }
            return native_direct_env_from_iter(
                std::env::vars_os(),
                user_home,
                &self.codex_home,
                &self.tmp,
                gateway_token,
            );
        }
        validate_gateway_token(gateway_token)?;
        let mut env = vec![
            (OsString::from("HOME"), self.home.as_os_str().to_owned()),
            (
                OsString::from("CODEX_HOME"),
                self.codex_home.as_os_str().to_owned(),
            ),
            (OsString::from("TMPDIR"), self.tmp.as_os_str().to_owned()),
            (
                OsString::from("PATH"),
                OsString::from("/usr/bin:/bin:/usr/sbin:/sbin"),
            ),
            (
                OsString::from(PROD_GATEWAY_TOKEN_ENV),
                OsString::from(gateway_token),
            ),
        ];
        #[cfg(target_os = "macos")]
        if self.has_shared_home() {
            if let Some(git) = platform::memory_git() {
                let bin = git.parent().ok_or(RuntimeError::LaunchFailed)?;
                env.retain(|(name, _)| name != "PATH");
                env.push((
                    "PATH".into(),
                    format!("{}:/bin:/usr/bin", bin.display()).into(),
                ));
            }
            env.extend([
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
                ("GIT_ALLOW_PROTOCOL".into(), "".into()),
                ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ]);
        }
        Ok(env)
    }
}

/// 持有配置目录本身的 inode，改名/替换目录中的锁文件不释放跨实例互斥。
#[cfg(unix)]
fn lock_shared_profile(kaya_root: &Path) -> Result<std::fs::File, RuntimeError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(kaya_root)
        .map_err(|_| RuntimeError::LaunchFailed)?;
    let meta = lock.metadata().map_err(|_| RuntimeError::LaunchFailed)?;
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(RuntimeError::LaunchFailed);
    }
    lock.try_lock().map_err(|err| match err {
        std::fs::TryLockError::WouldBlock => RuntimeError::TurnInProgress,
        _ => RuntimeError::LaunchFailed,
    })?;
    Ok(lock)
}

pub(super) const SHARED_DOMAIN_DIR: &str = "shared";

/// 记忆和擦除代际只跟随本机 Kaya 数据根。登录身份仅用于鉴权，不参与目录选择。
pub(crate) fn desktop_runtime_root(
    kaya_root: &Path,
) -> Result<(PathBuf, PathBuf, PathBuf), RuntimeError> {
    if !kaya_root.is_absolute() {
        return Err(RuntimeError::LaunchFailed);
    }
    let root = ensure_domain_root(kaya_root)?;
    // 工作区可恢复任何旧文件。代际、锁和待导入问答必须使用同一宿主根，
    // 不从工作区复制控制文件，也不在宿主目录不可用时退回工作区。
    let home = root.parent().ok_or(RuntimeError::LaunchFailed)?;
    if root.file_name().is_none_or(|name| name != ".kaya") {
        return Err(RuntimeError::LaunchFailed);
    }
    let host = ensure_domain_root(&crate::agents::agent_host_root(home))?;
    let memory = ensure_isolated_subdir(&host, "codex-memory")?;
    // 原生 Home 的清理回执和启动暂存同样不得被工作区提前发布或回退。
    let domains = ensure_isolated_subdir(&memory, "domains")?;
    Ok((root, domains, memory))
}

#[cfg(unix)]
fn shared_home_epoch(domain: &Path) -> Result<Option<u64>, RuntimeError> {
    use crate::memory::scope::GLOBAL_SCOPE_KEY;
    match read_home_memory_epochs(domain)? {
        None => Ok(None),
        Some(epochs) if epochs.len() == 1 => epochs
            .get(GLOBAL_SCOPE_KEY)
            .copied()
            .map(Some)
            .ok_or(RuntimeError::SystemConfigUnverified),
        Some(_) => Err(RuntimeError::SystemConfigUnverified),
    }
}

/// 仅全局擦除可以清除共享数据。由调用方持配置锁，先清除旧来源，再发布新代际。
/// 崩溃后重做同一轮清理，迟到的旧请求不能覆盖新代际。
#[cfg(unix)]
fn reconcile_shared_home(domain: &Path, home: &Path, epoch: u64) -> Result<(), RuntimeError> {
    use crate::memory::scope::GLOBAL_SCOPE_KEY;
    use std::fs;
    let saved = shared_home_epoch(domain)?;
    if saved == Some(epoch) {
        return Ok(());
    }
    if saved.is_some_and(|old| old > epoch) {
        return Err(RuntimeError::RouteRevoked);
    }
    if saved.is_some() {
        match fs::symlink_metadata(&home) {
            Ok(meta) if meta.is_dir() => {
                fs::remove_dir_all(&home).map_err(|_| RuntimeError::LaunchFailed)?
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(RuntimeError::LaunchFailed),
        }
        remove_system_home_work_unlocked(domain)?;
    } else if epoch != 0 && home.try_exists().map_err(|_| RuntimeError::LaunchFailed)? {
        // 丢失归属信息时不能导入未确认来源，也不能直接删除未知目录。
        return Err(RuntimeError::SystemConfigUnverified);
    }
    let json = serde_json::to_string(&std::collections::BTreeMap::from([(
        GLOBAL_SCOPE_KEY,
        epoch,
    )]))
    .map_err(|_| RuntimeError::LaunchFailed)?;
    write_private_file(&domain.join(MEMORY_EPOCHS_FILE), &json)
}

#[cfg(unix)]
pub(super) fn erase_shared_home(
    root: &Path,
    kaya_root: &Path,
    epoch: u64,
) -> Result<(), RuntimeError> {
    let domain = root.join(SHARED_DOMAIN_DIR);
    if shared_home_epoch(&domain)?.is_some_and(|saved| saved >= epoch) {
        return Ok(());
    }
    let _guard = lock_shared_profile(kaya_root)?;
    let domain = ensure_isolated_subdir(root, SHARED_DOMAIN_DIR)?;
    let home = kaya_root.join("codex");
    // 标记丢失时不接管、不删除未知来源，只有 Home 也不存在才可发布已清空代际。
    if shared_home_epoch(&domain)?.is_none() {
        match std::fs::symlink_metadata(&home) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(RuntimeError::SystemConfigUnverified),
        }
    }
    reconcile_shared_home(&domain, &home, epoch)
}

#[cfg(unix)]
fn lock_system_codex_home(root: &Path) -> Result<std::fs::File, RuntimeError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("home.lock"))
        .map_err(|_| RuntimeError::LaunchFailed)?;
    let meta = lock.metadata().map_err(|_| RuntimeError::LaunchFailed)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(RuntimeError::LaunchFailed);
    }
    lock.try_lock().map_err(|err| match err {
        std::fs::TryLockError::WouldBlock => RuntimeError::TurnInProgress,
        _ => RuntimeError::LaunchFailed,
    })?;
    Ok(lock)
}

#[cfg(unix)]
const MEMORY_EPOCHS_FILE: &str = "memory-epochs.json";
#[cfg(unix)]
const RETIRED_HOME_FILE: &str = "home.retired";
#[cfg(unix)]
const TEMPORARY_HOME_FILE: &str = "home.temporary";

#[cfg(unix)]
fn has_home_marker(root: &Path, name: &str) -> Result<bool, RuntimeError> {
    match std::fs::symlink_metadata(root.join(name)) {
        Ok(meta) if meta.is_file() => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        _ => Err(RuntimeError::LaunchFailed),
    }
}

#[cfg(unix)]
fn read_home_memory_epochs(
    root: &Path,
) -> Result<Option<std::collections::BTreeMap<String, u64>>, RuntimeError> {
    let path = root.join(MEMORY_EPOCHS_FILE);
    match std::fs::symlink_metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(meta) if meta.is_file() && meta.len() <= 4096 => {}
        _ => return Err(RuntimeError::LaunchFailed),
    }
    let file = open_regular_file_nofollow(&path).map_err(|_| RuntimeError::LaunchFailed)?;
    serde_json::from_reader(file.take(4097))
        .map(Some)
        .map_err(|_| RuntimeError::LaunchFailed)
}

#[cfg(unix)]
fn register_system_codex_home(
    root: &Path,
    epochs: &std::collections::BTreeMap<String, u64>,
    temporary: bool,
) -> Result<(), RuntimeError> {
    match std::fs::symlink_metadata(root.join(RETIRED_HOME_FILE)) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => return Err(RuntimeError::RouteRevoked),
        Err(_) => return Err(RuntimeError::LaunchFailed),
    }
    let saved = read_home_memory_epochs(root)?;
    let temporary_marked = has_home_marker(root, TEMPORARY_HOME_FILE)?;
    if temporary {
        if saved.is_some() || !epochs.is_empty() {
            return Err(RuntimeError::LaunchFailed);
        }
        if !temporary_marked {
            write_private_file(&root.join(TEMPORARY_HOME_FILE), "temporary")?;
        }
        // 调用者持有原 home 锁：重启后也从空白临时工作区起跑。
        return remove_system_home_work_unlocked(root);
    }
    if temporary_marked {
        return Err(RuntimeError::LaunchFailed);
    }
    if let Some(saved) = saved {
        return (saved == *epochs)
            .then_some(())
            .ok_or(RuntimeError::LaunchFailed);
    }
    if !epochs.is_empty() {
        let json = serde_json::to_string(epochs).map_err(|_| RuntimeError::LaunchFailed)?;
        write_private_file(&root.join(MEMORY_EPOCHS_FILE), &json)?;
    }
    Ok(())
}

/// 仅清理明确落后于持久权威代际的本机副本。保留锁和撤权标记，防止迟到的旧请求重建目录。
#[cfg(unix)]
pub(super) fn erase_retired_system_codex_homes(root: &Path, scope: &str, epoch: u64) -> bool {
    visit_system_codex_homes(root, |dir| {
        let stale = read_home_memory_epochs(dir)?
            .and_then(|epochs| epochs.get(scope).copied())
            .is_some_and(|old| old < epoch);
        if stale {
            // 工作区的代际在首次启动时固定。先落撤权标记，让重启也能继续清理持锁目录。
            let marker = dir.join(RETIRED_HOME_FILE);
            if !std::fs::symlink_metadata(&marker).is_ok_and(|meta| meta.is_file()) {
                write_private_file(&marker, "retired")?;
            }
            remove_inactive_system_home_work(dir)?;
        }
        Ok(())
    })
}

#[cfg(unix)]
pub(super) fn reap_system_codex_homes(
    root: &Path,
    memory_root: Option<&Path>,
    desktop: bool,
) -> std::collections::BTreeMap<String, u64> {
    use crate::memory::lease::{validate_scope_key, ScopeAuthorityStore};
    use std::collections::BTreeMap;

    let mut authority_epochs = BTreeMap::new();
    let mut stale_scopes = BTreeMap::new();
    if let Some(memory_root) = memory_root.filter(|_| desktop) {
        use crate::memory::scope::GLOBAL_SCOPE_KEY;
        if let Ok(Some(current)) = ScopeAuthorityStore::read_existing(memory_root, GLOBAL_SCOPE_KEY)
        {
            let epoch = current.native_home_erasure_epoch;
            if epoch > 0
                && (!shared_home_epoch(&root.join(SHARED_DOMAIN_DIR))
                    .is_ok_and(|saved| saved.is_some_and(|old| old >= epoch))
                    || !crate::memory::shared::discard_erased(memory_root, epoch))
            {
                stale_scopes.insert(GLOBAL_SCOPE_KEY.to_owned(), epoch);
            }
        }
    }
    visit_system_codex_homes(root, |dir| {
        if has_home_marker(dir, RETIRED_HOME_FILE)? {
            return remove_inactive_system_home_work(dir);
        }
        if has_home_marker(dir, TEMPORARY_HOME_FILE)? {
            return remove_inactive_temporary_home_work(dir);
        }
        let Some(memory_root) = memory_root else {
            return Ok(());
        };
        for (scope, saved_epoch) in read_home_memory_epochs(dir)?.into_iter().flatten() {
            // 项目授权代际的 key 含路径分隔符，由 SQLite 撤权记录单独校验。
            if validate_scope_key(&scope).is_err() {
                continue;
            }
            let epoch = *authority_epochs.entry(scope.clone()).or_insert_with(|| {
                ScopeAuthorityStore::read_existing(memory_root, &scope)
                    .ok()
                    .flatten()
                    .map(|authority| authority.native_home_erasure_epoch)
            });
            if let Some(epoch) = epoch.filter(|epoch| *epoch > saved_epoch) {
                // 持久擦除已提交。进程若在写退休标记之前退出，在这里恢复清理。
                stale_scopes.insert(scope, epoch);
            }
        }
        Ok(())
    });
    stale_scopes
}

#[cfg(unix)]
fn remove_inactive_system_home_work(dir: &Path) -> Result<(), RuntimeError> {
    let lock = lock_system_codex_home(dir)?;
    let result = remove_system_home_work_unlocked(dir);
    // 该锁只保护本次清理，不交给 App Server。并发 fork 即使短时继承 FD，
    // 也不能让同一轮随后复核的清理误判为仍有工作区所有者。
    lock.unlock().map_err(|_| RuntimeError::LaunchFailed)?;
    result
}

#[cfg(unix)]
fn remove_inactive_temporary_home_work(dir: &Path) -> Result<(), RuntimeError> {
    let _lock = lock_system_codex_home(dir)?;
    if !has_home_marker(dir, TEMPORARY_HOME_FILE)? || read_home_memory_epochs(dir)?.is_some() {
        return Err(RuntimeError::LaunchFailed);
    }
    remove_system_home_work_unlocked(dir)
}

#[cfg(unix)]
fn remove_system_home_work_unlocked(dir: &Path) -> Result<(), RuntimeError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::{fs, io::ErrorKind};
    match fs::remove_dir_all(dir.join("work")) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(_) => return Err(RuntimeError::LaunchFailed),
    }
    let stage = dir.join("exec-stage");
    match fs::symlink_metadata(&stage) {
        Ok(meta) if meta.is_dir() => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        _ => return Err(RuntimeError::LaunchFailed),
    }
    // 崩溃留下的密封目录没有机会运行 StagedExecutable::drop。仅解封本用户的暂存目录。
    for entry in fs::read_dir(&stage).map_err(|_| RuntimeError::LaunchFailed)? {
        let entry = entry.map_err(|_| RuntimeError::LaunchFailed)?;
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let fd = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(entry.path())
            .map_err(|_| RuntimeError::LaunchFailed)?;
        if fd.metadata().map_err(|_| RuntimeError::LaunchFailed)?.uid()
            != unsafe { libc::geteuid() }
        {
            return Err(RuntimeError::LaunchFailed);
        }
        fd.set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|_| RuntimeError::LaunchFailed)?;
    }
    fs::remove_dir_all(stage).map_err(|_| RuntimeError::LaunchFailed)
}

#[cfg(unix)]
async fn reap_temporary_system_home(root: Option<PathBuf>) {
    if let Some(root) = root {
        // 释放后的目录可能已被另一实例锁定，定时回收会在其退出后再次检查。
        let _ =
            tokio::task::spawn_blocking(move || remove_inactive_temporary_home_work(&root)).await;
    }
}

#[cfg(unix)]
fn visit_system_codex_homes(
    root: &Path,
    mut visit: impl FnMut(&Path) -> Result<(), RuntimeError>,
) -> bool {
    use std::fs;
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Err(err) => return err.kind() == std::io::ErrorKind::NotFound,
        _ => return false,
    }
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) => return err.kind() == std::io::ErrorKind::NotFound,
    };
    let mut complete = true;
    for entry in entries {
        let Ok(entry) = entry else {
            complete = false;
            continue;
        };
        let name = entry.file_name();
        let Some(hash) = name.to_str().and_then(|name| name.strip_prefix("dom_")) else {
            continue;
        };
        if hash.len() != 32
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        complete &= visit(&entry.path()).is_ok();
    }
    complete
}

/// 预暂存完成的隔离 sidecar 启动句柄（尚未派生 OS 子进程，可安全取消）。
pub struct PreparedSidecarLaunch {
    command: Command,
    fork_denied_by_sandbox: bool,
    staged: Option<Arc<StagedExecutable>>,
    allowed_alt_paths: Vec<PathBuf>,
    auth_check_codex_home: Option<PathBuf>,
    cwd: String,
    #[cfg(unix)]
    home_lock: Option<Arc<std::fs::File>>,
    #[cfg(unix)]
    temporary_home: Option<PathBuf>,
}

impl fmt::Debug for PreparedSidecarLaunch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedSidecarLaunch")
            .field("fork_denied_by_sandbox", &self.fork_denied_by_sandbox)
            .field("has_staged", &self.staged.is_some())
            .finish_non_exhaustive()
    }
}

impl PreparedSidecarLaunch {
    /// 同步派生 OS 子进程并立即返回 `UnverifiedSidecarProcess`（`command.spawn()` 后零 `.await`），
    /// 让上层在进入任何异步校验之前就能立即安装取消安全回收守卫。
    pub fn spawn_sync(mut self) -> Result<UnverifiedSidecarProcess, RuntimeError> {
        self.command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        crate::process::no_window_tokio(&mut self.command);
        #[cfg(unix)]
        self.command.process_group(0);
        self.command.kill_on_drop(true);

        #[cfg(unix)]
        let (sentinel_read, sentinel_write) = {
            use std::os::fd::AsRawFd;
            let (read_fd, write_fd) = crate::process::verified_exec::create_sentinel_pipe()
                .map_err(|_| RuntimeError::LaunchFailed)?;
            let write_raw = write_fd.as_raw_fd();
            let home_lock_raw = self.home_lock.as_ref().map(|file| file.as_raw_fd());
            // SAFETY: `fcntl(F_SETFD, 0)` 为 POSIX async-signal-safe，仅对目标子进程清除写端 CLOEXEC。
            unsafe {
                self.command.pre_exec(move || {
                    if libc::fcntl(write_raw, libc::F_SETFD, 0) != 0 {
                        Err(std::io::Error::last_os_error())
                    } else if home_lock_raw.is_some_and(|fd| libc::fcntl(fd, libc::F_SETFD, 0) != 0)
                    {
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

        if let Some(ref staged) = self.staged {
            staged.verify_unchanged().map_err(map_stage_error)?;
        }
        for alt in &self.allowed_alt_paths {
            if let Some(parent) = alt.parent() {
                ensure_optional_dir_not_symlink(parent)?;
            }
        }
        if let Some(ref codex_home) = self.auth_check_codex_home {
            ensure_no_codex_auth_file(codex_home)?;
        }

        let child_res = self.command.spawn();
        #[cfg(unix)]
        drop(sentinel_write);

        let mut child = child_res.map_err(|_| RuntimeError::LaunchFailed)?;
        let pid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .filter(|&p| p > 0);
        let anchor = pid.and_then(|p| {
            let started_at = platform::identity_started_at(p);
            (started_at != 0).then_some(ProcessIdentity { pid: p, started_at })
        });
        let members = anchor.map(|a| vec![a]).unwrap_or_default();

        let stderr = Arc::new(Mutex::new(Vec::new()));
        let stderr_handle = child.stderr.take().and_then(|mut stderr_reader| {
            let stderr_buf = Arc::clone(&stderr);
            tokio::runtime::Handle::try_current().ok().map(|handle| {
                // 有界 1 MiB 缓存并持续排空至 EOF，防止子进程写满 stderr 管道卡死。
                handle.spawn(async move {
                    let mut chunk = [0u8; STDERR_CHUNK_BYTES];
                    loop {
                        match stderr_reader.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let mut guard = stderr_buf.lock();
                                if guard.len() < MAX_STDERR_BYTES {
                                    let room = MAX_STDERR_BYTES - guard.len();
                                    guard.extend_from_slice(&chunk[..n.min(room)]);
                                }
                            }
                        }
                    }
                })
            })
        });

        Ok(UnverifiedSidecarProcess {
            child: Some(child),
            pid,
            anchor,
            members,
            sentinel_read,
            fork_denied_by_sandbox: self.fork_denied_by_sandbox,
            staged: self.staged,
            allowed_alt_paths: self.allowed_alt_paths,
            cwd: self.cwd,
            stderr,
            stderr_handle,
            reclaimed: false,
            verified: false,
            #[cfg(unix)]
            temporary_home: self.temporary_home,
            #[cfg(all(test, target_os = "macos"))]
            fail_initial_tree_scan: false,
        })
    }
}

/// 已同步派生但尚未完成锚点等待/vnode 镜像复核的 sidecar 进程句柄：
/// 调用方可立即安装取消安全回收守卫，校验期间仅借用 `&mut self` 执行 `verify_in_place().await`，
/// 失败或取消时始终保有完整句柄以执行全 PGID / 子进程 / 哨兵管道 / 后代树回收。
pub struct UnverifiedSidecarProcess {
    child: Option<Child>,
    pid: Option<i32>,
    anchor: Option<ProcessIdentity>,
    members: Vec<ProcessIdentity>,
    sentinel_read: Option<SentinelReadEnd>,
    fork_denied_by_sandbox: bool,
    staged: Option<Arc<StagedExecutable>>,
    allowed_alt_paths: Vec<PathBuf>,
    cwd: String,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_handle: Option<JoinHandle<()>>,
    reclaimed: bool,
    verified: bool,
    #[cfg(unix)]
    temporary_home: Option<PathBuf>,
    #[cfg(all(test, target_os = "macos"))]
    fail_initial_tree_scan: bool,
}

impl fmt::Debug for UnverifiedSidecarProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnverifiedSidecarProcess")
            .field("pid", &self.pid)
            .field("anchor", &self.anchor)
            .field("reclaimed", &self.reclaimed)
            .field("stderr_bytes", &self.stderr.lock().len())
            .field("stderr", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl Drop for UnverifiedSidecarProcess {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_handle.take() {
            task.abort();
        }
        if !self.reclaimed {
            let anchor = self.anchor.or_else(|| {
                self.pid.and_then(|p| {
                    let s = platform::identity_started_at(p);
                    (s != 0).then_some(ProcessIdentity {
                        pid: p,
                        started_at: s,
                    })
                })
            });
            if let Some(anchor) = anchor {
                platform::kill_best_effort(anchor, &self.members);
            } else if let Some(mut child) = self.child.take() {
                let _ = child.start_kill();
            }
        }
    }
}

/// 受检初始进程树采样：任何扫描失败都必须原样传播，不得降级成「只含锚点」的已核验基线
/// ——那会让早期逃逸后代永久泄漏，并对外谎称整棵树已核验。
fn initial_tree_members(
    anchor: ProcessIdentity,
    scan: impl FnOnce(ProcessIdentity, bool) -> Result<Vec<ProcessIdentity>, RuntimeError>,
    fork_denied_by_sandbox: bool,
) -> Result<Vec<ProcessIdentity>, RuntimeError> {
    let members = scan(anchor, fork_denied_by_sandbox)?;
    if !members.contains(&anchor) {
        return Err(RuntimeError::ReclaimUnconfirmed);
    }
    Ok(members)
}

impl UnverifiedSidecarProcess {
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// 原地完成锚点就绪等待、暂存文件与运行镜像 vnode 复核及初始进程树采样；
    /// 任一 `.await` 点被取消时，`self` 仍完整持有子进程、哨兵读端与已采样锚点供外层回收。
    pub async fn verify_in_place(&mut self) -> Result<(), RuntimeError> {
        self.verified = false;
        let pid = self
            .pid
            .filter(|&p| p > 0)
            .ok_or(RuntimeError::LaunchFailed)?;
        let anchor = if let Some(existing) = self.anchor {
            existing
        } else {
            let Some(found) = wait_anchor_identity(pid).await else {
                return Err(RuntimeError::LaunchFailed);
            };
            self.anchor = Some(found);
            if !self.members.contains(&found) {
                self.members.push(found);
            }
            found
        };

        if let Some(ref staged) = self.staged {
            staged
                .verify_unchanged()
                .map_err(|_| RuntimeError::LaunchFailed)?;
            let staged_clone = Arc::clone(staged);
            let allowed_alt_paths = self.allowed_alt_paths.clone();
            let verify_res = tokio::task::spawn_blocking(move || {
                staged_clone.verify_spawned_image_vnode(pid, &allowed_alt_paths)
            })
            .await
            .map_err(|_| RuntimeError::LaunchFailed)?;
            verify_res.map_err(|_| RuntimeError::LaunchFailed)?;
            staged
                .verify_unchanged()
                .map_err(|_| RuntimeError::LaunchFailed)?;
        }

        if self.stderr_handle.is_none() {
            return Err(RuntimeError::LaunchFailed);
        }

        let members = initial_tree_members(
            anchor,
            |anchor, fork_denied_by_sandbox| {
                #[cfg(all(test, target_os = "macos"))]
                if self.fail_initial_tree_scan {
                    return Err(RuntimeError::LaunchFailed);
                }
                platform::tree_identities_checked(anchor, fork_denied_by_sandbox)
            },
            self.fork_denied_by_sandbox,
        )?;
        self.members = members;
        self.verified = true;
        Ok(())
    }

    /// 同步晋升为 `ManagedSidecarProcess`（零 `.await`）；未通过 `verify_in_place` 时返还 `self` 供完整回收。
    pub fn promote(mut self) -> Result<ManagedSidecarProcess, (RuntimeError, Self)> {
        let Some(anchor) = self
            .anchor
            .filter(|&anchor| self.verified && platform::identity_alive(anchor))
        else {
            return Err((RuntimeError::LaunchFailed, self));
        };
        let Some(mut child) = self.child.take() else {
            return Err((RuntimeError::LaunchFailed, self));
        };
        let Some(stderr_task) = self.stderr_handle.take() else {
            self.child = Some(child);
            return Err((RuntimeError::LaunchFailed, self));
        };
        let epoch = NEXT_SIDECAR_EPOCH.fetch_add(1, Ordering::SeqCst);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let members = std::mem::take(&mut self.members);
        let sentinel_read = self.sentinel_read.take();
        let staged = self.staged.take();
        let stderr = Arc::clone(&self.stderr);
        let fork_denied_by_sandbox = self.fork_denied_by_sandbox;
        self.reclaimed = true;

        Ok(ManagedSidecarProcess {
            anchor,
            members,
            child,
            stdin,
            stdout,
            stderr,
            stderr_task: Some(stderr_task),
            sentinel_read,
            fork_denied_by_sandbox,
            _staged: staged,
            state: StopState::Running,
            epoch,
            #[cfg(unix)]
            temporary_home: self.temporary_home.take(),
        })
    }

    /// 执行异步核验并同步晋升为 `ManagedSidecarProcess`；任何失败均将 `self` 原样返还给调用方做完整进程树回收。
    pub async fn verify_and_promote(
        mut self,
    ) -> Result<ManagedSidecarProcess, (RuntimeError, Self)> {
        if let Err(err) = self.verify_in_place().await {
            return Err((err, self));
        }
        self.promote()
    }

    /// 对未核验/核验失败/被取消的子进程执行完整 PGID / 子进程 / 哨兵管道 / 后代树有界回收。
    pub async fn reclaim(mut self) -> Result<(), RuntimeError> {
        let Some(mut child) = self.child.take() else {
            return Err(RuntimeError::ReclaimUnconfirmed);
        };
        // 关闭 stdin 并排空 stdout，避免子进程阻塞在管道写端。
        child.stdin.take();
        let stdout_drain = child.stdout.take().map(|mut stdout| {
            tokio::spawn(async move {
                let mut chunk = [0u8; STDERR_CHUNK_BYTES];
                loop {
                    match stdout.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            })
        });

        let anchor = self.anchor.or_else(|| {
            self.pid.and_then(|p| {
                let started_at = platform::identity_started_at(p);
                (started_at != 0).then_some(ProcessIdentity { pid: p, started_at })
            })
        });
        let reclaim_result = if let Some(anchor) = anchor {
            if !self.members.contains(&anchor) {
                self.members.push(anchor);
            }
            platform::reclaim_tree(
                anchor,
                &mut self.members,
                &mut child,
                self.sentinel_read.as_ref(),
                self.fork_denied_by_sandbox,
            )
            .await
        } else {
            platform::reclaim_unanchored(
                self.pid,
                &mut child,
                self.sentinel_read.as_ref(),
                self.fork_denied_by_sandbox,
            )
            .await
        };

        if let Some(task) = stdout_drain {
            task.abort();
        }
        if let Some(task) = self.stderr_handle.take() {
            let mut handle = task;
            if tokio::time::timeout(STDERR_SHUTDOWN_JOIN_TIMEOUT, &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }

        if reclaim_result.is_ok() {
            self.reclaimed = true;
            #[cfg(unix)]
            if self.temporary_home.is_some() {
                self.staged.take();
                reap_temporary_system_home(self.temporary_home.take()).await;
            }
        } else {
            // 保留 child 避免 Drop 提前失去引用；reclaimed 保持 false。
            self.child = Some(child);
        }
        reclaim_result
    }
}

/// 受管的隔离 sidecar 进程句柄：持有锚点身份、代次、stdio、哨兵管道、已密封暂存二进制与有界 stderr 排空任务。
pub struct ManagedSidecarProcess {
    anchor: ProcessIdentity,
    members: Vec<ProcessIdentity>,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_task: Option<JoinHandle<()>>,
    sentinel_read: Option<SentinelReadEnd>,
    fork_denied_by_sandbox: bool,
    _staged: Option<Arc<StagedExecutable>>,
    state: StopState,
    epoch: u64,
    #[cfg(unix)]
    temporary_home: Option<PathBuf>,
}

impl fmt::Debug for ManagedSidecarProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManagedSidecarProcess")
            .field("anchor", &self.anchor)
            .field("epoch", &self.epoch)
            .field("state", &self.state)
            .field("stderr_bytes", &self.stderr.lock().len())
            .field("stderr", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl Drop for ManagedSidecarProcess {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
        if self.state != StopState::Reaped {
            platform::kill_best_effort(self.anchor, &self.members);
        }
    }
}

/// 有界等待子进程 OS 锚点启动时间就绪（40 × 25ms = 1s）。
async fn wait_anchor_identity(pid: i32) -> Option<ProcessIdentity> {
    for _ in 0..ANCHOR_POLL_ATTEMPTS {
        let started_at = platform::identity_started_at(pid);
        if started_at != 0 {
            return Some(ProcessIdentity { pid, started_at });
        }
        tokio::time::sleep(ANCHOR_POLL_INTERVAL).await;
    }
    None
}

fn map_stage_error(err: StageExecError) -> RuntimeError {
    match err {
        StageExecError::Unsupported => RuntimeError::PlatformUnsupported,
        StageExecError::SourceMissing => RuntimeError::SidecarMissing,
        StageExecError::HardlinkRejected
        | StageExecError::HashMismatch
        | StageExecError::StockBinaryForbidden => RuntimeError::SidecarHashMismatch,
        StageExecError::StageIoFailed
        | StageExecError::Tampered
        | StageExecError::SpawnImageMismatch => RuntimeError::LaunchFailed,
    }
}

impl ManagedSidecarProcess {
    /// 阶段 1（可安全取消，尚未启动 App Server）：
    /// 将 `policy.program()` 经单次 `O_NOFOLLOW` 打开并克隆/复制到密封暂存目录（`0o500`），
    /// 校验快照摘要及官方发行签名，冻结测试入口沿用其独立摘要约束。
    pub async fn prepare_launch(
        policy: &SidecarLaunchPolicy,
        gateway_token: &str,
    ) -> Result<PreparedSidecarLaunch, RuntimeError> {
        if !platform_isolation_supported() {
            return Err(RuntimeError::PlatformUnsupported);
        }
        let system = policy.is_system_codex();
        let forbidden = (!system).then_some(OFFICIAL_STOCK_CODEX_SHA256);
        let expected_sha = if system {
            None
        } else {
            let sha = policy.program_sha256().to_string();
            if !is_lowercase_hex64(&sha) || forbidden == Some(sha.as_str()) {
                return Err(RuntimeError::SidecarHashMismatch);
            }
            Some(sha)
        };
        let source_identity = if system {
            Some(policy.source_identity.ok_or(RuntimeError::LaunchFailed)?)
        } else {
            None
        };
        let env = policy.child_env(gateway_token)?;
        // 数百 MiB 的暂存克隆与硬件流式哈希放到阻塞线程池，避免占住异步 worker。
        let program = policy.program().to_path_buf();
        let stage_parent = policy.exec_stage_parent();
        let expected_sha_for_stage = expected_sha.clone();
        #[cfg(unix)]
        let staging_home_lock = policy.home_lock.clone();
        let staged = tokio::task::spawn_blocking(move || {
            #[cfg(unix)]
            let _home_lock = staging_home_lock;
            let staged = if let Some(source_id) = source_identity {
                stage_verified_executable_matching_source(
                    &program,
                    &stage_parent,
                    "sidecar",
                    source_id,
                    None,
                )
                .map_err(map_stage_error)?
            } else {
                let sha = expected_sha_for_stage
                    .as_deref()
                    .ok_or(RuntimeError::SidecarHashMismatch)?;
                stage_verified_executable(&program, &stage_parent, "sidecar", sha, forbidden)
                    .map_err(map_stage_error)?
            };
            if system {
                // 始终对最终封存的只读克隆执行代码签名校验，闭合验签与执行对象窗口。
                verify_openai_signature(&staged)?;
            }
            Ok::<_, RuntimeError>(staged)
        })
        .await
        .map_err(|_| RuntimeError::LaunchFailed)??;

        if !is_lowercase_hex64(staged.sha256()) {
            return Err(RuntimeError::SidecarHashMismatch);
        }
        if let Some(expected_sha) = expected_sha {
            if staged.sha256() != expected_sha {
                return Err(RuntimeError::SidecarHashMismatch);
            }
        }
        staged.verify_unchanged().map_err(map_stage_error)?;
        let arg0_parent = policy.codex_home().join("tmp");
        ensure_optional_dir_not_symlink(&arg0_parent)?;
        let command = platform::spawn_command(policy, staged.path(), env)?;
        let allowed_alt_paths = vec![arg0_parent.join("arg0-macos")];
        Ok(PreparedSidecarLaunch {
            command,
            fork_denied_by_sandbox: !policy.has_shared_home(),
            staged: Some(Arc::new(staged)),
            allowed_alt_paths,
            auth_check_codex_home: policy
                .is_system_codex()
                .then(|| policy.codex_home().to_path_buf()),
            cwd: policy.thread_cwd.to_string_lossy().into_owned(),
            #[cfg(unix)]
            home_lock: policy.home_lock.clone(),
            #[cfg(unix)]
            temporary_home: policy.temporary_home.clone(),
        })
    }

    /// 在受控 OS 隔离下启动已核验的私有 sidecar 进程（组合 `prepare_launch` → `spawn_sync` →
    /// `verify_and_promote`，校验失败时执行完整进程树回收，回收未确认则返回 `ReclaimUnconfirmed`）。
    pub async fn launch(
        policy: &SidecarLaunchPolicy,
        gateway_token: &str,
    ) -> Result<Self, RuntimeError> {
        let prepared = Self::prepare_launch(policy, gateway_token).await?;
        let unverified = prepared.spawn_sync()?;
        match unverified.verify_and_promote().await {
            Ok(managed) => Ok(managed),
            Err((err, unverified)) => {
                if unverified.reclaim().await.is_err() {
                    return Err(RuntimeError::ReclaimUnconfirmed);
                }
                Err(err)
            }
        }
    }

    #[cfg(all(test, target_os = "macos"))]
    fn prepare_command_for_test(command: Command) -> PreparedSidecarLaunch {
        PreparedSidecarLaunch {
            command,
            fork_denied_by_sandbox: false,
            staged: None,
            allowed_alt_paths: Vec::new(),
            auth_check_codex_home: None,
            cwd: String::new(),
            #[cfg(unix)]
            home_lock: None,
            temporary_home: None,
        }
    }

    #[cfg(all(test, target_os = "macos"))]
    async fn spawn_prepared(command: Command) -> Result<Self, RuntimeError> {
        let unverified = Self::prepare_command_for_test(command).spawn_sync()?;
        match unverified.verify_and_promote().await {
            Ok(managed) => Ok(managed),
            Err((err, unverified)) => {
                if unverified.reclaim().await.is_err() {
                    return Err(RuntimeError::ReclaimUnconfirmed);
                }
                Err(err)
            }
        }
    }

    pub fn anchor(&self) -> ProcessIdentity {
        self.anchor
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn take_stdio(&mut self) -> Option<SidecarStdio> {
        match (self.stdin.take(), self.stdout.take()) {
            (Some(stdin), Some(stdout)) => Some(SidecarStdio { stdin, stdout }),
            _ => None,
        }
    }

    /// 有界停机与完整进程树回收（含 `setsid` 逃逸后代）：
    /// 1. `Running -> Draining` 并采样当前全进程树；
    /// 2. 关闭未取走的 stdin / 排空未取走的 stdout；
    /// 3. 调用平台 `reclaim_tree` 执行 EOF 排空 → `SIGTERM` → 有界轮询 → `SIGKILL`；
    /// 4. 仅当全部已登记身份经 OS 核验零存活时转为 `StopState::Reaped`，否则置 `Fault` 并返回 `ReclaimUnconfirmed`。
    pub async fn stop(mut self) -> Result<StopState, RuntimeError> {
        self.state = self.state.begin_stop()?;

        if !self.members.contains(&self.anchor) {
            self.members.push(self.anchor);
        }

        // 关闭输入端，通知对端优雅退出。
        self.stdin.take();
        // 若 stdout 尚未被上层取走，挂一个轻量排空任务避免子进程写阻塞。
        let stdout_drain = self.stdout.take().map(|mut stdout| {
            tokio::spawn(async move {
                let mut chunk = [0u8; STDERR_CHUNK_BYTES];
                loop {
                    match stdout.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            })
        });

        let reclaim_result = platform::reclaim_tree(
            self.anchor,
            &mut self.members,
            &mut self.child,
            self.sentinel_read.as_ref(),
            self.fork_denied_by_sandbox,
        )
        .await;

        if let Some(task) = stdout_drain {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            let mut handle = task;
            if tokio::time::timeout(STDERR_SHUTDOWN_JOIN_TIMEOUT, &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }

        match reclaim_result {
            Ok(()) => {
                let final_state = self.state.finish(true)?;
                self.state = final_state;
                #[cfg(unix)]
                if self.temporary_home.is_some() {
                    self._staged.take();
                    reap_temporary_system_home(self.temporary_home.take()).await;
                }
                Ok(final_state)
            }
            Err(err) => {
                self.state = self.state.finish(false).unwrap_or(StopState::Fault);
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::consumer_capability::PROD_CAPABILITY_PREFIX;

    const PINNED_PRIVATE_CODEX_SHA256: &str =
        "7207e8f19b88fa04a78b36e269d5b9c66e4359e54d0e0d2f38dac8977390aa7c";

    fn valid_prod_token() -> String {
        format!("{PROD_CAPABILITY_PREFIX}{}", "a".repeat(64))
    }

    fn loopback(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[test]
    fn verify_sidecar_binary_rejects_missing_and_mismatched_and_official_stock_hash() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-sidecar");
        assert_eq!(
            verify_sidecar_binary(&missing),
            Err(RuntimeError::SidecarMissing)
        );
        // 目录不是常规文件，同样必须返回 SidecarMissing。
        assert_eq!(
            verify_sidecar_binary(dir.path()),
            Err(RuntimeError::SidecarMissing)
        );

        // 任意篡改字节必须返回 SidecarHashMismatch。
        let tampered = dir.path().join("tampered-sidecar");
        std::fs::write(&tampered, b"not the pinned private codex-app-server binary").unwrap();
        assert_eq!(
            verify_sidecar_binary(&tampered),
            Err(RuntimeError::SidecarHashMismatch)
        );

        // 钉死私有 hash 与 artifact.json 一致，且绝不等于官方 stock codex hash。
        let pinned = pinned_private_sidecar_sha256().unwrap();
        assert_eq!(pinned, PINNED_PRIVATE_CODEX_SHA256);
        assert_ne!(pinned, OFFICIAL_STOCK_CODEX_SHA256);
    }

    #[cfg(unix)]
    #[test]
    fn verify_sidecar_binary_rejects_symlink_even_when_target_is_regular_file() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-sidecar");
        std::fs::write(&real, b"regular file behind a symlink").unwrap();
        let link = dir.path().join("linked-sidecar");
        symlink(&real, &link).unwrap();

        // 末级符号链接经 O_NOFOLLOW 打开即失败，绝不跟随到目标文件做哈希。
        assert_eq!(
            verify_sidecar_binary(&link),
            Err(RuntimeError::SidecarMissing)
        );
        // 对照：同一目标文件直接校验会走到哈希比较（证明上面的拒绝来自符号链接本身）。
        assert_eq!(
            verify_sidecar_binary(&real),
            Err(RuntimeError::SidecarHashMismatch)
        );

        // 指向目录的符号链接与悬空符号链接同样拒绝。
        let dir_link = dir.path().join("dir-link");
        symlink(dir.path(), &dir_link).unwrap();
        assert_eq!(
            verify_sidecar_binary(&dir_link),
            Err(RuntimeError::SidecarMissing)
        );
        let dangling = dir.path().join("dangling-link");
        symlink(dir.path().join("does-not-exist"), &dangling).unwrap();
        assert_eq!(
            verify_sidecar_binary(&dangling),
            Err(RuntimeError::SidecarMissing)
        );
    }

    #[cfg(unix)]
    #[test]
    fn verify_sidecar_binary_rejects_hardlink() {
        let dir = tempfile::tempdir().unwrap();
        let orig = dir.path().join("orig-sidecar");
        std::fs::write(&orig, b"sidecar-payload").unwrap();
        // 单硬链接可正常打开（随后再进入哈希校验）；创建第二个硬链接后在打开校验阶段即拒绝。
        assert!(open_regular_file_nofollow(&orig).is_ok());

        let hard = dir.path().join("hard-sidecar");
        std::fs::hard_link(&orig, &hard).unwrap();
        assert_eq!(
            open_regular_file_nofollow(&orig).err(),
            Some(RuntimeError::SidecarHashMismatch)
        );
        assert_eq!(
            open_regular_file_nofollow(&hard).err(),
            Some(RuntimeError::SidecarHashMismatch)
        );
        assert_eq!(
            verify_sidecar_binary(&orig),
            Err(RuntimeError::SidecarHashMismatch)
        );
        assert_eq!(
            verify_sidecar_binary(&hard),
            Err(RuntimeError::SidecarHashMismatch)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn launch_rehashes_binary_and_rejects_modification_after_policy_construction() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("sidecar-bin");
        std::fs::write(&binary, b"binary at policy construction time").unwrap();
        let policy = SidecarLaunchPolicy::for_domain_for_test(
            &binary,
            &dir.path().join("domain-rehash"),
            loopback(18426),
            "kaya/deepseek-v4.1-flash",
        )
        .unwrap();
        // 策略记录的是钉死摘要；构造后二进制被篡改。
        assert_eq!(
            policy.program_sha256(),
            pinned_private_sidecar_sha256().unwrap()
        );
        std::fs::write(&binary, b"tampered after policy construction").unwrap();

        let token = valid_prod_token();
        let res = ManagedSidecarProcess::launch(&policy, &token).await;
        let expected = if platform_isolation_supported() {
            RuntimeError::SidecarHashMismatch
        } else {
            RuntimeError::PlatformUnsupported
        };
        assert_eq!(res.err(), Some(expected));

        // 构造后被替换为符号链接（即便指向常规文件）同样在 launch 处 fail-closed。
        #[cfg(unix)]
        {
            let decoy = dir.path().join("decoy-bin");
            std::fs::write(&decoy, b"decoy").unwrap();
            std::fs::remove_file(&binary).unwrap();
            std::os::unix::fs::symlink(&decoy, &binary).unwrap();
            let res = ManagedSidecarProcess::launch(&policy, &token).await;
            let expected = if platform_isolation_supported() {
                RuntimeError::SidecarMissing
            } else {
                RuntimeError::PlatformUnsupported
            };
            assert_eq!(res.err(), Some(expected));
        }
    }

    #[test]
    fn launch_policy_writes_0600_config_without_credentials_and_clears_ambient_env() {
        let dir = tempfile::tempdir().unwrap();
        let domain_root = dir.path().join("domain-alpha");
        let binary = std::env::current_exe().unwrap();
        let policy = SidecarLaunchPolicy::for_domain_for_test(
            &binary,
            &domain_root,
            loopback(18421),
            "kaya/deepseek-v4.1-flash",
        )
        .unwrap();

        let toml_text = policy.config_toml();
        assert!(toml_text.contains("model = \"kaya/deepseek-v4.1-flash\""));
        assert!(toml_text.contains("model_provider = \"kaya_gateway\""));
        assert!(toml_text.contains("base_url = \"http://127.0.0.1:18421/v1\""));
        assert!(toml_text.contains("wire_api = \"responses\""));
        assert!(toml_text.contains("env_key = \"KAYA_CODEX_GATEWAY_TOKEN\""));
        assert!(toml_text.contains("requires_openai_auth = false"));
        assert!(toml_text.contains("request_max_retries = 1"));
        assert!(toml_text.contains("stream_max_retries = 0"));
        let config: toml::Value = toml::from_str(toml_text).unwrap();
        assert_eq!(
            config["features"]["unbounded_connection_retries"].as_bool(),
            Some(false)
        );
        assert_eq!(
            config["model_providers"][PROD_PROVIDER_ID]["capabilities"]["remote_compaction"]
                .as_str(),
            Some("unsupported")
        );
        assert!(!toml_text.contains(PROD_CAPABILITY_PREFIX));
        assert!(!toml_text.contains("api_key"));
        assert!(!toml_text.contains("fallback"));

        let config_path = policy.codex_home().join("config.toml");
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), toml_text);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&config_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "config.toml must be 0o600");
            let home_dir = policy.work().join("home");
            for d in [
                policy.work(),
                home_dir.as_path(),
                policy.codex_home(),
                policy.tmp(),
            ] {
                let dir_mode = std::fs::metadata(d).unwrap().permissions().mode() & 0o777;
                assert_eq!(dir_mode, 0o700, "isolated dir must be 0o700");
            }
        }

        let token = valid_prod_token();
        let env = policy.child_env(&token).unwrap();
        let keys: Vec<String> = env
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            keys,
            vec![
                "HOME",
                "CODEX_HOME",
                "TMPDIR",
                "PATH",
                PROD_GATEWAY_TOKEN_ENV
            ]
        );
        let lookup = |name: &str| {
            env.iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.to_string_lossy().into_owned())
                .unwrap()
        };
        assert!(lookup("HOME").starts_with(policy.work().to_str().unwrap()));
        assert_eq!(lookup("CODEX_HOME"), policy.codex_home().to_str().unwrap());
        assert_eq!(lookup("TMPDIR"), policy.tmp().to_str().unwrap());
        assert_eq!(lookup("PATH"), "/usr/bin:/bin:/usr/sbin:/sbin");
        assert_eq!(lookup(PROD_GATEWAY_TOKEN_ENV), token);

        // Debug 输出不得泄露 config_toml 原文、本机路径或 token。
        let debug_str = format!("{policy:?}");
        assert!(debug_str.contains("<redacted>"));
        assert!(!debug_str.contains("base_url"));
        assert!(!debug_str.contains("deepseek-v4.1-flash"));
        assert!(!debug_str.contains(PROD_CAPABILITY_PREFIX));
        assert!(!debug_str.contains(domain_root.to_str().unwrap()));
    }

    #[test]
    fn launch_policy_rejects_toml_injection_non_loopback_and_bad_token_shape() {
        let dir = tempfile::tempdir().unwrap();
        let domain_root = dir.path().join("domain-reject");
        let binary = std::env::current_exe().unwrap();

        // 相对 domain_root 拒绝。
        assert_eq!(
            SidecarLaunchPolicy::for_domain(
                &binary,
                Path::new("relative/domain"),
                loopback(18422),
                "kaya/model",
            )
            .err(),
            Some(RuntimeError::LaunchFailed)
        );

        // 非 IPv4 回环与 0 端口拒绝。
        for bad_endpoint in [
            SocketAddr::from(([192, 168, 1, 10], 8080)),
            SocketAddr::from(([0, 0, 0, 0], 8080)),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            "[::1]:8080".parse::<SocketAddr>().unwrap(),
        ] {
            assert_eq!(
                SidecarLaunchPolicy::for_domain(&binary, &domain_root, bad_endpoint, "kaya/model")
                    .err(),
                Some(RuntimeError::GatewayUnavailable)
            );
        }

        // TOML 注入 / 空值 / 控制字符 / 空白 / 引号 / 反斜杠全部拒绝。
        for bad_model in [
            "",
            "kaya/model with space",
            "kaya/model\ninjected = true",
            "kaya/model\rinjected",
            "kaya/model\"evil",
            "kaya/model\\evil",
            "kaya/model'evil",
            "kaya/model\tbad",
            "kaya/model\x00nul",
        ] {
            assert_eq!(
                SidecarLaunchPolicy::for_domain(&binary, &domain_root, loopback(18422), bad_model)
                    .err(),
                Some(RuntimeError::LaunchFailed),
                "wire_model must be rejected: {bad_model:?}"
            );
        }

        // 错误 token 形状全部拒绝（非 kayacp_ 前缀、大写 hex、长度不足、外部 CLI 前缀）。
        let policy = SidecarLaunchPolicy::for_domain_for_test(
            &binary,
            &domain_root,
            loopback(18422),
            "kaya/deepseek-v4.1-flash",
        )
        .unwrap();
        for bad_token in [
            "",
            "kayagw_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "kayap0_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "kayacp_short",
            &format!("{PROD_CAPABILITY_PREFIX}{}", "A".repeat(64)),
            &format!("{PROD_CAPABILITY_PREFIX}{}", "g".repeat(64)),
            &format!("{PROD_CAPABILITY_PREFIX}{}", "a".repeat(63)),
            &format!("{PROD_CAPABILITY_PREFIX}{}", "a".repeat(65)),
        ] {
            assert_eq!(
                policy.child_env(bad_token).err(),
                Some(RuntimeError::LaunchFailed),
                "bad token shape must be rejected"
            );
        }
    }

    #[test]
    fn stop_state_machine_enforces_valid_transitions() {
        assert_eq!(StopState::Running.begin_stop(), Ok(StopState::Draining));
        assert_eq!(StopState::Draining.finish(true), Ok(StopState::Reaped));
        assert_eq!(StopState::Draining.finish(false), Ok(StopState::Fault));

        // 任何非法越迁全部返回 Err。
        assert_eq!(
            StopState::Draining.begin_stop(),
            Err(RuntimeError::InternalError)
        );
        assert_eq!(
            StopState::Reaped.begin_stop(),
            Err(RuntimeError::InternalError)
        );
        assert_eq!(
            StopState::Fault.begin_stop(),
            Err(RuntimeError::InternalError)
        );
        assert_eq!(
            StopState::Running.finish(true),
            Err(RuntimeError::InternalError)
        );
        assert_eq!(
            StopState::Running.finish(false),
            Err(RuntimeError::InternalError)
        );
        assert_eq!(
            StopState::Reaped.finish(true),
            Err(RuntimeError::InternalError)
        );
        assert_eq!(
            StopState::Fault.finish(true),
            Err(RuntimeError::InternalError)
        );
    }

    #[test]
    fn sidecar_stdio_implements_transport_bounds_and_platform_gate_matches_target() {
        fn assert_stdio_bounds<T: AsyncRead + AsyncWrite + Unpin + Send>() {}
        assert_stdio_bounds::<SidecarStdio>();
        assert_eq!(
            platform_isolation_supported(),
            cfg!(all(target_os = "macos", target_arch = "aarch64"))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unsupported_platform_stubs_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let binary = std::env::current_exe().unwrap();
        let policy = SidecarLaunchPolicy::for_domain_for_test(
            &binary,
            dir.path(),
            loopback(18423),
            "kaya/deepseek-v4.1-flash",
        )
        .unwrap();
        let env = policy.child_env(&valid_prod_token()).unwrap();
        assert_eq!(
            codex_launch_unsupported::spawn_command(&policy, policy.program(), env).err(),
            Some(RuntimeError::PlatformUnsupported)
        );
        assert_eq!(codex_launch_unsupported::identity_started_at(1), 0);
        assert!(codex_launch_unsupported::tree_identities(1).is_empty());
        let anchor = ProcessIdentity {
            pid: 1,
            started_at: 1,
        };
        assert_eq!(
            codex_launch_unsupported::tree_identities_checked(anchor, true),
            Err(RuntimeError::PlatformUnsupported)
        );
        codex_launch_unsupported::kill_best_effort(anchor, &[anchor]);
        #[cfg(unix)]
        let mut child = Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn /usr/bin/true");
        #[cfg(windows)]
        let mut child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .expect("spawn cmd");
        let mut known = vec![anchor];
        assert_eq!(
            codex_launch_unsupported::reclaim_tree(anchor, &mut known, &mut child, None, false)
                .await,
            Err(RuntimeError::PlatformUnsupported)
        );
        assert_eq!(
            codex_launch_unsupported::reclaim_unanchored(Some(1), &mut child, None, false).await,
            Err(RuntimeError::PlatformUnsupported)
        );
        let _ = child.wait().await;
    }

    #[cfg(unix)]
    #[test]
    fn launch_policy_rejects_symlinked_isolated_subdirs_and_config_without_touching_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let binary = std::env::current_exe().unwrap();

        // 场景 1：复用 domain_root 时，work/home/codex 被替换为指向域外的符号链接。
        let outside_codex = dir.path().join("outside-codex");
        std::fs::create_dir(&outside_codex).unwrap();
        std::fs::set_permissions(&outside_codex, std::fs::Permissions::from_mode(0o755)).unwrap();
        let domain_a = dir.path().join("domain-a");
        std::fs::create_dir_all(domain_a.join("work/home")).unwrap();
        symlink(&outside_codex, domain_a.join("work/home/codex")).unwrap();

        assert_eq!(
            SidecarLaunchPolicy::for_domain_for_test(
                &binary,
                &domain_a,
                loopback(18425),
                "kaya/deepseek-v4.1-flash",
            )
            .err(),
            Some(RuntimeError::LaunchFailed)
        );
        assert!(
            !outside_codex.join("config.toml").exists(),
            "must never write config.toml through a symlinked codex dir"
        );
        assert_eq!(
            std::fs::metadata(&outside_codex)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "must never chmod symlink target dir"
        );

        // 场景 2：work/home 本身被替换为指向域外的符号链接。
        let outside_home = dir.path().join("outside-home");
        std::fs::create_dir(&outside_home).unwrap();
        std::fs::set_permissions(&outside_home, std::fs::Permissions::from_mode(0o755)).unwrap();
        let domain_b = dir.path().join("domain-b");
        std::fs::create_dir_all(domain_b.join("work")).unwrap();
        symlink(&outside_home, domain_b.join("work/home")).unwrap();

        assert_eq!(
            SidecarLaunchPolicy::for_domain_for_test(
                &binary,
                &domain_b,
                loopback(18425),
                "kaya/deepseek-v4.1-flash",
            )
            .err(),
            Some(RuntimeError::LaunchFailed)
        );
        assert!(!outside_home.join("codex").exists());
        assert_eq!(
            std::fs::metadata(&outside_home)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        // 场景 3：work/tmp 被替换为指向域外的符号链接。
        let outside_tmp = dir.path().join("outside-tmp");
        std::fs::create_dir(&outside_tmp).unwrap();
        std::fs::set_permissions(&outside_tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let domain_c = dir.path().join("domain-c");
        std::fs::create_dir_all(domain_c.join("work/home/codex")).unwrap();
        symlink(&outside_tmp, domain_c.join("work/tmp")).unwrap();

        assert_eq!(
            SidecarLaunchPolicy::for_domain_for_test(
                &binary,
                &domain_c,
                loopback(18425),
                "kaya/deepseek-v4.1-flash",
            )
            .err(),
            Some(RuntimeError::LaunchFailed)
        );
        assert_eq!(
            std::fs::metadata(&outside_tmp)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        // 场景 4：config.toml 文件自身被替换为指向域外文件的符号链接。
        let outside_file = dir.path().join("outside-secret.toml");
        std::fs::write(&outside_file, "untouched").unwrap();
        std::fs::set_permissions(&outside_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let domain_d = dir.path().join("domain-d");
        std::fs::create_dir_all(domain_d.join("work/home/codex")).unwrap();
        symlink(&outside_file, domain_d.join("work/home/codex/config.toml")).unwrap();

        assert_eq!(
            SidecarLaunchPolicy::for_domain_for_test(
                &binary,
                &domain_d,
                loopback(18425),
                "kaya/deepseek-v4.1-flash",
            )
            .err(),
            Some(RuntimeError::LaunchFailed)
        );
        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "untouched");
        assert_eq!(
            std::fs::metadata(&outside_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }

    #[test]
    fn for_domain_rejects_missing_or_mismatched_binary_before_creating_domain_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let domain_root = dir.path().join("uncreated-domain");
        let missing = dir.path().join("missing-binary");
        assert_eq!(
            SidecarLaunchPolicy::for_domain(
                &missing,
                &domain_root,
                loopback(18424),
                "kaya/deepseek-v4.1-flash",
            )
            .err(),
            Some(RuntimeError::SidecarMissing)
        );
        assert!(
            !domain_root.exists(),
            "missing binary must fail before creating domain directories"
        );

        let wrong = dir.path().join("wrong-binary");
        std::fs::write(&wrong, b"fake official codex").unwrap();
        assert_eq!(
            SidecarLaunchPolicy::for_domain(
                &wrong,
                &domain_root,
                loopback(18424),
                "kaya/deepseek-v4.1-flash",
            )
            .err(),
            Some(RuntimeError::SidecarHashMismatch)
        );
        assert!(
            !domain_root.exists(),
            "hash mismatch must fail before creating domain directories"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn managed_process_lifecycle_reaps_stubborn_tree_and_setsid_descendant() {
        // 场景 A：子进程忽略 SIGTERM 并拉起进程组内子 sleeper，验证 stop() 升级 SIGKILL 后完整回收。
        let mut stubborn_cmd = Command::new("/bin/sh");
        stubborn_cmd
            .arg("-c")
            .arg("trap '' TERM; /bin/sleep 60 & wait");
        let mut proc_a = ManagedSidecarProcess::spawn_prepared(stubborn_cmd)
            .await
            .expect("spawn stubborn tree");
        assert!(proc_a.anchor().pid > 0);
        assert!(proc_a.anchor().started_at > 0);
        assert!(proc_a.epoch() > 0);
        let proc_debug = format!("{proc_a:?}");
        assert!(proc_debug.contains("<redacted>"));
        // take_stdio 仅第一次返回 Some，第二次返回 None。
        let stdio = proc_a.take_stdio();
        assert!(stdio.is_some());
        assert!(proc_a.take_stdio().is_none());
        drop(stdio);
        // 给 shell 一点时间拉起子 sleep。
        tokio::time::sleep(Duration::from_millis(120)).await;
        let snapshot_a = codex_launch_macos::tree_identities(proc_a.anchor().pid);
        assert!(
            snapshot_a.len() >= 2,
            "expected parent + child sleeper in tree"
        );
        let state = proc_a.stop().await.expect("reap stubborn process tree");
        assert_eq!(state, StopState::Reaped);
        for id in snapshot_a {
            assert!(
                !codex_launch_macos::identity_alive(id),
                "all members must be dead after stop()"
            );
        }

        // 场景 B：孙进程通过 setsid() 脱离原进程组，验证 tree_identities + reclaim_tree 精确单杀并回收。
        let mut setsid_cmd = Command::new("/usr/bin/perl");
        setsid_cmd.arg("-MPOSIX=setsid").arg("-e").arg(
            "my $p = fork(); if (defined($p) && $p == 0) { setsid(); exec('/bin/sleep', '60'); exit 1; } sleep 60;",
        );
        let proc_b = ManagedSidecarProcess::spawn_prepared(setsid_cmd)
            .await
            .expect("spawn setsid tree");
        let mut snapshot_b = Vec::new();
        for _ in 0..40 {
            snapshot_b = codex_launch_macos::tree_identities(proc_b.anchor().pid);
            if snapshot_b.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            snapshot_b.len() >= 2,
            "expected anchor + setsid descendant before stop()"
        );
        let state_b = proc_b.stop().await.expect("reap setsid escaped tree");
        assert_eq!(state_b, StopState::Reaped);
        for id in snapshot_b {
            assert!(
                !codex_launch_macos::identity_alive(id),
                "setsid-escaped descendant must be dead after stop()"
            );
        }
    }

    #[test]
    fn build_config_toml_explicitly_disables_unmanaged_native_memories() {
        let ep: SocketAddr = "127.0.0.1:43123".parse().unwrap();
        let toml_text = build_config_toml(ep, "kaya/gpt-4.1-mini", false).unwrap();
        let parsed: toml::Value = toml::from_str(&toml_text).unwrap();
        assert_eq!(parsed["features"]["memories"].as_bool(), Some(false));
        assert_eq!(
            parsed["features"]["unbounded_connection_retries"].as_bool(),
            Some(false)
        );
        assert_eq!(
            parsed["memories"]["generate_memories"].as_bool(),
            Some(false)
        );
        assert_eq!(parsed["memories"]["use_memories"].as_bool(), Some(false));

        let system = build_config_toml(ep, "kaya/gpt-4.1-mini", true).unwrap();
        let system: toml::Value = toml::from_str(&system).unwrap();
        assert!(system["features"].get("memories").is_none());
        assert!(system.get("memories").is_none());
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test(flavor = "current_thread")]
    async fn system_codex_checks_the_actual_launch_image_even_if_the_digest_matches() {
        let temp = tempfile::tempdir().unwrap();
        let program = temp.path().join("codex");
        let contents = b"not a signed codex";
        std::fs::write(&program, contents).unwrap();
        let source_identity =
            SourceFileIdentity::from_metadata(&std::fs::symlink_metadata(&program).unwrap());
        let policy = SidecarLaunchPolicy::assemble(
            program,
            format!("{:x}", Sha256::digest(contents)),
            source_identity,
            &temp.path().join("domain"),
            loopback(18426),
            "kaya/test",
            Some(SystemMemoryPolicy::Temporary),
        )
        .unwrap();
        let err = ManagedSidecarProcess::prepare_launch(&policy, &valid_prod_token())
            .await
            .unwrap_err();
        assert_eq!(err, RuntimeError::SidecarHashMismatch);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn system_codex_rejects_an_unsigned_version_spoof_before_executing_it() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("ran");
        let program = temp.path().join("codex");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\ntouch '{}'\necho 'codex-cli 0.177.1'\n",
                marker.display()
            ),
        )
        .unwrap();
        assert_eq!(
            verify_system_codex(&program),
            Err(RuntimeError::SidecarHashMismatch)
        );
        assert!(!marker.exists());
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    #[ignore = "需要安装已验证的官方 Codex，仅操作测试临时目录"]
    fn system_codex_policy_refuses_a_replaced_source_even_with_the_same_approved_digest() {
        let temp = tempfile::tempdir().unwrap();
        let installed = resolve_system_codex().unwrap();
        let binary = temp.path().join("codex");
        let replacement = temp.path().join("codex-next");
        std::fs::copy(&installed, &binary).unwrap();
        std::fs::copy(&installed, &replacement).unwrap();
        let selected = SystemCodexProgram::from_metadata(
            binary.clone(),
            &std::fs::symlink_metadata(&binary).unwrap(),
        )
        .unwrap();
        let approved = selected.verify_digest().unwrap();
        std::fs::rename(replacement, &binary).unwrap();
        assert_eq!(verify_system_codex(&binary).unwrap().1, approved);

        let domain = temp.path().join("domain");
        let refused = SidecarLaunchPolicy::for_system_codex(
            &selected,
            &domain,
            loopback(18426),
            "kaya/deepseek-v4.1-flash",
            SystemMemoryPolicy::Temporary,
        );
        assert_eq!(refused.err(), Some(RuntimeError::LaunchFailed));
        assert!(!domain.exists());
    }

    #[test]
    fn system_codex_uses_kaya_preferences_and_current_model_for_both_memory_stages() {
        for enabled in [true, false] {
            let mut config =
                build_config_toml("127.0.0.1:43123".parse().unwrap(), "kaya/test", true).unwrap();
            apply_system_memory_config(enabled, "kaya/test", &mut config);
            let config: toml::Value = toml::from_str(&config).unwrap();
            assert_eq!(config["model_provider"].as_str(), Some(PROD_PROVIDER_ID));
            assert_eq!(config["features"]["memories"].as_bool(), Some(enabled));
            assert_eq!(config["memories"]["use_memories"].as_bool(), Some(enabled));
            assert_eq!(
                config["memories"]["generate_memories"].as_bool(),
                Some(enabled)
            );
            for key in ["extract_model", "consolidation_model"] {
                assert_eq!(config["memories"][key].as_str(), Some("kaya/test"));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn system_codex_does_not_skip_the_npm_platform_package_selected_by_the_shim() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("@openai/codex");
        let launcher = package.join("bin/codex.js");
        std::fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        std::fs::write(&launcher, "").unwrap();
        let vendor = "vendor/aarch64-apple-darwin/bin/codex";
        let hoisted = package.with_file_name("codex-darwin-arm64");
        let binary = hoisted.join(vendor);
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(hoisted.join("package.json"), "{}").unwrap();
        std::fs::write(&binary, "").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_codex_launcher(&launcher).unwrap(),
            binary.canonicalize().unwrap()
        );
        let nested = package.join("node_modules/@openai/codex-darwin-arm64");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("package.json"), "{}").unwrap();
        assert_eq!(
            resolve_codex_launcher(&launcher),
            Err(RuntimeError::SidecarHashMismatch)
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn workspace_completion_marker_cannot_skip_offline_erasure() {
        use crate::memory::{
            lease::ScopeAuthorityStore,
            scope::GLOBAL_SCOPE_KEY,
            shared::{MemoryOrigin, SharedTurnMemory},
        };
        let tmp = tempfile::tempdir().unwrap();
        let (root, domains, control) = desktop_runtime_root(&tmp.path().join(".kaya")).unwrap();
        let domain = ensure_isolated_subdir(&domains, SHARED_DOMAIN_DIR).unwrap();
        let home = root.join("codex");
        reconcile_shared_home(&domain, &home, 0).unwrap();
        std::fs::create_dir_all(home.join("memories_v2")).unwrap();
        let file = home.join("memories_v2/memory_summary.md");
        std::fs::write(&file, "old summary").unwrap();
        let legacy = root.join("codex-runtime/chat/domains/shared");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join(MEMORY_EPOCHS_FILE), r#"{"explicit-global":1}"#).unwrap();
        let epoch = ScopeAuthorityStore::open_or_init(&control, GLOBAL_SCOPE_KEY)
            .unwrap()
            .advance(true)
            .unwrap()
            .native_home_erasure_epoch;
        let (_, domains, control) = desktop_runtime_root(&root).unwrap();
        let fresh = SharedTurnMemory::capture(&root, MemoryOrigin::Im).unwrap();
        assert!(fresh.context(crate::llm::locale::Locale::En).is_none());
        assert_eq!(
            reap_system_codex_homes(&domains, Some(&control), true).get(GLOBAL_SCOPE_KEY),
            Some(&epoch)
        );
        erase_shared_home(&domains, &root, epoch).unwrap();
        assert!(!file.exists());
        assert!(reap_system_codex_homes(&domains, Some(&control), true).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn missing_shared_epoch_does_not_claim_that_existing_rollouts_are_erased() {
        use crate::memory::lease::ScopeAuthorityStore;
        use crate::memory::scope::GLOBAL_SCOPE_KEY;
        let profile = tempfile::tempdir().unwrap();
        let (kaya, domains, memory) = desktop_runtime_root(&profile.path().join(".kaya")).unwrap();
        let home = kaya.join("codex");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("rollout"), "prior source").unwrap();
        let state = ScopeAuthorityStore::open_or_init(&memory, GLOBAL_SCOPE_KEY)
            .unwrap()
            .advance(true)
            .unwrap();
        let epoch = state.native_home_erasure_epoch;
        assert_eq!(
            erase_shared_home(&domains, &kaya, epoch),
            Err(RuntimeError::SystemConfigUnverified)
        );
        assert_eq!(
            reap_system_codex_homes(&domains, Some(&memory), true).get(GLOBAL_SCOPE_KEY),
            Some(&epoch)
        );
        assert!(home.join("rollout").exists());
        std::fs::remove_dir_all(&home).unwrap();
        erase_shared_home(&domains, &kaya, epoch).unwrap();
        assert!(reap_system_codex_homes(&domains, Some(&memory), true).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn shared_profile_excludes_other_routes_and_never_purges_on_project_revocation() {
        let profile = tempfile::tempdir().unwrap();
        let kaya = profile.path().canonicalize().unwrap();
        let root = kaya.join("codex-runtime/system-domains");
        let domain = root.join(SHARED_DOMAIN_DIR);
        let policy = |model: &str, epoch, enabled| {
            SidecarLaunchPolicy::assemble(
                PathBuf::from("/bin/sh"),
                "a".repeat(64),
                None,
                &domain,
                loopback(12341),
                model,
                Some(SystemMemoryPolicy::Shared {
                    kaya_root: kaya.clone(),
                    project_root: None,
                    erasure_epoch: epoch,
                    enabled,
                }),
            )
        };
        let first = policy("kaya/a", 0, true).unwrap();
        assert_eq!(first.codex_home(), kaya.join("codex"));
        assert_eq!(first.thread_cwd, kaya);
        let marker = first.codex_home().join("synthetic");
        std::fs::write(&marker, "keep").unwrap();
        let config = first.codex_home().join("config.toml");
        let initial = std::fs::read(&config).unwrap();
        assert_eq!(
            policy("kaya/b", 0, false).unwrap_err(),
            RuntimeError::TurnInProgress
        );
        assert_eq!(std::fs::read(&config).unwrap(), initial);
        assert!(erase_retired_system_codex_homes(
            &root,
            "project-authorization/a",
            2
        ));
        assert_eq!(
            erase_shared_home(&root, &kaya, 3),
            Err(RuntimeError::TurnInProgress)
        );
        assert!(marker.is_file());
        drop(first);
        let second = policy("kaya/b", 0, false).unwrap();
        assert!(second.config_toml().contains("use_memories = false"));
        assert!(!second.config_toml().contains("kaya/a"));
        drop(second);
        assert!(marker.is_file());
        erase_shared_home(&root, &kaya, 3).unwrap();
        assert!(!marker.exists());
        assert_eq!(
            policy("kaya/a", 0, true).unwrap_err(),
            RuntimeError::RouteRevoked
        );
        drop(policy("kaya/b", 3, true).unwrap());
        std::fs::write(&marker, "new").unwrap();
        erase_shared_home(&root, &kaya, 3).unwrap();
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "new");
    }

    #[cfg(unix)]
    #[test]
    fn system_home_erasure_waits_for_the_owner_and_keeps_new_and_other_scopes() {
        let root = tempfile::tempdir().unwrap();
        let fixture = |id, scope: &str, epoch| {
            let path = root.path().join(format!("dom_{id:032x}"));
            std::fs::create_dir_all(path.join("work/home/codex/memories_v2")).unwrap();
            let path = ensure_domain_root(&path).unwrap();
            std::fs::write(
                path.join("work/home/codex/memories_v2/memory_summary.md"),
                "synthetic",
            )
            .unwrap();
            let epochs = std::collections::BTreeMap::from([(scope.into(), epoch)]);
            register_system_codex_home(&path, &epochs, false).unwrap();
            (path, epochs)
        };
        let (old, old_epochs) = fixture(1, "project-a", 1);
        let (current, _) = fixture(2, "project-a", 2);
        let (other, _) = fixture(3, "project-b", 1);
        let live_owner = lock_system_codex_home(&old).unwrap();
        assert!(!erase_retired_system_codex_homes(
            root.path(),
            "project-a",
            2
        ));
        assert!(old.join("work").exists());
        assert!(old.join(RETIRED_HOME_FILE).is_file());
        reap_system_codex_homes(root.path(), None, false);
        assert!(old.join("work").exists());
        drop(live_owner);
        // 模拟重启后的清理：没有上一次的作用域或代际内存状态。
        reap_system_codex_homes(root.path(), None, false);
        assert!(!old.join("work").exists());
        assert!(current.join("work").exists());
        assert!(other.join("work").exists());
        assert_eq!(
            register_system_codex_home(&old, &old_epochs, false),
            Err(RuntimeError::RouteRevoked)
        );
    }

    #[cfg(unix)]
    #[test]
    fn temporary_home_is_cleaned_on_restart_and_skips_live_and_persistent_homes() {
        use std::collections::BTreeMap;
        use std::os::unix::fs::PermissionsExt;

        let dirs = tempfile::tempdir().unwrap();
        let temp = ensure_domain_root(&dirs.path().join(format!("dom_{:032x}", 1))).unwrap();
        let persistent = ensure_domain_root(&dirs.path().join(format!("dom_{:032x}", 2))).unwrap();
        let lease = lock_system_codex_home(&temp).unwrap();
        register_system_codex_home(&temp, &BTreeMap::new(), true).unwrap();
        let work = temp.join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::write(work.join("runtime.log"), "temporary probe").unwrap();
        let sealed = temp.join("exec-stage/sidecar_0");
        std::fs::create_dir_all(&sealed).unwrap();
        std::fs::write(sealed.join("bin"), "staged probe").unwrap();
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o500)).unwrap();

        let persistent_lock = lock_system_codex_home(&persistent).unwrap();
        register_system_codex_home(&persistent, &BTreeMap::from([("scope".into(), 1)]), false)
            .unwrap();
        std::fs::create_dir(persistent.join("work")).unwrap();
        drop(persistent_lock);
        reap_system_codex_homes(dirs.path(), None, false);
        assert!(work.join("runtime.log").is_file());
        assert!(sealed.join("bin").is_file());

        drop(lease);
        reap_system_codex_homes(dirs.path(), None, false);
        assert!(!work.exists());
        assert!(!temp.join("exec-stage").exists());
        assert!(persistent.join("work").is_dir());
        let _lease = lock_system_codex_home(&temp).unwrap();
        assert_eq!(
            register_system_codex_home(&temp, &BTreeMap::new(), false),
            Err(RuntimeError::LaunchFailed)
        );

        // 即使上个进程异常退出且回收任务尚未跑过，下一次启动也必须清空旧文件。
        std::fs::create_dir(&work).unwrap();
        register_system_codex_home(&temp, &BTreeMap::new(), true).unwrap();
        assert!(!work.exists());
    }

    #[test]
    fn initial_tree_scan_failure_is_propagated_without_anchor_fallback() {
        let anchor = ProcessIdentity {
            pid: 4242,
            started_at: 7,
        };
        // 扫描失败必须原样传播：降级成「只含锚点」会把未核验的树当作已核验基线，
        // 让早期逃逸后代永久泄漏。
        assert_eq!(
            initial_tree_members(anchor, |_, _| Err(RuntimeError::ReclaimUnconfirmed), false)
                .unwrap_err(),
            RuntimeError::ReclaimUnconfirmed
        );
        assert_eq!(
            initial_tree_members(anchor, |a, _| Ok(vec![a]), false).unwrap(),
            vec![anchor]
        );
        let other = ProcessIdentity {
            pid: 1,
            started_at: 1,
        };
        assert_eq!(
            initial_tree_members(anchor, |_, _| Ok(vec![other]), true).unwrap_err(),
            RuntimeError::ReclaimUnconfirmed,
            "启动核验必须拒绝缺少原锚点的回收快照"
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn initial_tree_scan_failure_blocks_promotion_and_keeps_reclaimable_handle() {
        let spawn = || {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c").arg("trap '' TERM; /bin/sleep 60 & wait");
            ManagedSidecarProcess::prepare_command_for_test(cmd)
                .spawn_sync()
                .expect("sync spawn must succeed")
        };

        let baseline = spawn();
        // 注入初始扫描失败：不得晋升，且句柄必须原样返还供完整回收。
        let mut unverified = spawn();
        let pid = unverified
            .pid
            .expect("pid must be present after spawn_sync");
        let poll_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let snapshot = loop {
            let ids = codex_launch_macos::tree_identities(pid);
            let has_anchor = ids.iter().any(|id| id.pid == pid);
            let has_descendant = ids.iter().any(|id| id.pid != pid);
            if has_anchor && has_descendant {
                break ids;
            }
            if tokio::time::Instant::now() >= poll_deadline {
                unverified.reclaim().await.ok();
                if let Ok(managed) = baseline.verify_and_promote().await {
                    let _ = managed.stop().await;
                }
                panic!(
                    "expected anchor (pid={pid}) and descendant in tree_identities before timeout, got {ids:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        };
        assert!(
            snapshot.iter().any(|id| id.pid == pid),
            "snapshot must include anchor pid={pid}"
        );
        assert!(
            snapshot.iter().any(|id| id.pid != pid),
            "snapshot must include at least one descendant"
        );
        for &id in &snapshot {
            assert!(
                codex_launch_macos::identity_alive(id),
                "captured identity {id:?} must be alive before reclaim()"
            );
        }
        unverified.fail_initial_tree_scan = true;
        // 故障开启期间，另一个实例仍须照常核验。
        let baseline_outcome = baseline.verify_and_promote().await;
        let outcome = unverified.verify_and_promote().await;
        let (err, unverified) = outcome.expect_err("初始进程树扫描失败不得晋升");
        assert_eq!(err, RuntimeError::LaunchFailed);
        unverified
            .reclaim()
            .await
            .expect("核验失败后必须仍能完整回收进程树");
        for id in snapshot {
            assert!(
                !codex_launch_macos::identity_alive(id),
                "扫描失败路径不得泄漏后代"
            );
        }
        let managed = match baseline_outcome {
            Ok(managed) => managed,
            Err((err, unverified)) => {
                unverified.reclaim().await.expect("baseline reclaim");
                panic!("扫描故障不应影响其他实例：{err:?}");
            }
        };
        assert_eq!(
            managed.stop().await.expect("baseline stop"),
            StopState::Reaped
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn unverified_sync_spawn_reclaims_stubborn_process_tree_and_sentinel() {
        let mut stubborn_cmd = Command::new("/bin/sh");
        stubborn_cmd
            .arg("-c")
            .arg("trap '' TERM; /bin/sleep 60 & wait");
        // 同步 spawn 零 await 返回 UnverifiedSidecarProcess，调用方立即可持句柄执行完整回收。
        let unverified = ManagedSidecarProcess::prepare_command_for_test(stubborn_cmd)
            .spawn_sync()
            .expect("sync spawn must succeed");
        let pid = unverified
            .pid
            .expect("pid must be present after spawn_sync");
        assert!(pid > 0);
        // 给 shell 极短时间派生子 sleeper，模拟校验前挂起/取消窗口。
        tokio::time::sleep(Duration::from_millis(120)).await;
        let snapshot = codex_launch_macos::tree_identities(pid);
        assert!(
            snapshot.len() >= 2,
            "expected parent + child sleeper before unverified reclaim"
        );
        unverified
            .reclaim()
            .await
            .expect("unverified.reclaim() must reap full process tree and confirm sentinel EOF");
        for id in snapshot {
            assert!(
                !codex_launch_macos::identity_alive(id),
                "all members must be dead after unverified.reclaim()"
            );
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test(flavor = "current_thread")]
    async fn prepare_launch_accepts_signed_bundled_sha256_and_rejects_tamper() {
        let tmp = tempfile::tempdir().unwrap();
        let signed_bin = tmp.path().join("codex-app-server-signed");
        let signed_bytes = b"synthetic-developer-id-signed-codex-app-server";
        std::fs::write(&signed_bin, signed_bytes).unwrap();
        let signed_sha = format!("{:x}", Sha256::digest(signed_bytes));
        assert_ne!(signed_sha, pinned_private_sidecar_sha256().unwrap());

        let domain_root = tmp.path().join("domain-signed");
        let ep: SocketAddr = "127.0.0.1:43129".parse().unwrap();
        let policy = SidecarLaunchPolicy::for_domain_with_expected_sha256(
            &signed_bin,
            Some(&signed_sha),
            &domain_root,
            ep,
            "kaya/gpt-4.1-mini",
        )
        .expect("signed bundled sidecar policy must validate against compiled post-sign sha");

        let token = format!("kayacp_{}", "a".repeat(64));
        let prepared = ManagedSidecarProcess::prepare_launch(&policy, &token)
            .await
            .expect("prepare_launch must stage signed bundled sidecar using policy.program_sha256");
        assert_eq!(
            prepared.staged.as_ref().expect("staged").sha256(),
            signed_sha
        );
        drop(prepared);

        // 暂存前原文件被篡改时仍 fail-closed 报 SidecarHashMismatch。
        std::fs::write(&signed_bin, b"tampered-after-policy").unwrap();
        let err = ManagedSidecarProcess::prepare_launch(&policy, &token)
            .await
            .expect_err("tampered binary must fail prepare_launch");
        assert_eq!(err, RuntimeError::SidecarHashMismatch);
    }

    #[test]
    fn launch_policy_rejects_hardlinked_config_without_truncating_or_chmodding_target() {
        let dir = tempfile::tempdir().unwrap();
        let binary = std::env::current_exe().unwrap();

        let outside_target = dir.path().join("outside-target.toml");
        let original_content = "external-sensitive-data-must-stay-intact\n";
        std::fs::write(&outside_target, original_content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&outside_target, std::fs::Permissions::from_mode(0o644))
                .unwrap();
        }

        let domain = dir.path().join("domain-hardlink");
        let codex_dir = domain.join("work/home/codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        let config_path = codex_dir.join("config.toml");
        std::fs::hard_link(&outside_target, &config_path).unwrap();

        let err = SidecarLaunchPolicy::for_domain_for_test(
            &binary,
            &domain,
            loopback(18427),
            "kaya/deepseek-v4.1-flash",
        )
        .expect_err("hardlinked config.toml must be rejected");
        assert_eq!(err, RuntimeError::LaunchFailed);

        // 域外目标正文、权限与硬链接数必须原封不动，且不得残留临时文件。
        assert_eq!(
            std::fs::read_to_string(&outside_target).unwrap(),
            original_content
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = std::fs::metadata(&outside_target).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o644);
            assert_eq!(meta.nlink(), 2);
        }
        let entries: Vec<String> = std::fs::read_dir(&codex_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml".to_string()]);
    }

    #[test]
    fn launch_policy_rejects_non_regular_config_entry_without_blocking_or_modifying() {
        let dir = tempfile::tempdir().unwrap();
        let binary = std::env::current_exe().unwrap();

        // 场景 1：config.toml 是目录，必须拒绝且不破坏目录内容、不残留临时文件。
        let domain_dir = dir.path().join("domain-config-dir");
        let codex_dir_a = domain_dir.join("work/home/codex");
        let config_as_dir = codex_dir_a.join("config.toml");
        std::fs::create_dir_all(&config_as_dir).unwrap();
        let sentinel = config_as_dir.join("keep.txt");
        std::fs::write(&sentinel, "do-not-touch").unwrap();

        assert_eq!(
            SidecarLaunchPolicy::for_domain_for_test(
                &binary,
                &domain_dir,
                loopback(18428),
                "kaya/deepseek-v4.1-flash",
            )
            .err(),
            Some(RuntimeError::LaunchFailed)
        );
        assert!(config_as_dir.is_dir());
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "do-not-touch");
        let entries_a: Vec<String> = std::fs::read_dir(&codex_dir_a)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries_a, vec!["config.toml".to_string()]);

        // 场景 2（Unix）：config.toml 是命名管道（FIFO），必须非阻塞立刻拒绝且不残留临时文件。
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::FileTypeExt;
            use std::time::Instant;

            let domain_fifo = dir.path().join("domain-config-fifo");
            let codex_dir_b = domain_fifo.join("work/home/codex");
            std::fs::create_dir_all(&codex_dir_b).unwrap();
            let config_fifo = codex_dir_b.join("config.toml");
            let c_fifo = CString::new(config_fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

            let start = Instant::now();
            let err = SidecarLaunchPolicy::for_domain_for_test(
                &binary,
                &domain_fifo,
                loopback(18428),
                "kaya/deepseek-v4.1-flash",
            )
            .expect_err("FIFO config.toml must be rejected without blocking");
            let elapsed = start.elapsed();
            assert_eq!(err, RuntimeError::LaunchFailed);
            assert!(
                elapsed < Duration::from_secs(1),
                "FIFO pre-check must not block, took {elapsed:?}"
            );
            assert!(std::fs::symlink_metadata(&config_fifo)
                .unwrap()
                .file_type()
                .is_fifo());
            let entries_b: Vec<String> = std::fs::read_dir(&codex_dir_b)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(entries_b, vec!["config.toml".to_string()]);
        }
    }

    #[test]
    fn launch_policy_atomically_replaces_existing_single_link_regular_config() {
        let dir = tempfile::tempdir().unwrap();
        let binary = std::env::current_exe().unwrap();

        let domain = dir.path().join("domain-atomic-replace");
        let codex_dir = domain.join("work/home/codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        let config_path = codex_dir.join("config.toml");
        std::fs::write(&config_path, "stale = true\n").unwrap();
        #[cfg(unix)]
        let old_ino = {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::metadata(&config_path).unwrap().ino()
        };

        let policy = SidecarLaunchPolicy::for_domain_for_test(
            &binary,
            &domain,
            loopback(18429),
            "kaya/deepseek-v4.1-flash",
        )
        .expect("single-link regular config.toml must be atomically replaced");

        let final_path = policy.codex_home().join("config.toml");
        assert_eq!(
            std::fs::read_to_string(&final_path).unwrap(),
            policy.config_toml()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = std::fs::symlink_metadata(&final_path).unwrap();
            assert!(meta.file_type().is_file());
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            assert_eq!(meta.nlink(), 1);
            assert_ne!(
                meta.ino(),
                old_ino,
                "atomic temp+rename must replace inode rather than truncating in place"
            );
        }
        let entries: Vec<String> = std::fs::read_dir(policy.codex_home())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml".to_string()]);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test(flavor = "current_thread")]
    async fn prepare_launch_rejects_symlinked_codex_home_tmp() {
        let tmp = tempfile::tempdir().unwrap();
        let signed_bin = tmp.path().join("codex-app-server-signed");
        let signed_bytes = b"synthetic-codex-app-server-for-tmp-symlink-check";
        std::fs::write(&signed_bin, signed_bytes).unwrap();
        let signed_sha = format!("{:x}", Sha256::digest(signed_bytes));

        let domain_root = tmp.path().join("domain-tmp-symlink");
        let ep: SocketAddr = "127.0.0.1:43130".parse().unwrap();
        let policy = SidecarLaunchPolicy::for_domain_with_expected_sha256(
            &signed_bin,
            Some(&signed_sha),
            &domain_root,
            ep,
            "kaya/gpt-4.1-mini",
        )
        .unwrap();

        let outside = tmp.path().join("outside-arg0-dir");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, policy.codex_home().join("tmp")).unwrap();

        let token = valid_prod_token();
        let err = ManagedSidecarProcess::prepare_launch(&policy, &token)
            .await
            .expect_err("symlinked codex_home/tmp must fail closed before spawn");
        assert_eq!(err, RuntimeError::LaunchFailed);
    }
}

#[cfg(test)]
#[path = "codex_launch_native_test.rs"]
mod native_tests;

#[cfg(test)]
#[path = "codex_launch_trusted_test.rs"]
mod trusted_tests;
