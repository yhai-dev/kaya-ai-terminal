//! 运行中 Agent 实例级运行时配置契约(2026-10-29,spec
//! docs/superpowers/specs/2026-10-29-agent-runtime-config-design.md §4/§8):
//! Tauri-free 的配置类型、per-agent 枚举白名单与纯函数校验。
//!
//! 执行侧(写入前硬门槛、每 pane 单飞、四家原生适配)在
//! `src-tauri/src/agent_runtime/`,本模块只放「契约 + 校验」—— 两侧同源,
//! 前端弹窗的可选值也按同一张 per-agent 表投影。

use serde::{Deserialize, Serialize};

use crate::pty::interaction_watch::AgentUiStatus;

/// 实例级配置补丁:三字段各自可选(None = 本次不改该字段)。
///
/// wire:字段名 snake_case(model / thinking / permission),与前端
/// `RuntimeConfigChanges` 一一对应。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeConfigPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
}

/// **模型目标**:网关别名解析回目录里的 `(provider_id, model_id)`。
///
/// 别名 ≠ 模型 id(2026-10-30 最终评审 IMPORTANT 2):
/// - slug 可能带 **provider / 冲突后缀**(`deepseek-v4` → `deepseek-v4-2`),
///   拿 slug 当模型 id 去 picker 里找行**找不到**;
/// - 同一个模型 id 可能**跨 provider 重名**(两个供应商都有
///   `deepseek-v4`),只按模型 id 找行**有歧义**。
///
/// picker 的行用「provider 名 (模型 id)」标识 —— 所以目标要带
/// provider 与 model 两维,才能唯一定位到那一行。
///
/// `display` 是行的**精确锚点**(`provider_model_display` 口径:
/// 「provider 名 (模型 id)」),用它定位天然消歧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelTarget {
    /// 供应商 id(目录身份的一维)。
    pub provider_id: String,
    /// 目录里的模型 id(身份的另一维)。
    pub model_id: String,
    /// 供应商显示名(用户起的自由文本)。
    pub provider_name: String,
    /// picker 行的显示名(「provider 名 (模型 id)」)—— 精确锚点。
    pub display: String,
    /// 模型级**自定义显示名**(用户给模型起的名字);None = 用
    /// [`ModelTarget::display`]。
    ///
    /// 自定义显示名会**整条替换**行上的文字(实测 Kimi 的 `display_name`
    /// 是官方 UI 展示字段)—— 那时行上既没有模型 id 也没有 provider 名,
    /// 只有这一个锚点。
    pub display_name: Option<String>,
}

/// 可编辑字段(固定执行顺序:模型 → 思考强度 → Permission)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeConfigField {
    Model,
    Thinking,
    Permission,
}

/// 原生拒绝给出的当前模型能力；只含已校验的别名与枚举，不含终端原文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeCapabilityEvidence {
    pub model_alias: String,
    pub available_values: Vec<String>,
}

/// 单字段失败:字段 + 固定错误码 + 可选的结构化能力证据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeFieldFailure {
    pub field: RuntimeConfigField,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<RuntimeCapabilityEvidence>,
}

/// 一次执行的逐字段结果 + 当前真实状态。
///
/// `status` 是**已观察到**的真实状态(watcher / picker 证据),不是「我们
/// 以为写进去了」;未核验的字段进 `failed`,不伪报成功(spec §7)。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuntimeConfigOutcome {
    #[serde(default)]
    pub applied: Vec<RuntimeConfigField>,
    #[serde(default)]
    pub failed: Vec<RuntimeFieldFailure>,
    #[serde(default)]
    pub status: AgentUiStatus,
}

/// 固定错误码(spec §8):前端按码分类(保持待生效 / 作废 / 可见错误)。
///
/// 码字面量不许随意改 —— 前端 `src/lib/agentRuntimeConfig.ts` 的分类表
/// 按精确字符串匹配(`not_idle` / `waiting` / `busy` 保持待生效,
/// `instance_changed` 作废旧意图)。
pub const RUNTIME_ERR_NOT_IDLE: &str = "agent_runtime_not_idle";
pub const RUNTIME_ERR_WAITING: &str = "agent_runtime_waiting";
pub const RUNTIME_ERR_BUSY: &str = "agent_runtime_busy";
pub const RUNTIME_ERR_INSTANCE_CHANGED: &str = "agent_runtime_instance_changed";
pub const RUNTIME_ERR_UNSUPPORTED: &str = "agent_runtime_unsupported";
pub const RUNTIME_ERR_VERIFY_FAILED: &str = "agent_runtime_verify_failed";
/// 字段值非法(长度 / 字符集 / 不在 per-agent 枚举内)。
pub const RUNTIME_ERR_INVALID_VALUE: &str = "agent_runtime_invalid_value";
/// 上一个字段的 picker 没关干净 —— 后续字段**没有执行**(显式失败)。
///
/// 与 `verify_failed` 分开:「没生效」可以重试,「没执行」必须先让用户
/// 把残留的选择器关掉(前端按可见错误处理,用户处理后可以重试)。
pub const RUNTIME_ERR_CLEANUP_FAILED: &str = "agent_runtime_cleanup_failed";

/// 模型别名最大字节数(trim 后)。
pub const RUNTIME_MODEL_ALIAS_MAX_BYTES: usize = 200;

/// 某 agent 声明的运行时可编辑取值集合(数据层)。
///
/// **per-agent,不是全局统一词表** —— spec §4.3:不把不同产品的模式强行
/// 统一成一个语义。新增第五家 agent = 往这张表加数据,校验轨道不动
/// (与 `agents/config_optimize.rs::writable_keys` 同款纪律)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeFieldOptions {
    /// 思考档位闭集(小写)。
    pub thinking: &'static [&'static str],
    /// Permission 模式闭集(小写、空格分词)。
    ///
    /// 取值与状态栏 `AgentUiStatus.permission` 的规范化原文同形
    /// ("never ask" / "accept edits" / "build"…),便于 Task 3 逐字段
    /// 核验时直接比对,不必再造一张映射表。
    pub permission: &'static [&'static str],
}

/// per-agent 可选值表的**单一来源**:`data/runtime_field_options.json`
/// (Rust `include_str!` + TS `import` 共读同一文件 —— 改表只动 JSON,
/// 双端零漂移;与 `data/remember_loose.json` 同款纪律)。
///
/// 2026-10-30(review I3):此前 Rust 与 TS 各存一张字面表,改一侧忘另一侧
/// 就漂移 —— Kimi 的 Permission 闭集已真实漂移过(Rust 仍含 `plan`,TS 已
/// 按 2026-10-30 真机验收删掉),而两侧的「漂移锁」只与各自硬编码期望
/// 比对,互相比对不到,漂移不会被任何测试发现。
///
/// 表内的**产品语义**(spec §4.3,per-agent 不是全局统一词表):
/// - Claude Code:effort 词表不含 `minimal`(官方词表);Permission 四态
///   (Manual / Accept Edits / Plan / Auto)。
/// - Kimi Code:思考档位 = minimal/low/medium/high/xhigh/max(不含 Codex
///   专用的 ultra);Permission **三态**(Manual / Ask When Needed / Never Ask)
///   —— 没有 Plan(2026-10-30 真机验收:Kimi Code 2.4.0 的 `/permission`
///   picker 只有这三项,`/plan on|off` 真机上不生效 ⇒ fail-closed,不提供)。
/// - OpenCode:Permission 只有 Build / Plan 两态;思考档位同 Kimi,不含 ultra。
/// - Codex:Permission 取 `/permissions` 的 Auto / Read Only preset —— 其余
///   preset 未在真机核实前不声明(不声明 = 后端拒收,不是静默放行)。
#[derive(serde::Deserialize)]
struct RuntimeFieldOptionsRow {
    thinking: Vec<String>,
    permission: Vec<String>,
}

fn field_options_table() -> &'static std::collections::BTreeMap<&'static str, RuntimeFieldOptions> {
    static TABLE: std::sync::OnceLock<
        std::collections::BTreeMap<&'static str, RuntimeFieldOptions>,
    > = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let raw: std::collections::BTreeMap<String, RuntimeFieldOptionsRow> =
            serde_json::from_str(include_str!("../../data/runtime_field_options.json"))
                .expect("data/runtime_field_options.json 必须是合法 JSON");
        raw.into_iter()
            .map(|(agent, row)| {
                let leak = |values: Vec<String>| -> &'static [&'static str] {
                    Vec::leak(
                        values
                            .into_iter()
                            .map(|v| -> &'static str {
                                Box::leak(v.into_boxed_str()) as &'static str
                            })
                            .collect::<Vec<&'static str>>(),
                    )
                };
                (
                    Box::leak(agent.into_boxed_str()) as &'static str,
                    RuntimeFieldOptions {
                        thinking: leak(row.thinking),
                        permission: leak(row.permission),
                    },
                )
            })
            .collect()
    })
}

/// agent id → 声明的可选值;未声明 = 该 agent 没有可靠的实例级控制面
/// (fail-closed,不是「放开」)。
pub fn runtime_field_options(agent_id: &str) -> Option<RuntimeFieldOptions> {
    field_options_table().get(agent_id).copied()
}

/// 模型别名归一:trim 后必须 1..=200 字节、单行、无控制字符。
///
/// 大小写原样保留 —— 模型别名大小写敏感。
///
/// 控制字符在**原值**上判(不是 trim 后):trailing `\r` 也是控制字符,
/// 静默 trim 掉等于「把带控制符的输入当成干净值」—— 别名会进 TUI
/// 选择器,控制字符等于给了注入口,一律拒。
///
/// U+2028 / U+2029(Unicode 行/段分隔符)一并显式拒:它们的 General_Category
/// 是 Zl / Zp,**不是** Cc,所以 `char::is_control` 判不到 —— 但它们同样
/// 破坏「单行」约束(内嵌时会被当成合法别名放行,尾随时还会被 `trim()`
/// 当空白静默洗掉)。
fn normalize_model_alias(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) || contains_line_separator(raw) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > RUNTIME_MODEL_ALIAS_MAX_BYTES {
        return None;
    }
    Some(trimmed.to_string())
}

/// 原值是否含 Unicode 行 / 段分隔符(U+2028 / U+2029)。
///
/// 这两个字符**不是**控制字符(`char::is_control` 只覆盖 General_Category=Cc),
/// 但对「单行」约束等价于换行 —— 且它们是 Unicode White_Space,尾随时会被
/// `trim()` 静默吃掉,内嵌时会被原样带进 TUI 选择器。
fn contains_line_separator(raw: &str) -> bool {
    raw.contains('\u{2028}') || raw.contains('\u{2029}')
}

/// 枚举值归一:trim + 小写 + 分隔符统一成空格 + 折叠连续空格。
///
/// `never_ask` / `never-ask` / `Never  Ask` → `never ask` —— 归一后仍必须
/// 落在该 agent 的声明枚举内,不会因此放宽可选值。
fn normalize_enum_value(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c == '-' || c == '_' { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// 归一 + 校验:把用户输入折成可执行的目标值。
///
/// - 模型别名:trim 后 1..=200 字节、单行、无控制字符;
/// - 思考档位 / Permission:归一后必须落在**该 agent** 的声明枚举内
///   (per-agent,不跨产品统一语义)。
///
/// 失败返回 `agent_runtime_invalid_value:<field>` —— 零内容:不回显用户
/// 输入的值(字段名足够定位,日志不留用户内容)。
pub fn normalize_runtime_patch(
    agent_id: &str,
    patch: &RuntimeConfigPatch,
) -> Result<RuntimeConfigPatch, String> {
    let Some(options) = runtime_field_options(agent_id) else {
        // 未声明控制面的 agent:不支持,不是「什么都能改」。
        return Err(RUNTIME_ERR_UNSUPPORTED.to_string());
    };
    if patch.model.is_none() && patch.thinking.is_none() && patch.permission.is_none() {
        return Err(format!("{RUNTIME_ERR_INVALID_VALUE}:patch"));
    }
    let model = match &patch.model {
        Some(raw) => Some(
            normalize_model_alias(raw)
                .ok_or_else(|| format!("{RUNTIME_ERR_INVALID_VALUE}:model"))?,
        ),
        None => None,
    };
    let thinking = match &patch.thinking {
        Some(raw) => {
            let value = normalize_enum_value(raw);
            if !options.thinking.contains(&value.as_str()) {
                return Err(format!("{RUNTIME_ERR_INVALID_VALUE}:thinking"));
            }
            Some(value)
        }
        None => None,
    };
    let permission = match &patch.permission {
        Some(raw) => {
            let value = normalize_enum_value(raw);
            if !options.permission.contains(&value.as_str()) {
                return Err(format!("{RUNTIME_ERR_INVALID_VALUE}:permission"));
            }
            Some(value)
        }
        None => None,
    };
    Ok(RuntimeConfigPatch {
        model,
        thinking,
        permission,
    })
}

/// 纯校验(归一后不外抛细节);执行侧用 [`normalize_runtime_patch`] 拿目标值。
pub fn validate_runtime_patch(agent_id: &str, patch: &RuntimeConfigPatch) -> Result<(), String> {
    normalize_runtime_patch(agent_id, patch).map(|_| ())
}

impl RuntimeConfigPatch {
    /// 本次请求的字段(固定顺序:模型 → 思考强度 → Permission)。
    ///
    /// 顺序是 spec §5.2 的硬要求 —— 切模型会重置思考档位,必须先切模型
    /// 再设档位。
    pub fn requested(&self) -> Vec<(RuntimeConfigField, String)> {
        let mut out = Vec::new();
        if let Some(value) = &self.model {
            out.push((RuntimeConfigField::Model, value.clone()));
        }
        if let Some(value) = &self.thinking {
            out.push((RuntimeConfigField::Thinking, value.clone()));
        }
        if let Some(value) = &self.permission {
            out.push((RuntimeConfigField::Permission, value.clone()));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch_of(
        model: Option<&str>,
        thinking: Option<&str>,
        permission: Option<&str>,
    ) -> RuntimeConfigPatch {
        RuntimeConfigPatch {
            model: model.map(str::to_string),
            thinking: thinking.map(str::to_string),
            permission: permission.map(str::to_string),
        }
    }

    /// brief 的基准用例:控制字符 + 未知 permission 一律拒。
    #[test]
    fn rejects_unknown_permission_and_control_chars() {
        let patch = RuntimeConfigPatch {
            model: Some("kaya/a\r".into()),
            thinking: None,
            permission: Some("everything".into()),
        };
        assert!(validate_runtime_patch("kimi-code", &patch).is_err());
    }

    /// 未知 permission:值不在该 agent 的声明枚举内 → 拒。
    #[test]
    fn rejects_permission_outside_declared_enum() {
        let patch = patch_of(None, None, Some("everything"));
        let err = validate_runtime_patch("kimi-code", &patch).unwrap_err();
        assert_eq!(err, "agent_runtime_invalid_value:permission");
    }

    /// 模型别名带控制字符 → 拒(别名会进 TUI 选择器,不能带注入口)。
    #[test]
    fn rejects_model_alias_with_control_chars() {
        for raw in ["kaya/a\r", "kaya/a\n", "kaya/a\t", "kaya/\u{7}"] {
            let patch = patch_of(Some(raw), None, None);
            let err = validate_runtime_patch("kimi-code", &patch).unwrap_err();
            assert_eq!(err, "agent_runtime_invalid_value:model", "raw={raw:?}");
        }
    }

    /// U+2028 / U+2029 回归:Unicode 行/段分隔符**不是**控制字符
    /// (`char::is_control` 只覆盖 General_Category=Cc),但同样破坏
    /// 「单行」约束 —— 内嵌时会被当成合法别名放行,尾随时还会被 `trim()`
    /// 静默洗掉。一律显式拒。
    #[test]
    fn rejects_model_alias_with_unicode_line_separators() {
        for raw in [
            "kaya/a\u{2028}b",
            "kaya/a\u{2029}b",
            "kaya/a\u{2028}",
            "kaya/a\u{2029}",
            "\u{2028}kaya/a",
        ] {
            let patch = patch_of(Some(raw), None, None);
            let err = validate_runtime_patch("kimi-code", &patch).unwrap_err();
            assert_eq!(err, "agent_runtime_invalid_value:model", "raw={raw:?}");
        }
    }

    /// 模型别名长度:trim 后 1..=200 字节。
    #[test]
    fn enforces_model_alias_length_bounds() {
        assert!(validate_runtime_patch("kimi-code", &patch_of(Some("k"), None, None)).is_ok());
        let ok = "a".repeat(RUNTIME_MODEL_ALIAS_MAX_BYTES);
        assert!(validate_runtime_patch("kimi-code", &patch_of(Some(&ok), None, None)).is_ok());
        let too_long = "a".repeat(RUNTIME_MODEL_ALIAS_MAX_BYTES + 1);
        let err = validate_runtime_patch("kimi-code", &patch_of(Some(&too_long), None, None))
            .unwrap_err();
        assert_eq!(err, "agent_runtime_invalid_value:model");
        // 空串(trim 后)同样拒。
        assert!(validate_runtime_patch("kimi-code", &patch_of(Some("   "), None, None)).is_err());
    }

    /// 别名 trim 后生效:首尾空白不算长度,也不算内容。
    #[test]
    fn trims_model_alias_before_validating() {
        let patch = patch_of(Some("  kaya/deepseek-v4  "), None, None);
        let normalized = normalize_runtime_patch("kimi-code", &patch).unwrap();
        assert_eq!(normalized.model.as_deref(), Some("kaya/deepseek-v4"));
    }

    /// 可选值闭集表的**内容**锁定(2026-10-30 review I3)。
    ///
    /// 表的单一来源是 `data/runtime_field_options.json`(Rust 与 TS 共读),
    /// 但「改表」是一次**产品语义**变更 —— 必须同时改两端各自的这份锁定
    /// 期望(TS 侧:`AgentRuntimeConfigDialog.test.tsx` 的漂移锁)。两侧都
    /// 锁住同一组值,单边改动必然被 CI 抓到。
    #[test]
    fn field_options_table_contents_are_pinned() {
        let opts = |agent: &str| runtime_field_options(agent).expect("agent 必须声明闭集");
        assert_eq!(
            opts("claude-code").thinking,
            &["low", "medium", "high", "xhigh", "max", "auto"]
        );
        assert_eq!(
            opts("claude-code").permission,
            &["manual", "accept edits", "plan", "auto"]
        );
        assert_eq!(
            opts("kimi-code").thinking,
            &["minimal", "low", "medium", "high", "xhigh", "max"]
        );
        // Kimi 没有 plan(2026-10-30 真机验收:Kimi Code 2.4.0 的
        // `/permission` picker 只有三项,`/plan on|off` 真机上不生效)。
        assert_eq!(
            opts("kimi-code").permission,
            &["manual", "ask when needed", "never ask"]
        );
        assert_eq!(opts("opencode").permission, &["build", "plan"]);
        assert_eq!(
            opts("codex").thinking,
            &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"]
        );
        assert_eq!(opts("codex").permission, &["auto", "read only"]);
        // 未声明控制面的 agent → None(fail-closed,不是「放开」)。
        assert!(runtime_field_options("some-other-agent").is_none());
    }

    /// 枚举是 per-agent:Build 只对 opencode 合法,Never Ask 只对 kimi 合法。
    #[test]
    fn permission_enum_is_per_agent() {
        assert!(validate_runtime_patch("opencode", &patch_of(None, None, Some("build"))).is_ok());
        assert!(validate_runtime_patch("kimi-code", &patch_of(None, None, Some("build"))).is_err());
        assert!(
            validate_runtime_patch("kimi-code", &patch_of(None, None, Some("never ask"))).is_ok()
        );
        assert!(
            validate_runtime_patch("opencode", &patch_of(None, None, Some("never ask"))).is_err()
        );
    }

    /// 思考档位同样是 per-agent:`minimal` 不写给 Claude(官方词表)。
    #[test]
    fn thinking_enum_is_per_agent() {
        assert!(
            validate_runtime_patch("kimi-code", &patch_of(None, Some("minimal"), None)).is_ok()
        );
        assert!(
            validate_runtime_patch("claude-code", &patch_of(None, Some("minimal"), None)).is_err()
        );
        assert!(
            validate_runtime_patch("claude-code", &patch_of(None, Some("xhigh"), None)).is_ok()
        );
    }

    /// 归一:大小写 / 分隔符差异归一后仍必须落在声明枚举内。
    #[test]
    fn normalizes_enum_values() {
        let patch = patch_of(None, Some("HIGH"), Some("Never_Ask"));
        let normalized = normalize_runtime_patch("kimi-code", &patch).unwrap();
        assert_eq!(normalized.thinking.as_deref(), Some("high"));
        assert_eq!(normalized.permission.as_deref(), Some("never ask"));
    }

    /// 归一不放过枚举外的值(归一不是「宽松接受」)。
    #[test]
    fn normalization_still_rejects_unknown_values() {
        let patch = patch_of(None, Some("turbo"), Some("accept-edits"));
        assert!(validate_runtime_patch("kimi-code", &patch).is_err());
        assert!(
            validate_runtime_patch("claude-code", &patch_of(None, None, Some("accept-edits")))
                .is_ok()
        );
    }

    /// 未声明控制面的 agent → unsupported(fail-closed)。
    #[test]
    fn unknown_agent_is_unsupported() {
        let patch = patch_of(Some("kaya/a"), None, None);
        let err = validate_runtime_patch("some-other-agent", &patch).unwrap_err();
        assert_eq!(err, "agent_runtime_unsupported");
    }

    /// 空补丁 → 拒(没有可执行的字段,别报「成功」)。
    #[test]
    fn empty_patch_is_rejected() {
        let err = validate_runtime_patch("kimi-code", &patch_of(None, None, None)).unwrap_err();
        assert_eq!(err, "agent_runtime_invalid_value:patch");
    }

    /// 执行顺序固定:模型 → 思考 → Permission。
    #[test]
    fn requested_fields_keep_fixed_order() {
        let patch = patch_of(Some("kaya/a"), Some("high"), Some("plan"));
        let fields: Vec<RuntimeConfigField> = patch
            .requested()
            .into_iter()
            .map(|(field, _)| field)
            .collect();
        assert_eq!(
            fields,
            vec![
                RuntimeConfigField::Model,
                RuntimeConfigField::Thinking,
                RuntimeConfigField::Permission
            ]
        );
    }

    /// wire 形状:字段名 snake_case,None 字段不上 wire。
    #[test]
    fn wire_shape_is_snake_case_and_omits_none() {
        let patch = patch_of(Some("kaya/a"), None, None);
        let json = serde_json::to_value(&patch).unwrap();
        assert_eq!(json["model"], "kaya/a");
        assert!(json.get("thinking").is_none());
        assert!(json.get("permission").is_none());

        let outcome = RuntimeConfigOutcome {
            applied: vec![RuntimeConfigField::Model],
            failed: vec![RuntimeFieldFailure {
                field: RuntimeConfigField::Thinking,
                code: "agent_runtime_unsupported".to_string(),
                evidence: None,
            }],
            status: AgentUiStatus::default(),
        };
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["applied"][0], "model");
        assert_eq!(json["failed"][0]["field"], "thinking");
        assert_eq!(json["failed"][0]["code"], "agent_runtime_unsupported");
        assert!(json["failed"][0].get("evidence").is_none());

        let legacy: RuntimeFieldFailure = serde_json::from_value(serde_json::json!({
            "field": "thinking", "code": "agent_runtime_unsupported"
        }))
        .unwrap();
        assert_eq!(legacy.evidence, None);
        let with_evidence: RuntimeFieldFailure = serde_json::from_value(serde_json::json!({
            "field": "thinking",
            "code": "agent_runtime_unsupported",
            "evidence": {
                "model_alias": "kaya/deepseek-v4-1-flash",
                "available_values": ["low", "medium", "high", "xhigh"]
            }
        }))
        .unwrap();
        assert_eq!(
            with_evidence.evidence,
            Some(RuntimeCapabilityEvidence {
                model_alias: "kaya/deepseek-v4-1-flash".into(),
                available_values: vec![
                    "low".into(),
                    "medium".into(),
                    "high".into(),
                    "xhigh".into()
                ],
            })
        );
    }

    /// 反序列化:前端只回传改过的字段,缺席字段 = None(不得报错)。
    #[test]
    fn deserializes_partial_patch_from_wire() {
        let patch: RuntimeConfigPatch =
            serde_json::from_str(r#"{"model":"kaya/a","thinking":"high"}"#).unwrap();
        assert_eq!(patch.model.as_deref(), Some("kaya/a"));
        assert_eq!(patch.thinking.as_deref(), Some("high"));
        assert_eq!(patch.permission, None);

        let outcome: RuntimeConfigOutcome =
            serde_json::from_str(r#"{"applied":["model"],"failed":[]}"#).unwrap();
        assert_eq!(outcome.applied, vec![RuntimeConfigField::Model]);
        assert!(outcome.failed.is_empty());
        assert!(outcome.status.is_empty());
    }
}
