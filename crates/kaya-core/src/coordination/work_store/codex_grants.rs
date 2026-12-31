//! 工作数据库不能独立证明当前授权，须同时核验宿主凭据。
//! 只有本机明确授权才在工作区外签发对应的目录凭据，二者有任何不一致均停止访问。
use super::{format_timestamp, CoordinationError, CoordinationResult, Project, ProjectAccessGrant};
use crate::agents::{agent_host_root, check_agent_host_path};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn unavailable(_: std::io::Error) -> CoordinationError {
    CoordinationError::CoordinationUnavailable
}

// 只有桌面布局拥有受工作区沙箱保护的宿主目录。独立测试库和无头内存库没有桌面授权。
pub(super) fn home_for_database(db: &Path) -> Option<&Path> {
    if !db.ends_with(".kaya/coordination/work.sqlite3") {
        return None;
    }
    db.parent()?.parent()?.parent()
}

fn receipt(home: &Path, id: &str) -> CoordinationResult<PathBuf> {
    let path = agent_host_root(home)
        .join("codex-grants")
        .join(format!("{:x}", Sha256::digest(id.as_bytes())));
    check_agent_host_path(home, &path).map_err(unavailable)?;
    Ok(path)
}

fn digest(project: &Project, grant: &ProjectAccessGrant) -> CoordinationResult<[u8; 32]> {
    let directory_id = crate::memory::scope::codex_directory_id(Path::new(&project.canonical_root))
        .ok_or(CoordinationError::ProjectNotEnrolled)?;
    let bytes = serde_json::to_vec(&(
        &project.device_id,
        &project.project_id,
        &project.canonical_root,
        directory_id,
        &grant.project_id,
        &grant.agent_id,
        grant.revision,
        format_timestamp(grant.granted_at),
        grant.include_user_config,
        &grant.user_roots,
        &grant.extra_roots,
    ))
    .map_err(|_| CoordinationError::CoordinationUnavailable)?;
    Ok(Sha256::digest(bytes).into())
}

pub fn matches(home: &Path, project: &Project, grant: &ProjectAccessGrant) -> bool {
    let Ok(path) = receipt(home, &project.project_id) else {
        return false;
    };
    let Ok(expected) = digest(project, grant) else {
        return false;
    };
    path.symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() == 32)
        && std::fs::read(path).is_ok_and(|bytes| bytes == expected)
}

// 在 SQLite 的 IMMEDIATE 事务中更新凭据。撤权先删凭据，再允许事务提交。
// 若进程崩溃，缺失或不匹配的凭据只能由用户再次授权补齐。
pub(super) fn publish(
    db: &rusqlite::Connection,
    project: &Project,
    grant: Option<&ProjectAccessGrant>,
) -> CoordinationResult<()> {
    let Some(home) = db.path().map(Path::new).and_then(home_for_database) else {
        return Ok(());
    };
    let path = receipt(home, &project.project_id)?;
    let parent = path
        .parent()
        .ok_or(CoordinationError::CoordinationUnavailable)?;
    if let Some(grant) = grant {
        let data = digest(project, grant)?;
        crate::memory::store::ensure_dir_0700(parent).map_err(unavailable)?;
        let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(unavailable)?;
        use std::io::Write;
        staged.write_all(&data).map_err(unavailable)?;
        staged.as_file().sync_all().map_err(unavailable)?;
        staged.persist(&path).map_err(|e| unavailable(e.error))?;
    } else {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(unavailable(err)),
        }
    }
    std::fs::File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(unavailable)
}
