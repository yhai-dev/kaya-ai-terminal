use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::RwLock;
use sha2::{Digest, Sha256};

use crate::coordination::model::{Project, ProjectEnrollment, ProjectKind};
use crate::coordination::projection_version::ProjectionVersion;
use crate::coordination::work_store::{CoordinationError, CoordinationResult, WorkStoreHandle};

/// 原生采样开始前解析的范围证据；历史消费只复制它，不再解析原路径。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObservedProjectScope {
    pub observed_cwd: Option<String>,
    pub project_id: Option<String>,
    pub canonical_root: Option<String>,
}

const OBSERVED_CWD_CACHE_CAP: usize = 4096;

#[derive(Default)]
struct ObservedCwdCache {
    issued: u64,
    retired_through: u64,
    exhausted: bool,
    entries: HashMap<String, PublishedCwd>,
}

struct PublishedCwd {
    sequence: u64,
    canonical: Option<String>,
}

#[derive(Clone, Copy)]
struct CwdCaptureTicket(u64);

#[derive(Clone)]
pub struct ProjectRegistry {
    device_id: String,
    store: WorkStoreHandle,
    cache: Arc<RwLock<HashMap<String, Project>>>,
    root_index: Arc<RwLock<HashMap<String, String>>>,
    publication: ProjectionVersion,
    observed_cwds: Arc<RwLock<ObservedCwdCache>>,
    #[cfg(test)]
    after_persist: Arc<parking_lot::Mutex<Option<Arc<PublicationPause>>>>,
    #[cfg(test)]
    before_capture_publish: Arc<parking_lot::Mutex<Option<Arc<CapturePublicationPause>>>>,
}

#[cfg(test)]
struct PublicationPause {
    entered: tokio::sync::Semaphore,
    resume: tokio::sync::Semaphore,
}

#[cfg(test)]
struct CapturePublicationPause {
    entered: std::sync::Barrier,
    resume: std::sync::Barrier,
}

impl ProjectRegistry {
    pub(crate) fn from_snapshot(
        device_id: String,
        store: WorkStoreHandle,
        projects: Vec<Project>,
        observed_roots: Vec<(String, String)>,
    ) -> Self {
        // SQL快照只恢复身份元数据；当前cwd必须由调用方显式capture后才能投影。
        let registry = Self::new(device_id, store);
        {
            let mut cache = registry.cache.write();
            let mut roots = registry.root_index.write();
            for project in projects {
                roots.insert(project.canonical_root.clone(), project.project_id.clone());
                cache.insert(project.project_id.clone(), project);
            }
            for (root, project_id) in observed_roots {
                if cache.contains_key(&project_id) {
                    roots.insert(root, project_id);
                }
            }
        }
        registry
    }

    pub fn new(device_id: String, store: WorkStoreHandle) -> Self {
        Self {
            device_id,
            store,
            cache: Arc::new(RwLock::new(HashMap::new())),
            root_index: Arc::new(RwLock::new(HashMap::new())),
            publication: ProjectionVersion::default(),
            observed_cwds: Arc::default(),
            #[cfg(test)]
            after_persist: Arc::default(),
            #[cfg(test)]
            before_capture_publish: Arc::default(),
        }
    }

    pub async fn recover(&self) -> CoordinationResult<()> {
        let publication = self.publication.begin_async();
        let result = async {
            let projects = self.store.list_projects().await?;
            let observed_roots = self.store.list_project_roots().await?;
            let mut cache = self.cache.write();
            let mut root_index = self.root_index.write();
            cache.clear();
            root_index.clear();
            // 冷启动不触碰可能断开的挂载；alias在真实采样发布前保持unknown。
            let mut observed = self.observed_cwds.write();
            observed.entries.clear();
            observed.retired_through = observed.issued;
            drop(observed);
            for project in projects {
                root_index.insert(project.canonical_root.clone(), project.project_id.clone());
                cache.insert(project.project_id.clone(), project);
            }
            for (observed_root, project_id) in observed_roots {
                if cache.contains_key(&project_id) {
                    root_index.insert(observed_root, project_id);
                }
            }
            Ok(())
        }
        .await;
        publication.finish();
        result
    }

    pub async fn ensure_metadata_only(
        &self,
        root: impl AsRef<Path>,
    ) -> CoordinationResult<Project> {
        let publication = self.publication.begin_async();
        let mut safe_failure = true;
        let result = async {
            let observed_root = root.as_ref().as_os_str().to_str().map(str::to_owned);
            // 先签采样序号再访问FS，跨actor await的旧解析不能覆盖后来确认的结果。
            let sample = self.begin_observed_resolution();
            let project = match metadata_only_project(&self.device_id, root.as_ref()) {
                Ok(project) => project,
                Err(error) => {
                    if let Some(observed_root) = observed_root {
                        self.publish_observed_cwds(sample, &[(observed_root, None)]);
                    }
                    return Err(error);
                }
            };
            safe_failure = false;
            let project = self
                .store
                .ensure_project(project, observed_root.clone())
                .await?;
            #[cfg(test)]
            {
                let pause = self.after_persist.lock().clone();
                if let Some(pause) = pause {
                    pause.entered.add_permits(1);
                    pause.resume.acquire().await.unwrap().forget();
                }
            }
            self.cache
                .write()
                .insert(project.project_id.clone(), project.clone());
            let mut root_index = self.root_index.write();
            root_index.insert(project.canonical_root.clone(), project.project_id.clone());
            let mut published = vec![(
                project.canonical_root.clone(),
                Some(project.canonical_root.clone()),
            )];
            if let Some(observed_root) = observed_root
                .as_ref()
                .filter(|root| root.as_str() != project.canonical_root.as_str())
            {
                published.push((observed_root.clone(), Some(project.canonical_root.clone())));
            }
            if self.publish_observed_cwds(sample, &published) {
                if let Some(observed_root) = observed_root {
                    root_index.insert(observed_root, project.project_id.clone());
                }
            }
            Ok(project)
        }
        .await;
        if result.is_ok() || safe_failure {
            publication.finish();
        }
        result
    }

    pub fn project(&self, project_id: &str) -> Option<Project> {
        self.cache.read().get(project_id).cloned()
    }

    pub fn projects(&self) -> Vec<Project> {
        let mut projects: Vec<Project> = self.cache.read().values().cloned().collect();
        projects.sort_by(|left, right| left.project_id.cmp(&right.project_id));
        projects
    }

    pub(crate) fn device_id(&self) -> &str {
        &self.device_id
    }

    pub(crate) fn with_codex_project_snapshot<R>(
        &self,
        project_id: &str,
        submission: bool,
        publish: impl FnOnce(&[Project]) -> R,
    ) -> CoordinationResult<R> {
        self.store
            .with_codex_project_snapshot(project_id, submission, publish)
    }

    pub async fn codex_home_revocations(&self) -> CoordinationResult<Vec<(String, u64)>> {
        self.store
            .access(|store| store.codex_home_revocations())
            .await
    }

    /// 只读投影只消费已发布的路径身份；不对断开的cwd同步访问文件系统。
    /// 当前项目/授权版本每次从内存重算，旧映射不能保留已撤销的enrollment。
    pub fn project_for_observed_root(&self, observed_root: &str) -> Option<Project> {
        // miss也必须unknown：淘汰/恢复不能把旧alias元数据重新当作本轮路径采样。
        let canonical = self
            .observed_cwds
            .read()
            .entries
            .get(observed_root)?
            .canonical
            .clone()?;
        enrolled_project_at_canonical_cwd(&self.projects(), &self.device_id, Path::new(&canonical))
            .or_else(|| {
                // 已有当前canonical证据时按真实身份找元数据，旧raw alias不能改写归属。
                let project_id = self.root_index.read().get(&canonical).cloned()?;
                self.project(&project_id).filter(|project| {
                    project.enrollment == ProjectEnrollment::MetadataOnly
                        && project.device_id == self.device_id
                        && project.canonical_root == canonical
                })
            })
    }

    /// watcher/异步观察入口调用；FS解析在热只读投影之外，失败也发布unknown使旧映射失效。
    pub fn capture_observed_scope(&self, cwd: Option<&str>) -> ObservedProjectScope {
        let Some(cwd) = cwd else {
            return ObservedProjectScope::default();
        };
        let sample = self.begin_observed_resolution();
        if sample.is_none() {
            return ObservedProjectScope {
                observed_cwd: Some(cwd.to_owned()),
                ..Default::default()
            };
        }
        let canonical = std::fs::canonicalize(cwd)
            .ok()
            .filter(|path| path.is_dir())
            .and_then(|path| path.into_os_string().into_string().ok());
        #[cfg(test)]
        {
            let pause = self.before_capture_publish.lock().clone();
            if let Some(pause) = pause {
                pause.entered.wait();
                pause.resume.wait();
            }
        }
        if !self.publish_observed_cwds(sample, &[(cwd.to_owned(), canonical.clone())]) {
            // 旧解析不仅失去缓存发布权，也不能经Busy scope出口重新签成known。
            return ObservedProjectScope {
                observed_cwd: Some(cwd.to_owned()),
                ..Default::default()
            };
        }
        let project = canonical.as_deref().and_then(|canonical| {
            enrolled_project_at_canonical_cwd(
                &self.projects(),
                &self.device_id,
                Path::new(canonical),
            )
        });
        ObservedProjectScope {
            observed_cwd: Some(cwd.to_owned()),
            project_id: project.as_ref().map(|project| project.project_id.clone()),
            canonical_root: project.map(|project| project.canonical_root),
        }
    }

    /// 序号只在内存中单调推进；溢出撤销全部结果并永久保持unknown，不wrap。
    fn begin_observed_resolution(&self) -> Option<CwdCaptureTicket> {
        let mut observed = self.observed_cwds.write();
        if observed.exhausted {
            return None;
        }
        let Some(sequence) = observed.issued.checked_add(1) else {
            let _publication = self.publication.begin();
            observed.exhausted = true;
            observed.entries.clear();
            observed.retired_through = observed.issued;
            return None;
        };
        observed.issued = sequence;
        Some(CwdCaptureTicket(sequence))
    }

    /// raw/canonical同票原子发布。水位替代无界tombstone，防止淘汰/恢复后旧解析重新插回。
    fn publish_observed_cwds(
        &self,
        sample: Option<CwdCaptureTicket>,
        entries: &[(String, Option<String>)],
    ) -> bool {
        let Some(CwdCaptureTicket(sequence)) = sample else {
            return false;
        };
        let mut observed = self.observed_cwds.write();
        if observed.exhausted
            || sequence <= observed.retired_through
            || entries.iter().any(|(cwd, _)| {
                observed
                    .entries
                    .get(cwd)
                    .is_some_and(|entry| entry.sequence > sequence)
            })
        {
            return false;
        }
        let missing = entries
            .iter()
            .filter(|entry| !observed.entries.contains_key(entry.0.as_str()))
            .count();
        if observed.entries.len().saturating_add(missing) > OBSERVED_CWD_CACHE_CAP {
            let _publication = self.publication.begin();
            observed.entries.clear();
            observed.retired_through = observed.issued;
            // 本票也已退休，不能用完成时刻为旧FS结果重新签票；留给下一次真实采样。
            return false;
        }
        let changed = entries.iter().any(|(cwd, canonical)| {
            observed
                .entries
                .get(cwd)
                .is_none_or(|entry| &entry.canonical != canonical)
        });
        let _publication = changed.then(|| self.publication.begin());
        for (cwd, canonical) in entries {
            // 值未变也要推进序号，阻止更早的不同解析在后来返回时覆盖本次确认。
            observed.entries.insert(
                cwd.clone(),
                PublishedCwd {
                    sequence,
                    canonical: canonical.clone(),
                },
            );
        }
        true
    }

    pub fn enrolled_project_for_cwd(&self, cwd: &Path) -> Option<Project> {
        enrolled_project_at_cwd(&self.projects(), &self.device_id, cwd)
    }

    /// 将短同步提交绑定到同一已授权项目、规范目录与发布代际。
    pub fn with_current_enrolled_project<T>(
        &self,
        expected: &Project,
        publish: impl FnOnce() -> T,
    ) -> Option<T> {
        let ticket = self.publication.capture()?;
        let current = self.enrolled_project_for_cwd(Path::new(&expected.canonical_root))?;
        if &current != expected {
            return None;
        }
        ticket.with_current(publish)
    }

    pub fn apply_project(&self, project: Project, observed_root: Option<String>) {
        let _publication = self.publication.begin();
        self.cache
            .write()
            .insert(project.project_id.clone(), project.clone());
        let mut root_index = self.root_index.write();
        root_index.insert(project.canonical_root.clone(), project.project_id.clone());
        if let Some(observed_root) = observed_root {
            // 元数据更新不是新路径采样，不得清掉较新的正/负capture。
            root_index.insert(observed_root, project.project_id);
        }
    }

    pub(crate) fn publication(&self) -> &ProjectionVersion {
        &self.publication
    }
}

/// canonicalize 由执行设备完成；foreign home 不得用本机文件系统解释远端路径。
/// 组件前缀区分 repo 与 repository，symlink 逃出根时不会继承授权。
pub fn enrolled_project_at_cwd(projects: &[Project], device: &str, cwd: &Path) -> Option<Project> {
    let cwd = std::fs::canonicalize(cwd).ok()?;
    if !cwd.is_dir() {
        return None;
    }
    enrolled_project_at_canonical_cwd(projects, device, &cwd)
}

fn enrolled_project_at_canonical_cwd(
    projects: &[Project],
    device: &str,
    cwd: &Path,
) -> Option<Project> {
    projects
        .iter()
        .filter(|project| {
            project.device_id == device
                && project.enrollment == ProjectEnrollment::Enrolled
                && cwd.starts_with(Path::new(&project.canonical_root))
        })
        .max_by_key(|project| Path::new(&project.canonical_root).components().count())
        .cloned()
}

pub fn metadata_only_project(device_id: &str, root: &Path) -> CoordinationResult<Project> {
    if device_id.trim().is_empty() {
        return Err(CoordinationError::InvalidSourceEvent("device_id"));
    }
    let metadata = std::fs::symlink_metadata(root)
        .map_err(|_| CoordinationError::InvalidSourceEvent("project_root"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(CoordinationError::InvalidSourceEvent("project_root"));
    }
    let canonical = root
        .canonicalize()
        .map_err(|_| CoordinationError::InvalidSourceEvent("project_root"))?;
    let canonical_root = path_to_utf8(canonical)?;
    let project_id = stable_project_id(device_id, &canonical_root);
    let aliases = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(|name| vec![name.to_owned()])
        .unwrap_or_default();
    Ok(Project {
        project_id,
        device_id: device_id.to_owned(),
        canonical_root,
        kind: ProjectKind::Directory,
        parent_id: None,
        aliases,
        enrollment: ProjectEnrollment::MetadataOnly,
        revision: 1,
    })
}

fn path_to_utf8(path: PathBuf) -> CoordinationResult<String> {
    path.into_os_string()
        .into_string()
        .map_err(|_| CoordinationError::InvalidSourceEvent("project_root_utf8"))
}

fn stable_project_id(device_id: &str, canonical_root: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update((device_id.len() as u64).to_be_bytes());
    hasher.update(device_id.as_bytes());
    hasher.update((canonical_root.len() as u64).to_be_bytes());
    hasher.update(canonical_root.as_bytes());
    let digest = hasher.finalize();
    let suffix = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("prj_{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::work_store::WorkStoreActor;
    use tempfile::tempdir;

    #[tokio::test(flavor = "current_thread")]
    async fn project_publication_covers_sql_commit_until_both_caches_are_published() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let before = registry.publication.capture().unwrap();
        let pause = Arc::new(PublicationPause {
            entered: tokio::sync::Semaphore::new(0),
            resume: tokio::sync::Semaphore::new(0),
        });
        *registry.after_persist.lock() = Some(pause.clone());
        let operation = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.ensure_metadata_only(root).await })
        };
        pause.entered.acquire().await.unwrap().forget();
        assert!(!before.is_current());
        assert!(registry.publication.capture().is_none());
        assert!(registry.projects().is_empty());
        assert_eq!(actor.handle.list_projects().await.unwrap().len(), 1);
        pause.resume.add_permits(1);
        let project = operation.await.unwrap().unwrap();
        assert_eq!(registry.project(&project.project_id), Some(project.clone()));
        assert_eq!(
            registry.root_index.read().get(&project.canonical_root),
            Some(&project.project_id)
        );
        assert!(registry.publication.capture().unwrap().is_current());
        assert_eq!(
            registry.project_for_observed_root(&project.canonical_root),
            Some(project)
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn published_projection_survives_disconnected_root_and_rechecks_enrollment() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let mut project = registry.ensure_metadata_only(&root).await.unwrap();
        project.enrollment = ProjectEnrollment::Enrolled;
        project.revision += 1;
        registry.apply_project(project.clone(), None);
        std::fs::rename(&root, directory.path().join("disconnected")).unwrap();
        assert_eq!(
            registry.project_for_observed_root(root.to_str().unwrap()),
            Some(project.clone()),
            "同步投影只读已发布映射，不重新stat/canonicalize已断开的cwd"
        );
        assert!(
            registry.enrolled_project_for_cwd(&root).is_none(),
            "实际执行仍须验证当前真实目录"
        );
        project.enrollment = ProjectEnrollment::MetadataOnly;
        project.revision += 1;
        registry.apply_project(project.clone(), None);
        assert_eq!(
            registry.project_for_observed_root(root.to_str().unwrap()),
            Some(project)
        );
        actor.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn published_cwd_mapping_rechecks_project_versions_and_invalidates_relinked_or_failed_captures(
    ) {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let mut parent = registry.ensure_metadata_only(&root).await.unwrap();
        parent.enrollment = ProjectEnrollment::Enrolled;
        registry.apply_project(parent.clone(), None);
        let mut child = registry.ensure_metadata_only(&nested).await.unwrap();
        child.enrollment = ProjectEnrollment::Enrolled;
        registry.apply_project(child.clone(), None);
        let link = directory.path().join("logical-cwd");
        std::os::unix::fs::symlink(&nested, &link).unwrap();
        // 模拟重启恢复的逻辑cwd映射；新capture不得回退到重链前的metadata身份。
        registry.apply_project(child.clone(), link.to_str().map(str::to_owned));
        let scope = registry.capture_observed_scope(link.to_str());
        assert_eq!(scope.project_id, Some(child.project_id.clone()));
        let before_revoke = registry.publication.capture().unwrap();
        child.enrollment = ProjectEnrollment::MetadataOnly;
        child.revision += 1;
        registry.apply_project(child, None);
        assert!(!before_revoke.is_current());
        assert_eq!(
            registry.project_for_observed_root(link.to_str().unwrap()),
            Some(parent.clone())
        );
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(directory.path(), &link).unwrap();
        let before_remap = registry.publication.capture().unwrap();
        let unknown = registry.capture_observed_scope(link.to_str());
        assert!(unknown.canonical_root.is_none());
        assert!(!before_remap.is_current());
        assert!(registry
            .project_for_observed_root(link.to_str().unwrap())
            .is_none());
        std::fs::remove_file(&link).unwrap();
        registry.capture_observed_scope(root.to_str());
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            registry.project_for_observed_root(root.to_str().unwrap()),
            Some(parent)
        );
        let before_failure = registry.publication.capture().unwrap();
        registry.capture_observed_scope(root.to_str());
        assert!(!before_failure.is_current());
        assert!(registry
            .project_for_observed_root(root.to_str().unwrap())
            .is_none());
        actor.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cache_eviction_does_not_resurrect_failed_or_relinked_aliases() {
        for relink in [false, true] {
            let directory = tempdir().unwrap();
            let root = directory.path().join("a");
            let other = directory.path().join("b");
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir(&other).unwrap();
            let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
            let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
            let project = registry.ensure_metadata_only(&root).await.unwrap();
            let alias = directory.path().join("logical");
            std::os::unix::fs::symlink(&root, &alias).unwrap();
            registry.apply_project(project.clone(), alias.to_str().map(str::to_owned));
            registry.capture_observed_scope(alias.to_str());
            assert_eq!(
                registry.project_for_observed_root(alias.to_str().unwrap()),
                Some(project)
            );
            std::fs::remove_file(&alias).unwrap();
            if relink {
                std::os::unix::fs::symlink(&other, &alias).unwrap();
            }
            registry.capture_observed_scope(alias.to_str());
            assert!(registry
                .project_for_observed_root(alias.to_str().unwrap())
                .is_none());
            for index in 0..=OBSERVED_CWD_CACHE_CAP {
                registry.capture_observed_scope(
                    directory.path().join(format!("missing-{index}")).to_str(),
                );
            }
            assert!(registry.observed_cwds.read().entries.len() <= OBSERVED_CWD_CACHE_CAP);
            assert!(
                registry
                    .project_for_observed_root(alias.to_str().unwrap())
                    .is_none(),
                "容量淘汰不能从旧alias索引复活已失效身份；relink={relink}"
            );
            actor.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn project_metadata_updates_do_not_replace_a_newer_failed_capture() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let project = registry.ensure_metadata_only(&root).await.unwrap();
        std::fs::remove_dir(&root).unwrap();
        registry.capture_observed_scope(root.to_str());
        registry.apply_project(project, root.to_str().map(str::to_owned));
        assert!(
            registry
                .project_for_observed_root(root.to_str().unwrap())
                .is_none(),
            "项目元数据发布不是一次新的真实cwd采样"
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn snapshot_project_metadata_needs_explicit_cwd_capture_before_projection() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let source = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let project = source.ensure_metadata_only(&root).await.unwrap();
        let registry = ProjectRegistry::from_snapshot(
            "device-a".into(),
            actor.handle.clone(),
            vec![project.clone()],
            vec![(
                root.to_string_lossy().into_owned(),
                project.project_id.clone(),
            )],
        );
        assert!(
            registry
                .project_for_observed_root(root.to_str().unwrap())
                .is_none(),
            "SQL快照只提供元数据，不能把历史alias充当新路径采样"
        );
        registry.capture_observed_scope(root.to_str());
        assert_eq!(
            registry.project_for_observed_root(root.to_str().unwrap()),
            Some(project)
        );
        actor.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recovery_keeps_disconnected_alias_unknown_until_a_new_capture() {
        let directory = tempdir().unwrap();
        let target = directory.path().join("target");
        let root = target.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let alias_parent = directory.path().join("logical");
        std::os::unix::fs::symlink(&target, &alias_parent).unwrap();
        let alias = alias_parent.join("project");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let project = registry.ensure_metadata_only(&alias).await.unwrap();
        std::fs::remove_file(&alias_parent).unwrap();
        registry.capture_observed_scope(alias.to_str());
        registry.recover().await.unwrap();
        assert!(
            registry
                .project_for_observed_root(alias.to_str().unwrap())
                .is_none(),
            "恢复不访问断开的cwd，也不发布盘上历史alias为当前身份"
        );
        std::os::unix::fs::symlink(&target, &alias_parent).unwrap();
        assert!(registry
            .project_for_observed_root(alias.to_str().unwrap())
            .is_none());
        registry.capture_observed_scope(alias.to_str());
        assert_eq!(
            registry.project_for_observed_root(alias.to_str().unwrap()),
            Some(project)
        );
        actor.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delayed_ensure_cannot_replace_newer_capture_or_repopulate_retired_cache() {
        for mutation in ["missing", "relink", "evict", "recover"] {
            let directory = tempdir().unwrap();
            let a = directory.path().join("a/project");
            let b = directory.path().join("b/project");
            std::fs::create_dir_all(&a).unwrap();
            std::fs::create_dir_all(&b).unwrap();
            let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
            let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
            let other = registry.ensure_metadata_only(&b).await.unwrap();
            let alias_parent = directory.path().join("logical");
            std::os::unix::fs::symlink(a.parent().unwrap(), &alias_parent).unwrap();
            let alias = alias_parent.join("project");
            let pause = Arc::new(PublicationPause {
                entered: tokio::sync::Semaphore::new(0),
                resume: tokio::sync::Semaphore::new(0),
            });
            *registry.after_persist.lock() = Some(pause.clone());
            let pending = {
                let registry = registry.clone();
                let alias = alias.clone();
                tokio::spawn(async move { registry.ensure_metadata_only(alias).await })
            };
            pause.entered.acquire().await.unwrap().forget();
            std::fs::remove_file(&alias_parent).unwrap();
            if mutation == "relink" {
                std::os::unix::fs::symlink(b.parent().unwrap(), &alias_parent).unwrap();
            }
            registry.capture_observed_scope(alias.to_str());
            if mutation == "evict" {
                for index in 0..=OBSERVED_CWD_CACHE_CAP {
                    registry.capture_observed_scope(
                        directory.path().join(format!("missing-{index}")).to_str(),
                    );
                }
            } else if mutation == "recover" {
                registry.recover().await.unwrap();
            }
            pause.resume.add_permits(1);
            pending.await.unwrap().unwrap();
            let expected = (mutation == "relink").then_some(other);
            assert_eq!(
                registry.project_for_observed_root(alias.to_str().unwrap()),
                expected,
                "迟到ensure不得覆盖新解析或重新填回已退休采样；mutation={mutation}"
            );
            assert!(registry.observed_cwds.read().entries.len() <= OBSERVED_CWD_CACHE_CAP);
            actor.shutdown().await.unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delayed_capture_cannot_overwrite_a_newer_relink_result() {
        let directory = tempdir().unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let mut projects = Vec::new();
        for name in ["a", "b"] {
            let root = directory.path().join(name);
            std::fs::create_dir(&root).unwrap();
            let mut project = registry.ensure_metadata_only(&root).await.unwrap();
            project.enrollment = ProjectEnrollment::Enrolled;
            registry.apply_project(project.clone(), None);
            projects.push(project);
        }
        let alias = directory.path().join("logical");
        std::os::unix::fs::symlink(&projects[0].canonical_root, &alias).unwrap();
        registry.capture_observed_scope(alias.to_str());
        let pause = Arc::new(CapturePublicationPause {
            entered: std::sync::Barrier::new(2),
            resume: std::sync::Barrier::new(2),
        });
        *registry.before_capture_publish.lock() = Some(pause.clone());
        let pending = {
            let registry = registry.clone();
            let alias = alias.clone();
            std::thread::spawn(move || registry.capture_observed_scope(alias.to_str()))
        };
        pause.entered.wait();
        *registry.before_capture_publish.lock() = None;
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&projects[1].canonical_root, &alias).unwrap();
        registry.capture_observed_scope(alias.to_str());
        pause.resume.wait();
        let old = pending.join().unwrap();
        assert_eq!(
            registry.project_for_observed_root(alias.to_str().unwrap()),
            Some(projects[1].clone()),
            "较老解析不能因较晚返回覆盖新路径身份"
        );
        assert!(
            old.canonical_root.is_none(),
            "失去发布权的旧解析不能签出范围证据"
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn same_value_new_capture_still_supersedes_an_older_failed_resolution() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let project = registry.ensure_metadata_only(&root).await.unwrap();
        let moved = directory.path().join("moved");
        std::fs::rename(&root, &moved).unwrap();
        let pause = Arc::new(CapturePublicationPause {
            entered: std::sync::Barrier::new(2),
            resume: std::sync::Barrier::new(2),
        });
        *registry.before_capture_publish.lock() = Some(pause.clone());
        let pending = {
            let registry = registry.clone();
            let root = root.clone();
            std::thread::spawn(move || registry.capture_observed_scope(root.to_str()))
        };
        pause.entered.wait();
        *registry.before_capture_publish.lock() = None;
        std::fs::rename(&moved, &root).unwrap();
        registry.capture_observed_scope(root.to_str());
        pause.resume.wait();
        pending.join().unwrap();
        assert_eq!(
            registry.project_for_observed_root(root.to_str().unwrap()),
            Some(project),
            "值未变也必须推进采样版本，不能让旧失败结果反向覆盖"
        );
        actor.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_dual_key_publication_at_capacity_requires_a_fresh_capture() {
        let directory = tempdir().unwrap();
        let target = directory.path().join("target");
        let root = target.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let alias_parent = directory.path().join("logical");
        std::os::unix::fs::symlink(&target, &alias_parent).unwrap();
        let alias = alias_parent.join("project");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        for index in 0..OBSERVED_CWD_CACHE_CAP {
            registry
                .capture_observed_scope(directory.path().join(format!("missing-{index}")).to_str());
        }
        let project = registry.ensure_metadata_only(&alias).await.unwrap();
        assert!(
            registry
                .project_for_observed_root(alias.to_str().unwrap())
                .is_none(),
            "容量退休不能给较早的ensure解析重新签票"
        );
        assert!(
            registry
                .project_for_observed_root(&project.canonical_root)
                .is_none(),
            "raw/canonical双键不能部分发布已退休的同一解析"
        );
        assert!(registry.observed_cwds.read().entries.len() <= OBSERVED_CWD_CACHE_CAP);
        registry.capture_observed_scope(alias.to_str());
        assert_eq!(
            registry.project_for_observed_root(alias.to_str().unwrap()),
            Some(project)
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_new_ensure_supersedes_an_older_successful_capture() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let project = registry.ensure_metadata_only(&root).await.unwrap();
        let pause = Arc::new(CapturePublicationPause {
            entered: std::sync::Barrier::new(2),
            resume: std::sync::Barrier::new(2),
        });
        *registry.before_capture_publish.lock() = Some(pause.clone());
        let pending = {
            let registry = registry.clone();
            let root = root.clone();
            std::thread::spawn(move || registry.capture_observed_scope(root.to_str()))
        };
        pause.entered.wait();
        *registry.before_capture_publish.lock() = None;
        std::fs::remove_dir(&root).unwrap();
        assert!(registry.ensure_metadata_only(&root).await.is_err());
        pause.resume.wait();
        let old = pending.join().unwrap();
        assert!(old.canonical_root.is_none());
        assert!(
            registry
                .project_for_observed_root(root.to_str().unwrap())
                .is_none(),
            "新的ensure解析失败也是当前unknown证据，不得让旧成功结果迟到复活"
        );
        assert_eq!(registry.project(&project.project_id), Some(project));
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn capture_sequence_overflow_retires_pending_results_and_never_wraps() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        registry.ensure_metadata_only(&root).await.unwrap();
        let pause = Arc::new(CapturePublicationPause {
            entered: std::sync::Barrier::new(2),
            resume: std::sync::Barrier::new(2),
        });
        *registry.before_capture_publish.lock() = Some(pause.clone());
        let pending = {
            let registry = registry.clone();
            let root = root.clone();
            std::thread::spawn(move || registry.capture_observed_scope(root.to_str()))
        };
        pause.entered.wait();
        *registry.before_capture_publish.lock() = None;
        registry.observed_cwds.write().issued = u64::MAX;
        let current = registry.capture_observed_scope(root.to_str());
        pause.resume.wait();
        let old = pending.join().unwrap();
        for scope in [current, old, registry.capture_observed_scope(root.to_str())] {
            assert_eq!(scope.observed_cwd.as_deref(), root.to_str());
            assert!(scope.project_id.is_none());
            assert!(scope.canonical_root.is_none());
        }
        assert!(registry
            .project_for_observed_root(root.to_str().unwrap())
            .is_none());
        registry.ensure_metadata_only(&root).await.unwrap();
        assert!(registry
            .project_for_observed_root(root.to_str().unwrap())
            .is_none());
        assert_eq!(registry.observed_cwds.read().issued, u64::MAX);
        assert!(registry.observed_cwds.read().exhausted);
        actor.shutdown().await.unwrap();
    }

    #[test]
    fn project_id_is_stable_for_device_and_canonical_root() {
        let directory = tempdir().expect("tempdir");
        let first = metadata_only_project("device-a", directory.path()).expect("project");
        let second = metadata_only_project("device-a", directory.path()).expect("project");
        let other_device = metadata_only_project("device-b", directory.path()).expect("project");
        assert_eq!(first.project_id, second.project_id);
        assert_ne!(first.project_id, other_device.project_id);
        assert_eq!(first.kind, ProjectKind::Directory);
        assert_eq!(first.enrollment, ProjectEnrollment::MetadataOnly);
        assert!(first.parent_id.is_none());
    }

    #[test]
    fn regular_file_is_not_a_project() {
        let directory = tempdir().expect("tempdir");
        let file = directory.path().join("file.txt");
        std::fs::write(&file, "not a directory").expect("write");
        let error = metadata_only_project("device-a", &file).expect_err("not a project");
        assert_eq!(error.code(), "invalid_source_event");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_root_is_not_followed_without_authorization() {
        use std::os::unix::fs::symlink;
        let directory = tempdir().expect("tempdir");
        let target = directory.path().join("target");
        let link = directory.path().join("link");
        std::fs::create_dir(&target).expect("target");
        symlink(&target, &link).expect("symlink");
        let error = metadata_only_project("device-a", &link).expect_err("symlink rejected");
        assert_eq!(error.code(), "invalid_source_event");
    }

    #[tokio::test]
    async fn registry_persists_and_recovers_project_cache() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir(&root).expect("project root");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let created = registry.ensure_metadata_only(&root).await.expect("ensure");
        let duplicate = registry
            .ensure_metadata_only(&root)
            .await
            .expect("duplicate");
        assert_eq!(created, duplicate);
        assert_eq!(registry.projects().len(), 1);

        let recovered = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        assert!(recovered.projects().is_empty());
        recovered.recover().await.expect("recover");
        assert_eq!(recovered.project(&created.project_id), Some(created));
        actor.shutdown().await.expect("shutdown");
    }
    #[tokio::test]
    async fn observed_cwd_uses_longest_enrolled_component_root_without_creating_projects() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("repo");
        let nested = root.join("nested");
        let cwd = nested.join("src");
        let sibling = directory.path().join("repository/src");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).unwrap();
        let registry = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let mut parent = registry.ensure_metadata_only(&root).await.unwrap();
        parent.enrollment = ProjectEnrollment::Enrolled;
        registry.apply_project(parent.clone(), None);
        let mut child = registry.ensure_metadata_only(&nested).await.unwrap();
        child.enrollment = ProjectEnrollment::Enrolled;
        registry.apply_project(child.clone(), None);
        registry.capture_observed_scope(cwd.to_str());
        registry.capture_observed_scope(sibling.to_str());
        assert_eq!(
            registry
                .project_for_observed_root(cwd.to_str().unwrap())
                .unwrap()
                .project_id,
            child.project_id
        );
        assert!(registry
            .project_for_observed_root(sibling.to_str().unwrap())
            .is_none());
        #[cfg(unix)]
        {
            let link = directory.path().join("logical");
            std::os::unix::fs::symlink(&nested, &link).unwrap();
            registry.capture_observed_scope(link.join("src").to_str());
            assert_eq!(
                registry
                    .project_for_observed_root(link.join("src").to_str().unwrap())
                    .unwrap()
                    .project_id,
                child.project_id
            );
            let escape = root.join("escape");
            std::os::unix::fs::symlink(&sibling, &escape).unwrap();
            registry.capture_observed_scope(escape.to_str());
            assert!(registry
                .project_for_observed_root(escape.to_str().unwrap())
                .is_none());
        }
        assert_eq!(registry.projects().len(), 2);
        actor.shutdown().await.unwrap();
    }
}
