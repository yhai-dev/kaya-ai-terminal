// 本机用户明确请求的实例配置操作；值只在壳层内存，领域只保存哈希与字段名。
use crate::agents::state_registry::{
    entry_snapshot, AgentInstanceState, AgentRunState, AgentStateRegistry,
    CancellationObservationHistory,
};
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::outbox::ExecutionOutboxEffect;
use crate::coordination::work_store::{CoordinationError, CoordinationResult, GateReceipt};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeConfigLease {
    pub effect: ExecutionOutboxEffect,
    pub target: AgentInstanceKey,
    pub patch_hash: String,
}
#[derive(Debug, Clone)]
pub(crate) struct RuntimeConfigIntent {
    pub owner: String,
    pub target: AgentInstanceKey,
    pub project_id: String,
    pub project_revision: u64,
    pub grant_revision: u64,
    pub patch_hash: String,
    pub fields: Vec<String>,
    pub cancellation_history: std::sync::Arc<CancellationObservationHistory>,
}
#[derive(Debug, Clone, Copy)]
pub struct RuntimeConfigSettlement {
    /// 在第一次OS写调用前置位，错误/超时不被当成零写入。
    pub writes_started: bool,
    pub writes_completed: bool,
    pub picker_closed: bool,
    pub identity_current: bool,
    pub all_fields_applied: bool,
}
fn identity(
    registry: &AgentStateRegistry,
    target: &AgentInstanceKey,
    idle: bool,
) -> CoordinationResult<()> {
    identity_entry(
        entry_snapshot(registry, &target.pane_id).as_ref(),
        target,
        idle,
    )
}
fn identity_entry(
    current: Option<&AgentInstanceState>,
    target: &AgentInstanceKey,
    idle: bool,
) -> CoordinationResult<()> {
    let current = current.ok_or(CoordinationError::UnknownInstance)?;
    if !current.observed_instance_checked
        || current.agent_id != target.agent_id
        || current.observed_instance_generation.as_deref() != Some(target.generation.as_str())
        || current.state == AgentRunState::Exited
        || (idle && current.state != AgentRunState::Idle)
        || current
            .last_observation_at
            .elapsed()
            .map_or(true, |age| age.as_secs() > 120)
    {
        return Err(CoordinationError::UnknownInstance);
    }
    Ok(())
}
impl CoordinationEngine {
    pub async fn begin_runtime_config(
        &self,
        target: AgentInstanceKey,
        patch_hash: String,
        fields: Vec<String>,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<RuntimeConfigLease> {
        if target.device_id != self.device_id() {
            return Err(CoordinationError::WorkWriteDenied);
        }
        identity(registry, &target, true)?;
        self.sync_observed_registry(registry).await?;
        let entry =
            entry_snapshot(registry, &target.pane_id).ok_or(CoordinationError::UnknownInstance)?;
        let cwd = entry
            .cwd
            .as_deref()
            .ok_or(CoordinationError::UnknownProject)?;
        let project = self
            .projects()
            .enrolled_project_for_cwd(std::path::Path::new(cwd))
            .ok_or(CoordinationError::ProjectNotEnrolled)?;
        let grant = self
            .project_access_grant(&project.project_id, &target.agent_id)
            .ok_or(CoordinationError::ProjectNotEnrolled)?;
        let mut intent = RuntimeConfigIntent {
            owner: self.device_id().into(),
            target: target.clone(),
            project_id: project.project_id,
            project_revision: project.revision,
            grant_revision: grant.revision,
            patch_hash,
            fields,
            cancellation_history: entry.cancellation_history,
        };
        let registry = registry.clone();
        let projects = self.projects().clone();
        self.store()
            .access(move |store| {
                // 同源history与实际reserve一起登记；锁覆盖事务，不能在两者之间漏掉Busy。
                let current = registry.lock();
                let entry = current.get(&target.pane_id);
                identity_entry(entry, &target, true)?;
                let entry = entry.ok_or(CoordinationError::UnknownInstance)?;
                if !entry.cancellation_history.active() || entry.has_pending_safety_observations() {
                    return Err(CoordinationError::UnknownInstance);
                }
                let cwd = entry
                    .cwd
                    .as_deref()
                    .ok_or(CoordinationError::UnknownProject)?;
                if projects
                    .enrolled_project_for_cwd(std::path::Path::new(cwd))
                    .is_none_or(|project| project.project_id != intent.project_id)
                {
                    return Err(CoordinationError::ProjectNotEnrolled);
                }
                intent.cancellation_history = entry.cancellation_history.clone();
                let result = store.begin_runtime_config(intent);
                drop(current);
                result
            })
            .await
    }
    pub async fn check_runtime_config_gate(
        &self,
        lease: RuntimeConfigLease,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<GateReceipt> {
        self.sync_observed_registry(registry).await?;
        let registry = registry.clone();
        let projects = self.projects().clone();
        self.store()
            .access(move |store| {
                let current = registry.lock();
                let entry = current
                    .get(&lease.target.pane_id)
                    .ok_or(CoordinationError::UnknownInstance)?;
                store
                    .with_gate_receipt(|store| {
                        identity_entry(Some(entry), &lease.target, false)?;
                        if !store.runtime_config_observation_matches(&lease, Some(entry)) {
                            return Err(CoordinationError::UnknownInstance);
                        }
                        let cwd = entry
                            .cwd
                            .as_deref()
                            .ok_or(CoordinationError::UnknownProject)?;
                        let project = projects
                            .enrolled_project_for_cwd(std::path::Path::new(cwd))
                            .ok_or(CoordinationError::ProjectNotEnrolled)?;
                        let item = store
                            .work_item(&lease.effect.work_item_id)?
                            .ok_or(CoordinationError::UnknownWorkEntity)?;
                        if item.project_id.as_deref() != Some(project.project_id.as_str()) {
                            return Err(CoordinationError::ProjectNotEnrolled);
                        }
                        // sync之后其它pane仍可开始原帧采样；未知写范围必须阻止本次真实按键。
                        if current.values().any(|entry| {
                            entry.has_pending_safety_observations()
                                || (entry.state != AgentRunState::Exited
                                    && !entry.safety_observation_continuous())
                        }) {
                            return Err(CoordinationError::UnknownInstance);
                        }
                        store.check_runtime_config_gate(&lease)?;
                        Ok(())
                    })
                    .map(|receipt| receipt.bind_cwd(entry))
            })
            .await
    }
    pub async fn check_legacy_runtime_config_gate(
        &self,
        expected_writer_epoch: u64,
        target: AgentInstanceKey,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<GateReceipt> {
        if target.device_id != self.device_id() {
            return Err(CoordinationError::WorkWriteDenied);
        }
        let registry = registry.clone();
        self.store()
            .access(move |store| {
                let current = registry.lock();
                let entry = current
                    .get(&target.pane_id)
                    .ok_or(CoordinationError::UnknownInstance)?;
                identity_entry(Some(entry), &target, false)?;
                store
                    .with_gate_receipt(|store| {
                        let current = store.scheduling_authority()?;
                        if current.authority
                            != crate::coordination::model::SchedulingAuthority::Legacy
                            || current.writer_epoch != expected_writer_epoch
                            || current.tombstone
                        {
                            return Err(CoordinationError::WorkWriteDenied);
                        }
                        Ok(())
                    })
                    .map(|receipt| receipt.bind_cwd(entry))
            })
            .await
    }
    pub async fn settle_runtime_config(
        &self,
        lease: RuntimeConfigLease,
        mut evidence: RuntimeConfigSettlement,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<()> {
        // 持域phase仍有效时先消费全部原帧；最终锁内还要拒绝同步之后新到的pending。
        // Running占位可能返回UnknownInstance，实际目标仍须通过下方原Arc/强身份屏障。
        let observations_synchronized = matches!(
            self.sync_observed_registry(registry).await,
            Ok(()) | Err(CoordinationError::UnknownInstance)
        );
        let registry = registry.clone();
        self.store()
            .access(move |store| {
                // 异步observer可能积压；直接在最终事务屏障核对同源的永久Busy历史。
                // registry锁持有至commit，避免核验后、释放前插入新的用户Busy。
                let current = registry.lock();
                let entry = current.get(&lease.target.pane_id);
                evidence.identity_current &= identity_entry(entry, &lease.target, false).is_ok();
                let result =
                    store.settle_runtime_config(&lease, evidence, entry, observations_synchronized);
                drop(current);
                result
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::state_registry::{
        apply_payload, new_agent_state_registry, reconcile_observed_instance, seed,
        update_registry_cwd,
    };
    use crate::coordination::execution::ClaimExecutionState;
    use crate::coordination::outbox::OutboxState;
    use crate::coordination::work_store::WorkStoreActor;
    use crate::pty::status_sink::TuiInteractionPayload;

    async fn fixture() -> (
        tempfile::TempDir,
        CoordinationEngine,
        WorkStoreActor,
        AgentStateRegistry,
        RuntimeConfigLease,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite3"), "device-a".into())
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
            "pane-config",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        let target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-config".into(),
            agent_id: "claude-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        reconcile_observed_instance(
            &registry,
            "pane-config",
            "claude-code",
            Some(&target.generation),
        );
        update_registry_cwd(&registry, "pane-config", root.to_str().unwrap());
        let lease = engine
            .begin_runtime_config(target, "a".repeat(64), vec!["thinking".into()], &registry)
            .await
            .unwrap();
        (directory, engine, actor, registry, lease)
    }

    fn event(registry: &AgentStateRegistry, kind: &'static str) {
        apply_payload(
            &mut registry.lock(),
            &TuiInteractionPayload {
                kind,
                tab_id: "pane-config".into(),
                agent_id: "claude-code".into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            },
            std::time::SystemTime::now(),
        );
    }

    fn zero_write() -> RuntimeConfigSettlement {
        RuntimeConfigSettlement {
            writes_started: false,
            writes_completed: false,
            picker_closed: true,
            identity_current: true,
            all_fields_applied: false,
        }
    }

    fn pause_actor(
        store: crate::coordination::work_store::WorkStoreHandle,
    ) -> (
        impl std::future::Future<Output = CoordinationResult<()>>,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let operation = async move {
            store
                .access(move |_| {
                    entered.send(()).unwrap();
                    wait.recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                    Ok(())
                })
                .await
        };
        (operation, ready, release)
    }

    #[test]
    fn runtime_identity_ignores_event_age_after_a_fresh_watcher_reconcile() {
        for agent_id in ["kimi-code", "claude-code", "codex", "opencode"] {
            let registry = new_agent_state_registry();
            seed(
                &registry,
                "pane-config",
                agent_id,
                AgentRunState::Idle,
                String::new(),
                vec![],
                None,
            );
            reconcile_observed_instance(&registry, "pane-config", agent_id, Some("42:1"));
            registry
                .lock()
                .get_mut("pane-config")
                .unwrap()
                .last_event_at = std::time::SystemTime::now() - std::time::Duration::from_secs(121);
            let target = AgentInstanceKey {
                device_id: "device-a".into(),
                pane_id: "pane-config".into(),
                agent_id: agent_id.into(),
                generation: "42:1".into(),
                native_session_id: None,
            };
            identity_entry(
                entry_snapshot(&registry, "pane-config").as_ref(),
                &target,
                true,
            )
            .unwrap_or_else(|error| panic!("{agent_id} quiet instance was rejected: {error:?}"));
        }
    }

    #[test]
    fn runtime_identity_rejects_stale_watcher_observation() {
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-config",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane-config", "claude-code", Some("42:1"));
        registry
            .lock()
            .get_mut("pane-config")
            .unwrap()
            .last_observation_at =
            std::time::SystemTime::now() - std::time::Duration::from_secs(121);
        let target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-config".into(),
            agent_id: "claude-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        assert!(matches!(
            identity_entry(
                entry_snapshot(&registry, "pane-config").as_ref(),
                &target,
                true,
            ),
            Err(CoordinationError::UnknownInstance)
        ));
    }

    #[tokio::test]
    async fn legacy_runtime_gate_ignores_event_age_after_a_fresh_watcher_reconcile() {
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite3"), "device-a".into())
                .unwrap();
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-config",
            "kimi-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane-config", "kimi-code", Some("42:1"));
        registry
            .lock()
            .get_mut("pane-config")
            .unwrap()
            .last_event_at = std::time::SystemTime::now() - std::time::Duration::from_secs(121);
        let target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-config".into(),
            agent_id: "kimi-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        engine
            .check_legacy_runtime_config_gate(0, target, &registry)
            .await
            .unwrap();
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn coordination_runtime_gate_ignores_event_age_after_a_fresh_watcher_reconcile() {
        let (_directory, engine, actor, registry, lease) = fixture().await;
        registry
            .lock()
            .get_mut("pane-config")
            .unwrap()
            .last_event_at = std::time::SystemTime::now() - std::time::Duration::from_secs(121);
        engine
            .check_runtime_config_gate(lease, &registry)
            .await
            .unwrap();
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn runtime_key_gate_rechecks_other_pane_capture_after_sync_before_actor_execution() {
        for arrival in 0..3 {
            let (_directory, engine, actor, registry, lease) = fixture().await;
            seed(
                &registry,
                "pane-other",
                "claude-code",
                if arrival == 2 {
                    AgentRunState::Exited
                } else {
                    AgentRunState::Idle
                },
                String::new(),
                vec![],
                None,
            );
            reconcile_observed_instance(&registry, "pane-other", "claude-code", Some("43:1"));
            engine
                .check_runtime_config_gate(lease.clone(), &registry)
                .await
                .unwrap();
            let (first, first_ready, first_release) = pause_actor(engine.store().clone());
            tokio::pin!(first);
            assert!(futures::poll!(first.as_mut()).is_pending());
            first_ready.await.unwrap();
            let gate = engine.check_runtime_config_gate(lease, &registry);
            tokio::pin!(gate);
            // sync的continuity事务先排在第一道actor屏障之后。
            assert!(futures::poll!(gate.as_mut()).is_pending());
            let (second, second_ready, second_release) = pause_actor(engine.store().clone());
            tokio::pin!(second);
            assert!(futures::poll!(second.as_mut()).is_pending());
            first_release.send(()).unwrap();
            second_ready.await.unwrap();
            // 手动驱动sync到reconcile事务，actor尚不可执行最终Gate。
            assert!(futures::poll!(gate.as_mut()).is_pending());
            let (third, third_ready, third_release) = pause_actor(engine.store().clone());
            tokio::pin!(third);
            assert!(futures::poll!(third.as_mut()).is_pending());
            second_release.send(()).unwrap();
            third_ready.await.unwrap();
            // 这次poll完成全部sync及ack，将最终Gate排在第三道屏障之后。
            assert!(futures::poll!(gate.as_mut()).is_pending());
            let capture = if arrival == 0 {
                Some(
                    crate::agents::state_registry::begin_safety_observation_capture(
                        &registry,
                        "pane-other",
                    ),
                )
            } else {
                if arrival == 1 {
                    reconcile_observed_instance(&registry, "pane-other", "claude-code", None);
                }
                None
            };
            third_release.send(()).unwrap();
            let result = gate.await;
            first.await.unwrap();
            second.await.unwrap();
            third.await.unwrap();
            assert_eq!(
                result.is_ok(),
                arrival == 2,
                "otherpane arrival={arrival}: {result:?}"
            );
            drop(capture);
            actor.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn zero_write_settlement_preserves_registry_busy_history_before_observer_delivery() {
        for state in ["busy", "waiting"] {
            let (_directory, engine, actor, registry, lease) = fixture().await;
            // 真实watcher先更新registry；异步coordination observer仍积压，DB没有Busy。
            event(&registry, state);
            event(&registry, "idle");
            engine
                .settle_runtime_config(lease.clone(), zero_write(), &registry)
                .await
                .unwrap();
            let claim = engine
                .execution()
                .claim(lease.effect.claim_id.as_deref().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert!(
                claim.is_held(),
                "{state}→Idle在observer交付前也不能释放真实用户工作"
            );
            assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
            assert!(claim.release_evidence_id.is_none());
            assert_eq!(
                engine
                    .execution_effect(&lease.effect.effect_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                OutboxState::Ambiguous
            );
            // 已经收敛为观察缺口的同一lease，迟到核验结果不能消除持久屏障。
            let mut late = zero_write();
            late.writes_started = true;
            late.writes_completed = true;
            late.all_fields_applied = true;
            engine
                .settle_runtime_config(lease.clone(), late, &registry)
                .await
                .unwrap();
            assert!(engine
                .execution()
                .claim(lease.effect.claim_id.as_deref().unwrap())
                .await
                .unwrap()
                .unwrap()
                .is_held());
            assert!(engine
                .begin_runtime_config(
                    lease.target,
                    "b".repeat(64),
                    vec!["thinking".into()],
                    &registry
                )
                .await
                .is_err());
            actor.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn zero_write_settlement_requires_the_original_continuous_registry_history() {
        for replace in [false, true] {
            let (_directory, engine, actor, registry, lease) = fixture().await;
            registry.lock().remove("pane-config");
            if replace {
                seed(
                    &registry,
                    "pane-config",
                    "claude-code",
                    AgentRunState::Idle,
                    String::new(),
                    vec![],
                    None,
                );
                reconcile_observed_instance(
                    &registry,
                    "pane-config",
                    "claude-code",
                    Some(&lease.target.generation),
                );
            }
            engine
                .settle_runtime_config(lease.clone(), zero_write(), &registry)
                .await
                .unwrap();
            let claim = engine
                .execution()
                .claim(lease.effect.claim_id.as_deref().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert!(
                claim.is_held(),
                "移除或重建的registry不能替代原预留观察历史"
            );
            assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
            assert!(claim.release_evidence_id.is_none());
            actor.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn completed_runtime_settlement_drains_unpersisted_independent_busy_before_release() {
        let (_directory, engine, actor, registry, lease) = fixture().await;
        event(&registry, "busy");
        event(&registry, "idle");
        let mut completed = zero_write();
        completed.writes_started = true;
        completed.writes_completed = true;
        completed.all_fields_applied = true;
        engine
            .settle_runtime_config(lease.clone(), completed, &registry)
            .await
            .unwrap();
        let claim = engine
            .execution()
            .claim(lease.effect.claim_id.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(
            claim.is_held(),
            "最后一键之后尚未交付的独立Busy不能被成功配置回执释放"
        );
        assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
        assert!(claim.release_evidence_id.is_none());
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn completed_runtime_settlement_rejects_identity_restored_after_observation_gap() {
        let (_directory, engine, actor, registry, lease) = fixture().await;
        reconcile_observed_instance(&registry, "pane-config", "claude-code", None);
        reconcile_observed_instance(
            &registry,
            "pane-config",
            "claude-code",
            Some(&lease.target.generation),
        );
        let completed = RuntimeConfigSettlement {
            writes_started: true,
            writes_completed: true,
            picker_closed: true,
            identity_current: true,
            all_fields_applied: true,
        };
        engine
            .settle_runtime_config(lease.clone(), completed, &registry)
            .await
            .unwrap();
        let claim = engine
            .execution()
            .claim(lease.effect.claim_id.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(
            claim.is_held(),
            "恢复同一代号不能替代中间断开的原观察连续性"
        );
        assert_eq!(claim.execution_state, ClaimExecutionState::Unknown);
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn zero_write_settlement_releases_a_clean_continuous_reservation() {
        let (_directory, engine, actor, registry, lease) = fixture().await;
        engine
            .settle_runtime_config(lease.clone(), zero_write(), &registry)
            .await
            .unwrap();
        let claim = engine
            .execution()
            .claim(lease.effect.claim_id.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(!claim.is_held());
        assert_eq!(
            claim.release_reason,
            Some(crate::coordination::execution::ReleaseReason::CancelledBeforeDelivery)
        );
        assert_eq!(
            engine
                .execution_effect(&lease.effect.effect_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            OutboxState::Dropped
        );
        actor.shutdown().await.unwrap();
    }
}
