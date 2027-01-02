// crates/kaya-core/src/llm/tools/list_dir.rs

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::chat_runtime::codex_ecosystem_config::is_protected_host_control_path;
use crate::llm::locale::Locale;
use crate::llm::policy::{
    sensitive_relative_path_for, OsFlavor, PolicyContext, CREDENTIAL_DIR_RELS,
};
use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::tool_registry::{DeniedStage, Tool, ToolError, ToolResult};

/// `list_dir` 跨端访问策略物理分片：IM/CLI/隔离态锁定 `LegacySandbox`，桌面可信回合启用 `DesktopNative`。
#[derive(Clone)]
pub enum ListDirAccessPolicy {
    LegacySandbox(PolicyContext),
    DesktopNative {
        kaya_root: PathBuf,
        user_home: Option<PathBuf>,
    },
}

/// 携带显式 `ListDirAccessPolicy` 的目录枚举工具（保持旧 `ListDirTool` 结构体零破坏）。
pub struct PolicyListDirTool {
    pub policy: ListDirAccessPolicy,
    pub scrub_level: std::sync::Arc<tokio::sync::Mutex<ScrubLevel>>,
}

/// list_dir tool — list files in a directory.
///
/// Round-14 sandbox: the tool can only list directories inside one of
/// three allowed roots (the union is checked, NOT a single root):
///   1. `PolicyContext.cwd` — the user's shell working directory
///      (typically `~/.kaya` or whatever the user picked
///      as run_shell cwd). This is the directory the LLM is most
///      likely to want to inspect ("what's in the current dir?").
///   2. `PolicyContext.home` — `~`. Lets the LLM list `~/Documents`,
///      `~/Downloads`, `~/Projects`, etc. without escaping into
///      `/private/var/db` or `/etc`.
///   3. `PolicyContext.trusted_root` — `~/.kaya`. The
///      audit / debug / conversations directory; the LLM needs read
///      access here for self-debugging.
///
/// Anything outside this union is denied with a clear "path is
/// outside the allowed roots" message. The check happens AFTER
/// `Path::canonicalize()` so symlinks that resolve OUT of an allowed
/// root are also denied (e.g. `~/public → /etc/foo` resolves to
/// `/etc/foo` after canonicalize and the prefix check rejects it).
///
/// Design rationale (round-14): prior versions (round-7 onwards) let
/// the tool list any directory the process could read. That was
/// fine for the metadata-only promise (filenames, no contents) but
/// enumeration IS information disclosure — knowing the user has
/// `~/.ssh/id_rsa` or `~/Library/Keychains/login.keychain-db` lets
/// the LLM target the right secret for exfiltration via `run_shell`'s
/// `cat`-in-trusted-root sub-stage, or via a follow-up question to
/// the user. (The output now goes through the shared scrubber —
/// 2026-10-08 F2 — so filenames carrying secret shapes are redacted
/// as well.)
///
/// Round-11 note: the old `root` field was removed because it was
/// unused; round-14 re-establishes the sandbox as a real, checked
/// boundary via `PolicyContext` (the same source of truth `run_shell`
/// uses for its trusted-read sub-stage).
///
/// 2026-10-08(F2):输出过共享 scrub —— 文件名本身可能携带 secret
/// 形态(`backup-sk-ant-xxx.txt` 这类备份命名会把 key 带进上下文)。
/// 只遮 secret/PII 形态,普通文件名不受影响;条目整名被 redact 是可
/// 接受的代价(该文件名本身就是泄露面)。
pub struct ListDirTool {
    pub policy_context: PolicyContext,
    /// 共享 scrub level(与 run_shell / terminal_read 同一份 Arc)。
    pub scrub_level: std::sync::Arc<tokio::sync::Mutex<ScrubLevel>>,
}

#[derive(Deserialize)]
struct Args {
    path: String,
}

#[async_trait]
impl Tool for PolicyListDirTool {
    fn name(&self) -> &str {
        "list_dir"
    }
    fn description(&self, locale: Locale) -> Cow<'_, str> {
        match &self.policy {
            ListDirAccessPolicy::LegacySandbox(ctx) => {
                let t = ListDirTool { policy_context: ctx.clone(), scrub_level: self.scrub_level.clone() };
                Cow::Owned(t.description(locale).into_owned())
            }
            ListDirAccessPolicy::DesktopNative { .. } => Cow::Borrowed(
                "List files and subdirectories in any readable absolute local directory. \
                 Read-only (returns entry names only). Kaya host control directories and \
                 credential directories (.ssh, .aws, .gnupg, .kube, Keychains, etc.) remain blocked.",
            ),
        }
    }
    fn parameters_schema(&self, _locale: Locale) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string", "description": "Absolute path to the directory"}}, "required": ["path"]})
    }
    async fn execute(
        &self,
        args: Value,
        abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        let (kaya, home) = match &self.policy {
            ListDirAccessPolicy::LegacySandbox(ctx) => {
                let t = ListDirTool {
                    policy_context: ctx.clone(),
                    scrub_level: self.scrub_level.clone(),
                };
                return t.execute(args, abort_rx, locale).await;
            }
            ListDirAccessPolicy::DesktopNative {
                kaya_root,
                user_home,
            } => (kaya_root.clone(), user_home.clone()),
        };
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        if args.path.is_empty()
            || !Path::new(&args.path).is_absolute()
            || args.path.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(ToolError::InvalidArgs(
                "list_dir: path must be a valid absolute path".into(),
            ));
        }
        let raw = args.path;
        let entries =
            tokio::task::spawn_blocking(move || desktop_read_dir(&raw, &kaya, home.as_deref()))
                .await
                .map_err(|e| ToolError::Execution(format!("list_dir: join error: {e}")))??;
        let scrubbed = scrub_text(&entries.join("\n"), *self.scrub_level.lock().await);
        Ok(ToolResult {
            output: scrubbed.text,
            metadata: Some(
                json!({"count": entries.len(), "hadRedactions": scrubbed.had_redactions}),
            ),
        })
    }
}

fn desktop_read_dir(raw: &str, kaya: &Path, home: Option<&Path>) -> Result<Vec<String>, ToolError> {
    let canonical = Path::new(raw)
        .canonicalize()
        .map_err(|_| ToolError::Execution(format!("list_dir: cannot resolve path '{raw}'")))?;
    let norm = |p: &Path| {
        let r = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        if cfg!(target_os = "macos") {
            PathBuf::from(r.to_string_lossy().to_lowercase())
        } else {
            r
        }
    };
    let is_k =
        |s: &str| s == ".kaya" || (cfg!(target_os = "macos") && s.eq_ignore_ascii_case(".kaya"));
    let derived = kaya
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| is_k(s))
        .and_then(|_| kaya.parent());
    let is_cred = home.or(derived).is_some_and(|h| {
        let (cp, hr) = (norm(&canonical), norm(h));
        CREDENTIAL_DIR_RELS.iter().any(|rel| {
            let dir = hr.join(if cfg!(target_os = "macos") {
                rel.to_lowercase()
            } else {
                (*rel).into()
            });
            cp == dir || cp.starts_with(&dir)
        })
    });
    if is_protected_host_control_path(&canonical, kaya, home) || is_cred {
        return Err(ToolError::Denied {
            stage: DeniedStage::Policy,
            reason: "list_dir: protected Kaya host control or credential directory".into(),
        });
    }
    let read = std::fs::read_dir(&canonical)
        .map_err(|e| ToolError::Execution(format!("list_dir: cannot read '{raw}': {e}")))?;
    Ok(read
        .filter_map(|e| e.ok()?.file_name().to_str().map(String::from))
        .collect())
}

#[async_trait]
impl Tool for ListDirTool {
    fn name(&self) -> &str {
        "list_dir"
    }

    fn description(&self, _locale: Locale) -> Cow<'_, str> {
        Cow::Borrowed(
            "List files in a directory. Returns names separated by newlines. \
             **Read-only**: returns filename + subdir names, never file contents. \
             Pass an absolute path. The sandbox (cwd ∪ home ∪ trusted_root) \
             blocks paths outside it, and credential dirs \
             (`.ssh`, `.aws`, `.gnupg`, `.docker`, `.kube`, \
             `Library/Keychains`, …) are hard-denied — the filenames \
             themselves are sensitive (knowing `id_rsa` exists lets an \
             attacker target it via `cat` in a follow-up tool call). \
             To find a specific file by name, prefer \
             `run_shell(\"find … -name …\")`(mdfind 已于 2026-10-08 移出 \
             白名单 —— Spotlight 按内容全盘检索,是全局内容 oracle).",
        )
    }

    fn parameters_schema(&self, _locale: Locale) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute path to the directory"
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(
        &self,
        args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        _locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;

        // v2.1.10 review R2(L-4):canonicalize / read_dir 是同步 fs 调用,
        // 大目录(node_modules 级)的 read_dir 会在 tokio worker 上阻塞
        // 几十 ms,饿死同 worker 的其它任务(含 LLM 流式)。挪进
        // spawn_blocking(参照 run_shell.rs 的既有模式)。
        let raw_path = args.path.clone();
        let canonical =
            match tokio::task::spawn_blocking(move || Path::new(&raw_path).canonicalize()).await {
                Ok(Ok(p)) => p,
                Ok(Err(_)) => {
                    return Err(ToolError::Execution(format!(
                        "list_dir: cannot resolve path '{}'",
                        args.path
                    )));
                }
                Err(e) => {
                    return Err(ToolError::Execution(format!(
                        "list_dir: canonicalize join error: {e}"
                    )));
                }
            };

        // Round-14 sandbox: the canonicalized path must live inside
        // one of the three allowed roots. We compare on string form
        // (canonicalize returns absolute paths, no symlinks — so a
        // string prefix check is correct, no symlink-escape gap).
        // Self-prefix is included (`root == root`).
        //
        // Important: `canonicalize()` resolves symlinks. On macOS,
        // `$TMPDIR` (and therefore `tempdir()`'s output) lives under
        // `/var/folders/...` which is a symlink to
        // `/private/var/folders/...`. If we compared the
        // user-supplied (non-canonical) root strings against the
        // canonical target string, we'd get a spurious denial. So
        // we canonicalize the roots the same way before the prefix
        // check. If a root doesn't exist (e.g. fresh install where
        // trusted_root hasn't been created yet) we fall back to
        // comparing without canonicalize — the LLM can't reach a
        // non-existent root anyway, so a strict-equals check on the
        // un-canonicalized form is safe.
        if !is_in_allowed_roots(&canonical, &self.policy_context) {
            // Round-17: minimize the path info we leak in the
            // denial message. The audit log, chat UI banner, and
            // the LLM tool-result all see this string verbatim.
            // Echoing the user's `$HOME` and `~/.kaya`
            // paths undoes the round-14 sandbox — knowing `$HOME`
            // lets the LLM target the right secret in subsequent
            // calls (the sandbox's whole point). The exact roots
            // stay available to a developer via the sandbox test
            // (`make_tool_with_sandbox`) or by reading the
            // `PolicyContext` on the tool struct. The user-visible
            // error gets a generic hint instead.
            return Err(ToolError::Execution(format!(
                "list_dir: path '{}' is outside the allowed roots. \
                 Pass an absolute path under the current working \
                 directory or the user's home.",
                canonical.display(),
            )));
        }

        // 2026-10-04 review 修复(M3):凭证目录硬拒。沙盒是
        // cwd ∪ home ∪ trusted_root 的并集 —— home 下一切可列,
        // 包括 `~/.ssh` / `~/.aws` 等凭证目录;此前防护只有工具描述里
        // 一句 prompt 级请求。枚举即信息泄露(知道 `id_rsa` 存在就能
        // 在后续调用里定点),与 round-14 的沙盒理由同源,升级为门禁。
        if is_credential_dir(&canonical, &self.policy_context.home) {
            return Err(ToolError::Execution(format!(
                "list_dir: path '{}' is a credential directory and cannot be listed \
                 (the filenames themselves are sensitive).",
                canonical.display(),
            )));
        }

        // v2.1.10 review R2(L-4):read_dir 同样挪进 blocking 池。
        let canonical_for_read = canonical.clone();
        let restricted_root = self
            .policy_context
            .restrict_sensitive_reads
            .then(|| self.policy_context.trusted_root.clone());
        let read_result = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<String>> {
            // 对实际目标检查，避免通过允许目录下的符号链接枚举 Codex 线程或记忆文件名。
            // 非递归列出根目录本身仍可用，读取敏感子目录内容时拒绝。
            if let Some(root) = restricted_root {
                let root = Path::new(&root).canonicalize()?;
                if let Ok(relative) = canonical_for_read.strip_prefix(root) {
                    let rel = relative
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/");
                    if !rel.is_empty() && sensitive_relative_path_for(rel, OsFlavor::current()) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "restricted Kaya directory",
                        ));
                    }
                }
            }
            Ok(std::fs::read_dir(&canonical_for_read)?
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().map(String::from))
                .collect())
        })
        .await;
        let entries: Vec<String> = match read_result {
            Ok(Ok(entries)) => entries,
            Ok(Err(e)) => {
                return Err(ToolError::Execution(format!(
                    "list_dir: cannot read '{}': {}",
                    args.path, e
                )));
            }
            Err(e) => {
                return Err(ToolError::Execution(format!(
                    "list_dir: read_dir join error: {e}"
                )));
            }
        };

        // 2026-10-08(F2):输出过共享 scrub(文件名可能携带 secret 形态),
        // 与 run_shell / terminal_read 同一档，metadata 带 redaction 计数。
        let level = *self.scrub_level.lock().await;
        let scrubbed = scrub_text(&entries.join("\n"), level);
        Ok(ToolResult {
            output: scrubbed.text,
            metadata: Some(json!({
                "count": entries.len(),
                "hadRedactions": scrubbed.had_redactions,
            })),
        })
    }
}

/// True iff `canonical` lives inside the union of
/// `ctx.cwd ∪ ctx.home ∪ ctx.trusted_root`. Each root is a
/// directory; the canonical path must equal the root or have it as
/// a directory prefix (i.e. `<root>/<something>`, never
/// `<root>-other/...` which is a prefix-collision trap).
///
/// `canonicalize()` resolves symlinks, so we canonicalize each
/// root the same way before the string comparison. This makes the
/// check work on macOS where `$TMPDIR` (`tempdir()` output) lives
/// under `/var/folders/...` which is a symlink to
/// `/private/var/folders/...` — without canonicalize, the prefix
/// check would falsely deny paths inside the sandbox.
fn is_in_allowed_roots(canonical: &Path, ctx: &PolicyContext) -> bool {
    [
        ctx.cwd.as_str(),
        ctx.home.as_str(),
        ctx.trusted_root.as_str(),
    ]
    .iter()
    .any(|root| {
        // Best-effort canonicalize. If the root doesn't exist or
        // we lack permission to read it, fall back to the
        // un-canonicalized form (strict-equality comparison on
        // the un-canonicalized root works fine — a path that
        // matches an un-canonicalized root without it being
        // canonicalized must itself be the same un-canonicalized
        // form, which still passes the sandbox).
        let root_canonical = Path::new(root)
            .canonicalize()
            // Windows 上结尾分隔符是 `\`,两种都要剥(review 2026-08-25 Minor)。
            .unwrap_or_else(|_| Path::new(root.trim_end_matches(['/', '\\'])).to_path_buf());
        // Windows CI 修复(2026-08-25,真 bug):此前用字符串前缀比较
        // `canonical_str.starts_with("{root}/")` —— Windows 的
        // canonicalize 返回 `\\?\C:\...`  verbatim 路径,分隔符是 `\`,
        // 拼 `/` 的前缀永远不匹配,root 下的所有子路径在 Windows 上
        // 被误拒(只剩 root 自身精确相等能过)。Path::starts_with 是
        // 逐组件比较,跨平台正确,且天然免疫 `<root>-other` 前缀碰撞
        // (组件级匹配,`kaya-other` 不等于 `kaya`)。
        canonical == root_canonical || canonical.starts_with(&root_canonical)
    })
}

/// 2026-10-04 review 修复(M3):home 下的凭证目录(或其任意子目录)
/// 一律硬拒 —— 枚举即信息泄露,与 round-14 沙盒理由同源。
/// root canonicalize 口径与 `is_in_allowed_roots` 一致。
///
/// 2026-10-08 安全修复(V7):清单上提到 `policy.rs::CREDENTIAL_DIR_RELS`
/// 作单一真相(policy 层对 METADATA 命令路径参数做同款检查),此处直接
/// 引用(import 见文件头),不再自持副本。
///
/// canonical 是否等于或位于 home 下的任一凭证目录。
fn is_credential_dir(canonical: &Path, home: &str) -> bool {
    let home_root = Path::new(home)
        .canonicalize()
        .unwrap_or_else(|_| Path::new(home.trim_end_matches(['/', '\\'])).to_path_buf());
    CREDENTIAL_DIR_RELS.iter().any(|rel| {
        let dir = home_root.join(rel);
        canonical == dir || canonical.starts_with(&dir)
    })
}

// ─── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::tool_registry::dummy_abort_rx;
    use std::fs;
    use tempfile::tempdir;

    /// Build a tool whose `PolicyContext` lets `tempdir`-based test
    /// paths through the sandbox. The tempdir is used as `cwd`, with
    /// `home` and `trusted_root` pointing at sentinel paths under
    /// it so prefix-collision tests have a clear target.
    fn make_tool_with_sandbox(allowed_dir: &Path) -> ListDirTool {
        let home = allowed_dir.join("home");
        let trusted = allowed_dir.join("trusted");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&trusted).unwrap();
        ListDirTool {
            policy_context: PolicyContext {
                cwd: allowed_dir.to_string_lossy().to_string(),
                home: home.to_string_lossy().to_string(),
                trusted_root: trusted.to_string_lossy().to_string(),
                restrict_sensitive_reads: false,
            },
            scrub_level: std::sync::Arc::new(tokio::sync::Mutex::new(
                crate::llm::scrub::ScrubLevel::Strict,
            )),
        }
    }

    #[tokio::test]
    async fn restricted_listing_keeps_local_codex_workspace_private() {
        let sandbox = tempdir().unwrap();
        let mut tool = make_tool_with_sandbox(sandbox.path());
        tool.policy_context.restrict_sensitive_reads = true;
        let root = sandbox.path().join("trusted");
        for rel in ["codex", "codex/memories", "codex-runtime/chat", "memory"] {
            let dir = root.join(rel);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("private-file"), "").unwrap();
            let result = tool
                .execute(json!({"path": dir}), dummy_abort_rx(), Locale::En)
                .await;
            assert!(matches!(result, Err(ToolError::Execution(_))), "{rel}");
        }
        #[cfg(unix)]
        {
            let link = sandbox.path().join("link");
            std::os::unix::fs::symlink(root.join("codex/memories"), &link).unwrap();
            let result = tool
                .execute(json!({"path": link}), dummy_abort_rx(), Locale::En)
                .await;
            assert!(matches!(result, Err(ToolError::Execution(_))));
        }
        for rel in ["docs", "codex-other"] {
            let dir = root.join(rel);
            fs::create_dir_all(&dir).unwrap();
            assert!(tool
                .execute(json!({"path": dir}), dummy_abort_rx(), Locale::En)
                .await
                .is_ok());
        }
        tool.policy_context.restrict_sensitive_reads = false;
        assert!(tool
            .execute(
                json!({"path": root.join("codex")}),
                dummy_abort_rx(),
                Locale::En
            )
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn lists_files_in_directory() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("alpha"), "").unwrap();
        fs::write(dir.path().join("beta"), "").unwrap();
        let tool = make_tool_with_sandbox(dir.path());
        let r = tool
            .execute(
                json!({ "path": dir.path().to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        let out = r.expect("list_dir should succeed on existing dir");
        let names: Vec<&str> = out.output.lines().collect();
        assert!(names.contains(&"alpha"), "missing alpha in {:?}", names);
        assert!(names.contains(&"beta"), "missing beta in {:?}", names);
        // `make_tool_with_sandbox` creates two subdirectories
        // (`home`, `trusted`) under `dir` for the policy-context
        // sandbox. The exact count assertion is fragile to those
        // helper-created entries; instead lock that BOTH expected
        // files are present AND the count is at least 2 (covers
        // any future helper additions without flake).
        let meta = out.metadata.expect("metadata always set");
        assert!(
            meta["count"].as_u64().unwrap() >= 2,
            "metadata count should be >= 2 (alpha + beta), got {}",
            meta["count"]
        );
    }

    #[tokio::test]
    async fn returns_error_for_nonexistent_path() {
        let dir = tempdir().unwrap();
        let tool = make_tool_with_sandbox(dir.path());
        let missing = dir.path().join("definitely_not_here_xyz");
        let r = tool
            .execute(
                json!({ "path": missing.to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(
            matches!(r, Err(ToolError::Execution(_))),
            "expected Execution error for nonexistent path, got {:?}",
            r
        );
    }

    #[tokio::test]
    async fn lists_empty_directory() {
        // Use a subdirectory of tempdir as the test target so the
        // sandbox-created `home/` and `trusted/` helpers in the
        // parent don't pollute the empty-dir assertion.
        let parent = tempdir().unwrap();
        let empty = parent.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        let tool = make_tool_with_sandbox(parent.path());
        let r = tool
            .execute(
                json!({ "path": empty.to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        let out = r.expect("empty dir should succeed");
        assert!(
            out.output.is_empty(),
            "empty dir should produce empty output, got: {:?}",
            out.output
        );
        assert_eq!(out.metadata.unwrap()["count"], 0);
    }

    #[tokio::test]
    async fn rejects_missing_path_argument() {
        // `make_tool_with_sandbox` requires a path; the args-parse
        // failure is the same regardless of sandbox config.
        let dir = tempdir().unwrap();
        let tool = make_tool_with_sandbox(dir.path());
        let r = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        assert!(matches!(r, Err(ToolError::InvalidArgs(_))));
    }

    #[tokio::test]
    async fn includes_hidden_files() {
        // The tool description says "List files in a directory" — it does
        // not filter hidden files. Lock the behavior: a `.dotfile` shows
        // up in the output. (run_shell `ls` would normally also include
        // them with `-a`; this is the LLM's directory-structure path.)
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(".hidden"), "").unwrap();
        fs::write(dir.path().join("visible"), "").unwrap();
        let tool = make_tool_with_sandbox(dir.path());
        let r = tool
            .execute(
                json!({ "path": dir.path().to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        let out = r.expect("list_dir should succeed");
        assert!(
            out.output.contains(".hidden"),
            "hidden file should be in output, got: {}",
            out.output
        );
        assert!(out.output.contains("visible"));
    }

    /// Round-14 regression: paths OUTSIDE the cwd/home/trusted_root
    /// union must be denied. `tempdir()` creates a path the sandbox
    /// does NOT include; the tool returns `ToolError::Execution` with
    /// a message that mentions the allowed roots. This is the
    /// canonical "list_dir shouldn't enumerate ~/.ssh / /etc /
    /// /private/var/db" test.
    #[tokio::test]
    async fn rejects_path_outside_allowed_roots() {
        let sandbox_root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let tool = make_tool_with_sandbox(sandbox_root.path());
        let r = tool
            .execute(
                json!({ "path": outside.path().to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        match r {
            Err(ToolError::Execution(msg)) => {
                assert!(
                    msg.contains("outside the allowed roots"),
                    "denial message should explain the sandbox; got: {msg}"
                );
            }
            other => panic!("expected Execution error for outside-root path, got {other:?}"),
        }
    }

    /// Round-14 regression: a path under `home` (one of the three
    /// allowed roots) is permitted even when not under `cwd`. Locks
    /// the union semantics — the sandbox accepts ANY of the three
    /// roots, not just the most-specific one.
    #[tokio::test]
    async fn allows_path_under_home_root() {
        let sandbox_root = tempdir().unwrap();
        let home = sandbox_root.path().join("home");
        let doc = home.join("Documents");
        fs::create_dir_all(&doc).unwrap();
        fs::write(doc.join("report.txt"), "").unwrap();
        let tool = make_tool_with_sandbox(sandbox_root.path());
        let r = tool
            .execute(
                json!({ "path": doc.to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("home subtree should be allowed");
        assert!(r.output.contains("report.txt"));
    }

    /// Round-14 regression: prefix collision trap. A sibling
    /// directory whose name has the trusted_root as a prefix but
    /// is NOT under it (e.g. `/tmp/kaya-other` when
    /// trusted_root is `/tmp/kaya`) must be denied. This
    /// is the exact same trap `is_path_in_trusted_root` guards
    /// against for `run_shell`'s trusted-read sub-stage.
    #[tokio::test]
    async fn rejects_prefix_collision() {
        let sandbox_root = tempdir().unwrap();
        // Create a sibling at `<sandbox_root>.other` — same prefix
        // as the sandbox but distinct directory. The
        // `starts_with("<root>/")` form correctly rejects it because
        // the trailing `/` is required (otherwise `<root>-other`
        // would match `<root>`).
        let sibling = sandbox_root.path().with_extension("other");
        fs::create_dir_all(&sibling).unwrap();
        let tool = make_tool_with_sandbox(sandbox_root.path());
        let r = tool
            .execute(
                json!({ "path": sibling.to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(
            matches!(r, Err(ToolError::Execution(_))),
            "prefix-collision sibling should be denied; got {r:?}"
        );
    }

    /// 2026-10-04 review M3:home 下的凭证目录(含子目录)硬拒,
    /// 拒因点名 credential directory;home 本身与非凭证目录不受影响。
    #[tokio::test]
    async fn rejects_credential_dirs() {
        let sandbox_root = tempdir().unwrap();
        let home = sandbox_root.path().join("home");
        for rel in [".ssh", ".aws", ".config/gh", "Library/Keychains"] {
            let dir = home.join(rel);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("secret"), "").unwrap();
            let tool = make_tool_with_sandbox(sandbox_root.path());
            let r = tool
                .execute(
                    json!({ "path": dir.to_str().unwrap() }),
                    dummy_abort_rx(),
                    Locale::ZhCn,
                )
                .await;
            match r {
                Err(ToolError::Execution(msg)) => {
                    assert!(
                        msg.contains("credential directory"),
                        "{rel}: denial should name credential directory; got: {msg}"
                    );
                }
                other => panic!("{rel}: credential dir must be denied, got {other:?}"),
            }
        }
        // 凭证目录的子目录同样拒
        let nested = home.join(".ssh").join("nested");
        fs::create_dir_all(&nested).unwrap();
        let tool = make_tool_with_sandbox(sandbox_root.path());
        let r = tool
            .execute(
                json!({ "path": nested.to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(
            matches!(r, Err(ToolError::Execution(_))),
            "nested credential subdir should be denied; got {r:?}"
        );
        // FP guard:home 本身与非凭证目录不受影响
        fs::write(home.join("notes.txt"), "").unwrap();
        let r = tool
            .execute(
                json!({ "path": home.to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("home root itself must remain listable");
        assert!(r.output.contains("notes.txt"));
        let docs = home.join("Documents");
        fs::create_dir_all(&docs).unwrap();
        let r = tool
            .execute(
                json!({ "path": docs.to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(
            r.is_ok(),
            "non-credential home subdir must remain allowed; got {r:?}"
        );
    }

    /// 2026-10-08(F2):文件名携带 secret 形态时输出过共享 scrub ——
    /// `backup-sk-….txt` 这类备份命名不得把 key 原文带进 LLM 上下文;
    /// 普通文件名不受影响。
    #[tokio::test]
    async fn output_scrubs_secret_shaped_filenames() {
        let dir = tempdir().unwrap();
        let key = "sk-ant-abcdefghijklmnopqrstuvwxyz0123456789abcd";
        fs::write(dir.path().join(format!("backup-{key}.txt")), "").unwrap();
        fs::write(dir.path().join("plain-notes.txt"), "").unwrap();
        let tool = make_tool_with_sandbox(dir.path());
        let r = tool
            .execute(
                json!({ "path": dir.path().to_str().unwrap() }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await
            .expect("list_dir should succeed");
        assert!(
            !r.output.contains(key),
            "secret 形态文件名必须被 redact: {}",
            r.output
        );
        assert!(
            r.output.contains("[REDACTED:"),
            "应落 placeholder: {}",
            r.output
        );
        assert!(
            r.output.contains("plain-notes.txt"),
            "普通文件名不受影响: {}",
            r.output
        );
        assert_eq!(r.metadata.unwrap()["hadRedactions"], json!(true));
    }
}

#[cfg(test)]
#[path = "list_dir_desktop_test.rs"]
mod desktop_tests;
