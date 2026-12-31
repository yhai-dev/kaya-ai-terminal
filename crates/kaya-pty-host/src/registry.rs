#[cfg(unix)]
mod imp {
    use crate::ipc::{
        ensure_secure_dir_0700, has_clean_path_segments, is_valid_auth_token,
        verify_secure_dir_0700,
    };
    use kaya_pty_protocol::{
        registry_lock_path, registry_path, socket_path_for, token_file_path, HostErrorCode, HostId,
        HostRecord, HostRole, RegistryManifest,
    };
    use std::fs::File;
    use std::io::{ErrorKind, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    const MAX_REGISTRY_BYTES: u64 = 1024 * 1024;
    const MAX_TOKEN_BYTES: u64 = 256;

    pub struct RegistryLock {
        _file: File,
    }

    impl RegistryLock {
        pub fn acquire(control_dir: &Path) -> Result<Self, HostErrorCode> {
            ensure_secure_dir_0700(control_dir)?;
            let file = open_regular_nofollow_rw(&registry_lock_path(control_dir))?;
            while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    return Err(HostErrorCode::IoFatal);
                }
            }
            Ok(Self { _file: file })
        }

        pub fn load_pruned(
            &self,
            control_dir: &Path,
            runtime_dir: &Path,
        ) -> Result<RegistryManifest, HostErrorCode> {
            let mut manifest = read_registry_raw(control_dir)?;
            let mut pruned = false;
            let mut dead = Vec::new();
            manifest.hosts.retain(|h| {
                if is_host_alive(h.pid, h.started_at) {
                    true
                } else {
                    pruned = true;
                    dead.push(h.clone());
                    false
                }
            });
            for h in dead {
                cleanup_host_artifacts(control_dir, runtime_dir, &h, &manifest.hosts);
            }
            if pruned {
                write_registry_atomic(control_dir, &manifest)?;
            }
            Ok(manifest)
        }

        pub fn register_host(
            &self,
            control_dir: &Path,
            runtime_dir: &Path,
            record: HostRecord,
        ) -> Result<(), HostErrorCode> {
            let mut manifest = self.load_pruned(control_dir, runtime_dir)?;
            manifest.hosts.retain(|h| h.host_id != record.host_id);
            manifest.hosts.push(record);
            write_registry_atomic(control_dir, &manifest)
        }

        pub fn mark_draining(
            &self,
            control_dir: &Path,
            runtime_dir: &Path,
            host_id: &HostId,
        ) -> Result<bool, HostErrorCode> {
            let mut manifest = self.load_pruned(control_dir, runtime_dir)?;
            let mut changed = false;
            for h in &mut manifest.hosts {
                if &h.host_id == host_id && h.role != HostRole::Draining {
                    h.role = HostRole::Draining;
                    changed = true;
                }
            }
            if changed {
                write_registry_atomic(control_dir, &manifest)?;
            }
            Ok(changed)
        }

        pub fn unregister_host(
            &self,
            control_dir: &Path,
            runtime_dir: &Path,
            host_id: &HostId,
        ) -> Result<(), HostErrorCode> {
            let mut manifest = read_registry_raw(control_dir)?;
            let mut removed = Vec::new();
            manifest.hosts.retain(|h| {
                if &h.host_id == host_id {
                    removed.push(h.clone());
                    false
                } else {
                    true
                }
            });
            for h in removed {
                cleanup_host_artifacts(control_dir, runtime_dir, &h, &manifest.hosts);
            }
            write_registry_atomic(control_dir, &manifest)
        }
    }

    pub fn is_host_alive(pid: u32, started_at: u64) -> bool {
        let Ok(p) = i32::try_from(pid) else {
            return false;
        };
        if p <= 1 || started_at == 0 {
            return false;
        }
        #[cfg(target_os = "macos")]
        {
            const SZOMB: u32 = 5;
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let rc = unsafe {
                libc::proc_pidinfo(
                    p,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    size,
                )
            };
            if rc != size || info.pbi_status == SZOMB {
                return false;
            }
            ((info.pbi_start_tvsec << 20) | (info.pbi_start_tvusec / 1000)) == started_at
        }
        #[cfg(not(target_os = "macos"))]
        {
            if unsafe { libc::kill(p, 0) } == 0 {
                true
            } else {
                std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
            }
        }
    }

    pub fn read_host_role(control_dir: &Path, host_id: &HostId) -> Option<HostRole> {
        let manifest = read_registry_raw(control_dir).ok()?;
        manifest
            .hosts
            .into_iter()
            .find(|h| &h.host_id == host_id)
            .map(|h| h.role)
    }

    pub fn write_token_file(path: &Path, token: &str) -> Result<(), HostErrorCode> {
        if !is_valid_auth_token(token) || !has_clean_path_segments(path) {
            return Err(HostErrorCode::InvalidId);
        }
        let parent = path.parent().ok_or(HostErrorCode::InvalidId)?;
        ensure_secure_dir_0700(parent)?;
        write_atomic_0600(path, token.as_bytes())
    }

    pub fn read_token_file(path: &Path) -> Result<String, HostErrorCode> {
        let bytes = read_regular_0600(path, MAX_TOKEN_BYTES)?;
        let token = std::str::from_utf8(&bytes)
            .map_err(|_| HostErrorCode::AuthFailed)?
            .trim()
            .to_owned();
        if !is_valid_auth_token(&token) {
            return Err(HostErrorCode::AuthFailed);
        }
        Ok(token)
    }

    pub(crate) fn open_regular_nofollow_rw(path: &Path) -> Result<File, HostErrorCode> {
        if !has_clean_path_segments(path) {
            return Err(HostErrorCode::InvalidId);
        }
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| HostErrorCode::IoFatal)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(f.as_raw_fd(), &mut st) } != 0
            || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_uid != unsafe { libc::geteuid() }
        {
            return Err(HostErrorCode::AuthFailed);
        }
        let fl = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFL) };
        if fl < 0
            || unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETFL, fl & !libc::O_NONBLOCK) } < 0
        {
            return Err(HostErrorCode::IoFatal);
        }
        if (st.st_mode & 0o077) != 0 && unsafe { libc::fchmod(f.as_raw_fd(), 0o600) } != 0 {
            return Err(HostErrorCode::IoFatal);
        }
        Ok(f)
    }

    fn read_regular_0600(path: &Path, max_bytes: u64) -> Result<Vec<u8>, HostErrorCode> {
        if !has_clean_path_segments(path) {
            return Err(HostErrorCode::InvalidId);
        }
        let parent = path.parent().ok_or(HostErrorCode::InvalidId)?;
        verify_secure_dir_0700(parent)?;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| {
                if e.kind() == ErrorKind::NotFound {
                    HostErrorCode::NotFound
                } else {
                    HostErrorCode::AuthFailed
                }
            })?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(f.as_raw_fd(), &mut st) } != 0
            || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || st.st_uid != unsafe { libc::geteuid() }
            || (st.st_mode & 0o077) != 0
            || st.st_size < 0
            || (st.st_size as u64) > max_bytes
        {
            return Err(HostErrorCode::AuthFailed);
        }
        let mut out = Vec::with_capacity((st.st_size as usize).min(max_bytes as usize));
        f.take(max_bytes + 1)
            .read_to_end(&mut out)
            .map_err(|_| HostErrorCode::IoFatal)?;
        if (out.len() as u64) > max_bytes {
            return Err(HostErrorCode::AuthFailed);
        }
        Ok(out)
    }

    fn write_atomic_0600(dest: &Path, bytes: &[u8]) -> Result<(), HostErrorCode> {
        let parent = dest.parent().ok_or(HostErrorCode::InvalidId)?;
        let name = dest
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(HostErrorCode::InvalidId)?;
        let tmp = parent.join(format!(".{name}.tmp.{}", uuid::Uuid::new_v4()));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)
            .map_err(|_| HostErrorCode::IoFatal)?;
        let res = (|| {
            if unsafe { libc::fchmod(f.as_raw_fd(), 0o600) } != 0 {
                return Err(HostErrorCode::IoFatal);
            }
            f.write_all(bytes).map_err(|_| HostErrorCode::IoFatal)?;
            f.sync_all().map_err(|_| HostErrorCode::IoFatal)?;
            drop(f);
            std::fs::rename(&tmp, dest).map_err(|_| HostErrorCode::IoFatal)
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    }

    fn read_registry_raw(control_dir: &Path) -> Result<RegistryManifest, HostErrorCode> {
        let path = registry_path(control_dir);
        match read_regular_0600(&path, MAX_REGISTRY_BYTES) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
            Err(HostErrorCode::NotFound) => Ok(RegistryManifest::default()),
            Err(e) => Err(e),
        }
    }

    fn write_registry_atomic(
        control_dir: &Path,
        manifest: &RegistryManifest,
    ) -> Result<(), HostErrorCode> {
        ensure_secure_dir_0700(control_dir)?;
        let bytes = serde_json::to_vec_pretty(manifest).map_err(|_| HostErrorCode::Internal)?;
        write_atomic_0600(&registry_path(control_dir), &bytes)
    }

    fn is_direct_child(dir: &Path, candidate: &Path) -> bool {
        has_clean_path_segments(candidate) && candidate.parent() == Some(dir)
    }

    fn cleanup_host_artifacts(
        control_dir: &Path,
        runtime_dir: &Path,
        record: &HostRecord,
        surviving: &[HostRecord],
    ) {
        let sock = PathBuf::from(&record.socket_path);
        let expected_sock = socket_path_for(runtime_dir, &record.host_id).ok();
        let sock_in_use = surviving
            .iter()
            .any(|live| live.host_id == record.host_id || Path::new(&live.socket_path) == sock);
        if verify_secure_dir_0700(runtime_dir).is_ok()
            && expected_sock.as_deref() == Some(sock.as_path())
            && is_direct_child(runtime_dir, &sock)
            && !sock_in_use
        {
            if let Ok(m) = std::fs::symlink_metadata(&sock) {
                if !m.file_type().is_symlink() && m.file_type().is_socket() {
                    let _ = std::fs::remove_file(&sock);
                }
            }
        }
        let tok = PathBuf::from(&record.token_file);
        let expected_tok = token_file_path(control_dir, &record.host_id);
        let tok_in_use = surviving
            .iter()
            .any(|live| live.host_id == record.host_id || Path::new(&live.token_file) == tok);
        if verify_secure_dir_0700(control_dir).is_ok()
            && tok == expected_tok
            && is_direct_child(control_dir, &tok)
            && !tok_in_use
        {
            if let Ok(m) = std::fs::symlink_metadata(&tok) {
                if !m.file_type().is_symlink() && m.file_type().is_file() {
                    let _ = std::fs::remove_file(&tok);
                }
            }
        }
    }
}

#[cfg(unix)]
pub use imp::*;
