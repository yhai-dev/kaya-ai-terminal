// Debug-capture IO — pure (no Tauri) functions that read / write
// per-session `turn-N.json` files under `<base_dir>/<sessionId>/`.
//
// The original module lived in `src-tauri/src/debug.rs`; the
// `#[tauri::command]`-decorated wrappers (debug_write_turn /
// debug_list_sessions / debug_list_turns / debug_read_turn /
// debug_purge_all) are now thin shims in
// `src-tauri/src/debug_tauri.rs` that resolve the base_dir and
// delegate to the `pub` functions in this file.
//
// `DebugSessionMeta` / `DebugTurnMeta` / `DebugPurgeResult` are
// `Serialize` (the Tauri command serializes them for the JS wire)
// but live here so the data shape is owned by the core crate, not
// by the Tauri command layer.
//
// `Args` structs (e.g. `DebugWriteTurnArgs`) are intentionally NOT
// defined here — the wire shape is JS-facing and must stay in the
// Tauri command module so the `tauri-wrappers.test.ts` tripwire
// keeps locking the same JSON keys.

use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

// ---- 目录 helper ----

/// `~/.kaya/debug` — all session debug data root.
///
/// `pub` so the Tauri command wrapper and the kaya-cli binary
/// can call it directly. Tests inject a tempdir via the `base_dir`
/// parameter on the IO functions instead of using this helper.
pub fn debug_base_dir() -> PathBuf {
    // Same convention as `config::default_config_path` /
    // `repl::history_path` / `audit::audit_base_dir`: home 走单点
    // `pty::env::get_home_dir`(Windows 移植 Phase 1a:$HOME →
    // %USERPROFILE%)。Fallback to `.` matches the pre-unification
    // behavior for the edge case of an unset HOME (effectively never
    // happens on macOS/Linux dev machines).
    crate::pty::env::get_home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".kaya")
        .join("debug")
}

/// `<base_dir>/<session_id>/turn-<N>.json` — single turn file.
pub fn debug_turn_path_in(base_dir: &Path, session_id: &str, turn_index: u64) -> PathBuf {
    base_dir
        .join(session_id)
        .join(format!("turn-{}.json", turn_index))
}

/// 下一个可用的 turn index = session 目录下已存在的最大 turn-N.json 的 N + 1。
/// 目录不存在 / 没有 turn-*.json 时返 1。Sync(纯 fs::read_dir,跟
/// `write_turn_to_dir` 内部的 spawn_blocking 段独立),调用方负责调度到
/// blocking pool。
///
/// **不变量**:counter **只在 toggle on 时才递增**(调用方仅在 debug_capture
/// == true 时才调),所以"toggle off 跑 10 个 turn 再 toggle on 写第 1 个
/// turn"会自然得到 max(existing) + 1 —— 跟老前端 `nextDebugTurnIndex`
/// 的语义一致,但不需要 localStorage 持久化(扫目录更鲁棒,清 localStorage
/// 不会破坏)。
pub fn next_turn_index_in(base_dir: &Path, session_id: &str) -> u64 {
    // Round-17: validate session_id BEFORE filesystem join. The
    // round-15 fix added validation to `write_turn_to_dir` /
    // `list_turns_in` / `read_turn_in`, but missed these two
    // helper functions called by the Tauri command layer BEFORE
    // the write path validates. A malicious session_id like
    // `"../../tmp/evil"` would have `base_dir.join(...)` resolve
    // outside the debug root, and `fs::read_dir` would list
    // files in an arbitrary directory. Returning a wrong turn
    // index corrupts debug capture state. Validation here closes
    // the bypass; on rejection the caller falls back to "no
    // existing turns" (1) which is a safe conservative default.
    if crate::audit::io::validate_session_id(session_id).is_err() {
        return 1;
    }
    let dir = base_dir.join(session_id);
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return 1, // 目录不存在 → 第一个 turn
    };
    let mut max_n: u64 = 0;
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if !fname.starts_with("turn-") || !fname.ends_with(".json") {
            continue;
        }
        // turn-N.json → N
        let n_str = &fname[5..fname.len() - 5];
        if let Ok(n) = n_str.parse::<u64>() {
            if n > max_n {
                max_n = n;
            }
        }
    }
    max_n + 1
}

/// session 目录下最近一次 turn-N.json 的 N(Rust response-side write 用:
/// merge 模式要知道"之前 request 写盘用的是哪个 turn_index",不能凭空
/// 写一个 turn-(N+1))。目录不存在 / 没有 turn-*.json 时返 None —— 调用
/// 方退化成 1。
pub fn last_turn_index_in(base_dir: &Path, session_id: &str) -> Option<u64> {
    // Round-17: same validation as next_turn_index_in — see that
    // function's doc for the path-traversal bypass rationale.
    if crate::audit::io::validate_session_id(session_id).is_err() {
        return None;
    }
    let dir = base_dir.join(session_id);
    let entries = fs::read_dir(&dir).ok()?;
    let mut max_n: u64 = 0;
    let mut found = false;
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if !fname.starts_with("turn-") || !fname.ends_with(".json") {
            continue;
        }
        let n_str = &fname[5..fname.len() - 5];
        if let Ok(n) = n_str.parse::<u64>() {
            if n > max_n {
                max_n = n;
            }
            found = true;
        }
    }
    if found {
        Some(max_n)
    } else {
        None
    }
}

// 单 turn 文件最大字节数 —— merge 之后算。TS 端 debugCapture.ts::MAX_TURN_BYTES
// (5 MB) 只是「单次 payload 写入」快筛,Rust 这里再校验 merge 后的总文件大小,
// 因为 response + request 合并起来可能超过单边 5 MB。
const MAX_TURN_BYTES: usize = 5 * 1024 * 1024;

// ---- 返回类型 ----

#[derive(Serialize)]
pub struct DebugSessionMeta {
    pub session_id: String,
    pub turn_count: usize,
    pub total_bytes: u64,
    pub last_captured_at: i64,
}

#[derive(Serialize)]
pub struct DebugTurnMeta {
    pub turn_index: u64,
    pub size_bytes: u64,
    pub captured_at: i64,
    pub has_request: bool,
    pub has_response: bool,
}

#[derive(Serialize)]
pub struct DebugPurgeResult {
    pub sessions_removed: usize,
    pub turns_removed: usize,
}

// ---- 核心:写 turn 到 base_dir(纯函数,跟 audit 的 append_event_to_dir 同款) ----

/// Write (or merge) a turn payload to
/// `<base_dir>/<session_id>/turn-<turn_index>.json`.
///
/// When `merge_response_only == true` and the file already exists,
/// only the `response` and `capturedAt` fields of the new payload
/// are merged into the existing JSON — the previously-written
/// `request` (and any other top-level fields) is preserved. This
/// avoids the TS side having to read-merge-write.
///
/// `session_id` / `turn_index` / `payload` / `merge_response_only`
/// are passed in directly so the core fn never sees the wire-shape
/// `Args` struct.
///
/// fs I/O is dispatched to `tokio::task::spawn_blocking` so the
/// Tauri runtime's main thread doesn't block on disk. The serde
/// serialize step is left in the async context — pure CPU, < 16 KB
/// per event, cheaper than scheduling to the blocking pool.
pub async fn write_turn_to_dir(
    base_dir: &Path,
    session_id: String,
    turn_index: u64,
    payload: serde_json::Value,
    merge_response_only: bool,
) -> Result<(), String> {
    // Round-15: validate session_id before filesystem join — see
    // `crates/kaya-core/src/audit/io.rs::validate_session_id` for
    // the rationale (path-traversal / disk-exhaustion guard). Same
    // helper is reused because the constraints are identical (UUID-
    // shaped ids from `startNewChatSession`, max 128 chars, no path
    // separators).
    crate::audit::io::validate_session_id(&session_id)?;
    let dir = base_dir.join(&session_id);
    let path = debug_turn_path_in(base_dir, &session_id, turn_index);

    // review 修复:大小上限在函数顶部统一生效(覆盖模式 + merge 模式
    // 共用)。pre-fix 只有 merge 分支(写回前)校验 MAX_TURN_BYTES,
    // 覆盖模式(首次写入,含完整 history + systemPrompt 的 request
    // payload)直接 `fs::write` 无上限 —— 读端 read_turn_in 全量
    // read_to_string 无上限,超大 turn 可把 WebView OOM 在读端。
    // 这里对单边 payload 先拦一次;merge 合并后(可能拼出更大的 JSON)
    // 在闭包内再校验一次。
    let payload_json = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
    if payload_json.len() > MAX_TURN_BYTES {
        eprintln!(
            "[debug] turn {}/{} payload {} bytes > {} MB, skipping write",
            session_id,
            turn_index,
            payload_json.len(),
            MAX_TURN_BYTES / 1024 / 1024
        );
        return Ok(());
    }

    // merge mode: 读旧文件,只覆盖 response + capturedAt。
    // review 修复:读旧文件 + 合并 + 最终大小校验 + 写回全部放进同一个
    // spawn_blocking —— pre-fix 读(198-206)与写(233-237)是两个独立
    // spawn_blocking,两个并发 merge(Drop guard fire-and-forget)各自读
    // 同一旧文件后分别写回,后写覆盖先写,一次 response/request 静默
    // 丢失;`path.exists()` 检查与 blocking 读之间文件被删还会整体报错。
    if merge_response_only && path.exists() {
        // 提前取出需要 merge 的字段(map clone),闭包内不再引用 payload;
        // merge_path 单独 clone,避免与覆盖分支的 `path` move 冲突。
        let merge_path = path.clone();
        let payload_fields = payload.as_object().map(|o| {
            let mut m = serde_json::Map::new();
            if let Some(resp) = o.get("response") {
                m.insert("response".to_string(), resp.clone());
            }
            if let Some(ca) = o.get("capturedAt") {
                m.insert("capturedAt".to_string(), ca.clone());
            }
            m
        });
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let existing_json: serde_json::Value = fs::read_to_string(&merge_path)
                .map_err(|e| e.to_string())
                .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))?;

            let mut merged = existing_json;
            if let (Some(merged_obj), Some(fields)) = (merged.as_object_mut(), payload_fields) {
                for (k, v) in fields {
                    merged_obj.insert(k, v);
                }
            }

            let json = serde_json::to_string_pretty(&merged).map_err(|e| e.to_string())?;
            // Merge 后做最终大小校验 —— request + response 合起来可能
            // > MAX_TURN_BYTES。超了就跳过这次写入(已写的旧文件保留),
            // 不让一个超大 turn 把 WebView OOM 在读端。
            if json.len() > MAX_TURN_BYTES {
                eprintln!(
                    "[debug] turn {}/{} merged {} bytes > {} MB, skipping merge write",
                    session_id,
                    turn_index,
                    json.len(),
                    MAX_TURN_BYTES / 1024 / 1024
                );
                return Ok(());
            }
            fs::write(&merge_path, json).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| format!("debug spawn_blocking join error: {}", e))??;
        return Ok(());
    }

    // 覆盖模式:首次写入
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        write_turn_file(&path, payload_json.as_bytes())
    })
    .await
    .map_err(|e| format!("debug spawn_blocking join error: {}", e))??;
    Ok(())
}

/// review 修复(privacy):debug capture 的 turn-N.json 含完整
/// request/response(systemPrompt、用户输入、LLM 输出),创建时必须
/// 0o600 —— `fs::write` 跟随 umask(macOS 默认 0644),同机其它用户
/// 可读。参照 history/io.rs round-119:OpenOptionsExt::mode 在 open
/// 时原子生效。非 unix 平台退化为原 `fs::write`。
#[cfg(unix)]
fn write_turn_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())?;
    f.write_all(contents).map_err(|e| e.to_string())
}

#[cfg(not(unix))]
fn write_turn_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    fs::write(path, contents).map_err(|e| e.to_string())
}

/// List all sessions under `base_dir`, with per-session
/// `turn_count` / `total_bytes` / `last_captured_at`. Sorted by
/// `last_captured_at` descending.
pub fn list_sessions_in(base_dir: &Path) -> Result<Vec<DebugSessionMeta>, String> {
    if !base_dir.exists() {
        return Ok(vec![]);
    }
    let mut sessions = vec![];
    for entry in fs::read_dir(base_dir).map_err(|e| e.to_string())? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let sid = entry.file_name().to_string_lossy().to_string();
        let mut turn_count = 0usize;
        let mut total_bytes = 0u64;
        let mut last_captured_at = 0i64;
        for f in fs::read_dir(entry.path()).map_err(|e| e.to_string())? {
            let f = match f {
                Ok(f) => f,
                Err(_) => continue,
            };
            let fname = f.file_name().to_string_lossy().to_string();
            if !fname.starts_with("turn-") || !fname.ends_with(".json") {
                continue;
            }
            turn_count += 1;
            let meta = match f.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            total_bytes += meta.len();
            // 读取 capturedAt 字段(顶层)
            if let Ok(s) = fs::read_to_string(f.path()) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                    if let Some(ca) = v["capturedAt"].as_i64() {
                        if ca > last_captured_at {
                            last_captured_at = ca;
                        }
                    }
                }
            }
        }
        if turn_count == 0 {
            continue;
        }
        sessions.push(DebugSessionMeta {
            session_id: sid,
            turn_count,
            total_bytes,
            last_captured_at,
        });
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_captured_at));
    Ok(sessions)
}

/// List all turns in a single session, sorted by `turn_index` ASC.
pub fn list_turns_in(base_dir: &Path, session_id: &str) -> Result<Vec<DebugTurnMeta>, String> {
    crate::audit::io::validate_session_id(session_id)?;
    let sdir = base_dir.join(session_id);
    if !sdir.exists() {
        return Ok(vec![]);
    }
    let mut turns = vec![];
    for f in fs::read_dir(&sdir).map_err(|e| e.to_string())? {
        let f = match f {
            Ok(f) => f,
            Err(_) => continue,
        };
        let fname = f.file_name().to_string_lossy().to_string();
        if !fname.starts_with("turn-") || !fname.ends_with(".json") {
            continue;
        }
        // turn-N.json -> N
        let n_str = &fname[5..fname.len() - 5];
        let turn_index: u64 = match n_str.parse() {
            Ok(n) => n,
            Err(_) => continue,
        };
        let meta = match f.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let size_bytes = meta.len();
        let mut captured_at = 0i64;
        let mut has_request = false;
        let mut has_response = false;
        if let Ok(s) = fs::read_to_string(f.path()) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                if let Some(ca) = v["capturedAt"].as_i64() {
                    captured_at = ca;
                }
                if !v["request"].is_null() {
                    has_request = true;
                }
                if !v["response"].is_null() {
                    has_response = true;
                }
            }
        }
        turns.push(DebugTurnMeta {
            turn_index,
            size_bytes,
            captured_at,
            has_request,
            has_response,
        });
    }
    turns.sort_by_key(|t| t.turn_index);
    Ok(turns)
}

/// Read a single turn file. Returns `Err` when the file doesn't
/// exist (the Tauri command turns that into a JS error).
pub fn read_turn_in(
    base_dir: &Path,
    session_id: &str,
    turn_index: u64,
) -> Result<serde_json::Value, String> {
    crate::audit::io::validate_session_id(session_id)?;
    let path = debug_turn_path_in(base_dir, session_id, turn_index);
    if !path.exists() {
        return Err(format!("turn {}/{} not found", session_id, turn_index));
    }
    let s = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    serde_json::from_str(&s).map_err(|e| e.to_string())
}

/// Purge every session under `base_dir`. Returns the count of
/// sessions and turns removed. The `turn_count` is computed BEFORE
/// the session is removed (so reports subdirs etc. don't get
/// double-counted).
pub fn purge_all_in(base_dir: &Path) -> Result<DebugPurgeResult, String> {
    if !base_dir.exists() {
        return Ok(DebugPurgeResult {
            sessions_removed: 0,
            turns_removed: 0,
        });
    }
    let mut sessions_removed = 0usize;
    let mut turns_removed = 0usize;
    for entry in fs::read_dir(base_dir).map_err(|e| e.to_string())? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        // 先数 turn 文件(不算 reports 子目录之类)
        for f in fs::read_dir(entry.path()).map_err(|e| e.to_string())? {
            let f = match f {
                Ok(f) => f,
                Err(_) => continue,
            };
            let fname = f.file_name().to_string_lossy().to_string();
            if fname.starts_with("turn-") && fname.ends_with(".json") {
                turns_removed += 1;
            }
        }
        fs::remove_dir_all(entry.path()).map_err(|e| e.to_string())?;
        sessions_removed += 1;
    }
    Ok(DebugPurgeResult {
        sessions_removed,
        turns_removed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// happy path:`write_turn_to_dir` 把 payload 写到
    /// `<base>/<sid>/turn-N.json`。
    #[tokio::test]
    async fn debug_write_turn_creates_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let payload = serde_json::json!({
            "schemaVersion": 1,
            "turnIndex": 1,
            "capturedAt": 1_700_000_000_000_i64,
            "request": { "systemPrompt": "# 安全原则" },
            "response": null
        });
        write_turn_to_dir(
            temp.path(),
            "s_test1234".to_string(),
            1,
            payload.clone(),
            false,
        )
        .await
        .expect("write should succeed");

        let path = temp.path().join("s_test1234").join("turn-1.json");
        let content = fs::read_to_string(&path).expect("read");
        let parsed: serde_json::Value = serde_json::from_str(&content).expect("parse");
        assert_eq!(parsed["turnIndex"], 1);
        assert_eq!(parsed["request"]["systemPrompt"], "# 安全原则");
        assert!(parsed["response"].is_null());
    }

    /// review 修复(privacy)回归锁:turn-N.json 创建时必须 0o600 ——
    /// 文件含完整 request/response(用户输入 + LLM 输出),umask 默认
    /// 0644 会让同机其它用户可读。
    #[cfg(unix)]
    #[tokio::test]
    async fn debug_write_turn_creates_file_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let payload = serde_json::json!({
            "schemaVersion": 1,
            "turnIndex": 1,
            "capturedAt": 1_700_000_000_000_i64,
            "request": { "systemPrompt": "secret context" },
            "response": null
        });
        write_turn_to_dir(temp.path(), "s_mode600".to_string(), 1, payload, false)
            .await
            .expect("write should succeed");
        let path = temp.path().join("s_mode600").join("turn-1.json");
        let mode = fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "debug turn file must be 0o600 (was 0o{mode:o})"
        );
    }

    /// 二次写入同 turn,merge_response_only=true → 旧 request 保留,response 被覆盖。
    #[tokio::test]
    async fn debug_write_turn_merge_preserves_request() {
        let temp = tempfile::tempdir().expect("tempdir");
        // 第一次:写 request
        let first = serde_json::json!({
            "schemaVersion": 1,
            "turnIndex": 2,
            "capturedAt": 1_700_000_000_000_i64,
            "request": { "systemPrompt": "ORIGINAL", "modelIdRequested": "deepseek-v4" },
            "response": null
        });
        write_turn_to_dir(temp.path(), "s_merge".to_string(), 2, first, false)
            .await
            .expect("first write");

        // 第二次:merge response
        let second = serde_json::json!({
            "schemaVersion": 1,
            "turnIndex": 2,
            "capturedAt": 1_700_000_001_000_i64,
            "request": { "systemPrompt": "OVERWRITTEN-IGNORED", "modelIdRequested": "OVERWRITTEN" },
            "response": { "finishReason": "stop", "totalUsage": { "inputTokens": 100 } }
        });
        write_turn_to_dir(temp.path(), "s_merge".to_string(), 2, second, true)
            .await
            .expect("merge write");

        let path = temp.path().join("s_merge").join("turn-2.json");
        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("parse");
        // request 字段是第一次写的(没被第二次的 payload 覆盖)
        assert_eq!(parsed["request"]["systemPrompt"], "ORIGINAL");
        assert_eq!(parsed["request"]["modelIdRequested"], "deepseek-v4");
        // response 字段是第二次写的
        assert_eq!(parsed["response"]["finishReason"], "stop");
        assert_eq!(parsed["response"]["totalUsage"]["inputTokens"], 100);
        // capturedAt 更新到第二次
        assert_eq!(parsed["capturedAt"], 1_700_000_001_000_i64);
    }

    /// merge mode 但文件不存在 → 正常写入(不报错)。
    /// 验证 path 不存在时 merge 退化为首次写入。
    #[tokio::test]
    async fn debug_write_turn_merge_on_missing_file_falls_back() {
        let temp = tempfile::tempdir().expect("tempdir");
        let payload = serde_json::json!({
            "schemaVersion": 1,
            "turnIndex": 5,
            "capturedAt": 1_700_000_000_000_i64,
            "request": { "systemPrompt": "first time" },
            "response": null
        });
        write_turn_to_dir(
            temp.path(),
            "s_first".to_string(),
            5,
            payload.clone(),
            true, // merge 但文件不存在
        )
        .await
        .expect("should still write");

        let path = temp.path().join("s_first").join("turn-5.json");
        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("parse");
        assert_eq!(parsed["request"]["systemPrompt"], "first time");
    }

    /// Merge 后 request+response 合并大小超过 5 MB → 跳过这次 merge 写入,
    /// 旧文件保留(不会因为一次超大 turn 把 WebView OOM 在读端)。
    #[tokio::test]
    async fn debug_write_turn_merge_size_cap_skips_overflow() {
        let temp = tempfile::tempdir().expect("tempdir");
        // 第一次写一个 2 MB 的 request
        let big_request = "R".repeat(2 * 1024 * 1024);
        let first = serde_json::json!({
            "schemaVersion": 1,
            "turnIndex": 7,
            "capturedAt": 1_700_000_000_000_i64,
            "request": { "systemPrompt": big_request },
            "response": null
        });
        write_turn_to_dir(temp.path(), "s_oversize".to_string(), 7, first, false)
            .await
            .expect("first write");
        let path = temp.path().join("s_oversize").join("turn-7.json");
        let size_before = fs::metadata(&path).expect("stat").len();
        assert!(size_before > 0);

        // 第二次:merge 一个 4 MB response —— 合并后远超 5 MB
        let big_response = "P".repeat(4 * 1024 * 1024);
        let second = serde_json::json!({
            "schemaVersion": 1,
            "turnIndex": 7,
            "capturedAt": 1_700_000_001_000_i64,
            "request": null,
            "response": { "text": big_response }
        });
        write_turn_to_dir(temp.path(), "s_oversize".to_string(), 7, second, true)
            .await
            .expect("merge should silently skip");

        // 文件大小不变 —— merge 被跳过,旧 request-only 文件保留
        let size_after = fs::metadata(&path).expect("stat").len();
        assert_eq!(
            size_before, size_after,
            "size should not change after skipped merge"
        );
    }

    // ─── next_turn_index_in ───────────────────────────────────────────
    //
    // 锁住"counter 只在 toggle on 时递增"的不变量 —— 老前端
    // `nextDebugTurnIndex` 走 localStorage,新实现走扫目录;测试证明
    // 扫目录版本给出相同的语义(空目录→1,有 N→N+1)。

    /// session 目录不存在 → 返 1(第一个 turn)。
    #[test]
    fn next_turn_index_in_empty_dir_returns_1() {
        let temp = tempfile::tempdir().expect("tempdir");
        let n = next_turn_index_in(temp.path(), "s_empty");
        assert_eq!(n, 1, "missing session dir should yield turn index 1");
    }

    /// session 目录里已有 turn-1..5.json → 返 6。
    /// 同时验证乱序文件名 / 非 turn-*.json 文件被忽略。
    #[test]
    fn next_turn_index_in_with_existing_turns_returns_max_plus_one() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sdir = temp.path().join("s_existing");
        fs::create_dir_all(&sdir).expect("mkdir");
        // 乱序写:3, 1, 5, 2(故意颠倒)
        for n in [3u64, 1, 5, 2] {
            fs::write(
                sdir.join(format!("turn-{}.json", n)),
                format!("{{\"turnIndex\":{}}}", n),
            )
            .expect("write");
        }
        // 噪音文件 —— 不应该影响 max
        fs::write(sdir.join("session-meta.json"), "{}").expect("write");
        fs::write(sdir.join("turn-abc.json"), "{}").expect("write");
        let n = next_turn_index_in(temp.path(), "s_existing");
        assert_eq!(n, 6, "should return max(5) + 1 = 6");
    }

    // ─── last_turn_index_in ────────────────────────────────────────────
    //
    // 跟 next_turn_index_in 一对的 sibling —— response 侧写盘用。
    // 锁住"目录空返 None(让 caller 退化成 1)"和"乱序文件名被正确处理"。

    /// 目录不存在 / 目录里没 turn-*.json → 返 None。
    #[test]
    fn last_turn_index_in_empty_dir_returns_none() {
        let temp = tempfile::tempdir().expect("tempdir");
        let n = last_turn_index_in(temp.path(), "s_empty_resp");
        assert!(n.is_none(), "missing session dir should yield None");
    }

    /// 目录里有 turn-1, turn-3, turn-2 → 返 Some(3)。
    #[test]
    fn last_turn_index_in_returns_max_turn_number() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sdir = temp.path().join("s_resp");
        fs::create_dir_all(&sdir).expect("mkdir");
        for n in [1u64, 3, 2] {
            fs::write(
                sdir.join(format!("turn-{}.json", n)),
                format!("{{\"turnIndex\":{}}}", n),
            )
            .expect("write");
        }
        let n = last_turn_index_in(temp.path(), "s_resp");
        assert_eq!(n, Some(3), "should return max(3) = Some(3)");
    }

    // ─── list_sessions_in ────────────────────────────────────────────

    #[test]
    fn list_sessions_in_empty_base_dir_returns_empty() {
        let temp = tempfile::tempdir().expect("tempdir");
        // base_dir 不存在 → 空
        let r = list_sessions_in(temp.path()).expect("list");
        assert!(r.is_empty());
    }

    #[test]
    fn list_sessions_in_enumerates_sessions_with_turn_counts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        // 2 个 session: s_a (3 turns), s_b (1 turn)
        for (sid, count) in [("s_a", 3u64), ("s_b", 1)] {
            let sdir = base.join(sid);
            fs::create_dir_all(&sdir).expect("mkdir");
            for i in 1..=count {
                fs::write(
                    sdir.join(format!("turn-{}.json", i)),
                    format!("{{\"turnIndex\":{}}}", i),
                )
                .expect("write");
            }
        }
        let sessions = list_sessions_in(base).expect("list");
        assert_eq!(sessions.len(), 2);
        let a = sessions.iter().find(|s| s.session_id == "s_a").unwrap();
        assert_eq!(a.turn_count, 3);
        let b = sessions.iter().find(|s| s.session_id == "s_b").unwrap();
        assert_eq!(b.turn_count, 1);
    }

    #[test]
    fn list_sessions_in_sorts_by_last_captured_at_desc() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        // 写两个 session,用 capturedAt 区分新旧
        fs::create_dir_all(base.join("s_old")).unwrap();
        fs::write(
            base.join("s_old").join("turn-1.json"),
            r#"{"capturedAt":1000}"#,
        )
        .unwrap();
        fs::create_dir_all(base.join("s_new")).unwrap();
        fs::write(
            base.join("s_new").join("turn-1.json"),
            r#"{"capturedAt":2000}"#,
        )
        .unwrap();
        let sessions = list_sessions_in(base).expect("list");
        assert_eq!(sessions.len(), 2);
        // capturedAt=2000 的 s_new 应排第一
        assert_eq!(
            sessions[0].session_id, "s_new",
            "newest capturedAt should be first"
        );
        assert_eq!(sessions[0].last_captured_at, 2000);
        assert_eq!(sessions[1].last_captured_at, 1000);
    }

    #[test]
    fn list_sessions_in_skips_sessions_with_zero_turns() {
        // session dir 存在但里面没有任何 turn-*.json → 总 turn_count == 0 → skip
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        fs::create_dir_all(base.join("s_no_turns")).unwrap();
        let r = list_sessions_in(base).expect("list");
        assert!(r.is_empty(), "sessions with 0 turns are filtered out");
    }

    #[test]
    fn list_sessions_in_skips_files_at_base_dir_top_level() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        fs::write(base.join("random.txt"), "not a session").unwrap();
        let r = list_sessions_in(base).expect("list");
        assert!(r.is_empty());
    }

    #[test]
    fn list_sessions_in_handles_non_turn_files_in_session() {
        // session 目录里有 turn-1.json 和 random.txt → turn_count 只算 turn 文件。
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        let sdir = base.join("s_mixed");
        fs::create_dir_all(&sdir).unwrap();
        fs::write(sdir.join("turn-1.json"), "{}").unwrap();
        fs::write(sdir.join("notes.md"), "ignore").unwrap();
        let sessions = list_sessions_in(base).expect("list");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].turn_count, 1);
    }

    // ─── list_turns_in ───────────────────────────────────────────────

    #[test]
    fn list_turns_in_empty_session_returns_empty() {
        let temp = tempfile::tempdir().expect("tempdir");
        // session dir 不存在 → 空
        let r = list_turns_in(temp.path(), "s_empty").expect("list");
        assert!(r.is_empty());
    }

    #[test]
    fn list_turns_in_sorted_by_turn_index() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sdir = temp.path().join("s_sorted");
        fs::create_dir_all(&sdir).unwrap();
        // 乱序写
        for n in [3u64, 1, 2] {
            fs::write(
                sdir.join(format!("turn-{}.json", n)),
                format!(
                    r#"{{"turnIndex":{},"capturedAt":{},"request":{{}},"response":{{}}}}"#,
                    n,
                    n * 1000
                ),
            )
            .unwrap();
        }
        let turns = list_turns_in(temp.path(), "s_sorted").expect("list");
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].turn_index, 1);
        assert_eq!(turns[1].turn_index, 2);
        assert_eq!(turns[2].turn_index, 3);
    }

    #[test]
    fn list_turns_in_skips_non_turn_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sdir = temp.path().join("s_partial");
        fs::create_dir_all(&sdir).unwrap();
        fs::write(sdir.join("turn-1.json"), r#"{"turnIndex":1}"#).unwrap();
        fs::write(sdir.join("readme.md"), "ignore").unwrap();
        let turns = list_turns_in(temp.path(), "s_partial").expect("list");
        assert_eq!(turns.len(), 1);
    }

    // ─── read_turn_in ───────────────────────────────────────────────

    #[test]
    fn read_turn_in_missing_turn_errors() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(temp.path().join("s_missing")).unwrap();
        let r = read_turn_in(temp.path(), "s_missing", 1);
        assert!(r.is_err(), "missing turn file should error");
    }

    #[test]
    fn read_turn_in_returns_parsed_payload() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sdir = temp.path().join("s_round_trip");
        fs::create_dir_all(&sdir).unwrap();
        let payload = serde_json::json!({
            "schemaVersion": 1,
            "turnIndex": 42,
            "capturedAt": 9_999_999_i64,
            "request": {"systemPrompt": "you are an agent"},
            "response": null
        });
        fs::write(
            sdir.join("turn-42.json"),
            serde_json::to_string(&payload).unwrap(),
        )
        .unwrap();
        let got = read_turn_in(temp.path(), "s_round_trip", 42).expect("read");
        assert_eq!(got["turnIndex"], 42);
        assert_eq!(got["capturedAt"], 9_999_999_i64);
        assert_eq!(got["request"]["systemPrompt"], "you are an agent");
    }

    // ─── purge_all_in ───────────────────────────────────────────────

    #[test]
    fn purge_all_missing_base_returns_zero_zero() {
        let temp = tempfile::tempdir().expect("tempdir");
        // base_dir 不存在 → (0, 0)
        let r = purge_all_in(temp.path()).expect("purge");
        assert_eq!(r.sessions_removed, 0);
        assert_eq!(r.turns_removed, 0);
    }

    #[test]
    fn purge_all_removes_sessions_and_counts_turns() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        // s_a: 2 turns; s_b: 0 turns
        let a = base.join("s_a");
        fs::create_dir_all(&a).unwrap();
        fs::write(a.join("turn-1.json"), "{}").unwrap();
        fs::write(a.join("turn-2.json"), "{}").unwrap();
        fs::create_dir_all(base.join("s_b")).unwrap();

        let r = purge_all_in(base).expect("purge");
        assert_eq!(r.sessions_removed, 2);
        assert_eq!(r.turns_removed, 2, "should only count turn-*.json files");
        // sessions 子目录应该都被清掉(s_a, s_b 不存在了)。
        assert!(!a.exists());
        assert!(!base.join("s_b").exists());
    }

    #[test]
    fn purge_all_skips_top_level_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = temp.path();
        fs::write(base.join("stale.txt"), "not a session").unwrap();
        let r = purge_all_in(base).expect("purge");
        assert_eq!(r.sessions_removed, 0);
        assert_eq!(r.turns_removed, 0);
        // top-level 文件应该还在(因为不是 dir,被 skip)。
        assert!(base.join("stale.txt").exists());
    }
}
