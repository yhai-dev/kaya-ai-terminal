//! 协议字段上下文与动作矩阵(2026-10-26 Task 2)。
//!
//! 设计:`docs/superpowers/specs/2026-10-26-gateway-privacy-agent-compatibility-design.md`
//! §5(协议字段分类)/§6(动作矩阵)。
//!
//! 本模块是**生产唯一动作表**:令牌化引擎(`gateway::tokenize`)不再自己
//! 按档位猜「这条命中要不要改写」,而是把「类别 + 候选文本 + 字段上下文 +
//! 档位」交给 [`decide_action`] 裁决。字段上下文由协议 walker
//! (`gateway::pipeline::fields`)产出 —— 它知道每个字符串落在哪个协议
//! 字段(散文 / 代码或工具载荷 / 工具结果 / 协议元数据 / 内联媒体 /
//! 未知),以及消息 role 与媒体声明。
//!
//! 隐私口径:本模块**不持有任何原文**;`decision_reason` 是固定短码,
//! 不含候选文本,只进本地隐私明细通道(spec §10)。

use crate::llm::scrub::{cn_id_check_char, ScrubLevel};
use chrono::NaiveDate;
use std::ops::RangeInclusive;
use std::sync::LazyLock;

/// 内容类型(spec §5.1):字符串落在协议里的哪一类字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContentKind {
    /// 自然语言散文(用户消息、助手回复、system 提示)。
    Prose,
    /// 代码或工具载荷(工具调用入参、函数参数)。
    CodeOrToolPayload,
    /// 工具执行结果(工具输出正文)。
    ToolResult,
    /// 协议元数据(id / type / name / tool_call_id 等结构字段)。
    ProtocolMetadata,
    /// 不满足历史保真条件的带签名 thinking 正文(如异常结构):需要
    /// 脱敏时必须拒绝。合法 assistant 历史正文由 walker 直接保留。
    SignedThinking,
    /// 内联媒体载荷(图片 / 文件 carrier)。
    InlineMedia,
    /// 已知请求中的未知字段:保持相对保守的旧档位语义。
    #[default]
    Unknown,
}

/// 命中置信度(spec §6.1):规则命中本身的把握程度,与「在哪种字段里」正交。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MatchConfidence {
    /// 厂商固定前缀 key、JWT、PEM、既有具名 secret 规则、用户显式令牌表。
    #[default]
    NamedSecret,
    /// 通过数值校验的 PII(校验位 / Luhn 合法且未被排除项排除)。
    ValidatedPii,
    /// 仅形态匹配的 PII(普通 email / phone-cn / 未通过校验的数字串)。
    PatternPii,
    /// 高熵兜底(entropy-string)。
    Heuristic,
}

/// 动作(spec §6.2):裁决结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// 改写为令牌(内容寻址,可逆)。
    Tokenized,
    /// 观察但不改写(记一条 Warned 命中,便于统计与诊断)。
    Warned,
    /// 原样保留(不记命中)。
    Preserved,
}

/// 显式媒体声明的问题；缺少全部声明由媒体检查器另判 Unsupported。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaDeclarationIssue {
    Invalid,
    Unsupported,
}

/// 字段上下文(spec §5.1)。
///
/// `json_path` 只用于本地隐私明细(含协议字段名与数组下标);聚合统计只
/// 用 `content_kind`,不聚合原文或完整路径。媒体字段携带首个声明、所有
/// 声明是否异常/冲突/不支持,以及当前精确载体是否允许音频,供媒体校验消费。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FieldContext {
    pub json_path: String,
    pub content_kind: ContentKind,
    pub role: Option<String>,
    pub media_type: Option<String>,
    pub media_declaration_issue: Option<MediaDeclarationIssue>,
    pub allow_audio: bool,
}

impl FieldContext {
    /// 未知上下文:旧的无上下文入口(`tokenize_scoped`)一律用它,
    /// 语义等同「按旧档位语义处理」。
    pub fn unknown() -> Self {
        Self::default()
    }

    /// 是否为未知字段(未命中任何已知协议映射)。
    pub fn is_unknown(&self) -> bool {
        self.content_kind == ContentKind::Unknown
    }
}

// ─── Task 4(2026-10-26,spec §9)数值谓词与公开夹具 ───────────────────────
//
// 窄谓词只服务网关动作层,共享 Chat scrub 的正则与算法(`is_valid_cn_id`
// 等)一字不动;校验算法复用 scrub 的单一来源(`cn_id_check_char`)。

/// 公开支付测试卡精确常量集合(spec §9.1;数值逐字取自 task-4-brief.md,
/// 由脚本提取注入,防长数字串转录错误)。
pub(crate) const PUBLIC_PAYMENT_TEST_CARDS: [&str; 4] = [
    "4242424242424242",
    "5555555555554444",
    "378282246310005",
    "6200000000000005",
];

/// epoch-ms 排除窗口(spec §9.1):固定范围,避免无界「合理时间」解释。
/// 毫秒数由 chrono 从日期字面量推导,不手工转录长数字。
static EPOCH_MS_RANGE: LazyLock<RangeInclusive<i64>> = LazyLock::new(|| {
    let lo = NaiveDate::from_ymd_opt(2001, 1, 1)
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .expect("常量日期合法")
        .and_utc()
        .timestamp_millis();
    let hi = NaiveDate::from_ymd_opt(2035, 12, 31)
        .and_then(|d| d.and_hms_milli_opt(23, 59, 59, 999))
        .expect("常量日期合法")
        .and_utc()
        .timestamp_millis();
    lo..=hi
});

/// 纯 13 位数字且落在固定 Unix 毫秒范围(spec §9.1)。带分隔符或非纯数字
/// 的候选不享受 epoch 排除(保持原形态按其它规则裁决)。
pub fn is_epoch_ms_13(candidate: &str) -> bool {
    if candidate.len() != 13 || !candidate.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(ms) = candidate.parse::<i64>() else {
        return false;
    };
    EPOCH_MS_RANGE.contains(&ms)
}

/// 18 位身份证:GB11643 校验位(复用共享算法 `cn_id_check_char`,X/x 均可)
/// + 第 7–14 位必须是合法日历日期(spec §9.2)。不修改共享
///   `is_valid_cn_id`(它不做日期门,且有其它消费方)。
pub fn is_validated_cn_id(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    if bytes.len() != 18
        || !bytes[..17].iter().all(u8::is_ascii_digit)
        || !(bytes[17].is_ascii_digit() || bytes[17] == b'X' || bytes[17] == b'x')
    {
        return false;
    }
    if !(bytes[17] as char).eq_ignore_ascii_case(&cn_id_check_char(&bytes[..17])) {
        return false;
    }
    // 前 17 位已确认全数字,直接按位折算年月日。
    let num = |lo: usize, hi: usize| -> i32 {
        bytes[lo..hi]
            .iter()
            .fold(0i32, |acc, b| acc * 10 + (b - b'0') as i32)
    };
    NaiveDate::from_ymd_opt(num(6, 10), num(10, 12) as u32, num(12, 14) as u32).is_some()
}

/// 官方公开夹具(精确常量集合,无模糊匹配;spec §6.2 补充约束 / §9)。
///
/// - credit-card:剥分隔符后与公开支付测试卡常量逐字比对。
/// - email:末个 `@` 后域名小写,精确等于 RFC 保留域
///   (example.com/net/org)或以 .invalid/.test/.example 结尾。
/// - aws-access-key / entropy-string:仅 AWS IAM 文档中的同一个完整公开
///   access key ID,防跨规则重复改写;相似形态不豁免。
/// - 其它类别(含用户显式令牌表 user-token)恒 false:显式令牌永远
///   不被豁免。
pub fn is_public_fixture(category: &str, candidate: &str) -> bool {
    match category {
        "credit-card" => {
            let digits: String = candidate.chars().filter(|c| c.is_ascii_digit()).collect();
            PUBLIC_PAYMENT_TEST_CARDS.contains(&digits.as_str())
        }
        // AWS IAM 官方文档公开示例,精确 access key ID;不扩到 secret key 或相似形态。
        // https://docs.aws.amazon.com/IAM/latest/UserGuide/id_credentials_access-keys.html
        "aws-access-key" | "entropy-string" => candidate == "AKIAIOSFODNN7EXAMPLE",
        // Codex 工具 schema 描述中的固定文档占位符，精确字面量豁免，防无秘钥请求误令牌化。
        "url-credentials" => candidate == "plugin://<plugin-name>@",
        "email" => {
            let Some((_, domain)) = candidate.rsplit_once('@') else {
                return false;
            };
            let d = domain.to_ascii_lowercase();
            matches!(d.as_str(), "example.com" | "example.net" | "example.org")
                || d.ends_with(".invalid")
                || d.ends_with(".test")
                || d.ends_with(".example")
        }
        _ => false,
    }
}

/// 命中类别的置信度归类(spec §6.1)。
///
/// `candidate` 是命中原文,参与数值判定:id-cn 走校验位 + 日期双门
/// (`is_validated_cn_id`);credit-card 的命中**已经过共享 scrub 的 Luhn
/// 后过滤**,再排除 epoch-ms 与公开测试卡两类误伤项(归 PatternPii,
/// 不按已校验 PII 计);email / phone-cn 仅形态匹配,恒 PatternPii。
pub fn confidence_of(category: &str, candidate: &str) -> MatchConfidence {
    match category {
        "entropy-string" => MatchConfidence::Heuristic,
        "credit-card" => {
            if is_epoch_ms_13(candidate) || is_public_fixture(category, candidate) {
                MatchConfidence::PatternPii
            } else {
                MatchConfidence::ValidatedPii
            }
        }
        "id-cn" => {
            if is_validated_cn_id(candidate) {
                MatchConfidence::ValidatedPii
            } else {
                MatchConfidence::PatternPii
            }
        }
        "email" | "phone-cn" => MatchConfidence::PatternPii,
        // 其余全是 secret 类(厂商前缀 key / JWT / PEM / 用户令牌表)。
        _ => MatchConfidence::NamedSecret,
    }
}

/// 动作裁决(spec §6.2):生产唯一动作表。
pub fn decide_action(
    category: &str,
    candidate: &str,
    context: &FieldContext,
    level: ScrubLevel,
) -> Action {
    decide_action_with_reason(category, candidate, context, level).0
}

/// 动作裁决 + 决策短码(短码不含原文,只进本地隐私明细)。
pub fn decide_action_with_reason(
    category: &str,
    candidate: &str,
    context: &FieldContext,
    level: ScrubLevel,
) -> (Action, &'static str) {
    if candidate.is_empty() {
        return (Action::Preserved, "empty_candidate_preserved");
    }
    // 公开夹具豁免优先于置信度矩阵(spec §6.2 补充约束 / §9.3):精确常量
    // 集合,不泛化;用户显式令牌表(user-token)永不豁免。
    if is_public_fixture(category, candidate) {
        return (Action::Preserved, "public_fixture_preserved");
    }
    // epoch-ms 排除(spec §9.1):13 位毫秒时间戳是常见误伤,全档全字段
    // 不令牌化,记 Warned 便于统计。
    if category == "credit-card" && is_epoch_ms_13(candidate) {
        return (Action::Warned, "epoch_ms_excluded");
    }
    let confidence = confidence_of(category, candidate);
    match confidence {
        // NamedSecret:除前方精确公开夹具外全场景令牌化 —— 技术字段与协议
        // 元数据都**不是**具名 secret 的绕过面(spec §6.2 补充约束)。
        MatchConfidence::NamedSecret => (Action::Tokenized, "named_secret_tokenized"),
        MatchConfidence::ValidatedPii => match context.content_kind {
            ContentKind::ProtocolMetadata => (Action::Preserved, "protocol_metadata_preserved"),
            ContentKind::InlineMedia => (Action::Preserved, "inline_media_preserved"),
            ContentKind::CodeOrToolPayload => match level {
                ScrubLevel::Minimal => (Action::Preserved, "minimal_pii_skipped"),
                _ => (Action::Tokenized, "tool_payload_validated_pii_tokenized"),
            },
            ContentKind::ToolResult => match level {
                ScrubLevel::Minimal => (Action::Preserved, "minimal_pii_skipped"),
                _ => (Action::Tokenized, "tool_result_validated_pii_tokenized"),
            },
            ContentKind::Prose | ContentKind::SignedThinking => match level {
                ScrubLevel::Minimal => (Action::Preserved, "minimal_pii_skipped"),
                _ => (Action::Tokenized, "prose_validated_pii_tokenized"),
            },
            ContentKind::Unknown => match level {
                ScrubLevel::Minimal => (Action::Preserved, "minimal_pii_skipped"),
                _ => (Action::Tokenized, "unknown_validated_pii_tokenized"),
            },
        },
        MatchConfidence::PatternPii => match context.content_kind {
            ContentKind::ProtocolMetadata => (Action::Preserved, "protocol_metadata_preserved"),
            ContentKind::InlineMedia => (Action::Preserved, "inline_media_preserved"),
            // 技术字段:观察但不改写(有意取舍 —— 真 email / phone 出现在
            // 代码或工具结果里时,可由用户显式令牌表保护)。
            ContentKind::CodeOrToolPayload => (Action::Warned, "tool_payload_pattern_pii_observed"),
            ContentKind::ToolResult => (Action::Warned, "tool_result_pattern_pii_observed"),
            ContentKind::Prose | ContentKind::SignedThinking => match level {
                ScrubLevel::Minimal => (Action::Preserved, "minimal_pii_skipped"),
                // 低置信 id-cn(校验位 / 日期不合法)在散文 Balanced 只观察
                // (spec §9.2):无效形态误伤面大;Strict 仍令牌化。
                ScrubLevel::Balanced if category == "id-cn" => {
                    (Action::Warned, "prose_low_confidence_id_cn_observed")
                }
                _ => (Action::Tokenized, "prose_pattern_pii_tokenized"),
            },
            ContentKind::Unknown => match level {
                ScrubLevel::Minimal => (Action::Preserved, "minimal_pii_skipped"),
                _ => (Action::Tokenized, "unknown_pattern_pii_tokenized"),
            },
        },
        MatchConfidence::Heuristic => match context.content_kind {
            ContentKind::ProtocolMetadata => (Action::Preserved, "protocol_metadata_preserved"),
            ContentKind::InlineMedia => (Action::Preserved, "inline_media_preserved"),
            // 技术字段:所有档只观察 —— Strict 也不再改写技术字段里的
            // 任意高熵标识符(不以破坏协议结构为代价)。
            ContentKind::CodeOrToolPayload => (Action::Warned, "tool_payload_entropy_observed"),
            ContentKind::ToolResult => (Action::Warned, "tool_result_entropy_observed"),
            ContentKind::Prose | ContentKind::SignedThinking | ContentKind::Unknown => {
                match level {
                    ScrubLevel::Strict => (Action::Tokenized, "prose_entropy_tokenized"),
                    _ => (Action::Warned, "prose_entropy_observed"),
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::*;
    use ContentKind::*;
    use MatchConfidence::*;

    fn ctx(kind: ContentKind) -> FieldContext {
        FieldContext {
            json_path: "/x".to_string(),
            content_kind: kind,
            role: None,
            media_type: None,
            media_declaration_issue: None,
            allow_audio: false,
        }
    }

    const PHONE: &str = "13890891229";
    const KEY: &str = "sk-uHXKsrGyKLFGHozb";
    const ENTROPY: &str = "aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG";

    /// 动作矩阵全表(spec §6.2):行 = 内容类型,列 = 置信度。
    ///
    /// 期望(档位 Balanced;括号内是 Minimal / Strict 的差异):
    /// - Prose:NamedSecret 令牌化 / ValidatedPii 令牌化 / PatternPii 令牌化 /
    ///   Heuristic 观察(Strict 令牌化)。
    /// - CodeOrToolPayload:NamedSecret 令牌化 / ValidatedPii 令牌化 /
    ///   PatternPii 观察 / Heuristic 观察(所有档)。
    /// - ToolResult:同 CodeOrToolPayload。
    /// - ProtocolMetadata:只有 NamedSecret 令牌化,其余不改写。
    /// - Unknown:同 Prose(旧档位语义)。
    #[test]
    fn action_matrix_balanced_level() {
        let c = |kind: ContentKind, _conf: MatchConfidence, cat: &str, cand: &str| {
            let (a, r) = decide_action_with_reason(cat, cand, &ctx(kind), ScrubLevel::Balanced);
            assert!(!r.is_empty(), "决策短码不得为空");
            a
        };
        // Prose
        assert_eq!(c(Prose, NamedSecret, "deepseek-key", KEY), Tokenized);
        assert_eq!(c(Prose, PatternPii, "phone-cn", PHONE), Tokenized);
        assert_eq!(c(Prose, Heuristic, "entropy-string", ENTROPY), Warned);
        // 代码 / 工具载荷
        assert_eq!(
            c(CodeOrToolPayload, NamedSecret, "deepseek-key", KEY),
            Tokenized
        );
        assert_eq!(c(CodeOrToolPayload, PatternPii, "phone-cn", PHONE), Warned);
        assert_eq!(
            c(CodeOrToolPayload, Heuristic, "entropy-string", ENTROPY),
            Warned
        );
        // 工具结果
        assert_eq!(c(ToolResult, NamedSecret, "deepseek-key", KEY), Tokenized);
        assert_eq!(c(ToolResult, PatternPii, "phone-cn", PHONE), Warned);
        assert_eq!(c(ToolResult, Heuristic, "entropy-string", ENTROPY), Warned);
        // 协议元数据
        assert_eq!(
            c(ProtocolMetadata, NamedSecret, "deepseek-key", KEY),
            Tokenized
        );
        assert_eq!(
            c(ProtocolMetadata, PatternPii, "phone-cn", PHONE),
            Preserved
        );
        assert_eq!(
            c(ProtocolMetadata, Heuristic, "entropy-string", ENTROPY),
            Preserved
        );
        // 未知字段:旧档位语义
        assert_eq!(c(Unknown, NamedSecret, "deepseek-key", KEY), Tokenized);
        assert_eq!(c(Unknown, PatternPii, "phone-cn", PHONE), Tokenized);
        assert_eq!(c(Unknown, Heuristic, "entropy-string", ENTROPY), Warned);
    }

    /// 档位差异:Minimal 不自动处理 PII;Strict 提升 Prose / Unknown 的
    /// 高熵召回,但**不**改写技术字段里的高熵标识符。
    #[test]
    fn action_matrix_level_deltas() {
        // Minimal:PII 一律不动(散文、技术字段都一样)。
        assert_eq!(
            decide_action("phone-cn", PHONE, &ctx(Prose), ScrubLevel::Minimal),
            Preserved
        );
        assert_eq!(
            decide_action(
                "phone-cn",
                PHONE,
                &ctx(CodeOrToolPayload),
                ScrubLevel::Minimal
            ),
            Warned
        );
        assert_eq!(
            decide_action("phone-cn", PHONE, &ctx(ToolResult), ScrubLevel::Minimal),
            Warned
        );
        // Strict:散文 / 未知的高熵改写;技术字段仍只观察。
        assert_eq!(
            decide_action("entropy-string", ENTROPY, &ctx(Prose), ScrubLevel::Strict),
            Tokenized
        );
        assert_eq!(
            decide_action("entropy-string", ENTROPY, &ctx(Unknown), ScrubLevel::Strict),
            Tokenized
        );
        assert_eq!(
            decide_action(
                "entropy-string",
                ENTROPY,
                &ctx(CodeOrToolPayload),
                ScrubLevel::Strict
            ),
            Warned
        );
        assert_eq!(
            decide_action(
                "entropy-string",
                ENTROPY,
                &ctx(ToolResult),
                ScrubLevel::Strict
            ),
            Warned
        );
        assert_eq!(
            decide_action(
                "entropy-string",
                ENTROPY,
                &ctx(ProtocolMetadata),
                ScrubLevel::Strict
            ),
            Preserved
        );
        // 具名 secret 在所有档、所有字段类型都令牌化。
        for kind in [
            Prose,
            CodeOrToolPayload,
            ToolResult,
            ProtocolMetadata,
            InlineMedia,
            Unknown,
        ] {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                assert_eq!(
                    decide_action("deepseek-key", KEY, &ctx(kind), level),
                    Tokenized,
                    "{kind:?} / {level:?}: 具名 secret 必须令牌化"
                );
            }
        }
    }

    /// 置信度归类:secret 类规则恒 NamedSecret,高熵恒 Heuristic;
    /// email / phone-cn 与未通过数值校验的 id-cn 为 PatternPii。
    #[test]
    fn confidence_classification() {
        assert_eq!(
            confidence_of("deepseek-key", KEY),
            MatchConfidence::NamedSecret
        );
        assert_eq!(confidence_of("jwt", "x"), MatchConfidence::NamedSecret);
        assert_eq!(
            confidence_of("user-token", "x"),
            MatchConfidence::NamedSecret
        );
        assert_eq!(
            confidence_of("entropy-string", ENTROPY),
            MatchConfidence::Heuristic
        );
        for cat in ["email", "phone-cn", "id-cn"] {
            assert_eq!(
                confidence_of(cat, "x"),
                MatchConfidence::PatternPii,
                "{cat}:形态匹配 / 未通过校验的候选按 PatternPii 归类"
            );
        }
        // credit-card:共享 scrub 的规则已经过 Luhn 后过滤(非 Luhn 候选
        // 根本不会命中),所以命中即「已校验 PII」。
        assert_eq!(
            confidence_of("credit-card", "3170642240716032"),
            MatchConfidence::ValidatedPii
        );
    }

    /// ValidatedPii(已过数值校验的卡号)在技术字段里**仍令牌化**;
    /// PatternPii(形态 email / phone / 未校验 id-cn)只观察。
    #[test]
    fn validated_pii_is_tokenized_in_technical_fields() {
        let card = "6519956099902631";
        for kind in [ContentKind::CodeOrToolPayload, ContentKind::ToolResult] {
            assert_eq!(
                decide_action("credit-card", card, &ctx(kind), ScrubLevel::Balanced),
                Action::Tokenized,
                "{kind:?}: 已校验卡号必须令牌化"
            );
            assert_eq!(
                decide_action("phone-cn", PHONE, &ctx(kind), ScrubLevel::Balanced),
                Action::Warned,
                "{kind:?}: 形态 PII 只观察"
            );
        }
        // Minimal 档一律不改写 PII(任何字段)。
        for kind in [
            ContentKind::Prose,
            ContentKind::CodeOrToolPayload,
            ContentKind::ToolResult,
        ] {
            assert_ne!(
                decide_action("credit-card", card, &ctx(kind), ScrubLevel::Minimal),
                Action::Tokenized,
                "{kind:?}: Minimal 不得改写 PII"
            );
        }
    }

    /// 决策短码不得夹带原文(隐私:明细通道之外的任何输出都不得带真值)。
    #[test]
    fn decision_reason_carries_no_original() {
        let (_, reason) = decide_action_with_reason(
            "phone-cn",
            PHONE,
            &ctx(CodeOrToolPayload),
            ScrubLevel::Balanced,
        );
        assert!(!reason.contains(PHONE), "{reason}");
        assert!(reason.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
    }

    /// 空候选不产生任何动作(防御:避免空 span 进还原器)。
    #[test]
    fn empty_candidate_is_preserved() {
        assert_eq!(
            decide_action("phone-cn", "", &ctx(Prose), ScrubLevel::Balanced),
            Action::Preserved
        );
    }

    /// 未知上下文即「旧档位语义」入口。
    #[test]
    fn unknown_context_matches_legacy_levels() {
        let c = FieldContext::unknown();
        assert!(c.is_unknown());
        assert_eq!(
            decide_action("phone-cn", PHONE, &c, ScrubLevel::Balanced),
            Action::Tokenized
        );
        assert_eq!(
            decide_action("phone-cn", PHONE, &c, ScrubLevel::Minimal),
            Action::Preserved
        );
        assert_eq!(
            decide_action("entropy-string", ENTROPY, &c, ScrubLevel::Strict),
            Action::Tokenized
        );
    }

    /// Task 4(2026-10-26,spec §9):时间戳 / 身份证 / 公开夹具精度。
    ///
    /// 目标:消除普通长数字误伤,同时保持合法 PII 与 NamedSecret 保护。
    /// 数字常量由脚本从 task-4-brief.md 逐字提取(长数字串不手工转录)。
    mod numeric_precision {
        use super::super::*;
        use super::{ctx, KEY, PHONE};
        use crate::llm::scrub::{cn_id_check_char, luhn_check_digit, ScrubLevel};
        use Action::*;
        use ContentKind::*;
        use MatchConfidence::*;

        // brief 固定夹具常量(脚本从 task-4-brief.md 逐字提取)。
        const BRIEF_EPOCH_MS: &str = "1761460000000";
        const BRIEF_EPOCH_NEG: &str = "5225124411168996";
        /// brief 固定合法 ID(校验位 + 日期双合法)。
        const BRIEF_VALID_ID_X: &str = "11010519491231002X";
        /// brief 第 20 行第二个固定值 —— 校验位与日期(月份 13)均不合法,
        /// brief 的正断言与其自身 Step 3 规则矛盾,本任务按规则判无效
        /// (证据见 task-4-report.md)。
        const BRIEF_INVALID_ID: &str = "11010520231345002X";

        /// 合成有效身份证的公共 first17(日期 1990-03-07 合法)。
        const FIRST17: &[u8; 17] = b"11010119900307000";

        fn first17_str() -> &'static str {
            std::str::from_utf8(FIRST17).unwrap()
        }

        /// 有效合成 18 位 ID(共享算法算校验位)。
        fn valid_synthetic_id() -> String {
            format!("{}{}", first17_str(), cn_id_check_char(FIRST17))
        }

        /// 校验位无效(且 Luhn 也无效,隔离 id-cn 单机制)的 18 位变体。
        fn bad_checksum_id() -> String {
            let good = cn_id_check_char(FIRST17);
            ('0'..='9')
                .map(|d| format!("{}{}", first17_str(), d))
                .find(|cand| !cand.ends_with(good) && !crate::llm::scrub::luhn_valid(cand))
                .unwrap()
        }

        /// 13 位 Luhn 合法的 epoch-ms 变体(在固定范围内)。
        fn epoch_ms_luhn() -> String {
            let prefix = &BRIEF_EPOCH_MS[..12];
            format!("{prefix}{}", luhn_check_digit(prefix.as_bytes()))
        }

        // ── is_epoch_ms_13 谓词 ─────────────────────────────────────────
        #[test]
        fn epoch_ms_13_predicate() {
            assert!(is_epoch_ms_13(BRIEF_EPOCH_MS), "brief 固定正值");
            assert!(!is_epoch_ms_13(BRIEF_EPOCH_NEG), "16 位:非纯 13 位");
            // 范围端点:用 chrono 从 brief 的日期字面量推导(不手转录毫秒数)。
            let max = chrono::NaiveDate::from_ymd_opt(2036, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp_millis()
                - 1; // 2035-12-31T23:59:59.999Z
            assert!(is_epoch_ms_13(&max.to_string()), "上限含边界");
            assert!(!is_epoch_ms_13(&(max + 1).to_string()), "超上限 1ms");
            // 13 位毫秒的最小值(2001-09-09)在范围内;下限之外只剩 12 位,
            // 由长度闸拦截。
            let min13 = 1_000_000_000_000i64;
            assert!(is_epoch_ms_13(&min13.to_string()));
            assert!(!is_epoch_ms_13(&(min13 - 1).to_string()), "12 位:长度闸");
            // 纯数字闸:分隔符 / 非数字不入(带分隔符候选保持原分隔符形态,
            // 不享受 epoch 排除)。
            assert!(!is_epoch_ms_13("1761 4600 0000 0"));
            assert!(!is_epoch_ms_13("176146000000X"));
            assert!(!is_epoch_ms_13(""));
        }

        // ── is_validated_cn_id 谓词 ─────────────────────────────────────
        #[test]
        fn validated_cn_id_predicate() {
            // brief 固定值(X 校验位 + 合法日期)。
            assert!(is_validated_cn_id(BRIEF_VALID_ID_X), "brief 固定合法 ID");
            // 合成有效 ID(checksum + 日期双合法)。
            assert!(is_validated_cn_id(&valid_synthetic_id()));
            // 小写 x 校验位同样合法(与共享 is_valid_cn_id 口径一致)。
            let mut x_candidate = String::new();
            for seq in 0u32..300 {
                let f = format!("11010119900307{seq:03}");
                if cn_id_check_char(f.as_bytes()) == 'X' {
                    x_candidate = f;
                    break;
                }
            }
            assert!(!x_candidate.is_empty(), "300 个 seq 内必出现 X 校验位");
            assert!(is_validated_cn_id(&format!("{x_candidate}X")));
            assert!(is_validated_cn_id(&format!("{x_candidate}x")), "小写 x");
            // checksum 无效 → 不合法。
            assert!(!is_validated_cn_id(&bad_checksum_id()));
            // 日期非法(13 月 / 32 日)即使校验位合法也不合法。
            for bad_date in [b"27538433096423541", b"13038651667914865"] {
                let id = format!(
                    "{}{}",
                    std::str::from_utf8(bad_date).unwrap(),
                    cn_id_check_char(bad_date)
                );
                assert!(
                    !is_validated_cn_id(&id),
                    "日期非法(校验位合法)不得算 ValidatedPii"
                );
            }
            // 17 / 19 位 → 非 18 位,不构成 ValidatedPii。
            assert!(!is_validated_cn_id(first17_str()), "17 位");
            assert!(
                !is_validated_cn_id(&format!("{}01", first17_str())),
                "19 位"
            );
            // brief 第 20 行第二个固定值:经 od 字节核验 + 算法镜像(过
            // scrub.rs 10 条锁定向量)复核,其校验位与日期(月份 13)均不
            // 合法 —— brief 的正断言与其自身 Step 3 规则自相矛盾,按规则
            // 实现该值必须为 false(详见 task-4-report.md)。
            assert!(
                !is_validated_cn_id(BRIEF_INVALID_ID),
                "brief 矛盾夹具按规则判无效"
            );
        }

        // ── id-cn 置信度与动作矩阵(spec §9.2)───────────────────────────
        #[test]
        fn cn_id_confidence_and_action_matrix() {
            let valid = valid_synthetic_id();
            let bad18 = bad_checksum_id();
            let seventeen = first17_str().to_string();
            let nineteen = format!("{seventeen}01");

            // 合法 18 位 → ValidatedPii;非法形态 → PatternPii。
            assert_eq!(confidence_of("id-cn", &valid), ValidatedPii);
            assert_eq!(confidence_of("id-cn", &bad18), PatternPii);

            // 合法 PII 保护不退化:Prose Balanced 令牌化。
            assert_eq!(
                decide_action("id-cn", &valid, &ctx(Prose), ScrubLevel::Balanced),
                Tokenized
            );
            assert_eq!(
                decide_action(
                    "id-cn",
                    &valid,
                    &ctx(CodeOrToolPayload),
                    ScrubLevel::Balanced
                ),
                Tokenized,
                "合法 ValidatedPii 在 Balanced 技术字段仍 Tokenized"
            );

            // 低置信 id-cn(无效 18 位 / 17 位 / 19 位)例外矩阵:
            // Prose Balanced 仅 Warned、Strict 令牌化;CodeOrToolPayload /
            // ToolResult 各档仅 Warned;Unknown 按总表 Balanced/Strict 令牌化。
            for cand in [&bad18, &seventeen, &nineteen] {
                assert_eq!(
                    decide_action("id-cn", cand, &ctx(Prose), ScrubLevel::Balanced),
                    Warned,
                    "{cand}: Prose Balanced 仅观察"
                );
                assert_eq!(
                    decide_action("id-cn", cand, &ctx(Prose), ScrubLevel::Strict),
                    Tokenized,
                    "{cand}: Prose Strict 令牌化"
                );
                assert_eq!(
                    decide_action("id-cn", cand, &ctx(Prose), ScrubLevel::Minimal),
                    Preserved,
                    "{cand}: Minimal 不动 PII"
                );
                for kind in [CodeOrToolPayload, ToolResult] {
                    for level in [
                        ScrubLevel::Minimal,
                        ScrubLevel::Balanced,
                        ScrubLevel::Strict,
                    ] {
                        assert_eq!(
                            decide_action("id-cn", cand, &ctx(kind), level),
                            Warned,
                            "{cand} {kind:?}/{level:?}: 技术字段各档仅观察"
                        );
                    }
                }
                for level in [ScrubLevel::Balanced, ScrubLevel::Strict] {
                    assert_eq!(
                        decide_action("id-cn", cand, &ctx(Unknown), level),
                        Tokenized,
                        "{cand} Unknown/{level:?}: 按 §6.2 总表"
                    );
                }
            }
            // 决策短码。
            let (_, reason) =
                decide_action_with_reason("id-cn", &bad18, &ctx(Prose), ScrubLevel::Balanced);
            assert_eq!(reason, "prose_low_confidence_id_cn_observed");

            // 普通 email / phone-cn 的 PatternPii 不受低置信 id-cn 例外影响:
            // Prose Balanced 仍令牌化。
            assert_eq!(
                decide_action(
                    "email",
                    "someone@realmail.net",
                    &ctx(Prose),
                    ScrubLevel::Balanced
                ),
                Tokenized,
                "普通 email 的 Prose Balanced 不得被改成 warned"
            );
            assert_eq!(
                decide_action("phone-cn", PHONE, &ctx(Prose), ScrubLevel::Balanced),
                Tokenized
            );
        }

        // ── credit-card:epoch-ms 排除与公开测试卡豁免(spec §9.1)─────────
        #[test]
        fn credit_card_epoch_and_public_card_exclusions() {
            let epoch = epoch_ms_luhn();
            assert!(is_epoch_ms_13(&epoch), "夹具前提:13 位 Luhn 合法且在范围内");
            // epoch-ms 候选:全档全字段不令牌化,记 epoch_ms_excluded(Warned)。
            for kind in [
                Prose,
                CodeOrToolPayload,
                ToolResult,
                ProtocolMetadata,
                Unknown,
            ] {
                for level in [
                    ScrubLevel::Minimal,
                    ScrubLevel::Balanced,
                    ScrubLevel::Strict,
                ] {
                    let (action, reason) =
                        decide_action_with_reason("credit-card", &epoch, &ctx(kind), level);
                    assert_eq!(
                        (action, reason),
                        (Warned, "epoch_ms_excluded"),
                        "{kind:?}/{level:?}: epoch-ms 不令牌化"
                    );
                }
            }
            // 排除项不按已校验 PII 计(命中记录的 confidence 字段口径)。
            assert_eq!(confidence_of("credit-card", &epoch), PatternPii);

            // 公开支付测试卡:精确常量豁免,Preserved,不生成令牌。
            for card in PUBLIC_PAYMENT_TEST_CARDS {
                for kind in [Prose, CodeOrToolPayload, Unknown] {
                    for level in [
                        ScrubLevel::Minimal,
                        ScrubLevel::Balanced,
                        ScrubLevel::Strict,
                    ] {
                        assert_eq!(
                            decide_action("credit-card", card, &ctx(kind), level),
                            Preserved,
                            "{kind:?}/{level:?}: 公开测试卡不令牌化"
                        );
                    }
                }
                assert_eq!(confidence_of("credit-card", card), PatternPii);
            }
            // 带分隔符的测试卡形态同样豁免(剥分隔符后逐字比对)。
            let spaced = format!(
                "{} {} {}",
                &PUBLIC_PAYMENT_TEST_CARDS[0][..4],
                &PUBLIC_PAYMENT_TEST_CARDS[0][4..12],
                &PUBLIC_PAYMENT_TEST_CARDS[0][12..]
            );
            assert!(is_public_fixture("credit-card", &spaced));

            // 其它 Luhn 候选仍 ValidatedPii:Prose 与技术字段 Balanced/Strict
            // 令牌化(合法 PII 保护不退化)。
            let other = format!("322686658927763{}", luhn_check_digit(b"322686658927763"));
            assert_eq!(confidence_of("credit-card", &other), ValidatedPii);
            assert_eq!(
                decide_action("credit-card", &other, &ctx(Prose), ScrubLevel::Balanced),
                Tokenized
            );
            assert_eq!(
                decide_action(
                    "credit-card",
                    &other,
                    &ctx(CodeOrToolPayload),
                    ScrubLevel::Strict
                ),
                Tokenized
            );
        }

        // ── 公开文档域名邮箱:精确匹配,不泛化(spec §9.3)──────────────────
        #[test]
        fn public_fixture_emails_exact_match_only() {
            for ok in [
                "user-hZoRi0Fz@example.com",
                "user-Ifa1zLwv@example.net",
                "user-vmPMrFvS@example.org",
                "user-4R8xd9nx@open.invalid",
                "user-FNn9FiXy@open.test",
                "user-A5XtnWHz@open.example",
                "user-BusevY3W@EXAMPLE.COM", // 域名大小写不敏感
            ] {
                assert!(is_public_fixture("email", ok), "{ok}");
                assert_eq!(
                    decide_action("email", ok, &ctx(Prose), ScrubLevel::Strict),
                    Preserved,
                    "{ok}: 公开夹具任何档不令牌化"
                );
            }
            // 不豁免:普通邮箱 / noreply / 相似域名 / 子域名(精确匹配,不泛化)。
            for no in [
                "user-xjButL2T@realmail.net",    // 普通邮箱
                "noreply@realmail.net",          // noreply 不泛化
                "user-567E8xDv@example.com.cn",  // 相似域名
                "user-m7djJnKj@sub.example.com", // 子域名不豁免
                "user-oESpWd2B@notexample.com",  // 后缀相似
                "user-SzhztOIa@example.org.cn",  // 相似 TLD
            ] {
                assert!(!is_public_fixture("email", no), "{no}");
            }
            // 普通邮箱 Prose Balanced 仍令牌化(不被连带豁免)。
            assert_eq!(
                decide_action(
                    "email",
                    "someone@realmail.net",
                    &ctx(Prose),
                    ScrubLevel::Balanced
                ),
                Tokenized
            );
            // 其它类别无夹具豁免;用户显式令牌表条目永远不被豁免。
            assert!(!is_public_fixture("phone-cn", PHONE));
            assert!(!is_public_fixture("id-cn", BRIEF_VALID_ID_X));
            assert!(!is_public_fixture(
                "user-token",
                "user-phOWKaAz@example.com"
            ));
            // NamedSecret 全场景仍 Tokenized(不变量)。
            assert_eq!(
                decide_action("deepseek-key", KEY, &ctx(Prose), ScrubLevel::Minimal),
                Tokenized
            );
        }

        #[test]
        fn aws_documentation_access_key_id_is_exact_public_fixture() {
            const DOC_ID: &str = "AKIAIOSFODNN7EXAMPLE";
            const OTHER_ID: &str = "AKIArnHTZ1ZDgkxjo4i7";
            assert!(is_public_fixture("aws-access-key", DOC_ID));
            assert!(!is_public_fixture("aws-access-key", OTHER_ID));
            assert!(!is_public_fixture("user-token", DOC_ID));
            assert_eq!(
                decide_action(
                    "aws-access-key",
                    DOC_ID,
                    &ctx(SignedThinking),
                    ScrubLevel::Strict
                ),
                Preserved
            );
            assert_eq!(
                decide_action(
                    "aws-access-key",
                    OTHER_ID,
                    &ctx(SignedThinking),
                    ScrubLevel::Strict
                ),
                Tokenized
            );
        }

        #[test]
        fn codex_plugin_doc_placeholder_url_is_exact_public_fixture() {
            const DOC_PLACEHOLDER: &str = "plugin://<plugin-name>@";
            assert!(is_public_fixture("url-credentials", DOC_PLACEHOLDER));
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                assert_eq!(
                    decide_action("url-credentials", DOC_PLACEHOLDER, &ctx(Prose), level),
                    Preserved
                );
                assert_eq!(
                    decide_action(
                        "url-credentials",
                        "plugin://alice:secret@host",
                        &ctx(Prose),
                        level
                    ),
                    Tokenized
                );
                assert_eq!(
                    decide_action("url-credentials", "https://user@host", &ctx(Prose), level),
                    Tokenized
                );
            }
        }
    }
}
