//! 通用 Agent 配置优化 —— 运行时状态(2026-10-21 spec §6.1)。
//!
//! 两张表,都在内存里:
//!
//! - **待决提案**:LLM 提案经 Rust 校验器过滤后暂存,等用户在建议卡上
//!   勾选。内容哈希绑定 —— 提案内容变了,既有授权即失效。
//! - **一次性授权**:绑定 `proposal_id + 勾选子集的哈希`,apply 时校验
//!   一致即消费(**用后即焚**)。
//!
//! **不复用 `ConfigEditGrantStore`**:那是会话级「键集」粒度(键名集合),
//! 太粗 —— 本方案授权的是「某份提案的某个子集的值级 diff」。
//!
//! **内存态,进程重启即清**:授权不跨会话存活。信任根 = 用户点卡片。

use crate::agents::config_optimize::{ModelMetadata, ValidatedItem};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// 模型元数据解析器(壳层注入)。
///
/// 模型库(`~/.kaya/model-library.json`)在 src-tauri 侧,kaya-core 读不到
/// 它的类型 —— 由壳层注入一个异步解析器,零网络、零外发,只读本机库文件。
/// 解析不出来 → `None`(事实底座缺席;fix 级建议一律被拒)。
pub type ModelMetadataResolver = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<ModelMetadata>> + Send>> + Send + Sync,
>;

/// 待决提案。
#[derive(Debug, Clone)]
pub struct PendingProposal {
    pub proposal_id: String,
    pub conversation_id: String,
    pub agent_id: String,
    pub config_path: String,
    /// 校验后的全部条目(可勾选 / 手动 / 被拒分组齐全;值已双层脱敏)。
    pub items: Vec<ValidatedItem>,
    /// 内容哈希(授权绑定用)。
    pub content_hash: String,
    pub created_at: i64,
}

impl PendingProposal {
    /// 可勾选条目的键路径(用户勾选的子集必须是它的子集)。
    pub fn actionable_keys(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|it| it.group == crate::agents::config_optimize::GROUP_ACTIONABLE)
            .map(|it| it.key_path.clone())
            .collect()
    }
}

/// 一次性 patch 级授权。
#[derive(Debug, Clone)]
pub struct OptimizeGrant {
    pub proposal_id: String,
    /// 提案内容哈希(提案被改动 → 授权失效)。
    pub content_hash: String,
    /// 勾选子集的哈希(用户勾了什么,授权就只放行什么)。
    pub selection_hash: String,
    /// 勾选的键路径。
    pub keys: Vec<String>,
    pub created_at: i64,
}

/// 一条待生效确认(2026-10-21 Phase 2):写完之后要等 agent 重启,
/// 由状态栏解析确认「真的生效了」。
#[derive(Debug, Clone)]
pub struct PendingConfirmation {
    /// 配置键(用户看得懂是哪一条)。
    pub key_path: String,
    /// 状态栏维度(`thinking` / `model` / `permission` / `context`)。
    pub dimension: String,
    /// 期望的状态栏取值(如 `high`)。
    pub expected: String,
}

/// 一份提案的待生效确认集合。
#[derive(Debug, Clone)]
pub struct PendingConfirmations {
    pub proposal_id: String,
    pub conversation_id: String,
    pub agent_id: String,
    pub items: Vec<PendingConfirmation>,
    /// 截止时间戳(ms);超期未确认 = 语义未确认(≠ 写入错误),由用户决策。
    pub deadline: i64,
}

/// 写前备份的形态(2026-10-21):撤销要恢复的是**写之前**的那份内容。
///
/// 关键:哈希必须来自**写前捕获的内容本身**,不能来自「写完之后盘上
/// .bak 的哈希」—— 后者会把「本次优化没写过的 .bak」(比如上一轮留下
/// 的、或写前文件根本不存在时残留的)也认成可撤销的备份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreWriteBackup {
    /// 写前文件存在:内容哈希(撤销时读 .bak,哈希必须一致才恢复)。
    Existing { hash: String },
    /// 写前文件不存在:撤销 = 删掉本次新建的文件。
    Absent,
    /// 写前内容拿不到(读失败 / .bak 复制失败)→ **不可撤销**(fail-closed)。
    Unavailable,
}

/// 落盘回执(2026-10-21):提案在落盘成功后被焚毁(同一份提案不被重复
/// 应用),但「撤销本次优化」还需要知道**恢复哪个文件**与**写前备份是
/// 什么** —— 落在这张表里。
///
/// 回执只带路径与哈希,**不带任何配置值**。
#[derive(Debug, Clone)]
pub struct AppliedReceipt {
    /// 被修改的配置文件绝对路径。
    pub config_path: String,
    /// 写前备份的形态(撤销的权威判据)。
    pub backup: PreWriteBackup,
    /// 本次写入后的文件哈希。撤销前必须仍匹配,防覆盖用户后续编辑;
    /// 无法读回时不允许整文件撤销。
    pub written_hash: Option<String>,
    /// 落盘时间戳(ms)—— 回执表按它淘汰最旧的一条。
    pub created_at: i64,
}

/// 运行时状态。
#[derive(Debug, Default)]
pub struct ConfigOptimizeStore {
    pub proposals: HashMap<String, PendingProposal>,
    pub grants: HashMap<String, OptimizeGrant>,
    /// 待生效确认(proposal_id → 确认集合)。
    pub confirmations: HashMap<String, PendingConfirmations>,
    /// 落盘回执(proposal_id → 回执)—— 撤销路径靠它定位文件。
    pub applied: HashMap<String, AppliedReceipt>,
}

/// 待决提案上限(超出丢最旧的;防内存无界)。
const MAX_PROPOSALS: usize = 16;
/// 未消费授权上限。
const MAX_GRANTS: usize = 16;
/// 待生效确认上限(与提案 / 授权同口径:防内存无界)。
const MAX_CONFIRMATIONS: usize = 16;
/// 落盘回执上限(同口径)。
const MAX_RECEIPTS: usize = 16;

static STORE: Lazy<Mutex<ConfigOptimizeStore>> =
    Lazy::new(|| Mutex::new(ConfigOptimizeStore::default()));

/// 全局状态(进程内单例;内存态,重启即清)。
pub fn store() -> &'static Mutex<ConfigOptimizeStore> {
    &STORE
}

/// 新提案 id(随机,不可从内容推导 —— 内容哈希另行绑定)。
pub fn new_proposal_id() -> String {
    let uuid = uuid::Uuid::new_v4();
    format!("p_{}", &uuid.simple().to_string()[..16])
}

/// 提案内容哈希:覆盖全部条目的键路径、分组与建议值。
///
/// 建议值参与哈希 —— 内容被改动后既有授权立即失效(apply 时复核)。
pub fn content_hash(items: &[ValidatedItem]) -> String {
    let mut hasher = Sha256::new();
    for it in items {
        hasher.update(it.key_path.as_bytes());
        hasher.update([0u8]);
        hasher.update(it.group.as_bytes());
        hasher.update([0u8]);
        hasher.update(
            serde_json::to_string(&it.proposed)
                .unwrap_or_default()
                .as_bytes(),
        );
        hasher.update([0u8]);
    }
    hex(&hasher.finalize())
}

/// 勾选子集哈希(绑定「用户勾了哪些键」)。
pub fn selection_hash(content_hash: &str, keys: &[String]) -> String {
    let mut sorted: Vec<&str> = keys.iter().map(|s| s.as_str()).collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut hasher = Sha256::new();
    hasher.update(content_hash.as_bytes());
    hasher.update([0u8]);
    for k in sorted {
        hasher.update(k.as_bytes());
        hasher.update([0u8]);
    }
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 存一份待决提案(超出上限丢最旧的)。
pub fn put_proposal(proposal: PendingProposal) {
    let mut s = store().lock();
    if s.proposals.len() >= MAX_PROPOSALS {
        // 丢最早创建的(HashMap 无序 → 按 created_at 找最小)。
        if let Some(oldest) = s
            .proposals
            .iter()
            .min_by_key(|(_, p)| p.created_at)
            .map(|(id, _)| id.clone())
        {
            s.proposals.remove(&oldest);
        }
    }
    s.proposals.insert(proposal.proposal_id.clone(), proposal);
}

/// 取待决提案(不消费)。
pub fn get_proposal(proposal_id: &str) -> Option<PendingProposal> {
    store().lock().proposals.get(proposal_id).cloned()
}

/// 消费待决提案(用后即焚:同一份提案只能被 apply 一次)。
pub fn take_proposal(proposal_id: &str) -> Option<PendingProposal> {
    store().lock().proposals.remove(proposal_id)
}

/// 存一次性授权。
pub fn put_grant(grant: OptimizeGrant) {
    let mut s = store().lock();
    if s.grants.len() >= MAX_GRANTS {
        if let Some(oldest) = s
            .grants
            .iter()
            .min_by_key(|(_, g)| g.created_at)
            .map(|(id, _)| id.clone())
        {
            s.grants.remove(&oldest);
        }
    }
    s.grants.insert(grant.proposal_id.clone(), grant);
}

/// 消费一次性授权(用后即焚)。
pub fn take_grant(proposal_id: &str) -> Option<OptimizeGrant> {
    store().lock().grants.remove(proposal_id)
}

/// 授权是否与「提案内容 + 勾选子集」一致。
pub fn grant_matches(grant: &OptimizeGrant, content_hash: &str, keys: &[String]) -> bool {
    grant.content_hash == content_hash
        && grant.selection_hash == selection_hash(content_hash, keys)
        && grant.keys.iter().all(|k| keys.contains(k))
}

/// 登记待生效确认(过期项当场清掉;超上限丢最旧的)。
pub fn put_confirmations(confirmations: PendingConfirmations) {
    let mut s = store().lock();
    let now = now_millis();
    s.confirmations.retain(|_, c| c.deadline > now);
    if s.confirmations.len() >= MAX_CONFIRMATIONS {
        if let Some(oldest) = s
            .confirmations
            .iter()
            .min_by_key(|(_, c)| c.deadline)
            .map(|(id, _)| id.clone())
        {
            s.confirmations.remove(&oldest);
        }
    }
    s.confirmations
        .insert(confirmations.proposal_id.clone(), confirmations);
}

/// 存落盘回执(撤销路径靠它定位文件;超上限丢最旧的一条)。
pub fn put_applied_receipt(proposal_id: &str, receipt: AppliedReceipt) {
    let mut s = store().lock();
    if s.applied.len() >= MAX_RECEIPTS {
        if let Some(oldest) = s
            .applied
            .iter()
            .min_by_key(|(_, r)| r.created_at)
            .map(|(id, _)| id.clone())
        {
            s.applied.remove(&oldest);
        }
    }
    s.applied.insert(proposal_id.to_string(), receipt);
}

/// 取落盘回执。
pub fn get_applied_receipt(proposal_id: &str) -> Option<AppliedReceipt> {
    store().lock().applied.get(proposal_id).cloned()
}

/// 内容哈希(字节级;配置是 UTF-8 文本,但按字节算才与 .bak 复制一致)。
pub fn content_hash_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 取待生效确认(不消费)。
pub fn get_confirmations(proposal_id: &str) -> Option<PendingConfirmations> {
    store().lock().confirmations.get(proposal_id).cloned()
}

/// 状态栏解析命中待生效确认 → 返回已确认的 (proposal_id, 维度列表)。
///
/// 语义:**解析到的状态栏取值等于期望值**才算「生效」。不等不算失败 ——
/// 用户还没重启 agent,或 agent 用的不是这个模型。超时未确认由前端按
/// deadline 翻「未确认」(不自动回滚 —— 语义未确认 ≠ 写入错误)。
///
/// 无命中 → 空 Vec。
pub fn match_status(
    agent_id: &str,
    status: &crate::pty::interaction_watch::AgentUiStatus,
) -> Vec<(String, String, Vec<String>)> {
    let now = now_millis();
    let mut s = store().lock();
    // 过期清理:超期未确认 = 语义未确认(≠ 写入错误),登记摘掉。
    s.confirmations.retain(|_, c| c.deadline > now);
    let mut hits: Vec<(String, String, Vec<String>)> = Vec::new();
    for (proposal_id, c) in s.confirmations.iter_mut() {
        if c.agent_id != agent_id {
            continue;
        }
        let mut confirmed: Vec<String> = Vec::new();
        c.items.retain(|item| {
            let actual = dimension_value(&item.dimension, status);
            let matched = actual
                .map(|v| v.eq_ignore_ascii_case(&item.expected))
                .unwrap_or(false);
            if matched {
                confirmed.push(item.dimension.clone());
            }
            !matched
        });
        if !confirmed.is_empty() {
            hits.push((proposal_id.clone(), c.conversation_id.clone(), confirmed));
        }
    }
    // 全部维度都确认完的登记摘掉。
    s.confirmations.retain(|_, c| !c.items.is_empty());
    hits
}

/// 状态栏维度 → 解析值。
///
/// **已实现的维度只有三个**(`thinking` / `model` / `permission`,2026-10-22
/// 台账收口):`catalog_builtin.toml` 的 `status_dimensions` 若配了别的值
/// (典型误配 `context` —— 那是随对话自己上涨的百分比,不是配置键的投影),
/// 这里恒返回 None,即该维度永不确认(卡片停「待生效」,不会误报成功)。
fn dimension_value<'a>(
    dimension: &str,
    status: &'a crate::pty::interaction_watch::AgentUiStatus,
) -> Option<&'a str> {
    match dimension {
        "thinking" => status.thinking.as_deref(),
        "model" => status.model.as_deref(),
        "permission" => status.permission.as_deref(),
        _ => None,
    }
}

fn now_millis() -> i64 {
    chrono::Local::now().timestamp_millis()
}

/// 测试重置。
pub fn reset_for_tests() {
    let mut s = store().lock();
    s.proposals.clear();
    s.grants.clear();
    s.confirmations.clear();
    s.applied.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::config_optimize::{GROUP_ACTIONABLE, GROUP_REJECTED};

    /// 全局 store 是进程级单例 —— 碰它的用例必须串行(否则并行跑时
    /// 一个用例的 reset 会清掉另一个用例刚放进去的数据)。
    static STORE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_store() -> std::sync::MutexGuard<'static, ()> {
        STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn item(key: &str, group: &str, proposed: serde_json::Value) -> ValidatedItem {
        ValidatedItem {
            key_path: key.to_string(),
            current: None,
            proposed,
            grade: "doc".to_string(),
            reason: String::new(),
            source_kind: "doc".to_string(),
            source_ref: "docs/agents/kimi-code/config-files.md".to_string(),
            group: group.to_string(),
            reject_reason: None,
        }
    }

    #[test]
    fn grant_is_bound_to_content_and_selection() {
        let items = vec![item("a", GROUP_ACTIONABLE, serde_json::json!(1))];
        let h = content_hash(&items);
        let keys = vec!["a".to_string()];
        let grant = OptimizeGrant {
            proposal_id: "p1".into(),
            content_hash: h.clone(),
            selection_hash: selection_hash(&h, &keys),
            keys: keys.clone(),
            created_at: 0,
        };
        assert!(grant_matches(&grant, &h, &keys));
        // 内容变了 → 授权失效
        assert!(!grant_matches(&grant, "other", &keys));
        // 勾选子集变了 → 授权失效
        assert!(!grant_matches(&grant, &h, &["b".to_string()]));
    }

    #[test]
    fn content_hash_changes_with_proposed_value() {
        let a = content_hash(&[item("k", GROUP_ACTIONABLE, serde_json::json!(1))]);
        let b = content_hash(&[item("k", GROUP_ACTIONABLE, serde_json::json!(2))]);
        assert_ne!(a, b);
    }

    #[test]
    fn grant_is_burn_after_use() {
        let _guard = lock_store();
        reset_for_tests();
        put_grant(OptimizeGrant {
            proposal_id: "p1".into(),
            content_hash: "h".into(),
            selection_hash: "s".into(),
            keys: vec!["a".into()],
            created_at: 0,
        });
        assert!(take_grant("p1").is_some());
        assert!(take_grant("p1").is_none());
    }

    #[test]
    fn proposal_is_burn_after_use() {
        let _guard = lock_store();
        reset_for_tests();
        put_proposal(PendingProposal {
            proposal_id: "p1".into(),
            conversation_id: "c".into(),
            agent_id: "kimi-code".into(),
            config_path: "/tmp/config.toml".into(),
            items: vec![item("a", GROUP_REJECTED, serde_json::json!(1))],
            content_hash: "h".into(),
            created_at: 0,
        });
        assert!(get_proposal("p1").is_some());
        assert!(take_proposal("p1").is_some());
        assert!(take_proposal("p1").is_none());
    }

    #[test]
    fn status_match_confirms_pending_dimension() {
        let _guard = lock_store();
        reset_for_tests();
        put_confirmations(PendingConfirmations {
            proposal_id: "p1".into(),
            conversation_id: "c1".into(),
            agent_id: "kimi-code".into(),
            items: vec![PendingConfirmation {
                key_path: "thinking.effort".into(),
                dimension: "thinking".into(),
                expected: "high".into(),
            }],
            deadline: now_millis() + 60_000,
        });
        let status = crate::pty::interaction_watch::AgentUiStatus {
            thinking: Some("high".into()),
            ..Default::default()
        };
        let hits = match_status("kimi-code", &status);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "p1");
        assert_eq!(hits[0].1, "c1");
        assert_eq!(hits[0].2, vec!["thinking".to_string()]);
        // 确认完 → 登记摘掉(不重复确认)
        let again = match_status("kimi-code", &status);
        assert!(again.is_empty());
    }

    #[test]
    fn status_match_ignores_other_agents_and_values() {
        let _guard = lock_store();
        reset_for_tests();
        put_confirmations(PendingConfirmations {
            proposal_id: "p1".into(),
            conversation_id: "c1".into(),
            agent_id: "kimi-code".into(),
            items: vec![PendingConfirmation {
                key_path: "thinking.effort".into(),
                dimension: "thinking".into(),
                expected: "high".into(),
            }],
            deadline: now_millis() + 60_000,
        });
        // 别的 agent 的状态不确认
        let status = crate::pty::interaction_watch::AgentUiStatus {
            thinking: Some("high".into()),
            ..Default::default()
        };
        assert!(match_status("codex", &status).is_empty());
        // 值不等不确认
        let other = crate::pty::interaction_watch::AgentUiStatus {
            thinking: Some("low".into()),
            ..Default::default()
        };
        assert!(match_status("kimi-code", &other).is_empty());
        // 状态栏没有该维度不确认
        let empty = crate::pty::interaction_watch::AgentUiStatus::default();
        assert!(match_status("kimi-code", &empty).is_empty());
    }

    #[test]
    fn expired_confirmations_are_dropped() {
        let _guard = lock_store();
        reset_for_tests();
        put_confirmations(PendingConfirmations {
            proposal_id: "p1".into(),
            conversation_id: "c1".into(),
            agent_id: "kimi-code".into(),
            items: vec![PendingConfirmation {
                key_path: "thinking.effort".into(),
                dimension: "thinking".into(),
                expected: "high".into(),
            }],
            deadline: now_millis() - 1,
        });
        let status = crate::pty::interaction_watch::AgentUiStatus {
            thinking: Some("high".into()),
            ..Default::default()
        };
        // 超期 = 语义未确认(≠ 写入错误)→ 不确认
        assert!(match_status("kimi-code", &status).is_empty());
        assert!(get_confirmations("p1").is_none());
    }

    #[test]
    fn catalog_declares_status_dimensions_for_kimi_thinking() {
        let catalog = crate::agents::catalog::load_catalog();
        let kimi = catalog.agents.iter().find(|e| e.id == "kimi-code").unwrap();
        assert_eq!(
            kimi.status_dimension_for("thinking.effort"),
            Some("thinking")
        );
        // 不在映射表里的键没有语义后验
        assert_eq!(
            kimi.status_dimension_for("loop_control.reserved_context_size"),
            None
        );
    }

    #[test]
    fn proposal_ids_are_unique() {
        let a = new_proposal_id();
        let b = new_proposal_id();
        assert_ne!(a, b);
        assert!(a.starts_with("p_"));
    }
}
