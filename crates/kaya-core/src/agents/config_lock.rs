//! Agent 配置的共同路径锁。固定 inode 不删除，覆盖读、修改、写和读回；
//! 不按 Kaya profile 分锁，避免两个 profile 覆盖同一份用户配置。
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    marker::PhantomData,
    path::{Path, PathBuf},
    rc::Rc,
};

thread_local! { static HELD: RefCell<HashMap<PathBuf, (File, usize)>> = RefCell::new(HashMap::new()); }

#[derive(Debug)]
pub struct ConfigPathGuard {
    path: PathBuf,
    _thread: PhantomData<Rc<()>>,
}

pub fn acquire(path: &Path) -> Result<ConfigPathGuard, String> {
    acquire_until(
        path,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

pub fn acquire_until(path: &Path, deadline: std::time::Instant) -> Result<ConfigPathGuard, String> {
    validate_components(path)?;
    let parent = path.parent().ok_or("config_lock_invalid_path")?;
    std::fs::create_dir_all(parent).map_err(|_| "config_lock_io")?;
    let parent = parent.canonicalize().map_err(|_| "config_lock_io")?;
    let path = parent.join(path.file_name().ok_or("config_lock_invalid_path")?);
    if HELD.with(|held| {
        let mut h = held.borrow_mut();
        if let Some((_, n)) = h.get_mut(&path) {
            *n += 1;
            true
        } else {
            false
        }
    }) {
        return Ok(ConfigPathGuard {
            path,
            _thread: PhantomData,
        });
    }
    let lock_path = path.with_file_name(format!(
        "{}.kaya-config.lock",
        path.file_name().unwrap().to_string_lossy()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(&lock_path).map_err(|_| "config_lock_io")?;
    let meta = file.metadata().map_err(|_| "config_lock_io")?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err("config_lock_reparse_point".into());
        }
    }
    if !meta.is_file() {
        return Err("config_lock_invalid_file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| "config_lock_io")?;
    }
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err("config_lock_busy".into()),
            Err(_) => return Err("config_lock_io".into()),
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let current = std::fs::symlink_metadata(&lock_path).map_err(|_| "config_lock_io")?;
        if current.dev() != meta.dev() || current.ino() != meta.ino() {
            return Err("config_lock_replaced".into());
        }
    }
    #[cfg(windows)]
    {
        let current = options.open(&lock_path).map_err(|_| "config_lock_io")?;
        let first = windows_identity(&file).ok_or("config_lock_reparse_point")?;
        if windows_identity(&current) != Some(first) {
            return Err("config_lock_replaced".into());
        }
    }
    HELD.with(|held| {
        held.borrow_mut().insert(path.clone(), (file, 1));
    });
    Ok(ConfigPathGuard {
        path,
        _thread: PhantomData,
    })
}

/// 组件遍历门禁:真实实体必须 stat;允许的前缀 / 根只做路径拼接;设备命名
/// 空间与未知前缀**显式拒绝**(fail-closed),绝不以「stat 可能通过」代替判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathComponentGate {
    Stat,
    Skip,
    Reject,
}

/// 只接受正常盘符 / UNC 形态的前缀:`C:`、`\\?\C:`、`\\server\share`、
/// `\\?\UNC\server\share`。`\\.\GLOBALROOT`(`DeviceNS`)与 `\\?` 非盘符
/// (`Verbatim`,含 `\\?\GLOBALROOT` / `\\?\Volume{..}`)等设备命名空间一律拒绝。
pub(crate) fn prefix_gate(prefix: &std::path::Prefix<'_>) -> PathComponentGate {
    match prefix {
        std::path::Prefix::Disk(_)
        | std::path::Prefix::VerbatimDisk(_)
        | std::path::Prefix::UNC(_, _)
        | std::path::Prefix::VerbatimUNC(_, _) => PathComponentGate::Skip,
        std::path::Prefix::DeviceNS(_) | std::path::Prefix::Verbatim(_) => {
            PathComponentGate::Reject
        }
    }
}

/// 前缀 / 根不是可检验实体(不可能是指向别处的链接),但前缀必须是白名单形态;
/// 其余组件(含最终路径)逐个 stat。
pub(crate) fn component_gate(component: &std::path::Component<'_>) -> PathComponentGate {
    match component {
        std::path::Component::Prefix(prefix) => prefix_gate(&prefix.kind()),
        std::path::Component::RootDir => PathComponentGate::Skip,
        std::path::Component::CurDir
        | std::path::Component::ParentDir
        | std::path::Component::Normal(_) => PathComponentGate::Stat,
    }
}

pub(crate) fn validate_components(path: &Path) -> Result<(), String> {
    let mut part = PathBuf::new();
    for component in path.components() {
        part.push(component);
        match component_gate(&component) {
            PathComponentGate::Skip => continue,
            PathComponentGate::Reject => return Err("config_lock_device_namespace".into()),
            PathComponentGate::Stat => {}
        }
        match std::fs::symlink_metadata(&part) {
            Ok(meta) => {
                // macOS 的系统级 /var 与 /tmp 是平台固定别名；用户目录内链接不跟随。
                let system_alias =
                    cfg!(target_os = "macos") && matches!(part.to_str(), Some("/var" | "/tmp"));
                if meta.file_type().is_symlink() && !system_alias {
                    return Err("config_lock_symlink".into());
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        return Err("config_lock_reparse_point".into());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("config_lock_io".into()),
        }
    }
    Ok(())
}
#[cfg(windows)]
fn windows_identity(file: &File) -> Option<(u32, u64)> {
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

impl Drop for ConfigPathGuard {
    fn drop(&mut self) {
        HELD.with(|held| {
            let mut h = held.borrow_mut();
            if let Some((_, n)) = h.get_mut(&self.path) {
                *n -= 1;
                if *n == 0 {
                    h.remove(&self.path);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 前缀白名单全集:只放行正常盘符 / UNC;设备命名空间与未知 verbatim
    /// 显式拒绝(不能被「跳过 stat」隐式接受)。
    #[test]
    fn prefix_gate_accepts_only_disk_and_unc_prefixes() {
        use std::ffi::OsStr;
        use std::path::Prefix;
        let server = OsStr::new("server");
        let share = OsStr::new("share");
        for allowed in [
            Prefix::Disk(b'C'),
            Prefix::VerbatimDisk(b'C'),
            Prefix::UNC(server, share),
            Prefix::VerbatimUNC(server, share),
        ] {
            assert_eq!(
                prefix_gate(&allowed),
                PathComponentGate::Skip,
                "正常盘符 / UNC 必须放行: {allowed:?}"
            );
        }
        for rejected in [Prefix::DeviceNS(server), Prefix::Verbatim(share)] {
            assert_eq!(
                prefix_gate(&rejected),
                PathComponentGate::Reject,
                "设备命名空间 / 未知前缀必须显式拒绝: {rejected:?}"
            );
        }
    }

    /// 组件门禁:根只拼路径,普通组件逐个 stat;Unix 真实路径语义不变。
    #[test]
    fn component_gate_matches_platform_paths() {
        use std::path::{Component, Path};
        let path = Path::new("/var/tmp/x");
        let components: Vec<_> = path.components().collect();
        assert_eq!(
            component_gate(&components[0]),
            PathComponentGate::Skip,
            "根不参与 stat"
        );
        assert_eq!(component_gate(&components[1]), PathComponentGate::Stat);
        assert_eq!(
            component_gate(&Component::Normal(std::ffi::OsStr::new("a"))),
            PathComponentGate::Stat
        );
        assert_eq!(component_gate(&Component::CurDir), PathComponentGate::Stat);
        assert_eq!(
            component_gate(&Component::ParentDir),
            PathComponentGate::Stat
        );
    }

    /// Windows 真实 `Path::components()`(仅 Windows 运行,Windows target 编译):
    /// 正常盘符 / UNC 放行,`\\.\GLOBALROOT` 与 `\\?\GLOBALROOT` 显式拒绝。
    #[cfg(windows)]
    #[test]
    fn windows_device_namespace_prefixes_are_rejected() {
        use std::path::{Component, Path};
        fn gate(path: &str) -> PathComponentGate {
            Path::new(path)
                .components()
                .find_map(|component| match component {
                    Component::Prefix(prefix) => Some(prefix_gate(&prefix.kind())),
                    _ => None,
                })
                .expect("Windows 绝对路径必须有前缀组件")
        }
        assert_eq!(gate(r"C:\kaya"), PathComponentGate::Skip);
        assert_eq!(gate(r"\\server\share\kaya"), PathComponentGate::Skip);
        assert_eq!(gate(r"\\?\C:\kaya"), PathComponentGate::Skip);
        assert_eq!(gate(r"\\?\UNC\server\share\kaya"), PathComponentGate::Skip);
        assert_eq!(
            gate(r"\\.\GLOBALROOT\Device\HarddiskVolume1"),
            PathComponentGate::Reject
        );
        assert_eq!(
            gate(r"\\?\GLOBALROOT\Device\HarddiskVolume1"),
            PathComponentGate::Reject
        );
        // 拒绝必须真的落到校验结果上,而不是隐式 stat。
        assert_eq!(
            validate_components(Path::new(r"\\.\GLOBALROOT\Device")),
            Err("config_lock_device_namespace".into())
        );
        assert_eq!(
            validate_components(Path::new(r"\\?\GLOBALROOT\Device")),
            Err("config_lock_device_namespace".into())
        );
    }

    /// canonicalize 产物(Windows 上是 verbatim 路径)必须仍能通过校验 ——
    /// 否则安装 / 证据读取在 Windows 上会一直 Unreadable。
    #[test]
    fn canonical_path_still_validates() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().canonicalize().unwrap();
        validate_components(&canonical).unwrap();
        validate_components(&canonical.join("config.json")).unwrap();
        std::fs::write(canonical.join("config.json"), b"{}").unwrap();
        validate_components(&canonical.join("config.json")).unwrap();
    }

    #[test]
    fn path_lock_is_reentrant_and_keeps_its_inode() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        let guard = acquire(&path).unwrap();
        let nested = acquire(&path).unwrap();
        let lock = temp.path().join("config.json.kaya-config.lock");
        assert!(lock.exists());
        drop(nested);
        drop(guard);
        assert!(lock.exists());
    }
    #[test]
    fn other_writer_waits_for_entire_transaction() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.json");
        let guard = acquire(&path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _g = acquire(&path).unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err());
        drop(guard);
        rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
    }
}
