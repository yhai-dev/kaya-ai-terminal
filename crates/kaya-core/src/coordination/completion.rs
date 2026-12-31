// 用户明确核验任务结束。LLM报告、单个idle信号均不能直接调用本入口。
use crate::agents::state_registry::{entry_snapshot, AgentRunState, AgentStateRegistry};
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::model::{clean_metadata, AgentInstanceKey};
use crate::coordination::work::{AcceptanceRecord, ArtifactRef, AssignmentState, WorkItem};
use crate::coordination::work_store::{CoordinationError, CoordinationResult};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmCompletionInput {
    pub work_item_id: String,
    pub expected_work_revision: u64,
    pub expected_mandate_revision: u64,
    pub evidence_summary: String,
    pub artifact_refs: Vec<ArtifactRef>,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
}
#[derive(Debug, Clone)]
pub(crate) struct VerifiedCompletion {
    pub input: ConfirmCompletionInput,
    pub owner_device_id: String,
    pub assignment: Option<(String, u64, AgentInstanceKey)>,
    pub process_exited: bool,
}
pub(crate) fn completion_instance_state(
    registry: &AgentStateRegistry,
    target: &AgentInstanceKey,
) -> CoordinationResult<bool> {
    // roster消失、主进程/原组退出均不足；只有完整后代终止证明才能替代该行。
    if crate::coordination::observed_exit::verified_process_exit(target) {
        return Ok(true);
    }
    let entry = entry_snapshot(registry, &target.pane_id)
        .ok_or(CoordinationError::InvalidWorkEntity("completion_identity"))?;
    if !entry.observed_instance_checked
        || entry.agent_id != target.agent_id
        || entry.observed_instance_generation.as_deref() != Some(target.generation.as_str())
        || entry.state != AgentRunState::Idle
        || entry
            .last_event_at
            .elapsed()
            .map_or(true, |age| age.as_secs() > 120)
    {
        return Err(CoordinationError::InvalidWorkEntity("completion_identity"));
    }
    // fresh Idle和DB里的active_children=0都不能证明曾脱离进程树的子执行结束。
    // 尚无原Job/持续子执行追踪证明时保持held，不按主进程或原组退出放行。
    Err(CoordinationError::InvalidWorkEntity(
        "completion_descendants_unverified",
    ))
}
impl CoordinationEngine {
    /// 同时租原写域与当前域（不同Arc时），防PTY替换/移除隐藏旧OS写。
    /// 均为立即取得或失败，不跨域等待；退出清理不解除picker或输入隔离。
    /// 返回租约必须随命令移入actor，持有到完成事务提交。
    pub fn acquire_user_completion_domain(
        &self,
        claim_id: Option<&str>,
        target: &AgentInstanceKey,
        current_domain: Option<std::sync::Arc<crate::pty::pane_writer::PaneWriteDomain>>,
    ) -> Result<Vec<crate::pty::pane_writer::PaneWriteGuard>, crate::pty::pane_writer::AcquireError>
    {
        let mut domains = Vec::new();
        if let Some(original) =
            claim_id.and_then(crate::coordination::managed_exit::managed_execution_domain)
        {
            domains.push(original);
        }
        if let Some(current) = current_domain {
            if !domains
                .iter()
                .any(|original| std::sync::Arc::ptr_eq(original, &current))
            {
                domains.push(current);
            }
        }
        let exited = self.verified_local_process_exit(target);
        if domains.is_empty() && !exited {
            return Err(crate::pty::pane_writer::AcquireError::Contended);
        }
        let deadline = std::time::Instant::now();
        domains
            .iter()
            .map(|domain| {
                if exited {
                    domain.acquire_for_exit_cleanup_until(deadline)
                } else {
                    domain.acquire_until(deadline)
                }
            })
            .collect()
    }
    pub fn verify_user_completion_instance(
        &self,
        target: &AgentInstanceKey,
        registry: &AgentStateRegistry,
    ) -> CoordinationResult<bool> {
        if target.device_id != self.device_id() {
            return Err(CoordinationError::WorkWriteDenied);
        }
        completion_instance_state(registry, target)
    }
    pub async fn confirm_work_completion(
        &self,
        input: ConfirmCompletionInput,
        registry: &AgentStateRegistry,
        permits: Vec<crate::pty::pane_writer::PaneWriteGuard>,
    ) -> CoordinationResult<(AcceptanceRecord, WorkItem)> {
        if clean_metadata(&input.evidence_summary, 512).as_deref()
            != Some(input.evidence_summary.as_str())
            || input.artifact_refs.len() > 32
            || input.evidence_refs.len() > 31
        {
            return Err(CoordinationError::InvalidWorkEntity("completion_evidence"));
        }
        let assignments = self
            .store()
            .list_assignments(input.work_item_id.clone())
            .await?;
        let active: Vec<_> = assignments
            .iter()
            .filter(|a| a.state != AssignmentState::Ended)
            .collect();
        if active.len() > 1 {
            return Err(CoordinationError::InvalidWorkEntity("completion_ambiguous"));
        }
        let mut exited = false;
        let assignment = if let Some(a) = active.first() {
            if a.agent_instance.device_id != self.device_id() || a.active_children != 0 {
                return Err(CoordinationError::InvalidWorkEntity(
                    "completion_remote_or_children",
                ));
            }
            exited = self.verify_user_completion_instance(&a.agent_instance, registry)?;
            Some((
                a.assignment_id.clone(),
                a.revision,
                a.agent_instance.clone(),
            ))
        } else {
            None
        };
        let mut command = VerifiedCompletion {
            input,
            owner_device_id: self.device_id().into(),
            assignment,
            process_exited: exited,
        };
        let registry = registry.clone();
        self.store()
            .access(move |store| {
                // IPC等待者即便取消，也由actor持有原域租约直到事务结束。
                let _permits = permits;
                // actor排队后再次读取真实身份；早先快照不具备迟到发布权。
                if let Some((_, _, target)) = &command.assignment {
                    command.process_exited = completion_instance_state(&registry, target)?;
                }
                store.confirm_work_completion(command)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn idle_instance_with_real_background_child_cannot_confirm_completion() {
        use crate::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed,
        };
        use std::io::{BufRead, BufReader};
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30 & printf 'ready\\n'; wait"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let pid = child.id() as i32;
        let target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-child".into(),
            agent_id: "kimi-code".into(),
            generation: format!("{pid}:{}", crate::agents::instance::process_started_at(pid)),
            native_session_id: None,
        };
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-child",
            "kimi-code",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(
            &registry,
            "pane-child",
            "kimi-code",
            Some(&target.generation),
        );
        let result = completion_instance_state(&registry, &target);
        // 先保存失败断言结果，再清理进程，避免 red 阶段留下后台写者。
        let rows = crate::agents::running::process_snapshot();
        for row in rows.iter().filter(|row| row.ppid == pid) {
            unsafe {
                libc::kill(row.pid, libc::SIGKILL);
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            result.is_err(),
            "fresh Idle is not proof that background execution ended"
        );
    }
    #[test]
    fn missing_roster_and_pid_reuse_do_not_prove_descendant_termination() {
        let registry = crate::agents::state_registry::new_agent_state_registry();
        let pid = std::process::id() as i32;
        let start = crate::agents::instance::process_started_at(pid);
        assert_ne!(start, 0);
        let mut target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "closed-pane".into(),
            agent_id: "kimi-code".into(),
            generation: format!("{pid}:{start}"),
            native_session_id: None,
        };
        assert!(completion_instance_state(&registry, &target).is_err());
        crate::agents::state_registry::seed(
            &registry,
            &target.pane_id,
            &target.agent_id,
            AgentRunState::Exited,
            String::new(),
            vec![],
            None,
        );
        crate::agents::state_registry::reconcile_observed_instance(
            &registry,
            &target.pane_id,
            &target.agent_id,
            Some(&target.generation),
        );
        assert!(
            completion_instance_state(&registry, &target).is_err(),
            "watcher Exited alone is not OS process-exit evidence"
        );
        target.generation = format!("{pid}:0");
        assert!(completion_instance_state(&registry, &target).is_err());
        target.generation = format!("{pid}:{}", start + 1);
        assert!(
            completion_instance_state(&registry, &target).is_err(),
            "main PID replacement is not descendant termination proof"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manual_completion_cannot_use_replacement_domain_while_original_os_write_is_inflight() {
        use crate::coordination::outbox::OutboxState;
        use crate::pty::{pane_writer::PaneWriteDomain, session::SharedWriter};
        use std::{
            sync::Arc,
            time::{Duration, Instant},
        };
        struct BlockingWriter(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
        impl std::io::Write for BlockingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.send(());
                let _ = self.1.recv_timeout(Duration::from_secs(5));
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let start = crate::agents::instance::process_started_at(child.id() as i32);
        assert_ne!(start, 0);
        let (directory, mut store) =
            crate::coordination::work_store::store_dispatch::tests::store();
        let item = crate::coordination::work_store::store_dispatch::tests::accept(&mut store);
        let mut command =
            crate::coordination::work_store::store_dispatch::tests::command(&item, false);
        command.begin.agent_instance.generation = format!("{}:{start}", child.id());
        let target = command.begin.agent_instance.clone();
        command.target = Some(
            crate::coordination::work_store::store_execution::ReservationTarget::from_instance(
                &target, true, false,
            ),
        );
        let dispatched = store.dispatch(&command).unwrap();
        let claim = dispatched.claim.unwrap();
        store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .unwrap();
        let effect = store.claim_execution_effect("eff_dispatch").unwrap();
        store
            .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Done)
            .unwrap();
        let input = ConfirmCompletionInput {
            work_item_id: "wi_1".into(),
            expected_work_revision: store.work_item("wi_1").unwrap().unwrap().revision,
            expected_mandate_revision: 1,
            evidence_summary: "用户已独立核验任务完成".into(),
            artifact_refs: vec![],
            evidence_refs: vec![],
        };
        drop(store);
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite3"), "device-a".into())
                .unwrap();
        let original = PaneWriteDomain::new();
        let replacement = PaneWriteDomain::new();
        crate::coordination::managed_exit::register_managed_execution_domain(
            &claim.claim_id,
            original.clone(),
        );
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(BlockingWriter(
            started_tx, release_rx,
        ))));
        let old_holder = original.acquire().unwrap();
        assert!(original
            .write_bounded(
                &writer,
                b"independent user input",
                Duration::from_millis(20)
            )
            .is_err());
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        drop(old_holder);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!engine.verified_local_process_exit(&target));
        for current in [Some(replacement.clone()), None] {
            assert!(
                engine
                    .acquire_user_completion_domain(Some(&claim.claim_id), &target, current)
                    .is_err(),
                "replacement or missing PTY cannot hide original OS IO from manual completion"
            );
        }
        assert!(engine
            .execution()
            .claim(&claim.claim_id)
            .await
            .unwrap()
            .unwrap()
            .is_held());
        assert!(engine
            .store()
            .list_acceptances("wi_1".into())
            .await
            .unwrap()
            .is_empty());
        release_tx.send(()).unwrap();
        let permits = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(permits) = engine.acquire_user_completion_domain(
                    Some(&claim.claim_id),
                    &target,
                    Some(replacement.clone()),
                ) {
                    break permits;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(original.acquire_until(Instant::now()).is_err());
        assert!(replacement.acquire_until(Instant::now()).is_err());
        let registry = crate::agents::state_registry::new_agent_state_registry();
        engine
            .confirm_work_completion(input, &registry, permits)
            .await
            .unwrap_err();
        assert!(engine
            .execution()
            .claim(&claim.claim_id)
            .await
            .unwrap()
            .unwrap()
            .is_held());
        assert_eq!(
            engine
                .store()
                .list_acceptances("wi_1".into())
                .await
                .unwrap()
                .len(),
            0
        );
        actor.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unverified_exit_never_enters_cleanup_or_opens_input_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(dir.path().join("work.sqlite"), "device-a".into()).unwrap();
        let pid = std::process::id() as i32;
        let start = crate::agents::instance::process_started_at(pid);
        assert_ne!(start, 0);
        let mut target = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "closed-pane".into(),
            agent_id: "kimi-code".into(),
            generation: format!("{pid}:{start}"),
            native_session_id: None,
        };
        let domain = crate::pty::pane_writer::PaneWriteDomain::new();
        domain.quarantine_user_input();
        domain.set_native_picker(true);
        assert!(engine
            .acquire_user_completion_domain(None, &target, Some(domain.clone()))
            .is_err());
        target.generation = format!("{pid}:{}", start + 1);
        assert!(!engine.verified_local_process_exit(&target));
        assert!(engine
            .acquire_user_completion_domain(None, &target, Some(domain.clone()))
            .is_err());
        assert!(
            domain.acquire_until(std::time::Instant::now()).is_err(),
            "cleanup must not clear input quarantine or unresolved picker"
        );
        actor.shutdown().await.unwrap();
    }
}
