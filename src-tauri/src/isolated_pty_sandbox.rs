//! isolated-test run 模式下桌面 PTY 的 Seatbelt 闸。
//! 单一策略来源:复用 agent_runtime/seatbelt_policy.py(与原生 harness 同源)。
//! 设计 §8.3 修订:策略按「实际网关端口 + fixture 端口 + install roots」
//! 在每次 PTY 创建前重新生成并复验;缓存 key 不含全局布尔。
//!
//! 已实测事实(2026-11-10,父进程侧回归测试锁定):`/usr/bin/sandbox-exec`
//! 启动后即 exec 目标,外部 `ps` 中同一 PID 显示为原 shell —— Agent 的
//! 进程身份检测(root 须为 zsh 且无后代)不受影响。
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use portable_pty::CommandBuilder;

/// sandbox-exec 固定路径(也是双包装判据;用户 shell 绝不会是它)。
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// 缓存 key:run id + 端口对 + install roots(+ 生效 policy 内容 hash 一并入库)。
#[derive(Clone)]
pub(crate) struct SandboxCacheKey {
    digest: u64,
}

impl SandboxCacheKey {
    pub(crate) fn new(run_id: &str, ports: (u16, u16), install_roots: &[PathBuf]) -> Self {
        let mut hasher = DefaultHasher::new();
        run_id.hash(&mut hasher);
        ports.hash(&mut hasher);
        for root in install_roots {
            root.hash(&mut hasher);
        }
        SandboxCacheKey {
            digest: hasher.finish(),
        }
    }
    pub(crate) fn digest(&self) -> u64 {
        self.digest
    }

    fn with_socket(mut self, socket: Option<(&Path, &str)>) -> Self {
        let mut hasher = DefaultHasher::new();
        self.digest.hash(&mut hasher);
        socket.hash(&mut hasher);
        self.digest = hasher.finish();
        self
    }
}

struct SandboxGrant {
    key_digest: u64,
    policy_hash: String, // 复验后读回的 policy.sb 内容 sha256(hex)
    policy_path: PathBuf,
}

/// grant 缓存上限:同一进程可顺序服务多个验收 run,缓存必须有界(review
/// round 1 #3)。超限淘汰**最旧**的其它 key —— grant 只含 digest / 路径
/// hash,无凭据;被淘汰的 run 下次 PTY 创建走未命中重新复验,语义不破。
const MAX_GRANTS: usize = 16;

fn record_grant(grants: &mut Vec<SandboxGrant>, grant: SandboxGrant) {
    grants.retain(|g| g.key_digest != grant.key_digest);
    while grants.len() >= MAX_GRANTS {
        grants.remove(0);
    }
    grants.push(grant);
}

static GRANTS: Mutex<Vec<SandboxGrant>> = Mutex::new(Vec::new());

/// policy 路径必须落在 run root 内:任何缓存/构造出的 policy 路径在返回给
/// 调用方前过这道闸,防路径漂移把沙箱指到 run 之外的文件。
fn validate_policy_path(policy: &Path, run_root: &Path) -> Result<(), String> {
    let canonical_root = run_root
        .canonicalize()
        .unwrap_or_else(|_| run_root.to_path_buf());
    let parent = policy
        .parent()
        .ok_or_else(|| "sandbox_unavailable: policy path has no parent".to_string())?;
    let canonical_parent = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    if canonical_parent != canonical_root {
        return Err("sandbox_unavailable: policy path outside run root".to_string());
    }
    Ok(())
}

/// 每次 PTY 创建前调用。缓存 key(run id+ports+install roots)命中且
/// policy 内容 hash 未变 → 直接返回已验证的 policy 路径;否则重新生成
/// policy.sb 并跑探针。失败返回 sandbox_unavailable,调用方拒绝建 PTY。
pub(crate) fn ensure_pty_sandbox(
    run_root: &Path,
    run_id: &str,
    ports: (u16, u16),
    install_roots: &[PathBuf],
    observer_socket: Option<(&Path, &str)>,
) -> Result<PathBuf, String> {
    let key = SandboxCacheKey::new(run_id, ports, install_roots).with_socket(observer_socket);
    let policy = run_root.join("policy.sb");
    validate_policy_path(&policy, run_root)?;
    let mut grants = GRANTS
        .lock()
        .map_err(|_| "sandbox_unavailable: lock poisoned")?;
    if let Some(grant) = grants.iter().find(|g| g.key_digest == key.digest()) {
        validate_policy_path(&grant.policy_path, run_root)?;
        if policy_snapshot_valid(&grant.policy_path, &grant.policy_hash) {
            return Ok(grant.policy_path.clone());
        }
        // policy 内容变了(端口/安装根之外的因素):视为未命中,重新复验
    }
    // 串行验证共享 policy.sb；每种生效内容使用独立快照，避免并发换策略。
    run_policy_verify(
        run_root,
        ports,
        install_roots,
        observer_socket.map(|(path, _)| path),
    )?;
    let policy_hash = policy_content_hash(&policy)?;
    let stable_policy = run_root.join(format!("policy-{policy_hash}.sb"));
    validate_policy_path(&stable_policy, run_root)?;
    let bytes =
        std::fs::read(&policy).map_err(|_| "sandbox_unavailable: policy unreadable".to_string())?;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let created = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&stable_policy);
    match created {
        Ok(mut file) => file
            .write_all(&bytes)
            .map_err(|_| "sandbox_unavailable: policy snapshot failed".to_string())?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("sandbox_unavailable: policy snapshot failed".into()),
    }
    if !policy_snapshot_valid(&stable_policy, &policy_hash) {
        return Err("sandbox_unavailable: policy snapshot invalid".into());
    }
    record_grant(
        &mut grants,
        SandboxGrant {
            key_digest: key.digest(),
            policy_hash,
            policy_path: stable_policy.clone(),
        },
    );
    Ok(stable_policy)
}

/// 探针失败的原因文本。python CLI 把结构化结果(verified/proven + detail)
/// 打在 **stdout**,stderr 恒空 —— 只回 stderr 会得到一句空错误,现场无从
/// 判断失败原因(2026-11-10 桌面验收真实失败:错误串尾部为空)。stderr 有
/// 内容时优先用它(真实异常信息在那边),否则回 stdout 的结构化 detail。
fn probe_failure_detail(stdout: &str, stderr: &str) -> String {
    let stderr = stderr.trim();
    if !stderr.is_empty() {
        return stderr.chars().take(200).collect();
    }
    stdout.trim().chars().take(400).collect()
}

/// 调共享 Python CLI:重新生成 policy.sb(按当前端口与安装根)并跑探针。
fn run_policy_verify(
    run_root: &Path,
    ports: (u16, u16),
    install_roots: &[PathBuf],
    observer_socket: Option<&Path>,
) -> Result<(), String> {
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/agent_runtime/seatbelt_policy.py");
    let installs = install_roots
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");
    let mut command = std::process::Command::new("/usr/bin/python3");
    command
        .arg(&script)
        .arg("verify")
        .arg("--root")
        .arg(run_root)
        .arg("--installs")
        .arg(&installs)
        .arg("--ports")
        .arg(format!("{},{}", ports.0, ports.1));
    if let Some(socket) = observer_socket {
        command.arg("--observer-socket").arg(socket);
    }
    let output = command
        .output()
        .map_err(|e| format!("sandbox_unavailable: probe spawn: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "sandbox_unavailable: probe failed: {}",
            probe_failure_detail(
                &String::from_utf8_lossy(&output.stdout),
                &String::from_utf8_lossy(&output.stderr),
            )
        ));
    }
    Ok(())
}

fn policy_content_hash(policy: &Path) -> Result<String, String> {
    let bytes = std::fs::read(policy)
        .map_err(|e| format!("sandbox_unavailable: policy unreadable: {e}"))?;
    // 用 workspace 已声明的 sha2 0.10(同 update_check 既有依赖),不新增 crate
    use sha2::Digest;
    let digest = sha2::Sha256::digest(&bytes);
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn policy_snapshot_valid(policy: &Path, expected_hash: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::symlink_metadata(policy) else {
        return false;
    };
    meta.file_type().is_file()
        && meta.uid() == unsafe { libc::geteuid() }
        && meta.mode() & 0o077 == 0
        && policy_content_hash(policy).is_ok_and(|hash| hash == expected_hash)
}

/// flavor 参数化纯函数(项目惯例 `_for(flavor)`):macOS 下 argv 变为
/// `["/usr/bin/sandbox-exec", "-f", policy, "--", 原 argv…]`;其余 flavor
/// 逐字透传(不支持验证的平台 fail-closed 由调用方闸保证,不在此处包装)。
pub(crate) fn wrap_argv_for(
    flavor: kaya_core::llm::policy::OsFlavor,
    argv: &[String],
    policy: &Path,
) -> Vec<String> {
    if !flavor.is_macos() {
        return argv.to_vec();
    }
    let mut wrapped = vec![
        SANDBOX_EXEC.to_string(),
        "-f".to_string(),
        policy.to_string_lossy().into_owned(),
        "--".to_string(),
    ];
    wrapped.extend(argv.iter().cloned());
    wrapped
}

/// 用已验证的 policy **in-place** 包装 shell 命令:只替换 argv,env /
/// cwd / umask / controlling_tty 原样保留(init 脚本参数与 zsh 分支已
/// 写入的 `ZDOTDIR`、后续 configure / 注入的 env 全都落在包装上)。
/// 已包装(argv[0] 已是 sandbox-exec)时 no-op —— 双包装会让 exec 目标
/// 变成 sandbox-exec 自身,破坏 Agent 进程身份检测。
pub(crate) fn wrap_shell_in_sandbox(cmd: &mut CommandBuilder, policy: &Path) {
    let flavor = kaya_core::llm::policy::OsFlavor::current();
    if !flavor.is_macos() {
        return;
    }
    if cmd
        .get_argv()
        .first()
        .map(|arg| arg.as_os_str())
        .is_some_and(|arg| arg == SANDBOX_EXEC)
    {
        return; // 双包装 no-op
    }
    let argv: Vec<String> = cmd
        .get_argv()
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let wrapped = wrap_argv_for(flavor, &argv, policy);
    let argv_mut = cmd.get_argv_mut();
    argv_mut.clear();
    argv_mut.extend(wrapped.into_iter().map(std::ffi::OsString::from));
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn policy_path_outside_run_root_rejected() {
        let run_root = std::path::Path::new("/tmp/kaya-run/root");
        let outside = std::path::Path::new("/etc/policy.sb");
        assert!(validate_policy_path(outside, run_root).is_err());
    }

    #[test]
    fn probe_failure_detail_keeps_structured_stdout_when_stderr_is_empty() {
        // 探针 CLI 把结构化结果打在 **stdout**(stderr 恒空):只回 stderr
        // 会得到一句空错误,现场无从判断失败原因。
        let stdout =
            "{\"proven\": false, \"detail\": {\"exit\": 1, \"output\": \"outside_read\":0\"}}";
        let detail = probe_failure_detail(stdout, "");
        assert!(detail.contains("outside_read"), "{detail}");
    }

    #[test]
    fn probe_failure_detail_prefers_stderr_when_present() {
        let detail = probe_failure_detail("{\"ignored\": true}", "clang boom");
        assert_eq!(detail, "clang boom");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn python_probe_failure_carries_structured_detail() {
        // 端到端:python CLI 失败时结构化 detail 只在 stdout,错误串必须
        // 带上它(空端口 → bad_ports;不触碰文件系统,不需要沙箱)。
        let script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/agent_runtime/seatbelt_policy.py");
        let output = std::process::Command::new("/usr/bin/python3")
            .arg(&script)
            .arg("verify")
            .arg("--root")
            .arg("/nonexistent-kaya-run-root")
            .arg("--installs")
            .arg("")
            .arg("--ports")
            .arg("")
            .output()
            .expect("run seatbelt policy CLI");
        assert!(!output.status.success());
        assert!(
            output.stderr.is_empty(),
            "structured failure must travel on stdout, stderr: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        let detail = probe_failure_detail(
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        );
        assert!(detail.contains("bad_ports"), "{detail}");
    }

    #[test]
    fn policy_path_inside_run_root_accepted() {
        let run_root = std::path::Path::new("/tmp/kaya-run/root");
        let inside = run_root.join("policy.sb");
        assert!(validate_policy_path(&inside, run_root).is_ok());
    }

    #[test]
    fn sandbox_cache_key_changes_with_ports_and_install_roots() {
        // 缓存 key 必须包含端口对与 install roots:任一变化即视为未命中,
        // 不允许全局「已证明」布尔放行(设计 §8.3 修订)。
        let k1 = SandboxCacheKey::new("run-a", (41001, 41002), &[PathBuf::from("/i/node")]);
        let k2 = SandboxCacheKey::new("run-a", (41003, 41002), &[PathBuf::from("/i/node")]);
        let k3 = SandboxCacheKey::new("run-a", (41001, 41002), &[]);
        let k4 = SandboxCacheKey::new("run-b", (41001, 41002), &[PathBuf::from("/i/node")]);
        assert_ne!(k1.digest(), k2.digest());
        assert_ne!(k1.digest(), k3.digest());
        assert_ne!(k1.digest(), k4.digest());
        let k1_again = SandboxCacheKey::new("run-a", (41001, 41002), &[PathBuf::from("/i/node")]);
        assert_eq!(k1.digest(), k1_again.digest());
    }

    #[test]
    fn sandbox_cache_key_tracks_exact_socket_and_epoch() {
        let make = || SandboxCacheKey::new("run", (41001, 41002), &[]);
        let path = Path::new("/private/tmp/test/collector.sock");
        let first = make().with_socket(Some((path, "epoch-a"))).digest();
        assert_ne!(first, make().with_socket(None).digest());
        assert_ne!(first, make().with_socket(Some((path, "epoch-b"))).digest());
        assert_ne!(
            first,
            make()
                .with_socket(Some((Path::new("/private/tmp/other.sock"), "epoch-a")))
                .digest()
        );
        assert_eq!(first, make().with_socket(Some((path, "epoch-a"))).digest());
    }

    #[test]
    fn wrap_command_inserts_sandbox_exec_argv_for_macos_flavor() {
        // flavor 参数化纯函数:OsFlavor::Macos 时 argv 变为
        // ["/usr/bin/sandbox-exec", "-f", policy, "--", 原 shell argv...]
        let argv = wrap_argv_for(
            kaya_core::llm::policy::OsFlavor::Macos,
            &["/bin/zsh".into(), "-l".into()],
            std::path::Path::new("/run/policy.sb"),
        );
        assert_eq!(argv[0], "/usr/bin/sandbox-exec");
        assert_eq!(argv[1], "-f");
        assert_eq!(argv[3], "--");
        assert_eq!(argv[4], "/bin/zsh");
        let passthrough = wrap_argv_for(
            kaya_core::llm::policy::OsFlavor::Windows,
            &["pwsh.exe".into()],
            std::path::Path::new("policy.sb"),
        );
        assert_eq!(passthrough, vec!["pwsh.exe".to_string()]);
    }

    #[test]
    fn grants_cache_is_bounded_and_same_run_survives() {
        // grant 缓存有界(Task 3 review #3):同一进程可顺序服务多个验收
        // run,缓存不得无限增长;同 key 重放保持命中(去重),超限淘汰最旧
        // 的**其它** key(端口/安装根变化仍走未命中重新复验)。
        let mut grants: Vec<SandboxGrant> = Vec::new();
        for index in 0..(MAX_GRANTS + 4) {
            record_grant(
                &mut grants,
                SandboxGrant {
                    key_digest: index as u64,
                    policy_hash: format!("hash-{index}"),
                    policy_path: PathBuf::from(format!("/run/{index}/policy.sb")),
                },
            );
        }
        assert_eq!(grants.len(), MAX_GRANTS, "grant 缓存必须有界");
        // 最旧的 4 条被淘汰,最新的 MAX_GRANTS 条保留。
        assert_eq!(grants.first().unwrap().key_digest, 4);
        assert_eq!(grants.last().unwrap().key_digest, (MAX_GRANTS + 3) as u64);
        // 同 key 重放:去重更新,缓存不增长,命中保留。
        record_grant(
            &mut grants,
            SandboxGrant {
                key_digest: 4,
                policy_hash: "hash-4b".into(),
                policy_path: PathBuf::from("/run/4/policy.sb"),
            },
        );
        assert_eq!(grants.len(), MAX_GRANTS);
        assert!(grants
            .iter()
            .any(|g| g.key_digest == 4 && g.policy_hash == "hash-4b"));
    }

    /// 已实测事实回归(2026-11-10):sandbox-exec 启动后即 exec 目标,
    /// 父进程(外部)视角同一 PID 的 comm/argv 是原 shell 而不是持久
    /// sandbox-exec 父进程——Agent 的进程身份检测(root 须为 zsh 且无后代)
    /// 因此不受影响。必须在父进程侧验证,不能依赖沙箱内 ps(会 EPERM)。
    #[test]
    #[cfg(all(target_os = "macos", feature = "isolated-test"))]
    fn sandbox_exec_replaced_by_target_shell_visible_from_parent() {
        if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
            return; // 非 macOS 开发机跳过(Windows CI 由 flavor 测试覆盖)
        }
        let run = tempfile::tempdir().unwrap();
        let policy = run.path().join("policy.sb");
        std::fs::write(&policy, "(version 1)\n(allow default)\n").unwrap();
        let mut child = std::process::Command::new("/usr/bin/sandbox-exec")
            .arg("-f")
            .arg(&policy)
            .arg("--")
            .arg("/bin/zsh")
            .arg("-f")
            .arg("-c")
            .arg("sleep 3; exit 0")
            .spawn()
            .unwrap();
        let pid = child.id();
        std::thread::sleep(std::time::Duration::from_millis(600));
        // 父进程(沙箱外)视角:同一 PID 的 comm 必须是 zsh,不是 sandbox-exec
        let ps = std::process::Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "comm=,args="])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&ps.stdout);
        assert!(
            text.contains("zsh"),
            "expected zsh as exec'd target, got: {text}"
        );
        assert!(
            !text.trim_start().starts_with("sandbox-exec"),
            "sandbox-exec must exec the target: {text}"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    /// 回归(Task 3 review #1,Critical):包装必须是 **in-place argv 替换**,
    /// 不得重建 CommandBuilder —— 旧实现 `from_argv` 重建会静默丢掉
    /// zsh 分支已写入的 `cmd.env("ZDOTDIR", …)`(per-session .zshrc、
    /// OSC7、历史与 busy/idle 证据全靠它)。这里用真实 PTY spawn 探针:
    /// 沙箱内 shell 必须能看到包装前设置的 ZDOTDIR 与 cwd;连续包装两次
    /// 第二次必须 no-op(不得套娃出 sandbox-exec -- sandbox-exec,那双
    /// 包装会让 exec 目标变成 sandbox-exec 自身,进程身份检测被破坏)。
    #[test]
    #[cfg(all(target_os = "macos", feature = "isolated-test"))]
    fn wrapped_shell_keeps_zdotdir_and_cwd_through_real_spawn() {
        if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
            return; // 非 macOS 开发机跳过
        }
        let run = tempfile::tempdir().unwrap();
        let policy = run.path().join("policy.sb");
        std::fs::write(&policy, "(version 1)\n(allow default)\n").unwrap();
        let zdotdir = run.path().join("zdot");
        std::fs::create_dir_all(&zdotdir).unwrap();
        let cwd = run.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();

        let pty_system = portable_pty::native_pty_system();
        let pair = pty_system
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut cmd = CommandBuilder::new("/bin/zsh");
        cmd.env("ZDOTDIR", &zdotdir);
        cmd.cwd(&cwd);
        cmd.arg("-f");
        cmd.arg("-c");
        cmd.arg("echo \"PROBE_ZDOTDIR=$ZDOTDIR\"; echo \"PROBE_CWD=$PWD\"; exit 0");
        wrap_shell_in_sandbox(&mut cmd, &policy);
        wrap_shell_in_sandbox(&mut cmd, &policy);
        {
            let argv = cmd.get_argv();
            assert_eq!(
                argv.first().and_then(|a| a.to_str()),
                Some("/usr/bin/sandbox-exec")
            );
            let wraps = argv
                .iter()
                .filter(|a| a.as_os_str() == "/usr/bin/sandbox-exec")
                .count();
            assert_eq!(wraps, 1, "double wrap must be a no-op, argv: {argv:?}");
        }
        let child = pair.slave.spawn_command(cmd).expect("spawn wrapped shell");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("clone reader");
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let read_thread = std::thread::spawn(move || {
            use std::io::Read as _;
            let mut buf = Vec::new();
            let mut tmp = [0u8; 512];
            loop {
                match reader.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        let _ = tx.send(buf.clone());
                        if buf.windows(b"PROBE_CWD=".len()).any(|w| w == b"PROBE_CWD=")
                            && buf.iter().rposition(|b| *b == b'\n').is_some_and(|pos| {
                                buf[..=pos]
                                    .windows(b"PROBE_CWD=".len())
                                    .any(|w| w == b"PROBE_CWD=")
                            })
                        {
                            break;
                        }
                    }
                }
            }
        });
        let mut text = String::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
            match rx.recv_timeout(remaining) {
                Ok(chunk) => {
                    text = String::from_utf8_lossy(&chunk).into_owned();
                    if text.lines().any(|line| line.starts_with("PROBE_CWD=")) {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = read_thread;
        drop(child);
        // cwd 经内核解析可能是规范形(/var → /private/var),断言按规范形比较。
        let canonical_cwd = cwd.canonicalize().unwrap_or(cwd.clone());
        assert!(
            text.contains(&format!("PROBE_ZDOTDIR={}", zdotdir.display())),
            "ZDOTDIR must survive sandbox wrapping (in-place argv swap), got: {text:?}"
        );
        assert!(
            text.contains(&format!("PROBE_CWD={}", canonical_cwd.display())),
            "cwd must survive sandbox wrapping (in-place argv swap), got: {text:?}"
        );
    }
}
