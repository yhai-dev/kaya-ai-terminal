// 普通派发退出收口需要完整后代终止证明；停止、空闲与PTY换代均不足。
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::work_store::CoordinationResult;
use crate::pty::pane_writer::PaneWriteDomain;
use crate::pty::writer_store::TerminalWriterStore;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

fn domains() -> &'static Mutex<HashMap<String, Arc<PaneWriteDomain>>> {
    static DOMAINS: OnceLock<Mutex<HashMap<String, Arc<PaneWriteDomain>>>> = OnceLock::new();
    DOMAINS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 第一次OS写前登记；重试或PTY换代不得替换原域的在途IO证据。
pub fn register_managed_execution_domain(claim_id: &str, domain: Arc<PaneWriteDomain>) {
    domains()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(claim_id.to_owned())
        .or_insert(domain);
}

/// 手工完成与自动退出对账共用首次真实写入的原域；PTY丢失或换代不替换该身份。
pub(crate) fn managed_execution_domain(claim_id: &str) -> Option<Arc<PaneWriteDomain>> {
    domains()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(claim_id)
        .cloned()
}

fn forget_domain(claim_id: &str) {
    domains()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(claim_id);
}

impl CoordinationEngine {
    pub async fn reconcile_managed_process_exits(
        &self,
        writers: &TerminalWriterStore,
    ) -> CoordinationResult<usize> {
        let device = self.device_id().to_owned();
        let candidates = self
            .store()
            .access(move |store| store.managed_exit_candidates(&device))
            .await?;
        // 正常验收/取消也会释放Claim；清除其原域登记，避免积累已结束工作。
        let registered: Vec<String> = domains()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .keys()
            .cloned()
            .collect();
        let local = self.device_id().to_owned();
        let completed =
            self.store()
                .access(move |store| {
                    let mut completed = Vec::new();
                    for id in registered {
                        if store.execution_claim(&id)?.is_some_and(|claim| {
                            claim.execution_device_id == local && !claim.is_held()
                        }) {
                            completed.push(id);
                        }
                    }
                    Ok(completed)
                })
                .await?;
        for id in completed {
            forget_domain(&id);
        }
        let mut released = 0;
        for claim in candidates {
            if !crate::coordination::observed_exit::verified_process_exit(&claim.agent_instance) {
                continue;
            }
            let domain = managed_execution_domain(&claim.claim_id).or_else(|| {
                writers
                    .write_domain(&claim.agent_instance.pane_id)
                    .map(|(domain, _, _, _)| domain)
            });
            // 重启后没有旧写线程；同进程有登记时只能使用原域，不能取新PTY的空闲域。
            let guard = tokio::task::spawn_blocking(move || match domain {
                Some(domain) => domain
                    .acquire_for_exit_cleanup_until(
                        std::time::Instant::now() + std::time::Duration::from_millis(5),
                    )
                    .map(Some),
                None => Ok(None),
            })
            .await;
            let Ok(Ok(guard)) = guard else {
                continue;
            };
            let id = claim.claim_id.clone();
            let instance = claim.agent_instance.clone();
            let revision = claim.revision;
            let settled = self
                .store()
                .access(move |store| {
                    let _guard = guard;
                    if !crate::coordination::observed_exit::verified_process_exit(&instance) {
                        return Ok(false);
                    }
                    store.settle_managed_process_exit(&id, revision, &instance)
                })
                .await?;
            if settled {
                forget_domain(&claim.claim_id);
                released += 1;
            }
        }
        Ok(released)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::coordination::model::AgentInstanceKey;
    use crate::coordination::outbox::OutboxState;
    use crate::coordination::work::{AssignmentState, WorkOutcome};
    use crate::coordination::work_store::WorkStoreActor;
    use crate::pty::session::SharedWriter;
    use crate::pty::writer_store::{FgDetectFd, WriterEntry};
    use chrono::Utc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    async fn child() -> (Child, String) {
        let child = Child(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .unwrap(),
        );
        for _ in 0..50 {
            let start = crate::agents::instance::process_started_at(child.0.id() as i32);
            if start != 0 {
                let generation = format!("{}:{start}", child.0.id());
                return (child, generation);
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("native child start time unavailable")
    }
    fn install(writers: &TerminalWriterStore, domain: Arc<PaneWriteDomain>) {
        writers.insert(
            "pane-1".into(),
            WriterEntry {
                domain,
                writer: Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: FgDetectFd::for_test(),
            },
        );
    }
    struct Fixture {
        directory: tempfile::TempDir,
        engine: CoordinationEngine,
        actor: WorkStoreActor,
        child: Child,
        claim_id: String,
        target: AgentInstanceKey,
        domain: Arc<PaneWriteDomain>,
        writers: TerminalWriterStore,
    }
    async fn fixture() -> Fixture {
        let (child, generation) = child().await;
        let (directory, mut store) =
            crate::coordination::work_store::store_dispatch::tests::store();
        let item = crate::coordination::work_store::store_dispatch::tests::accept(&mut store);
        let mut command =
            crate::coordination::work_store::store_dispatch::tests::command(&item, false);
        command.begin.agent_instance.generation = generation;
        let target = command.begin.agent_instance.clone();
        command.target = Some(
            crate::coordination::work_store::store_execution::ReservationTarget::from_instance(
                &target, true, false,
            ),
        );
        let dispatch = store.dispatch(&command).unwrap();
        let claim = dispatch.claim.unwrap();
        let domain = PaneWriteDomain::new();
        register_managed_execution_domain(&claim.claim_id, domain.clone());
        let effect = store.claim_execution_effect("eff_dispatch").unwrap();
        let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink())));
        {
            let _guard = domain.acquire().unwrap();
            domain
                .write_bounded(&writer, b"body", Duration::from_secs(1))
                .unwrap();
        }
        store
            .mark_execution_running(&claim.claim_id, claim.revision)
            .unwrap();
        store
            .finish_execution_effect(&effect.effect_id, effect.attempt, OutboxState::Ambiguous)
            .unwrap();
        let item = store.work_item("wi_1").unwrap().unwrap();
        store
            .stop_work("device-a", "wi_1", item.revision, Some(1), Utc::now())
            .unwrap();
        let claim_id = claim.claim_id;
        drop(store);
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite3"), "device-a".into())
                .unwrap();
        let writers = TerminalWriterStore::default();
        install(&writers, domain.clone());
        Fixture {
            directory,
            engine,
            actor,
            child,
            claim_id,
            target,
            domain,
            writers,
        }
    }
    async fn assert_unresolved(engine: &CoordinationEngine, id: &str) {
        let claim = engine.execution().claim(id).await.unwrap().unwrap();
        assert!(claim.is_held());
        assert_eq!(claim.release_reason, None);
        let assignment = engine
            .store()
            .list_assignments("wi_1".into())
            .await
            .unwrap()
            .remove(0);
        assert_eq!(assignment.state, AssignmentState::Running);
        assert_eq!(assignment.end_reason, None);
        assert_eq!(
            engine.work_item("wi_1").await.unwrap().unwrap().outcome,
            Some(WorkOutcome::Stopped)
        );
        assert_eq!(
            engine
                .execution_effect("eff_dispatch")
                .await
                .unwrap()
                .unwrap()
                .state,
            OutboxState::Ambiguous
        );
        assert!(engine
            .store()
            .list_acceptances("wi_1".into())
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn main_exit_without_containment_proof_preserves_held_claim_and_stopped_outcome() {
        let mut f = fixture().await;
        assert_eq!(
            f.engine
                .reconcile_managed_process_exits(&f.writers)
                .await
                .unwrap(),
            0
        );
        let mut unknown = f.target.clone();
        unknown.generation = "123:0".into();
        assert!(!crate::coordination::observed_exit::verified_process_exit(
            &unknown
        ));
        f.child.0.kill().unwrap();
        f.child.0.wait().unwrap();
        let held = f.domain.acquire().unwrap();
        assert_eq!(
            f.engine
                .reconcile_managed_process_exits(&f.writers)
                .await
                .unwrap(),
            0
        );
        drop(held);
        f.domain.quarantine_user_input();
        f.domain.set_native_picker(true);
        assert_eq!(
            f.engine
                .reconcile_managed_process_exits(&f.writers)
                .await
                .unwrap(),
            0
        );
        assert_unresolved(&f.engine, &f.claim_id).await;
        assert!(f.domain.acquire_until(Instant::now()).is_err());
        assert_eq!(
            f.engine
                .reconcile_managed_process_exits(&f.writers)
                .await
                .unwrap(),
            0
        );
        f.actor.shutdown().await.unwrap();
    }

    struct BlockingWriter {
        started: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }
    impl std::io::Write for BlockingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let _ = self.started.send(());
            let _ = self.release.recv_timeout(Duration::from_secs(5));
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    #[tokio::test]
    async fn managed_exit_waits_original_inflight_io_even_after_domain_replacement() {
        let mut f = fixture().await;
        let (start_tx, start_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(BlockingWriter {
            started: start_tx,
            release: release_rx,
        })));
        let held = f.domain.acquire().unwrap();
        assert!(f
            .domain
            .write_bounded(&writer, b"late-body", Duration::from_millis(20))
            .is_err());
        start_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        drop(held);
        let replacement = PaneWriteDomain::new();
        install(&f.writers, replacement.clone());
        register_managed_execution_domain(&f.claim_id, replacement.clone());
        f.child.0.kill().unwrap();
        f.child.0.wait().unwrap();
        assert_eq!(
            f.engine
                .reconcile_managed_process_exits(&f.writers)
                .await
                .unwrap(),
            0
        );
        assert!(f
            .engine
            .execution()
            .claim(&f.claim_id)
            .await
            .unwrap()
            .unwrap()
            .is_held());
        release_tx.send(()).unwrap();
        let quiet = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(guard) = f.domain.acquire_for_exit_cleanup_until(Instant::now()) {
                    break guard;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(std::sync::Arc::ptr_eq(
            &managed_execution_domain(&f.claim_id).unwrap(),
            &f.domain
        ));
        drop(quiet);
        assert_eq!(
            f.engine
                .reconcile_managed_process_exits(&f.writers)
                .await
                .unwrap(),
            0
        );
        assert_unresolved(&f.engine, &f.claim_id).await;
        f.actor.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn main_exit_keeps_claim_after_restart_even_when_logical_children_reach_zero() {
        let mut f = fixture().await;
        f.engine
            .store()
            .access(|store| {
                let mut assignment = store.list_assignments("wi_1")?.remove(0);
                let previous = assignment.revision;
                assignment.active_children = 1;
                assignment.revision += 1;
                store.update_assignment(&assignment, previous)
            })
            .await
            .unwrap();
        f.child.0.kill().unwrap();
        f.child.0.wait().unwrap();
        assert_eq!(
            f.engine
                .reconcile_managed_process_exits(&f.writers)
                .await
                .unwrap(),
            0
        );
        f.engine
            .store()
            .access(|store| {
                let mut assignment = store.list_assignments("wi_1")?.remove(0);
                let previous = assignment.revision;
                assignment.active_children = 0;
                assignment.revision += 1;
                store.update_assignment(&assignment, previous)
            })
            .await
            .unwrap();
        forget_domain(&f.claim_id); // 模拟进程重启后确实已不存在原OS写线程。
        f.actor.shutdown().await.unwrap();
        drop(f.engine);
        let (engine, actor) =
            CoordinationEngine::spawn(f.directory.path().join("work.sqlite3"), "device-a".into())
                .unwrap();
        engine.recover().await.unwrap();
        assert_unresolved(&engine, &f.claim_id).await;
        actor.shutdown().await.unwrap();
    }
}
