// 隔离证明只由真实目录与 Git worktree 元数据构造，不接受调用方布尔声明。
use crate::coordination::capabilities::stable_hash;
use crate::coordination::model::{Project, ProjectEnrollment};
use crate::coordination::proactivity::{ProactiveRule, SpeculationMode};
use crate::coordination::work::ActionScope;
use crate::coordination::work_store::{CoordinationError, CoordinationResult};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct IsolationProof {
    pub project_id: String,
    pub project_revision: u64,
    pub execution_root_hash: String,
    pub repository_identity_hash: String,
    pub verified_at: DateTime<Utc>,
    root: PathBuf,
    gitdir: PathBuf,
}
/// 仅持久化安全身份与哈希；最终Gate重新读取真实文件系统，不复用受理时的布尔判断。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeculationScope {
    pub project_id: String,
    pub project_revision: u64,
    pub device_id: String,
    pub mode: SpeculationMode,
    pub execution_root_hash: String,
    pub repository_identity_hash: Option<String>,
    pub worktree_identity_hash: Option<String>,
}
impl SpeculationScope {
    pub(crate) fn capture(
        rule: &ProactiveRule,
        project: &Project,
        proof: Option<&IsolationProof>,
    ) -> Self {
        Self {
            project_id: project.project_id.clone(),
            project_revision: project.revision,
            device_id: project.device_id.clone(),
            mode: rule.speculation,
            execution_root_hash: stable_hash(&(&project.device_id, &project.canonical_root)),
            repository_identity_hash: proof.map(|p| p.repository_identity_hash.clone()),
            worktree_identity_hash: proof.map(|p| stable_hash(&p.gitdir.to_string_lossy())),
        }
    }
    pub(crate) fn verify_current(
        &self,
        project: &Project,
        protected: &[ExecutionRoot],
    ) -> CoordinationResult<()> {
        let root = std::fs::canonicalize(&project.canonical_root).map_err(|_| denied())?;
        if self.project_id != project.project_id
            || self.project_revision != project.revision
            || self.device_id != project.device_id
            || project.enrollment != ProjectEnrollment::Enrolled
            || root != Path::new(&project.canonical_root)
            || !root.is_dir()
            || self.execution_root_hash
                != stable_hash(&(&project.device_id, &project.canonical_root))
        {
            return Err(denied());
        }
        if self.mode == SpeculationMode::IsolatedWorktree {
            let proof = prove_isolated_worktree(project, protected)?;
            if self.repository_identity_hash.as_deref()
                != Some(proof.repository_identity_hash.as_str())
                || self.worktree_identity_hash.as_deref()
                    != Some(stable_hash(&proof.gitdir.to_string_lossy()).as_str())
                || self.execution_root_hash != proof.execution_root_hash
            {
                return Err(denied());
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone)]
pub struct ExecutionRoot {
    pub device_id: String,
    pub canonical_root: PathBuf,
}
fn denied() -> CoordinationError {
    CoordinationError::InvalidWorkEntity("speculation_blocked")
}
fn small_file(path: &Path) -> CoordinationResult<String> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| denied())?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > 4096 {
        return Err(denied());
    }
    std::fs::read_to_string(path).map_err(|_| denied())
}
fn worktree_metadata(project: &Project) -> CoordinationResult<(PathBuf, PathBuf, PathBuf)> {
    let root = Path::new(&project.canonical_root)
        .canonicalize()
        .map_err(|_| denied())?;
    if !root.is_absolute() || root != Path::new(&project.canonical_root) {
        return Err(denied());
    }
    let entry = root.join(".git");
    let text = small_file(&entry)?;
    let relative = text.trim().strip_prefix("gitdir: ").ok_or_else(denied)?;
    let gitdir = root.join(relative).canonicalize().map_err(|_| denied())?;
    let common = gitdir
        .join(small_file(&gitdir.join("commondir"))?.trim())
        .canonicalize()
        .map_err(|_| denied())?;
    if gitdir.parent() != Some(common.join("worktrees").as_path()) {
        return Err(denied());
    }
    let back = PathBuf::from(small_file(&gitdir.join("gitdir"))?.trim())
        .canonicalize()
        .map_err(|_| denied())?;
    if back != entry || !gitdir.join("HEAD").is_file() {
        return Err(denied());
    }
    Ok((root, gitdir, common))
}
pub fn prove_isolated_worktree(
    project: &Project,
    protected: &[ExecutionRoot],
) -> CoordinationResult<IsolationProof> {
    if project.enrollment != ProjectEnrollment::Enrolled {
        return Err(denied());
    }
    let (root, gitdir, common) = worktree_metadata(project)?;
    for other in protected
        .iter()
        .filter(|r| r.device_id == project.device_id)
    {
        let candidate = other.canonical_root.canonicalize().map_err(|_| denied())?;
        if root.starts_with(&candidate) || candidate.starts_with(&root) {
            return Err(denied());
        }
    }
    Ok(IsolationProof {
        project_id: project.project_id.clone(),
        project_revision: project.revision,
        execution_root_hash: stable_hash(&(&project.device_id, root.to_string_lossy())),
        repository_identity_hash: stable_hash(&common.to_string_lossy()),
        verified_at: Utc::now(),
        root,
        gitdir,
    })
}
pub fn verify_speculation(
    rule: &ProactiveRule,
    project: &Project,
    proof: Option<&IsolationProof>,
    protected: &[ExecutionRoot],
) -> CoordinationResult<()> {
    if project.enrollment != ProjectEnrollment::Enrolled
        || !rule.project_scope.contains(&project.project_id)
    {
        return Err(denied());
    }
    if rule.speculation == SpeculationMode::ReadOnly {
        if rule
            .action_scope
            .iter()
            .any(|a| !matches!(a, ActionScope::Read | ActionScope::Dispatch))
        {
            return Err(denied());
        }
        return Ok(());
    }
    let proof = proof.ok_or_else(denied)?;
    let now = Utc::now();
    if proof.project_id != project.project_id
        || proof.project_revision != project.revision
        || now < proof.verified_at
        || (now - proof.verified_at).num_seconds() > 60
    {
        return Err(denied());
    }
    let current = prove_isolated_worktree(project, protected)?;
    if current.root != proof.root
        || current.gitdir != proof.gitdir
        || current.repository_identity_hash != proof.repository_identity_hash
        || current.execution_root_hash != proof.execution_root_hash
    {
        return Err(denied());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::model::ProjectKind;
    fn project(root: &Path) -> Project {
        Project {
            project_id: "project-1".into(),
            device_id: "a".into(),
            canonical_root: root.to_str().unwrap().into(),
            kind: ProjectKind::Worktree,
            parent_id: None,
            aliases: vec![],
            enrollment: ProjectEnrollment::Enrolled,
            revision: 1,
        }
    }
    #[test]
    fn readonly_rejects_edit_and_configure() {
        let temp = tempfile::tempdir().unwrap();
        let project = project(temp.path());
        let mut rule = crate::coordination::proactivity::tests::rule();
        assert!(verify_speculation(&rule, &project, None, &[]).is_ok());
        rule.action_scope.push(ActionScope::Edit);
        assert!(verify_speculation(&rule, &project, None, &[]).is_err());
    }
    #[test]
    fn different_project_id_unknown_or_nested_root_is_not_isolation() {
        let temp = tempfile::tempdir().unwrap();
        let project = project(temp.path());
        let mut rule = crate::coordination::proactivity::tests::rule();
        rule.speculation = SpeculationMode::IsolatedWorktree;
        assert!(verify_speculation(&rule, &project, None, &[]).is_err());
        assert!(prove_isolated_worktree(&project, &[]).is_err());
    }
    #[test]
    fn verified_separate_worktree_requires_current_revision_and_no_overlap() {
        let temp = tempfile::tempdir().unwrap();
        let temp = temp.path().canonicalize().unwrap();
        let root = temp.join("work");
        let common = temp.join("repo/.git");
        let gitdir = common.join("worktrees/work");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(root.join(".git"), format!("gitdir: {}", gitdir.display())).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..").unwrap();
        std::fs::write(gitdir.join("gitdir"), root.join(".git").to_str().unwrap()).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/work").unwrap();
        let mut project = project(&root);
        let mut rule = crate::coordination::proactivity::tests::rule();
        rule.speculation = SpeculationMode::IsolatedWorktree;
        let protected = vec![ExecutionRoot {
            device_id: "a".into(),
            canonical_root: temp.join("repo"),
        }];
        let proof = prove_isolated_worktree(&project, &protected).unwrap();
        assert!(verify_speculation(&rule, &project, Some(&proof), &protected).is_ok());
        project.revision += 1;
        assert!(verify_speculation(&rule, &project, Some(&proof), &protected).is_err());
        assert!(prove_isolated_worktree(
            &project,
            &[ExecutionRoot {
                device_id: "a".into(),
                canonical_root: temp
            }]
        )
        .is_err());
    }
}
