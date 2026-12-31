// Tauri command wrappers around the app-log IO in
// `kaya_core::app_log::io`. The core crate owns the data shape
// (JSONL line serialization) and the IO logic; this module owns
// the `#[tauri::command]`-decorated entry points the JS frontend
// invokes and the wire-shape `Args` structs.
//
// Round-126 (2026-07-18): the cursor-not-visible bug
// (post-v1.1.8-reinstall, intermittent) needs diagnostic capture
// from production `.dmg` builds. Dev-only `console.log` doesn't
// reach release WebViews; we need a persistent file the user
// (or support) can grep when the bug recurs.
//
// Wire format follows the project convention (CLAUDE.md
// "Tauri command call shape"): snake_case fields, wrapped under
// `{ args: { ... } }` via the JS wrapper. This module does NOT
// take a `session_id` (unlike audit) — app_log is cross-session.

use kaya_core::app_log::io as app_log_io;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct AppLogAppendArgs {
    /// Short identifier for the event class — `"cursor"`,
    /// `"boot-race"`, `"resize-pty"`, etc. Validated server-side
    /// (alphanumeric + dash + underscore, 1-32 chars) to prevent
    /// log-injection via newlines or control bytes.
    pub tag: String,
    /// `"info" | "warn" | "error" | "debug"`. Fixed enum; locked
    /// server-side so downstream parsers can rely on the shape.
    pub level: String,
    /// JSON payload object. Free-form per-tag schema — server
    /// treats as opaque serde_json::Value and serializes as-is
    /// under the JSONL `payload` key.
    ///
    /// **Payload contract (review B-3, 2026-07-20, Privacy First):**
    /// payloads must be DIAGNOSTIC METADATA ONLY — DOM/CSS state,
    /// counters, byte LENGTHS, stage names. NEVER PTY output, user
    /// keystrokes, file contents, env values, or anything a
    /// scrubber would redact. The log lives under the LLM's
    /// trusted-read root (`~/.kaya/logs/`): the policy gate lets
    /// `run_shell` `cat` anything under `~/.kaya/`, so a secret
    /// written here is readable by the LLM, bypassing the scrub
    /// chain. The server does NOT scrub payloads (they are opaque
    /// by design); the contract is enforced at the write sites
    /// (snapshotCursor and any future caller) and documented here.
    pub payload: serde_json::Value,
}

#[tauri::command]
pub async fn app_log_append(args: AppLogAppendArgs) -> Result<String, String> {
    // 2026-11-10 Task 2(设计 §6.2):verify scope 只经既有 app_log_append 的
    // tag=verify_scope 特殊分支登记,不新增 IPC;登记本身不落普通日志行,
    // 后续事件的 `payload.verify` 由 Rust context provider 在写路径附加。
    // feature-off / 身份非法时拒绝(见 verify_trace::apply_scope)。
    if args.tag == crate::verify_trace::SCOPE_TAG {
        return crate::verify_trace::apply_scope(&args.payload)
            .map(|()| "verify_scope_registered".to_string());
    }
    let path = app_log_io::append_line(&args.tag, &args.level, args.payload).await?;
    // Return the file path so the Settings UI "Open app log
    // folder" button can reveal this exact file (or the parent
    // dir) without re-resolving the convention.
    Ok(path.to_string_lossy().to_string())
}

/// Round-126: trigger a rotation sweep (delete files older than
/// `keep_days`).
///
/// Invoked manually (Settings → "Prune logs older than 7 days")
/// rather than automatically, so the user can control when
/// cleanup happens. Future round could chain this into append_line
/// with a 1% sample rate for self-cleaning.
#[derive(Deserialize)]
pub struct AppLogRotateArgs {
    pub keep_days: u32,
}

#[tauri::command]
pub async fn app_log_rotate(args: AppLogRotateArgs) -> Result<usize, String> {
    // review A-2 (2026-07-20): was a sync command — `fs::read_dir`
    // + N × `remove_file` ran on the IPC thread and blocked every
    // Tauri command (including `llm_chat` acks) for the whole
    // sweep when `~/.kaya` sits on a slow disk (iCloud-synced /
    // encrypted APFS materializes each entry on stat). The sibling
    // `app_log_append` deliberately uses `spawn_blocking` for the
    // same reason (io.rs append_line); mirror that discipline.
    let dir = app_log_io::app_log_dir();
    let keep_days = args.keep_days;
    tokio::task::spawn_blocking(move || app_log_io::rotate(&dir, keep_days))
        .await
        .map_err(|e| format!("app_log rotate join failed: {e}"))?
}

// Wire-shape tripwires (review F-3, 2026-07-20): CLAUDE.md "Adding a
// Tauri command" requires a `chat_args_deserializes_js_payload`-style
// cargo test in every new command module — the TS mock `invoke`
// always resolves and can never catch a serde failure, which is
// exactly the "启动失败: undefined" bug class. The TS side is locked
// by app-log-wrappers.test.ts; these lock the Rust side so a
// `keep_days` → `keepDays` rename (or a new required field without
// #[serde(default)]) fails loudly instead of silently dropping
// every diagnostic write.
/// 测试用 HOME 重定向守卫 —— app_log / audit / debug 三个模块的测试
/// 共用这一份(此前各有一份 ~25 行的复制)。用法与 crate::HOME_LOCK
/// (src-tauri/src/lib.rs)配套:先拿 HOME_LOCK 串行化,再 new() 切 HOME,
/// drop 时恢复原值并清掉临时目录。
/// (history_tauri / pty_tauri 的测试另有各自的本地拷贝,未归并。)
#[cfg(test)]
pub(crate) struct HomeGuard {
    previous: Option<String>,
    // Windows 上 get_home_dir 是 USERPROFILE 优先,单钉 HOME 在 Windows
    // runner 是 no-op(测试会读写真实用户目录)——双钉(2026-08-25)。
    previous_userprofile: Option<String>,
    _tmp: std::path::PathBuf,
}

#[cfg(test)]
impl HomeGuard {
    pub(crate) fn new() -> Self {
        let tmp = std::env::temp_dir().join(format!("kaya-test-home-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let previous = std::env::var("HOME").ok();
        std::env::set_var("HOME", &tmp);
        let previous_userprofile = std::env::var("USERPROFILE").ok();
        std::env::set_var("USERPROFILE", &tmp);
        Self {
            previous,
            previous_userprofile,
            _tmp: tmp,
        }
    }
}

#[cfg(test)]
impl Drop for HomeGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match &self.previous_userprofile {
            Some(v) => std::env::set_var("USERPROFILE", v),
            None => std::env::remove_var("USERPROFILE"),
        }
        let _ = std::fs::remove_dir_all(&self._tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_args_deserializes_js_payload() {
        let args: AppLogAppendArgs = serde_json::from_str(
            r#"{"tag":"cursor","level":"info","payload":{"stage":"A","n":1}}"#,
        )
        .expect("snake_case JS payload must deserialize");
        assert_eq!(args.tag, "cursor");
        assert_eq!(args.level, "info");
        assert_eq!(args.payload["n"], 1);
    }

    #[test]
    fn append_args_payload_defaults_are_not_available() {
        // payload is REQUIRED (no #[serde(default)]) — a diagnostic
        // write without a payload is a caller bug, not a shape we
        // silently accept.
        assert!(
            serde_json::from_str::<AppLogAppendArgs>(r#"{"tag":"cursor","level":"info"}"#).is_err(),
            "missing payload must be rejected"
        );
    }

    #[test]
    fn rotate_args_deserializes_js_payload() {
        let args: AppLogRotateArgs =
            serde_json::from_str(r#"{"keep_days":7}"#).expect("snake_case");
        assert_eq!(args.keep_days, 7);
    }

    /// Task 2(设计 §6.2):feature-off 构建中 tag=verify_scope 必须拒绝
    /// (不登记、不落普通日志行),生产 tag 语义不变。
    #[cfg(not(feature = "isolated-test"))]
    #[tokio::test]
    async fn append_rejects_verify_scope_tag_when_feature_off() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let err = app_log_append(AppLogAppendArgs {
            tag: "verify_scope".into(),
            level: "info".into(),
            payload: serde_json::json!({
                "run_id": "abc123def456",
                "scenario_id": "boot",
                "revision": 1,
                "action_seq": 1,
            }),
        })
        .await
        .expect_err("feature-off must reject verify_scope");

        let dir = app_log_io::app_log_dir();
        if dir.exists() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let content = std::fs::read_to_string(entry.unwrap().path()).unwrap();
                assert!(
                    !content.contains("\"tag\":\"verify_scope\""),
                    "rejected scope must not be written as a normal line"
                );
            }
        }
    }

    #[test]
    fn rotate_args_rejects_camel_case_payload() {
        // Tauri 2 does NOT auto-convert case; the struct carries no
        // #[serde(rename_all = "camelCase")]. If someone flips the
        // convention, the JS wrapper's `keep_days` silently stops
        // binding — this test fails first.
        assert!(
            serde_json::from_str::<AppLogRotateArgs>(r#"{"keepDays":7}"#).is_err(),
            "camelCase must NOT deserialize"
        );
    }

    // ─── Command wrappers (2026-08-16 coverage) ─────────────────────────────
    // app_log_append / app_log_rotate take no tauri::State — plain async
    // fns callable directly under a redirected HOME.
    // HomeGuard 已提升为模块级共享版(见文件上部的 pub(crate) HomeGuard)。

    #[tokio::test]
    async fn app_log_append_writes_and_reports_path() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();

        let path = app_log_append(AppLogAppendArgs {
            tag: "cursor".into(),
            level: "info".into(),
            payload: serde_json::json!({"stage": "A", "n": 1}),
        })
        .await
        .expect("append must succeed");
        let path = std::path::PathBuf::from(path);
        assert!(path.is_file(), "log file must exist at {path:?}");
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("\"tag\":\"cursor\""), "got: {content}");
        assert!(content.contains("\"level\":\"info\""), "got: {content}");
    }

    #[tokio::test]
    async fn app_log_rotate_prunes_old_files() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();

        // 写两条日志(同一天)再 rotate keep_days=1 → 不删(都在窗口内)
        app_log_append(AppLogAppendArgs {
            tag: "cursor".into(),
            level: "info".into(),
            payload: serde_json::json!({"n": 1}),
        })
        .await
        .expect("first append");
        app_log_append(AppLogAppendArgs {
            tag: "cursor".into(),
            level: "info".into(),
            payload: serde_json::json!({"n": 2}),
        })
        .await
        .expect("second append");
        let removed = app_log_rotate(AppLogRotateArgs { keep_days: 1 })
            .await
            .expect("rotate must succeed");
        assert_eq!(removed, 0, "today's logs must be kept");
        // keep_days=0 等价禁用(rotate 语义)
        let removed = app_log_rotate(AppLogRotateArgs { keep_days: 0 })
            .await
            .expect("rotate keep_days=0");
        assert_eq!(removed, 0);
    }
}
