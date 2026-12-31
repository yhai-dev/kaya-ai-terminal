// app_log — cross-session diagnostic log.
//
// Round-126 (2026-07-18): production `.dmg` users have no way to
// capture dev-only `console.log` output from the WebView. The user
// reported "some tabs have no cursor after v1.1.8 reinstall" — to
// diagnose the next recurrence without requiring the user to run
// `npm run tauri:dev`, we need a persistent file the release build
// can write to and support / users can grep.
//
// Path: `~/.kaya/logs/app-YYYY-MM-DD.jsonl` — daily rotation,
// append-only, JSONL format `{ts, tag, level, payload}`.
//
// Distinct from `audit/`:
//   - audit/  — per-session LLM event trail (session-start, tool-call, etc.)
//   - logs/   — cross-session app diagnostic stream (cursor diag, future
//               boot race events, etc.)
// Mixed semantics would confuse auditEvaluator's per-session analysis.
//
// File mode 0o600 same as round-119 history files — may contain tab
// ids / paths but no secrets. chmod failure propagates as `Err` (round-119
// C3 fix pattern: don't silently swallow security-relevant errors).

use chrono::Local;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// `~/.kaya/logs` — all app diagnostic logs root.
///
/// `pub` so the Tauri command wrapper and the kaya-cli binary can
/// call it directly. Tests inject a tempdir via the `dir` parameter
/// on the IO functions instead of using this helper.
#[cfg(not(test))]
pub fn app_log_dir() -> PathBuf {
    // Same convention as `audit::audit_base_dir` / `history::history_dir`:
    // home 走单点 `pty::env::get_home_dir`(Windows 移植 Phase 1a:
    // $HOME → %USERPROFILE%),两者都未设时 fallback `.`。
    crate::pty::env::get_home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".kaya")
        .join("logs")
}

/// 单测默认日志根按进程隔离，不改 HOME，也不写用户真实日志。
#[cfg(test)]
pub fn app_log_dir() -> PathBuf {
    unit_test_log_dir_for(crate::pty::env::get_home_dir().as_deref())
}

#[cfg(test)]
fn unit_test_log_dir_for(home: Option<&Path>) -> PathBuf {
    use std::hash::{Hash, Hasher};
    static TEST_ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    // 既有 HOME guard 仍是测试作用域身份，但永不把日志写入该 HOME。
    // 分区避免日志断言读到前一个 guard 的同名事件。
    let mut identity = std::collections::hash_map::DefaultHasher::new();
    home.hash(&mut identity);
    TEST_ROOT
        .get_or_init(|| {
            tempfile::Builder::new()
                .prefix("kaya-unit-app-log-")
                .tempdir()
                .expect("test app log directory")
        })
        .path()
        .join(format!("{:016x}", identity.finish()))
        .join("logs")
}

/// Validate a `tag` before using it as a JSONL line component. Tags
/// are short identifiers like `"cursor"`, `"boot"`, `"resize"` —
/// must be ASCII alphanumeric + dash + underscore, 1-32 chars. Keeps
/// the log format predictable for grep (`grep '"tag":"cursor"'`) and
/// avoids log-injection via newlines / control bytes (round-15-style
/// defense for the diagnostic channel).
pub fn validate_tag(tag: &str) -> Result<(), String> {
    if tag.is_empty() {
        return Err("tag must not be empty".into());
    }
    if tag.len() > 32 {
        return Err(format!("tag too long ({} chars, max 32)", tag.len()));
    }
    if !tag
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("tag must match ^[A-Za-z0-9_-]+$ (got {tag:?})"));
    }
    Ok(())
}

/// Validate a `level` — fixed enum so downstream greps / parsers can
/// rely on a known shape.
pub fn validate_level(level: &str) -> Result<(), String> {
    match level {
        "info" | "warn" | "error" | "debug" => Ok(()),
        other => Err(format!(
            "level must be one of info|warn|error|debug (got {other:?})"
        )),
    }
}

/// Round-126: append one diagnostic line to today's JSONL file.
/// Returns the absolute path of the file written (useful for tests
/// and for Settings UI "reveal in Finder").
///
/// fs I/O **and** serde serialization are dispatched to
/// `tokio::task::spawn_blocking` so the Tauri runtime's main thread
/// (and the async worker calling this) never blocks on disk. The
/// whole line is built inside the blocking closure — see
/// [`append_line_in_blocking`].
///
/// File created with mode 0o600 (round-119 history file pattern).
/// Chmod failure propagates as `Err` rather than being silently
/// swallowed — security-relevant errors must surface.
///
/// `dir` parameter is the base directory (e.g. `~/.kaya/logs/`).
/// Production callers pass `app_log_dir()`; tests inject a tempdir
/// to avoid touching HOME (which is shared with other parallel tests
/// in the workspace — same round-119 review pattern as audit/io.rs).
pub async fn append_line_in(
    dir: &Path,
    tag: &str,
    level: &str,
    payload: Value,
) -> Result<PathBuf, String> {
    let dir = dir.to_path_buf();
    let tag = tag.to_string();
    let level = level.to_string();
    tokio::task::spawn_blocking(move || append_line_in_blocking(&dir, &tag, &level, payload))
        .await
        .map_err(|e| format!("app_log spawn_blocking join error: {e}"))?
}

/// [`append_line_in`] 的**同步**实现(不做 spawn_blocking)。
///
/// 给**不能 await 的上下文**用 —— 2026-10-20 起出站队列满 / 无 runtime
/// 的丢帧留痕就落在这里(同步上下文,await 不可用)。写失败由调用方决定
/// 是否吞掉(诊断日志不该让主流程失败)。
pub fn append_line_in_blocking(
    dir: &Path,
    tag: &str,
    level: &str,
    payload: Value,
) -> Result<PathBuf, String> {
    append_line_in_blocking_with_scope(dir, tag, level, payload, None)
}

/// 带显式 verify context 快照的同步追加(2026-11-10 Task 2,设计 §6)。
///
/// `scope = None` —— 写路径自动附加**当前** provider scope(provider 未
/// 注册时 payload 原样,feature-off 行形状逐字不变);`scope = Some(ctx)`
/// —— 固定给定快照(异步 apply 入口 context),不读当前 provider,后续
/// 动作更新 scope 不串改已固定事件的归属。
pub fn append_line_in_blocking_with_scope(
    dir: &Path,
    tag: &str,
    level: &str,
    mut payload: Value,
    scope: Option<&crate::app_log::context::VerifyContext>,
) -> Result<PathBuf, String> {
    validate_tag(tag)?;
    validate_level(level)?;

    match scope {
        Some(ctx) => crate::app_log::context::stamp_with(&mut payload, ctx),
        None => crate::app_log::context::stamp(&mut payload),
    }

    // review A-3 (2026-07-20): ONE time snapshot for the filename
    // date AND the line `ts`. Two separate `Local::now()` calls
    // could straddle midnight (filename dated yesterday, `ts`
    // stamped today) and park a boundary line in the wrong day
    // file — exactly where someone grep'ing by date would miss it.
    let now = Local::now();
    let today = now.format("%Y-%m-%d").to_string();
    let path = dir.join(format!("app-{today}.jsonl"));
    let ts = now.to_rfc3339();
    let line_obj = serde_json::json!({
        "ts": ts,
        "tag": tag,
        "level": level,
        "payload": payload,
    });
    let line = serde_json::to_string(&line_obj).map_err(|e| format!("app_log serialize: {e}"))?;

    fs::create_dir_all(dir)
        .map_err(|e| format!("create_dir_all({}) failed: {e}", dir.display()))?;
    // Round-119 atomic mode 0o600 on create — single syscall,
    // no TOCTOU window where umask could leave the file at 0o644.
    // Pattern mirrors crates/kaya-core/src/history/io.rs (same
    // `use std::os::unix::fs::OpenOptionsExt;` inside the
    // closure, scoped to unix so Windows / other-unix tests don't
    // trip the path).
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = {
        #[cfg(unix)]
        {
            OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)
        }
        #[cfg(not(unix))]
        {
            OpenOptions::new().create(true).append(true).open(&path)
        }
    }
    .map_err(|e| format!("open({}) failed: {e}", path.display()))?;
    // review 修复:单次 `write_all("line\n")`,不用 `writeln!(...)`。
    // 同 audit/io.rs:多个并发 writer(snapshotCursor 挂载/聚焦、close
    // 路径、多 tab)对同一 O_APPEND 文件追加时,writeln! 的「数据 +
    // 换行」两次 write(2)会交错成非法 JSON 行,诊断日志静默丢失。
    // 常规文件单次 write 对 O_APPEND 是原子追加。
    let mut out = line;
    out.push('\n');
    file.write_all(out.as_bytes())
        .map_err(|e| format!("write {} failed: {e}", path.display()))?;

    Ok(path)
}

/// 同步追加一行到用户的 `~/.kaya/logs/`(诊断用)。
///
/// **写失败静默**:这是诊断留痕,不是主流程的一环 —— 写不进去不该让
/// 调用方(出站丢帧路径)失败。给不能 await 的同步上下文用。
pub fn append_line_blocking(tag: &str, level: &str, payload: Value) {
    let _ = append_line_in_blocking(&app_log_dir(), tag, level, payload);
}

/// Production helper: append to the user's `~/.kaya/logs/` directory.
/// Thin wrapper around `append_line_in(app_log_dir(), …)`.
pub async fn append_line(tag: &str, level: &str, payload: Value) -> Result<PathBuf, String> {
    append_line_in(&app_log_dir(), tag, level, payload).await
}

/// Round-126: rotate old JSONL files. Deletes files with age
/// `>= keep_days` (Settings uses 7).
///
/// review A-1 (2026-07-20): rotation is currently **manual-only** —
/// invoked from the Settings → "Prune logs older than 7 days"
/// button via `app_log_tauri::app_log_rotate`. It is NOT chained
/// into the append path, and there is NO per-day/per-file size cap
/// (unlike the scrollback log's 10MB cap + truncate-to-75%). With
/// the current sparse writer set (diagnostic events per Terminal
/// mount / focus transition — NOT per PTY chunk) daily files are
/// KB-scale, so "unbounded" means "KB/day until the user prunes".
/// The previous doc claim ("Called from the same fire-and-forget
/// path as append_line … disk usage stays bounded") was false and
/// is removed so future maintainers don't assume an automatic cap.
/// Follow-up hygiene (not correctness): a sampled (e.g. 1%)
/// rotation chained into append would make the directory
/// self-cleaning — see the note in `app_log_tauri.rs`.
///
/// `keep_days = 0` disables rotation (never delete). Returns the
/// count of files removed. Filename format is `app-YYYY-MM-DD.jsonl`
/// — we parse the date prefix to determine age; non-matching files
/// are left alone (forward-compatible with future naming schemes).
pub fn rotate(dir: &Path, keep_days: u32) -> Result<usize, String> {
    rotate_at(dir, keep_days, Local::now().date_naive())
}

/// Injectable-`now` variant of `rotate` (review round-2 F-7): tests
/// pass a FIXED `today` so the age arithmetic is deterministic —
/// `rotate`'s own `Local::now()` can cross midnight in the microsecond
/// window between the test computing its fixture filenames and the
/// sweep computing "today", turning a exactly-7-days fixture into a
/// 6-day-old one (the same two-nows-straddle-midnight class A-3 fixed
/// in `append_line_in`, just at far lower probability).
pub fn rotate_at(dir: &Path, keep_days: u32, today: chrono::NaiveDate) -> Result<usize, String> {
    if keep_days == 0 {
        return Ok(0);
    }
    if !dir.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        // Parse "app-YYYY-MM-DD.jsonl" → date.
        let date_str = match name
            .strip_prefix("app-")
            .and_then(|s| s.strip_suffix(".jsonl"))
        {
            Some(s) => s,
            None => continue,
        };
        let file_date = match chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
            Ok(d) => d,
            Err(_) => continue,
        };
        let age = today.signed_duration_since(file_date).num_days();
        if age < 0 {
            // Future-dated file (clock skew / manual rename) — leave alone.
            continue;
        }
        if age as u32 >= keep_days {
            if let Err(e) = fs::remove_file(entry.path()) {
                // Don't fail the whole rotation for one bad file — log
                // and continue. The next rotation cycle will retry.
                eprintln!(
                    "[YH-APPLOG] rotation: remove_file({}) failed: {e}",
                    entry.path().display()
                );
                continue;
            }
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_unit_test_log_directory_is_temporary() {
        let _lock = crate::history::io::HOME_ENV_LOCK.lock();
        let dir = app_log_dir();
        assert!(
            dir.starts_with(std::env::temp_dir()),
            "unit tests must not write to real HOME: {}",
            dir.display()
        );
        assert_eq!(
            dir,
            app_log_dir(),
            "one process must share one stable test log root"
        );
    }

    #[test]
    fn redirected_test_homes_keep_independent_log_partitions() {
        let first = unit_test_log_dir_for(Some(Path::new("first-test-home")));
        let second = unit_test_log_dir_for(Some(Path::new("second-test-home")));
        assert_ne!(first, second);
        assert!(first.starts_with(std::env::temp_dir()));
        assert_eq!(
            first,
            unit_test_log_dir_for(Some(Path::new("first-test-home")))
        );
    }
    // unix-only 导入:只服务下方 cfg(unix) 的 0o600 权限断言
    // (Windows 移植 Phase 0, 2026-08-24 补守护)。
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// Round-126: appending one line writes one JSONL line with the
    /// expected shape (`ts` / `tag` / `level` / `payload`).
    ///
    /// Uses `append_line_in(dir, ...)` with a tempdir to avoid
    /// touching HOME (which is shared with other parallel tests in
    /// the workspace — same round-119 review pattern as
    /// `audit/io.rs::tests`).
    #[tokio::test]
    async fn append_line_in_writes_jsonl_line_with_expected_shape() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();

        let path = append_line_in(
            dir,
            "cursor",
            "info",
            serde_json::json!({"stage": "A", "activeClass": "x"}),
        )
        .await
        .expect("append_line_in");

        let today = Local::now().format("%Y-%m-%d").to_string();
        let expected = dir.join(format!("app-{today}.jsonl"));
        assert_eq!(path, expected, "should return the file path written");
        let content = fs::read_to_string(&expected).expect("read jsonl");
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        let parsed: serde_json::Value = serde_json::from_str(lines[0]).expect("parse");
        assert_eq!(parsed["tag"], "cursor");
        assert_eq!(parsed["level"], "info");
        assert_eq!(parsed["payload"]["stage"], "A");
        assert_eq!(parsed["payload"]["activeClass"], "x");
        assert!(parsed["ts"].is_string());
    }

    /// Round-126: appending twice produces 2 JSONL lines in arrival
    /// order. Locks `OpenOptions::append(true)` async-correctness.
    #[tokio::test]
    async fn append_line_in_appends_multiple_lines_in_order() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();

        for i in 0..3 {
            append_line_in(
                dir,
                "cursor",
                "info",
                serde_json::json!({"stage": format!("S{i}")}),
            )
            .await
            .expect("append");
        }

        let today = Local::now().format("%Y-%m-%d").to_string();
        let path = dir.join(format!("app-{today}.jsonl"));
        let content = fs::read_to_string(&path).expect("read");
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(lines.len(), 3);
        for (i, line) in lines.iter().enumerate() {
            let parsed: serde_json::Value = serde_json::from_str(line).expect("parse");
            assert_eq!(parsed["payload"]["stage"], format!("S{i}"));
        }
    }

    /// Round-126: file created with mode 0o600 (round-119 history
    /// pattern). Cursor diag payloads can include tab ids / paths —
    /// not secrets, but owner-only is the right baseline.
    /// unix-only:mode 位断言是 unix 语义(Windows 移植 Phase 0,
    /// 2026-08-24 补守护)。
    #[cfg(unix)]
    #[tokio::test]
    async fn append_line_in_creates_file_with_mode_0600() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();

        append_line_in(dir, "cursor", "info", serde_json::json!({"x": 1}))
            .await
            .expect("append");

        let today = Local::now().format("%Y-%m-%d").to_string();
        let path = dir.join(format!("app-{today}.jsonl"));
        let meta = fs::metadata(&path).expect("metadata");
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "app log file must be owner-only");
    }

    /// Round-126: tag validation. Lock the allowed character set so
    /// log injection via newlines / control bytes is impossible.
    #[test]
    fn validate_tag_accepts_alphanumeric_dash_underscore() {
        assert!(validate_tag("cursor").is_ok());
        assert!(validate_tag("boot-race").is_ok());
        assert!(validate_tag("resize_pty").is_ok());
        assert!(validate_tag("a").is_ok());
        // 32 chars — boundary
        let max_tag = "a".repeat(32);
        assert!(validate_tag(&max_tag).is_ok());
    }

    #[test]
    fn validate_tag_rejects_invalid_shapes() {
        assert!(validate_tag("").is_err());
        // 33 chars — over the cap
        assert!(validate_tag(&"a".repeat(33)).is_err());
        // Log-injection vectors
        assert!(validate_tag("tag\ninjection").is_err());
        assert!(validate_tag("tag\twith\ttab").is_err());
        assert!(validate_tag("tag with space").is_err());
        assert!(validate_tag("tag/with/slash").is_err());
        assert!(validate_tag("tag.with.dot").is_err());
        assert!(validate_tag("中文").is_err());
        assert!(validate_tag("emoji😀").is_err());
    }

    /// Round-126: level validation. Lock the allowed enum so
    /// downstream log parsers / grep pipelines can rely on it.
    #[test]
    fn validate_level_accepts_known_levels() {
        assert!(validate_level("info").is_ok());
        assert!(validate_level("warn").is_ok());
        assert!(validate_level("error").is_ok());
        assert!(validate_level("debug").is_ok());
    }

    #[test]
    fn validate_level_rejects_unknown_levels() {
        assert!(validate_level("").is_err());
        assert!(validate_level("INFO").is_err(), "case-sensitive");
        assert!(validate_level("trace").is_err());
        assert!(validate_level("info\nwarn").is_err());
    }

    /// Round-126: rotation deletes files older than keep_days.
    #[test]
    fn rotate_deletes_files_older_than_keep_days() {
        let temp = tempfile::tempdir().expect("tempdir");
        // Today: keep
        let today = Local::now().format("%Y-%m-%d").to_string();
        // 10 days ago: delete
        let old = (Local::now() - chrono::Duration::days(10))
            .format("%Y-%m-%d")
            .to_string();
        // 30 days ago: delete
        let very_old = (Local::now() - chrono::Duration::days(30))
            .format("%Y-%m-%d")
            .to_string();

        let p_today = temp.path().join(format!("app-{today}.jsonl"));
        let p_old = temp.path().join(format!("app-{old}.jsonl"));
        let p_very_old = temp.path().join(format!("app-{very_old}.jsonl"));
        fs::write(&p_today, b"today").unwrap();
        fs::write(&p_old, b"old").unwrap();
        fs::write(&p_very_old, b"very_old").unwrap();

        let removed = rotate(temp.path(), 7).expect("rotate");
        assert_eq!(removed, 2, "should remove the 2 files older than 7 days");
        assert!(p_today.exists(), "today's file must be kept");
        assert!(!p_old.exists(), "10-day-old file must be deleted");
        assert!(!p_very_old.exists(), "30-day-old file must be deleted");
    }

    /// Round-126: rotation keeps files within the window.
    #[test]
    fn rotate_keeps_files_within_window() {
        let temp = tempfile::tempdir().expect("tempdir");
        // All within last 3 days.
        let d0 = Local::now().format("%Y-%m-%d").to_string();
        let d1 = (Local::now() - chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let d3 = (Local::now() - chrono::Duration::days(3))
            .format("%Y-%m-%d")
            .to_string();
        for d in [&d0, &d1, &d3] {
            fs::write(temp.path().join(format!("app-{d}.jsonl")), b"keep").unwrap();
        }
        let removed = rotate(temp.path(), 7).expect("rotate");
        assert_eq!(removed, 0, "nothing within window should be removed");
    }

    /// Round-126: rotation is a no-op on non-existent dir (fresh
    /// install hasn't created ~/.kaya/logs/ yet).
    #[test]
    fn rotate_on_nonexistent_dir_is_noop() {
        let temp = tempfile::tempdir().expect("tempdir");
        let missing = temp.path().join("logs");
        let removed = rotate(&missing, 7).expect("rotate");
        assert_eq!(removed, 0);
    }

    /// Round-126: keep_days = 0 disables rotation entirely.
    #[test]
    fn rotate_with_zero_keep_days_is_disabled() {
        let temp = tempfile::tempdir().expect("tempdir");
        let very_old = (Local::now() - chrono::Duration::days(365))
            .format("%Y-%m-%d")
            .to_string();
        let p = temp.path().join(format!("app-{very_old}.jsonl"));
        fs::write(&p, b"ancient").unwrap();
        let removed = rotate(temp.path(), 0).expect("rotate");
        assert_eq!(removed, 0);
        assert!(p.exists(), "keep_days=0 means no deletion");
    }

    /// Round-126: rotation leaves non-app-YYYY-MM-DD.jsonl files
    /// alone (forward-compat with future naming schemes or user-
    /// dropped files in the same dir).
    #[test]
    fn rotate_skips_files_with_unexpected_names() {
        let temp = tempfile::tempdir().expect("tempdir");
        // Same shape but different prefix
        fs::write(temp.path().join("debug-2020-01-01.jsonl"), b"old").unwrap();
        // Not a date at all
        fs::write(temp.path().join("random.txt"), b"x").unwrap();
        let removed = rotate(temp.path(), 7).expect("rotate");
        assert_eq!(removed, 0, "non-app- prefix files must be left alone");
        assert!(temp.path().join("debug-2020-01-01.jsonl").exists());
        assert!(temp.path().join("random.txt").exists());
    }

    /// review F-6 (2026-07-20): the `age >= keep_days` boundary is
    /// inclusive — a file exactly `keep_days` old IS deleted, one
    /// day younger is kept. Locks the `>=` against an off-by-one
    /// flip to `>` (which would silently keep an extra day — the
    /// kind of thing nobody notices until disk fills).
    #[test]
    fn rotate_boundary_exactly_keep_days_is_deleted() {
        // Fixed `today` via rotate_at (round-2 F-7) — the boundary
        // arithmetic must not depend on wall-clock midnight races.
        let temp = tempfile::tempdir().expect("tempdir");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 20).unwrap();
        let d6 = (today - chrono::Duration::days(6))
            .format("%Y-%m-%d")
            .to_string();
        let d7 = (today - chrono::Duration::days(7))
            .format("%Y-%m-%d")
            .to_string();
        let p6 = temp.path().join(format!("app-{d6}.jsonl"));
        let p7 = temp.path().join(format!("app-{d7}.jsonl"));
        fs::write(&p6, b"six").unwrap();
        fs::write(&p7, b"seven").unwrap();
        let removed = rotate_at(temp.path(), 7, today).expect("rotate");
        assert_eq!(removed, 1, "exactly-7-days-old is >= keep_days → deleted");
        assert!(p6.exists(), "6-day-old file must be kept");
        assert!(!p7.exists(), "7-day-old file must be deleted");
    }

    /// review F-6 (2026-07-20): future-dated files (clock skew,
    /// manual rename) have negative age and must be LEFT ALONE —
    /// the `age < 0 → continue` branch. Deleting them would destroy
    /// diagnostics exactly when a user rolled back versions to
    /// investigate a bug.
    #[test]
    fn rotate_skips_future_dated_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let today = chrono::NaiveDate::from_ymd_opt(2026, 7, 20).unwrap();
        let tomorrow = (today + chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let p = temp.path().join(format!("app-{tomorrow}.jsonl"));
        fs::write(&p, b"future").unwrap();
        let removed = rotate_at(temp.path(), 7, today).expect("rotate");
        assert_eq!(removed, 0, "future-dated file must not be touched");
        assert!(p.exists());
    }

    /// review F-6 (2026-07-20): one undeletable file must not fail
    /// the whole sweep — the `remove_file` error path logs and
    /// continues, and rotate still returns Ok. (Read-only directory
    /// makes every unlink EACCES on unix; run as non-root.)
    #[cfg(unix)]
    #[test]
    fn rotate_continues_past_remove_failure() {
        use std::os::unix::fs::PermissionsExt;
        // round-2 F-5: the EACCES injection only works for non-root —
        // root ignores the 0o555 dir mode and the unlink SUCCEEDS,
        // flipping the assertion. Skip loudly rather than fail on a
        // rootful CI image.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("rotate_continues_past_remove_failure: skipped (running as root)");
            return;
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let old = (Local::now() - chrono::Duration::days(30))
            .format("%Y-%m-%d")
            .to_string();
        fs::write(temp.path().join(format!("app-{old}.jsonl")), b"old").unwrap();
        // Read+exec only → read_dir succeeds, unlink fails with EACCES.
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let result = rotate(temp.path(), 7);
        // Restore BEFORE tempdir drop (drop needs write to unlink).
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(result.expect("remove failure must not fail the sweep"), 0);
    }

    /// Task 2(设计 §6.2):显式快照写 —— `with_scope` 固定入口 context,
    /// 与当前 provider 状态解耦(异步 apply 的结局事件不被后续动作串改)。
    #[test]
    fn append_with_scope_pins_explicit_snapshot() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        let ctx = crate::app_log::context::VerifyContext {
            run_id: "abc123def456".to_string(),
            scenario_id: "boot".to_string(),
            revision: 1,
            action_seq: Some(5),
        };
        append_line_in_blocking_with_scope(
            dir,
            "agent_runtime_config",
            "info",
            serde_json::json!({"event": "runtime_apply_begin"}),
            Some(&ctx),
        )
        .expect("scoped append");
        let today = Local::now().format("%Y-%m-%d").to_string();
        let content =
            fs::read_to_string(dir.join(format!("app-{today}.jsonl"))).expect("read jsonl");
        let parsed: serde_json::Value =
            serde_json::from_str(content.lines().next().unwrap()).expect("parse");
        assert_eq!(parsed["payload"]["verify"]["action_seq"], 5);
        assert_eq!(parsed["payload"]["verify"]["run_id"], "abc123def456");
        assert_eq!(parsed["payload"]["event"], "runtime_apply_begin");
    }

    /// review F-6 (2026-07-20): tag/level validation runs BEFORE
    /// `create_dir_all` — an invalid write attempt must not leave a
    /// half-created log directory behind (position contract between
    /// the validators and the fs side-effect).
    #[tokio::test]
    async fn append_line_in_invalid_tag_creates_no_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let logs = temp.path().join("logs");
        let err = append_line_in(&logs, "bad tag with spaces", "info", serde_json::json!({}))
            .await
            .expect_err("invalid tag must be rejected");
        assert!(
            err.contains("tag"),
            "error must name the offending field: {err}"
        );
        assert!(
            !logs.exists(),
            "validation must run before create_dir_all — no directory may be created"
        );
    }
}
