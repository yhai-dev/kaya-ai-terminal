//! 通用 Agent 配置优化(2026-10-21 spec):proposal schema + fail-closed 校验器。
//!
//! 本模块是「轨道层」的纯逻辑部分:proposal 的形状(LLM 输出契约)、
//! 可授权键白名单(数据层)、以及把 LLM 提案过滤成
//! 「可勾选 / 需手动操作 / 被安全闸拦下」三组的校验器。
//!
//! 纪律(spec §5.0 / §5.3):
//! - **无出处不进卡**:每条建议必须带 source(kind + ref),kind=doc 时
//!   ref 必须指向 `docs/agents/<agent_id>/` 下真实存在的快照文件;
//! - **不劣化**:用户显式设置过的值,doc / kaya 级建议不得提议改动
//!   (mergeMissing+),只有 fix 级(附事实底座出处)可以;
//! - **范围收敛**:v1 可授权写入的键仅限「模型行为与资源类」白名单,
//!   白名单外一律进「需手动操作」组,不进可授权集合。
//!
//! 校验器本身零 IO、零网络:`current` 由调用方从盘上读好传进来,
//! `metadata` 由调用方注入(模型库元数据),`tune_status` 用来校验
//! kaya 级建议的出处(必须点名一个真实存在的内置优化项)。

use crate::agents::config::{
    denied_model_identity_env_keys, denied_model_identity_top_level_keys,
    denied_patch_top_level_keys, is_dangerous_env_key,
};
use crate::agents::tune::TuneStatus;
use serde::{Deserialize, Serialize};

// —— 规模闸(fail-closed,超限直接拒)——

/// 单次提案的条目数上限。
pub const MAX_PROPOSAL_ITEMS: usize = 32;
/// 键路径长度上限。
pub const MAX_KEY_PATH_LEN: usize = 200;
/// 理由文本长度上限。
pub const MAX_REASON_LEN: usize = 400;
/// 单个建议值的 JSON 序列化字节上限。
pub const MAX_VALUE_BYTES: usize = 4096;

// —— 分级(spec §5.0)——

/// 事实修正:现值与事实底座冲突。唯一可以建议修改「用户显式设置过的值」的级别。
pub const GRADE_FIX: &str = "fix";
/// 官方推荐:官方文档快照明确推荐的值 / 实践。
pub const GRADE_DOC: &str = "doc";
/// kaya 自家意见。v1 不产出新的 kaya 级建议;tune 既有条目保留并标注来源。
pub const GRADE_KAYA: &str = "kaya";

// —— 出处种类 ——

/// 官方文档快照(`docs/agents/<agent_id>/` 下的真实文件)。
pub const SOURCE_DOC: &str = "doc";
/// 模型库元数据(事实底座)。
pub const SOURCE_METADATA: &str = "metadata";
/// kaya 内置建议(tune 条目)。
pub const SOURCE_KAYA_DEFAULT: &str = "kaya_default";

/// 合法的出处种类全集。
pub const SOURCE_KINDS: [&str; 3] = [SOURCE_DOC, SOURCE_METADATA, SOURCE_KAYA_DEFAULT];

/// 合法的分级全集。
pub const GRADES: [&str; 3] = [GRADE_FIX, GRADE_DOC, GRADE_KAYA];

// —— 建议分组 ——

/// 可勾选(进入一次性授权集合)。
pub const GROUP_ACTIONABLE: &str = "actionable";
/// 需手动操作(拒写键 / 白名单外;只展示指引,不可勾选)。
pub const GROUP_MANUAL: &str = "manual";
/// 被安全闸拦下(折叠展示,透明不静默)。
pub const GROUP_REJECTED: &str = "rejected";

// —— 拒绝哨兵(固定短码,前端据此渲染)——

pub const REJECT_UNKNOWN_AGENT: &str = "unknown_agent";
pub const REJECT_AGENT_MISMATCH: &str = "agent_mismatch";
pub const REJECT_KEY_PATH_TOO_LONG: &str = "key_path_too_long";
pub const REJECT_INVALID_KEY_PATH: &str = "invalid_key_path";
pub const REJECT_VALUE_TOO_LARGE: &str = "value_too_large";
pub const REJECT_REASON_TOO_LONG: &str = "reason_too_long";
pub const REJECT_DENIED_KEY: &str = "denied_key";
pub const REJECT_NOT_WRITABLE: &str = "not_writable";
pub const REJECT_READ_ONLY_THRESHOLD: &str = "read_only_threshold";
pub const REJECT_BUILTIN_EQUIVALENT: &str = "builtin_equivalent";
pub const REJECT_USER_VALUE_PROTECTED: &str = "user_value_protected";
pub const REJECT_STALE_CURRENT: &str = "stale_current";
pub const REJECT_GRADE_MISMATCH: &str = "grade_mismatch";
pub const REJECT_VALUE_DOMAIN: &str = "value_domain";
pub const REJECT_MISSING_SOURCE: &str = "missing_source";
pub const REJECT_FABRICATED_DOC_REF: &str = "fabricated_doc_ref";
pub const REJECT_METADATA_UNAVAILABLE: &str = "metadata_unavailable";
pub const REJECT_METADATA_MISMATCH: &str = "metadata_mismatch";
pub const REJECT_UNKNOWN_TUNE_KEY: &str = "unknown_tune_key";
pub const REJECT_SENSITIVE_KEY: &str = "sensitive_key";
pub const REJECT_NOOP: &str = "noop";
pub const REJECT_DUPLICATE_KEY: &str = "duplicate_key";
pub const REJECT_NOT_A_FIX: &str = "not_a_fix";

/// 值的合法域(能枚举的枚举 / 数值范围 / 布尔)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Bool,
    Integer { min: i64, max: i64 },
    Enum(&'static [&'static str]),
}

/// 键与「事实底座」的绑定方式 —— fix 级建议的出处必须落在这里声明的
/// 字段上,且提议值必须与事实底座一致(否则是幻觉,不是修正)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataBinding {
    /// 该键没有客观事实底座 —— fix 级一律拒(`metadata_unavailable`)。
    None,
    /// 提议值必须**等于**事实底座的值(如「模型真实上下文窗口」)。
    Equal(&'static str),
    /// 提议值必须**不大于**事实底座的值(如「压缩阈值不得超过模型窗口」)。
    ///
    /// **只用于确定性问题的判定**(inspect 的 `context_conflict`),**不进
    /// fix 级**:事实底座只给出上界,给不出「该设成多少」—— 拿上界当
    /// 修正依据就是让模型编一个数(「防假档位」纪律的反面)。fix 级只
    /// 留给事实能唯一确定取值的键(`Equal`)。
    AtMost(&'static str),
}

impl MetadataBinding {
    pub fn field(&self) -> Option<&'static str> {
        match self {
            MetadataBinding::None => None,
            MetadataBinding::Equal(f) | MetadataBinding::AtMost(f) => Some(f),
        }
    }
}

/// 配置优化可检查的键；仅 `read_only = false` 的键可提交写入提案。
#[derive(Debug, Clone, Copy)]
pub struct ConfigKey {
    /// 点分键路径(如 `loop_control.reserved_context_size`)。
    pub key_path: &'static str,
    pub kind: ValueKind,
    /// 是否仅用于诊断。
    pub read_only: bool,
    /// 显式的键名脱敏标记：`model_auto_compact_token_limit` 等 token 计数不是凭据。
    pub sensitive: bool,
    /// 官方内建机制已提供等效能力，不得建议改写。
    pub builtin_equivalent: bool,
    pub metadata_binding: MetadataBinding,
    /// 提议值还必须属于绑定模型的实际思考档位集合(空集合 = 未知)。
    pub thinking_effort_domain: bool,
}

const KIMI_KEYS: &[ConfigKey] = &[
    ConfigKey {
        key_path: "loop_control.reserved_context_size",
        kind: ValueKind::Integer {
            min: 0,
            max: 100_000_000,
        },
        read_only: true,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::AtMost("context_window"),
        thinking_effort_domain: false,
    },
    ConfigKey {
        key_path: "loop_control.compaction_max_attempts",
        kind: ValueKind::Integer { min: 1, max: 20 },
        read_only: false,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::None,
        thinking_effort_domain: false,
    },
    ConfigKey {
        key_path: "thinking.enabled",
        kind: ValueKind::Bool,
        read_only: false,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::None,
        thinking_effort_domain: false,
    },
    ConfigKey {
        key_path: "thinking.effort",
        kind: ValueKind::Enum(&["minimal", "low", "medium", "high", "xhigh", "max"]),
        read_only: false,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::None,
        thinking_effort_domain: true,
    },
];

const CLAUDE_KEYS: &[ConfigKey] = &[
    ConfigKey {
        key_path: "autoCompactEnabled",
        kind: ValueKind::Bool,
        read_only: false,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::None,
        thinking_effort_domain: false,
    },
    ConfigKey {
        key_path: "autoCompactWindow",
        kind: ValueKind::Integer {
            min: 100_000,
            max: 1_000_000,
        },
        read_only: true,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::AtMost("context_window"),
        thinking_effort_domain: false,
    },
    ConfigKey {
        key_path: "idleCompaction",
        kind: ValueKind::Bool,
        read_only: false,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::None,
        thinking_effort_domain: false,
    },
];

// `model_reasoning_effort` 由模型库 `thinking_default` 经 sync 唯一投影;
// 配置优化不得直写 kaya profile,否则下一轮 sync 会覆盖或摘除该值。
const CODEX_KEYS: &[ConfigKey] = &[
    ConfigKey {
        key_path: "model_context_window",
        kind: ValueKind::Integer {
            min: 1024,
            max: 100_000_000,
        },
        read_only: false,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::Equal("context_window"),
        thinking_effort_domain: false,
    },
    ConfigKey {
        key_path: "model_auto_compact_token_limit",
        kind: ValueKind::Integer {
            min: 1024,
            max: 100_000_000,
        },
        read_only: true,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::AtMost("context_window"),
        thinking_effort_domain: false,
    },
];

const OPENCODE_KEYS: &[ConfigKey] = &[
    ConfigKey {
        key_path: "compaction.auto",
        kind: ValueKind::Bool,
        read_only: false,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::None,
        thinking_effort_domain: false,
    },
    ConfigKey {
        key_path: "compaction.prune",
        kind: ValueKind::Bool,
        read_only: false,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::None,
        thinking_effort_domain: false,
    },
    ConfigKey {
        key_path: "compaction.reserved",
        kind: ValueKind::Integer {
            min: 0,
            max: 10_000_000,
        },
        read_only: true,
        sensitive: false,
        builtin_equivalent: false,
        metadata_binding: MetadataBinding::AtMost("context_window"),
        thinking_effort_domain: false,
    },
];

pub fn config_keys(agent_id: &str) -> &'static [ConfigKey] {
    match agent_id {
        "claude-code" => CLAUDE_KEYS,
        "kimi-code" => KIMI_KEYS,
        "opencode" => OPENCODE_KEYS,
        "codex" => CODEX_KEYS,
        _ => &[],
    }
}

pub fn writable_keys(agent_id: &str) -> impl Iterator<Item = &'static ConfigKey> {
    config_keys(agent_id).iter().filter(|key| !key.read_only)
}

/// agent 绑定模型的库元数据(事实底座)。字段缺失 = 该事实当前不可得 ——
/// 此时 fix 级建议一律被拒(`metadata_unavailable`);doc 级中显式依赖
/// 元数据的键(如思考档位)同样 fail-closed,其余 doc 级建议不受影响。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelMetadata {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// 模型上下文窗口(tokens)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// 单次最大输出 tokens。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// 能力标记(thinking / image_in / tool_use …)。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// "auto" | "on" | "off"。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<String>,
    /// 有效思考档位(2026-10-24):显式声明 → 目录 `reasoning_options`;
    /// 空 = 未知(不是「无档位」)。分析侧据此只建议模型认得的档位值。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking_efforts: Vec<String>,
    /// 默认思考档位(用户显式声明且落在档位集合内;缺省 = 未指定)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_default: Option<String>,
}

/// 出处。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProposalSource {
    /// `doc` | `metadata` | `kaya_default`。
    #[serde(default)]
    pub kind: String,
    /// 文档路径(`docs/agents/<agent_id>/<page>.md[#anchor]`)或元数据字段名。
    #[serde(rename = "ref", default)]
    pub reference: String,
}

/// 单条建议。
///
/// **每项的标量字段都带 `#[serde(default)]`** —— 一项缺字段(比如模型
/// 忘了给出处)不该让**整份提案**反序列化失败:契约要求「任一项不过即把
/// 该项移入 rejected,其余项照常进卡」。缺字段的项照样过一遍校验器,
/// 拿固定哨兵(`missing_source` / `grade_mismatch` / `value_domain`)落
/// rejected 组。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposalItem {
    /// 点分键路径。
    #[serde(default)]
    pub key_path: String,
    /// LLM 按 inspect 结果回填的现值(壳层 apply 时以盘上现值为准复核)。
    #[serde(default)]
    pub current: Option<serde_json::Value>,
    /// 建议值。
    #[serde(default)]
    pub proposed: serde_json::Value,
    /// `fix` | `doc` | `kaya`。
    #[serde(default)]
    pub grade: String,
    /// 一句理由(给人看)。
    #[serde(default)]
    pub reason: String,
    /// 出处(必填)。
    #[serde(default)]
    pub source: ProposalSource,
    /// 该项**解析失败**(模型给的字段类型不对)。由提案工具置位 —— 校验器
    /// 最前面就拒它(invalid_key_path),不进「需手动操作」组(那会让
    /// 卡片叫用户去手改一个根本没解析成功的建议)。
    ///
    /// `#[serde(skip)]`:这个标记**只由壳层置位**,永远不从 wire 读 ——
    /// 模型自己写 `malformed: true` 只能让自己的建议被拒(无害),但
    /// 不该由模型来控制这个内部标记。
    #[serde(skip)]
    pub malformed: bool,
}

/// LLM 产出的提案。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub agent_id: String,
    #[serde(default)]
    pub items: Vec<ProposalItem>,
}

/// 校验上下文(调用方注入;校验器自身零 IO)。
#[derive(Debug, Clone, Copy)]
pub struct ValidationContext<'a> {
    /// 目标 agent(权威值;与 proposal.agent_id 不一致 → 整次拒)。
    pub agent_id: &'a str,
    /// 盘上现值(已解析、未脱敏);文件不存在 = 空对象。
    pub current: &'a serde_json::Value,
    /// 绑定模型的库元数据(事实底座)。
    pub metadata: Option<&'a ModelMetadata>,
    /// tune inspect 结果(用于区分「用户显式设置的值」与「kaya 自己写的值」)。
    pub tune_status: Option<&'a TuneStatus>,
}

/// 校验后的一条建议(含分组与拒绝哨兵)。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatedItem {
    pub key_path: String,
    pub current: Option<serde_json::Value>,
    pub proposed: serde_json::Value,
    pub grade: String,
    pub reason: String,
    pub source_kind: String,
    pub source_ref: String,
    /// `actionable` | `manual` | `rejected`。
    pub group: String,
    /// 固定短码;`actionable` 时为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reject_reason: Option<String>,
}

/// 校验结果。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProposalValidation {
    pub items: Vec<ValidatedItem>,
    /// 因条目数超限被丢弃的条数(前 MAX_PROPOSAL_ITEMS 条之外的)。
    #[serde(default)]
    pub dropped: usize,
}

impl ProposalValidation {
    pub fn find(&self, key_path: &str) -> Option<&ValidatedItem> {
        self.items.iter().find(|it| it.key_path == key_path)
    }

    pub fn actionable(&self) -> Vec<&ValidatedItem> {
        self.items
            .iter()
            .filter(|it| it.group == GROUP_ACTIONABLE)
            .collect()
    }

    pub fn manual(&self) -> Vec<&ValidatedItem> {
        self.items
            .iter()
            .filter(|it| it.group == GROUP_MANUAL)
            .collect()
    }

    pub fn rejected(&self) -> Vec<&ValidatedItem> {
        self.items
            .iter()
            .filter(|it| it.group == GROUP_REJECTED)
            .collect()
    }
}

/// 校验整份提案(fail-closed:任一项不过只影响该项,其余项照常进卡;
/// 整次级别的闸 —— agent 未知 / 条目超限 —— 让全部条目落 rejected)。
pub fn validate_proposal(proposal: &Proposal, ctx: &ValidationContext<'_>) -> ProposalValidation {
    validate_proposal_with_keys(proposal, ctx, config_keys(ctx.agent_id))
}

/// 同上，但可注入键表(测试用；生产使用 `config_keys`)。
pub fn validate_proposal_with_keys(
    proposal: &Proposal,
    ctx: &ValidationContext<'_>,
    specs: &[ConfigKey],
) -> ProposalValidation {
    let mut out = ProposalValidation::default();
    if !crate::agents::config::SUPPORTED_CONFIG_AGENTS
        .iter()
        .any(|a| *a == proposal.agent_id)
    {
        for item in &proposal.items {
            out.items.push(rejected_item(item, REJECT_UNKNOWN_AGENT));
        }
        return out;
    }
    if proposal.agent_id != ctx.agent_id {
        for item in &proposal.items {
            out.items.push(rejected_item(item, REJECT_AGENT_MISMATCH));
        }
        return out;
    }
    // 超限:**只处理前 N 条**,其余丢弃(不给它们任何组)。事件 / 卡片 /
    // 审计的键名数组因此有上界;被丢弃的条数由调用方从
    // `items.len() - out.items.len()` 得知并告知用户。
    let dropped = proposal.items.len().saturating_sub(MAX_PROPOSAL_ITEMS);
    let items = &proposal.items[..proposal.items.len().min(MAX_PROPOSAL_ITEMS)];
    let mut seen: Vec<&str> = Vec::new();
    for item in items {
        out.items.push(validate_item(item, ctx, specs, &mut seen));
    }
    out.dropped = dropped;
    out
}

fn rejected_item(item: &ProposalItem, reason: &str) -> ValidatedItem {
    ValidatedItem {
        key_path: item.key_path.clone(),
        current: item.current.clone(),
        proposed: item.proposed.clone(),
        grade: item.grade.clone(),
        reason: item.reason.chars().take(MAX_REASON_LEN).collect(),
        source_kind: item.source.kind.clone(),
        source_ref: item.source.reference.clone(),
        group: GROUP_REJECTED.to_string(),
        reject_reason: Some(reason.to_string()),
    }
}

fn validate_item<'a>(
    item: &'a ProposalItem,
    ctx: &ValidationContext<'_>,
    specs: &[ConfigKey],
    seen: &mut Vec<&'a str>,
) -> ValidatedItem {
    let mut out = rejected_item(item, REJECT_MISSING_SOURCE);
    out.group = GROUP_REJECTED.to_string();

    // —— 规模与形状闸 ——
    if item.malformed {
        out.reject_reason = Some(REJECT_INVALID_KEY_PATH.to_string());
        return out;
    }
    if item.reason.chars().count() > MAX_REASON_LEN {
        out.reject_reason = Some(REJECT_REASON_TOO_LONG.to_string());
        return out;
    }
    if item.key_path.chars().count() > MAX_KEY_PATH_LEN {
        out.reject_reason = Some(REJECT_KEY_PATH_TOO_LONG.to_string());
        return out;
    }
    if !key_path_is_wellformed(&item.key_path) {
        out.reject_reason = Some(REJECT_INVALID_KEY_PATH.to_string());
        return out;
    }
    if serde_json::to_string(&item.proposed)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
        > MAX_VALUE_BYTES
    {
        out.reject_reason = Some(REJECT_VALUE_TOO_LARGE.to_string());
        return out;
    }
    if seen.contains(&item.key_path.as_str()) {
        out.reject_reason = Some(REJECT_DUPLICATE_KEY.to_string());
        return out;
    }
    seen.push(item.key_path.as_str());

    // —— 拒写键(执行 / 提权类 + 模型身份类 + 危险环境变量)——
    // 命中 → 「需手动操作」组,不是 rejected:这些键的去处是用户手动编辑。
    if is_denied_key_path(ctx.agent_id, &item.key_path) {
        out.group = GROUP_MANUAL.to_string();
        out.reject_reason = Some(REJECT_DENIED_KEY.to_string());
        return out;
    }

    // —— 已知键:可读不等于可写 ——
    let Some(spec) = specs.iter().find(|s| s.key_path == item.key_path) else {
        out.group = GROUP_MANUAL.to_string();
        out.reject_reason = Some(REJECT_NOT_WRITABLE.to_string());
        return out;
    };
    if spec.read_only {
        out.reject_reason = Some(REJECT_READ_ONLY_THRESHOLD.to_string());
        return out;
    }

    // —— 只补不替:官方内建等效机制已覆盖的键不得建议改写 ——
    if spec.builtin_equivalent {
        out.reject_reason = Some(REJECT_BUILTIN_EQUIVALENT.to_string());
        return out;
    }

    // —— 敏感键不进可授权集合(脱敏后展示 ≠ 用户批准的值)——
    if spec.sensitive {
        out.reject_reason = Some(REJECT_SENSITIVE_KEY.to_string());
        return out;
    }

    // —— 出处必填 + 分级与出处一致 ——
    let Some(expected_kind) = expected_source_kind(&item.grade) else {
        out.reject_reason = Some(REJECT_GRADE_MISMATCH.to_string());
        return out;
    };
    if !SOURCE_KINDS.contains(&item.source.kind.as_str()) || item.source.reference.trim().is_empty()
    {
        out.reject_reason = Some(REJECT_MISSING_SOURCE.to_string());
        return out;
    }
    if item.source.kind != expected_kind {
        out.reject_reason = Some(REJECT_GRADE_MISMATCH.to_string());
        return out;
    }
    match item.source.kind.as_str() {
        SOURCE_DOC if !doc_ref_exists(ctx.agent_id, &item.source.reference) => {
            out.reject_reason = Some(REJECT_FABRICATED_DOC_REF.to_string());
            return out;
        }
        SOURCE_METADATA
            if spec.metadata_binding.field() != Some(item.source.reference.as_str()) =>
        {
            out.reject_reason = Some(REJECT_METADATA_UNAVAILABLE.to_string());
            return out;
        }
        SOURCE_KAYA_DEFAULT if !tune_item_known(ctx.tune_status, &item.source.reference) => {
            out.reject_reason = Some(REJECT_UNKNOWN_TUNE_KEY.to_string());
            return out;
        }
        _ => {}
    }

    // —— 值域 ——
    if !value_in_domain(spec.kind, &item.proposed) {
        out.reject_reason = Some(REJECT_VALUE_DOMAIN.to_string());
        return out;
    }
    // 思考档位另受绑定模型的实际档位集合约束:静态枚举只说明 agent
    // 认得这个拼写,不代表当前模型支持。空集合 = 未知,fail-closed。
    if spec.thinking_effort_domain {
        let Some(md) = ctx.metadata else {
            out.reject_reason = Some(REJECT_METADATA_UNAVAILABLE.to_string());
            return out;
        };
        if md.thinking_efforts.is_empty() {
            out.reject_reason = Some(REJECT_METADATA_UNAVAILABLE.to_string());
            return out;
        }
        if !item
            .proposed
            .as_str()
            .is_some_and(|proposed| md.thinking_efforts.iter().any(|effort| effort == proposed))
        {
            out.reject_reason = Some(REJECT_METADATA_MISMATCH.to_string());
            return out;
        }
    }

    // —— 陈旧快照复核:LLM 回填的现值必须与盘上一致 ——
    let disk_value = value_at(ctx.current, &item.key_path);
    if let Some(claimed) = &item.current {
        let disk = disk_value.clone().unwrap_or(serde_json::Value::Null);
        if !values_equivalent(claimed, &disk) {
            out.reject_reason = Some(REJECT_STALE_CURRENT.to_string());
            return out;
        }
    }

    // —— 无操作项移出 ——
    if let Some(disk) = &disk_value {
        if values_equivalent(disk, &item.proposed) {
            out.reject_reason = Some(REJECT_NOOP.to_string());
            return out;
        }
    }

    // —— mergeMissing+:盘上已有的值只有 fix 级能改 ——
    //
    // fail-closed:「盘上有值」一律当作用户显式设置过。此前把「tune 报
    // Applied 且值与 kaya 推荐相同」当 kaya 自己写的值 —— 但用户手动
    // 设成同一个值时两者无法区分,那条豁免等于给用户显式设置的值开了
    // 门(mergeMissing+ 纪律的破口)。宁可少提建议。
    if disk_value.is_some() && item.grade != GRADE_FIX {
        out.reject_reason = Some(REJECT_USER_VALUE_PROTECTED.to_string());
        return out;
    }

    // —— fix 级:事实底座必须在场且与提议值一致 ——
    if item.grade == GRADE_FIX {
        // 上限只用于诊断，不能推出唯一的新值。
        let MetadataBinding::Equal(binding) = spec.metadata_binding else {
            out.reject_reason = Some(REJECT_METADATA_UNAVAILABLE.to_string());
            return out;
        };
        let Some(md) = ctx.metadata else {
            out.reject_reason = Some(REJECT_METADATA_UNAVAILABLE.to_string());
            return out;
        };
        let Some(fact) = metadata_numeric_field(md, binding) else {
            out.reject_reason = Some(REJECT_METADATA_UNAVAILABLE.to_string());
            return out;
        };
        let Some(proposed_num) = item.proposed.as_f64() else {
            out.reject_reason = Some(REJECT_VALUE_DOMAIN.to_string());
            return out;
        };
        if proposed_num != fact as f64 {
            out.reject_reason = Some(REJECT_METADATA_MISMATCH.to_string());
            return out;
        }
        // fix = 「现值与事实底座冲突」;现值并不冲突就不是修正。
        if let Some(disk) = &disk_value {
            let Some(disk_num) = disk.as_f64() else {
                out.reject_reason = Some(REJECT_METADATA_MISMATCH.to_string());
                return out;
            };
            if disk_num == fact as f64 {
                out.reject_reason = Some(REJECT_NOT_A_FIX.to_string());
                return out;
            }
        }
    }

    out.group = GROUP_ACTIONABLE.to_string();
    out.reject_reason = None;
    out
}

/// 分级 → 期望的出处种类(分级与出处必须一致,虚报分级直接拒)。
pub fn expected_source_kind(grade: &str) -> Option<&'static str> {
    match grade {
        GRADE_FIX => Some(SOURCE_METADATA),
        GRADE_DOC => Some(SOURCE_DOC),
        GRADE_KAYA => Some(SOURCE_KAYA_DEFAULT),
        _ => None,
    }
}

/// 点分键路径的头段是否命中拒写表(执行 / 提权类 / 模型身份类 / 危险环境变量)。
pub fn is_denied_key_path(agent_id: &str, key_path: &str) -> bool {
    let head = key_path.split('.').next().unwrap_or("");
    if denied_patch_top_level_keys(agent_id)
        .iter()
        .any(|d| d.eq_ignore_ascii_case(head))
    {
        return true;
    }
    if denied_model_identity_top_level_keys(agent_id)
        .iter()
        .any(|d| d.eq_ignore_ascii_case(head))
    {
        return true;
    }
    // claude-code 的模型身份在 `env` 子表内(顶层表挡不住)。
    let segments: Vec<&str> = key_path.split('.').collect();
    if segments.len() >= 2 && segments[0].eq_ignore_ascii_case("env") {
        let leaf = segments[segments.len() - 1];
        if is_dangerous_env_key(leaf) {
            return true;
        }
        if denied_model_identity_env_keys(agent_id)
            .iter()
            .any(|d| d.eq_ignore_ascii_case(leaf))
        {
            return true;
        }
    }
    false
}

/// 键路径形状:非空、无空段、无 `..`。
pub fn key_path_is_wellformed(key_path: &str) -> bool {
    if key_path.is_empty() || key_path.len() > MAX_KEY_PATH_LEN {
        return false;
    }
    key_path
        .split('.')
        .all(|seg| !seg.is_empty() && seg != ".." && !seg.contains('/'))
}

/// 出处指向的官方文档快照是否真实存在(编译期清单,零 IO 零网络)。
///
/// `reference` 形如 `docs/agents/<agent_id>/<page>.md[#anchor]`;锚点是
/// 给人看的小节名(快照由 HTML 转 Markdown,标题锚点不稳定),只校验文件部分。
pub fn doc_ref_exists(agent_id: &str, reference: &str) -> bool {
    let path = reference.split('#').next().unwrap_or("").trim();
    let prefix = format!("{}/", crate::product_doc::AGENT_DOCS_REL_DIR);
    let Some(rest) = path.strip_prefix(&prefix) else {
        return false;
    };
    let mut parts = rest.splitn(2, '/');
    let (Some(doc_agent), Some(page)) = (parts.next(), parts.next()) else {
        return false;
    };
    if doc_agent != agent_id || page.is_empty() || page.contains('/') {
        return false;
    }
    crate::product_doc::AGENT_DOCS
        .iter()
        .any(|(id, p, _)| *id == agent_id && *p == page)
}

/// 该键在盘上的现值(点分路径)。
pub fn value_at(config: &serde_json::Value, key_path: &str) -> Option<serde_json::Value> {
    let mut cur = config;
    for seg in key_path.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur.clone())
}

/// 点分键路径 → 嵌套 JSON object(供 deep_merge 用)。
pub fn key_path_to_nested(
    key_path: &str,
    value: serde_json::Value,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    if !key_path_is_wellformed(key_path) {
        return Err(format!("invalid key_path: {key_path}"));
    }
    let mut cur = value;
    for seg in key_path.split('.').rev() {
        let mut map = serde_json::Map::new();
        map.insert(seg.to_string(), cur);
        cur = serde_json::Value::Object(map);
    }
    match cur {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(format!("invalid key_path: {key_path}")),
    }
}

/// 两个值是否等价(数字与数字字符串视作同值 —— LLM 回填的现值常常带引号)。
pub fn values_equivalent(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    if a == b {
        return true;
    }
    match (value_as_number(a), value_as_number(b)) {
        (Some(x), Some(y)) => (x - y).abs() < f64::EPSILON,
        _ => false,
    }
}

fn value_as_number(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// 值是否落在声明的值域内。
pub fn value_in_domain(kind: ValueKind, value: &serde_json::Value) -> bool {
    match kind {
        ValueKind::Bool => value.is_boolean(),
        // JSON 100000.0 / 1e5 是浮点值;直接写 TOML 会产生 float,
        // 即使数值无小数也不满足 Agent 的整数配置类型。
        ValueKind::Integer { min, max } => value.as_i64().is_some_and(|n| n >= min && n <= max),
        ValueKind::Enum(allowed) => value
            .as_str()
            .map(|s| allowed.contains(&s))
            .unwrap_or(false),
    }
}

/// 该 agent 的 tune 条目里是否有这个键(kaya_default 出处的合法来源)。
fn tune_item_known(tune_status: Option<&TuneStatus>, key: &str) -> bool {
    tune_status
        .map(|t| t.items.iter().any(|i| i.key == key))
        .unwrap_or(false)
}

/// 元数据里的数值型事实字段。
pub(crate) fn metadata_numeric_field(md: &ModelMetadata, field: &str) -> Option<u64> {
    match field {
        "context_window" => md.context_window,
        "max_output_tokens" => md.max_output_tokens,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::tune::{TuneItem, TuneItemStatus, TuneStatus};
    use serde_json::json;

    const KIMI: &str = "kimi-code";

    fn doc_source(page: &str) -> ProposalSource {
        ProposalSource {
            kind: SOURCE_DOC.to_string(),
            reference: format!("docs/agents/{KIMI}/{page}"),
        }
    }

    fn metadata_source(field: &str) -> ProposalSource {
        ProposalSource {
            kind: SOURCE_METADATA.to_string(),
            reference: field.to_string(),
        }
    }

    fn item(
        key_path: &str,
        current: Option<serde_json::Value>,
        proposed: serde_json::Value,
    ) -> ProposalItem {
        ProposalItem {
            key_path: key_path.to_string(),
            current,
            proposed,
            grade: GRADE_DOC.to_string(),
            reason: "测试建议".to_string(),
            source: doc_source("INDEX.md"),
            malformed: false,
        }
    }

    fn proposal(items: Vec<ProposalItem>) -> Proposal {
        proposal_for(KIMI, items)
    }

    fn proposal_for(agent_id: &str, items: Vec<ProposalItem>) -> Proposal {
        Proposal {
            agent_id: agent_id.to_string(),
            items,
        }
    }

    fn ctx<'a>(
        current: &'a serde_json::Value,
        metadata: Option<&'a ModelMetadata>,
        tune: Option<&'a TuneStatus>,
    ) -> ValidationContext<'a> {
        ValidationContext {
            agent_id: KIMI,
            current,
            metadata,
            tune_status: tune,
        }
    }

    fn metadata(context_window: u64) -> ModelMetadata {
        ModelMetadata {
            provider_id: "p_test".to_string(),
            model_id: "m_test".to_string(),
            context_window: Some(context_window),
            ..Default::default()
        }
    }

    // —— 1. agent 白名单 ——

    #[test]
    fn integer_domain_rejects_float_and_scientific_json_numbers() {
        let kind = ValueKind::Integer {
            min: 1,
            max: 100_000_000,
        };
        assert!(value_in_domain(
            kind,
            &serde_json::from_str("100000").unwrap()
        ));
        for raw in ["100000.0", "1e5", "1.5", "0", "100000001", "\"100000\""] {
            assert!(
                !value_in_domain(kind, &serde_json::from_str(raw).unwrap()),
                "{raw}"
            );
        }
    }

    #[test]
    fn codex_context_proposal_keeps_toml_integer_type() {
        let dir = tempfile::tempdir().unwrap();
        let current = json!({});
        let md = metadata(100_000);
        let context = ValidationContext {
            agent_id: "codex",
            current: &current,
            metadata: Some(&md),
            tune_status: None,
        };
        for raw in ["100000", "100000.0", "1e5"] {
            let value: serde_json::Value = serde_json::from_str(raw).unwrap();
            let mut suggestion = item("model_context_window", None, value);
            suggestion.grade = "fix".into();
            suggestion.source = ProposalSource {
                kind: "metadata".into(),
                reference: "context_window".into(),
            };
            let validated = validate_proposal(&proposal_for("codex", vec![suggestion]), &context);
            if raw == "100000" {
                let actionable = validated.actionable();
                assert_eq!(actionable.len(), 1);
                let patch =
                    key_path_to_nested("model_context_window", actionable[0].proposed.clone())
                        .unwrap();
                let (path, _, _) =
                    super::super::config::apply_patch("codex", dir.path(), &patch).unwrap();
                let parsed = super::super::config::read_toml_table(&path).unwrap();
                assert_eq!(parsed["model_context_window"].as_integer(), Some(100_000));
            } else {
                assert!(validated.actionable().is_empty(), "{raw}");
                assert_eq!(
                    validated.items[0].reject_reason.as_deref(),
                    Some("value_domain")
                );
            }
        }
    }

    #[test]
    fn enum_values_must_match_the_written_spelling() {
        let kind = ValueKind::Enum(&["low", "medium", "high"]);
        assert!(value_in_domain(kind, &json!("high")));
        assert!(!value_in_domain(kind, &json!("HIGH")));
    }

    #[test]
    fn long_reasons_are_rejected_and_bounded_even_for_unknown_agents() {
        let current = json!({});
        for agent in [KIMI, "unknown-agent"] {
            let mut it = item("loop_control.reserved_context_size", None, json!(80000));
            it.reason = "理".repeat(MAX_REASON_LEN + 1);
            let validated =
                validate_proposal(&proposal_for(agent, vec![it]), &ctx(&current, None, None));
            assert_eq!(validated.items[0].group, GROUP_REJECTED);
            assert_eq!(validated.items[0].reason.chars().count(), MAX_REASON_LEN);
        }
    }

    #[test]
    fn unknown_agent_is_rejected() {
        let current = json!({});
        let p = Proposal {
            agent_id: "not-an-agent".to_string(),
            items: vec![item(
                "loop_control.reserved_context_size",
                None,
                json!(80000),
            )],
        };
        let v = validate_proposal(&p, &ctx(&current, None, None));
        let it = v.find("loop_control.reserved_context_size").unwrap();
        assert_eq!(it.group, GROUP_REJECTED);
        assert_eq!(it.reject_reason.as_deref(), Some(REJECT_UNKNOWN_AGENT));
    }

    // —— 2. 拒写键 → 手动指引组 ——

    #[test]
    fn denied_key_goes_to_manual_group() {
        let current = json!({});
        let mut it = item("hooks", None, json!([]));
        it.grade = GRADE_KAYA.to_string();
        it.source = ProposalSource {
            kind: SOURCE_KAYA_DEFAULT.to_string(),
            reference: "hooks".to_string(),
        };
        let v = validate_proposal(&proposal(vec![it]), &ctx(&current, None, None));
        let got = v.find("hooks").unwrap();
        assert_eq!(got.group, GROUP_MANUAL);
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_DENIED_KEY));
    }

    #[test]
    fn model_identity_key_goes_to_manual_group() {
        let current = json!({});
        let v = validate_proposal(
            &proposal(vec![item("models.k2.max_context_size", None, json!(1000))]),
            &ctx(&current, None, None),
        );
        let got = v.find("models.k2.max_context_size").unwrap();
        assert_eq!(got.group, GROUP_MANUAL);
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_DENIED_KEY));
    }

    // —— 3. 白名单外 → 手动指引组 ——

    #[test]
    fn key_outside_writable_whitelist_goes_to_manual_group() {
        let current = json!({});
        let v = validate_proposal(
            &proposal(vec![item("telemetry", None, json!(false))]),
            &ctx(&current, None, None),
        );
        let got = v.find("telemetry").unwrap();
        assert_eq!(got.group, GROUP_MANUAL);
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_NOT_WRITABLE));
    }

    // —— 4. 只补不替(官方内建等效机制)——

    #[test]
    fn builtin_equivalent_key_is_rejected() {
        let current = json!({});
        let specs = vec![ConfigKey {
            key_path: "status_line",
            kind: ValueKind::Bool,
            read_only: false,
            sensitive: false,
            builtin_equivalent: true,
            metadata_binding: MetadataBinding::None,
            thinking_effort_domain: false,
        }];
        let v = validate_proposal_with_keys(
            &proposal(vec![item("status_line", None, json!(true))]),
            &ctx(&current, None, None),
            &specs,
        );
        let got = v.find("status_line").unwrap();
        assert_eq!(got.group, GROUP_REJECTED);
        assert_eq!(
            got.reject_reason.as_deref(),
            Some(REJECT_BUILTIN_EQUIVALENT)
        );
    }

    // —— 5. mergeMissing+:用户显式值只有 fix 级能改 ——

    #[test]
    fn user_explicit_value_with_doc_grade_is_rejected() {
        let current = json!({ "loop_control": { "compaction_max_attempts": 3 } });
        let v = validate_proposal(
            &proposal(vec![item(
                "loop_control.compaction_max_attempts",
                Some(json!(3)),
                json!(5),
            )]),
            &ctx(&current, None, None),
        );
        let got = v.find("loop_control.compaction_max_attempts").unwrap();
        assert_eq!(got.group, GROUP_REJECTED);
        assert_eq!(
            got.reject_reason.as_deref(),
            Some(REJECT_USER_VALUE_PROTECTED)
        );
    }

    #[test]
    fn configured_switch_is_protected_even_when_tune_reports_applied() {
        let tune = TuneStatus {
            agent_id: "claude-code".into(),
            overall: "applied".into(),
            items: vec![TuneItem {
                key: "autocompact".into(),
                status: TuneItemStatus::Applied,
                detail: None,
            }],
        };
        let current = json!({"autoCompactEnabled": true});
        let context = ValidationContext {
            agent_id: "claude-code",
            ..ctx(&current, None, Some(&tune))
        };
        // Applied 和相同的值不能证明这一项是 Kaya 写的。
        for (grade, kind, source) in [
            (GRADE_DOC, SOURCE_DOC, "docs/agents/claude-code/INDEX.md"),
            (GRADE_KAYA, SOURCE_KAYA_DEFAULT, "autocompact"),
        ] {
            let mut suggestion = item("autoCompactEnabled", Some(json!(true)), json!(false));
            suggestion.grade = grade.into();
            suggestion.source = ProposalSource {
                kind: kind.into(),
                reference: source.into(),
            };
            let result =
                validate_proposal(&proposal_for("claude-code", vec![suggestion]), &context);
            assert_eq!(result.items[0].group, GROUP_REJECTED);
            assert_eq!(
                result.items[0].reject_reason.as_deref(),
                Some(REJECT_USER_VALUE_PROTECTED)
            );
        }
    }

    // —— 6. 分级与出处 ——

    #[test]
    fn grade_source_kind_mismatch_is_rejected() {
        let current = json!({});
        let mut it = item("loop_control.compaction_max_attempts", None, json!(5));
        it.grade = GRADE_DOC.to_string();
        it.source = metadata_source("context_window");
        let v = validate_proposal(&proposal(vec![it]), &ctx(&current, None, None));
        let got = v.find("loop_control.compaction_max_attempts").unwrap();
        assert_eq!(got.group, GROUP_REJECTED);
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_GRADE_MISMATCH));
    }

    #[test]
    fn missing_source_is_rejected() {
        let current = json!({});
        let mut it = item("loop_control.compaction_max_attempts", None, json!(5));
        it.source = ProposalSource {
            kind: String::new(),
            reference: String::new(),
        };
        let v = validate_proposal(&proposal(vec![it]), &ctx(&current, None, None));
        let got = v.find("loop_control.compaction_max_attempts").unwrap();
        assert_eq!(got.group, GROUP_REJECTED);
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_MISSING_SOURCE));
    }

    #[test]
    fn fabricated_doc_ref_is_rejected() {
        let current = json!({});
        let mut it = item("loop_control.compaction_max_attempts", None, json!(5));
        it.source = doc_source("no-such-page.md");
        let v = validate_proposal(&proposal(vec![it]), &ctx(&current, None, None));
        let got = v.find("loop_control.compaction_max_attempts").unwrap();
        assert_eq!(got.group, GROUP_REJECTED);
        assert_eq!(
            got.reject_reason.as_deref(),
            Some(REJECT_FABRICATED_DOC_REF)
        );
    }

    #[test]
    fn doc_ref_pointing_at_another_agent_is_rejected() {
        let current = json!({});
        let mut it = item("loop_control.compaction_max_attempts", None, json!(5));
        it.source = ProposalSource {
            kind: SOURCE_DOC.to_string(),
            reference: "docs/agents/codex/INDEX.md".to_string(),
        };
        let v = validate_proposal(&proposal(vec![it]), &ctx(&current, None, None));
        let got = v.find("loop_control.compaction_max_attempts").unwrap();
        assert_eq!(
            got.reject_reason.as_deref(),
            Some(REJECT_FABRICATED_DOC_REF)
        );
    }

    #[test]
    fn doc_ref_with_anchor_is_accepted() {
        let current = json!({});
        let mut it = item("loop_control.compaction_max_attempts", None, json!(5));
        it.source = ProposalSource {
            kind: SOURCE_DOC.to_string(),
            reference: "docs/agents/kimi-code/INDEX.md#loop_control".to_string(),
        };
        let v = validate_proposal(&proposal(vec![it]), &ctx(&current, None, None));
        let got = v.find("loop_control.compaction_max_attempts").unwrap();
        assert_eq!(got.group, GROUP_ACTIONABLE);
    }

    #[test]
    fn doc_ref_exists_accepts_index_and_rejects_unembedded_page() {
        assert!(doc_ref_exists(KIMI, "docs/agents/kimi-code/INDEX.md"));
        assert!(doc_ref_exists(KIMI, "docs/agents/kimi-code/INDEX.md#core"));
        assert!(!doc_ref_exists(
            KIMI,
            "docs/agents/kimi-code/unembedded-nonexistent.md"
        ));
        assert!(!doc_ref_exists(KIMI, "docs/agents/codex/INDEX.md"));
    }

    #[test]
    fn kaya_grade_requires_known_tune_key() {
        let current = json!({});
        let tune = TuneStatus {
            agent_id: "opencode".into(),
            overall: "none".into(),
            items: vec![TuneItem {
                key: "compaction".into(),
                status: TuneItemStatus::Missing,
                detail: None,
            }],
        };
        let context = ValidationContext {
            agent_id: "opencode",
            ..ctx(&current, None, Some(&tune))
        };
        let mut ok = item("compaction.auto", None, json!(true));
        ok.grade = GRADE_KAYA.into();
        ok.source = ProposalSource {
            kind: SOURCE_KAYA_DEFAULT.into(),
            reference: "compaction".into(),
        };
        let mut bad = ok.clone();
        bad.key_path = "compaction.prune".into();
        bad.source.reference = "no-such-tune-item".into();
        let v = validate_proposal(&proposal_for("opencode", vec![ok, bad]), &context);
        assert_eq!(v.find("compaction.auto").unwrap().group, GROUP_ACTIONABLE);
        assert_eq!(
            v.find("compaction.prune").unwrap().reject_reason.as_deref(),
            Some(REJECT_UNKNOWN_TUNE_KEY)
        );
    }

    // —— 7. 值域 ——

    #[test]
    fn value_out_of_domain_is_rejected() {
        let current = json!({});
        let v = validate_proposal(
            &proposal(vec![item("thinking.effort", None, json!("ultra"))]),
            &ctx(&current, None, None),
        );
        let got = v.find("thinking.effort").unwrap();
        assert_eq!(got.group, GROUP_REJECTED);
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_VALUE_DOMAIN));
    }

    #[test]
    fn wrong_type_is_rejected() {
        let current = json!({});
        let v = validate_proposal(
            &proposal(vec![item("thinking.enabled", None, json!("yes"))]),
            &ctx(&current, None, None),
        );
        let got = v.find("thinking.enabled").unwrap();
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_VALUE_DOMAIN));
    }

    #[test]
    fn kimi_effort_proposals_require_actual_metadata_domain() {
        let current = json!({});
        let validate = |metadata: Option<&ModelMetadata>, proposed: &str| {
            validate_proposal(
                &proposal(vec![item("thinking.effort", None, json!(proposed))]),
                &ctx(&current, metadata, None),
            )
        };
        let mut md = metadata(128_000);
        md.thinking_efforts = vec!["low".into(), "high".into()];
        let accepted = validate(Some(&md), "high");
        assert_eq!(
            accepted.find("thinking.effort").unwrap().group,
            GROUP_ACTIONABLE
        );

        // `minimal` 是 kimi 真实支持的档位(2026-10-24 review 真机复验),
        // 词表与元数据域都必须放行 —— 早前一轮把它判成非法值,导致模型真实
        // 列出的档位提不出来。
        md.thinking_efforts = vec!["minimal".into(), "low".into(), "high".into()];
        let minimal = validate(Some(&md), "minimal");
        assert_eq!(
            minimal.find("thinking.effort").unwrap().group,
            GROUP_ACTIONABLE
        );
        md.thinking_efforts = vec!["low".into(), "high".into()];

        let unlisted = validate(Some(&md), "medium");
        let got = unlisted.find("thinking.effort").unwrap();
        assert_eq!(got.group, GROUP_REJECTED);
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_METADATA_MISMATCH));

        md.thinking_efforts.clear();
        for metadata in [Some(&md), None] {
            let unknown = validate(metadata, "high");
            let got = unknown.find("thinking.effort").unwrap();
            assert_eq!(got.group, GROUP_REJECTED);
            assert_eq!(
                got.reject_reason.as_deref(),
                Some(REJECT_METADATA_UNAVAILABLE)
            );
        }
    }

    #[test]
    fn codex_effort_is_model_library_owned_not_directly_writable() {
        let current = json!({});
        let mut md = metadata(128_000);
        md.thinking_efforts = vec!["low".into(), "high".into()];
        let mut suggestion = item("model_reasoning_effort", None, json!("high"));
        suggestion.source.reference = "docs/agents/codex/INDEX.md".into();
        let context = ValidationContext {
            agent_id: "codex",
            current: &current,
            metadata: Some(&md),
            tune_status: None,
        };
        let validation = validate_proposal(&proposal_for("codex", vec![suggestion]), &context);
        let got = validation.find("model_reasoning_effort").unwrap();
        assert_eq!(got.group, GROUP_MANUAL);
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_DENIED_KEY));
        assert!(!writable_keys("codex").any(|spec| spec.key_path == "model_reasoning_effort"));
    }

    // —— 8. 无操作项移出 ——

    #[test]
    fn noop_item_is_dropped() {
        let current = json!({ "thinking": { "enabled": true } });
        let v = validate_proposal(
            &proposal(vec![item(
                "thinking.enabled",
                Some(json!(true)),
                json!(true),
            )]),
            &ctx(&current, None, None),
        );
        let got = v.find("thinking.enabled").unwrap();
        assert_eq!(got.group, GROUP_REJECTED);
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_NOOP));
    }

    // —— 9. 陈旧快照 ——

    #[test]
    fn stale_current_is_rejected() {
        let current = json!({ "loop_control": { "compaction_max_attempts": 3 } });
        let v = validate_proposal(
            &proposal(vec![item(
                "loop_control.compaction_max_attempts",
                Some(json!(4)),
                json!(5),
            )]),
            &ctx(&current, None, None),
        );
        let got = v.find("loop_control.compaction_max_attempts").unwrap();
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_STALE_CURRENT));
    }

    // —— 10. fix 级的事实底座 ——

    #[test]
    fn fix_grade_without_metadata_is_rejected() {
        let current = json!({"model_context_window": 500_000});
        let mut it = item("model_context_window", Some(json!(500_000)), json!(80_000));
        it.grade = GRADE_FIX.into();
        it.source = metadata_source("context_window");
        let context = ValidationContext {
            agent_id: "codex",
            ..ctx(&current, None, None)
        };
        let v = validate_proposal(&proposal_for("codex", vec![it]), &context);
        assert_eq!(
            v.items[0].reject_reason.as_deref(),
            Some(REJECT_METADATA_UNAVAILABLE)
        );
    }

    #[test]
    fn fix_grade_with_metadata_can_change_user_value() {
        // codex 的 model_context_window 是「事实能唯一确定取值」的键
        // (Equal 绑定):配置写 500000,模型真实窗口 200000 → fix 级可改。
        let current = json!({ "model_context_window": 500000 });
        let md = metadata(200_000);
        let mut it = item("model_context_window", Some(json!(500000)), json!(200_000));
        it.grade = GRADE_FIX.to_string();
        it.source = metadata_source("context_window");
        let mut c = ctx(&current, Some(&md), None);
        c.agent_id = "codex";
        let v = validate_proposal(&proposal_for("codex", vec![it]), &c);
        let got = v.find("model_context_window").unwrap();
        assert_eq!(got.group, GROUP_ACTIONABLE, "{got:?}");
    }

    #[test]
    fn fix_grade_on_threshold_key_is_rejected() {
        // 阈值类键(AtMost):事实只给上界,给不出「该设多少」—— 拿上界
        // 当修正依据就是让模型编数,fix 级一律拒。
        let current = json!({ "loop_control": { "reserved_context_size": 500000 } });
        let md = metadata(200_000);
        let mut it = item(
            "loop_control.reserved_context_size",
            Some(json!(500000)),
            json!(150_000),
        );
        it.grade = GRADE_FIX.to_string();
        it.source = metadata_source("context_window");
        let v = validate_proposal(&proposal(vec![it]), &ctx(&current, Some(&md), None));
        let got = v.find("loop_control.reserved_context_size").unwrap();
        assert_eq!(
            got.reject_reason.as_deref(),
            Some(REJECT_READ_ONLY_THRESHOLD)
        );
    }

    #[test]
    fn fix_grade_proposal_conflicting_with_metadata_is_rejected() {
        // 提议值与事实不符(= 绑定键)→ metadata_mismatch。
        let current = json!({ "model_context_window": 500000 });
        let md = metadata(200_000);
        let mut it = item("model_context_window", Some(json!(500000)), json!(900_000));
        it.grade = GRADE_FIX.to_string();
        it.source = metadata_source("context_window");
        let mut c = ctx(&current, Some(&md), None);
        c.agent_id = "codex";
        let v = validate_proposal(&proposal_for("codex", vec![it]), &c);
        let got = v.find("model_context_window").unwrap();
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_METADATA_MISMATCH));
    }

    #[test]
    fn fix_grade_on_key_without_fact_base_is_rejected() {
        let current = json!({ "thinking": { "enabled": false } });
        let md = metadata(200_000);
        let mut it = item("thinking.enabled", Some(json!(false)), json!(true));
        it.grade = GRADE_FIX.to_string();
        it.source = metadata_source("context_window");
        let v = validate_proposal(&proposal(vec![it]), &ctx(&current, Some(&md), None));
        let got = v.find("thinking.enabled").unwrap();
        assert_eq!(
            got.reject_reason.as_deref(),
            Some(REJECT_METADATA_UNAVAILABLE)
        );
    }

    // —— 11. 规模闸 ——

    #[test]
    fn too_many_items_are_truncated() {
        // 超限 → 只处理前 N 条,其余丢弃(事件 / 卡片 / 审计的键名数组
        // 因此有上界);被丢弃的条数记在 `dropped` 里。
        let current = json!({});
        let items: Vec<ProposalItem> = (0..=MAX_PROPOSAL_ITEMS)
            .map(|_| item("thinking.enabled", None, json!(true)))
            .collect();
        let v = validate_proposal(&proposal(items), &ctx(&current, None, None));
        assert_eq!(v.items.len(), MAX_PROPOSAL_ITEMS);
        assert_eq!(v.dropped, 1);
    }

    #[test]
    fn overlong_key_path_is_rejected() {
        let current = json!({});
        let long = "a".repeat(MAX_KEY_PATH_LEN + 1);
        let v = validate_proposal(
            &proposal(vec![item(&long, None, json!(1))]),
            &ctx(&current, None, None),
        );
        let got = v.find(&long).unwrap();
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_KEY_PATH_TOO_LONG));
    }

    #[test]
    fn duplicate_key_path_is_rejected() {
        let current = json!({});
        let v = validate_proposal(
            &proposal(vec![
                item("thinking.enabled", None, json!(true)),
                item("thinking.enabled", None, json!(false)),
            ]),
            &ctx(&current, None, None),
        );
        let dups: Vec<_> = v
            .items
            .iter()
            .filter(|it| it.key_path == "thinking.enabled")
            .collect();
        assert_eq!(dups.len(), 2);
        assert_eq!(dups[1].reject_reason.as_deref(), Some(REJECT_DUPLICATE_KEY));
    }

    // —— 12. 敏感键 ——

    #[test]
    fn keys_marked_sensitive_are_rejected() {
        // 白名单键的敏感性由**显式标记**决定(不用「叶子名含 token」
        // 这类子串启发式 —— 那会把 token 计数误判成密钥)。
        let current = json!({});
        let specs = vec![ConfigKey {
            key_path: "api_key",
            kind: ValueKind::Enum(&["x"]),
            read_only: false,
            sensitive: true,
            builtin_equivalent: false,
            metadata_binding: MetadataBinding::None,
            thinking_effort_domain: false,
        }];
        let v = validate_proposal_with_keys(
            &proposal(vec![item("api_key", None, json!("x"))]),
            &ctx(&current, None, None),
            &specs,
        );
        let got = v.find("api_key").unwrap();
        assert_eq!(got.group, GROUP_REJECTED);
        assert_eq!(got.reject_reason.as_deref(), Some(REJECT_SENSITIVE_KEY));
    }

    #[test]
    fn doc_citations_do_not_make_compaction_thresholds_actionable() {
        for (agent_id, key, doc, value) in [
            (
                "codex",
                "model_auto_compact_token_limit",
                "INDEX.md",
                110_000,
            ),
            (
                KIMI,
                "loop_control.reserved_context_size",
                "INDEX.md",
                50_000,
            ),
            ("claude-code", "autoCompactWindow", "INDEX.md", 200_000),
            ("opencode", "compaction.reserved", "INDEX.md", 32_000),
        ] {
            let current = json!({});
            let mut suggestion = item(key, None, json!(value));
            suggestion.source.reference = format!("docs/agents/{agent_id}/{doc}");
            assert!(doc_ref_exists(agent_id, &suggestion.source.reference));
            let mut context = ctx(&current, None, None);
            context.agent_id = agent_id;
            let validation = validate_proposal(&proposal_for(agent_id, vec![suggestion]), &context);
            let result = validation.find(key).unwrap();
            assert_eq!(result.group, GROUP_REJECTED, "{agent_id}: {result:?}");
            assert_eq!(result.reject_reason.as_deref(), Some("read_only_threshold"));
        }
    }

    #[test]
    fn one_malformed_item_does_not_abort_the_whole_proposal() {
        // 契约:任一项不过即把该项移入 rejected,其余项照常进卡 ——
        // 一项缺出处不该让整份提案反序列化失败。
        let current = json!({});
        let mut bad = item("thinking.effort", None, json!("high"));
        bad.source = ProposalSource {
            kind: String::new(),
            reference: String::new(),
        };
        let v = validate_proposal(
            &proposal(vec![bad, item("thinking.enabled", None, json!(true))]),
            &ctx(&current, None, None),
        );
        let bad_item = v.find("thinking.effort").unwrap();
        assert_eq!(bad_item.group, GROUP_REJECTED);
        assert_eq!(
            bad_item.reject_reason.as_deref(),
            Some(REJECT_MISSING_SOURCE)
        );
        assert_eq!(v.find("thinking.enabled").unwrap().group, GROUP_ACTIONABLE);
    }

    // —— 13. 工具函数 ——

    #[test]
    fn value_at_reads_nested_path() {
        let cfg = json!({ "loop_control": { "reserved_context_size": 50000 } });
        assert_eq!(
            value_at(&cfg, "loop_control.reserved_context_size"),
            Some(json!(50000))
        );
        assert_eq!(value_at(&cfg, "loop_control.missing"), None);
        assert_eq!(value_at(&cfg, "nope.nope"), None);
    }

    #[test]
    fn key_path_to_nested_builds_nested_object() {
        let nested =
            key_path_to_nested("loop_control.reserved_context_size", json!(80000)).unwrap();
        assert_eq!(
            nested,
            json!({ "loop_control": { "reserved_context_size": 80000 } })
                .as_object()
                .unwrap()
                .clone()
        );
        assert!(key_path_to_nested("a..b", json!(1)).is_err());
        assert!(key_path_to_nested("", json!(1)).is_err());
    }

    #[test]
    fn values_equivalent_tolerates_numeric_string() {
        assert!(values_equivalent(&json!(50000), &json!("50000")));
        assert!(values_equivalent(&json!(50000), &json!(50000.0)));
        assert!(!values_equivalent(&json!(50000), &json!(80000)));
        assert!(!values_equivalent(&json!("a"), &json!("b")));
    }

    #[test]
    fn every_agent_has_a_non_empty_writable_table() {
        for agent in crate::agents::config::SUPPORTED_CONFIG_AGENTS {
            let mut specs = writable_keys(agent).peekable();
            assert!(specs.peek().is_some(), "{agent} 缺少可授权键白名单");
            for spec in specs {
                assert!(!spec.key_path.is_empty());
                assert!(!spec.key_path.contains(".."));
                assert!(!spec.key_path.ends_with('.'));
            }
        }
    }

    #[test]
    fn writable_keys_are_disjoint_from_denied_tables() {
        // 三张拒写表都要与白名单不相交(运行时闸在 `is_denied_key_path`,
        // 这里是纵深防御:白名单加键时若有手误,单测当场红,不必等运行期
        // 拒绝才暴露)。
        for agent in crate::agents::config::SUPPORTED_CONFIG_AGENTS {
            let patch = denied_patch_top_level_keys(agent);
            let identity = denied_model_identity_top_level_keys(agent);
            let identity_env = denied_model_identity_env_keys(agent);
            for spec in writable_keys(agent) {
                let segments: Vec<&str> = spec.key_path.split('.').collect();
                let head = segments[0];
                assert!(
                    !patch.iter().any(|d| d.eq_ignore_ascii_case(head)),
                    "{agent} 的可授权键 {} 命中执行/提权类拒写表",
                    spec.key_path
                );
                assert!(
                    !identity.iter().any(|d| d.eq_ignore_ascii_case(head)),
                    "{agent} 的可授权键 {} 命中模型身份类拒写表",
                    spec.key_path
                );
                // claude-code 的模型身份与危险变量在 `env` 子表内(顶层表
                // 挡不住):叶子名同样不得与这两张表相交。
                // 当前四家白名单里没有 `env.*` 可授权键,本分支恒不执行 ——
                // 作为将来放开 env 键时的纵深防御保留。
                if segments.len() >= 2 && head.eq_ignore_ascii_case("env") {
                    let leaf = segments[segments.len() - 1];
                    assert!(
                        !is_dangerous_env_key(leaf),
                        "{agent} 的可授权键 {} 命中危险环境变量表",
                        spec.key_path
                    );
                    assert!(
                        !identity_env.iter().any(|d| d.eq_ignore_ascii_case(leaf)),
                        "{agent} 的可授权键 {} 命中模型身份环境变量表",
                        spec.key_path
                    );
                }
            }
        }
    }

    /// 上一测试的三张表不是空断言:每张表里取一条真实条目,`is_denied_key_path`
    /// 必须真的拒(否则「不相交」可能只是因为表本身是空的)。
    #[test]
    fn denied_tables_are_non_empty_and_actually_reject() {
        // ① 执行/提权类顶层键(四家都至少有一条)
        for agent in crate::agents::config::SUPPORTED_CONFIG_AGENTS {
            let patch = denied_patch_top_level_keys(agent);
            assert!(!patch.is_empty(), "{agent} 的执行/提权类拒写表为空");
            assert!(
                is_denied_key_path(agent, patch[0]),
                "{agent} 的拒写条目 {} 未被 is_denied_key_path 拒绝",
                patch[0]
            );
        }
        // ② 模型身份类:claude-code 顶层有 `model`,env 子表有身份键
        assert!(!denied_model_identity_top_level_keys("claude-code").is_empty());
        assert!(
            is_denied_key_path("claude-code", "model"),
            "顶层模型身份键必须被拒"
        );
        let identity_env = denied_model_identity_env_keys("claude-code");
        assert!(!identity_env.is_empty(), "claude-code 应有身份类 env 键");
        assert!(
            is_denied_key_path("claude-code", &format!("env.{}", identity_env[0])),
            "env.<身份键> 必须被拒"
        );
        // ③ 危险环境变量表:`is_dangerous_env_key` 是唯一判定入口(表本身
        // 是 private,按代表性条目验语义而非表形状)。
        assert!(
            is_dangerous_env_key("NODE_OPTIONS"),
            "危险环境变量表必须拒 NODE_OPTIONS"
        );
        assert!(
            is_denied_key_path("claude-code", "env.NODE_OPTIONS"),
            "env.<危险变量> 必须被拒"
        );
    }
}
