//! 缺少包管理器时，安装官方 npm 发行包内的独立 CLI。归档和主程序分别验摘要。

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use std::path::{Path, PathBuf};

pub(super) use kaya_core::agents::detect::managed_codex_owns as owns;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use kaya_core::agents::detect::{
    is_managed_codex_version_path, managed_codex_bin_dir, managed_codex_owns_in as owns_in,
    MANAGED_CODEX_PROGRAM as VENDOR_BIN,
};

pub(super) const LABEL: &str = "release";

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod registry;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn archive_partial(version: &str) -> String {
    format!("codex-{version}-darwin-arm64.part")
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn registry_client() -> Result<reqwest::Client, &'static str> {
    use kaya_core::net::{proxy::ProxyScope, proxy_reqwest::build_reqwest12_for};
    use std::time::Duration;
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(45))
        .timeout(Duration::from_secs(600));
    build_reqwest12_for(ProxyScope::Updates, builder).map_err(|_| registry::DOWNLOAD_FAILED)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
async fn fetch_archive(
    client: &reqwest::Client,
    release: &registry::Release,
    partial: &Path,
    progress: &impl Fn(String),
) -> Result<(), &'static str> {
    use registry::{DOWNLOAD_FAILED, INTEGRITY_FAILED};
    use reqwest::header::{CONTENT_RANGE, RANGE};
    use std::os::unix::fs::MetadataExt;
    use tokio::io::AsyncWriteExt;

    let archive_bytes = release.archive_size(client).await?;
    const PATH_FAILED: &str = "codex_release_path_failed";

    // 调用者持安装锁。中断时保留已经写完的前缀，下次从同一官方发行包续传。
    let mut out = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(partial)
        .await
        .map_err(|_| PATH_FAILED)?;
    let meta = out.metadata().await.map_err(|_| PATH_FAILED)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(PATH_FAILED);
    }
    if meta.len() > archive_bytes {
        out.set_len(0).await.map_err(|_| PATH_FAILED)?;
    }
    let mut received = out.metadata().await.map_err(|_| PATH_FAILED)?.len();
    if received == archive_bytes {
        return Ok(());
    }
    progress(format!("正在下载 Codex {} 官方发行包", release.version));
    for attempt in 0..2 {
        let offset = received;
        let request = if offset == 0 {
            client.get(&release.url)
        } else {
            progress(format!("从 {} MiB 续传 Codex", offset / (1024 * 1024)));
            client
                .get(&release.url)
                .header(RANGE, format!("bytes={offset}-"))
        };
        let mut response = request
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| DOWNLOAD_FAILED)?;
        if offset == 0 {
            if response.status() != reqwest::StatusCode::OK {
                return Err(INTEGRITY_FAILED);
            }
        } else {
            let expected = format!("bytes {offset}-{}/{archive_bytes}", archive_bytes - 1);
            if response.status() != reqwest::StatusCode::PARTIAL_CONTENT
                || response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|range| range.to_str().ok())
                    != Some(expected.as_str())
            {
                out.set_len(0).await.map_err(|_| PATH_FAILED)?;
                return Err(INTEGRITY_FAILED);
            }
        }
        let mut last_reported = received;
        while let Ok(Some(chunk)) = response.chunk().await {
            received += chunk.len() as u64;
            if received > archive_bytes {
                out.set_len(0).await.map_err(|_| PATH_FAILED)?;
                return Err(INTEGRITY_FAILED);
            }
            out.write_all(&chunk).await.map_err(|_| PATH_FAILED)?;
            if received - last_reported >= 8 * 1024 * 1024 {
                progress(format!("Codex 已下载 {} MiB", received / (1024 * 1024)));
                last_reported = received;
            }
        }
        out.flush().await.map_err(|_| PATH_FAILED)?;
        if received == archive_bytes {
            out.sync_all().await.map_err(|_| PATH_FAILED)?;
            return Ok(());
        }
        if attempt == 1 || received == offset {
            return Err(DOWNLOAD_FAILED);
        }
    }
    Err(DOWNLOAD_FAILED)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn open_verified_archive(
    archive: &Path,
    expected: &[u8; 64],
) -> Result<std::fs::File, &'static str> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    use sha2::{Digest, Sha512};

    const PATH_FAILED: &str = "codex_release_path_failed";
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(archive)
        .map_err(|_| PATH_FAILED)?;
    let meta = file.metadata().map_err(|_| PATH_FAILED)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(PATH_FAILED);
    }
    let mut hash = Sha512::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = file.read(&mut buffer).map_err(|_| PATH_FAILED)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    if hash.finalize()[..] != expected[..] {
        return Err("codex_release_integrity_failed");
    }
    file.seek(SeekFrom::Start(0)).map_err(|_| PATH_FAILED)?;
    Ok(file)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn root() -> Option<PathBuf> {
    managed_codex_bin_dir()?.parent().map(Path::to_owned)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn prepare_install_entry(root: &Path, live: &Path) -> Result<(), &'static str> {
    use std::fs;
    use std::io::ErrorKind;
    use std::os::unix::fs::MetadataExt;

    const PATH_FAILED: &str = "codex_release_path_failed";
    let entry = match fs::symlink_metadata(live) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Ok(entry) if entry.file_type().is_symlink() => entry,
        _ => return Err(PATH_FAILED),
    };
    let target = fs::read_link(live).map_err(|_| PATH_FAILED)?;
    let owned = target.is_absolute()
        && (is_managed_codex_version_path(root, &target)
            || root
                .canonicalize()
                .is_ok_and(|root| is_managed_codex_version_path(&root, &target)));
    if !owned || !fs::metadata(live).is_err_and(|err| err.kind() == ErrorKind::NotFound) {
        return Err(PATH_FAILED);
    }
    // 调用方持安装锁。先移除归属明确的坏入口，下载结束后仍以不覆盖的方式发布。
    let current = fs::symlink_metadata(live).map_err(|_| PATH_FAILED)?;
    if !current.file_type().is_symlink()
        || (entry.dev(), entry.ino()) != (current.dev(), current.ino())
    {
        return Err(PATH_FAILED);
    }
    fs::remove_file(live).map_err(|_| PATH_FAILED)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn managed_release_version(name: &std::ffi::OsStr) -> Option<&str> {
    let (version, id) = name.to_str()?.split_once('-')?;
    (semver::Version::parse(version).is_ok()
        && uuid::Uuid::parse_str(id).is_ok_and(|uuid| {
            uuid.get_version() == Some(uuid::Version::Random) && uuid.to_string() == id
        }))
    .then_some(version)
}

/// 镜像或缓存落后时，更新不得降级。
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn can_update_managed_release(root: &Path, program: &Path, target: &str) -> bool {
    let Some(name) = program
        .strip_prefix(root.join("versions"))
        .ok()
        .and_then(|rel| rel.components().next())
    else {
        return false;
    };
    let installed =
        managed_release_version(name.as_os_str()).and_then(|v| semver::Version::parse(v).ok());
    installed
        .zip(semver::Version::parse(target).ok())
        .is_some_and(|(old, new)| old <= new)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn uninstall_managed_release(root: &Path, live: &Path) -> Result<(), &'static str> {
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    const NOT_OWNED: &str = "codex_release_not_owned";
    const REMOVE_FAILED: &str = "codex_release_remove_failed";
    let root = root.canonicalize().map_err(|_| NOT_OWNED)?;
    let link = fs::symlink_metadata(live).map_err(|_| NOT_OWNED)?;
    let installed = live.canonicalize().map_err(|_| NOT_OWNED)?;
    if !link.is_symlink() || !is_managed_codex_version_path(&root, &installed) {
        return Err(NOT_OWNED);
    }
    let versions = root.join("versions");
    let active = installed
        .strip_prefix(&versions)
        .ok()
        .and_then(|path| path.components().next())
        .map(|component| component.as_os_str())
        .ok_or(NOT_OWNED)?;
    let version = managed_release_version(active).ok_or(NOT_OWNED)?;
    let remove = |path: &Path| fs::remove_dir_all(path).map_err(|_| REMOVE_FAILED);
    // 更新时保留上一版本供正在运行的终端使用。显式卸载时回收这些发行包。
    for entry in fs::read_dir(&versions).map_err(|_| REMOVE_FAILED)? {
        let entry = entry.map_err(|_| REMOVE_FAILED)?;
        let name = entry.file_name();
        if name != active
            && managed_release_version(&name).is_some()
            && entry.file_type().map_err(|_| REMOVE_FAILED)?.is_dir()
        {
            remove(&entry.path())?;
        }
    }
    for entry in fs::read_dir(&root).map_err(|_| REMOVE_FAILED)? {
        let entry = entry.map_err(|_| REMOVE_FAILED)?;
        let name = entry.file_name();
        let Some(version) = name
            .to_str()
            .and_then(|s| s.strip_prefix("codex-"))
            .and_then(|s| s.strip_suffix("-darwin-arm64.part"))
        else {
            continue;
        };
        if semver::Version::parse(version).is_err() {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path()).map_err(|_| REMOVE_FAILED)?;
        if meta.is_file() && meta.nlink() == 1 && meta.uid() == unsafe { libc::geteuid() } {
            fs::remove_file(entry.path()).map_err(|_| REMOVE_FAILED)?;
        }
    }
    let current = fs::symlink_metadata(live).map_err(|_| NOT_OWNED)?;
    if !current.is_symlink()
        || (link.dev(), link.ino()) != (current.dev(), current.ino())
        || live.canonicalize().as_deref().ok() != Some(installed.as_path())
    {
        return Err(NOT_OWNED);
    }
    let active = versions.join(active);
    let detached = versions.join(format!("{version}-{}", uuid::Uuid::new_v4()));
    // 先原子移走程序目录。入口删除失败时可恢复原路径，避免留下已损坏的安装。
    fs::rename(&active, &detached).map_err(|_| REMOVE_FAILED)?;
    if fs::remove_file(live).is_err() {
        let _ = fs::rename(&detached, &active);
        return Err(REMOVE_FAILED);
    }
    remove(&detached)
}

pub(super) fn command_label(action: kaya_core::agents::AgentActionKind) -> String {
    format!("Codex · {}", super::action_verb(action))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) async fn run(
    action: kaya_core::agents::AgentActionKind,
    progress: impl Fn(String),
) -> Result<(), String> {
    run_in(&root().ok_or("agents_no_home")?, action, progress).await
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
async fn run_in(
    root: &Path,
    action: kaya_core::agents::AgentActionKind,
    progress: impl Fn(String),
) -> Result<(), String> {
    use std::fs::{self, DirBuilder};
    use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt};
    use std::time::Duration;

    use kaya_core::agents::AgentActionKind;
    use kaya_core::chat_runtime::codex_launch::verify_system_codex;

    struct Staging(PathBuf);
    impl Drop for Staging {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let live = root.join("bin/codex");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .map_err(|_| "codex_release_path_failed")?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("install.lock"))
        .map_err(|_| "codex_release_path_failed")?;
    let lock_meta = lock.metadata().map_err(|_| "codex_release_path_failed")?;
    if !lock_meta.is_file()
        || lock_meta.nlink() != 1
        || lock_meta.uid() != unsafe { libc::geteuid() }
    {
        return Err("codex_release_path_failed".into());
    }
    lock.try_lock().map_err(|_| "agents_task_busy")?;
    if action == AgentActionKind::Uninstall {
        let root = root.to_path_buf();
        return tokio::task::spawn_blocking(move || {
            let _lock = lock;
            uninstall_managed_release(&root, &live).map_err(String::from)
        })
        .await
        .map_err(|_| "codex_release_remove_failed")?;
    }
    if action == AgentActionKind::Update && !owns_in(root, Some(&live)) {
        return Err("codex_release_not_owned".into());
    }
    if action == AgentActionKind::Install {
        prepare_install_entry(root, &live)?;
    }

    let client = registry_client()?;
    let release = registry::Release::latest(&client).await?;
    if action == AgentActionKind::Update {
        let installed = live
            .canonicalize()
            .map_err(|_| "codex_release_path_failed")?;
        let canonical_root = root
            .canonicalize()
            .map_err(|_| "codex_release_path_failed")?;
        if !can_update_managed_release(&canonical_root, &installed, &release.version) {
            return Err(super::codex_install_conflict());
        }
        let target = release.version.clone();
        let is_current = tokio::task::spawn_blocking(move || {
            verify_system_codex(&installed).is_ok_and(|(version, _)| version == target)
        })
        .await
        .map_err(|_| "codex_release_integrity_failed")?;
        if is_current {
            return Ok(());
        }
    }

    let staging = Staging(root.join(format!(".download-{}", uuid::Uuid::new_v4())));
    DirBuilder::new()
        .mode(0o700)
        .create(&staging.0)
        .map_err(|_| "codex_release_path_failed")?;
    let package = staging.0.join("unpacked");
    fs::create_dir(&package).map_err(|_| "codex_release_path_failed")?;
    let archive = staging.0.join("codex.tgz");
    let partial = root.join(archive_partial(&release.version));
    fetch_archive(&client, &release, &partial, &progress).await?;
    fs::rename(partial, &archive).map_err(|_| "codex_release_path_failed")?;
    let verified_archive =
        tokio::task::spawn_blocking(move || open_verified_archive(&archive, &release.sha512))
            .await
            .map_err(|_| "codex_release_integrity_failed")??;

    // 归档完整字节与 npm 签名的摘要一致才解包。
    progress("正在解包并校验 Codex".into());
    let unpacked = tokio::time::timeout(
        Duration::from_secs(45),
        tokio::process::Command::new("/usr/bin/tar")
            .arg("-xf")
            .arg("-")
            .arg("-C")
            .arg(&package)
            .stdin(verified_archive)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "codex_release_unpack_failed")?
    .map_err(|_| "codex_release_unpack_failed")?;
    if !unpacked.status.success() {
        return Err("codex_release_unpack_failed".into());
    }
    let exe = package.join(VENDOR_BIN);
    let closure_exe = exe.clone();
    let (verified_version, _) =
        tokio::task::spawn_blocking(move || verify_system_codex(&closure_exe))
            .await
            .map_err(|_| "codex_release_integrity_failed")?
            .map_err(|_| "codex_release_integrity_failed")?;
    let vendor = exe
        .parent()
        .and_then(Path::parent)
        .ok_or("codex_release_unpack_failed")?;
    if !vendor.join("bin/codex-code-mode-host").is_file() || !vendor.join("codex-path/rg").is_file()
    {
        return Err("codex_release_unpack_failed".into());
    }
    if verified_version != release.version {
        return Err("codex_release_version_failed".into());
    }

    let versions = root.join("versions");
    fs::create_dir_all(&versions).map_err(|_| "codex_release_path_failed")?;
    let version_dir = versions.join(format!("{}-{}", release.version, uuid::Uuid::new_v4()));
    let link = staging.0.join("codex");
    symlink(version_dir.join(VENDOR_BIN), &link).map_err(|_| "codex_release_path_failed")?;
    fs::create_dir_all(live.parent().ok_or("codex_release_path_failed")?)
        .map_err(|_| "codex_release_path_failed")?;
    fs::rename(&package, &version_dir).map_err(|_| "codex_release_path_failed")?;
    let publish = match action {
        AgentActionKind::Install => {
            // hard_link 不覆盖同名入口，源符号链接作为一个目录项发布。
            fs::hard_link(&link, &live)
        }
        AgentActionKind::Update => {
            if !owns_in(root, Some(&live)) {
                let _ = fs::remove_dir_all(&version_dir);
                return Err("codex_release_not_owned".into());
            }
            fs::rename(&link, &live)
        }
        AgentActionKind::Uninstall => unreachable!(),
    };
    if publish.is_err() {
        let _ = fs::remove_dir_all(&version_dir);
        return Err("codex_release_path_failed".into());
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[test]
fn managed_release_accepts_signed_npm_metadata_and_rejects_substitution() {
    // 官方平台包的公开签名样本。只有原始包名、完整版本和摘要的组合才可通过。
    let mut metadata = serde_json::json!({
        "name":"@openai/codex",
        "version":"0.177.3-darwin-arm64",
        "dist":{
            "integrity":"sha512-/4rFPacshtHKmpRinmg62hWbwsz0B6Wyg9obRGdqMxrRzMMIGIgaqudqZ7mJQY2GbOa7dG251WDX8Lwq1zGEow==",
            "signatures":[{"keyid":"SHA256:DhQ8wR5APBvFHLF/+Tc+AYvPOdTpcIDqOhxsBHRwC7U",
                "sig":"MEUCIQCrSDdIGRKlvBc1peB62Z2TqcuXfOtlyc1rX6gQ7jdXTwIgelzEkXBoXx5i1WUb93CHntAADiaChJLTMMziD+T4zAM="}]
        }
    });
    let release = registry::Release::from_metadata("0.177.3", &metadata).unwrap();
    assert_eq!(
        release.url,
        "https://registry.npmjs.org/@openai/codex/-/codex-0.177.3-darwin-arm64.tgz"
    );
    assert!(registry::Release::from_metadata("0.177.4", &metadata).is_err());
    metadata["version"] = "0.177.4-darwin-arm64".into();
    assert!(registry::Release::from_metadata("0.177.4", &metadata).is_err());
    metadata["version"] = "0.177.3-darwin-arm64".into();
    metadata["dist"]["integrity"] = "sha512-fkt62/+9me24/hk4qhAR/1TZa32xDOIjk9G3kG2F1ylcopsKMnvGlKELkLk3iSJL8XAkQ/M7hZYGEvQdwAbNPA==".into();
    assert!(registry::Release::from_metadata("0.177.3", &metadata).is_err());
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[test]
fn archive_verification_rejects_links_and_unverified_content() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("codex.tgz");
    fs::write(&archive, b"unverified archive").unwrap();
    assert_eq!(
        open_verified_archive(&archive, &[0; 64]).unwrap_err(),
        "codex_release_integrity_failed"
    );
    let entry = dir.path().join("entry");
    symlink(&archive, &entry).unwrap();
    assert_eq!(
        open_verified_archive(&entry, &[0; 64]).unwrap_err(),
        "codex_release_path_failed"
    );
    fs::remove_file(&entry).unwrap();
    fs::hard_link(&archive, &entry).unwrap();
    assert_eq!(
        open_verified_archive(&entry, &[0; 64]).unwrap_err(),
        "codex_release_path_failed"
    );
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[test]
fn managed_update_never_downgrades_a_newer_release() {
    let root = Path::new("/runtime");
    let target = "0.177.3";
    for version in ["0.177.0", target, "9.0.0", "unverified"] {
        let program = root
            .join(format!("versions/{version}-{}", uuid::Uuid::new_v4()))
            .join(VENDOR_BIN);
        assert_eq!(
            can_update_managed_release(root, &program, target),
            version == target || version == "0.177.0"
        );
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[test]
fn install_reclaims_only_a_dangling_managed_entry() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("bin/codex");
    fs::create_dir(live.parent().unwrap()).unwrap();
    let unrelated = dir.path().join("external/bin/codex");
    symlink(&unrelated, &live).unwrap();
    assert!(prepare_install_entry(dir.path(), &live).is_err());
    assert_eq!(fs::read_link(&live).unwrap(), unrelated);
    fs::remove_file(&live).unwrap();

    let managed = dir.path().join("versions/test-release").join(VENDOR_BIN);
    symlink(&managed, &live).unwrap();
    fs::create_dir_all(managed.parent().unwrap()).unwrap();
    fs::write(&managed, b"active package").unwrap();
    assert!(prepare_install_entry(dir.path(), &live).is_err());
    assert_eq!(fs::read_link(&live).unwrap(), managed);
    fs::remove_file(managed).unwrap();
    prepare_install_entry(dir.path(), &live).unwrap();
    assert!(!live.is_symlink());
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[tokio::test]
async fn uninstall_removes_owned_versions_and_preserves_other_files() {
    use std::fs;
    use std::os::unix::fs::symlink;

    use kaya_core::agents::AgentActionKind;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("runtime");
    let live = root.join("bin/codex");
    let versions = root.join("versions");
    let active = versions.join(format!("0.177.1-{}", uuid::Uuid::new_v4()));
    let earlier = versions.join(format!("0.177.0-{}", uuid::Uuid::new_v4()));
    for release in [&active, &earlier] {
        let program = release.join(VENDOR_BIN);
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::write(program, b"managed program").unwrap();
    }
    let external = dir.path().join("external-codex");
    fs::create_dir(&external).unwrap();
    let outside_program = external.join("codex");
    fs::write(&outside_program, b"external program").unwrap();
    let outside_link = versions.join(format!("0.177.1-{}", uuid::Uuid::new_v4()));
    symlink(&external, &outside_link).unwrap();
    symlink(&external, earlier.join("external-link")).unwrap();
    let unrelated = versions.join("manual-backup");
    fs::create_dir(&unrelated).unwrap();
    let history = dir.path().join("history.jsonl");
    fs::write(&history, b"history").unwrap();
    let partial = root.join(archive_partial("0.177.3"));
    fs::write(&partial, b"partial download").unwrap();

    fs::create_dir_all(live.parent().unwrap()).unwrap();
    symlink(&outside_program, &live).unwrap();
    assert_eq!(
        run_in(&root, AgentActionKind::Uninstall, |_| {}).await,
        Err("codex_release_not_owned".into())
    );
    assert_eq!(fs::read_link(&live).unwrap(), outside_program);
    assert!(earlier.is_dir());

    fs::remove_file(&live).unwrap();
    symlink(active.join(VENDOR_BIN), &live).unwrap();
    run_in(&root, AgentActionKind::Uninstall, |_| {})
        .await
        .unwrap();
    assert!(!live.is_symlink());
    assert!(!active.exists());
    assert!(!earlier.exists());
    assert!(!partial.exists());
    assert!(unrelated.is_dir());
    assert_eq!(fs::read_link(&outside_link).unwrap(), external);
    assert_eq!(fs::read(outside_program).unwrap(), b"external program");
    assert_eq!(fs::read(history).unwrap(), b"history");
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[test]
fn uninstall_restores_program_when_launcher_cannot_be_removed() {
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("bin/codex");
    let version_dir = dir
        .path()
        .join(format!("versions/0.177.1-{}", uuid::Uuid::new_v4()));
    let program = version_dir.join(VENDOR_BIN);
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    fs::write(&program, b"installed program").unwrap();
    let bin = live.parent().unwrap();
    fs::create_dir(bin).unwrap();
    symlink(&program, &live).unwrap();
    fs::set_permissions(bin, fs::Permissions::from_mode(0o500)).unwrap();
    let result = uninstall_managed_release(dir.path(), &live);
    fs::set_permissions(bin, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(result, Err("codex_release_remove_failed"));
    assert_eq!(fs::read_link(&live).unwrap(), program);
    assert_eq!(fs::read(&live).unwrap(), b"installed program");
    assert_eq!(
        fs::read_dir(version_dir.parent().unwrap()).unwrap().count(),
        1
    );
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[tokio::test(flavor = "current_thread")]
#[ignore = "下载官方发行包，安装位置使用测试临时目录"]
async fn official_codex_release_installs_without_a_package_manager() {
    use kaya_core::agents::AgentActionKind;
    use kaya_core::chat_runtime::codex_launch::verify_system_codex;
    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let dir = tempfile::tempdir().unwrap();
    let launcher = dir.path().join("bin/codex");
    std::fs::create_dir(launcher.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(
        dir.path()
            .join("versions/interrupted-release")
            .join(VENDOR_BIN),
        &launcher,
    )
    .unwrap();
    let target = registry::Release::latest(&registry_client().unwrap())
        .await
        .unwrap()
        .version;
    let archive_fixture = std::env::var_os("KAYA_CODEX_INSTALL_TEST_PARTIAL_ARCHIVE");
    if let Some(fixture) = &archive_fixture {
        std::fs::copy(fixture, dir.path().join(archive_partial(&target))).unwrap();
    }
    run_in(dir.path(), AgentActionKind::Install, |line| {
        eprintln!("{line}")
    })
    .await
    .unwrap();
    assert!(owns_in(dir.path(), Some(&launcher)));
    let installed = launcher.canonicalize().unwrap();
    assert_eq!(verify_system_codex(&installed).unwrap().0, target);
    run_in(dir.path(), AgentActionKind::Update, |_| {})
        .await
        .unwrap();
    assert_eq!(launcher.canonicalize().unwrap(), installed);
    if let Some(previous) = std::env::var_os("KAYA_CODEX_INSTALL_TEST_PREVIOUS_BINARY") {
        let previous = PathBuf::from(previous).canonicalize().unwrap();
        let (version, _) = verify_system_codex(&previous).unwrap();
        assert_ne!(version, target);
        let older = dir
            .path()
            .join(format!("versions/{version}-{}", uuid::Uuid::new_v4()))
            .join(VENDOR_BIN);
        std::fs::create_dir_all(older.parent().unwrap()).unwrap();
        std::fs::copy(previous, &older).unwrap();
        std::fs::remove_file(&launcher).unwrap();
        std::os::unix::fs::symlink(&older, &launcher).unwrap();
        let fixture = archive_fixture.expect("真实升级测试需要官方归档夹具");
        std::fs::copy(fixture, dir.path().join(archive_partial(&target))).unwrap();
        run_in(dir.path(), AgentActionKind::Update, |_| {})
            .await
            .unwrap();
        let upgraded = launcher.canonicalize().unwrap();
        assert_ne!(upgraded, older.canonicalize().unwrap());
        assert_eq!(verify_system_codex(&upgraded).unwrap().0, target);
        assert!(older.is_file());
    }
    run_in(dir.path(), AgentActionKind::Uninstall, |_| {})
        .await
        .unwrap();
    assert!(!launcher.is_symlink());
    assert!(!installed.exists());
    assert_eq!(
        std::fs::read_dir(dir.path().join("versions"))
            .unwrap()
            .count(),
        0
    );
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub(super) async fn run(
    _: kaya_core::agents::AgentActionKind,
    _: impl Fn(String),
) -> Result<(), String> {
    Err("platform_unsupported".into())
}
