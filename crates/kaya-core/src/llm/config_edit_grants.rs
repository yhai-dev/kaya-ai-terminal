// crates/kaya-core/src/llm/config_edit_grants.rs
//
//! agent_config edit 授权表(P2-F1, 2026-08-17)。内存 only,不出进程、
//! 不落盘,app 重启即清空。授权绑定 (conversation_id, agent_id) +
//! **批准的顶层键集**(round-2 review, 2026-08-17):用户批准的是卡片上
//! 列出的键,不是「这个 agent 的任意 patch」——批准 ["model"] 后模型
//! 再交 ["env"] / ["permissions"] 必须重新出卡询问。多次批准的键集做
//! 并集(用户先后批准 model 与 env 后,两者都可改)。新聊天会话 =
//! 新 conversation_id = 必须重新询问;不绑 pid(配置写入是一次性文件
//! 操作,与进程无关)。
//!
//! 与 control_grants.rs(tab 级 terminal_write 授权)同一姿态:fail
//! closed——查不到条目一律视为未授权。差异:这里多一个 pending 去重表
//! (terminal_write 的去重表在 TerminalWriterStore,因为它本来就有
//! per-tab 状态;agent_config 没有现成的 per-key store,自带一份)。

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 授权请求待决 TTL:拒绝无回调路径的兜底解除(显式拒绝时 src-tauri 的
/// respond command 会主动 clear;卡片过期/前端异常靠 TTL 自愈)。
/// 与 writer_store::PENDING_GRANT_REQUEST_TTL 同值同意图。
pub const PENDING_EDIT_REQUEST_TTL: Duration = Duration::from_secs(120);

/// granted 表容量上限(2026-09-19):授权表内存 only、此前只增不减 —
/// 进程长跑时每个 (conversation_id, agent_id) 组合一条,永不回收。
/// 超出上限按插入序 FIFO 淘汰最旧条目。淘汰的后果只是「该组合的下一次
/// edit 重新出卡询问」(fail closed),不会误放行,符合本模块一贯的
/// 保守姿态。
const MAX_GRANTED_ENTRIES: usize = 512;

/// (conversation_id, agent_id) 键。
type Key = (String, String);

#[derive(Default)]
pub struct ConfigEditGrants {
    /// 已授权键 → 用户批准过的顶层键集(多次 grant 取并集)。
    granted: HashMap<Key, BTreeSet<String>>,
    /// granted 键的插入序队列(同键重复 grant 不重复入队),供
    /// MAX_GRANTED_ENTRIES 上限的 FIFO 淘汰取最旧条目;与 granted
    /// 的键集合保持一致(淘汰时两侧同步摘除)。
    granted_order: VecDeque<Key>,
    /// 待决授权请求键 → 请求时刻(去重 + TTL 自愈)。
    pending: HashMap<Key, Instant>,
}

pub type ConfigEditGrantStore = Arc<Mutex<ConfigEditGrants>>;

pub fn new_config_edit_grant_store() -> ConfigEditGrantStore {
    Arc::new(Mutex::new(ConfigEditGrants::default()))
}

/// 用户批准一组顶层键:并入该 (conversation, agent) 的已批准键集。
/// 键集合法性(非空 / 禁 hooks / 数量上限)由调用方(respond command)
/// 校验;即便混入 hooks 也无害——工具层与 apply_patch 对 hooks 的拒绝
/// 在授权闸之前/之后各有一道,授权集合放行的只是「键名白名单」。
pub fn grant(
    store: &ConfigEditGrantStore,
    conversation_id: &str,
    agent_id: &str,
    keys: impl IntoIterator<Item = String>,
) {
    if let Ok(mut g) = store.lock() {
        let key = (conversation_id.to_string(), agent_id.to_string());
        // 同键重复 grant(键集并集)不重复入队,不占新名额。
        if !g.granted.contains_key(&key) {
            g.granted_order.push_back(key.clone());
        }
        g.granted.entry(key).or_default().extend(keys);
        // 容量上限:超出时按插入序淘汰最旧(见 MAX_GRANTED_ENTRIES)。
        while g.granted_order.len() > MAX_GRANTED_ENTRIES {
            if let Some(old) = g.granted_order.pop_front() {
                g.granted.remove(&old);
            }
        }
    }
}

/// 该 (conversation, agent) 是否存在任何授权记录。
pub fn is_granted(store: &ConfigEditGrantStore, conversation_id: &str, agent_id: &str) -> bool {
    store
        .lock()
        .map(|g| {
            g.granted
                .contains_key(&(conversation_id.to_string(), agent_id.to_string()))
        })
        .unwrap_or(false)
}

/// 该 conversation 是否存在任意已批准配置编辑授权（用于隔离 host_turn 工具暴露预判）。
pub fn has_any_grant_for_conversation(store: &ConfigEditGrantStore, conversation_id: &str) -> bool {
    store
        .lock()
        .map(|g| g.granted.keys().any(|(c, _)| c == conversation_id))
        .unwrap_or(false)
}

/// 授权有效 ⟺ 同 conversation 同 agent,且 patch 的顶层键全部落在已
/// 批准集合内(空 keys 视为被任何已批准集合覆盖——空调用方在工具层
/// 已被拒,这里只是语义闭环)。fail closed:锁失败也视为未授权。
pub fn covers(
    store: &ConfigEditGrantStore,
    conversation_id: &str,
    agent_id: &str,
    keys: &[String],
) -> bool {
    store
        .lock()
        .map(|g| {
            g.granted
                .get(&(conversation_id.to_string(), agent_id.to_string()))
                .is_some_and(|approved| keys.iter().all(|k| approved.contains(k)))
        })
        .unwrap_or(false)
}

/// 授权请求去重:同 (conversation_id, agent_id) 已有 TTL 内未落定的请求
/// → false(调用方不再重复发事件/记日志);否则记录此刻并返回 true。
/// 锁失败返回 true:宁可多发一次事件,不静默吞掉用户该看到的请求
/// (同 writer_store::mark_grant_request_pending 的取舍)。
pub fn mark_edit_request_pending(
    store: &ConfigEditGrantStore,
    conversation_id: &str,
    agent_id: &str,
) -> bool {
    mark_edit_request_pending_at(store, conversation_id, agent_id, Instant::now())
}

/// 与 mark_edit_request_pending 同语义,now 由调用方注入——测试用
/// 未来时刻模拟 TTL 过期:Windows 上 Instant 以开机为原点,冷启动
/// 机器(uptime < TTL)做 Instant::now() - TTL 会下溢 panic
/// (2026-09-28 无影云电脑 CI 实测),测试不能靠「构造过去」。
fn mark_edit_request_pending_at(
    store: &ConfigEditGrantStore,
    conversation_id: &str,
    agent_id: &str,
    now: Instant,
) -> bool {
    let Ok(mut g) = store.lock() else { return true };
    let key = (conversation_id.to_string(), agent_id.to_string());
    match g.pending.get(&key) {
        Some(t) if now.saturating_duration_since(*t) < PENDING_EDIT_REQUEST_TTL => false,
        _ => {
            g.pending.insert(key, now);
            true
        }
    }
}

/// 授权落定(allow 或 deny)后清掉待决标记:拒绝后模型的下一次尝试
/// 应立即重新发请求事件,而不是被 120s TTL 静默吞掉。
pub fn clear_edit_request_pending(
    store: &ConfigEditGrantStore,
    conversation_id: &str,
    agent_id: &str,
) {
    if let Ok(mut g) = store.lock() {
        g.pending
            .remove(&(conversation_id.to_string(), agent_id.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys<const N: usize>(xs: [&str; N]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn grant_lifecycle_scoped_to_conversation_and_agent() {
        let store = new_config_edit_grant_store();
        assert!(!is_granted(&store, "conv-1", "claude-code"));
        grant(&store, "conv-1", "claude-code", keys(["model"]));
        assert!(is_granted(&store, "conv-1", "claude-code"));
        // 新会话 = 新 conversation_id = 必须重新询问
        assert!(!is_granted(&store, "conv-2", "claude-code"));
        // 同会话不同 agent 同样未授权
        assert!(!is_granted(&store, "conv-1", "kimi-code"));
    }

    #[test]
    fn covers_binds_grant_to_approved_key_set() {
        let store = new_config_edit_grant_store();
        grant(&store, "conv-1", "claude-code", keys(["model"]));
        // 批准的键与子集:放行
        assert!(covers(&store, "conv-1", "claude-code", &keys(["model"])));
        // 未批准的键:重新询问(批准 ["model"] 不等于批准任意 patch)
        assert!(!covers(&store, "conv-1", "claude-code", &keys(["env"])));
        assert!(!covers(
            &store,
            "conv-1",
            "claude-code",
            &keys(["model", "permissions"])
        ));
        // 从未授权的 (conversation, agent):fail closed
        assert!(!covers(&store, "conv-2", "claude-code", &keys(["model"])));
        // 多次批准取并集:用户先后批准 model 与 env 后,两者及其组合都可改
        grant(&store, "conv-1", "claude-code", keys(["env"]));
        assert!(covers(&store, "conv-1", "claude-code", &keys(["env"])));
        assert!(covers(
            &store,
            "conv-1",
            "claude-code",
            &keys(["model", "env"])
        ));
        assert!(!covers(
            &store,
            "conv-1",
            "claude-code",
            &keys(["model", "env", "permissions"])
        ));
    }

    #[test]
    fn pending_dedup_clear_and_ttl() {
        let store = new_config_edit_grant_store();
        assert!(mark_edit_request_pending(&store, "conv-1", "claude-code"));
        assert!(
            !mark_edit_request_pending(&store, "conv-1", "claude-code"),
            "待决期间抑制重复"
        );
        assert!(
            mark_edit_request_pending(&store, "conv-1", "kimi-code"),
            "不同 agent 互不影响"
        );
        assert!(
            mark_edit_request_pending(&store, "conv-2", "claude-code"),
            "不同会话互不影响"
        );
        clear_edit_request_pending(&store, "conv-1", "claude-code");
        assert!(
            mark_edit_request_pending(&store, "conv-1", "claude-code"),
            "落定清理后可重新请求"
        );
        // TTL 兜底:(conv-1, kimi-code) 在 121 秒后重新放行——注入
        // 未来时刻而不是构造过去时刻(Windows 冷启动下溢,同上)。
        clear_edit_request_pending(&store, "conv-1", "kimi-code");
        let t0 = Instant::now();
        assert!(mark_edit_request_pending_at(
            &store,
            "conv-1",
            "kimi-code",
            t0
        ));
        assert!(
            mark_edit_request_pending_at(
                &store,
                "conv-1",
                "kimi-code",
                t0 + PENDING_EDIT_REQUEST_TTL + Duration::from_secs(1)
            ),
            "超 TTL 的旧请求不再抑制"
        );
    }

    /// granted 表容量上限(512)+ FIFO 淘汰(2026-09-19):超出后最旧的
    /// 授权被淘汰(is_granted 回落 false = 下次重新出卡,fail closed),
    /// 最近 512 条保留;同键重复 grant 不占新名额、键集并集语义不变。
    #[test]
    fn granted_table_caps_at_max_entries_with_fifo_eviction() {
        let store = new_config_edit_grant_store();
        let total = MAX_GRANTED_ENTRIES + 10;
        for i in 0..total {
            grant(&store, &format!("conv-{i}"), "claude-code", keys(["model"]));
        }
        assert!(
            !is_granted(&store, "conv-0", "claude-code"),
            "最旧的授权应被 FIFO 淘汰"
        );
        assert!(!is_granted(&store, "conv-9", "claude-code"));
        assert!(
            is_granted(&store, "conv-10", "claude-code"),
            "淘汰窗口内的授权保留"
        );
        assert!(is_granted(
            &store,
            &format!("conv-{}", total - 1),
            "claude-code"
        ));
        {
            let g = store.lock().unwrap();
            assert_eq!(g.granted.len(), MAX_GRANTED_ENTRIES);
            assert_eq!(g.granted_order.len(), MAX_GRANTED_ENTRIES);
        }
        // 同键重复 grant:不占新名额(不触发额外淘汰),键集并集语义不变。
        grant(&store, "conv-10", "claude-code", keys(["env"]));
        {
            let g = store.lock().unwrap();
            assert_eq!(
                g.granted.len(),
                MAX_GRANTED_ENTRIES,
                "重复 grant 不应增长表或触发淘汰"
            );
        }
        assert!(covers(&store, "conv-10", "claude-code", &keys(["model"])));
        assert!(covers(&store, "conv-10", "claude-code", &keys(["env"])));
        assert!(covers(
            &store,
            "conv-10",
            "claude-code",
            &keys(["model", "env"])
        ));
    }
}
