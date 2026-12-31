// Tauri command wrappers around the audit-trail IO in
// `kaya_core::audit::io`. The core crate owns the data shape
// (`SessionMeta`) and the IO logic; this module owns the
// `#[tauri::command]`-decorated entry points the JS frontend
// invokes and the wire-shape `Args` structs the frontend sends.
//
// The base_dir is resolved here (via `kaya_core::audit::io::audit_base_dir`)
// and passed to the core fns — the core crate never sees
// `tauri::State` and never has to know about the user's home
// directory resolution rules.
//
// Originally lived in `src-tauri/src/audit.rs`; the inner IO
// helpers moved to `crates/kaya-core/src/audit/io.rs` in Task 3
// of the kaya-cli refactor so the CLI can re-use the same audit
// trail format without depending on Tauri.

use kaya_core::audit::io as audit_io;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct AuditAppendEventArgs {
    pub session_id: String,
    pub event: serde_json::Value,
}

#[derive(Deserialize)]
pub struct AuditListSessionsArgs {
    pub current_session_id: String,
}

#[derive(Deserialize)]
pub struct AuditReadSessionArgs {
    pub session_id: String,
}

#[tauri::command]
pub async fn audit_append_event(args: AuditAppendEventArgs) -> Result<(), String> {
    audit_io::append_event_to_dir(audit_io::audit_base_dir(), args.session_id, args.event).await
}

#[tauri::command]
pub async fn audit_list_sessions(
    args: AuditListSessionsArgs,
) -> Result<Vec<audit_io::SessionMeta>, String> {
    // review 修复:同步全目录扫描改 spawn_blocking —— 慢盘(iCloud/加密
    // APFS)或大 retention 时冻结全部 IPC(含 llm_chat ack),与
    // app_log_tauri 已修的同类问题对齐。
    let base_dir = audit_io::audit_base_dir();
    let current_session_id = args.current_session_id;
    tokio::task::spawn_blocking(move || audit_io::list_sessions_in(&base_dir, &current_session_id))
        .await
        .map_err(|e| format!("audit_list_sessions join error: {e}"))?
}

#[tauri::command]
pub async fn audit_read_session(
    args: AuditReadSessionArgs,
) -> Result<Vec<serde_json::Value>, String> {
    let base_dir = audit_io::audit_base_dir();
    let session_id = args.session_id;
    tokio::task::spawn_blocking(move || audit_io::read_session_in(&base_dir, &session_id))
        .await
        .map_err(|e| format!("audit_read_session join error: {e}"))?
}

#[derive(Deserialize)]
pub struct AuditWriteReportArgs {
    pub session_id: String,
    pub report: serde_json::Value,
}

#[tauri::command]
pub async fn audit_write_report(args: AuditWriteReportArgs) -> Result<(), String> {
    let base_dir = audit_io::audit_base_dir();
    let session_id = args.session_id;
    let report = args.report;
    tokio::task::spawn_blocking(move || audit_io::write_report_in(&base_dir, &session_id, report))
        .await
        .map_err(|e| format!("audit_write_report join error: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    // Command wrappers are plain async fns — callable without a Tauri
    // runtime. HOME is redirected so audit_io's per-call $HOME resolution
    // lands in a tempdir. Locked by the crate-level HOME_LOCK (see
    // src-tauri/src/lib.rs::HOME_LOCK) to serialize with sibling modules.
    // HomeGuard 与 app_log/debug 测试共用同一份(app_log_tauri.rs)。
    use crate::app_log_tauri::HomeGuard;

    #[test]
    fn wire_args_deserialize_snake_case() {
        let args: AuditAppendEventArgs =
            serde_json::from_str(r#"{"session_id":"s1","event":{"kind":"x","n":1}}"#)
                .expect("snake_case JS payload must deserialize");
        assert_eq!(args.session_id, "s1");
        assert_eq!(args.event["n"], 1);

        let args: AuditListSessionsArgs =
            serde_json::from_str(r#"{"current_session_id":"s1"}"#).unwrap();
        assert_eq!(args.current_session_id, "s1");

        let args: AuditReadSessionArgs = serde_json::from_str(r#"{"session_id":"s1"}"#).unwrap();
        assert_eq!(args.session_id, "s1");

        let args: AuditWriteReportArgs =
            serde_json::from_str(r#"{"session_id":"s1","report":{"r":1}}"#).unwrap();
        assert_eq!(args.session_id, "s1");
        assert_eq!(args.report["r"], 1);
    }

    #[tokio::test]
    async fn audit_append_list_read_report_roundtrip() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();

        audit_append_event(AuditAppendEventArgs {
            session_id: "s1".into(),
            event: serde_json::json!({"kind": "tool_call", "name": "run_shell"}),
        })
        .await
        .expect("append must succeed");

        let sessions = audit_list_sessions(AuditListSessionsArgs {
            current_session_id: "s1".into(),
        })
        .await
        .expect("list must succeed");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "s1");

        let events = audit_read_session(AuditReadSessionArgs {
            session_id: "s1".into(),
        })
        .await
        .expect("read must succeed");
        assert_eq!(events.len(), 1, "got: {events:?}");
        assert_eq!(events[0]["kind"], "tool_call");

        audit_write_report(AuditWriteReportArgs {
            session_id: "s1".into(),
            report: serde_json::json!({"summary": "ok"}),
        })
        .await
        .expect("report write must succeed");
        // 报告是独立文件,不污染事件流
        let events2 = audit_read_session(AuditReadSessionArgs {
            session_id: "s1".into(),
        })
        .await
        .unwrap();
        assert_eq!(events2.len(), 1);
    }

    #[tokio::test]
    async fn audit_unknown_session_is_empty_not_error() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        let sessions = audit_list_sessions(AuditListSessionsArgs {
            current_session_id: "ghost".into(),
        })
        .await
        .expect("list with no sessions must be empty, not error");
        assert!(sessions.is_empty());
        let events = audit_read_session(AuditReadSessionArgs {
            session_id: "ghost".into(),
        })
        .await
        .expect("read missing session must be empty");
        assert!(events.is_empty());
    }
}
