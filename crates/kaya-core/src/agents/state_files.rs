//! Agent hook 状态文件读取(2026-10-14,Agent Tune 配套):agent-tune 脚本
//! (claude-code / kimi-code 的 statusline 与 hooks、codex 的 notify、
//! opencode 的 kaya-status 插件)运行时把**元数据**写到
//! `~/.kaya/agent-state/<agent>-<session>.json`,这里负责读出最新一条。
//!
//! 隐私边界:状态文件只含 agent_id / session_id / model / context_pct /
//! cwd / event / ts(脚本侧契约,见 tune_scripts/kaya_tune_state.py);
//! 本模块只做只读扫描,坏文件 / 缺字段一律容忍跳过。

use std::path::Path;

/// 状态新鲜度窗口:距今超过 15 分钟的状态视为陈旧,不参与返回。
pub const FRESH_WINDOW_SECS: i64 = 15 * 60;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct AgentHookState {
    pub model: Option<String>,
    pub context_pct: Option<u8>,
    pub event: Option<String>,
    pub ts: i64,
    pub cwd: Option<String>,
}

/// 状态文件的 wire 形态(脚本写入;agent_id / session_id 只用于过滤,
/// 不回传)。
#[derive(serde::Deserialize)]
struct StateFileWire {
    agent_id: Option<String>,
    session_id: Option<String>,
    model: Option<String>,
    context_pct: Option<u8>,
    event: Option<String>,
    ts: Option<i64>,
    cwd: Option<String>,
}

/// 扫 `kaya_home/agent-state/*.json`,按 agent_id 过滤,取 ts 最新且距今
/// ≤ `FRESH_WINDOW_SECS` 的一条;`cwd` 给出时优先精确匹配 cwd 的文件,
/// 匹配不到回落该 agent 最新一条。坏文件 / 缺字段容忍跳过;目录不存在
/// 返回 None。
pub fn latest_hook_state(
    kaya_home: &Path,
    agent_id: &str,
    cwd: Option<&str>,
) -> Option<AgentHookState> {
    let dir = kaya_home.join("agent-state");
    let entries = std::fs::read_dir(&dir).ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;

    let mut best_any: Option<AgentHookState> = None;
    let mut best_cwd: Option<AgentHookState> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(wire) = serde_json::from_str::<StateFileWire>(&text) else {
            continue; // 坏 JSON 容忍跳过
        };
        // 缺会话/旧unknown共享文件不能代表某个活实例，保留磁盘文件但不消费。
        if wire
            .session_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty() || id == "unknown")
            || entry.file_name().to_string_lossy() == format!("{agent_id}-unknown.json")
        {
            continue;
        }
        // agent 过滤:记录里的 agent_id 优先;缺失回落文件名前缀
        // (`<agent>-<session>.json`,脚本侧契约)
        let matches_agent = match &wire.agent_id {
            Some(a) => a == agent_id,
            None => entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{agent_id}-")),
        };
        if !matches_agent {
            continue;
        }
        let Some(ts) = wire.ts else {
            continue; // 缺 ts 无法判新鲜度,跳过
        };
        if now - ts > FRESH_WINDOW_SECS {
            continue; // 陈旧(未来 ts 按新鲜处理,容忍时钟偏差)
        }
        let state = AgentHookState {
            model: wire.model,
            context_pct: wire.context_pct,
            event: wire.event,
            ts,
            cwd: wire.cwd,
        };
        if best_any.as_ref().is_none_or(|b| ts > b.ts) {
            best_any = Some(state.clone());
        }
        if let Some(want) = cwd {
            if state.cwd.as_deref() == Some(want) && best_cwd.as_ref().is_none_or(|b| ts > b.ts) {
                best_cwd = Some(state);
            }
        }
    }
    best_cwd.or(best_any)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _temp: tempfile::TempDir,
        kaya_home: std::path::PathBuf,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        Fixture {
            kaya_home: temp.path().join(".kaya"),
            _temp: temp,
        }
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn write_state(f: &Fixture, name: &str, content: &str) {
        let dir = f.kaya_home.join("agent-state");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), content).unwrap();
    }

    #[test]
    fn missing_dir_returns_none() {
        let f = fixture();
        assert!(latest_hook_state(&f.kaya_home, "claude-code", None).is_none());
    }

    #[test]
    fn unknown_or_absent_session_is_not_a_current_hook_fact() {
        let f = fixture();
        for (filename, session) in [
            ("unknown", Some("unknown")),
            ("missing", None),
            ("empty", Some("")),
        ] {
            let mut record =
                serde_json::json!({"agent_id": "claude-code", "context_pct": 42, "ts": now()});
            if let Some(session) = session {
                record["session_id"] = session.into();
            }
            write_state(
                &f,
                &format!("claude-code-{filename}.json"),
                &record.to_string(),
            );
        }
        assert!(latest_hook_state(&f.kaya_home, "claude-code", None).is_none());
        write_state(&f, "claude-code-real.json", &serde_json::json!({"agent_id":"claude-code", "session_id":"real", "context_pct":7, "ts":now()}).to_string());
        assert_eq!(
            latest_hook_state(&f.kaya_home, "claude-code", None)
                .unwrap()
                .context_pct,
            Some(7)
        );
    }

    #[test]
    fn fresh_state_returned() {
        let f = fixture();
        write_state(
            &f,
            "claude-code-sess1.json",
            &format!(
                r#"{{"agent_id":"claude-code","session_id":"sess1","model":"claude-sonnet-4","context_pct":42,"event":"statusline","ts":{},"cwd":"/repo"}}"#,
                now()
            ),
        );
        let s = latest_hook_state(&f.kaya_home, "claude-code", None).unwrap();
        assert_eq!(s.model.as_deref(), Some("claude-sonnet-4"));
        assert_eq!(s.context_pct, Some(42));
        assert_eq!(s.event.as_deref(), Some("statusline"));
        assert_eq!(s.cwd.as_deref(), Some("/repo"));
    }

    #[test]
    fn stale_state_filtered() {
        let f = fixture();
        write_state(
            &f,
            "claude-code-old.json",
            &format!(
                r#"{{"agent_id":"claude-code","session_id":"fixture","ts":{}}}"#,
                now() - FRESH_WINDOW_SECS - 60
            ),
        );
        assert!(latest_hook_state(&f.kaya_home, "claude-code", None).is_none());
    }

    #[test]
    fn agent_filter_and_filename_prefix_fallback() {
        let f = fixture();
        // 其它 agent 的状态不参与
        write_state(
            &f,
            "kimi-code-s1.json",
            &format!(r#"{{"agent_id":"kimi-code","ts":{}}}"#, now()),
        );
        assert!(latest_hook_state(&f.kaya_home, "claude-code", None).is_none());
        // agent_id 字段缺失时回落文件名前缀
        write_state(
            &f,
            "claude-code-s2.json",
            &format!(r#"{{"session_id":"s2","ts":{}}}"#, now()),
        );
        assert!(latest_hook_state(&f.kaya_home, "claude-code", None).is_some());
    }

    #[test]
    fn bad_files_tolerated() {
        let f = fixture();
        write_state(&f, "claude-code-bad.json", "not json at all");
        write_state(
            &f,
            "claude-code-no-ts.json",
            r#"{"agent_id":"claude-code"}"#,
        );
        write_state(&f, "claude-code-arr.json", "[1,2,3]");
        write_state(&f, "notes.txt", "not a state file");
        assert!(latest_hook_state(&f.kaya_home, "claude-code", None).is_none());
        // 混一条好的 → 返回好的
        write_state(
            &f,
            "claude-code-good.json",
            &format!(
                r#"{{"agent_id":"claude-code","session_id":"fixture","ts":{}}}"#,
                now()
            ),
        );
        assert!(latest_hook_state(&f.kaya_home, "claude-code", None).is_some());
    }

    #[test]
    fn cwd_exact_match_preferred() {
        let f = fixture();
        // 较新但 cwd 不同
        write_state(
            &f,
            "claude-code-new.json",
            &format!(
                r#"{{"agent_id":"claude-code","session_id":"fixture","ts":{},"cwd":"/other","model":"new"}}"#,
                now()
            ),
        );
        // 较旧但 cwd 精确匹配
        write_state(
            &f,
            "claude-code-match.json",
            &format!(
                r#"{{"agent_id":"claude-code","session_id":"fixture","ts":{},"cwd":"/repo","model":"match"}}"#,
                now() - 60
            ),
        );
        let s = latest_hook_state(&f.kaya_home, "claude-code", Some("/repo")).unwrap();
        assert_eq!(s.model.as_deref(), Some("match"), "cwd 精确匹配优先");
        // 匹配不到回落最新一条
        let s = latest_hook_state(&f.kaya_home, "claude-code", Some("/nonexistent")).unwrap();
        assert_eq!(s.model.as_deref(), Some("new"), "cwd 匹配不到回落最新");
    }

    #[test]
    fn wire_format_roundtrip() {
        // AgentHookState 的 serde 形态(供 Tauri wire 消费)
        let s = AgentHookState {
            model: Some("m".into()),
            context_pct: Some(7),
            event: Some("stop".into()),
            ts: 123,
            cwd: None,
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["context_pct"], 7);
        assert!(v.get("ts").is_some());
    }
}
