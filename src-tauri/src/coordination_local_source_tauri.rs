// 本机结构化Source的授权事实只在壳层现采；不能从规则文字或watcher旧token获得写许可。
use kaya_core::agents::state_registry::{snapshot, AgentRunState};
use kaya_core::coordination::engine::CoordinationEngine;
use kaya_core::coordination::model::AgentInstanceKey;
use kaya_core::llm::state::LLMState;
use tauri::{AppHandle, Manager};

/// 用户已成功登记的持久证据只发布ID/时间，不能把摘要或终端正文提升为目标。
pub(crate) async fn publish_project_evidence(
    app: &AppHandle,
    engine: &CoordinationEngine,
    work_id: &str,
    event_id: String,
    observed_at: chrono::DateTime<chrono::Utc>,
) {
    use kaya_core::coordination::{
        proactivity::{ProactiveTrigger, TriggerClass},
        source::{
            Actor, ActorKind, ConsumeEventCommand, DecisionInput, DecisionKind, Disposition, Trust,
        },
    };
    let Ok(Some(item)) = engine.work_item(work_id).await else {
        return;
    };
    let Some(project_id) = item.project_id else {
        return;
    };
    let source_id = format!("project-evidence:{project_id}");
    let policy = match engine.store().proactivity_policy().await {
        Ok(policy) => policy,
        Err(_) => return,
    };
    let source = ConsumeEventCommand {
        source_id: source_id.clone(),
        source_event_id: event_id.clone(),
        cursor_sequence: None,
        thread_ids: vec![format!("work:{work_id}")],
        actor: Actor {
            kind: ActorKind::System,
            id: Some("local_evidence".into()),
        },
        trust: Trust::LocalObserved,
        payload_ref: format!("evidence-event:{event_id}"),
        observed_at,
        disposition: Disposition::Evaluated,
        decision: DecisionInput {
            kind: DecisionKind::Ignore,
            reason_code: "project_evidence".into(),
            policy_version: policy.policy_version,
            work_refs: vec![work_id.into()],
        },
        outbox: vec![],
    };
    let target = verified_local_target(app, engine, &project_id).await;
    let trigger = ProactiveTrigger {
        source_id,
        trigger_class: TriggerClass::ProjectEvidence,
        project_id,
        verified_local_source: true,
        verified_external_source: false,
    };
    if engine
        .process_local_proactive_source(source, trigger, target)
        .await
        .is_ok()
    {
        crate::coordination_scheduler_tauri::request_tick(app.clone());
    }
}

pub(crate) async fn verified_local_target(
    app: &AppHandle,
    engine: &CoordinationEngine,
    project_id: &str,
) -> Option<AgentInstanceKey> {
    let state = app.state::<LLMState>();
    let registry = state.agent_state_registry.clone();
    let writers = state.terminal_writers.clone();
    let grants = state.control_grants.clone();
    let coding = state.coordination_coding_mode.clone();
    let login_access = state.coordination_login_access.clone();
    let engine = engine.clone();
    let project_id = project_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let catalog = kaya_core::agents::catalog::load_catalog();
        let mut candidates = Vec::new();
        for (pane, entry) in snapshot(&registry) {
            if entry.state != AgentRunState::Idle || !entry.observed_instance_checked {
                continue;
            }
            let Some(generation) = entry.observed_instance_generation else {
                continue;
            };
            if entry
                .cwd
                .as_deref()
                .and_then(|cwd| {
                    engine
                        .projects()
                        .enrolled_project_for_cwd(std::path::Path::new(cwd))
                })
                .is_none_or(|project| project.project_id != project_id)
            {
                continue;
            }
            let instance = AgentInstanceKey {
                device_id: engine.device_id().into(),
                pane_id: pane,
                agent_id: entry.agent_id,
                generation,
                native_session_id: None,
            };
            let Some((_, _, alive, fg_fd)) = writers.write_domain(&instance.pane_id) else {
                continue;
            };
            let facts = crate::coordination_tauri::terminal_gate_facts(
                &fg_fd,
                &catalog,
                &grants,
                &registry,
                &coding,
                login_access.as_ref(),
                &alive,
                &instance,
            );
            if facts.coding_enabled
                && facts.tab_grant_valid
                && facts.target_alive
                && facts.target_generation.as_deref() == Some(instance.generation.as_str())
            {
                candidates.push(instance);
            }
        }
        if candidates.len() == 1 {
            candidates.pop()
        } else {
            None
        }
    })
    .await
    .ok()
    .flatten()
}
