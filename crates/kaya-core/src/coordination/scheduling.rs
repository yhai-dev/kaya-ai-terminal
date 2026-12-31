// 生产调度入口:同 actor 工作快照 + 当前 watcher / 能力 / 授权事实,再走原预留路径。
use crate::agents::state_registry::{AgentInstanceState, AgentRunState, AgentStateRegistry};
use crate::coordination::capabilities::{CapabilityAvailability, ModelCapabilityCatalog};
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::execution::DispatchOutcome;
use crate::coordination::model::{AgentInstanceKey, InstanceFactSet, Presence};
use crate::coordination::projection_version::ProjectionTicket;
use crate::coordination::scheduler::{
    schedule, ScheduleCandidate, ScheduleInstance, ScheduleSnapshot,
};
use crate::coordination::work_store::{
    gate_epoch::GateEpochTicket, CoordinationError, CoordinationResult, GateReceipt,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionCapabilityRequirements {
    pub project_id: String,
    pub action_scope: Vec<crate::coordination::work::ActionScope>,
    pub required_capabilities: Vec<String>,
}

/// 壳层在模型库共享控制锁内读取目录并签出来源票；不作为 IPC payload。
#[derive(Clone)]
pub struct ModelCatalogSnapshot {
    catalog: ModelCapabilityCatalog,
    source: GateEpochTicket,
}

impl ModelCatalogSnapshot {
    pub fn new(catalog: ModelCapabilityCatalog, source: GateEpochTicket) -> Self {
        Self { catalog, source }
    }

    pub fn is_current(&self) -> bool {
        self.source.is_current()
    }

    pub fn catalog(&self) -> &ModelCapabilityCatalog {
        &self.catalog
    }
}

impl std::fmt::Debug for ModelCatalogSnapshot {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output
            .debug_struct("ModelCatalogSnapshot")
            .finish_non_exhaustive()
    }
}

/// 只存内存的能力许可，绑定完整输入及缓存发布版本，不能反序列化伪造。
#[derive(Clone)]
pub struct ExecutionCapabilityPermit {
    publication: ProjectionTicket,
    database: GateReceipt,
    catalog_source: GateEpochTicket,
    instance: AgentInstanceKey,
    cwd: Option<String>,
    facts: InstanceFactSet,
    expires_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for ExecutionCapabilityPermit {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output
            .debug_struct("ExecutionCapabilityPermit")
            .finish_non_exhaustive()
    }
}

impl ExecutionCapabilityPermit {
    /// 调用方持原目标 registry 的 try 锁；本方法不访问文件、actor 或 read_model。
    pub fn matches_entry(&self, entry: &AgentInstanceState, now: DateTime<Utc>) -> bool {
        self.expires_at.is_none_or(|deadline| now < deadline)
            && entry.agent_id == self.instance.agent_id
            && entry.observed_instance_checked
            && entry.observed_instance_generation.as_deref()
                == Some(self.instance.generation.as_str())
            && entry.state != AgentRunState::Exited
            && entry.cwd == self.cwd
            && entry.coordination_facts == self.facts
            && self.publication.is_current()
            && self.database.is_current()
            && self.catalog_source.is_current()
    }
}

/// 每个最终检查点都用新read_model调用;旧快照不能跨正文/提交键复用。
pub fn execution_capabilities_available(
    requirements: &ExecutionCapabilityRequirements,
    instance: &AgentInstanceKey,
    read: &crate::coordination::read_model::CoordinationReadModel,
    project_enrolled: bool,
    now: DateTime<Utc>,
) -> bool {
    use crate::coordination::work::ActionScope;
    if !project_enrolled
        || requirements.action_scope.is_empty()
        || requirements.action_scope.len() > 32
        || requirements.required_capabilities.len() > 32
    {
        return false;
    }
    let matches: Vec<_> = read
        .instances
        .iter()
        .filter(|projection| projection.instance.as_ref() == Some(instance))
        .collect();
    if matches.len() != 1 {
        return false;
    }
    let projection = matches[0];
    if projection.project_id.as_deref() != Some(requirements.project_id.as_str())
        || projection.presence != Presence::Alive
        || projection.facts_stale
        || projection
            .actual_model
            .as_ref()
            .is_none_or(|fact| fact.is_stale(now))
        || projection
            .actual_permission
            .as_ref()
            .is_none_or(|fact| fact.is_stale(now))
    {
        return false;
    }
    let permission = &projection.actual_permission.as_ref().unwrap().value;
    if requirements.action_scope.iter().any(|action| match action {
        ActionScope::Edit | ActionScope::Configure => {
            !crate::coordination::capabilities::permission_supports_write(
                &instance.agent_id,
                permission,
            )
        }
        ActionScope::Read | ActionScope::Dispatch => false,
    }) {
        return false;
    }
    let Some(capabilities) = read.effective_capabilities(&projection.tab_id, now) else {
        return false;
    };
    requirements.required_capabilities.iter().all(|required| {
        capabilities.capabilities.iter().any(|capability| {
            capability.availability == CapabilityAvailability::Available
                && !capability.requires_confirmation
                && (capability.definition.name == *required
                    || capability.definition.definition_id == *required)
        })
    })
}

// 本机与 peer 候选共用动作投影；Read 不因 Plan / read-only 被误禁。
fn scheduling_actions(
    agent_id: &str,
    model: Option<&crate::coordination::model::Fact<String>>,
    permission: Option<&crate::coordination::model::Fact<String>>,
    now: DateTime<Utc>,
) -> Vec<crate::coordination::work::ActionScope> {
    use crate::coordination::work::ActionScope;
    if model.is_none_or(|fact| fact.is_stale(now)) {
        return vec![];
    }
    let Some(permission) = permission.filter(|fact| !fact.is_stale(now)) else {
        return vec![];
    };
    let mut actions = vec![ActionScope::Read, ActionScope::Dispatch];
    if crate::coordination::capabilities::permission_supports_write(agent_id, &permission.value) {
        actions.extend([ActionScope::Edit, ActionScope::Configure]);
    }
    actions
}

/// 不反序列化为 IPC payload;调用方必须在壳层采集真实 coding / grant 状态。
#[derive(Debug, Clone)]
pub struct SchedulingAuthorization {
    pub instance: AgentInstanceKey,
    pub target_alive: bool,
    pub coding_enabled: bool,
    pub tab_grant_valid: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScheduleFailure {
    pub work_item_id: String,
    pub reason_code: String,
}

#[derive(Debug, Clone)]
pub struct ScheduleTickResult {
    pub candidates: Vec<ScheduleCandidate>,
    pub dispatched: Vec<DispatchOutcome>,
    pub failed: Vec<ScheduleFailure>,
}

impl CoordinationEngine {
    pub async fn execution_capability_permit(
        &self,
        requirements: &ExecutionCapabilityRequirements,
        instance: &AgentInstanceKey,
        registry: &AgentStateRegistry,
        now: DateTime<Utc>,
        catalog: ModelCatalogSnapshot,
    ) -> CoordinationResult<ExecutionCapabilityPermit> {
        let denied = || CoordinationError::WorkWriteDenied;
        if !catalog.source.is_current() {
            return Err(denied());
        }
        let publication = self.projects().publication().capture().ok_or_else(denied)?;
        // read_model 必须使用同一份原事实：首尾相同并不足以排除中途 A→B→A。
        // 复制发生在正式 Gate 之前，最终尾部只精确比较原 entry 和 try 票。
        let entries = registry.lock().clone();
        let entry = entries.get(&instance.pane_id).ok_or_else(denied)?.clone();
        if instance.device_id != self.device_id() || !instance.has_required_identity() {
            return Err(denied());
        }
        let frozen_registry = crate::agents::state_registry::new_agent_state_registry();
        *frozen_registry.lock() = entries;
        let (rows, database) = self
            .store()
            .access(move |store| {
                let mut rows = None;
                let receipt = store.with_gate_receipt(|store| {
                    rows = Some((
                        store.list_projects()?,
                        store.list_project_roots()?,
                        store.list_project_access_grants()?,
                        store.list_capability_snapshots()?,
                    ));
                    Ok(())
                })?;
                Ok((
                    rows.ok_or(CoordinationError::CoordinationUnavailable)?,
                    receipt,
                ))
            })
            .await?;
        let (projects, roots, grants, snapshots) = rows;
        let projects = crate::coordination::project::ProjectRegistry::from_snapshot(
            self.device_id().to_owned(),
            self.store().clone(),
            projects,
            roots,
        );
        // 最终许可仍对原cwd做真实FS核验；热Read Model只消费这份权威SQL快照发布的内存映射。
        // 不能借用live缓存，也不能把新cwd未登记误判为永久unknown。
        projects.capture_observed_scope(entry.cwd.as_deref());
        let capabilities =
            crate::coordination::capability_registry::CapabilityRegistry::from_snapshot(
                self.store().clone(),
                projects.clone(),
                grants,
                snapshots,
                catalog.catalog,
            );
        let read = crate::coordination::read_model::project_read_model(
            &frozen_registry,
            &projects,
            &capabilities,
            &[],
            self.device_id(),
            now,
        );
        if !execution_capabilities_available(
            requirements,
            instance,
            &read,
            capabilities
                .grant(&requirements.project_id, &instance.agent_id)
                .is_some(),
            now,
        ) {
            return Err(denied());
        }
        let facts = entry.coordination_facts;
        let expires_at = [
            facts.expected_model.as_ref(),
            facts.actual_model.as_ref(),
            facts.actual_thinking.as_ref(),
            facts.actual_permission.as_ref(),
        ]
        .into_iter()
        .flatten()
        .filter_map(|fact| fact.stale_after)
        .chain(
            read.capability_snapshots
                .iter()
                .filter(|snapshot| {
                    snapshot.project_id == requirements.project_id
                        && snapshot.agent_id == instance.agent_id
                })
                .map(|snapshot| snapshot.stale_after),
        )
        .min();
        let permit = ExecutionCapabilityPermit {
            publication,
            database,
            catalog_source: catalog.source,
            instance: instance.clone(),
            cwd: entry.cwd,
            facts,
            expires_at,
        };
        let entries = registry.lock();
        if !entries
            .get(&instance.pane_id)
            .is_some_and(|entry| permit.matches_entry(entry, now))
        {
            return Err(denied());
        }
        Ok(permit)
    }

    pub async fn execution_payload(
        &self,
        work_item_id: &str,
        expected_revision: u64,
        expected_fingerprint: Option<String>,
    ) -> CoordinationResult<String> {
        let id = work_item_id.to_owned();
        self.store()
            .access(move |store| {
                store.execution_payload(&id, expected_revision, expected_fingerprint.as_deref())
            })
            .await
    }
    pub async fn execution_capability_requirements(
        &self,
        work_item_id: &str,
    ) -> CoordinationResult<ExecutionCapabilityRequirements> {
        let id = work_item_id.to_owned();
        self.store()
            .access(move |store| store.execution_capability_requirements(&id))
            .await
    }

    /// 只读预览/调度候选；实际字节写入必须使用 async 权威 permit。
    pub fn execution_capabilities_current(
        &self,
        requirements: &ExecutionCapabilityRequirements,
        instance: &AgentInstanceKey,
        registry: &AgentStateRegistry,
        now: DateTime<Utc>,
    ) -> bool {
        execution_capabilities_available(
            requirements,
            instance,
            &self.read_model(registry, &[], now),
            self.project_access_grant(&requirements.project_id, &instance.agent_id)
                .is_some(),
            now,
        )
    }

    pub async fn scheduling_snapshot(
        &self,
        registry: &AgentStateRegistry,
        authorizations: Vec<SchedulingAuthorization>,
        policy_version: String,
        now: DateTime<Utc>,
    ) -> CoordinationResult<ScheduleSnapshot> {
        self.sync_observed_registry(registry).await?;
        let owner = self.device_id().to_owned();
        let mut snapshot = self
            .store()
            .access(move |store| store.scheduling_snapshot(&owner, &policy_version))
            .await?;
        let read = self.read_model(registry, &[], now);
        for projection in &read.instances {
            let Some(instance) = &projection.instance else {
                continue;
            };
            if instance.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID {
                continue;
            }
            let Some(project_id) = &projection.project_id else {
                continue;
            };
            let Some(project) = read
                .projects
                .iter()
                .find(|project| project.project_id == *project_id)
            else {
                continue;
            };
            let authorizations: Vec<_> = authorizations
                .iter()
                .filter(|authorization| authorization.instance == *instance)
                .collect();
            let authorization = (authorizations.len() == 1).then(|| authorizations[0]);
            let capabilities = read.effective_capabilities(&projection.tab_id, now);
            let mut available_capabilities = vec![];
            if let Some(capabilities) = capabilities {
                for capability in capabilities.capabilities {
                    if capability.availability == CapabilityAvailability::Available
                        && !capability.requires_confirmation
                    {
                        available_capabilities.push(capability.definition.name);
                        available_capabilities.push(capability.definition.definition_id);
                    }
                }
            }
            available_capabilities.sort();
            available_capabilities.dedup();
            snapshot.instances.push(ScheduleInstance {
                instance: instance.clone(),
                project_id: project_id.clone(),
                execution_root: project.canonical_root.clone(),
                project_enrolled: self
                    .project_access_grant(project_id, &instance.agent_id)
                    .is_some(),
                alive: projection.presence == Presence::Alive
                    && authorization.is_some_and(|authorization| authorization.target_alive),
                facts_fresh: !projection.facts_stale,
                available_capabilities,
                available_actions: scheduling_actions(
                    &instance.agent_id,
                    projection.actual_model.as_ref(),
                    projection.actual_permission.as_ref(),
                    now,
                ),
                coding_enabled: authorization
                    .is_some_and(|authorization| authorization.coding_enabled),
                tab_grant_valid: authorization
                    .is_some_and(|authorization| authorization.tab_grant_valid),
            });
        }
        if self.store().work_revision().await? != snapshot.work_revision {
            return Err(CoordinationError::WorkRevisionConflict);
        }
        Ok(snapshot)
    }

    pub async fn schedule_tick(
        &self,
        registry: &AgentStateRegistry,
        authorizations: Vec<SchedulingAuthorization>,
        policy_version: String,
        now: DateTime<Utc>,
    ) -> CoordinationResult<ScheduleTickResult> {
        // 依赖首次解析完成后再取新快照;Graph和Claim变化始终由最终派发事务复核。
        let owner = self.device_id().to_owned();
        let policy = policy_version.clone();
        self.store()
            .access(move |store| {
                let snapshot = store.scheduling_snapshot(&owner, &policy)?;
                for item in snapshot.works {
                    store.resolve_dependencies(&item.work_item_id, item.revision)?;
                }
                Ok(())
            })
            .await?;
        let snapshot = self
            .scheduling_snapshot(registry, authorizations, policy_version, now)
            .await?;
        let candidates = schedule(&snapshot);
        let mut result = ScheduleTickResult {
            candidates: candidates.clone(),
            dispatched: vec![],
            failed: vec![],
        };
        for candidate in candidates {
            if matches!(&candidate,ScheduleCandidate::Blocked{reason_code,..} if matches!(reason_code.as_str(),"observed_only"|"work_ended"|"waiting_on_evidence_or_person"|"execution_pending"|"execution_unknown"))
            {
                continue; // 这些是既有执行/人工状态，不属于Scheduler持有的排队阻塞。
            }
            let work_item_id = candidate.work_item_id().to_owned();
            let item = snapshot
                .works
                .iter()
                .find(|item| item.work_item_id == work_item_id)
                .ok_or(CoordinationError::UnknownWorkEntity)?;
            let mandate = snapshot
                .mandates
                .iter()
                .find(|mandate| Some(mandate.mandate_id.as_str()) == item.mandate_id.as_deref());
            let blocked = match &candidate {
                ScheduleCandidate::Ready { .. } => None,
                ScheduleCandidate::Blocked { reason_code, .. } => {
                    let node = snapshot
                        .targets
                        .iter()
                        .find(|node| node.work_item_id == work_item_id);
                    let target = node.and_then(|node| node.target.clone()).or_else(|| {
                        if reason_code != "authorization_required" {
                            return None;
                        }
                        let node = node?;
                        let mut targets = snapshot
                            .instances
                            .iter()
                            .filter(|instance| {
                                instance.project_id == node.project_id
                                    && instance.alive
                                    && instance.facts_fresh
                                    && instance.project_enrolled
                                    && instance.supports_actions(&node.action_scope)
                                    && node.required_capabilities.iter().all(|required| {
                                        instance.available_capabilities.contains(required)
                                    })
                            })
                            .collect::<Vec<_>>();
                        targets.sort_by_key(|instance| instance.instance.source_partition());
                        targets.first().map(|instance| instance.instance.clone())
                    });
                    Some((reason_code.clone(), target))
                }
            };
            let command=crate::coordination::work_store::store_scheduler_projection::SchedulerProjectionCommand{owner:snapshot.owner_device_id.clone(),writer_epoch:snapshot.coordinator_epoch,work_item_id:work_item_id.clone(),work_revision:item.revision,mandate_revision:mandate.map(|mandate|mandate.revision),policy_version:snapshot.policy_version.clone(),blocked};
            let projected = match self
                .store()
                .access(move |store| store.project_scheduler_state(command))
                .await
            {
                Ok(projected) => projected,
                Err(error) => {
                    result.failed.push(ScheduleFailure {
                        work_item_id: work_item_id.clone(),
                        reason_code: error.code().into(),
                    });
                    continue;
                }
            };
            let ScheduleCandidate::Ready { target, .. } = candidate else {
                continue;
            };
            let mandate = mandate.ok_or(CoordinationError::UnknownWorkEntity)?;
            match self
                .dispatch_work(
                    &work_item_id,
                    target,
                    projected.revision,
                    mandate.revision,
                    registry,
                )
                .await
            {
                Ok(dispatch) => result.dispatched.push(dispatch),
                Err(error) => result.failed.push(ScheduleFailure {
                    work_item_id,
                    reason_code: error.code().into(),
                }),
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct PermitFixture {
        _directory: tempfile::TempDir,
        engine: CoordinationEngine,
        actor: crate::coordination::work_store::WorkStoreActor,
        registry: AgentStateRegistry,
        instance: AgentInstanceKey,
        requirements: ExecutionCapabilityRequirements,
        now: DateTime<Utc>,
        catalog_epoch: std::sync::Arc<crate::coordination::work_store::gate_epoch::GateEpoch>,
    }

    impl PermitFixture {
        fn catalog_snapshot(&self) -> ModelCatalogSnapshot {
            let guard = self.catalog_epoch.lock_control().unwrap();
            ModelCatalogSnapshot::new(
                self.engine.capabilities().model_catalog(),
                self.catalog_epoch.ticket(&guard).unwrap(),
            )
        }
    }

    async fn permit_fixture() -> PermitFixture {
        use crate::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, record_coordination_facts, seed,
            update_registry_cwd,
        };
        use crate::coordination::capabilities::{ModelCapability, ModelCapabilityCatalog};
        use crate::coordination::model::{Fact, FactConfidence};
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir_all(root.join(".claude/skills/review")).unwrap();
        std::fs::write(
            root.join(".claude/skills/review/SKILL.md"),
            "---\nname: review\ndescription: review\nallowed-tools: Read\n---\nbody",
        )
        .unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        engine.configure_home(directory.path());
        std::fs::create_dir_all(directory.path().join(".kaya")).unwrap();
        let catalog_epoch =
            crate::coordination::work_store::gate_epoch::GateEpoch::for_control_path(
                &directory.path().join(".kaya/model-library.json"),
            )
            .unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let access = engine
            .enroll_project(project, "claude-code", 1, None, false, vec![])
            .await
            .unwrap();
        engine.replace_model_catalog(ModelCapabilityCatalog {
            revision: String::new(),
            models: vec![ModelCapability {
                canonical_id: "provider:model-test".into(),
                aliases: ["model-test".into()].into(),
                tool_use: Some(true),
                image_in: None,
                thinking: None,
            }],
        });
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-a",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane-a", "claude-code", Some("42:100"));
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
            "claude-code",
            InstanceFactSet {
                expected_model: Some(fact("model-test")),
                actual_model: Some(fact("model-test")),
                actual_thinking: Some(fact("high")),
                actual_permission: Some(fact("accept edits")),
                actual_context_pct: None,
                actual_context_detail: None,
            },
        );
        PermitFixture {
            _directory: directory,
            engine,
            actor,
            registry,
            instance: AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "pane-a".into(),
                agent_id: "claude-code".into(),
                generation: "42:100".into(),
                native_session_id: None,
            },
            requirements: ExecutionCapabilityRequirements {
                project_id: access.project.project_id,
                action_scope: vec![crate::coordination::work::ActionScope::Read],
                required_capabilities: vec!["review".into()],
            },
            now,
            catalog_epoch,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kimi_project_metadata_never_falls_back_to_user_automatic_permit() {
        use crate::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, record_verified_runtime_status,
            seed, update_registry_cwd,
        };
        use crate::coordination::capabilities::{
            AuthorizedRoot, AuthorizedRootKind, CapabilitySnapshotState,
        };

        for (metadata, degraded) in [
            ("---\nname: review\ndescription: project\n\n# manual only\ndisableModelInvocation: true\n---\nbody", false),
            ("---\nname: review\ndescription: project\ninvalid metadata\ndisableModelInvocation: true\n---\nbody", true),
            ("---\ndescription: project\ndisableModelInvocation: true\n---\nbody", true),
            ("---\nname: review\ndisableModelInvocation: true\n---\nbody", true),
        ] {
            let mut f = permit_fixture().await;
            f.engine.cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1).await.unwrap();
            f.engine.cutover_complete(1).await.unwrap();
            let project = f.engine.projects().project(&f.requirements.project_id).unwrap();
            let user = f._directory.path().join("kimi-home");
            std::fs::create_dir_all(user.join("skills/review")).unwrap();
            std::fs::write(user.join("skills/review/SKILL.md"),
                "---\nname: review\ndescription: user\n---\nbody").unwrap();
            f.engine.capabilities().set_standard_roots_for_agent("kimi-code", vec![AuthorizedRoot {
                root_id: "kimi-config".into(), path: user, kind: AuthorizedRootKind::Directory,
            }]);
            let access = f.engine.enroll_project(
                project.clone(), "kimi-code", project.revision, None, true, vec![],
            ).await.unwrap();
            f.registry = new_agent_state_registry();
            seed(&f.registry, "pane-a", "kimi-code", AgentRunState::Idle, String::new(), vec![], None);
            reconcile_observed_instance(&f.registry, "pane-a", "kimi-code", Some("42:100"));
            update_registry_cwd(&f.registry, "pane-a", &project.canonical_root);
            record_verified_runtime_status(&f.registry, "pane-a", "kimi-code", Some("42:100".into()),
                crate::pty::interaction_watch::AgentUiStatus {
                    model: Some("model-test".into()), permission: Some("auto".into()), ..Default::default()
                });
            f.instance.agent_id = "kimi-code".into();
            f.engine.execution_capability_permit(
                &f.requirements, &f.instance, &f.registry, Utc::now(), f.catalog_snapshot(),
            ).await.expect("user skill alone is available");

            let path = std::path::Path::new(&project.canonical_root).join(".kimi-code/skills/review");
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("SKILL.md"), metadata).unwrap();
            let refreshed = f.engine.refresh_project_capabilities(
                &project.project_id, "kimi-code", access.project.revision, access.grant.unwrap().revision,
            ).await.unwrap();
            let permit = f.engine.execution_capability_permit(
                &f.requirements, &f.instance, &f.registry, Utc::now(), f.catalog_snapshot(),
            ).await;
            assert!(permit.is_err(), "project metadata must block the user permit: {metadata}");
            assert_eq!(refreshed.snapshot.unwrap().state,
                if degraded { CapabilitySnapshotState::Degraded } else { CapabilitySnapshotState::Ready });
            let policy = f.engine.store().proactivity_policy().await.unwrap().policy_version;
            let snapshot = f.engine.scheduling_snapshot(&f.registry, vec![SchedulingAuthorization {
                instance: f.instance.clone(), target_alive: true, coding_enabled: true,
                tab_grant_valid: true,
            }], policy, Utc::now()).await.unwrap();
            let instance = snapshot.instances.iter().find(|entry| entry.instance == f.instance).unwrap();
            assert!(!instance.available_capabilities.iter().any(|name| name == "review"));
            f.actor.shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn scheduler_skips_read_only_instances_for_writes_and_preserves_read_candidates() {
        use crate::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, record_verified_runtime_status,
            seed, update_registry_cwd,
        };
        use crate::coordination::engine::AcceptWorkInput;
        use crate::coordination::work::{AcceptanceCriterion, ActionScope};
        for (agent, restricted, writable) in [
            ("claude-code", "plan", "accept edits"),
            ("codex", "read-only", "auto"),
        ] {
            for action in [ActionScope::Read, ActionScope::Edit, ActionScope::Configure] {
                let f = permit_fixture().await;
                f.engine
                    .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
                    .await
                    .unwrap();
                f.engine.cutover_complete(1).await.unwrap();
                let project = f
                    .engine
                    .projects()
                    .project(&f.requirements.project_id)
                    .unwrap();
                if agent != "claude-code" {
                    f.engine
                        .enroll_project(
                            project.clone(),
                            agent,
                            project.revision,
                            None,
                            false,
                            vec![],
                        )
                        .await
                        .unwrap();
                }
                let registry = new_agent_state_registry();
                let mut authorizations = vec![];
                for (pane, permission) in [("pane-a", restricted), ("pane-b", writable)] {
                    seed(
                        &registry,
                        pane,
                        agent,
                        AgentRunState::Idle,
                        String::new(),
                        vec![],
                        None,
                    );
                    reconcile_observed_instance(&registry, pane, agent, Some("42:100"));
                    update_registry_cwd(&registry, pane, &project.canonical_root);
                    record_verified_runtime_status(
                        &registry,
                        pane,
                        agent,
                        Some("42:100".into()),
                        crate::pty::interaction_watch::AgentUiStatus {
                            model: Some("model-test".into()),
                            permission: Some(permission.into()),
                            ..Default::default()
                        },
                    );
                    authorizations.push(SchedulingAuthorization {
                        instance: AgentInstanceKey {
                            device_id: "device-a".into(),
                            pane_id: pane.into(),
                            agent_id: agent.into(),
                            generation: "42:100".into(),
                            native_session_id: None,
                        },
                        target_alive: true,
                        coding_enabled: true,
                        tab_grant_valid: true,
                    });
                }
                let policy = f
                    .engine
                    .store()
                    .proactivity_policy()
                    .await
                    .unwrap()
                    .policy_version;
                let (_, item) = f
                    .engine
                    .accept_work(AcceptWorkInput {
                        project_id: project.project_id,
                        goal_summary: "核验调度候选动作权限".into(),
                        acceptance_criteria: vec![AcceptanceCriterion::new(
                            "report",
                            "报告核验结果",
                        )
                        .unwrap()],
                        inputs: vec![],
                        declared_write_scope: vec!["src".into()],
                        required_resources: vec![],
                        action_scope: vec![action, ActionScope::Dispatch],
                        resource_scope: vec![],
                        policy_version: policy.clone(),
                        expected_writer_epoch: 1,
                    })
                    .await
                    .unwrap();
                let snapshot = f
                    .engine
                    .scheduling_snapshot(&registry, authorizations, policy, Utc::now())
                    .await
                    .unwrap();
                let candidates = schedule(&snapshot);
                let expected_pane = if action == ActionScope::Read {
                    "pane-a"
                } else {
                    "pane-b"
                };
                assert!(candidates.iter().any(|candidate| matches!(candidate, ScheduleCandidate::Ready { work_item_id, target, .. } if work_item_id == &item.work_item_id && target.pane_id == expected_pane)), "{agent}/{action:?}: {candidates:?}");
                f.actor.shutdown().await.unwrap();
            }
        }
    }

    async fn second_engine(
        f: &PermitFixture,
    ) -> (
        CoordinationEngine,
        crate::coordination::work_store::WorkStoreActor,
    ) {
        let (engine, actor) =
            CoordinationEngine::spawn(f._directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        engine.configure_home(f._directory.path());
        engine.projects().recover().await.unwrap();
        engine.capabilities().recover().await.unwrap();
        (engine, actor)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn authoritative_permit_rejects_another_engine_refresh_or_scan_failure() {
        for failure in [false, true] {
            let f = permit_fixture().await;
            let (other, actor) = second_engine(&f).await;
            let permit = f
                .engine
                .execution_capability_permit(
                    &f.requirements,
                    &f.instance,
                    &f.registry,
                    f.now,
                    f.catalog_snapshot(),
                )
                .await
                .unwrap();
            let project = other
                .projects()
                .project(&f.requirements.project_id)
                .unwrap();
            let grant = other
                .project_access_grant(&project.project_id, "claude-code")
                .unwrap();
            if failure {
                other
                    .store()
                    .record_capability_scan_failure(
                        project.project_id.clone(),
                        "claude-code".into(),
                        project.revision,
                        grant.revision,
                        vec![],
                    )
                    .await
                    .unwrap();
            } else {
                std::fs::write(std::path::Path::new(&project.canonical_root).join(".claude/skills/review/SKILL.md"), "---\nname: review\ndescription: review\ndisable-model-invocation: true\nallowed-tools: Read\n---\nbody").unwrap();
                other
                    .refresh_project_capabilities(
                        &project.project_id,
                        "claude-code",
                        project.revision,
                        grant.revision,
                    )
                    .await
                    .unwrap();
            }
            assert!(
                f.engine
                    .capabilities()
                    .snapshot(&project.project_id, "claude-code")
                    .unwrap()
                    .is_current(f.now),
                "第一Engine仍保留旧Ready缓存"
            );
            assert!(
                f.engine.execution_capabilities_current(
                    &f.requirements,
                    &f.instance,
                    &f.registry,
                    f.now
                ),
                "旧预览确实仍认为可用"
            );
            assert!(!permit.matches_entry(&f.registry.lock()["pane-a"], f.now));
            assert!(f
                .engine
                .execution_capability_permit(
                    &f.requirements,
                    &f.instance,
                    &f.registry,
                    f.now,
                    f.catalog_snapshot()
                )
                .await
                .is_err());
            actor.shutdown().await.unwrap();
            f.actor.shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn authoritative_permit_uses_all_projects_for_longest_root_ownership() {
        let f = permit_fixture().await;
        let (other, actor) = second_engine(&f).await;
        let parent = other
            .projects()
            .project(&f.requirements.project_id)
            .unwrap();
        let nested = std::path::Path::new(&parent.canonical_root).join("nested");
        std::fs::create_dir(&nested).unwrap();
        crate::agents::state_registry::update_registry_cwd(
            &f.registry,
            "pane-a",
            nested.to_str().unwrap(),
        );
        // 模拟正常watcher发布当前路径身份；后续验证故意保留陈旧live项目元数据。
        f.engine.projects().capture_observed_scope(nested.to_str());
        let permit = f
            .engine
            .execution_capability_permit(
                &f.requirements,
                &f.instance,
                &f.registry,
                f.now,
                f.catalog_snapshot(),
            )
            .await
            .unwrap();
        let project = other.ensure_project(&nested).await.unwrap();
        other
            .enroll_project(project, "claude-code", 1, None, false, vec![])
            .await
            .unwrap();
        assert!(f.engine.execution_capabilities_current(
            &f.requirements,
            &f.instance,
            &f.registry,
            f.now
        ));
        assert!(!permit.matches_entry(&f.registry.lock()["pane-a"], f.now));
        assert!(f
            .engine
            .execution_capability_permit(
                &f.requirements,
                &f.instance,
                &f.registry,
                f.now,
                f.catalog_snapshot()
            )
            .await
            .is_err());
        actor.shutdown().await.unwrap();
        f.actor.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queued_prepare_cannot_pair_old_ready_cache_with_a_later_database_epoch() {
        let f = permit_fixture().await;
        let (other, actor) = second_engine(&f).await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let store = f.engine.store().clone();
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
        let mut prepare = Box::pin(f.engine.execution_capability_permit(
            &f.requirements,
            &f.instance,
            &f.registry,
            f.now,
            f.catalog_snapshot(),
        ));
        let pending = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(prepare.as_mut(), cx))
        })
        .await;
        assert!(pending.is_pending());
        let project = other
            .projects()
            .project(&f.requirements.project_id)
            .unwrap();
        let grant = other
            .project_access_grant(&project.project_id, "claude-code")
            .unwrap();
        other
            .store()
            .record_capability_scan_failure(
                project.project_id,
                "claude-code".into(),
                project.revision,
                grant.revision,
                vec![],
            )
            .await
            .unwrap();
        release_tx.send(()).unwrap();
        blocking.await.unwrap().unwrap();
        assert!(prepare.await.is_err());
        assert!(f.engine.execution_capabilities_current(
            &f.requirements,
            &f.instance,
            &f.registry,
            f.now
        ));
        actor.shutdown().await.unwrap();
        f.actor.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shared_catalog_ticket_and_authoritative_catalog_are_independent_of_preview_cache() {
        let f = permit_fixture().await;
        let snapshot = f.catalog_snapshot();
        let permit = f
            .engine
            .execution_capability_permit(
                &f.requirements,
                &f.instance,
                &f.registry,
                f.now,
                snapshot.clone(),
            )
            .await
            .unwrap();
        let guard = f.catalog_epoch.lock_control().unwrap();
        f.catalog_epoch.bump();
        let mut unsupported = f.engine.capabilities().model_catalog();
        unsupported.models[0].tool_use = Some(false);
        let latest =
            ModelCatalogSnapshot::new(unsupported, f.catalog_epoch.ticket(&guard).unwrap());
        drop(guard);
        assert!(!permit.matches_entry(&f.registry.lock()["pane-a"], f.now));
        assert!(f
            .engine
            .execution_capability_permit(&f.requirements, &f.instance, &f.registry, f.now, snapshot)
            .await
            .is_err());
        assert!(f
            .engine
            .execution_capability_permit(&f.requirements, &f.instance, &f.registry, f.now, latest)
            .await
            .is_err());
        assert!(f.engine.execution_capabilities_current(
            &f.requirements,
            &f.instance,
            &f.registry,
            f.now
        ));
        f.actor.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capability_permit_rejects_pure_catalog_revocation_and_aba() {
        let f = permit_fixture().await;
        let permit = f
            .engine
            .execution_capability_permit(
                &f.requirements,
                &f.instance,
                &f.registry,
                f.now,
                f.catalog_snapshot(),
            )
            .await
            .unwrap();
        assert!(permit.matches_entry(&f.registry.lock()["pane-a"], f.now));
        let supported = f.engine.capabilities().model_catalog();
        let mut unsupported = supported.clone();
        unsupported.models[0].tool_use = Some(false);
        f.engine.replace_model_catalog(unsupported);
        assert!(!permit.matches_entry(&f.registry.lock()["pane-a"], f.now));
        assert!(f
            .engine
            .execution_capability_permit(
                &f.requirements,
                &f.instance,
                &f.registry,
                f.now,
                f.catalog_snapshot()
            )
            .await
            .is_err());
        f.engine.replace_model_catalog(supported);
        assert!(!permit.matches_entry(&f.registry.lock()["pane-a"], f.now));
        assert!(f
            .engine
            .execution_capability_permit(
                &f.requirements,
                &f.instance,
                &f.registry,
                f.now,
                f.catalog_snapshot()
            )
            .await
            .is_ok());
        f.actor.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capability_permit_binds_complete_facts_cwd_and_identity_but_allows_own_busy() {
        let f = permit_fixture().await;
        let permit = f
            .engine
            .execution_capability_permit(
                &f.requirements,
                &f.instance,
                &f.registry,
                f.now,
                f.catalog_snapshot(),
            )
            .await
            .unwrap();
        let original = f.registry.lock()["pane-a"].clone();
        let mut changed = original.clone();
        changed
            .coordination_facts
            .actual_thinking
            .as_mut()
            .unwrap()
            .source = "different_verified_source".into();
        assert!(!permit.matches_entry(&changed, f.now));
        changed = original.clone();
        changed.cwd = None;
        assert!(!permit.matches_entry(&changed, f.now));
        changed = original.clone();
        changed.observed_instance_generation = Some("43:100".into());
        assert!(!permit.matches_entry(&changed, f.now));
        changed = original.clone();
        changed.observed_instance_checked = false;
        assert!(!permit.matches_entry(&changed, f.now));
        changed = original.clone();
        changed.state = AgentRunState::Busy;
        assert!(permit.matches_entry(&changed, f.now));
        changed.state = AgentRunState::Exited;
        assert!(!permit.matches_entry(&changed, f.now));
        f.actor.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capability_permit_expires_at_the_earliest_fact_or_snapshot_deadline() {
        let f = permit_fixture().await;
        let original = f.registry.lock()["pane-a"].coordination_facts.clone();
        let snapshot_deadline = f
            .engine
            .capabilities()
            .snapshot(&f.requirements.project_id, "claude-code")
            .unwrap()
            .stale_after;
        let permit = f
            .engine
            .execution_capability_permit(
                &f.requirements,
                &f.instance,
                &f.registry,
                f.now,
                f.catalog_snapshot(),
            )
            .await
            .unwrap();
        assert!(!permit.matches_entry(&f.registry.lock()["pane-a"], snapshot_deadline));
        for field in 0..4 {
            let deadline = f.now + chrono::Duration::seconds(1);
            let mut facts = original.clone();
            let fact = match field {
                0 => &mut facts.expected_model,
                1 => &mut facts.actual_model,
                2 => &mut facts.actual_thinking,
                _ => &mut facts.actual_permission,
            };
            fact.as_mut().unwrap().stale_after = Some(deadline);
            f.registry
                .lock()
                .get_mut("pane-a")
                .unwrap()
                .coordination_facts = facts;
            let permit = f
                .engine
                .execution_capability_permit(
                    &f.requirements,
                    &f.instance,
                    &f.registry,
                    f.now,
                    f.catalog_snapshot(),
                )
                .await
                .unwrap();
            assert!(permit.matches_entry(
                &f.registry.lock()["pane-a"],
                deadline - chrono::Duration::nanoseconds(1)
            ));
            assert!(!permit.matches_entry(&f.registry.lock()["pane-a"], deadline));
        }
        f.actor.shutdown().await.unwrap();
    }

    #[test]
    fn final_capability_check_rejects_changed_permission_stale_model_and_revoked_project() {
        use crate::coordination::model::{Activity, Fact, FactConfidence, TaskHealth};
        use crate::coordination::read_model::{CoordinationReadModel, InstanceProjection};
        let now = Utc::now();
        let instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-a".into(),
            agent_id: "claude-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        let fact = |value: &str| Fact {
            value: value.to_owned(),
            source: "verified_screen".into(),
            observed_at: now,
            generation: Some(instance.generation.clone()),
            confidence: FactConfidence::Verified,
            stale_after: Some(now + chrono::Duration::seconds(30)),
        };
        let mut read = CoordinationReadModel {
            revision: 1,
            projects: vec![],
            capability_snapshots: vec![],
            model_catalog: Default::default(),
            relations: vec![],
            instances: vec![InstanceProjection {
                native_observation: None,
                state_projection: None,
                instance: Some(instance.clone()),
                tab_id: "pane-a".into(),
                agent_id: "claude-code".into(),
                presence: Presence::Alive,
                activity: Activity::Idle,
                task_health: TaskHealth::Unknown,
                project_id: Some("project-a".into()),
                current_task: None,
                pending_count: 0,
                declared_model: None,
                expected_model: None,
                actual_model: Some(fact("model-a")),
                declared_thinking: None,
                actual_thinking: None,
                declared_permission: None,
                actual_permission: Some(fact("accept edits")),
                config_drift: vec![],
                facts_stale: false,
            }],
        };
        let requirements = ExecutionCapabilityRequirements {
            project_id: "project-a".into(),
            action_scope: vec![crate::coordination::work::ActionScope::Edit],
            required_capabilities: vec![],
        };
        assert!(execution_capabilities_available(
            &requirements,
            &instance,
            &read,
            true,
            now
        ));
        read.instances[0].actual_permission = Some(fact("plan"));
        assert!(!execution_capabilities_available(
            &requirements,
            &instance,
            &read,
            true,
            now
        ));
        read.instances[0].actual_permission = Some(fact("accept edits"));
        read.instances[0].actual_model.as_mut().unwrap().stale_after = Some(now);
        assert!(!execution_capabilities_available(
            &requirements,
            &instance,
            &read,
            true,
            now
        ));
        read.instances[0].actual_model = Some(fact("model-a"));
        assert!(!execution_capabilities_available(
            &requirements,
            &instance,
            &read,
            false,
            now
        ));
        read.instances[0].instance.as_mut().unwrap().generation = "43:2".into();
        assert!(!execution_capabilities_available(
            &requirements,
            &instance,
            &read,
            true,
            now
        ));
    }

    #[tokio::test]
    async fn scheduler_authorization_block_becomes_human_then_rechecks_after_grant() {
        use crate::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, record_verified_runtime_status,
            seed, update_registry_cwd, AgentRunState,
        };
        use crate::coordination::engine::AcceptWorkInput;
        use crate::coordination::work::{AcceptanceCriterion, ActionScope, Attention, WaitingOn};
        let directory = tempfile::Builder::new().prefix("sched-").tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        engine
            .enroll_project(
                project.clone(),
                "claude-code",
                project.revision,
                None,
                false,
                vec![],
            )
            .await
            .unwrap();
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-a",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane-a", "claude-code", Some("42:100"));
        update_registry_cwd(&registry, "pane-a", root.to_str().unwrap());
        record_verified_runtime_status(
            &registry,
            "pane-a",
            "claude-code",
            Some("42:100".into()),
            crate::pty::interaction_watch::AgentUiStatus {
                model: Some("model-test".into()),
                permission: Some("manual".into()),
                ..Default::default()
            },
        );
        let policy = engine
            .store()
            .proactivity_policy()
            .await
            .unwrap()
            .policy_version;
        let (_, item) = engine
            .accept_work(AcceptWorkInput {
                project_id: project.project_id,
                goal_summary: "读取项目状态".into(),
                acceptance_criteria: vec![
                    AcceptanceCriterion::new("report", "报告检查结果").unwrap()
                ],
                inputs: vec![],
                declared_write_scope: vec![],
                required_resources: vec![],
                action_scope: vec![ActionScope::Read, ActionScope::Dispatch],
                resource_scope: vec![],
                policy_version: policy.clone(),
                expected_writer_epoch: 1,
            })
            .await
            .unwrap();
        let target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-a".into(),
            agent_id: "claude-code".into(),
            generation: "42:100".into(),
            native_session_id: None,
        };
        let authorization = |granted| {
            vec![SchedulingAuthorization {
                instance: target.clone(),
                target_alive: true,
                coding_enabled: true,
                tab_grant_valid: granted,
            }]
        };
        let mut stale = authorization(true);
        stale[0].target_alive = false;
        engine
            .schedule_tick(&registry, stale, policy.clone(), Utc::now())
            .await
            .unwrap();
        let stale = engine.work_view(&item.work_item_id).await.unwrap().unwrap();
        assert_eq!(stale.waiting_on, WaitingOn::Worker);
        assert_eq!(
            stale.scheduler_block.unwrap().reason_code,
            "instance_stale",
            "native identity failure is not a missing user grant"
        );
        let blocked = engine
            .schedule_tick(&registry, authorization(false), policy.clone(), Utc::now())
            .await
            .unwrap();
        assert!(blocked.dispatched.is_empty());
        let waiting = engine.work_item(&item.work_item_id).await.unwrap().unwrap();
        assert_eq!(waiting.waiting_on, WaitingOn::Person);
        assert_eq!(waiting.attention, Some(Attention::Review));
        let visible = engine
            .work_view(&item.work_item_id)
            .await
            .unwrap()
            .unwrap()
            .scheduler_block
            .unwrap();
        assert_eq!(visible.reason_code, "authorization_required");
        assert_eq!(visible.target.as_ref(), Some(&target));
        let revision = waiting.revision;
        engine
            .schedule_tick(&registry, authorization(false), policy.clone(), Utc::now())
            .await
            .unwrap();
        assert_eq!(
            engine
                .work_item(&item.work_item_id)
                .await
                .unwrap()
                .unwrap()
                .revision,
            revision,
            "same blocker must not churn revision"
        );
        // 登记证据不改变Scheduler等待的来源；新的revision仍须可重评估授权。
        let current = engine.work_item(&item.work_item_id).await.unwrap().unwrap();
        engine
            .store()
            .register_manual_evidence(
                "device-a".into(),
                item.work_item_id.clone(),
                current.revision,
                "已核验所需上下文".into(),
            )
            .await
            .unwrap();
        let current = engine.work_item(&item.work_item_id).await.unwrap().unwrap();
        assert!(engine
            .work_view(&item.work_item_id)
            .await
            .unwrap()
            .unwrap()
            .scheduler_block
            .is_some());
        engine
            .register_artifact(
                crate::coordination::engine::ArtifactRegisterInput {
                    work_item_id: item.work_item_id.clone(),
                    kind: crate::coordination::work::ArtifactKind::TestReport,
                    logical_name: Some("checked-context".into()),
                    content_hash: Some("a".repeat(64)),
                    source_assignment: None,
                },
                current.revision,
            )
            .await
            .unwrap();
        assert!(engine
            .work_view(&item.work_item_id)
            .await
            .unwrap()
            .unwrap()
            .scheduler_block
            .is_some());
        let ready = engine
            .schedule_tick(&registry, authorization(true), policy, Utc::now())
            .await
            .unwrap();
        assert_eq!(
            ready.dispatched.len(),
            1,
            "a scheduler-owned human wait must be reconsidered on grant change"
        );
        assert_eq!(
            engine
                .work_item(&item.work_item_id)
                .await
                .unwrap()
                .unwrap()
                .waiting_on,
            WaitingOn::Delivery
        );
        assert!(engine
            .work_view(&item.work_item_id)
            .await
            .unwrap()
            .unwrap()
            .scheduler_block
            .is_none());
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn schedule_tick_under_legacy_never_creates_execution() {
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        let registry = crate::agents::state_registry::new_agent_state_registry();
        assert!(engine
            .schedule_tick(&registry, vec![], "policy-a".into(), Utc::now())
            .await
            .is_err());
        assert!(engine
            .store()
            .list_execution_effects(None)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            engine.scheduling_authority().await.unwrap().authority,
            crate::coordination::model::SchedulingAuthority::Legacy
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn scheduling_snapshot_and_empty_tick_are_real_actor_paths() {
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        let registry = crate::agents::state_registry::new_agent_state_registry();
        let tick = engine
            .schedule_tick(&registry, vec![], "policy-a".into(), Utc::now())
            .await
            .unwrap();
        assert!(tick.candidates.is_empty());
        assert!(tick.dispatched.is_empty());
        assert!(tick.failed.is_empty());
        actor.shutdown().await.unwrap();
    }

    /// 统一只读投影的执行边界 tripwire（阶段 2 收尾）：安装 / 更换对抗性
    /// `AgentStateProjection`（原生 Running + 屏幕 IdleCandidate 冲突、
    /// Result + 活动对话框 pending 冲突、全字段 Degraded、兼容性 Conflict）
    /// 不得改变能力许可结果、调度候选或 WorkItem / Mandate / Assignment /
    /// Reservation 记录；read model 的 activity / task_health / capability
    /// 字段保持原值。conflict 只能被只读展示或保守否决，永远签不出 permit；
    /// scheduler 输入结构不含 `state_projection`，候选逐字不变即行为证明。
    #[tokio::test(flavor = "current_thread")]
    async fn state_projection_changes_cannot_alter_permit_scheduler_or_execution_records() {
        use crate::agents::state_projection::{
            ActivityProjection, AgentProjectionIdentity, AgentStateProjection,
            BackgroundProjection, ChannelHealth, CompatibilityProjection, EvidenceHealth,
            FieldFact, PendingProjection, PendingSlotProjection, ProjectedActivity, ProjectedTurn,
            RuntimeProjection, ScreenActivity,
        };
        use crate::coordination::engine::AcceptWorkInput;
        use crate::coordination::work::{AcceptanceCriterion, ActionScope};

        fn slot(
            state: crate::agents::observation::PendingState,
            conflict_health: EvidenceHealth,
        ) -> PendingSlotProjection {
            PendingSlotProjection {
                count: 1,
                state,
                health: conflict_health,
                observed_at_ms: Some(1_700_000_000_000),
            }
        }

        /// 最大化「试图影响执行」的对抗形状：Running vs IdleCandidate、
        /// ConfirmedPending 与 Resolved 并存、runtime 全 Conflict。
        fn adverse_projection(instance: &AgentInstanceKey) -> AgentStateProjection {
            AgentStateProjection {
                identity: AgentProjectionIdentity {
                    agent_id: instance.agent_id.clone(),
                    pane_id: instance.pane_id.clone(),
                    generation: Some(instance.generation.clone()),
                    writer_epoch: Some("adverse-writer-registration".into()),
                },
                activity: ActivityProjection {
                    effective_value: ProjectedActivity::Running,
                    native_activity: Some(crate::agents::observation::NativeActivity::Running),
                    screen_activity: ScreenActivity::IdleCandidate,
                    source: Some(crate::agents::state_projection::ProjectionSource::NativeHook),
                    confidence: Some(
                        crate::agents::state_projection::ProjectionConfidence::Observed,
                    ),
                    observed_at_ms: Some(1_700_000_000_000),
                    health: EvidenceHealth::Degraded,
                    conflict: true,
                },
                turn: ProjectedTurn::Running,
                pending: PendingProjection {
                    permission: slot(
                        crate::agents::observation::PendingState::ConfirmedPending,
                        EvidenceHealth::Degraded,
                    ),
                    input: slot(
                        crate::agents::observation::PendingState::Resolved,
                        EvidenceHealth::Degraded,
                    ),
                    conflict: true,
                },
                background: BackgroundProjection {
                    known_count: 128,
                    completeness: crate::agents::observation::BackgroundCompleteness::Partial,
                    health: EvidenceHealth::Degraded,
                    observed_at_ms: Some(1_700_000_000_000),
                },
                runtime: RuntimeProjection {
                    model: FieldFact::conflict(),
                    thinking: FieldFact::conflict(),
                    permission: FieldFact::conflict(),
                    context: FieldFact::conflict(),
                },
                compatibility: Some(CompatibilityProjection {
                    state: crate::agents::observation::BindingCompatibility::Conflict,
                    compatibility_epoch: "9".into(),
                    capabilities: Default::default(),
                }),
                channel_health: ChannelHealth {
                    screen: EvidenceHealth::Degraded,
                    native_hook: EvidenceHealth::Degraded,
                },
                pattern_health: Vec::new(),
            }
        }

        fn healthy_projection(instance: &AgentInstanceKey) -> AgentStateProjection {
            let mut projection = adverse_projection(instance);
            projection.activity = ActivityProjection {
                effective_value: ProjectedActivity::IdleCandidate,
                native_activity: None,
                screen_activity: ScreenActivity::IdleCandidate,
                source: None,
                confidence: None,
                observed_at_ms: None,
                health: EvidenceHealth::Fresh,
                conflict: false,
            };
            projection.turn = ProjectedTurn::Unknown;
            projection.pending = PendingProjection {
                permission: slot(
                    crate::agents::observation::PendingState::Unknown,
                    EvidenceHealth::Unknown,
                ),
                input: slot(
                    crate::agents::observation::PendingState::Unknown,
                    EvidenceHealth::Unknown,
                ),
                conflict: false,
            };
            projection
        }

        let f = permit_fixture().await;
        f.engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        f.engine.cutover_complete(1).await.unwrap();
        let authorizations = vec![SchedulingAuthorization {
            instance: f.instance.clone(),
            target_alive: true,
            coding_enabled: true,
            tab_grant_valid: true,
        }];
        let policy = f
            .engine
            .store()
            .proactivity_policy()
            .await
            .unwrap()
            .policy_version;

        // 真实执行记录：Mandate + WorkItem + Assignment + Reservation。
        let (mandate, item) = f
            .engine
            .accept_work(AcceptWorkInput {
                project_id: f.requirements.project_id.clone(),
                goal_summary: "投影执行边界 tripwire".into(),
                acceptance_criteria: vec![AcceptanceCriterion::new("report", "报告").unwrap()],
                inputs: vec![],
                declared_write_scope: vec![],
                required_resources: vec![],
                action_scope: vec![ActionScope::Read, ActionScope::Dispatch],
                resource_scope: vec![],
                policy_version: policy.clone(),
                expected_writer_epoch: 1,
            })
            .await
            .unwrap();
        f.engine
            .dispatch_work(
                &item.work_item_id,
                f.instance.clone(),
                item.revision,
                mandate.revision,
                &f.registry,
            )
            .await
            .expect("dispatch 建立 Assignment 与 Reservation");

        // 基线：能力许可、调度候选、整份执行记录与 read model 执行字段。
        let snapshot_base = f
            .engine
            .scheduling_snapshot(&f.registry, authorizations.clone(), policy.clone(), f.now)
            .await
            .unwrap();
        let candidates_base = schedule(&snapshot_base);
        let execution_records_base = format!("{snapshot_base:?}");
        let read_base = f.engine.read_model(&f.registry, &[], f.now);
        let entry_base = read_base
            .instances
            .iter()
            .find(|entry| entry.tab_id == "pane-a")
            .unwrap()
            .clone();
        let capabilities_base = format!("{:?}", read_base.effective_capabilities("pane-a", f.now));
        let permit_base = f
            .engine
            .execution_capability_permit(
                &f.requirements,
                &f.instance,
                &f.registry,
                f.now,
                f.catalog_snapshot(),
            )
            .await;
        assert!(
            permit_base.is_ok(),
            "夹具实例在基线必须可签许可: {permit_base:?}"
        );

        // 安装对抗性投影：内容确实到达只读出口，且执行字段在对抗形状下逐字不变。
        f.engine
            .set_state_projection_observer(std::sync::Arc::new(|instance| {
                Some(adverse_projection(instance))
            }));
        let read_after = f.engine.read_model(&f.registry, &[], f.now);
        let entry_after = read_after
            .instances
            .iter()
            .find(|entry| entry.tab_id == "pane-a")
            .unwrap();
        let adverse_projection_ref = entry_after
            .state_projection
            .as_ref()
            .expect("对抗投影必须按精确实例身份附加");
        assert!(
            adverse_projection_ref.activity.conflict,
            "对抗形状的 conflict 标记必须原样送达（防恒真断言）"
        );

        // read model 执行字段逐字不变：投影只落在只读 `state_projection`。
        assert_eq!(entry_after.presence, entry_base.presence);
        assert_eq!(entry_after.activity, entry_base.activity);
        assert_eq!(entry_after.task_health, entry_base.task_health);
        assert_eq!(entry_after.facts_stale, entry_base.facts_stale);
        assert_eq!(entry_after.declared_model, entry_base.declared_model);
        assert_eq!(entry_after.actual_model, entry_base.actual_model);
        assert_eq!(entry_after.actual_permission, entry_base.actual_permission);
        assert_eq!(entry_after.config_drift, entry_base.config_drift);
        assert_eq!(
            format!("{:?}", read_after.effective_capabilities("pane-a", f.now)),
            capabilities_base,
            "capability 投影不得因统一状态投影改变"
        );

        // 换成健康投影：只读内容随之变化，执行字段仍不变。
        f.engine
            .set_state_projection_observer(std::sync::Arc::new(|instance| {
                Some(healthy_projection(instance))
            }));
        let read_healthy = f.engine.read_model(&f.registry, &[], f.now);
        let entry_healthy = read_healthy
            .instances
            .iter()
            .find(|entry| entry.tab_id == "pane-a")
            .unwrap();
        assert_eq!(
            entry_healthy
                .state_projection
                .as_ref()
                .expect("健康投影必须附加")
                .activity
                .effective_value,
            ProjectedActivity::IdleCandidate,
            "更换投影后只读内容必须随之变化"
        );
        assert_eq!(entry_healthy.activity, entry_base.activity);
        assert_eq!(entry_healthy.task_health, entry_base.task_health);

        // 对抗性投影签不出新 permit，也撤不掉既有许可。
        f.engine
            .set_state_projection_observer(std::sync::Arc::new(|instance| {
                Some(adverse_projection(instance))
            }));
        let permit_adverse = f
            .engine
            .execution_capability_permit(
                &f.requirements,
                &f.instance,
                &f.registry,
                f.now,
                f.catalog_snapshot(),
            )
            .await;
        assert!(
            permit_adverse.is_ok(),
            "conflict 满负载的投影不得使既有许可失效（只能保守否决，不能反向生效）"
        );
        assert!(permit_adverse
            .unwrap()
            .matches_entry(&f.registry.lock()["pane-a"], f.now));

        // scheduler：候选与整份执行记录（works / mandates / claims / assignments /
        // reservations / acceptances）逐字不变 —— 输入结构没有 state_projection。
        let snapshot_after = f
            .engine
            .scheduling_snapshot(&f.registry, authorizations, policy, f.now)
            .await
            .unwrap();
        assert_eq!(
            format!("{snapshot_after:?}"),
            execution_records_base,
            "统一投影不得改写任何执行记录"
        );
        assert_eq!(
            schedule(&snapshot_after),
            candidates_base,
            "scheduler 候选不得消费 state_projection"
        );
        f.actor.shutdown().await.unwrap();
    }
}
