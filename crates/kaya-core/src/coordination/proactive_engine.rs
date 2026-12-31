use crate::agents::state_registry::{entry_snapshot, AgentRunState, AgentStateRegistry};
use crate::coordination::capabilities::stable_hash;
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::plan::PlanNode;
use crate::coordination::proactivity::*;
use crate::coordination::source::{ConsumeEventCommand, ConsumeEventReceipt};
use crate::coordination::speculation::{ExecutionRoot, IsolationProof};
use crate::coordination::stall::*;
use crate::coordination::work::{ActionScope, AssignmentState};
use crate::coordination::work_store::{
    store_proactivity::ProactiveAcceptCommand, CoordinationResult,
};
use chrono::{DateTime, Utc};

impl CoordinationEngine {
    pub async fn process_local_proactive_source(
        &self,
        source: ConsumeEventCommand,
        trigger: ProactiveTrigger,
        target: Option<AgentInstanceKey>,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        self.store()
            .accept_local_proactively(source, trigger, self.device_id().into(), target)
            .await
    }

    /// Source 事实本身不是完整目标。缺少已核验提议时，只记录受限观察，
    /// 不从 cwd、idle 或终端字符猜出新的工作。
    pub async fn process_proactive_source(
        &self,
        source: ConsumeEventCommand,
        trigger: ProactiveTrigger,
        proposal: Option<PlanNode>,
        authorized: bool,
        proof: Option<IsolationProof>,
        protected: Vec<ExecutionRoot>,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        let current = self.store().proactivity_policy().await?;
        if current.mode == ProactivityMode::Off || current.rules.is_empty() {
            return self.store().consume_event(source).await;
        }
        let selection = match_rules(&trigger, &current);
        let (rule_id, revision) = match selection {
            RuleMatch::Unique { rule_id, revision } => (rule_id, revision),
            RuleMatch::None => return self.store().consume_event(source).await,
            RuleMatch::Ambiguous => ("ambiguous".into(), 0),
        };
        let actual = proposal.is_some();
        let fallback = current.rules.iter().find(|r| r.rule_id == rule_id);
        let node = proposal.unwrap_or_else(|| PlanNode {
            work_item_id: "observation-only".into(),
            project_id: trigger.project_id.clone(),
            goal_summary: fallback
                .map(|r| r.summary.clone())
                .unwrap_or_else(|| "等待明确任务目标".into()),
            acceptance_criteria: fallback
                .map(|r| r.acceptance_criteria.clone())
                .unwrap_or_default(),
            target: None,
            required_capabilities: vec![],
            declared_write_scope: vec![],
            required_resources: vec![],
            action_scope: vec![ActionScope::Read],
            target_reason: "observation_only".into(),
        });
        let identity = stable_hash(&(&node.project_id, &node.goal_summary));
        let original = source.clone();
        let snapshot = self.store().scheduling_authority().await?;
        self.store()
            .accept_proactive_work(ProactiveAcceptCommand {
                source_event: source,
                trigger,
                expected_policy_revision: current.revision,
                rule_id,
                rule_revision: revision,
                proposal: node,
                goal_identity_hash: identity,
                owner_device_id: self.device_id().into(),
                expected_writer_epoch: snapshot.writer_epoch,
                execution_authorized: authorized,
                target_semantics_verified: actual,
                isolation_proof: proof,
                protected_roots: protected,
                external_event: None,
            })
            .await?;
        self.store()
            .find_duplicate(original)
            .await?
            .ok_or(crate::coordination::work_store::CoordinationError::SourceEventUnavailable)
    }

    /// 观察到实例时，仅用工作语义 revision 与结构化身份刷新停滞基线；
    /// 每个字符刷新不推进 semantic_progress_revision，也从不调用 Chat。
    pub async fn refresh_stall_for_instance(
        &self,
        instance: &AgentInstanceKey,
        observed_at: DateTime<Utc>,
    ) -> CoordinationResult<()> {
        let samples = self.store().stall_samples().await?;
        for item in self.store().list_work_items(512).await? {
            if !item.is_open() {
                continue;
            }
            for assignment in self
                .store()
                .list_assignments(item.work_item_id.clone())
                .await?
            {
                if assignment.agent_instance != *instance
                    || assignment.state != AssignmentState::Running
                {
                    continue;
                }
                let previous = samples
                    .iter()
                    .find(|s| s.assignment_id == assignment.assignment_id);
                let facts = StallFacts {
                    instance: instance.clone(),
                    running: true,
                    held_claim: true,
                    fresh: true,
                    presence_known: true,
                    waiting_on: item.waiting_on,
                    // actor从持久语义事实账读取，忽略调用方的时钟提示。
                    semantic_progress_revision: 0,
                };
                self.store()
                    .update_stall_sample(
                        assignment.assignment_id,
                        previous.map(|s| s.revision),
                        facts,
                        observed_at,
                    )
                    .await?;
            }
        }
        Ok(())
    }
    pub async fn refresh_stall_registry(
        &self,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<Vec<StallSample>> {
        for sample in self.store().stall_samples().await? {
            let entry = entry_snapshot(registry, &sample.instance.pane_id);
            let fresh = entry.as_ref().is_some_and(|e| {
                e.agent_id == sample.instance.agent_id
                    && e.state != AgentRunState::Exited
                    && e.observed_instance_checked
                    && e.observed_instance_generation.as_deref()
                        == Some(sample.instance.generation.as_str())
            });
            if !fresh {
                let facts = StallFacts {
                    instance: sample.instance.clone(),
                    running: true,
                    held_claim: true,
                    fresh: false,
                    presence_known: false,
                    waiting_on: crate::coordination::work::WaitingOn::None,
                    semantic_progress_revision: sample.last_progress_revision,
                };
                self.store()
                    .update_stall_sample(
                        sample.assignment_id,
                        Some(sample.revision),
                        facts,
                        Utc::now(),
                    )
                    .await?;
            } else {
                self.refresh_stall_for_instance(&sample.instance, Utc::now())
                    .await?;
            }
        }
        self.store().stall_samples().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn local_semantic_rule_accepts_once_and_dispatches_through_scheduler_outbox() {
        use crate::coordination::capabilities::ProjectAccessGrant;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(temp.path().join("coordination.sqlite"), "device-a".into())
                .unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        engine
            .store()
            .set_project_access(
                project.revision,
                None,
                ProjectAccessGrant {
                    project_id: project.project_id.clone(),
                    agent_id: "kimi-code".into(),
                    include_user_config: false,
                    user_roots: vec![],
                    extra_roots: vec![],
                    granted_at: Utc::now(),
                    revision: 1,
                },
            )
            .await
            .unwrap();
        engine.projects().recover().await.unwrap();
        engine.capabilities().recover().await.unwrap();
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        let mut rule = crate::coordination::proactivity::tests::rule();
        rule.rule_id = "rule_a1714a7b-6c54-418e-a31c-4b97c9c0ec53".into();
        rule.project_scope = vec![project.project_id.clone()];
        rule.trigger_classes = vec![TriggerClass::AgentProgress];
        rule.resource_scope.clear();
        let initial = engine
            .store()
            .upsert_proactive_rule(RuleUpdateCommand {
                expected_policy_revision: 0,
                expected_rule_revision: None,
                rule,
            })
            .await
            .unwrap();
        let policy = engine
            .store()
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: initial.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .await
            .unwrap();
        let instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "kimi-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        let mut observation = crate::coordination::engine::CoordinationObservation::new(
            instance.clone(),
            Utc::now(),
            Some(root.clone()),
        );
        observation.source_event_id = "edge-1".into();
        engine
            .observe_semantic_progress(observation.clone(), Some(instance.clone()))
            .await
            .unwrap();
        let repeated = engine
            .observe_semantic_progress(observation, Some(instance.clone()))
            .await
            .unwrap();
        assert!(repeated.duplicate);
        let works = engine.store().list_work_items(10).await.unwrap();
        assert_eq!(works.len(), 1);
        assert!(works[0].goal_summary.contains(&policy.rules[0].summary));
        let registry = crate::agents::state_registry::new_agent_state_registry();
        crate::agents::state_registry::apply_payload(
            &mut registry.lock(),
            &crate::pty::status_sink::TuiInteractionPayload {
                kind: "idle",
                tab_id: instance.pane_id.clone(),
                agent_id: instance.agent_id.clone(),
                excerpt: "done".into(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
        crate::agents::state_registry::reconcile_observed_instance(
            &registry,
            &instance.pane_id,
            &instance.agent_id,
            Some(&instance.generation),
        );
        registry.lock().get_mut(&instance.pane_id).unwrap().cwd =
            Some(root.to_string_lossy().into_owned());
        // 原生配置事实经同代核验通道登记，Scheduler保持真实未知事实闸。
        crate::agents::state_registry::record_verified_runtime_status(
            &registry,
            &instance.pane_id,
            &instance.agent_id,
            Some(instance.generation.clone()),
            crate::pty::interaction_watch::AgentUiStatus {
                model: Some("model-a".into()),
                permission: Some("default".into()),
                ..Default::default()
            },
        );
        let tick = engine
            .schedule_tick(
                &registry,
                vec![crate::coordination::scheduling::SchedulingAuthorization {
                    target_alive: true,
                    instance: instance.clone(),
                    coding_enabled: true,
                    tab_grant_valid: true,
                }],
                policy.policy_version,
                Utc::now(),
            )
            .await
            .unwrap();
        assert_eq!(
            tick.dispatched.len(),
            1,
            "real rule work must reach the same Scheduler/Registry path: {tick:?}"
        );
        let effects = engine
            .store()
            .list_execution_effects(Some(works[0].work_item_id.clone()))
            .await
            .unwrap();
        assert!(effects.iter().any(|e| e.kind.is_actual_write()));
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn watcher_has_no_goal_so_auto_only_records_blocked_observation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(temp.path().join("coordination.sqlite"), "device-a".into())
                .unwrap();
        let project = engine.ensure_project(&root).await.unwrap();
        let mut rule = crate::coordination::proactivity::tests::rule();
        rule.project_scope = vec![project.project_id];
        rule.trigger_classes = vec![TriggerClass::AgentProgress];
        let policy = engine
            .store()
            .upsert_proactive_rule(RuleUpdateCommand {
                expected_policy_revision: 0,
                expected_rule_revision: None,
                rule,
            })
            .await
            .unwrap();
        engine
            .store()
            .update_proactivity_policy(PolicyUpdateCommand {
                expected_revision: policy.revision,
                mode: ProactivityMode::Auto,
                stall_after_ms: 60_000,
                watchdog_enabled: false,
                watchdog_cooldown_ms: 60_000,
            })
            .await
            .unwrap();
        let instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "kimi-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        engine
            .observe(crate::coordination::engine::CoordinationObservation::new(
                instance,
                Utc::now(),
                Some(root),
            ))
            .await
            .unwrap();
        let observations = engine.store().proactive_observations(10).await.unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].reason_code, "missing_target_semantics");
        assert!(engine.store().list_work_items(10).await.unwrap().is_empty());
        assert!(engine
            .store()
            .list_execution_effects(None)
            .await
            .unwrap()
            .is_empty());
        actor.shutdown().await.unwrap();
    }
}
