//! macOS 独立无头 PTY 宿主客户端：编译期哈希嵌入、运行时校验、零锁 I/O 适配与 UDS 传输层。

#[cfg(unix)]
pub(crate) mod conn;
pub(crate) mod manager;
#[cfg(unix)]
pub(crate) mod transport;

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "transport_test.rs"]
mod transport_tests;

#[cfg(all(test, unix))]
#[path = "conn_test.rs"]
mod conn_tests;

#[cfg(all(test, unix))]
#[path = "manager_test.rs"]
mod manager_tests;

use kaya_pty_protocol::HostErrorCode;
use portable_pty::{MasterPty, PtySize};
use sha2::{Digest, Sha256};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::Arc;

/// macOS 托管 PTY 上线总闸（L8 正式开启；非 macOS 及 `KAYA_VERIFY_MANIFEST` 隔离验收自动旁路）。
#[allow(dead_code)]
pub(crate) const HOSTED_PTY_ROLLOUT_ENABLED: bool = true;

#[used]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__TEXT,__kaya_pty"))]
static BUNDLED_PTY_HOST_SHA256: [u8; 64] =
    bundled_pty_host_digest_bytes(option_env!("KAYA_PTY_HOST_SHA256"));

const fn bundled_pty_host_digest_bytes(value: Option<&str>) -> [u8; 64] {
    let mut bytes = [0; 64];
    if let Some(digest) = value {
        let digest = digest.as_bytes();
        assert!(digest.len() == bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            bytes[i] = digest[i];
            i += 1;
        }
    }
    bytes
}

#[allow(dead_code)]
pub(crate) fn bundled_pty_host_sha256() -> Option<&'static str> {
    let bytes = std::hint::black_box(&BUNDLED_PTY_HOST_SHA256);
    (bytes[0] != 0).then(|| std::str::from_utf8(bytes).expect("validated pty-host bundle digest"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct PtyHostArtifact {
    pub source_path: PathBuf,
    pub sha256: String,
    pub version: String,
}

#[allow(dead_code)]
pub(crate) fn resolve_pty_host_artifact(resource_dir: Option<PathBuf>) -> Option<PtyHostArtifact> {
    let sha256 = bundled_pty_host_sha256()?.to_owned();
    let version = option_env!("KAYA_PTY_HOST_VERSION")?.to_owned();
    let bundled = resource_dir.map(|d| d.join("pty-host").join("kaya-pty-host"));
    #[cfg(debug_assertions)]
    let bundled = bundled.filter(|p| p.is_file()).or_else(|| {
        Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/pty-host/kaya-pty-host"))
    });
    Some(PtyHostArtifact {
        source_path: bundled?,
        sha256,
        version,
    })
}

/// 决定当前进程是否启用 hosted PTY：仅 macOS 生效；`KAYA_VERIFY_MANIFEST` 隔离验收自动旁路，
/// 除非测试显式传入 `rollout_override = Some(true)`。
#[allow(dead_code)]
pub(crate) fn pty_host_runtime_allowed(
    rollout_override: Option<bool>,
    verify_manifest_present: bool,
) -> bool {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (rollout_override, verify_manifest_present);
        false
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(explicit) = rollout_override {
            return explicit;
        }
        HOSTED_PTY_ROLLOUT_ENABLED && !verify_manifest_present
    }
}

#[allow(dead_code)]
pub(crate) fn has_clean_path_segments(path: &Path) -> bool {
    let raw = path.as_os_str().as_encoded_bytes();
    !raw.is_empty()
        && !matches!(raw.last(), Some(b'/') | Some(b'\\'))
        && !raw
            .split(|&b| b == b'/' || b == b'\\')
            .any(|s| s == b"." || s == b"..")
}

/// 启动外部 `kaya-pty-host` 二进制前以 `O_NOFOLLOW` + 常规文件 + 非全局可写 + SHA-256 严格验真。
#[allow(dead_code)]
pub(crate) fn verify_binary_sha256_nofollow(
    path: &Path,
    expected_sha256: &str,
) -> Result<String, HostErrorCode> {
    if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HostErrorCode::AuthFailed);
    }
    if !has_clean_path_segments(path) {
        return Err(HostErrorCode::InvalidId);
    }
    #[cfg(unix)]
    let mut file = {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| HostErrorCode::AuthFailed)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(f.as_raw_fd(), &mut st) } != 0
            || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_size <= 0
            || (st.st_mode & 0o002) != 0
        {
            return Err(HostErrorCode::AuthFailed);
        }
        f
    };
    #[cfg(not(unix))]
    let mut file = std::fs::File::open(path).map_err(|_| HostErrorCode::AuthFailed)?;

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|_| HostErrorCode::IoFatal)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(HostErrorCode::AuthFailed);
    }
    Ok(actual)
}

#[allow(dead_code)]
pub(crate) const HOST_WRITE_CHUNK_BYTES: usize = 16 * 1024;

#[allow(dead_code)]
pub(crate) type WriteDispatchFn = Arc<dyn Fn(&[u8]) -> Result<(), String> + Send + Sync>;

/// 托管会话的 `Write + Send` 适配：在 `PtyState` 锁外执行远端写入，断连即报 `BrokenPipe`。
#[allow(dead_code)]
pub(crate) struct HostPtyWriter {
    alive: Arc<AtomicBool>,
    dispatch: WriteDispatchFn,
}

#[allow(dead_code)]
impl HostPtyWriter {
    pub(crate) fn new(alive: Arc<AtomicBool>, dispatch: WriteDispatchFn) -> Self {
        Self { alive, dispatch }
    }
}

impl Write for HostPtyWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.alive.load(SeqCst) {
            return Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "session_disconnected",
            ));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk = &buf[..buf.len().min(HOST_WRITE_CHUNK_BYTES)];
        (self.dispatch)(chunk).map_err(|e| io::Error::new(ErrorKind::BrokenPipe, e))?;
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 托管会话的 `MasterPty + Send` 适配：仅原子缓存行列，锁内零 I/O；真实 `Resize` RPC 由上层在锁外发送。
#[allow(dead_code)]
#[derive(Clone)]
pub(crate) struct HostPtyMaster {
    packed_size: Arc<AtomicU32>,
}

#[allow(dead_code)]
impl HostPtyMaster {
    pub(crate) fn new(cols: u16, rows: u16) -> Self {
        Self {
            packed_size: Arc::new(AtomicU32::new(pack_size(cols, rows))),
        }
    }

    pub(crate) fn update_cached_size(&self, cols: u16, rows: u16) {
        self.packed_size.store(pack_size(cols, rows), SeqCst);
    }
}

fn pack_size(cols: u16, rows: u16) -> u32 {
    ((cols.max(1) as u32) << 16) | (rows.max(1) as u32)
}

impl MasterPty for HostPtyMaster {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        self.update_cached_size(size.cols, size.rows);
        Ok(())
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        let v = self.packed_size.load(SeqCst);
        Ok(PtySize {
            cols: (v >> 16) as u16,
            rows: (v & 0xffff) as u16,
            pixel_width: 0,
            pixel_height: 0,
        })
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn Read + Send>> {
        Err(anyhow::anyhow!(
            "hosted pty master does not support direct reader"
        ))
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn Write + Send>> {
        Err(anyhow::anyhow!(
            "hosted pty master does not support direct writer"
        ))
    }

    #[cfg(unix)]
    fn process_group_leader(&self) -> Option<libc::pid_t> {
        None
    }

    #[cfg(unix)]
    fn as_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        None
    }

    #[cfg(unix)]
    fn tty_name(&self) -> Option<PathBuf> {
        None
    }
}
