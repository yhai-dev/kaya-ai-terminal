// 进程退出是 OS 事实；失焦、idle、tab关闭或读取失败都不是终止证据。
use crate::coordination::engine::CoordinationEngine;
use crate::coordination::model::AgentInstanceKey;
use crate::coordination::work_store::CoordinationResult;
use crate::pty::writer_store::TerminalWriterStore;

/// 当前原生身份只包含PID/启动时间，没有持续后代追踪或受控Job/session证明。
/// 原进程与原进程组消失仍可能留下setsid/重归属后代，不能据此释放执行资源。
/// 所有生产调用共用此fail-closed出口；后续接入完整证明前不生成ProcessExit证据。
pub(crate) fn verified_process_exit(_instance: &AgentInstanceKey) -> bool {
    false
}

impl CoordinationEngine {
    /// 仅接受原本机执行及全部后代的终止证明；当前无法取得，不包含验收含义。
    pub fn verified_local_process_exit(&self, instance: &AgentInstanceKey) -> bool {
        instance.device_id == self.device_id() && verified_process_exit(instance)
    }

    pub async fn reconcile_observed_process_exits(
        &self,
        writers: &TerminalWriterStore,
    ) -> CoordinationResult<usize> {
        let mut released = 0;
        for claim in self.execution().held_claims().await? {
            if claim.reservation_id.is_some() || !verified_process_exit(&claim.agent_instance) {
                continue;
            }
            let writers = writers.clone();
            let target = claim.agent_instance.clone();
            let guard = tokio::task::spawn_blocking(move || {
                if let Some((domain, _, _, _)) = writers.write_domain(&target.pane_id) {
                    domain
                        .acquire_for_exit_cleanup_until(
                            std::time::Instant::now() + std::time::Duration::from_millis(5),
                        )
                        .map(Some)
                        .map_err(|_| ())
                } else {
                    Ok(None)
                }
            })
            .await;
            let Ok(Ok(guard)) = guard else {
                continue;
            };
            let instance = claim.agent_instance.clone();
            let revision = claim.revision;
            let id = claim.claim_id;
            let result = self
                .store()
                .access(move |store| {
                    let _guard = guard;
                    if !verified_process_exit(&instance) {
                        return Ok(false);
                    }
                    store.confirm_observed_process_exit(id, revision, instance)
                })
                .await?;
            released += usize::from(result);
        }
        Ok(released)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    const CHILD_RECEIPT_ENV: &str = "KAYA_OBSERVED_EXIT_ISOLATED_RECEIPT";

    #[cfg(unix)]
    #[test]
    fn exited_original_group_does_not_prove_a_setsid_descendant_ended() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let receipt = dir.path().join("completed");
        let module = module_path!().split_once("::").unwrap().1;
        let helper = format!("{module}::isolated_setsid_descendant_helper");
        // 先 exec 独立测试进程，让并行用例标有 CLOEXEC 的锁与 pipe 在 fork 前关闭。
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", &helper, "--test-threads=1"])
            .env_clear()
            .env(CHILD_RECEIPT_ENV, &receipt)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                outcome => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("isolated observed-exit helper failed or timed out: {outcome:?}");
                }
            }
        };
        assert!(
            status.success(),
            "isolated observed-exit helper failed: {status}"
        );
        assert_eq!(
            std::fs::read(&receipt).unwrap(),
            b"completed",
            "helper must execute the original assertion, not run zero tests"
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore]
    fn isolated_setsid_descendant_helper() {
        use std::io::Write;

        let Some(receipt) = std::env::var_os(CHILD_RECEIPT_ENV) else {
            return;
        };
        original_setsid_descendant_assertions();
        std::fs::File::create_new(receipt)
            .unwrap()
            .write_all(b"completed")
            .unwrap();
    }

    #[cfg(unix)]
    fn original_setsid_descendant_assertions() {
        use std::io::{Read, Write};
        use std::os::fd::FromRawFd;

        struct Process(i32);
        impl Drop for Process {
            fn drop(&mut self) {
                // SAFETY:只清理本测试独占fork出来的进程。孙进程可能已由OS收养，
                // waitpid返回ECHILD不影响清理，不操作测试外的进程组。
                unsafe {
                    libc::kill(self.0, libc::SIGKILL);
                    libc::waitpid(self.0, std::ptr::null_mut(), 0);
                }
            }
        }
        let mut ready = [-1; 2];
        let mut exit_gate = [-1; 2];
        // SAFETY:fork后两个分支只执行异步信号安全的libc调用和栈上数值操作；
        // 不返回Rust运行时、不分配、不取锁，最终由_exit结束子分支。
        let leader = unsafe {
            assert_eq!(libc::pipe(ready.as_mut_ptr()), 0);
            assert_eq!(libc::pipe(exit_gate.as_mut_ptr()), 0);
            let leader = libc::fork();
            if leader == 0 {
                // 外层 helper 超时退出时，原组和逃组进程也要有界退出。
                libc::signal(libc::SIGALRM, libc::SIG_DFL);
                libc::alarm(15);
                libc::close(ready[0]);
                libc::close(exit_gate[1]);
                if libc::setsid() < 0 {
                    libc::_exit(91);
                }
                let descendant = libc::fork();
                if descendant == 0 {
                    // fork 不继承 alarm，逃组进程单独设置上界。
                    libc::signal(libc::SIGALRM, libc::SIG_DFL);
                    libc::alarm(15);
                    libc::close(exit_gate[0]);
                    if libc::setsid() < 0 {
                        libc::_exit(92);
                    }
                    let identity = libc::getpid().to_ne_bytes();
                    if libc::write(ready[1], identity.as_ptr().cast(), identity.len())
                        != identity.len() as isize
                    {
                        libc::_exit(93);
                    }
                    libc::close(ready[1]);
                    loop {
                        libc::pause();
                    }
                }
                libc::close(ready[1]);
                if descendant < 0 {
                    libc::_exit(94);
                }
                let mut signal = 0u8;
                libc::read(exit_gate[0], (&mut signal as *mut u8).cast(), 1);
                libc::_exit(0);
            }
            leader
        };
        assert!(leader > 0);
        let leader_guard = Process(leader);
        // SAFETY:父进程独占对应端；File接管后由RAII关闭。
        let (mut ready, mut exit_gate) = unsafe {
            libc::close(ready[1]);
            libc::close(exit_gate[0]);
            (
                std::fs::File::from_raw_fd(ready[0]),
                std::fs::File::from_raw_fd(exit_gate[1]),
            )
        };
        let mut identity = [0; std::mem::size_of::<i32>()];
        ready.read_exact(&mut identity).unwrap();
        let descendant = Process(i32::from_ne_bytes(identity));
        assert!(descendant.0 > 0);
        let start = crate::agents::instance::process_started_at(leader);
        assert_ne!(start, 0);
        exit_gate.write_all(&[1]).unwrap();
        // SAFETY:leader是上面创建的直属子进程，只等待其真实退出。
        unsafe {
            assert_eq!(libc::waitpid(leader, std::ptr::null_mut(), 0), leader);
        }
        std::mem::forget(leader_guard);
        // SAFETY:signal 0只查询本测试原组与已逃组后代，记录errno紧随原组查询。
        unsafe {
            assert_ne!(libc::kill(-leader, 0), 0);
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
            assert_eq!(libc::kill(descendant.0, 0), 0);
            assert_eq!(libc::getpgid(descendant.0), descendant.0);
        }
        let instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "detached-pane".into(),
            agent_id: "kimi-code".into(),
            generation: format!("{leader}:{start}"),
            native_session_id: None,
        };
        assert!(!verified_process_exit(&instance), "original group ESRCH must not release resources while a setsid descendant remains alive");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn observed_main_exit_keeps_claim_and_input_isolation_without_descendant_proof() {
        use crate::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed, AgentRunState,
        };
        use crate::pty::pane_writer::PaneWriteDomain;
        use crate::pty::writer_store::{FgDetectFd, WriterEntry};
        let dir = tempfile::tempdir().unwrap();
        let (engine, actor) =
            CoordinationEngine::spawn(dir.path().join("work.sqlite"), "device-a".into()).unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let start = crate::agents::instance::process_started_at(pid);
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-1",
            "kimi-code",
            AgentRunState::Busy,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(
            &registry,
            "pane-1",
            "kimi-code",
            Some(&format!("{pid}:{start}")),
        );
        engine.sync_observed_registry(&registry).await.unwrap();
        let domain = PaneWriteDomain::new();
        domain.quarantine_user_input();
        domain.set_native_picker(true);
        let writers = TerminalWriterStore::new();
        writers.insert(
            "pane-1".into(),
            WriterEntry {
                writer: std::sync::Arc::new(parking_lot::Mutex::new(Box::new(std::io::sink()))),
                alive: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                fg_fd: FgDetectFd::for_test(),
                domain: domain.clone(),
            },
        );
        assert_eq!(
            engine
                .reconcile_observed_process_exits(&writers)
                .await
                .unwrap(),
            0
        );
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(
            engine
                .reconcile_observed_process_exits(&writers)
                .await
                .unwrap(),
            0
        );
        assert_eq!(engine.execution().held_claims().await.unwrap().len(), 1);
        assert!(domain.acquire_until(std::time::Instant::now()).is_err());
        actor.shutdown().await.unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn exited_group_leader_does_not_release_live_child_writer() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "sleep 30 & printf 'ready\\n'; wait"])
            .stdout(std::process::Stdio::piped());
        // SAFETY:setsid在exec前建立此测试独占的进程组，不接触其他测试进程。
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = command.spawn().unwrap();
        let pid = child.id() as i32;
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let start = crate::agents::instance::process_started_at(pid);
        child.kill().unwrap();
        child.wait().unwrap();
        let instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "kimi-code".into(),
            generation: format!("{pid}:{start}"),
            native_session_id: None,
        };
        let proven = verified_process_exit(&instance);
        // SAFETY:仅清理上面创建的独占group（leader已退出，sleep仍在同组）。
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        assert_ne!(start, 0);
        assert!(!proven, "leader退出不能把仍在同组的子进程当作已收口");
    }
    #[cfg(unix)]
    #[test]
    fn reaped_main_process_is_not_complete_descendant_exit_evidence() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let start = crate::agents::instance::process_started_at(pid);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_ne!(start, 0);
        let instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "kimi-code".into(),
            generation: format!("{pid}:{start}"),
            native_session_id: None,
        };
        assert!(!verified_process_exit(&instance));
    }
    #[test]
    fn live_process_unknown_generation_and_reused_pid_are_distinct() {
        let pid = std::process::id() as i32;
        let start = crate::agents::instance::process_started_at(pid);
        assert_ne!(start, 0);
        let mut instance = AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "kimi-code".into(),
            generation: format!("{pid}:{start}"),
            native_session_id: None,
        };
        assert!(!verified_process_exit(&instance));
        instance.generation = format!("{pid}:0");
        assert!(!verified_process_exit(&instance));
        instance.generation = format!("{pid}:{}", start + 1);
        assert!(!verified_process_exit(&instance));
    }
}
