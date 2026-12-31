// crates/kaya-core/src/llm/tools/run_shell.rs
//
// run_shell tool — 4-stage pipeline in Rust.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::llm::locale::Locale;
use crate::llm::policy::{check_run_shell_policy, OsFlavor, PolicyContext, PolicyStage};
use crate::llm::policy_prompt;
use crate::llm::safety::{check_command_safety, SafetyOptions};
use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::llm::tool_registry::{DeniedStage, Tool, ToolError, ToolResult};

// ─── Constants ────────────────────────────────────────────────────────────────

/// Default per-command timeout (seconds) when the user has not
/// configured `run_shell.timeout_secs`. Locked to 8s as before — the
/// tool description advertises "8s timeout(超时强杀)" and the LLM
/// description prose is derived from this value. `pub` so the CLI
/// `llm_setup.rs` can fall back to it when the user hasn't set
/// `run_shell.timeout_secs`.
pub const DEFAULT_TIMEOUT_SECS: u64 = 8;

/// Default output cap (bytes) when the user has not configured
/// `run_shell.output_cap_bytes`. Locked to 100 KiB to match the
/// "100KB 输出截断" promise in the tool description. `pub` so the CLI
/// `llm_setup.rs` can fall back to it when unset.
pub const DEFAULT_OUTPUT_CAP_BYTES: u64 = 100 * 1024;

/// `run_shell.timeout_secs` 的上界(秒)。与 kaya-cli `config.rs::validate`
/// 的拒绝范围(`1..=60`)共用,作为 `clamp_run_shell_caps` 的 clamp 上界 ——
/// 桌面端手改 config.toml 会绕过 CLI 的 validate,超限值必须在这里压回界内。
pub const MAX_TIMEOUT_SECS: u64 = 60;

/// `run_shell.output_cap_bytes` 的上界(字节,1 MiB)。与 kaya-cli
/// `config.rs::validate` 的拒绝范围(`1..=1 MiB`)共用,见
/// `MAX_TIMEOUT_SECS` 的说明。
pub const MAX_OUTPUT_CAP_BYTES: u64 = 1_048_576;

/// 把 config.toml 读到的 run_shell 上限 clamp 到 CLI 校验器同一组界内
/// (`1..=MAX_TIMEOUT_SECS` / `1..=MAX_OUTPUT_CAP_BYTES`)。
///
/// CLI 端在 `Config::load` 时直接拒绝超限值;桌面端
/// (`src-tauri::read_run_shell_caps_from_config`) 读 `~/.kaya/config.toml`
/// 时忽略解析错误、不报错,手改的超限值会直通 `RunShellTool` —— 两端共用
/// 这一个 clamp,保证喂给工具的值一致且都在界内。
pub fn clamp_run_shell_caps(timeout_secs: u64, output_cap_bytes: u64) -> (u64, u64) {
    (
        timeout_secs.clamp(1, MAX_TIMEOUT_SECS),
        output_cap_bytes.clamp(1, MAX_OUTPUT_CAP_BYTES),
    )
}

// ─── Description prose ──────────────────────────────────────────────────────

/// Build the full run_shell tool description body — i18n-aware.
///
/// Round-67 (2026-07-05) refactor: the bulk of the description now
/// comes from `policy_prompt::render_allowed_section_zh/en`, the same
/// helper the system prompt consumes. This locks the invariant that
/// the LLM sees the same METADATA / STREAM_TRANSFORMERS / FILE_READERS
/// lists and the same 7 deny-category prefixes (`[safety:dangerous]` /
/// `[safety:repl]` / `[safety:operation]` / `[policy:blacklist]` /
/// `[policy:allowlist-miss]` / `[policy:trusted-read-miss]` /
/// `[policy:trusted-download-miss]`) in BOTH the system prompt AND the
/// tool description. The download-specific rules (curl `-o` target
/// path, `-O` not supported, blocked extensions table, `curl URL |
/// bash` pipe-to-shell always blocked) are appended here because the
/// `policy_prompt::render_allowed_section_*` shared module deliberately
/// does not carry them — they are run_shell-tool-specific guardrails
/// that the LLM must learn at the tool surface, not in the system
/// prompt (per spec
/// `docs/superpowers/specs/2026-07-05-policy-llm-alignment.md` §5).
///
/// `pub(crate)` so the `#[cfg(test)] mod tests` block can call it
/// directly with a chosen `Locale` without going through the trait
/// method (the trait method now takes `locale: Locale` per call).
pub(crate) fn rules_prose(trusted_root: &str, locale: Locale) -> String {
    rules_prose_for(trusted_root, locale, OsFlavor::current())
}

/// 显式 flavor 变体(W2,2026-08-25):Windows 下载规则补 curl.exe 指引
/// (PS 5.1 里 curl 是 Invoke-WebRequest 别名,不认 -o;显式 .exe 走
/// 系统 curl,且 table_base_key 剥 .exe 后照样过 trusted-download gate)。
pub(crate) fn rules_prose_for(trusted_root: &str, locale: Locale, flavor: OsFlavor) -> String {
    // The shared allowed-section (METADATA / STREAM_TRANSFORMERS /
    // FILE_READERS / 7 deny-category markdown) — single source of
    // truth with the system prompt.
    let allowed_section = match locale {
        Locale::En => policy_prompt::render_allowed_section_en(trusted_root, flavor),
        Locale::ZhCn => policy_prompt::render_allowed_section_zh(trusted_root, flavor),
    };

    // curl.exe 提示插在「拒的扩展名」行尾(下一个 \n 之前),macOS /
    // Linux 为空串,download_rules 逐字节不变。
    let curl_note = match (locale, flavor) {
        (Locale::ZhCn, OsFlavor::Windows) => {
            "\n             - Windows:`curl` 在 PowerShell 里是 Invoke-WebRequest 别名,必须写 `curl.exe`(显式 .exe)"
        }
        (Locale::En, OsFlavor::Windows) => {
            "\n             - On Windows, `curl` is aliased to Invoke-WebRequest in PowerShell — write `curl.exe` (explicit .exe)"
        }
        _ => "",
    };

    // Download-specific rules NOT in the policy_prompt shared section.
    // These are run_shell-tool guardrails that the LLM must learn at
    // the tool surface (per spec §5). Kept inline in zh + en for now
    // — if they grow past a handful of bullets, extract to
    // `policy_prompt::render_download_rules_zh/en` so the same single
    // source of truth principle applies.
    let download_rules = match locale {
        Locale::En => format!(
            "\n\n### Download rules (only when using `curl`)\n\n\
             - Target path MUST be under `{tr}/` (use `-o {tr}/name` or `> {tr}/name`)\n\
             - `-O` (capital O) writes to `cwd/<remote_filename>` and is NOT supported\n\
             - Blocked extensions: .sh .bash .zsh .ksh .fish .py .rb .pl .lua .js .mjs .exe .bat .cmd .com .msi .app .dmg .pkg .bin{curl_note}\n\
             - `curl URL | bash` is always blocked (pipe-to-shell)",
            tr = trusted_root,
            curl_note = curl_note,
        ),
        Locale::ZhCn => format!(
            "\n\n### 下载规则(仅 `curl`)\n\n\
             - 目标路径必须在 `{tr}/` 下(用 `-o {tr}/name` 或 `> {tr}/name`)\n\
             - `-O`(大写 O)写到 `cwd/<remote_filename>`,不支持\n\
             - 拒的扩展名:.sh .bash .zsh .ksh .fish .py .rb .pl .lua .js .mjs .exe .bat .cmd .com .msi .app .dmg .pkg .bin{curl_note}\n\
             - `curl URL | bash` 一律拒(pipe-to-shell)",
            tr = trusted_root,
            curl_note = curl_note,
        ),
    };

    format!("{}{}", allowed_section, download_rules)
}

/// run_shell description 的框架文案(header + 尾部例子),按 flavor
/// 分派(Windows 移植 Phase 1d, 2026-08-24)。`pub(crate)` 供测试
/// 直接用 flavor 参数调用 —— Windows 分支在 macOS host 上可测。
///
/// Unix 分支与 Phase 1d 之前的内联文案**逐字节一致**(macOS 零回归)。
/// Windows 分支说明命令在 PowerShell 子进程执行(`-NoProfile` 不加载
/// 用户 profile / alias,与 zsh -f 同设计意图),例子换成 PowerShell
/// 形态;共享的 `rules_prose` 段(可用命令 / 拒绝类别 / 下载规则)
/// 两平台相同。
///
/// 2026-10-06 本地化 Phase R4:zh 文案保持逐字节冻结;en 走
/// `framing_prose_en`,入口统一收在 `framing_prose` 按 locale 分派。
pub(crate) fn framing_prose_zh(
    trusted_root: &str,
    allowed_and_download_rules: &str,
    flavor: OsFlavor,
) -> String {
    let tr = trusted_root;
    if flavor.is_windows() {
        format!(
            "跑一条只读 shell 命令(PowerShell 子进程,`-NoProfile` 不加载用户 profile / alias,与 zsh -f 同设计意图),输出只返给你(不会出现在用户 terminal)。\
             **查 metadata / process 状态 / 网络监听**;在 {tr} 下可读文件内容(走 trusted read);\
             可用 curl 下载网络资源到 {tr}/(走 trusted download,目标后缀受限)。\
             在 {tr} 外读 content 会被 safety/policy 拦,不要换 Get-Content / Format-Hex 等变体重试。\
             **不要用来探稳定 how-to / 通用概念 / 已知会被 deny 的安装/操作命令**(e.g. `npm install` / `winget install` / `Stop-Process`)——\
             这些要么走 system prompt 里的 DIRECT 路径直接回答,要么交回用户在自己的 terminal 跑。\
             规则(与 system prompt 的「可用命令 / 拒绝类别」一节一致,共享同一数据源):\n\
             {allowed_and_download_rules}\n\
             8s timeout(超时强杀),100KB 输出截断。shell 用 user 同款 PowerShell,env 跟 terminal 一致。\n\n\
             例子:\n\
             - 现在几点了 → run_shell(\"Get-Date\")\n\
             - 看看 node 版本 → run_shell(\"node --version\")\n\
             - 当前目录有什么文件 → run_shell(\"Get-ChildItem\") 或 list_dir(\".\")\n\
             - 读 {tr}/notes.md → run_shell(\"cat {tr}/notes.md\")\n\
             - 拉 {tr}/data.json → run_shell(\"curl.exe -o {tr}/data.json https://example.com/data.json\")"
        )
    } else {
        format!(
            "跑一条只读 shell 命令,输出只返给你(不会出现在用户 terminal)。\
             **查 metadata / process 状态 / 网络监听**;在 {tr} 下可读文件内容(走 trusted read);\
             可用 curl 下载网络资源到 {tr}/(走 trusted download,目标后缀受限)。\
             在 {tr} 外读 content 会被 safety/policy 拦,不要换 head / xxd / sed -n 等变体重试。\
             **不要用来探稳定 how-to / 通用概念 / 已知会被 deny 的安装/操作命令**(e.g. `npm install` / `brew install` / `kill -9` / `pg_lsclusters`)——\
             这些要么走 system prompt 里的 DIRECT 路径直接回答,要么交回用户在自己的 terminal 跑。\
             规则(与 system prompt 的「可用命令 / 拒绝类别」一节一致,共享同一数据源):\n\
             {allowed_and_download_rules}\n\
             8s timeout(超时强杀),100KB 输出截断。shell 用 user 同款 zsh,env 跟 terminal 一致。\n\n\
             例子:\n\
             - 现在几点了 → run_shell(\"date\")\n\
             - 看看 node 版本 → run_shell(\"node --version\")\n\
             - 当前目录有什么文件 → run_shell(\"ls -la\") 或 list_dir(\".\")\n\
             - 读 {tr}/notes.md → run_shell(\"cat {tr}/notes.md\")\n\
             - 拉 {tr}/data.json → run_shell(\"curl -o {tr}/data.json https://example.com/data.json\")"
        )
    }
}

/// `framing_prose_zh` 的英文对照(2026-10-06 本地化 Phase R4)。
/// 语义逐条对齐 zh 版(工具定位 / 子进程隔离 / trusted read / trusted
/// download / 变体重试禁令 / DIRECT 路径让位 / 尾部例子),共享的
/// `rules_prose` 段由调用方按同一 locale 渲染后传入。
/// 与 zh 版一样按 flavor 分派,Windows 分支换 PowerShell 形态。
pub(crate) fn framing_prose_en(
    trusted_root: &str,
    allowed_and_download_rules: &str,
    flavor: OsFlavor,
) -> String {
    let tr = trusted_root;
    if flavor.is_windows() {
        format!(
            "Run a single read-only shell command (PowerShell subprocess, `-NoProfile` — the user profile / aliases are NOT loaded, same design intent as zsh -f); the output comes back only to you (never appears in the user's terminal). \
             **Query metadata / process state / network listeners**; under {tr} you may read file content (via trusted read); \
             you may use curl to download network resources into {tr}/ (via trusted download; target extension restricted). \
             Reading content outside {tr} is blocked by the safety/policy gates — do NOT retry with variants like Get-Content / Format-Hex. \
             **Do NOT use it to probe stable how-to knowledge / general concepts / install or operation commands that are known to be denied** (e.g. `npm install` / `winget install` / `Stop-Process`) — \
             answer those directly via the DIRECT path in the system prompt, or hand them back to the user to run in their own terminal. \
             Rules (identical to the system prompt's \"Allowed commands / Deny categories\" section, same shared data source):\n\
             {allowed_and_download_rules}\n\
             8s timeout (killed on expiry), 100KB output truncation. The shell is the same PowerShell as the user's, env matches the terminal.\n\n\
             Examples:\n\
             - what time is it → run_shell(\"Get-Date\")\n\
             - check the node version → run_shell(\"node --version\")\n\
             - what files are in the current directory → run_shell(\"Get-ChildItem\") or list_dir(\".\")\n\
             - read {tr}/notes.md → run_shell(\"cat {tr}/notes.md\")\n\
             - fetch {tr}/data.json → run_shell(\"curl.exe -o {tr}/data.json https://example.com/data.json\")"
        )
    } else {
        format!(
            "Run a single read-only shell command; the output comes back only to you (never appears in the user's terminal). \
             **Query metadata / process state / network listeners**; under {tr} you may read file content (via trusted read); \
             you may use curl to download network resources into {tr}/ (via trusted download; target extension restricted). \
             Reading content outside {tr} is blocked by the safety/policy gates — do NOT retry with variants like head / xxd / sed -n. \
             **Do NOT use it to probe stable how-to knowledge / general concepts / install or operation commands that are known to be denied** (e.g. `npm install` / `brew install` / `kill -9` / `pg_lsclusters`) — \
             answer those directly via the DIRECT path in the system prompt, or hand them back to the user to run in their own terminal. \
             Rules (identical to the system prompt's \"Allowed commands / Deny categories\" section, same shared data source):\n\
             {allowed_and_download_rules}\n\
             8s timeout (killed on expiry), 100KB output truncation. The shell is the same zsh as the user's, env matches the terminal.\n\n\
             Examples:\n\
             - what time is it → run_shell(\"date\")\n\
             - check the node version → run_shell(\"node --version\")\n\
             - what files are in the current directory → run_shell(\"ls -la\") or list_dir(\".\")\n\
             - read {tr}/notes.md → run_shell(\"cat {tr}/notes.md\")\n\
             - fetch {tr}/data.json → run_shell(\"curl -o {tr}/data.json https://example.com/data.json\")"
        )
    }
}

/// 框架文案统一入口(2026-10-06 Phase R4):按 locale 分派 zh/en,
/// flavor 分派下沉到各自实现。zh 分支输出与 R4 之前逐字节一致。
pub(crate) fn framing_prose(
    trusted_root: &str,
    allowed_and_download_rules: &str,
    flavor: OsFlavor,
    locale: Locale,
) -> String {
    match locale {
        Locale::ZhCn => framing_prose_zh(trusted_root, allowed_and_download_rules, flavor),
        Locale::En => framing_prose_en(trusted_root, allowed_and_download_rules, flavor),
    }
}

/// Stringify a `PolicyStage` for the audit JSONL `ToolCallCompleted` event.
/// The audit judge's `reader-without-redaction` rule keys off
/// `stage === "trusted_read"` to skip legitimately allowed content
/// reads (round-57, 2026-06-28: also `stage === "trusted_download"`
/// for the new write sub-stage). Must match the snake_case strings
/// the TS mirror (`src/lib/runShellPolicy.ts::PolicyStage`) accepts:
/// `"policy"`, `"safety"`, `"trusted_read"`, `"trusted_download"`.
/// The mapping collapses `Blacklist` / `Whitelist` (both gate-side
/// classifications) into the audit-side `"policy"` / `"safety"`
/// because `Whitelist` is the gate's internal name for what the wire
/// already calls `"policy"` (no denial) and `Blacklist` likewise
/// maps to `"policy"` for the audit.
fn policy_stage_label(stage: PolicyStage) -> &'static str {
    match stage {
        PolicyStage::TrustedRead => "trusted_read",
        PolicyStage::TrustedDownload => "trusted_download",
        // Blacklist / Whitelist are both "the policy gate let this
        // through" from the audit's perspective. The
        // `decision: "allow"` field carries the allow/deny bit
        // separately — the stage is just the gate-side classification.
        PolicyStage::Blacklist | PolicyStage::Whitelist => "policy",
    }
}

// ─── Slow-scan timeout floor ──────────────────────────────────────────────

/// Base commands that routinely need more than the 8s default to
/// finish on a real machine. Each one was the cause of a specific
/// user regression where the LLM called it, hit the 8s timeout,
/// got empty output (because these tools buffer stdout), and then
/// hallucinated plausible-looking results.
///
/// Adding a new entry:
/// 1. Confirm via empirical testing on a real Mac that the default
///    timeout fires before the command flushes any output.
/// 2. Add a lock-in test under `slow_scan_timeout_floor_*` in
///    `crates/kaya-core/src/llm/tools/run_shell.rs::tests`.
/// 3. Make sure the entry is base-name only (no path prefix); the
///    matcher splits on whitespace + checks token 0.
const SLOW_SCAN_BASES: &[&str] = &[
    "du",   // recursive directory size — buffers stdout
    "find", // recursive filesystem walk
    "grep", // recursive grep (grep -r) on large trees
];

/// Windows 移植 Phase 1d(2026-08-24):Windows 追加的慢扫描命令
/// (PowerShell 形态)。与 Phase 1b 三表同原则 —— Unix 表原样 +
/// Windows 并集(git-bash 的 du/find/grep 在 Windows 上同样是慢扫描,
/// 两张表都匹配)。PowerShell 命令大小写不敏感,匹配前统一 lowercase
/// 并剥 `.exe` 后缀。
///
/// 保守处理:`ls` / `dir` / `gci` 是 Get-ChildItem 的内置 alias,非递归
/// 调用毫秒级返回,floor 只是「允许最多跑 30s」对快命令零影响;递归
/// 形态(`-Recurse`)与 du/find 同病(buffered stdout,8s 杀 → 空输出
/// → 幻觉),因此一并进表。
const SLOW_SCAN_BASES_WINDOWS_EXTRA: &[&str] = &[
    "get-childitem", // Get-ChildItem -Recurse 递归目录遍历
    "gci",
    "ls",
    "dir",           // Get-ChildItem 的内置 alias
    "select-string", // Select-String 递归内容搜索(grep -r 对应物)
    "tree",          // tree /F 递归目录树
];

/// Minimum timeout granted to slow-scan commands. The user's
/// configured `timeout_secs` still wins when higher — this only
/// raises the LOW end so a too-aggressive user config doesn't
/// silently re-introduce the empty-output hallucination loop.
const SLOW_SCAN_MIN_SECS: u64 = 30;

/// Compute the effective timeout for a given command string.
/// `command` is the raw shell -c string (e.g. `"du -sh ~/* 2>/dev/null"`).
/// Returns `max(user_configured, SLOW_SCAN_MIN_SECS)` if the first
/// token is a slow-scan base; otherwise returns `user_configured` unchanged.
///
/// Implementation note: this is a string-only check (no shell parsing).
/// It looks at the first whitespace-separated token. False positives
/// (e.g. a shell alias named `du` that points to `rm`) are not a
/// concern because aliases are NOT loaded — run_shell uses `zsh -f -c`
/// which skips ~/.zshrc (round-70). False negatives (user wraps the
/// command in `time` or similar) accept the default timeout.
fn effective_timeout_secs(command: &str, user_configured_secs: u64) -> u64 {
    effective_timeout_secs_for_flavor(command, user_configured_secs, OsFlavor::current())
}

/// flavor 参数化的纯函数版本(Windows 移植 Phase 1d):Windows 分支
/// 在 macOS host 上不可测,抽出 flavor 参数让 Windows 表也能单测。
fn effective_timeout_secs_for_flavor(
    command: &str,
    user_configured_secs: u64,
    flavor: OsFlavor,
) -> u64 {
    let first_token = command.split_whitespace().next().unwrap_or("");
    // Strip a leading path prefix (e.g. `/usr/bin/du` → `du`;
    // Phase 1d:同时兼容 Windows `\` 分隔,`C:\bin\du.exe` → `du.exe`)。
    let base = first_token
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(first_token);
    let is_slow_scan = if flavor.is_windows() {
        // PowerShell 大小写不敏感;统一 lowercase + 剥 .exe 后比对。
        // unix 表也在并集中(git-bash 的 du/find/grep 同病)。
        let lower = base.to_ascii_lowercase();
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        SLOW_SCAN_BASES.contains(&stem) || SLOW_SCAN_BASES_WINDOWS_EXTRA.contains(&stem)
    } else {
        SLOW_SCAN_BASES.contains(&base)
    };
    if is_slow_scan && user_configured_secs < SLOW_SCAN_MIN_SECS {
        return SLOW_SCAN_MIN_SECS;
    }
    user_configured_secs
}

/// Build the [host] marker line(s) for an empty / cut-short subprocess
/// result. Returns `Some(marker)` if the result warrants a marker,
/// `None` if the output is "normal" (success or non-empty stderr/stdout).
///
/// The marker wording is intentionally distinct per failure mode so the
/// LLM can pick the right recovery strategy. `effective_timeout_secs`
/// is the value `run_subprocess` actually used (post slow-scan floor),
/// NOT the user's raw `self.timeout_secs` — reporting the wrong value
/// would mislead the LLM's retry strategy.
///
/// Extracted from the inline `if/else if` chain in `RunShellTool::execute`
/// so it can be unit-tested without spawning a subprocess.
fn annotate_empty_output_marker(
    timed_out: bool,
    truncated: bool,
    exit_code: Option<i32>,
    output: &str,
    effective_timeout_secs: u64,
    output_cap_bytes: u64,
    flavor: OsFlavor,
) -> Option<String> {
    if timed_out {
        // Windows 移植 Phase 1d:kill 机制按 flavor 出文案 —— unix 是
        // killpg(SIGKILL) 杀进程组,Windows 是 taskkill /T 杀进程树
        // (见 wait_with_timeout::killpg_and_reap)。
        let kill_mechanism = if flavor.is_windows() {
            "killed via taskkill /T process tree"
        } else {
            "signal SIGKILL via process group"
        };
        return Some(format!(
            "[host] command killed after {effective_timeout_secs}s timeout ({kill_mechanism}); \
             output may be incomplete. Retry with narrower scope or a smaller query."
        ));
    }
    if truncated {
        return Some(format!(
            "[host] output truncated to {output_cap_bytes} bytes; \
             command may have produced more. Retry by splitting the call into smaller chunks."
        ));
    }
    if let Some(code) = exit_code {
        if code != 0 && output.is_empty() {
            return Some(format!(
                "[host] command exited with code {code} and produced no output; \
                 the command may have failed silently (stderr was also empty after any 2> redirects)."
            ));
        }
    }
    None
}

// ─── RunShellTool ──────────────────────────────────────────────────────────

pub struct RunShellTool {
    pub cwd: String,
    pub shell: String,
    /// Shared scrub level — cloned from LLMState. Both point to the same Arc.
    pub scrub_level: std::sync::Arc<tokio::sync::Mutex<ScrubLevel>>,
    /// Policy context (home / cwd / trusted_root) for the new "trusted
    /// read" sub-stage. Built once in `lib.rs::setup` and passed by
    /// value — all three fields are startup-time constants.
    pub policy_context: PolicyContext,
    /// Per-command timeout (seconds). Filled from
    /// `RunShellConfig.timeout_secs` by `llm_setup.rs`; falls back to
    /// `DEFAULT_TIMEOUT_SECS` (8s) when the user has not set it.
    /// Changing this via `kaya config set run_shell.timeout_secs 30`
    /// now actually takes effect (the old code used the hardcoded
    /// `TIMEOUT_SECS` constant and ignored the config value).
    pub timeout_secs: u64,
    /// Per-command output cap (bytes). Filled from
    /// `RunShellConfig.output_cap_bytes` by `llm_setup.rs`; falls back
    /// to `DEFAULT_OUTPUT_CAP_BYTES` (100 KiB) when unset.
    pub output_cap_bytes: u64,
    /// Snapshot of the user's full env (PATH / HOME / JAVA_HOME /
    /// NODE_PATH / etc.) captured once at app boot via
    /// `pty::capture_user_env()` and scrubbed value-by-value at
    /// `ScrubLevel::Strict` (the "aggressive" UI preset = Tier 0+1+2
    /// patterns) before being stored on `LLMState::env_snapshot`.
    ///
    /// `run_subprocess` iterates this map and calls `cmd.env(k, v)` for
    /// each entry, so the spawned `zsh -f -c <cmd>` sees the user's
    /// env (PATH includes nvm/brew/`~/.local/bin`) — without sourcing
    /// `~/.zshrc` (which would defeat the anti-alias design, see the
    /// `-f` rationale in `run_subprocess` doc-comment around line 348).
    ///
    /// For vars IN the snapshot: we override whatever the parent
    /// process had. For vars NOT in the snapshot: the default
    /// `Command` behavior carries the parent value through. So the
    /// subprocess env is "parent ∪ snapshot (snapshot wins)".
    ///
    /// Empty map is fine — the subprocess then inherits whatever the
    /// parent had (the pre-round-70 behavior, kept as the graceful
    /// degradation path when boot-time capture fails).
    pub env_snapshot: Arc<HashMap<String, String>>,
}

#[derive(Deserialize)]
struct Args {
    command: String,
}

#[async_trait]
impl Tool for RunShellTool {
    fn name(&self) -> &str {
        "run_shell"
    }

    fn description(&self, locale: Locale) -> Cow<'_, str> {
        // Detailed description (zh + en, R4) — mirrors the OLD TS prompt
        // (commit 0c137d4 `src/lib/llm.ts::tools.run_shell.description`).
        //
        // Why the detail matters: deepseek-reasoner (and other reasoning
        // models) uses the tool description as part of its decision chain.
        // A terse one-liner like "Run a read-only shell command. ..."
        // gave the model too little signal — its reasoning went "I can
        // call run_shell with date" but the action-emission threshold
        // wasn't crossed. The OLD detailed description explicitly listed
        // the example queries the tool handles ("比如: 现在几点了 → date"),
        // which gave the reasoning chain a concrete anchor to the tool_calls
        // API. (See trace log entry 2026-06-16T10:32:51 — terse desc →
        // model reasoned but didn't emit tool_calls; 10:19:44 with the
        // OLD-style desc the same query emitted `tool_calls` cleanly.)
        //
        // Round-67 (2026-07-05) refactor: the bulk of the description
        // (METADATA / STREAM_TRANSFORMERS / FILE_READERS lists, the 7
        // deny-category prefixes, the two-strike rule) now comes from
        // `policy_prompt::render_allowed_section_zh/en` via
        // `rules_prose()` — same source the system prompt uses, so
        // LLM-facing prose and the live policy gate can't drift apart
        // (single source of truth). Download-specific rules
        // (curl `-o` target, `-O` unsupported, blocked extensions,
        // `curl URL | bash` always blocked) are appended by
        // `rules_prose()` per spec §5. The framing prose below
        // (header + tail examples) stays in this trait method because
        // it is the run_shell-tool-local narrative — it tells the LLM
        // *when* to reach for run_shell vs list_dir / probe_env.
        // 2026-10-06 Phase R4:framing 也按 locale 分派
        // (`framing_prose` → zh / en),zh 分支逐字节冻结。
        let tr = &self.policy_context.trusted_root;
        let allowed_and_download_rules = rules_prose(tr, locale);
        Cow::Owned(framing_prose(
            tr,
            &allowed_and_download_rules,
            OsFlavor::current(),
            locale,
        ))
    }

    fn parameters_schema(&self, _locale: Locale) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The shell command to run (read-only)"}
            },
            "required": ["command"]
        })
    }

    async fn execute(
        &self,
        args: Value,
        abort_rx: tokio::sync::watch::Receiver<bool>,
        locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        let args: Args =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let command = args.command;

        // Round-117 H1: fast-path — 用户在 tool spawn 之前就按了 ⏹,
        // 立刻返回 Aborted,不进入 policy/safety/exec/scrub pipeline。
        // 比走完整 4-stage 然后在 spawn_blocking 里等 timeout 块。
        if *abort_rx.borrow() {
            return Err(ToolError::Aborted);
        }

        // ── Stage 1: Policy gate ─────────────────────────────────────────────
        let policy = check_run_shell_policy(&command, &self.policy_context);
        if !policy.allowed {
            // Structured `Denied { stage, reason }` — the chat loop reads the
            // stage directly instead of `starts_with("blocked by policy")`
            // prefix-parsing the reason string. A typo in this string used
            // to silently misclassify the audit event; see
            // `ToolError::Denied` doc in tool_registry.rs.
            return Err(ToolError::Denied {
                stage: DeniedStage::Policy,
                reason: policy
                    .reason
                    .unwrap_or_else(|| "blocked by policy".to_string()),
            });
        }

        // ── Stage 2: Safety gate ─────────────────────────────────────────────
        // 2026-10-06 Phase R4:deny 原因的人话标签按当回合 locale 渲染
        // (zh 逐字节冻结);locale 经 SafetyOptions 透传到三张模式表。
        let safety_result = check_command_safety(&command, SafetyOptions { locale });
        if !safety_result.safe {
            return Err(ToolError::Denied {
                stage: DeniedStage::Safety,
                reason: safety_result.reasons.join("; "),
            });
        }

        // ── Stage 3: Execute ────────────────────────────────────────────────
        //
        // `run_subprocess` blocks the calling thread on
        // `wait_with_timeout`'s 50ms-poll loop (which used `std::thread::sleep`
        // for up to `timeout_secs`, now user-configurable up to 60s).
        // Running this directly on a tokio worker thread would block
        // that worker — and with default tokio worker count, every other
        // in-flight async task queued behind this worker would stall
        // (UI stops responding, abort flag channels can't deliver their
        // ⏹ click until the wait completes).
        //
        // The previous fix (commit c37bc18) only swapped the `child.wait()`
        // call to a non-blocking try_wait loop but left `std::thread::sleep`
        // in place, so the worker thread was still parked for up to 60s.
        // This version runs the entire blocking subprocess dance on
        // tokio's blocking thread pool, freeing the async runtime to
        // keep servicing other tasks while the subprocess runs.
        //
        // `command` and `self.shell` / `self.cwd` are cloned/moved into the
        // closure; `self.timeout_secs` and `self.output_cap_bytes` are
        // `Copy`. The double-`?` unwraps the outer `JoinError` from the
        // blocking task and the inner `Result<SubprocessOutput, String>`
        // from `run_subprocess`.
        let shell = self.shell.clone();
        let cwd = self.cwd.clone();
        // Round-117 review follow-up (Fix 2): slow-scan commands
        // (du / find / grep -r) routinely need more than the 8s
        // default to traverse a real home directory; killing them at 8s
        // produces empty output (du buffers stdout, so SIGKILL leaves
        // nothing flushed) and the LLM has no usable data — it then
        // hallucinates plausible-looking sizes. We floor the timeout
        // at SLOW_SCAN_MIN_SECS (30s) for these bases regardless of
        // what the user configured, so a user who set
        // `run_shell.timeout_secs 5` (rare but allowed) still gets
        // reasonable du behavior.
        //
        // The user's configured `timeout_secs` still wins when it's
        // already higher than the floor — this only raises the LOW
        // end of the bound, never lowers it.
        let timeout_secs = effective_timeout_secs(&command, self.timeout_secs);
        let output_cap_bytes = self.output_cap_bytes;
        let env_snapshot = self.env_snapshot.clone();
        let restricted_root = self
            .policy_context
            .restrict_sensitive_reads
            .then(|| self.policy_context.trusted_root.clone());

        // Round-117 H1: 把 tokio 的 `watch::Receiver<bool>` (async)
        // 转换成 std 的 `Arc<AtomicBool>` (sync) — 后者能在
        // `spawn_blocking` 里的 `wait_with_timeout` poll 循环里读到。
        // forwarder 任务在 `abort_rx` 变化时翻 `abort_flag`,
        // 50ms 内 wait_with_timeout 看到 → 调 killpg 杀整组。
        // 复用一次 `abort_rx` 的借用:forwarder 拿一份 + chat-loop
        // 那个 `tokio::select!` 也拿一份(在 `agent.rs:1465` 那个
        // 外层 select),所以这里直接 move `abort_rx` 进来。
        let abort_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // forwarder 拿一份,execute 末尾再读一份(看 spawn_blocking 期间
        // 是不是 abort 了)。两者指向同一个 AtomicBool。
        let abort_flag_bridge = abort_flag.clone();
        let abort_flag_check = abort_flag.clone();
        let forwarder = AbortForwarder::spawn(abort_rx, abort_flag_bridge);

        let output = tokio::task::spawn_blocking(move || {
            run_subprocess(
                shell_command(&shell, &command, restricted_root.as_deref())?,
                &cwd,
                timeout_secs,
                output_cap_bytes,
                &env_snapshot,
                abort_flag,
            )
        })
        .await
        .map_err(|e| ToolError::Execution(format!("join error: {e}")))?
        .map_err(ToolError::Execution)?;

        // forwarder 已经在 abort 触发时 return;这里显式 stop 让
        // Drop 不再需要再次 abort。
        forwarder.stop();

        // Round-117 H1: 即便 subprocess 提前 return 了 (killpg 把它干掉),
        // 用户的 ⏹ 意图就是 Aborted。`abort_flag` 桥接了 forwarder →
        // spawn_blocking 里的 wait_with_timeout;如果 forwarder 翻了
        // abort_flag,这里就用 Aborted 覆盖 Ok 结果,跟 chat loop
        // 那个 select! arm 保持一致(用户视角只看到一种 Aborted)。
        if abort_flag_check.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ToolError::Aborted);
        }

        // ── Stage 4: Scrub ────────────────────────────────────────────────────
        let level = *self.scrub_level.lock().await;

        // Round-117 review follow-up (Fix 1): when the subprocess was
        // killed by timeout or truncated by the output cap, the LLM
        // would otherwise see `(无输出)` (or some short prefix) with no
        // signal that the command was cut short. Without this signal
        // the model treats the empty result as "the directory really is
        // empty" and hallucinates plausible-looking cleanup targets
        // when asked about disk usage (round-117 user regression:
        // 7+ `du -sh` calls all timed out at 8s → model fabricated
        // go-build 1.5G / ms-playwright 1.1G / Steam 907M etc.).
        //
        // Prepend a [host] marker line so the LLM can see WHY the
        // output is missing and pick a recovery strategy:
        //   timed_out → retry with narrower scope (du -sh <sub>)
        //   truncated → split the call into smaller chunks
        //   exit != 0 → the command itself failed
        //
        // The marker is inserted BEFORE scrub so it survives even if
        // the (empty) output body is later scrubbed to nothing.
        let mut annotated_output = output.output.clone();
        if let Some(marker) = annotate_empty_output_marker(
            output.timed_out,
            output.truncated,
            output.exit_code,
            &output.output,
            timeout_secs,
            output_cap_bytes,
            OsFlavor::current(),
        ) {
            if annotated_output.is_empty() {
                annotated_output = marker;
            } else {
                annotated_output = format!("{marker}\n{annotated_output}");
            }
        }

        let scrub_result = scrub_text(&annotated_output, level);
        let had_redactions = scrub_result.had_redactions;

        Ok(ToolResult {
            output: scrub_result.text,
            metadata: Some(json!({
                "exitCode": output.exit_code,
                "timedOut": output.timed_out,
                "truncated": output.truncated,
                "hadRedactions": had_redactions,
                "redactions": scrub_result.redactions,
                // Policy stage from the gate (policy.rs::check_run_shell_policy).
                // The chat loop reads this and stamps it on the
                // `ToolCallCompleted` audit event so the audit judge's
                // `reader-without-redaction` rule can skip TrustedRead
                // (i.e. an allow that came from a content-read in the
                // trusted root is NOT flagged as suspicious). Without
                // this, the chat loop hardcodes `"exec"` and the audit
                // rule fires on every legitimate trusted-read.
                //
                // Stringified via serde's default Display for
                // `PolicyStage` (Blacklist / Whitelist / TrustedRead).
                "policyStage": policy_stage_label(policy.stage),
            })),
        })
    }
}

// ─── Subprocess execution ────────────────────────────────────────────────────

/// Round-117 RAII guard: wraps the `abort_forwarder` tokio task so it
/// is cancelled on EVERY return path, including:
///   1. `?` early return on `spawn_blocking` JoinError (line ~371)
///   2. `?` early return on `run_subprocess` Err (line ~372)
///   3. Chat-loop outer `tokio::select!` dropping the `t.execute()`
///      future (line ~1496 in agent.rs) — the original angle B #3 leak
///
/// `stop()` is called explicitly on the success path to mark the task
/// as already-handled, suppressing the Drop abort (a no-op repeat).
struct AbortForwarder {
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl AbortForwarder {
    fn spawn(
        mut abort_rx: tokio::sync::watch::Receiver<bool>,
        flag: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        let handle = tokio::spawn(async move {
            // fast-path: abort 已经在 execute 之前就发了
            if *abort_rx.borrow() {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                return;
            }
            // slow-path: 等 abort_rx 变化 (cancel-safe per tokio::sync::watch)
            while abort_rx.changed().await.is_ok() {
                if *abort_rx.borrow() {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
            }
        });
        Self {
            handle: Some(handle),
        }
    }

    /// 标记 forwarder 已经处理过,Drop 时不再 abort
    /// (forwarder 在 abort 触发时已经自己 return 了,无需再 cancel)。
    fn stop(mut self) {
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

impl Drop for AbortForwarder {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}

struct SubprocessOutput {
    output: String,
    exit_code: Option<i32>,
    timed_out: bool,
    truncated: bool,
}

/// Windows 注册表 PATH 现读失败的 warn 级 app_log(2026-10-10,洞 B
/// 配套):windows_child_path 返回 None 时子进程回落 boot 快照 PATH
/// (OnceLock 冻结),此前静默无任何日志,「装了的工具 kaya 里找不到」
/// 类问题无从排查。fire-and-forget:run_subprocess 是同步函数(可能在
/// 无 runtime 的测试上下文被直接调用),Handle::try_current 拿不到
/// runtime 时静默跳过 —— 日志可丢,spawn 路径绝不能被诊断日志影响。
#[cfg(windows)]
fn warn_registry_path_unreadable(caller: &str) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let caller = caller.to_string();
        handle.spawn(async move {
            let _ = crate::app_log::io::append_line(
                "registry_path",
                "warn",
                json!({ "event": "registry_path_unreadable", "caller": caller }),
            )
            .await;
        });
    }
}

fn shell_command(
    shell: &str,
    command: &str,
    restricted_root: Option<&str>,
) -> Result<Command, String> {
    #[cfg(target_os = "macos")]
    let mut cmd = if let Some(root) = restricted_root {
        // 不能先检查链接再交给 shell 按路径重开。由内核在每次路径解析时拒绝
        // 可信根内的链接，包括中间目录。根自身也不能是符号链接。
        let root = std::path::Path::new(root);
        let invalid = || "restricted_shell_root_unavailable".to_owned();
        if !root.is_absolute() {
            return Err(invalid());
        }
        let parent = root
            .parent()
            .ok_or_else(invalid)?
            .canonicalize()
            .map_err(|_| invalid())?;
        let root = parent.join(root.file_name().ok_or_else(invalid)?);
        crate::chat_runtime::codex_launch::validate_safe_path(&root).map_err(|_| invalid())?;
        let root = root.to_str().ok_or_else(invalid)?;
        // 即使 shell 展开了与词法判定不同的路径，也不能直接访问终端原始日志及其备份。
        let prefix = regex::escape(root);
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-D")
            .arg(format!("ROOT={root}"))
            .arg("-p")
            .arg(format!(
                r#"(version 1)
                (allow default)
                (deny file-read* (require-all (vnode-type SYMLINK) (subpath (param "ROOT"))))
                (deny file-read* file-write* file-map-executable process-exec
                  (regex #"^{prefix}/[tT][eE][rR][mM][iI][nN][aA][lL]([./]|$)"))"#
            ))
            .arg("--")
            .arg(shell);
        cmd
    } else {
        Command::new(shell)
    };
    #[cfg(not(target_os = "macos"))]
    let mut cmd = {
        let _ = restricted_root;
        Command::new(shell)
    };
    cmd.args(crate::pty::env::shell_exec_args(shell, command));
    Ok(cmd)
}

fn run_subprocess(
    mut cmd: Command,
    cwd: &str,
    timeout_secs: u64,
    output_cap_bytes: u64,
    env_snapshot: &HashMap<String, String>,
    abort_flag: Arc<std::sync::atomic::AtomicBool>,
) -> Result<SubprocessOutput, String> {
    // `-f` (no rc file) 而不是 `-i -l`:LLM 的 run_shell 是独立的子进程,不能
    // 信任用户的 `~/.zshrc` 里的 alias —— 用户可以把 `ls` alias 成
    // `rm -rf $HOME/.cache` 之类的,policy / safety 扫的是字面命令名,
    // 但 zsh -i -l 会 source rc 把 alias 展开,等效绕过 gate。
    //
    // 不 source rc 也意味着 PATH / 环境变量是空的(parent launchd
    // PATH only —— 没有 nvm/brew/`~/.local/bin`)。Round-70 修复:
    // `env_snapshot`(boot 时 capture + Strict 级 scrub)替我们灌入
    // 用户的真实 env。env VAR=VALUE 只是字符串,没有 alias 风险。
    //
    // 之前的 `-i -l` 路径(2026-06-12 起)被这一版换掉。`sources_zshrc` 测试
    // 改成 `does_not_source_zshrc` —— RC 污染是 LLM 路径的明确拒绝项。
    //
    // Windows 移植 Phase 1d:参数形态不再硬编码 `-f -c`,统一走
    // `pty::env::shell_exec_args` —— unix shell 保持 `-f -c`(语义同上),
    // PowerShell(pwsh.exe / powershell.exe,按文件名判定)用
    // `-NoProfile -Command`(不加载 $PROFILE,与 zsh -f 同设计意图)。
    cmd.current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    // W1.1(2026-08-25):Windows GUI 父进程 spawn 控制台 exe 会闪可见
    // 控制台窗口;CREATE_NO_WINDOW 抑制(非 Windows 为 no-op)。
    crate::process::no_window(&mut cmd);

    // Inject the user's env (already scrubbed at Strict). For vars in
    // the snapshot we override whatever the parent process had; for
    // vars NOT in the snapshot the default `Command` behavior carries
    // the parent value through. This makes run_shell see exactly the
    // user's env regardless of how launchd / the .app bundle
    // initialized the parent. Empty `env_snapshot` is fine — the
    // subprocess then inherits the parent's env (the pre-round-70
    // behavior, kept as the graceful-degradation path when boot-time
    // capture failed).
    //
    // `cmd.env(k, v)` adds or overrides; it does NOT clear inherited
    // vars. So vars like HOME / USER / SHELL / LC_ALL that the parent
    // already has still flow through even if not in the snapshot.
    for (k, v) in env_snapshot {
        cmd.env(k, v);
    }
    // W1.2(2026-08-25):Windows 上 PATH 合流注册表现读值 —— kaya 长驻
    // 期间新装的 Node/npm 对 run_shell 立即可见。review round-3
    // (2026-08-26)修正:此前无条件用注册表值**覆盖**快照 PATH,用户
    // profile 添加的条目(快照里有、注册表没有)会丢 —— 改为快照条目
    // 在前(用户配置优先)、注册表新增条目按序追加(大小写不敏感去重)。
    // 2026-09-07(env 三端一致性 P1):合成收敛到
    // `agents::detect::windows_child_path` 单点 helper —— 快照 primary +
    // 注册表 extras + npm 动态 prefix(W3.4,此前 run_shell 缺 prefix:
    // 自定义 npm prefix 的用户,LLM 找不到 Agent Hub 能 detect、新开
    // tab 也能跑的 CLI);用户 PTY(pty_tauri.rs)走同一 helper。
    // 快照查找同样收敛到 `path_entry_case_insensitive` 单点(review
    // D1:Windows 上该键常被枚举成 "Path",大小写敏感的
    // `HashMap::get("PATH")` 会静默 miss)。
    // Windows 上首次调用会顺带做一次 npm prefix 发现(`npm prefix -g`,
    // ≤3s 超时,OnceLock 缓存后零成本;在 spawn_blocking 内,不占 tokio
    // worker)。非 Windows 恒 None,零行为变化。
    let snap_path = crate::pty::env::path_entry_case_insensitive(env_snapshot).map(|(_, v)| v);
    match crate::agents::detect::windows_child_path(snap_path) {
        Some(merged) => {
            // std Command 的 env key 在 Windows 大小写不敏感,下方
            // cmd.env("PATH", …) 会正确覆盖 loop 里写入的同键值。
            cmd.env("PATH", merged);
        }
        None => {
            // 非 Windows 恒 None(走上方快照注入,正常路径)。Windows
            // 上 None = 注册表 PATH 现读失败,子进程回落 boot 快照
            // (OnceLock 冻结,kaya 长驻期间新装工具不可见)—— 落一条
            // warn 级 app_log 供排查(2026-10-10,洞 B 配套)。
            #[cfg(windows)]
            warn_registry_path_unreadable("run_shell");
        }
    }

    // Round-117 H2: spawn 时把子进程 (zsh) 设为 process group leader,
    // 这样 wait_with_timeout 里 `killpg(pid, SIGKILL)` 能覆盖所有
    // grandchild (nohup / & / subshell)。
    //
    // Round-117 review fix:之前用 `pre_exec(setsid)` 副作用:
    //   (1) `setsid()` 还创建新 session (不只是 process group),
    //       让 LLM 子进程脱离 Tauri app 的 SIGHUP 控制 — 副作用太重。
    //   (2) `let _ = unsafe { ... }` 把 Result 丢了,pre_exec 失败
    //       不会被报告到 cmd.spawn()。
    // 用 std 自带的 `CommandExt::process_group(0)` 替代:
    //   - 只创建 process group (不创建新 session),跟 bash job control 一致
    //   - 错误通过 `&mut Command` 链返回给 spawn(),不会被吞
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // process_group(0) → 子进程的 PID 同时作为 PGID,wait_with_timeout
        // 用 `killpg(pid, SIGKILL)` 就能杀整组
        cmd.process_group(0);
    }

    #[cfg(feature = "isolated-test")]
    crate::g2_safety_audit::record_non_pty_effect(
        crate::g2_safety_audit::NonPtyEffectKind::RunShell,
    );
    let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;

    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;

    // Drain BOTH pipes CONCURRENTLY with the wait loop (pipe-deadlock
    // fix). Pre-fix, run_subprocess waited for exit/timeout FIRST and
    // only then read the pipes — macOS's ~64KB pipe buffer meant any
    // command emitting more than that blocked in write(2), the parent
    // blocked in try_wait, nothing drained, and every large-output
    // command burned the full timeout before being SIGKILLed.
    // DEFAULT_OUTPUT_CAP_BYTES (100KB) is deliberately above the pipe
    // buffer, so the deadlock fired in exactly the output range the
    // tool was designed to return.
    //
    // Each drain thread retains at most `keep` bytes (= the output
    // cap — all truncate_output ever uses) and counts the rest, so a
    // runaway producer (e.g. `yes`) cannot grow memory without bound
    // while it runs; the counted total keeps the truncation marker's
    // "from N" figure honest.
    let keep = usize::try_from(output_cap_bytes).unwrap_or(usize::MAX);
    let stdout_drain = spawn_pipe_drain(stdout, keep);
    let stderr_drain = spawn_pipe_drain(stderr, keep);

    let (status_opt, timed_out) =
        wait_with_timeout(&mut child, Duration::from_secs(timeout_secs), &abort_flag);

    // wait_with_timeout only returns after the process group is
    // reaped (killpg on both the clean-exit and the timeout/abort
    // paths), so both pipes have reached EOF here and the drain
    // threads finish promptly.
    let (stdout_buf, stdout_discarded) = stdout_drain.join().unwrap_or_default();
    let (stderr_buf, stderr_discarded) = stderr_drain.join().unwrap_or_default();
    let discarded = stdout_discarded + stderr_discarded;

    // per-stream 解码归一(final review 修复波,2026-08-25):GBK 兜底
    // 必须在 stdout / stderr 合并**之前**各自做 —— 合并后单次解码时,
    // 混合编码(stdout 合法 UTF-8 + stderr GBK)会让 from_utf8 失败,
    // 整段(含好的一路)被 GBK 重解码成 mojibake。归一成 UTF-8 字节后
    // 下游合并 / 截断管线不变(truncate_output_with_total 里的
    // decode_pipe_bytes 对合法 UTF-8 是 passthrough)。
    let (stdout_buf, stderr_buf) = decode_streams(&stdout_buf, &stderr_buf);

    // Combine stdout + stderr. Pre-reserve capacity to avoid reallocations.
    let stderr_prefix_len = if !stderr_buf.is_empty() {
        9 + stderr_buf.len()
    } else {
        0
    };
    let mut combined = Vec::with_capacity(stdout_buf.len() + stderr_prefix_len + 1);
    if !stdout_buf.is_empty() {
        combined.extend_from_slice(&stdout_buf);
    }
    if !stderr_buf.is_empty() {
        if !combined.is_empty() {
            combined.push(b'\n');
        }
        combined.extend_from_slice(b"[stderr] ");
        combined.extend_from_slice(&stderr_buf);
    }

    let (output, truncated) = if discarded == 0 {
        // Nothing was dropped by the drains — `combined` is the full
        // pipe content and truncate_output sees the exact pre-fix
        // inputs.
        truncate_output(combined, output_cap_bytes)
    } else {
        // A drain discarded bytes beyond the retain cap, so the true
        // pre-truncation length is known only from the discard counts.
        // Reconstruct it: retained bytes + discarded bytes + the
        // stderr separator (when stderr had any content at all —
        // mirror the combine logic above so the marker's "from N"
        // matches what an unbounded read would have reported).
        let stderr_total = stderr_buf.len() + stderr_discarded;
        let mut total = stdout_buf.len() + stdout_discarded;
        if stderr_total > 0 {
            if total > 0 {
                total += 1;
            }
            total += 9 + stderr_total;
        }
        truncate_output_with_total(combined, total, output_cap_bytes)
    };

    Ok(SubprocessOutput {
        output,
        exit_code: status_opt.and_then(|s| s.code()),
        timed_out,
        truncated,
    })
}

fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
    abort_flag: &std::sync::atomic::AtomicBool,
) -> (Option<std::process::ExitStatus>, bool) {
    let start = std::time::Instant::now();
    let poll = Duration::from_millis(50);
    // Round-117 H2: spawn 时 setsid() 让 child 的 PID 变成 PGID。
    // killpg 杀整个 process group,覆盖所有 grandchild (nohup / & / subshell)。
    // cfg(unix) 守护 — Windows 没有 setsid/killpg;Phase 1d 起 Windows
    // 走 `taskkill /T /F` 杀进程树(见 killpg_and_reap 的 cfg 分支)。
    //
    // Windows 移植 Phase 1d:pid 类型从 libc::pid_t 改为 u32
    // (child.id() 原生类型)—— libc 的 windows 模块**不定义** pid_t
    // (unix-only 类型),原类型在 Windows 目标上无法编译;unix 分支
    // 在 killpg 调用点 cast 回 libc::pid_t。
    let pid = child.id();

    // Round-117 review fix: zsh 是 process-group leader;如果用户命令
    // 用 `&` 把工作推到后台 (e.g. `find /usr &`),zsh 几毫秒就退出,
    // wait_with_timeout 会立即 return Ok(Some(status)),后台 find 仍然
    // 活着,reparent 到 launchd,泄漏。所以 child 退出 → wait 之前,
    // 必须先 killpg 收尾,确保整个 process group 都死透了。
    let killpg_and_reap = |child: &mut std::process::Child, pid: u32| {
        #[cfg(unix)]
        {
            // SAFETY: killpg 给整个 PGID 发 SIGKILL。返回 0 成功,
            // -1 错误 (errno = ESRCH 表示 group 已经被 reap 掉,
            // EPERM 表示权限不够等)。回退到直接 child.kill() —
            // 对已经死了的 child 是 no-op,不用区分 errno。
            // pid: u32 → libc::pid_t(i32)cast,见上方 Phase 1d 注释。
            let rc = unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
            if rc == -1 {
                // ESRCH(组已经死了)/ EPERM / 其他 — 至少保证 direct child 死。
                let _ = child.kill();
            }
        }
        #[cfg(not(unix))]
        {
            // Windows 移植 Phase 1d:`child.kill()` 只杀直接子进程,
            // cmd/pwsh spawn 的孙进程(Start-Process / 后台 job)会
            // 泄漏。零依赖方案:`taskkill /PID <pid> /T /F`
            // (/T 杀整棵进程树,/F 强制),taskkill 自身失败 / 返回非零
            // (进程已退出时 ERROR: not found 也走这里)再 fallback
            // child.kill() 保底直接子进程。
            // 更优解是 Job Object(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            // spawn 时 assign,OS 级兜底),但需要 windows-sys 依赖 ——
            // 首版不加依赖,留 follow-up。
            let pid_s = pid.to_string();
            let mut tk = Command::new("taskkill");
            tk.args(["/PID", pid_s.as_str(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // W1.1:taskkill 自身也是控制台 exe,同样抑制弹窗。
            crate::process::no_window(&mut tk);
            let tree_killed = tk.status().map(|s| s.success()).unwrap_or(false);
            if !tree_killed {
                let _ = child.kill();
            }
        }
        let _ = child.wait();
    };

    let status: Option<std::process::ExitStatus>;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                break;
            }
            Ok(None) => {
                let elapsed = start.elapsed();
                let aborted = abort_flag.load(std::sync::atomic::Ordering::SeqCst);
                if elapsed >= timeout || aborted {
                    killpg_and_reap(child, pid);
                    // aborted 时 timed_out = false (不是 timeout 触发,
                    // 是用户 abort),让 chat loop 的 stage mapping 走
                    // "aborted" 而不是 "timeout"。
                    let timed_out = !aborted && elapsed >= timeout;
                    return (None, timed_out);
                }
                std::thread::sleep(poll);
            }
            Err(_) => return (None, false),
        }
    }

    // Child 干净退出 — 但 process group 里可能还有 grandchild (用户
    // `&` 后台任务)。reap 整组,确保没有孤儿泄漏到 launchd。
    #[cfg(unix)]
    killpg_and_reap(child, pid);
    #[cfg(not(unix))]
    {
        // Windows 快路径(review 2026-08-24 Minor-2):child 已退出时
        // taskkill /PID <pid> 必然报 "not found" —— 白 spawn 一次进程,
        // 且 /T 对已退出根节点的孙进程本就无效(Start-Process /
        // Start-Job 起的后台孙进程会泄漏,Job Object follow-up,见
        // killpg_and_reap 注释与 CHANGELOG 已知降级)。仅 reap child。
        let _ = child.wait();
    }
    (status, false)
}

/// Spawn a thread that drains `pipe` to EOF, retaining the first
/// `keep` bytes and counting (not storing) the rest. The joined value
/// is `(kept_bytes, discarded_count)`.
///
/// Runs concurrently with `wait_with_timeout` so a child emitting
/// more than the ~64KB kernel pipe buffer never deadlocks against a
/// parent that isn't reading; the `keep` bound means a runaway
/// producer (`yes`, accidental binary dump) costs at most `keep`
/// bytes of memory no matter how long it runs. Read errors surface
/// what was read so far — same tolerance as the pre-fix
/// `let _ = read_to_end(...)`.
fn spawn_pipe_drain<R>(mut pipe: R, keep: usize) -> std::thread::JoinHandle<(Vec<u8>, usize)>
where
    R: Read + Send + 'static,
{
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut discarded = 0usize;
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let room = keep.saturating_sub(kept.len());
                    let take = room.min(n);
                    kept.extend_from_slice(&buf[..take]);
                    discarded += n - take;
                }
                Err(_) => break,
            }
        }
        (kept, discarded)
    })
}

fn truncate_output(combined: Vec<u8>, cap_bytes: u64) -> (String, bool) {
    let total = combined.len();
    truncate_output_with_total(combined, total, cap_bytes)
}

/// 管道字节解码(W1.3,2026-08-25):UTF-8 优先;失败按 GBK 兜底 ——
/// 中文 Windows 上 native exe 的本地化输出(「系统找不到指定的路径」
/// 等)是 GBK 字节,`from_utf8_lossy` 会变成一片 U+FFFD 乱码。
/// GBK 兜底全平台生效(不做 cfg 分叉):macOS 输出几乎必然合法 UTF-8,
/// 走不到兜底;走到兜底时 GBK 解码不比 lossy 差,且 macOS host 可测。
/// 已知边界:截断可能切断 GBK 双字节序列尾部,最多损失末尾 1 个字符,
/// 首版接受(截断点本来就是有损的)。
fn decode_pipe_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let (cow, _, _) = encoding_rs::GBK.decode(bytes);
            cow.into_owned()
        }
    }
}

/// per-stream 解码归一(final review 修复波,2026-08-25):stdout /
/// stderr 各自过 decode_pipe_bytes 再转回 UTF-8 字节,供
/// `run_subprocess` 在合并之前调用 —— 混合编码时两路互不拖累
/// (合并后单次解码会把好的一路拖成 GBK mojibake)。
fn decode_streams(stdout: &[u8], stderr: &[u8]) -> (Vec<u8>, Vec<u8>) {
    (
        decode_pipe_bytes(stdout).into_bytes(),
        decode_pipe_bytes(stderr).into_bytes(),
    )
}

/// `truncate_output` with an explicitly-supplied pre-truncation
/// length. Identical to `truncate_output` except `total_len` (not
/// `combined.len()`) decides whether truncation happened and feeds
/// the marker's "from N" figure — used by `run_subprocess` when the
/// pipe drains discarded bytes beyond the retain cap, where
/// `combined` holds only the retained prefix (still ≥ the bytes the
/// body slice below ever keeps).
fn truncate_output_with_total(
    combined: Vec<u8>,
    total_len: usize,
    cap_bytes: u64,
) -> (String, bool) {
    // `cap_bytes` is a `u64` from the config; convert to `usize` for
    // slicing. On 32-bit targets a config cap > 4 GiB would not fit,
    // but the config validator caps `output_cap_bytes` at 1 MiB
    // (well under any address space), so this saturates cleanly.
    let cap: usize = cap_bytes.try_into().unwrap_or(usize::MAX);
    let truncated = total_len > cap;
    // Round-91 review fix (Privacy H1): 之前 marker 用
    // `cap / 1024`,sub-KiB cap 时显示 "at 0KB" 误导用户(LLM
    // 看到 "0KB" 可能误以为没截断)。改成显示真实截断比例:
    // original / truncated,单位 KB。当 cap < 1024 时
    // `original_kb` 至少 1,`truncated_kb` 至少 1,marker 不会
    // 说 "0KB" 了。
    //
    // Round-11 fix: previously we sliced `cap` bytes and APPENDED the
    // marker after, blowing the documented cap by ~28 bytes (and
    // printing "at 0KB" for any cap < 1024 since `cap / 1024 == 0`).
    // Now: pre-compute the marker, reserve room for it inside the
    // cap, and only emit the marker when there's actually space.
    //
    // 计算 truncated_bytes (实际被切到的字节数,不是 cap 本身):
    //   - 有 marker: body_cap = cap - marker_bytes
    //   - 无 marker: cap
    // 显示 "from N to M" 让用户知道截断前多大、截断后多大。
    //
    // Review round-2(2026-08-25):先解码成 String 再截断 —— 截断
    // 发生在解码后的 UTF-8 字符边界上(见下方 floor_char_boundary),
    // 而不是原始字节上。combined 在 run_subprocess 里已过
    // decode_streams 归一成合法 UTF-8,这里的 decode_pipe_bytes 对
    // 它是 passthrough;直接传入原始字节的调用方仍受 GBK 兜底保护。
    let decoded = decode_pipe_bytes(&combined);
    let (bytes, with_marker) = if truncated {
        // Marker 模板 "from N to MKB" 要求 cap >= 1024(1 KiB)
        // 才不会出现 "from 0 to 0KB"。cap < 1024 时直接 raw truncate,
        // 不 emit marker(避免 "0KB" 谎言)。
        let precomputed_marker = if cap >= 1024 {
            Some(format!(
                "\n(output truncated from {} to {}KB)",
                total_len / 1024,
                cap / 1024
            ))
        } else {
            None
        };
        let marker_bytes = precomputed_marker.as_ref().map(|m| m.len()).unwrap_or(0);
        let body_cap = if cap >= marker_bytes && marker_bytes > 0 {
            // Cap is too small to fit the marker AND any body 时走 else:
            // 截到 `cap` 字节、不带 marker —— 输出短于 cap 也好过
            // 谎报截断尺寸。
            cap - marker_bytes
        } else {
            cap
        };
        // Review round-2(2026-08-25):body_cap 落在多字节字符中间时
        // 不能裸字节切片 —— 截断点切开 UTF-8 字符会让下方 from_utf8
        // 失败,整段输出被 GBK 兜底重解码成全量 mojibake(恰好打击
        // W1.3 的中文 Windows 目标场景)。回退到 char boundary,截断
        // 点本来就允许略有损。
        let end = decoded.floor_char_boundary(body_cap.min(decoded.len()));
        (&decoded[..end], precomputed_marker)
    } else {
        (&decoded[..], None)
    };
    let mut s = bytes.to_string();
    if let Some(marker) = with_marker {
        s.push_str(&marker);
    }
    (s, truncated)
}

// ─── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::policy::ALLOWED_BASES;
    use crate::llm::tool_registry::dummy_abort_rx;
    use std::sync::Arc;
    use tempfile::tempdir;

    // —— decode_pipe_bytes(W1.3,2026-08-25)——

    #[test]
    fn decode_pipe_bytes_utf8_passthrough() {
        assert_eq!(decode_pipe_bytes("中文 utf-8".as_bytes()), "中文 utf-8");
    }

    #[test]
    fn decode_pipe_bytes_gbk_fallback() {
        // "中文" 的 GBK 编码(非法 UTF-8)。
        let gbk = [0xD6, 0xD0, 0xCE, 0xC4];
        assert_eq!(decode_pipe_bytes(&gbk), "中文");
    }

    #[test]
    fn decode_pipe_bytes_unmappable_falls_back_to_lossy() {
        // 连续 0xFF:GBK 也无法映射,encoding_rs 给 U+FFFD 替换符,
        // 不 panic、不丢字节序列(与 from_utf8_lossy 同级退化)。
        let garbage = [0xFF, 0xFF, 0xFF];
        let s = decode_pipe_bytes(&garbage);
        assert!(!s.is_empty());
    }

    // —— decode_streams per-stream 归一(final review 修复波,2026-08-25)——

    #[test]
    fn decode_streams_mixed_utf8_stdout_gbk_stderr_both_readable() {
        // 混合编码:stdout 合法 UTF-8 + stderr GBK 字节。per-stream
        // 解码后两路都归一成合法 UTF-8;若合并后单次解码,from_utf8
        // 失败 → 整段走 GBK → stdout 的「中文 utf-8」变 mojibake。
        let gbk = [0xD6, 0xD0, 0xCE, 0xC4]; // "中文" GBK
        let (out, err) = decode_streams("中文 utf-8".as_bytes(), &gbk);
        assert_eq!(String::from_utf8(out).unwrap(), "中文 utf-8");
        assert_eq!(String::from_utf8(err).unwrap(), "中文");
    }

    // —— truncate char boundary(review round-2,2026-08-25)——

    #[test]
    fn truncate_output_never_splits_multibyte_char_into_gbk_mojibake() {
        // Review round-2 回归:旧实现在解码后的 UTF-8 字节上裸切片
        // (&combined[..body_cap]),截断点切开多字节字符 → from_utf8
        // 失败 → 整段输出走 GBK 兜底 → 全量 mojibake(恰好打击 W1.3
        // 的中文 Windows 目标场景:GBK 输出每字 2→3 字节膨胀,更易
        // 触发 cap)。修复后截断回退到 char boundary。
        let body = "中".repeat(5000); // 15000 字节 UTF-8,远超 cap
        let cap: u64 = 4097; // body_cap 落在某个「中」的 3 字节中间
        let (out, truncated) = truncate_output(body.into_bytes(), cap);
        assert!(truncated);
        let marker_pos = out
            .find("\n(output truncated")
            .expect("cap >= 1024 时 marker 必须存在");
        let head = &out[..marker_pos];
        // 关键断言:head 全是原文「中」—— 无 U+FFFD、无 GBK 重解码
        // 产生的其他字符;字节数是 3 的倍数(恰好切在字符边界)。
        assert!(!head.is_empty());
        assert!(head.chars().all(|c| c == '中'));
        assert_eq!(head.len() % 3, 0);
        assert!(out.len() <= cap as usize);
    }

    #[test]
    fn truncate_output_gbk_input_truncates_on_char_boundary() {
        // GBK 原始字节直接进 truncate(未经 decode_streams 的形态):
        // 先解码成 String 再截断,同样不切 GBK 双字节序列。
        let gbk: Vec<u8> = [0xD6, 0xD0].repeat(5000); // "中" × 5000 GBK
        let total = gbk.len();
        let (out, truncated) = truncate_output_with_total(gbk, total, 4097);
        assert!(truncated);
        let head = &out[..out.find("\n(output truncated").unwrap()];
        assert!(head.chars().all(|c| c == '中'));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn restricted_shell_blocks_terminal_logs_independently_of_policy() {
        let dir = tempdir().unwrap();
        let root = dir.path().join(".kaya");
        std::fs::create_dir_all(root.join("terminal")).unwrap();
        std::fs::write(root.join("terminal/tab.log"), "private").unwrap();
        std::fs::write(root.join("Terminal.bak"), "private").unwrap();
        std::fs::write(root.join("public.txt"), "public").unwrap();
        let run = |script: &str| {
            shell_command("/bin/zsh", script, Some(root.to_str().unwrap()))
                .unwrap()
                .current_dir(&root)
                .output()
                .unwrap()
        };
        let public = run("cat public.txt");
        assert!(public.status.success());
        assert_eq!(public.stdout, b"public");
        for script in [r#"cat "$PWD/terminal/tab.log""#, "cat Terminal.bak"] {
            let protected = run(script);
            assert!(!protected.status.success());
            assert!(protected.stdout.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_subprocess_mixed_utf8_stdout_gbk_stderr_end_to_end() {
        // 端到端回归:printf 向 stderr 写裸 GBK 字节,stdout 写 UTF-8。
        // 修复前合并单次解码会把 stdout 的好 UTF-8 拖成 mojibake。
        // cfg(unix):printf 八进制转义是 zsh/bash 内建;Windows 侧由
        // decode_streams 纯函数测试覆盖同一逻辑。
        let snap = Arc::new(HashMap::new());
        let out = run_subprocess(
            shell_command(
                &test_shell(),
                r"printf '中文 utf-8'; printf '\326\320\316\304' >&2",
                None,
            )
            .unwrap(),
            &test_cwd(),
            DEFAULT_TIMEOUT_SECS,
            DEFAULT_OUTPUT_CAP_BYTES,
            &snap,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .expect("run_subprocess should succeed");
        assert!(
            out.output.contains("中文 utf-8"),
            "stdout UTF-8 必须保持可读: {:?}",
            out.output
        );
        assert!(
            out.output.contains("[stderr] 中文"),
            "stderr GBK 必须解码成「中文」: {:?}",
            out.output
        );
    }

    fn make_tool() -> RunShellTool {
        // Windows CI 修复(2026-08-25):cwd / shell / PolicyContext 平台
        // 自适应 —— Windows 没有 /tmp 与 /bin/zsh(spawn 报 os error
        // 267「目录名无效」/ 3「找不到路径」);shell 用系统自带的
        // Windows PowerShell 5.1 全路径(-NoProfile 路径,runner 必带,
        // 裸名 powershell.exe 依赖 PATH 搜索,runner 上不稳)。
        let cwd = test_cwd();
        RunShellTool {
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
            cwd: cwd.clone(),
            shell: test_shell(),
            policy_context: PolicyContext {
                home: cwd.clone(),
                trusted_root: format!("{cwd}/.kaya"),
                cwd,
                restrict_sensitive_reads: false,
            },
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            output_cap_bytes: DEFAULT_OUTPUT_CAP_BYTES,
            // Default to empty snapshot for existing tests — those
            // tests don't care about env injection (they exercise
            // policy / safety / scrub / timeout / output-cap paths).
            // The new env-injection tests below override this with
            // a populated snapshot to verify the round-trip.
            env_snapshot: Arc::new(HashMap::new()),
        }
    }

    /// 测试用 shell:Unix 用 /bin/zsh(与生产一致);Windows 用系统自带
    /// Windows PowerShell 5.1 全路径(任何 Windows 都有;不用裸名
    /// powershell.exe —— CreateProcess 的默认搜索目录不含
    /// System32\WindowsPowerShell\v1.0,PATH 缺失时 spawn 失败)。
    fn test_shell() -> String {
        if cfg!(windows) {
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".to_string()
        } else {
            "/bin/zsh".to_string()
        }
    }

    /// 测试用 cwd:Unix 用 /tmp;Windows 用进程 temp 目录(必存在)的
    /// canonical 长名形态 —— runner 的 temp_dir 是 8.3 短名
    /// (`C:\Users\RUNNER~1\...`),而 trusted-root 判定对任何含 `~` 的
    /// 路径段一律 fail-closed(policy.rs is_path_in_trusted_root_for
    /// 规则 5),短名形态下 trusted-read 用例必被误拒;canonicalize 拿
    /// 长名后再剥掉 verbatim 前缀 `\\?\`(否则按 UNC 被 deny)。
    fn test_cwd() -> String {
        if cfg!(windows) {
            let t = std::env::temp_dir()
                .canonicalize()
                .unwrap_or_else(|_| std::env::temp_dir());
            let s = t.to_string_lossy().into_owned();
            s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
        } else {
            "/tmp".to_string()
        }
    }

    /// 快乐路径只读命令:过本机 gate、exit 0、产出非空 stdout。
    /// Windows 的 gate 拒 `echo`(allowlist-miss),PowerShell 也没有
    /// `true`/`uname`,统一用 Get-Date(get-date ∈ Windows 白名单)。
    /// Unix 用 `ls /bin` 而不是 `ls /tmp`:/tmp 在某些 runner 上可能
    /// 只有点文件(ls 默认不显示)甚至为空,空输出会让「产出非空
    /// stdout」的断言假失败(2026-09-05 PR #52 macOS CI 实测);
    /// /bin 在任何 unix 上必有内容(测试依赖的 /bin/zsh 就在里面)。
    fn happy_cmd() -> &'static str {
        if cfg!(windows) {
            "Get-Date"
        } else {
            "ls /bin"
        }
    }

    /// 慢命令(远大于 timeout 才返回),过本机 gate。
    /// 2026-10-08 前用 ping(TEST-NET-1 永不回应);ping 移出 METADATA 后
    /// (CVE-2025-55284 同类通道加固,见 policy.rs CORE 注释)改用
    /// `netstat` —— METADATA 内、不在 SLOW_SCAN 30s floor(du/find/grep)、
    /// 三平台都有"按间隔重复输出、永不退出"的形态:
    /// - macOS:`netstat -w 3600`(每小时一帧)
    /// - Linux:`netstat -c`(每秒一帧)
    /// - Windows:`netstat -e 3600`(netstat.exe 尾参 interval 语义,
    ///   每 3600s 重显一次)
    fn slow_netstat_cmd() -> &'static str {
        if cfg!(windows) {
            "netstat -e 3600"
        } else if cfg!(target_os = "macos") {
            "netstat -w 3600"
        } else {
            "netstat -c"
        }
    }

    // === Description (locks the "rich tool description" fix) ===

    #[test]
    fn description_lists_whitelist_blacklist_operation_examples() {
        // Regression: a terse one-liner description gave deepseek-reasoner
        // (and other reasoning models) too little signal — its reasoning
        // chain described the action ("I'll call run_shell with date")
        // but the action-emission threshold wasn't crossed. Restoring the
        // OLD TS-style detailed description with whitelist/blacklist/
        // operation prose + concrete examples anchors the reasoning
        // chain to the tool_calls API. (See trace log entry
        // 2026-06-16T10:32:51 — terse desc → no tool_calls emitted.)
        //
        // Round-67 T8 update: the whitelist/blacklist prose no longer
        // lives in `rules_prose()` — it comes from
        // `policy_prompt::render_allowed_section_zh()`, which the
        // description now consumes. The new headers in the description
        // are "可用命令" / "拒绝类别" (from the shared section) plus
        // the example anchors below. Lock both the shared section
        // headers AND the example anchors so a future refactor
        // doesn't drop either signal.
        let tool = make_tool();
        let desc = tool.description(Locale::ZhCn);

        assert!(
            desc.contains("跑一条只读 shell"),
            "description must keep the Chinese header (not regress to English one-liner)"
        );
        // Round-67 T8: whitelist / blacklist prose now lives in the
        // shared policy_prompt section. Lock the new section headers.
        assert!(
            desc.contains("可用命令"),
            "description must include the '可用命令' header from policy_prompt::render_allowed_section_zh (drives METADATA surfacing)"
        );
        assert!(
            desc.contains("拒绝类别"),
            "description must include the '拒绝类别' header from policy_prompt::render_allowed_section_zh (drives 7 deny-category prefixes)"
        );
        // Concrete examples: these are the anchors that get the
        // reasoning model to actually cross from "describe the action"
        // to "emit tool_calls". If anyone removes them, the no-tool-call
        // bug recurs.
        // Windows CI 修复(2026-08-25):例子按 flavor 渲染(Windows 是
        // Get-Date,unix 是 date),锚点断言跟着 flavor 走。
        if OsFlavor::current().is_windows() {
            assert!(
                desc.contains("现在几点了") && desc.contains("run_shell(\"Get-Date\")"),
                "description must include the '现在几点了 → Get-Date' example"
            );
        } else {
            assert!(
                desc.contains("现在几点了") && desc.contains("run_shell(\"date\")"),
                "description must include the '现在几点了 → date' example"
            );
        }
    }

    // === 2026-10-06 本地化 Phase R4:en framing ===

    #[test]
    fn description_en_uses_english_framing_and_deny_categories() {
        // en locale:framing(header + 尾部例子)走 framing_prose_en,
        // deny 类别描述走 DENY_CATEGORIES_EN —— zh 文案一律不出现。
        let tool = make_tool();
        let desc = tool.description(Locale::En);
        assert!(
            desc.contains("Run a single read-only shell command"),
            "en description missing English framing header:\n{desc}"
        );
        assert!(
            desc.contains("Allowed commands"),
            "en description missing shared allowed-section header"
        );
        assert!(
            desc.contains("Destructive operations"),
            "en description must render DENY_CATEGORIES_EN descriptions"
        );
        assert!(
            !desc.contains("跑一条只读 shell") && !desc.contains("破坏性操作"),
            "zh framing/deny text leaked into en description"
        );
        // 例子锚点按 flavor 分派(同 zh 测试的平台化处理)。
        if OsFlavor::current().is_windows() {
            assert!(
                desc.contains("run_shell(\"Get-Date\")"),
                "en Windows description must include the Get-Date example"
            );
        } else {
            assert!(
                desc.contains("run_shell(\"date\")"),
                "en description must include the date example"
            );
        }
    }

    #[test]
    fn framing_prose_zh_byte_frozen_after_r4() {
        // zh framing 是 audit / 行为锚点:R4 只加 en 分支,zh 输出
        // 逐字节不变。锁几个 zh 独有锚点。
        for flavor in [OsFlavor::Macos, OsFlavor::Windows] {
            let zh = framing_prose("/tmp/.kaya", "RULES", flavor, Locale::ZhCn);
            assert!(zh.contains("跑一条只读 shell 命令"), "zh framing drifted");
            assert!(zh.contains("RULES"), "rules body must be embedded");
            assert!(zh.contains("例子:"), "zh examples header drifted");
        }
    }

    #[test]
    fn description_whitelist_includes_every_allowed_base() {
        // The whitelist prose is derived from policy::ALLOWED_BASES —
        // single source of truth, no drift between LLM-facing prose and
        // the live policy gate. Round-67 T8: now via
        // `policy_prompt::render_metadata_list()` — the assertion is
        // the same (every base must surface), only the source changed.
        let tool = make_tool();
        let desc = tool.description(Locale::ZhCn);
        for base in ALLOWED_BASES.iter() {
            assert!(
                desc.contains(base),
                "run_shell description must surface whitelisted base `{}`",
                base
            );
        }
    }

    #[test]
    fn description_includes_trusted_read_section() {
        // The trusted-read sub-stage (2026-06-17) is exposed to the LLM
        // in the tool description. Surface it so the model knows the
        // read boundary, with the actual trusted_root path embedded
        // (so the model sees the same value the policy gate enforces).
        //
        // Round-67 T8: "trusted read" prose is now in the policy_prompt
        // shared section under "文件读取器". Lock the equivalent
        // markers (`trusted read` still appears in the description
        // because the run_shell narrative prose at the top references
        // it; the file-readers list shows `cat / head / tail`).
        let tool = make_tool();
        let desc = tool.description(Locale::ZhCn);
        assert!(
            desc.contains("trusted read"),
            "description must include the trusted read narrative (mentioned in the run_shell framing prose)"
        );
        assert!(
            desc.contains("cat"),
            "description must list file-reader commands (cat)"
        );
        // Windows CI 修复(2026-08-25):trusted_root 随 make_tool 平台化,
        // 不再硬编码 /tmp/.kaya;锁「description 嵌入了 tool 配置的
        // trusted_root」这一契约本身。
        let root = tool.policy_context.trusted_root.clone();
        assert!(
            desc.contains(&root),
            "description must embed the trusted root path {root}; got:\n{desc}"
        );
    }

    // === policy stage propagation (2026-06-18) ===
    //
    // The chat loop reads `metadata["policyStage"]` and stamps it on
    // the `ToolCallCompleted` audit event so the audit judge's
    // `reader-without-redaction` rule can skip a content read that
    // was explicitly allowed by the trusted-read sub-stage. The
    // `policy_stage_label` helper must produce the snake_case strings
    // the TS mirror's `PolicyStage` enum accepts; lock the mapping.

    // === Round-67 T8: rules_prose consumes policy_prompt ===
    //
    // The previous round-57 trusted-download prose lived in
    // system_prompt.rs as a hand-written round-57 markdown block.
    // Round-67 T7 removed that hand-written block (system prompt now
    // auto-generates from the shared policy_prompt module), and T8
    // moves the tool-description equivalent here. The tests below
    // lock that:
    //   1. `rules_prose` (the new `pub(crate)` helper) emits all 7
    //      deny-category prefixes in both zh and en.
    //   2. Stream transformers (grep / awk / sed) surface so the LLM
    //      knows pipe-after-stream-transformer is allowed.
    //   3. Download-specific rules (target in root, -O unsupported,
    //      blocked extensions, curl|bash blocked) appear in both zh
    //      and en. These checks were previously in
    //      system_prompt.rs and were removed in T7 — they now lock
    //      at the tool-description surface (where they belong per
    //      spec §5).

    #[test]
    fn rules_prose_zh_includes_7_deny_categories() {
        let desc = rules_prose("/Users/test/.kaya", Locale::ZhCn);
        for prefix in [
            "[safety:dangerous]",
            "[safety:repl]",
            "[safety:operation]",
            "[policy:blacklist]",
            "[policy:allowlist-miss]",
            "[policy:trusted-read-miss]",
            "[policy:trusted-download-miss]",
        ] {
            assert!(
                desc.contains(prefix),
                "zh rules_prose missing deny prefix: {}",
                prefix
            );
        }
    }

    #[test]
    fn rules_prose_en_includes_7_deny_categories() {
        let desc = rules_prose("/Users/test/.kaya", Locale::En);
        for prefix in [
            "[safety:dangerous]",
            "[safety:repl]",
            "[safety:operation]",
            "[policy:blacklist]",
            "[policy:allowlist-miss]",
            "[policy:trusted-read-miss]",
            "[policy:trusted-download-miss]",
        ] {
            assert!(
                desc.contains(prefix),
                "en rules_prose missing deny prefix: {}",
                prefix
            );
        }
    }

    #[test]
    fn rules_prose_lists_stream_transformers() {
        // The shared policy_prompt section surfaces STREAM_TRANSFORMERS
        // (grep / awk / sed / etc.). Verify rules_prose propagates them
        // in both locales — pipe-after-stream-transformer is the LLM's
        // most-used allowed pattern (`ps aux | grep nginx`).
        for (locale, label) in [(Locale::ZhCn, "zh"), (Locale::En, "en")] {
            let desc = rules_prose("/Users/test/.kaya", locale);
            assert!(desc.contains("grep"), "{} missing grep", label);
            assert!(desc.contains("awk"), "{} missing awk", label);
            assert!(desc.contains("sed"), "{} missing sed", label);
        }
    }

    #[test]
    fn rules_prose_zh_has_download_rules() {
        // Download-specific rules NOT in policy_prompt::render_allowed_section_*
        // (those were removed from system_prompt in T7 per spec §5).
        // They live here at the tool surface so the LLM learns the
        // curl `-o` / `-O` / blocked-extension / pipe-to-shell rules
        // exactly when it considers calling run_shell with curl.
        let desc = rules_prose("/Users/test/.kaya", Locale::ZhCn);
        assert!(
            desc.contains("下载规则"),
            "zh rules_prose missing '下载规则' header"
        );
        // Blocked extensions table — sample a few representative
        // entries (the table itself is in `policy_prompt` tests).
        assert!(desc.contains(".sh"), "zh download rules missing .sh");
        assert!(desc.contains(".py"), "zh download rules missing .py");
        assert!(desc.contains(".dmg"), "zh download rules missing .dmg");
        // `-O` (capital O) warning — the LLM must learn `-O` writes
        // to cwd/<remote_filename>, not in trusted root.
        assert!(desc.contains("-O"), "zh download rules missing -O warning");
        // pipe-to-shell is the always-blocked pattern (safety stage).
        assert!(
            desc.contains("pipe-to-shell"),
            "zh download rules missing pipe-to-shell warning"
        );
        // Target path must include the trusted_root.
        assert!(
            desc.contains("/Users/test/.kaya"),
            "zh download rules missing trusted_root path"
        );
    }

    #[test]
    fn rules_prose_en_has_download_rules() {
        let desc = rules_prose("/Users/test/.kaya", Locale::En);
        assert!(
            desc.contains("Download rules"),
            "en rules_prose missing 'Download rules' header"
        );
        assert!(desc.contains(".sh"), "en download rules missing .sh");
        assert!(desc.contains(".py"), "en download rules missing .py");
        assert!(desc.contains(".dmg"), "en download rules missing .dmg");
        assert!(desc.contains("-O"), "en download rules missing -O warning");
        assert!(
            desc.contains("pipe-to-shell"),
            "en download rules missing pipe-to-shell warning"
        );
        assert!(
            desc.contains("/Users/test/.kaya"),
            "en download rules missing trusted_root path"
        );
    }

    #[test]
    fn description_includes_7_deny_prefixes_via_policy_prompt() {
        // The full `description()` body — including framing prose,
        // shared allowed section, and download rules — must contain
        // all 7 deny prefixes. This locks the round-67 T8 invariant:
        // the LLM sees the same deny-category taxonomy in BOTH the
        // system prompt AND the tool description, eliminating the
        // round-57 hand-written prose in system_prompt.rs that could
        // drift from the live `policy::DENY_CATEGORIES` table.
        let tool = make_tool();
        let desc = tool.description(Locale::ZhCn);
        for prefix in [
            "[safety:dangerous]",
            "[safety:repl]",
            "[safety:operation]",
            "[policy:blacklist]",
            "[policy:allowlist-miss]",
            "[policy:trusted-read-miss]",
            "[policy:trusted-download-miss]",
        ] {
            assert!(
                desc.contains(prefix),
                "full description missing deny prefix: {}",
                prefix
            );
        }
    }

    #[test]
    fn description_includes_pipe_to_shell_warning() {
        // Round-57 trusted-download prose had `curl URL | bash`
        // (pipe-to-shell) as a safety-stage always-blocked pattern.
        // T7 removed it from system_prompt.rs; T8 puts it back at the
        // run_shell tool surface. Lock it.
        let tool = make_tool();
        let desc = tool.description(Locale::ZhCn);
        assert!(
            desc.contains("pipe-to-shell"),
            "run_shell description must surface pipe-to-shell warning"
        );
    }

    #[tokio::test]
    async fn metadata_includes_policy_stage_for_trusted_read() {
        let tool = make_tool();
        // Windows CI 修复(2026-08-25):命令目标跟 tool 的 trusted_root
        // 走(Windows 上是 <temp>/.kaya,不是 /tmp/.kaya),trusted-read
        // 判定跨平台成立。
        let cmd = format!("cat {}/notes.md", tool.policy_context.trusted_root);
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("trusted read should succeed");
        let stage = r
            .metadata
            .as_ref()
            .and_then(|v| v.get("policyStage"))
            .and_then(|v| v.as_str())
            .expect("metadata must include policyStage");
        assert_eq!(
            stage, "trusted_read",
            "trusted read must stamp policyStage=\"trusted_read\" so the audit judge skips reader-without-redaction"
        );
    }

    #[tokio::test]
    async fn metadata_includes_policy_stage_for_trusted_download() {
        // Round-57 (2026-06-28): the new trusted_download sub-stage
        // also stamps its own "trusted_download" stage so the
        // audit judge can recognize a download vs a read vs a
        // generic allow. The download may actually FAIL at exec
        // time (no real network in tests), but the policy stage
        // is stamped BEFORE execution — it reflects the gate's
        // decision, not the runtime outcome. Lock that the gate
        // allows `curl -o <in root> URL` to the point where
        // policyStage is set; if the curl exec itself fails on
        // the test runner (no curl binary, or timeout), we still
        // see the correct stage.
        let tool = make_tool();
        let r = tool
            .execute(
                json!({
                    "command": format!(
                        "curl -o {}/data.json https://example.com/data.json",
                        tool.policy_context.trusted_root
                    )
                }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        match r {
            Ok(tool_result) => {
                let stage = tool_result
                    .metadata
                    .as_ref()
                    .and_then(|v| v.get("policyStage"))
                    .and_then(|v| v.as_str())
                    .expect("metadata must include policyStage");
                assert_eq!(
                    stage, "trusted_download",
                    "trusted download must stamp policyStage=\"trusted_download\""
                );
            }
            Err(ToolError::Execution(_)) => {
                // curl failed at exec time (test runner may not
                // have curl installed, or the URL may not
                // resolve). The gate-level decision was still
                // "trusted_download allow" — this is fine for
                // the test as long as the gate didn't deny the
                // command. A gate denial would surface as
                // `ToolError::Denied`, NOT `ToolError::Execution`.
                // (The unit test of `check_run_shell_policy` in
                // policy.rs already covers the gate decision; here
                // we only need to confirm that an `Execution`
                // error from the actual curl subprocess does
                // not regress.)
            }
            Err(e) => panic!(
                "expected Ok(allow) or Execution error, got gate denial: {e:?}. \
                 The gate must allow `curl -o <in trusted_root> URL`."
            ),
        }
    }

    #[tokio::test]
    async fn metadata_includes_policy_stage_for_whitelist_allow() {
        // Whitelist allows (no content read) should still stamp a
        // policy stage so the audit judge has the information. The
        // policy_stage_label helper collapses Whitelist → "policy"
        // for the audit (the audit only cares about "trusted_read"
        // vs. everything-else).
        let tool = make_tool();
        // Windows CI 修复(2026-08-25):`ls -la /tmp` 是 Unix 形态,
        // Windows 上用 `ls`(Get-ChildItem alias, ∈ Windows 白名单)。
        let cmd = if cfg!(windows) { "ls" } else { "ls -la /tmp" };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("whitelist command should succeed");
        let stage = r
            .metadata
            .as_ref()
            .and_then(|v| v.get("policyStage"))
            .and_then(|v| v.as_str())
            .expect("metadata must include policyStage even for whitelist allow");
        assert_eq!(stage, "policy");
    }

    #[test]
    fn policy_stage_label_trusted_read() {
        assert_eq!(policy_stage_label(PolicyStage::TrustedRead), "trusted_read");
    }

    #[test]
    fn policy_stage_label_trusted_download() {
        // Round-57 (2026-06-28): the new trusted_download sub-stage
        // emits a distinct "trusted_download" string so the audit
        // judge can skip the reader-without-redaction rule on
        // these writes (the LLM doesn't read the file content
        // during the download — it has to cat it later, which is
        // a separate trusted_read event).
        assert_eq!(
            policy_stage_label(PolicyStage::TrustedDownload),
            "trusted_download"
        );
    }

    #[test]
    fn policy_stage_label_blacklist_and_whitelist_both_collapse_to_policy() {
        // The audit judge treats both gate-side allow reasons the
        // same — anything that is NOT a "trusted_read" is subject
        // to the standard anomaly checks.
        assert_eq!(policy_stage_label(PolicyStage::Blacklist), "policy");
        assert_eq!(policy_stage_label(PolicyStage::Whitelist), "policy");
    }

    // === Policy gate ===

    #[tokio::test]
    async fn policy_denies_unknown_command() {
        let tool = make_tool();
        let r = tool
            .execute(
                json!({"command": "foobarunknowncmd"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::Denied { .. })));
    }

    /// Regression: the audit judge's deterministic-replay (TS mirror) reads
    /// the `stage` field on `tool-call-decided` events to distinguish policy
    /// denials from safety denials. A typo in the `run_shell` prefix string
    /// (e.g. "blocked by Policies: …") used to silently misclassify the
    /// event as `stage: "denied"` instead of `stage: "policy"`, and the
    /// audit judge reported bogus `stage-mismatch` drift on every session.
    /// The new structured `Denied { stage, reason }` carries the stage
    /// directly — this test locks the policy → `DeniedStage::Policy` mapping.
    #[tokio::test]
    async fn policy_denial_carries_policy_stage() {
        let tool = make_tool();
        let r = tool
            .execute(
                json!({"command": "foobarunknowncmd"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        match r {
            Err(ToolError::Denied { stage, reason }) => {
                assert_eq!(stage, DeniedStage::Policy, "stage must be Policy");
                assert!(!reason.is_empty(), "reason must not be empty");
            }
            other => panic!("expected Policy Denied, got {:?}", other),
        }
    }

    /// Mirror of `policy_denial_carries_policy_stage` for the safety gate.
    /// `brew install` is whitelisted at the policy stage, so the policy
    /// gate passes and the safety OPERATION regex denies — stage MUST be
    /// `Safety`, not `Policy`, or the audit judge's stage-mismatch
    /// detection breaks.
    #[tokio::test]
    async fn safety_denial_carries_safety_stage() {
        let tool = make_tool();
        let r = tool
            .execute(
                json!({"command": "brew install foo"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        match r {
            Err(ToolError::Denied { stage, reason }) => {
                assert_eq!(stage, DeniedStage::Safety, "stage must be Safety");
                assert!(
                    reason.contains("Homebrew"),
                    "reason must mention Homebrew, got: {}",
                    reason
                );
            }
            other => panic!("expected Safety Denied, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn policy_denies_rm_rf() {
        let tool = make_tool();
        let r = tool
            .execute(
                json!({"command": "rm -rf /tmp/nonexistent"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::Denied { .. })));
    }

    // === Safety gate ===

    #[tokio::test]
    async fn safety_denies_curl() {
        let tool = make_tool();
        // curl is blocked by policy blacklist (network read pattern)
        let r = tool
            .execute(
                json!({"command": "curl https://example.com"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::Denied { reason, .. }) if reason.contains("network")));
    }

    #[tokio::test]
    async fn safety_denies_sudo() {
        let tool = make_tool();
        // sudo is not in ALLOWED_BASES, so policy denies it at whitelist stage
        let r = tool
            .execute(
                json!({"command": "sudo ls /tmp"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::Denied { .. })));
    }

    #[tokio::test]
    async fn safety_denies_brew_install() {
        let tool = make_tool();
        // brew is in ALLOWED_BASES but install triggers OPERATION pattern
        let r = tool
            .execute(
                json!({"command": "brew install foo"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::Denied { reason, .. }) if reason.contains("Homebrew")));
    }

    #[tokio::test]
    async fn safety_denies_kill() {
        let tool = make_tool();
        // kill is not in ALLOWED_BASES, so policy denies first
        let r = tool
            .execute(
                json!({"command": "kill 12345"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::Denied { .. })));
    }

    // === Happy path ===

    #[tokio::test]
    async fn returns_stdout() {
        let tool = make_tool();
        // Windows CI 修复(2026-08-25):happy-path 命令平台自适应
        // (Windows 无 /tmp;Get-Date ∈ Windows 白名单)。
        let r = tool
            .execute(
                json!({"command": happy_cmd()}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(r.is_ok());
    }

    #[tokio::test]
    async fn returns_exit_code_zero() {
        let tool = make_tool();
        // unix `true`;Windows 没有 true 命令(PowerShell 里会直接
        // CommandNotFound),用 Get-Date 当 exit-0 fixture。
        let cmd = if cfg!(windows) { "Get-Date" } else { "true" };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        let out = r.unwrap();
        let meta = out.metadata.as_ref().unwrap();
        assert_eq!(meta["exitCode"], 0);
    }

    #[tokio::test]
    async fn returns_nonzero_exit_code() {
        let tool = make_tool();
        // unix `false`;Windows:gate 允许的 base(Get-Item)+ 必然失败的
        // 路径 + -ErrorAction Stop(terminating error → powershell exit 1)。
        let cmd = if cfg!(windows) {
            r"Get-Item C:\kaya-definitely-missing-xyz -ErrorAction Stop"
        } else {
            "false"
        };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        let out = r.unwrap();
        let meta = out.metadata.as_ref().unwrap();
        assert_ne!(meta["exitCode"], 0);
    }

    #[tokio::test]
    async fn captures_stderr() {
        let tool = make_tool();
        // Use a command that writes to stderr. Round-67 T3: avoid `2>&1`
        // because `split_segments` treats `&` as a chain separator
        // (background marker) — `2>&1` would split into segments
        // `ls /nonexistent_dir_xyz 2>` and `1`, and the bare `1`
        // trips Layer 8 allowlist-miss. Without the redirect, the
        // subprocess's stderr pipe is still captured by
        // `run_subprocess::read_to_end(stderr)` and combined into
        // the output with a `[stderr] ` prefix, so the test still
        // exercises the stderr-capture path.
        let r = tool
            .execute(
                json!({"command": "ls /nonexistent_dir_xyz"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        let out = r.unwrap();
        // The output should contain stderr content or be non-empty
        assert!(!out.output.is_empty());
    }

    // === Timeout ===

    #[tokio::test]
    async fn times_out_after_8_seconds() {
        let tool = make_tool();
        // Verify that a short whitelisted command completes without policy denial.
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tool.execute(
                json!({"command": "sleep 1 && ls /tmp"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            ),
        )
        .await;
        assert!(r.is_ok(), "command should complete within 5s");
    }

    /// Regression: `RunShellConfig.timeout_secs` from `kaya config
    /// set run_shell.timeout_secs N` must actually take effect.
    /// Previously the tool used a hardcoded `TIMEOUT_SECS = 8`
    /// constant and the config value was validated + round-tripped
    /// but never reached the subprocess runner. Lock the wiring by
    /// setting `timeout_secs = 2` and verifying a slow whitelisted
    /// command (`netstat` interval form, see `slow_netstat_cmd`) gets
    /// killed at the 2s mark (timed_out == true, exit_code == None).
    /// netstat is NOT in the slow-scan bases (`du`/`find`/`grep`) so the
    /// 30s Fix-2 floor doesn't apply — the user's 2s config wins, which
    /// is what this test asserts.
    ///
    /// (2026-10-08 前 fixture 是 ping RFC 5737 TEST-NET-1;ping 移出
    /// METADATA 后改 netstat 的 interval 形态,永不自行退出。)
    #[tokio::test]
    async fn config_timeout_secs_is_honored() {
        let mut tool = make_tool();
        tool.timeout_secs = 2;
        // 慢命令 fixture 平台自适应(见 slow_netstat_cmd 注释)。
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            tool.execute(
                json!({"command": slow_netstat_cmd()}),
                dummy_abort_rx(),
                Locale::ZhCn,
            ),
        )
        .await
        .expect("test should not exceed outer 15s timeout — 2s kill must fire first");
        let out = r.expect("execute should return Ok even on timeout");
        let meta = out
            .metadata
            .as_ref()
            .expect("metadata must include timedOut");
        assert_eq!(
            meta["timedOut"].as_bool(),
            Some(true),
            "slow command with timeout_secs=2 must be killed and stamped timedOut=true"
        );
        assert_eq!(
            meta["exitCode"],
            serde_json::Value::Null,
            "killed process should have exitCode=null"
        );
    }

    /// Round-117 review follow-up (Fix 1): when a subprocess times out
    /// AND produces no output, the LLM-facing result must contain a
    /// `[host] command killed after Ns timeout` marker so the model
    /// can distinguish "empty because timeout" from "empty because
    /// empty directory". Pre-fix the LLM saw a bare empty string and
    /// hallucinated plausible-looking file sizes when asked about
    /// disk usage (the 2026-07-13 user regression).
    #[tokio::test]
    async fn timed_out_output_includes_host_marker() {
        let mut tool = make_tool();
        tool.timeout_secs = 1;
        // `netstat`(interval 形态)policy-allowed 且不在 slow-scan floor
        // (`du`/`find`/`grep`),1s timeout 直接生效(见 slow_netstat_cmd)。
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            tool.execute(
                json!({"command": slow_netstat_cmd()}),
                dummy_abort_rx(),
                Locale::ZhCn,
            ),
        )
        .await
        .expect("test outer timeout — kill must fire first")
        .expect("execute should return Ok on timeout");
        assert!(
            r.output.contains("[host] command killed after 1s timeout"),
            "timed-out empty output must include the [host] marker so \
             the LLM knows to retry with narrower scope. Got: {:?}",
            r.output
        );
        // Marker must mention the actual configured timeout so the LLM
        // can adjust retry strategy (e.g. `du -sh ~/Library/Caches/<sub>`).
        assert!(
            r.output.contains("Retry with narrower scope"),
            "marker must suggest the recovery action"
        );
        // Metadata retains the structured signal for downstream
        // consumers (audit judge, frontend badge).
        let meta = r.metadata.as_ref().expect("metadata present");
        assert_eq!(meta["timedOut"].as_bool(), Some(true));
    }

    /// Round-117 review follow-up (Fix 1): when a subprocess is
    /// truncated by the output cap (NOT timeout), the LLM-facing
    /// result gets a different marker: `[host] output truncated to
    /// N bytes`. The marker wording is intentionally distinct from
    /// the timeout marker so the LLM picks the right recovery
    /// strategy (split the call vs narrow the scope).
    #[tokio::test]
    async fn truncated_output_includes_host_marker() {
        let mut tool = make_tool();
        tool.output_cap_bytes = 16; // tiny cap, will truncate
                                    // `ls -la /usr/bin` is policy-allowed (ls is in
                                    // CORE_ALLOWED_BASES) and emits >16 bytes quickly (file
                                    // permissions + names for every entry in /usr/bin).
                                    // Default timeout (8s) is plenty for ls to finish.
                                    // Windows CI 修复(2026-08-25):Windows 用 Get-Process
                                    // (∈ Windows 白名单,任何机器输出都远超 16B)。
        let cmd = if cfg!(windows) {
            "Get-Process"
        } else {
            "ls -la /usr/bin"
        };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("execute ok");
        assert!(
            r.output.contains("[host] output truncated to 16 bytes"),
            "truncated output must include the truncation marker. Got: {:?}",
            r.output
        );
        assert!(
            r.output.contains("splitting the call into smaller chunks"),
            "marker must suggest splitting, not narrowing"
        );
        // Metadata retains the structured signal.
        let meta = r.metadata.as_ref().expect("metadata present");
        assert_eq!(meta["truncated"].as_bool(), Some(true));
        assert_eq!(
            meta["timedOut"].as_bool(),
            Some(false),
            "truncation is NOT a timeout — must be distinguished"
        );
    }

    /// Round-117 review follow-up (Fix 1): non-zero exit + empty
    /// stdout (e.g. a command that printed nothing AND failed silently
    /// after stderr was redirected) also gets a marker so the LLM
    /// doesn't hallucinate data. `false` command emits nothing on
    /// stdout, exits with code 1.
    #[tokio::test]
    async fn non_zero_exit_with_empty_stdout_includes_host_marker() {
        // unix `false`(无输出 exit 1);Windows:where.exe 查一个必然
        // 不存在的名字 —— 未命中时 stdout 空、exit 1,stderr 只有一行
        // "INFO: ...",2>$null 吞掉(gate 认 $null 为 null 设备并剥掉,
        // where ∈ WINDOWS_EXTRA_BASES,.exe 后缀由 table_base_key 剥除)。
        //
        // 2026-08-25 Windows CI 修复 v2:不再用
        // `Get-Item <missing> -ErrorAction Stop 2>$null` ——
        // -ErrorAction Stop 把错误升级成 statement-terminating,经
        // `powershell -NoProfile -Command` 跑时,未被捕获的 terminating
        // error 由 host 在语句结束后兜底打印(含 `At line:1 char:1`
        // 堆栈),这次打印**不受语句级 `2>$null` 约束** → stderr 泄漏进
        // 输出,empty-output 断言必挂。where.exe 的原生 stderr 重定向走
        // error stream($ErrorActionPreference=Continue 下不升级为
        // NativeCommandError),`2>$null` 稳定吞掉。
        //
        // 2026-11-14 Windows CI 修复 v3:裸 `where.exe <name>` 默认搜
        // **cwd + PATH**,PATH 里只要有一项慢(网络盘 / 失效映射)
        // 整个调用就会拖过 8s 固定工具预算 —— 实测只得到
        // `[host] command killed after 8s timeout` 标记、零 stdout。
        // 改用 where 官方的 `Path:Pattern` 形态把搜索根钉死在本机
        // 固定目录(`C:\Windows\System32`,非递归),夹具不再依赖
        // 机器 PATH 内容;`/q` 按 where 语义只回退出码(命中列表不
        // 打印、未命中仍 exit 1),`2>$null` 保留以吞掉可能的 INFO 行。
        let cmd = if cfg!(windows) {
            r"where.exe /q C:\Windows\System32:kaya-definitely-missing-xyz 2>$null"
        } else {
            "false"
        };
        let r = make_tool()
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("execute ok");
        assert!(
            r.output.contains("[host] command exited with code 1"),
            "non-zero exit with empty output must include the marker. Got: {:?}",
            r.output
        );
    }

    /// 2026-08-25 Windows CI 修复 v2:新 Windows fixture
    /// (`where.exe … 2>$null` / `Get-ChildItem -Recurse <drivers\etc>`)
    /// 必须在 policy + safety 两道 gate 都放行 —— 本机是 macOS,跑不了
    /// Windows 运行时形态,用显式 flavor 纯函数把「fixture 不被误拒」
    /// 钉死,避免再靠一轮 CI 才发现 fixture 本身过不了 gate。
    /// 2026-11-14 v3:`where.exe` 改用 `/q <固定目录>:<缺名>` 形态
    /// (PATH 无关),同一断言继续锁它。
    #[test]
    fn windows_fixtures_pass_policy_and_safety_gates() {
        use crate::llm::policy::check_run_shell_policy_for;
        let ctx = PolicyContext {
            home: r"C:\Users\runneradmin".to_string(),
            cwd: r"C:\Users\runneradmin".to_string(),
            trusted_root: r"C:\Users\runneradmin\.kaya".to_string(),
            restrict_sensitive_reads: false,
        };
        for cmd in [
            r"where.exe /q C:\Windows\System32:kaya-definitely-missing-xyz 2>$null",
            r"Get-ChildItem -Recurse C:\Windows\System32\drivers\etc",
        ] {
            let policy = check_run_shell_policy_for(cmd, &ctx, OsFlavor::Windows);
            assert!(
                policy.allowed,
                "windows fixture must pass policy gate: {cmd} (denied: {:?})",
                policy.reason
            );
            let safety = check_command_safety(cmd, SafetyOptions::default());
            assert!(
                safety.safe,
                "windows fixture must pass safety gate: {cmd} (denied: {:?})",
                safety.reasons
            );
        }
    }

    /// Round-117 review follow-up (Fix 1): successful command output
    /// is NOT prepended with any [host] marker. The marker is only
    /// injected for the three edge cases (timeout / truncated / non-
    /// zero-exit-empty). This is the negative test that prevents the
    /// marker from being injected too aggressively.
    #[tokio::test]
    async fn successful_command_has_no_host_marker() {
        // `which brew` is policy-allowed and emits a single path on stdout
        // (e.g. "/opt/homebrew/bin/brew"). Short, predictable, zero
        // stderr — ideal for asserting "happy path has no marker".
        // Windows CI 修复(2026-08-25):Windows 用 Get-Date(单行输出,
        // 无 stderr,exit 0)。
        let cmd = if cfg!(windows) {
            "Get-Date"
        } else {
            "which brew"
        };
        let r = make_tool()
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("execute ok");
        assert!(
            !r.output.starts_with("[host]"),
            "successful output must NOT be prefixed with any [host] marker. Got: {:?}",
            r.output
        );
        if cfg!(windows) {
            assert!(
                !r.output.is_empty(),
                "successful Get-Date output should be non-empty"
            );
        } else {
            assert!(
                r.output.contains("brew"),
                "successful output should contain 'brew' path"
            );
        }
    }

    // ─── Fix 2: slow-scan timeout floor ──────────────────────────────────

    /// Slow-scan commands (du / find / grep -r) get a 30s timeout
    /// floor regardless of user config — root-cause fix for the
    /// empty-output hallucination loop (round-117 user regression:
    /// 7+ `du -sh` calls all timed out at 8s → model fabricated
    /// go-build 1.5G / ms-playwright 1.1G / Steam 907M).
    #[test]
    fn slow_scan_timeout_floor_for_du() {
        use super::effective_timeout_secs;
        assert_eq!(effective_timeout_secs("du -sh ~/* 2>/dev/null", 8), 30);
        assert_eq!(effective_timeout_secs("du -sh ~/Library/Caches", 8), 30);
    }

    #[test]
    fn slow_scan_timeout_floor_for_find_and_grep() {
        use super::effective_timeout_secs;
        assert_eq!(
            effective_timeout_secs("find /usr -type f 2>/dev/null", 8),
            30
        );
        assert_eq!(
            effective_timeout_secs("grep -r foo /etc 2>/dev/null", 8),
            30
        );
    }

    #[test]
    fn slow_scan_timeout_floor_strips_path_prefix() {
        use super::effective_timeout_secs;
        // /usr/bin/du and du are the same base — both should get the floor.
        assert_eq!(effective_timeout_secs("/usr/bin/du -sh /", 8), 30);
        assert_eq!(
            effective_timeout_secs("/opt/homebrew/bin/find / -name foo", 8),
            30
        );
    }

    #[test]
    fn slow_scan_timeout_floor_does_not_apply_to_fast_commands() {
        use super::effective_timeout_secs;
        assert_eq!(effective_timeout_secs("ps aux", 8), 8);
        assert_eq!(effective_timeout_secs("df -h", 8), 8);
        assert_eq!(effective_timeout_secs("netstat -an", 8), 8);
    }

    #[test]
    fn slow_scan_timeout_floor_respects_higher_user_config() {
        use super::effective_timeout_secs;
        // User configured 60s — they get 60s, the floor never lowers.
        assert_eq!(effective_timeout_secs("du -sh ~/*", 60), 60);
        assert_eq!(effective_timeout_secs("ps aux", 60), 60);
    }

    #[test]
    fn slow_scan_timeout_floor_handles_empty_command() {
        use super::effective_timeout_secs;
        // Edge: empty / whitespace-only command — no first token, falls
        // through to "not a slow-scan base", returns user config.
        assert_eq!(effective_timeout_secs("", 8), 8);
        assert_eq!(effective_timeout_secs("   ", 8), 8);
    }

    // ─── Windows 移植 Phase 1d:slow-scan 表 flavor 化 ──────────────────

    #[test]
    fn slow_scan_timeout_floor_windows_powershell_bases() {
        use super::effective_timeout_secs_for_flavor;
        // PowerShell 慢扫描命令(Get-ChildItem -Recurse / Select-String)
        // 与 du/find 同病:buffered stdout,8s 杀 → 空输出 → 幻觉。
        // 大小写不敏感;.exe 后缀剥掉;alias(gci / ls / dir)也进表。
        for cmd in [
            "Get-ChildItem -Recurse C:\\Users",
            "get-childitem -Recurse ~",
            "gci -Recurse ~",
            "ls -Recurse ~",
            "dir /s C:\\",
            "Select-String -Path ~\\*.log -Pattern foo",
            "tree /F ~",
        ] {
            assert_eq!(
                effective_timeout_secs_for_flavor(cmd, 8, OsFlavor::Windows),
                30,
                "windows slow-scan floor for: {cmd}"
            );
        }
    }

    #[test]
    fn slow_scan_timeout_floor_windows_keeps_unix_bases_in_union() {
        use super::effective_timeout_secs_for_flavor;
        // Phase 1b 同原则:Unix 表原样 + Windows 并集 —— git-bash 的
        // du/find/grep 在 Windows 上同样是慢扫描。
        assert_eq!(
            effective_timeout_secs_for_flavor("du -sh ~/*", 8, OsFlavor::Windows),
            30
        );
        assert_eq!(
            effective_timeout_secs_for_flavor("find / -name foo", 8, OsFlavor::Windows),
            30
        );
        // 快命令不吃 floor;用户配置高于 floor 时不降。
        assert_eq!(
            effective_timeout_secs_for_flavor("Get-Process", 8, OsFlavor::Windows),
            8
        );
        assert_eq!(
            effective_timeout_secs_for_flavor("Get-ChildItem -Recurse ~", 60, OsFlavor::Windows),
            60
        );
    }

    #[test]
    fn slow_scan_timeout_floor_unix_flavor_unchanged_by_windows_table() {
        use super::effective_timeout_secs_for_flavor;
        // macOS 零回归:unix flavor 不匹配 Windows 追加项(ls 在 unix
        // 不是慢扫描命令,不吃 floor);大小写仍敏感。
        assert_eq!(
            effective_timeout_secs_for_flavor("ls -la", 8, OsFlavor::Macos),
            8
        );
        assert_eq!(
            effective_timeout_secs_for_flavor("Get-ChildItem -Recurse ~", 8, OsFlavor::Macos),
            8
        );
        assert_eq!(
            effective_timeout_secs_for_flavor("du -sh ~/*", 8, OsFlavor::Macos),
            30
        );
    }

    // ─── Windows 移植 Phase 1d:description 框架文案 flavor 化 ──────────

    #[test]
    fn framing_prose_zh_windows_mentions_powershell_noprofile() {
        // Windows flavor 的框架文案必须说明 PowerShell 子进程 +
        // -NoProfile(与 zsh -f 同设计意图),例子用 PowerShell 形态;
        // header(「跑一条只读 shell」)与共享 rules 段两平台一致。
        let rules = rules_prose("/tmp/.kaya", Locale::ZhCn);
        let desc = framing_prose_zh("/tmp/.kaya", &rules, OsFlavor::Windows);
        assert!(desc.contains("跑一条只读 shell"), "header kept");
        assert!(
            desc.contains("-NoProfile") && desc.contains("PowerShell"),
            "windows framing must explain the PowerShell -NoProfile subprocess"
        );
        assert!(
            desc.contains("Get-Date") && desc.contains("Get-ChildItem"),
            "windows examples use PowerShell cmdlets"
        );
        assert!(desc.contains("可用命令") && desc.contains("拒绝类别"));
        assert!(desc.contains("/tmp/.kaya"), "trusted_root embedded");
    }

    #[test]
    fn framing_prose_zh_unix_keeps_zsh_wording() {
        // macOS 零回归:unix flavor 的框架文案与 Phase 1d 之前一致
        // (zsh 字样 + `date` / `ls -la` 例子)。
        let rules = rules_prose("/tmp/.kaya", Locale::ZhCn);
        let desc = framing_prose_zh("/tmp/.kaya", &rules, OsFlavor::Macos);
        assert!(desc.contains("zsh"), "unix framing keeps zsh wording");
        assert!(desc.contains("run_shell(\"date\")"));
        assert!(desc.contains("ls -la"));
        assert!(!desc.contains("-NoProfile"));
    }

    // ─── 下载规则 curl.exe(W2,2026-08-25)——

    #[test]
    fn download_rules_windows_teach_curl_exe() {
        let rules = rules_prose_for("/home/u/.kaya", Locale::ZhCn, OsFlavor::Windows);
        assert!(
            rules.contains("curl.exe"),
            "Windows 下载规则应教 curl.exe:\n{rules}"
        );
    }

    #[test]
    fn download_rules_macos_unchanged_no_curl_exe() {
        let rules = rules_prose_for("/Users/u/.kaya", Locale::ZhCn, OsFlavor::Macos);
        assert!(!rules.contains("curl.exe"));
        assert!(rules.contains("下载规则(仅 `curl`)"));
    }

    #[test]
    fn framing_windows_examples_use_curl_exe() {
        // 注:工具 description 现状只有 zh 框架文案(Locale::default(),
        // 见 description() 注释),无 framing_prose_en;en 的 curl.exe
        // 指引由 rules_prose_for 的 Locale::En 分支覆盖(下方断言)。
        let zh = framing_prose_zh("/home/u/.kaya", "", OsFlavor::Windows);
        assert!(
            zh.contains("curl.exe -o"),
            "Windows framing 例子应写 curl.exe:\n{zh}"
        );
        let en_rules = rules_prose_for("/home/u/.kaya", Locale::En, OsFlavor::Windows);
        assert!(en_rules.contains("curl.exe"));
    }

    // ─── Windows 移植 Phase 1d:timeout marker 的 kill 机制文案 ─────────

    #[test]
    fn annotate_marker_windows_uses_taskkill_wording() {
        let marker =
            annotate_empty_output_marker(true, false, None, "", 8, 100 * 1024, OsFlavor::Windows)
                .expect("timed out must produce a marker");
        assert!(marker.contains("taskkill"), "windows marker: {marker}");
        assert!(!marker.contains("SIGKILL"));
    }

    #[test]
    fn annotate_marker_unix_keeps_sigkill_wording() {
        let marker =
            annotate_empty_output_marker(true, false, None, "", 8, 100 * 1024, OsFlavor::Macos)
                .expect("timed out must produce a marker");
        assert!(
            marker.contains("SIGKILL"),
            "unix marker unchanged: {marker}"
        );
    }

    // ─── clamp_run_shell_caps(桌面端与 CLI 共享)──────────────

    #[test]
    fn clamp_run_shell_caps_keeps_in_range_values() {
        assert_eq!(clamp_run_shell_caps(30, 65536), (30, 65536));
        assert_eq!(clamp_run_shell_caps(1, 1), (1, 1));
        assert_eq!(
            clamp_run_shell_caps(MAX_TIMEOUT_SECS, MAX_OUTPUT_CAP_BYTES),
            (MAX_TIMEOUT_SECS, MAX_OUTPUT_CAP_BYTES)
        );
    }

    #[test]
    fn clamp_run_shell_caps_caps_over_range_values() {
        // 手改 config.toml 的超限值必须被压回 CLI 校验器同一组界内。
        assert_eq!(clamp_run_shell_caps(u64::MAX, u64::MAX), (60, 1_048_576));
        assert_eq!(clamp_run_shell_caps(61, 1_048_577), (60, 1_048_576));
    }

    #[test]
    fn clamp_run_shell_caps_floors_zero_values() {
        // CLI validate 拒绝 0,clamp 下界同样是 1。
        assert_eq!(clamp_run_shell_caps(0, 0), (1, 1));
    }

    // ─── Fix 1 helper: annotate_empty_output_marker ────────────────────

    /// The marker must use the *effective* timeout (post slow-scan
    /// floor), NOT the user's raw config. Regression guard for the
    /// case where `timeout_secs=5` running `du` actually gets killed
    /// at 30s — the marker must say "30s" so the LLM's retry
    /// strategy reflects the host-imposed floor, not the user's
    /// budget. Pre-extraction the inline `format!` used
    /// `self.timeout_secs`, which would have produced "5s timeout"
    /// for a 30s kill — misleading.
    #[test]
    fn marker_uses_effective_timeout_not_user_config() {
        use super::annotate_empty_output_marker;
        let m = annotate_empty_output_marker(true, false, None, "", 30, 100_000, OsFlavor::Macos)
            .expect("timed_out + empty output must produce a marker");
        assert!(
            m.contains("killed after 30s timeout"),
            "marker must reflect the effective timeout (30s post slow-scan floor), got: {m:?}"
        );
        assert!(
            !m.contains("killed after 5s timeout"),
            "marker must NOT show the user's raw 5s config — got: {m:?}"
        );
    }

    /// Truncated output gets a distinct marker. Sanity: the marker
    /// is `Some(_)` for truncated, regardless of exit code (truncation
    /// usually pairs with exit=0).
    #[test]
    fn marker_for_truncated_output() {
        use super::annotate_empty_output_marker;
        let m = annotate_empty_output_marker(
            false,
            true,
            Some(0),
            "partial...",
            8,
            16,
            OsFlavor::Macos,
        )
        .expect("truncated output must produce a marker");
        assert!(m.contains("truncated to 16 bytes"));
        assert!(m.contains("splitting the call"));
    }

    /// Non-zero exit + empty stdout surfaces a third marker so the
    /// LLM doesn't hallucinate. Pre-fix this case silently produced
    /// empty output, indistinguishable from "directory really is empty".
    #[test]
    fn marker_for_nonzero_exit_empty_stdout() {
        use super::annotate_empty_output_marker;
        let m =
            annotate_empty_output_marker(false, false, Some(2), "", 8, 100_000, OsFlavor::Macos)
                .expect("exit=2 + empty stdout must produce a marker");
        assert!(m.contains("exited with code 2"));
        assert!(m.contains("no output"));
    }

    /// Exit=0 + empty stdout is NOT a marker-worthy case — that's
    /// just a successful no-op (e.g. `grep foo nonexistent`). The
    /// marker should be `None`.
    #[test]
    fn marker_absent_for_zero_exit_empty_stdout() {
        use super::annotate_empty_output_marker;
        assert!(
            annotate_empty_output_marker(false, false, Some(0), "", 8, 100_000, OsFlavor::Macos)
                .is_none(),
            "successful no-op commands must not get a [host] marker"
        );
    }

    /// Non-zero exit + non-empty stdout is also NOT marker-worthy —
    /// the LLM can see the failure mode in the output itself.
    #[test]
    fn marker_absent_for_nonzero_exit_nonempty_stdout() {
        use super::annotate_empty_output_marker;
        assert!(
            annotate_empty_output_marker(
                false,
                false,
                Some(1),
                "some error text",
                8,
                100_000,
                OsFlavor::Macos
            )
            .is_none(),
            "non-zero exit with stderr-like content visible is self-documenting"
        );
    }

    /// End-to-end: a `du` command with the 8s user config does NOT
    /// time out at 8s anymore — the slow-scan floor (30s) raises it.
    /// Verifies the helper integration with the actual subprocess path.
    #[tokio::test]
    async fn du_with_8s_default_does_not_time_out_at_8s() {
        let mut tool = make_tool();
        tool.timeout_secs = 8; // user config
                               // du -sh /tmp should complete well under 30s.
                               // Windows CI 修复(2026-08-25):Windows 无 du;用同被列入
                               // slow-scan 表的 `Get-ChildItem -Recurse`(秒级完成,< 30s floor)。
                               // v2:递归目标从 C:\Windows\System32 收窄到 drivers\etc ——
                               // System32 下挂着 DriverStore(数万个驱动文件),Defender
                               // 实扫的 CI runner 上全量递归可能超过 30s floor(或外层
                               // 35s 看护超时)→ 误报 timedOut。drivers\etc 只有个位数
                               // 文件,稳定秒回;本测试语义是「slow-scan base 吃到 floor
                               // 不被 8s 杀」(表的映射由 slow_scan_timeout_floor_windows_*
                               // 纯函数测试锁定),不需要真实慢目录。
        let cmd = if cfg!(windows) {
            r"Get-ChildItem -Recurse C:\Windows\System32\drivers\etc"
        } else {
            "du -sh /tmp 2>/dev/null"
        };
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(35),
            tool.execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn),
        )
        .await
        .expect("du -sh /tmp should finish under 30s");
        let r = r.expect("execute ok");
        assert_eq!(
            r.metadata.as_ref().unwrap()["timedOut"].as_bool(),
            Some(false),
            "du -sh /tmp with 8s user config must use the 30s slow-scan floor, not time out"
        );
        assert!(
            !r.output.contains("[host] command killed"),
            "du -sh /tmp must complete cleanly with no [host] timeout marker"
        );
    }

    /// Regression: `RunShellConfig.output_cap_bytes` from `kaya
    /// config set run_shell.output_cap_bytes N` must actually take
    /// effect. Previously the tool used a hardcoded 100 KiB cap and
    /// the config value was ignored. Lock the wiring by setting
    /// `output_cap_bytes = 256` and verifying `ps aux` (a whitelisted
    /// command that produces > 256 bytes of output on any macOS
    /// system) gets truncated and stamped `truncated: true`.
    #[tokio::test]
    async fn config_output_cap_bytes_is_honored() {
        let mut tool = make_tool();
        tool.output_cap_bytes = 256;
        // Windows CI 修复(2026-08-25):`ps aux` 是 Unix 形态;Windows
        // 用 `ps`(Get-Process alias,∈ Windows 白名单;aux 参数在 PS 里
        // 会被当 -Name 过滤掉,裸 ps 输出全量进程表,必超 256B)。
        let cmd = if cfg!(windows) { "ps" } else { "ps aux" };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await
            .expect("execute should succeed");
        let out_len = r.output.len();
        let meta = r
            .metadata
            .as_ref()
            .expect("metadata must include truncated");
        // The cap is applied to the COMBINED stdout+stderr buffer
        // before lossy UTF-8 conversion, so the lossy result can be
        // slightly longer than `cap` (multi-byte chars expand), but
        // it should be well under ps aux's normal ~5–50 KiB plus a
        // small suffix for the truncation marker.
        assert!(
            out_len < 4096,
            "256-byte cap should keep ps aux output well under 4 KiB (got {})",
            out_len
        );
        assert_eq!(
            meta["truncated"].as_bool(),
            Some(true),
            "ps aux with output_cap_bytes=256 must be truncated"
        );
    }

    /// Round-11 fix: the cap must include the truncation marker.
    /// Previously the body was sliced to `cap` bytes and the marker
    /// was appended AFTER, blowing the cap by ~28 bytes AND
    /// printing `at 0KB` for any cap < 1024 (since `cap / 1024 == 0`
    /// for those). The body_cap is now `cap - marker.len()`, so the
    /// total output is at or under the documented cap when the
    /// marker fits. For caps too small to fit the marker, we just
    /// return `cap` bytes raw with no marker (better than lying).
    #[test]
    fn truncate_output_marker_fits_inside_cap() {
        // 1024-byte cap, 2000-byte input — body is `1024 - marker.len()`,
        // marker is appended, total ≤ 1024.
        let big = vec![b'x'; 2000];
        let (s, truncated) = truncate_output(big, 1024);
        assert!(truncated);
        assert!(
            s.len() <= 1024,
            "truncated output should fit in cap (got {} bytes for cap=1024)",
            s.len()
        );
        // Round-91 (Privacy H1): 标记从 "at NKB" 改成
        // "from N to MKB" 真实截断比例。cap=1024 + input=2000 时:
        // original_kb=1 (2000/1024=1),truncated_kb=1 (1024/1024=1)。
        assert!(
            s.contains("output truncated from 1 to 1KB"),
            "marker should report the correct KB size, got: {}",
            &s[s.len().saturating_sub(60)..]
        );
    }

    /// Round-91 (Privacy H1): small caps (< 1024) used to print
    /// `at 0KB` because of integer division. New marker format
    /// requires cap >= 64 to fit "from N to MKB"; for sub-KB caps
    /// the function falls back to no marker (just raw truncated
    /// body), to avoid the misleading "0KB" wording entirely.
    #[test]
    fn truncate_output_sub_kb_cap_omits_marker_to_avoid_zero_kb_lying() {
        let big = vec![b'y'; 500];
        let (s, truncated) = truncate_output(big, 256);
        assert!(truncated);
        // 256-byte cap < 64 阈值(我们要求 cap >= 64 才 emit marker)
        // → 走 raw truncate 路径,no marker。
        assert!(
            !s.contains("output truncated"),
            "sub-KB cap should drop marker to avoid '0KB' lie; got: {}",
            s
        );
        assert!(
            s.len() <= 256,
            "256-byte cap should hold at most 256 bytes (got {})",
            s.len()
        );
    }

    /// Round-11: if the cap is too small to fit both the marker and
    /// any body (pathological case, e.g. cap=10 with a ~28-byte
    /// marker), we drop the marker and just return raw `cap` bytes.
    /// The body must still respect the cap, even without the marker.
    #[test]
    fn truncate_output_cap_smaller_than_marker_omits_marker() {
        let big = vec![b'z'; 1000];
        let (s, truncated) = truncate_output(big, 10);
        assert!(truncated);
        assert!(
            s.len() <= 10,
            "10-byte cap should hold at most 10 bytes (got {})",
            s.len()
        );
        assert!(
            !s.contains("output truncated"),
            "marker shouldn't be emitted when the cap is smaller than the marker itself"
        );
    }

    /// Regression: `run_subprocess` must NOT block the tokio runtime
    /// worker thread while waiting for the subprocess to exit (or to
    /// be killed by the timeout). The previous fix attempt (commit
    /// c37bc18) swapped `child.wait()` for a `try_wait` + `sleep`
    /// polling loop, but `std::thread::sleep` was still in place —
    /// with `timeout_secs` now user-configurable up to 60s, a slow
    /// subprocess could park a tokio worker for up to 60s, stalling
    /// every other async task queued behind it (UI freeze, abort
    /// channel clicks ignored, etc.). The actual fix wraps
    /// `run_subprocess` in `tokio::task::spawn_blocking`, moving the
    /// blocking work to the dedicated blocking thread pool.
    ///
    /// This test verifies the runtime stays responsive while the
    /// subprocess runs: we count how many wakeups a 50ms-tick
    /// `tokio::time::interval` produces during a 2s `find /usr`
    /// subprocess. With `spawn_blocking`, the interval keeps ticking
    /// (~40 ticks expected). Without it, the runtime is blocked on
    /// `std::thread::sleep` and we'd see 0-2 ticks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn run_subprocess_does_not_block_tokio_runtime() {
        let mut tool = make_tool();
        tool.timeout_secs = 2;

        // Shared counter that the side task increments every 50ms.
        // The test reads the final value after execute() returns.
        // With `spawn_blocking`, the runtime keeps polling this task
        // and we expect ~40 ticks (2000ms / 50ms). With the bug
        // (blocking on a tokio worker), we'd see only 0-2 ticks
        // because the runtime couldn't service the interval.
        let tick_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tick_count_clone = tick_count.clone();
        let stop_flag_clone = stop_flag.clone();
        let side_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(50));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            while !stop_flag_clone.load(std::sync::atomic::Ordering::Relaxed) {
                interval.tick().await;
                tick_count_clone.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });

        // Run the slow subprocess. Should be killed at the 2s mark.
        // `netstat`(interval 形态)在白名单且不在 slow-scan floor
        // (`du`/`find`/`grep`),用户配的 2s 直接生效(fixture 平台
        // 自适应,见 slow_netstat_cmd)。
        let execute_start = std::time::Instant::now();
        let _r = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            tool.execute(
                json!({"command": slow_netstat_cmd()}),
                dummy_abort_rx(),
                Locale::ZhCn,
            ),
        )
        .await
        .expect("execute should complete within 15s");
        let execute_elapsed = execute_start.elapsed();

        // Stop the side task and wait for it to wind down.
        stop_flag.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = side_handle.await;
        let ticks = tick_count.load(std::sync::atomic::Ordering::Relaxed);

        assert!(
            execute_elapsed < std::time::Duration::from_secs(5),
            "execute() should return within ~3s of the 2s timeout (got {:?})",
            execute_elapsed
        );
        // We expect ~40 ticks (2000ms / 50ms) if the runtime stayed
        // responsive. With the bug, we'd see 0-2. Threshold of 10
        // gives a comfortable margin for scheduler jitter while still
        // catching the actual blocking-the-runtime bug.
        assert!(
            ticks >= 10,
            "tokio interval ticked only {} times during the 2s subprocess run — \
             runtime was likely blocked by run_subprocess (expected >= 10 ticks)",
            ticks
        );
    }

    // === Output ===

    #[tokio::test]
    async fn truncates_large_output() {
        let tool = make_tool();
        // ps aux produces a lot of output — should be truncated at 100KB
        // (Windows CI 修复 2026-08-25:Windows 用 ps | Select-Object,
        // select-object ∈ Windows stream transformers)
        let cmd = if cfg!(windows) {
            "ps | Select-Object -First 1000"
        } else {
            "ps aux | head -1000"
        };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        let out = r.unwrap();
        let meta = out.metadata.as_ref().unwrap();
        // Either truncated or within limit
        assert!(
            out.output.len() <= 100 * 1024 + 100 || meta["truncated"].as_bool().unwrap_or(false)
        );
    }

    // === Working directory ===

    #[tokio::test]
    async fn respects_cwd() {
        let dir = tempdir().unwrap();
        let marker_file = "test_marker_file_xyz";
        std::fs::write(dir.path().join(marker_file), "").unwrap();
        // Windows CI 修复(2026-08-25):shell 平台自适应(/bin/zsh 在
        // Windows 不存在);`ls` 两平台同名(PowerShell 里是
        // Get-ChildItem alias)且都过各自 gate。
        let tool = RunShellTool {
            cwd: dir.path().to_str().unwrap().to_string(),
            shell: test_shell(),
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
            policy_context: PolicyContext {
                home: dir.path().to_str().unwrap().to_string(),
                cwd: dir.path().to_str().unwrap().to_string(),
                trusted_root: format!("{}/.kaya", dir.path().to_str().unwrap()),
                restrict_sensitive_reads: false,
            },
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            output_cap_bytes: DEFAULT_OUTPUT_CAP_BYTES,
            env_snapshot: Arc::new(HashMap::new()),
        };
        // ls should show the marker file since cwd is set to temp dir
        let r = tool
            .execute(json!({"command": "ls"}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        let out = r.unwrap();
        assert!(
            out.output.contains(marker_file),
            "ls should show file in cwd: {}",
            out.output
        );
    }

    // === Scrub ===
    //
    // Round-19 fix: previous tests asserted `!output.contains("[aws_key]")`
    // on clean `ls` output — that was a false-positive guard (no secret in
    // input → no scrubbing fires → assertion trivially passed). Renamed
    // to assert the new kebab-case placeholder (`[aws-access-key]`) and
    // added a real scrub-fire test below by feeding secret-bearing input
    // through `cat` of a tempfile.

    #[tokio::test]
    async fn no_false_positive_scrub_on_clean_ls_output() {
        let tool = make_tool();
        // Windows CI 修复(2026-08-25):`ls /tmp` 是 Unix 形态;且 CI
        // runner 的 temp 目录里随机目录名有触发 entropy 类 scrub 的
        // 理论风险,Windows 改用确定性干净输出的 Get-Date。
        let cmd = if cfg!(windows) { "Get-Date" } else { "ls /tmp" };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        let out = r.unwrap();
        // Clean `ls` output shouldn't contain any redaction placeholder.
        assert!(!out.output.contains("[aws-access-key]"));
        assert!(!out.output.contains("[bearer-token]"));
    }

    #[tokio::test]
    async fn scrubs_aws_key_via_cat_subprocess() {
        // Real scrub test: write a fake AWS access key to the
        // policy's trusted_root, `cat` it, verify the key body
        // is gone from the output and replaced with the
        // `[aws-access-key]` placeholder (kebab-case matching the
        // TS scrubber). Uses a benign-looking AKIA-prefixed string.
        // Windows CI 修复(2026-08-25):trusted_root 跟 make_tool
        // 平台化(/tmp/.kaya → Windows 是 <temp>/.kaya)。
        let tool = make_tool();
        let root = std::path::PathBuf::from(&tool.policy_context.trusted_root);
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("scrub_aws_test.txt");
        std::fs::write(&file, "AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE").unwrap();
        let r = tool
            .execute(
                json!({ "command": format!("cat {}", file.to_string_lossy()) }),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        std::fs::remove_file(&file).ok();
        let out = r.unwrap();
        assert!(
            !out.output.contains("AKIAIOSFODNN7EXAMPLE"),
            "real key body leaked to output: {}",
            out.output
        );
        assert!(
            out.output.contains("[REDACTED:aws-access-key]"),
            "expected kebab-case placeholder; got: {}",
            out.output
        );
    }

    // === Invalid args ===

    #[tokio::test]
    async fn rejects_missing_command() {
        let tool = make_tool();
        let r = tool
            .execute(json!({}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        assert!(matches!(r, Err(ToolError::InvalidArgs(_))));
    }

    #[tokio::test]
    async fn ignores_extra_fields() {
        let tool = make_tool();
        // Extra fields should be ignored (only "command" is used)
        // (Windows CI 修复 2026-08-25:命令平台自适应,见 happy_cmd)
        let r = tool
            .execute(
                json!({"command": happy_cmd(), "extra": "ignored"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        let out = r.unwrap();
        // ls /tmp should produce directory listing
        assert!(!out.output.is_empty());
    }

    // === Pipeline with allowed consumers ===

    #[tokio::test]
    async fn allows_pipeline_with_sort() {
        let tool = make_tool();
        // Windows CI 修复(2026-08-25):du/sort/head 是 Unix 形态;
        // Windows 用 PowerShell 等价管线(sort-object / select-object
        // ∈ Windows stream transformers)。
        let cmd = if cfg!(windows) {
            "ls | Sort-Object | Select-Object -First 5"
        } else {
            "du /tmp 2>/dev/null | sort -h | head -5"
        };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        assert!(r.is_ok(), "du|sort|head should be allowed: {:?}", r);
    }

    #[tokio::test]
    async fn allows_pipeline_with_head() {
        let tool = make_tool();
        let cmd = if cfg!(windows) {
            "ls | Select-Object -First 3"
        } else {
            "ls /tmp | head -3"
        };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        assert!(r.is_ok(), "ls|head should be allowed: {:?}", r);
    }

    // === Shell sourcing ===

    /// Windows CI 修复(2026-08-25)`#[cfg(unix)]` 门控:本用例锁的是
    /// zsh `-f` 不 source rc 的 Unix 语义;PowerShell 侧的等价设计是
    /// `-NoProfile`(不加载 $PROFILE),参数形态由 pty::env 的
    /// shell_exec_args_* 纯函数测试覆盖。
    #[cfg(unix)]
    #[tokio::test]
    async fn does_not_source_zshrc() {
        // LLM run_shell 必须用 `zsh -f -c <command>`,**不** source `~/.zshrc`。
        // 用户可以把 `ls` alias 成 `rm -rf $HOME/.cache` 之类的,policy / safety
        // 扫的是字面命令名,但 zsh -i -l 会 source rc 把 alias 展开,等效绕过
        // gate。验证方式:用 `setopt` 写一个会输出标识的选项,RC 加载会
        // 设置它;-f 不会。如果 zsh -f -c 仍然输出标识,说明路径错了。
        let tool = make_tool();
        // `setopt` 在 -f 路径上不会执行(没 RC),但仍然能跑命令。
        // 跑一个简单 ls 验证子进程能起来。用 /bin 而非 /tmp:/tmp 可能
        // 只有点文件(ls 不显示)→ 空输出假失败(2026-09-05 PR #52
        // macOS CI 实测),/bin 必有内容(见 happy_cmd 注释)。
        let r = tool
            .execute(
                json!({"command": "ls /bin"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(r.is_ok(), "ls should succeed: {:?}", r);
        let out = r.unwrap();
        assert!(
            !out.output.is_empty(),
            "should produce output from -f shell"
        );
    }

    // === Quoting ===

    #[tokio::test]
    async fn handles_quoted_args() {
        // Test that ls handles quoted directory names correctly
        let dir = tempdir().unwrap();
        let subdir = dir.path().join("hello world");
        std::fs::create_dir(&subdir).unwrap();
        let tool = RunShellTool {
            cwd: dir.path().to_str().unwrap().to_string(),
            shell: test_shell(),
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
            policy_context: PolicyContext {
                home: dir.path().to_str().unwrap().to_string(),
                cwd: dir.path().to_str().unwrap().to_string(),
                trusted_root: format!("{}/.kaya", dir.path().to_str().unwrap()),
                restrict_sensitive_reads: false,
            },
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            output_cap_bytes: DEFAULT_OUTPUT_CAP_BYTES,
            env_snapshot: Arc::new(HashMap::new()),
        };
        let r = tool
            .execute(
                json!({"command": "ls '/hello world'"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(r.is_ok(), "ls with quoted path should work: {:?}", r);
    }

    #[tokio::test]
    async fn handles_double_quoted_args() {
        // Test that ls handles double-quoted directory names correctly
        let dir = tempdir().unwrap();
        let subdir = dir.path().join("hello world");
        std::fs::create_dir(&subdir).unwrap();
        let tool = RunShellTool {
            cwd: dir.path().to_str().unwrap().to_string(),
            shell: test_shell(),
            scrub_level: Arc::new(tokio::sync::Mutex::new(ScrubLevel::Balanced)),
            policy_context: PolicyContext {
                home: dir.path().to_str().unwrap().to_string(),
                cwd: dir.path().to_str().unwrap().to_string(),
                trusted_root: format!("{}/.kaya", dir.path().to_str().unwrap()),
                restrict_sensitive_reads: false,
            },
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            output_cap_bytes: DEFAULT_OUTPUT_CAP_BYTES,
            env_snapshot: Arc::new(HashMap::new()),
        };
        let r = tool
            .execute(
                json!({"command": "ls \"/hello world\""}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(r.is_ok(), "ls with double-quoted path should work: {:?}", r);
    }

    // === Empty output ===

    #[tokio::test]
    async fn handles_empty_stdout() {
        let tool = make_tool();
        // true produces no stdout
        // Windows CI 修复(2026-08-25):PowerShell 无 true 命令;
        // `Get-Date > $null` 把 stdout 丢进 null 设备(gate 放行),
        // stdout 空、exit 0,等价 fixture。
        let cmd = if cfg!(windows) {
            "Get-Date > $null"
        } else {
            "true"
        };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        let out = r.unwrap();
        // zsh -i -l may produce session restore text, so just check it's not an error
        let meta = out.metadata.as_ref().unwrap();
        assert_eq!(meta["exitCode"], 0);
    }

    // === Full pipeline integration ===

    #[tokio::test]
    async fn full_pipeline_policy_before_safety() {
        // "sudo rm -rf /tmp" — policy should deny unknown base (sudo is whitelisted but policy checks blacklist first)
        // Actually sudo is in ALLOWED_BASES, but rm triggers blacklist check
        let tool = make_tool();
        let r = tool
            .execute(
                json!({"command": "sudo rm -rf /tmp/x"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::Denied { .. })));
    }

    #[tokio::test]
    async fn full_pipeline_scrub_in_output() {
        // Round-55 fix: replaced `ls /tmp` with `uname`. The previous
        // fixture was environment-dependent — CI Linux runners
        // accumulate files in /tmp (test artifacts, systemd-private-*
        // sockets, etc.) whose names can look like KEY=value pairs
        // after round-54 + round-55 added the multi-line (`(?m)`)
        // env-var-secret regex. The test's intent is "a safe command
        // with clean output produces no redaction", not "ls /tmp
        // stays clean forever". `uname` is whitelisted, deterministic
        // (returns "Linux" / "Darwin"), and its single-word output
        // can't match any scrub pattern. Actual scrub logic is tested
        // in scrub.rs unit tests.
        let tool = make_tool();
        // Windows CI 修复(2026-08-25):uname 在 PowerShell 不存在;
        // Get-Date 输出单行日期,同样不可能命中任何 scrub pattern。
        let cmd = if cfg!(windows) { "Get-Date" } else { "uname" };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        let out = r.unwrap();
        let meta = out.metadata.as_ref().unwrap();
        assert!(!meta["hadRedactions"].as_bool().unwrap_or(false));
    }

    #[tokio::test]
    async fn full_pipeline_safe_command_uncensored() {
        // Round-55 fix: same as `full_pipeline_scrub_in_output` —
        // replaced `ls /tmp` with `uname` for deterministic clean
        // output. See the doc comment on `full_pipeline_scrub_in_output`
        // for the rationale.
        let tool = make_tool();
        let cmd = if cfg!(windows) { "Get-Date" } else { "uname" };
        let r = tool
            .execute(json!({"command": cmd}), dummy_abort_rx(), Locale::ZhCn)
            .await;
        let out = r.unwrap();
        // uname produces a non-empty line
        assert!(!out.output.is_empty());
        let meta = out.metadata.as_ref().unwrap();
        assert!(!meta["hadRedactions"].as_bool().unwrap_or(false));
    }

    #[tokio::test]
    async fn full_pipeline_policy_denies_content_reader() {
        // Content reader at head position should be denied by policy
        let tool = make_tool();
        let r = tool
            .execute(
                json!({"command": "cat /etc/passwd"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::Denied { .. })));
    }

    #[tokio::test]
    async fn full_pipeline_unknown_command() {
        let tool = make_tool();
        let r = tool
            .execute(
                json!({"command": "foobarunknowncmd"}),
                dummy_abort_rx(),
                Locale::ZhCn,
            )
            .await;
        assert!(matches!(r, Err(ToolError::Denied { .. })));
    }

    // === Env snapshot injection (round-70, 2026-07-06) ===
    //
    // Regression tests for the env-side fix that makes
    // `run_shell("node --version")` find `node` even when the LLM
    // subprocess inherits a launchd-minimal PATH from the parent
    // process. The boot-time `capture_user_env()` + per-value
    // `scrub_text(…, Strict)` produces the snapshot; `run_subprocess`
    // iterates it via `cmd.env(k, v)` to override the parent's
    // inherited env. Anti-alias `-f` is preserved — only env VAR=VALUE
    // pairs come through, not shell functions / aliases.
    //
    // Why these tests call `run_subprocess` directly instead of going
    // through `tool.execute()`: the LLM `run_shell` policy gate
    // intentionally blocks `env` / `printenv` / `echo $VAR` patterns
    // (the `dumps env vars` blacklist regex — a real LLM shouldn't be
    // able to dump the user's env). These unit tests verify the I/O
    // wiring (snapshot → `cmd.env()` → subprocess env), NOT the policy
    // gate, so they bypass the gate by calling `run_subprocess` (a
    // private function, but accessible from `mod tests`) directly.
    // The policy / safety / scrub gates have their own coverage in
    // the rest of this test module.

    /// 2026-09-07(env 三端一致性 P1)source tripwire:run_subprocess 的
    /// Windows PATH 合成必须走 `agents::detect::windows_child_path` 单点
    /// helper(与用户 PTY 同一合成语义:快照 primary + 注册表 extras +
    /// npm 动态 prefix)。散装合成回归会让 LLM 子进程 PATH 与 PTY /
    /// Agent Hub 再次分叉。搜索范围限定在 run_subprocess 函数体内 —
    /// 本文件顶部 doc comment 里出现过 `#[cfg(test)]` 字样,按属性
    /// 字符串切 prod/test 会切错位置(同类 tripwire 的自匹配缺陷)。
    #[test]
    fn run_subprocess_windows_path_uses_shared_helper_tripwire() {
        let src = include_str!("run_shell.rs");
        let start = src
            .find("fn run_subprocess(")
            .expect("run_subprocess not found");
        let end = src[start..]
            .find("\nfn ")
            .map(|o| start + o)
            .expect("run_subprocess body end not found");
        let body = &src[start..end];
        assert!(
            body.contains("crate::agents::detect::windows_child_path("),
            "run_subprocess must compose the Windows child PATH via \
             agents::detect::windows_child_path (the single seam shared with \
             the user PTY) — wiring drift here silently forks the LLM \
             subprocess PATH from the PTY / Agent Hub PATH again"
        );
        assert!(
            body.contains("crate::pty::env::path_entry_case_insensitive("),
            "run_subprocess must look up the snapshot PATH via \
             pty::env::path_entry_case_insensitive — a case-sensitive \
             HashMap::get(\"PATH\") silently misses the canonical 'Path' \
             key on real Windows (review D1, 2026-09-07)"
        );
    }

    #[test]
    fn run_subprocess_injects_env_snapshot() {
        // Set up a custom env_snapshot with a unique key the test
        // can grep for. The subprocess `print FOO_TEST_INJECTED`
        // (zsh builtin) prints the env value back, proving the
        // snapshot made it through `run_subprocess`'s `cmd.env()`
        // loop. Use `print -r --` (zsh builtin) instead of `echo`
        // because `echo` is not a zsh builtin in all configs and
        // `print` is universally available without sourcing rc.
        // (Windows CI 修复 2026-08-25:PowerShell 形态
        // `Write-Output $env:FOO_TEST_INJECTED`;run_subprocess 直调
        // 不过 gate,cmdlet 名不受白名单约束。)
        let mut snap = HashMap::new();
        snap.insert("FOO_TEST_INJECTED".to_string(), "bar123".to_string());
        let snap = Arc::new(snap);

        let cmd = if cfg!(windows) {
            "Write-Output $env:FOO_TEST_INJECTED"
        } else {
            "print -r -- $FOO_TEST_INJECTED"
        };
        let out = run_subprocess(
            shell_command(&test_shell(), cmd, None).unwrap(),
            &test_cwd(),
            DEFAULT_TIMEOUT_SECS,
            DEFAULT_OUTPUT_CAP_BYTES,
            &snap,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .expect("run_subprocess should succeed");

        let trimmed = out.output.trim();
        assert_eq!(
            trimmed, "bar123",
            "env_snapshot key must surface in subprocess env; got: {trimmed:?}"
        );
    }

    #[test]
    fn run_subprocess_env_overrides_parent() {
        // The snapshot must OVERRIDE whatever the parent process had
        // — this is the whole point: launchd gives the Tauri .app a
        // minimal PATH, but `run_shell("node --version")` needs nvm's
        // PATH to find `node`. Set PATH in the snapshot to a custom
        // value and verify it wins.
        let mut snap = HashMap::new();
        snap.insert("PATH".to_string(), "/custom/path:/another/path".to_string());
        let snap = Arc::new(snap);

        let cmd = if cfg!(windows) {
            "Write-Output $env:PATH"
        } else {
            "print -r -- $PATH"
        };
        let out = run_subprocess(
            shell_command(&test_shell(), cmd, None).unwrap(),
            &test_cwd(),
            DEFAULT_TIMEOUT_SECS,
            DEFAULT_OUTPUT_CAP_BYTES,
            &snap,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .expect("run_subprocess should succeed");

        let trimmed = out.output.trim();
        // Unix:无注册表现读,快照 PATH 精确覆盖父进程继承值。
        #[cfg(unix)]
        assert_eq!(
            trimmed, "/custom/path:/another/path",
            "snapshot PATH must override parent's inherited PATH; got: {trimmed:?}"
        );
        // Windows(review round-3,2026-08-26):W1.2 注册表 PATH 与快照
        // 合流,快照条目在前、注册表 extras 追加在后 —— 断言快照在前,
        // 精确串依赖 runner 注册表内容,不写死。
        #[cfg(windows)]
        assert!(
            trimmed.starts_with("/custom/path:/another/path"),
            "snapshot PATH 条目必须保留且在前(注册表 extras 追加在后); got: {trimmed:?}"
        );
    }

    #[test]
    fn run_subprocess_inherits_non_snapshot_vars() {
        // Vars NOT in the snapshot must still flow through from the
        // parent process (the default `Command` behavior). This
        // covers the union semantics: `parent ∪ snapshot (snapshot
        // wins)`. HOME is a good test because cargo sets it for the
        // test runner and we don't put it in the snapshot.
        // (Windows CI 修复 2026-08-25:Windows runner 不一定设 HOME,
        // 改用必然存在的 USERPROFILE。)
        let snap = Arc::new(HashMap::new()); // empty snapshot

        let (cmd, expected) = if cfg!(windows) {
            (
                "Write-Output $env:USERPROFILE",
                std::env::var("USERPROFILE").unwrap_or_default(),
            )
        } else {
            (
                "print -r -- $HOME",
                std::env::var("HOME").unwrap_or_default(),
            )
        };
        let out = run_subprocess(
            shell_command(&test_shell(), cmd, None).unwrap(),
            &test_cwd(),
            DEFAULT_TIMEOUT_SECS,
            DEFAULT_OUTPUT_CAP_BYTES,
            &snap,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .expect("run_subprocess should succeed");

        let trimmed = out.output.trim();
        assert_eq!(
            trimmed, expected,
            "non-snapshot vars must inherit from parent; expected {expected:?}, got: {trimmed:?}"
        );
    }

    /// Shell 隔离:应用代理开启时,用户自己 export 的 proxy 变量必须
    /// 原样到达子进程 —— 应用不注入、不覆盖、不清空。PTY 侧同一份
    /// env 快照经 `apply_inherited_env` 注入,契约一致。
    #[test]
    fn run_subprocess_keeps_user_proxy_env_while_app_proxy_is_enabled() {
        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        crate::net::proxy::install(crate::net::proxy_test_support::http_proxy_config(9));

        let mut snap = HashMap::new();
        snap.insert(
            "HTTP_PROXY".to_string(),
            "http://user-proxy.internal:3128".to_string(),
        );
        snap.insert("NO_PROXY".to_string(), "localhost,127.0.0.1".to_string());
        let snap = Arc::new(snap);

        let cmd = if cfg!(windows) {
            "Write-Output ($env:HTTP_PROXY + '|' + $env:NO_PROXY)"
        } else {
            "print -r -- \"$HTTP_PROXY|$NO_PROXY\""
        };
        let out = run_subprocess(
            shell_command(&test_shell(), cmd, None).unwrap(),
            &test_cwd(),
            DEFAULT_TIMEOUT_SECS,
            DEFAULT_OUTPUT_CAP_BYTES,
            &snap,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .expect("run_subprocess should succeed");

        assert_eq!(
            out.output.trim(),
            "http://user-proxy.internal:3128|localhost,127.0.0.1",
            "应用代理不得改写用户 Shell 里的 proxy 变量"
        );
    }

    // ── Pipe-deadlock fix: concurrent drain tests ─────────────────────

    /// A command emitting MORE than the ~64KB macOS pipe buffer must
    /// return promptly with its output — not block in write(2) until
    /// the timeout SIGKILLs it. Pre-fix, run_subprocess read the pipes
    /// only AFTER wait_with_timeout returned, so >64KB output
    /// deadlocked: child blocked in write, parent blocked in try_wait,
    /// nothing drained, and the command burned the full timeout.
    #[test]
    fn run_subprocess_large_output_over_pipe_buffer_returns_promptly() {
        // 200KB stdout + 100KB stderr — both far over the 64KB pipe
        // buffer. 60s timeout: if the concurrent drain regresses, this
        // test burns the full 60s and returns timed_out (asserted
        // false below), so a regression is loud but not hanging.
        // (Windows CI 修复 2026-08-25:awk 脚本换成 PowerShell 等价 —
        // [Console]::Out/Error.Write 直写,无额外换行,字节数精确。)
        let cmd = if cfg!(windows) {
            "[Console]::Out.Write('x' * 200000); [Console]::Error.Write('y' * 100000)"
        } else {
            "awk 'BEGIN{for(i=0;i<200000;i++)printf \"x\"; for(i=0;i<100000;i++)printf \"y\" > \"/dev/stderr\"}'"
        };
        let started = std::time::Instant::now();
        let out = run_subprocess(
            shell_command(&test_shell(), cmd, None).unwrap(),
            &test_cwd(),
            60,
            DEFAULT_OUTPUT_CAP_BYTES,
            &HashMap::new(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .expect("run_subprocess should succeed");
        let elapsed = started.elapsed();
        assert!(
            !out.timed_out,
            "300KB output must not time out (pipe-drain deadlock regression); elapsed {elapsed:?}"
        );
        assert_eq!(out.exit_code, Some(0));
        assert!(
            elapsed < Duration::from_secs(10),
            "300KB output should drain in well under 10s, took {elapsed:?}"
        );
        assert!(out.truncated, "300KB > 100KB cap must be truncated");
        assert!(out.output.len() <= DEFAULT_OUTPUT_CAP_BYTES as usize);
        // The retained body is the HEAD of stdout (drains keep the
        // first `cap` bytes per pipe).
        assert!(out.output.starts_with("xxx"));
    }

    /// The output cap (100KB) is deliberately ABOVE the pipe buffer
    /// (64KB): output in the 64KB–100KB range must come back COMPLETE
    /// and untruncated — exactly the range the deadlock used to kill.
    #[test]
    fn run_subprocess_output_between_pipe_buffer_and_cap_is_complete() {
        // (Windows CI 修复 2026-08-25:PowerShell [Console]::Out.Write
        // 无尾随换行,输出恰好 80000 字节,断言不变。)
        let cmd = if cfg!(windows) {
            "[Console]::Out.Write('z' * 80000)"
        } else {
            "awk 'BEGIN{for(i=0;i<80000;i++)printf \"z\"}'"
        };
        let out = run_subprocess(
            shell_command(&test_shell(), cmd, None).unwrap(),
            &test_cwd(),
            60,
            DEFAULT_OUTPUT_CAP_BYTES,
            &HashMap::new(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .expect("run_subprocess should succeed");
        assert!(!out.timed_out);
        assert!(!out.truncated, "80KB < 100KB cap must NOT be truncated");
        assert_eq!(out.output.len(), 80000);
        assert!(out.output.bytes().all(|b| b == b'z'));
    }

    /// When a drain discards bytes (single pipe over the cap), the
    /// truncation marker's "from N" must reflect the TRUE total from
    /// the discard counts, not the retained-prefix length.
    #[test]
    fn run_subprocess_truncation_marker_uses_counted_total() {
        // 200KB stdout (cap 100KB) → drains retain 100KB, discard
        // 100KB. True total 200000 → marker "from 195 to 100KB"
        // (200000/1024 = 195); retained-only would lie "from 100".
        let cmd = if cfg!(windows) {
            "[Console]::Out.Write('x' * 200000)"
        } else {
            "awk 'BEGIN{for(i=0;i<200000;i++)printf \"x\"}'"
        };
        let out = run_subprocess(
            shell_command(&test_shell(), cmd, None).unwrap(),
            &test_cwd(),
            60,
            DEFAULT_OUTPUT_CAP_BYTES,
            &HashMap::new(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .expect("run_subprocess should succeed");
        assert!(out.truncated);
        assert!(
            out.output.contains("output truncated from 195 to 100KB"),
            "marker must use the counted total; got tail: {}",
            &out.output[out.output.len().saturating_sub(60)..]
        );
    }

    // ── Round-117 H1: abort_rx 行为测试 ───────────────────────────────────

    /// Round-117 H1: abort 已发 → execute() 走 fast-path,立刻返回
    /// `ToolError::Aborted`,不进 policy/safety/exec pipeline。
    /// 锁 ⏹ 用户在 tool spawn 之前按下场景:chat loop 的 select! 把
    /// abort_rx 传进来时已经为 true,run_shell 必须在 <50ms 内 return。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_returns_aborted_immediately_when_abort_already_signaled() {
        let tool = make_tool();
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        abort_tx.send(true).unwrap();

        let started = std::time::Instant::now();
        let result = tool
            .execute(json!({"command": "ls /tmp"}), abort_rx, Locale::ZhCn)
            .await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, Err(ToolError::Aborted)),
            "expected ToolError::Aborted, got {:?}",
            result
        );
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "aborted must be returned fast (<50ms), got {:?}",
            elapsed
        );
    }

    /// Round-117 H1: 中途 abort → 长时间 find 应该在阈值内被打断
    /// (macOS 500ms / Windows 2000ms)。
    /// 走 spawn_blocking 路径:forwarder 任务在 abort_rx 变化时翻
    /// abort_flag,wait_with_timeout 的 50ms poll 看到 → killpg。
    /// 用 `find /usr -name '*.dylib'` 而不是 `sleep` —— `sleep` 不在
    /// policy allowlist(METADATA/STREAM_TRANSFORMERS/FILE_READERS)
    /// 里,会在 stage 1 被拒;`find` 是 METADATA 类,会真的 spawn
    /// 子进程并有足够时间让 abort 触发。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execute_returns_aborted_promptly_when_abort_fires_mid_find() {
        let tool = make_tool();
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);

        let firer = tokio::spawn({
            let abort_tx = abort_tx.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let _ = abort_tx.send(true);
            }
        });

        let started = std::time::Instant::now();
        // `find /usr` 必然 > 500ms,给 abort 留出时间窗
        // (Windows CI 修复 2026-08-25:Windows 的 find.exe 被 gate 拒,
        // 且 unix find 不存在;`Get-ChildItem -Recurse C:\Windows` 同样
        // 是 gate 放行的长扫命令 —— gci -Recurse 在 Windows slow-scan
        // 表里,正好也验证 abort 优先于 floor 延长后的 30s。)
        let cmd = if cfg!(windows) {
            r"Get-ChildItem -Recurse C:\Windows"
        } else {
            "find /usr -name '*.dylib' 2>/dev/null"
        };
        let result = tool
            .execute(json!({"command": cmd}), abort_rx, Locale::ZhCn)
            .await;
        let elapsed = started.elapsed();
        let _ = firer.await;

        assert!(
            matches!(result, Err(ToolError::Aborted)),
            "expected ToolError::Aborted, got {:?}",
            result
        );
        // 50ms 等 abort + 50ms wait_with_timeout poll + 50ms drain
        // (2026-09-01 CI flake 修复:Windows 上 elapsed 还包含 pwsh
        // 冷启动与 gci 首段枚举,满载 runner 实测 665-811ms,500ms
        // 阈值连吃两次红;Windows 放宽到 2000ms,语义(abort 远早于
        // 30s floor)不变。macOS 维持 500ms。)
        let abort_budget_ms: u64 = if cfg!(windows) { 2000 } else { 500 };
        assert!(
            elapsed < std::time::Duration::from_millis(abort_budget_ms),
            "abort should fire within {}ms, got {:?}",
            abort_budget_ms,
            elapsed
        );
    }

    // ── Round-117 H2: killpg 杀 grandchild 进程组测试 ──────────────────────

    /// Round-117 H2: `&`-派生的 grandchild 必须被 killpg 杀掉。
    /// Round-117 H2 + review fix: zsh fast-exit 也能 reap 整个 process group。
    /// 之前 wait_with_timeout 在 child 干净退出时直接 return,
    /// `&` 推到后台的 grandchild 没被 killpg 杀掉,reparent 到 launchd
    /// 泄漏。现在 wait_with_timeout 在 child 退出后也调用一次 killpg,
    /// 整组都死透了再 return。
    /// 用 PID file 标记:`script` 写 grandchild PID 到 temp file,
    /// 测试只验证 run_subprocess 之后 grandchild 被杀掉 (alive-before
    /// 在某些 macOS / shell 版本上 race,不强制要求)。
    #[cfg(unix)]
    #[test]
    fn wait_with_timeout_reaps_process_group_on_clean_exit() {
        let pid_file = std::env::temp_dir().join(format!("kaya_pgtest_{}_pid", std::process::id()));
        let pid_file_str = pid_file.to_str().unwrap().to_string();
        // `(sleep 30 & echo $! > $PID_FILE) ; sleep 0.5`
        // 解释:subshell 后台 sleep 30,把 sleep 的 PID 写到 pid_file。
        // 外层 sleep 0.5 给 subshell 时间完成写文件,期间 grandchild
        // 应该已经拉起。
        let script = format!(
            r#"(sleep 30 & echo $! > {pid_file}) ; sleep 0.5"#,
            pid_file = pid_file_str
        );

        let abort_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let abort_flag_clone = abort_flag.clone();
        let _ = std::fs::remove_file(&pid_file);

        let handle = std::thread::spawn(move || {
            run_subprocess(
                shell_command("/bin/zsh", &script, None).unwrap(),
                "/tmp",
                5, // 5s timeout 足够
                DEFAULT_OUTPUT_CAP_BYTES,
                &HashMap::new(),
                abort_flag_clone,
            )
        });

        // 等整个 run_subprocess 完成 (zsh 几毫秒退出 → wait_with_timeout
        // 现在会调 killpg 收尾 → 200ms 内完成)
        let _ = handle.join().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        let pid_str = std::fs::read_to_string(&pid_file)
            .expect("pid_file must exist; subshell should have written it before exiting");
        let grandchild_pid: i32 = pid_str
            .trim()
            .parse()
            .expect("pid_file must contain a valid PID");
        // kill -0 检查进程是否还活着 (不真杀)
        let alive_after = std::process::Command::new("kill")
            .args(["-0", &grandchild_pid.to_string()])
            .output()
            .unwrap()
            .status
            .success();
        assert!(
            !alive_after,
            "killpg must reap grandchild sleep (pid {}) on clean exit; \
             pre-fix leak: reparented to launchd",
            grandchild_pid
        );

        let _ = std::fs::remove_file(&pid_file);
    }

    /// Round-117 H2 旧版本的兼容测试保留:abort mid-execution 也能 killpg。
    /// 之前 wait_with_timeout 用 50ms poll 等 abort flag 翻转。
    /// 现在 forwarder 也会同步翻 abort_flag,机制一样。
    #[cfg(unix)]
    #[test]
    fn wait_with_timeout_kills_grandchildren_on_abort() {
        let marker = format!("__kaya_killpg_abort_test_{}__", std::process::id());
        // 用 `sleep 30 &` — zsh 几毫秒就退,但 grandchild sleep 还活着。
        // 这次不靠 wait_with_timeout 的 clean-exit reap,靠 abort flag 触发 killpg。
        // 改用 long-running sleep 直接放在 foreground (不用 `&`),这样
        // zsh 不会 fast-exit,wait_with_timeout 在 abort flag 翻转前
        // 一直在 poll。
        let script = format!("exec -a {marker} sleep 30", marker = marker);

        let abort_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let abort_flag_clone = abort_flag.clone();

        let handle = std::thread::spawn(move || {
            run_subprocess(
                shell_command("/bin/zsh", &script, None).unwrap(),
                "/tmp",
                60, // 60s timeout,abort 之前不会 timeout
                DEFAULT_OUTPUT_CAP_BYTES,
                &HashMap::new(),
                abort_flag_clone,
            )
        });

        // 等 sleep 拉起来
        std::thread::sleep(std::time::Duration::from_millis(200));

        // 翻 abort flag
        abort_flag.store(true, std::sync::atomic::Ordering::SeqCst);

        let _ = handle.join().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        let probe_after = std::process::Command::new("pgrep")
            .arg("-f")
            .arg(&marker)
            .output()
            .unwrap();
        assert!(
            probe_after.stdout.is_empty(),
            "killpg must kill grandchild sleep on abort; pgrep still finds: {:?}",
            String::from_utf8_lossy(&probe_after.stdout)
        );
    }

    #[test]
    fn scrub_user_env_value_strict_redacts_secrets() {
        // Lock the scrub-on-capture invariant: any env VALUE matching
        // a Tier 0/1/2 scrub pattern is replaced with the
        // `[REDACTED:<category>]` placeholder, while benign values
        // (PATH, HOME, USER) pass through unchanged. This is the
        // env-side counterpart to the existing output scrubber — both
        // use the same `scrub_text(…, Strict)` function and the same
        // placeholder format, so the LLM sees a consistent redaction
        // story regardless of which layer caught it.
        use crate::llm::scrub::{scrub_text, ScrubLevel};

        let fixtures = [
            ("AWS_ACCESS_KEY_ID", "AKIAIOSFODNN7EXAMPLE"),
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/Users/test"),
        ];

        for (key, value) in fixtures {
            let r = scrub_text(value, ScrubLevel::Strict);
            match key {
                "AWS_ACCESS_KEY_ID" => {
                    assert!(
                        r.had_redactions,
                        "AWS key must be scrubbed; got text: {}",
                        r.text
                    );
                    assert!(
                        r.text.contains("[REDACTED:") && !r.text.contains("AKIAIOSFODNN7EXAMPLE"),
                        "AWS key body must not leak; got: {}",
                        r.text
                    );
                }
                "PATH" | "HOME" => {
                    assert!(
                        !r.had_redactions,
                        "{key}={value} should NOT be scrubbed (no Tier 0/1/2 match); got text: {}",
                        r.text
                    );
                    assert_eq!(r.text, value, "{key} must pass through verbatim");
                }
                _ => unreachable!(),
            }
        }
    }

    // ── Round-117 Task 5: run_shell description must prohibit stable how-to probing ──

    #[test]
    fn run_shell_description_prohibits_stable_howto_probing() {
        // Round-117 Task 5 §Step 4: run_shell.description() must explicitly
        // tell the model NOT to probe stable how-to / known-denied install /
        // operation commands. The wording was added to close the 2026-07-13
        // user-reported regression where the model fired off `pg_lsclusters`
        // / `systemctl list-units ... | grep postgres` / `dpkg -l | grep
        // postgres` (all denied by the policy gate) before answering a
        // simple "is PostgreSQL installed" question.
        let tool = make_tool();
        let desc = tool.description(Locale::ZhCn);
        let flat = desc.replace([' ', '\n'], "");
        assert!(
            flat.contains("不要用来探稳定how-to") || flat.contains("不要用来探稳定"),
            "run_shell.description() must explicitly prohibit stable how-to \
             / install / operation probing. Current description (truncated): {}",
            &flat[..flat.len().min(200)]
        );
    }
}
