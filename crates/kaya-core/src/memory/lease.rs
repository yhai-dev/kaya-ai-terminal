//! Codex 原生记忆的线程失效与擦除代际。清空持独占锁，读取和提交短持共享锁。
use super::store::{is_missing_path_with_non_dir_ancestor, rename_atomic};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
const AUTHORITY_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(20);
const AUTHORITY_LOCK_RETRY_LIMIT: usize = 250;

// 不对未经验证的目录调用 chmod，尤其不能跟随工作区内的链接。
pub(super) fn ensure_control_dir(path: &Path) -> Result<(), LeaseDenyCode> {
    use std::io::ErrorKind;
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(e)
            if e.kind() == ErrorKind::AlreadyExists
                && path.symlink_metadata().is_ok_and(|m| m.is_dir()) =>
        {
            Ok(())
        }
        _ => Err(LeaseDenyCode::Io),
    }
}

// 擦除代际使用同目录独占临时文件，不复用可被链接替换的固定文件名。
fn write_control_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    let tmp = tmp.into_temp_path();
    rename_atomic(&tmp, path)
}

pub(super) fn acquire_pending_lock(memory_root: &Path) -> Result<File, String> {
    acquire_control_lock(memory_root, "pending.lock")
}

fn acquire_control_lock(memory_root: &Path, file_name: &str) -> Result<File, String> {
    let locks_dir = memory_root.join("locks");
    for path in [memory_root, &locks_dir] {
        ensure_control_dir(path).map_err(|_| "config_lock_dir_failed")?;
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts
        .open(locks_dir.join(file_name))
        .map_err(|e| format!("config_lock_open_failed: {e}"))?;
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err("config_lock_open_failed".into());
    }
    for attempt in 0..AUTHORITY_LOCK_RETRY_LIMIT {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                if attempt + 1 == AUTHORITY_LOCK_RETRY_LIMIT {
                    return Err("config_lock_busy".to_string());
                }
                std::thread::sleep(AUTHORITY_LOCK_RETRY_INTERVAL);
            }
            Err(e) => return Err(format!("config_lock_failed: {e}")),
        }
    }
    Err("config_lock_busy".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LeaseDenyCode {
    #[error("scope_mismatch")]
    ScopeMismatch,
    #[error("memory_lock_busy")]
    LockBusy,
    #[error("memory_authority_corrupt")]
    Corrupt,
    #[error("memory_authority_io")]
    Io,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ScopeAuthorityState {
    scope_key: String,
    pub thread_invalidation_epoch: u64,
    pub native_home_erasure_epoch: u64,
}

pub struct ScopeAuthorityStore {
    root: PathBuf,
    scope_key: String,
}
pub fn validate_scope_key(scope_key: &str) -> Result<(), LeaseDenyCode> {
    if scope_key.is_empty()
        || scope_key == "."
        || scope_key == ".."
        || scope_key.contains('/')
        || scope_key.contains('\\')
        || scope_key.contains('\0')
    {
        return Err(LeaseDenyCode::ScopeMismatch);
    }
    let mut comps = Path::new(scope_key).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(()),
        _ => Err(LeaseDenyCode::ScopeMismatch),
    }
}

fn scope_dir(root: &Path, key: &str) -> PathBuf {
    root.join("scopes").join(key)
}
impl ScopeAuthorityStore {
    pub fn open_or_init(root: &Path, key: &str) -> Result<Self, LeaseDenyCode> {
        validate_scope_key(key)?;
        let store = Self {
            root: root.to_owned(),
            scope_key: key.to_owned(),
        };
        let (_guard, state) = Self::lock_current(root, key, true)?;
        if state.is_none() {
            store.save(&ScopeAuthorityState {
                scope_key: key.to_owned(),
                thread_invalidation_epoch: 0,
                native_home_erasure_epoch: 0,
            })?;
        }
        Ok(store)
    }
    fn authority_path(&self) -> PathBuf {
        scope_dir(&self.root, &self.scope_key).join("authority.json")
    }
    fn authority_lock_path(&self) -> PathBuf {
        scope_dir(&self.root, &self.scope_key).join("authority.lock")
    }
    fn read_state_unlocked(&self) -> Result<ScopeAuthorityState, LeaseDenyCode> {
        let bytes = std::fs::read(self.authority_path()).map_err(|_| LeaseDenyCode::Io)?;
        let state: ScopeAuthorityState =
            serde_json::from_slice(&bytes).map_err(|_| LeaseDenyCode::Corrupt)?;
        if state.scope_key != self.scope_key {
            return Err(LeaseDenyCode::ScopeMismatch);
        }
        Ok(state)
    }
    fn save(&self, state: &ScopeAuthorityState) -> Result<(), LeaseDenyCode> {
        let bytes = serde_json::to_vec(state).map_err(|_| LeaseDenyCode::Corrupt)?;
        write_control_file(&self.authority_path(), &bytes).map_err(|_| LeaseDenyCode::Io)
    }
    pub(super) fn lock_current(
        root: &Path,
        key: &str,
        exclusive: bool,
    ) -> Result<(File, Option<ScopeAuthorityState>), LeaseDenyCode> {
        for _ in 0..AUTHORITY_LOCK_RETRY_LIMIT {
            match Self::try_lock(root, key, exclusive) {
                Err(LeaseDenyCode::LockBusy) => std::thread::sleep(AUTHORITY_LOCK_RETRY_INTERVAL),
                result => return result,
            }
        }
        Err(LeaseDenyCode::LockBusy)
    }
    pub fn read_state(&self) -> Result<ScopeAuthorityState, LeaseDenyCode> {
        let root = &self.root;
        Self::read_existing(root, &self.scope_key)?.ok_or(LeaseDenyCode::Io)
    }
    pub fn advance(&self, erase: bool) -> Result<ScopeAuthorityState, LeaseDenyCode> {
        let root = &self.root;
        let (guard, state) = Self::lock_current(root, &self.scope_key, true)?;
        let mut state = state.ok_or(LeaseDenyCode::Io)?;
        state.thread_invalidation_epoch = state
            .thread_invalidation_epoch
            .checked_add(1)
            .ok_or(LeaseDenyCode::Corrupt)?;
        if erase {
            state.native_home_erasure_epoch = state
                .native_home_erasure_epoch
                .checked_add(1)
                .ok_or(LeaseDenyCode::Corrupt)?;
        }
        // 先在持久锁上记录已初始化，防止清空后丢失记录被解释成第零代。
        if guard.metadata().map_err(|_| LeaseDenyCode::Io)?.len() == 0 {
            guard
                .set_len(1)
                .and_then(|_| guard.sync_all())
                .map_err(|_| LeaseDenyCode::Io)?;
        }
        self.save(&state)?;
        Ok(state)
    }
    pub fn read_existing(
        memory_root: &Path,
        scope_key: &str,
    ) -> Result<Option<ScopeAuthorityState>, LeaseDenyCode> {
        validate_scope_key(scope_key)?;
        match std::fs::symlink_metadata(memory_root) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(LeaseDenyCode::Io);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if is_missing_path_with_non_dir_ancestor(memory_root) {
                    return Err(LeaseDenyCode::Io);
                }
                return Ok(None);
            }
            Err(_) => return Err(LeaseDenyCode::Io),
        }
        let scopes_dir = memory_root.join("scopes");
        match std::fs::symlink_metadata(&scopes_dir) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(LeaseDenyCode::Io);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(LeaseDenyCode::Io),
        }
        let dir = scopes_dir.join(scope_key);
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(LeaseDenyCode::Io);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(LeaseDenyCode::Io),
        }
        Ok(Self::lock_current(memory_root, scope_key, false)?.1)
    }

    /// 系统 Codex 在持此锁期间核验并同步入队，随后立即释放。
    /// 即使 authority.json 尚未存在也要占住同一把锁，避免首次擦除跨过入队点。
    pub(crate) fn try_lock_codex_submission(
        memory_root: &Path,
        scope_key: &str,
    ) -> Result<(File, Option<ScopeAuthorityState>), LeaseDenyCode> {
        Self::try_lock(memory_root, scope_key, false)
    }

    /// 同一代际的提交、读取和工作区复核可并发进行。只有推进失效代际需要独占。
    pub(crate) fn try_lock(
        memory_root: &Path,
        scope_key: &str,
        exclusive: bool,
    ) -> Result<(File, Option<ScopeAuthorityState>), LeaseDenyCode> {
        use std::io::ErrorKind;
        validate_scope_key(scope_key)?;
        let dir = scope_dir(memory_root, scope_key);
        let scopes = memory_root.join("scopes");
        for path in [memory_root, &scopes, &dir] {
            ensure_control_dir(path)?;
        }
        let store = Self {
            root: memory_root.to_owned(),
            scope_key: scope_key.to_owned(),
        };
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let guard = opts
            .open(store.authority_lock_path())
            .map_err(|_| LeaseDenyCode::Io)?;
        if !guard.metadata().is_ok_and(|meta| meta.is_file()) {
            return Err(LeaseDenyCode::Io);
        }
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&guard.metadata().map_err(|_| LeaseDenyCode::Io)?)
            != 1
        {
            return Err(LeaseDenyCode::Io);
        }
        (if exclusive {
            guard.try_lock()
        } else {
            guard.try_lock_shared()
        })
        .map_err(|err| match err {
            std::fs::TryLockError::WouldBlock => LeaseDenyCode::LockBusy,
            _ => LeaseDenyCode::Io,
        })?;
        let state = match std::fs::symlink_metadata(store.authority_path()) {
            Ok(meta) if meta.is_file() => {
                #[cfg(unix)]
                if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                    return Err(LeaseDenyCode::Io);
                }
                Some(store.read_state_unlocked()?)
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if guard.metadata().map_err(|_| LeaseDenyCode::Io)?.len() != 0 {
                    return Err(LeaseDenyCode::Corrupt);
                }
                None
            }
            _ => return Err(LeaseDenyCode::Io),
        };
        Ok((guard, state))
    }
}
#[cfg(all(test, unix))]
mod control_files_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn pending_queue_rejects_redirected_lock_and_never_writes_outside_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("memory");
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("locks")).unwrap();
        assert!(acquire_pending_lock(&root).is_err());
        assert!(std::fs::read_dir(outside).unwrap().next().is_none());
    }

    #[test]
    fn erasure_does_not_overwrite_files_linked_to_staging_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ScopeAuthorityStore::open_or_init(tmp.path(), "explicit-global").unwrap();
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, b"unchanged").unwrap();
        symlink(&outside, store.authority_path().with_extension("json.tmp")).unwrap();
        let result = store.advance(true);
        assert_eq!(std::fs::read(&outside).unwrap(), b"unchanged");
        let state = store.read_state().unwrap();
        assert_eq!(state.native_home_erasure_epoch, u64::from(result.is_ok()));
    }
}
