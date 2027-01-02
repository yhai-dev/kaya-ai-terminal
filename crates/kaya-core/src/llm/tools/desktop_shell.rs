//! 桌面 Chat 权限跟随型 Shell 工具（`kaya_tool__run_shell`，零 Bash 解析器，闭式 macOS Seatbelt 沙箱）。

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
#[cfg(target_os = "macos")]
use std::{process::Stdio, time::Duration};

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{json, Value};

#[cfg(target_os = "macos")]
use super::desktop_shell_sbpl::{
    build_desktop_shell_env, build_desktop_shell_sbpl, BoundedOutputBuffer,
};
use crate::chat_runtime::codex_ecosystem_config::is_protected_host_control_path;
use crate::chat_runtime::codex_interaction::{ApprovalDecision, CodexPermissionMode};
#[cfg(target_os = "macos")]
use crate::chat_runtime::codex_launch::{
    identity_started_at, kill_best_effort, reclaim_tree_with_timeouts,
    resolve_native_direct_tmpdir, ReclaimTimeouts,
};
use crate::llm::locale::Locale;
use crate::llm::tool_registry::{DeniedStage, Tool, ToolError, ToolResult};

/// 桌面 Shell 审批回调（由 `CodexRuntimeHost` 绑定当前回合上下文转交 `NativeInteractionBroker`）。
pub type DesktopShellApprovalFn =
    Arc<dyn Fn(String, PathBuf) -> BoxFuture<'static, ApprovalDecision> + Send + Sync>;

/// 桌面 Shell 单回合执行上下文（与 `DomainSession.native_state` 共享 `has_session_grant`）。
pub struct DesktopShellSessionContext {
    pub effective_cwd: PathBuf,
    pub effective_permission_mode: CodexPermissionMode,
    pub unattended_no_prompt: bool,
    pub has_session_grant: Arc<AtomicBool>,
    pub kaya_root: PathBuf,
    pub user_home: Option<PathBuf>,
    pub env_snapshot: Arc<HashMap<String, String>>,
    pub shell_program: String,
    pub exec_lock: Arc<tokio::sync::Mutex<()>>,
    pub request_approval: DesktopShellApprovalFn,
}

/// 桌面 Chat 权限跟随型 `run_shell` 实现（仅桌面 `TrustedNativeDirect` 注入，IM/CLI 保持 `RunShellTool`）。
pub struct DesktopShellTool {
    pub ctx: DesktopShellSessionContext,
}

#[derive(Deserialize)]
struct DesktopShellArgs {
    command: String,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SandboxKind {
    ReadOnly,
    WorkspaceWrite,
    FullAccess,
}

async fn wait_for_abort(rx: &mut tokio::sync::watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(target_os = "macos")]
struct ChildKillGuard {
    anchor: Option<crate::process::identity::ProcessIdentity>,
    known: Vec<crate::process::identity::ProcessIdentity>,
}

#[cfg(target_os = "macos")]
impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        if let Some(a) = self.anchor.take() {
            kill_best_effort(a, &self.known);
        }
    }
}

#[cfg(target_os = "macos")]
fn spawn_pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut r: R,
    buf: Arc<parking_lot::Mutex<BoundedOutputBuffer>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut chunk = [0u8; 8192];
        while let Ok(n) = r.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            buf.lock().push(&chunk[..n]);
        }
    })
}

#[cfg(target_os = "macos")]
fn abort_pumps(pumps: [Option<tokio::task::JoinHandle<()>>; 2]) {
    for t in pumps.into_iter().flatten() {
        t.abort();
    }
}

#[cfg(target_os = "macos")]
async fn reclaim_child(
    guard: &mut ChildKillGuard,
    child: &mut tokio::process::Child,
) -> Result<(), ToolError> {
    let err = || ToolError::Execution("run_shell: process tree reclaim unconfirmed".into());
    if let Some(a) = guard.anchor.take() {
        return reclaim_tree_with_timeouts(
            a,
            &mut guard.known,
            child,
            None,
            false,
            ReclaimTimeouts::DESKTOP_SHELL,
        )
        .await
        .map_err(|_| err());
    }
    if matches!(child.try_wait(), Ok(Some(_))) {
        return Ok(());
    }
    let _ = child.start_kill();
    tokio::time::timeout(Duration::from_millis(500), child.wait())
        .await
        .ok()
        .and_then(Result::ok)
        .map(|_| ())
        .ok_or_else(err)
}

impl DesktopShellTool {
    async fn resolve_workdir(&self, requested: Option<String>) -> Result<PathBuf, ToolError> {
        let cand = match requested {
            None => self.ctx.effective_cwd.clone(),
            Some(r) if r.trim().is_empty() || r.bytes().any(|b| b < 0x20 || b == 0x7f) => {
                return Err(ToolError::InvalidArgs("run_shell: invalid workdir".into()));
            }
            Some(r) => match PathBuf::from(r) {
                p if p.is_absolute() => p,
                p => self.ctx.effective_cwd.join(p),
            },
        };
        let (kaya, home) = (self.ctx.kaya_root.clone(), self.ctx.user_home.clone());
        tokio::task::spawn_blocking(move || {
            let c = std::fs::canonicalize(&cand).map_err(|e| {
                ToolError::Execution(format!("run_shell: workdir unavailable: {e}"))
            })?;
            if !c.is_dir() {
                return Err(ToolError::InvalidArgs(
                    "run_shell: workdir is not a directory".into(),
                ));
            }
            if is_protected_host_control_path(&c, &kaya, home.as_deref()) {
                return Err(ToolError::Denied {
                    stage: DeniedStage::Policy,
                    reason: "protected_host_control_path".into(),
                });
            }
            Ok(c)
        })
        .await
        .map_err(|e| ToolError::Execution(format!("run_shell: workdir join error: {e}")))?
    }

    #[cfg(target_os = "macos")]
    async fn run_command(
        &self,
        command: &str,
        workdir: &Path,
        sandbox: SandboxKind,
        timeout_ms: u64,
        abort_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<ToolResult, ToolError> {
        use crate::llm::scrub::{scrub_text, ScrubLevel};
        let home = self.ctx.user_home.as_deref();
        let ext_tmp = resolve_native_direct_tmpdir(&self.ctx.kaya_root, home).map_err(|_| {
            ToolError::Execution("run_shell: unable to resolve external TMPDIR".into())
        })?;
        let shell = Some(self.ctx.shell_program.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("/bin/zsh");
        let mut cmd = if sandbox == SandboxKind::FullAccess {
            let mut c = tokio::process::Command::new(shell);
            c.args(["-c", command]);
            c
        } else {
            if !Path::new("/usr/bin/sandbox-exec").is_file() {
                return Err(ToolError::Execution(
                    "run_shell: sandbox-exec unavailable".into(),
                ));
            }
            let w = (sandbox == SandboxKind::WorkspaceWrite)
                .then_some(self.ctx.effective_cwd.as_path());
            let sbpl = build_desktop_shell_sbpl(w, &ext_tmp, &self.ctx.kaya_root, home);
            let mut c = tokio::process::Command::new("/usr/bin/sandbox-exec");
            c.args(["-p", &sbpl, "--", shell, "-c", command]);
            c
        };
        let mut child = cmd
            .env_clear()
            .envs(build_desktop_shell_env(
                &self.ctx.env_snapshot,
                home,
                &ext_tmp,
            ))
            .current_dir(workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| ToolError::Execution(format!("run_shell: spawn failed: {e}")))?;
        let pid = child.id().and_then(|p| i32::try_from(p).ok()).unwrap_or(-1);
        let anchor = (pid > 0)
            .then(|| identity_started_at(pid))
            .filter(|&s| s != 0)
            .map(|started_at| crate::process::identity::ProcessIdentity { pid, started_at });
        let mut guard = ChildKillGuard {
            anchor,
            known: anchor.into_iter().collect(),
        };
        let buf = Arc::new(parking_lot::Mutex::new(BoundedOutputBuffer::default()));
        let mut pumps = [
            child.stdout.take().map(|s| spawn_pump(s, buf.clone())),
            child.stderr.take().map(|s| spawn_pump(s, buf.clone())),
        ];
        let sleep = tokio::time::sleep(Duration::from_millis(timeout_ms));
        tokio::pin!(sleep);
        let outcome = tokio::select! {
            biased;
            _ = wait_for_abort(abort_rx) => Err(ToolError::Aborted),
            st = child.wait() => st
                .map(|s| s.code().unwrap_or(-1))
                .map_err(|e| ToolError::Execution(format!("run_shell: wait failed: {e}"))),
            _ = &mut sleep => Err(ToolError::Timeout),
        };
        let exit_code = match outcome {
            Ok(code) => code,
            Err(err) => {
                abort_pumps(pumps);
                reclaim_child(&mut guard, &mut child).await?;
                return Err(err);
            }
        };
        let drain_ok = tokio::time::timeout(Duration::from_millis(500), async {
            for t in pumps.iter_mut().flatten() {
                let _ = t.await;
            }
        })
        .await
        .is_ok();
        if drain_ok {
            guard.anchor = None;
        } else {
            abort_pumps(pumps);
            reclaim_child(&mut guard, &mut child).await?;
        }
        let (raw, truncated) = std::mem::take(&mut *buf.lock()).finish();
        let scrubbed = scrub_text(&raw, ScrubLevel::Minimal);
        Ok(ToolResult {
            output: scrubbed.text,
            metadata: Some(json!({
                "exit_code": exit_code,
                "truncated": truncated,
                "hadRedactions": scrubbed.had_redactions,
                "redactions": scrubbed.redactions,
            })),
        })
    }

    #[cfg(not(target_os = "macos"))]
    async fn run_command(
        &self,
        _: &str,
        _: &Path,
        _: SandboxKind,
        _: u64,
        _: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<ToolResult, ToolError> {
        Err(ToolError::Execution(
            "run_shell: desktop sandbox is unsupported on this platform".into(),
        ))
    }
}

#[async_trait]
impl Tool for DesktopShellTool {
    fn name(&self) -> &str {
        "run_shell"
    }
    fn is_workspace_shell(&self) -> bool {
        true
    }
    fn description(&self, locale: Locale) -> Cow<'_, str> {
        Cow::Borrowed(if locale.is_zh() {
            "在桌面工作区执行本地 Shell 命令（跟随当前权限档位：只读模式支持全系统只读诊断与联网；\
             工作区模式允许写入工作区与 /tmp；完全权限模式无沙箱直通执行）。"
        } else {
            "Execute a local shell command following the active desktop permission mode \
             (ReadOnly: full-machine diagnostics + network; Workspace: writes limited to workspace & /tmp; FullAccess: unrestricted)."
        })
    }
    fn parameters_schema(&self, _locale: Locale) -> Value {
        json!({"type": "object", "properties": {"command": {"type": "string"}, "workdir": {"type": "string"}, "timeout_ms": {"type": "integer"}}, "required": ["command"]})
    }
    async fn execute(
        &self,
        args: Value,
        mut abort_rx: tokio::sync::watch::Receiver<bool>,
        _locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        use {ApprovalDecision as D, CodexPermissionMode as M, SandboxKind as S};
        if *abort_rx.borrow() {
            return Err(ToolError::Aborted);
        }
        let args: DesktopShellArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        if args.command.trim().is_empty()
            || args.command.len() > 32 * 1024
            || args.command.as_bytes().contains(&0)
        {
            return Err(ToolError::InvalidArgs("run_shell: invalid command".into()));
        }
        let timeout_ms = args.timeout_ms.unwrap_or(120_000).clamp(1_000, 300_000);
        let workdir = self.resolve_workdir(args.workdir).await?;
        let mode = if self.ctx.unattended_no_prompt
            && self.ctx.effective_permission_mode == M::AskWorkspace
        {
            M::ReadOnly
        } else {
            self.ctx.effective_permission_mode
        };
        let (sandbox, need_lock) = match mode {
            M::ReadOnly => (S::ReadOnly, false),
            M::AskWorkspace => {
                if !self.ctx.has_session_grant.load(Ordering::Acquire) {
                    let dec = tokio::select! {
                        biased;
                        _ = wait_for_abort(&mut abort_rx) => return Err(ToolError::Aborted),
                        d = (self.ctx.request_approval)(args.command.clone(), workdir.clone()) => d,
                    };
                    match dec {
                        D::Accept => {}
                        D::AcceptForSession => {
                            self.ctx.has_session_grant.store(true, Ordering::Release)
                        }
                        D::Decline => {
                            return Err(ToolError::Denied {
                                stage: DeniedStage::Policy,
                                reason: "user_declined".into(),
                            })
                        }
                        D::Cancel => return Err(ToolError::Aborted),
                    }
                }
                (S::WorkspaceWrite, true)
            }
            M::AutoWorkspace => (S::WorkspaceWrite, true),
            M::FullAccess => (S::FullAccess, true),
        };
        let _guard = if need_lock {
            Some(tokio::select! {
                biased;
                _ = wait_for_abort(&mut abort_rx) => return Err(ToolError::Aborted),
                g = self.ctx.exec_lock.lock() => g,
            })
        } else {
            None
        };
        self.run_command(&args.command, &workdir, sandbox, timeout_ms, &mut abort_rx)
            .await
    }
}

#[cfg(test)]
#[path = "desktop_shell_test.rs"]
mod tests;
