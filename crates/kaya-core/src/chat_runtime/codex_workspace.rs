//! 普通本机 Chat 专用的工作区命令。与 App Server、后台记忆、PTY 和远端操作分开启动。
//! 网络在内核边界默认拒绝，Git hooks、脚本和编译产物的子进程继承相同文件及网络范围。
use super::codex_launch::codex_launch_macos as platform;
use super::RuntimeError;
use crate::llm::locale::Locale;
use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::tool_registry::{Tool, ToolError, ToolResult};
use crate::process::identity::ProcessIdentity;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{oneshot, watch};

const OUTPUT_LIMIT: usize = 64 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone)]
pub(super) struct WorkspaceShell {
    pub root: PathBuf,
    pub cwd: PathBuf,
    pub authorized: Arc<dyn Fn() -> bool + Send + Sync>,
}

fn canonical_directory(path: &Path) -> Result<PathBuf, ToolError> {
    let dir = path
        .canonicalize()
        .map_err(|_| ToolError::Execution("workspace_unavailable".into()))?;
    if !dir.is_dir()
        || dir != path
        || dir.parent().is_none()
        || super::codex_launch::validate_safe_path(&dir).is_err()
    {
        return Err(ToolError::Execution("workspace_changed".into()));
    }
    Ok(dir)
}

/// 这些路径仍由 CLI、代理、Agent Hook、配置恢复或授权服务直接使用。
/// 保持原位置兼容现有安装，但不能从普通工作区命令读取或改写。
const HOST_INPUTS: &[&str] = &[
    "config.toml",
    "proxy.json",
    "proxy.pending.json",
    "proxy.lock",
    "agents",
    "agent-state",
    "agent-observation",
    "agent-config-snapshots",
    "agent-tune",
    "agent-runtimes",
    // 滚动日志可能包含本机 AGY 画面，只能由核验会话身份的终端工具读取。
    "terminal",
    "agents.d",
    "agent-overrides.json",
    "vault-locks",
    "gateway",
    "coordination",
    "auth",
    "agent-providers.json",
    "supervision.json",
    "supervision.lock",
    "model-library.json",
    "model-library.kaya-tmp",
];

fn protect_host_inputs(profile: &mut String, root: &Path) {
    // 拒绝目录自身的移动或替换；文件名只匹配数据根第一层和点后缀，
    // 同名项目文件仍可使用。APFS 上已有文件和新建目标都要覆盖大小写变体。
    profile.push_str(&format!(
        "(deny file-write-unlink (literal \"{}\"))\n",
        root.display()
    ));
    let prefix = regex::escape(root.to_str().expect("validated workspace"));
    for name in HOST_INPUTS {
        let mut pattern = String::new();
        for c in name.chars() {
            if c.is_ascii_lowercase() {
                pattern.push_str(&format!("[{c}{}]", c.to_ascii_uppercase()));
            } else if c == '.' {
                pattern.push_str("[.]");
            } else {
                pattern.push(c);
            }
        }
        profile.push_str(&format!(
            "(deny file-read* file-write* file-map-executable process-exec (regex #\"^{prefix}/{pattern}([./]|$)\"))\n"
        ));
    }
}

pub(super) fn sandbox(workspace: &WorkspaceShell) -> Result<String, ToolError> {
    let root = canonical_directory(&workspace.root)?;
    let cwd = canonical_directory(&workspace.cwd)?;
    let mut profile = String::from(
        r#"(version 1)
(deny default (with no-log))
(allow process-fork)
(allow signal (target self))
(allow sysctl-read)
(allow file-read* file-map-executable process-exec
    (subpath "/bin") (subpath "/usr/bin") (subpath "/usr/share") (subpath "/usr/lib")
    (subpath "/System/Library") (subpath "/Library/Developer/CommandLineTools")
    (subpath "/Applications/Xcode.app/Contents/Developer")
    (subpath "/opt/homebrew/Cellar") (subpath "/opt/homebrew/bin") (subpath "/opt/homebrew/opt"))
(allow file-read* (literal "/") (literal "/dev/urandom") (literal "/dev/random")
    (literal "/private/etc/localtime") (literal "/private/etc/passwd") (literal "/private/etc/group"))
(allow file-read* file-write-data (literal "/dev/null"))
(allow file-read-metadata (literal "/usr") (literal "/System") (literal "/usr/local")
    (literal "/private") (literal "/tmp") (literal "/etc") (literal "/private/etc")
    (literal "/dev") (literal "/dev/fd") (literal "/Library") (literal "/Library/Developer")
    (literal "/Applications") (literal "/Applications/Xcode.app") (literal "/Applications/Xcode.app/Contents")
    (literal "/opt") (literal "/opt/homebrew"))
(deny network*)
"#,
    );
    // 路径已规范化，拒绝控制字符、双引号和反斜杠。
    for dir in std::iter::once(&root).chain((cwd != root).then_some(&cwd)) {
        for parent in dir.ancestors().skip(1) {
            profile.push_str(&format!(
                "(allow file-read-metadata (literal \"{}\"))\n",
                parent.display()
            ));
        }
        profile.push_str(&format!(
            "(allow file-read* file-write* file-map-executable process-exec (subpath \"{}\"))\n",
            dir.display()
        ));
    }
    // 硬链接不会在受限进程读取时触发符号链接检查。
    profile.push_str("(deny file-link)\n");
    if root.file_name().is_some_and(|name| name == ".kaya") {
        protect_host_inputs(&mut profile, &root);
    }
    // 即使用户授权了包含 HOME 的项目，宿主自动执行的程序和目录也不在授权内。
    if let Some(home) = root.parent() {
        let host = crate::agents::agent_host_root(home);
        if cwd.starts_with(&host) {
            return Err(ToolError::Execution("workspace_unavailable".into()));
        }
        profile.push_str(&format!(
            "(deny file-read* file-write* file-map-executable process-exec (subpath \"{}\"))\n",
            host.display()
        ));
    }
    Ok(profile)
}

async fn drain(mut stream: impl AsyncRead + Unpin) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) => break,
            Ok(n) => {
                let keep = n.min(OUTPUT_LIMIT - data.len());
                data.extend_from_slice(&buffer[..keep]);
                truncated |= keep != n;
            }
            Err(_) => {
                truncated = true;
                break;
            }
        }
    }
    (data, truncated)
}

fn reclaim_error(_: RuntimeError) -> ToolError {
    ToolError::Execution("workspace_reclaim_unconfirmed".into())
}

pub(super) struct Captured {
    pub status: std::process::ExitStatus,
    pub out: Vec<u8>,
    pub err: Vec<u8>,
    pub truncated: bool,
}
pub(super) type Reply = oneshot::Sender<Result<ToolResult, ToolError>>;

impl WorkspaceShell {
    async fn run(
        &self,
        script: &str,
        abort: watch::Receiver<bool>,
        reply: &mut oneshot::Sender<Result<ToolResult, ToolError>>,
    ) -> Result<ToolResult, ToolError> {
        let profile = sandbox(self)?;
        let git_parent = platform::memory_git()
            .and_then(Path::parent)
            .and_then(Path::to_str);
        let path = format!(
            "{}:/usr/bin:/bin:/opt/homebrew/bin",
            git_parent.unwrap_or("/usr/bin")
        );
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-p")
            .arg(profile)
            .args(["--", "/bin/bash", "--noprofile", "--norc", "-c", script])
            .env_clear()
            .env("HOME", &self.root)
            .env("TMPDIR", &self.root)
            .env("PATH", path)
            .env("LC_ALL", "en_US.UTF-8")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_TERMINAL_PROMPT", "0")
            .current_dir(&self.cwd);
        let Captured {
            status,
            out,
            err,
            truncated,
        } = self.supervise(cmd, abort, reply, None).await?;
        let full = format!(
            "cwd: {}\n{}\n{}{}{}",
            self.cwd.display(),
            status,
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err),
            if truncated { "\n[truncated]" } else { "" }
        );
        let clean = scrub_text(&full, ScrubLevel::Strict);
        Ok(ToolResult {
            output: clean.text,
            metadata: Some(json!({"exit_code":status.code(),
            "redactions":clean.redactions, "truncated":truncated})),
        })
    }

    // 调用方被丢弃后，由持有 reply 的独立任务回收进程和派生的 Git helper。
    pub(super) async fn supervise(
        &self,
        cmd: Command,
        abort: watch::Receiver<bool>,
        reply: &mut Reply,
        bundle: Option<tokio::fs::File>,
    ) -> Result<Captured, ToolError> {
        self.supervise_with_scan(
            cmd,
            abort,
            reply,
            bundle,
            platform::identity_started_at,
            |anchor| platform::tree_identities_checked(anchor, false),
        )
        .await
    }

    async fn supervise_with_scan(
        &self,
        mut cmd: Command,
        mut abort: watch::Receiver<bool>,
        reply: &mut Reply,
        bundle: Option<tokio::fs::File>,
        mut started: impl FnMut(i32) -> u64,
        mut scan: impl FnMut(ProcessIdentity) -> Result<Vec<ProcessIdentity>, RuntimeError>,
    ) -> Result<Captured, ToolError> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        let (read, write) = crate::process::verified_exec::create_sentinel_pipe()
            .map_err(|_| ToolError::Execution("workspace_pipe_failed".into()))?;
        let raw = write.as_raw_fd();
        // SAFETY: 仅在子进程中通过 async-signal-safe 的 fcntl 传递本命令的哨兵。
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(raw, libc::F_SETFD, 0) != 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        if *abort.borrow() || reply.is_closed() || !(self.authorized)() {
            return Err(ToolError::Aborted);
        }
        let mut child = cmd
            .spawn()
            .map_err(|_| ToolError::Execution("workspace_launch_failed".into()))?;
        drop(write);
        // child 尚未被 wait 回收，其 PID 不会被另一进程复用。仍无法确认时，
        // 只回收自己持有的 Child，不能在 wait 后重新用旧 PID 建立身份。
        let anchor = child.id().and_then(|pid| {
            let pid = pid as i32;
            (0..2).find_map(|_| {
                let started_at = started(pid);
                (started_at != 0).then_some(ProcessIdentity { pid, started_at })
            })
        });
        let Some(anchor) = anchor else {
            platform::reclaim_unanchored(None, &mut child, Some(&read), false)
                .await
                .map_err(reclaim_error)?;
            return Err(ToolError::Execution("workspace_process_scan_failed".into()));
        };
        let mut pipe = child.stdout.take().expect("piped");
        let stdout = tokio::spawn(async move {
            if let Some(mut file) = bundle {
                use tokio::io::AsyncWriteExt;
                const MAX: u64 = 2 * 1024 * 1024 * 1024;
                let written = tokio::io::copy(&mut (&mut pipe).take(MAX + 1), &mut file).await;
                return (
                    vec![],
                    !matches!(written, Ok(n) if n <= MAX) || file.flush().await.is_err(),
                );
            }
            drain(pipe).await
        });
        let stderr = tokio::spawn(drain(child.stderr.take().expect("piped")));
        let mut known = vec![anchor];
        let timeout = tokio::time::sleep(COMMAND_TIMEOUT);
        tokio::pin!(timeout);
        let mut check = tokio::time::interval(Duration::from_millis(150));
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let outcome = loop {
            tokio::select! {
                biased;
                _=reply.closed()=>break Err(ToolError::Aborted),
                _=abort.changed()=>break Err(ToolError::Aborted),
                _=&mut timeout=>break Err(ToolError::Timeout),
                status=child.wait()=>break status.map_err(|_|ToolError::Execution("workspace_wait_failed".into())),
                _=check.tick()=>{
                    if !(self.authorized)() {break Err(ToolError::Aborted);}
                    // 同 UID 进程可能在枚举与身份读取之间退出。仅对原锚点重采
                    // 一次完整快照，绝不重启命令。持续未知仍需拒绝并回收。
                    let live = match scan(anchor) {
                        Ok(live) => live,
                        Err(_) => {
                            tokio::task::yield_now().await;
                            if reply.is_closed() || abort.has_changed().unwrap_or(true) || !(self.authorized)() {
                                break Err(ToolError::Aborted);
                            }
                            let Ok(live) = scan(anchor) else {
                                break Err(ToolError::Execution("workspace_process_scan_failed".into()));
                            };
                            live
                        }
                    };
                    for id in live {if !known.contains(&id){known.push(id);}}
                }
            }
        };
        let cleanup =
            platform::reclaim_tree(anchor, &mut known, &mut child, Some(&read), false).await;
        if let Err(e) = cleanup {
            stdout.abort();
            stderr.abort();
            return Err(reclaim_error(e));
        }
        let status = outcome?;
        let (out, err) = tokio::join!(stdout, stderr);
        let (out, cut_out) =
            out.map_err(|_| ToolError::Execution("workspace_read_failed".into()))?;
        let (err, cut_err) =
            err.map_err(|_| ToolError::Execution("workspace_read_failed".into()))?;
        if !(self.authorized)() {
            return Err(ToolError::Aborted);
        }
        Ok(Captured {
            status,
            out,
            err,
            truncated: cut_out || cut_err,
        })
    }
}

#[async_trait::async_trait]
impl Tool for WorkspaceShell {
    fn name(&self) -> &str {
        "run_shell"
    }
    fn is_workspace_shell(&self) -> bool {
        true
    }
    fn description(&self, _: Locale) -> Cow<'_, str> {
        format!("Run a local Bash command in {}. Local file, build and Git access to the current workspace and {}, excluding protected host configuration and programs. No network. Remote Git or GitHub operations need a separate one-time approval. Check exit status. Never use this tool to interact with a terminal or change an authorization.",self.cwd.display(),self.root.display()).into()
    }
    fn parameters_schema(&self, _: Locale) -> Value {
        json!({"type":"object","properties":{"command":{"type":"string","maxLength":32768}},"required":["command"],"additionalProperties":false})
    }
    async fn execute(
        &self,
        args: Value,
        abort: watch::Receiver<bool>,
        _: Locale,
    ) -> Result<ToolResult, ToolError> {
        let script = args
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && s.len() <= 32768 && !s.contains('\0'))
            .ok_or_else(|| ToolError::InvalidArgs("command".into()))?
            .to_owned();
        let owned = Self {
            root: self.root.clone(),
            cwd: self.cwd.clone(),
            authorized: self.authorized.clone(),
        };
        // 调用者被取消时接收端关闭，独立任务继续回收进程树，绝不能丢下仍能写入的后代。
        let (mut tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let result = owned.run(&script, abort, &mut tx).await;
            let _ = tx.send(result);
        });
        rx.await
            .map_err(|_| ToolError::Execution("workspace_reclaim_unconfirmed".into()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(root: &Path) -> WorkspaceShell {
        WorkspaceShell {
            root: root.to_owned(),
            cwd: root.to_owned(),
            authorized: Arc::new(|| true),
        }
    }
    async fn execute(tool: &WorkspaceShell, script: &str) -> ToolResult {
        let (_tx, rx) = watch::channel(false);
        tool.execute(json!({"command":script}), rx, Locale::En)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn local_git_and_hidden_files_work_while_external_paths_and_network_are_denied() {
        if platform::memory_git().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let root = parent.join(".kaya");
        std::fs::create_dir(&root).unwrap();
        let outside = parent.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("hidden"), "unrelated").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("alias")).unwrap();
        let shared = root.join("codex").join("memories_v2");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("fact"), "shared").unwrap();
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let script = r#"set -eu
echo synthetic > .settings
mkdir -p .test/nested
mv .settings .test/nested/check
test "$(cat .test/nested/check)" = synthetic
rm .test/nested/check
printf '#!/bin/bash\necho ok\n' > .test/build
chmod +x .test/build
test "$(.test/build)" = ok
if cat alias/hidden 2>/dev/null; then exit 30; fi
if echo escaped > alias/escaped; then exit 31; fi
test "$(cat codex/memories_v2/fact)" = shared
printf verified > codex/memories_v2/fact
mkdir "app repo"
cd "app repo"
git init -b main
git config user.email test@example.test
git config user.name Fixture
echo initial > line
git add line
git commit -m initial
git checkout -b feature
echo feature > line
git commit -am feature
git checkout main
echo main > line
git commit -am main
if git merge feature; then exit 35; fi
echo resolved > line
git add line
git commit -m resolved
git worktree add -b another ../linked
git -C ../linked switch -c work
echo done > ../linked/work
git -C ../linked add work
git -C ../linked commit -m work
git -C ../linked rebase main
git tag fixture
git branch -d feature
git remote add origin http://127.0.0.1:PORT/repo
if git fetch origin; then exit 36; fi
if /bin/bash -c 'echo GET >/dev/tcp/127.0.0.1/PORT'; then exit 37; fi
echo verified-workspace"#
            .replace("PORT", &port.to_string());
        let result = execute(&fixture(&root), &script).await;
        assert_eq!(
            result.metadata.unwrap()["exit_code"],
            0,
            "{}",
            result.output
        );
        assert!(result.output.contains("verified-workspace"));
        assert_eq!(
            std::fs::read_to_string(root.join("linked/work")).unwrap(),
            "done\n"
        );
        assert!(!outside.join("escaped").exists());
        assert_eq!(
            std::fs::read_to_string(shared.join("fact")).unwrap(),
            "verified"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), server.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn restricted_shell_cannot_follow_links_left_by_workspace() {
        use crate::llm::policy::PolicyContext;
        use crate::llm::tools::run_shell::{
            RunShellTool, DEFAULT_OUTPUT_CAP_BYTES, DEFAULT_TIMEOUT_SECS,
        };
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let root = home.join(".kaya");
        std::fs::create_dir_all(root.join("terminal")).unwrap();
        let log = root.join("terminal/tab.log");
        std::fs::write(&log, "local-only-screen").unwrap();
        std::fs::write(home.join("outside"), "outside-only").unwrap();
        let out = execute(
            &fixture(&root),
            r#"set -e
            echo public-data > public.txt
            ln -s terminal/tab.log alias.txt
            ln -s terminal folder
            ln -s ../outside other.txt
        "#,
        )
        .await;
        assert_eq!(out.metadata.unwrap()["exit_code"], 0, "{}", out.output);
        let cwd = root.to_str().unwrap().to_owned();
        let restricted = RunShellTool {
            cwd: cwd.clone(),
            shell: "/bin/zsh".into(),
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Strict)),
            policy_context: PolicyContext {
                home: home.to_str().unwrap().into(),
                cwd: cwd.clone(),
                trusted_root: cwd,
                restrict_sensitive_reads: true,
            },
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            output_cap_bytes: DEFAULT_OUTPUT_CAP_BYTES,
            env_snapshot: Arc::new(Default::default()),
        };
        let (_tx, rx) = watch::channel(false);
        for command in [
            "cat public.txt",
            "cat alias.txt",
            "cat folder/tab.log",
            "cat other.txt",
            "cat public.txt > alias.txt",
        ] {
            let result = restricted
                .execute(json!({"command":command}), rx.clone(), Locale::En)
                .await
                .unwrap();
            assert_eq!(
                result.metadata.unwrap()["exitCode"] == 0,
                command == "cat public.txt",
                "{command}: {}",
                result.output
            );
            assert_eq!(
                result.output.contains("public-data"),
                command == "cat public.txt"
            );
            assert!(!result.output.contains("local-only-screen"));
            assert!(!result.output.contains("outside-only"));
        }
        assert_eq!(std::fs::read_to_string(log).unwrap(), "local-only-screen");
    }

    #[test]
    fn workspace_cannot_create_hard_links_into_data_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join(".kaya");
        std::fs::create_dir_all(root.join("memory")).unwrap();
        std::fs::write(root.join("memory/fixture"), "test").unwrap();
        // 直接验证生产 profile，短命 ln 不依赖宿主的异步进程树采样。
        let out = std::process::Command::new("/usr/bin/sandbox-exec")
            .arg("-p")
            .arg(sandbox(&fixture(&root)).unwrap())
            .args([
                "--",
                "/bin/bash",
                "--noprofile",
                "--norc",
                "-c",
                "cat memory/fixture > public.txt || exit 10; ln memory/fixture alias.txt",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("public.txt")).unwrap(),
            "test"
        );
        assert!(!out.status.success());
        assert!(!root.join("alias.txt").exists());
    }

    #[tokio::test]
    async fn persistent_workspace_cannot_return_raw_scrollback_to_turn_sinks() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let root = parent.join(".kaya");
        std::fs::create_dir_all(root.join("terminal")).unwrap();
        let log = root.join("terminal/tab.log");
        std::fs::write(&log, "local-only-screen").unwrap();
        std::os::unix::fs::symlink(&log, root.join("alias")).unwrap();
        std::fs::create_dir(parent.join("terminal")).unwrap();
        std::fs::write(parent.join("terminal/tab.log"), "project-file").unwrap();
        let mut tool = fixture(&root);
        tool.cwd = parent;
        let out = execute(
            &tool,
            r#"
            cat terminal/tab.log || exit 30
            if cat .kaya/terminal/tab.log; then exit 31; fi
            if cat .kaya/alias; then exit 32; fi
            if echo changed > .kaya/terminal/tab.log; then exit 33; fi
            if mv .kaya/terminal .kaya/moved; then exit 34; fi
            exit 0
            "#,
        )
        .await;
        assert!(out.output.contains("project-file"));
        assert!(!out.output.contains("local-only-screen"));
        assert_eq!(out.metadata.unwrap()["exit_code"], 0, "{}", out.output);
        assert_eq!(std::fs::read_to_string(log).unwrap(), "local-only-screen");
    }

    #[tokio::test]
    async fn workspace_cannot_read_or_replace_automatic_host_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let root = parent.join(".kaya");
        std::fs::create_dir(&root).unwrap();
        for path in [
            "proxy.json",
            "config.toml",
            "agent-observation/bin/helper",
            "agent-config-snapshots/index.json",
            "gateway/config.json",
            "agent-tune/hook.sh",
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "original").unwrap();
        }
        let tool = WorkspaceShell {
            root: root.clone(),
            cwd: parent,
            authorized: Arc::new(|| true),
        };
        let out = execute(&tool, r#"
            for file in proxy.json config.toml agent-observation/bin/helper agent-config-snapshots/index.json gateway/config.json agent-tune/hook.sh; do
                if cat ".kaya/$file"; then exit 31; fi
                if echo changed > ".kaya/$file"; then exit 32; fi
            done
            if mkdir .kaya/AGENT-STATE; then exit 33; fi
            if echo x > .kaya/PROXY.PENDING.JSON; then exit 34; fi
            if echo x > .kaya/config.toml.tmp; then exit 35; fi
            if mv .kaya/agent-tune .kaya/moved; then exit 36; fi
            if mv .kaya other; then exit 37; fi
            echo ok > .kaya/user.txt
        "#).await;
        assert_eq!(out.metadata.unwrap()["exit_code"], 0, "{}", out.output);
        assert_eq!(
            std::fs::read_to_string(root.join("proxy.json")).unwrap(),
            "original"
        );
    }

    #[tokio::test]
    async fn parent_project_does_not_grant_access_to_host_executables() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let root = parent.join(".kaya");
        let host = parent.join(".kaya-host");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&host).unwrap();
        std::fs::write(host.join("entry"), "installed").unwrap();
        let grants = crate::remote::peer_access::access_dir(&parent);
        std::fs::create_dir(&grants).unwrap();
        std::fs::write(grants.join("peers.json"), "original").unwrap();
        std::fs::write(grants.join("device.json"), "device").unwrap();
        let mut tool = fixture(&root);
        tool.cwd = parent;
        let result = execute(
            &tool,
            r#"
            echo local > .kaya/entry || exit 20
            if echo changed > .kaya-host/entry; then exit 21; fi
            if cat .kaya-host/entry; then exit 22; fi
            if mv .kaya-host replaced; then exit 23; fi
            if mkdir .kaya-host/agents.d; then exit 24; fi
            if echo changed > .kaya-host/remote-access/peers.json; then exit 25; fi
            if mv .kaya-host/remote-access moved; then exit 26; fi
            if echo changed > .kaya-host/remote-access/device.json; then exit 27; fi
            exit 0
        "#,
        )
        .await;
        assert_eq!(
            result.metadata.unwrap()["exit_code"],
            0,
            "{}",
            result.output
        );
        assert_eq!(
            std::fs::read_to_string(grants.join("peers.json")).unwrap(),
            "original"
        );
        assert_eq!(
            std::fs::read_to_string(host.join("entry")).unwrap(),
            "installed"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("entry")).unwrap(),
            "local\n"
        );
    }

    #[tokio::test]
    async fn workspace_missing_initial_identity_cannot_return_success() {
        let dir = tempfile::tempdir().unwrap();
        let ws = fixture(dir.path());
        for transient in [false, true] {
            let (_tx, abort) = watch::channel(false);
            let (mut reply, _rx) = oneshot::channel();
            let mut cmd = Command::new("/bin/sleep");
            cmd.arg("0.2");
            let mut probes = Vec::new();
            let result = ws
                .supervise_with_scan(
                    cmd,
                    abort,
                    &mut reply,
                    None,
                    |pid| {
                        probes.push(pid);
                        if transient && probes.len() == 2 {
                            platform::identity_started_at(pid)
                        } else {
                            0
                        }
                    },
                    |anchor| platform::tree_identities_checked(anchor, false),
                )
                .await;
            if transient {
                assert!(result.is_ok_and(|out| out.status.success()));
            } else {
                assert!(
                    matches!(result, Err(ToolError::Execution(ref code)) if code == "workspace_process_scan_failed")
                );
            }
            assert_eq!(probes.len(), 2);
            assert_eq!(probes[0], probes[1]);
        }
    }

    #[tokio::test]
    async fn workspace_scan_failure_is_distinct_from_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let ws = fixture(dir.path());
        for transient in [false, true] {
            let (_tx, abort) = watch::channel(false);
            let (mut reply, _rx) = oneshot::channel();
            let mut cmd = Command::new("/bin/sleep");
            cmd.arg(if transient { "0.2" } else { "5" });
            let mut attempts = 0;
            let result = ws
                .supervise_with_scan(
                    cmd,
                    abort,
                    &mut reply,
                    None,
                    platform::identity_started_at,
                    |anchor| {
                        attempts += 1;
                        if !transient || attempts == 1 {
                            return Err(RuntimeError::ReclaimUnconfirmed);
                        }
                        platform::tree_identities_checked(anchor, false)
                    },
                )
                .await;
            if transient {
                assert!(result.is_ok_and(|captured| captured.status.success()));
                assert!(attempts >= 2);
            } else {
                assert!(
                    matches!(result, Err(ToolError::Execution(ref code)) if code == "workspace_process_scan_failed")
                );
                assert_eq!(attempts, 2);
            }
        }
    }

    #[tokio::test]
    async fn project_command_rechecks_revocation_and_reaps_children() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut tool = fixture(&root);
        let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let current = enabled.clone();
        tool.authorized = Arc::new(move || current.load(std::sync::atomic::Ordering::SeqCst));
        let (_tx, rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            tool.execute(
                json!({"command":"(sleep 3; echo late > late) & echo $! > pid; wait"}),
                rx,
                Locale::En,
            )
            .await
        });
        let pid = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let Ok(raw) = std::fs::read_to_string(root.join("pid")) {
                    if let Ok(pid) = raw.trim().parse::<i32>() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let identity = ProcessIdentity {
            pid,
            started_at: platform::identity_started_at(pid),
        };
        assert!(platform::identity_alive(identity));
        enabled.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(task.await.unwrap(), Err(ToolError::Aborted)));
        assert!(!platform::identity_alive(identity));
        assert!(!root.join("late").exists());
    }
}
