//! 执行端准入：跨机协同总开关 + 按设备白名单（v2，fail-closed）。
//! 落盘 `<dir>/peers.json`：独立 `.lock` 跨进程文件锁 + `O_NOFOLLOW` + `fchmod(0o600)` + 原子 `rename`。
//! 不依赖 mmap `GateEpoch`，损坏或未知 schema 版本均默认关闭。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Deserializer, Serialize};

use super::is_bidi_or_zero_width;
use super::peer_protocol::{is_valid_peer_id, PeerAccessMode, PEER_DEVICE_NAME_MAX_CHARS};
use crate::agents::catalog::ANTIGRAVITY_CLI_ID;

pub const PEER_ACCESS_SCHEMA_VERSION: u32 = 2;
const FILE_NAME: &str = "peers.json";
const REV_FILE_NAME: &str = "peers.rev";
const LOCK_NAME: &str = "peers.lock";
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONFIG_FILE_BYTES: u64 = 1024 * 1024;

/// 桌面 Chat 可改写整个 Kaya 数据目录。设备身份、准入配置、锁和撤权计数统一放在宿主目录，
/// 不从工作区导入任何已有授权。其他平台继续使用原路径。
pub fn access_dir(home: &Path) -> PathBuf {
    if crate::agents::SYSTEM_CODEX_PLATFORM {
        crate::agents::agent_host_root(home).join("remote-access")
    } else {
        home.join(".kaya/remote")
    }
}

fn check_access_paths(dir: &Path) -> std::io::Result<()> {
    check_remote_files(
        dir,
        &[
            FILE_NAME,
            REV_FILE_NAME,
            LOCK_NAME,
            "peers.json.tmp",
            "peers.rev.tmp",
        ],
    )
}

pub(super) fn check_remote_files(dir: &Path, files: &[&str]) -> std::io::Result<()> {
    if crate::agents::SYSTEM_CODEX_PLATFORM && dir.ends_with("remote-access") {
        let home = dir
            .parent()
            .and_then(Path::parent)
            .ok_or(std::io::ErrorKind::PermissionDenied)?;
        for name in files {
            crate::agents::check_agent_host_path(home, &dir.join(name))?;
        }
    }
    Ok(())
}

type ProcessLockMap = HashMap<(PathBuf, String), Arc<Mutex<()>>>;

static PROCESS_LOCKS: OnceLock<Mutex<ProcessLockMap>> = OnceLock::new();
static IN_PROC_EPOCHS: LazyLock<Mutex<HashMap<PathBuf, Arc<AtomicU64>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn canonical_dir_key(dir: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(dir) {
        return canon;
    }
    let mut missing = Vec::new();
    let mut cur = dir;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for part in missing.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        cur = parent;
    }
    dir.to_path_buf()
}

fn in_proc_epoch_counter(dir: &Path) -> Arc<AtomicU64> {
    let key = canonical_dir_key(dir);
    let mut guard = IN_PROC_EPOCHS.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(key)
        .or_insert_with(|| Arc::new(AtomicU64::new(0)))
        .clone()
}

fn current_in_proc_epoch(dir: &Path) -> u64 {
    in_proc_epoch_counter(dir).load(Ordering::Acquire)
}

fn bump_in_proc_epoch(dir: &Path) -> u64 {
    in_proc_epoch_counter(dir)
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1)
}

/// `peers.json` 的文件系统元数据指纹，用于在无锁校验中捕获跨进程外部编辑、删除或 symlink 替换。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerAccessFileFingerprint {
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
    #[cfg(windows)]
    pub volume_serial: u32,
    #[cfg(windows)]
    pub file_index: u64,
    pub len: u64,
    pub mtime: Option<SystemTime>,
}

/// 跨进程可撤权准入代际印记（不改动 `PeerAccessConfig` 的 JSON / IPC schema）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerAccessStamp {
    pub in_proc_epoch: u64,
    pub disk_rev: u64,
    pub file_fingerprint: Option<PeerAccessFileFingerprint>,
}

fn read_rev_file_io(dir: &Path) -> std::io::Result<u64> {
    match read_file_nofollow(&dir.join(REV_FILE_NAME))? {
        None => Ok(0),
        Some(bytes) => {
            // 缺失、0 字节或损坏的计数文件按 0 处理，并在下次保存时推进到 1，绝不砖死配置目录。
            let rev = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            Ok(rev)
        }
    }
}

fn read_file_fingerprint(path: &Path) -> std::io::Result<Option<PeerAccessFileFingerprint>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
        let file = match options.open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "target config path is a reparse point",
            ));
        }
        if !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "target config path is not a plain file",
            ));
        }
        let (volume_serial, file_index) = windows_file_identity(&file).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "target config file identity unavailable",
            )
        })?;
        Ok(Some(PeerAccessFileFingerprint {
            volume_serial,
            file_index,
            len: meta.len(),
            mtime: meta.modified().ok(),
        }))
    }
    #[cfg(not(windows))]
    {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "target config path is not a plain file",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(Some(PeerAccessFileFingerprint {
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
                mtime: meta.modified().ok(),
            }))
        }
        #[cfg(not(unix))]
        {
            Ok(Some(PeerAccessFileFingerprint {
                len: meta.len(),
                mtime: meta.modified().ok(),
            }))
        }
    }
}

fn process_mutex_for(canonical_dir: &Path, lock_name: &str) -> Arc<Mutex<()>> {
    let map = PROCESS_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry((canonical_dir.to_path_buf(), lock_name.to_owned()))
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn ensure_real_dir(dir: &Path, create_dir: bool) -> std::io::Result<Option<PathBuf>> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "remote config directory is not a real directory",
                ));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "remote config directory is a reparse point",
                    ));
                }
            }
            Ok(Some(std::fs::canonicalize(dir)?))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !create_dir {
                return Ok(None);
            }
            std::fs::create_dir_all(dir)?;
            let meta = std::fs::symlink_metadata(dir)?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "created remote config directory is invalid",
                ));
            }
            Ok(Some(std::fs::canonicalize(dir)?))
        }
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
fn clear_nonblock_flag(file: &File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    // 仅在 fstat 确认是普通文件后清除 O_NONBLOCK，保持后续读写与加锁行为一致。
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if flags & libc::O_NONBLOCK != 0 {
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn verify_regular_opened_file(
    file: &File,
    reparse_msg: &str,
    non_regular_msg: &str,
) -> std::io::Result<std::fs::Metadata> {
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                reparse_msg,
            ));
        }
    }
    #[cfg(not(windows))]
    let _ = reparse_msg;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            non_regular_msg,
        ));
    }
    #[cfg(unix)]
    clear_nonblock_flag(file)?;
    Ok(meta)
}

fn open_nofollow_lock_file(lock_path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK 避免锁路径被异常替换为无读写端 FIFO 时在 fstat 前无限阻塞。
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(lock_path)?;
    verify_regular_opened_file(
        &file,
        "lock file is a reparse point",
        "lock path is not a regular file",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

#[cfg(windows)]
fn windows_file_identity(file: &File) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return None;
    }
    Some((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

/// 进程内互斥 + 独立 `.lock` 跨进程文件锁（共享或独占，5s 有界等待）。
pub(crate) fn with_file_lock<T>(
    dir: &Path,
    lock_name: &str,
    exclusive: bool,
    create_dir: bool,
    f: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<Option<T>> {
    let Some(canonical_dir) = ensure_real_dir(dir, create_dir)? else {
        return Ok(None);
    };
    let proc_mutex = process_mutex_for(&canonical_dir, lock_name);
    let _proc_guard = proc_mutex.lock().unwrap_or_else(|e| e.into_inner());

    let lock_path = canonical_dir.join(lock_name);
    let file = open_nofollow_lock_file(&lock_path)?;
    #[cfg(unix)]
    let meta = file.metadata()?;

    let deadline = Instant::now() + LOCK_WAIT_TIMEOUT;
    loop {
        let attempt = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match attempt {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out waiting for remote config lock",
                ));
            }
            Err(e) => return Err(std::io::Error::other(e.to_string())),
        }
    }

    // 校验锁文件未在加锁前被替换。
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let current = std::fs::symlink_metadata(&lock_path)?;
        if current.dev() != meta.dev() || current.ino() != meta.ino() {
            return Err(std::io::Error::other("remote lock file replaced"));
        }
    }
    #[cfg(windows)]
    {
        let current = open_nofollow_lock_file(&lock_path)?;
        let expected = windows_file_identity(&file)
            .ok_or_else(|| std::io::Error::other("lock identity unavailable"))?;
        if windows_file_identity(&current) != Some(expected) {
            return Err(std::io::Error::other("remote lock file replaced"));
        }
    }

    let result = f()?;
    drop(file);
    Ok(Some(result))
}

/// 以 `O_NOFOLLOW` + 非阻塞打开安全读取普通文件（按 fd 验证普通文件并有界读取，拒绝 symlink/目录/管道）。
pub(crate) fn read_file_nofollow(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK 避免路径被替换为无写端 FIFO 时 open 在 fstat 检查前无限阻塞。
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    verify_regular_opened_file(
        &file,
        "target file is a reparse point",
        "target path is not a regular file",
    )?;
    let mut buf = Vec::new();
    file.take(MAX_CONFIG_FILE_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_CONFIG_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "remote config file exceeds size limit",
        ));
    }
    Ok(Some(buf))
}

/// 使用 `O_NOFOLLOW` + 非阻塞打开 + fd 级 `fchmod(0o600)` + `sync_all` + `rename` 原子写整文件。
pub(crate) fn write_atomic_0600_nofollow(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent directory")
    })?;
    let _canonical_parent = ensure_real_dir(parent, true)?;

    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "target config path is not a plain file",
                ));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "target config path is a reparse point",
                    ));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let mut tmp_name = path
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing filename"))?
        .to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);

    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK 避免 .tmp 被替换为无读端 FIFO 时 open 阻塞等待读端；有读端时随后 fstat 拦截。
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }

    use std::io::Write;
    let mut file = options.open(&tmp)?;
    verify_regular_opened_file(
        &file,
        "tmp file is a reparse point",
        "tmp path is not a regular file",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // fd 级 fchmod，确保旧版残留 0644 .tmp 也收紧为 0o600，无暴露窗口。
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn default_version() -> u32 {
    PEER_ACCESS_SCHEMA_VERSION
}

fn deserialize_access_mode<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<PeerAccessMode, D::Error> {
    let raw = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(raw
        .and_then(|v| serde_json::from_value::<PeerAccessMode>(v).ok())
        .unwrap_or(PeerAccessMode::Off))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerAccessConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub devices: BTreeMap<String, PeerDevicePolicy>,
}

impl Default for PeerAccessConfig {
    fn default() -> Self {
        Self {
            version: PEER_ACCESS_SCHEMA_VERSION,
            enabled: false,
            devices: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerDevicePolicy {
    #[serde(default)]
    pub device_name: String,
    #[serde(default, deserialize_with = "deserialize_access_mode")]
    pub mode: PeerAccessMode,
    /// 圈定 B 端本机允许被该设备访问的协作 Agent ID；空数组 = 本机全部非 AGY 协作 Agent。
    #[serde(default)]
    pub agents: Vec<String>,
}

#[derive(Deserialize)]
struct PeerAccessConfigV1 {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    allowed: BTreeMap<String, PeerAllowanceV1>,
}

#[derive(Deserialize)]
struct PeerAllowanceV1 {
    #[serde(default)]
    device_name: String,
    #[serde(default)]
    agents: Vec<String>,
    #[serde(default)]
    #[allow(dead_code)]
    auto_grant: bool,
    #[serde(default)]
    allow_host_chat: bool,
}

fn sanitize_policy_device_name(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !c.is_control() && !is_bidi_or_zero_width(c))
        .take(PEER_DEVICE_NAME_MAX_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn sanitize_policy(policy: &PeerDevicePolicy) -> PeerDevicePolicy {
    let orig_non_empty = !policy.agents.is_empty();
    let mut seen = HashSet::new();
    let mut agents = Vec::with_capacity(policy.agents.len());
    for raw in &policy.agents {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == ANTIGRAVITY_CLI_ID || !is_valid_peer_id(trimmed) {
            continue;
        }
        if seen.insert(trimmed.to_owned()) {
            agents.push(trimmed.to_owned());
        }
    }
    // 关键 fail-closed：原本只填了 `antigravity-cli` 或非法项导致剔除后变空时，
    // 绝不可让空数组扩张为“全部 Agent”，必须直接降级为 Off。
    let mode = if orig_non_empty && agents.is_empty() {
        PeerAccessMode::Off
    } else {
        policy.mode
    };
    PeerDevicePolicy {
        device_name: sanitize_policy_device_name(&policy.device_name),
        mode,
        agents,
    }
}

fn sanitize_loaded_config(raw: &PeerAccessConfig) -> PeerAccessConfig {
    let mut devices = BTreeMap::new();
    for (device_id, policy) in &raw.devices {
        if !is_valid_peer_id(device_id) {
            continue;
        }
        devices.insert(device_id.clone(), sanitize_policy(policy));
    }
    PeerAccessConfig {
        version: PEER_ACCESS_SCHEMA_VERSION,
        enabled: raw.enabled,
        devices,
    }
}

fn parse_peer_access_bytes(bytes: &[u8]) -> PeerAccessConfig {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return PeerAccessConfig::default();
    };
    let Some(obj) = value.as_object() else {
        return PeerAccessConfig::default();
    };
    match obj.get("version") {
        Some(v) if v.as_u64() == Some(2) => serde_json::from_value::<PeerAccessConfig>(value)
            .map(|cfg| sanitize_loaded_config(&cfg))
            .unwrap_or_default(),
        None => parse_v1_access(value),
        Some(v) if v.as_u64() == Some(1) => parse_v1_access(value),
        _ => PeerAccessConfig::default(),
    }
}

fn parse_v1_access(value: serde_json::Value) -> PeerAccessConfig {
    let Ok(v1) = serde_json::from_value::<PeerAccessConfigV1>(value) else {
        return PeerAccessConfig::default();
    };
    let mut devices = BTreeMap::new();
    for (device_id, legacy) in v1.allowed {
        if !is_valid_peer_id(&device_id) {
            continue;
        }
        // v1→v2 零提权迁移：allow_host_chat=true 迁为 Observe（不升 Control），丢弃 auto_grant。
        let mode = if legacy.allow_host_chat {
            PeerAccessMode::Observe
        } else {
            PeerAccessMode::Off
        };
        devices.insert(
            device_id,
            sanitize_policy(&PeerDevicePolicy {
                device_name: legacy.device_name,
                mode,
                agents: legacy.agents,
            }),
        );
    }
    PeerAccessConfig {
        version: PEER_ACCESS_SCHEMA_VERSION,
        enabled: v1.enabled,
        devices,
    }
}

/// 返回某对端设备对本机特定协作 Agent 的有效权限等级（fail-closed）。
pub fn access_mode_for(cfg: &PeerAccessConfig, device_id: &str, agent_id: &str) -> PeerAccessMode {
    if !cfg.enabled
        || agent_id == ANTIGRAVITY_CLI_ID
        || !is_valid_peer_id(device_id)
        || !is_valid_peer_id(agent_id)
    {
        return PeerAccessMode::Off;
    }
    let Some(policy) = cfg.devices.get(device_id) else {
        return PeerAccessMode::Off;
    };
    if policy.mode == PeerAccessMode::Off {
        return PeerAccessMode::Off;
    }
    if policy.agents.is_empty() || policy.agents.iter().any(|x| x == agent_id) {
        policy.mode
    } else {
        PeerAccessMode::Off
    }
}

pub fn is_peer_allowed(cfg: &PeerAccessConfig, device_id: &str, agent_id: &str) -> bool {
    access_mode_for(cfg, device_id, agent_id) != PeerAccessMode::Off
}

pub fn is_peer_control_allowed(cfg: &PeerAccessConfig, device_id: &str, agent_id: &str) -> bool {
    access_mode_for(cfg, device_id, agent_id) == PeerAccessMode::Control
}

pub fn is_device_authorized(cfg: &PeerAccessConfig, device_id: &str) -> bool {
    cfg.enabled
        && is_valid_peer_id(device_id)
        && cfg
            .devices
            .get(device_id)
            .is_some_and(|policy| policy.mode != PeerAccessMode::Off)
}

/// 带锁读取 `<dir>/peers.json`；文件不存在、损坏、未知版本或为 symlink 时 fail-closed 返回默认关闭配置。
pub fn load_peer_access(dir: &Path) -> PeerAccessConfig {
    if check_access_paths(dir).is_err() {
        return PeerAccessConfig::default();
    }
    let locked = with_file_lock(dir, LOCK_NAME, false, false, || {
        read_file_nofollow(&dir.join(FILE_NAME))
    });
    match locked {
        Ok(Some(Some(bytes))) => parse_peer_access_bytes(&bytes),
        _ => PeerAccessConfig::default(),
    }
}

/// 在共享 `peers.lock` 下同时读取 `<dir>/peers.json` 与跨进程撤权印记 `PeerAccessStamp`。
/// 目录或 `peers.json` 不存在时返回默认关闭配置与对应空指纹印记；
/// 目录/`peers.json`/`peers.rev` 为 symlink 或锁失败时返回 `Err`。
pub fn load_peer_access_with_stamp(
    dir: &Path,
) -> Result<(PeerAccessConfig, PeerAccessStamp), String> {
    check_access_paths(dir).map_err(|e| e.to_string())?;
    let locked = with_file_lock(dir, LOCK_NAME, false, false, || {
        let in_proc_epoch = current_in_proc_epoch(dir);
        let file_path = dir.join(FILE_NAME);
        let bytes = read_file_nofollow(&file_path)?;
        let file_fingerprint = read_file_fingerprint(&file_path)?;
        let disk_rev = read_rev_file_io(dir)?;
        let cfg = match bytes {
            Some(raw) => parse_peer_access_bytes(&raw),
            None => PeerAccessConfig::default(),
        };
        Ok((
            cfg,
            PeerAccessStamp {
                in_proc_epoch,
                disk_rev,
                file_fingerprint,
            },
        ))
    })
    .map_err(|e| e.to_string())?;
    match locked {
        Some(pair) => Ok(pair),
        None => Ok((
            PeerAccessConfig::default(),
            PeerAccessStamp {
                in_proc_epoch: current_in_proc_epoch(dir),
                disk_rev: 0,
                file_fingerprint: None,
            },
        )),
    }
}

/// 无锁（不获取 `peers.lock`）核验缓存印记是否仍与当前进程及磁盘一致：
/// 依次检查进程内 `AtomicU64`、目录合法性、`peers.rev` 计数与 `peers.json` `symlink_metadata`。
/// 任意跨进程 `save_peer_access`、外部直接编辑、删除或 symlink 替换均立即返回 `false`（fail-closed）。
pub fn peer_access_stamp_matches(dir: &Path, stamp: &PeerAccessStamp) -> bool {
    if check_access_paths(dir).is_err() || current_in_proc_epoch(dir) != stamp.in_proc_epoch {
        return false;
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return false;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return false;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return stamp.disk_rev == 0 && stamp.file_fingerprint.is_none();
        }
        Err(_) => return false,
    }
    let Ok(disk_rev) = read_rev_file_io(dir) else {
        return false;
    };
    if disk_rev != stamp.disk_rev {
        return false;
    }
    let Ok(file_fingerprint) = read_file_fingerprint(&dir.join(FILE_NAME)) else {
        return false;
    };
    file_fingerprint == stamp.file_fingerprint
}

/// 保存前强校验并清理配置（剔除 `antigravity-cli` 并在原本非空变空时降级为 `Off`），
/// 持有独立 `.lock` 锁并以 `O_NOFOLLOW` + `fchmod(0o600)` + 原子 `rename` 落盘，
/// 同步推进跨进程 `peers.rev` 计数器与进程内原子代次。
pub fn save_peer_access(dir: &Path, cfg: &PeerAccessConfig) -> std::io::Result<()> {
    check_access_paths(dir)?;
    let mut cleaned = PeerAccessConfig {
        version: PEER_ACCESS_SCHEMA_VERSION,
        enabled: cfg.enabled,
        devices: BTreeMap::new(),
    };
    for (device_id, policy) in &cfg.devices {
        if !is_valid_peer_id(device_id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid device_id in peers config",
            ));
        }
        cleaned
            .devices
            .insert(device_id.clone(), sanitize_policy(policy));
    }
    let body = serde_json::to_vec_pretty(&cleaned).map_err(std::io::Error::other)?;
    with_file_lock(dir, LOCK_NAME, true, true, || {
        let cur_rev = read_rev_file_io(dir)?;
        let next_rev = cur_rev.saturating_add(1).max(1);
        // 先原子推进 peers.rev 再原子写入 peers.json：
        // 若 peers.rev 落盘失败，本次 save 直接报错且 peers.json 保持原样；
        // 若 peers.json 落盘失败，已推进的 peers.rev 只会使读端保守重读（fail-closed）。
        write_atomic_0600_nofollow(&dir.join(REV_FILE_NAME), next_rev.to_string().as_bytes())?;
        let res = write_atomic_0600_nofollow(&dir.join(FILE_NAME), &body);
        bump_in_proc_epoch(dir);
        res
    })?;
    Ok(())
}

pub async fn load_peer_access_async(dir: PathBuf) -> PeerAccessConfig {
    tokio::task::spawn_blocking(move || load_peer_access(&dir))
        .await
        .unwrap_or_default()
}

pub async fn save_peer_access_async(dir: PathBuf, cfg: PeerAccessConfig) -> std::io::Result<()> {
    tokio::task::spawn_blocking(move || save_peer_access(&dir, &cfg))
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?
}

#[cfg(all(test, unix))]
pub(super) fn make_fifo_for_test(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(
        rc,
        0,
        "mkfifo({}) failed: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

#[cfg(all(test, unix))]
pub(super) fn run_prompt_for_test<T: Send + 'static>(
    label: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    let start = Instant::now();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    let value = rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_else(|e| panic!("{label} blocked/timed out (>2s): {e}"));
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{label} took too long: {:?}",
        start.elapsed()
    );
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = load_peer_access(dir.path());
        assert_eq!(cfg.version, 2);
        assert!(!cfg.enabled);
        assert!(cfg.devices.is_empty());
        assert_eq!(
            access_mode_for(&cfg, "dev-any", "kimi-code"),
            PeerAccessMode::Off
        );
        assert!(!is_peer_allowed(&cfg, "dev-any", "kimi-code"));
    }

    #[test]
    fn access_mode_checks_scope_and_agy_isolation() {
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            "dev-observe".into(),
            PeerDevicePolicy {
                device_name: "笔记本".into(),
                mode: PeerAccessMode::Observe,
                agents: vec!["kimi-code".into()],
            },
        );
        cfg.devices.insert(
            "dev-control".into(),
            PeerDevicePolicy {
                device_name: "公司 PC".into(),
                mode: PeerAccessMode::Control,
                agents: vec![],
            },
        );

        assert_eq!(
            access_mode_for(&cfg, "dev-observe", "kimi-code"),
            PeerAccessMode::Observe
        );
        assert!(!is_peer_control_allowed(&cfg, "dev-observe", "kimi-code"));
        assert_eq!(
            access_mode_for(&cfg, "dev-observe", "codex"),
            PeerAccessMode::Off
        );

        assert_eq!(
            access_mode_for(&cfg, "dev-control", "codex"),
            PeerAccessMode::Control
        );
        assert!(is_peer_control_allowed(&cfg, "dev-control", "codex"));
        assert_eq!(
            access_mode_for(&cfg, "dev-control", ANTIGRAVITY_CLI_ID),
            PeerAccessMode::Off
        );
        assert!(!is_peer_allowed(&cfg, "dev-control", ANTIGRAVITY_CLI_ID));

        cfg.enabled = false;
        assert_eq!(
            access_mode_for(&cfg, "dev-control", "codex"),
            PeerAccessMode::Off
        );
    }

    #[test]
    fn save_and_load_strip_agy_without_expanding_empty_wildcard() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        cfg.devices.insert(
            "dev-agy-only".into(),
            PeerDevicePolicy {
                device_name: "OnlyAgy".into(),
                mode: PeerAccessMode::Control,
                agents: vec![ANTIGRAVITY_CLI_ID.into()],
            },
        );
        cfg.devices.insert(
            "dev-mixed".into(),
            PeerDevicePolicy {
                device_name: "Mixed".into(),
                mode: PeerAccessMode::Control,
                agents: vec![ANTIGRAVITY_CLI_ID.into(), "codex".into()],
            },
        );
        save_peer_access(dir.path(), &cfg).unwrap();

        let disk = load_peer_access(dir.path());
        assert_eq!(
            disk.devices["dev-agy-only"].mode,
            PeerAccessMode::Off,
            "仅填 AGY 剔除后不得膨胀为空数组全部放行"
        );
        assert!(!is_peer_allowed(&disk, "dev-agy-only", "codex"));
        assert_eq!(disk.devices["dev-mixed"].agents, vec!["codex".to_owned()]);
        assert!(is_peer_control_allowed(&disk, "dev-mixed", "codex"));

        // 模拟外部手动篡改磁盘 JSON 重新写入 antigravity-cli 与未知 mode。
        std::fs::write(
            dir.path().join(FILE_NAME),
            serde_json::json!({
                "version": 2,
                "enabled": true,
                "devices": {
                    "dev-tampered": {
                        "device_name": "Bad\u{061C}\u{202E}Name",
                        "mode": "superadmin",
                        "agents": [ANTIGRAVITY_CLI_ID]
                    },
                    "dev-ok": {
                        "device_name": "Good",
                        "mode": "control",
                        "agents": [ANTIGRAVITY_CLI_ID]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let reloaded = load_peer_access(dir.path());
        assert_eq!(reloaded.devices["dev-tampered"].mode, PeerAccessMode::Off);
        assert_eq!(reloaded.devices["dev-tampered"].device_name, "BadName");
        assert_eq!(reloaded.devices["dev-ok"].mode, PeerAccessMode::Off);
    }

    #[test]
    fn policy_device_name_cleans_invisible_format_characters() {
        assert_eq!(sanitize_policy_device_name(" \u{061C} \u{200B}"), "");
        assert_eq!(sanitize_policy_device_name("公司 Mac"), "公司 Mac");
    }

    #[test]
    fn v1_to_v2_migration_is_zero_escalation() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(FILE_NAME),
            serde_json::json!({
                "enabled": true,
                "allowed": {
                    "dev-chat": {
                        "device_name": "MacBook",
                        "agents": ["codex", ANTIGRAVITY_CLI_ID],
                        "auto_grant": true,
                        "allow_host_chat": true,
                        "granted_at": 123
                    },
                    "dev-dispatch-only": {
                        "device_name": "Desktop",
                        "agents": [],
                        "auto_grant": true,
                        "allow_host_chat": false,
                        "granted_at": 124
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let migrated = load_peer_access(dir.path());
        assert_eq!(migrated.version, 2);
        assert!(migrated.enabled);
        assert_eq!(migrated.devices["dev-chat"].mode, PeerAccessMode::Observe);
        assert_eq!(
            migrated.devices["dev-chat"].agents,
            vec!["codex".to_owned()]
        );
        assert_eq!(
            migrated.devices["dev-dispatch-only"].mode,
            PeerAccessMode::Off
        );
    }

    #[cfg(unix)]
    #[test]
    fn save_tightens_stale_wide_perm_tmp_and_rejects_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("peers.json.tmp");
        std::fs::write(&tmp, b"stale").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();

        let cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        save_peer_access(dir.path(), &cfg).unwrap();
        let mode = std::fs::metadata(dir.path().join(FILE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(load_peer_access(dir.path()).enabled);
        assert!(!tmp.exists());

        // 若目标文件或 tmp 被替换为 symlink，必须拒绝写入/读取。
        let dir2 = tempfile::tempdir().unwrap();
        let outside = dir2.path().join("secret.txt");
        std::fs::write(&outside, b"{\"version\":2,\"enabled\":true}").unwrap();
        symlink(&outside, dir2.path().join(FILE_NAME)).unwrap();
        assert!(!load_peer_access(dir2.path()).enabled);
        assert!(save_peer_access(dir2.path(), &cfg).is_err());
    }

    #[test]
    fn corrupted_or_unknown_version_defaults_closed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE_NAME), b"{corrupt").unwrap();
        assert!(!load_peer_access(dir.path()).enabled);

        std::fs::write(
            dir.path().join(FILE_NAME),
            serde_json::json!({ "version": 99, "enabled": true }).to_string(),
        )
        .unwrap();
        assert!(!load_peer_access(dir.path()).enabled);
    }

    #[test]
    fn cross_process_lock_serializes_concurrent_saves() {
        let dir = tempfile::tempdir().unwrap();
        save_peer_access(dir.path(), &PeerAccessConfig::default()).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "remote::peer_access::tests::subprocess_saves_peer_access",
                "--nocapture",
            ])
            .env("KAYA_PEER_ACCESS_V2_TEST_DIR", dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "child: {:?}", out);
        assert!(load_peer_access(dir.path()).enabled);
    }

    #[test]
    fn subprocess_saves_peer_access() {
        let Some(dir) = std::env::var_os("KAYA_PEER_ACCESS_V2_TEST_DIR") else {
            return;
        };
        let cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        save_peer_access(Path::new(&dir), &cfg).unwrap();
    }

    #[test]
    fn peer_access_stamp_detects_in_process_cross_process_raw_edit_delete_and_heals_corrupt_rev() {
        let dir = tempfile::tempdir().unwrap();

        // 1) 空目录读取印记无锁匹配；首次保存推进 peers.rev=1 并使旧印记失效。
        let (empty_cfg, empty_stamp) = load_peer_access_with_stamp(dir.path()).unwrap();
        assert!(!empty_cfg.enabled);
        assert_eq!(empty_stamp.disk_rev, 0);
        assert!(empty_stamp.file_fingerprint.is_none());
        assert!(peer_access_stamp_matches(dir.path(), &empty_stamp));

        let cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        save_peer_access(dir.path(), &cfg).unwrap();
        assert!(
            !peer_access_stamp_matches(dir.path(), &empty_stamp),
            "同进程 save_peer_access 后旧印记必须失配"
        );
        // JSON schema 保持不变（不引入任何额外 rev 字段）。
        let raw_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join(FILE_NAME)).unwrap()).unwrap();
        assert_eq!(raw_json.as_object().unwrap().len(), 3);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(REV_FILE_NAME)).unwrap(),
            "1"
        );

        // 2) 损坏/0字节 peers.rev 自动按 0 处理，下次保存推进到 1，不砖死配置目录。
        std::fs::write(dir.path().join(REV_FILE_NAME), b"").unwrap();
        save_peer_access(dir.path(), &cfg).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(REV_FILE_NAME)).unwrap(),
            "1"
        );
        std::fs::write(dir.path().join(REV_FILE_NAME), b"not-a-number").unwrap();
        save_peer_access(dir.path(), &cfg).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(REV_FILE_NAME)).unwrap(),
            "1"
        );

        let (loaded_cfg, stamp1) = load_peer_access_with_stamp(dir.path()).unwrap();
        assert!(loaded_cfg.enabled);
        assert_eq!(stamp1.disk_rev, 1);
        assert!(stamp1.file_fingerprint.is_some());
        assert!(peer_access_stamp_matches(dir.path(), &stamp1));

        // 3) 真实跨进程 save_peer_access（不触碰当前进程 IN_PROC_EPOCHS）立即被无锁检查捕获。
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "remote::peer_access::tests::subprocess_saves_peer_access",
                "--nocapture",
            ])
            .env("KAYA_PEER_ACCESS_V2_TEST_DIR", dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "child: {:?}", out);
        assert!(
            !peer_access_stamp_matches(dir.path(), &stamp1),
            "跨进程 save_peer_access 必须立即使旧印记失配"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(REV_FILE_NAME)).unwrap(),
            "2"
        );

        let (_, stamp2) = load_peer_access_with_stamp(dir.path()).unwrap();
        assert_eq!(stamp2.disk_rev, 2);
        assert!(peer_access_stamp_matches(dir.path(), &stamp2));

        // 4) 外部直接覆写 peers.json（不改 peers.rev 且不改进程内计数）由 file_fingerprint 捕获。
        std::fs::write(
            dir.path().join(FILE_NAME),
            b"{\"version\":2,\"enabled\":false,\"devices\":{},\"pad\":\"change-len\"}",
        )
        .unwrap();
        assert!(
            !peer_access_stamp_matches(dir.path(), &stamp2),
            "外部直接编辑 peers.json 必须由文件指纹捕获"
        );

        let (_, stamp3) = load_peer_access_with_stamp(dir.path()).unwrap();
        assert!(peer_access_stamp_matches(dir.path(), &stamp3));

        // 5) 删除 peers.json 必须立即失配。
        std::fs::remove_file(dir.path().join(FILE_NAME)).unwrap();
        assert!(
            !peer_access_stamp_matches(dir.path(), &stamp3),
            "删除 peers.json 必须使印记失配"
        );

        // 6) symlink 替换 peers.json 或 peers.rev 均 fail-closed 失配。
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            save_peer_access(dir.path(), &cfg).unwrap();
            let (_, stamp4) = load_peer_access_with_stamp(dir.path()).unwrap();
            assert!(peer_access_stamp_matches(dir.path(), &stamp4));

            let decoy = dir.path().join("decoy.json");
            std::fs::write(&decoy, b"{\"version\":2,\"enabled\":true,\"devices\":{}}").unwrap();
            std::fs::remove_file(dir.path().join(FILE_NAME)).unwrap();
            symlink(&decoy, dir.path().join(FILE_NAME)).unwrap();
            assert!(!peer_access_stamp_matches(dir.path(), &stamp4));
            assert!(load_peer_access_with_stamp(dir.path()).is_err());
        }
    }

    #[test]
    fn save_peer_access_does_not_mutate_peers_json_when_rev_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let initial = PeerAccessConfig {
            version: 2,
            enabled: false,
            devices: BTreeMap::new(),
        };
        save_peer_access(dir.path(), &initial).unwrap();
        let before_bytes = std::fs::read(dir.path().join(FILE_NAME)).unwrap();

        // 将 peers.rev 替换为目录，迫使 peers.rev 写入失败；peers.json 必须保持原样未改动。
        std::fs::remove_file(dir.path().join(REV_FILE_NAME)).unwrap();
        std::fs::create_dir(dir.path().join(REV_FILE_NAME)).unwrap();

        let next = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };
        assert!(save_peer_access(dir.path(), &next).is_err());
        assert_eq!(
            std::fs::read(dir.path().join(FILE_NAME)).unwrap(),
            before_bytes,
            "peers.rev 落盘失败时绝不能把 peers.json 改写为新内容"
        );
        assert!(!load_peer_access(dir.path()).enabled);
    }

    #[cfg(unix)]
    #[test]
    fn unix_fifo_never_blocks_read_lock_write_or_wedge_config_lock() {
        use std::os::unix::fs::OpenOptionsExt;

        let enabled_cfg = PeerAccessConfig {
            version: 2,
            enabled: true,
            devices: BTreeMap::new(),
        };

        // 1) peers.json 被替换为无写端 FIFO：读取/指纹/带锁读取/写入均必须在 <2s 内失败且不卡住配置锁。
        {
            let dir = tempfile::tempdir().unwrap();
            save_peer_access(dir.path(), &enabled_cfg).unwrap();
            let (_, stamp) = load_peer_access_with_stamp(dir.path()).unwrap();
            let peers_path = dir.path().join(FILE_NAME);
            std::fs::remove_file(&peers_path).unwrap();
            make_fifo_for_test(&peers_path);

            let p1 = peers_path.clone();
            let read_res = run_prompt_for_test("read_file_nofollow(peers.json FIFO)", move || {
                read_file_nofollow(&p1)
            });
            assert_eq!(
                read_res.unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );

            let p2 = peers_path.clone();
            let fp_res = run_prompt_for_test("read_file_fingerprint(peers.json FIFO)", move || {
                read_file_fingerprint(&p2)
            });
            assert_eq!(fp_res.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);

            let d1 = dir.path().to_path_buf();
            let loaded = run_prompt_for_test("load_peer_access(peers.json FIFO)", move || {
                load_peer_access(&d1)
            });
            assert!(!loaded.enabled, "FIFO 异常必须 fail-closed 返回关闭配置");

            let d2 = dir.path().to_path_buf();
            let stamped =
                run_prompt_for_test("load_peer_access_with_stamp(peers.json FIFO)", move || {
                    load_peer_access_with_stamp(&d2)
                });
            assert!(stamped.is_err());

            let d3 = dir.path().to_path_buf();
            let stamp_clone = stamp.clone();
            let matches = run_prompt_for_test("peer_access_stamp_matches(FIFO)", move || {
                peer_access_stamp_matches(&d3, &stamp_clone)
            });
            assert!(!matches);

            let d4 = dir.path().to_path_buf();
            let cfg_clone = enabled_cfg.clone();
            let save_res = run_prompt_for_test("save_peer_access(peers.json FIFO)", move || {
                save_peer_access(&d4, &cfg_clone)
            });
            assert!(save_res.is_err());

            // 清除 FIFO 后配置锁必须立即可用（未被前面失败卡死）。
            std::fs::remove_file(&peers_path).unwrap();
            let d5 = dir.path().to_path_buf();
            let cfg_clone = enabled_cfg.clone();
            run_prompt_for_test(
                "recover save_peer_access after peers.json FIFO",
                move || {
                    save_peer_access(&d5, &cfg_clone).unwrap();
                    assert!(load_peer_access(&d5).enabled);
                },
            );
        }

        // 2) peers.rev 被替换为无写端 FIFO：印记校验与保存均快速失败，peers.json 保持原样，移除后锁可立即恢复。
        {
            let dir = tempfile::tempdir().unwrap();
            save_peer_access(dir.path(), &enabled_cfg).unwrap();
            let (_, stamp) = load_peer_access_with_stamp(dir.path()).unwrap();
            let rev_path = dir.path().join(REV_FILE_NAME);
            std::fs::remove_file(&rev_path).unwrap();
            make_fifo_for_test(&rev_path);

            let d1 = dir.path().to_path_buf();
            assert!(run_prompt_for_test(
                "load_peer_access_with_stamp(peers.rev FIFO)",
                move || load_peer_access_with_stamp(&d1),
            )
            .is_err());

            let d2 = dir.path().to_path_buf();
            let s1 = stamp.clone();
            assert!(!run_prompt_for_test(
                "peer_access_stamp_matches(peers.rev FIFO)",
                move || peer_access_stamp_matches(&d2, &s1),
            ));

            let d3 = dir.path().to_path_buf();
            let disabled_cfg = PeerAccessConfig::default();
            assert!(
                run_prompt_for_test("save_peer_access(peers.rev FIFO)", move || {
                    save_peer_access(&d3, &disabled_cfg)
                })
                .is_err()
            );
            assert!(load_peer_access(dir.path()).enabled);

            std::fs::remove_file(&rev_path).unwrap();
            let d4 = dir.path().to_path_buf();
            run_prompt_for_test("recover save_peer_access after peers.rev FIFO", move || {
                save_peer_access(&d4, &PeerAccessConfig::default()).unwrap();
                assert!(!load_peer_access(&d4).enabled);
            });
        }

        // 3) peers.lock 被替换为无读写端 FIFO：with_file_lock / load / save 均快速失败，移除后锁立即可用。
        {
            let dir = tempfile::tempdir().unwrap();
            let lock_path = dir.path().join(LOCK_NAME);
            make_fifo_for_test(&lock_path);

            let d1 = dir.path().to_path_buf();
            let lock_res = run_prompt_for_test("with_file_lock(peers.lock FIFO)", move || {
                with_file_lock(&d1, LOCK_NAME, true, false, || Ok(()))
            });
            assert_eq!(
                lock_res.unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );

            let d2 = dir.path().to_path_buf();
            let loaded = run_prompt_for_test("load_peer_access(peers.lock FIFO)", move || {
                load_peer_access(&d2)
            });
            assert!(!loaded.enabled);

            let d3 = dir.path().to_path_buf();
            let cfg_clone = enabled_cfg.clone();
            assert!(
                run_prompt_for_test("save_peer_access(peers.lock FIFO)", move || {
                    save_peer_access(&d3, &cfg_clone)
                })
                .is_err()
            );

            std::fs::remove_file(&lock_path).unwrap();
            let d4 = dir.path().to_path_buf();
            let cfg_clone = enabled_cfg.clone();
            run_prompt_for_test(
                "recover save_peer_access after peers.lock FIFO",
                move || {
                    save_peer_access(&d4, &cfg_clone).unwrap();
                    assert!(load_peer_access(&d4).enabled);
                },
            );
        }

        // 4) peers.json.tmp 被替换为 FIFO（无读端 & 有读端两种情景），以及 read_file_nofollow 对有写端 FIFO：
        // 均必须在 <2s 内拒绝且不得写入 FIFO 或卡死配置锁。
        {
            let dir = tempfile::tempdir().unwrap();
            save_peer_access(dir.path(), &enabled_cfg).unwrap();
            let peers_path = dir.path().join(FILE_NAME);
            let tmp_path = dir.path().join("peers.json.tmp");
            make_fifo_for_test(&tmp_path);

            // 4a. 无读端 .tmp FIFO
            let p1 = peers_path.clone();
            assert!(run_prompt_for_test(
                "write_atomic_0600_nofollow(.tmp FIFO no reader)",
                move || { write_atomic_0600_nofollow(&p1, b"{}") }
            )
            .is_err());

            // 4b. 有非阻塞读端打开 .tmp FIFO 时，open 返回后也必须被 fd 级 fstat(!is_file) 拒绝且零写入
            let reader_fd = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&tmp_path)
                .unwrap();
            let p2 = peers_path.clone();
            let write_with_reader = run_prompt_for_test(
                "write_atomic_0600_nofollow(.tmp FIFO with reader)",
                move || write_atomic_0600_nofollow(&p2, b"{\"poison\":true}"),
            );
            assert_eq!(
                write_with_reader.unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
            drop(reader_fd);

            // 4c. 有写端打开的 FIFO 在 read_file_nofollow 同样被 fstat(!is_file) 立即拒绝
            let rw_fifo = dir.path().join("with_writer.fifo");
            make_fifo_for_test(&rw_fifo);
            let _rw_guard = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&rw_fifo)
                .unwrap();
            let p3 = rw_fifo.clone();
            let read_with_writer =
                run_prompt_for_test("read_file_nofollow(FIFO with writer)", move || {
                    read_file_nofollow(&p3)
                });
            assert_eq!(
                read_with_writer.unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );

            std::fs::remove_file(&tmp_path).unwrap();
            let d1 = dir.path().to_path_buf();
            run_prompt_for_test("recover save_peer_access after .tmp FIFO", move || {
                save_peer_access(&d1, &PeerAccessConfig::default()).unwrap();
                assert!(!load_peer_access(&d1).enabled);
            });
        }
    }

    #[test]
    fn read_file_nofollow_enforces_size_bound_and_reads_large_valid_config() {
        let dir = tempfile::tempdir().unwrap();
        let ok_path = dir.path().join("ok.bin");
        let ok_bytes = vec![b'a'; MAX_CONFIG_FILE_BYTES as usize];
        write_atomic_0600_nofollow(&ok_path, &ok_bytes).unwrap();
        assert_eq!(read_file_nofollow(&ok_path).unwrap().unwrap(), ok_bytes);

        let too_big_path = dir.path().join("too_big.bin");
        let too_big_bytes = vec![b'b'; (MAX_CONFIG_FILE_BYTES + 1) as usize];
        write_atomic_0600_nofollow(&too_big_path, &too_big_bytes).unwrap();
        assert_eq!(
            read_file_nofollow(&too_big_path).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}
