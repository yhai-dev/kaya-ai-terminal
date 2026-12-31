// crates/kaya-core/src/llm/control_grants.rs
//
//! tab 级 AI 控制授权表(P1, 2026-08-16)。内存 only,不出进程、不落盘,
//! app 重启即清空。授权绑定 (tab_id, agent_id, pid):agent 进程退出
//! 重开(pid 变化)即自然失效;tab 关闭时 src-tauri 显式清理。
//!
//! 跨机写入授权按单次 `grant_id` 由目标执行端独立审批与消费,本表只保留
//! 本机裸 `tab_id` + 真实 pid 授权。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, serde::Serialize)]
pub struct ControlGrant {
    pub agent_id: String,
    pub pid: i32,
    pub granted_at: i64,
}

pub type ControlGrantStore = Arc<Mutex<HashMap<String, ControlGrant>>>;

pub fn new_control_grant_store() -> ControlGrantStore {
    Arc::new(Mutex::new(HashMap::new()))
}

pub fn grant(store: &ControlGrantStore, tab_id: &str, agent_id: String, pid: i32) {
    #[cfg(feature = "isolated-test")]
    crate::g2_safety_audit::record_non_pty_effect(
        crate::g2_safety_audit::NonPtyEffectKind::ControlGrant,
    );
    if let Ok(mut g) = store.lock() {
        g.insert(
            tab_id.to_string(),
            ControlGrant {
                agent_id,
                pid,
                granted_at: chrono::Utc::now().timestamp(),
            },
        );
    }
}

#[cfg(feature = "isolated-test")]
pub fn active_count(store: &ControlGrantStore) -> usize {
    store.lock().map(|g| g.len()).unwrap_or(usize::MAX)
}

pub fn revoke(store: &ControlGrantStore, tab_id: &str) {
    if let Ok(mut g) = store.lock() {
        g.remove(tab_id);
    }
}

/// 授权有效 ⟺ 同 tab 同 agent 同 pid。进程重开(pid 变)即失效。
pub fn is_granted(store: &ControlGrantStore, tab_id: &str, agent_id: &str, pid: i32) -> bool {
    store
        .lock()
        .map(|g| {
            g.get(tab_id)
                .is_some_and(|x| x.agent_id == agent_id && x.pid == pid)
        })
        .unwrap_or(false)
}

/// 实际写入前的末端快检；授权表正在变更时本次拒绝。
pub fn is_granted_nowait(
    store: &ControlGrantStore,
    tab_id: &str,
    agent_id: &str,
    pid: i32,
) -> bool {
    store.try_lock().is_ok_and(|grants| {
        grants
            .get(tab_id)
            .is_some_and(|grant| grant.agent_id == agent_id && grant.pid == pid)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_revoke_lifecycle() {
        let store = new_control_grant_store();
        assert!(!is_granted(&store, "tab-1", "claude-code", 8152));
        grant(&store, "tab-1", "claude-code".to_string(), 8152);
        assert!(is_granted(&store, "tab-1", "claude-code", 8152));
        // pid 变了(agent 重启)= 授权失效
        assert!(!is_granted(&store, "tab-1", "claude-code", 9000));
        // agent 变了同样失效
        assert!(!is_granted(&store, "tab-1", "kimi-code", 8152));
        revoke(&store, "tab-1");
        assert!(!is_granted(&store, "tab-1", "claude-code", 8152));
    }
}
