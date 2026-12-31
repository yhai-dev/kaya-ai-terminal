// crates/kaya-core/src/repo_digest.rs
//
// 任务队列感知底座(2026-10-10,spec 2026-10-09-todo-perception-foundation
// §4.2-①):kaya 自采的 git 只读摘要 —— perceive 回合证据包的第一味。
// kaya 自采、非 LLM 发起:直起 git 子进程,**不经过 run_shell / policy
// gate**;不带 stdin,`--no-optional-locks` 禁 index 写入。已关闭全部
// 已知 repo 可控执行面(2026-10-10 round 6/7 实测):`-c core.pager=cat`
// 禁 pager、`-c core.fsmonitor=false` 禁 fsmonitor 钩子、
// `-c log.showSignature=false` 禁签名验签(repo 的 gpg.program)、属性
// 过滤(filter.<driver>.clean)在 git≥2.40 经 GIT_ATTR_SOURCE=空 tree
// 完全关闭 —— 旧版 git 残留理论面:repo 提交的 .gitattributes 指向的
// filter driver 在 re-hash 时执行(利用前提是本地 .git/config 已被写入
// driver 命令,与恶意仓库本身已能代码执行的前提同阶)。另剥离进程环境
// GIT_DIR / GIT_WORK_TREE / GIT_COMMON_DIR / GIT_INDEX_FILE /
// GIT_OBJECT_DIRECTORY / GIT_ALTERNATE_OBJECT_DIRECTORIES /
// GIT_CONFIG_COUNT / GIT_CONFIG_PARAMETERS / GIT_CONFIG_GLOBAL /
// GIT_CONFIG_SYSTEM / GIT_EXEC_PATH(防重定向与 config 注入)。采集命令:
// rev-parse / symbolic-ref / status / diff / log。
// 输出拼接后截断 4KB(is_char_boundary 回退)再过 output scrub(Strict)
// 注入 prompt。审计只记「采集了哪个 pane、字节数」,不记内容。
// **不给 LLM 的 run_shell 放开 git**(spec §4.2 YAGNI 裁决:git 执行面
// 有 -c alias.x=!cmd / --exec-path / hooks / pager,子命令白名单是独立
// 工作,留 v2;LLM 自助深挖走 terminal_read)。

use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;

use serde::Serialize;
use tokio::io::AsyncReadExt as _;

use crate::llm::scrub::{scrub_text, ScrubLevel};

/// 单条 git 子命令的超时(spawn 失败 / 超时 / 非零退出均由调用方按
/// kind 分流,不阻断回合)。
pub const REPO_DIGEST_TIMEOUT: Duration = Duration::from_secs(5);
/// 单条 git 子进程 stdout 读取硬上限（256 KiB），超限立即终止子进程避免无界占内存。
pub(crate) const MAX_GIT_STDOUT_BYTES: usize = 256 * 1024;
/// 单条 git 子进程 stderr 读取硬上限（64 KiB），用于区分"非 git 仓库"与配置损坏等真实错误。
const MAX_GIT_STDERR_BYTES: usize = 64 * 1024;
/// 拼接总输出的截断上限(is_char_boundary 回退,不切半个 UTF-8)。
pub const REPO_DIGEST_MAX_BYTES: usize = 4 * 1024;

/// wire 形态:`{kind:"ok",branch,digest}` / `{kind:"not_a_repo"}` /
/// `{kind:"unavailable"}` —— 前端 tauri.ts 的 RepoDigestResult 逐字对齐。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepoDigest {
    /// 是 git 工作树:当前分支 + 截断脱敏后的摘要文本。
    Ok { branch: String, digest: String },
    /// cwd 存在但不是 git 工作树(rev-parse 跑通但答复否 / 非零退出)。
    NotARepo,
    /// git 二进制缺失 / 超时 / pane cwd 未知 —— 占位,不阻断回合。
    Unavailable,
}

/// 跑一条 git 只读子命令。None = 二进制缺失 / 超时(spawn 失败与超时
/// 都归 Unavailable);Some 里 status 可能非零(由调用方判 NotARepo)。
/// `kill_on_drop(true)`:超时丢弃 output future 时 tokio 会杀掉子进程,
/// 不留僵尸。output() 并发 drain stdout/stderr,无 pipe buffer 死锁。
async fn run_git(cwd: &str, args: &[&str]) -> Option<std::process::Output> {
    run_git_with_timeout(cwd, args, REPO_DIGEST_TIMEOUT).await
}

/// 以统一安全隔离参数跑一条只读 git 子命令（`repo_digest` 与 `git_project` 共用）。
fn is_git_env_key(key: &std::ffi::OsStr) -> bool {
    let s = key.to_string_lossy();
    s.len() >= 4 && s.as_bytes()[..4].eq_ignore_ascii_case(b"GIT_")
}

fn build_sanitized_git_command(
    cwd: &str,
    args: &[&str],
    inherited_keys: impl IntoIterator<Item = OsString>,
    extra_env_before_strip: &[(&str, &str)],
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd
        // 全局选项(2026-10-10 round 7 M-1):status 的机会性 index refresh
        // 不写 index、不抢 index lock —— 采集是严格只读。注意位置:这是
        // git 全局选项(在 -c/-C 与子命令之前),不是子命令参数。
        .arg("--no-optional-locks")
        .arg("-c")
        .arg("core.pager=cat")
        // 2026-10-10 round 6 review I-1(隐私面,实测验证):.git/config 里
        // repo 配置的 core.fsmonitor 指向的脚本会被 status 等命令执行 ——
        // 属 repo 可控代码执行面,必须显式 -c 覆盖关闭。
        .arg("-c")
        .arg("core.fsmonitor=false")
        // 2026-10-10 round 7 review I-1(隐私面):repo 配置
        // log.showSignature=true 时,log 会对含 gpgsig header 的 commit
        // 验签,repo 配置的 gpg.program 获得执行面 —— 采集不看签名,
        // 显式关闭。
        .arg("-c")
        .arg("log.showSignature=false")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in extra_env_before_strip {
        cmd.env(k, v);
    }
    // 剥离全部继承的 GIT_* 环境变量（大小写不敏感以兼容 Windows），之后仅显式
    // 设置允许项 GIT_ATTR_SOURCE（保留 PATH/HOME 等非 GIT_* 运行环境）。
    for key in inherited_keys {
        if is_git_env_key(&key) {
            cmd.env_remove(&key);
        }
    }
    for (k, _) in extra_env_before_strip {
        if is_git_env_key(std::ffi::OsStr::new(k)) {
            cmd.env_remove(k);
        }
    }
    // 统一将 git 诊断消息锁定为英文 C locale（移除 LC_ALL 防止覆盖 LC_MESSAGES/LANGUAGE，
    // 同时保留 LC_CTYPE 以免干扰非 ASCII 路径处理），便于上层准确区分「非 git 仓库」与配置故障。
    cmd.env_remove("LC_ALL")
        .env("LC_MESSAGES", "C")
        .env("LANGUAGE", "C");
    // 2026-10-10 round 7 review I-2(隐私面,best-effort):repo 提交的
    // .gitattributes 指向的 filter.<driver>.clean 会在 status/diff
    // re-hash 时执行。git≥2.40 经 GIT_ATTR_SOURCE=空 tree 完全关闭。
    cmd.env(
        "GIT_ATTR_SOURCE",
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904", // 空 tree(git 内建)
    );
    crate::process::no_window_tokio(&mut cmd);
    cmd
}

async fn read_pipe_bounded<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> Result<Vec<u8>, ()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await.map_err(|_| ())?;
        if n == 0 {
            return Ok(buf);
        }
        if buf.len().saturating_add(n) > max_bytes {
            return Err(());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

async fn run_sanitized_git_command(
    mut cmd: tokio::process::Command,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> Option<std::process::Output> {
    let mut child = cmd.spawn().ok()?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return None;
    };

    let read_result: Result<Result<std::process::Output, ()>, _> =
        tokio::time::timeout(timeout, async {
            let (stdout_buf, stderr_buf) = tokio::try_join!(
                read_pipe_bounded(stdout, max_stdout_bytes),
                read_pipe_bounded(stderr, MAX_GIT_STDERR_BYTES),
            )?;
            let status = child.wait().await.map_err(|_| ())?;
            Ok(std::process::Output {
                status,
                stdout: stdout_buf,
                stderr: stderr_buf,
            })
        })
        .await;

    match read_result {
        Ok(Ok(out)) => Some(out),
        Ok(Err(())) | Err(_) => {
            // 超出 stdout/stderr 预算、读取失败或超时均立即终止并回收子进程。
            let _ = child.start_kill();
            let _ = child.wait().await;
            None
        }
    }
}

/// 禁 optional locks、pager、fsmonitor、gpg 验签与 attributes filter，剥离全部 GIT_* env，
/// 并按 `max_stdout_bytes` 限制子进程输出大小（超限立即终止）。
pub(crate) async fn run_git_with_timeout_and_limit(
    cwd: &str,
    args: &[&str],
    timeout: Duration,
    max_stdout_bytes: usize,
) -> Option<std::process::Output> {
    let cmd = build_sanitized_git_command(cwd, args, std::env::vars_os().map(|(k, _)| k), &[]);
    run_sanitized_git_command(cmd, timeout, max_stdout_bytes).await
}

/// 禁 optional locks、pager、fsmonitor、gpg 验签与 attributes filter，剥离全部 GIT_* env，
/// 使用默认 256 KiB stdout 预算上限。
pub(crate) async fn run_git_with_timeout(
    cwd: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<std::process::Output> {
    run_git_with_timeout_and_limit(cwd, args, timeout, MAX_GIT_STDOUT_BYTES).await
}

/// char boundary 回退截断(向前退到合法边界,不切半个 UTF-8 字符)。
fn truncate_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

/// 采集入口:rev-parse 探测 → 分支 + status/diff/log 拼接 → 截断 →
/// Strict scrub。任何子命令失败只损失对应段落,不让整份证据缺席。
pub async fn collect_repo_digest(cwd: &str) -> RepoDigest {
    let Some(probe) = run_git(cwd, &["rev-parse", "--is-inside-work-tree"]).await else {
        return RepoDigest::Unavailable;
    };
    if !probe.status.success() || String::from_utf8_lossy(&probe.stdout).trim() != "true" {
        return RepoDigest::NotARepo;
    }
    // 分支:symbolic-ref(正常)失败时回落 detached HEAD 的短 hash。
    let branch = match run_git(cwd, &["symbolic-ref", "--short", "HEAD"]).await {
        Some(o) if o.status.success() => {
            let b = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if b.is_empty() {
                detached_head_label(cwd).await
            } else {
                b
            }
        }
        _ => detached_head_label(cwd).await,
    };
    // status/diff/log 三条彼此无依赖,tokio::join! 并发(2026-10-10
    // review Minor #4:此前顺序 await,最坏三条各吃满 5s 超时 ~15s+,
    // 期间 activeTurn 占位被持有)。各自超时 / 失败语义与串行版一致:
    // 任一失败只损失对应段落。拼接顺序保持固定(不随完成顺序漂移)。
    let specs: [&[&str]; 3] = [
        &["status", "--short"],
        &["diff", "--stat", "HEAD"],
        &["log", "--oneline", "-8"],
    ];
    let (status_out, diff_out, log_out) = tokio::join!(
        run_git(cwd, specs[0]),
        run_git(cwd, specs[1]),
        run_git(cwd, specs[2]),
    );
    let mut sections: Vec<String> = Vec::new();
    for (args, out) in specs.iter().zip([status_out, diff_out, log_out]) {
        if let Some(o) = out {
            if o.status.success() {
                let body = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
                if !body.is_empty() {
                    sections.push(format!("$ git {}\n{}", args.join(" "), body));
                }
            }
        }
    }
    let joined = sections.join("\n\n");
    let truncated = truncate_char_boundary(&joined, REPO_DIGEST_MAX_BYTES);
    // Strict scrub(最后一道):git 输出可能含 token 形态的文件名 / commit
    // 消息。scrub 在截断后跑 —— 绝大多数 secret 形态 scrub 结果只会更短,
    // 但这不是严格不变量(2026-10-10 round 5 Minor #2:短 secret 被更长
    // 的占位符替换时可膨胀),scrub 后再过一次同一上限的 char-boundary
    // 截断,4KB 硬上界闭环。
    let scrubbed = scrub_text(truncated, ScrubLevel::Strict);
    let digest = truncate_char_boundary(&scrubbed.text, REPO_DIGEST_MAX_BYTES).to_string();
    // branch 同样过 Strict scrub(2026-10-10 review Minor #3):分支名是
    // 仓库方可控文本,未来消费方拼 prompt 会绕过 scrub;scrub 后为空串
    // 保留空串即可(占位,不阻断回合)。
    let branch = scrub_text(&branch, ScrubLevel::Strict).text;
    RepoDigest::Ok { branch, digest }
}

/// detached HEAD 标签(短 hash;再失败给常量占位,不阻断)。
async fn detached_head_label(cwd: &str) -> String {
    match run_git(cwd, &["rev-parse", "--short", "HEAD"]).await {
        Some(o) if o.status.success() => {
            let h = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if h.is_empty() {
                "(detached)".to_string()
            } else {
                format!("(detached {h})")
            }
        }
        _ => "(detached)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git must be available on dev/CI machines")
    }

    /// 初始化一个带一次 commit 的仓库,返回 tempdir(持有保活)。
    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]);
        git(dir.path(), &["config", "user.email", "t@t.dev"]);
        git(dir.path(), &["config", "user.name", "t"]);
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        git(dir.path(), &["add", "a.txt"]);
        git(dir.path(), &["commit", "-m", "init commit"]);
        dir
    }

    #[tokio::test]
    async fn not_a_repo_placeholder() {
        let dir = tempfile::tempdir().unwrap(); // 非仓库
        assert_eq!(
            collect_repo_digest(dir.path().to_str().unwrap()).await,
            RepoDigest::NotARepo
        );
    }

    #[tokio::test]
    async fn collects_branch_status_and_log() {
        let dir = init_repo();
        // 未跟踪文件进 status --short;commit 主题进 log。
        std::fs::write(dir.path().join("new.txt"), "x").unwrap();
        let cwd = dir.path().to_str().unwrap().to_string();
        let expected_branch =
            String::from_utf8_lossy(&git(dir.path(), &["symbolic-ref", "--short", "HEAD"]).stdout)
                .trim()
                .to_string();
        let RepoDigest::Ok { branch, digest } = collect_repo_digest(&cwd).await else {
            panic!("expected Ok");
        };
        assert_eq!(branch, expected_branch);
        assert!(digest.contains("git status --short"), "got: {digest}");
        assert!(digest.contains("?? new.txt"), "got: {digest}");
        assert!(digest.contains("init commit"), "got: {digest}");
    }

    #[tokio::test]
    async fn scrub_redacts_secret_in_output() {
        let dir = init_repo();
        // 文件名里埋一个 Bearer 形态的 token,status --short 会列出文件名 ——
        // 进 prompt 前必须被 Strict scrub 抹掉。
        std::fs::write(dir.path().join("Bearer abcdefghijklmnop.txt"), "x").unwrap();
        let cwd = dir.path().to_str().unwrap().to_string();
        let RepoDigest::Ok { digest, .. } = collect_repo_digest(&cwd).await else {
            panic!("expected Ok");
        };
        assert!(!digest.contains("abcdefghijklmnop"), "got: {digest}");
    }

    #[tokio::test]
    async fn scrub_redacts_secret_shaped_branch_name() {
        let dir = init_repo();
        // 分支名是仓库方可控文本(2026-10-10 review Minor #3):埋一个裸
        // AWS access key id 形态(合法 refname),wire 出去前必须被
        // Strict scrub 抹掉。
        git(dir.path(), &["checkout", "-b", "AKIAIOSFODNN7EXAMPLE"]);
        let cwd = dir.path().to_str().unwrap().to_string();
        let RepoDigest::Ok { branch, .. } = collect_repo_digest(&cwd).await else {
            panic!("expected Ok");
        };
        assert!(!branch.contains("AKIAIOSFODNN7EXAMPLE"), "got: {branch}");
    }

    #[tokio::test]
    async fn output_truncated_to_4kb_on_char_boundary() {
        let dir = init_repo();
        // 造大量未跟踪文件让 status --short 超过 4KB。
        for i in 0..600 {
            std::fs::write(
                dir.path().join(format!("file_with_a_long_name_{i:04}.txt")),
                "x",
            )
            .unwrap();
        }
        let cwd = dir.path().to_str().unwrap().to_string();
        let RepoDigest::Ok { digest, .. } = collect_repo_digest(&cwd).await else {
            panic!("expected Ok");
        };
        assert!(
            digest.len() <= REPO_DIGEST_MAX_BYTES,
            "len={}",
            digest.len()
        );
    }

    #[cfg(unix)] // fsmonitor 钩子脚本走 sh;Windows 执行形态不同,保护本身平台无关
    #[tokio::test]
    async fn repo_configured_fsmonitor_is_not_executed() {
        let dir = init_repo();
        // 2026-10-10 round 6 review I-1(隐私面):.git/config 的
        // core.fsmonitor 指向的脚本会被 status 执行 —— 采集必须显式
        // -c core.fsmonitor=false 关闭,否则被采集仓库获得 kaya 进程
        // 权限的代码执行面。标记脚本落地 PWNED 文件即证明被执行。
        let marker = dir.path().join("PWNED");
        let script = dir.path().join("fsmonitor.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        git(
            dir.path(),
            &["config", "core.fsmonitor", script.to_str().unwrap()],
        );
        let cwd = dir.path().to_str().unwrap().to_string();
        let RepoDigest::Ok { .. } = collect_repo_digest(&cwd).await else {
            panic!("expected Ok");
        };
        assert!(!marker.exists(), "core.fsmonitor hook was executed");
    }

    #[cfg(unix)] // 同 fsmonitor 用例:钩子脚本走 sh
    #[tokio::test]
    async fn repo_configured_gpg_program_is_not_executed() {
        let dir = init_repo();
        // 2026-10-10 round 7 review I-1(隐私面):log.showSignature=true
        // 时,log 对含 gpgsig header 的 commit 验签会执行 repo 配置的
        // gpg.program —— 采集必须显式 -c log.showSignature=false 关闭。
        let marker = dir.path().join("PWNED_GPG");
        let script = dir.path().join("gpg.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        git(dir.path(), &["config", "log.showSignature", "true"]);
        git(
            dir.path(),
            &["config", "gpg.program", script.to_str().unwrap()],
        );
        // 伪造带 gpgsig header 的 commit(签名内容任意 —— 验签路径只看
        // header 存在即调 gpg.program)。
        let tree = String::from_utf8_lossy(&git(dir.path(), &["rev-parse", "HEAD^{tree}"]).stdout)
            .trim()
            .to_string();
        let parent = String::from_utf8_lossy(&git(dir.path(), &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();
        let raw = format!(
            "tree {tree}\nparent {parent}\nauthor T <t@t.dev> 0 +0000\ncommitter T <t@t.dev> 0 +0000\ngpgsig fakedsig\n\nforged signed commit\n"
        );
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(raw.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let hash = String::from_utf8_lossy(&out.stdout).trim().to_string();
        git(dir.path(), &["update-ref", "HEAD", &hash]);
        let cwd = dir.path().to_str().unwrap().to_string();
        let RepoDigest::Ok { digest, .. } = collect_repo_digest(&cwd).await else {
            panic!("expected Ok");
        };
        assert!(digest.contains("forged signed commit"), "got: {digest}");
        assert!(
            !marker.exists(),
            "gpg.program was executed by log verification"
        );
    }

    #[cfg(unix)] // 同 fsmonitor 用例:filter 脚本走 sh
    #[tokio::test]
    async fn repo_attributes_filter_clean_is_not_executed() {
        let dir = init_repo();
        // 2026-10-10 round 7 review I-2(隐私面):repo 提交的
        // .gitattributes 指向的 filter.<driver>.clean 会在 status/diff
        // re-hash 时执行。git≥2.40 经 GIT_ATTR_SOURCE=空 tree 完全关闭
        // —— 本用例在该前提成立的环境跑通(git 2.54 实测:无此 env 时
        // 标记落地,有则被阻断);旧版 git 残留理论面见模块头注释。
        let marker = dir.path().join("PWNED_FILTER");
        let script = dir.path().join("clean.sh");
        // clean filter 契约:stdin 进、stdout 出(原样 cat 透传)。
        std::fs::write(
            &script,
            format!("#!/bin/sh\ntouch {}\ncat\n", marker.display()),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(dir.path().join(".gitattributes"), "a.txt filter=pwn\n").unwrap();
        git(dir.path(), &["add", ".gitattributes"]);
        git(dir.path(), &["commit", "-m", "attrs"]);
        git(
            dir.path(),
            &["config", "filter.pwn.clean", script.to_str().unwrap()],
        );
        // stat-dirty → status --short / diff --stat 的 re-hash 触发 clean。
        std::fs::write(dir.path().join("a.txt"), "changed").unwrap();
        let cwd = dir.path().to_str().unwrap().to_string();
        let RepoDigest::Ok { .. } = collect_repo_digest(&cwd).await else {
            panic!("expected Ok");
        };
        assert!(!marker.exists(), "filter.clean was executed during re-hash");
    }

    #[tokio::test]
    async fn scrub_expansion_retruncated_to_4kb() {
        let dir = init_repo();
        // scrub 后可能反弹超限(2026-10-10 round 5 Minor #2):最短 Bearer
        // 形态(20 字符)被 23 字符占位符替换,4KB 输入可膨胀超 4KB ——
        // scrub 后必须再过一次截断。文件名允许空格,status --short 会把
        // 含空格路径列出来(引号包裹,正则在引号内照常命中)。
        for i in 0..400 {
            std::fs::write(dir.path().join(format!("Bearer abcdefgh{i:03}.txt")), "x").unwrap();
        }
        let cwd = dir.path().to_str().unwrap().to_string();
        let RepoDigest::Ok { digest, .. } = collect_repo_digest(&cwd).await else {
            panic!("expected Ok");
        };
        assert!(
            digest.len() <= REPO_DIGEST_MAX_BYTES,
            "len={}",
            digest.len()
        );
        // 确实发生了 scrub(占位符在),证明限长是在 scrub 之后闭环的。
        assert!(digest.contains("[REDACTED:"), "got: {digest}");
    }

    #[tokio::test]
    async fn run_git_terminates_and_returns_none_when_stdout_exceeds_budget() {
        let dir = init_repo();
        for i in 0..80 {
            std::fs::write(
                dir.path().join(format!("oversized_budget_file_{i:03}.txt")),
                "x",
            )
            .unwrap();
        }
        let cwd = dir.path().to_str().unwrap();
        let over =
            run_git_with_timeout_and_limit(cwd, &["status", "--short"], Duration::from_secs(2), 64)
                .await;
        assert!(
            over.is_none(),
            "超出 stdout 字节上限必须终止子进程并返回 None"
        );

        let ok = run_git_with_timeout_and_limit(
            cwd,
            &["status", "--short"],
            Duration::from_secs(2),
            MAX_GIT_STDOUT_BYTES,
        )
        .await;
        assert!(ok.is_some(), "在预算内必须正常返回输出");
    }

    #[tokio::test]
    async fn run_git_strips_arbitrary_git_env_and_only_sets_attr_source() {
        let dir = init_repo();
        let injected_cfg = dir.path().join("injected.gitconfig");
        std::fs::write(&injected_cfg, "[kaya]\n\tinjected = leaked-secret\n").unwrap();
        let cwd = dir.path().to_str().unwrap();

        // 注入非白名单枚举的 GIT_* 变量（如 GIT_CONFIG、GIT_CEILING_DIRECTORIES、GIT_CUSTOM_FOO），
        // 验证清理逻辑剥离全部 GIT_* 且不让 GIT_CONFIG 生效，只保留显式允许的 GIT_ATTR_SOURCE。
        let cmd = build_sanitized_git_command(
            cwd,
            &["config", "--get", "kaya.injected"],
            std::env::vars_os().map(|(k, _)| k),
            &[
                ("GIT_CONFIG", injected_cfg.to_str().unwrap()),
                ("GIT_CEILING_DIRECTORIES", cwd),
                ("GIT_CUSTOM_FOO", "bar"),
            ],
        );
        let out = run_sanitized_git_command(cmd, Duration::from_secs(2), MAX_GIT_STDOUT_BYTES)
            .await
            .expect("git config command should complete");
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "GIT_CONFIG 必须被剥离，不得泄漏注入配置: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(is_git_env_key(std::ffi::OsStr::new("GIT_CUSTOM_FOO")));
        assert!(is_git_env_key(std::ffi::OsStr::new("git_config")));
        assert!(!is_git_env_key(std::ffi::OsStr::new("PATH")));
    }

    #[tokio::test]
    async fn run_git_terminates_and_returns_none_on_timeout() {
        let dir = init_repo();
        let cwd = dir.path().to_str().unwrap();
        let started = std::time::Instant::now();
        let out = run_git_with_timeout_and_limit(
            cwd,
            &["status", "--short"],
            Duration::ZERO,
            MAX_GIT_STDOUT_BYTES,
        )
        .await;
        assert!(out.is_none(), "超时必须终止子进程并返回 None");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "超时分支必须立即终止并回收子进程"
        );
    }
}
