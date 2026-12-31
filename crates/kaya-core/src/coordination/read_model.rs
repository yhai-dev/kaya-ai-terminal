use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::agents::state_registry::{snapshot, AgentRunState, AgentStateRegistry};
use crate::coordination::capabilities::{
    config_field_drift, effective_capabilities, CapabilitySnapshot, ConfigFieldDrift,
    EffectiveCapabilityInput, EffectiveCapabilitySet, ModelCapabilityCatalog, ProjectEdge,
};
use crate::coordination::capability_registry::CapabilityRegistry;
use crate::coordination::model::{
    Activity, AgentInstanceKey, Fact, FactConfidence, Presence, Project, TaskHealth,
};
use crate::coordination::project::ProjectRegistry;
use crate::llm::tools::task_queue::{QueueItem, QueueItemState};

#[derive(Debug, Clone, Serialize)]
pub struct InstanceProjection {
    pub instance: Option<AgentInstanceKey>,
    pub tab_id: String,
    pub agent_id: String,
    pub presence: Presence,
    pub activity: Activity,
    pub task_health: TaskHealth,
    pub project_id: Option<String>,
    pub current_task: Option<Fact<String>>,
    pub pending_count: u32,
    pub declared_model: Option<Fact<String>>,
    pub expected_model: Option<Fact<String>>,
    pub actual_model: Option<Fact<String>>,
    pub declared_thinking: Option<Fact<String>>,
    pub actual_thinking: Option<Fact<String>>,
    pub declared_permission: Option<Fact<String>>,
    pub actual_permission: Option<Fact<String>>,
    pub config_drift: Vec<ConfigFieldDrift>,
    pub facts_stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_observation: Option<crate::agents::observation::NativeObservation>,
    /// 统一只读投影(Task 6):只读展示出口,scheduler 不得消费;
    /// 纯 `project_read_model` 里恒为 None,由 engine 按精确实例身份附加。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_projection: Option<crate::agents::state_projection::AgentStateProjection>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoordinationReadModel {
    pub revision: u64,
    pub instances: Vec<InstanceProjection>,
    pub projects: Vec<Project>,
    pub capability_snapshots: Vec<CapabilitySnapshot>,
    pub model_catalog: ModelCapabilityCatalog,
    pub relations: Vec<ProjectEdge>,
}

impl CoordinationReadModel {
    pub fn project(&self, project_id: &str) -> Option<Project> {
        self.projects
            .iter()
            .find(|project| project.project_id == project_id)
            .cloned()
    }

    pub fn instances_for_project(&self, project_id: &str) -> Vec<InstanceProjection> {
        self.instances
            .iter()
            .filter(|instance| instance.project_id.as_deref() == Some(project_id))
            .cloned()
            .collect()
    }

    pub fn effective_capabilities(
        &self,
        tab_id: &str,
        now: DateTime<Utc>,
    ) -> Option<EffectiveCapabilitySet> {
        let instance = self
            .instances
            .iter()
            .find(|instance| instance.tab_id == tab_id)?;
        let key = instance.instance.as_ref()?;
        let project_id = instance.project_id.as_ref()?;
        let snapshot = self.capability_snapshots.iter().find(|snapshot| {
            snapshot.project_id == *project_id && snapshot.agent_id == instance.agent_id
        });
        Some(effective_capabilities(EffectiveCapabilityInput {
            instance: key,
            presence: instance.presence,
            activity: instance.activity,
            snapshot,
            actual_model: instance.actual_model.as_ref(),
            actual_permission: instance.actual_permission.as_ref(),
            model_catalog: &self.model_catalog,
            now,
        }))
    }

    pub fn relations_for_project(&self, project_id: &str) -> Vec<ProjectEdge> {
        self.relations
            .iter()
            .filter(|edge| edge.from_project == project_id || edge.to_project == project_id)
            .cloned()
            .collect()
    }
}

pub fn project_read_model(
    registry: &AgentStateRegistry,
    projects: &ProjectRegistry,
    capabilities: &CapabilityRegistry,
    queue: &[QueueItem],
    device_id: &str,
    now: DateTime<Utc>,
) -> CoordinationReadModel {
    let mut snapshots = snapshot(registry);
    snapshots.retain(|(_, entry)| entry.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID);
    let capability_snapshots = capabilities.snapshots();
    let model_catalog = capabilities.model_catalog();
    let mut candidate_counts: HashMap<String, usize> = HashMap::new();
    for (_, entry) in &snapshots {
        if entry.state != AgentRunState::Exited {
            *candidate_counts.entry(entry.agent_id.clone()).or_insert(0) += 1;
        }
    }
    let instances: Vec<InstanceProjection> = snapshots
        .into_iter()
        .map(|(tab_id, entry)| {
            let generation = entry
                .observed_instance_checked
                .then_some(entry.observed_instance_generation.clone())
                .flatten()
                .filter(|generation| !generation.trim().is_empty());
            let instance = generation.as_ref().map(|generation| AgentInstanceKey {
                device_id: device_id.to_owned(),
                pane_id: tab_id.clone(),
                agent_id: entry.agent_id.clone(),
                generation: generation.clone(),
                native_session_id: None,
            });
            let project_id = entry.cwd.as_deref().and_then(|cwd| {
                projects
                    .project_for_observed_root(cwd)
                    .map(|project| project.project_id)
            });
            let candidate_count = if instance.is_some() {
                candidate_counts.get(&entry.agent_id).copied().unwrap_or(0)
            } else {
                0
            };
            let (pending_count, current_task) = if let Some(instance) = instance.as_ref() {
                queue_assignment(
                    queue,
                    instance,
                    candidate_count,
                    entry.state != AgentRunState::Exited,
                    now,
                )
            } else {
                (0, None)
            };
            let (expected_model, expected_stale) = current_fact(
                entry.coordination_facts.expected_model.as_ref(),
                generation.as_deref(),
                now,
            );
            let (actual_model, model_stale) = current_fact(
                entry.coordination_facts.actual_model.as_ref(),
                generation.as_deref(),
                now,
            );
            let (actual_thinking, thinking_stale) = current_fact(
                entry.coordination_facts.actual_thinking.as_ref(),
                generation.as_deref(),
                now,
            );
            let (actual_permission, permission_stale) = current_fact(
                entry.coordination_facts.actual_permission.as_ref(),
                generation.as_deref(),
                now,
            );
            let capability_snapshot = project_id.as_ref().and_then(|project_id| {
                capability_snapshots.iter().find(|snapshot| {
                    snapshot.project_id == *project_id && snapshot.agent_id == entry.agent_id
                })
            });
            let snapshot_current =
                capability_snapshot.is_some_and(|snapshot| snapshot.is_current(now));
            let declared_field = |field: &str| {
                capability_snapshot
                    .filter(|_| snapshot_current)
                    .and_then(|snapshot| snapshot.declared.fields.get(field))
                    .filter(|fact| !fact.is_stale(now))
                    .cloned()
            };
            let declared_model = declared_field("model");
            let declared_thinking = declared_field("thinking");
            let declared_permission = declared_field("permission");
            let config_drift = vec![
                config_field_drift(
                    "model",
                    declared_model.clone(),
                    expected_model.clone(),
                    actual_model.clone(),
                    &model_catalog,
                ),
                config_field_drift(
                    "thinking",
                    declared_thinking.clone(),
                    None,
                    actual_thinking.clone(),
                    &model_catalog,
                ),
                config_field_drift(
                    "permission",
                    declared_permission.clone(),
                    None,
                    actual_permission.clone(),
                    &model_catalog,
                ),
            ];
            let snapshot_stale = capability_snapshot.is_some() && !snapshot_current;
            InstanceProjection {
                native_observation: None,
                state_projection: None,
                instance,
                tab_id,
                agent_id: entry.agent_id,
                presence: match entry.state {
                    AgentRunState::Exited => Presence::Exited,
                    _ => Presence::Alive,
                },
                activity: match entry.state {
                    AgentRunState::Busy => Activity::Busy,
                    AgentRunState::Idle => Activity::Idle,
                    AgentRunState::Waiting => Activity::Waiting,
                    _ => Activity::Unknown,
                },
                task_health: TaskHealth::Unknown,
                project_id,
                current_task,
                pending_count,
                declared_model,
                expected_model,
                actual_model,
                declared_thinking,
                actual_thinking,
                declared_permission,
                actual_permission,
                config_drift,
                facts_stale: expected_stale
                    || model_stale
                    || thinking_stale
                    || permission_stale
                    || snapshot_stale,
            }
        })
        .collect();
    let projects = projects.projects();
    let relations = current_relations(&projects, &capability_snapshots, now);
    let mut hasher = DefaultHasher::new();
    serde_json::to_vec(&(
        &instances,
        &projects,
        &capability_snapshots,
        &model_catalog,
        &relations,
    ))
    .expect("read model serialization is infallible")
    .hash(&mut hasher);
    CoordinationReadModel {
        revision: hasher.finish(),
        instances,
        projects,
        capability_snapshots,
        model_catalog,
        relations,
    }
}

fn current_relations(
    projects: &[Project],
    snapshots: &[CapabilitySnapshot],
    now: DateTime<Utc>,
) -> Vec<ProjectEdge> {
    let project_ids = projects
        .iter()
        .map(|project| project.project_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let mut edges = BTreeMap::new();
    for from in projects {
        for to in projects {
            if from.project_id != to.project_id
                && Path::new(&to.canonical_root).starts_with(&from.canonical_root)
            {
                let edge = ProjectEdge {
                    from_project: from.project_id.clone(),
                    to_project: to.project_id.clone(),
                    kind: crate::coordination::capabilities::ProjectEdgeKind::Contains,
                    source: "canonical_path".into(),
                    confidence: FactConfidence::Inferred,
                };
                edges.insert(
                    (
                        edge.from_project.clone(),
                        edge.to_project.clone(),
                        edge.kind,
                        edge.source.clone(),
                    ),
                    edge,
                );
            }
        }
    }
    for snapshot in snapshots.iter().filter(|snapshot| snapshot.is_current(now)) {
        for edge in &snapshot.edges {
            if !matches!(
                edge.kind,
                crate::coordination::capabilities::ProjectEdgeKind::Contains
                    | crate::coordination::capabilities::ProjectEdgeKind::WorktreeRelated
            ) || !project_ids.contains(edge.from_project.as_str())
                || !project_ids.contains(edge.to_project.as_str())
            {
                continue;
            }
            edges.insert(
                (
                    edge.from_project.clone(),
                    edge.to_project.clone(),
                    edge.kind,
                    edge.source.clone(),
                ),
                edge.clone(),
            );
        }
    }
    edges.into_values().collect()
}

fn current_fact(
    fact: Option<&Fact<String>>,
    generation: Option<&str>,
    now: DateTime<Utc>,
) -> (Option<Fact<String>>, bool) {
    let Some(fact) = fact else {
        return (None, false);
    };
    let invalid = fact.is_stale(now) || fact.generation.as_deref() != generation;
    if invalid || generation.is_none() {
        (None, true)
    } else {
        (Some(fact.clone()), false)
    }
}

fn queue_assignment(
    queue: &[QueueItem],
    instance: &AgentInstanceKey,
    candidate_count: usize,
    is_active: bool,
    now: DateTime<Utc>,
) -> (u32, Option<Fact<String>>) {
    let mut pending_count = 0;
    let mut running: Option<(u32, &QueueItem, bool)> = None;
    for item in queue {
        let exact = item.target_pane_id.as_deref() == Some(instance.pane_id.as_str());
        let inferred = is_active
            && item.target_pane_id.is_none()
            && item.target_agent_id == instance.agent_id
            && candidate_count == 1;
        if !exact && !inferred {
            continue;
        }
        if item.state == QueueItemState::Pending {
            pending_count += 1;
        }
        if item.state == QueueItemState::Running
            && running
                .as_ref()
                .is_none_or(|(sequence, _, _)| item.seq < *sequence)
        {
            running = Some((item.seq, item, inferred));
        }
    }
    let current_task = running.map(|(_, item, inferred)| Fact {
        value: item.title.clone(),
        source: "legacy_queue".into(),
        observed_at: now,
        generation: Some(instance.generation.clone()),
        confidence: if inferred {
            FactConfidence::Inferred
        } else {
            FactConfidence::Declared
        },
        stale_after: None,
    });
    (pending_count, current_task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::state_registry::{apply_payload, new_agent_state_registry};
    use crate::coordination::work_store::WorkStoreActor;
    use crate::pty::status_sink::TuiInteractionPayload;
    use std::time::SystemTime;
    use tempfile::tempdir;

    fn registry_with_two(agent_id: &str) -> AgentStateRegistry {
        let registry = new_agent_state_registry();
        for tab in ["pane-1", "pane-2"] {
            apply_payload(
                &mut registry.lock(),
                &TuiInteractionPayload {
                    kind: "idle",
                    tab_id: tab.into(),
                    agent_id: agent_id.into(),
                    excerpt: "idle".into(),
                    options: vec![],
                    status: None,
                },
                SystemTime::now(),
            );
        }
        registry
    }

    fn queue_item(seq: u32, pane: Option<&str>, state: QueueItemState) -> QueueItem {
        QueueItem {
            id: format!("todo-{seq}"),
            seq,
            title: format!("task-{seq}"),
            brief: String::new(),
            state,
            target_agent_id: "claude".into(),
            target_pane_id: pane.map(str::to_owned),
            target_device_id: None,
            precondition: None,
            fail_reason: None,
            reflection: None,
            fail_cause: None,
        }
    }

    #[tokio::test]
    async fn read_projection_uses_published_roots_without_touching_disconnected_cwd() {
        use crate::agents::state_registry::update_registry_cwd;
        use crate::coordination::model::ProjectEnrollment;
        let directory = tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite")).unwrap();
        let projects = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let capabilities = CapabilityRegistry::new(actor.handle.clone(), projects.clone());
        let mut project = projects.ensure_metadata_only(&root).await.unwrap();
        project.enrollment = ProjectEnrollment::Enrolled;
        projects.apply_project(project.clone(), None);
        let registry = registry_with_two("claude");
        update_registry_cwd(&registry, "pane-1", root.to_str().unwrap());
        let before = project_read_model(
            &registry,
            &projects,
            &capabilities,
            &[],
            "device-a",
            Utc::now(),
        );
        std::fs::rename(&root, directory.path().join("disconnected")).unwrap();
        let disconnected = project_read_model(
            &registry,
            &projects,
            &capabilities,
            &[],
            "device-a",
            Utc::now(),
        );
        assert_eq!(
            disconnected.instances[0].project_id,
            Some(project.project_id.clone())
        );
        assert_eq!(before.revision, disconnected.revision);
        project.enrollment = ProjectEnrollment::MetadataOnly;
        project.revision += 1;
        projects.apply_project(project, None);
        let revoked = project_read_model(
            &registry,
            &projects,
            &capabilities,
            &[],
            "device-a",
            Utc::now(),
        );
        assert_ne!(
            revoked.revision, disconnected.revision,
            "授权版本变化仍须反映在纯内存投影"
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn multi_instance_queue_never_shares_agent_only_tasks() {
        let registry = registry_with_two("claude");
        for tab in ["pane-1", "pane-2"] {
            crate::agents::state_registry::reconcile_observed_instance(
                &registry,
                tab,
                "claude",
                Some("42:1700000000"),
            );
        }
        let directory = tempdir().expect("tempdir");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let projects = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let capabilities = CapabilityRegistry::new(actor.handle.clone(), projects.clone());
        let model = project_read_model(
            &registry,
            &projects,
            &capabilities,
            &[queue_item(1, None, QueueItemState::Running)],
            "device-a",
            Utc::now(),
        );
        assert_eq!(model.instances.len(), 2);
        assert!(model
            .instances
            .iter()
            .all(|instance| instance.current_task.is_none()));
        assert!(model
            .instances
            .iter()
            .all(|instance| instance.task_health == TaskHealth::Unknown));
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn exact_pane_task_and_model_provenance_stay_on_one_instance() {
        let registry = registry_with_two("claude");
        crate::agents::state_registry::reconcile_observed_instance(
            &registry,
            "pane-1",
            "claude",
            Some("42:1700000000"),
        );
        crate::agents::state_registry::reconcile_observed_instance(
            &registry,
            "pane-2",
            "claude",
            Some("43:1700000001"),
        );
        let now = Utc::now();
        registry
            .lock()
            .get_mut("pane-1")
            .unwrap()
            .coordination_facts
            .expected_model = Some(Fact {
            value: "expected-model".into(),
            source: "model_library".into(),
            observed_at: now,
            generation: Some("42:1700000000".into()),
            confidence: FactConfidence::Declared,
            stale_after: None,
        });
        registry
            .lock()
            .get_mut("pane-1")
            .unwrap()
            .coordination_facts
            .actual_model = Some(Fact {
            value: "actual-model".into(),
            source: "verified_runtime".into(),
            observed_at: now,
            generation: Some("42:1700000000".into()),
            confidence: FactConfidence::Verified,
            stale_after: None,
        });
        let directory = tempdir().expect("tempdir");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let projects = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let capabilities = CapabilityRegistry::new(actor.handle.clone(), projects.clone());
        let model = project_read_model(
            &registry,
            &projects,
            &capabilities,
            &[
                queue_item(1, None, QueueItemState::Running),
                queue_item(2, Some("pane-1"), QueueItemState::Running),
            ],
            "device-a",
            now,
        );
        let first = &model.instances[0];
        let second = &model.instances[1];
        assert_eq!(first.current_task.as_ref().unwrap().value, "task-2");
        assert!(second.current_task.is_none());
        assert_eq!(
            first.expected_model.as_ref().unwrap().value,
            "expected-model"
        );
        assert_eq!(first.actual_model.as_ref().unwrap().value, "actual-model");
        assert!(first.declared_model.is_none());
        assert!(second.actual_model.is_none());
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn agent_only_tasks_stay_on_the_single_active_instance() {
        let registry = registry_with_two("claude");
        for tab in ["pane-1", "pane-2"] {
            crate::agents::state_registry::reconcile_observed_instance(
                &registry,
                tab,
                "claude",
                Some("42:1700000000"),
            );
        }
        apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind: "agent_exited",
                tab_id: "pane-2".into(),
                agent_id: "claude".into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            },
            SystemTime::now(),
        );
        let directory = tempdir().expect("tempdir");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let projects = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let capabilities = CapabilityRegistry::new(actor.handle.clone(), projects.clone());
        let model = project_read_model(
            &registry,
            &projects,
            &capabilities,
            &[
                queue_item(1, None, QueueItemState::Running),
                queue_item(2, None, QueueItemState::Pending),
            ],
            "device-a",
            Utc::now(),
        );
        assert_eq!(model.instances[0].pending_count, 1);
        assert!(model.instances[0].current_task.is_some());
        assert_eq!(model.instances[1].pending_count, 0);
        assert!(model.instances[1].current_task.is_none());
        actor.shutdown().await.expect("shutdown");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recovered_logical_cwd_is_unknown_until_a_new_capture_publishes_its_identity() {
        use std::os::unix::fs::symlink;
        let directory = tempdir().expect("tempdir");
        let target = directory.path().join("target");
        let root = target.join("project");
        std::fs::create_dir_all(&root).expect("project root");
        let link = directory.path().join("logical");
        symlink(&target, &link).expect("symlink");
        let observed_root = link.join("project");

        let registry = registry_with_two("claude");
        crate::agents::state_registry::reconcile_observed_instance(
            &registry,
            "pane-1",
            "claude",
            Some("42:1700000000"),
        );
        crate::agents::state_registry::update_registry_cwd(
            &registry,
            "pane-1",
            observed_root.to_string_lossy().as_ref(),
        );
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let projects = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let enrolled = projects
            .ensure_metadata_only(&observed_root)
            .await
            .expect("project");
        assert_ne!(enrolled.canonical_root, observed_root.to_string_lossy());
        let recovered = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        recovered.recover().await.expect("recover");
        let capabilities = CapabilityRegistry::new(actor.handle.clone(), recovered.clone());
        let cold = project_read_model(
            &registry,
            &recovered,
            &capabilities,
            &[],
            "device-a",
            Utc::now(),
        );
        assert!(
            cold.instances[0].project_id.is_none(),
            "冷启动仅恢复元数据，不猜当前cwd身份"
        );
        recovered.capture_observed_scope(observed_root.to_str());
        let model = project_read_model(
            &registry,
            &recovered,
            &capabilities,
            &[],
            "device-a",
            Utc::now(),
        );
        assert_eq!(
            model.instances[0].project_id.as_deref(),
            Some(enrolled.project_id.as_str())
        );
        actor.shutdown().await.expect("shutdown");
    }

    #[test]
    fn stale_snapshot_edges_are_not_current_relations() {
        use crate::coordination::capabilities::{
            CapabilitySnapshot, CapabilitySnapshotState, ProjectEdge, ProjectEdgeKind,
        };
        let now = Utc::now();
        let parent = Project {
            project_id: "prj-parent".into(),
            device_id: "device-a".into(),
            canonical_root: "/work/parent".into(),
            kind: crate::coordination::model::ProjectKind::Directory,
            parent_id: None,
            aliases: vec![],
            enrollment: crate::coordination::model::ProjectEnrollment::Enrolled,
            revision: 2,
        };
        let child = Project {
            project_id: "prj-child".into(),
            device_id: "device-a".into(),
            canonical_root: "/work/parent/child".into(),
            kind: crate::coordination::model::ProjectKind::Package,
            parent_id: Some("prj-parent".into()),
            aliases: vec![],
            enrollment: crate::coordination::model::ProjectEnrollment::MetadataOnly,
            revision: 1,
        };
        let mut snapshot = CapabilitySnapshot {
            project_id: "prj-parent".into(),
            agent_id: "claude-code".into(),
            revision: 1,
            content_hash: "a".repeat(64),
            definitions: vec![],
            declared: Default::default(),
            edges: vec![ProjectEdge {
                from_project: "prj-parent".into(),
                to_project: "prj-child".into(),
                kind: ProjectEdgeKind::Contains,
                source: "package_json_workspace".into(),
                confidence: FactConfidence::Observed,
            }],
            observed_at: now,
            stale_after: now - chrono::Duration::minutes(1),
            last_attempt_at: now,
            state: CapabilitySnapshotState::Ready,
            diagnostics: vec![],
        };
        let projects = vec![parent.clone(), child.clone()];
        let stale = current_relations(&projects, &[snapshot.clone()], now);
        assert!(
            stale.iter().all(|edge| edge.source == "canonical_path"),
            "过期快照的 workspace 边不得当作当前关系"
        );
        snapshot.stale_after = now + chrono::Duration::minutes(15);
        let fresh = current_relations(&projects, &[snapshot], now);
        assert!(fresh
            .iter()
            .any(|edge| edge.source == "package_json_workspace"));
    }

    #[tokio::test]
    async fn declared_config_and_drift_stay_on_the_owning_instance() {
        use crate::coordination::capabilities::{
            CapabilityScanOutcome, CapabilitySnapshot, CapabilitySnapshotState, ProjectAccessGrant,
        };
        let directory = tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir(&root).expect("project");
        let registry = registry_with_two("claude");
        for tab in ["pane-1", "pane-2"] {
            crate::agents::state_registry::reconcile_observed_instance(
                &registry,
                tab,
                "claude",
                Some("42:1700000000"),
            );
            crate::agents::state_registry::update_registry_cwd(
                &registry,
                tab,
                root.to_str().unwrap(),
            );
        }
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let projects = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let project = projects.ensure_metadata_only(&root).await.expect("project");
        actor
            .handle
            .set_project_access(
                project.revision,
                None,
                ProjectAccessGrant {
                    project_id: project.project_id.clone(),
                    agent_id: "claude".into(),
                    include_user_config: false,
                    user_roots: vec![],
                    extra_roots: vec![],
                    granted_at: Utc::now(),
                    revision: 0,
                },
            )
            .await
            .expect("grant");
        let now = Utc::now();
        let mut snapshot = CapabilitySnapshot {
            project_id: project.project_id.clone(),
            agent_id: "claude".into(),
            revision: 0,
            content_hash: "a".repeat(64),
            definitions: vec![],
            declared: Default::default(),
            edges: vec![],
            observed_at: now,
            stale_after: now + chrono::Duration::minutes(15),
            last_attempt_at: now,
            state: CapabilitySnapshotState::Ready,
            diagnostics: vec![],
        };
        snapshot.declared.fields.insert(
            "model".into(),
            Fact {
                value: "declared-model".into(),
                source: "project:.claude/settings.json".into(),
                observed_at: now,
                generation: None,
                confidence: FactConfidence::Declared,
                stale_after: Some(snapshot.stale_after),
            },
        );
        snapshot.refresh_content_hash();
        actor
            .handle
            .replace_capability_snapshot(
                project.revision + 1,
                1,
                CapabilityScanOutcome {
                    snapshot,
                    discovered_projects: vec![],
                    root_kind: None,
                },
            )
            .await
            .expect("snapshot");
        registry
            .lock()
            .get_mut("pane-1")
            .unwrap()
            .coordination_facts
            .actual_model = Some(Fact {
            value: "declared-model".into(),
            source: "verified_runtime".into(),
            observed_at: now,
            generation: Some("42:1700000000".into()),
            confidence: FactConfidence::Verified,
            stale_after: None,
        });
        let capabilities = CapabilityRegistry::new(actor.handle.clone(), projects.clone());
        capabilities.recover().await.expect("recover");
        let model = project_read_model(
            &registry,
            &projects,
            &capabilities,
            &[],
            "device-a",
            Utc::now(),
        );
        let first = model
            .instances
            .iter()
            .find(|instance| instance.tab_id == "pane-1")
            .expect("pane-1");
        let second = model
            .instances
            .iter()
            .find(|instance| instance.tab_id == "pane-2")
            .expect("pane-2");
        assert_eq!(
            first
                .declared_model
                .as_ref()
                .map(|fact| fact.value.as_str()),
            Some("declared-model")
        );
        let drift = first
            .config_drift
            .iter()
            .find(|drift| drift.field == "model")
            .expect("model drift");
        assert_eq!(
            drift.declared_actual,
            crate::coordination::capabilities::ConfigDriftStatus::Match
        );
        assert_eq!(
            drift.declared_expected,
            crate::coordination::capabilities::ConfigDriftStatus::Unknown
        );
        assert!(
            second.declared_model.is_some(),
            "snapshot is per project+agent, shared by instances"
        );
        assert!(
            second.actual_model.is_none(),
            "actual facts stay on their own generation"
        );
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn read_model_attaches_state_projection_readonly_without_changing_execution_fields() {
        let registry = registry_with_two("claude");
        crate::agents::state_registry::reconcile_observed_instance(
            &registry,
            "pane-1",
            "claude",
            Some("42:1700000000"),
        );
        let directory = tempdir().expect("tempdir");
        let (engine, actor) = crate::coordination::engine::CoordinationEngine::spawn(
            directory.path().join("work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        engine.recover().await.expect("recover");
        engine.set_state_projection_observer(std::sync::Arc::new(|instance| {
            (instance.pane_id == "pane-1").then(|| {
                use crate::agents::state_projection::{
                    ActivityProjection, AgentProjectionIdentity, AgentStateProjection,
                    BackgroundProjection, ChannelHealth, EvidenceHealth, FieldFact,
                    PendingProjection, PendingSlotProjection, ProjectedActivity, ProjectedTurn,
                    RuntimeProjection, ScreenActivity,
                };
                AgentStateProjection {
                    identity: AgentProjectionIdentity {
                        agent_id: instance.agent_id.clone(),
                        pane_id: instance.pane_id.clone(),
                        generation: Some(instance.generation.clone()),
                        writer_epoch: Some("must-stay-local-writer".into()),
                    },
                    activity: ActivityProjection {
                        effective_value: ProjectedActivity::Running,
                        native_activity: None,
                        screen_activity: ScreenActivity::Active,
                        source: None,
                        confidence: None,
                        observed_at_ms: None,
                        health: EvidenceHealth::Fresh,
                        conflict: false,
                    },
                    turn: ProjectedTurn::Unknown,
                    pending: PendingProjection {
                        permission: PendingSlotProjection {
                            count: 0,
                            state: crate::agents::observation::PendingState::Unknown,
                            health: EvidenceHealth::Unknown,
                            observed_at_ms: None,
                        },
                        input: PendingSlotProjection {
                            count: 0,
                            state: crate::agents::observation::PendingState::Unknown,
                            health: EvidenceHealth::Unknown,
                            observed_at_ms: None,
                        },
                        conflict: false,
                    },
                    background: BackgroundProjection {
                        known_count: 0,
                        completeness: crate::agents::observation::BackgroundCompleteness::Unknown,
                        health: EvidenceHealth::Unknown,
                        observed_at_ms: None,
                    },
                    runtime: RuntimeProjection {
                        model: FieldFact::unknown(),
                        thinking: FieldFact::unknown(),
                        permission: FieldFact::unknown(),
                        context: FieldFact::unknown(),
                    },
                    compatibility: None,
                    channel_health: ChannelHealth {
                        screen: EvidenceHealth::Fresh,
                        native_hook: EvidenceHealth::Unknown,
                    },
                    pattern_health: Vec::new(),
                }
            })
        }));
        let model = engine.read_model(&registry, &[], Utc::now());
        let first = &model.instances[0];
        // 投影按精确实例身份只读附加;执行依据字段不被改写。
        assert_eq!(first.activity, Activity::Idle);
        assert_eq!(first.task_health, TaskHealth::Unknown);
        let projection = first
            .state_projection
            .as_ref()
            .expect("state_projection 必须按精确身份附加");
        assert_eq!(
            projection.activity.effective_value,
            crate::agents::state_projection::ProjectedActivity::Running
        );
        // 第二 pane 观察器不给事实 → 不附加,也不伪造。
        assert!(model.instances[1].state_projection.is_none());
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn stale_or_generation_mismatched_fact_becomes_unknown() {
        let registry = registry_with_two("claude");
        crate::agents::state_registry::reconcile_observed_instance(
            &registry,
            "pane-1",
            "claude",
            Some("42:1700000000"),
        );
        let now = Utc::now();
        registry
            .lock()
            .get_mut("pane-1")
            .unwrap()
            .coordination_facts
            .actual_model = Some(Fact {
            value: "old-model".into(),
            source: "screen".into(),
            observed_at: now,
            generation: Some("old-generation".into()),
            confidence: FactConfidence::Observed,
            stale_after: Some(now),
        });
        let directory = tempdir().expect("tempdir");
        let actor = WorkStoreActor::spawn(directory.path().join("work.sqlite3")).expect("actor");
        let projects = ProjectRegistry::new("device-a".into(), actor.handle.clone());
        let capabilities = CapabilityRegistry::new(actor.handle.clone(), projects.clone());
        let model = project_read_model(&registry, &projects, &capabilities, &[], "device-a", now);
        assert!(model.instances[0].actual_model.is_none());
        assert!(model.instances[0].facts_stale);
        actor.shutdown().await.expect("shutdown");
    }
}
