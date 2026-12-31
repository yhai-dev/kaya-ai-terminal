// Tauri command wrappers around the debug-capture IO in
// `kaya_core::debug::io`. The core crate owns the data shape
// (`DebugSessionMeta` / `DebugTurnMeta` / `DebugPurgeResult`) and
// the IO logic; this module owns the `#[tauri::command]`-decorated
// entry points the JS frontend invokes and the wire-shape `Args`
// structs the frontend sends.
//
// The base_dir is resolved here (via `kaya_core::debug::io::debug_base_dir`)
// and passed to the core fns — the core crate never sees
// `tauri::State` and never has to know about the user's home
// directory resolution rules.
//
// Originally lived in `src-tauri/src/debug.rs`; the inner IO
// helpers moved to `crates/kaya-core/src/debug/io.rs` in Task 3
// of the kaya-cli refactor so the CLI can re-use the same
// debug-capture format without depending on Tauri.

use kaya_core::debug::io as debug_io;
use serde::Deserialize;
use std::path::Path;

/// spec §8.2:诊断导出排除闸 —— `agent-config-snapshots/**` 含用户明文
/// api_key 的接管快照(0o600 域,防护理由见 config_snapshot.rs 模块头);
/// §8.3:`gateway/privacy-events.jsonl` 含隐私保护明细**明文原文**(与快照
/// 同级敏感),两者都不得被任何诊断包 / debug dump / 支持文件导出带出。
/// 新增诊断导出收集文件时必须先过这道闸(按路径任一分段精确匹配,防相似
/// 目录名误伤;隐私明细文件名带 `.` 后缀变体——原子写 .tmp / 留底 .bak——
/// 同样拦下,fail-closed 方向)。`coordination/**` 的 WorkStore 与 SQLite
/// sidecar 同样是本机控制面状态,整个目录按分段精确排除。
///
/// 2026-10-26 Task 6(spec §10.2):`gateway/request-events.jsonl` 是零内容
/// 请求事件流(纯计数与维度标识,结构上无原文),但它与隐私明细同目录、同
/// 生命周期、同「本机状态不出本机」纪律 —— 诊断包一律不带出去(维度标识
/// 同样是本机行为画像)。原子写变体 `.tmp` 一并拦下。
/// `gateway/compatibility-events.jsonl` 另含固定协议字段路径与兼容性决策,
/// 同样不保存原文且不得随诊断导出;点后缀临时 / 备份变体同闸。`codex/**`、`codex-runtime/**`
/// （含点后缀变体）与 `supervision.json` / `supervision.lock`（含 `.lock` / `.tmp` /
/// `.bak` 点后缀变体）同样是本机运行时与监督控制面状态，一律排除在诊断导出之外。
///
/// 现状的 debug 命令只读写 `~/.kaya/debug/`,够不到快照目录;本闸是为
/// 诊断导出面预备的显式白名单守卫(`cfg_attr(not(test), allow(dead_code))`
/// 与 `model_library::set_binding` 同一约定:消费者随后续诊断导出需求
/// 接入),测试先把行为锁死。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn export_excludes(path: &Path) -> bool {
    path.components().any(|c| {
        let s = c.as_os_str();
        let model_name = s.to_string_lossy().to_ascii_lowercase();
        s == "vault-locks"
            || s == "coordination"
            || s == "memory"
            || model_name == "agent-observation"
            || model_name.starts_with("agent-observation.")
            || model_name == "codex"
            || model_name.starts_with("codex.")
            || model_name == "codex-runtime"
            || model_name.starts_with("codex-runtime.")
            || model_name.contains(".kaya-observation")
            || model_name.ends_with(".kaya-config.lock")
            || model_name == "model-library.json"
            || model_name.starts_with("model-library.json.")
            || model_name == "supervision.json"
            || model_name.starts_with("supervision.json.")
            || model_name == "supervision.lock"
            || model_name.starts_with("supervision.lock.")
            || s == kaya_core::agents::config_snapshot::SNAPSHOT_DIR
            || s.to_string_lossy()
                .starts_with(kaya_core::gateway::privacy_log::EVENTS_FILE_NAME)
            || s.to_string_lossy()
                .starts_with(kaya_core::gateway::request_log::REQUEST_EVENTS_FILE_NAME)
            || s.to_string_lossy()
                .starts_with(kaya_core::gateway::compatibility_log::COMPATIBILITY_EVENTS_FILE_NAME)
    })
}

#[derive(Deserialize)]
pub struct DebugWriteTurnArgs {
    pub session_id: String,
    pub turn_index: u64,
    pub payload: serde_json::Value,
    /// true: 只覆盖 payload.response 字段,保留已写入的 request(避免 TS 端 read-merge-write)。
    /// false: 整文件覆盖(首次写入 request 时)。TS 端 tauri.ts 必发,无 default。
    pub merge_response_only: bool,
}

#[tauri::command]
pub async fn debug_write_turn(args: DebugWriteTurnArgs) -> Result<(), String> {
    debug_io::write_turn_to_dir(
        debug_io::debug_base_dir().as_path(),
        args.session_id,
        args.turn_index,
        args.payload,
        args.merge_response_only,
    )
    .await
}

#[derive(Deserialize, Default)]
pub struct DebugListSessionsArgs {}

#[tauri::command]
pub async fn debug_list_sessions(
    _args: DebugListSessionsArgs,
) -> Result<Vec<debug_io::DebugSessionMeta>, String> {
    // review 修复:同步全目录扫描改 spawn_blocking(与 audit_tauri 同类)。
    let base_dir = debug_io::debug_base_dir();
    tokio::task::spawn_blocking(move || debug_io::list_sessions_in(&base_dir))
        .await
        .map_err(|e| format!("debug_list_sessions join error: {e}"))?
}

#[derive(Deserialize)]
pub struct DebugListTurnsArgs {
    pub session_id: String,
}

#[tauri::command]
pub async fn debug_list_turns(
    args: DebugListTurnsArgs,
) -> Result<Vec<debug_io::DebugTurnMeta>, String> {
    let base_dir = debug_io::debug_base_dir();
    let session_id = args.session_id;
    tokio::task::spawn_blocking(move || debug_io::list_turns_in(&base_dir, &session_id))
        .await
        .map_err(|e| format!("debug_list_turns join error: {e}"))?
}

#[derive(Deserialize)]
pub struct DebugReadTurnArgs {
    pub session_id: String,
    pub turn_index: u64,
}

#[tauri::command]
pub async fn debug_read_turn(args: DebugReadTurnArgs) -> Result<serde_json::Value, String> {
    let base_dir = debug_io::debug_base_dir();
    let session_id = args.session_id;
    let turn_index = args.turn_index;
    tokio::task::spawn_blocking(move || debug_io::read_turn_in(&base_dir, &session_id, turn_index))
        .await
        .map_err(|e| format!("debug_read_turn join error: {e}"))?
}

#[tauri::command]
pub async fn debug_purge_all(
    _args: DebugListSessionsArgs,
) -> Result<debug_io::DebugPurgeResult, String> {
    // review 修复:递归 remove_dir_all 是重磁盘操作 —— 改 spawn_blocking,
    // 不阻塞主线程(慢盘上曾点名过)。
    let base_dir = debug_io::debug_base_dir();
    tokio::task::spawn_blocking(move || debug_io::purge_all_in(&base_dir))
        .await
        .map_err(|e| format!("debug_purge_all join error: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    // Same pattern as audit_tauri::tests: plain async-fn wrappers +
    // temp HOME under the crate-level HOME_LOCK.
    // HomeGuard 与 app_log/audit 测试共用同一份(app_log_tauri.rs)。
    use crate::app_log_tauri::HomeGuard;

    #[test]
    fn wire_args_deserialize_snake_case() {
        let args: DebugWriteTurnArgs = serde_json::from_str(
            r#"{"session_id":"s1","turn_index":3,"payload":{"a":1},"merge_response_only":true}"#,
        )
        .expect("snake_case JS payload must deserialize");
        assert_eq!(args.session_id, "s1");
        assert_eq!(args.turn_index, 3);
        assert!(args.merge_response_only);

        let args: DebugListTurnsArgs = serde_json::from_str(r#"{"session_id":"s1"}"#).unwrap();
        assert_eq!(args.session_id, "s1");

        let args: DebugReadTurnArgs =
            serde_json::from_str(r#"{"session_id":"s1","turn_index":0}"#).unwrap();
        assert_eq!(args.session_id, "s1");
        assert_eq!(args.turn_index, 0);

        let _: DebugListSessionsArgs = serde_json::from_str("{}").unwrap();
    }

    #[tokio::test]
    async fn debug_write_list_read_purge_roundtrip() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();

        debug_write_turn(DebugWriteTurnArgs {
            session_id: "s1".into(),
            turn_index: 0,
            payload: serde_json::json!({"role": "user", "content": "hi"}),
            merge_response_only: false,
        })
        .await
        .expect("write turn must succeed");

        let sessions = debug_list_sessions(DebugListSessionsArgs {})
            .await
            .expect("list sessions must succeed");
        assert_eq!(sessions.len(), 1);

        let turns = debug_list_turns(DebugListTurnsArgs {
            session_id: "s1".into(),
        })
        .await
        .expect("list turns must succeed");
        assert_eq!(turns.len(), 1);

        let payload = debug_read_turn(DebugReadTurnArgs {
            session_id: "s1".into(),
            turn_index: 0,
        })
        .await
        .expect("read turn must succeed");
        assert_eq!(payload["content"], "hi");

        let purged = debug_purge_all(DebugListSessionsArgs {})
            .await
            .expect("purge must succeed");
        assert!(
            purged.sessions_removed >= 1,
            "got sessions={}",
            purged.sessions_removed
        );
        let sessions2 = debug_list_sessions(DebugListSessionsArgs {})
            .await
            .expect("list after purge must succeed");
        assert!(sessions2.is_empty());
    }

    #[tokio::test]
    async fn debug_read_missing_turn_is_err_not_panic() {
        let _lock = crate::HOME_LOCK.lock();
        let _home = HomeGuard::new();
        // 缺 turn 文件 → Err(命令 wrapper 原样透传),不能 panic。
        assert!(debug_read_turn(DebugReadTurnArgs {
            session_id: "ghost".into(),
            turn_index: 0,
        })
        .await
        .is_err());
    }

    /// spec §8.2 锁死:`agent-config-snapshots/**`(含 `.v1.bak` 留底与
    /// 任意深度嵌套)必须被诊断导出排除闸拦下;§8.3:隐私保护明细
    /// `privacy-events.jsonl`(含 .tmp/.bak 变体)同闸;`.kaya` 下其它目录
    /// (debug / logs / audit / gateway 其它文件)放行;相似目录名
    /// (`agent-config-snapshots-x`)不得被误伤。
    #[test]
    fn export_excludes_locks_out_agent_config_snapshots() {
        let kaya = Path::new("/home/u/.kaya");
        assert!(export_excludes(&kaya.join("vault-locks/namespace.lock")));
        assert!(export_excludes(&kaya.join("model-library.json.gate-epoch")));
        assert!(export_excludes(
            &kaya.join("model-library.json.gate-epoch.tmp")
        ));
        assert!(export_excludes(&kaya.join("MODEL-LIBRARY.JSON.GATE-EPOCH")));
        assert!(export_excludes(&kaya.join("model-library.json")));
        assert!(!export_excludes(&kaya.join("model-library-other.json")));
        assert!(export_excludes(&kaya.join("coordination/work.sqlite3")));
        assert!(export_excludes(&kaya.join("coordination/work.sqlite3-wal")));
        assert!(!export_excludes(
            &kaya.join("coordination-other/work.sqlite3")
        ));
        assert!(export_excludes(
            &kaya.join("agent-config-snapshots/kimi-code.json")
        ));
        assert!(export_excludes(
            &kaya.join("agent-config-snapshots/kimi-code.json.v1.bak")
        ));
        assert!(export_excludes(
            &kaya.join("agent-config-snapshots/nested/deep/kimi-code.json")
        ));
        assert!(export_excludes(
            &kaya.join("agent-config-snapshots/codex-base.lock")
        ));
        assert!(export_excludes(&kaya.join(
            "agent-config-snapshots/claude-code.unrestored.example.bak"
        )));
        assert!(!export_excludes(&kaya.join("debug/s_abc/turn-1.json")));
        assert!(!export_excludes(&kaya.join("logs/app-log.json")));
        assert!(export_excludes(
            &kaya.join("profiles/config.json.kaya-observation.abc.tmp")
        ));
        assert!(export_excludes(
            &kaya.join("profiles/config.json.kaya-observation-owner.json")
        ));
        assert!(!export_excludes(&kaya.join("audit/s_x/events.jsonl")));
        // §8.3 隐私保护明细(明文原文)与快照同级,本体与原子写 .tmp /
        // 留底变体都拦;其它网关文件(不含内容)放行。
        assert!(export_excludes(&kaya.join("gateway/privacy-events.jsonl")));
        assert!(export_excludes(
            &kaya.join("gateway/privacy-events.jsonl.tmp")
        ));
        assert!(!export_excludes(&kaya.join("gateway/config.json")));
        assert!(!export_excludes(
            &kaya.join("agent-config-snapshots-other/kimi-code.json")
        ));
        // 相对路径形态(导出收集器常见)同样按分段精确匹配。
        assert!(export_excludes(Path::new(
            "agent-config-snapshots/kimi-code.json"
        )));
        assert!(!export_excludes(Path::new("debug/s_abc/turn-1.json")));
    }

    /// 2026-10-26 Task 6(spec §10.2):零内容请求事件流
    /// `gateway/request-events.jsonl` 与隐私明细同纪律 —— 诊断包不带出
    /// (维度标识同样是本机行为画像)。本体与原子写 `.tmp` 变体都拦;
    /// 相似文件名(`request-events.jsonl.bak` 之类)按 `starts_with` 一并
    /// 拦下(fail-closed 方向)。
    #[test]
    fn export_excludes_locks_out_request_events() {
        let kaya = Path::new("/home/u/.kaya");
        assert!(export_excludes(&kaya.join("gateway/request-events.jsonl")));
        assert!(export_excludes(
            &kaya.join("gateway/request-events.jsonl.tmp")
        ));
        assert!(export_excludes(
            &kaya.join("gateway/request-events.jsonl.bak")
        ));
        // 相对路径形态同样拦。
        assert!(export_excludes(Path::new("gateway/request-events.jsonl")));
        // 网关目录下的其它文件(不含本机行为画像)放行。
        assert!(!export_excludes(&kaya.join("gateway/config.json")));
        assert!(!export_excludes(&kaya.join("gateway/owner.json")));
        // 明细与请求事件两个文件都拦 —— 两条独立闸;兼容事件由下一用例覆盖。
        assert!(export_excludes(&kaya.join("gateway/privacy-events.jsonl")));
    }

    #[test]
    fn export_excludes_locks_out_compatibility_events() {
        let kaya = Path::new("/home/u/.kaya");
        for suffix in ["", ".tmp", ".bak"] {
            let file = format!("gateway/compatibility-events.jsonl{suffix}");
            assert!(export_excludes(&kaya.join(&file)), "{file}");
            assert!(export_excludes(Path::new(&file)), "{file}");
        }
        assert!(!export_excludes(&kaya.join("gateway/config.json")));
    }

    #[test]
    fn export_excludes_locks_out_memory_root() {
        let kaya = Path::new("/home/u/.kaya");
        assert!(export_excludes(&kaya.join("memory/config.json")));
        assert!(export_excludes(&kaya.join("memory/episodic/2026-12.jsonl")));
        assert!(export_excludes(
            &kaya.join("memory/scopes/explicit-global/codex-home/MEMORY.md")
        ));
        assert!(export_excludes(Path::new("memory/config.json")));
        assert!(!export_excludes(&kaya.join("memory-other/config.json")));
    }

    #[test]
    fn export_excludes_locks_out_codex_runtime() {
        let kaya = Path::new("/home/u/.kaya");
        for rel in [
            "codex/memories_v2/memory_summary.md",
            "Codex.bak/sessions/a.jsonl",
            "codex-runtime",
            "codex-runtime/domains/d1/work/home/codex/config.toml",
            "CODEX-RUNTIME/domains/d1/work/home/codex/config.toml",
            "codex-runtime.bak/domains/d1/config.toml",
            "codex-runtime.tmp",
        ] {
            assert!(export_excludes(&kaya.join(rel)), "{rel}");
            assert!(export_excludes(Path::new(rel)), "{rel}");
        }
        assert!(!export_excludes(
            &kaya.join("codex-runtime-other/config.toml")
        ));
    }

    #[test]
    fn export_excludes_locks_out_supervision_control_files() {
        let kaya = Path::new("/home/u/.kaya");
        for rel in [
            "supervision.json",
            "supervision.json.lock",
            "supervision.json.tmp",
            "supervision.json.bak",
            "SUPERVISION.JSON",
            "SUPERVISION.JSON.LOCK",
            "SUPERVISION.JSON.TMP",
            "supervision.lock",
            "supervision.lock.tmp",
            "SUPERVISION.LOCK",
        ] {
            assert!(export_excludes(&kaya.join(rel)), "{rel}");
            assert!(export_excludes(Path::new(rel)), "{rel}");
        }
        assert!(!export_excludes(&kaya.join("supervision-other.json")));
        assert!(!export_excludes(&kaya.join("supervision-other.lock")));
    }
}
