use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use chrono::Utc;
use parking_lot::RwLock;
use serde::Serialize;
use tokio::sync::Mutex;

use crate::coordination::adapters;
use crate::coordination::capabilities::{
    stable_hash, AuthorizedRoot, AuthorizedRootKind, CapabilitySnapshot, ModelCapabilityCatalog,
    ProjectAccessGrant, ScanDiagnostic,
};
use crate::coordination::model::Project;
use crate::coordination::project::ProjectRegistry;
use crate::coordination::projection_version::ProjectionVersion;
use crate::coordination::work_store::{CoordinationError, CoordinationResult, WorkStoreHandle};

#[derive(Clone)]
pub struct CapabilityRegistry {
    store: WorkStoreHandle,
    projects: ProjectRegistry,
    publication: ProjectionVersion,
    grants: Arc<RwLock<HashMap<(String, String), ProjectAccessGrant>>>,
    snapshots: Arc<RwLock<HashMap<(String, String), CapabilitySnapshot>>>,
    standard_roots: Arc<RwLock<HashMap<String, Vec<AuthorizedRoot>>>>,
    model_catalog: Arc<RwLock<ModelCapabilityCatalog>>,
    scan_locks: Arc<Mutex<HashMap<(String, String), Weak<Mutex<()>>>>>,
    #[cfg(test)]
    test_hooks: Arc<RegistryTestHooks>,
}

#[cfg(test)]
#[derive(Default)]
struct RegistryTestHooks {
    after_enroll: parking_lot::Mutex<Option<Arc<EnrollPause>>>,
    after_snapshot: parking_lot::Mutex<Option<Arc<EnrollPause>>>,
    fail_after_enroll: std::sync::atomic::AtomicBool,
    scan_starts: std::sync::atomic::AtomicUsize,
}
#[cfg(test)]
struct EnrollPause {
    entered: tokio::sync::Semaphore,
    resume: tokio::sync::Semaphore,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectAccessView {
    pub project: Project,
    pub grant: Option<ProjectAccessGrant>,
    pub snapshot: Option<CapabilitySnapshot>,
    pub standard_user_roots: Vec<AuthorizedRoot>,
}

impl CapabilityRegistry {
    pub(crate) fn from_snapshot(
        store: WorkStoreHandle,
        projects: ProjectRegistry,
        grants: Vec<ProjectAccessGrant>,
        snapshots: Vec<CapabilitySnapshot>,
        catalog: ModelCapabilityCatalog,
    ) -> Self {
        let registry = Self::new(store, projects);
        *registry.grants.write() = grants
            .into_iter()
            .map(|grant| ((grant.project_id.clone(), grant.agent_id.clone()), grant))
            .collect();
        *registry.snapshots.write() = snapshots
            .into_iter()
            .map(|snapshot| {
                (
                    (snapshot.project_id.clone(), snapshot.agent_id.clone()),
                    snapshot,
                )
            })
            .collect();
        *registry.model_catalog.write() = catalog;
        registry
    }

    pub fn new(store: WorkStoreHandle, projects: ProjectRegistry) -> Self {
        let publication = projects.publication().clone();
        Self {
            store,
            projects,
            publication,
            grants: Arc::new(RwLock::new(HashMap::new())),
            snapshots: Arc::new(RwLock::new(HashMap::new())),
            standard_roots: Arc::new(RwLock::new(HashMap::new())),
            model_catalog: Arc::new(RwLock::new(ModelCapabilityCatalog::default())),
            scan_locks: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            test_hooks: Arc::default(),
        }
    }

    pub fn configure_home(&self, home: &Path) {
        let _publication = self.publication.begin();
        // 标准根与 `agents::config::agent_home` / `config_path_for` 的解析
        // 同源(2026-11-10 kimi-code 配置根修正后口径一致):kimi-code 的
        // KIMI_CODE_HOME 指向配置目录本体,opencode 优先非空 XDG_CONFIG_HOME。
        let claude = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        let kimi = std::env::var_os("KIMI_CODE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".kimi-code"));
        let codex = std::env::var_os("CODEX_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        let opencode = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("opencode");
        let shared = home.join(".agents");
        let directory = |root_id: &str, path: PathBuf| AuthorizedRoot {
            root_id: root_id.into(),
            path,
            kind: AuthorizedRootKind::Directory,
        };
        let mut roots = HashMap::new();
        roots.insert(
            "claude-code".into(),
            vec![
                directory("claude-config", claude.clone()),
                AuthorizedRoot {
                    root_id: "claude-local".into(),
                    path: home.join(".claude.json"),
                    kind: AuthorizedRootKind::File,
                },
            ],
        );
        roots.insert(
            "kimi-code".into(),
            vec![
                directory("kimi-config", kimi),
                directory("shared-agents", shared.clone()),
            ],
        );
        roots.insert("codex".into(), vec![directory("codex-config", codex)]);
        roots.insert(
            "opencode".into(),
            vec![
                directory("opencode-config", opencode),
                directory("claude-config", claude),
                directory("shared-agents", shared),
            ],
        );
        *self.standard_roots.write() = roots;
    }

    pub fn set_standard_roots_for_agent(&self, agent_id: &str, roots: Vec<AuthorizedRoot>) {
        let _publication = self.publication.begin();
        self.standard_roots
            .write()
            .insert(agent_id.to_owned(), roots);
    }

    pub async fn recover(&self) -> CoordinationResult<()> {
        let publication = self.publication.begin_async();
        let result = async {
            let grants = self.store.list_project_access_grants().await?;
            let snapshots = self.store.list_capability_snapshots().await?;
            self.grants.write().clear();
            self.snapshots.write().clear();
            for grant in grants {
                self.grants
                    .write()
                    .insert((grant.project_id.clone(), grant.agent_id.clone()), grant);
            }
            for snapshot in snapshots {
                self.snapshots.write().insert(
                    (snapshot.project_id.clone(), snapshot.agent_id.clone()),
                    snapshot,
                );
            }
            Ok(())
        }
        .await;
        publication.finish();
        result
    }

    pub fn access(&self, project_id: &str, agent_id: &str) -> Option<ProjectAccessView> {
        let project = self.projects.project(project_id)?;
        let key = (project_id.to_owned(), agent_id.to_owned());
        Some(ProjectAccessView {
            project,
            grant: self.grants.read().get(&key).cloned(),
            snapshot: self.snapshots.read().get(&key).cloned(),
            standard_user_roots: self
                .standard_roots
                .read()
                .get(agent_id)
                .cloned()
                .unwrap_or_default(),
        })
    }

    pub fn grant(&self, project_id: &str, agent_id: &str) -> Option<ProjectAccessGrant> {
        self.grants
            .read()
            .get(&(project_id.to_owned(), agent_id.to_owned()))
            .cloned()
    }

    pub fn snapshot(&self, project_id: &str, agent_id: &str) -> Option<CapabilitySnapshot> {
        self.snapshots
            .read()
            .get(&(project_id.to_owned(), agent_id.to_owned()))
            .cloned()
    }

    pub fn snapshots(&self) -> Vec<CapabilitySnapshot> {
        let mut snapshots = self.snapshots.read().values().cloned().collect::<Vec<_>>();
        snapshots.sort_by(|left, right| {
            (&left.project_id, &left.agent_id).cmp(&(&right.project_id, &right.agent_id))
        });
        snapshots
    }

    pub fn replace_model_catalog(&self, mut catalog: ModelCapabilityCatalog) {
        let _publication = self.publication.begin();
        catalog.refresh_revision();
        *self.model_catalog.write() = catalog;
    }

    pub fn model_catalog(&self) -> ModelCapabilityCatalog {
        self.model_catalog.read().clone()
    }

    pub async fn enroll(
        &self,
        project: Project,
        agent_id: &str,
        expected_project_revision: u64,
        expected_grant_revision: Option<u64>,
        include_user_config: bool,
        extra_roots: Vec<PathBuf>,
    ) -> CoordinationResult<ProjectAccessView> {
        let publication = self.publication.begin_async();
        let mut safe_failure = true;
        let result = async {
            if project.revision != expected_project_revision {
                return Err(CoordinationError::ProjectRevisionConflict);
            }
            if !matches!(agent_id, "claude-code" | "kimi-code" | "codex" | "opencode") {
                return Err(CoordinationError::InvalidSourceEvent("agent_id"));
            }
            let user_roots = if include_user_config {
                self.standard_roots
                    .read()
                    .get(agent_id)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(validate_optional_root)
                    .collect::<CoordinationResult<Vec<_>>>()?
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
            } else {
                vec![]
            };
            let extra_roots = extra_roots
                .into_iter()
                .enumerate()
                .map(|(index, path)| {
                    let root = AuthorizedRoot {
                        root_id: format!("extra-{}-{}", index, &stable_hash(&path)[..16]),
                        path,
                        kind: AuthorizedRootKind::Directory,
                    };
                    validate_root(root, true).and_then(|root| {
                        if root.path.starts_with(&project.canonical_root) {
                            Err(CoordinationError::InvalidSourceEvent(
                                "extra_root_redundant",
                            ))
                        } else {
                            Ok(root)
                        }
                    })
                })
                .collect::<CoordinationResult<Vec<_>>>()?;
            let grant = ProjectAccessGrant {
                project_id: project.project_id.clone(),
                agent_id: agent_id.to_owned(),
                include_user_config,
                user_roots,
                extra_roots,
                granted_at: Utc::now(),
                revision: 0,
            };
            // mutation、缓存发布和扫描与 revoke 使用同一把锁。持久授权更新后
            // 不能留下可被撤权穿过、随后又由迟到 enroll 复活缓存的窗口。
            let key = (project.project_id.clone(), agent_id.to_owned());
            let lock = self.scan_lock(&key).await;
            let _guard = lock.lock().await;
            safe_failure = false;
            let (project, grant) = self
                .store
                .set_project_access(expected_project_revision, expected_grant_revision, grant)
                .await
                .map_err(|error| {
                    safe_failure = mutation_rejected(&error);
                    error
                })?;
            #[cfg(test)]
            {
                if self
                    .test_hooks
                    .fail_after_enroll
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(CoordinationError::CoordinationUnavailable);
                }
                let pause = self.test_hooks.after_enroll.lock().clone();
                if let Some(pause) = pause {
                    pause.entered.add_permits(1);
                    pause
                        .resume
                        .acquire()
                        .await
                        .expect("resume enroll")
                        .forget();
                }
            }
            self.projects.apply_project(project.clone(), None);
            self.grants.write().insert(
                (project.project_id.clone(), grant.agent_id.clone()),
                grant.clone(),
            );
            self.refresh_project_locked(project, grant).await
        }
        .await;
        if result.is_ok() || safe_failure {
            publication.finish();
        }
        result
    }

    pub async fn refresh(
        &self,
        project_id: &str,
        agent_id: &str,
        expected_project_revision: u64,
        expected_grant_revision: u64,
    ) -> CoordinationResult<ProjectAccessView> {
        let publication = self.publication.begin_async();
        let result = async {
            let project = self
                .projects
                .project(project_id)
                .ok_or(CoordinationError::UnknownProject)?;
            if project.revision != expected_project_revision {
                return Err(CoordinationError::ProjectRevisionConflict);
            }
            let grant = self
                .grant(project_id, agent_id)
                .ok_or(CoordinationError::ProjectNotEnrolled)?;
            if grant.revision != expected_grant_revision {
                return Err(CoordinationError::GrantRevisionConflict);
            }
            self.refresh_project(project, grant).await
        }
        .await;
        publication.finish();
        result
    }

    async fn scan_lock(&self, key: &(String, String)) -> Arc<Mutex<()>> {
        let mut locks = self.scan_locks.lock().await;
        if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(Mutex::new(()));
            locks.insert(key.clone(), Arc::downgrade(&lock));
            lock
        }
    }

    async fn refresh_project(
        &self,
        project: Project,
        grant: ProjectAccessGrant,
    ) -> CoordinationResult<ProjectAccessView> {
        let publication = self.publication.begin_async();
        let result = async {
            let key = (project.project_id.clone(), grant.agent_id.clone());
            let lock = self.scan_lock(&key).await;
            let _guard = lock.lock().await;
            self.refresh_project_locked(project, grant).await
        }
        .await;
        publication.finish();
        result
    }

    // 调用方必须持有该 project/agent 的 scan_lock，直到扫描与缓存发布结束。
    async fn refresh_project_locked(
        &self,
        project: Project,
        grant: ProjectAccessGrant,
    ) -> CoordinationResult<ProjectAccessView> {
        let publication = self.publication.begin_async();
        let mut safe_failure = true;
        let result = async {
            let key = (project.project_id.clone(), grant.agent_id.clone());
            let lookup_key = key.clone();
            let (current_project, current_grant) = self
                .store
                .access(move |store| {
                    Ok((
                        store.project(&lookup_key.0)?,
                        store.project_access_grant(&lookup_key.0, &lookup_key.1)?,
                    ))
                })
                .await?;
            // 等锁前的缓存不构成读授权。必须先重读持久权威，再决定是否能触碰根；
            // 不能依赖扫描后的 revision 检查来阻止已撤权内容被读取。
            let Some(current_project) = current_project else {
                self.grants.write().remove(&key);
                self.snapshots.write().remove(&key);
                return Err(CoordinationError::UnknownProject);
            };
            self.projects.apply_project(current_project.clone(), None);
            let Some(current_grant) = current_grant else {
                self.grants.write().remove(&key);
                self.snapshots.write().remove(&key);
                return Err(CoordinationError::ProjectNotEnrolled);
            };
            self.grants
                .write()
                .insert(key.clone(), current_grant.clone());
            if current_grant.revision != grant.revision {
                self.snapshots.write().remove(&key);
                return Err(CoordinationError::GrantRevisionConflict);
            }
            if current_project.revision != project.revision {
                self.snapshots.write().remove(&key);
                return Err(CoordinationError::ProjectRevisionConflict);
            }
            // 此后的 SQL 或降级若结果未知，不得让旧 Ready 缓存重新取得许可。
            safe_failure = false;
            let project = current_project;
            let grant = current_grant;
            let outcome_project = project.clone();
            let outcome_grant = grant.clone();
            let known_projects = self.projects.projects();
            #[cfg(test)]
            self.test_hooks
                .scan_starts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let outcome = tokio::task::spawn_blocking(move || {
                adapters::scan_project(outcome_project, outcome_grant, known_projects, Utc::now())
            })
            .await;
            let observed_roots = match &outcome {
                Ok(Ok(outcome)) => outcome
                    .discovered_projects
                    .iter()
                    .map(|discovered| {
                        (
                            discovered.project.project_id.clone(),
                            discovered.observed_root.clone(),
                        )
                    })
                    .collect::<HashMap<_, _>>(),
                _ => HashMap::new(),
            };
            match outcome {
                Ok(Ok(outcome)) => {
                    let commit = self
                        .store
                        .replace_capability_snapshot(project.revision, grant.revision, outcome)
                        .await;
                    match commit {
                        Ok((snapshot, project, children)) => {
                            #[cfg(test)]
                            {
                                let pause = self.test_hooks.after_snapshot.lock().clone();
                                if let Some(pause) = pause {
                                    pause.entered.add_permits(1);
                                    pause.resume.acquire().await.unwrap().forget();
                                }
                            }
                            self.projects.apply_project(project.clone(), None);
                            for child in children {
                                let observed = observed_roots.get(&child.project_id).cloned();
                                self.projects.apply_project(child, observed);
                            }
                            self.snapshots.write().insert(key, snapshot);
                        }
                        Err(error) => {
                            // 提交前失败零新快照；revision 竞态会连带让降级写入失败，
                            // 从而保持零写入。其他校验失败则把旧快照降级，避免继续
                            // 拿旧的 Ready 当事实。
                            if let Ok(snapshot) = self
                                .record_failure(&project, &grant, "capability_snapshot_invalid")
                                .await
                            {
                                self.snapshots.write().insert(key, snapshot);
                                safe_failure = true;
                            }
                            return Err(error);
                        }
                    }
                }
                Ok(Err(error)) => {
                    let snapshot = self.record_failure(&project, &grant, error.code).await?;
                    self.snapshots.write().insert(key, snapshot);
                }
                Err(_) => {
                    let snapshot = self
                        .record_failure(&project, &grant, "capability_scan_failed")
                        .await?;
                    self.snapshots.write().insert(key, snapshot);
                }
            }
            self.access(&project.project_id, &grant.agent_id)
                .ok_or(CoordinationError::UnknownProject)
        }
        .await;
        if result.is_ok() || safe_failure {
            publication.finish();
        }
        result
    }

    async fn record_failure(
        &self,
        project: &Project,
        grant: &ProjectAccessGrant,
        code: &str,
    ) -> CoordinationResult<CapabilitySnapshot> {
        self.store
            .record_capability_scan_failure(
                project.project_id.clone(),
                grant.agent_id.clone(),
                project.revision,
                grant.revision,
                vec![ScanDiagnostic {
                    code: code.into(),
                    source: None,
                }],
            )
            .await
    }

    pub async fn revoke(
        &self,
        project_id: &str,
        agent_id: &str,
        expected_project_revision: u64,
        expected_grant_revision: u64,
    ) -> CoordinationResult<ProjectAccessView> {
        let publication = self.publication.begin_async();
        let mut safe_failure = true;
        let result = async {
            let key = (project_id.to_owned(), agent_id.to_owned());
            // 与 enroll / refresh 共用同一把 key 锁：撤权返回前收完旧扫描，
            // 随后不允许迟到的 grant / snapshot 缓存发布。
            let lock = self.scan_lock(&key).await;
            let _guard = lock.lock().await;
            safe_failure = false;
            let project = self
                .store
                .revoke_project_access(
                    project_id.to_owned(),
                    agent_id.to_owned(),
                    expected_project_revision,
                    expected_grant_revision,
                )
                .await
                .map_err(|error| {
                    safe_failure = mutation_rejected(&error);
                    error
                })?;
            self.projects.apply_project(project.clone(), None);
            self.grants.write().remove(&key);
            self.snapshots.write().remove(&key);
            self.access(project_id, agent_id)
                .ok_or(CoordinationError::UnknownProject)
        }
        .await;
        if result.is_ok() || safe_failure {
            publication.finish();
        }
        result
    }
}

// 这些业务拒绝均在持久事务写入之前返回；存储/actor 错误不作此保证。
fn mutation_rejected(error: &CoordinationError) -> bool {
    matches!(
        error,
        CoordinationError::ProjectRevisionConflict
            | CoordinationError::GrantRevisionConflict
            | CoordinationError::UnknownProject
            | CoordinationError::ProjectNotEnrolled
            | CoordinationError::WorkWriteDenied
            | CoordinationError::InvalidSourceEvent(_)
    )
}

fn validate_optional_root(root: AuthorizedRoot) -> CoordinationResult<Option<AuthorizedRoot>> {
    match std::fs::symlink_metadata(&root.path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => validate_root(root, true).map(Some),
    }
}

fn validate_root(mut root: AuthorizedRoot, must_exist: bool) -> CoordinationResult<AuthorizedRoot> {
    if !root.path.is_absolute() {
        return Err(CoordinationError::InvalidSourceEvent("authorized_root"));
    }
    match std::fs::symlink_metadata(&root.path) {
        Ok(_) => {
            root.path = adapters::common::canonical_authorized_root(&root)
                .map_err(|issue| CoordinationError::InvalidSourceEvent(issue.code))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !must_exist => {}
        Err(_) => return Err(CoordinationError::InvalidSourceEvent("authorized_root")),
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::engine::CoordinationEngine;

    #[tokio::test]
    async fn opencode_user_grant_uses_active_xdg_config_home() {
        const CHILD_HOME: &str = "KAYA_CAPABILITY_XDG_TEST_HOME";
        let Some(home) = std::env::var_os(CHILD_HOME).map(PathBuf::from) else {
            for mode in ["custom", "empty", "absent"] {
                let directory = tempfile::tempdir().unwrap();
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        "coordination::capability_registry::tests::opencode_user_grant_uses_active_xdg_config_home",
                        "--nocapture",
                    ])
                    .env(CHILD_HOME, directory.path())
                    .env_remove("CLAUDE_CONFIG_DIR");
                match mode {
                    "custom" => {
                        child.env("XDG_CONFIG_HOME", directory.path().join("xdg"));
                    }
                    "empty" => {
                        child.env("XDG_CONFIG_HOME", "");
                    }
                    _ => {
                        child.env_remove("XDG_CONFIG_HOME");
                    }
                }
                let output = child.output().unwrap();
                assert!(
                    output.status.success(),
                    "{mode}: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };
        let custom = std::env::var_os("XDG_CONFIG_HOME").is_some_and(|value| !value.is_empty());
        let config_root = home.join(if custom { "xdg" } else { ".config" });
        let active = config_root.join("opencode");
        let fallback = home.join(".config/opencode");
        std::fs::create_dir_all(&fallback).unwrap();
        std::fs::write(
            fallback.join("opencode.json"),
            r#"{"permission":{"skill":"allow"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(&active).unwrap();
        std::fs::write(
            active.join("opencode.json"),
            r#"{"permission":{"skill":"deny"}}"#,
        )
        .unwrap();
        let root = home.join("project");
        std::fs::create_dir_all(root.join(".opencode/skills/review")).unwrap();
        std::fs::write(
            root.join(".opencode/skills/review/SKILL.md"),
            "---\nname: review\ndescription: review\n---\nbody",
        )
        .unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(home.join("work.sqlite"), "device-a".into()).unwrap();
        engine.configure_home(&home);
        let project = engine.ensure_project(&root).await.unwrap();
        let access = engine
            .enroll_project(
                project.clone(),
                "opencode",
                project.revision,
                None,
                true,
                vec![],
            )
            .await
            .unwrap();
        let snapshot = access.snapshot.unwrap();
        let skill = snapshot
            .definitions
            .iter()
            .find(|definition| definition.name == "review")
            .unwrap();
        assert_eq!(
            skill.invocation,
            crate::coordination::capabilities::CapabilityInvocation::Disabled
        );
        let grant = access.grant.unwrap();
        assert_eq!(
            grant
                .user_roots
                .iter()
                .find(|root| root.root_id == "opencode-config")
                .unwrap()
                .path,
            active.canonicalize().unwrap()
        );
        actor.shutdown().await.unwrap();
    }

    // 真正停在第二 Engine 已提交 grant、尚未扫描/发布的边界；第一 Engine
    // 的缓存仍是旧 Ready，只能依靠权威事务拒绝已撤授权根中的 required skill。
    async fn grant_snapshot_window(extra: bool, changed: bool) {
        use crate::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, record_coordination_facts, seed,
            update_registry_cwd, AgentRunState,
        };
        use crate::coordination::capabilities::{CapabilitySnapshotState, ModelCapability};
        use crate::coordination::model::{AgentInstanceKey, Fact, FactConfidence, InstanceFactSet};
        use crate::coordination::scheduling::{
            ExecutionCapabilityRequirements, ModelCatalogSnapshot,
        };
        use crate::coordination::work_store::gate_epoch::GateEpoch;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        let source = directory.path().join("authorized");
        let agent = if extra { "kimi-code" } else { "claude-code" };
        let skill = if extra {
            source.join("review/SKILL.md")
        } else {
            source.join("skills/review/SKILL.md")
        };
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(
            skill,
            "---\nname: review\ndescription: review\nallowed-tools: Read\n---\nbody",
        )
        .unwrap();
        let path = directory.path().join("work.sqlite");
        let (first, first_actor) = CoordinationEngine::spawn(&path, "device-a".into()).unwrap();
        first.configure_home(directory.path());
        let user_roots = if extra {
            vec![]
        } else {
            vec![AuthorizedRoot {
                root_id: "claude-config".into(),
                path: source.clone(),
                kind: AuthorizedRootKind::Directory,
            }]
        };
        first
            .capabilities()
            .set_standard_roots_for_agent(agent, user_roots.clone());
        let original_extras = if extra { vec![source] } else { vec![] };
        let project = first.ensure_project(&root).await.unwrap();
        let access = first
            .enroll_project(project, agent, 1, None, !extra, original_extras.clone())
            .await
            .unwrap();
        let project = access.project;
        let grant = access.grant.unwrap();
        let initial_snapshot = access.snapshot.unwrap();
        assert!(
            initial_snapshot
                .definitions
                .iter()
                .any(|definition| definition.name == "review"
                    && if extra {
                        definition.scope
                            == crate::coordination::capabilities::CapabilityScope::Extra
                    } else {
                        definition.source.root_id == "claude-config"
                    }),
            "skill sources: {:?}; diagnostics: {:?}",
            initial_snapshot
                .definitions
                .iter()
                .map(|definition| (
                    &definition.name,
                    definition.scope,
                    &definition.source.root_id
                ))
                .collect::<Vec<_>>(),
            initial_snapshot
                .diagnostics
                .iter()
                .map(|diagnostic| &diagnostic.code)
                .collect::<Vec<_>>()
        );
        let catalog = ModelCapabilityCatalog {
            revision: String::new(),
            models: vec![ModelCapability {
                canonical_id: "provider:model-test".into(),
                aliases: ["model-test".into()].into(),
                tool_use: Some(true),
                image_in: None,
                thinking: None,
            }],
        };
        first.replace_model_catalog(catalog.clone());
        let epoch =
            GateEpoch::for_control_path(&directory.path().join("model-library.json")).unwrap();
        let catalog_snapshot = || {
            let guard = epoch.lock_control().unwrap();
            ModelCatalogSnapshot::new(catalog.clone(), epoch.ticket(&guard).unwrap())
        };
        let (second, second_actor) = CoordinationEngine::spawn(&path, "device-a".into()).unwrap();
        second.configure_home(directory.path());
        second
            .capabilities()
            .set_standard_roots_for_agent(agent, user_roots);
        second.projects().recover().await.unwrap();
        second.capabilities().recover().await.unwrap();
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-a",
            agent,
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane-a", agent, Some("42:100"));
        update_registry_cwd(&registry, "pane-a", root.to_str().unwrap());
        let now = Utc::now();
        let fact = |value: &str| Fact {
            value: value.into(),
            source: "verified_screen".into(),
            observed_at: now,
            generation: Some("42:100".into()),
            confidence: FactConfidence::Verified,
            stale_after: Some(now + chrono::Duration::minutes(30)),
        };
        record_coordination_facts(
            &registry,
            "pane-a",
            agent,
            InstanceFactSet {
                actual_model: Some(fact("model-test")),
                actual_permission: Some(fact("manual")),
                ..Default::default()
            },
        );
        let instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-a".into(),
            agent_id: agent.into(),
            generation: "42:100".into(),
            native_session_id: None,
        };
        let requirements = ExecutionCapabilityRequirements {
            project_id: project.project_id.clone(),
            action_scope: vec![crate::coordination::work::ActionScope::Read],
            required_capabilities: vec!["review".into()],
        };
        assert!(first
            .execution_capability_permit(
                &requirements,
                &instance,
                &registry,
                now,
                catalog_snapshot()
            )
            .await
            .is_ok());
        let pause = Arc::new(EnrollPause {
            entered: tokio::sync::Semaphore::new(0),
            resume: tokio::sync::Semaphore::new(0),
        });
        *second.capabilities().test_hooks.after_enroll.lock() = Some(pause.clone());
        let task = {
            let second = second.clone();
            let project = project.clone();
            let original_extras = original_extras.clone();
            tokio::spawn(async move {
                second
                    .enroll_project(
                        project.clone(),
                        agent,
                        project.revision,
                        Some(grant.revision),
                        if changed { false } else { !extra },
                        if changed { vec![] } else { original_extras },
                    )
                    .await
            })
        };
        pause.entered.acquire().await.unwrap().forget();
        let id = project.project_id.clone();
        let (durable_grant, durable_snapshot) = first
            .store()
            .access(move |store| {
                Ok((
                    store.project_access_grant(&id, agent)?.unwrap(),
                    store.capability_snapshot(&id, agent)?,
                ))
            })
            .await
            .unwrap();
        let preview =
            first.execution_capabilities_current(&requirements, &instance, &registry, now);
        let stale_cache = first
            .capabilities()
            .snapshot(&project.project_id, agent)
            .unwrap()
            .is_current(now);
        let fresh = first
            .execution_capability_permit(
                &requirements,
                &instance,
                &registry,
                now,
                catalog_snapshot(),
            )
            .await;
        let authorized_during_pause = fresh
            .as_ref()
            .is_ok_and(|permit| permit.matches_entry(&registry.lock()["pane-a"], now));
        // RED 也先收完真实异步任务，避免失败断言遗留扫描或 actor。
        pause.resume.add_permits(1);
        let refreshed = task.await.unwrap().unwrap();
        *second.capabilities().test_hooks.after_enroll.lock() = None;
        let authorized_after_scan = first
            .execution_capability_permit(
                &requirements,
                &instance,
                &registry,
                now,
                catalog_snapshot(),
            )
            .await
            .is_ok();
        if changed {
            second
                .enroll_project(
                    refreshed.project.clone(),
                    agent,
                    refreshed.project.revision,
                    Some(refreshed.grant.unwrap().revision),
                    !extra,
                    original_extras,
                )
                .await
                .unwrap();
        }
        let restored = first
            .execution_capability_permit(
                &requirements,
                &instance,
                &registry,
                now,
                catalog_snapshot(),
            )
            .await
            .is_ok();
        second_actor.shutdown().await.unwrap();
        first_actor.shutdown().await.unwrap();
        assert!(
            preview && stale_cache,
            "第一 Engine 的旧 Ready 预览须实际仍可用"
        );
        assert_eq!(durable_grant.revision > grant.revision, changed);
        assert_eq!(
            authorized_during_pause, !changed,
            "实变 grant 已提交但尚未扫描时，新 permit 必须拒绝旧根能力"
        );
        assert_eq!(
            durable_snapshot.is_none(),
            changed,
            "实变 grant 与旧 snapshot 撤销必须同事务，未变保留 snapshot"
        );
        assert_eq!(authorized_after_scan, !changed);
        assert!(restored, "合法重授根并扫描后须恢复 required skill");
        if !changed {
            assert_eq!(
                durable_snapshot.unwrap().state,
                CapabilitySnapshotState::Ready
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn changed_user_grant_cannot_sign_old_ready_snapshot_before_scan() {
        grant_snapshot_window(false, true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn changed_extra_grant_cannot_sign_old_ready_snapshot_before_scan() {
        grant_snapshot_window(true, true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unchanged_grants_keep_ready_snapshot_during_enrollment() {
        grant_snapshot_window(false, false).await;
        grant_snapshot_window(true, false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_publication_covers_sql_commit_until_cache_publish() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let access = engine
            .enroll_project(project, "claude-code", 1, None, false, vec![])
            .await
            .unwrap();
        let grant = access.grant.unwrap();
        let project = access.project;
        let before = engine.projects().publication().capture().unwrap();
        let pause = Arc::new(EnrollPause {
            entered: tokio::sync::Semaphore::new(0),
            resume: tokio::sync::Semaphore::new(0),
        });
        *engine.capabilities().test_hooks.after_snapshot.lock() = Some(pause.clone());
        let operation = {
            let engine = engine.clone();
            let project = project.clone();
            tokio::spawn(async move {
                engine
                    .capabilities()
                    .refresh(
                        &project.project_id,
                        "claude-code",
                        project.revision,
                        grant.revision,
                    )
                    .await
            })
        };
        pause.entered.acquire().await.unwrap().forget();
        assert!(!before.is_current());
        assert!(engine.projects().publication().capture().is_none());
        let id = project.project_id.clone();
        let durable = engine
            .store()
            .access(move |store| store.capability_snapshot(&id, "claude-code"))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            durable.last_attempt_at,
            engine
                .capabilities()
                .snapshot(&project.project_id, "claude-code")
                .unwrap()
                .last_attempt_at
        );
        pause.resume.add_permits(1);
        operation.await.unwrap().unwrap();
        assert!(engine
            .projects()
            .publication()
            .capture()
            .unwrap()
            .is_current());
        actor.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_queued_revoke_never_signs_old_cache_after_late_sql() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let access = engine
            .enroll_project(project, "claude-code", 1, None, false, vec![])
            .await
            .unwrap();
        let grant = access.grant.unwrap();
        let project = access.project;
        let old = engine.projects().publication().capture().unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let store = engine.store().clone();
        let blocking = tokio::spawn(async move {
            store
                .access(move |_| {
                    entered_tx.send(()).unwrap();
                    release_rx
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                    Ok(())
                })
                .await
        });
        entered_rx.await.unwrap();
        let mut revoke = Box::pin(engine.capabilities().revoke(
            &project.project_id,
            "claude-code",
            project.revision,
            grant.revision,
        ));
        let pending = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(revoke.as_mut(), cx))
        })
        .await;
        assert!(pending.is_pending());
        drop(revoke);
        assert!(!old.is_current());
        assert!(engine.projects().publication().capture().is_none());
        release_tx.send(()).unwrap();
        blocking.await.unwrap().unwrap();
        let id = project.project_id.clone();
        let durable = engine
            .store()
            .access(move |store| store.project_access_grant(&id, "claude-code"))
            .await
            .unwrap();
        assert!(durable.is_none(), "已发送的真实 revoke 在取消后仍会提交");
        assert!(
            engine
                .project_access_grant(&project.project_id, "claude-code")
                .is_some(),
            "取消已阻止缓存publish"
        );
        assert!(engine.projects().publication().capture().is_none());
        actor.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn post_commit_error_poisoned_but_pure_revision_rejection_is_recoverable() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let access = engine
            .enroll_project(project, "claude-code", 1, None, false, vec![])
            .await
            .unwrap();
        let grant = access.grant.unwrap();
        let project = access.project;
        assert!(engine
            .capabilities()
            .revoke(
                &project.project_id,
                "claude-code",
                project.revision,
                grant.revision + 1
            )
            .await
            .is_err());
        assert!(engine
            .projects()
            .publication()
            .capture()
            .unwrap()
            .is_current());
        engine
            .capabilities()
            .test_hooks
            .fail_after_enroll
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(engine
            .capabilities()
            .enroll(
                project.clone(),
                "claude-code",
                project.revision,
                Some(grant.revision),
                true,
                vec![]
            )
            .await
            .is_err());
        let id = project.project_id.clone();
        let durable = engine
            .store()
            .access(move |store| store.project_access_grant(&id, "claude-code"))
            .await
            .unwrap()
            .unwrap();
        assert!(durable.revision > grant.revision);
        assert_eq!(
            engine
                .project_access_grant(&project.project_id, "claude-code")
                .unwrap()
                .revision,
            grant.revision
        );
        assert!(engine.projects().publication().capture().is_none());
        actor.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn completed_failure_downgrade_finishes_publication() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let access = engine
            .enroll_project(project, "claude-code", 1, None, false, vec![])
            .await
            .unwrap();
        let grant = access.grant.unwrap();
        let project = access.project;
        let old = engine.projects().publication().capture().unwrap();
        std::fs::rename(&root, directory.path().join("moved")).unwrap();
        let result = engine
            .capabilities()
            .refresh(
                &project.project_id,
                "claude-code",
                project.revision,
                grant.revision,
            )
            .await
            .unwrap();
        assert_eq!(
            result.snapshot.unwrap().state,
            crate::coordination::capabilities::CapabilitySnapshotState::Degraded
        );
        assert!(!old.is_current());
        assert!(engine
            .projects()
            .publication()
            .capture()
            .unwrap()
            .is_current());
        actor.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn fifo_scan_finishes_and_does_not_hold_revocation_for_an_external_writer() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        let directory = tempfile::Builder::new()
            .prefix("kaya-fifo-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let access = engine
            .enroll_project(project, "claude-code", 1, None, false, vec![])
            .await
            .unwrap();
        let grant = access.grant.unwrap();
        let project = access.project;
        let project_id = project.project_id.clone();
        let fifo = root.join("CLAUDE.md");
        let fifo_name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);
        let for_scan = engine.clone();
        let mut operation = tokio::spawn(async move {
            let refreshed = for_scan
                .refresh_project_capabilities(
                    &project.project_id,
                    "claude-code",
                    project.revision,
                    grant.revision,
                )
                .await?;
            for_scan
                .revoke_project_access(
                    &project.project_id,
                    "claude-code",
                    refreshed.project.revision,
                    refreshed.grant.unwrap().revision,
                )
                .await?;
            Ok::<_, CoordinationError>(())
        });
        let returned =
            match tokio::time::timeout(std::time::Duration::from_secs(1), &mut operation).await {
                Ok(result) => {
                    result.unwrap().unwrap();
                    true
                }
                Err(_) => {
                    // RED 清理：只在确认错误实现阻塞后打开救援 writer。
                    drop(
                        std::fs::OpenOptions::new()
                            .write(true)
                            .custom_flags(libc::O_NONBLOCK)
                            .open(&fifo)
                            .unwrap(),
                    );
                    tokio::time::timeout(std::time::Duration::from_secs(2), operation)
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                    false
                }
            };
        assert!(engine
            .capabilities()
            .grant(&project_id, "claude-code")
            .is_none());
        actor.shutdown().await.unwrap();
        assert!(
            returned,
            "scan and same-key revocation must finish without an external FIFO writer"
        );
    }

    #[tokio::test]
    async fn enrollment_holds_scan_lock_across_persist_publish_and_revoke() {
        let phase_limit = std::time::Duration::from_secs(30);
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let initial = engine
            .enroll_project(project, "claude-code", 1, None, false, vec![])
            .await
            .unwrap();
        let grant = initial.grant.unwrap();
        let project = initial.project;
        let pause = Arc::new(EnrollPause {
            entered: tokio::sync::Semaphore::new(0),
            resume: tokio::sync::Semaphore::new(0),
        });
        *engine.capabilities().test_hooks.after_enroll.lock() = Some(pause.clone());
        let before_publication = engine.projects().publication().capture().unwrap();
        let for_enroll = engine.clone();
        let request = project.clone();
        let mut enroll = tokio::spawn(async move {
            for_enroll
                .enroll_project(
                    request.clone(),
                    "claude-code",
                    request.revision,
                    Some(grant.revision),
                    false,
                    vec![],
                )
                .await
        });
        tokio::select! {
            entered = tokio::time::timeout(phase_limit, pause.entered.acquire()) => {
                match entered {
                    Ok(Ok(entered)) => entered.forget(),
                    _ => {
                        pause.resume.add_permits(1);
                        enroll.abort();
                        let _ = enroll.await;
                        actor.shutdown().await.unwrap();
                        panic!("enroll did not reach the publication pause");
                    }
                }
            }
            early = &mut enroll => {
                actor.shutdown().await.unwrap();
                panic!("enroll exited before the publication pause: {early:?}");
            }
        }
        assert!(!before_publication.is_current());
        assert!(engine.projects().publication().capture().is_none());
        let registry = engine.capabilities();
        let key = (project.project_id.clone(), "claude-code".into());
        let lock = tokio::time::timeout(phase_limit, registry.scan_lock(&key))
            .await
            .expect("enrollment scan lock lookup stalled");
        assert!(
            lock.try_lock().is_err(),
            "durable grant update must already hold the same revoke/scan lock"
        );
        // 直接进入 registry，排除 engine 在取锁前的异步 authority 查询。
        // 此时 enroll 暂停，索引锁空闲；关闭协作让步使单次 poll 的
        // Pending 只能来自目标 FIFO 锁，而不是其它调度步骤。
        assert!(registry.scan_locks.try_lock().is_ok());
        let mut revoke = Box::pin(tokio::task::unconstrained(registry.revoke(
            &project.project_id,
            "claude-code",
            project.revision,
            grant.revision,
        )));
        let revoke_pending = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(revoke.as_mut(), cx))
        })
        .await;
        assert!(revoke_pending.is_pending());
        let mut refresh = Box::pin(tokio::task::unconstrained(registry.refresh(
            &project.project_id,
            "claude-code",
            project.revision,
            grant.revision,
        )));
        let refresh_pending = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(refresh.as_mut(), cx))
        })
        .await;
        assert!(refresh_pending.is_pending());
        pause.resume.add_permits(1);
        tokio::time::timeout(phase_limit, &mut enroll)
            .await
            .expect("enroll did not finish after its pause was released")
            .unwrap()
            .unwrap();
        tokio::time::timeout(phase_limit, revoke)
            .await
            .expect("first scan-lock waiter (revoke) did not finish")
            .unwrap();
        let before = engine
            .capabilities()
            .test_hooks
            .scan_starts
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(tokio::time::timeout(phase_limit, refresh)
            .await
            .expect("second scan-lock waiter (refresh) did not finish")
            .is_err());
        assert!(engine
            .capabilities()
            .grant(&project.project_id, "claude-code")
            .is_none());
        assert_eq!(
            engine
                .capabilities()
                .test_hooks
                .scan_starts
                .load(std::sync::atomic::Ordering::SeqCst),
            before
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn refresh_rechecks_durable_grant_before_any_scan_and_clears_revoked_cache() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let enrolled = engine
            .enroll_project(project, "claude-code", 1, None, false, vec![])
            .await
            .unwrap();
        let grant = enrolled.grant.unwrap();
        let project = enrolled.project;
        // 模拟持久权威已更新、缓存尚未收到更新；不得先扫描再让commit拒绝。
        engine
            .store()
            .revoke_project_access(
                project.project_id.clone(),
                "claude-code".into(),
                project.revision,
                grant.revision,
            )
            .await
            .unwrap();
        let before = engine
            .capabilities()
            .test_hooks
            .scan_starts
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(engine
            .refresh_project_capabilities(
                &project.project_id,
                "claude-code",
                project.revision,
                grant.revision
            )
            .await
            .is_err());
        assert_eq!(
            engine
                .capabilities()
                .test_hooks
                .scan_starts
                .load(std::sync::atomic::Ordering::SeqCst),
            before,
            "revoked scope must not even enter scanner"
        );
        assert!(engine
            .capabilities()
            .grant(&project.project_id, "claude-code")
            .is_none());
        assert!(engine
            .capabilities()
            .snapshot(&project.project_id, "claude-code")
            .is_none());
        actor.shutdown().await.unwrap();
    }

    #[test]
    fn extra_root_must_exist_and_cannot_be_a_symlink() {
        let directory = tempfile::tempdir().expect("tempdir");
        let missing = AuthorizedRoot {
            root_id: "extra-test".into(),
            path: directory.path().join("missing"),
            kind: AuthorizedRootKind::Directory,
        };
        assert!(validate_root(missing, true).is_err());
    }

    #[tokio::test]
    async fn extra_root_inside_project_is_rejected() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir_all(root.join("inner")).expect("project");
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite3"), "device-a".into())
                .expect("engine");
        engine.configure_home(directory.path());
        engine.recover().await.expect("recover");
        let project = engine.ensure_project(&root).await.expect("project");
        let error = engine
            .enroll_project(
                project.clone(),
                "claude-code",
                project.revision,
                None,
                false,
                vec![root.join("inner")],
            )
            .await
            .expect_err("redundant extra root");
        assert_eq!(error.code(), "invalid_source_event");
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn concurrent_refreshes_are_serialized_per_project_agent() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir_all(root.join(".claude/skills/review")).expect("project");
        std::fs::write(
            root.join(".claude/skills/review/SKILL.md"),
            "---\nname: review\ndescription: review code\n---\nbody",
        )
        .expect("skill");
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite3"), "device-a".into())
                .expect("engine");
        engine.configure_home(directory.path());
        engine.recover().await.expect("recover");
        let project = engine.ensure_project(&root).await.expect("project");
        let enrolled = engine
            .enroll_project(
                project.clone(),
                "claude-code",
                project.revision,
                None,
                false,
                vec![],
            )
            .await
            .expect("enroll");
        let grant = enrolled.grant.expect("grant");
        let (first, second) = tokio::join!(
            engine.refresh_project_capabilities(
                &project.project_id,
                "claude-code",
                enrolled.project.revision,
                grant.revision,
            ),
            engine.refresh_project_capabilities(
                &project.project_id,
                "claude-code",
                enrolled.project.revision,
                grant.revision,
            )
        );
        let first = first.expect("first refresh");
        let second = second.expect("second refresh");
        assert_eq!(
            first.snapshot.expect("snapshot").content_hash,
            second.snapshot.expect("snapshot").content_hash
        );
        actor.shutdown().await.expect("shutdown");
    }
}
