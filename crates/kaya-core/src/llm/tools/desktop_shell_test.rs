use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

use futures::FutureExt;
use serde_json::json;
use tokio::sync::Mutex;
#[cfg(target_os = "macos")]
use tokio::sync::Notify;

use super::*;
use crate::chat_runtime::codex_launch::PROD_GATEWAY_TOKEN_ENV;
use crate::llm::tool_registry::dummy_abort_rx;
#[cfg(target_os = "macos")]
use crate::llm::types::ScrubRedaction;

struct TestEnv {
    _dir: tempfile::TempDir,
    home: PathBuf,
    kaya: PathBuf,
    kaya_codex: PathBuf,
    kaya_host: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let home = base.join("home");
        let kaya = home.join(".kaya");
        let kaya_codex = kaya.join("codex");
        let kaya_host = home.join(".kaya-host");
        for d in [&home, &kaya, &kaya_codex, &kaya_host] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(kaya_codex.join("secret.txt"), "CODEX_SECRET").unwrap();
        std::fs::write(kaya_host.join("host-secret.txt"), "HOST_SECRET").unwrap();
        Self {
            _dir: dir,
            home,
            kaya,
            kaya_codex,
            kaya_host,
        }
    }

    fn make_tool(
        &self,
        mode: CodexPermissionMode,
        unattended: bool,
        grant: Arc<AtomicBool>,
        exec_lock: Arc<Mutex<()>>,
        approval: DesktopShellApprovalFn,
    ) -> DesktopShellTool {
        let mut snap = HashMap::new();
        snap.insert(
            PROD_GATEWAY_TOKEN_ENV.into(),
            format!("kayacp_{}", "f".repeat(64)),
        );
        snap.insert("KAYA_CODEX_GATEWAY_EXTRA".into(), "must-be-stripped".into());
        DesktopShellTool {
            ctx: DesktopShellSessionContext {
                effective_cwd: self.home.clone(),
                effective_permission_mode: mode,
                unattended_no_prompt: unattended,
                has_session_grant: grant,
                kaya_root: self.kaya.clone(),
                user_home: Some(self.home.clone()),
                env_snapshot: Arc::new(snap),
                shell_program: "/bin/zsh".into(),
                exec_lock,
                request_approval: approval,
            },
        }
    }
}

fn fixed_approval(decision: ApprovalDecision) -> (DesktopShellApprovalFn, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let f: DesktopShellApprovalFn = Arc::new(move |_, _| {
        c.fetch_add(1, Ordering::SeqCst);
        async move { decision }.boxed()
    });
    (f, calls)
}

#[tokio::test]
async fn rejects_invalid_args_protected_workdir_and_pre_aborted() {
    let env = TestEnv::new();
    let (ap, _) = fixed_approval(ApprovalDecision::Accept);
    let tool = env.make_tool(
        CodexPermissionMode::ReadOnly,
        false,
        Arc::new(AtomicBool::new(false)),
        Arc::new(Mutex::new(())),
        ap,
    );
    assert_eq!(tool.name(), "run_shell");
    assert!(tool.is_workspace_shell());
    assert!(!tool.description(Locale::ZhCn).is_empty());
    assert!(!tool.description(Locale::En).is_empty());
    assert_eq!(
        tool.parameters_schema(Locale::En)["required"],
        json!(["command"])
    );

    // 空命令 / 超 32 KiB / NUL 字节 / 非法控制字符 workdir 拒绝
    assert!(matches!(
        tool.execute(json!({"command": "   "}), dummy_abort_rx(), Locale::En)
            .await,
        Err(ToolError::InvalidArgs(_))
    ));
    assert!(matches!(
        tool.execute(
            json!({"command": "x".repeat(33 * 1024)}),
            dummy_abort_rx(),
            Locale::En
        )
        .await,
        Err(ToolError::InvalidArgs(_))
    ));
    assert!(matches!(
        tool.execute(json!({"command": "echo\0hi"}), dummy_abort_rx(), Locale::En)
            .await,
        Err(ToolError::InvalidArgs(_))
    ));
    assert!(matches!(
        tool.execute(
            json!({"command": "pwd", "workdir": "/tmp\n/evil"}),
            dummy_abort_rx(),
            Locale::En
        )
        .await,
        Err(ToolError::InvalidArgs(_))
    ));

    // 受保护控制面 workdir（含相对路径 .kaya/codex）硬拒
    for bad_dir in [
        env.kaya_codex.to_string_lossy().into_owned(),
        env.kaya_host.to_string_lossy().into_owned(),
        ".kaya/codex".to_string(),
    ] {
        assert!(matches!(
            tool.execute(
                json!({"command": "pwd", "workdir": bad_dir}),
                dummy_abort_rx(),
                Locale::En
            )
            .await,
            Err(ToolError::Denied {
                stage: DeniedStage::Policy,
                ..
            })
        ));
    }

    // 预取消直接 Aborted
    let (_tx, aborted_rx) = tokio::sync::watch::channel(true);
    assert!(matches!(
        tool.execute(json!({"command": "echo ok"}), aborted_rx, Locale::En)
            .await,
        Err(ToolError::Aborted)
    ));
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_read_only_allows_system_diagnostics_blocks_writes_and_scrubs_output() {
    let env = TestEnv::new();
    let (ap, calls) = fixed_approval(ApprovalDecision::Decline);
    let tool = env.make_tool(
        CodexPermissionMode::ReadOnly,
        false,
        Arc::new(AtomicBool::new(false)),
        Arc::new(Mutex::new(())),
        ap,
    );

    // 系统诊断命令（ps / df / vm_stat / lsof）在 ReadOnly 闭式沙箱下必须成功且免弹窗
    let diag = tool
        .execute(
            json!({"command": "ps -o pid,comm -p $$ && df -h . && vm_stat | head -n 3 && lsof -p $$ >/dev/null 2>&1; echo DIAG_OK"}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .expect("ReadOnly system diagnostics must succeed");
    assert!(diag.output.contains("DIAG_OK"), "output: {}", diag.output);
    let meta = diag.metadata.unwrap();
    assert_eq!(meta["exit_code"], json!(0));
    assert_eq!(meta["hadRedactions"], json!(false));
    assert_eq!(meta["redactions"], json!([]));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "ReadOnly must not prompt");

    // Minimal 输出脱敏：输出中的高危密钥被剥离且 metadata.redactions 可反序列化为 Vec<ScrubRedaction>
    let fake_key = format!("sk-ant-{}", "4znSFX46".repeat(5));
    let scrub_res = tool
        .execute(
            json!({"command": format!("printf '%s' '{fake_key}'")}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();
    assert!(!scrub_res.output.contains(&fake_key));
    let scrub_meta = scrub_res.metadata.unwrap();
    assert_eq!(scrub_meta["hadRedactions"], json!(true));
    let redactions: Vec<ScrubRedaction> =
        serde_json::from_value(scrub_meta["redactions"].clone()).expect("Vec<ScrubRedaction>");
    assert!(!redactions.is_empty());

    // 写盘必须被内核 Seatbelt 拒绝
    let write_target = env.home.join("should-not-exist.txt");
    let wr = tool
        .execute(
            json!({"command": format!("touch '{}'", write_target.display())}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();
    assert_ne!(wr.metadata.unwrap()["exit_code"], json!(0));
    assert!(!write_target.exists());

    // 读取 ~/.kaya/codex 与 ~/.kaya-host 必须被末尾 deny 规则拒绝
    for secret in [
        env.kaya_codex.join("secret.txt"),
        env.kaya_host.join("host-secret.txt"),
    ] {
        let rd = tool
            .execute(
                json!({"command": format!("cat '{}'", secret.display())}),
                dummy_abort_rx(),
                Locale::En,
            )
            .await
            .unwrap();
        assert_ne!(rd.metadata.unwrap()["exit_code"], json!(0));
        assert!(!rd.output.contains("SECRET"));
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_auto_workspace_and_full_access_enforce_boundaries_and_strip_gateway_tokens() {
    let env = TestEnv::new();
    let (ap, _) = fixed_approval(ApprovalDecision::Decline);
    let tool = env.make_tool(
        CodexPermissionMode::AutoWorkspace,
        false,
        Arc::new(AtomicBool::new(false)),
        Arc::new(Mutex::new(())),
        ap,
    );

    // 写入工作区（$HOME）与 /tmp 成功
    let ok_file = env.home.join("created.txt");
    let tmp_file = PathBuf::from(format!("/tmp/kaya-dshell-tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp_file);
    let res = tool
        .execute(
            json!({"command": format!("echo hi > '{}' && echo tmp > '{}'", ok_file.display(), tmp_file.display())}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();
    assert_eq!(res.metadata.unwrap()["exit_code"], json!(0));
    assert!(ok_file.exists());
    assert!(tmp_file.exists());
    let _ = std::fs::remove_file(&tmp_file);

    // 写 [cwd, /private/tmp, TMPDIR] 之外（/var/tmp）即使显式传 workdir="/var/tmp" 也必须被内核拒绝
    let out_file = PathBuf::from(format!(
        "/var/tmp/kaya-dshell-outside-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&out_file);
    let esc = tool
        .execute(
            json!({"command": format!("echo nope > '{}'", out_file.display()), "workdir": "/var/tmp"}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();
    let existed = out_file.exists();
    let _ = std::fs::remove_file(&out_file);
    assert_ne!(esc.metadata.unwrap()["exit_code"], json!(0));
    assert!(
        !existed,
        "caller workdir must NOT widen Seatbelt writable roots"
    );

    // 即使 effective_cwd == $HOME，读/写/硬链 ~/.kaya/codex、~/.kaya-host 及 mv ~/.kaya 均被拦截
    for cmd in [
        format!("cat '{}'", env.kaya_codex.join("secret.txt").display()),
        format!(
            "echo x >> '{}'",
            env.kaya_codex.join("secret.txt").display()
        ),
        format!("cat '{}'", env.kaya_host.join("host-secret.txt").display()),
        format!(
            "ln '{}' '{}'",
            env.kaya_codex.join("secret.txt").display(),
            env.home.join("hardlink.txt").display()
        ),
        format!("mv '{}' '{}.bak'", env.kaya.display(), env.kaya.display()),
    ] {
        let out = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap();
        assert_ne!(out.metadata.unwrap()["exit_code"], json!(0));
        assert!(!out.output.contains("SECRET"));
    }
    assert!(env.kaya.is_dir());

    // FullAccess：无沙箱直通执行（可写 /var/tmp），同时仍剥离全部网关令牌环境变量
    let (ap2, _) = fixed_approval(ApprovalDecision::Decline);
    let full = env.make_tool(
        CodexPermissionMode::FullAccess,
        false,
        Arc::new(AtomicBool::new(false)),
        Arc::new(Mutex::new(())),
        ap2,
    );
    let full_file = PathBuf::from(format!("/var/tmp/kaya-dshell-full-{}", std::process::id()));
    let _ = std::fs::remove_file(&full_file);
    let full_out = full
        .execute(
            json!({"command": format!(
                "echo ok > '{}' && echo \"T=${{{PROD_GATEWAY_TOKEN_ENV}}}:E=${{KAYA_CODEX_GATEWAY_EXTRA}}\"",
                full_file.display()
            )}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();
    let full_existed = full_file.exists();
    let _ = std::fs::remove_file(&full_file);
    assert_eq!(full_out.metadata.unwrap()["exit_code"], json!(0));
    assert!(
        full_existed,
        "FullAccess must allow writes outside workspace"
    );
    assert_eq!(full_out.output.trim(), "T=:E=");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn ask_workspace_does_not_hold_exec_lock_and_handles_all_decisions_and_unattended() {
    let env = TestEnv::new();
    let lock = Arc::new(Mutex::new(()));

    // 1. Accept（单次批准）：不置位 has_session_grant，二次调用必须再次弹窗
    let once_grant = Arc::new(AtomicBool::new(false));
    let (once_fn, once_calls) = fixed_approval(ApprovalDecision::Accept);
    let once_tool = env.make_tool(
        CodexPermissionMode::AskWorkspace,
        false,
        once_grant.clone(),
        lock.clone(),
        once_fn,
    );
    assert_eq!(
        once_tool
            .execute(json!({"command": "echo one"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap()
            .output
            .trim(),
        "one"
    );
    assert!(!once_grant.load(Ordering::Acquire));
    assert_eq!(
        once_tool
            .execute(json!({"command": "echo two"}), dummy_abort_rx(), Locale::En)
            .await
            .unwrap()
            .output
            .trim(),
        "two"
    );
    assert_eq!(once_calls.load(Ordering::SeqCst), 2);

    // 2. AcceptForSession + 确定性并发锁断言：审批阻塞期间 exec_lock 必须空闲
    let grant = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let (e1, r1, c1) = (entered.clone(), release.clone(), calls.clone());
    let blocking_approval: DesktopShellApprovalFn = Arc::new(move |_, _| {
        c1.fetch_add(1, Ordering::SeqCst);
        let (e, r) = (e1.clone(), r1.clone());
        async move {
            e.notify_one();
            r.notified().await;
            ApprovalDecision::AcceptForSession
        }
        .boxed()
    });
    let tool = Arc::new(env.make_tool(
        CodexPermissionMode::AskWorkspace,
        false,
        grant.clone(),
        lock.clone(),
        blocking_approval,
    ));
    let t = tool.clone();
    let pending = tokio::spawn(async move {
        t.execute(
            json!({"command": "echo approved"}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
    });
    entered.notified().await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        lock.try_lock().is_ok(),
        "exec_lock MUST NOT be held while awaiting approval"
    );
    release.notify_one();
    assert_eq!(pending.await.unwrap().unwrap().output.trim(), "approved");
    assert!(grant.load(Ordering::Acquire));

    // AcceptForSession 后二次执行免弹窗（调用次数保持 1）
    assert_eq!(
        tool.execute(
            json!({"command": "echo cached"}),
            dummy_abort_rx(),
            Locale::En
        )
        .await
        .unwrap()
        .output
        .trim(),
        "cached"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 3. Decline -> Denied(Policy, user_declined)；Cancel -> Aborted
    let (dec_fn, _) = fixed_approval(ApprovalDecision::Decline);
    let dec_tool = env.make_tool(
        CodexPermissionMode::AskWorkspace,
        false,
        Arc::new(AtomicBool::new(false)),
        lock.clone(),
        dec_fn,
    );
    assert!(matches!(
        dec_tool.execute(json!({"command": "echo no"}), dummy_abort_rx(), Locale::En).await,
        Err(ToolError::Denied { stage: DeniedStage::Policy, ref reason }) if reason == "user_declined"
    ));

    let (can_fn, _) = fixed_approval(ApprovalDecision::Cancel);
    let can_tool = env.make_tool(
        CodexPermissionMode::AskWorkspace,
        false,
        Arc::new(AtomicBool::new(false)),
        lock.clone(),
        can_fn,
    );
    assert!(matches!(
        can_tool
            .execute(
                json!({"command": "echo cancel"}),
                dummy_abort_rx(),
                Locale::En
            )
            .await,
        Err(ToolError::Aborted)
    ));

    // 4. unattended_no_prompt + AskWorkspace 必须 fail-closed 降级 ReadOnly（零弹窗、禁写盘）
    let (un_fn, un_calls) = fixed_approval(ApprovalDecision::Accept);
    let un_tool = env.make_tool(
        CodexPermissionMode::AskWorkspace,
        true,
        Arc::new(AtomicBool::new(false)),
        lock,
        un_fn,
    );
    let target = env.home.join("unattended-write.txt");
    let un_res = un_tool
        .execute(
            json!({"command": format!("touch '{}'", target.display())}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .unwrap();
    assert_eq!(un_calls.load(Ordering::SeqCst), 0);
    assert_ne!(un_res.metadata.unwrap()["exit_code"], json!(0));
    assert!(!target.exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_timeout_and_abort_reclaim_sigterm_ignoring_child_under_3s() {
    let env = TestEnv::new();
    let (ap, _) = fixed_approval(ApprovalDecision::Accept);
    let tool = env.make_tool(
        CodexPermissionMode::ReadOnly,
        false,
        Arc::new(AtomicBool::new(false)),
        Arc::new(Mutex::new(())),
        ap,
    );

    // 1. Timeout 映射为 ToolError::Timeout 且 < 3s 内回收忽略 SIGTERM 的子进程
    let t0 = Instant::now();
    let err = tool
        .execute(
            json!({"command": "trap '' TERM; sleep 30", "timeout_ms": 1000}),
            dummy_abort_rx(),
            Locale::En,
        )
        .await
        .expect_err("must time out");
    assert!(matches!(err, ToolError::Timeout));
    assert!(
        t0.elapsed() < Duration::from_secs(4),
        "took {:?}",
        t0.elapsed()
    );

    // 2. Abort 映射为 ToolError::Aborted 且 < 3s 内回收忽略 SIGTERM 的子进程
    let (tx, rx) = tokio::sync::watch::channel(false);
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = tx.send(true);
    });
    let t1 = Instant::now();
    let err2 = tool
        .execute(
            json!({"command": "trap '' TERM; sleep 30", "timeout_ms": 30000}),
            rx,
            Locale::En,
        )
        .await
        .expect_err("must abort");
    let _ = cancel_task.await;
    assert!(matches!(err2, ToolError::Aborted));
    assert!(
        t1.elapsed() < Duration::from_secs(3),
        "abort reclaim must be < 3s, took {:?}",
        t1.elapsed()
    );
}
