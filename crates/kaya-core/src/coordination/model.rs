use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::hash::{Hash, Hasher};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AgentInstanceKey {
    pub device_id: String,
    pub pane_id: String,
    pub agent_id: String,
    pub generation: String,
    pub native_session_id: Option<String>,
}

impl AgentInstanceKey {
    pub fn source_partition(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.device_id, self.pane_id, self.agent_id, self.generation
        )
    }

    pub fn has_required_identity(&self) -> bool {
        [&self.device_id, &self.pane_id, &self.agent_id]
            .iter()
            .all(|value| !value.trim().is_empty())
            && valid_instance_generation(&self.generation)
    }
}

/// 原生实例代号是 OS 身份元数据，不交给自由文本的电话/卡号猜测。
/// 只在 generation 字段接受规范 `<pid>:<started_at>`；始终保留原字符串逐字比较。
/// 无冒号的旧代号仍须通过原 Strict 校验，不把此豁免推广给普通 ID 或摘要。
pub fn valid_instance_generation(value: &str) -> bool {
    if value.eq_ignore_ascii_case("unknown") {
        return false;
    }
    if let Some((pid, started_at)) = value.split_once(':') {
        let canonical_decimal = |part: &str| {
            !part.is_empty()
                && !part.starts_with('0')
                && part.bytes().all(|byte| byte.is_ascii_digit())
        };
        canonical_decimal(pid)
            && canonical_decimal(started_at)
            && pid.parse::<u32>().is_ok_and(|pid| pid > 0)
            && started_at
                .parse::<u64>()
                .is_ok_and(|started_at| started_at > 0)
    } else {
        clean_metadata(value, 128).as_deref() == Some(value)
    }
}

// native_session_id 是后可补充的观察事实，不得改变同一进程的实例身份。
impl PartialEq for AgentInstanceKey {
    fn eq(&self, other: &Self) -> bool {
        self.device_id == other.device_id
            && self.pane_id == other.pane_id
            && self.agent_id == other.agent_id
            && self.generation == other.generation
    }
}

impl Eq for AgentInstanceKey {}

impl Hash for AgentInstanceKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.device_id.hash(state);
        self.pane_id.hash(state);
        self.agent_id.hash(state);
        self.generation.hash(state);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactConfidence {
    Verified,
    Observed,
    Declared,
    Inferred,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fact<T> {
    pub value: T,
    pub source: String,
    pub observed_at: DateTime<Utc>,
    pub generation: Option<String>,
    pub confidence: FactConfidence,
    pub stale_after: Option<DateTime<Utc>>,
}

impl<T> Fact<T> {
    pub fn is_stale(&self, now: DateTime<Utc>) -> bool {
        self.stale_after.is_some_and(|deadline| deadline <= now)
    }
}

impl<T: Clone + PartialEq> Fact<T> {
    /// 值未变化的 verified 事实复用原行（保留 `observed_at` / `stale_after` /
    /// `generation`）；只有值真的变化才用 `observed_at` 建新事实。
    ///
    /// 核验通道与 finalize 兜底共用这条规则：重复发射同一核验值不得刷新
    /// 观察时间，否则 verified 看似「每分钟刚核验过」。
    pub fn verified_or_new(
        existing: Option<&Fact<T>>,
        value: T,
        observed_at: DateTime<Utc>,
        generation: Option<String>,
    ) -> Self {
        if let Some(existing) = existing {
            if existing.source == "verified_runtime" && existing.value == value {
                return existing.clone();
            }
        }
        Self {
            value,
            source: "verified_runtime".into(),
            observed_at,
            generation,
            confidence: FactConfidence::Verified,
            stale_after: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InstanceFactSet {
    pub expected_model: Option<Fact<String>>,
    pub actual_model: Option<Fact<String>>,
    pub actual_thinking: Option<Fact<String>>,
    pub actual_permission: Option<Fact<String>>,
    /// 直接屏幕解析得到的 context 百分比(2026-11-23,阶段 3)。
    ///
    /// 只在 `finalize_ui_status` 的**直接屏幕解析**分支写入；模型库 /
    /// hook / merged 兜底值不得填入 —— 否则无法区分「屏幕真的显示了
    /// context」与「别处补出来的值」。统一投影只认这一对事实。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_context_pct: Option<Fact<u32>>,
    /// 直接屏幕解析得到的 context 明细串，来源/时间与 `actual_context_pct` 同批。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_context_detail: Option<Fact<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    Alive,
    Exited,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Busy,
    Idle,
    Waiting,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskHealth {
    Progressing,
    Blocked,
    NeedsReview,
    Completed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    Repository,
    Package,
    Directory,
    Worktree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectEnrollment {
    MetadataOnly,
    Enrolled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub project_id: String,
    pub device_id: String,
    pub canonical_root: String,
    pub kind: ProjectKind,
    pub parent_id: Option<String>,
    pub aliases: Vec<String>,
    pub enrollment: ProjectEnrollment,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchedulingAuthority {
    Legacy,
    Migrating,
    Coordination,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulingAuthoritySnapshot {
    pub authority: SchedulingAuthority,
    pub writer_epoch: u64,
    pub tombstone: bool,
}
impl SchedulingAuthoritySnapshot {
    pub const fn phase1_legacy() -> Self {
        Self {
            authority: SchedulingAuthority::Legacy,
            writer_epoch: 0,
            tombstone: false,
        }
    }
}

/// 工作实体的标量白名单:拒绝控制字符,Strict scrub 后必须与原值一致。
/// 调用方写入前先用它清洗,存储层再用同一函数复核(不接受“看起来已清洗”)。
pub fn clean_metadata(value: &str, max_bytes: usize) -> Option<String> {
    if value.chars().any(char::is_control) {
        return None;
    }
    let text = crate::llm::scrub::scrub_text(value, crate::llm::scrub::ScrubLevel::Strict).text;
    let text = text.trim();
    if text.is_empty() || text.len() > max_bytes {
        None
    } else {
        Some(text.to_owned())
    }
}

/// Policy 身份由本机规范内容计算；精确 SHA-256 是元数据，不作凭据猜测。
pub fn clean_policy_version(value: &str) -> Option<String> {
    if value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Some(value.to_owned())
    } else {
        clean_metadata(value, 64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;

    fn instance(native_session_id: Option<&str>) -> AgentInstanceKey {
        AgentInstanceKey {
            device_id: "device-a".into(),
            pane_id: "pane-1".into(),
            agent_id: "claude".into(),
            generation: "42:1700000000".into(),
            native_session_id: native_session_id.map(str::to_owned),
        }
    }

    #[test]
    fn native_session_id_does_not_change_instance_identity() {
        let before = instance(None);
        let after = instance(Some("native-1"));
        assert_eq!(before, after);

        let mut before_hash = DefaultHasher::new();
        before.hash(&mut before_hash);
        let mut after_hash = DefaultHasher::new();
        after.hash(&mut after_hash);
        assert_eq!(before_hash.finish(), after_hash.finish());
    }

    #[test]
    fn generation_and_pane_do_change_instance_identity() {
        let original = instance(None);
        let mut new_generation = original.clone();
        new_generation.generation = "43:1700000001".into();
        assert_ne!(original, new_generation);

        let mut other_pane = original.clone();
        other_pane.pane_id = "pane-2".into();
        assert_ne!(original, other_pane);
    }

    #[test]
    fn stale_fact_is_not_current() {
        let now = Utc::now();
        let fact = Fact {
            value: "deepseek-v4-flash",
            source: "model-library".into(),
            observed_at: now,
            generation: None,
            confidence: FactConfidence::Declared,
            stale_after: Some(now),
        };
        assert!(fact.is_stale(now));
    }

    #[test]
    fn phase1_scheduling_authority_is_legacy_without_tombstone() {
        let snapshot = SchedulingAuthoritySnapshot::phase1_legacy();
        assert_eq!(snapshot.authority, SchedulingAuthority::Legacy);
        assert_eq!(snapshot.writer_epoch, 0);
        assert!(!snapshot.tombstone);
    }

    #[test]
    fn native_generation_schema_is_bounded_canonical_and_not_a_free_text_exemption() {
        for generation in [
            "70885:1880820373520547",
            "1:1",
            "4294967295:18446744073709551615",
        ] {
            assert!(valid_instance_generation(generation));
        }
        for generation in [
            "",
            "unknown",
            "UNKNOWN",
            "0:1",
            "1:0",
            "01:1",
            "1:01",
            "1:",
            ":1",
            "1:2:3",
            "1:opaque",
            "-1:2",
            "4294967296:1",
            "1:18446744073709551616",
            "1:1\n",
            " 1:1",
            "1:1 ",
            "sk-proj-abcdefghijklmnopqrstuvwxyz01234567890123456789",
        ] {
            assert!(
                !valid_instance_generation(generation),
                "accepted invalid generation: {generation}"
            );
        }
        // 阶段一观察 / 旧迁移记录中的非原生代号不成为新的执行证明。
        for legacy in ["g1", "generation-1", "old-generation"] {
            assert!(valid_instance_generation(legacy));
        }
        let generation = "70885:1880820373520547";
        assert_ne!(clean_metadata(generation, 128).as_deref(), Some(generation));
        let mut target = instance(None);
        target.generation = generation.into();
        assert!(target.has_required_identity());
        target.generation = "1:0".into();
        assert!(!target.has_required_identity());
    }
}
