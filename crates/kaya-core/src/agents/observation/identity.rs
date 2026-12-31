//! Collector 只读强关联：原生 CLI、foreground 与原 writer 同时固定。

use crate::agents::{
    catalog::Catalog,
    instance, running,
    state_registry::{AgentRunState, AgentStateRegistry},
};
use crate::coordination::model::AgentInstanceKey;
use crate::pty::{
    pane_writer::PaneWriteDomain,
    session::SharedWriter,
    writer_store::{FgDetectFd, TerminalWriterStore},
};
use kaya_agent_observer::native::{
    command_prefix, process_exec_path, process_executable, revalidate_chain, sample_ancestors,
    sample_process, ProcessExecutable,
};
pub use kaya_agent_observer::native::{NativeProcessIdentity, ProcessSample};
use std::sync::{atomic::Ordering, Arc};
use std::time::{Duration, Instant};

pub const CANDIDATE_TTL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExactVersionInvocation {
    pub executable: std::path::PathBuf,
    pub script: Option<std::path::PathBuf>,
}

/// Node 的 argv0 可被改成 kimi-code，必须以 OS executable 判运行时。
/// proctitle 若已抹掉 argv1，则无法证明原 script；保持 unsupported，不猜 PATH。
pub fn exact_version_invocation(
    executable: &std::path::Path,
    prefix: &[String],
) -> Option<ExactVersionInvocation> {
    if !executable.is_absolute() {
        return None;
    }
    let runtime = executable.file_name()?.to_str()?;
    let script = if matches!(
        runtime,
        "node" | "node.exe" | "deno" | "deno.exe" | "bun" | "bun.exe"
    ) {
        let script = std::path::PathBuf::from(prefix.get(1)?);
        if !script.is_absolute() {
            return None;
        }
        Some(script)
    } else {
        None
    };
    Some(ExactVersionInvocation {
        executable: executable.to_owned(),
        script,
    })
}

pub fn probe_exact_invocation_version(
    entry: &crate::agents::catalog::AgentEntry,
    invocation: &ExactVersionInvocation,
) -> Option<String> {
    let mut args = Vec::new();
    if let Some(script) = &invocation.script {
        // 解释器可能在系统目录，真正执行的 CLI 脚本仍要独立核对。
        if !crate::agents::detect::outside_chat_data(script) {
            return None;
        }
        args.push(script.to_str()?.to_owned());
    }
    args.extend(entry.detect.version_args.iter().cloned());
    let output =
        crate::agents::detect::run_version(&invocation.executable, &args, Duration::from_secs(1))?;
    regex::Regex::new(entry.detect.version_regex.as_ref()?)
        .ok()?
        .captures(&output)?
        .get(1)
        .map(|value| value.as_str().to_owned())
}

/// 只探测已经由 OS 绑定的精确可执行入口，不允许 PATH / alias 兜底换程序。
pub fn probe_exact_version(
    entry: &crate::agents::catalog::AgentEntry,
    binary: &std::path::Path,
) -> Option<String> {
    probe_exact_invocation_version(
        entry,
        &ExactVersionInvocation {
            executable: binary.to_owned(),
            script: None,
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingValidity {
    Valid,
    Invalid,
    Busy,
}

#[derive(Clone)]
pub struct ObservationBinding {
    pub binding_epoch: String,
    pub instance: AgentInstanceKey,
    pub cli_identity: NativeProcessIdentity,
    pub foreground_identity: NativeProcessIdentity,
    pub writer_registration: String,
    pub captured_at: Instant,
    pub version_invocation: Option<ExactVersionInvocation>,
    cli_exec_path: Option<std::path::PathBuf>,
    pub cli_executable_unlinked: bool,
    domain: Arc<PaneWriteDomain>,
    writer: SharedWriter,
    foreground_fd: Arc<FgDetectFd>,
}

fn chain_contains(chain: &[ProcessSample], identity: NativeProcessIdentity) -> bool {
    chain.iter().any(|sample| sample.identity == identity)
}
fn related_foreground(chain: &[ProcessSample], cli: NativeProcessIdentity) -> bool {
    chain_contains(chain, cli)
}

fn process_rows(chain: &[ProcessSample]) -> Option<Vec<running::ProcRow>> {
    chain
        .iter()
        .map(|sample| {
            let prefix = command_prefix(sample.identity)?;
            Some(running::proc_row_unix(
                sample.identity.pid as i32,
                sample.parent_pid as i32,
                &prefix,
            ))
        })
        .collect()
}

/// 在短连接存活期捕获完整候选。返回后只允许复验此候选，不能再次按 PID 寻址。
pub fn capture_binding(
    helper: NativeProcessIdentity,
    agent_id: &str,
    device_id: &str,
    writers: &TerminalWriterStore,
    registry: &AgentStateRegistry,
    catalog: &Catalog,
    deadline: Instant,
) -> Option<ObservationBinding> {
    let helper_chain = match sample_ancestors(helper) {
        Some(c) => c,
        None => {
            return None;
        }
    };
    let expected = match registry.try_lock() {
        Some(g) => g,
        None => {
            return None;
        }
    }
    .iter()
    .filter(|(_, entry)| {
        entry.agent_id == agent_id
            && entry.state != AgentRunState::Exited
            && entry.observed_instance_checked
    })
    .map(|(pane, entry)| (pane.clone(), entry.observed_instance_generation.clone()))
    .collect::<Vec<_>>();
    if expected.len() > 256 {
        return None;
    }
    let mut candidate = None;
    for (pane, generation) in expected {
        if Instant::now() >= deadline {
            return None;
        }
        let Some((domain, writer, alive, fd)) = writers.write_domain(&pane) else {
            continue;
        };
        if !alive.load(Ordering::SeqCst) {
            continue;
        }
        #[cfg(unix)]
        let foreground = instance::foreground_instance_for_fd(&fd);
        #[cfg(not(unix))]
        let foreground = instance::foreground_instance(writers, &pane, catalog);
        let Some(foreground) = foreground.filter(|id| id.started_at != 0) else {
            continue;
        };
        let current_generation = foreground.generation();
        if generation.as_deref() != Some(current_generation.as_str()) {
            continue;
        }
        let Some(fg_native) = sample_process(foreground.pid as u32) else {
            continue;
        };
        let Some(fg_chain) = sample_ancestors(fg_native.identity) else {
            continue;
        };
        let Some(rows) = process_rows(&fg_chain) else {
            continue;
        };
        #[cfg(unix)]
        let Some(cli) = (match running::match_foreground_verbose_in_pty(
            false,
            Some(foreground.pid),
            &rows,
            catalog,
            fd.shell_pid().map(|pid| pid as i32),
        ) {
            running::FgMatch::Agent(cli) => Some(cli),
            _ => None,
        }) else {
            continue;
        };
        #[cfg(not(unix))]
        let Some(cli) = running::match_collaborative_agent(foreground.pid, &rows, catalog) else {
            continue;
        };
        if cli.agent_id != agent_id {
            continue;
        }
        let Some(cli_native) = fg_chain
            .iter()
            .find(|sample| sample.identity.pid == cli.pid as u32)
        else {
            continue;
        };
        if !chain_contains(&helper_chain, cli_native.identity) {
            continue;
        }
        if !related_foreground(&fg_chain, cli_native.identity) {
            continue;
        }
        if candidate.is_some() {
            return None;
        } // 同一 CLI 对应多个 pane 时拒绝猜选。
        let cli_exec = process_executable(cli_native.identity);
        let cli_executable_unlinked =
            matches!(cli_exec, Some(ProcessExecutable::UnlinkedExecPath(_)));
        let cli_exec_path = match &cli_exec {
            Some(ProcessExecutable::UnlinkedExecPath(path)) => Some(path.clone()),
            Some(ProcessExecutable::Live(path)) => {
                #[cfg(target_os = "linux")]
                {
                    Some(path.clone())
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = path;
                    process_exec_path(cli_native.identity)
                }
            }
            None => None,
        };
        let version_invocation = match &cli_exec {
            Some(ProcessExecutable::Live(executable)) => command_prefix(cli_native.identity)
                .and_then(|prefix| exact_version_invocation(executable, &prefix)),
            _ => None,
        };
        let binding = ObservationBinding {
            binding_epoch: uuid::Uuid::new_v4().to_string(),
            instance: AgentInstanceKey {
                device_id: device_id.to_owned(),
                pane_id: pane,
                agent_id: agent_id.to_owned(),
                generation: current_generation,
                native_session_id: None,
            },
            cli_identity: cli_native.identity,
            foreground_identity: fg_native.identity,
            writer_registration: domain.registration_id().to_owned(),
            captured_at: Instant::now(),
            version_invocation,
            cli_exec_path,
            cli_executable_unlinked,
            domain,
            writer,
            foreground_fd: Arc::new(fd),
        };
        if !binding.is_current(writers, registry) || !revalidate_chain(&fg_chain) {
            return None;
        }
        candidate = Some(binding);
    }
    // ACK 前最后一次验证 helper 原身份/祖先；helper 退出绝不再造候选。
    if Instant::now() >= deadline || !revalidate_chain(&helper_chain) {
        return None;
    }
    candidate
}

impl ObservationBinding {
    pub fn cli_exec_path(&self) -> Option<&std::path::Path> {
        self.cli_exec_path.as_deref()
    }

    #[cfg(any(test, feature = "test-helpers"))]
    pub fn set_cli_exec_path_for_test(&mut self, path: Option<std::path::PathBuf>) {
        self.cli_exec_path = path;
    }

    /// 原 writer 世代的写入域；自动写与 scope 退休都在同一租约内裁决。
    pub fn write_domain(&self) -> &Arc<PaneWriteDomain> {
        &self.domain
    }
    pub fn watcher_retired(&self, registry: &AgentStateRegistry) -> bool {
        registry.try_lock().is_some_and(|current| {
            current.get(&self.instance.pane_id).is_none_or(|entry| {
                entry.agent_id != self.instance.agent_id
                    || entry.state == AgentRunState::Exited
                    || entry
                        .observed_instance_generation
                        .as_deref()
                        .is_some_and(|generation| generation != self.instance.generation)
            })
        })
    }
    pub fn same_target(&self, other: &Self) -> bool {
        let exec_path_compatible = self.cli_exec_path == other.cli_exec_path;
        let invocation_compatible = (self.version_invocation == other.version_invocation
            && exec_path_compatible)
            || (self.version_invocation.is_some()
                && other.version_invocation.is_none()
                && other.cli_executable_unlinked
                && self.cli_exec_path.is_some()
                && exec_path_compatible);
        self.instance == other.instance
            && self.cli_identity == other.cli_identity
            && self.foreground_identity == other.foreground_identity
            && self.writer_registration == other.writer_registration
            && invocation_compatible
            && Arc::ptr_eq(&self.writer, &other.writer)
            && Arc::ptr_eq(&self.domain, &other.domain)
    }
    /// 原实例当前性的**三态**判定：
    /// - `Valid`：原 writer、原 CLI 进程、前台实例与 watcher 登记都还是原实例；
    /// - `Busy`：**判不出**，不是失效证据 —— 只有两处锁暂忙会走到这里：
    ///   writer store 的全局条目锁取不到（`try_matches_current_writer` 返回
    ///   `None`）、watcher registry 锁取不到（`try_lock` 返回 `None`）。
    ///   调用方必须按有界重试处理，不得当成实例已退出。
    /// - `Invalid`：确实已换代 / 已退出 —— 原 CLI 进程采样不匹配、前台实例
    ///   代号不符、watcher 登记已不是原实例（含 watcher 条目已 Exited）。
    ///   **进程 / 前台身份采样读不到原实例一律判 Invalid，不判 Busy**。
    pub fn current_validity(
        &self,
        writers: &TerminalWriterStore,
        registry: &AgentStateRegistry,
    ) -> BindingValidity {
        match writers.try_matches_current_writer(&self.instance.pane_id, &self.domain, &self.writer)
        {
            Some(true) => {}
            Some(false) => return BindingValidity::Invalid,
            None => return BindingValidity::Busy,
        }
        if sample_process(self.cli_identity.pid).map(|p| p.identity) != Some(self.cli_identity)
            || sample_process(self.foreground_identity.pid).map(|p| p.identity)
                != Some(self.foreground_identity)
        {
            return BindingValidity::Invalid;
        }
        #[cfg(unix)]
        if instance::foreground_instance_for_fd(&self.foreground_fd)
            .map(|id| id.generation())
            .as_deref()
            != Some(self.instance.generation.as_str())
        {
            return BindingValidity::Invalid;
        }
        #[cfg(not(unix))]
        {
            return BindingValidity::Invalid;
        }
        let Some(current) = registry.try_lock() else {
            return BindingValidity::Busy;
        };
        if current.get(&self.instance.pane_id).is_some_and(|entry| {
            entry.agent_id == self.instance.agent_id
                && entry.state != AgentRunState::Exited
                && entry.observed_instance_checked
                && entry.observed_instance_generation.as_deref()
                    == Some(self.instance.generation.as_str())
        }) {
            BindingValidity::Valid
        } else {
            BindingValidity::Invalid
        }
    }
    pub fn is_current(&self, writers: &TerminalWriterStore, registry: &AgentStateRegistry) -> bool {
        self.current_validity(writers, registry) == BindingValidity::Valid
    }
    pub fn publishable_validity(
        &self,
        writers: &TerminalWriterStore,
        registry: &AgentStateRegistry,
    ) -> BindingValidity {
        if self.captured_at.elapsed() >= CANDIDATE_TTL {
            BindingValidity::Invalid
        } else {
            self.current_validity(writers, registry)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renamed_node_uses_only_original_absolute_script_and_never_node_version() {
        // 夹具用当前平台真实绝对路径(tempdir);Windows 上 `/runtime/...`
        // 并非绝对,exact_version_invocation 会正确拒绝,正例被误判(review #168)。
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("runtime").join("bin").join("node");
        let script = temp
            .path()
            .join("original")
            .join("node_modules")
            .join("@moonshot-ai")
            .join("kimi-code")
            .join("cli.js");
        let invocation = exact_version_invocation(
            &executable,
            &["kimi-code".into(), script.to_string_lossy().into_owned()],
        )
        .unwrap();
        assert_eq!(invocation.executable, executable);
        assert_eq!(invocation.script.as_deref(), Some(script.as_path()));
        for prefix in [
            vec!["kimi-code".into()],
            vec!["kimi-code".into(), "".into()],
            vec!["node".into(), "relative.js".into()],
        ] {
            assert!(exact_version_invocation(&executable, &prefix).is_none());
        }
        assert!(exact_version_invocation(
            std::path::Path::new("node"),
            &["node".into(), "/absolute.js".into()]
        )
        .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn script_probe_executes_the_captured_runtime_not_the_script_shebang() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("cli");
        std::fs::write(
            &script,
            "#!/nonexistent/wrong-runtime\nprintf 'kimi-code 2.4.1\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut entry = crate::agents::catalog::load_catalog_from(None)
            .agents
            .into_iter()
            .find(|entry| entry.id == "kimi-code")
            .unwrap();
        entry.detect.version_regex = Some("([0-9]+\\.[0-9]+\\.[0-9]+)".into());
        let invocation = ExactVersionInvocation {
            executable: "/bin/sh".into(),
            script: Some(script),
        };
        assert_eq!(
            probe_exact_invocation_version(&entry, &invocation).as_deref(),
            Some("2.4.1")
        );
    }

    #[cfg(unix)]
    #[test]
    fn exact_version_probe_never_falls_back_to_catalog_command() {
        let mut entry = crate::agents::catalog::load_catalog_from(None)
            .agents
            .into_iter()
            .find(|entry| entry.id == "codex")
            .unwrap();
        entry.detect.command = "/bin/echo".into();
        entry.detect.version_args = vec!["codex-cli 0.166.0".into()];
        entry.detect.version_regex = Some("([0-9]+\\.[0-9]+\\.[0-9]+)".into());
        assert_eq!(
            probe_exact_version(&entry, std::path::Path::new("/bin/echo")).as_deref(),
            Some("0.166.0")
        );
        assert!(probe_exact_version(
            &entry,
            std::path::Path::new("/nonexistent/kaya-observer-cli")
        )
        .is_none());
    }

    #[cfg(unix)]
    #[test]
    fn real_pty_binding_rejects_two_panes_writer_replacement_and_dead_helper() {
        use crate::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed,
        };
        use crate::pty::writer_store::{dup_master_fd_for_shell, WriterEntry};
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::{
            io::{BufRead, BufReader},
            sync::atomic::AtomicBool,
        };
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "/bin/sleep 10 & echo $!; wait"]);
        let mut child = {
            let _spawn = crate::pty::SHELL_SPAWN_LOCK.lock();
            pair.slave.spawn_command(command).unwrap()
        };
        drop(pair.slave);
        let mut line = String::new();
        BufReader::new(pair.master.try_clone_reader().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper_pid: u32 = line.trim().parse().unwrap();
        struct Reap(NativeProcessIdentity);
        impl Reap {
            fn terminate(&self) {
                if sample_process(self.0.pid).map(|sample| sample.identity) == Some(self.0) {
                    unsafe {
                        libc::kill(self.0.pid as i32, libc::SIGTERM);
                    }
                }
            }
        }
        impl Drop for Reap {
            fn drop(&mut self) {
                self.terminate();
            }
        }
        let helper = sample_process(helper_pid).unwrap().identity;
        let helper_cleanup = Reap(helper);
        let writers = TerminalWriterStore::new();
        let writer: SharedWriter =
            Arc::new(parking_lot::Mutex::new(pair.master.take_writer().unwrap()));
        let domain = PaneWriteDomain::new();
        let entry = |domain: Arc<PaneWriteDomain>| WriterEntry {
            writer: writer.clone(),
            alive: Arc::new(AtomicBool::new(true)),
            fg_fd: dup_master_fd_for_shell(&*pair.master, child.process_id()).unwrap(),
            domain,
        };
        writers.insert("pane-1".into(), entry(domain.clone()));
        let foreground = instance::foreground_instance_for_fd(
            &dup_master_fd_for_shell(&*pair.master, child.process_id()).unwrap(),
        )
        .unwrap();
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-1",
            "codex",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane-1", "codex", Some(&foreground.generation()));
        let mut catalog = crate::agents::catalog::load_catalog_from(None);
        for agent in &mut catalog.agents {
            agent.collaborative = agent.id == "codex";
            if agent.id == "codex" {
                agent.detect.command = "sh".into();
            }
        }
        let foreground_match = running::match_foreground_verbose_in_pty(
            false,
            Some(foreground.pid),
            &running::process_snapshot(),
            &catalog,
            child.process_id().map(|pid| pid as i32),
        );
        assert!(
            matches!(foreground_match, running::FgMatch::Agent(ref agent) if agent.agent_id == "codex"),
            "前台匹配失败: {foreground_match:?}; shell_pid={:?}; foreground_pid={}",
            child.process_id(),
            foreground.pid,
        );
        let capture = || {
            capture_binding(
                helper,
                "codex",
                "device",
                &writers,
                &registry,
                &catalog,
                Instant::now() + Duration::from_secs(1),
            )
        };
        let binding = capture().expect("真实 helper 祖先、PTY 前台与 watcher 应形成唯一候选");
        assert!(binding.is_current(&writers, &registry));
        writers.with_locked_inner_for_test(|| {
            assert_eq!(
                binding.publishable_validity(&writers, &registry),
                BindingValidity::Busy,
                "writer 锁暂忙不得被归为身份失效"
            );
        });
        let registry_guard = registry.lock();
        assert_eq!(
            binding.publishable_validity(&writers, &registry),
            BindingValidity::Busy,
            "watcher 锁暂忙不得被归为身份失效"
        );
        drop(registry_guard);
        writers.insert("pane-2".into(), entry(domain.clone()));
        seed(
            &registry,
            "pane-2",
            "codex",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane-2", "codex", Some(&foreground.generation()));
        assert!(capture().is_none(), "同一原生实例不能猜选两个 pane");
        writers.remove("pane-2");
        writers.insert("pane-1".into(), entry(PaneWriteDomain::new()));
        assert!(
            !binding.is_current(&writers, &registry),
            "同名 pane 换 writer 必须撤销旧候选"
        );
        helper_cleanup.terminate();
        let deadline = Instant::now() + Duration::from_secs(2);
        while sample_process(helper_pid).is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(capture().is_none(), "helper 已退出不能迟到绑定");
        // macOS PTY leader 退出可能等待最后的 master 引用；先关闭测试拥有的句柄。
        let _ = child.kill();
        drop(binding);
        writers.remove("pane-1");
        drop(writer);
        drop(pair.master);
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            child.try_wait().unwrap().is_some(),
            "测试 PTY 必须在有界等待内退出"
        );
    }

    #[test]
    fn cli_ancestor_is_distinct_from_foreground_generation() {
        let helper = row(300, 200, 1);
        let cli = row(200, 100, 2);
        let shell = row(100, 1, 3);
        let foreground = row(400, 200, 4);
        assert!(chain_contains(&[helper, cli, shell], cli.identity));
        assert!(related_foreground(&[foreground, cli, shell], cli.identity));
        assert_ne!(foreground.identity, cli.identity);
    }

    #[test]
    fn pid_reuse_and_detached_helper_do_not_match_original_cli() {
        let cli = row(200, 100, 2);
        assert!(!chain_contains(&[row(300, 1, 1)], cli.identity));
        assert!(!chain_contains(&[row(200, 100, 99)], cli.identity));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn capture_binding_same_target_survives_macos_binary_unlink_and_rejects_non_unlinked_loss() {
        use crate::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed,
        };
        use crate::pty::writer_store::{dup_master_fd_for_shell, WriterEntry};
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::{
            io::{BufRead, BufReader},
            process::Command,
            sync::atomic::AtomicBool,
        };

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cli.c");
        let v1 = dir.path().join("v1");
        let v2 = dir.path().join("v2");
        let exe = dir.path().join("claude.exe");
        let link = dir.path().join("claude");
        std::fs::write(
            &src,
            "#include <stdio.h>\n#include <unistd.h>\nint main(void) {\n  pid_t child = fork();\n  if (child == 0) { return getchar() == EOF; }\n  printf(\"%d\\n\", (int)child);\n  fflush(stdout);\n  return getchar() == EOF;\n}\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&v1)
            .status()
            .unwrap()
            .success());
        std::fs::copy(&v1, &v2).unwrap();
        std::fs::hard_link(&v1, &exe).unwrap();
        std::os::unix::fs::symlink(&exe, &link).unwrap();

        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let command = CommandBuilder::new(&link);
        let mut child = {
            let _spawn = crate::pty::SHELL_SPAWN_LOCK.lock();
            pair.slave.spawn_command(command).unwrap()
        };
        drop(pair.slave);

        let mut line = String::new();
        BufReader::new(pair.master.try_clone_reader().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper_pid: u32 = line.trim().parse().unwrap();
        struct Reap(NativeProcessIdentity);
        impl Reap {
            fn terminate(&self) {
                if sample_process(self.0.pid).map(|sample| sample.identity) == Some(self.0) {
                    unsafe {
                        libc::kill(self.0.pid as i32, libc::SIGTERM);
                    }
                }
            }
        }
        impl Drop for Reap {
            fn drop(&mut self) {
                self.terminate();
            }
        }
        let helper = sample_process(helper_pid).unwrap().identity;
        let _helper_cleanup = Reap(helper);

        let writers = TerminalWriterStore::new();
        let writer: SharedWriter =
            Arc::new(parking_lot::Mutex::new(pair.master.take_writer().unwrap()));
        let domain = PaneWriteDomain::new();
        let shell_pid = child.process_id();
        writers.insert(
            "pane-unlink".into(),
            WriterEntry {
                writer: writer.clone(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dup_master_fd_for_shell(&*pair.master, shell_pid).unwrap(),
                domain,
            },
        );
        let foreground = instance::foreground_instance_for_fd(
            &dup_master_fd_for_shell(&*pair.master, shell_pid).unwrap(),
        )
        .unwrap();
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-unlink",
            "claude-code",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(
            &registry,
            "pane-unlink",
            "claude-code",
            Some(&foreground.generation()),
        );
        let mut catalog = crate::agents::catalog::load_catalog_from(None);
        for agent in &mut catalog.agents {
            agent.collaborative = agent.id == "claude-code";
            if agent.id == "claude-code" {
                agent.detect.command = "claude".into();
            }
        }

        let before = capture_binding(
            helper,
            "claude-code",
            "device",
            &writers,
            &registry,
            &catalog,
            Instant::now() + Duration::from_secs(2),
        )
        .expect("capture before unlink");
        assert!(before.version_invocation.is_some());
        assert!(!before.cli_executable_unlinked);
        assert!(before.cli_exec_path().is_some());

        // 模拟 npm / native 自动更新：unlink 旧二进制与硬链接，再写入新版本
        std::fs::remove_file(&exe).unwrap();
        std::fs::remove_file(&v1).unwrap();
        std::fs::hard_link(&v2, &exe).unwrap();
        assert_eq!(
            kaya_agent_observer::native::executable_path(before.cli_identity),
            None
        );

        let after = capture_binding(
            helper,
            "claude-code",
            "device",
            &writers,
            &registry,
            &catalog,
            Instant::now() + Duration::from_secs(2),
        )
        .expect("capture after unlink");
        assert!(after.version_invocation.is_none());
        assert!(after.cli_executable_unlinked);
        assert_eq!(after.cli_exec_path(), before.cli_exec_path());
        assert!(before.same_target(&after));

        // 负向安全用例：非 unlink 情况下丢失 version_invocation、exec_path 变化、反向 unlinked->live 均不得匹配
        let mut non_unlinked = after.clone();
        non_unlinked.cli_executable_unlinked = false;
        assert!(!before.same_target(&non_unlinked));

        let mut different_exec = after.clone();
        different_exec.set_cli_exec_path_for_test(Some(dir.path().join("other-claude")));
        assert!(!before.same_target(&different_exec));

        assert!(!after.same_target(&before));

        let _ = child.kill();
        writers.remove("pane-unlink");
        drop(writer);
        drop(pair.master);
        let _ = child.wait();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn capture_binding_matches_cli_under_path_with_spaces() {
        use crate::agents::state_registry::{
            new_agent_state_registry, reconcile_observed_instance, seed,
        };
        use crate::pty::writer_store::{dup_master_fd_for_shell, WriterEntry};
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::{
            io::{BufRead, BufReader},
            process::Command,
            sync::atomic::AtomicBool,
        };

        let dir = tempfile::tempdir().unwrap();
        let spaced_dir = dir.path().join("dir with spaces");
        std::fs::create_dir_all(&spaced_dir).unwrap();
        let src = dir.path().join("cli.c");
        let bin = spaced_dir.join("claude");
        std::fs::write(
            &src,
            "#include <stdio.h>\n#include <unistd.h>\nint main(void) {\n  pid_t child = fork();\n  if (child == 0) { return getchar() == EOF; }\n  printf(\"%d\\n\", (int)child);\n  fflush(stdout);\n  return getchar() == EOF;\n}\n",
        )
        .unwrap();
        assert!(Command::new("cc")
            .arg(&src)
            .arg("-o")
            .arg(&bin)
            .status()
            .unwrap()
            .success());

        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let command = CommandBuilder::new(&bin);
        let mut child = {
            let _spawn = crate::pty::SHELL_SPAWN_LOCK.lock();
            pair.slave.spawn_command(command).unwrap()
        };
        drop(pair.slave);

        let mut line = String::new();
        BufReader::new(pair.master.try_clone_reader().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper_pid: u32 = line.trim().parse().unwrap();
        let helper = sample_process(helper_pid).unwrap().identity;

        let writers = TerminalWriterStore::new();
        let writer: SharedWriter =
            Arc::new(parking_lot::Mutex::new(pair.master.take_writer().unwrap()));
        let shell_pid = child.process_id();
        writers.insert(
            "pane-spaced".into(),
            WriterEntry {
                writer: writer.clone(),
                alive: Arc::new(AtomicBool::new(true)),
                fg_fd: dup_master_fd_for_shell(&*pair.master, shell_pid).unwrap(),
                domain: PaneWriteDomain::new(),
            },
        );
        let foreground = instance::foreground_instance_for_fd(
            &dup_master_fd_for_shell(&*pair.master, shell_pid).unwrap(),
        )
        .unwrap();
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane-spaced",
            "claude-code",
            AgentRunState::Running,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(
            &registry,
            "pane-spaced",
            "claude-code",
            Some(&foreground.generation()),
        );
        let mut catalog = crate::agents::catalog::load_catalog_from(None);
        for agent in &mut catalog.agents {
            agent.collaborative = agent.id == "claude-code";
            if agent.id == "claude-code" {
                agent.detect.command = "claude".into();
            }
        }

        let binding = capture_binding(
            helper,
            "claude-code",
            "device",
            &writers,
            &registry,
            &catalog,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(
            binding.is_some(),
            "capture_binding must match CLI binary under path with spaces"
        );

        if sample_process(helper.pid).map(|s| s.identity) == Some(helper) {
            unsafe {
                libc::kill(helper.pid as i32, libc::SIGTERM);
            }
        }
        let _ = child.kill();
        writers.remove("pane-spaced");
        drop(writer);
        drop(pair.master);
        let _ = child.wait();
    }

    fn row(pid: u32, parent_pid: u32, started_at: u64) -> ProcessSample {
        ProcessSample {
            identity: NativeProcessIdentity { pid, started_at },
            parent_pid,
            process_group: pid,
            user_id: 1,
        }
    }
}
