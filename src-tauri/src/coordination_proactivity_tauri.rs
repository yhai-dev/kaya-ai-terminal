// 主动策略的写入口只注册为本机用户 IPC；不注册 LLM Tool 或公开 webhook。
use kaya_core::coordination::engine::CoordinationEngine;
use kaya_core::coordination::external::*;
use kaya_core::coordination::proactivity::*;
use kaya_core::coordination::stall::StallSampleView;
use kaya_core::coordination::watchdog::*;
use kaya_core::llm::state::LLMState;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use tauri::State;

fn engine(state: &LLMState) -> Result<CoordinationEngine, String> {
    state
        .coordination
        .clone()
        .ok_or_else(|| "coordination_unavailable".into())
}
fn err(error: kaya_core::coordination::work_store::CoordinationError) -> String {
    error.code().into()
}
#[derive(serde::Serialize)]
pub struct ProactivityProject {
    pub project_id: String,
    pub display_name: String,
}
#[tauri::command]
pub fn coordination_proactivity_projects(
    state: State<'_, LLMState>,
) -> Result<Vec<ProactivityProject>, String> {
    Ok(engine(&state)?
        .projects()
        .projects()
        .into_iter()
        .filter(|p| p.enrollment == kaya_core::coordination::model::ProjectEnrollment::Enrolled)
        .map(|p| ProactivityProject {
            project_id: p.project_id,
            display_name: p.canonical_root,
        })
        .collect())
}
fn cancellations(
) -> &'static Mutex<HashMap<String, (WatchdogRequest, tokio::sync::oneshot::Sender<()>)>> {
    static VALUE: OnceLock<
        Mutex<HashMap<String, (WatchdogRequest, tokio::sync::oneshot::Sender<()>)>>,
    > = OnceLock::new();
    VALUE.get_or_init(|| Mutex::new(HashMap::new()))
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleDisableArgs {
    pub rule_id: String,
    pub expected_policy_revision: u64,
    pub expected_rule_revision: u64,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationListArgs {
    pub limit: usize,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingArgs {
    pub binding: ExternalSourceBinding,
    pub expected_revision: Option<u64>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingDisableArgs {
    pub source_id: String,
    pub expected_revision: u64,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalImportArgs {
    pub expected_binding_revision: u64,
    pub event: ExternalCoordinationEvent,
}
#[derive(serde::Serialize)]
pub struct ExternalImportReceipt {
    pub trigger_id: String,
    pub work_revision: u64,
    pub duplicate: bool,
    pub disposition: kaya_core::coordination::source::Disposition,
}

#[tauri::command]
pub async fn coordination_proactivity_get(
    state: State<'_, LLMState>,
) -> Result<ProactivityPolicy, String> {
    engine(&state)?
        .store()
        .proactivity_policy()
        .await
        .map_err(err)
}
#[tauri::command]
pub async fn coordination_proactivity_set(
    args: PolicyUpdateCommand,
    state: State<'_, LLMState>,
    app: tauri::AppHandle,
) -> Result<ProactivityPolicy, String> {
    let engine = engine(&state)?;
    let policy = engine
        .store()
        .update_proactivity_policy(args)
        .await
        .map_err(err)?;
    cancel_active_watchdogs(&engine, None).await;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(policy)
}
#[tauri::command]
pub async fn coordination_proactive_rule_upsert(
    args: RuleUpdateCommand,
    state: State<'_, LLMState>,
    app: tauri::AppHandle,
) -> Result<ProactivityPolicy, String> {
    let engine = engine(&state)?;
    let policy = engine
        .store()
        .upsert_proactive_rule(args)
        .await
        .map_err(err)?;
    cancel_active_watchdogs(&engine, None).await;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(policy)
}
#[tauri::command]
pub async fn coordination_proactive_rule_disable(
    args: RuleDisableArgs,
    state: State<'_, LLMState>,
    app: tauri::AppHandle,
) -> Result<ProactivityPolicy, String> {
    let engine = engine(&state)?;
    let policy = engine
        .store()
        .disable_proactive_rule(
            args.rule_id,
            args.expected_policy_revision,
            args.expected_rule_revision,
        )
        .await
        .map_err(err)?;
    cancel_active_watchdogs(&engine, None).await;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(policy)
}
#[tauri::command]
pub async fn coordination_proactivity_observations_list(
    args: ObservationListArgs,
    state: State<'_, LLMState>,
) -> Result<Vec<ProactiveObservation>, String> {
    engine(&state)?
        .store()
        .proactive_observations(args.limit)
        .await
        .map_err(err)
}
#[tauri::command]
pub async fn coordination_stall_state(
    state: State<'_, LLMState>,
) -> Result<Vec<StallSampleView>, String> {
    let engine = engine(&state)?;
    engine
        .refresh_stall_registry(&state.agent_state_registry)
        .await
        .map_err(err)?;
    // 同一 actor 快照读取样本与真实 Assignment；不从语义计数推断 CAS 版本。
    engine.store().stall_sample_views().await.map_err(err)
}
#[tauri::command]
pub async fn coordination_external_source_list(
    state: State<'_, LLMState>,
) -> Result<Vec<ExternalSourceBinding>, String> {
    engine(&state)?
        .store()
        .external_bindings()
        .await
        .map_err(err)
}
#[tauri::command]
pub async fn coordination_external_source_upsert(
    args: BindingArgs,
    state: State<'_, LLMState>,
) -> Result<ExternalSourceBinding, String> {
    engine(&state)?
        .store()
        .upsert_external_binding(args.binding, args.expected_revision)
        .await
        .map_err(err)
}
#[tauri::command]
pub async fn coordination_external_source_disable(
    args: BindingDisableArgs,
    state: State<'_, LLMState>,
) -> Result<ExternalSourceBinding, String> {
    engine(&state)?
        .store()
        .disable_external_binding(args.source_id, args.expected_revision)
        .await
        .map_err(err)
}
#[tauri::command]
pub async fn coordination_external_event_import(
    app: tauri::AppHandle,
    args: ExternalImportArgs,
    state: State<'_, LLMState>,
) -> Result<ExternalImportReceipt, String> {
    let engine = engine(&state)?;
    let binding = engine
        .store()
        .external_bindings()
        .await
        .map_err(err)?
        .into_iter()
        .find(|b| b.source_id == args.event.source_id)
        .ok_or("unknown_work_entity")?;
    if binding.revision != args.expected_binding_revision {
        return Err("work_revision_conflict".into());
    }
    normalize_external_event(&binding, &ExternalAdmission::UserImport, args.event.clone())
        .map_err(err)?;
    let project = engine
        .projects()
        .project(&args.event.project_id)
        .ok_or("unknown_project")?;
    let mut candidates = Vec::new();
    for (pane, entry) in kaya_core::agents::state_registry::snapshot(&state.agent_state_registry) {
        if entry.state != kaya_core::agents::state_registry::AgentRunState::Idle
            || !entry.observed_instance_checked
        {
            continue;
        }
        let Some(generation) = entry.observed_instance_generation else {
            continue;
        };
        if entry
            .cwd
            .as_ref()
            .and_then(|cwd| engine.projects().project_for_observed_root(cwd))
            .is_none_or(|p| p.project_id != project.project_id)
        {
            continue;
        }
        let instance = kaya_core::coordination::model::AgentInstanceKey {
            device_id: engine.device_id().into(),
            pane_id: pane,
            agent_id: entry.agent_id,
            generation,
            native_session_id: None,
        };
        if let Some((_domain, _writer, alive, fg_fd)) =
            state.terminal_writers.write_domain(&instance.pane_id)
        {
            let facts = crate::coordination_tauri::terminal_gate_facts(
                &fg_fd,
                &kaya_core::agents::catalog::load_catalog(),
                &state.control_grants,
                &state.agent_state_registry,
                &state.coordination_coding_mode,
                state.coordination_login_access.as_ref(),
                &alive,
                &instance,
            );
            if facts.coding_enabled && facts.tab_grant_valid && facts.target_alive {
                candidates.push(instance);
            }
        }
    }
    let authorized = candidates.len() == 1;
    let target = if authorized { candidates.pop() } else { None };
    let protected = engine
        .projects()
        .projects()
        .into_iter()
        .filter(|p| p.project_id != project.project_id)
        .map(|p| kaya_core::coordination::speculation::ExecutionRoot {
            device_id: p.device_id,
            canonical_root: p.canonical_root.into(),
        })
        .collect::<Vec<_>>();
    let current_policy = engine.store().proactivity_policy().await.map_err(err)?;
    let needs_isolation = current_policy.rules.iter().any(|r| {
        r.enabled
            && r.project_scope.contains(&project.project_id)
            && r.speculation == SpeculationMode::IsolatedWorktree
    });
    let proof = if needs_isolation {
        kaya_core::coordination::speculation::prove_isolated_worktree(&project, &protected).ok()
    } else {
        None
    };
    let receipt = engine
        .store()
        .import_external_proactively(
            args.expected_binding_revision,
            ExternalAdmission::UserImport,
            args.event,
            engine.device_id().into(),
            authorized,
            target,
            proof,
            protected,
        )
        .await
        .map_err(err)?;
    crate::coordination_scheduler_tauri::request_tick(app);
    Ok(ExternalImportReceipt {
        trigger_id: receipt.trigger.trigger_id,
        work_revision: receipt.work_revision,
        duplicate: receipt.duplicate,
        disposition: receipt.trigger.disposition,
    })
}

/// 进程退出时结束已跟踪的旧诊断；发布权已由退役闸无条件撤销。
pub(crate) fn shutdown_watchdogs() {
    if let Ok(mut entries) = cancellations().lock() {
        for (_, (_, sender)) in entries.drain() {
            let _ = sender.send(());
        }
    }
}

/// Policy/授权撤回或工作停止时真实中止诊断；不只拒绝迟到结果。
pub(crate) async fn cancel_active_watchdogs(engine: &CoordinationEngine, work_id: Option<&str>) {
    let assignments = if let Some(id) = work_id {
        match engine.store().list_assignments(id.to_owned()).await {
            Ok(items) => Some(
                items
                    .into_iter()
                    .map(|a| a.assignment_id)
                    .collect::<std::collections::HashSet<_>>(),
            ),
            Err(_) => None,
        }
    } else {
        None
    };
    let pending = {
        let Ok(mut entries) = cancellations().lock() else {
            return;
        };
        let keys = entries
            .iter()
            .filter(|(_, (request, _))| {
                assignments
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&request.assignment_id))
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        keys.into_iter()
            .filter_map(|key| entries.remove(&key))
            .collect::<Vec<_>>()
    };
    for (request, sender) in pending {
        let _ = engine.store().cancel_watchdog(request).await;
        let _ = sender.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn policy_revocation_sends_real_cancellation_to_active_diagnostic() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(dir.path().join("work.sqlite"), "device-a".into()).unwrap();
        let request = WatchdogRequest {
            assignment_id: "as-cancel-policy".into(),
            expected_assignment_revision: 1,
            generation: "42:1".into(),
            stall_epoch: 1,
            policy_version: "policy-test".into(),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        cancellations()
            .lock()
            .unwrap()
            .insert("policy-cancel-test".into(), (request, tx));
        cancel_active_watchdogs(&engine, None).await;
        assert_eq!(rx.await, Ok(()));
        assert!(!cancellations()
            .lock()
            .unwrap()
            .contains_key("policy-cancel-test"));
        actor.shutdown().await.unwrap();
        let request = WatchdogRequest {
            assignment_id: "exit".into(),
            expected_assignment_revision: 1,
            generation: "42:1".into(),
            stall_epoch: 1,
            policy_version: "legacy".into(),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        cancellations()
            .lock()
            .unwrap()
            .insert("exit-test".into(), (request, tx));
        shutdown_watchdogs();
        assert_eq!(rx.await, Ok(()));
    }

    #[test]
    fn rule_and_external_wire_reject_credentials_or_trust_fields() {
        assert!(serde_json::from_value::<ExternalImportArgs>(
            serde_json::json!({"expected_binding_revision":1,"event":{},"authenticated_user":true})
        )
        .is_err());
        assert!(serde_json::from_value::<PolicyUpdateCommand>(serde_json::json!({"expectedRevision":0,"mode":"auto","stall_after_ms":900000,"watchdog_enabled":false,"watchdog_cooldown_ms":900000})).is_err());
    }
}
