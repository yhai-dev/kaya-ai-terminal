//! 安装专用文件操作：拒绝链接/非普通文件，有界读取，排他备份与原子读回。
use super::*;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
pub(super) const MAX_FILE: u64 = 4 * 1024 * 1024;
pub(super) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub(super) fn normalized(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("observation_invalid_path".into());
    }
    super::super::config_lock::validate_components(path).map_err(|err| match err.as_str() {
        "config_lock_device_namespace" => "observation_device_namespace".to_owned(),
        "config_lock_symlink" => "observation_symlink".to_owned(),
        "config_lock_reparse_point" => "observation_reparse_point".to_owned(),
        _ => "observation_file_io".to_owned(),
    })?;
    let mut current = path;
    let mut suffix = Vec::new();
    while !current.exists() {
        suffix.push(
            current
                .file_name()
                .ok_or("observation_invalid_path")?
                .to_owned(),
        );
        current = current.parent().ok_or("observation_invalid_path")?;
    }
    let mut result = current.canonicalize().map_err(|_| "observation_file_io")?;
    for part in suffix.into_iter().rev() {
        result.push(part);
    }
    Ok(result)
}
pub(super) fn validate_path(path: &Path) -> Result<(), String> {
    use crate::agents::config_lock::{component_gate, PathComponentGate};
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        // 前缀 / 根只做路径拼接,不 stat(canonicalize 产物在 Windows 上带
        // verbatim 前缀,单独成路径会被 API 拒绝);但前缀必须是正常盘符 /
        // UNC,设备命名空间显式拒绝而不是「stat 可能通过」。
        match component_gate(&component) {
            PathComponentGate::Skip => continue,
            PathComponentGate::Reject => return Err("observation_device_namespace".into()),
            PathComponentGate::Stat => {}
        }
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                let system_alias =
                    cfg!(target_os = "macos") && matches!(current.to_str(), Some("/var" | "/tmp"));
                if meta.file_type().is_symlink() && !system_alias {
                    return Err("observation_symlink".into());
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        return Err("observation_reparse_point".into());
                    }
                }
                if current == path && !meta.is_file() {
                    return Err("observation_not_regular_file".into());
                }
                if current != path && !meta.is_dir() && !system_alias {
                    return Err("observation_not_directory".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("observation_file_io".into()),
        }
    }
    Ok(())
}
pub(super) fn read(path: &Path) -> Result<Option<Vec<u8>>, String> {
    read_bounded(path, MAX_FILE)
}
pub(super) fn read_helper(path: &Path) -> Result<Option<Vec<u8>>, String> {
    read_bounded(path, 128 * 1024 * 1024)
}
fn read_bounded(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, String> {
    validate_path(path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("observation_file_io".into()),
    };
    let before = file.metadata().map_err(|_| "observation_file_io")?;
    if !before.is_file() || before.len() > limit {
        return Err("observation_file_limit".into());
    }
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "observation_file_io")?;
    if bytes.len() as u64 > limit {
        return Err("observation_file_limit".into());
    }
    let after = file.metadata().map_err(|_| "observation_file_io")?;
    if before.len() != after.len() || before.modified().ok() != after.modified().ok() {
        return Err("observation_external_edit".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let current = std::fs::symlink_metadata(path).map_err(|_| "observation_file_io")?;
        if current.dev() != before.dev() || current.ino() != before.ino() {
            return Err("observation_external_edit".into());
        }
    }
    Ok(Some(bytes))
}
pub(super) fn mkdir(path: &Path) -> Result<(), String> {
    validate_path(&path.join(".directory-check"))?;
    crate::data_root::create_dir_all_0700(path)
}
pub(super) fn exclusive(path: &Path, bytes: &[u8], executable: bool) -> Result<(), String> {
    validate_path(path)?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if executable { 0o700 } else { 0o600 })
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    #[cfg(not(unix))]
    let _ = executable;
    let mut file = opts.open(path).map_err(|_| "observation_file_io")?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| "observation_file_io")?;
    let actual = if executable {
        read_helper(path)?
    } else {
        read(path)?
    };
    if actual.as_deref() != Some(bytes) {
        return Err("observation_readback_failed".into());
    }
    Ok(())
}
pub(super) fn replace(
    path: &Path,
    expected: Option<&[u8]>,
    next: Option<&[u8]>,
) -> Result<(), String> {
    if read(path)?.as_deref() != expected {
        return Err("observation_external_edit".into());
    }
    let parent = path.parent().ok_or("observation_invalid_path")?;
    mkdir(parent)?;
    if let Some(next) = next {
        let tmp = parent.join(format!(
            "{}.kaya-observation.{}.tmp",
            path.file_name()
                .ok_or("observation_invalid_path")?
                .to_string_lossy(),
            uuid::Uuid::new_v4()
        ));
        exclusive(&tmp, next, path.extension().is_some_and(|e| e == "sh"))?;
        if read(path)?.as_deref() != expected {
            let _ = std::fs::remove_file(&tmp);
            return Err("observation_external_edit".into());
        }
        std::fs::rename(&tmp, path).map_err(|_| "observation_file_io")?;
    } else if expected.is_some() {
        std::fs::remove_file(path).map_err(|_| "observation_file_io")?;
    }
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|f| f.sync_all())
        .map_err(|_| "observation_file_io")?;
    if read(path)?.as_deref() != next {
        return Err("observation_readback_failed".into());
    }
    Ok(())
}
pub(super) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|_| "observation_manifest_invalid")?;
    replace(path, read(path)?.as_deref(), Some(&bytes))
}
pub(super) fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
    #[cfg(unix)]
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != unsafe { libc::geteuid() }
            || meta.permissions().mode() & 0o077 != 0
            || meta.nlink() != 1
        {
            return Err("observation_control_permissions".into());
        }
    }
    read(path)?
        .map(|bytes| {
            serde_json::from_slice(&bytes).map_err(|_| "observation_manifest_invalid".into())
        })
        .transpose()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    /// 设备命名空间路径必须在校验阶段显式拒绝(不是继续 stat 靠运气)。
    #[test]
    fn device_namespace_paths_are_rejected_explicitly() {
        for path in [
            r"\\.\GLOBALROOT\Device\HarddiskVolume1",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1",
        ] {
            assert_eq!(
                validate_path(Path::new(path)),
                Err("observation_device_namespace".into()),
                "{path}"
            );
            assert_eq!(
                normalized(Path::new(path)),
                Err("observation_device_namespace".into()),
                "normalized 必须传播同一固定短码: {path}"
            );
        }
        // 正常盘符 / verbatim 盘符仍可校验(文件不存在时 NotFound 放行)。
        for path in [r"C:\kaya\missing.json", r"\\?\C:\kaya\missing.json"] {
            assert!(validate_path(Path::new(path)).is_ok(), "{path}");
        }
        let local = std::env::temp_dir().join("kaya-observation-missing.json");
        assert!(validate_path(&local).is_ok());
        // UNC 白名单只做组件级断言,不在测试里触发真实 SMB / DNS 解析。
        use crate::agents::config_lock::{component_gate, PathComponentGate};
        let prefix = Path::new(r"\\server\share\kaya\missing.json")
            .components()
            .next()
            .unwrap();
        assert_eq!(component_gate(&prefix), PathComponentGate::Skip);
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;

    /// `normalized()` 必须与 `validate_path()` 使用同一组 `observation_*`
    /// 固定错误短码，不把底层 `config_lock_*` 短码泄露出模块边界。
    #[test]
    fn normalized_maps_validate_components_errors_to_observation_codes() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        let link = temp.path().join("link");
        std::fs::write(&real, b"x").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert_eq!(
            validate_path(&link),
            Err("observation_symlink".into()),
            "validate_path must reject symlinks with observation_symlink"
        );
        assert_eq!(
            normalized(&link),
            Err("observation_symlink".into()),
            "normalized must map config_lock_symlink to observation_symlink"
        );
        assert_eq!(
            normalized(&link.join("child.json")),
            Err("observation_symlink".into()),
            "normalized must propagate observation_symlink for paths under symlinked dirs"
        );
    }
}
