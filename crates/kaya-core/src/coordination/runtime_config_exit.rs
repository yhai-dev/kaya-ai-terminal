// 配置退出收口需要完整后代终止证明与原域无在途IO；当前缺前者时保持held。
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::runtime_config::RuntimeConfigLease;
use crate::coordination::work_store::CoordinationResult;
use crate::pty::pane_writer::PaneWriteDomain;
use crate::pty::writer_store::TerminalWriterStore;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

fn domains() -> &'static Mutex<HashMap<String, Arc<PaneWriteDomain>>> {
    static DOMAINS: OnceLock<Mutex<HashMap<String, Arc<PaneWriteDomain>>>> = OnceLock::new();
    DOMAINS.get_or_init(|| Mutex::new(HashMap::new()))
}
/// 必须在本次配置第一次OS写前登记原域，防止PTY换代后误拿新域证明旧写已结束。
pub fn register_runtime_config_domain(lease: &RuntimeConfigLease, domain: Arc<PaneWriteDomain>) {
    if let Some(id) = &lease.effect.claim_id {
        domains()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.clone(), domain);
    }
}
pub fn forget_released_runtime_config_domain(claim_id: &str) {
    domains()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(claim_id);
}
impl CoordinationEngine {
    pub async fn reconcile_runtime_config_process_exits(
        &self,
        writers: &TerminalWriterStore,
    ) -> CoordinationResult<usize> {
        let device = self.device_id().to_owned();
        let candidates = self
            .store()
            .access(move |store| store.runtime_config_exit_candidates(&device))
            .await?;
        let mut released = 0;
        for claim in candidates {
            if !crate::coordination::observed_exit::verified_process_exit(&claim.agent_instance) {
                continue;
            }
            let domain = domains()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&claim.claim_id)
                .cloned()
                .or_else(|| {
                    writers
                        .write_domain(&claim.agent_instance.pane_id)
                        .map(|(domain, _, _, _)| domain)
                });
            // 没有本进程原域意味着重启后已无旧写线程，或尚未开始任何按键。
            // 有域时必须证明其holders和in_flight都为0；picker/quarantine不被解除。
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
                    store.settle_runtime_config_process_exit(&id, revision, &instance)
                })
                .await?;
            if settled {
                forget_released_runtime_config_domain(&claim.claim_id);
                released += 1;
            }
        }
        Ok(released)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::agents::state_registry::{
        new_agent_state_registry, reconcile_observed_instance, seed, update_registry_cwd,
        AgentRunState,
    };
    use crate::coordination::model::AgentInstanceKey;
    use crate::coordination::runtime_config::RuntimeConfigSettlement;
    use crate::coordination::work_store::WorkStoreActor;
    use crate::pty::session::SharedWriter;
    use crate::pty::writer_store::{FgDetectFd, WriterEntry};
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    struct Fixture {
        directory: tempfile::TempDir,
        engine: CoordinationEngine,
        actor: WorkStoreActor,
        child: Child,
        lease: RuntimeConfigLease,
        writers: TerminalWriterStore,
        domain: Arc<PaneWriteDomain>,
    }
    fn install(writers: &TerminalWriterStore, domain: Arc<PaneWriteDomain>, writer: SharedWriter) {
        writers.insert(
            "pane-config".into(),
            WriterEntry {
                domain,
                writer,
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: FgDetectFd::for_test(),
            },
        );
    }
    async fn fixture() -> Fixture {
        let directory = tempfile::Builder::new().prefix("cfg-").tempdir().unwrap();
        let root = directory.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let child = Child(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id() as i32;
        let mut start = 0;
        for _ in 0..50 {
            start = crate::agents::instance::process_started_at(pid);
            if start != 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_ne!(start, 0);
        let (engine, actor) =
            CoordinationEngine::spawn(directory.path().join("work.sqlite"), "device-a".into())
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
            generation: format!("{pid}:{start}"),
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
        engine
            .settle_runtime_config(
                lease.clone(),
                RuntimeConfigSettlement {
                    writes_started: true,
                    writes_completed: false,
                    picker_closed: false,
                    identity_current: false,
                    all_fields_applied: false,
                },
                &registry,
            )
            .await
            .unwrap();
        let domain = PaneWriteDomain::new();
        let writers = TerminalWriterStore::default();
        let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink())));
        install(&writers, domain.clone(), writer);
        register_runtime_config_domain(&lease, domain.clone());
        Fixture {
            directory,
            engine,
            actor,
            child,
            lease,
            writers,
            domain,
        }
    }
    async fn assert_config_held(engine: &CoordinationEngine, lease: &RuntimeConfigLease) {
        let claim = engine
            .execution()
            .claim(lease.effect.claim_id.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(claim.is_held());
        assert_eq!(claim.release_reason, None);
        assert!(claim.release_evidence_id.is_none());
        assert_eq!(
            engine
                .execution_effect(&lease.effect.effect_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            crate::coordination::outbox::OutboxState::Ambiguous
        );
        let item = engine
            .work_item(&lease.effect.work_item_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.outcome, None);
        assert_eq!(
            item.lifecycle,
            crate::coordination::work::WorkLifecycle::Open
        );
        assert!(engine
            .store()
            .list_acceptances(item.work_item_id)
            .await
            .unwrap()
            .is_empty());
    }
    #[tokio::test]
    async fn runtime_config_main_exit_keeps_held_without_descendant_proof_and_preserves_picker() {
        let mut fixture = fixture().await;
        assert_eq!(
            fixture
                .engine
                .reconcile_runtime_config_process_exits(&fixture.writers)
                .await
                .unwrap(),
            0,
            "live process is not exit evidence"
        );
        fixture.child.0.kill().unwrap();
        fixture.child.0.wait().unwrap();
        let guard = fixture.domain.acquire().unwrap();
        assert_eq!(
            fixture
                .engine
                .reconcile_runtime_config_process_exits(&fixture.writers)
                .await
                .unwrap(),
            0,
            "held domain is not quiescence"
        );
        drop(guard);
        fixture.domain.set_native_picker(true);
        assert_eq!(
            fixture
                .engine
                .reconcile_observed_process_exits(&fixture.writers)
                .await
                .unwrap(),
            0,
            "generic observed path excludes reservations"
        );
        assert_eq!(
            fixture
                .engine
                .reconcile_runtime_config_process_exits(&fixture.writers)
                .await
                .unwrap(),
            0
        );
        assert_config_held(&fixture.engine, &fixture.lease).await;
        assert!(
            fixture.domain.acquire_until(Instant::now()).is_err(),
            "exit cleanup must not clear input/picker isolation"
        );
        fixture.actor.shutdown().await.unwrap();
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
    async fn runtime_config_exit_waits_for_original_os_write_even_after_pty_domain_replacement() {
        let mut fixture = fixture().await;
        let (start_tx, start_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(BlockingWriter {
            started: start_tx,
            release: release_rx,
        })));
        let guard = fixture.domain.acquire().unwrap();
        assert!(fixture
            .domain
            .write_bounded(&writer, b"x", Duration::from_millis(20))
            .is_err());
        start_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        drop(guard);
        let new_domain = PaneWriteDomain::new();
        let new_writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink())));
        install(&fixture.writers, new_domain.clone(), new_writer);
        fixture.child.0.kill().unwrap();
        fixture.child.0.wait().unwrap();
        assert_eq!(
            fixture
                .engine
                .reconcile_runtime_config_process_exits(&fixture.writers)
                .await
                .unwrap(),
            0,
            "new free domain cannot prove old OS write ended"
        );
        assert!(fixture
            .engine
            .execution()
            .claim(fixture.lease.effect.claim_id.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap()
            .is_held());
        release_tx.send(()).unwrap();
        let quiet = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(guard) = fixture
                    .domain
                    .acquire_for_exit_cleanup_until(Instant::now())
                {
                    break guard;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        drop(quiet);
        assert_eq!(
            fixture
                .engine
                .reconcile_runtime_config_process_exits(&fixture.writers)
                .await
                .unwrap(),
            0
        );
        assert_config_held(&fixture.engine, &fixture.lease).await;
        fixture.actor.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn runtime_config_main_exit_stays_held_after_restart_even_when_children_count_is_zero() {
        let mut fixture = fixture().await;
        let mut assignment = fixture
            .engine
            .store()
            .list_assignments(fixture.lease.effect.work_item_id.clone())
            .await
            .unwrap()
            .remove(0);
        let previous = assignment.revision;
        assignment.active_children = 1;
        assignment.revision += 1;
        fixture
            .engine
            .store()
            .access(move |store| store.update_assignment(&assignment, previous))
            .await
            .unwrap();
        fixture.child.0.kill().unwrap();
        fixture.child.0.wait().unwrap();
        assert_eq!(
            fixture
                .engine
                .reconcile_runtime_config_process_exits(&fixture.writers)
                .await
                .unwrap(),
            0
        );
        let mut assignment = fixture
            .engine
            .store()
            .list_assignments(fixture.lease.effect.work_item_id.clone())
            .await
            .unwrap()
            .remove(0);
        let previous = assignment.revision;
        assignment.active_children = 0;
        assignment.revision += 1;
        fixture
            .engine
            .store()
            .access(move |store| store.update_assignment(&assignment, previous))
            .await
            .unwrap();
        forget_released_runtime_config_domain(fixture.lease.effect.claim_id.as_deref().unwrap());
        fixture.actor.shutdown().await.unwrap();
        drop(fixture.engine);
        let (engine, actor) = CoordinationEngine::spawn(
            fixture.directory.path().join("work.sqlite"),
            "device-a".into(),
        )
        .unwrap();
        engine.recover().await.unwrap();
        let new_domain = PaneWriteDomain::new();
        new_domain.set_native_picker(true);
        let writer: SharedWriter = Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink())));
        install(&fixture.writers, new_domain.clone(), writer);
        assert_eq!(
            engine
                .reconcile_runtime_config_process_exits(&fixture.writers)
                .await
                .unwrap(),
            0
        );
        assert_config_held(&engine, &fixture.lease).await;
        assert!(
            new_domain.acquire_until(Instant::now()).is_err(),
            "new instance isolation is preserved"
        );
        actor.shutdown().await.unwrap();
    }
}
