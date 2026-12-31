// 本机用户显式接管。unknown 仅记录授权意图，绝不推断结束或重新派发。
use crate::agents::state_registry::AgentStateRegistry;
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::model::{clean_metadata, AgentInstanceKey};
use crate::coordination::work::{
    AcceptanceCriterion, ActionScope, Mandate, MandateStatus, MandateStrength, WorkItem,
};
use crate::coordination::work_store::{CoordinationError, CoordinationResult, WorkStoreHandle};
use chrono::Utc;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdoptWorkInput {
    pub work_item_id: String,
    pub expected_revision: u64,
    pub expected_writer_epoch: u64,
    pub assignment_id: String,
    pub expected_assignment_revision: u64,
    pub expected_claim_revision: Option<u64>,
    pub target: AgentInstanceKey,
    pub goal_summary: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub project_id: String,
    pub action_scope: Vec<ActionScope>,
    pub resource_scope: Vec<String>,
    pub policy_version: String,
}
#[derive(Debug, Clone)]
pub struct AdoptWorkCommand {
    pub owner_device_id: String,
    pub approved_by: String,
    pub input: AdoptWorkInput,
    pub mandate: Mandate,
}

/// 仅供本机用户核对记录，不接收实例、项目或执行授权。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmDeviceReview {
    pub work_item_id: String,
    pub expected_revision: u64,
    pub expected_writer_epoch: u64,
    pub expected_owner_device_id: String,
    pub confirm_device_review: bool,
}

impl CoordinationEngine {
    pub async fn confirm_device_review(
        &self,
        input: ConfirmDeviceReview,
    ) -> CoordinationResult<()> {
        let device = self.device_id().to_owned();
        self.store()
            .access(move |store| store.confirm_device_review(&device, input))
            .await
    }

    pub async fn adopt_work(
        &self,
        mut input: AdoptWorkInput,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<WorkItem> {
        let target = self.execution().reservation_target(registry, &input.target);
        if !target.alive || input.target.device_id != self.device_id() {
            return Err(CoordinationError::InvalidWorkEntity("adoption_target"));
        }
        let entry = crate::agents::state_registry::entry_snapshot(registry, &input.target.pane_id)
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        let cwd = entry.cwd.ok_or(CoordinationError::UnknownProject)?;
        let project = self
            .projects()
            .enrolled_project_for_cwd(std::path::Path::new(&cwd))
            .ok_or(CoordinationError::ProjectNotEnrolled)?;
        if project.project_id != input.project_id {
            return Err(CoordinationError::InvalidWorkEntity("adoption_scope"));
        }
        input.goal_summary = clean_metadata(&input.goal_summary, 512)
            .ok_or(CoordinationError::InvalidWorkEntity("adoption_goal"))?;
        input.acceptance_criteria = input
            .acceptance_criteria
            .iter()
            .map(|criterion| {
                AcceptanceCriterion::new(&criterion.kind, &criterion.summary)
                    .ok_or(CoordinationError::InvalidWorkEntity("adoption_criteria"))
            })
            .collect::<CoordinationResult<Vec<_>>>()?;
        input.resource_scope = input
            .resource_scope
            .iter()
            .map(|value| {
                clean_metadata(value, 256)
                    .ok_or(CoordinationError::InvalidWorkEntity("adoption_scope"))
            })
            .collect::<CoordinationResult<Vec<_>>>()?;
        input.policy_version =
            crate::coordination::model::clean_policy_version(&input.policy_version)
                .ok_or(CoordinationError::InvalidWorkEntity("adoption_policy"))?;
        let mandate = Mandate {
            mandate_id: format!("mnd_{}", uuid::Uuid::new_v4().simple()),
            source_trigger_id: None,
            plan_id: None,
            plan_revision: None,
            approved_plan_hash: None,
            strength: MandateStrength::Explicit,
            project_scope: vec![input.project_id.clone()],
            action_scope: input.action_scope.clone(),
            resource_scope: input.resource_scope.clone(),
            policy_version: input.policy_version.clone(),
            matched_rules: vec![],
            status: MandateStatus::Active,
            revision: 1,
            created_at: Utc::now(),
        };
        self.store()
            .adopt_work(AdoptWorkCommand {
                owner_device_id: self.device_id().to_owned(),
                approved_by: "local_user".into(),
                input,
                mandate,
            })
            .await
    }
}
impl WorkStoreHandle {
    pub async fn adopt_work(&self, command: AdoptWorkCommand) -> CoordinationResult<WorkItem> {
        self.access(move |store| store.adopt_work(command)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::state_registry::{
        apply_payload, new_agent_state_registry, reconcile_observed_instance, update_registry_cwd,
    };
    use crate::coordination::engine::CoordinationObservation;
    use crate::coordination::observed::ObservedBusyFact;
    use crate::pty::status_sink::TuiInteractionPayload;

    async fn nested_fixture() -> (
        tempfile::TempDir,
        CoordinationEngine,
        crate::coordination::work_store::WorkStoreActor,
        AgentStateRegistry,
        crate::coordination::model::Project,
        AgentInstanceKey,
    ) {
        let directory = tempfile::Builder::new()
            .prefix("adopt-")
            .tempdir_in(if cfg!(target_os = "macos") {
                // macOS 默认临时根含高熵目录；只在测试中选择短根，保留 Strict 校验。
                std::path::PathBuf::from("/private/tmp")
            } else {
                std::env::temp_dir()
            })
            .unwrap();
        let root = directory.path().join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite3"), "device-a".into())
                .unwrap();
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let project = engine
            .enroll_project(
                project.clone(),
                "claude-code",
                project.revision,
                None,
                false,
                vec![],
            )
            .await
            .unwrap()
            .project;
        let registry = new_agent_state_registry();
        apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind: "busy",
                tab_id: "pane-1".into(),
                agent_id: "claude-code".into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
        reconcile_observed_instance(&registry, "pane-1", "claude-code", Some("42:1"));
        update_registry_cwd(&registry, "pane-1", root.join("src").to_str().unwrap());
        let target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "claude-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        (directory, engine, actor, registry, project, target)
    }
    #[tokio::test]
    async fn adopt_nested_cwd_reuses_enrolled_root_and_rejects_cross_root_without_metadata_writes()
    {
        let (directory, engine, actor, registry, project, target) = nested_fixture().await;
        engine
            .store()
            .sync_observed_busy(vec![ObservedBusyFact {
                captured_at: Some(std::time::Instant::now()),
                frame_fingerprint: None,
                history_token: None,
                instance: target.clone(),
                project_id: Some(project.project_id.clone()),
                canonical_root: Some(project.canonical_root.clone()),
                observed_at: Utc::now(),
            }])
            .await
            .unwrap();
        let list = engine.work_list(100).await.unwrap();
        let item = &list.items[0];
        let assignment = engine
            .store()
            .list_assignments(item.work_item_id.clone())
            .await
            .unwrap()
            .remove(0);
        let claim = engine
            .execution()
            .claim(assignment.claim_id.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap();
        let input = AdoptWorkInput {
            work_item_id: item.work_item_id.clone(),
            expected_revision: item.revision,
            expected_writer_epoch: 1,
            assignment_id: assignment.assignment_id.clone(),
            expected_assignment_revision: assignment.revision,
            expected_claim_revision: Some(claim.revision),
            target,
            goal_summary: "继续用户已启动的工作".into(),
            acceptance_criteria: vec![AcceptanceCriterion::new("manual", "确认目标达成").unwrap()],
            project_id: project.project_id.clone(),
            action_scope: vec![ActionScope::Read, ActionScope::Edit, ActionScope::Dispatch],
            resource_scope: vec!["src".into()],
            policy_version: engine
                .store()
                .proactivity_policy()
                .await
                .unwrap()
                .policy_version,
        };
        let outside = directory.path().join("repository");
        std::fs::create_dir_all(&outside).unwrap();
        update_registry_cwd(&registry, "pane-1", outside.to_str().unwrap());
        assert!(engine.adopt_work(input.clone(), &registry).await.is_err());
        assert_eq!(engine.projects().projects().len(), 1);
        update_registry_cwd(
            &registry,
            "pane-1",
            std::path::Path::new(&project.canonical_root)
                .join("src")
                .to_str()
                .unwrap(),
        );
        let adopted = engine.adopt_work(input, &registry).await.unwrap();
        assert_eq!(
            adopted.mode,
            crate::coordination::work::WorkItemMode::Managed
        );
        assert_eq!(adopted.project_id, Some(project.project_id));
        assert_eq!(engine.projects().projects().len(), 1);
        let after = engine
            .store()
            .list_assignments(adopted.work_item_id)
            .await
            .unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].claim_id, assignment.claim_id);
        actor.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn observed_nested_cwd_uses_enrolled_root_without_metadata_subproject() {
        let (_directory, engine, actor, _registry, project, target) = nested_fixture().await;
        let mut observation = CoordinationObservation::new(
            target,
            Utc::now(),
            Some(std::path::Path::new(&project.canonical_root).join("src")),
        );
        observation.observed_busy = true;
        engine.observe(observation).await.unwrap();
        let list = engine.work_list(100).await.unwrap();
        assert_eq!(list.items.len(), 1);
        assert_eq!(
            list.items[0].project_id.as_deref(),
            Some(project.project_id.as_str())
        );
        assert_eq!(engine.projects().projects().len(), 1);
        actor.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn observed_unenrolled_cwd_keeps_metadata_but_cannot_prove_writer_scope() {
        let (directory, engine, actor, _registry, _project, target) = nested_fixture().await;
        let outside = directory.path().join("unknown");
        std::fs::create_dir_all(&outside).unwrap();
        let mut observation = CoordinationObservation::new(target, Utc::now(), Some(outside));
        observation.observed_busy = true;
        engine.observe(observation).await.unwrap();
        assert_eq!(
            engine.projects().projects().len(),
            2,
            "metadata discovery remains available"
        );
        let claims = engine.execution().held_claims().await.unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(
            claims[0].resource_scope.resources,
            vec!["*"],
            "unregistered cwd is not proof of all writes staying below it"
        );
        actor.shutdown().await.unwrap();
    }
}
