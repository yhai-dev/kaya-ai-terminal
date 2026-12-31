//! 宿主配置及受控文件的原子落盘工具。
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
pub fn ensure_dir_0700(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o700);
        fs::set_permissions(path, perms)?;
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn is_transient_windows_rename_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5 | 32 | 33 | 1224))
}

#[cfg(windows)]
pub(crate) const WINDOWS_RENAME_RETRY_DELAYS: &[std::time::Duration] = &[
    std::time::Duration::from_millis(10),
    std::time::Duration::from_millis(20),
    std::time::Duration::from_millis(30),
    std::time::Duration::from_millis(50),
    std::time::Duration::from_millis(75),
    std::time::Duration::from_millis(100),
    std::time::Duration::from_millis(125),
    std::time::Duration::from_millis(150),
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(200),
];

#[cfg(any(windows, test))]
pub(crate) fn rename_atomic_with(
    mut op: impl FnMut() -> io::Result<()>,
    mut is_transient: impl FnMut(&io::Error) -> bool,
    retry_delays: &[std::time::Duration],
) -> io::Result<()> {
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(err) if is_transient(&err) && attempt < retry_delays.len() => {
                let delay = retry_delays[attempt];
                attempt += 1;
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// 同文件系统原子重命名。
///
/// Windows 下杀毒软件、EDR 或文件索引器可能在关闭写句柄后短暂持有无 `FILE_SHARE_DELETE`
/// 的扫描句柄或内存映射，导致紧随其后的 `fs::rename` 瞬态报
/// `ERROR_ACCESS_DENIED (5)` / `ERROR_SHARING_VIOLATION (32)` / `ERROR_LOCK_VIOLATION (33)` /
/// `ERROR_USER_MAPPED_FILE (1224)`；对这四类瞬态错误做有界退避重试（总预算约 2s），
/// 首次成功与非瞬态错误及 Unix 路径零等待直接返回。
pub(crate) fn rename_atomic(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        rename_atomic_with(
            || fs::rename(from, to),
            is_transient_windows_rename_error,
            WINDOWS_RENAME_RETRY_DELAYS,
        )
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

/// 写入并 `sync_all` 单个临时/暂存文件（Unix 下收紧为 `0o600`），供原子 rename 发布前调用。
pub(crate) fn write_staged_file_0600(tmp: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = tmp.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = f.metadata()?;
        if m.permissions().mode() & 0o777 != 0o600 {
            let mut perms = m.permissions();
            perms.set_mode(0o600);
            fs::set_permissions(tmp, perms)?;
        }
    }
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    Ok(())
}

/// 原子写整文件并保证 0o600:写同目录 `<name>.tmp` → fsync → rename。
///
/// 复刻 conversation.rs::write_conv_file 的落盘纪律:
/// `fs::rename` 同文件系统下原子,读者要么看到旧文件要么看到完整新文件;
/// rename 前 sync_all 保证内容已上稳定存储,避免掉电后 rename 生效但
/// 内容还在 page cache 留下空文件。tmp 的 mode 即 rename 后目标文件的
/// mode,故 0o600 在 OpenOptions 创建期生效;崩溃残留的同名 .tmp
/// (旧版本 0644)会被 truncate 复用,顺手修正其过宽权限。
pub fn write_atomic_0600(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // 同目录 `<文件名>.tmp`,与 conversation.rs 的 `<id>.json.tmp` 同款。
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    write_staged_file_0600(&tmp, bytes)?;
    rename_atomic(&tmp, path)?;
    Ok(())
}

/// 检查路径因 `NotFound` 失败时，是否存在某个已落盘祖先实际上不是目录
///（Windows 对 `file_as_dir\sub` 返回 `ERROR_PATH_NOT_FOUND` 映射到 `NotFound`，必须 fail-closed）。
pub(crate) fn is_missing_path_with_non_dir_ancestor(path: &Path) -> bool {
    let mut cur = path.parent();
    while let Some(p) = cur {
        if p.as_os_str().is_empty() {
            break;
        }
        match fs::symlink_metadata(p) {
            Ok(m) => return !m.is_dir(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                cur = p.parent();
            }
            Err(_) => return true,
        }
    }
    false
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn atomic_write_creates_0600_file_and_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("core.json");
        write_atomic_0600(&p, b"{\"entries\":[]}").unwrap();
        write_atomic_0600(&p, b"{\"entries\":[1]}").unwrap(); // 覆盖不留 tmp 残留
        assert_eq!(std::fs::read(&p).unwrap(), b"{\"entries\":[1]}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn rename_atomic_retries_only_transient_windows_sharing_errors() {
        let zero_delays = [std::time::Duration::ZERO; 4];
        let mut calls = 0usize;
        rename_atomic_with(
            || {
                calls += 1;
                match calls {
                    1 => Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "transient av lock",
                    )),
                    2 => Err(io::Error::from_raw_os_error(1224)),
                    _ => Ok(()),
                }
            },
            is_transient_windows_rename_error,
            &zero_delays,
        )
        .unwrap();
        assert_eq!(calls, 3);

        // 非瞬态错误（如 NotFound）必须首次即失败，不空等重试。
        let mut permanent_calls = 0usize;
        let err = rename_atomic_with(
            || {
                permanent_calls += 1;
                Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
            },
            is_transient_windows_rename_error,
            &zero_delays,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(permanent_calls, 1);

        // 瞬态错误耗尽预算后返回最后一次错误（1 次首试 + 3 次重试 = 4 次）。
        let mut exhausted_calls = 0usize;
        let err = rename_atomic_with(
            || {
                exhausted_calls += 1;
                Err(io::Error::from_raw_os_error(32))
            },
            is_transient_windows_rename_error,
            &[std::time::Duration::ZERO; 3],
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(32));
        assert_eq!(exhausted_calls, 4);
    }
}
