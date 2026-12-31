use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::agents::state_registry::AgentStateRegistry;
use crate::coordination::capabilities::{stable_hash, ModelCapabilityCatalog, ProjectAccessGrant};
use crate::coordination::capability_registry::{CapabilityRegistry, ProjectAccessView};
use crate::coordination::cutover::{CutoverStatus, LegacyMigrationBatch, MigrationImportOutcome};
use crate::coordination::execution::{DispatchOutcome, ExecutionReservation};
use crate::coordination::execution_registry::ExecutionRegistry;
use crate::coordination::model::{
    clean_metadata, AgentInstanceKey, Project, SchedulingAuthoritySnapshot,
};
use crate::coordination::outbox::{
    ExecutionGateCheckpoint, ExecutionGateFacts, ExecutionOutboxEffect, OutboxState,
};
use crate::coordination::project::ProjectRegistry;
use crate::coordination::read_model::{project_read_model, CoordinationReadModel};
use crate::coordination::source::{
    Actor, ActorKind, ConsumeEventCommand, ConsumeEventReceipt, DecisionInput, DecisionKind,
    Disposition, Trust,
};
use crate::coordination::work::{
    AcceptanceCriterion, AcceptanceRecord, AcceptanceStatus, ActionScope, ArtifactRef,
    ArtifactValidity, Assignment, Mandate, MandateStatus, MandateStrength, Subscription,
    SubscriptionMode, WaitingOn, WorkItem, WorkItemMode, WorkLifecycle, MAX_SCOPE_ITEMS,
};
use crate::coordination::work_store::{
    store_dispatch::DispatchCommand, store_lifecycle::BeginAssignmentCommand, CoordinationError,
    CoordinationResult, WorkStoreActor, WorkStoreHandle,
};
use crate::llm::tools::task_queue::QueueItem;

#[derive(Debug, Clone)]
pub struct CoordinationObservation {
    pub source_event_id: String,
    pub instance: AgentInstanceKey,
    pub observed_at: DateTime<Utc>,
    pub cwd: Option<PathBuf>,
    pub observed_busy: bool,
    pub captured_at: Option<std::time::Instant>,
    pub frame_fingerprint: Option<String>,
    pub history_token: Option<(String, u64)>,
    /// 原history的采样范围；有history_token时即使缺失也只能按unknown消费。
    pub busy_scope: Option<crate::coordination::project::ObservedProjectScope>,
}

impl CoordinationObservation {
    pub fn new(
        instance: AgentInstanceKey,
        observed_at: DateTime<Utc>,
        cwd: Option<PathBuf>,
    ) -> Self {
        Self {
            source_event_id: format!("obs_{}", Uuid::new_v4().simple()),
            instance,
            observed_at,
            cwd,
            observed_busy: false,
            captured_at: None,
            frame_fingerprint: None,
            history_token: None,
            busy_scope: None,
        }
    }

    fn command(&self) -> CoordinationResult<ConsumeEventCommand> {
        if !self.instance.has_required_identity() {
            return Err(CoordinationError::InvalidSourceEvent(
                "agent_instance_identity",
            ));
        }
        let partition = self.instance.source_partition();
        Ok(ConsumeEventCommand {
            source_id: format!("pty:{partition}"),
            source_event_id: self.source_event_id.clone(),
            cursor_sequence: None,
            thread_ids: vec![partition],
            actor: Actor {
                kind: ActorKind::Agent,
                id: Some(self.instance.agent_id.clone()),
            },
            trust: Trust::LocalObserved,
            payload_ref: format!("observation:{}", self.source_event_id),
            observed_at: self.observed_at,
            disposition: Disposition::Evaluated,
            decision: DecisionInput {
                kind: DecisionKind::Ignore,
                reason_code: "observation_only".into(),
                policy_version: "phase1-v1".into(),
                work_refs: vec![],
            },
            outbox: vec![],
        })
    }
}

#[derive(Debug, Clone)]
pub struct AcceptWorkInput {
    pub project_id: String,
    pub goal_summary: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub inputs: Vec<String>,
    pub declared_write_scope: Vec<String>,
    pub required_resources: Vec<String>,
    pub action_scope: Vec<ActionScope>,
    pub resource_scope: Vec<String>,
    pub policy_version: String,
    pub expected_writer_epoch: u64,
}

#[derive(Debug, Clone)]
pub struct AcceptanceInput {
    pub work_item_id: String,
    pub artifacts: Vec<ArtifactRef>,
    pub evidence_refs: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ArtifactRegisterInput {
    pub work_item_id: String,
    pub kind: crate::coordination::work::ArtifactKind,
    pub logical_name: Option<String>,
    pub content_hash: Option<String>,
    pub source_assignment: Option<String>,
}

#[derive(Clone)]
pub struct CoordinationEngine {
    device_id: String,
    store: WorkStoreHandle,
    projects: ProjectRegistry,
    capabilities: CapabilityRegistry,
    execution: ExecutionRegistry,
    configured_home: std::sync::Arc<parking_lot::RwLock<Option<PathBuf>>>,
    native_observer: std::sync::Arc<
        parking_lot::RwLock<
            Option<
                std::sync::Arc<
                    dyn Fn(
                            &crate::coordination::model::AgentInstanceKey,
                        )
                            -> Option<crate::agents::observation::NativeObservation>
                        + Send
                        + Sync,
                >,
            >,
        >,
    >,
    /// 统一只读投影的独立观察口(Task 6):只读展示出口,scheduler 与
    /// 任何执行许可不得消费它;与 `native_observer` 互不改写。
    state_projection_observer: std::sync::Arc<
        parking_lot::RwLock<
            Option<
                std::sync::Arc<
                    dyn Fn(
                            &crate::coordination::model::AgentInstanceKey,
                        )
                            -> Option<crate::agents::state_projection::AgentStateProjection>
                        + Send
                        + Sync,
                >,
            >,
        >,
    >,
}

impl CoordinationEngine {
    pub fn new(device_id: String, store: WorkStoreHandle) -> Self {
        let projects = ProjectRegistry::new(device_id.clone(), store.clone());
        let capabilities = CapabilityRegistry::new(store.clone(), projects.clone());
        let execution = ExecutionRegistry::new(device_id.clone(), store.clone());
        Self {
            device_id,
            store,
            projects,
            capabilities,
            execution,
            configured_home: std::sync::Arc::default(),
            native_observer: Default::default(),
            state_projection_observer: Default::default(),
        }
    }

    pub fn spawn(
        path: impl Into<PathBuf>,
        device_id: String,
    ) -> CoordinationResult<(Self, WorkStoreActor)> {
        let actor = WorkStoreActor::spawn(path)?;
        let engine = Self::new(device_id, actor.handle.clone());
        Ok((engine, actor))
    }

    pub async fn recover(&self) -> CoordinationResult<()> {
        self.assert_readable_authority().await?;
        self.projects.recover().await?;
        self.capabilities.recover().await?;
        self.store.recover(self.device_id.clone()).await?;
        self.store.recover_execution_outbox().await?;
        self.reconcile_runtime_config_process_exits(
            &crate::pty::writer_store::TerminalWriterStore::default(),
        )
        .await?;
        self.reconcile_managed_process_exits(
            &crate::pty::writer_store::TerminalWriterStore::default(),
        )
        .await?;
        self.store.reset_stall_baselines().await?;
        Ok(())
    }

    pub fn configure_home(&self, home: &Path) {
        *self.configured_home.write() = Some(home.to_path_buf());
        self.capabilities.configure_home(home);
    }

    pub fn configured_home(&self) -> Option<PathBuf> {
        self.configured_home.read().clone()
    }

    pub async fn consume_event(
        &self,
        command: ConsumeEventCommand,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        self.assert_readable_authority().await?;
        self.store.consume_event(command).await
    }

    pub async fn find_duplicate(
        &self,
        command: ConsumeEventCommand,
    ) -> CoordinationResult<Option<ConsumeEventReceipt>> {
        self.assert_readable_authority().await?;
        self.store.find_duplicate(command).await
    }

    pub async fn observe(
        &self,
        observation: CoordinationObservation,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        self.observe_inner(observation, None, false).await
    }
    /// 仅用于壳层真实busy→idle等结构化进展边沿；普通观察与心跳不调用此入口。
    pub async fn observe_semantic_progress(
        &self,
        observation: CoordinationObservation,
        target: Option<AgentInstanceKey>,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        self.observe_inner(observation, target, true).await
    }
    async fn observe_inner(
        &self,
        observation: CoordinationObservation,
        target: Option<AgentInstanceKey>,
        rule_goal_allowed: bool,
    ) -> CoordinationResult<ConsumeEventReceipt> {
        let captured_at = observation.captured_at;
        let mut command = observation.command()?;
        if rule_goal_allowed {
            command.payload_ref = format!("native-progress:{}", observation.source_event_id);
            command.decision.reason_code = "native_busy_to_idle".into();
        }
        let historical_busy = observation.observed_busy && observation.history_token.is_some();
        if historical_busy {
            // 原历史只使用采样时的项目身份，不回看当前cwd，也不重新解析可能已重链的原路径。
            if let Some(project_id) = observation
                .busy_scope
                .as_ref()
                .and_then(|scope| scope.project_id.clone())
            {
                command.decision.work_refs.push(project_id);
            }
        } else if let Some(cwd) = observation.cwd.as_deref() {
            let scope = self.projects.capture_observed_scope(cwd.to_str());
            // 已接入根内的cwd归属于同一项目；仅陌生目录登记metadata。
            let project = if let Some(project) = scope
                .project_id
                .as_deref()
                .and_then(|id| self.projects.project(id))
            {
                Ok(project)
            } else {
                self.ensure_project(cwd).await
            };
            match project {
                Ok(project) => command.decision.work_refs.push(project.project_id),
                Err(error) => {
                    eprintln!("[coordination] project enrollment failed: {}", error.code());
                }
            }
        }
        if observation.observed_busy {
            let project = command
                .decision
                .work_refs
                .first()
                .and_then(|id| self.projects.project(id));
            self.store
                .sync_observed_busy(vec![crate::coordination::observed::ObservedBusyFact {
                    captured_at,
                    frame_fingerprint: observation.frame_fingerprint.clone(),
                    history_token: observation.history_token.clone(),
                    instance: observation.instance.clone(),
                    project_id: if historical_busy {
                        observation
                            .busy_scope
                            .as_ref()
                            .and_then(|scope| scope.project_id.clone())
                    } else {
                        project.as_ref().map(|p| p.project_id.clone())
                    },
                    // metadata发现不证明全部写范围；历史缺原范围时永久保守占用全局域。
                    canonical_root: if historical_busy {
                        observation
                            .busy_scope
                            .as_ref()
                            .and_then(|scope| scope.canonical_root.clone())
                    } else {
                        project
                            .filter(|p| {
                                p.enrollment
                                    == crate::coordination::model::ProjectEnrollment::Enrolled
                            })
                            .map(|p| p.canonical_root)
                    },
                    observed_at: observation.observed_at,
                }])
                .await?;
        }
        let scope_instance = observation.instance.clone();
        let scope_cwd = observation
            .cwd
            .as_ref()
            .and_then(|p| p.to_str())
            .map(str::to_owned);
        if !historical_busy {
            self.store
                .access(move |store| {
                    store.reconcile_speculative_roots(vec![(scope_instance, scope_cwd)])
                })
                .await?;
        }
        self.refresh_stall_for_instance(&observation.instance, observation.observed_at)
            .await?;
        if let Some(project_id) = command.decision.work_refs.first().cloned() {
            if rule_goal_allowed {
                let target = target.filter(|target| *target == observation.instance);
                return self
                    .process_local_proactive_source(
                        command.clone(),
                        crate::coordination::proactivity::ProactiveTrigger {
                            source_id: command.source_id.clone(),
                            trigger_class:
                                crate::coordination::proactivity::TriggerClass::AgentProgress,
                            project_id,
                            verified_local_source: true,
                            verified_external_source: false,
                        },
                        target,
                    )
                    .await;
            }
            self.process_proactive_source(
                command.clone(),
                crate::coordination::proactivity::ProactiveTrigger {
                    source_id: command.source_id.clone(),
                    trigger_class: crate::coordination::proactivity::TriggerClass::AgentProgress,
                    project_id,
                    verified_local_source: true,
                    verified_external_source: false,
                },
                None,
                false,
                None,
                vec![],
            )
            .await
        } else {
            self.consume_event(command).await
        }
    }

    pub async fn ensure_project(&self, root: impl AsRef<Path>) -> CoordinationResult<Project> {
        self.assert_readable_authority().await?;
        self.projects.ensure_metadata_only(root).await
    }

    pub fn projects(&self) -> &ProjectRegistry {
        &self.projects
    }

    pub fn capabilities(&self) -> &CapabilityRegistry {
        &self.capabilities
    }

    pub fn execution(&self) -> &ExecutionRegistry {
        &self.execution
    }

    pub fn project_access(&self, project_id: &str, agent_id: &str) -> Option<ProjectAccessView> {
        self.capabilities.access(project_id, agent_id)
    }

    pub async fn enroll_project(
        &self,
        project: Project,
        agent_id: &str,
        expected_project_revision: u64,
        expected_grant_revision: Option<u64>,
        include_user_config: bool,
        extra_roots: Vec<PathBuf>,
    ) -> CoordinationResult<ProjectAccessView> {
        self.assert_readable_authority().await?;
        self.capabilities
            .enroll(
                project,
                agent_id,
                expected_project_revision,
                expected_grant_revision,
                include_user_config,
                extra_roots,
            )
            .await
    }

    pub async fn refresh_project_capabilities(
        &self,
        project_id: &str,
        agent_id: &str,
        expected_project_revision: u64,
        expected_grant_revision: u64,
    ) -> CoordinationResult<ProjectAccessView> {
        self.assert_readable_authority().await?;
        self.capabilities
            .refresh(
                project_id,
                agent_id,
                expected_project_revision,
                expected_grant_revision,
            )
            .await
    }

    pub async fn revoke_project_access(
        &self,
        project_id: &str,
        agent_id: &str,
        expected_project_revision: u64,
        expected_grant_revision: u64,
    ) -> CoordinationResult<ProjectAccessView> {
        self.assert_readable_authority().await?;
        self.capabilities
            .revoke(
                project_id,
                agent_id,
                expected_project_revision,
                expected_grant_revision,
            )
            .await
    }

    pub fn project_access_grant(
        &self,
        project_id: &str,
        agent_id: &str,
    ) -> Option<ProjectAccessGrant> {
        self.capabilities.grant(project_id, agent_id)
    }

    pub fn replace_model_catalog(&self, catalog: ModelCapabilityCatalog) {
        self.capabilities.replace_model_catalog(catalog);
    }

    pub async fn accept_work(
        &self,
        input: AcceptWorkInput,
    ) -> CoordinationResult<(Mandate, WorkItem)> {
        let goal_summary = clean_metadata(&input.goal_summary, 512)
            .ok_or(CoordinationError::InvalidWorkEntity("goal_summary"))?;
        let goal_hash = stable_hash(&goal_summary);
        let acceptance_criteria = input
            .acceptance_criteria
            .iter()
            .map(|criterion| {
                AcceptanceCriterion::new(&criterion.kind, &criterion.summary)
                    .ok_or(CoordinationError::InvalidWorkEntity("acceptance_criterion"))
            })
            .collect::<CoordinationResult<Vec<_>>>()?;
        let policy_version =
            crate::coordination::model::clean_policy_version(&input.policy_version)
                .ok_or(CoordinationError::InvalidWorkEntity("policy_version"))?;
        let now = Utc::now();
        let mandate_id = work_id("mnd");
        let mandate = Mandate {
            mandate_id: mandate_id.clone(),
            source_trigger_id: None,
            plan_id: None,
            plan_revision: None,
            approved_plan_hash: None,
            strength: MandateStrength::Explicit,
            project_scope: vec![input.project_id.clone()],
            action_scope: input.action_scope,
            resource_scope: clean_scope(input.resource_scope)?,
            policy_version,
            matched_rules: vec![],
            status: MandateStatus::Active,
            revision: 1,
            created_at: now,
        };
        let item = WorkItem {
            work_item_id: work_id("wi"),
            owner_device_id: self.device_id.clone(),
            coordinator_epoch: input.expected_writer_epoch,
            plan_id: None,
            plan_revision: None,
            mode: WorkItemMode::Managed,
            project_id: Some(input.project_id),
            parent_id: None,
            goal_summary,
            goal_hash,
            acceptance_criteria,
            current_acceptance_id: None,
            mandate_id: Some(mandate_id),
            inputs: clean_scope(input.inputs)?,
            declared_write_scope: clean_scope(input.declared_write_scope)?,
            required_resources: clean_scope(input.required_resources)?,
            legacy_evidence: None,
            lifecycle: WorkLifecycle::Open,
            outcome: None,
            waiting_on: WaitingOn::None,
            attention: None,
            revision: 1,
            created_at: now,
            updated_at: now,
        };
        self.store.accept_work(mandate, item).await
    }

    pub async fn dispatch_work(
        &self,
        work_item_id: &str,
        target: AgentInstanceKey,
        expected_work_revision: u64,
        expected_mandate_revision: u64,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<DispatchOutcome> {
        self.dispatch_attempt(
            work_item_id,
            target,
            None,
            expected_work_revision,
            expected_mandate_revision,
            registry,
        )
        .await
    }

    pub async fn retry_work(
        &self,
        work_item_id: &str,
        previous_assignment_id: &str,
        expected_work_revision: u64,
        expected_mandate_revision: u64,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<DispatchOutcome> {
        let previous = self
            .store
            .assignment(previous_assignment_id.to_owned())
            .await?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        if previous.work_item_id != work_item_id {
            return Err(CoordinationError::InvalidWorkEntity(
                "assignment_recovery_parent",
            ));
        }
        self.dispatch_attempt(
            work_item_id,
            previous.agent_instance,
            Some(previous_assignment_id.to_owned()),
            expected_work_revision,
            expected_mandate_revision,
            registry,
        )
        .await
    }

    pub async fn reassign_work(
        &self,
        work_item_id: &str,
        previous_assignment_id: &str,
        target: AgentInstanceKey,
        expected_work_revision: u64,
        expected_mandate_revision: u64,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<DispatchOutcome> {
        self.dispatch_attempt(
            work_item_id,
            target,
            Some(previous_assignment_id.to_owned()),
            expected_work_revision,
            expected_mandate_revision,
            registry,
        )
        .await
    }

    async fn dispatch_attempt(
        &self,
        work_item_id: &str,
        target: AgentInstanceKey,
        recovery_of: Option<String>,
        expected_work_revision: u64,
        expected_mandate_revision: u64,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<DispatchOutcome> {
        if target.agent_id == crate::agents::catalog::ANTIGRAVITY_CLI_ID {
            return Err(CoordinationError::UnknownInstance);
        }
        if target.device_id != self.device_id {
            return Err(CoordinationError::InvalidWorkEntity(
                "dispatch_target_facts",
            ));
        }
        self.sync_observed_registry(registry).await?;
        let execution_target = Some(self.execution.reservation_target(registry, &target));
        self.store
            .dispatch(DispatchCommand {
                begin: BeginAssignmentCommand {
                    owner_device_id: self.device_id.clone(),
                    work_item_id: work_item_id.to_owned(),
                    assignment_id: work_id("as"),
                    agent_instance: target,
                    recovery_of,
                    expected_work_revision,
                    expected_mandate_revision,
                    now: Utc::now(),
                },
                reservation_id: work_id("rsv"),
                reserve_effect_id: work_id("eff"),
                dispatch_effect_id: work_id("eff"),
                target: execution_target,
            })
            .await
    }

    pub async fn execution_reservation(
        &self,
        reservation_id: &str,
    ) -> CoordinationResult<Option<ExecutionReservation>> {
        self.store
            .execution_reservation(reservation_id.to_owned())
            .await
    }

    pub async fn claim_execution_effect(
        &self,
        effect_id: &str,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        self.store
            .claim_execution_effect(effect_id.to_owned())
            .await
    }

    pub async fn finish_execution_effect(
        &self,
        effect_id: &str,
        expected_attempt: u32,
        state: OutboxState,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        self.store
            .finish_execution_effect(effect_id.to_owned(), expected_attempt, state)
            .await
    }

    pub async fn settle_ambiguous_execution_effect(
        &self,
        effect_id: &str,
        expected_attempt: u32,
        state: OutboxState,
    ) -> CoordinationResult<ExecutionOutboxEffect> {
        self.store
            .settle_ambiguous_execution_effect(effect_id.to_owned(), expected_attempt, state)
            .await
    }

    pub async fn check_actual_execution_root(
        &self,
        effect_id: &str,
        instance: &AgentInstanceKey,
        cwd: Option<String>,
    ) -> CoordinationResult<()> {
        let id = effect_id.to_owned();
        let instance = instance.clone();
        self.store
            .access(move |store| store.check_actual_execution_root(&id, &instance, cwd.as_deref()))
            .await
    }

    pub async fn check_execution_gate(
        &self,
        effect_id: &str,
        checkpoint: ExecutionGateCheckpoint,
        facts: ExecutionGateFacts,
    ) -> CoordinationResult<()> {
        self.store
            .check_execution_gate(effect_id.to_owned(), checkpoint, facts)
            .await
    }

    /// 正式本机写入口的最后actor许可：原实例、当前项目范围与持久许可同次裁决。
    pub async fn check_current_execution_gate(
        &self,
        effect_id: &str,
        checkpoint: ExecutionGateCheckpoint,
        facts: ExecutionGateFacts,
        instance: &AgentInstanceKey,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<crate::coordination::work_store::GateReceipt> {
        let id = effect_id.to_owned();
        let instance = instance.clone();
        let registry = registry.clone();
        self.store
            .access(move |store| {
                let current = registry.lock();
                let entry = current
                    .get(&instance.pane_id)
                    .ok_or(CoordinationError::UnknownInstance)?;
                if entry.agent_id != instance.agent_id
                    || !entry.observed_instance_checked
                    || entry.observed_instance_generation.as_deref()
                        != Some(instance.generation.as_str())
                    || entry.state == crate::agents::state_registry::AgentRunState::Exited
                    || !entry.safety_observation_ready()
                    || current.values().any(|entry| {
                        entry.has_pending_safety_observations()
                            || (entry.state != crate::agents::state_registry::AgentRunState::Exited
                                && !entry.safety_observation_continuous())
                    })
                {
                    return Err(CoordinationError::UnknownInstance);
                }
                store
                    .with_gate_receipt(|store| {
                        store.check_actual_execution_root(&id, &instance, entry.cwd.as_deref())?;
                        store.check_execution_gate(&id, checkpoint, &facts)
                    })
                    .map(|receipt| receipt.bind_cwd(entry))
            })
            .await
    }

    pub async fn execution_effect(
        &self,
        effect_id: &str,
    ) -> CoordinationResult<Option<ExecutionOutboxEffect>> {
        self.store.execution_effect(effect_id.to_owned()).await
    }

    pub async fn list_execution_effects(
        &self,
        work_item_id: Option<&str>,
    ) -> CoordinationResult<Vec<ExecutionOutboxEffect>> {
        self.store
            .list_execution_effects(work_item_id.map(str::to_owned))
            .await
    }

    pub async fn list_drainable_execution_effects_for_device(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> CoordinationResult<Vec<ExecutionOutboxEffect>> {
        self.store
            .list_drainable_execution_effects_for_device(self.device_id.clone(), now, limit)
            .await
    }

    pub async fn recover_execution_outbox(&self) -> CoordinationResult<usize> {
        self.store.recover_execution_outbox().await
    }

    pub async fn work_item(&self, work_item_id: &str) -> CoordinationResult<Option<WorkItem>> {
        self.store.work_item(work_item_id.to_owned()).await
    }

    pub async fn stop_work(
        &self,
        work_item_id: &str,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
    ) -> CoordinationResult<(WorkItem, Option<Mandate>, Vec<Assignment>)> {
        self.store
            .stop_work(
                self.device_id.clone(),
                work_item_id.to_owned(),
                expected_work_revision,
                expected_mandate_revision,
            )
            .await
    }

    pub async fn create_acceptance(
        &self,
        input: AcceptanceInput,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        let record = self.new_acceptance(input);
        self.store
            .create_acceptance(
                self.device_id.clone(),
                record,
                expected_work_revision,
                expected_mandate_revision,
            )
            .await
    }

    pub async fn complete_work(
        &self,
        input: AcceptanceInput,
        expected_work_revision: u64,
        expected_mandate_revision: Option<u64>,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        let record = self.new_acceptance(input);
        self.store
            .complete_work(
                self.device_id.clone(),
                record,
                expected_work_revision,
                expected_mandate_revision,
            )
            .await
    }

    fn new_acceptance(&self, input: AcceptanceInput) -> AcceptanceRecord {
        AcceptanceRecord {
            acceptance_id: work_id("acc"),
            work_item_id: input.work_item_id,
            generation: 0,
            plan_revision: None,
            criteria_hash: String::new(),
            artifacts: input.artifacts,
            evidence_refs: input.evidence_refs,
            status: AcceptanceStatus::Valid,
            created_at: Utc::now(),
            withdrawn_at: None,
            withdrawal_reason: None,
            revision: 0,
        }
    }

    pub async fn withdraw_acceptance(
        &self,
        acceptance_id: &str,
        reason: &str,
        expected_acceptance_revision: u64,
        expected_work_revision: Option<u64>,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        let reason = clean_metadata(reason, 512)
            .ok_or(CoordinationError::InvalidWorkEntity("acceptance_reason"))?;
        self.store
            .withdraw_acceptance(
                self.device_id.clone(),
                acceptance_id.to_owned(),
                reason,
                expected_acceptance_revision,
                expected_work_revision,
            )
            .await
    }

    pub async fn subscribe_work(
        &self,
        work_item_id: &str,
        thread_id: &str,
        mode: SubscriptionMode,
        expected_work_revision: u64,
    ) -> CoordinationResult<bool> {
        let thread_id = clean_metadata(thread_id, 256)
            .ok_or(CoordinationError::InvalidWorkEntity("subscription"))?;
        self.store
            .subscribe_work(
                self.device_id.clone(),
                Subscription {
                    work_item_id: work_item_id.to_owned(),
                    thread_id,
                    mode,
                    created_at: Utc::now(),
                },
                expected_work_revision,
            )
            .await
    }

    pub async fn register_artifact(
        &self,
        input: ArtifactRegisterInput,
        expected_work_revision: u64,
    ) -> CoordinationResult<crate::coordination::work::Artifact> {
        let item = self
            .work_item(&input.work_item_id)
            .await?
            .ok_or(CoordinationError::UnknownWorkEntity)?;
        let project_id = item.project_id.ok_or(CoordinationError::UnknownProject)?;
        let logical_name = input
            .logical_name
            .map(|name| {
                clean_metadata(&name, 256)
                    .ok_or(CoordinationError::InvalidWorkEntity("artifact_name"))
            })
            .transpose()?;
        let artifact = crate::coordination::work::Artifact {
            artifact_id: work_id("art"),
            kind: input.kind,
            project_id,
            logical_name,
            revision: 1,
            content_hash: input.content_hash,
            source_assignment: input.source_assignment,
            validity: ArtifactValidity::Valid,
            validity_revision: 1,
            validity_reason: None,
            created_at: Utc::now(),
        };
        self.store
            .register_work_artifact(
                self.device_id.clone(),
                input.work_item_id,
                artifact,
                expected_work_revision,
            )
            .await
    }

    pub async fn set_artifact_validity(
        &self,
        artifact_id: &str,
        validity: ArtifactValidity,
        reason: Option<&str>,
        expected_validity_revision: u64,
    ) -> CoordinationResult<crate::coordination::work::Artifact> {
        let reason = reason
            .map(|reason| {
                clean_metadata(reason, 512).ok_or(CoordinationError::InvalidWorkEntity(
                    "artifact_validity_reason",
                ))
            })
            .transpose()?;
        self.store
            .set_artifact_validity(
                artifact_id.to_owned(),
                validity,
                reason,
                expected_validity_revision,
            )
            .await
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// 仅展示出口，绝不加入 effective_capabilities 或持久事件消费。
    pub fn set_native_observer(
        &self,
        observer: std::sync::Arc<
            dyn Fn(
                    &crate::coordination::model::AgentInstanceKey,
                ) -> Option<crate::agents::observation::NativeObservation>
                + Send
                + Sync,
        >,
    ) {
        *self.native_observer.write() = Some(observer);
    }
    pub fn native_observation(
        &self,
        instance: &crate::coordination::model::AgentInstanceKey,
    ) -> Option<crate::agents::observation::NativeObservation> {
        let observer = self.native_observer.read().clone()?;
        observer(instance)
    }

    /// 统一投影的独立只读观察口(Task 6):read_model 只附加展示,
    /// scheduler / 执行许可 / 既有字段一律不消费它。
    pub fn set_state_projection_observer(
        &self,
        observer: std::sync::Arc<
            dyn Fn(
                    &crate::coordination::model::AgentInstanceKey,
                ) -> Option<crate::agents::state_projection::AgentStateProjection>
                + Send
                + Sync,
        >,
    ) {
        *self.state_projection_observer.write() = Some(observer);
    }
    pub fn state_projection(
        &self,
        instance: &crate::coordination::model::AgentInstanceKey,
    ) -> Option<crate::agents::state_projection::AgentStateProjection> {
        let observer = self.state_projection_observer.read().clone()?;
        observer(instance)
    }

    pub fn read_model(
        &self,
        registry: &AgentStateRegistry,
        queue: &[QueueItem],
        now: DateTime<Utc>,
    ) -> CoordinationReadModel {
        let mut model = project_read_model(
            registry,
            &self.projects,
            &self.capabilities,
            queue,
            &self.device_id,
            now,
        );
        for projection in &mut model.instances {
            projection.native_observation = projection
                .instance
                .as_ref()
                .and_then(|instance| self.native_observation(instance));
            projection.state_projection = projection
                .instance
                .as_ref()
                .and_then(|instance| self.state_projection(instance));
        }
        model
    }

    pub fn store(&self) -> &WorkStoreHandle {
        &self.store
    }

    pub async fn scheduling_authority(&self) -> CoordinationResult<SchedulingAuthoritySnapshot> {
        self.store.scheduling_authority().await
    }

    pub async fn cutover_status(&self) -> CoordinationResult<CutoverStatus> {
        self.store.cutover_status().await
    }

    pub async fn cutover_begin(
        &self,
        expected_writer_epoch: u64,
        legacy_gate_version: &str,
    ) -> CoordinationResult<CutoverStatus> {
        self.store
            .cutover_begin(expected_writer_epoch, legacy_gate_version.to_owned())
            .await
    }

    pub async fn cutover_complete(
        &self,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<CutoverStatus> {
        self.store.cutover_complete(expected_writer_epoch).await
    }

    pub async fn cutover_abort(
        &self,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<CutoverStatus> {
        self.store.cutover_abort(expected_writer_epoch).await
    }

    pub async fn cutover_reverse_begin(
        &self,
        expected_writer_epoch: u64,
        expected_checkpoint: &str,
    ) -> CoordinationResult<CutoverStatus> {
        self.store
            .cutover_reverse_begin(expected_writer_epoch, expected_checkpoint.to_owned())
            .await
    }

    pub async fn cutover_reverse_abort(
        &self,
        expected_writer_epoch: u64,
    ) -> CoordinationResult<CutoverStatus> {
        self.store
            .cutover_reverse_abort(expected_writer_epoch)
            .await
    }

    pub async fn cutover_restore_legacy(
        &self,
        expected_writer_epoch: u64,
        expected_checkpoint: &str,
    ) -> CoordinationResult<CutoverStatus> {
        self.store
            .cutover_restore_legacy(expected_writer_epoch, expected_checkpoint.to_owned())
            .await
    }

    pub async fn cutover_import(
        &self,
        expected_writer_epoch: u64,
        batch: LegacyMigrationBatch,
    ) -> CoordinationResult<MigrationImportOutcome> {
        self.store
            .import_legacy(self.device_id.clone(), expected_writer_epoch, batch)
            .await
    }

    async fn assert_readable_authority(&self) -> CoordinationResult<()> {
        self.scheduling_authority().await.map(|_| ())
    }
}

fn work_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

fn clean_scope(values: Vec<String>) -> CoordinationResult<Vec<String>> {
    if values.len() > MAX_SCOPE_ITEMS {
        return Err(CoordinationError::InvalidWorkEntity("work_scope_limit"));
    }
    let mut values = values
        .iter()
        .map(|value| {
            clean_metadata(value, 256)
                .ok_or(CoordinationError::InvalidWorkEntity("work_scope_text"))
        })
        .collect::<CoordinationResult<Vec<_>>>()?;
    values.sort();
    values.dedup();
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::source::tests::command;
    use tempfile::tempdir;

    #[tokio::test]
    async fn engine_recovers_projects_and_keeps_legacy_task_authority() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir(&root).expect("project root");
        let (engine, actor) = CoordinationEngine::spawn(
            directory.path().join("coordination/work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        engine.recover().await.expect("recover");
        let project = engine.ensure_project(&root).await.expect("project");
        let receipt = engine
            .consume_event(command("message-1", 1))
            .await
            .expect("event");
        assert_eq!(receipt.work_revision, 1);
        assert_eq!(
            engine.projects().project(&project.project_id),
            Some(project)
        );
        assert_eq!(
            engine.scheduling_authority().await.expect("authority"),
            SchedulingAuthoritySnapshot::phase1_legacy()
        );
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn engine_recovers_fact_read_models_in_every_cutover_state() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir(&root).expect("project root");
        let (engine, actor) = CoordinationEngine::spawn(
            directory.path().join("coordination/work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        engine
            .cutover_begin(0, crate::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .expect("begin");
        engine.recover().await.expect("recover migrating");
        engine
            .cutover_import(
                1,
                LegacyMigrationBatch {
                    migration_batch_id: "empty-batch".into(),
                    records: vec![],
                },
            )
            .await
            .expect("empty import");
        engine.cutover_complete(1).await.expect("complete");
        engine.recover().await.expect("recover coordination");
        engine
            .ensure_project(&root)
            .await
            .expect("project after cutover");
        assert_eq!(
            engine
                .cutover_status()
                .await
                .expect("status")
                .snapshot
                .authority,
            crate::coordination::model::SchedulingAuthority::Coordination
        );
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn observation_links_project_without_creating_outbox() {
        let directory = tempdir().expect("tempdir");
        let root = directory.path().join("project");
        std::fs::create_dir(&root).expect("project root");
        let (engine, actor) = CoordinationEngine::spawn(
            directory.path().join("coordination/work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        engine.recover().await.expect("recover");
        let observation = CoordinationObservation::new(
            AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "pane-1".into(),
                agent_id: "claude".into(),
                generation: "42:1700000000".into(),
                native_session_id: None,
            },
            Utc::now(),
            Some(root),
        );
        let receipt = engine.observe(observation.clone()).await.expect("observe");
        assert_eq!(receipt.source_cursor.sequence, 1);
        assert_eq!(receipt.decision.reason_code, "observation_only");
        assert_eq!(receipt.decision.work_refs.len(), 1);
        assert!(receipt.effects.is_empty());

        let replay = engine.observe(observation).await.expect("replay");
        assert!(replay.duplicate);
        assert_eq!(replay.trigger.trigger_id, receipt.trigger.trigger_id);
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn work_accept_fails_closed_under_legacy_authority() {
        let directory = tempdir().expect("tempdir");
        let (engine, actor) = CoordinationEngine::spawn(
            directory.path().join("coordination/work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        let error = engine
            .accept_work(AcceptWorkInput {
                project_id: "prj_1".into(),
                goal_summary: "verify the change".into(),
                acceptance_criteria: vec![
                    AcceptanceCriterion::new("test", "tests pass").expect("criterion")
                ],
                inputs: vec![],
                declared_write_scope: vec![],
                required_resources: vec![],
                action_scope: vec![ActionScope::Dispatch],
                resource_scope: vec![],
                policy_version: "policy-1".into(),
                expected_writer_epoch: 0,
            })
            .await
            .expect_err("legacy must deny work writes");
        assert_eq!(error.code(), "work_write_denied");
        assert!(engine
            .store
            .list_work_items(10)
            .await
            .expect("items")
            .is_empty());
        actor.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn observation_without_complete_instance_identity_is_rejected() {
        let directory = tempdir().expect("tempdir");
        let (engine, actor) = CoordinationEngine::spawn(
            directory.path().join("coordination/work.sqlite3"),
            "device-a".into(),
        )
        .expect("engine");
        let observation = CoordinationObservation::new(
            AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "pane-1".into(),
                agent_id: "claude".into(),
                generation: String::new(),
                native_session_id: None,
            },
            Utc::now(),
            None,
        );
        let error = engine.observe(observation).await.expect_err("invalid");
        assert_eq!(error.code(), "invalid_source_event");
        actor.shutdown().await.expect("shutdown");
    }
}
