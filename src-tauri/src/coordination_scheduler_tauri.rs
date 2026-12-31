// 事件驱动、合并的生产调度入口。健康运行只更新投影,不启动 Chat。
use kaya_core::coordination::outbox::OutboxState;
use kaya_core::coordination::scheduler::ScheduleCandidate;
use kaya_core::coordination::scheduling::SchedulingAuthorization;
use kaya_core::llm::state::LLMState;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Manager, Runtime, State};

struct TickGate {
    dirty: AtomicBool,
    running: AtomicBool,
}
impl TickGate {
    const fn new() -> Self {
        Self {
            dirty: AtomicBool::new(false),
            running: AtomicBool::new(false),
        }
    }
    fn request(&self) -> bool {
        self.dirty.store(true, Ordering::SeqCst);
        self.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
    fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::SeqCst)
    }
    fn finish_or_continue(&self) -> bool {
        self.running.store(false, Ordering::SeqCst);
        self.dirty.load(Ordering::SeqCst)
            && self
                .running
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
    }
}
static TICK_GATE: TickGate = TickGate::new();

/// 自动 drain 仅限当前本机已到期的 `pending` `terminal_write` Effect；
/// 历史 `ambiguous` `execution_reserve` 与跨机/外机记录绝不自动重试或占用排空名额。
fn automatically_drainable(
    effect: &kaya_core::coordination::outbox::ExecutionOutboxEffect,
    self_device_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    effect.state == OutboxState::Pending
        && effect.kind == kaya_core::coordination::outbox::ExecutionOutboxKind::TerminalWrite
        && effect.owner_device_id == self_device_id
        && effect.execution_device_id.as_deref() == Some(self_device_id)
        && effect.not_before.is_none_or(|not_before| not_before <= now)
}

pub(crate) fn request_tick<R: Runtime>(app: AppHandle<R>) {
    if !TICK_GATE.request() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        loop {
            // watcher / 验收同一批变更只触发一次快照,不紧密重试失败动作。
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            if TICK_GATE.take_dirty() {
                if let Some(state) = app.try_state::<LLMState>() {
                    if let Err(code) = schedule_and_drain(&state).await {
                        // 固定码,不回显用户正文、SQL或上游错误。
                        eprintln!("[coordination] schedule tick: {}", fixed_tick_error(&code));
                    }
                }
            }
            if !TICK_GATE.finish_or_continue() {
                break;
            }
        }
    });
}

fn fixed_tick_error(code: &str) -> &str {
    match code {
        "work_write_denied" | "coordination_unavailable" | "work_revision_conflict" => code,
        _ => "scheduler_tick_failed",
    }
}

fn authorizations(state: &LLMState) -> Vec<SchedulingAuthorization> {
    let Some(engine) = &state.coordination else {
        return vec![];
    };
    let read = engine.read_model(&state.agent_state_registry, &[], chrono::Utc::now());
    let catalog = kaya_core::agents::catalog::load_catalog();
    read.instances
        .iter()
        .filter_map(|projection| {
            let instance = projection.instance.clone()?;
            let (_, _, alive, fg_fd) = state.terminal_writers.write_domain(&instance.pane_id)?;
            let facts = crate::coordination_tauri::terminal_gate_facts(
                &fg_fd,
                &catalog,
                &state.control_grants,
                &state.agent_state_registry,
                &state.coordination_coding_mode,
                state.coordination_login_access.as_ref(),
                &alive,
                &instance,
            );
            Some(SchedulingAuthorization {
                instance,
                target_alive: facts.target_alive,
                coding_enabled: facts.coding_enabled,
                tab_grant_valid: facts.tab_grant_valid && facts.target_alive,
            })
        })
        .collect()
}

#[derive(Debug, Serialize)]
pub struct SchedulerPreview {
    pub work_revision: u64,
    pub candidates: Vec<ScheduleCandidate>,
}

#[tauri::command]
pub async fn coordination_scheduler_preview(
    state: State<'_, LLMState>,
) -> Result<SchedulerPreview, String> {
    let engine = state
        .coordination
        .as_ref()
        .ok_or_else(|| "coordination_unavailable".to_owned())?;
    let policy = engine
        .store()
        .proactivity_policy()
        .await
        .map_err(|error| error.code().to_owned())?;
    let snapshot = engine
        .scheduling_snapshot(
            &state.agent_state_registry,
            authorizations(&state),
            policy.policy_version,
            chrono::Utc::now(),
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    Ok(SchedulerPreview {
        work_revision: snapshot.work_revision,
        candidates: kaya_core::coordination::scheduler::schedule(&snapshot),
    })
}

async fn schedule_and_drain(state: &LLMState) -> Result<(), String> {
    let Some(engine) = &state.coordination else {
        return Ok(());
    };
    engine
        .reconcile_observed_process_exits(&state.terminal_writers)
        .await
        .map_err(|error| error.code().to_owned())?;
    engine
        .reconcile_runtime_config_process_exits(&state.terminal_writers)
        .await
        .map_err(|error| error.code().to_owned())?;
    engine
        .reconcile_managed_process_exits(&state.terminal_writers)
        .await
        .map_err(|error| error.code().to_owned())?;
    let authority = engine
        .scheduling_authority()
        .await
        .map_err(|error| error.code().to_owned())?;
    if authority.authority != kaya_core::coordination::model::SchedulingAuthority::Coordination
        || authority.tombstone
    {
        return Ok(());
    }
    let policy = engine
        .store()
        .proactivity_policy()
        .await
        .map_err(|error| error.code().to_owned())?;
    drain_cancellations(state).await?;
    engine
        .schedule_tick(
            &state.agent_state_registry,
            authorizations(state),
            policy.policy_version,
            chrono::Utc::now(),
        )
        .await
        .map_err(|error| error.code().to_owned())?;
    // 每个 tick 只尝试同一 Effect 一次，避免无效紧密重试；
    // 在 SQL 层直接过滤本机可排空 pending terminal_write，并用 32 + attempted.len() 防止单 tick 内被本机瞬态失败项饿死。
    let mut attempted = std::collections::HashSet::new();
    for _ in 0..4 {
        let now = chrono::Utc::now();
        let batch_limit = 32usize.saturating_add(attempted.len());
        let pending: Vec<_> = engine
            .list_drainable_execution_effects_for_device(now, batch_limit)
            .await
            .map_err(|error| error.code().to_owned())?
            .into_iter()
            .filter(|effect| {
                automatically_drainable(effect, engine.device_id(), now)
                    && !attempted.contains(&effect.effect_id)
            })
            .take(32)
            .collect();
        if pending.is_empty() {
            break;
        }
        for effect in pending {
            attempted.insert(effect.effect_id.clone());
            let _ = crate::coordination_tauri::run_execution_effect(state, &effect.effect_id).await;
        }
    }
    drain_cancellations(state).await?;
    Ok(())
}

/// 执行端持写域至取消事务完成,证明没有未结束OS写;未知结果不释放。
pub(crate) async fn cancel_on_execution_device(
    engine: kaya_core::coordination::engine::CoordinationEngine,
    writers: &kaya_core::pty::writer_store::TerminalWriterStore,
    request: kaya_core::coordination::execution::ExecutionRequest,
    registry: kaya_core::agents::state_registry::AgentStateRegistry,
) -> Result<kaya_core::coordination::execution::ExecutionResponse, String> {
    let domain = writers
        .write_domain(&request.agent_instance.pane_id)
        .map(|(domain, _, _, _)| domain);
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let guard = domain.and_then(|domain| {
            domain
                .acquire_until(std::time::Instant::now() + std::time::Duration::from_millis(100))
                .ok()
        });
        let result = handle
            .block_on(
                engine
                    .store()
                    .cancel_undelivered_execution(request, guard, registry),
            )
            .map_err(|error| error.code().to_owned());
        result
    })
    .await
    .map_err(|_| "cancellation_unknown".to_owned())?
}

async fn drain_cancellations(state: &LLMState) -> Result<(), String> {
    let Some(engine) = &state.coordination else {
        return Ok(());
    };
    for reservation in engine
        .store()
        .pending_execution_cancellations_for_device(engine.device_id().to_owned())
        .await
        .map_err(|error| error.code().to_owned())?
    {
        if reservation.owner_device_id != engine.device_id()
            || reservation.execution_device_id != engine.device_id()
        {
            continue;
        }
        let request = reservation.cancellation_request();
        if let Ok(response) = cancel_on_execution_device(
            engine.clone(),
            &state.terminal_writers,
            request,
            state.agent_state_registry.clone(),
        )
        .await
        {
            let _ = engine
                .store()
                .settle_execution_cancellation(reservation.reservation_id, response)
                .await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coalesced_requests_keep_one_worker_and_preserve_late_wakeup() {
        let gate = TickGate::new();
        assert!(gate.request());
        for _ in 0..32 {
            assert!(!gate.request());
        }
        assert!(gate.take_dirty());
        assert!(!gate.take_dirty());
        assert!(!gate.request());
        assert!(gate.finish_or_continue());
        assert!(gate.take_dirty());
        assert!(!gate.finish_or_continue());
        assert!(gate.request());
    }
    #[test]
    fn recovery_automatically_queries_only_idempotent_reserve_effects() {
        use kaya_core::coordination::outbox::{ExecutionOutboxEffect, ExecutionOutboxKind};

        let now = chrono::Utc::now();
        let make_effect =
            |state: OutboxState,
             kind: ExecutionOutboxKind,
             owner_device_id: &str,
             execution_device_id: Option<&str>,
             not_before: Option<chrono::DateTime<chrono::Utc>>| {
                ExecutionOutboxEffect {
                    effect_id: "eff_test".into(),
                    kind,
                    work_item_id: "wi_test".into(),
                    assignment_id: Some("as_test".into()),
                    reservation_id: Some("rsv_test".into()),
                    owner_device_id: owner_device_id.into(),
                    coordinator_epoch: 1,
                    execution_device_id: execution_device_id.map(str::to_owned),
                    execution_epoch: Some(1),
                    claim_id: Some("clm_test".into()),
                    claim_revision: Some(1),
                    mandate_revision: Some(1),
                    work_revision: 1,
                    payload_ref: "work_item:wi_test/goal_summary".into(),
                    dependency_fingerprint: None,
                    state,
                    attempt: 0,
                    not_before,
                    created_at: now - chrono::Duration::seconds(10),
                }
            };

        // 仅当前本机已到期的 pending terminal_write 允许自动 drain。
        for not_before in [None, Some(now - chrono::Duration::seconds(1)), Some(now)] {
            let effect = make_effect(
                OutboxState::Pending,
                ExecutionOutboxKind::TerminalWrite,
                "device-a",
                Some("device-a"),
                not_before,
            );
            assert!(automatically_drainable(&effect, "device-a", now));
        }

        // 未到期的 not_before 不可自动 drain。
        assert!(!automatically_drainable(
            &make_effect(
                OutboxState::Pending,
                ExecutionOutboxKind::TerminalWrite,
                "device-a",
                Some("device-a"),
                Some(now + chrono::Duration::seconds(60)),
            ),
            "device-a",
            now,
        ));

        // 历史 ambiguous execution_reserve（本机与跨机）与 pending execution_reserve / runtime_config 均绝不自动 drain。
        for (state, kind, exec_dev) in [
            (
                OutboxState::Ambiguous,
                ExecutionOutboxKind::ExecutionReserve,
                Some("device-a"),
            ),
            (
                OutboxState::Ambiguous,
                ExecutionOutboxKind::ExecutionReserve,
                Some("device-b"),
            ),
            (
                OutboxState::Pending,
                ExecutionOutboxKind::ExecutionReserve,
                Some("device-a"),
            ),
            (
                OutboxState::Pending,
                ExecutionOutboxKind::RuntimeConfig,
                Some("device-a"),
            ),
            (
                OutboxState::Ambiguous,
                ExecutionOutboxKind::TerminalWrite,
                Some("device-a"),
            ),
            (
                OutboxState::Ambiguous,
                ExecutionOutboxKind::RuntimeConfig,
                Some("device-a"),
            ),
        ] {
            let effect = make_effect(state, kind, "device-a", exec_dev, None);
            assert!(
                !automatically_drainable(&effect, "device-a", now),
                "unexpected drainable for state={state:?} kind={kind:?} exec={exec_dev:?}"
            );
        }

        // 外机 owner / 外机或缺失 execution_device_id 不可自动 drain。
        for (owner, exec_dev) in [
            ("device-b", Some("device-a")),
            ("device-a", Some("device-b")),
            ("device-a", None),
        ] {
            let effect = make_effect(
                OutboxState::Pending,
                ExecutionOutboxKind::TerminalWrite,
                owner,
                exec_dev,
                None,
            );
            assert!(
                !automatically_drainable(&effect, "device-a", now),
                "unexpected drainable for owner={owner} exec={exec_dev:?}"
            );
        }

        // Executing / Done / Dropped 终态或在途行绝不自动 drain。
        for kind in [
            ExecutionOutboxKind::TerminalWrite,
            ExecutionOutboxKind::ExecutionReserve,
            ExecutionOutboxKind::RuntimeConfig,
        ] {
            for state in [
                OutboxState::Executing,
                OutboxState::Done,
                OutboxState::Dropped,
            ] {
                let effect = make_effect(state, kind, "device-a", Some("device-a"), None);
                assert!(
                    !automatically_drainable(&effect, "device-a", now),
                    "unexpected drainable for state={state:?} kind={kind:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn schedule_and_drain_consecutive_ticks_not_starved_by_ambiguous_reserves() {
        if crate::test_support::isolated_test(
            "coordination_scheduler_tauri::tests::schedule_and_drain_consecutive_ticks_not_starved_by_ambiguous_reserves",
        ) {
            return;
        }
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, record_verified_runtime_status,
            seed, update_registry_cwd, AgentRunState, AgentStateRegistry,
        };
        use kaya_core::coordination::engine::{AcceptWorkInput, CoordinationEngine};
        use kaya_core::coordination::execution::{
            ClaimExecutionState, ClaimOccupancy, ExecutionClaim, ResourceScope,
        };
        use kaya_core::coordination::model::AgentInstanceKey;
        use kaya_core::coordination::outbox::{ExecutionOutboxEffect, ExecutionOutboxKind};
        use kaya_core::coordination::work::{AcceptanceCriterion, ActionScope};
        use kaya_core::pty::history::{new_terminal_history_store, TerminalHistoryEntry};
        use kaya_core::pty::interaction_watch::{
            AgentUiStatus, InteractionWatcher, TabObservation,
        };
        use kaya_core::pty::writer_store::{dup_master_fd_for_shell, WriterEntry};
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::time::Duration;

        struct ChildGuard(Box<dyn portable_pty::Child + Send + Sync>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        struct PtyRecorder {
            writer: Box<dyn std::io::Write + Send>,
            written: Arc<parking_lot::Mutex<Vec<u8>>>,
        }
        impl std::io::Write for PtyRecorder {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.written.lock().extend_from_slice(buf);
                self.writer.write(buf)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.writer.flush()
            }
        }
        struct LivePane {
            _child: ChildGuard,
            _master: Box<dyn portable_pty::MasterPty + Send>,
            pane_id: String,
            pid: i32,
            generation: String,
            written: Arc<parking_lot::Mutex<Vec<u8>>>,
        }

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("work.sqlite");
        let root_a = dir.path().join("project_a");
        std::fs::create_dir_all(root_a.join("src")).unwrap();

        // 编译一个轻量假 claude 进程，使真实 PTY 前台探测与实例身份复核通过。
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("claude");
        let src = bin_dir.join("agent.c");
        std::fs::write(
            &src,
            r#"#include <stdio.h>
#include <string.h>
int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--help") == 0) {
        puts("agent");
        return 0;
    }
    while (getchar() != EOF) { }
    return 0;
}"#,
        )
        .unwrap();
        let status = std::process::Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&bin)
            .status()
            .unwrap();
        assert!(status.success(), "cc must compile fake claude binary");

        let (engine, actor) = CoordinationEngine::spawn(db_path, "device-a".into()).unwrap();
        engine.configure_home(dir.path());
        kaya_core::memory::store::write_atomic_0600(
            &dir.path().join(".kaya/model-library.json"),
            serde_json::to_string(&serde_json::json!({
                "version": 2,
                "auto_protocols_migrated": true,
                "providers": [{
                    "id": "p_12345678",
                    "name": "Fixture",
                    "models": [{
                        "id": "model-test",
                        "enabled": true,
                        "capabilities": ["tool_use"]
                    }]
                }]
            }))
            .unwrap()
            .as_bytes(),
        )
        .unwrap();
        engine.replace_model_catalog(
            crate::agent_model_sync::coordination_model_catalog_snapshot(&engine)
                .unwrap()
                .catalog()
                .clone(),
        );
        engine
            .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine.cutover_complete(1).await.unwrap();
        let project_a = engine.ensure_project(&root_a).await.unwrap();
        engine
            .enroll_project(
                project_a.clone(),
                "claude-code",
                project_a.revision,
                None,
                false,
                vec![],
            )
            .await
            .unwrap();
        let policy_version = engine
            .store()
            .proactivity_policy()
            .await
            .unwrap()
            .policy_version;

        // 1. 注入 130（>128）条更早的 ambiguous execution_reserve（覆盖跨机 device-b 与本机 device-a），
        //    以及对应的 held 跨机 Claim，再叠加更早的外机 pending 与未来 not_before 干扰行。
        let now = chrono::Utc::now();
        let mut legacy_effects = Vec::with_capacity(133);
        let mut legacy_claims = Vec::with_capacity(130);
        for idx in 0..130usize {
            let is_remote_exec = idx % 2 == 0;
            let created_at =
                now - chrono::Duration::seconds(120) + chrono::Duration::milliseconds(idx as i64);
            let claim_id = format!("clm_legacy_{idx:03}");
            let rsv_id = format!("rsv_legacy_{idx:03}");
            let as_id = format!("as_legacy_{idx:03}");
            let wi_id = format!("wi_legacy_{idx:03}");
            let exec_device = if is_remote_exec {
                "device-b"
            } else {
                "device-a"
            };
            let coord_device = if is_remote_exec {
                "device-a"
            } else {
                "device-b"
            };
            let claim_state = if is_remote_exec {
                ClaimExecutionState::Unknown
            } else {
                ClaimExecutionState::Reserved
            };
            legacy_claims.push(ExecutionClaim {
                claim_id: claim_id.clone(),
                reservation_id: Some(rsv_id.clone()),
                current_assignment_id: as_id.clone(),
                coordinator_device_id: coord_device.into(),
                coordinator_epoch: 1,
                execution_device_id: exec_device.into(),
                execution_epoch: 1,
                agent_instance: AgentInstanceKey {
                    device_id: exec_device.into(),
                    pane_id: format!("legacy-pane-{idx:03}"),
                    agent_id: "claude-code".into(),
                    generation: format!("{}:1", 9000 + idx),
                    native_session_id: None,
                },
                resource_scope: ResourceScope::new([format!("/legacy-remote-scope/repo-{idx}")])
                    .unwrap(),
                execution_state: claim_state,
                occupancy: ClaimOccupancy::Held,
                confirmed: true,
                release_reason: None,
                release_evidence_id: None,
                created_at,
                released_at: None,
                revision: 1,
            });
            legacy_effects.push(ExecutionOutboxEffect {
                effect_id: format!("eff_legacy_amb_res_{idx:03}"),
                kind: ExecutionOutboxKind::ExecutionReserve,
                work_item_id: wi_id,
                assignment_id: Some(as_id),
                reservation_id: Some(rsv_id.clone()),
                owner_device_id: "device-a".into(),
                coordinator_epoch: 1,
                execution_device_id: Some(exec_device.into()),
                execution_epoch: None,
                claim_id: Some(claim_id),
                claim_revision: Some(1),
                mandate_revision: Some(1),
                work_revision: 1,
                payload_ref: format!("execution_reservation:{rsv_id}"),
                dependency_fingerprint: None,
                state: OutboxState::Ambiguous,
                attempt: 1,
                not_before: None,
                created_at,
            });
        }
        for (id, owner, exec_dev, not_before) in [
            (
                "eff_noise_foreign_owner",
                "device-b",
                Some("device-a"),
                None,
            ),
            ("eff_noise_foreign_exec", "device-a", Some("device-b"), None),
            (
                "eff_noise_future_not_before",
                "device-a",
                Some("device-a"),
                Some(now + chrono::Duration::seconds(300)),
            ),
        ] {
            legacy_effects.push(ExecutionOutboxEffect {
                effect_id: id.into(),
                kind: ExecutionOutboxKind::TerminalWrite,
                work_item_id: "wi_noise".into(),
                assignment_id: Some("as_noise".into()),
                reservation_id: Some("rsv_noise".into()),
                owner_device_id: owner.into(),
                coordinator_epoch: 1,
                execution_device_id: exec_dev.map(str::to_owned),
                execution_epoch: Some(1),
                claim_id: Some("clm_noise".into()),
                claim_revision: Some(1),
                mandate_revision: Some(1),
                work_revision: 1,
                payload_ref: "work_item:wi_noise/goal_summary".into(),
                dependency_fingerprint: None,
                state: OutboxState::Pending,
                attempt: 0,
                not_before,
                created_at: now - chrono::Duration::seconds(60),
            });
        }
        engine
            .store()
            .seed_execution_outbox_and_claims_for_test(legacy_effects, legacy_claims)
            .await
            .unwrap();

        let history = new_terminal_history_store();
        let writers = kaya_core::pty::TerminalWriterStore::new();
        let control_grants = kaya_core::llm::control_grants::new_control_grant_store();
        let registry = new_agent_state_registry();
        let catalog = kaya_core::agents::catalog::load_catalog();

        let spawn_live_pane = |pane_id: &str| -> LivePane {
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let mut cmd = portable_pty::CommandBuilder::new(bin.as_os_str());
            cmd.env_clear();
            cmd.cwd(&root_a);
            let child = ChildGuard(pair.slave.spawn_command(cmd).unwrap());
            let pid = child.0.process_id().unwrap();
            drop(pair.slave);

            let alive = Arc::new(AtomicBool::new(true));
            let written = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let fd = dup_master_fd_for_shell(pair.master.as_ref(), Some(pid)).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let (detected_pid, generation) = loop {
                if let kaya_core::agents::running::DetectOutcome::Agent(agent) =
                    kaya_core::agents::running::foreground_agent_outcome(&fd, &catalog)
                {
                    if agent.agent_id == "claude-code" && agent.pid > 0 {
                        if let Some(identity) =
                            kaya_core::agents::instance::input_instance_for_fd(&fd, &catalog)
                        {
                            break (agent.pid, identity.generation());
                        }
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for fake claude pane {pane_id} (pid={pid}) to become foreground"
                );
                std::thread::sleep(Duration::from_millis(20));
            };
            let rec = PtyRecorder {
                writer: pair.master.take_writer().unwrap(),
                written: written.clone(),
            };
            writers.insert(
                pane_id.to_owned(),
                WriterEntry {
                    writer: Arc::new(parking_lot::Mutex::new(Box::new(rec))),
                    alive: alive.clone(),
                    fg_fd: fd,
                    domain: kaya_core::pty::pane_writer::PaneWriteDomain::new(),
                },
            );
            let mut entry = TerminalHistoryEntry::new(alive);
            entry.set_size(24, 80);
            entry.feed("result\r\n❯ \r\nfooter\x1b[2;3H".as_bytes());
            history
                .lock()
                .unwrap()
                .insert(pane_id.to_owned(), Arc::new(std::sync::Mutex::new(entry)));

            seed(
                &registry,
                pane_id,
                "claude-code",
                AgentRunState::Idle,
                String::new(),
                vec![],
                None,
            );
            reconcile_observed_instance(&registry, pane_id, "claude-code", Some(&generation));
            update_registry_cwd(&registry, pane_id, root_a.to_str().unwrap());
            assert!(record_verified_runtime_status(
                &registry,
                pane_id,
                "claude-code",
                Some(generation.clone()),
                AgentUiStatus {
                    model: Some("model-test".into()),
                    permission: Some("accept edits".into()),
                    ..Default::default()
                },
            ));
            kaya_core::llm::control_grants::grant(
                &control_grants,
                pane_id,
                "claude-code".into(),
                detected_pid,
            );
            LivePane {
                _child: child,
                _master: pair.master,
                pane_id: pane_id.to_owned(),
                pid: detected_pid,
                generation,
                written,
            }
        };

        let refresh_idle_proof = |registry: &AgentStateRegistry, pane: &LivePane| {
            let (mut watcher, _) = InteractionWatcher::new(&catalog);
            let obs = TabObservation::from_frame(
                pane.pane_id.clone(),
                Some("claude-code".into()),
                kaya_core::pty::screen_frame::ScreenFrame::for_test_with_cursor(
                    "result\n❯ \nfooter",
                    0,
                    1,
                    2,
                ),
                Some(pane.generation.clone()),
                None,
            );
            for _ in 0..10 {
                watcher.poll(std::slice::from_ref(&obs));
            }
            registry
                .lock()
                .get_mut(&pane.pane_id)
                .unwrap()
                .runtime_idle_proof = watcher.runtime_idle_proof(&obs);
            assert!(
                registry.lock()[&pane.pane_id].runtime_idle_proof.is_some(),
                "idle proof must be populated for {}",
                pane.pane_id
            );
        };

        let pane_1 = spawn_live_pane("local-drain-pane-1");
        let pane_2 = spawn_live_pane("local-drain-pane-2");
        assert!(pane_1.pid > 0 && pane_2.pid > 0);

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
            history,
            writers,
            control_grants,
            kaya_core::llm::config_edit_grants::new_config_edit_grant_store(),
        );
        llm_state.agent_state_registry = registry.clone();
        llm_state.coordination = Some(engine.clone());
        llm_state
            .coordination_coding_mode
            .store(true, Ordering::SeqCst);
        llm_state.coordination_login_access = Arc::new(|| true);

        // 2. Tick 1：创建并派发较新的本机 Pending TerminalWrite #1，执行 schedule_and_drain。
        let (mandate_1, item_1) = engine
            .accept_work(AcceptWorkInput {
                project_id: project_a.project_id.clone(),
                goal_summary: "local goal tick 1".into(),
                acceptance_criteria: vec![AcceptanceCriterion::new("test", "tests pass").unwrap()],
                inputs: vec![],
                declared_write_scope: vec!["src/task_1".into()],
                required_resources: vec![],
                action_scope: vec![ActionScope::Read, ActionScope::Edit, ActionScope::Dispatch],
                resource_scope: vec![],
                policy_version: policy_version.clone(),
                expected_writer_epoch: 1,
            })
            .await
            .unwrap();
        let target_1 = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: pane_1.pane_id.clone(),
            agent_id: "claude-code".into(),
            generation: pane_1.generation.clone(),
            native_session_id: None,
        };
        let _ = engine
            .dispatch_work(
                &item_1.work_item_id,
                target_1,
                item_1.revision,
                mandate_1.revision,
                &registry,
            )
            .await
            .unwrap();
        let effect_1 = engine
            .list_execution_effects(Some(&item_1.work_item_id))
            .await
            .unwrap()
            .into_iter()
            .find(|effect| effect.kind == ExecutionOutboxKind::TerminalWrite)
            .expect("terminal_write effect #1 exists");
        assert_eq!(effect_1.state, OutboxState::Pending);

        refresh_idle_proof(&registry, &pane_1);
        refresh_idle_proof(&registry, &pane_2);
        schedule_and_drain(&llm_state).await.unwrap();

        let after_1 = engine
            .execution_effect(&effect_1.effect_id)
            .await
            .unwrap()
            .expect("effect #1 exists");
        assert_eq!(
            after_1.state,
            OutboxState::Done,
            "Tick 1 必须把较新的本机 Pending TerminalWrite 排空为 Done，不得被 130 条旧 ambiguous reserve 饿死"
        );
        assert_eq!(
            pane_1.written.lock().as_slice(),
            b"local goal tick 1\r",
            "Tick 1 必须实际写入 PTY #1"
        );

        // 3. Tick 2：再创建并派发较新的本机 Pending TerminalWrite #2，连续第二轮执行 schedule_and_drain。
        let (mandate_2, item_2) = engine
            .accept_work(AcceptWorkInput {
                project_id: project_a.project_id.clone(),
                goal_summary: "local goal tick 2".into(),
                acceptance_criteria: vec![AcceptanceCriterion::new("test", "tests pass").unwrap()],
                inputs: vec![],
                declared_write_scope: vec!["src/task_2".into()],
                required_resources: vec![],
                action_scope: vec![ActionScope::Read, ActionScope::Edit, ActionScope::Dispatch],
                resource_scope: vec![],
                policy_version,
                expected_writer_epoch: 1,
            })
            .await
            .unwrap();
        let target_2 = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: pane_2.pane_id.clone(),
            agent_id: "claude-code".into(),
            generation: pane_2.generation.clone(),
            native_session_id: None,
        };
        let _ = engine
            .dispatch_work(
                &item_2.work_item_id,
                target_2,
                item_2.revision,
                mandate_2.revision,
                &registry,
            )
            .await
            .unwrap();
        let effect_2 = engine
            .list_execution_effects(Some(&item_2.work_item_id))
            .await
            .unwrap()
            .into_iter()
            .find(|effect| effect.kind == ExecutionOutboxKind::TerminalWrite)
            .expect("terminal_write effect #2 exists");
        assert_eq!(effect_2.state, OutboxState::Pending);

        refresh_idle_proof(&registry, &pane_1);
        refresh_idle_proof(&registry, &pane_2);
        schedule_and_drain(&llm_state).await.unwrap();

        let after_2 = engine
            .execution_effect(&effect_2.effect_id)
            .await
            .unwrap()
            .expect("effect #2 exists");
        assert_eq!(
            after_2.state,
            OutboxState::Done,
            "Tick 2 必须连续排空较新的本机 Pending TerminalWrite 为 Done"
        );
        assert_eq!(
            pane_2.written.lock().as_slice(),
            b"local goal tick 2\r",
            "Tick 2 必须实际写入 PTY #2"
        );

        // 4. 校验全部 130 条历史 Ambiguous ExecutionReserve、对应 held Claim 与干扰行纹丝不动。
        for idx in 0..130usize {
            let eff_id = format!("eff_legacy_amb_res_{idx:03}");
            let eff = engine
                .execution_effect(&eff_id)
                .await
                .unwrap()
                .expect("legacy reserve effect preserved");
            assert_eq!(
                eff.state,
                OutboxState::Ambiguous,
                "{eff_id} must stay Ambiguous"
            );
            assert_eq!(eff.attempt, 1, "{eff_id} attempt must stay unchanged");

            let clm_id = format!("clm_legacy_{idx:03}");
            let claim = engine
                .execution()
                .claim(&clm_id)
                .await
                .unwrap()
                .expect("legacy claim preserved");
            assert_eq!(
                claim.occupancy,
                ClaimOccupancy::Held,
                "{clm_id} must remain Held and never be falsely released"
            );
        }
        for noise_id in [
            "eff_noise_foreign_owner",
            "eff_noise_foreign_exec",
            "eff_noise_future_not_before",
        ] {
            let eff = engine
                .execution_effect(noise_id)
                .await
                .unwrap()
                .expect("noise effect preserved");
            assert_eq!(
                eff.state,
                OutboxState::Pending,
                "{noise_id} must stay Pending"
            );
            assert_eq!(eff.attempt, 0, "{noise_id} attempt must stay 0");
        }

        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn drain_cancellations_not_starved_by_older_foreign_reservations() {
        use kaya_core::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed, update_registry_cwd,
            AgentRunState,
        };
        use kaya_core::coordination::engine::{AcceptWorkInput, CoordinationEngine};
        use kaya_core::coordination::execution::ReservationState;
        use kaya_core::coordination::model::AgentInstanceKey;
        use kaya_core::coordination::work::{AcceptanceCriterion, ActionScope};
        use std::collections::HashMap;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("work.sqlite");
        let root_b = dir.path().join("project_b");
        let root_a = dir.path().join("project_a");
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::create_dir_all(&root_a).unwrap();

        // 1. 先在 device-b 上制造 130 条（>128）更早的待取消预留。
        let (engine_b, actor_b) =
            CoordinationEngine::spawn(db_path.clone(), "device-b".into()).unwrap();
        engine_b
            .cutover_begin(0, kaya_core::coordination::cutover::LEGACY_WRITER_GATE_V1)
            .await
            .unwrap();
        engine_b.cutover_complete(1).await.unwrap();
        let project_b = engine_b.ensure_project(&root_b).await.unwrap();
        engine_b
            .enroll_project(
                project_b.clone(),
                "claude-code",
                project_b.revision,
                None,
                false,
                vec![],
            )
            .await
            .unwrap();
        let policy_version = engine_b
            .store()
            .proactivity_policy()
            .await
            .unwrap()
            .policy_version;
        let registry_b = new_agent_state_registry();
        for idx in 0..130usize {
            let pane_id = format!("foreign-pane-{idx}");
            let generation = format!("{}:1", 100 + idx);
            seed(
                &registry_b,
                &pane_id,
                "claude-code",
                AgentRunState::Idle,
                String::new(),
                vec![],
                None,
            );
            reconcile_observed_instance(&registry_b, &pane_id, "claude-code", Some(&generation));
            update_registry_cwd(&registry_b, &pane_id, root_b.to_str().unwrap());
            let (mandate, item) = engine_b
                .accept_work(AcceptWorkInput {
                    project_id: project_b.project_id.clone(),
                    goal_summary: format!("foreign goal {idx}"),
                    acceptance_criteria: vec![
                        AcceptanceCriterion::new("test", "tests pass").unwrap()
                    ],
                    inputs: vec![],
                    declared_write_scope: vec![format!("src/foreign_{idx}")],
                    required_resources: vec![],
                    action_scope: vec![ActionScope::Read, ActionScope::Edit, ActionScope::Dispatch],
                    resource_scope: vec![],
                    policy_version: policy_version.clone(),
                    expected_writer_epoch: 1,
                })
                .await
                .unwrap();
            let target = AgentInstanceKey {
                device_id: "device-b".into(),
                pane_id,
                agent_id: "claude-code".into(),
                generation,
                native_session_id: None,
            };
            let _ = engine_b
                .dispatch_work(
                    &item.work_item_id,
                    target,
                    item.revision,
                    mandate.revision,
                    &registry_b,
                )
                .await
                .unwrap();
            let latest = engine_b
                .work_item(&item.work_item_id)
                .await
                .unwrap()
                .unwrap();
            engine_b
                .stop_work(&item.work_item_id, latest.revision, Some(mandate.revision))
                .await
                .unwrap();
        }
        actor_b.shutdown().await.unwrap();

        // 2. 在同一 WorkStore 上以 device-a 创建 1 条较新的本机待取消预留。
        let (engine_a, actor_a) = CoordinationEngine::spawn(db_path, "device-a".into()).unwrap();
        let project_a = engine_a.ensure_project(&root_a).await.unwrap();
        engine_a
            .enroll_project(
                project_a.clone(),
                "claude-code",
                project_a.revision,
                None,
                false,
                vec![],
            )
            .await
            .unwrap();
        let registry_a = new_agent_state_registry();
        seed(
            &registry_a,
            "local-pane-1",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry_a, "local-pane-1", "claude-code", Some("777:1"));
        update_registry_cwd(&registry_a, "local-pane-1", root_a.to_str().unwrap());
        let (mandate_a, item_a) = engine_a
            .accept_work(AcceptWorkInput {
                project_id: project_a.project_id.clone(),
                goal_summary: "local goal".into(),
                acceptance_criteria: vec![AcceptanceCriterion::new("test", "tests pass").unwrap()],
                inputs: vec![],
                declared_write_scope: vec!["src/local".into()],
                required_resources: vec![],
                action_scope: vec![ActionScope::Read, ActionScope::Edit, ActionScope::Dispatch],
                resource_scope: vec![],
                policy_version,
                expected_writer_epoch: 1,
            })
            .await
            .unwrap();
        let local_target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "local-pane-1".into(),
            agent_id: "claude-code".into(),
            generation: "777:1".into(),
            native_session_id: None,
        };
        let dispatch_a = engine_a
            .dispatch_work(
                &item_a.work_item_id,
                local_target,
                item_a.revision,
                mandate_a.revision,
                &registry_a,
            )
            .await
            .unwrap();
        let local_rsv_id = dispatch_a.reservation.reservation_id.clone();
        let latest_a = engine_a
            .work_item(&item_a.work_item_id)
            .await
            .unwrap()
            .unwrap();
        engine_a
            .stop_work(
                &item_a.work_item_id,
                latest_a.revision,
                Some(mandate_a.revision),
            )
            .await
            .unwrap();

        // 证明未过滤查询确实被 128 条旧外机记录占满，漏掉本机预留。
        let unfiltered = engine_a
            .store()
            .pending_execution_cancellations()
            .await
            .unwrap();
        assert_eq!(unfiltered.len(), 128);
        assert!(
            unfiltered.iter().all(|r| r.reservation_id != local_rsv_id),
            "旧未过滤查询应被 128 条更早的外机记录占满"
        );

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
        llm_state.terminal_writers.insert(
            "local-pane-1".into(),
            kaya_core::pty::writer_store::WriterEntry {
                writer: Arc::new(parking_lot::Mutex::new(
                    Box::new(Vec::<u8>::new()) as Box<dyn std::io::Write + Send>
                )),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: kaya_core::pty::writer_store::FgDetectFd::for_test(),
                domain: kaya_core::pty::pane_writer::PaneWriteDomain::new(),
            },
        );
        llm_state.agent_state_registry = registry_a;
        llm_state.coordination = Some(engine_a.clone());

        drain_cancellations(&llm_state).await.unwrap();

        assert!(
            engine_a
                .store()
                .pending_execution_cancellations_for_device("device-a".into())
                .await
                .unwrap()
                .is_empty(),
            "drain_cancellations 必须排干本机待取消预留，不得被 >128 条旧外机记录饿死"
        );
        let settled = engine_a
            .execution_reservation(&local_rsv_id)
            .await
            .unwrap()
            .expect("reservation exists");
        assert_eq!(settled.state, ReservationState::Released);
        // 外机预留不得被本机误结算。
        assert_eq!(
            engine_a
                .store()
                .pending_execution_cancellations_for_device("device-b".into())
                .await
                .unwrap()
                .len(),
            128
        );

        actor_a.shutdown().await.unwrap();
    }
}
