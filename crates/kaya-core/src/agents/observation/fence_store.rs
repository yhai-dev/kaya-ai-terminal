//! 限制性 scope 文件：固定 inode 锁覆盖 RMW，数据原子替换并 fsync/read-back。
use super::fence::{FenceError, ScopeSnapshot};
use crate::coordination::work_store::gate_epoch::GateEpoch;
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) const MAX_SCOPES: usize = 256;
const MAX_STORE_BYTES: u64 = 512 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScopeDocument {
    pub schema_version: u32,
    /// 所有 <= 此值的跨进程失效均已有对应耐久限制；有缺口时不能签新票。
    #[serde(default = "initial_epoch")]
    pub durable_epoch: u64,
    #[serde(default)]
    pub settled_epochs: Vec<u64>,
    pub scopes: Vec<ScopeSnapshot>,
    /// 已撤出活动表但尚未完成最终复核的退休意图；启动时必须恢复为限制状态。
    #[serde(default)]
    pub retiring: Vec<ScopeSnapshot>,
}
fn initial_epoch() -> u64 {
    1
}
impl Default for ScopeDocument {
    fn default() -> Self {
        Self {
            schema_version: 1,
            durable_epoch: 1,
            settled_epochs: vec![],
            scopes: vec![],
            retiring: vec![],
        }
    }
}
pub(crate) struct FenceStore {
    pub path: PathBuf,
    pub epoch: Arc<GateEpoch>,
}
impl FenceStore {
    pub fn open(path: &Path) -> Result<Self, FenceError> {
        if !path.is_absolute() {
            return Err(FenceError::Unavailable);
        }
        crate::agents::config_lock::validate_components(path)
            .map_err(|_| FenceError::Unavailable)?;
        let parent = path.parent().ok_or(FenceError::Unavailable)?;
        // 启动早于宿主目录收紧时，新建整条路径也必须原子地使用私有权限。
        crate::data_root::create_dir_all_0700(parent).map_err(|_| FenceError::Unavailable)?;
        let metadata = std::fs::symlink_metadata(parent).map_err(|_| FenceError::Unavailable)?;
        if !metadata.is_dir() || is_link(&metadata) {
            return Err(FenceError::Unavailable);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .map_err(|_| FenceError::Unavailable)?;
        }
        let epoch = GateEpoch::for_control_path(path).map_err(|_| FenceError::Unavailable)?;
        Ok(Self {
            path: path.to_owned(),
            epoch,
        })
    }
    pub fn read(&self) -> Result<Option<ScopeDocument>, FenceError> {
        let named = match std::fs::symlink_metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(FenceError::Unavailable),
        };
        if !named.is_file() || is_link(&named) || named.len() > MAX_STORE_BYTES {
            return Err(FenceError::Unavailable);
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x0020_0000);
        }
        let mut file = options
            .open(&self.path)
            .map_err(|_| FenceError::Unavailable)?;
        let opened = file.metadata().map_err(|_| FenceError::Unavailable)?;
        if !opened.is_file() || is_link(&opened) {
            return Err(FenceError::Unavailable);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if opened.nlink() != 1
                || opened.ino() != named.ino()
                || opened.dev() != named.dev()
                || opened.mode() & 0o077 != 0
            {
                return Err(FenceError::Unavailable);
            }
        }
        let mut bytes = vec![];
        std::io::Read::by_ref(&mut file)
            .take(MAX_STORE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| FenceError::Unavailable)?;
        if bytes.len() as u64 > MAX_STORE_BYTES {
            return Err(FenceError::Unavailable);
        }
        let doc: ScopeDocument =
            serde_json::from_slice(&bytes).map_err(|_| FenceError::Unavailable)?;
        if doc.schema_version != 1
            || doc.scopes.len() + doc.retiring.len() > MAX_SCOPES
            || doc.durable_epoch == 0
            || doc.durable_epoch == u64::MAX
            || doc.settled_epochs.len() > 4096
            || doc
                .settled_epochs
                .iter()
                .any(|epoch| *epoch <= doc.durable_epoch || *epoch == u64::MAX)
            || doc
                .settled_epochs
                .windows(2)
                .any(|epochs| epochs[0] >= epochs[1])
        {
            return Err(FenceError::Unavailable);
        }
        let mut unique = std::collections::BTreeSet::new();
        for record in doc.scopes.iter().chain(&doc.retiring) {
            record.validate()?;
            if !unique.insert(&record.scope_id) {
                return Err(FenceError::Unavailable);
            }
        }
        if doc
            .retiring
            .iter()
            .any(|record| record.state != super::fence::AutomationScopeState::Open)
        {
            return Err(FenceError::Unavailable);
        }
        Ok(Some(doc))
    }
    pub fn write(&self, doc: &ScopeDocument) -> Result<(), FenceError> {
        if doc.scopes.len() + doc.retiring.len() > MAX_SCOPES {
            return Err(FenceError::CapacityExceeded);
        }
        // 写前重读也拒绝符号链接/异常类型，不以 rename 掩盖外部文件变化。
        self.read()?;
        let bytes = serde_json::to_vec(doc).map_err(|_| FenceError::Unavailable)?;
        if bytes.len() as u64 > MAX_STORE_BYTES {
            return Err(FenceError::Unavailable);
        }
        let parent = self.path.parent().ok_or(FenceError::Unavailable)?;
        let tmp = parent.join(format!(".automation-scopes.{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let mut file = options.open(&tmp).map_err(|_| FenceError::Unavailable)?;
            file.write_all(&bytes)
                .and_then(|_| file.sync_all())
                .map_err(|_| FenceError::Unavailable)?;
            drop(file);
            std::fs::rename(&tmp, &self.path).map_err(|_| FenceError::Unavailable)?;
            #[cfg(unix)]
            File::open(parent)
                .and_then(|f| f.sync_all())
                .map_err(|_| FenceError::Unavailable)?;
            if self.read()?.as_ref() != Some(doc) {
                return Err(FenceError::Unavailable);
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        result
    }
}
fn is_link(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x0400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}
