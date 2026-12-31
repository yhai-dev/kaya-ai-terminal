use crate::agents::state_registry::{snapshot, AgentRunState, AgentStateRegistry};
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::execution_registry::ExecutionRegistry;
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::work_store::{CoordinationError, CoordinationResult};
use chrono::{DateTime, Utc};

#[derive(Debug, Clone)]
pub struct ObservedBusyFact {
    pub captured_at: Option<std::time::Instant>,
    pub frame_fingerprint: Option<String>,
    pub history_token: Option<(String, u64)>,
    pub instance: AgentInstanceKey,
    pub project_id: Option<String>,
    pub canonical_root: Option<String>,
    pub observed_at: DateTime<Utc>,
}
impl ExecutionRegistry {
    pub async fn sync_observed_registry(
        &self,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<()> {
        let mut facts = Vec::new();
        let mut scope_facts = Vec::new();
        let mut acknowledgements = Vec::new();
        let mut continuity_gaps = Vec::new();
        let mut gap_acknowledgements = Vec::new();
        let mut unknown = false;
        for (pane, entry) in snapshot(registry) {
            let coordinates = entry.agent_id != crate::agents::catalog::ANTIGRAVITY_CLI_ID;
            if coordinates
                && entry.state != AgentRunState::Exited
                && entry.observed_instance_checked
            {
                if let Some(generation) = &entry.observed_instance_generation {
                    scope_facts.push((
                        AgentInstanceKey {
                            device_id: self.device_id().into(),
                            pane_id: pane.clone(),
                            agent_id: entry.agent_id.clone(),
                            generation: generation.clone(),
                            native_session_id: None,
                        },
                        entry.cwd.clone(),
                    ));
                }
            }
            let mut histories = entry.retired_busy_histories.clone();
            let current_observations = entry.cancellation_history.observations();
            if let Some(current) = entry.current_busy_history() {
                histories.push(current);
            } else if !current_observations.is_empty() {
                unknown = true;
            }
            if coordinates
                && current_observations.is_empty()
                && entry.state == AgentRunState::Running
            {
                // Running占位只拒本轮Gate，不捏造用户工作；退休历史仍先可靠落库。
                unknown = true;
            }
            unknown |= entry.history_capacity_exhausted
                || (entry.state != AgentRunState::Exited && !entry.safety_observation_continuous());
            unknown |= entry.cancellation_history.has_inflight_capture()
                || entry
                    .retired_busy_histories
                    .iter()
                    .any(|history| history.history.has_inflight_capture());
            for history in histories {
                if history.history.pending_continuity_gap() {
                    continuity_gaps.push(AgentInstanceKey {
                        device_id: self.device_id().into(),
                        pane_id: pane.clone(),
                        agent_id: history.agent_id.clone(),
                        generation: history.generation.clone(),
                        native_session_id: None,
                    });
                    gap_acknowledgements.push(history.history.clone());
                }
                let observations = history.history.observations();
                if let Some(last) = observations.last() {
                    acknowledgements.push((history.history.clone(), last.sequence));
                }
                for observation in observations {
                    facts.push(ObservedBusyFact {
                        captured_at: observation.captured_at,
                        frame_fingerprint: observation.frame_fingerprint.clone(),
                        history_token: Some(history.history.token(observation.sequence)),
                        instance: AgentInstanceKey {
                            device_id: self.device_id().into(),
                            pane_id: pane.clone(),
                            agent_id: history.agent_id.clone(),
                            generation: history.generation.clone(),
                            native_session_id: None,
                        },
                        project_id: observation.scope.project_id.clone(),
                        // 只复制采样时的原范围；当前cwd和重新解析的历史路径都不能替代它。
                        canonical_root: observation.scope.canonical_root.clone(),
                        observed_at: DateTime::<Utc>::from(observation.observed_at),
                    });
                }
            }
        }
        self.store_handle()
            .access(move |store| store.fence_observation_continuity(continuity_gaps))
            .await?;
        self.store_handle()
            .access(move |store| store.reconcile_speculative_roots(scope_facts))
            .await?;
        // 每实例有界历史不可因多pane积累超出单事务容量；任一批失败仍拒绝写Gate。
        for chunk in facts.chunks(512) {
            self.store_handle()
                .sync_observed_busy(chunk.to_vec())
                .await?;
        }
        // 必须全批提交才回收快照之前的槽；并发新Busy序列继续保留。
        for history in gap_acknowledgements {
            history.acknowledge_continuity_gap();
        }
        for (history, sequence) in acknowledgements {
            history.acknowledge_through(sequence);
        }
        for entry in registry.lock().values_mut() {
            entry.acknowledge_busy_histories();
        }
        if unknown {
            return Err(CoordinationError::UnknownInstance);
        }
        Ok(())
    }
}

impl CoordinationEngine {
    pub async fn sync_observed_registry(
        &self,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<()> {
        self.execution().sync_observed_registry(registry).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::state_registry::{reconcile_observed_instance, seed, RegistrySink};
    use crate::pty::status_sink::{AgentStatusSink, TuiInteractionPayload};

    // macOS默认temp父目录含长随机token，Strict scrub会故意把该范围降为unknown。
    // 范围回归使用独立短路径，避免拿隐私降级测试冒充范围保留测试。
    fn scope_test_directory() -> tempfile::TempDir {
        #[cfg(unix)]
        {
            tempfile::tempdir_in("/tmp").unwrap()
        }
        #[cfg(not(unix))]
        {
            tempfile::tempdir().unwrap()
        }
    }

    #[tokio::test]
    async fn observable_agy_does_not_pause_scheduling_or_discard_retired_collaborative_history() {
        use crate::agents::catalog::ANTIGRAVITY_CLI_ID;
        let directory = scope_test_directory();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device".into())
                .unwrap();
        let registry = crate::agents::state_registry::new_agent_state_registry();
        seed(
            &registry,
            "switched-pane",
            "codex",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "switched-pane", "codex", Some("42:1"));
        RegistrySink::new(registry.clone()).emit(&TuiInteractionPayload {
            kind: "agent_appeared",
            tab_id: "switched-pane".into(),
            agent_id: ANTIGRAVITY_CLI_ID.into(),
            excerpt: String::new(),
            options: vec![],
            status: None,
        });
        reconcile_observed_instance(&registry, "switched-pane", ANTIGRAVITY_CLI_ID, Some("43:1"));

        engine.sync_observed_registry(&registry).await.unwrap();
        let claims = engine.execution().held_claims().await.unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].agent_instance.agent_id, "codex");
        let agy = AgentInstanceKey {
            device_id: "device".into(),
            pane_id: "switched-pane".into(),
            agent_id: ANTIGRAVITY_CLI_ID.into(),
            generation: "43:1".into(),
            native_session_id: None,
        };
        assert!(!engine.execution().reservation_target(&registry, &agy).alive);
        reconcile_observed_instance(&registry, "switched-pane", ANTIGRAVITY_CLI_ID, None);
        engine.sync_observed_registry(&registry).await.unwrap();
        let entry =
            crate::agents::state_registry::entry_snapshot(&registry, "switched-pane").unwrap();
        assert!(entry.try_safety_observation_ready());
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn busy_scope_uses_original_capture_and_cwd_changes_only_widen() {
        use crate::agents::state_registry::{
            begin_safety_observation_capture_with_projects, update_registry_cwd,
        };
        use crate::coordination::model::ProjectEnrollment;
        let directory = scope_test_directory();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device".into())
                .unwrap();
        let mut roots = Vec::new();
        for name in ["project-a", "project-b"] {
            let root = directory.path().join(name);
            std::fs::create_dir(&root).unwrap();
            let mut project = engine.ensure_project(&root).await.unwrap();
            project.enrollment = ProjectEnrollment::Enrolled;
            engine.projects().apply_project(project.clone(), None);
            roots.push(project.canonical_root);
        }
        let registry = crate::agents::state_registry::new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane", "claude-code", Some("42:1"));
        let observation = crate::pty::interaction_watch::TabObservation::from_frame(
            "pane".into(),
            Some("claude-code".into()),
            crate::pty::screen_frame::ScreenFrame::for_test("", 0),
            Some("42:1".into()),
            None,
        );
        update_registry_cwd(&registry, "pane", &roots[0]);
        assert_eq!(
            engine
                .projects()
                .capture_observed_scope(Some(&roots[0]))
                .canonical_root,
            Some(roots[0].clone()),
            "fixture必须先具备已接入范围"
        );
        begin_safety_observation_capture_with_projects(&registry, "pane", engine.projects())
            .publish_related_frame(
                &observation,
                Some(std::time::Instant::now()),
                Some("same-frame".into()),
            );
        assert_eq!(
            crate::agents::state_registry::entry_snapshot(&registry, "pane")
                .unwrap()
                .cancellation_history
                .observations()[0]
                .scope
                .canonical_root,
            Some(roots[0].clone()),
            "原帧必须保存A范围"
        );
        // 同步前已经切到B，不能把当前cwd伪装成A的原始范围。
        update_registry_cwd(&registry, "pane", &roots[1]);
        engine.sync_observed_registry(&registry).await.unwrap();
        let claims = engine.execution().held_claims().await.unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(
            claims[0].resource_scope.resources,
            vec![roots[0].replace('\\', "/")]
        );
        assert!(
            !claims[0].resource_scope.overlaps(
                &crate::coordination::execution::ResourceScope::new(vec![roots[1].clone()])
                    .unwrap()
            ),
            "项目A的Busy历史不能污染不相交项目B"
        );
        begin_safety_observation_capture_with_projects(&registry, "pane", engine.projects())
            .publish_related_frame(
                &observation,
                Some(std::time::Instant::now()),
                Some("same-frame".into()),
            );
        engine.sync_observed_registry(&registry).await.unwrap();
        let mut expected: Vec<_> = roots.iter().map(|root| root.replace('\\', "/")).collect();
        expected.sort();
        assert_eq!(
            engine.execution().held_claims().await.unwrap()[0]
                .resource_scope
                .resources,
            expected
        );
        update_registry_cwd(&registry, "pane", "/unresolved-original-cwd");
        begin_safety_observation_capture_with_projects(&registry, "pane", engine.projects())
            .publish_related_frame(
                &observation,
                Some(std::time::Instant::now()),
                Some("same-frame".into()),
            );
        engine.sync_observed_registry(&registry).await.unwrap();
        assert_eq!(
            engine.execution().held_claims().await.unwrap()[0]
                .resource_scope
                .resources,
            vec!["*"]
        );
        update_registry_cwd(&registry, "pane", &roots[0]);
        begin_safety_observation_capture_with_projects(&registry, "pane", engine.projects())
            .publish_related_frame(
                &observation,
                Some(std::time::Instant::now()),
                Some("same-frame".into()),
            );
        engine.sync_observed_registry(&registry).await.unwrap();
        assert_eq!(
            engine.execution().held_claims().await.unwrap()[0]
                .resource_scope
                .resources,
            vec!["*"]
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cwd_aba_during_native_sample_cannot_reuse_original_known_scope() {
        use crate::agents::state_registry::{
            begin_safety_observation_capture_with_projects, update_registry_cwd,
        };
        use crate::coordination::model::ProjectEnrollment;
        let directory = scope_test_directory();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device".into())
                .unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let mut project = engine.ensure_project(&root).await.unwrap();
        project.enrollment = ProjectEnrollment::Enrolled;
        engine.projects().apply_project(project.clone(), None);
        let registry = crate::agents::state_registry::new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane", "claude-code", Some("42:1"));
        update_registry_cwd(&registry, "pane", root.to_str().unwrap());
        assert_eq!(
            engine
                .projects()
                .capture_observed_scope(root.to_str())
                .canonical_root,
            Some(project.canonical_root.clone())
        );
        assert_eq!(
            crate::coordination::model::clean_metadata(&project.canonical_root, 256),
            Some(project.canonical_root.clone())
        );
        let capture =
            begin_safety_observation_capture_with_projects(&registry, "pane", engine.projects());
        update_registry_cwd(&registry, "pane", "/another-project");
        update_registry_cwd(&registry, "pane", root.to_str().unwrap());
        capture.publish_related_frame(
            &crate::pty::interaction_watch::TabObservation::from_frame(
                "pane".into(),
                Some("claude-code".into()),
                crate::pty::screen_frame::ScreenFrame::for_test("", 0),
                Some("42:1".into()),
                None,
            ),
            Some(std::time::Instant::now()),
            Some("frame".into()),
        );
        engine.sync_observed_registry(&registry).await.unwrap();
        assert_eq!(
            engine.execution().held_claims().await.unwrap()[0]
                .resource_scope
                .resources,
            vec!["*"]
        );
        actor.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retired_busy_scope_never_resolves_a_relinked_historical_path() {
        use crate::agents::state_registry::{
            begin_safety_observation_capture_with_projects, update_registry_cwd,
        };
        use crate::coordination::model::ProjectEnrollment;
        let directory = scope_test_directory();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device".into())
                .unwrap();
        let a = directory.path().join("a");
        let b = directory.path().join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let mut project = engine.ensure_project(&a).await.unwrap();
        project.enrollment = ProjectEnrollment::Enrolled;
        engine.projects().apply_project(project.clone(), None);
        let link = directory.path().join("cwd");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let registry = crate::agents::state_registry::new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane", "claude-code", Some("42:1"));
        update_registry_cwd(&registry, "pane", link.to_str().unwrap());
        let observation = crate::pty::interaction_watch::TabObservation::from_frame(
            "pane".into(),
            Some("claude-code".into()),
            crate::pty::screen_frame::ScreenFrame::for_test("", 0),
            Some("42:1".into()),
            None,
        );
        begin_safety_observation_capture_with_projects(&registry, "pane", engine.projects())
            .publish_related_frame(
                &observation,
                Some(std::time::Instant::now()),
                Some("frame".into()),
            );
        let entry = crate::agents::state_registry::entry_snapshot(&registry, "pane").unwrap();
        let busy = entry.cancellation_history.observations()[0].clone();
        let mut delayed = crate::coordination::engine::CoordinationObservation::new(
            AgentInstanceKey {
                device_id: "device".into(),
                pane_id: "pane".into(),
                agent_id: "claude-code".into(),
                generation: "42:1".into(),
                native_session_id: None,
            },
            DateTime::<Utc>::from(busy.observed_at),
            Some(link.clone()),
        );
        delayed.observed_busy = true;
        delayed.captured_at = busy.captured_at;
        delayed.frame_fingerprint = busy.frame_fingerprint;
        delayed.history_token = Some(entry.cancellation_history.token(busy.sequence));
        delayed.busy_scope = Some(busy.scope);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&b, &link).unwrap();
        reconcile_observed_instance(&registry, "pane", "claude-code", Some("43:1"));
        // 异步envelope先到、registry退休历史后到，两个入口都必须保留原A范围。
        engine.observe(delayed).await.unwrap();
        assert!(
            matches!(
                engine.sync_observed_registry(&registry).await,
                Err(CoordinationError::UnknownInstance)
            ),
            "新实例仍是Running占位，旧历史消费不授予新实例写许可"
        );
        let claims = engine.execution().held_claims().await.unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].agent_instance.generation, "42:1");
        assert_eq!(
            claims[0].resource_scope.resources,
            vec![project.canonical_root.replace('\\', "/")]
        );
        actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn exited_instance_sync_waits_for_sampling_and_preserves_existing_work() {
        for had_work in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (engine, actor) =
                CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device".into())
                    .unwrap();
            let registry = crate::agents::state_registry::new_agent_state_registry();
            seed(
                &registry,
                "gone-pane",
                "claude-code",
                AgentRunState::Idle,
                String::new(),
                vec![],
                None,
            );
            reconcile_observed_instance(&registry, "gone-pane", "claude-code", Some("42:1"));
            let sink = RegistrySink::new(registry.clone());
            if had_work {
                sink.emit(&TuiInteractionPayload {
                    kind: "busy",
                    tab_id: "gone-pane".into(),
                    agent_id: "claude-code".into(),
                    excerpt: String::new(),
                    options: vec![],
                    status: None,
                });
            }
            let capture = crate::agents::state_registry::begin_safety_observation_capture(
                &registry,
                "gone-pane",
            );
            reconcile_observed_instance(&registry, "gone-pane", "claude-code", None);
            sink.emit(&TuiInteractionPayload {
                kind: "agent_exited",
                tab_id: "gone-pane".into(),
                agent_id: "claude-code".into(),
                excerpt: String::new(),
                options: vec![],
                status: None,
            });
            assert!(
                matches!(
                    engine.sync_observed_registry(&registry).await,
                    Err(CoordinationError::UnknownInstance)
                ),
                "未完成采样必须继续挡写"
            );
            drop(capture);
            let synced = engine.sync_observed_registry(&registry).await;
            assert!(
                synced.is_ok(),
                "已退出且采样结算的条目不应永久挡住无关实例: {synced:?}"
            );
            let held = engine.execution().held_claims().await.unwrap();
            assert_eq!(
                held.len(),
                usize::from(had_work),
                "既有繁忙事实保留占用，空历史不制造Observed工作"
            );
            if had_work {
                assert!(held[0].is_held());
            }
            actor.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn failed_capture_and_unknown_same_identity_durably_fence_only_original_claim() {
        use crate::coordination::execution::{
            request_fingerprint, ClaimExecutionState, ClaimOccupancy, ExecutionRequest,
            ReservationState, ResourceScope,
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("work.sqlite");
        let (engine, actor) = CoordinationEngine::spawn(&path, "device".into()).unwrap();
        let registry = crate::agents::state_registry::new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane", "claude-code", Some("42:1"));
        let target = AgentInstanceKey {
            device_id: "device".into(),
            pane_id: "pane".into(),
            agent_id: "claude-code".into(),
            generation: "42:1".into(),
            native_session_id: None,
        };
        let scope = ResourceScope::new(vec!["/repo".into()]).unwrap();
        let request = ExecutionRequest {
            reservation_id: "original-reserve".into(),
            owner_device_id: "home".into(),
            coordinator_epoch: 1,
            assignment_id: "original-assignment".into(),
            request_fingerprint: request_fingerprint(
                "original-assignment",
                "home",
                1,
                "device",
                &target,
                &scope,
            ),
            agent_instance: target,
            resource_scope: scope,
            state: ReservationState::Prepared,
            claim_id: None,
            execution_epoch: None,
            claim_revision: None,
            denial_code: None,
            received_at: Utc::now(),
            revision: 1,
        };
        let outcome = engine
            .execution()
            .reserve_from_watcher(request, &registry)
            .await
            .unwrap();
        let original = outcome.claim.unwrap();
        let capture =
            crate::agents::state_registry::begin_safety_observation_capture(&registry, "pane");
        assert!(
            matches!(
                engine.sync_observed_registry(&registry).await,
                Err(CoordinationError::UnknownInstance)
            ),
            "在途采样先拒写，不伪造Busy工作"
        );
        drop(capture);
        reconcile_observed_instance(&registry, "pane", "claude-code", Some("42:1"));
        assert!(matches!(
            engine.sync_observed_registry(&registry).await,
            Err(CoordinationError::UnknownInstance)
        ));
        let claims = engine.execution().held_claims().await.unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].claim_id, original.claim_id);
        assert_eq!(claims[0].execution_state, ClaimExecutionState::Unknown);
        assert!(
            engine.store().list_work_items(10).await.unwrap().is_empty(),
            "观察缺证不能新造Observed工作"
        );
        actor.shutdown().await.unwrap();
        let reopened = crate::coordination::work_store::WorkStore::open(path).unwrap();
        let retained = reopened
            .execution_claim(&original.claim_id)
            .unwrap()
            .unwrap();
        assert_eq!(retained.execution_state, ClaimExecutionState::Unknown);
        assert_eq!(retained.occupancy, ClaimOccupancy::Held);
    }

    #[tokio::test]
    async fn unpersisted_busy_keeps_original_identity_after_native_generation_changes() {
        for change in 0..3 {
            let directory = tempfile::tempdir().unwrap();
            let (engine, actor) =
                CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device".into())
                    .unwrap();
            let registry = crate::agents::state_registry::new_agent_state_registry();
            seed(
                &registry,
                "pane",
                "claude-code",
                AgentRunState::Idle,
                String::new(),
                vec![],
                None,
            );
            reconcile_observed_instance(&registry, "pane", "claude-code", Some("42:1"));
            let sink = RegistrySink::new(registry.clone());
            let emit = |kind, agent: &str| {
                sink.emit(&TuiInteractionPayload {
                    kind,
                    tab_id: "pane".into(),
                    agent_id: agent.into(),
                    excerpt: String::new(),
                    options: vec![],
                    status: None,
                })
            };
            emit("busy", "claude-code");
            emit("idle", "claude-code");
            // observer故意未落库：换代、agent切换、Exited TTL都不能证明旧执行/后代结束。
            match change {
                0 => {
                    reconcile_observed_instance(&registry, "pane", "claude-code", Some("43:1"));
                }
                1 => {
                    emit("agent_appeared", "kimi-code");
                    reconcile_observed_instance(&registry, "pane", "kimi-code", Some("42:1"));
                }
                _ => {
                    emit("agent_exited", "claude-code");
                    crate::agents::state_registry::prune_exited(
                        &mut registry.lock(),
                        std::time::SystemTime::now()
                            + crate::agents::state_registry::EXITED_PRUNE_TTL
                            + std::time::Duration::from_secs(1),
                    );
                    assert!(
                        registry.lock().contains_key("pane"),
                        "未ack历史不能随TTL消失"
                    );
                }
            }
            let result = engine.sync_observed_registry(&registry).await;
            assert!(result.is_ok() || matches!(result, Err(CoordinationError::UnknownInstance)));
            let claims = engine.execution().held_claims().await.unwrap();
            assert_eq!(claims.len(), 1, "change={change}");
            assert_eq!(claims[0].agent_instance.generation, "42:1");
            assert_eq!(claims[0].agent_instance.agent_id, "claude-code");
            assert_eq!(claims[0].resource_scope.resources, vec!["*"]);
            assert!(registry
                .lock()
                .values()
                .all(|entry| entry.retired_busy_histories.is_empty()
                    && entry.cancellation_history.observations().is_empty()));
            if change == 2 {
                crate::agents::state_registry::prune_exited(
                    &mut registry.lock(),
                    std::time::SystemTime::now()
                        + crate::agents::state_registry::EXITED_PRUNE_TTL
                        + std::time::Duration::from_secs(1),
                );
                assert!(registry.lock().is_empty(), "成功耐久消费后允许清展示条目");
                assert_eq!(engine.execution().held_claims().await.unwrap().len(), 1);
            }
            actor.shutdown().await.unwrap();
        }
    }
    #[tokio::test]
    async fn retired_history_capacity_keeps_original_facts_and_fences_until_commit() {
        let directory = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device".into())
                .unwrap();
        let registry = crate::agents::state_registry::new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "claude-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane", "claude-code", Some("1:1"));
        let sink = RegistrySink::new(registry.clone());
        for generation in 2..=67 {
            for kind in ["busy", "idle"] {
                sink.emit(&TuiInteractionPayload {
                    kind,
                    tab_id: "pane".into(),
                    agent_id: "claude-code".into(),
                    excerpt: String::new(),
                    options: vec![],
                    status: None,
                });
            }
            reconcile_observed_instance(
                &registry,
                "pane",
                "claude-code",
                Some(&format!("{generation}:1")),
            );
        }
        let entry = crate::agents::state_registry::entry_snapshot(&registry, "pane").unwrap();
        assert_eq!(entry.retired_busy_histories.len(), 64);
        assert!(entry.history_capacity_exhausted);
        assert!(entry.observed_instance_generation.is_none());
        assert!(matches!(
            engine.sync_observed_registry(&registry).await,
            Err(CoordinationError::UnknownInstance)
        ));
        let claims = engine.execution().held_claims().await.unwrap();
        assert_eq!(claims.len(), 65, "64退休+原current均按原身份耐久保留");
        assert!(claims
            .iter()
            .all(|claim| claim.resource_scope.resources == vec!["*"]));
        assert!(claims
            .iter()
            .any(|claim| claim.agent_instance.generation == "1:1"));
        let entry = crate::agents::state_registry::entry_snapshot(&registry, "pane").unwrap();
        assert!(entry.retired_busy_histories.is_empty());
        assert!(!entry.history_capacity_exhausted);
        assert!(
            entry.observed_instance_generation.is_none(),
            "commit不擅自补当前native身份"
        );
        actor.shutdown().await.unwrap();
    }
}
