use std::path::PathBuf;
mod dispatch_input;
#[cfg(all(test, feature = "isolated-test", target_os = "macos"))]
#[path = "coordination_tauri/g2_pipe_calibration.rs"]
mod g2_pipe_calibration;
pub(crate) use dispatch_input::{complete_terminal_checkpoint, DispatchReadiness};
pub(crate) use dispatch_input::{read_owned_phase_captured_screen, read_owned_phase_screen};

use kaya_core::agents::catalog::Catalog;
use kaya_core::agents::running::DetectOutcome;
use kaya_core::agents::state_registry::{entry_snapshot, AgentRunState};
use kaya_core::coordination::capability_registry::ProjectAccessView;
use kaya_core::coordination::cutover::{
    CutoverStatus, LegacyMigrationBatch, MigrationImportOutcome,
};
use kaya_core::coordination::engine::{
    AcceptWorkInput, AcceptanceInput, ArtifactRegisterInput, CoordinationEngine,
};
use kaya_core::coordination::model::{
    AgentInstanceKey, Project, ProjectEnrollment, SchedulingAuthoritySnapshot,
};
use kaya_core::coordination::outbox::{
    ExecutionGateCheckpoint, ExecutionGateFacts, ExecutionOutboxEffect, ExecutionOutboxKind,
    OutboxState,
};
use kaya_core::coordination::work::{
    AcceptanceCriterion, ActionScope, Artifact, ArtifactKind, ArtifactRef, Mandate,
    SubscriptionMode,
};
use kaya_core::coordination::work_view::{WorkItemView, WorkListView, WorkStateView};
use kaya_core::llm::control_grants;
use kaya_core::llm::state::LLMState;
use kaya_core::pty::pane_writer::PaneWriteDomain;
use kaya_core::pty::session::SharedWriter;
use kaya_core::pty::writer_store::FgDetectFd;
use serde::{Deserialize, Serialize};
use tauri::{Manager, State};

#[derive(Debug, Deserialize)]
pub struct ProjectInstanceArgs {
    pub tab_id: String,
    pub agent_id: String,
    pub generation: String,
}

#[derive(Debug, Deserialize)]
pub struct ProjectEnrollArgs {
    pub tab_id: String,
    pub agent_id: String,
    pub generation: String,
    pub expected_project_revision: u64,
    pub expected_grant_revision: Option<u64>,
    pub include_user_config: bool,
    pub extra_roots: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ProjectRevisionArgs {
    pub project_id: String,
    pub agent_id: String,
    pub expected_project_revision: u64,
    pub expected_grant_revision: u64,
}

#[tauri::command]
pub async fn coordination_project_access_get(
    args: ProjectInstanceArgs,
    state: State<'_, LLMState>,
) -> Result<ProjectAccessView, String> {
    let (engine, project) = current_project(&state, &args).await?;
    engine
        .project_access(&project.project_id, &args.agent_id)
        .ok_or_else(|| "unknown_project".into())
}

#[tauri::command]
pub async fn coordination_project_enroll(
    args: ProjectEnrollArgs,
    state: State<'_, LLMState>,
    app: tauri::AppHandle,
) -> Result<ProjectAccessView, String> {
    if args.extra_roots.len() > 16 {
        return Err("invalid_source_event".into());
    }
    let instance = ProjectInstanceArgs {
        tab_id: args.tab_id,
        agent_id: args.agent_id,
        generation: args.generation,
    };
    let (engine, project) = current_project(&state, &instance).await?;
    let view = engine
        .enroll_project(
            project,
            &instance.agent_id,
            args.expected_project_revision,
            args.expected_grant_revision,
            args.include_user_config,
            args.extra_roots.into_iter().map(PathBuf::from).collect(),
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_proactivity_tauri::cancel_active_watchdogs(&engine, None).await;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(view)
}

#[tauri::command]
pub async fn coordination_project_refresh(
    args: ProjectRevisionArgs,
    state: State<'_, LLMState>,
    app: tauri::AppHandle,
) -> Result<ProjectAccessView, String> {
    let engine = coordination(&state)?;
    let view = engine
        .refresh_project_capabilities(
            &args.project_id,
            &args.agent_id,
            args.expected_project_revision,
            args.expected_grant_revision,
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_proactivity_tauri::cancel_active_watchdogs(&engine, None).await;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(view)
}

#[tauri::command]
pub async fn coordination_project_revoke(
    args: ProjectRevisionArgs,
    state: State<'_, LLMState>,
    app: tauri::AppHandle,
) -> Result<ProjectAccessView, String> {
    let engine = coordination(&state)?;
    let view = engine
        .revoke_project_access(
            &args.project_id,
            &args.agent_id,
            args.expected_project_revision,
            args.expected_grant_revision,
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    if args.agent_id == "codex" || view.project.enrollment == ProjectEnrollment::MetadataOnly {
        if let Some(runtime) = app.try_state::<crate::codex_runtime_tauri::CodexRuntimeState>() {
            runtime
                .current_chat_host()
                .retire_revoked_project_homes(&view.project.project_id, view.project.revision)
                .await;
        }
    }
    crate::coordination_proactivity_tauri::cancel_active_watchdogs(&engine, None).await;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(view)
}

// 这些命令只接收本机用户操作，不注册为 LLM / peer tool。
// DTO 拒绝未知字段，防止正文、调用方 generation 或额外授权混入。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkListArgs {
    pub limit: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkItemArgs {
    pub work_item_id: String,
}

fn required_optional_revision<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    Option::<u64>::deserialize(deserializer)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkRevisionArgs {
    pub work_item_id: String,
    pub expected_work_revision: u64,
    #[serde(deserialize_with = "required_optional_revision")]
    pub expected_mandate_revision: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkDispatchArgs {
    pub work_item_id: String,
    pub expected_work_revision: u64,
    pub expected_mandate_revision: u64,
    pub target: AgentInstanceKey,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkRetryArgs {
    pub work_item_id: String,
    pub previous_assignment_id: String,
    pub expected_work_revision: u64,
    pub expected_mandate_revision: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkReassignArgs {
    pub work_item_id: String,
    pub previous_assignment_id: String,
    pub expected_work_revision: u64,
    pub expected_mandate_revision: u64,
    pub target: AgentInstanceKey,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkCriterionArgs {
    pub kind: String,
    pub summary: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkAcceptArgs {
    pub project_id: String,
    pub goal_summary: String,
    pub acceptance_criteria: Vec<WorkCriterionArgs>,
    pub inputs: Vec<String>,
    pub declared_write_scope: Vec<String>,
    pub required_resources: Vec<String>,
    pub action_scope: Vec<ActionScope>,
    pub resource_scope: Vec<String>,
    pub policy_version: String,
    pub expected_writer_epoch: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkAcceptanceArgs {
    pub work_item_id: String,
    pub expected_work_revision: u64,
    #[serde(deserialize_with = "required_optional_revision")]
    pub expected_mandate_revision: Option<u64>,
    pub artifacts: Vec<ArtifactRef>,
    pub evidence_refs: Vec<String>,
}

impl WorkAcceptanceArgs {
    fn acceptance(&self) -> AcceptanceInput {
        AcceptanceInput {
            work_item_id: self.work_item_id.clone(),
            artifacts: self.artifacts.clone(),
            evidence_refs: self.evidence_refs.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkAcceptanceWithdrawArgs {
    pub acceptance_id: String,
    pub reason: String,
    pub expected_acceptance_revision: u64,
    pub expected_work_revision: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkSubscribeArgs {
    pub work_item_id: String,
    pub thread_id: String,
    pub mode: SubscriptionMode,
    pub expected_work_revision: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkReferencesArgs {
    pub work_item_id: String,
}

#[tauri::command]
pub async fn coordination_work_refs_get(
    args: WorkReferencesArgs,
    state: State<'_, LLMState>,
) -> Result<kaya_core::coordination::work_store::store_work_refs::WorkReferences, String> {
    let engine = coordination(&state)?;
    engine
        .store()
        .work_references(engine.device_id().to_owned(), args.work_item_id)
        .await
        .map_err(|error| error.code().to_owned())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkArtifactRegisterArgs {
    pub work_item_id: String,
    pub expected_work_revision: u64,
    pub kind: ArtifactKind,
    pub logical_name: Option<String>,
    pub content_hash: Option<String>,
    pub source_assignment: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkManualEvidenceArgs {
    pub work_item_id: String,
    pub expected_work_revision: u64,
    pub summary: String,
}

#[tauri::command]
pub async fn coordination_work_evidence_confirm(
    args: WorkManualEvidenceArgs,
    state: State<'_, LLMState>,
    app: tauri::AppHandle,
) -> Result<kaya_core::coordination::work::Evidence, String> {
    let engine = coordination(&state)?;
    let work_id = args.work_item_id.clone();
    let evidence = engine
        .store()
        .register_manual_evidence(
            engine.device_id().to_owned(),
            args.work_item_id,
            args.expected_work_revision,
            args.summary,
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_proactivity_tauri::cancel_active_watchdogs(&engine, Some(&work_id)).await;
    crate::coordination_local_source_tauri::publish_project_evidence(
        &app,
        &engine,
        &work_id,
        format!("manual:{}", evidence.evidence_id),
        evidence.observed_at,
    )
    .await;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(evidence)
}

#[tauri::command]
pub async fn coordination_work_confirm_complete(
    args: kaya_core::coordination::completion::ConfirmCompletionInput,
    state: State<'_, LLMState>,
    app: tauri::AppHandle,
) -> Result<WorkItemView, String> {
    let engine = coordination(&state)?;
    let assignments = engine
        .store()
        .list_assignments(args.work_item_id.clone())
        .await
        .map_err(|error| error.code().to_owned())?;
    let mut permits = Vec::new();
    let mut panes = std::collections::HashSet::new();
    for assignment in assignments.iter().filter(|assignment| {
        assignment.state != kaya_core::coordination::work::AssignmentState::Ended
    }) {
        if assignment.agent_instance.device_id != engine.device_id() {
            return Err("execution_capability_unsupported".to_owned());
        }
        if !panes.insert(assignment.agent_instance.pane_id.clone()) {
            continue;
        }
        let domain = state
            .terminal_writers
            .write_domain(&assignment.agent_instance.pane_id)
            .map(|(domain, _, _, _)| domain);
        permits.extend(
            engine
                .acquire_user_completion_domain(
                    assignment.claim_id.as_deref(),
                    &assignment.agent_instance,
                    domain,
                )
                .map_err(|_| "write_domain_busy".to_owned())?,
        );
    }
    let id = args.work_item_id.clone();
    engine
        .confirm_work_completion(args, &state.agent_state_registry, permits)
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_proactivity_tauri::cancel_active_watchdogs(&engine, Some(&id)).await;
    crate::coordination_scheduler_tauri::request_tick(app.clone());
    current_work_view(&engine, &id).await
}

#[derive(Serialize)]
pub struct WorkAcceptedView {
    pub mandate: Mandate,
    pub item: WorkItemView,
}

async fn current_work_view(engine: &CoordinationEngine, id: &str) -> Result<WorkItemView, String> {
    engine
        .work_view(id)
        .await
        .map_err(|error| error.code().to_owned())?
        .ok_or_else(|| "unknown_work_entity".to_owned())
}

#[tauri::command]
pub async fn coordination_work_state(state: State<'_, LLMState>) -> Result<WorkStateView, String> {
    coordination(&state)?
        .work_state()
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_work_items_list(
    args: WorkListArgs,
    state: State<'_, LLMState>,
) -> Result<WorkListView, String> {
    coordination(&state)?
        .work_list(args.limit)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_work_item_get(
    args: WorkItemArgs,
    state: State<'_, LLMState>,
) -> Result<Option<WorkItemView>, String> {
    coordination(&state)?
        .work_view(&args.work_item_id)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_work_accept(
    args: WorkAcceptArgs,
    app: tauri::AppHandle,
    state: State<'_, LLMState>,
) -> Result<WorkAcceptedView, String> {
    let engine = coordination(&state)?;
    let acceptance_criteria = args
        .acceptance_criteria
        .into_iter()
        .map(|criterion| {
            AcceptanceCriterion::new(&criterion.kind, &criterion.summary)
                .ok_or_else(|| "invalid_work_entity".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (mandate, item) = engine
        .accept_work(AcceptWorkInput {
            project_id: args.project_id,
            goal_summary: args.goal_summary,
            acceptance_criteria,
            inputs: args.inputs,
            declared_write_scope: args.declared_write_scope,
            required_resources: args.required_resources,
            action_scope: args.action_scope,
            resource_scope: args.resource_scope,
            policy_version: args.policy_version,
            expected_writer_epoch: args.expected_writer_epoch,
        })
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(WorkAcceptedView {
        mandate,
        item: current_work_view(&engine, &item.work_item_id).await?,
    })
}

#[tauri::command]
pub async fn coordination_work_dispatch(
    args: WorkDispatchArgs,
    app: tauri::AppHandle,
    state: State<'_, LLMState>,
) -> Result<WorkItemView, String> {
    let engine = coordination(&state)?;
    engine
        .dispatch_work(
            &args.work_item_id,
            args.target,
            args.expected_work_revision,
            args.expected_mandate_revision,
            &state.agent_state_registry,
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_scheduler_tauri::request_tick(app);
    current_work_view(&engine, &args.work_item_id).await
}

#[tauri::command]
pub async fn coordination_work_stop(
    args: WorkRevisionArgs,
    app: tauri::AppHandle,
    state: State<'_, LLMState>,
) -> Result<WorkItemView, String> {
    let engine = coordination(&state)?;
    engine
        .stop_work(
            &args.work_item_id,
            args.expected_work_revision,
            args.expected_mandate_revision,
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_proactivity_tauri::cancel_active_watchdogs(
        &engine,
        Some(&args.work_item_id),
    )
    .await;
    crate::coordination_scheduler_tauri::request_tick(app);
    current_work_view(&engine, &args.work_item_id).await
}

#[tauri::command]
pub async fn coordination_work_retry(
    args: WorkRetryArgs,
    app: tauri::AppHandle,
    state: State<'_, LLMState>,
) -> Result<WorkItemView, String> {
    let engine = coordination(&state)?;
    engine
        .retry_work(
            &args.work_item_id,
            &args.previous_assignment_id,
            args.expected_work_revision,
            args.expected_mandate_revision,
            &state.agent_state_registry,
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_scheduler_tauri::request_tick(app);
    current_work_view(&engine, &args.work_item_id).await
}

#[tauri::command]
pub async fn coordination_work_reassign(
    args: WorkReassignArgs,
    app: tauri::AppHandle,
    state: State<'_, LLMState>,
) -> Result<WorkItemView, String> {
    let engine = coordination(&state)?;
    engine
        .reassign_work(
            &args.work_item_id,
            &args.previous_assignment_id,
            args.target,
            args.expected_work_revision,
            args.expected_mandate_revision,
            &state.agent_state_registry,
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_scheduler_tauri::request_tick(app);
    current_work_view(&engine, &args.work_item_id).await
}

#[tauri::command]
pub async fn coordination_work_complete(
    args: WorkAcceptanceArgs,
    app: tauri::AppHandle,
    state: State<'_, LLMState>,
) -> Result<WorkItemView, String> {
    let engine = coordination(&state)?;
    engine
        .complete_work(
            args.acceptance(),
            args.expected_work_revision,
            args.expected_mandate_revision,
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_scheduler_tauri::request_tick(app.clone());
    current_work_view(&engine, &args.work_item_id).await
}

#[tauri::command]
pub async fn coordination_work_acceptance_create(
    args: WorkAcceptanceArgs,
    app: tauri::AppHandle,
    state: State<'_, LLMState>,
) -> Result<WorkItemView, String> {
    let engine = coordination(&state)?;
    engine
        .create_acceptance(
            args.acceptance(),
            args.expected_work_revision,
            args.expected_mandate_revision,
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_scheduler_tauri::request_tick(app.clone());
    current_work_view(&engine, &args.work_item_id).await
}

#[tauri::command]
pub async fn coordination_work_acceptance_withdraw(
    args: WorkAcceptanceWithdrawArgs,
    app: tauri::AppHandle,
    state: State<'_, LLMState>,
) -> Result<WorkItemView, String> {
    let engine = coordination(&state)?;
    let (_, item) = engine
        .withdraw_acceptance(
            &args.acceptance_id,
            &args.reason,
            args.expected_acceptance_revision,
            Some(args.expected_work_revision),
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_scheduler_tauri::request_tick(app);
    current_work_view(&engine, &item.work_item_id).await
}

#[tauri::command]
pub async fn coordination_work_subscribe(
    args: WorkSubscribeArgs,
    state: State<'_, LLMState>,
) -> Result<bool, String> {
    coordination(&state)?
        .subscribe_work(
            &args.work_item_id,
            &args.thread_id,
            args.mode,
            args.expected_work_revision,
        )
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_work_artifact_register(
    args: WorkArtifactRegisterArgs,
    state: State<'_, LLMState>,
    app: tauri::AppHandle,
) -> Result<Artifact, String> {
    let engine = coordination(&state)?;
    let work_id = args.work_item_id.clone();
    let artifact = engine
        .register_artifact(
            ArtifactRegisterInput {
                work_item_id: args.work_item_id,
                kind: args.kind,
                logical_name: args.logical_name,
                content_hash: args.content_hash,
                source_assignment: args.source_assignment,
            },
            args.expected_work_revision,
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    crate::coordination_proactivity_tauri::cancel_active_watchdogs(&engine, Some(&work_id)).await;
    crate::coordination_local_source_tauri::publish_project_evidence(
        &app,
        &engine,
        &work_id,
        format!("artifact:{}:{}", artifact.artifact_id, artifact.revision),
        artifact.created_at,
    )
    .await;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(artifact)
}

#[derive(Debug, Deserialize)]
pub struct ExecutionEffectArgs {
    pub effect_id: String,
}

#[derive(Debug, Deserialize)]
pub struct CodingModeArgs {
    pub enabled: bool,
}

#[tauri::command]
pub async fn coordination_scheduling_authority(
    state: State<'_, LLMState>,
) -> Result<SchedulingAuthoritySnapshot, String> {
    coordination(&state)?
        .scheduling_authority()
        .await
        .map_err(|error| error.code().to_owned())
}

#[derive(Debug, Deserialize)]
pub struct CutoverBeginArgs {
    pub expected_writer_epoch: u64,
    pub legacy_gate_version: String,
}

#[derive(Debug, Deserialize)]
pub struct CutoverEpochArgs {
    pub expected_writer_epoch: u64,
}

#[derive(Debug, Deserialize)]
pub struct CutoverImportArgs {
    pub expected_writer_epoch: u64,
    pub batch: LegacyMigrationBatch,
}

#[derive(Debug, Deserialize)]
pub struct CutoverReverseArgs {
    pub expected_writer_epoch: u64,
    pub expected_checkpoint: String,
}

#[tauri::command]
pub async fn coordination_cutover_status(
    state: State<'_, LLMState>,
) -> Result<CutoverStatus, String> {
    coordination(&state)?
        .cutover_status()
        .await
        .map_err(|error| error.code().to_owned())
}

/// 本机用户明确核对旧执行及后代结束；不注册为 LLM 工具或 peer 自动入口。
#[tauri::command]
pub async fn coordination_cutover_reconcile(
    args: kaya_core::coordination::cutover::LegacyReconciliationInput,
    state: State<'_, LLMState>,
) -> Result<CutoverStatus, String> {
    coordination(&state)?
        .cutover_reconcile(args)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_cutover_begin(
    args: CutoverBeginArgs,
    state: State<'_, LLMState>,
) -> Result<CutoverStatus, String> {
    coordination(&state)?
        .cutover_begin(args.expected_writer_epoch, &args.legacy_gate_version)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_cutover_import(
    args: CutoverImportArgs,
    state: State<'_, LLMState>,
) -> Result<MigrationImportOutcome, String> {
    coordination(&state)?
        .cutover_import(args.expected_writer_epoch, args.batch)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_cutover_complete(
    args: CutoverEpochArgs,
    state: State<'_, LLMState>,
) -> Result<CutoverStatus, String> {
    coordination(&state)?
        .cutover_complete(args.expected_writer_epoch)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_cutover_abort(
    args: CutoverEpochArgs,
    state: State<'_, LLMState>,
) -> Result<CutoverStatus, String> {
    coordination(&state)?
        .cutover_abort(args.expected_writer_epoch)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_cutover_reverse_begin(
    args: CutoverReverseArgs,
    state: State<'_, LLMState>,
) -> Result<CutoverStatus, String> {
    coordination(&state)?
        .cutover_reverse_begin(args.expected_writer_epoch, &args.expected_checkpoint)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_cutover_reverse_abort(
    args: CutoverEpochArgs,
    state: State<'_, LLMState>,
) -> Result<CutoverStatus, String> {
    coordination(&state)?
        .cutover_reverse_abort(args.expected_writer_epoch)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_cutover_restore_legacy(
    args: CutoverReverseArgs,
    state: State<'_, LLMState>,
) -> Result<CutoverStatus, String> {
    coordination(&state)?
        .cutover_restore_legacy(args.expected_writer_epoch, &args.expected_checkpoint)
        .await
        .map_err(|error| error.code().to_owned())
}

#[tauri::command]
pub async fn coordination_coding_mode_set(
    args: CodingModeArgs,
    app: tauri::AppHandle,
    state: State<'_, LLMState>,
    auth: State<'_, crate::auth_tauri::AuthState>,
) -> Result<(), String> {
    set_coordination_coding_mode(
        &state.coordination_coding_mode,
        args.enabled,
        &auth,
        &state.coordination_coding_requests,
    )
    .await?;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(())
}

async fn set_coordination_coding_mode(
    flag: &std::sync::atomic::AtomicBool,
    enabled: bool,
    auth: &State<'_, crate::auth_tauri::AuthState>,
    requests: &std::sync::Mutex<u64>,
) -> Result<(), String> {
    let ticket = {
        let mut revision = requests.lock().unwrap_or_else(|error| error.into_inner());
        if !enabled {
            *revision = revision.saturating_add(1);
            flag.store(false, std::sync::atomic::Ordering::SeqCst);
            return Ok(());
        }
        *revision = revision
            .checked_add(1)
            .ok_or_else(|| "work_write_denied".to_owned())?;
        *revision
    };
    // 协调开启与普通 coding / BYOK 统一为登录门 require_login(用户决策,
    // 2026-11-13):登录即可开启,订阅 expired / cancelled 不影响;未登录拒绝。
    // 运行期 coordination_login_access_probe / AuthState revoker 同一登录
    // 口径:登出、换账号/provider 撤权,同账号订阅变化不撤权,重新登录不自动
    // 恢复;raw IPC 无法绕过。关闭永远放行(上方 !enabled 分支已直接返回)。
    crate::auth_tauri::require_login(auth).await?;
    let revision = requests.lock().unwrap_or_else(|error| error.into_inner());
    if *revision == ticket {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    Ok(())
}

pub(crate) fn coordination_login_access_probe(
    snapshot: std::sync::Arc<tokio::sync::RwLock<Option<crate::auth_state::EntitlementSnapshot>>>,
    coding: std::sync::Arc<std::sync::atomic::AtomicBool>,
    requests: std::sync::Arc<std::sync::Mutex<u64>>,
) -> std::sync::Arc<dyn Fn() -> bool + Send + Sync> {
    std::sync::Arc::new(move || {
        // 最终OS写前不等待auth锁；刷新/登出在写锁中时本次检查保守拒绝。
        let Ok(snapshot) = snapshot.try_read() else {
            return false;
        };
        // 只按「是否登录」(snapshot 存在)判定:订阅 expired / cancelled 不撤
        // Coding 登录许可;仅登出(None)时递增 requests、关闭 Coding 位。
        let logged_in = snapshot.is_some();
        if !logged_in {
            let mut revision = requests.lock().unwrap_or_else(|error| error.into_inner());
            *revision = revision.saturating_add(1);
            coding.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        // 快速登出/重登不能把采样时旧true与新认证快照拼成许可。
        // 快照读锁覆盖当前Coding位读取，与replace_snapshot写锁撤权线性化。
        logged_in && coding.load(std::sync::atomic::Ordering::SeqCst)
    })
}

#[tauri::command]
pub async fn coordination_execution_effect_run(
    args: ExecutionEffectArgs,
    state: State<'_, LLMState>,
) -> Result<ExecutionOutboxEffect, String> {
    run_execution_effect(&state, &args.effect_id).await
}

/// 用户手动运行与事件驱动drain复用同一认领/最终Gate,不提供第二条写路径。
pub(crate) async fn run_execution_effect(
    state: &LLMState,
    effect_id: &str,
) -> Result<ExecutionOutboxEffect, String> {
    let engine = coordination(state)?;
    // 认领前先核对归属与类型，避免把历史跨机/外机或 execution_reserve 行误改写为 executing/ambiguous。
    let existing = engine
        .execution_effect(effect_id)
        .await
        .map_err(|error| error.code().to_owned())?
        .ok_or_else(|| "unknown_work_entity".to_owned())?;
    if existing.owner_device_id != engine.device_id()
        || existing.execution_device_id.as_deref() != Some(engine.device_id())
        || existing.kind != ExecutionOutboxKind::TerminalWrite
    {
        return Err(format!(
            "execution_effect_unsupported:{}",
            existing.effect_id
        ));
    }
    let effect = engine
        .claim_execution_effect(effect_id)
        .await
        .map_err(|claim_error| claim_error.code().to_owned())?;
    if effect.owner_device_id != engine.device_id()
        || effect.execution_device_id.as_deref() != Some(engine.device_id())
        || effect.kind != ExecutionOutboxKind::TerminalWrite
    {
        let effect = engine
            .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Ambiguous)
            .await
            .map_err(|error| error.code().to_owned())?;
        return Err(format!("execution_effect_unsupported:{}", effect.effect_id));
    }
    let payload_ref = effect.payload_ref.clone();
    let result = run_terminal_effect(state, engine, effect).await;
    if !matches!(&result, Ok(effect) if effect.state == OutboxState::Pending) {
        state.owner_inputs.remove(&payload_ref);
    }
    result
}

async fn run_terminal_effect(
    state: &LLMState,
    engine: CoordinationEngine,
    effect: ExecutionOutboxEffect,
) -> Result<ExecutionOutboxEffect, String> {
    let Some(claim_id) = effect.claim_id.clone() else {
        engine
            .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Dropped)
            .await
            .map_err(|error| error.code().to_owned())?;
        return Err("gate_claim".into());
    };
    let claim = match engine.execution().claim(&claim_id).await {
        Ok(Some(claim)) => claim,
        Ok(None) => {
            engine
                .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Dropped)
                .await
                .map_err(|error| error.code().to_owned())?;
            return Err("gate_claim".into());
        }
        Err(error) => {
            engine
                .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Dropped)
                .await
                .map_err(|finish_error| finish_error.code().to_owned())?;
            return Err(error.code().to_owned());
        }
    };
    let item = match engine.work_item(&effect.work_item_id).await {
        Ok(Some(item)) => item,
        Ok(None) => {
            engine
                .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Dropped)
                .await
                .map_err(|error| error.code().to_owned())?;
            return Err("unknown_work_entity".into());
        }
        Err(error) => {
            engine
                .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Dropped)
                .await
                .map_err(|finish_error| finish_error.code().to_owned())?;
            return Err(error.code().to_owned());
        }
    };
    let instance = claim.agent_instance.clone();
    let capability_requirements = match engine
        .execution_capability_requirements(&item.work_item_id)
        .await
    {
        Ok(requirements) => requirements,
        Err(error) => {
            engine
                .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Dropped)
                .await
                .map_err(|error| error.code().to_owned())?;
            return Err(error.code().to_owned());
        }
    };
    let Some((domain, writer, alive, fg_fd)) =
        state.terminal_writers.write_domain(&instance.pane_id)
    else {
        engine
            .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Dropped)
            .await
            .map_err(|error| error.code().to_owned())?;
        return Err("unknown_instance".into());
    };
    let continuation = effect
        .payload_ref
        .starts_with(kaya_core::coordination::owner_input::OWNER_INPUT_PREFIX);
    let continuation_mode =
        kaya_core::coordination::owner_input::parse_owner_input_ref(&effect.payload_ref)
            .map(|(mode, _)| mode);
    let body_result = terminal_effect_body(&engine, &state.owner_inputs, &effect).await;
    let body = match body_result {
        Ok(body)
            if kaya_core::coordination::payload::execution_body_is_safe(
                &body,
                Some(&capability_requirements),
            ) =>
        {
            body.into_bytes()
        }
        result => {
            state.owner_inputs.remove(&effect.payload_ref);
            engine
                .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Dropped)
                .await
                .map_err(|error| error.code().to_owned())?;
            return Err(result.err().unwrap_or_else(|| "gate_payload".to_owned()));
        }
    };
    let mut readiness = DispatchReadiness::new(
        &effect.effect_id,
        &claim_id,
        instance.clone(),
        domain.clone(),
        writer.clone(),
        state.terminal_writers.clone(),
        state.terminal_history.clone(),
        state.agent_state_registry.clone(),
        std::sync::Arc::new(kaya_core::agents::catalog::load_catalog()),
        &body,
    );
    let grants = state.control_grants.clone();
    let registry = state.agent_state_registry.clone();
    let coding = state.coordination_coding_mode.clone();
    let login_access = state.coordination_login_access.clone();
    let catalog = std::sync::Arc::new(kaya_core::agents::catalog::load_catalog());
    let gate_engine = engine.clone();
    let gate_effect_id = effect.effect_id.clone();
    let write_claim_id = claim_id.clone();
    let handle = tokio::runtime::Handle::current();
    let outcome = tokio::task::spawn_blocking(move || {
        let admit = readiness.os_admitter();
        let mut gate = |checkpoint| {
            let latest = std::cell::RefCell::new(None::<(ExecutionGateFacts, i32)>);
            complete_terminal_checkpoint(
                &mut readiness,
                checkpoint,
                |ready| {
                    handle
                        .block_on(gate_engine.sync_observed_registry(&registry))
                        .map_err(|error| error.code().to_owned())?;
                    ready.verify(checkpoint)?;
                    if checkpoint == ExecutionGateCheckpoint::BodyWrite {
                        ready.arm_owned_phase(
                            &gate_engine,
                            &handle,
                            effect.kind,
                            effect
                                .claim_revision
                                .ok_or_else(|| "gate_claim".to_owned())?,
                        )?;
                    }
                    // 先固定授权PID，再用同轮完整native采样证明它仍是原实例。
                    let pid = grants
                        .lock()
                        .map_err(|_| "work_write_denied".to_owned())?
                        .get(&instance.pane_id)
                        .filter(|grant| grant.agent_id == instance.agent_id)
                        .map(|grant| grant.pid)
                        .ok_or_else(|| "work_write_denied".to_owned())?;
                    let mut facts = terminal_gate_facts(
                        &fg_fd,
                        &catalog,
                        &grants,
                        &registry,
                        &coding,
                        login_access.as_ref(),
                        &alive,
                        &instance,
                    );
                    let model_catalog =
                        crate::agent_model_sync::coordination_model_catalog_snapshot(&gate_engine)
                            .map_err(|_| "work_write_denied".to_owned())?;
                    let capability_permit = handle
                        .block_on(gate_engine.execution_capability_permit(
                            &capability_requirements,
                            &instance,
                            &registry,
                            chrono::Utc::now(),
                            model_catalog,
                        ))
                        .map_err(|error| error.code().to_owned())?;
                    facts.capabilities_valid = true;
                    ready.set_capability_permit(capability_permit);
                    verify_terminal_runtime_facts(&facts, &instance)?;
                    *latest.borrow_mut() = Some((facts, pid));
                    Ok(())
                },
                || {
                    handle.block_on(check_terminal_execution_gate(
                        &gate_engine,
                        &registry,
                        &instance,
                        &gate_effect_id,
                        checkpoint,
                        || {
                            latest
                                .borrow()
                                .as_ref()
                                .map(|value| value.0.clone())
                                .unwrap_or(ExecutionGateFacts {
                                    coding_enabled: false,
                                    tab_grant_valid: false,
                                    capabilities_valid: false,
                                    target_alive: false,
                                    target_generation: None,
                                })
                        },
                    ))
                },
                || {
                    let prepared = latest.borrow();
                    let (_, pid) = prepared
                        .as_ref()
                        .ok_or_else(|| "unknown_instance".to_owned())?;
                    verify_terminal_native_identity(&fg_fd, &catalog, &instance, *pid)?;
                    if !coding.load(std::sync::atomic::Ordering::SeqCst)
                        || !login_access()
                        || !alive.load(std::sync::atomic::Ordering::SeqCst)
                        || !control_grants::is_granted_nowait(
                            &grants,
                            &instance.pane_id,
                            &instance.agent_id,
                            *pid,
                        )
                    {
                        return Err("work_write_denied".into());
                    }
                    Ok(())
                },
            )
        };
        gate(ExecutionGateCheckpoint::QueueHead)
            .map_err(|code| WriteFailure::before(code))
            .and_then(|()| {
                write_terminal_body_and_commit_with_admission(
                    &instance.pane_id,
                    Some(&write_claim_id),
                    domain,
                    writer,
                    body,
                    std::time::Duration::from_millis(500),
                    gate,
                    || {
                        if continuation_mode == Some(kaya_core::coordination::owner_input::OwnerContinuationMode::AppendExisting) {
                            // 已是原Running执行，不做Reserved迁移、不换Claim/Assignment/epoch。
                            return Ok(());
                        }
                        handle
                            .block_on(
                                gate_engine.execution().mark_running(
                                    &write_claim_id,
                                    effect
                                        .claim_revision
                                        .ok_or_else(|| "gate_claim".to_owned())?,
                                ),
                            )
                            .map(|_| ())
                            .map_err(|error| error.code().to_owned())
                    },
                    admit,
                )
            })
    })
    .await;
    match outcome {
        Ok(Ok(())) => {
            state.owner_inputs.remove(&effect.payload_ref);
            engine
                .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Done)
                .await
                .map_err(|error| error.code().to_owned())
        }
        Ok(Err(failure)) => {
            if continuation && failure.retryable_before_write() {
                let expected = effect.clone();
                // 只有零OS尝试可留在原FIFO；等待新鲜事件再次触发tick，不创建紧密重试循环。
                match engine.store().defer_owner_input(expected).await {
                    Ok(pending) => return Ok(pending),
                    Err(error) => {
                        engine
                            .finish_execution_effect(
                                &effect.effect_id,
                                effect.attempt,
                                OutboxState::Dropped,
                            )
                            .await
                            .map_err(|error| error.code().to_owned())?;
                        return Err(error.code().to_owned());
                    }
                }
            }
            state.owner_inputs.remove(&effect.payload_ref);
            let state = if failure.after_write {
                OutboxState::Ambiguous
            } else {
                OutboxState::Dropped
            };
            engine
                .finish_execution_effect(&effect.effect_id, effect.attempt, state)
                .await
                .map_err(|error| error.code().to_owned())?;
            Err(failure.code)
        }
        Err(_) => {
            state.owner_inputs.remove(&effect.payload_ref);
            engine
                .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Ambiguous)
                .await
                .map_err(|error| error.code().to_owned())?;
            Err("execution_state_unknown".into())
        }
    }
}

/// continuation缺文时绝不回退原计划，普通派发仍只从批准计划生成。
async fn terminal_effect_body(
    engine: &CoordinationEngine,
    inputs: &kaya_core::coordination::owner_input::OwnerInputVault,
    effect: &ExecutionOutboxEffect,
) -> Result<String, String> {
    if effect
        .payload_ref
        .starts_with(kaya_core::coordination::owner_input::OWNER_INPUT_PREFIX)
    {
        inputs
            .body(&effect.payload_ref)
            .ok_or_else(|| "owner_input_unavailable".to_owned())
    } else {
        engine
            .execution_payload(
                &effect.work_item_id,
                effect.work_revision,
                effect.dependency_fingerprint.clone(),
            )
            .await
            .map_err(|error| error.code().to_owned())
    }
}

async fn check_terminal_execution_gate(
    engine: &CoordinationEngine,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    instance: &AgentInstanceKey,
    effect_id: &str,
    checkpoint: ExecutionGateCheckpoint,
    facts: impl FnOnce() -> ExecutionGateFacts,
) -> Result<kaya_core::coordination::work_store::GateReceipt, String> {
    // watcher内存可能领先异步observation；每个写检查点先收敛全机占用再裁决。
    engine
        .sync_observed_registry(registry)
        .await
        .map_err(|error| error.code().to_owned())?;
    let receipt = engine
        .check_current_execution_gate(effect_id, checkpoint, facts(), instance, registry)
        .await
        .map_err(|error| error.code().to_owned())?;
    // actor等待期间可能开始新采样；最终本机复核不能只信同步前的快照。
    let current = registry
        .try_lock()
        .ok_or_else(|| "unknown_instance".to_owned())?;
    let entry = current
        .get(&instance.pane_id)
        .ok_or_else(|| "unknown_instance".to_owned())?;
    if entry.agent_id != instance.agent_id
        || !entry.observed_instance_checked
        || entry.observed_instance_generation.as_deref() != Some(instance.generation.as_str())
        || entry.state == AgentRunState::Exited
        || !entry.try_safety_observation_ready()
        || current
            .values()
            .any(|entry| !entry.try_safety_observation_ready())
    {
        return Err("unknown_instance".into());
    }
    Ok(receipt)
}

#[derive(Debug)]
pub(crate) struct WriteFailure {
    pub(crate) code: String,
    pub(crate) after_write: bool,
}

impl WriteFailure {
    /// 仅已证明零 OS 尝试的暂忙可重试；本机和 peer 共用同一判定。
    pub(crate) fn retryable_before_write(&self) -> bool {
        !self.after_write
            && matches!(
                self.code.as_str(),
                "execution_state_unknown"
                    | "execution_conflict"
                    | "pane_write_busy"
                    | "execution_domain_busy"
            )
    }

    pub(crate) fn before(code: String) -> Self {
        Self {
            code,
            after_write: false,
        }
    }

    fn after(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            after_write: true,
        }
    }
}

/// 有字节可能进入输入缓冲后，任何错误或 unwind 都先隔离原域，再释放租约。
struct PartialDispatchInput {
    domain: std::sync::Arc<PaneWriteDomain>,
    armed: bool,
}

impl Drop for PartialDispatchInput {
    fn drop(&mut self) {
        if self.armed {
            self.domain.quarantine_user_input();
        }
    }
}

#[cfg(test)]
pub(crate) fn write_terminal_body(
    pane_id: &str,
    register_claim: Option<&str>,
    domain: std::sync::Arc<PaneWriteDomain>,
    writer: SharedWriter,
    body: Vec<u8>,
    submit_delay: std::time::Duration,
    gate: impl FnMut(ExecutionGateCheckpoint) -> Result<(), String>,
) -> Result<(), WriteFailure> {
    write_terminal_body_and_commit(
        pane_id,
        register_claim,
        domain,
        writer,
        body,
        submit_delay,
        gate,
        || Ok(()),
    )
}

/// CR真实完成与Running结算仍在同一原域内，防止后台观测抢先误归属为独立工作。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_terminal_body_and_commit(
    pane_id: &str,
    register_claim: Option<&str>,
    domain: std::sync::Arc<PaneWriteDomain>,
    writer: SharedWriter,
    body: Vec<u8>,
    submit_delay: std::time::Duration,
    gate: impl FnMut(ExecutionGateCheckpoint) -> Result<(), String>,
    commit: impl FnMut() -> Result<(), String>,
) -> Result<(), WriteFailure> {
    write_terminal_body_and_commit_with_admission(
        pane_id,
        register_claim,
        domain,
        writer,
        body,
        submit_delay,
        gate,
        commit,
        |_| Ok(()),
    )
}

/// 只有末端撤票成功后才能发布本次实际OS尝试；gate成功自身不激活输入phase。
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_terminal_body_and_commit_with_admission(
    pane_id: &str,
    register_claim: Option<&str>,
    domain: std::sync::Arc<PaneWriteDomain>,
    writer: SharedWriter,
    body: Vec<u8>,
    submit_delay: std::time::Duration,
    mut gate: impl FnMut(ExecutionGateCheckpoint) -> Result<(), String>,
    mut commit: impl FnMut() -> Result<(), String>,
    mut admitted: impl FnMut(ExecutionGateCheckpoint) -> Result<(), String>,
) -> Result<(), WriteFailure> {
    let _guard = domain
        .acquire_until(std::time::Instant::now() + std::time::Duration::from_secs(5))
        .map_err(|_| WriteFailure::before("execution_domain_busy".into()))?;
    let mut partial = PartialDispatchInput {
        domain: domain.clone(),
        armed: false,
    };
    gate(ExecutionGateCheckpoint::PaneBound).map_err(WriteFailure::before)?;
    {
        use std::io::Write as _;
        let mut writer = writer.lock();
        // 原域登记只绑定后续IO证据，不表示已写入；它的共享锁等待必须先于最终闸。
        if let Some(claim_id) = register_claim {
            kaya_core::coordination::managed_exit::register_managed_execution_domain(
                claim_id,
                domain.clone(),
            );
        }
        // writer锁的等待同样不能跨过最终正文闸。
        gate(ExecutionGateCheckpoint::BodyWrite).map_err(WriteFailure::before)?;
        if !body.is_empty() {
            // 最后许可之后只允许无等待撤票；竞争时绝不跳过旧票继续交付字节。
            kaya_core::remote::peer_agent_access::waiting_tickets()
                .try_lock()
                .map_err(|_| WriteFailure::before("execution_domain_busy".into()))?
                .retire_for_input(pane_id, None);
            admitted(ExecutionGateCheckpoint::BodyWrite).map_err(WriteFailure::before)?;
            partial.armed = true;
            #[cfg(feature = "isolated-test")]
            let body_res = {
                kaya_core::g2_safety_audit::record_non_pty_effect(
                    kaya_core::g2_safety_audit::NonPtyEffectKind::CoordinationWrite,
                );
                kaya_core::g2_safety_audit::with_pty_write_attribution(
                    kaya_core::g2_safety_audit::PtyWriteAttribution {
                        source: kaya_core::g2_safety_audit::AuditWriteSource::Coordination,
                        identity_verified: true,
                        target_generation: None,
                    },
                    || writer.write_all(&body).and_then(|()| writer.flush()),
                )
            };
            #[cfg(not(feature = "isolated-test"))]
            let body_res = writer.write_all(&body).and_then(|()| writer.flush());
            body_res.map_err(|_| WriteFailure::after("execution_io_ambiguous"))?;
            std::thread::sleep(submit_delay);
        }
        gate(ExecutionGateCheckpoint::SubmitWrite).map_err(WriteFailure::after)?;
        kaya_core::remote::peer_agent_access::waiting_tickets()
            .try_lock()
            .map_err(|_| {
                if partial.armed {
                    WriteFailure::after("execution_domain_busy")
                } else {
                    WriteFailure::before("execution_domain_busy".into())
                }
            })?
            .retire_for_input(pane_id, None);
        admitted(ExecutionGateCheckpoint::SubmitWrite).map_err(|code| {
            if partial.armed {
                WriteFailure::after(code)
            } else {
                WriteFailure::before(code)
            }
        })?;
        partial.armed = true;
        #[cfg(feature = "isolated-test")]
        let submit_res = {
            kaya_core::g2_safety_audit::record_non_pty_effect(
                kaya_core::g2_safety_audit::NonPtyEffectKind::CoordinationWrite,
            );
            kaya_core::g2_safety_audit::with_pty_write_attribution(
                kaya_core::g2_safety_audit::PtyWriteAttribution {
                    source: kaya_core::g2_safety_audit::AuditWriteSource::Coordination,
                    identity_verified: true,
                    target_generation: None,
                },
                || writer.write_all(b"\r").and_then(|()| writer.flush()),
            )
        };
        #[cfg(not(feature = "isolated-test"))]
        let submit_res = writer.write_all(b"\r").and_then(|()| writer.flush());
        submit_res.map_err(|_| WriteFailure::after("execution_io_ambiguous"))?;
        commit().map_err(WriteFailure::after)?;
    }
    partial.armed = false;
    Ok(())
}

/// 最后actor之后的真实OS复核。期间不读数据库或等待前端/registry锁。
pub(crate) fn verify_terminal_native_identity(
    fg_fd: &FgDetectFd,
    catalog: &Catalog,
    instance: &AgentInstanceKey,
    granted_pid: i32,
) -> Result<(), String> {
    let before = kaya_core::agents::instance::input_instance_for_fd(fg_fd, catalog);
    let detected = kaya_core::agents::running::foreground_agent_outcome(fg_fd, catalog);
    let after = kaya_core::agents::instance::input_instance_for_fd(fg_fd, catalog);
    let identity = before
        .filter(|identity| identity.pid > 0 && identity.started_at > 0 && after == Some(*identity));
    let valid = identity.is_some_and(|identity| identity.generation() == instance.generation)
        && matches!(detected, DetectOutcome::Agent(ref agent)
            if agent.agent_id == instance.agent_id && agent.pid > 0 && agent.pid == granted_pid
                && catalog.supports_programmatic_input(&agent.agent_id));
    #[cfg(windows)]
    let valid = valid && identity.is_some_and(|identity| identity.pid == granted_pid);
    if valid {
        Ok(())
    } else {
        Err("unknown_instance".into())
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn terminal_gate_facts(
    fg_fd: &FgDetectFd,
    catalog: &Catalog,
    grants: &control_grants::ControlGrantStore,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    coding: &std::sync::atomic::AtomicBool,
    login_access: &(dyn Fn() -> bool + Send + Sync),
    alive: &std::sync::atomic::AtomicBool,
    instance: &AgentInstanceKey,
) -> ExecutionGateFacts {
    let before = kaya_core::agents::instance::input_instance_for_fd(fg_fd, catalog);
    let detected = match kaya_core::agents::running::foreground_agent_outcome(fg_fd, catalog) {
        DetectOutcome::Agent(agent) if catalog.supports_programmatic_input(&agent.agent_id) => {
            Some(agent)
        }
        _ => None,
    };
    let after = kaya_core::agents::instance::input_instance_for_fd(fg_fd, catalog);
    let mut facts = terminal_gate_facts_sampled(
        grants,
        registry,
        coding,
        alive,
        instance,
        TerminalGateNativeSample {
            detected,
            before,
            after,
        },
    );
    facts.coding_enabled &= login_access();
    facts
}

struct TerminalGateNativeSample {
    detected: Option<kaya_core::agents::running::RunningAgent>,
    before: Option<kaya_core::agents::instance::InstanceIdentity>,
    after: Option<kaya_core::agents::instance::InstanceIdentity>,
}

fn terminal_gate_facts_sampled(
    grants: &control_grants::ControlGrantStore,
    registry: &kaya_core::agents::state_registry::AgentStateRegistry,
    coding: &std::sync::atomic::AtomicBool,
    alive: &std::sync::atomic::AtomicBool,
    instance: &AgentInstanceKey,
    sample: TerminalGateNativeSample,
) -> ExecutionGateFacts {
    let detected = sample
        .detected
        .filter(|agent| agent.agent_id == instance.agent_id && agent.pid > 0);
    // 两侧原生采样包住Agent识别，防止采样期间换前台；未知/零启动时间绝不回落watcher。
    let native = sample.before.filter(|identity| {
        identity.pid > 0 && identity.started_at > 0 && sample.after == Some(*identity)
    });
    #[cfg(windows)]
    let native = native.filter(|identity| {
        detected
            .as_ref()
            .is_some_and(|agent| agent.pid == identity.pid)
    });
    let target_generation = native.map(|identity| identity.generation());
    let native_matches = target_generation.as_deref() == Some(instance.generation.as_str());
    let watcher = entry_snapshot(registry, &instance.pane_id);
    let watcher_identity = watcher.as_ref().is_some_and(|entry| {
        entry.agent_id == instance.agent_id
            && entry.state != AgentRunState::Exited
            && entry.observed_instance_checked
            && entry.observed_instance_generation.as_deref() == Some(instance.generation.as_str())
    });
    let tab_grant_valid = native_matches
        && detected.as_ref().is_some_and(|agent| {
            control_grants::is_granted(grants, &instance.pane_id, &agent.agent_id, agent.pid)
        });
    ExecutionGateFacts {
        coding_enabled: coding.load(std::sync::atomic::Ordering::SeqCst),
        tab_grant_valid,
        capabilities_valid: true,
        target_alive: detected.is_some()
            && native_matches
            && watcher_identity
            && alive.load(std::sync::atomic::Ordering::SeqCst),
        target_generation,
    }
}

pub(crate) fn verify_terminal_runtime_facts(
    facts: &ExecutionGateFacts,
    instance: &AgentInstanceKey,
) -> Result<(), String> {
    if !facts.target_alive
        || facts.target_generation.as_deref() != Some(instance.generation.as_str())
    {
        return Err(
            kaya_core::coordination::work_store::CoordinationError::UnknownInstance
                .code()
                .to_owned(),
        );
    }
    if !facts.coding_enabled || !facts.tab_grant_valid {
        return Err(
            kaya_core::coordination::work_store::CoordinationError::WorkWriteDenied
                .code()
                .to_owned(),
        );
    }
    Ok(())
}

fn coordination(state: &LLMState) -> Result<CoordinationEngine, String> {
    state
        .coordination
        .clone()
        .ok_or_else(|| "coordination_unavailable".into())
}

async fn current_project(
    state: &LLMState,
    args: &ProjectInstanceArgs,
) -> Result<(CoordinationEngine, Project), String> {
    let engine = coordination(state)?;
    let entry = entry_snapshot(&state.agent_state_registry, &args.tab_id)
        .filter(|entry| entry.agent_id == args.agent_id && entry.state != AgentRunState::Exited)
        .ok_or_else(|| "unknown_instance".to_owned())?;
    if !entry.observed_instance_checked
        || entry.observed_instance_generation.as_deref() != Some(args.generation.as_str())
        || args.generation.is_empty()
    {
        return Err("unknown_instance".into());
    }
    let cwd = entry
        .cwd
        .filter(|cwd| !cwd.trim().is_empty())
        .ok_or_else(|| "unknown_project".to_owned())?;
    let project = if let Some(project) = engine
        .projects()
        .enrolled_project_for_cwd(std::path::Path::new(&cwd))
    {
        project
    } else {
        // 用户尚未接入的目录仍可先展示 metadata，再由显式操作接入。
        engine
            .ensure_project(&cwd)
            .await
            .map_err(|error| error.code().to_owned())?
    };
    Ok((engine, project))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn coordination_coding_mode_requires_login_enable_and_always_allows_disable() {
        use crate::auth_state::{EntitlementSnapshot, Plan, Status};
        use crate::auth_tauri::AuthState;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tauri::Manager;
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let auth = app.state::<AuthState>();
        let flag = AtomicBool::new(false);
        let requests = std::sync::Mutex::new(0);
        assert_eq!(
            set_coordination_coding_mode(&flag, true, &auth, &requests).await,
            Err("entitlement: not logged in".into())
        );
        assert!(!flag.load(Ordering::SeqCst));
        // 已登录、但 trial 已过期(has_access=false、试用时间已过)按登录门放行。
        let now = chrono::Utc::now();
        *auth.snapshot.write().await = Some(EntitlementSnapshot {
            user_id: "usr_gate".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: Plan::Trial,
            status: Status::Expired,
            has_access: false,
            trial_started_at: Some(now - chrono::Duration::days(10)),
            trial_expires_at: Some(now - chrono::Duration::days(3)),
            subscription_expires_at: None,
            verified_at: now,
        });
        set_coordination_coding_mode(&flag, true, &auth, &requests)
            .await
            .unwrap();
        assert!(flag.load(Ordering::SeqCst));
        // cancelled 登录快照同样不拒绝。
        let mut cancelled = logged_in_snapshot();
        cancelled.status = Status::Cancelled;
        cancelled.has_access = false;
        cancelled.subscription_expires_at = None;
        *auth.snapshot.write().await = Some(cancelled);
        set_coordination_coding_mode(&flag, true, &auth, &requests)
            .await
            .unwrap();
        assert!(flag.load(Ordering::SeqCst));
        // 登出后关闭永远放行。
        *auth.snapshot.write().await = None;
        set_coordination_coding_mode(&flag, false, &auth, &requests)
            .await
            .unwrap();
        assert!(!flag.load(Ordering::SeqCst));
    }

    fn logged_in_snapshot() -> crate::auth_state::EntitlementSnapshot {
        let now = chrono::Utc::now();
        crate::auth_state::EntitlementSnapshot {
            user_id: "usr_gate".into(),
            provider: "wechat".into(),
            nickname: None,
            email: None,
            plan: crate::auth_state::Plan::Monthly,
            status: crate::auth_state::Status::Active,
            has_access: true,
            trial_started_at: None,
            trial_expires_at: None,
            subscription_expires_at: Some(now + chrono::Duration::days(5)),
            verified_at: now,
        }
    }

    fn expired_trial_snapshot() -> crate::auth_state::EntitlementSnapshot {
        let now = chrono::Utc::now();
        let mut snapshot = logged_in_snapshot();
        snapshot.plan = crate::auth_state::Plan::Trial;
        snapshot.status = crate::auth_state::Status::Expired;
        snapshot.has_access = false;
        snapshot.subscription_expires_at = None;
        snapshot.trial_started_at = Some(now - chrono::Duration::days(10));
        snapshot.trial_expires_at = Some(now - chrono::Duration::days(3));
        snapshot
    }

    #[tokio::test]
    async fn later_disable_fences_an_enable_waiting_on_auth_snapshot() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tauri::Manager;
        let app = tauri::test::mock_app();
        app.manage(crate::auth_tauri::AuthState::new(false));
        let auth = app.state::<crate::auth_tauri::AuthState>();
        *auth.snapshot.write().await = Some(logged_in_snapshot());
        let held_snapshot = auth.snapshot.write().await;
        let flag = AtomicBool::new(false);
        let requests = std::sync::Mutex::new(0);
        let pending = set_coordination_coding_mode(&flag, true, &auth, &requests);
        tokio::pin!(pending);
        assert!(futures::poll!(pending.as_mut()).is_pending());
        set_coordination_coding_mode(&flag, false, &auth, &requests)
            .await
            .unwrap();
        assert!(!flag.load(Ordering::SeqCst));
        drop(held_snapshot);
        pending.await.unwrap();
        assert!(!flag.load(Ordering::SeqCst), "迟到开启不能覆盖较新的关闭");
    }

    #[tokio::test]
    async fn login_probe_never_pairs_old_coding_with_a_new_login_snapshot() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let snapshot = Arc::new(tokio::sync::RwLock::new(Some(logged_in_snapshot())));
        let flag = Arc::new(AtomicBool::new(true));
        let login = coordination_login_access_probe(
            snapshot.clone(),
            flag.clone(),
            Arc::new(std::sync::Mutex::new(0)),
        );
        let earlier_coding = flag.load(Ordering::SeqCst);
        // 原生采样读过旧总闸后，登出撤权并重新登录；期间没有另一次Gate。
        *snapshot.write().await = None;
        flag.store(false, Ordering::SeqCst);
        *snapshot.write().await = Some(logged_in_snapshot());
        assert!(
            !(earlier_coding && login()),
            "不能将旧总闸与新登录快照拼接成许可"
        );
    }

    #[tokio::test]
    async fn login_probe_keeps_permission_for_expired_or_cancelled_snapshots() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let snapshot = Arc::new(tokio::sync::RwLock::new(Some(expired_trial_snapshot())));
        let flag = Arc::new(AtomicBool::new(true));
        let requests = Arc::new(std::sync::Mutex::new(0_u64));
        let login =
            coordination_login_access_probe(snapshot.clone(), flag.clone(), requests.clone());
        assert!(login(), "已登录、过期 trial 保持登录许可");
        let mut cancelled = logged_in_snapshot();
        cancelled.status = crate::auth_state::Status::Cancelled;
        cancelled.has_access = false;
        cancelled.subscription_expires_at = None;
        *snapshot.write().await = Some(cancelled);
        assert!(login(), "cancelled 登录快照保持登录许可");
        assert_eq!(*requests.lock().unwrap(), 0, "登录许可不递增 revision");
        assert!(flag.load(Ordering::SeqCst), "登录许可不关闭 Coding 位");
    }

    #[tokio::test]
    async fn login_probe_revokes_when_snapshot_is_none() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let snapshot = Arc::new(tokio::sync::RwLock::new(Some(logged_in_snapshot())));
        let flag = Arc::new(AtomicBool::new(true));
        let requests = Arc::new(std::sync::Mutex::new(0_u64));
        let login =
            coordination_login_access_probe(snapshot.clone(), flag.clone(), requests.clone());
        assert!(login());
        *snapshot.write().await = None;
        assert!(!login(), "登出后 probe 拒绝");
        assert_eq!(
            *requests.lock().unwrap(),
            1,
            "未登录时递增 revision、关闭 Coding"
        );
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn login_probe_denies_while_snapshot_lock_is_held() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let snapshot = Arc::new(tokio::sync::RwLock::new(Some(logged_in_snapshot())));
        let flag = Arc::new(AtomicBool::new(true));
        let requests = Arc::new(std::sync::Mutex::new(0_u64));
        let login =
            coordination_login_access_probe(snapshot.clone(), flag.clone(), requests.clone());
        let _held = snapshot.write().await;
        assert!(!login(), "快照写锁竞争中保守拒绝");
        assert!(flag.load(Ordering::SeqCst), "锁竞争不清 Coding 位");
        assert_eq!(*requests.lock().unwrap(), 0, "锁竞争不递增 revision");
    }

    #[tokio::test]
    async fn logout_and_account_change_revoke_but_same_account_subscription_change_keeps_coding() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        use tauri::Manager;
        let app = tauri::test::mock_app();
        app.manage(crate::auth_tauri::AuthState::new(false));
        let auth = app.state::<crate::auth_tauri::AuthState>();
        let flag = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(std::sync::Mutex::new(0_u64));
        let revocations = Arc::new(std::sync::Mutex::new(0_u32));
        let revoked_flag = flag.clone();
        let revoked_requests = requests.clone();
        let revoked_count = revocations.clone();
        auth.set_coordination_revoker(Arc::new(move || {
            *revoked_count.lock().unwrap() += 1;
            let mut revision = revoked_requests.lock().unwrap();
            *revision += 1;
            revoked_flag.store(false, Ordering::SeqCst);
        }));
        auth.replace_snapshot(Some(logged_in_snapshot())).await;
        set_coordination_coding_mode(&flag, true, &auth, &requests)
            .await
            .unwrap();
        assert!(flag.load(Ordering::SeqCst));
        // 同账号订阅失效(trial 过期 / cancelled)不撤权。
        auth.replace_snapshot(Some(expired_trial_snapshot())).await;
        assert!(
            flag.load(Ordering::SeqCst),
            "同账号订阅失效不撤 Coding 授权"
        );
        let mut cancelled = logged_in_snapshot();
        cancelled.status = crate::auth_state::Status::Cancelled;
        cancelled.has_access = false;
        cancelled.subscription_expires_at = None;
        auth.replace_snapshot(Some(cancelled)).await;
        assert!(
            flag.load(Ordering::SeqCst),
            "同账号 cancelled 不撤 Coding 授权"
        );
        assert_eq!(*revocations.lock().unwrap(), 0);
        // 登出撤权；重新登录不自动恢复旧 Coding。
        auth.replace_snapshot(None).await;
        assert!(!flag.load(Ordering::SeqCst));
        assert_eq!(*revocations.lock().unwrap(), 1);
        auth.replace_snapshot(Some(logged_in_snapshot())).await;
        assert!(
            !flag.load(Ordering::SeqCst),
            "重新登录不自动恢复旧 Coding 授权"
        );
        assert_eq!(*revocations.lock().unwrap(), 1);
        // 同账号换 provider 撤权;再换回(provider 再次变化)同样撤权。
        set_coordination_coding_mode(&flag, true, &auth, &requests)
            .await
            .unwrap();
        let mut provider_changed = logged_in_snapshot();
        provider_changed.provider = "apple".into();
        auth.replace_snapshot(Some(provider_changed)).await;
        assert!(!flag.load(Ordering::SeqCst), "同账号换 provider 撤权");
        assert_eq!(*revocations.lock().unwrap(), 2);
        auth.replace_snapshot(Some(logged_in_snapshot())).await;
        assert!(
            !flag.load(Ordering::SeqCst),
            "provider 换回也是账号标识变化,同样撤权"
        );
        assert_eq!(*revocations.lock().unwrap(), 3);
        // 换账号同样撤权。
        set_coordination_coding_mode(&flag, true, &auth, &requests)
            .await
            .unwrap();
        let mut user_changed = logged_in_snapshot();
        user_changed.user_id = "usr_other".into();
        auth.replace_snapshot(Some(user_changed)).await;
        assert!(!flag.load(Ordering::SeqCst), "换账号撤权");
        assert_eq!(*revocations.lock().unwrap(), 4);
    }

    #[tokio::test]
    async fn logout_blocks_new_body_and_submit_even_if_coding_flag_was_true() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::logout_blocks_new_body_and_submit_even_if_coding_flag_was_true",
        ) {
            return;
        }
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let snapshot = Arc::new(tokio::sync::RwLock::new(Some(logged_in_snapshot())));
        let flag = Arc::new(AtomicBool::new(true));
        let requests = Arc::new(std::sync::Mutex::new(0));
        let login = coordination_login_access_probe(snapshot.clone(), flag.clone(), requests);
        let (writer, buffer) = writer();
        let domain = PaneWriteDomain::new();
        let result = write_terminal_body(
            "login-loss",
            None,
            domain.clone(),
            writer.clone(),
            b"goal".to_vec(),
            std::time::Duration::ZERO,
            |checkpoint| {
                if !flag.load(Ordering::SeqCst) || !login() {
                    return Err("work_write_denied".into());
                }
                if checkpoint == ExecutionGateCheckpoint::BodyWrite {
                    *snapshot.try_write().unwrap() = None;
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(buffer.lock().as_slice(), b"goal", "登出后零后续提交字节");
        let before = buffer.lock().len();
        assert!(write_terminal_body(
            "login-loss-new",
            None,
            PaneWriteDomain::new(),
            writer,
            b"new task".to_vec(),
            std::time::Duration::ZERO,
            |_| {
                if flag.load(Ordering::SeqCst) && login() {
                    Ok(())
                } else {
                    Err("work_write_denied".into())
                }
            }
        )
        .is_err());
        assert_eq!(buffer.lock().len(), before);
        // 重新登录不自动恢复已经撤回的 Coding 授权。
        *snapshot.write().await = Some(logged_in_snapshot());
        assert!(!flag.load(Ordering::SeqCst));
        flag.store(true, Ordering::SeqCst);
        // 登录快照仍在时,订阅自然到期不再拒绝最终写检查。
        snapshot
            .write()
            .await
            .as_mut()
            .unwrap()
            .subscription_expires_at = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
        assert!(login(), "登录快照仍在(订阅自然到期)保持登录许可");
    }

    struct TestWriter(std::sync::Arc<parking_lot::Mutex<Vec<u8>>>);

    struct AdmissionProbeWriter {
        buffer: std::sync::Arc<parking_lot::Mutex<Vec<u8>>>,
        admissions: std::sync::Arc<parking_lot::Mutex<Vec<ExecutionGateCheckpoint>>>,
        writes: std::sync::Arc<parking_lot::Mutex<Vec<ExecutionGateCheckpoint>>>,
    }

    impl std::io::Write for AdmissionProbeWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let checkpoint = if bytes == b"\r" {
                ExecutionGateCheckpoint::SubmitWrite
            } else {
                ExecutionGateCheckpoint::BodyWrite
            };
            let index = self.writes.lock().len();
            if self.admissions.lock().get(index) != Some(&checkpoint) {
                return Err(std::io::Error::other("实际OS写之前必须激活对应attempt"));
            }
            self.writes.lock().push(checkpoint);
            self.buffer.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl std::io::Write for TestWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn writer() -> (SharedWriter, std::sync::Arc<parking_lot::Mutex<Vec<u8>>>) {
        let buffer = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let writer = std::sync::Arc::new(parking_lot::Mutex::new(Box::new(TestWriter(
            buffer.clone(),
        ))
            as Box<dyn std::io::Write + Send>));
        (writer, buffer)
    }

    async fn managed_ticket_lock_policy_change(
        changed_at: ExecutionGateCheckpoint,
        contended: bool,
    ) {
        use kaya_core::coordination::proactivity::{PolicyUpdateCommand, ProactivityMode};
        use kaya_core::remote::peer_agent_access::waiting_tickets;
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                .unwrap();
        let policy = engine.store().proactivity_policy().await.unwrap();
        let version = policy.policy_version.clone();
        let pane = if contended {
            "managed-ticket-lock-contended"
        } else {
            "managed-ticket-lock-clean"
        };
        let gate_registry = kaya_core::agents::state_registry::new_agent_state_registry();
        kaya_core::agents::state_registry::seed(
            &gate_registry,
            pane,
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        kaya_core::agents::state_registry::reconcile_observed_instance(
            &gate_registry,
            pane,
            "claude-code",
            Some("42:100"),
        );
        let gate_target = AgentInstanceKey {
            device_id: engine.device_id().to_owned(),
            pane_id: pane.into(),
            agent_id: "claude-code".into(),
            generation: "42:100".into(),
            native_session_id: None,
        };
        waiting_tickets().lock().unwrap().observe(
            pane,
            "claude-code",
            Some("42:100"),
            Some(("menu", vec![])),
        );
        assert!(
            waiting_tickets()
                .lock()
                .unwrap()
                .projection(pane, "claude-code", "42:100")
                .is_some(),
            "fixture必须有尚未退休的真实菜单票"
        );
        let domain = PaneWriteDomain::new();
        let buffer = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let admissions = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let writes = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let writer: SharedWriter =
            std::sync::Arc::new(parking_lot::Mutex::new(Box::new(AdmissionProbeWriter {
                buffer: buffer.clone(),
                admissions: admissions.clone(),
                writes: writes.clone(),
            })));
        let admitted = admissions.clone();
        let (hold_tx, hold_rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = contended.then(|| {
            std::thread::spawn(move || {
                hold_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                let held = waiting_tickets().lock().unwrap();
                ready_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                drop(held);
            })
        });
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let mut reached_tx = Some(reached_tx);
        let runtime = tokio::runtime::Handle::current();
        let gate_engine = engine.clone();
        let worker_domain = domain.clone();
        let worker = tokio::task::spawn_blocking(move || {
            write_terminal_body_and_commit_with_admission(
                pane,
                None,
                worker_domain,
                writer,
                b"goal".to_vec(),
                std::time::Duration::ZERO,
                |checkpoint| {
                    let receipt = runtime.block_on(async {
                        let current = gate_engine.store().proactivity_policy().await?;
                        if current.policy_version != version {
                            return Err(kaya_core::coordination::work_store::CoordinationError::WorkWriteDenied);
                        }
                        gate_engine.check_legacy_runtime_config_gate(0, gate_target.clone(), &gate_registry).await
                    }).map_err(|error| error.code().to_owned())?;
                    if contended && checkpoint == changed_at {
                        hold_tx.send(()).unwrap();
                        ready_rx
                            .recv_timeout(std::time::Duration::from_secs(10))
                            .unwrap();
                    }
                    if !receipt.is_current() {
                        return Err("work_write_denied".into());
                    }
                    if checkpoint == changed_at {
                        if let Some(reached) = reached_tx.take() {
                            let _ = reached.send(receipt);
                        }
                    }
                    Ok(())
                },
                || Ok(()),
                move |checkpoint| {
                    admitted
                        .try_lock()
                        .ok_or_else(|| "admission_busy".to_owned())?
                        .push(checkpoint);
                    Ok(())
                },
            )
        });
        let receipt = reached_rx.await.unwrap();
        assert!(receipt.is_current(), "最后Gate成功时许可仍有效");
        if contended {
            let updated = engine
                .store()
                .update_proactivity_policy(PolicyUpdateCommand {
                    expected_revision: policy.revision,
                    mode: ProactivityMode::Off,
                    stall_after_ms: policy.stall_after_ms,
                    watchdog_enabled: policy.watchdog_enabled,
                    watchdog_cooldown_ms: policy.watchdog_cooldown_ms,
                })
                .await
                .unwrap();
            assert_ne!(updated.policy_version, policy.policy_version);
            assert!(!receipt.is_current(), "真实Policy提交已撤销原Gate回执");
        }
        if let Some(holder) = holder {
            release_tx.send(()).unwrap();
            holder.join().unwrap();
        }
        let result = worker.await.unwrap();
        let expected_attempts = if !contended {
            vec![
                ExecutionGateCheckpoint::BodyWrite,
                ExecutionGateCheckpoint::SubmitWrite,
            ]
        } else if changed_at == ExecutionGateCheckpoint::SubmitWrite {
            vec![ExecutionGateCheckpoint::BodyWrite]
        } else {
            vec![]
        };
        assert_eq!(
            *admissions.lock(),
            expected_attempts,
            "被票锁拒绝的键不得激活own phase"
        );
        assert_eq!(
            *writes.lock(),
            expected_attempts,
            "admission与实际OS尝试逐笔一致"
        );
        if contended {
            let after_body = changed_at == ExecutionGateCheckpoint::SubmitWrite;
            assert_eq!(
                buffer.lock().as_slice(),
                if after_body {
                    b"goal".as_slice()
                } else {
                    b"".as_slice()
                },
                "Policy撤销后不得继续交付正文或CR"
            );
            let failure = result.expect_err("末端票锁竞争不能等到撤权后继续发字节");
            assert_eq!(failure.after_write, after_body);
            if after_body {
                assert!(
                    domain.enqueue_user(1, false).is_err(),
                    "正文残留必须隔离排队Enter"
                );
            } else {
                assert!(
                    waiting_tickets()
                        .lock()
                        .unwrap()
                        .projection(pane, "claude-code", "42:100")
                        .is_some(),
                    "未写正文不得漏撤或消费菜单票"
                );
            }
        } else {
            result.unwrap();
            assert_eq!(buffer.lock().as_slice(), b"goal\r");
            assert!(waiting_tickets()
                .lock()
                .unwrap()
                .projection(pane, "claude-code", "42:100")
                .is_none());
        }
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn managed_ticket_lock_after_body_gate_never_delivers_after_policy_change() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::managed_ticket_lock_after_body_gate_never_delivers_after_policy_change",
        ) {
            return;
        }
        managed_ticket_lock_policy_change(ExecutionGateCheckpoint::BodyWrite, false).await;
        managed_ticket_lock_policy_change(ExecutionGateCheckpoint::BodyWrite, true).await;
    }

    #[tokio::test]
    async fn managed_ticket_lock_after_submit_gate_never_delivers_after_policy_change() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::managed_ticket_lock_after_submit_gate_never_delivers_after_policy_change",
        ) {
            return;
        }
        managed_ticket_lock_policy_change(ExecutionGateCheckpoint::SubmitWrite, false).await;
        managed_ticket_lock_policy_change(ExecutionGateCheckpoint::SubmitWrite, true).await;
    }

    #[test]
    fn work_reference_selector_rejects_unscoped_and_unknown_fields() {
        let selector: WorkReferencesArgs =
            serde_json::from_value(serde_json::json!({"work_item_id":"wi_1"})).unwrap();
        assert_eq!(selector.work_item_id, "wi_1");
        assert!(serde_json::from_value::<WorkReferencesArgs>(
            serde_json::json!({"workItemId":"wi_1"})
        )
        .is_err());
        assert!(serde_json::from_value::<WorkReferencesArgs>(
            serde_json::json!({"work_item_id":"wi_1","owner":"other"})
        )
        .is_err());
    }

    #[test]
    fn rejected_submit_cancels_queued_enter_until_real_manual_ctrl_c() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::rejected_submit_cancels_queued_enter_until_real_manual_ctrl_c",
        ) {
            return;
        }
        let domain = PaneWriteDomain::new();
        let (writer, buffer) = writer();
        let mut queued = None;
        let result = write_terminal_body(
            "partial-managed",
            None,
            domain.clone(),
            writer.clone(),
            b"goal".to_vec(),
            std::time::Duration::ZERO,
            |checkpoint| {
                if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
                    queued = Some(domain.enqueue_user(1, false).unwrap());
                    return Err("work_write_denied".into());
                }
                Ok(())
            },
        );
        assert!(result.unwrap_err().after_write);
        assert_eq!(buffer.lock().as_slice(), b"goal");
        let mut queued = queued.unwrap();
        assert!(queued
            .acquire_until(std::time::Instant::now() + std::time::Duration::from_millis(10))
            .is_err());
        queued.finish(false);
        assert!(domain.enqueue_user(1, false).is_err());
        // 唯一恢复方式是真正交付本票代际上的独立手动 Ctrl+C。
        let mut recovery = domain.enqueue_user(1, true).unwrap();
        let guard = recovery
            .acquire_until(std::time::Instant::now() + std::time::Duration::from_secs(1))
            .unwrap();
        recovery
            .write_until(
                &writer,
                &[3],
                std::time::Instant::now() + std::time::Duration::from_secs(1),
                "partial-managed",
            )
            .unwrap();
        recovery.finish(true);
        drop(guard);
        let mut fresh = domain.enqueue_user(1, false).unwrap();
        let guard = fresh
            .acquire_until(std::time::Instant::now() + std::time::Duration::from_secs(1))
            .unwrap();
        fresh
            .write_until(
                &writer,
                b"\r",
                std::time::Instant::now() + std::time::Duration::from_secs(1),
                "partial-managed",
            )
            .unwrap();
        fresh.finish(true);
        drop(guard);
        assert_eq!(buffer.lock().as_slice(), b"goal\x03\r");
    }

    #[test]
    fn panic_after_managed_body_quarantines_original_input_domain() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::panic_after_managed_body_quarantines_original_input_domain",
        ) {
            return;
        }
        let domain = PaneWriteDomain::new();
        let (writer, buffer) = writer();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = write_terminal_body(
                "panic-managed",
                None,
                domain.clone(),
                writer,
                b"goal".to_vec(),
                std::time::Duration::ZERO,
                |checkpoint| {
                    if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
                        panic!("submit verification panic");
                    }
                    Ok(())
                },
            );
        }));
        assert!(result.is_err());
        assert_eq!(buffer.lock().as_slice(), b"goal");
        assert!(domain.enqueue_user(1, false).is_err());
    }

    #[test]
    fn managed_body_retires_waiting_ticket_only_at_actual_write() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::managed_body_retires_waiting_ticket_only_at_actual_write",
        ) {
            return;
        }
        use kaya_core::remote::peer_agent_access::waiting_tickets;
        let pane = "managed-ticket-write";
        waiting_tickets().lock().unwrap().observe(
            pane,
            "claude-code",
            Some("42:100"),
            Some(("menu", vec![])),
        );
        let (writer, buffer) = writer();
        write_terminal_body(
            "managed-ticket-write",
            None,
            PaneWriteDomain::new(),
            writer,
            b"goal".to_vec(),
            std::time::Duration::ZERO,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(buffer.lock().as_slice(), b"goal\r");
        assert!(
            waiting_tickets()
                .lock()
                .unwrap()
                .projection(pane, "claude-code", "42:100")
                .is_none(),
            "已实际写入的正文必须同步退休旧菜单票"
        );
    }

    #[test]
    fn managed_denied_body_preserves_waiting_ticket_and_empty_body_retires_at_cr() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::managed_denied_body_preserves_waiting_ticket_and_empty_body_retires_at_cr",
        ) {
            return;
        }
        use kaya_core::remote::peer_agent_access::waiting_tickets;
        for (pane, body, denied, retired) in [
            ("managed-ticket-denied", b"goal".as_slice(), true, false),
            ("managed-ticket-empty", b"".as_slice(), false, true),
        ] {
            waiting_tickets().lock().unwrap().observe(
                pane,
                "claude-code",
                Some("42:100"),
                Some(("menu", vec![])),
            );
            let (writer, buffer) = writer();
            let result = write_terminal_body(
                pane,
                None,
                PaneWriteDomain::new(),
                writer,
                body.to_vec(),
                std::time::Duration::ZERO,
                |checkpoint| {
                    if denied && checkpoint == ExecutionGateCheckpoint::BodyWrite {
                        Err("denied".into())
                    } else {
                        Ok(())
                    }
                },
            );
            assert_eq!(result.is_err(), denied);
            assert_eq!(buffer.lock().is_empty(), denied);
            assert_eq!(
                waiting_tickets()
                    .lock()
                    .unwrap()
                    .projection(pane, "claude-code", "42:100")
                    .is_none(),
                retired
            );
        }
    }

    #[tokio::test]
    async fn owner_continuation_uses_new_input_once_and_keeps_original_claim_at_real_write_boundary(
    ) {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::owner_continuation_uses_new_input_once_and_keeps_original_claim_at_real_write_boundary",
        ) {
            return;
        }
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed, update_registry_cwd,
        };
        use kaya_core::coordination::owner_input::{OwnerContinuationPayload, OwnerInputVault};
        use kaya_core::coordination::router::ThreadWorkContext;
        use kaya_core::coordination::source::{
            Actor, ActorKind, ConsumeEventCommand, DecisionInput, DecisionKind, Disposition, Trust,
        };
        use kaya_core::coordination::work_store::store_router::RouterAdmissionCommand;
        for scenario in [
            "success",
            "missing_body",
            "identity_changed",
            "stopped_before_body",
            "stopped_before_submit",
            "resume_success",
            "resume_missing_body",
            "resume_identity_changed",
            "resume_stopped_before_body",
            "resume_stopped_before_submit",
        ] {
            let resuming = scenario.starts_with("resume_");
            let scenario = scenario.strip_prefix("resume_").unwrap_or(scenario);
            let directory = tempfile::Builder::new()
                .prefix("owner-input-")
                .tempdir_in(if cfg!(target_os = "macos") {
                    PathBuf::from("/private/tmp")
                } else {
                    std::env::temp_dir()
                })
                .unwrap();
            let root = directory.path().join("project");
            std::fs::create_dir_all(root.join("src")).unwrap();
            let (engine, actor) =
                CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
                    .unwrap();
            engine
                .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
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
                "owner-pane",
                "claude-code",
                AgentRunState::Idle,
                String::new(),
                vec![],
                None,
            );
            reconcile_observed_instance(&registry, "owner-pane", "claude-code", Some("42:100"));
            update_registry_cwd(&registry, "owner-pane", root.to_str().unwrap());
            let target = AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "owner-pane".into(),
                agent_id: "claude-code".into(),
                generation: "42:100".into(),
                native_session_id: None,
            };
            let (mandate, item) = engine
                .accept_work(AcceptWorkInput {
                    project_id: project.project_id.clone(),
                    goal_summary: "original goal".into(),
                    acceptance_criteria: vec![
                        AcceptanceCriterion::new("test", "tests pass").unwrap()
                    ],
                    inputs: vec![],
                    declared_write_scope: vec!["src".into()],
                    required_resources: vec![],
                    action_scope: vec![ActionScope::Read, ActionScope::Edit, ActionScope::Dispatch],
                    resource_scope: vec![],
                    policy_version: engine
                        .store()
                        .proactivity_policy()
                        .await
                        .unwrap()
                        .policy_version,
                    expected_writer_epoch: 1,
                })
                .await
                .unwrap();
            let dispatch = engine
                .dispatch_work(
                    &item.work_item_id,
                    target.clone(),
                    item.revision,
                    mandate.revision,
                    &registry,
                )
                .await
                .unwrap();
            let claim = dispatch.claim.unwrap();
            let initial = engine
                .list_execution_effects(Some(&item.work_item_id))
                .await
                .unwrap()
                .into_iter()
                .find(|effect| effect.kind == ExecutionOutboxKind::TerminalWrite)
                .unwrap();
            let initial = engine
                .claim_execution_effect(&initial.effect_id)
                .await
                .unwrap();
            if resuming {
                engine
                    .finish_execution_effect(
                        &initial.effect_id,
                        initial.attempt,
                        OutboxState::Dropped,
                    )
                    .await
                    .unwrap();
                let domain = PaneWriteDomain::new();
                let cancelled = engine
                    .store()
                    .cancel_undelivered_execution(
                        dispatch.reservation.cancellation_request(),
                        Some(domain.acquire().unwrap()),
                        registry.clone(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    cancelled.claim.as_ref().unwrap().release_reason,
                    Some(
                        kaya_core::coordination::execution::ReleaseReason::CancelledBeforeDelivery
                    )
                );
                assert!(engine
                    .store()
                    .settle_execution_cancellation(
                        dispatch.reservation.reservation_id.clone(),
                        cancelled
                    )
                    .await
                    .unwrap());
            } else {
                engine
                    .execution()
                    .mark_running(&claim.claim_id, claim.revision)
                    .await
                    .unwrap();
                engine
                    .finish_execution_effect(&initial.effect_id, initial.attempt, OutboxState::Done)
                    .await
                    .unwrap();
            }
            let item = engine.work_item(&item.work_item_id).await.unwrap().unwrap();
            let context = ThreadWorkContext {
                work_item_id: item.work_item_id.clone(),
                expected_work_revision: item.revision,
                project_scope: vec![project.project_id],
                action_scope: vec![ActionScope::Read, ActionScope::Edit, ActionScope::Dispatch],
            };
            let body = OwnerContinuationPayload::encode(
                &item,
                &context,
                "Add the regression test to the same task",
            )
            .unwrap();
            assert!(!body.contains("original goal"));
            let inputs = OwnerInputVault::default();
            let reference = inputs.stage(body.clone()).unwrap();
            let request = RouterAdmissionCommand {
                event: ConsumeEventCommand {
                    source_id: "desktop-chat:owner-thread".into(),
                    source_event_id: "owner-message-1".into(),
                    cursor_sequence: None,
                    thread_ids: vec!["owner-thread".into()],
                    actor: Actor {
                        kind: ActorKind::User,
                        id: None,
                    },
                    trust: Trust::AuthenticatedUser,
                    payload_ref: "conversation:owner-thread/owner-message-1".into(),
                    observed_at: chrono::Utc::now(),
                    disposition: Disposition::Accepted,
                    decision: DecisionInput {
                        kind: DecisionKind::Accept,
                        reason_code: "chat_admission".into(),
                        policy_version: "old".into(),
                        work_refs: vec![],
                    },
                    outbox: vec![],
                },
                owner_device_id: "device-a".into(),
                context: Some(context),
                payload_bytes: body.len(),
                owner_input: Some(reference.clone()),
            };
            let receipt = engine
                .route_owner_admission(request.clone(), &registry)
                .await
                .unwrap();
            let queued = receipt.continuation.unwrap().effect;
            let item = engine.work_item(&item.work_item_id).await.unwrap().unwrap();
            let claim = engine
                .execution()
                .claim(queued.claim_id.as_deref().unwrap())
                .await
                .unwrap()
                .unwrap();
            let effect = engine
                .claim_execution_effect(&queued.effect_id)
                .await
                .unwrap();
            let (writer, buffer) = writer();
            if scenario == "missing_body" {
                assert_eq!(
                    terminal_effect_body(&engine, &OwnerInputVault::default(), &effect)
                        .await
                        .unwrap_err(),
                    "owner_input_unavailable"
                );
                assert!(buffer.lock().is_empty());
                actor.shutdown().await.unwrap();
                continue;
            }
            let actual_body = terminal_effect_body(&engine, &inputs, &effect)
                .await
                .unwrap();
            assert_eq!(actual_body, body);
            let gate_engine = engine.clone();
            let effect_id = effect.effect_id.clone();
            let work_id = item.work_item_id.clone();
            let handle = tokio::runtime::Handle::current();
            let result = tokio::task::spawn_blocking(move || {
                let mut stopped = false;
                let mut gate = |checkpoint| {
                    if !stopped
                        && ((scenario == "stopped_before_body"
                            && checkpoint == ExecutionGateCheckpoint::BodyWrite)
                            || (scenario == "stopped_before_submit"
                                && checkpoint == ExecutionGateCheckpoint::SubmitWrite))
                    {
                        handle
                            .block_on(gate_engine.stop_work(
                                &work_id,
                                item.revision,
                                Some(mandate.revision),
                            ))
                            .unwrap();
                        stopped = true;
                    }
                    handle
                        .block_on(check_terminal_execution_gate(
                            &gate_engine,
                            &registry,
                            &target,
                            &effect_id,
                            checkpoint,
                            || ExecutionGateFacts {
                                coding_enabled: true,
                                tab_grant_valid: true,
                                capabilities_valid: true,
                                target_alive: true,
                                target_generation: Some(if scenario == "identity_changed" {
                                    "43:100".into()
                                } else {
                                    target.generation.clone()
                                }),
                            },
                        ))
                        .map(|_| ())
                };
                gate(ExecutionGateCheckpoint::QueueHead)
                    .map_err(WriteFailure::before)
                    .and_then(|()| {
                        write_terminal_body_and_commit(
                            "owner-pane",
                            Some(&claim.claim_id),
                            PaneWriteDomain::new(),
                            writer,
                            actual_body.into_bytes(),
                            std::time::Duration::ZERO,
                            &mut gate,
                            || {
                                if resuming {
                                    handle
                                        .block_on(
                                            gate_engine
                                                .execution()
                                                .mark_running(&claim.claim_id, claim.revision),
                                        )
                                        .map(|_| ())
                                        .map_err(|error| error.code().to_owned())
                                } else {
                                    Ok(())
                                }
                            },
                        )
                    })
            })
            .await
            .unwrap();
            if scenario == "success" {
                result.unwrap();
                assert_eq!(buffer.lock().as_slice(), format!("{body}\r").as_bytes());
                engine
                    .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Done)
                    .await
                    .unwrap();
                let duplicate = engine.store().route_admission(request).await.unwrap();
                assert!(duplicate.event.duplicate);
                assert!(engine
                    .claim_execution_effect(&effect.effect_id)
                    .await
                    .is_err());
                assert_eq!(buffer.lock().as_slice(), format!("{body}\r").as_bytes());
                let current = engine
                    .execution()
                    .claim(effect.claim_id.as_deref().unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(current.execution_epoch, effect.execution_epoch.unwrap());
                assert_eq!(
                    current.revision,
                    effect.claim_revision.unwrap() + u64::from(resuming)
                );
            } else {
                let failure = result.unwrap_err();
                let partial = scenario == "stopped_before_submit";
                assert_eq!(failure.after_write, partial);
                assert_eq!(
                    buffer.lock().as_slice(),
                    if partial { body.as_bytes() } else { b"" }
                );
            }
            actor.shutdown().await.unwrap();
        }
    }

    #[test]
    fn owner_input_real_held_domain_retries_only_before_write() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::owner_input_real_held_domain_retries_only_before_write",
        ) {
            return;
        }
        let (writer, buffer) = writer();
        let domain = PaneWriteDomain::new();
        let held = domain.acquire().unwrap();
        let failure = write_terminal_body(
            "owner-busy-test",
            None,
            domain.clone(),
            writer.clone(),
            b"new input".to_vec(),
            std::time::Duration::ZERO,
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(failure.code, "execution_domain_busy");
        assert!(failure.retryable_before_write());
        assert!(buffer.lock().is_empty());
        drop(held);
        write_terminal_body(
            "owner-busy-test",
            None,
            domain,
            writer,
            b"new input".to_vec(),
            std::time::Duration::ZERO,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(buffer.lock().as_slice(), b"new input\r");
        for code in [
            "execution_domain_busy",
            "pane_write_busy",
            "execution_conflict",
            "execution_state_unknown",
        ] {
            assert!(!WriteFailure::after(code).retryable_before_write());
        }
        assert!(!WriteFailure::before("stopped".into()).retryable_before_write());
    }

    #[test]
    fn pane_writer_rechecks_before_body_and_submit() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::pane_writer_rechecks_before_body_and_submit",
        ) {
            return;
        }
        let (writer, buffer) = writer();
        let mut checkpoints = Vec::new();
        write_terminal_body(
            "managed-write-test",
            None,
            PaneWriteDomain::new(),
            writer.clone(),
            b"goal".to_vec(),
            std::time::Duration::ZERO,
            |checkpoint| {
                checkpoints.push(checkpoint);
                Ok(())
            },
        )
        .expect("write");
        assert_eq!(buffer.lock().as_slice(), b"goal\r");
        assert_eq!(
            checkpoints,
            vec![
                ExecutionGateCheckpoint::PaneBound,
                ExecutionGateCheckpoint::BodyWrite,
                ExecutionGateCheckpoint::SubmitWrite,
            ]
        );
    }

    #[test]
    fn managed_writes_are_isolated_from_parent_waiting_ticket_lock() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::managed_writes_are_isolated_from_parent_waiting_ticket_lock",
        ) {
            return;
        }
        let _held = kaya_core::remote::peer_agent_access::waiting_tickets()
            .lock()
            .unwrap();
        pane_writer_rechecks_before_body_and_submit();
        submit_checkpoint_failure_is_ambiguous_after_body();
    }

    #[test]
    fn body_checkpoint_failure_is_zero_write() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::body_checkpoint_failure_is_zero_write",
        ) {
            return;
        }
        let (writer, buffer) = writer();
        let failure = write_terminal_body(
            "managed-write-test",
            None,
            PaneWriteDomain::new(),
            writer.clone(),
            b"goal".to_vec(),
            std::time::Duration::ZERO,
            |checkpoint| {
                if checkpoint == ExecutionGateCheckpoint::BodyWrite {
                    Err("stopped".into())
                } else {
                    Ok(())
                }
            },
        )
        .expect_err("stopped");
        assert!(!failure.after_write);
        assert!(buffer.lock().is_empty());
    }

    #[test]
    fn submit_checkpoint_failure_is_ambiguous_after_body() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::submit_checkpoint_failure_is_ambiguous_after_body",
        ) {
            return;
        }
        let (writer, buffer) = writer();
        let failure = write_terminal_body(
            "managed-write-test",
            None,
            PaneWriteDomain::new(),
            writer.clone(),
            b"goal".to_vec(),
            std::time::Duration::ZERO,
            |checkpoint| {
                if checkpoint == ExecutionGateCheckpoint::SubmitWrite {
                    Err("stopped".into())
                } else {
                    Ok(())
                }
            },
        )
        .expect_err("stopped");
        assert!(failure.after_write);
        assert_eq!(buffer.lock().as_slice(), b"goal");
    }

    #[tokio::test]
    async fn local_gate_syncs_late_observed_registry_before_each_write_checkpoint() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::local_gate_syncs_late_observed_registry_before_each_write_checkpoint",
        ) {
            return;
        }
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed, update_registry_cwd,
            RegistrySink,
        };
        use kaya_core::coordination::execution::ClaimOccupancy;
        use kaya_core::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};
        for changed_at in [
            ExecutionGateCheckpoint::QueueHead,
            ExecutionGateCheckpoint::PaneBound,
            ExecutionGateCheckpoint::BodyWrite,
            ExecutionGateCheckpoint::SubmitWrite,
        ] {
            for state in [
                AgentRunState::Busy,
                AgentRunState::Running,
                AgentRunState::Waiting,
            ] {
                for known_root in [true, false] {
                    let temporary_root = if cfg!(target_os = "macos") {
                        PathBuf::from("/private/tmp")
                    } else {
                        std::env::temp_dir()
                    };
                    let directory = tempfile::Builder::new()
                        .prefix("local-gate-")
                        .tempdir_in(temporary_root)
                        .unwrap();
                    let root = directory.path().join("project");
                    std::fs::create_dir_all(root.join("src")).unwrap();
                    let (engine, actor) = CoordinationEngine::spawn(
                        directory.path().join("work.sqlite"),
                        "device-a".into(),
                    )
                    .unwrap();
                    engine
                        .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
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
                    let target = AgentInstanceKey {
                        device_id: "device-a".into(),
                        pane_id: "pane-a".into(),
                        agent_id: "claude-code".into(),
                        generation: "42:100".into(),
                        native_session_id: None,
                    };
                    let (mandate, item) = engine
                        .accept_work(AcceptWorkInput {
                            project_id: project.project_id,
                            goal_summary: "更新接口".into(),
                            acceptance_criteria: vec![
                                AcceptanceCriterion::new("test", "单测通过").unwrap()
                            ],
                            inputs: vec![],
                            declared_write_scope: vec!["src".into()],
                            required_resources: vec![],
                            action_scope: vec![
                                ActionScope::Read,
                                ActionScope::Edit,
                                ActionScope::Dispatch,
                            ],
                            resource_scope: vec![],
                            policy_version: engine
                                .store()
                                .proactivity_policy()
                                .await
                                .unwrap()
                                .policy_version,
                            expected_writer_epoch: 1,
                        })
                        .await
                        .unwrap();
                    let dispatch = engine
                        .dispatch_work(
                            &item.work_item_id,
                            target.clone(),
                            item.revision,
                            mandate.revision,
                            &registry,
                        )
                        .await
                        .unwrap();
                    let claim_id = dispatch.claim.unwrap().claim_id;
                    let effect = engine
                        .list_execution_effects(Some(&item.work_item_id))
                        .await
                        .unwrap()
                        .into_iter()
                        .find(|effect| effect.kind == ExecutionOutboxKind::TerminalWrite)
                        .unwrap();
                    let effect = engine
                        .claim_execution_effect(&effect.effect_id)
                        .await
                        .unwrap();
                    // 另一个实例在reserve时尚未繁忙，随后只更新watcher内存，故意不调用observe。
                    seed(
                        &registry,
                        "pane-manual",
                        "claude-code",
                        AgentRunState::Idle,
                        String::new(),
                        vec![],
                        None,
                    );
                    reconcile_observed_instance(
                        &registry,
                        "pane-manual",
                        "claude-code",
                        Some("43:100"),
                    );
                    if known_root {
                        update_registry_cwd(&registry, "pane-manual", root.to_str().unwrap());
                    }
                    assert_eq!(engine.execution().held_claims().await.unwrap().len(), 1);
                    let (writer, buffer) = writer();
                    let gate_engine = engine.clone();
                    let gate_id = effect.effect_id.clone();
                    let handle = tokio::runtime::Handle::current();
                    let failure = tokio::task::spawn_blocking(move || {
                        let mut gate = |checkpoint| {
                            if checkpoint == changed_at {
                                RegistrySink::new(registry.clone()).emit(&TuiInteractionPayload {
                                    kind: match state {
                                        AgentRunState::Busy => "busy",
                                        AgentRunState::Waiting => "waiting",
                                        AgentRunState::Running => "agent_appeared",
                                        _ => unreachable!(),
                                    },
                                    tab_id: "pane-manual".into(),
                                    agent_id: "claude-code".into(),
                                    excerpt: String::new(),
                                    options: vec![],
                                    status: None,
                                });
                            }
                            handle
                                .block_on(check_terminal_execution_gate(
                                    &gate_engine,
                                    &registry,
                                    &target,
                                    &gate_id,
                                    checkpoint,
                                    || ExecutionGateFacts {
                                        coding_enabled: true,
                                        tab_grant_valid: true,
                                        capabilities_valid: true,
                                        target_alive: true,
                                        target_generation: Some(target.generation.clone()),
                                    },
                                ))
                                .map(|_| ())
                        };
                        gate(ExecutionGateCheckpoint::QueueHead)
                            .map_err(WriteFailure::before)
                            .and_then(|()| {
                                write_terminal_body(
                                    "pane-a",
                                    None,
                                    PaneWriteDomain::new(),
                                    writer,
                                    b"goal".to_vec(),
                                    std::time::Duration::ZERO,
                                    &mut gate,
                                )
                            })
                    })
                    .await
                    .unwrap()
                    .expect_err("late observed conflict must block the current checkpoint");
                    assert_eq!(
                        failure.code,
                        if state == AgentRunState::Running {
                            "unknown_instance"
                        } else {
                            "invalid_work_entity"
                        }
                    );
                    let after_body = changed_at == ExecutionGateCheckpoint::SubmitWrite;
                    assert_eq!(failure.after_write, after_body);
                    assert_eq!(
                        buffer.lock().as_slice(),
                        if after_body {
                            b"goal".as_slice()
                        } else {
                            b"".as_slice()
                        }
                    );
                    let settled = engine
                        .finish_execution_effect(
                            &effect.effect_id,
                            effect.attempt,
                            if failure.after_write {
                                OutboxState::Ambiguous
                            } else {
                                OutboxState::Dropped
                            },
                        )
                        .await
                        .unwrap();
                    assert_eq!(
                        settled.state,
                        if after_body {
                            OutboxState::Ambiguous
                        } else {
                            OutboxState::Dropped
                        }
                    );
                    assert_eq!(
                        engine
                            .execution()
                            .claim(&claim_id)
                            .await
                            .unwrap()
                            .unwrap()
                            .occupancy,
                        ClaimOccupancy::Held
                    );
                    assert_eq!(
                        engine.execution().held_claims().await.unwrap().len(),
                        if state == AgentRunState::Running {
                            1
                        } else {
                            2
                        },
                        "Running placeholder denies temporarily without inventing a Busy Claim"
                    );
                    actor.shutdown().await.unwrap();
                }
            }
        }
    }

    #[test]
    fn execution_wire_uses_snake_case() {
        let args: ExecutionEffectArgs = serde_json::from_value(serde_json::json!({
            "effect_id": "eff_1"
        }))
        .expect("effect args");
        assert_eq!(args.effect_id, "eff_1");
        assert!(
            serde_json::from_value::<ExecutionEffectArgs>(serde_json::json!({
                "effectId": "eff_1"
            }))
            .is_err()
        );
        let coding: CodingModeArgs = serde_json::from_value(serde_json::json!({
            "enabled": true
        }))
        .expect("coding args");
        assert!(coding.enabled);
    }

    #[test]
    fn terminal_native_generation_change_with_stale_watcher_never_writes_to_new_instance() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::terminal_native_generation_change_with_stale_watcher_never_writes_to_new_instance",
        ) {
            return;
        }
        use kaya_core::agents::instance::InstanceIdentity;
        use kaya_core::agents::running::RunningAgent;
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed,
        };
        let original = InstanceIdentity {
            pid: 42,
            started_at: 100,
        };
        let target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-a".into(),
            agent_id: "claude-code".into(),
            generation: original.generation(),
            native_session_id: None,
        };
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
        reconcile_observed_instance(&registry, "pane-a", "claude-code", Some(&target.generation));
        let alive = std::sync::atomic::AtomicBool::new(true);
        let coding = std::sync::atomic::AtomicBool::new(true);
        for replacement in [
            Some(InstanceIdentity {
                pid: 43,
                started_at: 100,
            }),
            Some(InstanceIdentity {
                pid: 42,
                started_at: 101,
            }),
            Some(InstanceIdentity {
                pid: 42,
                started_at: 0,
            }),
            None,
        ] {
            for changed_at in [
                ExecutionGateCheckpoint::BodyWrite,
                ExecutionGateCheckpoint::SubmitWrite,
            ] {
                let grants = control_grants::new_control_grant_store();
                control_grants::grant(&grants, "pane-a", "claude-code".into(), 42);
                let (writer, buffer) = writer();
                let mut current = Some(original);
                let failure = write_terminal_body(
                    "native-gate-test",
                    None,
                    PaneWriteDomain::new(),
                    writer,
                    b"goal".to_vec(),
                    std::time::Duration::ZERO,
                    |checkpoint| {
                        if checkpoint == changed_at {
                            current = replacement;
                            control_grants::grant(
                                &grants,
                                "pane-a",
                                "claude-code".into(),
                                replacement.map_or(42, |identity| identity.pid),
                            );
                        }
                        let facts = terminal_gate_facts_sampled(
                            &grants,
                            &registry,
                            &coding,
                            &alive,
                            &target,
                            TerminalGateNativeSample {
                                detected: Some(RunningAgent {
                                    agent_id: "claude-code".into(),
                                    pid: current.map_or(42, |identity| identity.pid),
                                }),
                                before: current,
                                after: current,
                            },
                        );
                        if facts.target_alive
                            && facts.tab_grant_valid
                            && facts.target_generation.as_deref()
                                == Some(target.generation.as_str())
                        {
                            Ok(())
                        } else {
                            Err("native_instance_changed".into())
                        }
                    },
                )
                .unwrap_err();
                assert_eq!(
                    failure.after_write,
                    changed_at == ExecutionGateCheckpoint::SubmitWrite
                );
                assert_eq!(
                    buffer.lock().as_slice(),
                    if changed_at == ExecutionGateCheckpoint::SubmitWrite {
                        b"goal".as_slice()
                    } else {
                        b"".as_slice()
                    }
                );
            }
        }
    }

    #[test]
    fn terminal_native_sampling_requires_stable_nonzero_identity_and_retains_actual_generation() {
        use kaya_core::agents::instance::InstanceIdentity;
        use kaya_core::agents::running::RunningAgent;
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed,
        };
        let target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-a".into(),
            agent_id: "claude-code".into(),
            generation: "42:100".into(),
            native_session_id: None,
        };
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
        let grants = control_grants::new_control_grant_store();
        control_grants::grant(&grants, "pane-a", "claude-code".into(), 42);
        let enabled = std::sync::atomic::AtomicBool::new(true);
        let valid = InstanceIdentity {
            pid: 42,
            started_at: 100,
        };
        let sample = |before, after| {
            terminal_gate_facts_sampled(
                &grants,
                &registry,
                &enabled,
                &enabled,
                &target,
                TerminalGateNativeSample {
                    detected: Some(RunningAgent {
                        agent_id: "claude-code".into(),
                        pid: 42,
                    }),
                    before,
                    after,
                },
            )
        };
        let current = sample(Some(valid), Some(valid));
        assert!(current.target_alive && current.tab_grant_valid);
        assert_eq!(current.target_generation.as_deref(), Some("42:100"));
        for (before, after) in [
            (None, Some(valid)),
            (Some(valid), None),
            (
                Some(valid),
                Some(InstanceIdentity {
                    pid: 42,
                    started_at: 101,
                }),
            ),
            (
                Some(InstanceIdentity {
                    pid: 42,
                    started_at: 0,
                }),
                Some(InstanceIdentity {
                    pid: 42,
                    started_at: 0,
                }),
            ),
        ] {
            let denied = sample(before, after);
            assert!(!denied.target_alive);
            assert!(!denied.tab_grant_valid);
            assert_eq!(denied.target_generation, None);
        }
        let replacement = InstanceIdentity {
            pid: 42,
            started_at: 101,
        };
        let denied = sample(Some(replacement), Some(replacement));
        assert!(!denied.target_alive);
        assert_eq!(
            denied.target_generation.as_deref(),
            Some("42:101"),
            "return actual OS generation, never echo stale watcher"
        );
    }

    #[test]
    fn terminal_post_actor_probe_rejects_identity_or_authority_changes_at_body_and_submit() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::terminal_post_actor_probe_rejects_identity_or_authority_changes_at_body_and_submit",
        ) {
            return;
        }
        use kaya_core::agents::instance::InstanceIdentity;
        use kaya_core::agents::running::RunningAgent;
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed,
        };
        let original = InstanceIdentity {
            pid: 42,
            started_at: 100,
        };
        let target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-a".into(),
            agent_id: "claude-code".into(),
            generation: original.generation(),
            native_session_id: None,
        };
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
        reconcile_observed_instance(&registry, "pane-a", "claude-code", Some(&target.generation));
        for change in 0..5 {
            for changed_at in [
                ExecutionGateCheckpoint::BodyWrite,
                ExecutionGateCheckpoint::SubmitWrite,
            ] {
                let enabled = std::sync::atomic::AtomicBool::new(true);
                let alive = std::sync::atomic::AtomicBool::new(true);
                let grants = control_grants::new_control_grant_store();
                control_grants::grant(&grants, "pane-a", "claude-code".into(), 42);
                let (writer, buffer) = writer();
                let mut native = Some(original);
                let failure = write_terminal_body(
                    "native-gate-test",
                    None,
                    PaneWriteDomain::new(),
                    writer,
                    b"goal".to_vec(),
                    std::time::Duration::ZERO,
                    |checkpoint| {
                        let sample = |native| TerminalGateNativeSample {
                            detected: Some(RunningAgent {
                                agent_id: "claude-code".into(),
                                pid: 42,
                            }),
                            before: native,
                            after: native,
                        };
                        // actor已拿到的第一份事实合法；变更发生于其等待/返回期间。
                        verify_terminal_runtime_facts(
                            &terminal_gate_facts_sampled(
                                &grants,
                                &registry,
                                &enabled,
                                &alive,
                                &target,
                                sample(native),
                            ),
                            &target,
                        )?;
                        if checkpoint == changed_at {
                            match change {
                                0 => {
                                    native = Some(InstanceIdentity {
                                        pid: 42,
                                        started_at: 101,
                                    })
                                }
                                1 => native = None,
                                2 => enabled.store(false, std::sync::atomic::Ordering::SeqCst),
                                3 => control_grants::revoke(&grants, "pane-a"),
                                _ => alive.store(false, std::sync::atomic::Ordering::SeqCst),
                            }
                        }
                        verify_terminal_runtime_facts(
                            &terminal_gate_facts_sampled(
                                &grants,
                                &registry,
                                &enabled,
                                &alive,
                                &target,
                                sample(native),
                            ),
                            &target,
                        )
                    },
                )
                .unwrap_err();
                assert_eq!(
                    failure.after_write,
                    changed_at == ExecutionGateCheckpoint::SubmitWrite
                );
                assert_eq!(
                    buffer.lock().as_slice(),
                    if changed_at == ExecutionGateCheckpoint::SubmitWrite {
                        b"goal".as_slice()
                    } else {
                        b"".as_slice()
                    }
                );
            }
        }
    }

    #[test]
    fn permission_change_at_body_or_submit_rechecks_facts_and_never_submits() {
        if crate::test_support::isolated_test(
            "coordination_tauri::tests::permission_change_at_body_or_submit_rechecks_facts_and_never_submits",
        ) {
            return;
        }
        use kaya_core::coordination::model::{
            Activity, Fact, FactConfidence, Presence, TaskHealth,
        };
        use kaya_core::coordination::read_model::{CoordinationReadModel, InstanceProjection};
        use kaya_core::coordination::scheduling::{
            execution_capabilities_available, ExecutionCapabilityRequirements,
        };
        use kaya_core::coordination::work::ActionScope;
        let now = chrono::Utc::now();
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
        let read = CoordinationReadModel {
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
            action_scope: vec![ActionScope::Edit],
            required_capabilities: vec![],
        };
        for changed_at in [
            ExecutionGateCheckpoint::BodyWrite,
            ExecutionGateCheckpoint::SubmitWrite,
        ] {
            let mut current = read.clone();
            let (writer, buffer) = writer();
            assert!(execution_capabilities_available(
                &requirements,
                &instance,
                &current,
                true,
                now
            ));
            let failure = write_terminal_body(
                "managed-write-test",
                None,
                PaneWriteDomain::new(),
                writer,
                b"goal".to_vec(),
                std::time::Duration::ZERO,
                |checkpoint| {
                    if checkpoint == changed_at {
                        current.instances[0].actual_permission = Some(fact("plan"));
                    }
                    if execution_capabilities_available(
                        &requirements,
                        &instance,
                        &current,
                        true,
                        now,
                    ) {
                        Ok(())
                    } else {
                        Err("gate_capabilities".into())
                    }
                },
            )
            .unwrap_err();
            assert_eq!(
                failure.after_write,
                changed_at == ExecutionGateCheckpoint::SubmitWrite
            );
            assert_eq!(
                buffer.lock().as_slice(),
                if changed_at == ExecutionGateCheckpoint::SubmitWrite {
                    b"goal".as_slice()
                } else {
                    b"".as_slice()
                }
            );
        }
    }

    #[test]
    fn project_access_wire_uses_snake_case() {
        let args: ProjectEnrollArgs = serde_json::from_value(serde_json::json!({
            "tab_id": "pane-1",
            "agent_id": "claude-code",
            "generation": "42:1",
            "expected_project_revision": 1,
            "expected_grant_revision": null,
            "include_user_config": true,
            "extra_roots": []
        }))
        .expect("snake_case");
        assert_eq!(args.expected_project_revision, 1);
        assert!(args.expected_grant_revision.is_none());
        assert!(
            serde_json::from_value::<ProjectEnrollArgs>(serde_json::json!({
                "tabId": "pane-1",
                "agent_id": "claude-code",
                "generation": "42:1",
                "expected_project_revision": 1,
                "expected_grant_revision": null,
                "include_user_config": false,
                "extra_roots": []
            }))
            .is_err()
        );
    }

    #[test]
    fn work_wire_requires_revisions_and_rejects_unstructured_payloads() {
        let args: WorkDispatchArgs = serde_json::from_value(serde_json::json!({
            "work_item_id": "wi_1", "expected_work_revision": 3,
            "expected_mandate_revision": 2,
            "target": { "device_id": "d", "pane_id": "p", "agent_id": "claude-code",
                        "generation": "1:1", "native_session_id": null }
        }))
        .expect("dispatch args");
        assert_eq!(args.expected_work_revision, 3);
        for bad in [
            serde_json::json!({ "work_item_id": "wi_1", "expected_work_revision": 3 }),
            serde_json::json!({ "workItemId": "wi_1", "expected_work_revision": 3, "expected_mandate_revision": 2 }),
            serde_json::json!({ "work_item_id": "wi_1", "expected_work_revision": 3, "expected_mandate_revision": 2, "body": "terminal output" }),
        ] {
            assert!(serde_json::from_value::<WorkRevisionArgs>(bad).is_err());
        }
        assert!(serde_json::from_value::<WorkAcceptanceArgs>(serde_json::json!({
            "work_item_id": "wi_1", "expected_work_revision": 3,
            "expected_mandate_revision": 2, "artifacts": [], "evidence_refs": ["ev_1"], "generation": 999
        })).is_err());
    }

    #[test]
    fn cutover_wire_uses_snake_case() {
        let begin: CutoverBeginArgs = serde_json::from_value(serde_json::json!({
            "expected_writer_epoch": 4,
            "legacy_gate_version": "legacy-writer-gate-v1"
        }))
        .expect("begin args");
        assert_eq!(begin.expected_writer_epoch, 4);
        let import: CutoverImportArgs = serde_json::from_value(serde_json::json!({
            "expected_writer_epoch": 4,
            "batch": { "migration_batch_id": "mig_1", "records": [] }
        }))
        .expect("import args");
        assert!(import.batch.records.is_empty());
        let reverse: CutoverReverseArgs = serde_json::from_value(serde_json::json!({
            "expected_writer_epoch": 5,
            "expected_checkpoint": "a".repeat(64)
        }))
        .expect("reverse args");
        assert_eq!(reverse.expected_checkpoint.len(), 64);
        assert!(
            serde_json::from_value::<CutoverBeginArgs>(serde_json::json!({
                "expectedWriterEpoch": 4,
                "legacy_gate_version": "legacy-writer-gate-v1"
            }))
            .is_err()
        );
    }

    #[tokio::test]
    async fn run_execution_effect_refuses_legacy_reserve_and_foreign_effects_without_mutation() {
        use std::collections::HashMap;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(dir.path().join("work.sqlite"), "device-a".into()).unwrap();
        let now = chrono::Utc::now();
        let make = |id: &str,
                    kind: ExecutionOutboxKind,
                    owner: &str,
                    exec_dev: Option<&str>,
                    state: OutboxState,
                    attempt: u32| ExecutionOutboxEffect {
            effect_id: id.into(),
            kind,
            work_item_id: "wi_legacy".into(),
            assignment_id: Some("as_legacy".into()),
            reservation_id: Some("rsv_legacy".into()),
            owner_device_id: owner.into(),
            coordinator_epoch: 1,
            execution_device_id: exec_dev.map(str::to_owned),
            execution_epoch: Some(1),
            claim_id: Some("clm_legacy".into()),
            claim_revision: Some(1),
            mandate_revision: Some(1),
            work_revision: 1,
            payload_ref: "execution_reservation:rsv_legacy".into(),
            dependency_fingerprint: None,
            state,
            attempt,
            not_before: None,
            created_at: now - chrono::Duration::seconds(30),
        };
        let cases = vec![
            make(
                "eff_amb_res_remote",
                ExecutionOutboxKind::ExecutionReserve,
                "device-a",
                Some("device-b"),
                OutboxState::Ambiguous,
                1,
            ),
            make(
                "eff_amb_res_local",
                ExecutionOutboxKind::ExecutionReserve,
                "device-a",
                Some("device-a"),
                OutboxState::Ambiguous,
                2,
            ),
            make(
                "eff_pending_res_local",
                ExecutionOutboxKind::ExecutionReserve,
                "device-a",
                Some("device-a"),
                OutboxState::Pending,
                0,
            ),
            make(
                "eff_foreign_owner_tw",
                ExecutionOutboxKind::TerminalWrite,
                "device-b",
                Some("device-a"),
                OutboxState::Pending,
                0,
            ),
            make(
                "eff_foreign_exec_tw",
                ExecutionOutboxKind::TerminalWrite,
                "device-a",
                Some("device-b"),
                OutboxState::Pending,
                0,
            ),
            make(
                "eff_null_exec_tw",
                ExecutionOutboxKind::TerminalWrite,
                "device-a",
                None,
                OutboxState::Pending,
                0,
            ),
        ];
        engine
            .store()
            .seed_execution_outbox_and_claims_for_test(cases.clone(), vec![])
            .await
            .unwrap();

        let mut llm_state = LLMState::new(
            kaya_core::llm::conversation::ConversationStore::new(),
            kaya_core::llm::tool_registry::ToolRegistry::new(),
            Arc::new(tokio::sync::Mutex::new(
                kaya_core::llm::scrub::ScrubLevel::Strict,
            )),
            dir.path().to_string_lossy().into_owned(),
            dir.path().to_string_lossy().into_owned(),
            Arc::new(parking_lot::RwLock::new(
                kaya_core::llm::search_config::SearchProvidersConfig::default(),
            )),
            None,
            kaya_core::llm::policy::PolicyContext {
                home: dir.path().to_string_lossy().into_owned(),
                cwd: dir.path().to_string_lossy().into_owned(),
                trusted_root: dir.path().to_string_lossy().into_owned(),
                restrict_sensitive_reads: false,
            },
            dir.path().to_string_lossy().into_owned(),
            "/bin/zsh".into(),
            8,
            102_400,
            Arc::new(HashMap::new()),
            kaya_core::pty::new_terminal_history_store(),
            kaya_core::pty::TerminalWriterStore::new(),
            kaya_core::llm::control_grants::new_control_grant_store(),
            kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
        );
        llm_state.coordination = Some(engine.clone());

        for expected in &cases {
            let err = run_execution_effect(&llm_state, &expected.effect_id)
                .await
                .unwrap_err();
            assert_eq!(
                err,
                format!("execution_effect_unsupported:{}", expected.effect_id)
            );
            let persisted = engine
                .execution_effect(&expected.effect_id)
                .await
                .unwrap()
                .expect("effect remains persisted");
            assert_eq!(persisted.state, expected.state);
            assert_eq!(persisted.attempt, expected.attempt);
        }

        actor.shutdown().await.unwrap();
    }
}
