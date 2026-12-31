//! 可逆令牌化引擎(模型网关 Phase 1 Task 2)。
//!
//! 设计:`docs/superpowers/specs/2026-10-13-model-gateway-design.md` §6.2-§6.6、
//! §14.6、§16-E4;实施依据 `.superpowers/sdd/2026-10-13-model-gateway-phase1/task-2-brief.md`。
//!
//! 核心性质:
//! - **内容寻址**(§6.3):令牌 = f(HMAC-SHA256(key, category ‖ \0 ‖ 真值), 形状模板)。
//!   同 key 同内容恒得同一令牌 —— 跨请求 / 跨会话 / 跨重启稳定(前缀缓存友好,
//!   多实体可区分)。vault 因此只是还原索引而非唯一真相(§6.4 自愈性)。
//! - **形状保持**(§6.3):按类别模板渲染(保留 `sk-` 类前缀 / 邮箱域名结构 /
//!   手机号位数与前 3 位 / JWT 三段可解码 / PEM 单行块),模型无法区分令牌与
//!   真值的形态,原样带回令牌的概率最大化。
//! - **单遍扫描防循环替换**:所有规则(用户令牌表 + 检测规则表)在**原文**上
//!   `find_iter` 收集 span,按 (start, 规则序) 排序去重叠后一次重建输出 ——
//!   令牌自身(如 `sk-` 前缀令牌)绝不被回扫二次替换。
//! - **字段上下文动作矩阵**(2026-10-26):动作由协议字段语境 × 命中置信度
//!   × 档位统一裁决(Tokenized / Warned / Preserved),不再按全局档位直接
//!   改写所有命中;技术字段的 PatternPii / Heuristic 只观察,具名 secret
//!   仍令牌化。
//! - **E4**:令牌 alphabet 只含 `[A-Za-z0-9._@-]`,全部单行、JSON-escape-safe。

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, AhoCorasickKind, Input, MatchKind};
use base64::Engine as _;
use once_cell::sync::Lazy;
use regex::{Regex, RegexSet};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

use crate::gateway::action::{
    confidence_of, decide_action_with_reason, Action, FieldContext, MatchConfidence,
};
use crate::gateway::restore::{expand_token_boundaries, has_token_boundaries, RestoreMatcher};
use crate::llm::scrub::ScrubLevel;

/// vault 容量上限(§6.4):插入序弹最旧。
const VAULT_CAP: usize = 4096;
/// 活跃与恢复历史共用原值、令牌的逻辑字节预算。
const VAULT_BYTES_LIMIT: usize = 32 * 1024 * 1024;
/// 请求体入站上限之外，脱敏每次替换产生的正向字节增量共用此预算。
const REQUEST_EXPANSION_LIMIT: usize = 64 * 1024 * 1024;
const MAX_DFA_TOKEN_BYTES: usize = 512;
const USER_TRUTH_FILTER_MIN_PATTERNS: usize = 32;
const USER_TRUTH_FILTER_MIN_TEXT_BYTES: usize = 4096;
const USER_TRUTH_FILTER_MAX_PATTERN_BYTES: usize = 512 * 1024;

/// 64 字符字母表(base64url):64 整除 256,`digest[i] % 64` 逐字节取模**无偏**。
/// 全部字符都在 E4 alphabet(`[A-Za-z0-9._@-`)之内。
const ALPH64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
/// alnum 填充表(62 字符,形状模板里「alnum 段」用)。256 % 62 = 8,逐字节
/// 取模有轻微偏差(前 8 个字符概率高 ~1.6%)—— 令牌只需不可预测、无需
/// 均匀分布,与 digit `% 10`(256 % 10 = 6,同理)一样按裁定接受。
const ALNUM: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
/// 十进制数字表(PhoneCn 形状用,`% 10` 轻微偏差同上,裁定 §7 明确接受)。
const DIGIT: &[u8; 10] = b"0123456789";

/// 令牌 alphabet(§16-E4):[A-Za-z0-9._@-],全部单行 JSON-escape-safe。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    PreservePrefixAlnum {
        prefix_len: usize,
    },
    Email,
    PhoneCn,
    /// 身份证号(2026-10-22):等长数字串,18 位形态重算 GB11643 校验位 —
    /// 令牌是一个「校验位合法的假身份证号」,模型无从分辨(形状保持,
    /// 与 Email / PhoneCn 同哲学;Generic 的 `kaytok_id-cn_…` 会让模型
    /// 一眼看出被动过且丢失全部数值语义)。
    IdCn,
    /// 银行卡号(2026-10-22):保留分隔符(空格 / `-`)位置,数字等位替
    /// 换,末位重算使 Luhn 合法。
    CreditCard,
    JwtLike,
    PemBlock,
    Generic,
}

/// 后过滤上下文(2026-10-14 复审 Critical-1 收口):PEM 块 span 每段文本
/// 只扫一次、随 ctx 传给所有 post filter。原签名 `fn(&str, usize, usize)`
/// 让 `gateway_entropy_post` 对**每个熵候选**各自 `PEM_BLOCK_RE.find_iter`
/// 全文本重扫 —— MB 级 base64 载荷(上万段候选)上是 O(段数 × 文本长)
/// 的 CPU 陷阱,单请求挂数十秒。
pub struct PostFilterCtx<'a> {
    pub text: &'a str,
    /// 预计算的 PEM 块 span(仅熵规则本轮参与时扫描一次;否则空切片)。
    pub pem_spans: &'a [(usize, usize)],
}

/// 高熵兜底的最大作用文本长(2026-10-14 复审 Critical-1 收口):超过此阈值
/// 的字符串标量整个跳过高熵规则(不 redact 也不 Warned)。vision 图片 /
/// 文件载荷是单行超长 base64,熵字符类不含 `/` 会把它切成大量 ≥20 字符段
/// 逐段过守卫 —— Strict 档替换这些段摧毁的是上游 API 自己消费的字段
/// (可逆性前提不成立:响应不会原样带回请求侧字段),且逐段守卫在 MB 级
/// 载荷上是纯浪费。已知 secret 形态(厂商前缀 key / JWT / PEM)有专属
/// 规则不受此上限影响;高熵是兜底,超长文本里的无名串放行是刻意的
/// 精度/可用性取舍(口径见 docs/PRIVACY.md §7.11)。
pub(crate) const ENTROPY_TEXT_CAP: usize = 4096;

/// 后过滤函数指针类型(clippy::complexity:抽别名)。
pub type PostFilter = fn(&PostFilterCtx<'_>, usize, usize) -> Option<usize>;

#[derive(Debug, Clone)]
pub struct GatewayRule {
    pub category: &'static str,
    pub re: &'static Regex,
    pub shape: Shape,
    /// Balanced 档是否替换(false = warn-only,如高熵兜底)
    ///
    /// 2026-10-26 Task 2 起:网关侧的**动作裁决**统一走
    /// `gateway::action::decide_action`(内容类型 × 置信度 × 档位),本字段
    /// 不再参与裁决 —— 同一档位在不同协议字段里动作不同(工具载荷只观察、
    /// 协议元数据不改写),规则级的单一布尔表达不了这条语义。本字段保留
    /// 在共享规则表里(供其它消费者读),语义由动作矩阵接管。
    pub redact_by_default: bool,
    /// 正则命中后的后过滤(Rust regex 无 look-around):返回 `Some(end)`
    /// 接受该命中(可扩 span,如身份证 X 校验位),`None` 拒绝。
    /// 由 scrub.rs 导出表带上(phone-cn 边界 / credit-card Luhn /
    /// id-cn checksum / entropy 三守卫),语义与 scrub live 路径一致。
    pub post_filter: Option<PostFilter>,
}

#[derive(Clone, PartialEq)]
pub struct TokenHit {
    pub category: &'static str,
    pub action: HitAction,
    pub bytes: usize,
    /// 命中原文(2026-10-21 隐私保护统计):**准敏感数据**,只进
    /// privacy_log 落盘通道,绝不进审计 / app_log / Debug 整结构打印。
    pub original: String,
    /// 替换后的令牌;Warned(未替换)为 None。
    pub token: Option<String>,
    /// 字段上下文(2026-10-26 Task 2,spec §5.1):协议字段路径 / 内容类型 /
    /// 所在消息 role / 媒体声明。`json_path` 只进本地隐私明细通道
    /// (聚合统计只用 `content_kind`)。
    pub context: FieldContext,
    /// 命中置信度(spec §6.1):具名 secret / 校验过的 PII / 形态 PII / 高熵。
    pub confidence: MatchConfidence,
    /// 决策短码(spec §6.2):为什么是这个动作。固定短码,**不含原文**。
    pub decision_reason: &'static str,
}

impl Default for TokenHit {
    /// 夹具默认值(2026-10-26 Task 2):构造命中时用 `..Default::default()`
    /// 避免无关字段的逐字重复。
    fn default() -> Self {
        Self {
            category: "",
            action: HitAction::Warned,
            bytes: 0,
            original: String::new(),
            token: None,
            context: FieldContext::unknown(),
            confidence: MatchConfidence::NamedSecret,
            decision_reason: "",
        }
    }
}

// original / token 是准敏感数据,手写 Debug 脱敏(不 derive):任何
// `format!("{hit:?}")` 形态的诊断输出都不得带出原文与令牌。
impl std::fmt::Debug for TokenHit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenHit")
            .field("category", &self.category)
            .field("action", &self.action)
            .field("bytes", &self.bytes)
            .field("original", &"<redacted>")
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("content_kind", &self.context.content_kind)
            .field("json_path", &self.context.json_path)
            .field("confidence", &self.confidence)
            .field("decision_reason", &self.decision_reason)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HitAction {
    Tokenized,
    Warned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenizeError {
    Conflict,
    ProtectedSecretOverlap,
    VaultFull,
    RequestExpansionLimit,
    RequestMatchLimit,
}

/// 两个不同令牌在同一恢复位置可同时成立时,最长匹配无法证明原来的真值。
/// 只拒绝通过恢复边界的包含/交叉重叠;`prod` 与 `myprod` 仍可安全共存。
fn restore_tokens_overlap(a: &str, b: &str) -> bool {
    let contained = |outer: &str, inner: &str| {
        outer
            .match_indices(inner)
            .any(|(start, _)| has_token_boundaries(outer.as_bytes(), start, start + inner.len()))
    };
    if contained(a, b) || contained(b, a) {
        return true;
    }
    let crossing = |left: &[u8], right: &[u8]| {
        let limit = left.len().min(right.len()).saturating_sub(1);
        let eligible = |len: usize| {
            let start = left.len() - len;
            has_token_boundaries(left, start, left.len()) && has_token_boundaries(right, 0, len)
        };
        if limit <= MAX_DFA_TOKEN_BYTES {
            return (1..=limit)
                .any(|len| eligible(len) && left[left.len() - len..] == right[..len]);
        }
        // 长令牌的候选必须是同一尾部匹配的边界。用前缀失败链逐个验证，
        // 避免重复标点输入将整段前缀按长度重新对比。
        let pattern = &right[..limit];
        let mut fallback = vec![0; limit];
        let advance = |mut matched: usize, byte: u8, fallback: &[usize]| {
            while matched != 0 && byte != pattern[matched] {
                matched = fallback[matched - 1];
            }
            matched + usize::from(byte == pattern[matched])
        };
        for at in 1..limit {
            fallback[at] = advance(fallback[at - 1], pattern[at], &fallback);
        }
        let mut matched = 0;
        for &byte in &left[left.len() - limit..] {
            matched = advance(matched, byte, &fallback);
        }
        while matched != 0 {
            if eligible(matched) {
                return true;
            }
            matched = fallback[matched - 1];
        }
        false
    };
    crossing(a.as_bytes(), b.as_bytes()) || crossing(b.as_bytes(), a.as_bytes())
}

fn has_internal_restore_boundary(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.iter().all(u8::is_ascii_alphanumeric) {
        return false;
    }
    (1..bytes.len()).any(|at| {
        has_token_boundaries(bytes, 0, at) || has_token_boundaries(bytes, at, bytes.len())
    })
}

/// 少量长令牌会被库的自动策略选成 DFA。重复字节的深层失败链会使构建
/// 退化为平方开销，故长令牌直接走 NFA，短令牌保留默认快路径。
pub(super) fn build_token_matcher<I, P>(kind: MatchKind, max_len: usize, patterns: I) -> AhoCorasick
where
    I: IntoIterator<Item = P> + Clone,
    P: AsRef<[u8]>,
{
    let mut builder = AhoCorasickBuilder::new();
    builder.match_kind(kind);
    if max_len > MAX_DFA_TOKEN_BYTES {
        builder.kind(Some(AhoCorasickKind::ContiguousNFA));
        if let Ok(ac) = builder.build(patterns.clone()) {
            return ac;
        }
        builder.kind(Some(AhoCorasickKind::NoncontiguousNFA));
    }
    builder.build(patterns).expect("候选均为合法非空令牌")
}

/// 快照批量校验用 AC 找包含重叠,用可识别边界的前/后缀找交叉重叠。
/// 交叉部分比两边的完整令牌都短，只比较可能与另一条令牌共用的长度。
fn validate_restore_entries<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(), TokenizeError> {
    validate_restore_entries_with_suffix_hasher(entries, RandomState::new())
}

#[cfg(test)]
thread_local! {
    static RESTORE_CONTAINMENT_BUILDS: std::cell::Cell<usize> = const {
        std::cell::Cell::new(0)
    };
}

fn validate_restore_entries_with_suffix_hasher<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
    suffix_hasher: impl BuildHasher,
) -> Result<(), TokenizeError> {
    let mut unique = HashMap::<&str, &str>::new();
    for (token, truth) in entries.into_iter().filter(|(token, _)| !token.is_empty()) {
        if unique.insert(token, truth).is_some_and(|old| old != truth) {
            return Err(TokenizeError::Conflict);
        }
    }
    if unique.len() < 2 {
        return Ok(());
    }
    // 严格包含只要求外层令牌有内部恢复边界，交叉则要求两边都有。
    let mut outer: Vec<&[u8]> = unique
        .keys()
        .filter(|token| has_internal_restore_boundary(token))
        .map(|token| token.as_bytes())
        .collect();
    outer.sort_unstable_by_key(|token| std::cmp::Reverse(token.len()));
    let Some(longest) = outer.first() else {
        return Ok(());
    };
    let inner = unique
        .keys()
        .filter(|token| token.len() < longest.len())
        .map(|token| token.as_bytes());
    if let Some(max_len) = inner.clone().map(<[u8]>::len).max() {
        #[cfg(test)]
        RESTORE_CONTAINMENT_BUILDS.with(|count| count.set(count.get() + 1));
        let ac = build_token_matcher(MatchKind::Standard, max_len, inner);
        if outer.iter().any(|bytes| {
            ac.find_overlapping_iter(bytes)
                .any(|m| m.len() < bytes.len() && has_token_boundaries(bytes, m.start(), m.end()))
        }) {
            return Err(TokenizeError::Conflict);
        }
    }

    // 每次扩展一个字节，哈希表只索引同一长度的后缀。降序排列后，
    // 较短令牌退出扫描，后缀索引的空间只随令牌条数增长。
    if outer.len() > 1 {
        let base = RandomState::new().hash_one(0_u8) % (OVERLAP_MODULUS - 257) + 257;
        if crossing_restore_tokens(&outer, base, suffix_hasher) {
            return Err(TokenizeError::Conflict);
        }
    }
    Ok(())
}

// 2^61 - 1 为素数。乘积与一个字节相加后仍只需折叠一次，再减至域内。
const OVERLAP_MODULUS: u64 = (1 << 61) - 1;

fn overlap_fingerprint(value: u128) -> u64 {
    let sum = ((value >> 61) as u64) + (value as u64 & OVERLAP_MODULUS);
    if sum >= OVERLAP_MODULUS {
        sum - OVERLAP_MODULUS
    } else {
        sum
    }
}

#[derive(Default, Clone)]
struct CrossingCandidate {
    prefix: u64,
    suffix: u64,
    next_suffix: Option<usize>,
}

fn crossing_restore_tokens(tokens: &[&[u8]], base: u64, suffix_hasher: impl BuildHasher) -> bool {
    let mut candidates = vec![CrossingCandidate::default(); tokens.len()];
    let mut suffixes = HashMap::<u64, usize, _>::with_hasher(suffix_hasher);
    let mut place = 1;
    let mut active = tokens.len();
    for len in 1..tokens[1].len() {
        while tokens[active - 1].len() <= len {
            active -= 1;
        }
        if suffixes.capacity() > active.saturating_mul(4) {
            suffixes.shrink_to(active);
        }
        let active_tokens = &tokens[..active];
        for (index, (token, candidate)) in active_tokens.iter().zip(&mut candidates).enumerate() {
            let start = token.len() - len;
            let value = u128::from(token[start]) + 1;
            candidate.suffix = overlap_fingerprint(value * place + u128::from(candidate.suffix));
            if has_token_boundaries(token, start, token.len()) {
                candidate.next_suffix = suffixes.insert(candidate.suffix, index);
            }
        }
        for (index, token) in active_tokens.iter().enumerate() {
            let value = u128::from(token[len - 1]) + 1;
            let prefix = overlap_fingerprint(
                u128::from(candidates[index].prefix) * u128::from(base) + value,
            );
            candidates[index].prefix = prefix;
            if !has_token_boundaries(token, 0, len) {
                continue;
            }
            // 指纹只缩小候选。碰撞桶保留每条后缀，以原字节确认，且跳过当前令牌。
            let mut found = suffixes.get(&prefix).copied();
            while let Some(other) = found {
                let other_token = tokens[other];
                if other != index && other_token[other_token.len() - len..] == token[..len] {
                    return true;
                }
                found = candidates[other].next_suffix;
            }
        }
        suffixes.clear();
        place = u128::from(overlap_fingerprint(place * u128::from(base)));
    }
    false
}

impl std::fmt::Display for TokenizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict => f.write_str("kaya_gateway_token_conflict"),
            Self::ProtectedSecretOverlap => f.write_str("kaya_gateway_protected_secret_overlap"),
            Self::VaultFull => f.write_str("kaya_gateway_vault_full"),
            Self::RequestExpansionLimit => f.write_str("kaya_gateway_request_expansion_limit"),
            Self::RequestMatchLimit => f.write_str("kaya_gateway_request_match_limit"),
        }
    }
}

impl std::error::Error for TokenizeError {}

/// 用户令牌表命中的类别名(审计计数桶;非 scrub 类别,网关自有词汇)。
const CATEGORY_USER_TOKEN: &str = "user-token";

/// 网关补充规则:裸 `sk-` + 16+ body(scrub.rs 的 DEEPSEEK_KEY_RE 是 32+)。
///
/// 存在理由(Task-2 实现记录,见 task-2-report 顾虑节):Task 2 brief 的测试
/// 夹具(`sk-abcdefghijklmnop` 19 字符 / `sk-ant-api03-abcdef123456abcdef`
/// 29 字符)都短于 scrub 既有 sk- 系 32+ 阈值,而 brief 要求这些夹具在
/// Minimal/Balanced 档被令牌化;kaya-cli 历史 input_guard 对粘贴的裸 sk-
/// key 也一直用 16+ 阈值(scrub.rs DEEPSEEK_KEY_RE 注释有据)。本规则只
/// 追加进**网关**规则表(不进 `scrub_text` 的 tier 派发),对既有 scrub
/// 语义与 TS 镜像 parity 零影响;类别复用 `deepseek-key` 审计桶。
static GATEWAY_BARE_SK_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"sk-[A-Za-z0-9_\-]{16,}").unwrap());

/// 裸 `sk-` 的前导边界(Rust regex 无 lookbehind,只能放后过滤里做):
/// 前一字节是 ASCII 字母 / 数字才拒绝。
///
/// **不能用 `\b`**:`_` 与 `s` 都是单词字符,`call_sk-…` / `token_sk-…`
/// 这类「前缀 + 内嵌 key」形态下 `\b` 不成立,具名规则会整条失配,
/// 再被公开协议 ID 豁免吞掉(2026-10-24 review 阻塞-1)。
fn bare_sk_post(ctx: &PostFilterCtx<'_>, start: usize, end: usize) -> Option<usize> {
    let b = ctx.text.as_bytes();
    if start > 0 && b[start - 1].is_ascii_alphanumeric() {
        return None;
    }
    Some(end)
}

/// 规则层级(档位门控用):PII 四类 / 高熵 / 其余皆 secret。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    Secret,
    Pii,
    Entropy,
}

fn tier_of(category: &str) -> Tier {
    match category {
        "email" | "phone-cn" | "id-cn" | "credit-card" => Tier::Pii,
        "entropy-string" => Tier::Entropy,
        _ => Tier::Secret,
    }
}

/// 公开协议 id 的候选扫描(供「body 补扫具名规则」用)。贪心取到 `[A-Za-z0-9_-]`
/// 末尾;`public_protocol_body_offset` 负责算出 body 起点。
static PUBLIC_PROTOCOL_ID_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?:call_|toolu_|tool_|fc_|resp_|msg_)[A-Za-z0-9_\-]{16,}").unwrap());

/// 公开协议标识符豁免(2026-10-24 v2,**仅网关高熵兜底**):Agent 协议的
/// tool_call / message id(`call_*` / `toolu_*` / `tool_*` / `fc_*` /
/// `resp_*` / `msg_*` + ≥16 位 base64url 主体)。它们是公开标识符而非
/// secret,且每轮对话历史都会重放 —— 实测占隐私统计高熵命中约一半,
/// 是最大的误报来源。与 canonical UUID 的既有豁免同一先例;
/// 只作用于网关,Chat scrub 与 TS 镜像语义不变(见 docs/PRIVACY.md §7.11)。
///
/// 返回 body 在候选串内的偏移;非公开协议 ID 返回 None。
///
/// **豁免只对干净的协议 ID 生效**(2026-10-24 review 阻塞-1):body 里
/// 嵌入具名 secret 时,调用方先在 body 上重跑具名规则(见
/// `tokenize_scoped`),具名命中优先于豁免。
fn public_protocol_body_offset(candidate: &str) -> Option<usize> {
    const PREFIXES: [&str; 6] = ["call_", "toolu_", "tool_", "fc_", "resp_", "msg_"];
    let prefix = PREFIXES.iter().find(|p| candidate.starts_with(**p))?;
    let body = &candidate[prefix.len()..];
    if body.len() >= 16
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(prefix.len())
    } else {
        None
    }
}

/// 公开协议 id 的补扫状态(供熵规则裁决豁免 vs fail-closed)。
///
/// - `None`:该命中**不是**公开协议 id 形态;
/// - `Some(true)`:是公开协议 id,且其 body 已进补扫集合(具名规则已在
///   body 上跑过)→ 干净 id,豁免;
/// - `Some(false)`:是公开协议 id 形态,但 body 不在补扫集合里 → 不能
///   豁免(fail-closed)。
fn public_id_rescan_status(
    text: &str,
    start: usize,
    end: usize,
    public_id_bodies: &[(usize, &str, Option<String>)],
) -> Option<bool> {
    let candidate = text.get(start..end)?;
    let body_off = public_protocol_body_offset(candidate)?;
    let body_start = start + body_off;
    Some(
        public_id_bodies
            .binary_search_by(|(bs, _, _)| bs.cmp(&body_start))
            .map(|i| {
                let (bs, body, _) = &public_id_bodies[i];
                end <= bs + body.len()
            })
            .unwrap_or(false),
    )
}

/// 公开协议 id 的 body 未能补扫时的 fail-closed 动作(spec §6.2 补充约束):
/// 不得降级成「观察」—— 但技术字段与协议元数据仍不改写(不以破坏协议
/// 结构为代价;具名 secret 由 body 补扫单独覆盖)。
fn fail_closed_action(context: &FieldContext) -> (Action, &'static str) {
    use crate::gateway::action::ContentKind;
    match context.content_kind {
        ContentKind::Prose | ContentKind::SignedThinking | ContentKind::Unknown => {
            (Action::Tokenized, "public_id_unrescanned_tokenized")
        }
        ContentKind::CodeOrToolPayload | ContentKind::ToolResult => {
            (Action::Warned, "public_id_unrescanned_observed")
        }
        ContentKind::ProtocolMetadata | ContentKind::InlineMedia => {
            (Action::Preserved, "public_id_unrescanned_preserved")
        }
    }
}

/// HMAC-SHA256(key, category ‖ "\0" ‖ original) —— 内容寻址摘要(brief 给
/// 定算法,逐字)。category 参与摘要:同一字符串作为不同类别命中时得到不同
/// 令牌(语义域隔离)。
fn digest_for(key: &[u8; 32], category: &str, original: &str) -> [u8; 32] {
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<sha2::Sha256> as Mac>::new_from_slice(key).expect("hmac 任意长 key");
    mac.update(category.as_bytes());
    mac.update(b"\0");
    mac.update(original.as_bytes());
    mac.finalize().into_bytes().into()
}

/// 从 digest 循环取字节填 `len` 个 `table` 字符(「长度不够循环 digest」,
/// brief)。`offset` 让同一 digest 的不同字段(如 JWT 的 sub 与 signature)
/// 取到不同字节段。
fn fill_chars(digest: &[u8; 32], len: usize, offset: usize, table: &[u8]) -> String {
    (0..len)
        .map(|i| table[(digest[(offset + i) % digest.len()] as usize) % table.len()] as char)
        .collect()
}

/// PEM 类型标签:从 `-----BEGIN <T>-----` 提取 `<T>`(如 `RSA PRIVATE KEY`),
/// 空白归一为 `-`(E4:令牌 alphabet 不含空格;形态仍一眼可辨 PEM 头)。
fn pem_type_label(original: &str) -> String {
    let after = original.strip_prefix("-----BEGIN").unwrap_or(original);
    let end = after.find("-----").unwrap_or(after.len());
    let label = after[..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    if label.is_empty() {
        "PRIVATE-KEY".to_string()
    } else {
        label
    }
}

/// 形状渲染(brief 给定模板,逐字):
/// - `PreservePrefixAlnum`:保留原前缀(prefix_len,如 `sk-`/`ghp_`/`AKIA`,
///   从原文逐字节拷贝),其余按原长(cap [8,64])替换 alnum;
/// - `Email` → `user-<8 alnum>@example.com`;
/// - `PhoneCn` → 保留前 3 位,其余按位数补 digest 数字;
/// - `IdCn` → 等长数字串;首位限 1–8、7–14 位生成合法生日(1960–2019),
///   18 位形态重算 GB11643 校验位(令牌校验位合法且为数字);
/// - `CreditCard` → 保留分隔符位置,数字等位替换,首位限 3–6,末位重算使
///   Luhn 合法;
/// - `JwtLike` → 保留 header 段,payload 段替换为
///   base64url(`{"sub":"<8alnum>"}`)(可解码回合法 JSON,§6.3),signature
///   段 32 base64url 字符;非三段防御回退 Generic;
/// - `PemBlock` → `-----BEGIN-<T>-----<48 base64url>-----END-<T>----.`
///   (单行,E4;`<T>` 为原 BEGIN 标记类型标签,空白归一为 `-`,BEGIN/END 与
///   标签间亦以 `-` 连接 —— alphabet 不含空格);
/// - `Generic` → `kaytok_<category>_<16 alnum>`。
fn render_token(shape: Shape, category: &str, original: &str, digest: &[u8; 32]) -> String {
    match shape {
        Shape::PreservePrefixAlnum { prefix_len } => {
            let prefix = original.get(..prefix_len).unwrap_or("");
            let body_len = (original.len() - prefix.len()).clamp(8, 64);
            format!("{}{}", prefix, fill_chars(digest, body_len, 0, ALNUM))
        }
        Shape::Email => format!("user-{}@example.com", fill_chars(digest, 8, 0, ALNUM)),
        Shape::PhoneCn => {
            let keep = original.len().min(3);
            let (head, _) = original.split_at(keep);
            format!(
                "{}{}",
                head,
                fill_chars(digest, original.len() - keep, 0, DIGIT)
            )
        }
        Shape::IdCn => {
            // 18 位形态(span 为 17 位数字 + 校验位,或 18 位纯数字 —— post
            // filter 会把 X/x 折进 span):前 17 位按形状约束渲染(省级码首位
            // 1–8 + 合法生日),末位重算 GB11643 校验位,令牌是「校验位合法、
            // 且像一张正常身份证」的假号码。17 / 19 位(round-72 宽化命中的
            // typo / 非标形态)无校验位标准,纯等长数字。
            if original.len() == 18 {
                render_id_cn_18(digest)
            } else {
                fill_chars(digest, original.len(), 0, DIGIT)
            }
        }
        Shape::CreditCard => {
            // 分隔符(空格 / `-`)原样保留,数字段等位替换;首位(BIN 首位)限
            // 3–6(3 = Amex/JCB、4 = Visa、5 = Mastercard、6 = Discover/银联;
            // `0/1/2/7/8/9` 开头的「卡号」会校验真实 BIN 的模型一眼看出异常),
            // 末位(校验位)重算使 Luhn 合法 —— 令牌是一个「能过 Luhn 的正常
            // 卡号形态」。
            let digit_count = original.bytes().filter(u8::is_ascii_digit).count();
            let mut body = fill_chars(digest, digit_count - 1, 0, DIGIT).into_bytes();
            if let Some(first) = body.first_mut() {
                *first = b'3' + digest[0] % 4;
            }
            let check = crate::llm::scrub::luhn_check_digit(&body);
            let mut digits = body.iter().copied().chain(std::iter::once(b'0' + check));
            original
                .bytes()
                .map(|b| {
                    if b.is_ascii_digit() {
                        digits.next().expect("位数与 digit_count 一致") as char
                    } else {
                        b as char
                    }
                })
                .collect()
        }
        Shape::JwtLike => {
            let parts: Vec<&str> = original.split('.').collect();
            if parts.len() != 3 {
                // 防御:JwtLike 规则(JWT_RE / BEARER_BARE_JWT_RE)保证三段,
                // 异常形态回退 Generic,不产出非法形状。
                return render_token(Shape::Generic, category, original, digest);
            }
            let sub = fill_chars(digest, 8, 0, ALNUM);
            let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(format!("{{\"sub\":\"{sub}\"}}").as_bytes());
            let signature = fill_chars(digest, 32, 8, ALPH64);
            format!("{}.{}.{}", parts[0], payload, signature)
        }
        Shape::PemBlock => {
            let label = pem_type_label(original);
            let body = fill_chars(digest, 48, 0, ALPH64);
            // 标签和正文都不含 `.`。唯一的句点置于末尾，使任何 PEM 令牌的
            // 后缀都无法匹配另一个 PEM 令牌的真前缀。
            format!("-----BEGIN-{label}-----{body}-----END-{label}----.")
        }
        Shape::Generic => format!("kaytok_{}_{}", category, fill_chars(digest, 16, 0, ALNUM)),
    }
}

/// 18 位身份证 body(前 17 位)按 digest 偏移渲染(2026-10-22 台账 #86)。
///
/// 形状硬约束:
/// 1. **首位**(省级行政区码首位)只取 `1`–`8` —— 真实号码首位是 1–8,
///    `0` / `9` 开头的号码会校验地区码的模型一眼看出不是身份证;
/// 2. **第 7–14 位**(1-indexed)是出生日期 `YYYYMMDD`,必须是真实存在的
///    日期:月份 01–12、日按大小月 / 闰年收口(随机数字很容易凑出 `13`
///    月或 `2 月 31 日`);
/// 3. 其余位(digest 数字)不受约束 —— 地区码后 5 位 / 顺序码本来就没有
///    可校验的结构。
///
/// 如实说明:这只是让令牌**更像**真实号码(校验位 / 首位 / 生日都合法),
/// 并不保证前 6 位行政区划码真实存在 —— 会让评审的模型仍可能察觉异常,
/// 但不会泄露任何与原值相关的信息(全部由 HMAC 摘要派生)。
fn id_cn_body(digest: &[u8; 32], offset: usize) -> String {
    let digit = |i: usize| (digest[(offset + i) % digest.len()] as usize) % 10;
    let mut body: Vec<u8> = Vec::with_capacity(17);
    // 省级行政区码首位 1–8。
    body.push(b'1' + (digit(0) as u8 % 8));
    // 地区码其余 5 位。
    for i in 1..6 {
        body.push(b'0' + digit(i) as u8);
    }
    // 出生日期:1960..=2019(成年 / 历史区间,避免「未来出生」的怪日期),
    // 月 / 日按真实日历收口。
    let year = 1960 + ((digit(6) * 10 + digit(7)) % 60) as i32;
    let month = 1 + (digit(8) as u32 % 12);
    let day = 1 + (digit(9) as u32 % days_in_month(year, month));
    body.extend_from_slice(format!("{year:04}{month:02}{day:02}").as_bytes());
    // 顺序码 3 位。
    for i in 10..13 {
        body.push(b'0' + digit(i) as u8);
    }
    String::from_utf8(body).expect("纯 ASCII 数字")
}

/// `year-month` 当月天数(闰年二月 29)。
fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 31,
    }
}

/// 18 位身份证令牌:按 digest 偏移渲染 body,校验位为 `X` 时**换偏移重算
/// 直到数字**(2026-10-22 台账 #87)。
///
/// 还原是 Aho-Corasick 字节级精确匹配(区分大小写):校验位为 `X` 的令牌
/// 一旦被模型写成小写 `x` 就还原不回来。故在生成期回避 `X` —— 每个偏移
/// 只有 1/11 概率得 `X`,32 个偏移全中的概率约 11⁻³²;真走到那一步仍返回
/// 校验位合法的 `X` 形态(绝不 panic,也绝不产出校验位非法的令牌)。
fn render_id_cn_18(digest: &[u8; 32]) -> String {
    let mut fallback = String::new();
    for offset in 0..digest.len() {
        let body = id_cn_body(digest, offset);
        let check = crate::llm::scrub::cn_id_check_char(body.as_bytes());
        if check.is_ascii_digit() {
            return format!("{body}{check}");
        }
        fallback = format!("{body}{check}");
    }
    fallback
}

/// 扫描 span。`prio` 为重叠消解优先级:用户令牌表 0..n(最长真值优先,
/// `new`/`set_user_map` 已按真值长度降序排好),检测规则 n+rule_idx;
/// 按 (start, prio) 排序,先扫到者优先,重叠者丢弃(brief:按 start 排序、
/// 规则序优先去重叠)。
struct Span {
    start: usize,
    end: usize,
    prio: usize,
    kind: SpanKind,
    /// true = 只记 Warned 不替换(动作矩阵裁决为「观察」)。
    warn_only: bool,
    /// 命中置信度(spec §6.1)与决策短码(spec §6.2):随命中一起落进
    /// `TokenHit`,便于本地隐私明细按内容类型 / 置信度聚合。
    confidence: MatchConfidence,
    reason: &'static str,
}

enum SpanKind {
    /// 用户令牌表下标。去重前的候选不复制用户配置的令牌。
    User(usize),
    /// 检测规则:规则表下标,令牌 = HMAC 内容寻址渲染。
    Rule(usize),
}

fn json_string_escape_overhead(text: &str) -> usize {
    text.bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | b'\r' | b'\n' | b'\t' | 0x08 | 0x0c => 1,
            0x00..=0x1f => 5,
            _ => 0,
        })
        .sum()
}

// ─── 既有占位符保护(2026-10-26 Task 1,spec §7.1)────────────────────────
//
// 入站文本里可能已经含有此前请求生成的令牌(多轮对话历史会原样重放)。
// 令牌若被自动规则二次令牌化,就会形成 `R → A → B` 令牌链:模型每轮看到的
// 都是不同的替身,响应还原也只能回到上一层。既有占位符必须在自动规则扫描
// 前被识别并**原样保留**。
//
// 候选两类(spec §7.1):
// 1. 当前 vault 里已有的自动生成 token(全量参与);
// 2. 用户令牌表中**本身会被自动规则命中**的目标 token —— 空 token、空白
//    token 与不会命中自动规则的普通别名不进候选(短别名会改变全文扫描面)。
//
// vault token、会被自动规则命中的用户 token、普通别名分三个
// Aho-Corasick LeftmostLongest 扫描,优先级依次降低;低优先级只搜索高优先级
// span 之外的区间。共享边界闸在编码时加入匹配模式,无效候选不能吞掉重叠命中。

const REFERENCE_ESCAPE: u8 = 0xfd;
const REFERENCE_END: u8 = 0xfe;
const REFERENCE_START: u8 = 0xff;

#[cfg(test)]
thread_local! {
    static REFERENCE_ENCODINGS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// 每个间隙先写右边界再写左边界，使相邻 token 的编码匹配不重叠。
// 被转义的输入字节不会与这些标记混淆。
fn encode_reference_text(text: &[u8]) -> Vec<u8> {
    #[cfg(test)]
    REFERENCE_ENCODINGS.with(|count| count.set(count.get() + 1));
    let mut encoded = Vec::with_capacity(text.len());
    for at in 0..=text.len() {
        if has_token_boundaries(text, 0, at) {
            encoded.push(REFERENCE_END);
        }
        if has_token_boundaries(text, at, text.len()) {
            encoded.push(REFERENCE_START);
        }
        if let Some(&byte) = text.get(at) {
            if byte >= REFERENCE_ESCAPE {
                encoded.push(REFERENCE_ESCAPE);
                encoded.push(byte - REFERENCE_ESCAPE);
            } else {
                encoded.push(byte);
            }
        }
    }
    encoded
}

fn build_reference_matcher(tokens: &[String]) -> Option<AhoCorasick> {
    if tokens.is_empty() {
        return None;
    }
    let patterns: Vec<Vec<u8>> = tokens
        .iter()
        .map(|token| {
            let encoded = encode_reference_text(token.as_bytes());
            // 开头只保留左标记，末尾只保留右标记；另一侧标记不一定存在。
            // 有效的外边界保证外邻字节不是字母数字，故内部间隙的边界判定
            // 与以独立 token 编码时一致，包括紧邻两端的标点。
            let begin = usize::from(encoded[0] == REFERENCE_END);
            let end = encoded.len() - usize::from(encoded.last() == Some(&REFERENCE_START));
            encoded[begin..end].to_vec()
        })
        .collect();
    let max_len = patterns.iter().map(Vec::len).max().unwrap_or(0);
    Some(build_token_matcher(
        MatchKind::LeftmostLongest,
        max_len,
        &patterns,
    ))
}

// 从编码流单向映射偏移，不为多 MB 文本分配逐字节映射表。
struct ReferenceCursor<'a> {
    encoded: &'a [u8],
    index: usize,
    raw: usize,
}

impl<'a> ReferenceCursor<'a> {
    fn new(encoded: &'a [u8]) -> Self {
        Self {
            encoded,
            index: 0,
            raw: 0,
        }
    }

    fn step(&mut self) {
        match self.encoded[self.index] {
            REFERENCE_START | REFERENCE_END => self.index += 1,
            REFERENCE_ESCAPE => {
                self.index += 2;
                self.raw += 1;
            }
            _ => {
                self.index += 1;
                self.raw += 1;
            }
        }
    }

    fn gap(&mut self, raw: usize) -> (usize, usize) {
        while self.raw < raw {
            self.step();
        }
        let begin = self.index;
        while self.index < self.encoded.len()
            && matches!(self.encoded[self.index], REFERENCE_START | REFERENCE_END)
        {
            self.index += 1;
        }
        (begin, self.index)
    }

    fn raw_at(&mut self, index: usize) -> usize {
        while self.index < index {
            self.step();
        }
        self.raw
    }
}

/// 请求级既有占位符作用域:一次构建,请求内多段文本复用。
///
/// 构建成本随 vault 条目数线性增长(实测 4096 条 ≈ 数十毫秒),故**按请求
/// 构建一次**,而不是每段字符串重建(多 MB 请求会放大成「段数 × 构建」)。
/// 作用域本体由 [`Tokenizer`] 按**映射代际**缓存(见 `placeholder_scope`)。
pub struct PlaceholderScope {
    vault_ac: Option<AhoCorasick>,
    vault_tokens: Vec<String>,
    user_protected_ac: Option<AhoCorasick>,
    user_protected_tokens: Vec<String>,
    alias_ac: Option<AhoCorasick>,
    alias_tokens: Vec<String>,
    first_bytes: [u64; 4],
    prefix_ac: Option<AhoCorasick>,
}

// 限制额外自动机的输入。超过预算时退回首字节筛选，不能漏掉候选。
const REFERENCE_PREFIX_BYTES: usize = 8;
const REFERENCE_PREFIX_BUDGET: usize = 64 * 1024;

fn reference_prefix_matcher<'a>(tokens: impl Iterator<Item = &'a String>) -> Option<AhoCorasick> {
    let mut prefixes = HashSet::new();
    let mut bytes = 0usize;
    for token in tokens {
        let token = token.as_bytes();
        if token.is_empty() {
            continue;
        }
        let prefix = &token[..token.len().min(REFERENCE_PREFIX_BYTES)];
        if !prefixes.contains(prefix) {
            bytes += prefix.len();
            if bytes > REFERENCE_PREFIX_BUDGET {
                return None;
            }
            prefixes.insert(prefix);
        }
    }
    if prefixes.is_empty() {
        return None;
    }
    Some(build_token_matcher(
        MatchKind::Standard,
        REFERENCE_PREFIX_BYTES,
        prefixes,
    ))
}

fn reference_first_bytes<'a>(tokens: impl Iterator<Item = &'a String>) -> [u64; 4] {
    let mut bits = [0_u64; 4];
    for token in tokens {
        if let Some(&byte) = token.as_bytes().first() {
            bits[usize::from(byte) / 64] |= 1_u64 << (byte % 64);
        }
    }
    bits
}

/// 扫描一个优先级的候选;higher_priority 必须已按 start 排序且互不重叠。
fn scan_token_references<'a>(
    ac: &Option<AhoCorasick>,
    tokens: &'a [String],
    encoded: &[u8],
    text_len: usize,
    higher_priority: &[(usize, usize)],
    protect: bool,
    referenced_tokens: &mut HashSet<&'a str>,
    remaining: &mut usize,
) -> Result<Vec<(usize, usize)>, TokenizeError> {
    let mut spans = Vec::new();
    let Some(ac) = ac else {
        return Ok(spans);
    };
    let mut bounds = ReferenceCursor::new(encoded);
    let mut matches = ReferenceCursor::new(encoded);
    let mut previous_end = 0;
    for &(start, end) in higher_priority
        .iter()
        .chain(std::iter::once(&(text_len, text_len)))
    {
        let (begin, _) = bounds.gap(previous_end);
        let (_, finish) = bounds.gap(start);
        for m in ac.find_iter(Input::new(encoded).span(begin..finish)) {
            let raw_start = matches.raw_at(m.start());
            let raw_end = matches.raw_at(m.end());
            if protect {
                reserve_matches(remaining, 1)?;
                spans.push((raw_start, raw_end));
            }
            referenced_tokens.insert(tokens[m.pattern().as_usize()].as_str());
        }
        previous_end = end;
    }
    Ok(spans)
}

impl PlaceholderScope {
    /// 文本里的既有占位符 span(左闭右开,字节偏移)。
    pub fn spans(&self, text: &str) -> ProtectedSpans<'_> {
        let mut remaining = usize::MAX;
        self.bounded_spans(text, &mut remaining)
            .expect("unbounded reference scan")
    }

    fn bounded_spans(
        &self,
        text: &str,
        remaining: &mut usize,
    ) -> Result<ProtectedSpans<'_>, TokenizeError> {
        if self.first_bytes == [0; 4] {
            return Ok(ProtectedSpans::default());
        }
        if !text
            .bytes()
            .any(|byte| self.first_bytes[usize::from(byte) / 64] & (1_u64 << (byte % 64)) != 0)
        {
            return Ok(ProtectedSpans::default());
        }
        if self.prefix_ac.as_ref().is_some_and(|ac| !ac.is_match(text)) {
            return Ok(ProtectedSpans::default());
        }
        let encoded = encode_reference_text(text.as_bytes());
        let mut referenced_tokens = HashSet::new();
        let mut spans = scan_token_references(
            &self.vault_ac,
            &self.vault_tokens,
            &encoded,
            text.len(),
            &[],
            true,
            &mut referenced_tokens,
            remaining,
        )?;
        let user_spans = scan_token_references(
            &self.user_protected_ac,
            &self.user_protected_tokens,
            &encoded,
            text.len(),
            &spans,
            true,
            &mut referenced_tokens,
            remaining,
        )?;
        spans.extend(user_spans);
        spans.sort_unstable_by_key(|(start, _)| *start);
        scan_token_references(
            &self.alias_ac,
            &self.alias_tokens,
            &encoded,
            text.len(),
            &spans,
            false,
            &mut referenced_tokens,
            remaining,
        )?;
        Ok(ProtectedSpans {
            spans,
            referenced_tokens,
        })
    }
}

const REQUEST_MATCH_LIMIT: usize = 128 * 1024;
const REQUEST_HIT_BYTES_LIMIT: usize = 64 * 1024 * 1024;

fn reserve_matches(remaining: &mut usize, count: usize) -> Result<(), TokenizeError> {
    *remaining = remaining
        .checked_sub(count)
        .ok_or(TokenizeError::RequestMatchLimit)?;
    Ok(())
}

/// 受保护 span 集合(既有占位符)。
///
/// 各优先级 AC LeftmostLongest 的命中互不重叠;跨优先级合并后再按 start
/// 排序,故重叠判定可走**二分**(找第一个 `end > start` 的 span):命中数 ×
/// span 数的放大器收口成 O(命中数 × log span 数)。`probes` 累计二分探测
/// 次数(复杂度硬顶的可测计数)。
#[derive(Debug, Default, Clone)]
pub struct ProtectedSpans<'a> {
    spans: Vec<(usize, usize)>,
    referenced_tokens: HashSet<&'a str>,
}

impl ProtectedSpans<'_> {
    /// 重叠关系:None = 不重叠;Some(true) = 完整落在某个占位符内;
    /// Some(false) = 只有部分重叠或命中范围包住了占位符。
    fn overlap_coverage(&self, start: usize, end: usize, probes: &mut u64) -> Option<bool> {
        let mut lo = 0usize;
        let mut hi = self.spans.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            *probes += 1;
            if self.spans[mid].1 <= start {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        // spans 互不重叠且按 start 升序 → 第一个 end > start 的 span 是唯一
        // 可能与 [start, end) 重叠的候选。
        self.spans
            .get(lo)
            .and_then(|&(s, e)| (s < end).then_some(s <= start && end <= e))
    }

    /// 受保护 span 数量(语义断言用)。
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
}

pub struct Tokenizer {
    /// 32B HMAC 密钥(`config::token_key`,本机首启随机生成)。
    key: [u8; 32],
    /// token → 真值(§6.4 还原索引;进程内存态,不落盘)。
    vault: HashMap<String, String>,
    /// 活跃 vault 淘汰的映射恢复历史(同为 `VAULT_CAP` 上限);继续参与
    /// 占位符保护与响应还原,两级都满时拒绝新增,不静默丢映射。
    retired_vault: HashMap<String, String>,
    /// 含内部恢复边界的令牌才可能与完整标识符 token 包含/交叉重叠。
    /// 常规完整单元之间无需逐对比较,避免满 vault 连续登记退化成平方扫描。
    overlap_sensitive_tokens: HashSet<String>,
    /// vault 插入序(超 `VAULT_CAP` 弹最旧进恢复历史)。
    vault_order: VecDeque<String>,
    vault_bytes: usize,
    vault_bytes_limit: usize,
    /// 请求准备时延后移入恢复历史，失败只摘本批新登记。
    preparing_request: bool,
    pub(super) request_expansion_limit: usize,
    request_expansion_remaining: usize,
    pub(super) request_match_limit: usize,
    request_match_remaining: usize,
    request_hit_bytes_remaining: usize,
    /// (真值, 指定令牌),按真值长度降序(最长真值优先)。
    user_map: Vec<(String, String)>,
    /// 长文本先筛出出现过的自定义真值，再按原有字面匹配顺序取 span。
    user_truth_filter: std::sync::OnceLock<Option<RegexSet>>,
    /// 目标令牌的自动规则分类只随用户表变化，与 vault 代际无关。
    user_alias_auto_hits: std::sync::OnceLock<Vec<bool>>,
    /// 检测规则表:`scrub::gateway_rules()` + 网关补充规则(bare sk- 16+,
    /// 插在高熵兜底之前 —— 具体前缀规则恒赢泛化熵,与 scrub 哲学一致)。
    rules: Vec<GatewayRule>,
    /// 与 `rules` 对齐的「宽松边界」正则(仅公开协议 ID body 补扫用;
    /// 见 `boundary_relaxed`)。模式里没有 `_` 或编译失败 → None。
    relaxed_rules: Vec<Option<Regex>>,
    /// 映射代际(vault / user_map 任一变化即 +1)。既有占位符作用域按代际
    /// 缓存:代际变了才重建,**绝不返回陈旧作用域**。
    mapping_gen: u64,
    /// 缓存的作用域快照(代际 → 作用域)。作用域本体用 `Arc` 共享,缓存
    /// 命中只克隆引用计数(不复制自动机)。
    scope_cache: Option<(u64, Arc<PlaceholderScope>)>,
    /// 全局恢复映射的交叉边界验证按同一代际缓存,请求内只复制实际命中。
    restore_validation: std::sync::OnceLock<Result<(), TokenizeError>>,
    /// 仅服务端续会请求使用全量匹配表。同代映射只复制、编译一次。
    full_restore_cache: std::sync::OnceLock<Result<RestoreMatcher, TokenizeError>>,
    #[cfg(test)]
    pub(super) full_restore_builds: std::cell::Cell<usize>,
    /// 作用域构建次数(语义硬顶:重复请求不得重建)。
    scope_builds: u64,
    /// 作用域缓存命中次数。
    scope_cache_hits: u64,
    /// 受保护 span 的二分探测次数(复杂度硬顶:命中数 × span 数的放大器
    /// 收口成 O(命中数 × log span 数))。
    overlap_probes: u64,
    /// 本请求内被保护的既有占位符 span 计数(2026-10-26 Task 5,零内容
    /// 请求事件记账用;`take_existing_placeholder_count` 读取并清零)。
    existing_placeholder_spans: u64,
    /// 本请求实际引用或生成的 token;响应只允许恢复这一集合。
    restore_scope: HashSet<String>,
    /// Responses 服务端历史可能引用当前请求体中未出现的旧 token。
    restore_all: bool,
}

pub(super) enum RequestRestore {
    Referenced(Vec<(String, String)>),
    ServerHistory(RestoreMatcher),
}

impl RequestRestore {
    pub(super) fn into_matcher(self) -> RestoreMatcher {
        match self {
            Self::Referenced(entries) => entries.into(),
            Self::ServerHistory(matcher) => matcher,
        }
    }
}

struct VaultTransaction<'a> {
    tokenizer: &'a mut Tokenizer,
    start: usize,
    committed: bool,
}

impl Drop for VaultTransaction<'_> {
    fn drop(&mut self) {
        let tok = &mut self.tokenizer;
        tok.preparing_request = false;
        if self.committed {
            tok.retire_oldest();
            return;
        }
        if tok.vault_order.len() > self.start {
            for token in tok.vault_order.drain(self.start..) {
                let truth = tok.vault.remove(&token).expect("登记顺序与映射同批更新");
                tok.vault_bytes -= token.len() + truth.len();
                tok.overlap_sensitive_tokens.remove(&token);
            }
            tok.invalidate_mapping_caches();
        }
        tok.begin_request();
    }
}

/// 构造「把 `_` 当词边界」的宽松正则(仅公开协议 ID body 补扫用)。
///
/// 背景(2026-10-24 review 阻塞-1):具名规则普遍用 `\b` 锚定,而 `_` 是
/// 单词字符 —— secret 前还有 `_` 分隔片段(`call_x_gho_…`)、或后面还接
/// 单词字符(`call_gho_…_x`)时,`\b` 两端都不成立,整条规则失配,再被公开
/// 协议 ID 豁免吞掉。这里把**文本与模式**里的 `_` 同时替换成非单词哨兵
/// `\x01`(1 字节,偏移不变),等价于「`_` 算边界」;字符类里的 `_`
/// (`[A-Za-z0-9_\-]`)替换后仍是等价类,不受影响。
///
/// 模式本身不含 `_` 时返回 None(复用原正则即可 —— 边界问题由**文本**侧
/// 的 `_` → `\x01` 变换修复,例如 `\bSK[0-9a-f]{32}\b` / `\bLTAI…`)。
///
/// 只用于 body 补扫(文本已被替换成同一形态),不影响正常全文本扫描。
fn boundary_relaxed(pattern: &str) -> Option<Regex> {
    if !pattern.contains('_') {
        return None;
    }
    Regex::new(&pattern.replace('_', r"\x01")).ok()
}

/// body 宽松文本:`_` → `\x01`(与 `boundary_relaxed` 的模式变换同口径)。
fn relaxed_body(body: &str) -> String {
    body.replace('_', "\u{1}")
}

impl Tokenizer {
    pub fn new(key: [u8; 32], user_map: Vec<(String, String)>) -> Self {
        let mut rules = crate::llm::scrub::gateway_rules();
        // 网关补充规则插在 entropy-string(恒最后)之前。
        let pos = rules
            .iter()
            .position(|r| r.category == "entropy-string")
            .unwrap_or(rules.len());
        rules.insert(
            pos,
            GatewayRule {
                category: "deepseek-key",
                re: &GATEWAY_BARE_SK_RE,
                shape: Shape::PreservePrefixAlnum { prefix_len: 3 },
                redact_by_default: true,
                post_filter: Some(bare_sk_post),
            },
        );
        let relaxed_rules: Vec<Option<Regex>> = rules
            .iter()
            .map(|r| boundary_relaxed(r.re.as_str()))
            .collect();
        Self {
            key,
            vault: HashMap::new(),
            retired_vault: HashMap::new(),
            overlap_sensitive_tokens: HashSet::new(),
            vault_order: VecDeque::new(),
            vault_bytes: 0,
            vault_bytes_limit: VAULT_BYTES_LIMIT,
            preparing_request: false,
            request_expansion_limit: REQUEST_EXPANSION_LIMIT,
            request_expansion_remaining: REQUEST_EXPANSION_LIMIT,
            request_match_limit: REQUEST_MATCH_LIMIT,
            request_match_remaining: REQUEST_MATCH_LIMIT,
            request_hit_bytes_remaining: REQUEST_HIT_BYTES_LIMIT,
            user_map: sort_user_map(normalize_user_map(user_map)),
            user_truth_filter: std::sync::OnceLock::new(),
            user_alias_auto_hits: std::sync::OnceLock::new(),
            rules,
            relaxed_rules,
            mapping_gen: 0,
            scope_cache: None,
            restore_validation: std::sync::OnceLock::new(),
            full_restore_cache: std::sync::OnceLock::new(),
            #[cfg(test)]
            full_restore_builds: std::cell::Cell::default(),
            scope_builds: 0,
            scope_cache_hits: 0,
            overlap_probes: 0,
            existing_placeholder_spans: 0,
            restore_scope: HashSet::new(),
            restore_all: false,
        }
    }

    /// 既有占位符作用域(按映射代际缓存)。
    ///
    /// 代际(`mapping_gen`)在 vault / user_map **任一变化**时 +1(新增登记、
    /// FIFO 淘汰、换表)。代际不变 → 直接复用缓存的作用域(不重建自动机);
    /// 代际变了 → 重建并替换缓存。**绝不返回陈旧作用域**。
    ///
    /// 缓存命中只克隆 `Arc`(引用计数),不复制自动机;缓存条目有界(一份)。
    pub fn placeholder_scope(&mut self) -> Arc<PlaceholderScope> {
        let cached = match &self.scope_cache {
            Some((gen, scope)) if *gen == self.mapping_gen => Some(Arc::clone(scope)),
            _ => None,
        };
        if let Some(scope) = cached {
            self.scope_cache_hits += 1;
            return scope;
        }
        let scope = Arc::new(self.build_placeholder_scope());
        self.scope_builds += 1;
        self.scope_cache = Some((self.mapping_gen, Arc::clone(&scope)));
        scope
    }

    /// 作用域构建次数(语义硬顶:重复请求不得重建)。
    pub fn scope_build_count(&self) -> u64 {
        self.scope_builds
    }

    /// 作用域缓存命中次数。
    pub fn scope_cache_hit_count(&self) -> u64 {
        self.scope_cache_hits
    }

    /// 受保护 span 的二分探测次数(复杂度硬顶)。
    pub fn overlap_probe_count(&self) -> u64 {
        self.overlap_probes
    }

    pub fn begin_request(&mut self) {
        self.existing_placeholder_spans = 0;
        self.restore_scope.clear();
        self.restore_all = false;
        self.request_expansion_remaining = self.request_expansion_limit;
        self.request_match_remaining = self.request_match_limit;
        self.request_hit_bytes_remaining = REQUEST_HIT_BYTES_LIMIT;
    }

    pub(super) fn request_match_budget_remaining(&self) -> usize {
        debug_assert!(self.preparing_request);
        self.request_match_remaining
    }

    /// 重编码文本载体之前扣除 base64 比解码后文本多占用的增量。
    pub(super) fn reserve_carrier_expansion(&mut self, bytes: usize) -> Result<(), TokenizeError> {
        self.request_expansion_remaining = self
            .request_expansion_remaining
            .checked_sub(bytes)
            .ok_or(TokenizeError::RequestExpansionLimit)?;
        Ok(())
    }

    /// 将请求转换和还原快照校验放在同一事务，任何失败只回滚本批新增。
    pub(super) fn with_vault_transaction<T, E>(
        &mut self,
        prepare: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        debug_assert!(!self.preparing_request);
        self.preparing_request = true;
        let mut transaction = VaultTransaction {
            start: self.vault_order.len(),
            tokenizer: self,
            committed: false,
        };
        let result = prepare(transaction.tokenizer);
        transaction.committed = result.is_ok();
        result
    }

    pub fn allow_historical_restore(&mut self) {
        self.restore_all = true;
    }

    /// 读取并清零「既有占位符保护段数」(2026-10-26 Task 5):
    /// `before_request` 在每个请求边界取一次,随零内容请求事件落账。
    pub fn take_existing_placeholder_count(&mut self) -> u64 {
        std::mem::take(&mut self.existing_placeholder_spans)
    }

    /// 构建请求级既有占位符作用域(spec §7.1)。
    ///
    /// 候选 = ① 活跃 vault 与淘汰恢复历史里的自动 token(全量参与);
    /// ② 用户令牌表里**本身会被自动规则命中**的目标 token(空 / 空白 token
    /// 与不会命中自动规则的普通别名不进候选)。
    fn build_placeholder_scope(&self) -> PlaceholderScope {
        let mut vault_tokens: Vec<String> = self
            .vault
            .keys()
            .chain(self.retired_vault.keys())
            .filter(|token| !token.is_empty())
            .cloned()
            .collect();
        vault_tokens.sort();
        vault_tokens.dedup();
        let mut user_protected_tokens = Vec::new();
        let mut alias_tokens = Vec::new();
        let auto_hits = self.user_alias_auto_hits.get_or_init(|| {
            self.user_map
                .iter()
                .map(|(_, token)| self.auto_rule_hits(token))
                .collect()
        });
        for ((_, token), &auto_hit) in self.user_map.iter().zip(auto_hits) {
            if token.is_empty()
                || self.vault.contains_key(token)
                || self.retired_vault.contains_key(token)
            {
                continue;
            }
            if auto_hit {
                user_protected_tokens.push(token.clone());
            } else {
                alias_tokens.push(token.clone());
            }
        }
        user_protected_tokens.sort();
        user_protected_tokens.dedup();
        alias_tokens.sort();
        alias_tokens.dedup();
        let first_bytes = reference_first_bytes(
            vault_tokens
                .iter()
                .chain(&user_protected_tokens)
                .chain(&alias_tokens),
        );
        let prefix_ac = reference_prefix_matcher(
            vault_tokens
                .iter()
                .chain(&user_protected_tokens)
                .chain(&alias_tokens),
        );
        PlaceholderScope {
            vault_ac: build_reference_matcher(&vault_tokens),
            vault_tokens,
            user_protected_ac: build_reference_matcher(&user_protected_tokens),
            user_protected_tokens,
            alias_ac: build_reference_matcher(&alias_tokens),
            alias_tokens,
            first_bytes,
            prefix_ac,
        }
    }

    /// 该字符串是否会被自动规则命中。
    ///
    /// 判定**复用主扫描的同一套规则收集逻辑**(`collect_rule_spans`,档位取
    /// Strict = 「任何档位下会命中的规则全集」),不另立一套判定 —— 避免
    /// 两套口径漂移(主扫描含宽松边界补扫与 post filter,候选判定同样含)。
    ///
    /// 档位无关是刻意的:作用域按映射代际缓存,不按档位缓存;某档不跑的规则
    /// 在别的档会跑,进候选集合最坏只是「多保护了一段本来就不会被替换的
    /// 文本」(该档规则不触发时保护与否无差别)。
    fn auto_rule_hits(&self, candidate: &str) -> bool {
        if candidate.is_empty() {
            return false;
        }
        let protected = ProtectedSpans::default();
        let mut probes = 0u64;
        let mut remaining = REQUEST_MATCH_LIMIT;
        self.collect_rule_spans(
            candidate,
            ScrubLevel::Strict,
            true,
            &protected,
            &mut probes,
            &FieldContext::unknown(),
            &mut remaining,
        )
        .map(|spans| !spans.is_empty())
        .unwrap_or(true)
    }

    fn user_truth_matches(&self, text: &str) -> Option<regex::SetMatches> {
        // 少量字面搜索或短字段直接走 match_indices，省去集合匹配开销。
        if text.len() < USER_TRUTH_FILTER_MIN_TEXT_BYTES
            || self
                .user_map
                .get(USER_TRUTH_FILTER_MIN_PATTERNS - 1)?
                .0
                .is_empty()
        {
            return None;
        }
        self.user_truth_filter
            .get_or_init(|| {
                let truths = self
                    .user_map
                    .iter()
                    .map(|(truth, _)| truth.as_str())
                    .take_while(|truth| !truth.is_empty());
                // 索引预算独立于用户表。编译超限时继续逐项扫描。
                if truths.clone().map(str::len).sum::<usize>() > USER_TRUTH_FILTER_MAX_PATTERN_BYTES
                {
                    return None;
                }
                RegexSet::new(truths.map(regex::escape)).ok()
            })
            .as_ref()
            .map(|filter| filter.matches(text))
    }

    /// level 语义(§14.6 收窄后):Minimal 只跑 secret;Balanced + PII;Strict + 高熵兜底 redact
    ///
    /// 令牌映射冲突(`token → truth` 不唯一)时 fail-closed:返回
    /// `Err(TokenizeError::Conflict)`,不产出任何输出(旧映射保留)。
    pub fn tokenize(
        &mut self,
        text: &str,
        level: crate::llm::scrub::ScrubLevel,
    ) -> Result<(String, Vec<TokenHit>), TokenizeError> {
        self.tokenize_scoped(text, level, true)
    }

    /// `allow_entropy = false` 时跳过高熵兜底规则(其余规则不受影响)。
    /// 合法 base64 二进制载荷由 pipeline 整体绕过文本令牌化,不经过此开关。
    ///
    /// 本入口自带一份请求级既有占位符作用域(单段文本的便捷调用);生产
    /// 多段文本路径走 [`Tokenizer::tokenize_scoped_with`] 复用同一份作用域。
    pub fn tokenize_scoped(
        &mut self,
        text: &str,
        level: crate::llm::scrub::ScrubLevel,
        allow_entropy: bool,
    ) -> Result<(String, Vec<TokenHit>), TokenizeError> {
        let scope = self.placeholder_scope();
        self.tokenize_scoped_with(&scope, text, level, allow_entropy)
    }

    /// 请求内复用同一份既有占位符作用域(一次构建,多段文本复用)。
    pub fn tokenize_scoped_with(
        &mut self,
        scope: &PlaceholderScope,
        text: &str,
        level: crate::llm::scrub::ScrubLevel,
        allow_entropy: bool,
    ) -> Result<(String, Vec<TokenHit>), TokenizeError> {
        self.tokenize_scoped_with_context(
            scope,
            text,
            level,
            allow_entropy,
            &FieldContext::unknown(),
        )
    }

    /// 带字段上下文的令牌化(2026-10-26 Task 2,spec §6.2)。
    ///
    /// 上下文说明「这条文本在协议里是什么内容」(散文 / 工具载荷 / 工具
    /// 结果 / 协议元数据 / 内联媒体 / 未知);动作裁决统一交给
    /// [`decide_action`] —— 本函数不再自己按档位猜要不要改写。
    ///
    /// 无上下文的旧语义 = [`FieldContext::unknown`]。
    pub fn tokenize_with_context(
        &mut self,
        text: &str,
        level: crate::llm::scrub::ScrubLevel,
        allow_entropy: bool,
        context: &FieldContext,
    ) -> Result<(String, Vec<TokenHit>), TokenizeError> {
        let scope = self.placeholder_scope();
        self.tokenize_scoped_with_context(&scope, text, level, allow_entropy, context)
    }

    /// 返回独立文本的兼容入口。
    pub fn tokenize_scoped_with_context(
        &mut self,
        scope: &PlaceholderScope,
        text: &str,
        level: crate::llm::scrub::ScrubLevel,
        allow_entropy: bool,
        context: &FieldContext,
    ) -> Result<(String, Vec<TokenHit>), TokenizeError> {
        let (replacement, hits) =
            self.replace_scoped_with_context(scope, text, level, allow_entropy, context)?;
        Ok((replacement.unwrap_or_else(|| text.to_owned()), hits))
    }

    /// 复用请求作用域，只在内容变化时返回替换文本。观察命中仍完整记录。
    pub(super) fn replace_scoped_with_context(
        &mut self,
        scope: &PlaceholderScope,
        text: &str,
        level: ScrubLevel,
        allow_entropy: bool,
        context: &FieldContext,
    ) -> Result<(Option<String>, Vec<TokenHit>), TokenizeError> {
        // ── 0. 既有占位符(§7.1):vault 旧 token + 会被自动规则命中的用户
        //    目标 token。命中的 span 原样保留,自动规则不得覆盖。
        let mut remaining = if self.preparing_request {
            self.request_match_remaining
        } else {
            self.request_match_limit
        };
        let mut hit_bytes = if self.preparing_request {
            self.request_hit_bytes_remaining
        } else {
            REQUEST_HIT_BYTES_LIMIT
        };
        let context_bytes = context.json_path.len()
            + context.role.as_ref().map_or(0, String::len)
            + context.media_type.as_ref().map_or(0, String::len);
        let protected = scope.bounded_spans(text, &mut remaining)?;
        for &token in &protected.referenced_tokens {
            if !self.restore_scope.contains(token) {
                self.restore_scope.insert(token.to_owned());
            }
        }
        self.existing_placeholder_spans += protected.len() as u64;
        // ── 1. 收集候选 span(全部在原文上,令牌永不回扫)──────────────────
        let mut spans: Vec<Span> = Vec::new();
        let mut probes = 0u64;
        // 用户令牌表最先:字面匹配,优先级高于自动检测。
        let user_truths = self.user_truth_matches(text);
        for (i, (truth, _)) in self.user_map.iter().enumerate() {
            if truth.is_empty() || user_truths.as_ref().is_some_and(|hits| !hits.matched(i)) {
                continue;
            }
            for (start, _) in text.match_indices(truth.as_str()) {
                let end = start + truth.len();
                // 既有占位符**原样保留**(spec §7.1):用户真值恰好落在既有
                // 占位符内部时**不得改写它** —— 改写会让占位符失效(响应回显
                // 还原不回来),且下一轮继续改写 → 幂等不变量被破坏(用户令牌
                // 自身含用户真值时会自我增生)。用户显式映射在**不破坏既有
                // 占位符**的位置照常优先于自动规则;外层真值包住占位符或
                // 仅部分重叠时与自动 secret 同口径 fail-closed。
                if let Some(fully_protected) = protected.overlap_coverage(start, end, &mut probes) {
                    if !fully_protected {
                        return Err(TokenizeError::ProtectedSecretOverlap);
                    }
                    continue;
                }
                reserve_matches(&mut remaining, 1)?;
                spans.push(Span {
                    start,
                    end,
                    prio: i,
                    kind: SpanKind::User(i),
                    warn_only: false,
                    confidence: MatchConfidence::NamedSecret,
                    reason: "user_token_tokenized",
                });
            }
        }
        // 自动规则(与「用户目标 token 是否会被自动规则命中」的候选判定共用
        // 同一条收集路径 —— 避免第二套判定漂移)。
        let rule_spans = self.collect_rule_spans(
            text,
            level,
            allow_entropy,
            &protected,
            &mut probes,
            context,
            &mut remaining,
        )?;
        self.overlap_probes += probes;
        spans.extend(rule_spans);
        // ── 2. 按 (start, 规则序) 排序去重叠(只对参与替换的 span)─────────
        spans.sort_by_key(|s| (s.start, s.prio));
        let mut applied: Vec<&Span> = Vec::new();
        let mut max_end = 0usize;
        for sp in spans.iter().filter(|s| !s.warn_only) {
            if sp.start >= max_end {
                max_end = sp.end;
                applied.push(sp);
            }
        }
        // Warned span 与已替换 span 重叠时丢弃 —— 与 scrub「具体 pattern 先赢
        // 类别、entropy 最后跑」同哲学:已被 secret/PII 规则吃掉的 span 不再
        // 重复记 entropy 命中。
        //
        // Warned 之间**只去重同维度**的重叠命中:去重键 = (类别, 置信度,
        // 决策短码)。同键重叠 = 同一条命中的重复登记,去重;不同键重叠 =
        // 两类不同的命中(例如一段文本同时命中「形态 PII(观察)」与「高熵
        // (观察)」),**各自保留** —— Task 5 的隐私明细要按 category /
        // confidence / decision_reason 三个维度聚合,吞掉就少了一类事实。
        let mut warned: Vec<&Span> = Vec::new();
        let mut warned_end: HashMap<(&'static str, MatchConfidence, &'static str), usize> =
            HashMap::new();
        // 两组片段都按起点排序，已替换片段互不重叠。相邻告警共用扫描位置，
        // 避免带大量命中的长工具结果在共享 tokenizer 锁内反复扫描同一批替换。
        let mut applied_by_start = applied.iter().peekable();
        for sp in spans.iter().filter(|s| s.warn_only) {
            while applied_by_start.peek().is_some_and(|a| a.end <= sp.start) {
                applied_by_start.next();
            }
            if applied_by_start.peek().is_some_and(|a| a.start < sp.end) {
                continue;
            }
            let category = match &sp.kind {
                SpanKind::Rule(ridx) => self.rules[*ridx].category,
                SpanKind::User(_) => CATEGORY_USER_TOKEN, // 不可达:user span 恒替换
            };
            let key = (category, sp.confidence, sp.reason);
            if warned_end.get(&key).is_some_and(|end| sp.start < *end) {
                continue;
            }
            warned_end.insert(key, sp.end);
            warned.push(sp);
        }

        // ── 3. 一次重建输出 + 登记 vault + 命中计数 ───────────────────────
        let has_replacements = !applied.is_empty();
        let mut out = if has_replacements {
            String::with_capacity(text.len())
        } else {
            String::new()
        };
        let mut cursor = 0usize;
        let mut hits: Vec<(usize, TokenHit)> = Vec::new();
        let mut replacements = Vec::new();
        let mut new_leaf_tokens = HashSet::new();
        let mut expansion_remaining = if self.preparing_request {
            self.request_expansion_remaining
        } else {
            self.request_expansion_limit
        };
        for sp in applied {
            let Some(raw) = text.get(sp.start..sp.end) else {
                continue; // 防御:非 UTF-8 边界(现有规则不会产生)
            };
            let (token, category) = match &sp.kind {
                SpanKind::User(index) => (
                    Cow::Borrowed(self.user_map[*index].1.as_str()),
                    CATEGORY_USER_TOKEN,
                ),
                SpanKind::Rule(ridx) => {
                    let rule = &self.rules[*ridx];
                    let digest = digest_for(&self.key, rule.category, raw);
                    (
                        Cow::Owned(render_token(rule.shape, rule.category, raw, &digest)),
                        rule.category,
                    )
                }
            };
            // 逐次命中扣费，重复使用同一 vault 映射也会扩展请求。先检查，
            // 再复制别名或扩容输出、明细。旧盘别名还可能需要 JSON 转义。
            let mut growth = token.len().saturating_sub(raw.len());
            let escape_overhead = json_string_escape_overhead(&token);
            if escape_overhead != 0 {
                growth = growth.max(
                    (token.len() + escape_overhead)
                        .saturating_sub(raw.len() + json_string_escape_overhead(raw)),
                );
            }
            expansion_remaining = expansion_remaining
                .checked_sub(growth)
                .ok_or(TokenizeError::RequestExpansionLimit)?;
            reserve_matches(&mut hit_bytes, raw.len() + token.len() + context_bytes)?;
            let token = token.into_owned();
            // 令牌 → 真值 必须唯一:同 token 指向不同 truth 时 fail-closed。
            if !token.is_empty() && !self.restore_scope.contains(&token) {
                new_leaf_tokens.insert(token.clone());
            }
            self.register_vault(token.clone(), raw.to_string())?;
            out.push_str(&text[cursor..sp.start]);
            let token_start = out.len();
            out.push_str(&token);
            replacements.push((sp.start..sp.end, token_start..out.len()));
            cursor = sp.end;
            hits.push((
                sp.start,
                TokenHit {
                    category,
                    action: HitAction::Tokenized,
                    bytes: raw.len(),
                    original: raw.to_string(),
                    token: Some(token),
                    context: context.clone(),
                    confidence: sp.confidence,
                    decision_reason: sp.reason,
                },
            ));
        }
        if has_replacements {
            out.push_str(&text[cursor..]);
        }
        let recoverable_leaves: HashSet<&str> = replacements
            .iter()
            .filter(|(_, range)| {
                !range.is_empty() && has_token_boundaries(out.as_bytes(), range.start, range.end)
            })
            .map(|(_, range)| &out[range.clone()])
            .collect();
        for token in new_leaf_tokens {
            if !recoverable_leaves.contains(token.as_str()) {
                // 嵌入位置只实际产生完整单元;不扩大当前请求孤立短 alias 的
                // 恢复面。此前字段或受保护引用已登记的 scope 不受影响。
                self.restore_scope.remove(&token);
            }
        }
        // 字面替换可能把令牌嵌进标识符。恢复器不能放宽边界(会误改无关
        // ID),故将实际产生的完整标识符作为恢复单元,保留用户指定的别名。
        // 同一单元内多个命中合成一个事实,使隐私明细与恢复计数使用同一 token。
        let mut units: Vec<std::ops::Range<usize>> = Vec::new();
        for (_, range) in &replacements {
            if units
                .last()
                .is_some_and(|unit| unit.start <= range.start && range.end <= unit.end)
            {
                continue;
            }
            if range.is_empty() || has_token_boundaries(out.as_bytes(), range.start, range.end) {
                continue;
            }
            let mut unit = range.clone();
            loop {
                let previous = unit.clone();
                unit = expand_token_boundaries(out.as_bytes(), unit);
                // 用户 token 可含非 E4 字符;完整包含相交的替换,不截断真值。
                let first = replacements.partition_point(|(_, other)| other.end <= unit.start);
                for (_, other) in &replacements[first..] {
                    if other.start >= unit.end {
                        break;
                    }
                    if other.start < unit.end && unit.start < other.end {
                        unit.start = unit.start.min(other.start);
                        unit.end = unit.end.max(other.end);
                    }
                }
                if unit == previous {
                    break;
                }
            }
            if let Some(last) = units.last_mut().filter(|last| unit.start <= last.end) {
                last.start = last.start.min(unit.start);
                last.end = last.end.max(unit.end);
            } else {
                units.push(unit);
            }
        }
        let original_offset = |offset: usize| {
            let index = replacements.partition_point(|(_, range)| range.end <= offset);
            index.checked_sub(1).map_or(offset, |index| {
                let (original, range) = &replacements[index];
                original.end + offset - range.end
            })
        };
        let mut restore_units = Vec::new();
        for unit in units {
            let original = original_offset(unit.start)..original_offset(unit.end);
            reserve_matches(&mut hit_bytes, unit.len() + original.len() + context_bytes)?;
            let token = out[unit.clone()].to_string();
            let truth = text[original.clone()].to_string();
            self.register_vault(token.clone(), truth.clone())?;
            restore_units.push((original, token, truth));
        }
        let mut unit_index = 0;
        let mut last_kept_unit = None;
        hits.retain_mut(|(start, hit)| {
            while restore_units
                .get(unit_index)
                .is_some_and(|(original, _, _)| original.end <= *start)
            {
                unit_index += 1;
            }
            if let Some((original, token, truth)) = restore_units
                .get(unit_index)
                .filter(|(original, _, _)| original.contains(start))
            {
                if last_kept_unit == Some(unit_index) {
                    return false;
                }
                last_kept_unit = Some(unit_index);
                *start = original.start;
                hit.bytes = truth.len();
                hit.original = truth.clone();
                hit.token = Some(token.clone());
            }
            true
        });
        for sp in warned {
            reserve_matches(&mut hit_bytes, sp.end - sp.start + context_bytes)?;
            let category = match &sp.kind {
                SpanKind::Rule(ridx) => self.rules[*ridx].category,
                SpanKind::User(_) => CATEGORY_USER_TOKEN, // 不可达:user span 恒替换
            };
            hits.push((
                sp.start,
                TokenHit {
                    category,
                    action: HitAction::Warned,
                    bytes: sp.end - sp.start,
                    original: text.get(sp.start..sp.end).unwrap_or_default().to_string(),
                    token: None,
                    context: context.clone(),
                    confidence: sp.confidence,
                    decision_reason: sp.reason,
                },
            ));
        }
        hits.sort_by_key(|(start, _)| *start);
        self.request_expansion_remaining = expansion_remaining;
        self.request_match_remaining = remaining;
        self.request_hit_bytes_remaining = hit_bytes;
        let replacement = (has_replacements && out != text).then_some(out);
        Ok((replacement, hits.into_iter().map(|(_, h)| h).collect()))
    }

    /// 自动规则的命中 span(与用户令牌表无关)。
    ///
    /// 主扫描与「用户目标 token 是否会被自动规则命中」的候选判定**共用这一
    /// 条路径**(含宽松边界补扫与 post filter),避免第二套判定漂移。
    ///
    /// `protected` 为既有占位符 span:完整落在占位符内的自动命中丢弃;
    /// 外层 secret 命中只要还覆盖占位符之外的内容就 fail-closed,不得把
    /// 整块秘密随内嵌占位符一起豁免。`probes` 累计二分探测次数。
    fn collect_rule_spans(
        &self,
        text: &str,
        level: crate::llm::scrub::ScrubLevel,
        allow_entropy: bool,
        protected: &ProtectedSpans<'_>,
        probes: &mut u64,
        context: &FieldContext,
        remaining: &mut usize,
    ) -> Result<Vec<Span>, TokenizeError> {
        use crate::gateway::action::ContentKind;
        // 此两类字段的高熵裁决恒为原样保留，连同依赖它的 PEM 预扫一起省去。
        // 具名规则、公开 ID 补扫和其他可能产生观测的规则照常进行。
        let entropy_runs = allow_entropy
            && text.len() <= ENTROPY_TEXT_CAP
            && !matches!(
                context.content_kind,
                ContentKind::ProtocolMetadata | ContentKind::InlineMedia
            );
        // PEM 块 span 每段文本只扫一次,经 ctx 供 post filter 复用(原实现
        // 每个熵候选全文本重扫,MB 级载荷上是 O(段数×文本长) 的挂起陷阱)。
        let pem_spans: Vec<(usize, usize)> = if entropy_runs {
            crate::llm::scrub::pem_block_spans(text)
        } else {
            Vec::new()
        };
        let ctx = PostFilterCtx {
            text,
            pem_spans: &pem_spans,
        };
        let mut spans: Vec<Span> = Vec::new();
        let base = self.user_map.len();
        // 公开协议 id 的 body 列表(候选只扫一遍,规则循环复用)。
        // 超限拒绝本次请求，确保所有放行的公开 ID 都经过补扫。
        let mut public_id_bodies = Vec::new();
        for matched in PUBLIC_PROTOCOL_ID_RE.find_iter(text) {
            if let Some(offset) = public_protocol_body_offset(matched.as_str()) {
                let start = matched.start() + offset;
                let body = &text[start..matched.end()];
                if !body.is_empty() {
                    reserve_matches(remaining, 1)?;
                    let relaxed = body.contains('_').then(|| relaxed_body(body));
                    public_id_bodies.push((start, body, relaxed));
                }
            }
        }
        for (ridx, rule) in self.rules.iter().enumerate() {
            let tier = tier_of(rule.category);
            // 高熵兜底:超长文本整段跳过(不 redact 也不 Warned,见
            // ENTROPY_TEXT_CAP 注释);`allow_entropy=false` 只剩测试入口,
            // 生产媒体载荷走精确校验后在 pipeline 层 Preserve,不进这里。
            if tier == Tier::Entropy && !entropy_runs {
                continue;
            }
            let full_start = spans.len();
            // 档位门控不再是「规则级」的:2026-10-26 Task 2 起动作裁决
            // 统一走 `decide_action`(内容类型 × 置信度 × 档位),规则级
            // 的 `redact_by_default` / tier 门控不再参与裁决 ——
            // 否则「同一档位在不同字段里动作不同」这条语义无法表达。
            for m in rule.re.find_iter(text) {
                let (start, end) = (m.start(), m.end());
                let Some(end) = (match rule.post_filter {
                    Some(f) => f(&ctx, start, end),
                    None => Some(end),
                }) else {
                    continue;
                };
                if let Some(fully_protected) = protected.overlap_coverage(start, end, probes) {
                    if tier == Tier::Secret && !fully_protected {
                        return Err(TokenizeError::ProtectedSecretOverlap);
                    }
                    continue;
                }
                let candidate = text.get(start..end).unwrap_or_default();
                // 2026-10-24 v2/v3:公开协议标识符豁免(仅高熵兜底,仅网关)。
                // 内嵌的具名 secret 已在上面的「公开 id body 补扫」里命中,
                // 这里直接跳过熵 span(具名优先,豁免只对干净 id 生效)。
                //
                // 前提是「该 body 确实进了补扫集合」:查不到就 fail-closed ——
                // 既不豁免、也不降级成 Warned(Balanced 下 Warned 不替换,
                // secret 仍会原样上行),改按可替换的密文 span 处理。
                let (action, reason) = if tier == Tier::Entropy {
                    match public_id_rescan_status(text, start, end, &public_id_bodies) {
                        // 干净的公开协议 id:豁免(不记命中)。
                        Some(true) => continue,
                        // 疑似公开 id 但 body 未补扫:fail-closed。
                        Some(false) => fail_closed_action(context),
                        None => decide_action_with_reason(rule.category, candidate, context, level),
                    }
                } else {
                    decide_action_with_reason(rule.category, candidate, context, level)
                };
                let (warn_only, confidence) = match action {
                    Action::Tokenized => (false, confidence_of(rule.category, candidate)),
                    Action::Warned => (true, confidence_of(rule.category, candidate)),
                    // Preserved:原样保留(不记命中)。
                    Action::Preserved => continue,
                };
                reserve_matches(remaining, 1)?;
                spans.push(Span {
                    start,
                    end,
                    prio: base + ridx,
                    kind: SpanKind::Rule(ridx),
                    warn_only,
                    confidence,
                    reason,
                });
            }
            // 公开协议 id 的 body 补扫(2026-10-24 review 阻塞-1):`call_sk-…`
            // / `toolu_gho_…` 这类「协议前缀 + 内嵌具名 secret」形态里,前缀
            // 末尾的 `_` 是单词字符,带 `\b` 的具名规则在全文本扫描中整条
            // 失配,随后又被下面的公开 ID 豁免吞掉 —— 已知 secret 会直发上游。
            //
            // 两路补扫:
            //   1. 原样扫 body —— 覆盖 secret 从 body 起点开始、`-` 分隔等形态;
            //   2. 宽松扫(`_` 视作边界,文本与模式同时替换成 `\x01`)—— 覆盖
            //      secret 前还有 `_` 片段(`call_x_gho_…`)与后接单词字符
            //      (`call_gho_…_x`)的起止边界形态。
            // 同规则的精确重复命中不重复扣请求预算。
            if tier != Tier::Entropy {
                let full_matches = full_start..spans.len();
                // 模式含 `_` 时用它自己的宽松版本;不含则复用原正则
                // (边界靠文本侧的 `_` → `\x01` 变换修复,如 `\bSK…` /
                // `\bLTAI…`)。
                let relaxed_re = self
                    .relaxed_rules
                    .get(ridx)
                    .and_then(|r| r.as_ref())
                    .unwrap_or(rule.re);
                for (body_start, body, relaxed_text) in &public_id_bodies {
                    let body_ctx = PostFilterCtx {
                        text: body,
                        pem_spans: &[],
                    };
                    let scans = std::iter::once((rule.re, *body))
                        .chain(relaxed_text.as_deref().map(|text| (relaxed_re, text)));
                    let mut previous_scan = spans.len()..spans.len();
                    for (re, src) in scans {
                        let scan_start = spans.len();
                        for im in re.find_iter(src) {
                            let (bs, be) = (im.start(), im.end());
                            let Some(be) = (match rule.post_filter {
                                Some(f) => f(&body_ctx, bs, be),
                                None => Some(be),
                            }) else {
                                continue;
                            };
                            let (start, end) = (body_start + bs, body_start + be);
                            // 每轮 find_iter 的起点有序，后过滤只收窄该候选。
                            if [full_matches.clone(), previous_scan.clone()]
                                .into_iter()
                                .any(|scan| {
                                    spans[scan]
                                        .binary_search_by_key(&(start, end), |span| {
                                            (span.start, span.end)
                                        })
                                        .is_ok()
                                })
                            {
                                continue;
                            }
                            if let Some(fully_protected) =
                                protected.overlap_coverage(start, end, probes)
                            {
                                if tier == Tier::Secret && !fully_protected {
                                    return Err(TokenizeError::ProtectedSecretOverlap);
                                }
                                continue;
                            }
                            // 补扫命中的候选文本按**原文**取(偏移换算回全文)。
                            let candidate = text.get(start..end).unwrap_or_default();
                            let (action, reason) =
                                decide_action_with_reason(rule.category, candidate, context, level);
                            let (warn_only, confidence) = match action {
                                Action::Tokenized => {
                                    (false, confidence_of(rule.category, candidate))
                                }
                                Action::Warned => (true, confidence_of(rule.category, candidate)),
                                Action::Preserved => continue,
                            };
                            reserve_matches(remaining, 1)?;
                            spans.push(Span {
                                start,
                                end,
                                prio: base + ridx,
                                kind: SpanKind::Rule(ridx),
                                warn_only,
                                confidence,
                                reason,
                            });
                        }
                        previous_scan = scan_start..spans.len();
                    }
                }
            }
        }
        Ok(spans)
    }

    /// 校验用户令牌表是否会与既有映射冲突(`token → truth` 必须唯一)。
    ///
    /// 两道判据(2026-10-26 Task 1,spec §7.1):
    /// 1. 新表内部:同一 token 指向不同 truth → 冲突;
    /// 2. 与 vault 既有登记冲突:同一 token 已指向另一个 truth → 冲突。
    ///
    /// 空 token 不参与判据(空 token 不进既有占位符候选,也不产生歧义)。
    /// 冲突只以固定哨兵 `kaya_gateway_token_conflict` 上报,**不含
    /// token / truth**。
    pub fn validate_user_map(&self, map: &[(String, String)]) -> Result<(), TokenizeError> {
        let mut seen: HashMap<&str, &str> = HashMap::new();
        for (truth, token) in map {
            // 与入库口径一致:归一后的 token 才是参与判据的那个形态。
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            if seen
                .insert(token, truth.as_str())
                .is_some_and(|old| old != truth.as_str())
                || self
                    .vault
                    .get(token)
                    .is_some_and(|old| old != truth.as_str())
                || self
                    .retired_vault
                    .get(token)
                    .is_some_and(|old| old != truth.as_str())
            {
                return Err(TokenizeError::Conflict);
            }
        }
        validate_restore_entries(
            self.vault
                .iter()
                .chain(&self.retired_vault)
                .map(|(token, truth)| (token.as_str(), truth.as_str()))
                .chain(
                    map.iter()
                        .map(|(truth, token)| (token.trim(), truth.as_str())),
                ),
        )
    }

    /// 换表:先校验冲突(冲突则整表不换,旧表保留),再按真值长度降序装入。
    ///
    /// 不能把冲突推迟到响应恢复阶段 —— 那时上游已经收到了可能被还原成
    /// 错误真值的内容。
    pub fn set_user_map(&mut self, map: Vec<(String, String)>) -> Result<(), TokenizeError> {
        self.validate_user_map(&map)?;
        let map = sort_user_map(normalize_user_map(map));
        if self.user_map != map {
            self.user_map = map;
            self.user_truth_filter.take();
            self.user_alias_auto_hits.take();
            self.invalidate_mapping_caches();
        }
        Ok(())
    }

    fn invalidate_mapping_caches(&mut self) {
        self.mapping_gen += 1;
        self.restore_validation.take();
        self.full_restore_cache.take();
    }

    pub fn vault_entries(&self) -> Vec<(String, String)> {
        self.vault_order
            .iter()
            .filter_map(|tok| {
                self.vault
                    .get(tok)
                    .map(|truth| (tok.clone(), truth.clone()))
            })
            .collect()
    }

    pub fn vault_len(&self) -> usize {
        self.vault.len()
    }

    /// 还原快照(响应还原器用):自动 vault 条目 + 用户令牌表的反向映射。
    ///
    /// 2026-10-26 fix round 1(spec §7.1「受保护用户令牌保有反向映射」):
    /// 用户目标 token 一旦被当作既有占位符保护,响应里回显它时就必须能还原
    /// 成真值 —— 但它可能**不在 vault 里**(真值从未被令牌化)或**已被 4096
    /// FIFO 淘汰**。故还原快照必须合并用户表的反向映射。
    ///
    /// - 用户表条目**不占用**自动 vault 的 4096 FIFO 淘汰池(用户显式配置的
    ///   映射不会因为自动登记变多而失效);
    /// - 但**不覆盖** vault 既有映射:同一 token 指向不同 truth 时
    ///   fail-closed(`Err(Conflict)`),绝不静默用用户表覆盖 vault。
    pub fn restore_entries(&self) -> Result<Vec<(String, String)>, TokenizeError> {
        #[cfg(test)]
        self.full_restore_builds
            .set(self.full_restore_builds.get() + 1);
        self.validate_current_restore_mapping()?;
        let mut out = self.vault_entries();
        out.extend(
            self.retired_vault
                .iter()
                .map(|(token, truth)| (token.clone(), truth.clone())),
        );
        out.extend(self.user_restore_entries(|_| true));
        Ok(out)
    }

    fn validate_current_restore_mapping(&self) -> Result<(), TokenizeError> {
        *self.restore_validation.get_or_init(|| {
            validate_restore_entries(
                self.vault
                    .iter()
                    .chain(&self.retired_vault)
                    .map(|(token, truth)| (token.as_str(), truth.as_str()))
                    .chain(
                        self.user_map
                            .iter()
                            .map(|(truth, token)| (token.as_str(), truth.as_str())),
                    ),
            )
        })
    }

    /// 只在全局映射已验证后投影用户表，自动映射已有同值时无需重复。
    fn user_restore_entries<'a>(
        &'a self,
        contains: impl Fn(&str) -> bool + 'a,
    ) -> impl Iterator<Item = (String, String)> + 'a {
        let mut seen = HashSet::new();
        self.user_map.iter().filter_map(move |(truth, token)| {
            (!token.is_empty()
                && contains(token)
                && !self.vault.contains_key(token)
                && !self.retired_vault.contains_key(token)
                && seen.insert(token))
            .then(|| (token.clone(), truth.clone()))
        })
    }

    pub fn restore_entries_for_request(&self) -> Result<Vec<(String, String)>, TokenizeError> {
        if self.restore_all {
            return self.restore_entries();
        }
        self.validate_current_restore_mapping()?;
        let mut entries = Vec::with_capacity(self.restore_scope.len());
        for token in &self.restore_scope {
            if let Some(truth) = self
                .vault
                .get(token)
                .or_else(|| self.retired_vault.get(token))
            {
                entries.push((token.clone(), truth.clone()));
            }
        }
        entries.extend(self.user_restore_entries(|token| self.restore_scope.contains(token)));
        Ok(entries)
    }

    pub(super) fn restore_plan_for_request(&self) -> Result<RequestRestore, TokenizeError> {
        if self.restore_all {
            return self
                .full_restore_cache
                .get_or_init(|| self.restore_entries().map(RestoreMatcher::from))
                .clone()
                .map(RequestRestore::ServerHistory);
        }
        self.restore_entries_for_request()
            .map(RequestRestore::Referenced)
    }

    /// 登记 token → 真值。超活跃 `VAULT_CAP` 时最旧映射进入同容量恢复历史,
    /// 不失去幂等与还原能力;两级均满时 fail-closed 拒绝新增。
    ///
    /// 同一 token 指向不同 truth 时返回 `Conflict`,旧映射原样保留。
    fn register_vault(&mut self, token: String, truth: String) -> Result<(), TokenizeError> {
        // 空别名只抹除原值，没有可匹配的恢复内容。
        if token.is_empty() {
            return Ok(());
        }
        if let Some(existing) = self
            .vault
            .get(&token)
            .or_else(|| self.retired_vault.get(&token))
        {
            if *existing != truth {
                return Err(TokenizeError::Conflict);
            }
            self.restore_scope.insert(token);
            return Ok(());
        }
        let bytes = token.len() + truth.len();
        if self.vault.len() + self.retired_vault.len() >= VAULT_CAP * 2
            || bytes > self.vault_bytes_limit.saturating_sub(self.vault_bytes)
        {
            return Err(TokenizeError::VaultFull);
        }
        let sensitive = has_internal_restore_boundary(&token);
        let conflict = {
            let mut candidates: Box<dyn Iterator<Item = &String> + '_> = if sensitive {
                Box::new(self.vault.keys().chain(self.retired_vault.keys()))
            } else {
                Box::new(self.overlap_sensitive_tokens.iter())
            };
            candidates.any(|old| restore_tokens_overlap(old, &token))
        };
        if conflict {
            return Err(TokenizeError::Conflict);
        }
        self.restore_scope.insert(token.clone());
        if sensitive {
            self.overlap_sensitive_tokens.insert(token.clone());
        }
        self.vault.insert(token.clone(), truth);
        self.vault_order.push_back(token);
        self.vault_bytes += bytes;
        // 映射代际 +1(新增登记)→ 既有占位符作用域下次必重建。
        self.invalidate_mapping_caches();
        if !self.preparing_request {
            self.retire_oldest();
        }
        Ok(())
    }

    fn retire_oldest(&mut self) {
        while self.vault.len() > VAULT_CAP {
            let oldest = self.vault_order.pop_front().expect("活跃映射有顺序");
            let old_truth = self.vault.remove(&oldest).expect("活跃映射仍在");
            self.retired_vault.insert(oldest, old_truth);
        }
    }
}

/// 用户令牌表规范化:按真值长度降序(最长真值优先,稳定排序保同长原序)。
fn sort_user_map(mut map: Vec<(String, String)>) -> Vec<(String, String)> {
    map.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    map
}

/// 用户令牌归一:token 去首尾空白。
///
/// **单一归一口径**(2026-10-26 fix round 1):写入期冲突校验、既有占位符
/// 候选、还原快照的反向映射三处必须用**同一个** token 形态 —— 否则「校验
/// 用原值、匹配用 trim 值」会漏掉冲突(原值 `" abc "` 查不到 vault 里的
/// `"abc"`,冲突被静默放过)。归一在**入库时**做一次,下游一律读归一后的值。
///
/// 空 / 空白 token 归一为空串:不参与候选匹配(空模式会匹配全文每个位置)、
/// 不参与冲突判定;但真值仍按用户表替换(空白 token = 把真值抹掉)。
fn normalize_user_map(mut map: Vec<(String, String)>) -> Vec<(String, String)> {
    for (_, token) in map.iter_mut() {
        *token = token.trim().to_string();
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokenizer() -> Tokenizer {
        Tokenizer::new([7u8; 32], vec![])
    }

    #[test]
    fn reference_prefilter_avoids_encoding_when_prefix_is_absent() {
        let mut t = tokenizer();
        t.register_vault("abcdefgh-token".into(), "truth".into())
            .unwrap();
        let scope = t.placeholder_scope();
        REFERENCE_ENCODINGS.with(|count| count.set(0));
        assert!(scope.spans("a very large unrelated body").spans.is_empty());
        REFERENCE_ENCODINGS.with(|count| assert_eq!(count.get(), 0));
        assert_eq!(scope.spans("abcdefgh-token").spans, vec![(0, 14)]);
        REFERENCE_ENCODINGS.with(|count| assert_eq!(count.get(), 1));
    }

    #[test]
    fn reference_prefilter_handles_short_and_utf8_prefixes() {
        let tokens = vec!["x".to_owned(), "你好世界token".to_owned()];
        let ac = reference_prefix_matcher(tokens.iter()).unwrap();
        assert!(ac.is_match("x"));
        // 八字节截断可以落在 UTF-8 字符中，必须按字节而非字符匹配。
        assert!(ac.is_match("你好世界token"));
        assert!(!ac.is_match("你好其他"));
    }

    #[test]
    fn reference_prefilter_falls_back_when_prefix_budget_is_exceeded() {
        let tokens: Vec<String> = (0..=REFERENCE_PREFIX_BUDGET / REFERENCE_PREFIX_BYTES)
            .map(|i| format!("a{i:07x}"))
            .collect();
        assert!(reference_prefix_matcher(tokens.iter()).is_none());
    }

    #[test]
    fn placeholder_reference_keeps_valid_overlap_after_invalid_boundary() {
        let mut t = tokenizer();
        t.register_vault("---foo---".into(), "truth".into())
            .unwrap();
        let scope = t.placeholder_scope();
        let found = scope.spans("x---foo-----foo---");
        assert_eq!(found.spans, vec![(9, 18)]);
        assert!(found.referenced_tokens.contains("---foo---"));
    }

    #[test]
    fn placeholder_reference_uses_shorter_valid_same_start() {
        // 直接构造候选以覆盖匹配器语义；正常入库会拒绝互相冲突的令牌。
        let tokens = vec!["foo".to_owned(), "foo--".to_owned()];
        let scope = PlaceholderScope {
            vault_ac: build_reference_matcher(&tokens),
            first_bytes: reference_first_bytes(tokens.iter()),
            prefix_ac: reference_prefix_matcher(tokens.iter()),
            vault_tokens: tokens,
            user_protected_ac: None,
            user_protected_tokens: vec![],
            alias_ac: None,
            alias_tokens: vec![],
        };
        let found = scope.spans("foo---bar");
        assert_eq!(found.spans, vec![(0, 3)]);
        assert!(found.referenced_tokens.contains("foo"));
    }

    #[test]
    fn higher_priority_overlap_does_not_hide_later_disjoint_reference() {
        let vault_tokens = vec!["!---foo".to_owned()];
        let alias_tokens = vec!["---foo---".to_owned()];
        let scope = PlaceholderScope {
            vault_ac: build_reference_matcher(&vault_tokens),
            first_bytes: reference_first_bytes(vault_tokens.iter().chain(&alias_tokens)),
            prefix_ac: reference_prefix_matcher(vault_tokens.iter().chain(&alias_tokens)),
            vault_tokens,
            user_protected_ac: None,
            user_protected_tokens: vec![],
            alias_ac: build_reference_matcher(&alias_tokens),
            alias_tokens,
        };
        let found = scope.spans("!---foo-----foo---");
        assert_eq!(found.spans, vec![(0, 7)]);
        assert!(found.referenced_tokens.contains("---foo---"));
    }

    #[test]
    fn encoded_reference_matcher_agrees_with_boundary_oracle() {
        let tokens: Vec<String> = ["-", "--", "---foo---", "foo", "foo--", "é", "a-b"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let ac = build_reference_matcher(&tokens);
        let mut seed = 17_u64;
        for iteration in 0..300 {
            let mut text = String::new();
            for _ in 0..40 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                text.push_str(["a", "b", "-", "_", "!", "foo", "é"][(seed >> 32) as usize % 7]);
            }
            let bytes = text.as_bytes();
            let encoded = encode_reference_text(bytes);
            let protected = if iteration % 2 == 0 {
                vec![(6, 10), (25, 29)]
            } else {
                vec![]
            };
            let mut expected = Vec::new();
            let mut pos = 0;
            while pos < bytes.len() {
                let best = tokens
                    .iter()
                    .filter_map(|token| {
                        let end = pos + token.len();
                        (end <= bytes.len()
                            && &bytes[pos..end] == token.as_bytes()
                            && has_token_boundaries(bytes, pos, end)
                            && !protected
                                .iter()
                                .any(|&(start, stop)| pos < stop && start < end))
                        .then_some(end)
                    })
                    .max();
                if let Some(end) = best {
                    expected.push((pos, end));
                    pos = end;
                } else {
                    pos += 1;
                }
            }
            let mut referenced = HashSet::new();
            let mut remaining = usize::MAX;
            let actual = scan_token_references(
                &ac,
                &tokens,
                &encoded,
                bytes.len(),
                &protected,
                true,
                &mut referenced,
                &mut remaining,
            )
            .unwrap();
            assert_eq!(actual, expected, "{text:?}");
        }
    }

    #[test]
    fn invalid_reference_candidates_do_not_consume_match_budget() {
        let tokens = vec!["---foo---".to_owned()];
        let ac = build_reference_matcher(&tokens);
        let text = "x---foo-----foo--- ---foo---";
        let encoded = encode_reference_text(text.as_bytes());
        let mut referenced = HashSet::new();
        let mut remaining = 2;
        let spans = scan_token_references(
            &ac,
            &tokens,
            &encoded,
            text.len(),
            &[],
            true,
            &mut referenced,
            &mut remaining,
        )
        .unwrap();
        assert_eq!(spans, vec![(9, 18), (19, 28)]);
        assert_eq!(remaining, 0);
        let mut remaining = 1;
        assert_eq!(
            scan_token_references(
                &ac,
                &tokens,
                &encoded,
                text.len(),
                &[],
                true,
                &mut HashSet::new(),
                &mut remaining,
            ),
            Err(TokenizeError::RequestMatchLimit)
        );
    }

    #[test]
    fn identifier_tokens_without_internal_boundaries_skip_containment_index() {
        let tokens = [format!("{}a", "m".repeat(16_384)), "ordinaryAlias".into()];
        RESTORE_CONTAINMENT_BUILDS.with(|count| count.set(0));
        assert_eq!(
            validate_restore_entries([
                (tokens[0].as_str(), "first"),
                (tokens[1].as_str(), "second")
            ]),
            Ok(())
        );
        assert_eq!(RESTORE_CONTAINMENT_BUILDS.with(|count| count.replace(0)), 0);

        assert_eq!(
            validate_restore_entries([
                ("prefix:::ordinaryAlias:::suffix", "first"),
                ("ordinaryAlias", "second")
            ]),
            Err(TokenizeError::Conflict)
        );
    }

    #[test]
    fn metadata_skips_entropy_work_but_still_scans_named_secrets() {
        use crate::gateway::action::ContentKind;

        thread_local! {
            static ENTROPY_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        fn count_entropy(_: &PostFilterCtx<'_>, _: usize, end: usize) -> Option<usize> {
            ENTROPY_CHECKS.with(|count| count.set(count.get() + 1));
            Some(end)
        }

        let mut tok = tokenizer();
        tok.rules
            .iter_mut()
            .find(|rule| rule.category == "entropy-string")
            .unwrap()
            .post_filter = Some(count_entropy);
        let input = "aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG sk-localFixture12345678";
        for content_kind in [ContentKind::ProtocolMetadata, ContentKind::InlineMedia] {
            let ctx = FieldContext {
                content_kind,
                ..FieldContext::default()
            };
            let (_, hits) = tok
                .tokenize_with_context(input, ScrubLevel::Strict, true, &ctx)
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].category, "deepseek-key");
        }
        assert_eq!(ENTROPY_CHECKS.with(|count| count.replace(0)), 0);
        tok.tokenize(input, ScrubLevel::Strict).unwrap();
        assert!(ENTROPY_CHECKS.with(|count| count.get()) > 0);
    }

    #[test]
    fn short_token_matcher_keeps_default_dfa() {
        let matcher = build_token_matcher(MatchKind::LeftmostLongest, 5, ["name", "namex"]);
        assert_eq!(matcher.kind(), AhoCorasickKind::DFA);
        assert_eq!(matcher.find("prefix namex").unwrap().len(), 5);
    }

    #[test]
    fn deterministic_across_instances() {
        // §6.3 缓存稳定性:同 key 同内容 → 逐字节相同令牌
        let a = tokenizer()
            .tokenize(
                "key 是 sk-ant-api03-abcdef123456abcdef",
                ScrubLevel::Balanced,
            )
            .unwrap()
            .0;
        let b = tokenizer()
            .tokenize(
                "key 是 sk-ant-api03-abcdef123456abcdef",
                ScrubLevel::Balanced,
            )
            .unwrap()
            .0;
        assert_eq!(a, b);
        assert!(!a.contains("abcdef123456abcdef"));
    }

    #[test]
    fn different_secrets_get_different_tokens() {
        // 两个邮箱 → 两个不同令牌,实体可区分
        let tok_a = tokenizer()
            .tokenize("a@x.com", ScrubLevel::Balanced)
            .unwrap()
            .0;
        let tok_b = tokenizer()
            .tokenize("b@y.com", ScrubLevel::Balanced)
            .unwrap()
            .0;
        assert_ne!(tok_a, tok_b);
        assert!(tok_a.contains("@example.com") && tok_b.contains("@example.com"));
    }

    #[test]
    fn email_shape_preserved() {
        let (out, hits) = tokenizer()
            .tokenize("联系 zhangwei@acme-corp.com 即可", ScrubLevel::Balanced)
            .unwrap();
        assert_eq!(hits[0].category, "email");
        assert!(out.contains("@example.com")); // 保留域名结构(§6.3)
        assert!(!out.contains("acme-corp"));
        assert!(!out.contains('\n')); // E4:单行
    }

    #[test]
    fn user_map_wins_over_detection_and_uses_given_token() {
        let mut t = Tokenizer::new([7u8; 32], vec![("张伟".into(), "李四".into())]);
        let (out, _) = t
            .tokenize("张伟 的手机是 13812345678", ScrubLevel::Balanced)
            .unwrap();
        assert!(out.contains("李四"));
        assert!(!out.contains("张伟"));
    }

    #[test]
    fn minimal_level_skips_pii_but_keeps_secret() {
        let mut t = tokenizer();
        let (out, _) = t
            .tokenize("邮箱 a@b.com,key sk-abcdefghijklmnop", ScrubLevel::Minimal)
            .unwrap();
        assert!(out.contains("a@b.com")); // Minimal 不令牌化 PII
        assert!(!out.contains("sk-abcdefghijklmnop"));
    }

    #[test]
    fn vault_round_trip_source() {
        // tokenize 后 vault 含 token→真值
        let mut t = tokenizer();
        let (out, _) = t
            .tokenize("sk-abcdefghijklmnop", ScrubLevel::Balanced)
            .unwrap();
        let entries = t.vault_entries();
        assert_eq!(entries.len(), 1);
        assert!(out.contains(&entries[0].0));
        assert_eq!(entries[0].1, "sk-abcdefghijklmnop");
    }

    /// 2026-11-25:URL 凭据(数据库协议与通用 scheme)是具名 secret,三个
    /// 档位都令牌化;密码里的字面 `@` 之后到 authority 结尾的整段必须
    /// 消失,主机保留。令牌化幂等,`TokenRestorer` 能逐字还原原始输入。
    #[test]
    fn url_credentials_with_literal_at_are_tokenized_at_every_level() {
        let cases: [(&str, &str, &str, &[&str]); 6] = [
            (
                "postgres://app:P@ssw0rd!Secret@localhost:5432/prod",
                "password-in-url",
                "localhost:5432/prod",
                &["ssw0rd", "Secret", "app:"],
            ),
            (
                "redis://user:my@Sup3rSecret@127.0.0.1:6379",
                "password-in-url",
                "127.0.0.1:6379",
                &["Sup3rSecret", "user:my"],
            ),
            (
                "custom://u:p@ss@service",
                "url-credentials",
                "service",
                &["ss@"],
            ),
            // 多冒号 + @ 密码:旧 username/password 形态会从中间某个 `:`
            // 起跑,把 `pa` 前缀留在明文里。
            (
                "https://user:pa:ss:word@final@host",
                "url-credentials",
                "host",
                // 泄漏断言带 `@` / `:` 边界:令牌是十六进制 hash,不含这两个
                // 字符,裸词 `word` / `final` 会随模板或 key 变化误报。
                &["user:", ":pa:", ":ss:", "word@", "final@"],
            ),
            (
                "custom://u:pa:ss:word@final@service",
                "url-credentials",
                "service",
                &["u:pa:", ":ss:", "word@", "final@"],
            ),
            // 通用规则空用户名:`//` 后直接是 `:`,username 段必须允许空。
            (
                "https://:p@ss@host",
                "url-credentials",
                "host",
                &[":p@", "p@ss"],
            ),
        ];
        for (input, category, host, forbidden) in cases {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let mut t = tokenizer();
                let (out, hits) = t.tokenize(input, level).unwrap();
                let hit = hits
                    .iter()
                    .find(|h| h.category == category)
                    .unwrap_or_else(|| panic!("{category} 未命中 @ {level:?}: {hits:?}"));
                assert_eq!(hit.action, HitAction::Tokenized, "{category} @ {level:?}");
                assert!(
                    out.contains(&format!("kaytok_{category}_")),
                    "{category} @ {level:?} 令牌缺失: {out}"
                );
                assert!(out.contains(host), "主机丢失: {out}");
                for leak in forbidden {
                    assert!(!out.contains(leak), "片段 {leak} 残留: {out}");
                }

                // 第二次 tokenize 幂等:既有令牌受占位符保护,不产生新命中。
                let (again, hits_again) = t.tokenize(&out, level).unwrap();
                assert_eq!(again, out, "第二次 tokenize 必须幂等 @ {level:?}");
                assert!(
                    !hits_again.iter().any(|h| h.category == category),
                    "第二次 tokenize 不得重复命中 {category}: {hits_again:?}"
                );

                // 可逆:令牌经 TokenRestorer 逐字还原原始输入。
                let mut restorer = crate::gateway::restore::TokenRestorer::new(t.vault_entries());
                let mut restored = restorer.feed(out.as_bytes());
                restored.extend(restorer.finish());
                assert_eq!(
                    String::from_utf8(restored).unwrap(),
                    input,
                    "还原失配 @ {level:?}"
                );
            }
        }
    }

    /// 2026-11-26(复审 B1):密码里的 `?` / `#`(DB 规则还含 `[` `]`)不再是
    /// 边界,三档都把它们整段令牌化;`/` 仍是 authority 边界。
    #[test]
    fn url_credentials_password_query_fragment_brackets_tokenize_at_every_level() {
        let cases: [(&str, &str, &str, &[&str]); 4] = [
            (
                "postgres://app:P@ss?w0rd@host",
                "password-in-url",
                "host",
                &["ss?w0rd", "app:"],
            ),
            (
                "postgres://app:P[ss]@host",
                "password-in-url",
                "host",
                &["[ss]", "app:"],
            ),
            (
                "https://user:P?ss@host",
                "url-credentials",
                "host",
                &["P?ss", "user:"],
            ),
            (
                "custom://user:P#ss@service",
                "url-credentials",
                "service",
                &["P#ss", "user:"],
            ),
        ];
        for (input, category, host, forbidden) in cases {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let mut t = tokenizer();
                let (out, hits) = t.tokenize(input, level).unwrap();
                assert!(
                    hits.iter().any(|h| h.category == category),
                    "{category} 未命中 @ {level:?}: {hits:?}"
                );
                assert!(out.contains(host), "主机丢失 @ {level:?}: {out}");
                for leak in forbidden {
                    assert!(!out.contains(leak), "片段 {leak} 残留 @ {level:?}: {out}");
                }
                let mut restorer = crate::gateway::restore::TokenRestorer::new(t.vault_entries());
                let mut restored = restorer.feed(out.as_bytes());
                restored.extend(restorer.finish());
                assert_eq!(String::from_utf8(restored).unwrap(), input);
            }
        }
    }

    /// 2026-11-26(二轮复审 B4/B6/B5):网关与 Chat 同口径 —— RFC 合法
    /// sub-delims 留在密码段、`scheme://USER@` 裸 userinfo 恢复 base 覆盖、
    /// 空密码(`cc:@alice`)不得命中。
    #[test]
    fn url_credentials_sub_delims_bare_userinfo_and_empty_password() {
        let tokenized: [(&str, &str, &str, &[&str]); 5] = [
            (
                "postgres://app:p,ss@host",
                "password-in-url",
                "host",
                &["p,ss", "app:"],
            ),
            (
                "https://user:p&ss@host",
                "url-credentials",
                "host",
                &["p&ss", "user:"],
            ),
            (
                "https://user@example.com/x",
                "url-credentials",
                "example.com/x",
                &["user@"],
            ),
            (
                "http://token@localhost:8080",
                "url-credentials",
                "localhost:8080",
                &["token@"],
            ),
            (
                "ssh://git@github.com:22/org/repo.git",
                "url-credentials",
                "github.com:22/org/repo.git",
                &["git@"],
            ),
        ];
        for (input, category, host, forbidden) in tokenized {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let mut t = tokenizer();
                let (out, hits) = t.tokenize(input, level).unwrap();
                assert!(
                    hits.iter().any(|h| h.category == category),
                    "{category} 未命中 @ {level:?}: {hits:?}"
                );
                assert!(out.contains(host), "主机丢失 @ {level:?}: {out}");
                for leak in forbidden {
                    assert!(!out.contains(leak), "片段 {leak} 残留 @ {level:?}: {out}");
                }
                let mut restorer = crate::gateway::restore::TokenRestorer::new(t.vault_entries());
                let mut restored = restorer.feed(out.as_bytes());
                restored.extend(restorer.finish());
                assert_eq!(
                    String::from_utf8(restored).unwrap(),
                    input,
                    "还原失配 @ {level:?}"
                );
            }
        }
        // 空密码 / 无 scheme 的 `//user@` 不是凭据,三档都零令牌化。
        for input in ["cc:@alice", "To:@team", "https://user:@host", "//a:@b"] {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let mut t = tokenizer();
                let (out, hits) = t.tokenize(input, level).unwrap();
                assert_eq!(out, input, "不应令牌化 @ {level:?}: {out}");
                assert!(
                    !hits.iter().any(|h| h.category == "url-credentials"
                        || h.category == "password-in-url"),
                    "{input} @ {level:?} 空密码不得命中: {hits:?}"
                );
            }
        }
    }

    /// m-c(2026-11-26 三轮复审):`^` `|` `` ` `` `<` `>` 留在 password /
    /// username 段内 —— 三档整段令牌化、幂等、可逐字还原;username 同族
    /// 不残留前缀。
    #[test]
    fn url_credentials_caret_pipe_backtick_angle_tokenize_at_every_level() {
        let cases: [(&str, &str, &str, &[&str]); 7] = [
            (
                "postgres://app:p^ss@host",
                "password-in-url",
                "host",
                &["p^ss", "app:"],
            ),
            (
                "postgres://app:p|ss@host",
                "password-in-url",
                "host",
                &["p|ss", "app:"],
            ),
            (
                "postgres://app:p<ss>@host",
                "password-in-url",
                "host",
                &["p<ss>", "app:"],
            ),
            (
                "https://user:p`ss@host",
                "url-credentials",
                "host",
                &["p`ss", "user:"],
            ),
            (
                "https://user^x:pass@host",
                "url-credentials",
                "host",
                &["user^", "pass"],
            ),
            (
                "custom://us|er:pass@host",
                "url-credentials",
                "host",
                &["us|er", "pass"],
            ),
            (
                "https://user^x@host",
                "url-credentials",
                "host",
                &["user^x"],
            ),
        ];
        for (input, category, host, forbidden) in cases {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                let mut t = tokenizer();
                let (out, hits) = t.tokenize(input, level).unwrap();
                assert!(
                    hits.iter().any(|h| h.category == category),
                    "{category} 未命中 @ {level:?}: {hits:?}"
                );
                assert!(out.contains(host), "主机丢失 @ {level:?}: {out}");
                for leak in forbidden {
                    assert!(!out.contains(leak), "片段 {leak} 残留 @ {level:?}: {out}");
                }
                let (again, hits_again) = t.tokenize(&out, level).unwrap();
                assert_eq!(again, out, "第二次 tokenize 必须幂等 @ {level:?}");
                assert!(
                    !hits_again.iter().any(|h| h.category == category),
                    "第二次 tokenize 不得重复命中 {category}: {hits_again:?}"
                );
                let mut restorer = crate::gateway::restore::TokenRestorer::new(t.vault_entries());
                let mut restored = restorer.feed(out.as_bytes());
                restored.extend(restorer.finish());
                assert_eq!(
                    String::from_utf8(restored).unwrap(),
                    input,
                    "还原失配 @ {level:?}"
                );
            }
        }
    }

    /// 2026-11-26(复审 B2):密码段不得跨 JSON 引号 / 逗号吞到相邻字段的
    /// `@`;主机与相邻字段逐字保留,令牌只覆盖真实凭据 span。用 Minimal
    /// (secret 档)排除 PII 干扰,便于逐字观察相邻字段。
    #[test]
    fn url_credentials_do_not_swallow_adjacent_fields_when_tokenized() {
        let input = r#"{"a":"postgres://app:secret@db:5432","b":"admin@corp.com"}"#;
        let mut t = tokenizer();
        let (out, hits) = t.tokenize(input, ScrubLevel::Minimal).unwrap();
        assert!(
            hits.iter().any(|h| h.category == "password-in-url"),
            "{hits:?}"
        );
        assert!(out.contains("db:5432"), "主机丢失: {out}");
        assert!(out.contains("admin@corp.com"), "相邻字段被吞: {out}");
        assert!(!out.contains("app:secret"), "凭据残留: {out}");
        let mut restorer = crate::gateway::restore::TokenRestorer::new(t.vault_entries());
        let mut restored = restorer.feed(out.as_bytes());
        restored.extend(restorer.finish());
        assert_eq!(String::from_utf8(restored).unwrap(), input);
    }

    /// 2026-11-26(四轮复审,回退 m-d):`https://<既有 token>@host` 的 token
    /// 紧邻 `@`+字母,按既有 `has_token_boundaries` 属于「更长标识符」,不进
    /// `protected.spans`;URL 规则按既有单元扩展把它连同 host 登记为恢复
    /// 单元 —— 上行只有新 Generic token(无真值、无原 userinfo),下行逐字
    /// 还原客户端原文。与 `token_fragment_inside_longer_e4_string_is_not_shielded`
    /// / `embedded_user_mapping_round_trips_whole_identifier_units` 同属
    /// 既有「嵌入标识符重新评估」设计,不是泄漏,不得 fail-closed。
    #[test]
    fn bare_userinfo_over_existing_placeholder_round_trips_whole_unit() {
        let mut t = tokenizer();
        let placeholder = "user-iBlhewnh@example.com";
        let truth = "user-oQtPDvWY@example.com";
        t.register_vault(placeholder.to_string(), truth.to_string())
            .unwrap();
        let input = format!("https://{placeholder}@host");
        t.begin_request();

        let (out, hits) = t
            .tokenize(&input, ScrubLevel::Balanced)
            .expect("嵌入标识符按既有单元扩展,不得 fail-closed");

        assert!(
            hits.iter().any(|h| h.category == "url-credentials"),
            "应有 url-credentials 命中: {hits:?}"
        );
        assert!(!out.contains(truth), "真值不得上行: {out}");
        assert!(!out.contains(placeholder), "既有占位符不得原样上行: {out}");
        assert!(out.contains("kaytok_url-credentials_"), "应含新令牌: {out}");
        assert!(out.contains("host"), "host 必要保留: {out}");

        // 恢复单元必须包含「令牌 + 扩展进来的 host」,且真值等于完整原文。
        let entries = t.restore_entries_for_request().unwrap();
        let (unit_token, unit_truth) = entries
            .iter()
            .find(|(token, truth)| token.starts_with("kaytok_url-credentials_") && truth == &input)
            .unwrap_or_else(|| panic!("恢复单元应包含扩展后的完整标识符: {entries:?}"));
        assert_eq!(unit_truth, &input, "扩展单元真值应为完整原文");
        assert!(
            unit_token.ends_with("host"),
            "扩展单元应包含 host: {unit_token}"
        );

        let mut restorer = crate::gateway::restore::TokenRestorer::new(entries);
        let mut restored = restorer.feed(out.as_bytes());
        restored.extend(restorer.finish());
        assert_eq!(
            String::from_utf8(restored).unwrap(),
            input,
            "下行必须逐字还原客户端原文"
        );
    }

    /// 同上,但 placeholder 是**显式 user_protected token**(进 user_map 的
    /// 反向映射,不在 vault):行为必须与自动 vault 一致 —— 不 Err、上行
    /// 无真值/无原 userinfo、下行逐字还原。
    #[test]
    fn bare_userinfo_over_user_protected_token_round_trips_whole_unit() {
        let placeholder = "user-iBlhewnh@example.com";
        let truth = "user-oQtPDvWY@example.com";
        let mut t = tokenizer();
        t.set_user_map(vec![(truth.to_string(), placeholder.to_string())])
            .unwrap();
        let input = format!("https://{placeholder}@host");
        t.begin_request();

        let (out, hits) = t
            .tokenize(&input, ScrubLevel::Balanced)
            .expect("user_protected token 同样按既有单元扩展,不得 fail-closed");

        assert!(
            hits.iter().any(|h| h.category == "url-credentials"),
            "应有 url-credentials 命中: {hits:?}"
        );
        assert!(!out.contains(truth), "真值不得上行: {out}");
        assert!(!out.contains(placeholder), "既有占位符不得原样上行: {out}");
        assert!(out.contains("kaytok_url-credentials_"), "应含新令牌: {out}");
        assert!(out.contains("host"), "host 必要保留: {out}");

        let entries = t.restore_entries_for_request().unwrap();
        let (unit_token, unit_truth) = entries
            .iter()
            .find(|(token, truth)| token.starts_with("kaytok_url-credentials_") && truth == &input)
            .unwrap_or_else(|| panic!("恢复单元应包含扩展后的完整标识符: {entries:?}"));
        assert_eq!(unit_truth, &input, "扩展单元真值应为完整原文");
        assert!(
            unit_token.ends_with("host"),
            "扩展单元应包含 host: {unit_token}"
        );

        let mut restorer = crate::gateway::restore::TokenRestorer::new(entries);
        let mut restored = restorer.feed(out.as_bytes());
        restored.extend(restorer.finish());
        assert_eq!(
            String::from_utf8(restored).unwrap(),
            input,
            "下行必须逐字还原客户端原文"
        );
    }

    /// 2026-11-26(复审 M3):URL 凭据规则的 span 覆盖既有受保护占位符时
    /// fail-closed(`ProtectedSecretOverlap`)—— 安全方向预期,但必须有回归
    /// 覆盖:不得静默跳过、错误令牌化或把占位符泄漏成明文。
    #[test]
    fn url_credential_span_over_existing_placeholder_fails_closed() {
        let mut t = tokenizer();
        let placeholder = "user-iBlhewnh@example.com";
        t.register_vault(
            placeholder.to_string(),
            "user-oQtPDvWY@example.com".to_string(),
        )
        .unwrap();
        // 占位符两侧用 `:` 断开标识符边界(直接夹 `@` 会被
        // `has_token_boundaries` 视作更长标识符的一部分而不算受保护 span)。
        let text = format!("postgres://app:{placeholder}:tail@db:5432/prod");
        let vault_before = t.vault_entries().len();

        let err = t
            .tokenize(&text, ScrubLevel::Balanced)
            .expect_err("URL 凭据 span 包住受保护占位符必须 fail-closed");

        assert_eq!(err, TokenizeError::ProtectedSecretOverlap);
        assert_eq!(
            t.vault_entries().len(),
            vault_before,
            "失败不得新增映射(无错误令牌化)"
        );
    }

    #[test]
    fn high_entropy_warn_only_at_balanced_redact_at_strict() {
        // D5/§14.6:高熵兜底 Balanced/Minimal 只 Warned,Strict 才替换。
        // 夹具:27 字符、upper+lower+digit 三类、无 `-`/`_`(特殊守卫直通)、
        // 无固定前缀(不命中任何 secret 规则)。
        let candidate = "aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG";
        let (out_b, hits_b) = tokenizer()
            .tokenize(candidate, ScrubLevel::Balanced)
            .unwrap();
        assert_eq!(out_b, candidate, "Balanced 高熵只警告不替换");
        assert!(
            hits_b
                .iter()
                .any(|h| h.category == "entropy-string" && h.action == HitAction::Warned),
            "Balanced 必须记 Warned 命中: {hits_b:?}"
        );
        let (out_s, hits_s) = tokenizer().tokenize(candidate, ScrubLevel::Strict).unwrap();
        assert!(!out_s.contains(candidate));
        assert!(
            out_s.contains("kaytok_entropy-string_"),
            "Strict 升 redact: {out_s}"
        );
        assert!(
            hits_s
                .iter()
                .any(|h| h.category == "entropy-string" && h.action == HitAction::Tokenized),
            "Strict 必须记 Tokenized 命中: {hits_s:?}"
        );
        let (out_m, hits_m) = tokenizer()
            .tokenize(candidate, ScrubLevel::Minimal)
            .unwrap();
        assert_eq!(out_m, candidate, "Minimal 高熵同样只警告不替换");
        assert!(hits_m
            .iter()
            .any(|h| h.category == "entropy-string" && h.action == HitAction::Warned));
    }

    #[test]
    fn overlapping_hits_resolve_once_and_token_is_never_rescanned() {
        // 跨规则重叠命中不二次替换:夹具同时是合法 bare sk-(body 22 ≥ 16)
        // 与合法高熵候选(25 字符、三类多样性含数字)。Strict 下熵规则也在跑,
        // 但 bare sk- 规则序在前赢重叠;且产出的 `sk-` 前缀令牌只在输出侧,
        // 绝不被回扫二次替换(单遍扫描)。
        let mut t = tokenizer();
        let (out, hits) = t
            .tokenize("sk-abcdef123456abcdef12345", ScrubLevel::Strict)
            .unwrap();
        assert_eq!(hits.len(), 1, "重叠命中只能记一次: {hits:?}");
        assert_eq!(hits[0].category, "deepseek-key");
        assert_eq!(hits[0].action, HitAction::Tokenized);
        assert!(out.starts_with("sk-"), "前缀形状保持: {out}");
        assert!(!out.contains("abcdef123456abcdef12345"));
        assert!(
            !out.contains("kaytok_entropy-string"),
            "熵规则不得对同一 span / 令牌二次替换: {out}"
        );
    }

    #[test]
    fn id_cn_tokenizes_17_to_19_digit_runs_with_boundary_guard() {
        // review Important-2(控制器裁定):id-cn 去 checksum 门,与 scrub
        // round-58 语义对齐 —— 17/18/19 位边界合法数字串(含 checksum
        // 不合法的假身份证、含 X 结尾)均令牌化。
        for s in [
            "12345678901234567",   // 17 位
            "110105194912310021",  // 18 位、checksum 不合法(校验位应为 X)
            "11010519491231002X",  // 17 位 + X 校验位(X 折进 span)
            "1234567890123456789", // 19 位
        ] {
            let (out, hits) = tokenizer()
                .tokenize(&format!("证件 {s} 登记"), ScrubLevel::Balanced)
                .unwrap();
            assert!(
                hits.iter().any(|h| h.category == "id-cn"),
                "{s} 应命中 id-cn: {hits:?}"
            );
            assert!(!out.contains(s), "{s} 应被令牌化: {out}");
        }
        // 边界违规(被更多数字夹住):20 位数字串不命中 id-cn —— 极大 19 位
        // 匹配后一个字节仍是数字被边界拒绝,更短子匹配前一个字节必为数字
        // (与 scrub `does_not_scrub_cn_id_embedded_in_longer_digit_run` 同
        // 语义;20 位串的兜底是高熵规则,Balanced 下只 Warned 不替换)。
        let (out, hits) = tokenizer()
            .tokenize("单号 12345678901234567890 完", ScrubLevel::Balanced)
            .unwrap();
        assert!(!hits.iter().any(|h| h.category == "id-cn"), "{hits:?}");
        assert!(out.contains("12345678901234567890"), "{out}");
        // 边界语义与 scrub parity(TS `(?<!\d)…(?!\d)` 等价):只拒数字邻接,
        // 字母是合法边界 —— 被字母夹住仍命中(review 原文「被字母夹住不命中」
        // 按 scrub parity 解读,见 task-2-report 修复轮 1)。
        let (_, hits2) = tokenizer()
            .tokenize("id:x110105194912310021y", ScrubLevel::Balanced)
            .unwrap();
        assert!(hits2.iter().any(|h| h.category == "id-cn"), "{hits2:?}");
    }

    #[test]
    fn azure_account_key_token_stays_in_e4_alphabet() {
        // review Important-1:AccountKey= 的 `=` 必须落入被替换 body
        // (prefix_len 10),令牌全文只含 E4 alphabet 字符。
        let azure = format!("AccountKey={}", "a".repeat(84) + "+/");
        let (out, hits) = tokenizer().tokenize(&azure, ScrubLevel::Balanced).unwrap();
        assert!(
            hits.iter().any(|h| h.category == "azure-storage-key"),
            "{hits:?}"
        );
        assert!(out.starts_with("AccountKey"), "{out}");
        assert!(!out.contains('='), "令牌不得含 `=`(E4): {out}");
        assert!(
            out.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '-')),
            "E4 alphabet 违规: {out}"
        );
    }

    #[test]
    fn credit_card_luhn_gate_filters_non_cards() {
        // credit-card Luhn 过滤仍生效(与 scrub round-28 同语义)。
        let mut t = tokenizer();
        let (out, hits) = t
            .tokenize("卡号 4111111111111111", ScrubLevel::Balanced)
            .unwrap();
        assert!(hits.iter().any(|h| h.category == "credit-card"), "{hits:?}");
        assert!(!out.contains("4111111111111111"));
        let (out2, hits2) = t
            .tokenize("序列号 4111111111111112", ScrubLevel::Balanced)
            .unwrap();
        assert!(
            out2.contains("4111111111111112"),
            "非 Luhn 不得令牌化: {out2}"
        );
        assert!(!hits2.iter().any(|h| h.category == "credit-card"));
    }

    /// 2026-10-22 形状保持:id-cn 令牌必须是「正常的身份证号」——
    /// 18 位形态等长且 GB11643 校验位合法;17/19 位形态等长纯数字。
    #[test]
    fn id_cn_token_is_checksum_valid_and_same_length() {
        let mut t = tokenizer();
        // 17 位 + X 校验位(span 折进 X,总长 18)
        let (_, hits) = t
            .tokenize("证件 11010519491231002X 登记", ScrubLevel::Balanced)
            .unwrap();
        let hit = hits.iter().find(|h| h.category == "id-cn").unwrap();
        let token = hit.token.as_deref().unwrap();
        assert_eq!(token.len(), 18, "{token}");
        assert!(
            crate::llm::scrub::is_valid_cn_id(token),
            "令牌必须是校验位合法的身份证号: {token}"
        );
        // 18 位纯数字(原文校验位不合法也照样令牌化,令牌自身必须合法)
        let (_, hits) = t
            .tokenize("证件 110105194912310021 登记", ScrubLevel::Balanced)
            .unwrap();
        let token = hits
            .iter()
            .find(|h| h.category == "id-cn")
            .unwrap()
            .token
            .clone()
            .unwrap();
        assert!(crate::llm::scrub::is_valid_cn_id(&token), "{token}");
        // 17 位:等长纯数字(无校验位标准)
        let (_, hits) = t
            .tokenize("证件 12345678901234567 登记", ScrubLevel::Balanced)
            .unwrap();
        let token = hits
            .iter()
            .find(|h| h.category == "id-cn")
            .unwrap()
            .token
            .clone()
            .unwrap();
        assert_eq!(token.len(), 17, "{token}");
        assert!(token.bytes().all(|b| b.is_ascii_digit()), "{token}");
        // 19 位:等长纯数字
        let (_, hits) = t
            .tokenize("单号 1234567890123456789 完", ScrubLevel::Balanced)
            .unwrap();
        let token = hits
            .iter()
            .find(|h| h.category == "id-cn")
            .unwrap()
            .token
            .clone()
            .unwrap();
        assert_eq!(token.len(), 19, "{token}");
        assert!(token.bytes().all(|b| b.is_ascii_digit()), "{token}");
        // 确定性:同一原文两次令牌化得到同一令牌(还原正确性前提)
        let (o1, _) = tokenizer()
            .tokenize("证件 11010519491231002X", ScrubLevel::Balanced)
            .unwrap();
        let (o2, _) = tokenizer()
            .tokenize("证件 11010519491231002X", ScrubLevel::Balanced)
            .unwrap();
        assert_eq!(o1, o2);
    }

    /// 2026-10-22 形状保持:credit-card 令牌必须是「正常的银行卡号」——
    /// 数字等位、分隔符原位保留、Luhn 校验合法。
    #[test]
    fn credit_card_token_preserves_separators_and_passes_luhn() {
        let mut t = tokenizer();
        // 带 `-` 分隔符
        let (_, hits) = t
            .tokenize("卡号 4111-1111-1111-1111", ScrubLevel::Balanced)
            .unwrap();
        let token = hits
            .iter()
            .find(|h| h.category == "credit-card")
            .unwrap()
            .token
            .clone()
            .unwrap();
        assert_eq!(token.len(), "4111-1111-1111-1111".len(), "{token}");
        assert_eq!(token.matches('-').count(), 3, "分隔符位置保留: {token}");
        assert!(
            token.bytes().filter(|b| b.is_ascii_digit()).count() == 16,
            "{token}"
        );
        assert!(
            crate::llm::scrub::luhn_valid(&token),
            "令牌必须过 Luhn: {token}"
        );
        // 无分隔符纯数字
        let (_, hits) = t
            .tokenize("卡号 4111111111111111", ScrubLevel::Balanced)
            .unwrap();
        let token = hits
            .iter()
            .find(|h| h.category == "credit-card")
            .unwrap()
            .token
            .clone()
            .unwrap();
        assert_eq!(token.len(), 16, "{token}");
        assert!(token.bytes().all(|b| b.is_ascii_digit()), "{token}");
        assert!(crate::llm::scrub::luhn_valid(&token), "{token}");
        // 令牌不出原文、确定性(同一原文两次令牌化同一令牌,还原正确性前提)
        let (out, _) = t
            .tokenize("卡号 4111-1111-1111-1111", ScrubLevel::Balanced)
            .unwrap();
        assert!(!out.contains("4111-1111-1111-1111"), "{out}");
        let (o1, _) = tokenizer()
            .tokenize("卡号 4111-1111-1111-1111", ScrubLevel::Balanced)
            .unwrap();
        assert_eq!(out, o1);
    }

    /// 2026-10-22(台账 #86 / #87):id-cn 令牌不只是「校验位合法」,还要
    /// **像一张正常身份证** —— 首位(省级码首位)1–8、7–14 位是真实存在的
    /// 出生日期,且校验位刻意回避 `X`(模型把 `X` 写成小写 `x` 时,字节级
    /// 精确匹配的还原会失配)。逐 digest 扫一遍,形状约束必须恒成立。
    #[test]
    fn id_cn_token_shape_is_plausible_and_check_digit_is_numeric() {
        for seed in 0u8..128 {
            let mut digest = [0u8; 32];
            for (i, b) in digest.iter_mut().enumerate() {
                *b = seed
                    .wrapping_mul(31)
                    .wrapping_add((i as u8).wrapping_mul(7));
            }
            let token = render_token(Shape::IdCn, "id-cn", "688715088302489290", &digest);
            assert_eq!(token.len(), 18, "{token}");
            assert!(
                crate::llm::scrub::is_valid_cn_id(&token),
                "令牌必须是校验位合法的身份证号: {token}"
            );
            let bytes = token.as_bytes();
            assert!((b'1'..=b'8').contains(&bytes[0]), "首位必须 1–8: {token}");
            assert!(
                bytes[17].is_ascii_digit(),
                "校验位不得为 X(小写改写会漏还原): {token}"
            );
            // 7–14 位(1-indexed)= YYYYMMDD,必须是真实日期。
            let birth = &token[6..14];
            let year: i32 = birth[0..4].parse().expect("生日年段");
            let month: u32 = birth[4..6].parse().expect("生日月段");
            let day: u32 = birth[6..8].parse().expect("生日日段");
            assert!((1..=12).contains(&month), "非法月份 {birth}: {token}");
            assert!(
                (1..=days_in_month(year, month)).contains(&day),
                "非法日期 {birth}: {token}"
            );
        }
    }

    /// 2026-10-22(台账 #86):卡号首位限 3–6(BIN 首位:3 Amex/JCB、
    /// 4 Visa、5 Mastercard、6 Discover/银联),校验位仍 Luhn 合法。
    #[test]
    fn credit_card_token_leading_digit_is_in_bin_range() {
        for seed in 0u8..64 {
            let mut digest = [0u8; 32];
            for (i, b) in digest.iter_mut().enumerate() {
                *b = seed
                    .wrapping_mul(53)
                    .wrapping_add((i as u8).wrapping_mul(11));
            }
            let token = render_token(
                Shape::CreditCard,
                "credit-card",
                "3318-6619-4207-2953",
                &digest,
            );
            assert_eq!(token.len(), "3318-6619-4207-2953".len(), "{token}");
            let first_digit = token
                .bytes()
                .find(u8::is_ascii_digit)
                .expect("卡号必有数字");
            assert!(
                (b'3'..=b'6').contains(&first_digit),
                "BIN 首位必须 3–6: {token}"
            );
            assert!(crate::llm::scrub::luhn_valid(&token), "{token}");
        }
    }

    #[test]
    fn jwt_like_payload_stays_base64url_decodable_json() {
        // payload 段刻意取非 `eyJ` 开头 —— payload 同为 eyJ 开头的裸 JWT 在
        // scrub 类别归属里归 bearer-token(BEARER_BARE_JWT_RE,表序在前),
        // 本条锁定的是 JWT_RE 的 jwt 类别与 JwtLike 渲染。
        let jwt = "eyJhbGciOiJIUzI1NiJ9.SflKxwRJSMeKKF2QT4fwpMeJf36.adQssw5cSflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV";
        let (out, hits) = tokenizer().tokenize(jwt, ScrubLevel::Balanced).unwrap();
        assert!(hits.iter().any(|h| h.category == "jwt"), "{hits:?}");
        assert!(!out.contains("SflKxwRJSMeKKF2QT4fwpMeJf36"));
        let parts: Vec<&str> = out.split('.').collect();
        assert_eq!(parts.len(), 3, "JWT 三段形状保持: {out}");
        assert_eq!(parts[0], "eyJhbGciOiJIUzI1NiJ9", "header 段原样保留");
        // payload 段必须可被 base64url 解码回合法 JSON(§6.3:模型有时会解码看字段)
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(parts[1])
            .expect("payload 必须可 base64url 解码");
        let json: serde_json::Value =
            serde_json::from_slice(&decoded).expect("payload 解码后必须是合法 JSON");
        assert_eq!(json["sub"].as_str().map(str::len), Some(8));
        assert_eq!(parts[2].len(), 32, "signature 段 32 base64url 字符");
        assert!(parts[2]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn pem_block_token_is_single_line_and_in_alphabet() {
        for label in [
            "PRIVATE KEY",
            "RSA PRIVATE KEY",
            "OPENSSH PRIVATE KEY",
            "DSA PRIVATE KEY",
            "EC PRIVATE KEY",
            "ENCRYPTED PRIVATE KEY",
            "private key PRIVATE KEY",
            "PGP PRIVATE KEY BLOCK",
        ] {
            let pem = format!(
                "-----BEGIN {label}-----\nMIIBOgIBAAJBAKj34GkxFhD90vcNLYLInFEXVypV8jfk\n-----END {label}-----"
            );
            let (out, hits) = tokenizer().tokenize(&pem, ScrubLevel::Minimal).unwrap();
            assert!(hits.iter().any(|h| h.category == "private-key"), "{hits:?}");
            let label = label.replace(' ', "-");
            assert!(
                out.starts_with(&format!("-----BEGIN-{label}-----")),
                "{out}"
            );
            assert!(out.ends_with(&format!("-----END-{label}----.")), "{out}");
            assert_eq!(out.bytes().filter(|&c| c == b'.').count(), 1, "{out}");
            assert!(
                out.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-')),
                "E4 alphabet 违规: {out}"
            );
            assert!(!crate::llm::scrub::ssh_key_regex().is_match(&out), "{out}");
        }
    }

    /// v3.3.5 回归:同请求内两个不同 PEM 块此前在第二块登记时被
    /// 旧令牌首尾共同的 `-` 误判为交叉冲突。两块都必须令牌化并可逆还原。
    #[test]
    fn distinct_pem_blocks_in_one_request_tokenize_and_restore() {
        // 合成夹具(非真实密钥):一个多行块 + 一个单行块,同型不同体。
        let pem1 = "-----BEGIN RSA PRIVATE KEY-----\nMIIBOgIBAAJBAKj34GkxFhD90vcNLYLInFEXVypV8jfk\n-----END RSA PRIVATE KEY-----";
        let pem2 = "-----BEGIN RSA PRIVATE KEY----- MIGbOGJQgQEXypV8jfk34GkxFhD90vcNLYLInFEXVAJBAKzz -----END RSA PRIVATE KEY-----";
        let mut t = tokenizer();
        let text = format!("first\n{pem1}\nsecond\n{pem2}\nend");
        let (out, hits) = t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        assert_eq!(
            hits.len(),
            2,
            "两块 PEM 必须各自令牌化(此前第二块直接 Conflict): {hits:?}"
        );
        assert!(
            !out.contains("MIIBOgIBAAJBAKj34GkxFhD90vcNLYLInFEXVypV8jfk"),
            "第一块体文不得残留: {out}"
        );
        assert!(
            !out.contains("MIGbOGJQgQEXypV8jfk34GkxFhD90vcNLYLInFEXVAJBAKzz"),
            "第二块体文不得残留: {out}"
        );
        // 即时登记闸与最终快照校验必须同口径放行。
        let entries = t.restore_entries_for_request().unwrap();
        assert_eq!(entries.len(), 2, "两块 PEM 的反向映射都在快照里");
        let full = t.restore_entries().unwrap();
        assert_eq!(full.len(), 2);
        // 两个 token 的往返还原都正确。
        let mut r = crate::gateway::restore::TokenRestorer::new(entries);
        let mut restored = r.feed(out.as_bytes());
        restored.extend(r.finish());
        assert_eq!(
            String::from_utf8(restored).unwrap(),
            text,
            "两个 PEM token 都必须可逆还原"
        );
    }

    /// 两个不同 PEM 块跨请求(先后轮次)登记同样不得误判冲突。
    #[test]
    fn distinct_pem_blocks_across_requests_do_not_conflict() {
        let pem1 = "-----BEGIN RSA PRIVATE KEY-----\nMIIBOgIBAAJBAKj34GkxFhD90vcNLYLInFEXVypV8jfk\n-----END RSA PRIVATE KEY-----";
        let pem2 = "-----BEGIN EC PRIVATE KEY-----\nMIGbAQEXypV8jfk34GkxFhD90vcNLYLInFEXV8jfkVAJBAK\n-----END EC PRIVATE KEY-----";
        let mut t = tokenizer();
        let (out1, _) = t.tokenize(pem1, ScrubLevel::Balanced).unwrap();
        t.begin_request();
        let (out2, _) = t.tokenize(pem2, ScrubLevel::Balanced).unwrap();
        assert_ne!(out1, out2, "两块不同 PEM 必须得到不同 token");
        // 全量快照(跨请求)两条都在,且最终校验与即时登记同口径放行。
        let full = t.restore_entries().unwrap();
        assert_eq!(full.len(), 2, "跨请求两块 PEM 都在还原快照里: {full:?}");
        // 本请求作用域只剩第二块( begin_request 清 scope,口径与既有测试一致)。
        let entries = t.restore_entries_for_request().unwrap();
        assert_eq!(entries.len(), 1);
        let mut r = crate::gateway::restore::TokenRestorer::new(entries);
        let mut restored = r.feed(out2.as_bytes());
        restored.extend(r.finish());
        assert_eq!(String::from_utf8(restored).unwrap(), pem2);
        // 回贴在途对话里的同格式令牌应原样保留并重新纳入恢复作用域。
        t.begin_request();
        let (echoed, hits) = t.tokenize(&out1, ScrubLevel::Strict).unwrap();
        assert_eq!(echoed, out1);
        assert!(hits.is_empty(), "{hits:?}");
        assert_eq!(
            t.restore_entries_for_request().unwrap(),
            vec![(out1.clone(), pem1.to_string())]
        );
        // 历史轮次的第一块经 allow_historical_restore 仍可还原。
        t.begin_request();
        t.allow_historical_restore();
        let mut r =
            crate::gateway::restore::TokenRestorer::new(t.restore_entries_for_request().unwrap());
        let mut restored = r.feed(out1.as_bytes());
        restored.extend(r.finish());
        assert_eq!(String::from_utf8(restored).unwrap(), pem1);
    }

    #[test]
    fn user_aliases_crossing_on_punctuation_are_rejected() {
        let aliases = vec![
            ("label one".into(), "first---".into()),
            ("label two".into(), "---second".into()),
        ];
        let save = tokenizer().set_user_map(aliases.clone());
        // 启动时载入的表仍受即时登记闸和最终快照校验。
        let mut t = Tokenizer::new([7; 32], aliases);
        t.tokenize("label one", ScrubLevel::Minimal).unwrap();
        assert_eq!(
            (
                save,
                t.tokenize("label two", ScrubLevel::Minimal).err(),
                t.restore_entries_for_request().err(),
            ),
            (
                Err(TokenizeError::Conflict),
                Some(TokenizeError::Conflict),
                Some(TokenizeError::Conflict)
            )
        );
    }

    #[test]
    fn same_truth_reuses_existing_vault_token() {
        // 裁定 §5:同真值已 tokenize 过复用既有 vault 映射(内容寻址 HMAC
        // 天然保证同串同 token,vault 不重复登记、不重排插入序)。
        let mut t = tokenizer();
        let (o1, _) = t
            .tokenize("邮箱 zhangwei@acme.com", ScrubLevel::Balanced)
            .unwrap();
        let (o2, _) = t
            .tokenize("再发 zhangwei@acme.com 一次", ScrubLevel::Balanced)
            .unwrap();
        assert_eq!(t.vault_len(), 1);
        let token = &t.vault_entries()[0].0;
        assert!(o1.contains(token) && o2.contains(token));
    }

    #[test]
    fn vault_evicts_oldest_beyond_cap() {
        let mut t = tokenizer();
        // 直接登记 vault 条目(不走 tokenize):既有占位符作用域按映射代际
        // 缓存,逐条 tokenize 会让每次登记都失效缓存 → 作用域构建成本放大成
        // O(n²)(4100 次构建)。本用例只验 vault 的 FIFO 淘汰,登记路径本身
        // 由 vault_round_trip_source / 同真值复用 等用例覆盖。
        for i in 0..4100u32 {
            t.register_vault(format!("tok-{i:08}"), format!("138{i:08}"))
                .unwrap();
        }
        assert_eq!(t.vault_len(), 4096);
        let entries = t.vault_entries();
        assert!(
            !entries.iter().any(|(_, truth)| truth == "13800000003"),
            "最旧 4 条应被淘汰"
        );
        assert!(entries.iter().any(|(_, truth)| truth == "13800000004"));
        assert!(entries.iter().any(|(_, truth)| truth == "13800004099"));
    }

    #[test]
    fn evicted_token_remains_idempotent_and_restorable() {
        let mut t = tokenizer();
        for i in 0..4100u32 {
            t.register_vault(format!("tok-{i:08}"), format!("138{i:08}"))
                .unwrap();
        }

        let (out, _) = t.tokenize("tok-00000000", ScrubLevel::Balanced).unwrap();
        assert_eq!(out, "tok-00000000");
        let entries = t.restore_entries().unwrap();
        assert!(entries
            .iter()
            .any(|(token, truth)| token == "tok-00000000" && truth == concat!("138", "00000000")));
        let mut restorer = crate::gateway::restore::TokenRestorer::new(entries);
        let mut restored = restorer.feed(out.as_bytes());
        restored.extend(restorer.finish());
        assert_eq!(
            String::from_utf8(restored).unwrap(),
            concat!("138", "00000000")
        );
    }

    #[test]
    fn vault_and_retired_history_full_rejects_new_mapping() {
        let mut t = tokenizer();
        for i in 0..(VAULT_CAP * 2) as u32 {
            t.register_vault(format!("tok-{i:08}"), format!("138{i:08}"))
                .unwrap();
        }

        let result = t.register_vault("tok-overflow".to_string(), "13890216680".to_string());

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().to_string(), "kaya_gateway_vault_full");
        assert_eq!(t.vault_len(), VAULT_CAP);
    }

    #[test]
    fn vault_byte_budget_is_shared_and_released_on_rejected_transaction() {
        let mut t = tokenizer();
        t.vault_bytes_limit = 24;
        t.register_vault("token-a".into(), "truth-a".into())
            .unwrap();

        let result = t.with_vault_transaction(|t| {
            t.register_vault("token-b".into(), "abc".into())?;
            t.register_vault("token-c".into(), "abc".into())
        });
        assert_eq!(result, Err(TokenizeError::VaultFull));
        assert_eq!(
            t.vault_entries(),
            vec![("token-a".into(), "truth-a".into())]
        );
        assert!(!t.preparing_request);
        assert_eq!(t.vault_bytes, 14);

        t.register_vault("token-d".into(), "def".into()).unwrap();
        t.register_vault("token-d".into(), "def".into()).unwrap();
        assert_eq!(t.vault_bytes, 24);
        assert_eq!(
            t.register_vault("token-e".into(), "x".into()),
            Err(TokenizeError::VaultFull)
        );
    }

    #[test]
    fn rejected_transaction_preserves_active_order_and_retired_mappings() {
        let mut t = tokenizer();
        for i in 0..=VAULT_CAP {
            t.register_vault(format!("tok-{i:08}"), format!("truth-{i:08}"))
                .unwrap();
        }
        let active = t.vault_order.clone();
        let bytes = t.vault_bytes;
        let result = t.with_vault_transaction(|t| {
            t.register_vault("new-token".into(), "new-truth".into())?;
            t.register_vault("tok-00000000".into(), "different-truth".into())
        });
        assert_eq!(result, Err(TokenizeError::Conflict));
        assert_eq!(t.vault_order, active);
        assert_eq!(t.retired_vault.len(), 1);
        assert_eq!(t.vault_bytes, bytes);

        t.with_vault_transaction(|t| t.register_vault("new-token".into(), "new-truth".into()))
            .unwrap();
        assert_eq!(t.vault_len(), VAULT_CAP);
        assert_eq!(
            t.retired_vault.get("tok-00000001").unwrap(),
            "truth-00000001"
        );
        assert_eq!(t.vault_order.back().unwrap(), "new-token");
    }

    /// 2026-10-14 复审 Critical-1:超长文本(>ENTROPY_TEXT_CAP)整段跳过
    /// 高熵兜底 —— 不 redact 也不 Warned;具名 secret 规则不受影响。
    #[test]
    fn entropy_rule_skipped_for_overlong_text() {
        let candidate = "aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG"; // 既有 Strict 正样本
        let long_text = format!("{} {candidate}", "z".repeat(ENTROPY_TEXT_CAP + 1));
        let mut t = tokenizer();
        let (out, hits) = t.tokenize(&long_text, ScrubLevel::Strict).unwrap();
        assert!(
            out.contains(candidate),
            "超长文本的熵候选不得被替换: {}…",
            &out[..64]
        );
        assert!(
            !hits.iter().any(|h| h.category == "entropy-string"),
            "超长文本连 Warned 都不记: {hits:?}"
        );
        // 对照:同一候选在短文本里 Strict 档正常替换(锁上限是唯一变量)。
        let (out2, hits2) = tokenizer().tokenize(candidate, ScrubLevel::Strict).unwrap();
        assert!(!out2.contains(candidate));
        assert!(hits2
            .iter()
            .any(|h| h.category == "entropy-string" && h.action == HitAction::Tokenized));
        // 具名 secret 规则不受上限影响:超长文本里的 sk- 前缀 key 仍令牌化。
        let with_key = format!(
            "{} sk-ant-api03-abcdef123456abcdef123456ab",
            "z".repeat(ENTROPY_TEXT_CAP + 1)
        );
        let (out3, hits3) = tokenizer().tokenize(&with_key, ScrubLevel::Strict).unwrap();
        assert!(!out3.contains("abcdef123456abcdef123456"));
        assert!(hits3.iter().any(|h| h.category == "anthropic-key"));
    }

    /// 2026-10-14 复审 Critical-1:tokenize_scoped 的 allow_entropy=false
    /// 只跳高熵兜底,其余规则照常。
    #[test]
    fn tokenize_scoped_entropy_gate() {
        let candidate = "aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG";
        let mut t = tokenizer();
        let (out, hits) = t
            .tokenize_scoped(candidate, ScrubLevel::Strict, false)
            .unwrap();
        assert_eq!(out, candidate, "allow_entropy=false 时熵规则整体跳过");
        assert!(!hits.iter().any(|h| h.category == "entropy-string"));
        // secret 规则仍生效。
        let (out2, hits2) = t
            .tokenize_scoped("key sk-abcdefghijklmnop", ScrubLevel::Minimal, false)
            .unwrap();
        assert!(!out2.contains("sk-abcdefghijklmnop"));
        assert!(hits2.iter().any(|h| h.category == "deepseek-key"));
    }

    /// Task 9(2026-10-21 隐私保护统计):Tokenized 命中携带原文与令牌。
    /// 注:brief 原夹具断言 `kaytok_` 前缀,但 email 是 Email 形状
    /// (`user-<8alnum>@example.com`,非 Generic 的 `kaytok_<cat>_` 形态),
    /// 令牌前缀断言按 Email 形状修正。
    #[test]
    fn tokenized_hit_carries_original_and_token() {
        let mut t = Tokenizer::new([7u8; 32], vec![]);
        let (out, hits) = t
            .tokenize("邮箱 a@b.com 谢谢", crate::llm::scrub::ScrubLevel::Balanced)
            .unwrap();
        let hit = hits.iter().find(|h| h.category == "email").unwrap();
        assert_eq!(hit.original, "a@b.com");
        let token = hit.token.as_deref().unwrap();
        assert!(
            token.starts_with("user-") && token.ends_with("@example.com"),
            "Email 形状令牌: {token}"
        );
        assert!(out.contains(token), "输出含替换后的令牌");
        assert!(!out.contains("a@b.com"));
    }

    /// Task 9:Warned 命中(未替换)携带原文、无令牌。
    /// 夹具借自 `high_entropy_warn_only_at_balanced_redact_at_strict` 的
    /// 已知命中样本(brief 注:post_filter 三守卫可能拒绝自拟串)。
    #[test]
    fn warned_hit_has_original_but_no_token() {
        let mut t = Tokenizer::new([7u8; 32], vec![]);
        // 高熵兜底在 Balanced 档是 warn-only(redact_by_default=false)。
        let entropy = "aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG";
        let (_out, hits) = t
            .tokenize(entropy, crate::llm::scrub::ScrubLevel::Balanced)
            .unwrap();
        let hit = hits.iter().find(|h| h.action == HitAction::Warned).unwrap();
        assert_eq!(hit.original, entropy);
        assert!(hit.token.is_none());
    }

    /// Task 9:用户令牌表命中携带用户指定令牌。
    #[test]
    fn user_map_hit_carries_user_token() {
        let mut t = Tokenizer::new([7u8; 32], vec![("sk-my-secret".into(), "MYTOKEN".into())]);
        let (_out, hits) = t
            .tokenize("key=sk-my-secret", crate::llm::scrub::ScrubLevel::Balanced)
            .unwrap();
        let hit = hits.iter().find(|h| h.category == "user-token").unwrap();
        assert_eq!(hit.original, "sk-my-secret");
        assert_eq!(hit.token.as_deref(), Some("MYTOKEN"));
    }

    /// Task 9 隐私不变量:original 是准敏感数据,Debug 输出必须脱敏
    /// (original → `<redacted>`,token → `Some("<redacted>")` / `None`)。
    #[test]
    fn token_hit_debug_redacts_original_and_token() {
        let hit = TokenHit {
            category: "email",
            action: HitAction::Tokenized,
            bytes: 7,
            original: "a@b.com".to_string(),
            token: Some("user-deadbeef@example.com".to_string()),
            ..Default::default()
        };
        let dbg = format!("{hit:?}");
        assert!(!dbg.contains("a@b.com"), "原文不得进 Debug: {dbg}");
        assert!(!dbg.contains("deadbeef"), "令牌不得进 Debug: {dbg}");
        assert!(dbg.contains("<redacted>"));
        // Warned(token=None)形态同样不泄露原文。
        let warned = TokenHit {
            category: "entropy-string",
            action: HitAction::Warned,
            bytes: 27,
            original: "aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG".to_string(),
            token: None,
            ..Default::default()
        };
        let dbg2 = format!("{warned:?}");
        assert!(
            !dbg2.contains("aB3xY9zQ2wE8rT6yU5iO4pA7sD9fG"),
            "Warned 原文不得进 Debug: {dbg2}"
        );
    }

    #[test]
    fn set_user_map_replaces_and_longest_truth_wins() {
        let mut t = Tokenizer::new([7u8; 32], vec![("张三".into(), "甲".into())]);
        t.set_user_map(vec![
            ("张三丰".into(), "乙".into()),
            ("张三".into(), "甲".into()),
        ])
        .unwrap();
        let (out, _) = t.tokenize("张三丰和张三", ScrubLevel::Balanced).unwrap();
        // 最长真值优先:位置 0 的「张三丰」整段映射为乙(短真值「张三」在
        // 同位置的重叠命中被丢弃);第二处独立的「张三」仍正常映射为甲。
        assert_eq!(out, "乙和甲");
    }

    #[test]
    fn large_user_map_preserves_literal_matching_and_reindexes_on_replacement() {
        let mut map: Vec<_> = (0..32)
            .map(|i| (format!("private fixture {i}"), format!("alias{i}")))
            .collect();
        map.extend([
            ("原文.[研发]".into(), "fixture-east".into()),
            ("原文.[研发].阶段".into(), "fixture-west".into()),
            (String::new(), "unused".into()),
        ]);
        let mut tok = Tokenizer::new([7u8; 32], map.clone());
        let padding = "compile complete\n".repeat(256);
        let sample = "原文.[研发].阶段 / 原文.[研发] / 原文x研";
        let long = format!("{padding}{sample}");
        assert_eq!(tok.user_truth_matches(&long).unwrap().iter().count(), 2);
        let (short_out, _) = tok.tokenize(sample, ScrubLevel::Minimal).unwrap();
        let (long_out, long_hits) = tok.tokenize(&long, ScrubLevel::Minimal).unwrap();
        assert_eq!(short_out, "fixture-west / fixture-east / 原文x研");
        assert_eq!(long_out.strip_prefix(&padding), Some(short_out.as_str()));
        assert_eq!(long_hits.len(), 2);

        map.retain(|(truth, _)| !truth.starts_with("原文"));
        map.push(("原文x研".into(), "fixture-new".into()));
        tok.set_user_map(map).unwrap();
        assert_eq!(tok.user_truth_matches(&long).unwrap().iter().count(), 1);
        let (updated_out, updated_hits) = tok.tokenize(&long, ScrubLevel::Minimal).unwrap();
        assert_eq!(
            updated_out.strip_prefix(&padding),
            Some("原文.[研发].阶段 / 原文.[研发] / fixture-new")
        );
        assert_eq!(updated_hits.len(), 1);
    }

    #[test]
    fn public_protocol_tool_call_ids_are_not_entropy_hits() {
        // 2026-10-24 v2:`call_*` / `toolu_*` 是 Agent 协议公开标识符,不是
        // secret;它们在每轮对话历史里重放,是隐私统计最大的误报来源。
        let id = "call_0d2f9a8b7c6e5f4a3b2c1d0e9f8a7b";
        for level in [ScrubLevel::Balanced, ScrubLevel::Strict] {
            let (out, hits) = tokenizer()
                .tokenize(&format!("tool id {id} end"), level)
                .unwrap();
            assert_eq!(out, format!("tool id {id} end"));
            assert!(
                hits.is_empty(),
                "公开协议 id 不应产生任何命中: {level:?} {hits:?}"
            );
        }
    }

    #[test]
    fn random_base64url_without_public_prefix_still_hits_entropy() {
        // 对照:同形态但无公开协议前缀的串仍按高熵命中(防豁免过宽)。
        let s = "x0d2f9a8b7c6e5f4a3b2c1d0e9f8a7b";
        let (_out, hits) = tokenizer()
            .tokenize(&format!("value {s} end"), ScrubLevel::Strict)
            .unwrap();
        assert!(
            hits.iter().any(|h| h.category == "entropy-string"),
            "无前缀的高熵串仍应命中: {hits:?}"
        );
    }

    /// 2026-10-24 review 阻塞-1:公开协议 id 前缀里的 `_` 是单词字符,
    /// 带 `\b` 的具名规则在全文本扫描中失配,又会被公开 ID 豁免吞掉 ——
    /// 已知 secret 直发上游。所有协议前缀 × Balanced/Strict 都必须命中
    /// 具名规则(不是 entropy),且原文不出现在输出里。
    #[test]
    fn named_secret_inside_public_protocol_id_is_tokenized() {
        // review 原文样例(Strict 下此前 hits 为空、原文直发上游)。输入与
        // 「原文不出现」断言共用同一常量(2026-10-24 minor:此前两处写的是
        // 不同 secret,断言恒真)。
        let sample = "sk-uHXKsrGyKLFGHozb";
        let (out, hits) = tokenizer()
            .tokenize(&format!("tool id call_{sample} end"), ScrubLevel::Strict)
            .unwrap();
        assert!(!out.contains(sample), "got {out}");
        assert!(
            hits.iter().any(|h| h.category == "deepseek-key"),
            "review 样例必须命中具名规则: {hits:?}"
        );

        let secret = "sk-yEKuO27EB5XXuCbI";
        for prefix in ["call_", "toolu_", "tool_", "fc_", "resp_", "msg_"] {
            let candidate = format!("{prefix}{secret}");
            for level in [ScrubLevel::Balanced, ScrubLevel::Strict] {
                let (out, hits) = tokenizer()
                    .tokenize(&format!("id {candidate} end"), level)
                    .unwrap();
                assert!(
                    !out.contains(secret),
                    "{prefix} / {level:?}: 内嵌 secret 必须令牌化, got {out}"
                );
                assert!(
                    hits.iter().any(|h| h.category == "deepseek-key"),
                    "{prefix} / {level:?}: 必须命中具名规则: {hits:?}"
                );
                // 具名优先:该位置不再记成高熵命中。
                assert!(
                    !hits.iter().any(|h| h.category == "entropy-string"),
                    "{prefix} / {level:?}: 具名命中不应再报高熵: {hits:?}"
                );
            }
        }
    }

    /// 同一类「前缀末尾是单词字符 ⇒ `\b` 不成立」的具名规则在公开 id
    /// body 里也要命中(不止 bare sk-)。
    #[test]
    fn other_boundary_anchored_named_rules_hit_inside_public_ids() {
        let cases: [(&str, &str); 3] = [
            ("call_gho_", "0123456789abcdefghijabcdefghij012345"), // gho_ + 36
            ("toolu_npm_", "0123456789abcdefghijabcdefghij012345"), // npm_ + 36
            ("resp_sbp_", "0123456789abcdef0123456789abcdef01234567"), // sbp_ + 40 hex
        ];
        for (prefix, body) in cases {
            let candidate = format!("{prefix}{body}");
            let (out, hits) = tokenizer()
                .tokenize(&format!("id {candidate} end"), ScrubLevel::Strict)
                .unwrap();
            assert_ne!(
                out,
                format!("id {candidate} end"),
                "{prefix}: 内嵌具名 secret 必须被令牌化"
            );
            assert!(
                hits.iter().any(|h| tier_of(h.category) == Tier::Secret),
                "{prefix}: 必须命中 secret 类具名规则: {hits:?}"
            );
        }
    }

    /// 非公开 ID 的「`_` 后跟裸 sk-」边界形态同样必须命中(前导边界改
    /// 后过滤后覆盖,不限公开 ID)。
    #[test]
    fn bare_sk_after_underscore_prefix_is_tokenized() {
        let secret = "sk-uHXKsrGyKLFGHozb";
        for level in [ScrubLevel::Balanced, ScrubLevel::Strict] {
            let (out, hits) = tokenizer()
                .tokenize(&format!("token_{secret}"), level)
                .unwrap();
            assert!(!out.contains(secret), "{level:?}: 必须令牌化, got {out}");
            assert!(
                hits.iter().any(|h| h.category == "deepseek-key"),
                "{level:?}: 必须命中 deepseek-key: {hits:?}"
            );
        }
        // 对照:词内出现(前一字符是字母)不算 key,避免误伤 task-… 之类。
        let (out, _hits) = tokenizer()
            .tokenize("task-uHXKsrGyKLFGHozb", ScrubLevel::Strict)
            .unwrap();
        assert!(out.contains("task-uHXKsrGyKLFGHozb"));
    }

    /// 2026-10-24 review 第二轮阻塞-1:secret 不在 body 起点、或后接单词
    /// 字符时,具名规则的 `\b` 两端都不成立 —— body 补扫必须覆盖这些
    /// 起止边界形态(宽松边界:把 `_` 当词边界)。
    #[test]
    fn named_secret_in_middle_or_suffix_of_public_id_is_tokenized() {
        // gho_ + 36 alnum / sk- + 32 alnum(独立夹具)。
        let gho = concat!("gho_", "7Qm2Xc9Vt4Lb8Nz1Rk6Wd3Ha5Ju0Py7Sg2Te");
        let sk = concat!("sk-", "Zx8Qm3Rt6Vy1Nb4Kc7Ld0Jf5Hs2Ga9We");
        // 模式本身不含 `_`、只靠 `\b` 的规则(TWILIO `SK`+hex / 阿里云 `LTAI`)
        // 同样要走宽松文本。
        let ltai = concat!("LTAI", "EyJibb03SKXeN023k7");
        let twilio = concat!("SK", "0123456789abcdef0123456789abcdef");
        let cases = [
            format!("call_x_{gho}"),
            format!("call_{gho}_x"),
            format!("toolu_x_{gho}_y"),
            format!("resp_{sk}_x"),
            format!("fc_x_{sk}"),
            format!("msg_x_{ltai}"),
            format!("call_x_{twilio}"),
        ];
        for candidate in cases {
            for level in [ScrubLevel::Balanced, ScrubLevel::Strict] {
                let (out, hits) = tokenizer()
                    .tokenize(&format!("id {candidate} end"), level)
                    .unwrap();
                assert!(
                    !out.contains(gho)
                        && !out.contains(sk)
                        && !out.contains(ltai)
                        && !out.contains(twilio),
                    "{candidate} / {level:?}: 内嵌 secret 必须令牌化, got {out}"
                );
                assert!(
                    hits.iter().any(|h| tier_of(h.category) == Tier::Secret),
                    "{candidate} / {level:?}: 必须命中 secret 类具名规则: {hits:?}"
                );
                assert!(
                    !hits.iter().any(|h| h.category == "entropy-string"),
                    "{candidate} / {level:?}: 具名命中不应再报高熵: {hits:?}"
                );
            }
        }
    }

    /// 2026-10-24 review 第三轮阻塞:body 补扫曾按 256 字节上限丢弃候选,
    /// 而高熵豁免不看候选是否真的补扫过 —— 超长公开 id 里的具名 secret
    /// 在 Balanced(高熵只 Warned)下原样上行。256 / 257 字节边界两侧、
    /// Balanced / Strict 两档都必须令牌化。
    #[test]
    fn oversized_public_id_body_still_scans_named_secrets() {
        let secret = concat!("gho_", "hgfGBUYqAFMrxs5tM54eTUDdzizJwFldhgfG");
        // body = pad + "_" + secret(40 字节),按目标总长反算 pad:覆盖 256
        // 边界两侧,以及 reviewer 探针的 301 字节形态。
        for target in [256usize, 257, 301] {
            let pad_len = target - 1 - secret.len();
            let candidate = format!("call_{}_{secret}", "x".repeat(pad_len));
            let body_len = candidate.len() - "call_".len();
            assert_eq!(body_len, target, "夹具构造错误");
            for level in [ScrubLevel::Balanced, ScrubLevel::Strict] {
                let (out, hits) = tokenizer()
                    .tokenize(&format!("id {candidate} end"), level)
                    .unwrap();
                assert!(
                    !out.contains(secret),
                    "{target} 字节 body / {level:?}: 内嵌 secret 必须令牌化, got {} 字节输出",
                    out.len()
                );
                assert!(
                    hits.iter().any(|h| tier_of(h.category) == Tier::Secret),
                    "{target} 字节 body / {level:?}: 必须命中 secret 类具名规则: {hits:?}"
                );
            }
        }
    }

    /// 候选数上限同样会制造「未补扫却豁免」的空洞:第 1025 个之后的候选
    /// 也必须在补扫集合里(与长度上限同一条不变量)。
    #[test]
    fn many_public_ids_are_all_rescanned() {
        let mut text = String::new();
        for _ in 0..1100 {
            text.push_str("call_abc_defghijklmnopqrstuvwxyz012345 ");
        }
        let secret = concat!("gho_", "DAqFHD0QTDo3jD9hnMt8LJLO4jvuwSucDAqF");
        text.push_str(&format!("call_x_{secret} end"));
        for level in [ScrubLevel::Balanced, ScrubLevel::Strict] {
            let (out, hits) = tokenizer().tokenize(&text, level).unwrap();
            assert!(!out.contains(secret), "{level:?}: 超 1024 个候选也要补扫");
            assert!(
                hits.iter().any(|h| tier_of(h.category) == Tier::Secret),
                "{level:?}: {hits:?}"
            );
        }
    }

    #[test]
    fn public_id_rescans_charge_an_exact_match_once_per_rule() {
        for source in ["call_AKIA1234567890123456", "call_AKIA1234567890123456_end"] {
            let mut tok = tokenizer();
            tok.request_match_limit = 2;
            let (out, hits) = tok.tokenize(source, ScrubLevel::Minimal).unwrap();
            assert_ne!(out, source);
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].category, "aws-access-key");
        }
    }

    /// 对照:干净的公开协议 id(含 `_` 分段)仍完全豁免,不被宽松补扫误伤。
    #[test]
    fn clean_public_id_with_underscore_segments_stays_exempt() {
        for id in [
            "call_abc_defghijklmnopqrstuvwxyz012345",
            "toolu_agent_0123456789abcdefghijklmn",
            "msg_conv_2026_10_24_abcdefghijklmnop",
        ] {
            for level in [ScrubLevel::Balanced, ScrubLevel::Strict] {
                let (out, hits) = tokenizer()
                    .tokenize(&format!("id {id} end"), level)
                    .unwrap();
                assert_eq!(out, format!("id {id} end"), "{id} / {level:?}");
                assert!(hits.is_empty(), "{id} / {level:?}: {hits:?}");
            }
        }
    }

    /// 宽松边界正则必须对全部含 `_` 的网关规则编译通过(否则补扫会静默
    /// 缺一路,等于保留原漏点)。
    #[test]
    fn boundary_relaxed_compiles_for_all_underscore_patterns() {
        let mut checked = 0;
        for r in crate::llm::scrub::gateway_rules() {
            if r.re.as_str().contains('_') {
                assert!(
                    boundary_relaxed(r.re.as_str()).is_some(),
                    "{} 的宽松正则编译失败",
                    r.category
                );
                checked += 1;
            }
        }
        assert!(checked >= 10, "含 `_` 的规则数异常: {checked}");
    }

    /// 幂等不变量(2026-10-26 Task 4 起为双重保护:既有占位符保护 +
    /// email 令牌形态的公开夹具自免疫,两者独立成立)。
    #[test]
    fn existing_token_is_idempotent_across_three_requests() {
        let mut t = tokenizer();
        let real = "user-VEHWwatj@realmail.net";
        let (first, _) = t.tokenize(real, ScrubLevel::Balanced).unwrap();
        assert_ne!(first, real);
        let (second, _) = t.tokenize(&first, ScrubLevel::Balanced).unwrap();
        let (third, _) = t.tokenize(&second, ScrubLevel::Balanced).unwrap();
        assert_eq!(first, second);
        assert_eq!(second, third);

        let mut restorer = crate::gateway::restore::TokenRestorer::new(t.vault_entries());
        let mut restored = restorer.feed(third.as_bytes());
        restored.extend(restorer.finish());
        assert_eq!(String::from_utf8(restored).unwrap(), real);
    }

    #[test]
    fn token_fragment_inside_longer_e4_string_is_not_shielded() {
        let mut t = tokenizer();
        let real = "user-VEHWwatj@realmail.net";
        let (token, _) = t.tokenize(real, ScrubLevel::Balanced).unwrap();
        let embedded = format!("prefix{token}suffix");
        let (out, _) = t.tokenize(&embedded, ScrubLevel::Balanced).unwrap();
        assert_ne!(
            out, embedded,
            "较长 E4 字符串必须重新评估,不能豁免其中的令牌片段"
        );
        assert!(!out.contains(&token), "不得把令牌片段留在新令牌中: {out}");
    }

    #[test]
    fn conflicting_user_token_is_rejected_without_overwriting_vault() {
        let mut t = tokenizer();
        t.set_user_map(vec![("alpha".into(), "shared-token".into())])
            .unwrap();
        let (out, _) = t.tokenize("alpha", ScrubLevel::Balanced).unwrap();
        assert_eq!(out, "shared-token");

        let err = t
            .set_user_map(vec![("beta".into(), "shared-token".into())])
            .unwrap_err();
        assert_eq!(err, TokenizeError::Conflict);
        assert!(t
            .vault_entries()
            .iter()
            .any(|(token, truth)| token == "shared-token" && truth == "alpha"));
    }

    #[test]
    fn user_alias_containing_a_restorable_vault_token_is_rejected() {
        let mut t = Tokenizer::new([7; 32], vec![]);
        let (token, _) = t.tokenize("13858125959", ScrubLevel::Balanced).unwrap();
        assert_eq!(token, "13816370036");
        assert_eq!(
            t.set_user_map(vec![("other-secret".into(), format!(".{token}"))]),
            Err(TokenizeError::Conflict)
        );
    }

    #[test]
    fn generating_a_user_alias_cannot_register_an_ambiguous_restore_unit() {
        // boot/手改表绕过写入期校验;运行期登记仍须在上游前拒绝。
        let mut t = Tokenizer::new(
            [7; 32],
            vec![("other-secret".into(), ".13816370036".into())],
        );
        let (token, _) = t.tokenize("13858125959", ScrubLevel::Balanced).unwrap();
        t.begin_request();
        assert_eq!(
            t.tokenize(&format!(".{token} other-secret"), ScrubLevel::Balanced)
                .unwrap_err(),
            TokenizeError::Conflict
        );
        assert_eq!(t.vault_entries(), vec![(token, "13858125959".into())]);
    }

    #[test]
    fn historical_overlapping_aliases_are_rejected_by_the_final_snapshot() {
        let mut t = Tokenizer::new([7; 32], vec![]);
        // 模拟旧版本已经留下的歧义映射;不能靠新的登记闸掩盖快照缺口。
        t.vault.insert("13816370036".into(), "13858125959".into());
        t.vault.insert(".13816370036".into(), "other-secret".into());
        t.vault_order
            .extend(["13816370036".into(), ".13816370036".into()]);
        t.begin_request();
        t.tokenize(".13816370036", ScrubLevel::Balanced).unwrap();
        assert_eq!(
            t.restore_entries_for_request(),
            Err(TokenizeError::Conflict)
        );
    }

    #[test]
    fn long_punctuation_aliases_still_check_exact_crossing() {
        let common = "!".repeat(2048);
        let left = format!("/{}", common);
        let right = format!("{}?", common);
        let independent = "%".repeat(2048);
        assert!(restore_tokens_overlap(&left, &right));
        assert!(!restore_tokens_overlap(&left, &independent));
        assert_eq!(
            validate_restore_entries([(left.as_str(), "one"), (right.as_str(), "two")]),
            Err(TokenizeError::Conflict)
        );
        assert_eq!(
            validate_restore_entries([(left.as_str(), "one"), ("short-alias", "two")]),
            Ok(())
        );
    }

    #[test]
    fn crossing_aliases_verify_every_fingerprint_collision_by_bytes() {
        // 基数 1 只累加字节，刻意让 `!!` 和 `" ` 相撞。
        assert!(!crossing_restore_tokens(
            &[b"/!!", b"\" ?"],
            1,
            RandomState::new(),
        ));
        assert!(crossing_restore_tokens(
            &[b"/!!", b"/\" ", b"!!#"],
            1,
            RandomState::new(),
        ));
    }

    #[test]
    fn long_punctuation_aliases_hash_only_linear_input_bytes() {
        use std::cell::Cell;
        use std::hash::Hasher;

        struct MeasuredHasher<'a> {
            inner: std::hash::DefaultHasher,
            bytes: &'a Cell<usize>,
        }

        struct MeasuredBuildHasher<'a>(&'a Cell<usize>);

        impl<'a> BuildHasher for MeasuredBuildHasher<'a> {
            type Hasher = MeasuredHasher<'a>;

            fn build_hasher(&self) -> Self::Hasher {
                MeasuredHasher {
                    inner: std::hash::DefaultHasher::new(),
                    bytes: self.0,
                }
            }
        }

        impl Hasher for MeasuredHasher<'_> {
            fn finish(&self) -> u64 {
                self.inner.finish()
            }

            fn write(&mut self, bytes: &[u8]) {
                self.bytes.set(self.bytes.get() + bytes.len());
                self.inner.write(bytes);
            }
        }

        // 两条完全不相交且各自存在大量自重叠的旧别名。允许哈希表扩容及
        // 常数次探测，但不能在每个长度上重新哈希整段标点。
        let left = ".".repeat(8192);
        let right = "-".repeat(8192);
        let bytes = Cell::new(0);
        assert_eq!(
            validate_restore_entries_with_suffix_hasher(
                [
                    (left.as_str(), "left value"),
                    (right.as_str(), "right value")
                ],
                MeasuredBuildHasher(&bytes),
            ),
            Ok(())
        );
        assert!(
            bytes.get() <= 64 * (left.len() + right.len()),
            "后缀索引哈希字节数超线性预算: {}",
            bytes.get()
        );
    }

    #[test]
    fn blank_legacy_aliases_remove_distinct_values_without_using_vault_capacity() {
        let mut t = tokenizer();
        t.set_user_map(vec![
            ("private-name-one".into(), "  ".into()),
            ("private-name-two".into(), String::new()),
        ])
        .unwrap();
        let (out, _) = t
            .tokenize("private-name-one and private-name-two", ScrubLevel::Minimal)
            .unwrap();
        assert_eq!(out, " and ");
        assert_eq!(t.vault_len(), 0);
        assert!(t.restore_entries().unwrap().is_empty());
    }

    #[test]
    fn embedded_user_mapping_round_trips_whole_identifier_units() {
        let mut t = Tokenizer::new([7; 32], vec![("secret".into(), "prod".into())]);
        let input = "secretTail midsecretTail mysecret pre.secret pre_secret pre@secret pre-secret secret.tail secret_tail secret@tail secret-tail secretsecret";
        let expected = "prodTail midprodTail myprod pre.prod pre_prod pre@prod pre-prod prod.tail prod_tail prod@tail prod-tail prodprod";
        t.begin_request();
        let (out, _) = t.tokenize(input, ScrubLevel::Balanced).unwrap();
        assert_eq!(out, expected);
        let entries = t.restore_entries_for_request().unwrap();
        assert!(
            !entries.iter().any(|(token, _)| token == "prod"),
            "只实际产生完整单元时,不能顺便恢复孤立短 alias"
        );
        let mut restorer = crate::gateway::restore::TokenRestorer::new(entries);
        let mut restored = Vec::new();
        for chunk in out.as_bytes().chunks(2) {
            restored.extend(restorer.feed(chunk));
        }
        restored.extend(restorer.finish());
        assert_eq!(String::from_utf8(restored).unwrap(), input);
        // 新请求仍识别这些完整占位单元,但无关的更长标识符不能误恢复。
        t.begin_request();
        let (again, _) = t.tokenize(&out, ScrubLevel::Balanced).unwrap();
        assert_eq!(again, out);
        let mut restorer =
            crate::gateway::restore::TokenRestorer::new(t.restore_entries_for_request().unwrap());
        let mut restored = restorer.feed(b"XmyprodY myprod");
        restored.extend(restorer.finish());
        assert_eq!(String::from_utf8(restored).unwrap(), "XmyprodY mysecret");
    }

    #[test]
    fn embedded_units_leave_standalone_punctuation_and_markdown_outside() {
        let cases = [
            ("mysecret mysecret.", "myprod myprod."),
            ("mysecret _mysecret_", "myprod _myprod_"),
            ("mysecret mysecret-", "myprod myprod-"),
            (".mysecret -mysecret mysecret@ _mysecret_", ".myprod -myprod myprod@ _myprod_"),
            ("前mysecret后 αsecretβ ２secret３ mysecret", "前myprod后 αprodβ ２prod３ myprod"),
            ("pre.secret pre_secret pre@secret pre-secret secret.tail secret_tail secret@tail secret-tail", "pre.prod pre_prod pre@prod pre-prod prod.tail prod_tail prod@tail prod-tail"),
            ("mysecret.. mysecret._ _mysecret_. mysecret--", "myprod.. myprod._ _myprod_. myprod--"),
        ];
        for (input, expected) in cases {
            for previous_request in [false, true] {
                let mut tokenizer = Tokenizer::new([7; 32], vec![("secret".into(), "prod".into())]);
                if previous_request {
                    tokenizer.tokenize("mysecret", ScrubLevel::Minimal).unwrap();
                }
                tokenizer.begin_request();
                let (out, _) = tokenizer
                    .tokenize(input, ScrubLevel::Minimal)
                    .unwrap_or_else(|error| panic!("{input}: {error}"));
                assert_eq!(out, expected);
                let entries = tokenizer.restore_entries_for_request().unwrap();
                let mut restorer = crate::gateway::restore::TokenRestorer::new(entries);
                let mut restored = restorer.feed(out.as_bytes());
                restored.extend(restorer.finish());
                assert_eq!(String::from_utf8(restored).unwrap(), input);
                tokenizer.begin_request();
                let (again, _) = tokenizer.tokenize(&out, ScrubLevel::Minimal).unwrap();
                assert_eq!(again, out, "历史完整单元不得随外侧句读变化");
            }
        }
    }

    #[test]
    fn empty_user_token_does_not_expand_match_surface() {
        let mut t = tokenizer();
        t.set_user_map(vec![("secret".into(), String::new())])
            .unwrap();
        let (out, _) = t.tokenize("secret", ScrubLevel::Balanced).unwrap();
        assert_eq!(out, "");
        let (other, _) = t.tokenize("ordinary text", ScrubLevel::Balanced).unwrap();
        assert_eq!(other, "ordinary text");
        // 空 token 不进既有占位符候选:空模式会匹配全文每个位置 → 全文被
        // 豁免、自动规则彻底失效。带真实 secret 时必须照常令牌化。
        let (out2, hits2) = t
            .tokenize("secret sk-2uoAWwbWX6rmjcA4", ScrubLevel::Balanced)
            .unwrap();
        assert!(
            hits2.iter().any(|h| h.category == "deepseek-key"),
            "空用户 token 不得扩大匹配面: {hits2:?}"
        );
        assert!(!out2.contains("sk-2uoAWwbWX6rmjcA4"), "{out2}");
    }

    /// 2026-10-26 Task 1(既有占位符保护):自动规则的匹配范围比既有占位符
    /// 更长时(邮箱 local 部分允许 '%',非 E4 字符),既有占位符仍必须原样
    /// 保留 —— 自动规则不得覆盖 `existing_placeholder` span。
    /// 2026-10-26 Task 4:email 令牌(`@example.com` 形态)同时是公开夹具,
    /// 本测试现为「占位符保护 + 夹具豁免」双重保护锁定(任一独立成立)。
    #[test]
    fn existing_placeholder_inside_longer_rule_match_is_preserved() {
        let mut t = tokenizer();
        let real = "user-VEHWwatj@realmail.net";
        let (token, _) = t.tokenize(real, ScrubLevel::Balanced).unwrap();
        assert_ne!(token, real);
        // '%' 不是 E4 字符 → 令牌两侧仍是完整令牌边界;但邮箱规则的匹配
        // 范围("pre%…@example.com")比令牌更长。
        let text = format!("pre%{token} tail");
        let (out, hits) = t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        assert_eq!(out, text, "既有占位符必须原样保留: {out}");
        assert!(hits.is_empty(), "被保护的 span 不得再记命中: {hits:?}");
    }

    #[test]
    fn ordinary_alias_cannot_hide_overlapping_vault_token() {
        let mut t = tokenizer();
        let real = "13858125959";
        let (token, _) = t.tokenize(real, ScrubLevel::Balanced).unwrap();
        assert_ne!(token, real);
        let alias = format!(".{}", &token[..3]);
        t.set_user_map(vec![("ordinary alias".into(), alias.clone())])
            .unwrap();
        let text = format!(".{token}");

        let scope = t.placeholder_scope();
        let protected = scope.spans(&text);
        assert_eq!(protected.spans, vec![(1, 1 + token.len())]);
        assert_eq!(protected.referenced_tokens, HashSet::from([token.as_str()]));

        t.begin_request();
        let (out, hits) = t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        assert_eq!(out, text, "普通别名不得吞掉重叠的 vault token: {out}");
        assert!(hits.is_empty(), "受保护 token 不得二次令牌化: {hits:?}");
        assert_eq!(
            t.restore_entries_for_request().unwrap(),
            vec![(token, real.into())]
        );
    }

    #[test]
    fn auto_matched_user_alias_cannot_hide_vault_token() {
        let mut t = tokenizer();
        let real = "13858125959";
        let (token, _) = t.tokenize(real, ScrubLevel::Balanced).unwrap();
        assert_ne!(token, real);
        let alias = format!(".{token}");
        assert!(t.auto_rule_hits(&alias), "前提:别名本身也命中 phone-cn");
        assert_eq!(
            t.set_user_map(vec![("wrong restore".into(), alias.clone())]),
            Err(TokenizeError::Conflict),
            "完整包含可恢复旧 token 的 alias 在写表时即拒绝"
        );

        let scope = t.placeholder_scope();
        let protected = scope.spans(&alias);
        assert_eq!(protected.spans, vec![(1, 1 + token.len())]);
        assert_eq!(protected.referenced_tokens, HashSet::from([token.as_str()]));

        t.begin_request();
        let (out, hits) = t.tokenize(&alias, ScrubLevel::Balanced).unwrap();
        assert_eq!(out, alias);
        assert!(
            hits.is_empty(),
            "vault span 不得被用户 alias 抢占: {hits:?}"
        );
        assert_eq!(
            t.restore_entries_for_request().unwrap(),
            vec![(token, real.into())],
            "响应必须回到 vault 真值,而不是重叠 alias 的真值"
        );
    }

    #[test]
    fn protected_spans_stay_sorted_across_priority_levels() {
        let mut t = tokenizer();
        let (vault_token, _) = t.tokenize("13858125959", ScrubLevel::Balanced).unwrap();
        let user_token = "13911112222".to_string();
        t.set_user_map(vec![("user truth".into(), user_token.clone())])
            .unwrap();
        let text = format!("{user_token} {vault_token}");

        let scope = t.placeholder_scope();
        let protected = scope.spans(&text);
        assert_eq!(
            protected.spans,
            vec![
                (0, user_token.len()),
                (
                    user_token.len() + 1,
                    user_token.len() + 1 + vault_token.len()
                ),
            ]
        );
        t.begin_request();
        let (out, hits) = t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        assert_eq!(out, text);
        assert!(hits.is_empty(), "两级 protected span 都应保留: {hits:?}");
    }

    #[test]
    fn secret_enclosing_existing_placeholder_fails_closed() {
        let mut t = tokenizer();
        let token = "user-UqWwzD93@example.com".to_string();
        t.register_vault(token.clone(), "user-Wk7kIZUG@example.com".to_string())
            .unwrap();
        let begin = ["-----BEGIN", "RSA", "PRIVATE", "KEY-----"].join(" ");
        let end = ["-----END", "RSA", "PRIVATE", "KEY-----"].join(" ");
        let pem = format!(
            "{begin}
VNDcaJV44SLBrSt_0-ZyGK5UJ6qbdBLjVNDcaJV44SLBrSt_
{token}
{end}"
        );
        assert!(crate::llm::scrub::ssh_key_regex().is_match(&pem));
        assert_eq!(t.placeholder_scope().spans(&pem).len(), 1);

        let result = t.tokenize(&pem, ScrubLevel::Balanced);

        assert!(
            result.is_err(),
            "外层 PEM 不得因内嵌占位符而跳过整块秘密保护"
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "kaya_gateway_protected_secret_overlap"
        );
    }

    #[test]
    fn user_secret_enclosing_existing_placeholder_fails_closed() {
        let mut t = tokenizer();
        let token = "user-iBlhewnh@example.com".to_string();
        t.register_vault(token.clone(), "user-oQtPDvWY@example.com".to_string())
            .unwrap();
        let outer = format!("!{token}?");
        t.set_user_map(vec![(outer.clone(), "user-token".into())])
            .unwrap();

        let result = t.tokenize(&outer, ScrubLevel::Balanced);

        assert_eq!(result.unwrap_err(), TokenizeError::ProtectedSecretOverlap);
    }

    /// 2026-10-26 Task 1(边界闸):令牌紧邻 E4 字符时,它只是较长 E4 串的
    /// 一段(可能是更长 secret 的一小段)→ 不得豁免,自动规则必须重新评估。
    /// 2026-10-26 Task 4:夹具改用 phone-cn 令牌 —— email 令牌
    /// (`user-<8alnum>@example.com`)本身是公开夹具形态,紧邻 E4 字符时由
    /// 夹具豁免自免疫(见下一条锁定测试),不再经过本边界闸。
    #[test]
    fn token_adjacent_to_e4_char_is_not_shielded() {
        let mut t = tokenizer();
        let real = "13965326948";
        let (token, _) = t.tokenize(real, ScrubLevel::Balanced).unwrap();
        assert_ne!(token, real, "前提:手机号已令牌化");
        // 右侧紧邻 '-'(- 属 E4 alphabet)→ 令牌不是独立占位符。
        let text = format!("{token}-tail");
        let (out, hits) = t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        assert_ne!(out, text, "较长 E4 串中的令牌片段不得豁免: {out}");
        assert!(!out.contains(&token), "不得把令牌片段留在输出里: {out}");
        assert!(
            hits.iter().any(|h| h.category == "phone-cn"),
            "必须重新走自动规则: {hits:?}"
        );
    }

    /// 2026-10-26 Task 4(夹具自免疫):email 令牌形态
    /// (`user-<8alnum>@example.com`)是 RFC 公开文档域名 —— 紧邻 E4 字符时
    /// 边界闸不保护它,但 email 规则候选逐字等于夹具形态,按 §9.3 豁免:
    /// 原样保留、不记命中。这既保证令牌幂等,也不会误伤真实邮箱(真实
    /// 邮箱域名不是夹具常量,候选不含于豁免集合)。
    #[test]
    fn email_token_adjacent_to_e4_char_is_fixture_immune() {
        let mut t = tokenizer();
        let real = "user-ry2UWKaX@realmail.net";
        let (token, _) = t.tokenize(real, ScrubLevel::Balanced).unwrap();
        assert_ne!(token, real, "前提:真实邮箱已令牌化");
        let text = format!("{token}-tail");
        let (out, hits) = t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        assert_eq!(out, text, "email 令牌夹具自免疫: {out}");
        assert!(hits.is_empty(), "夹具豁免不记命中: {hits:?}");
    }

    /// 2026-10-26 Task 1(冲突 fail-closed):运行期 `register_vault` 发现
    /// 同一 token 指向不同 truth → 整次令牌化以 `Err(Conflict)` 失败,
    /// **旧映射保留**(静默覆盖会让响应还原成错误的真值)。
    #[test]
    fn register_vault_conflict_fails_closed_and_keeps_old_mapping() {
        let truth = "user-mUbWxq49@realmail.net";
        let (auto_token, _) = tokenizer().tokenize(truth, ScrubLevel::Balanced).unwrap();
        // 用户目标 token 与自动令牌同形(boot 载入的手改 token-map.json
        // 未经写入期校验即可造成这种状态)。
        let mut t = Tokenizer::new([7u8; 32], vec![("alpha".into(), auto_token.clone())]);
        let (out, _) = t.tokenize("alpha", ScrubLevel::Balanced).unwrap();
        assert_eq!(out, auto_token);
        // 旧映射已登记:auto_token → alpha
        let err = t.tokenize(truth, ScrubLevel::Balanced).unwrap_err();
        assert_eq!(err, TokenizeError::Conflict);
        assert!(
            t.vault_entries()
                .iter()
                .any(|(tok, tr)| tok == &auto_token && tr == "alpha"),
            "旧映射不得被覆盖"
        );
    }

    // ─── 2026-10-26 fix round 1(独立审查 Important)────────────────────────

    /// Important-1 场景 1:受保护的**用户令牌**在 vault 里没有映射时,
    /// 响应回显它仍必须能还原成真值(还原快照合并用户表反向映射)。
    #[test]
    fn protected_user_token_is_restorable_without_vault_entry() {
        let user_token = "user-jg5ZCxNg@example.com";
        let mut t = Tokenizer::new([7u8; 32], vec![("张伟".into(), user_token.into())]);
        // 用户目标 token 被保护(原样保留),但 vault 里没有它的映射
        // (真值从未被令牌化)。
        let text = format!("mail {user_token} end");
        let (out, hits) = t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        assert_eq!(out, text, "用户令牌必须被保护: {out}");
        assert!(hits.is_empty(), "{hits:?}");
        assert!(
            !t.vault_entries().iter().any(|(tok, _)| tok == user_token),
            "前提:vault 里确实没有该映射"
        );
        // 还原快照必须含反向映射 → 响应回显可恢复。
        let entries = t.restore_entries().unwrap();
        assert!(
            entries
                .iter()
                .any(|(tok, truth)| tok == user_token && truth == "张伟"),
            "还原快照必须合并用户表反向映射: {entries:?}"
        );
        let mut r = crate::gateway::restore::TokenRestorer::new(entries);
        let mut restored = r.feed(out.as_bytes());
        restored.extend(r.finish());
        assert_eq!(
            String::from_utf8(restored).unwrap(),
            "mail 张伟 end",
            "响应回显必须还原成真值"
        );
    }

    /// Important-1 场景 2:填满/淘汰 4096 条后,用户令牌仍可恢复
    /// (用户表条目不占用自动 vault 的 FIFO 淘汰池)。
    #[test]
    fn protected_user_token_stays_restorable_after_vault_eviction() {
        let user_token = "user-6TqVXcJm@example.com";
        let mut t = Tokenizer::new([7u8; 32], vec![("张伟".into(), user_token.into())]);
        // 用户令牌先进 vault(真值被令牌化过),随后会被 FIFO 淘汰。
        t.register_vault(user_token.to_string(), "张伟".to_string())
            .unwrap();
        // 填满 vault 并触发 FIFO 淘汰(4096 上限)。
        for i in 0..4200u32 {
            t.register_vault(format!("tok-{i:08}"), format!("truth-{i:08}"))
                .unwrap();
        }
        assert_eq!(t.vault_len(), 4096);
        assert!(
            !t.vault_entries().iter().any(|(tok, _)| tok == user_token),
            "前提:用户令牌已被 FIFO 淘汰"
        );
        // 还原快照仍须含该映射(用户表条目不占自动淘汰池)。
        let entries = t.restore_entries().unwrap();
        assert!(
            entries
                .iter()
                .any(|(tok, truth)| tok == user_token && truth == "张伟"),
            "用户令牌不得因 vault 淘汰而失去反向映射"
        );
        let mut r = crate::gateway::restore::TokenRestorer::new(entries);
        let mut restored = r.feed(user_token.as_bytes());
        restored.extend(r.finish());
        assert_eq!(String::from_utf8(restored).unwrap(), "张伟");
    }

    /// Important-1 的冲突闸:还原快照合并用户表时,同 token 不同 truth 必须
    /// fail-closed(用户表**绝不**覆盖 vault 的既有映射)。
    #[test]
    fn restore_snapshot_conflict_fails_closed_without_overriding_vault() {
        let mut t = tokenizer();
        // vault 先登记 tok → alpha(自动登记路径)
        t.register_vault("shared".to_string(), "alpha".to_string())
            .unwrap();
        // 用户表把同一 token 指向另一个真值(boot 手改 token-map.json 形态)
        let t2 = Tokenizer::new([7u8; 32], vec![("beta".into(), "shared".into())]);
        let mut t2 = t2;
        t2.register_vault("shared".to_string(), "alpha".to_string())
            .unwrap();
        let err = t2.restore_entries().unwrap_err();
        assert_eq!(err, TokenizeError::Conflict);
        // vault 的旧映射保留(未被用户表覆盖)
        assert!(t2
            .vault_entries()
            .iter()
            .any(|(tok, truth)| tok == "shared" && truth == "alpha"));
        assert!(!t2.restore_entries().is_ok_and(|e| e
            .iter()
            .any(|(tok, truth)| tok == "shared" && truth == "beta")));
    }

    /// Important-2:既有占位符作用域按**映射代际**缓存 —— 映射不变时复用
    /// (不重建自动机),映射变化后必须重建(绝不用陈旧作用域)。
    #[test]
    fn placeholder_scope_is_reused_until_mapping_changes() {
        let mut t = tokenizer();
        let s1 = t.placeholder_scope();
        let builds = t.scope_build_count();
        assert_eq!(builds, 1, "首次构建一次");
        // 重复请求:映射未变 → 复用同一份作用域(不重建)
        let s2 = t.placeholder_scope();
        assert_eq!(t.scope_build_count(), builds, "重复请求不得重建作用域");
        assert!(t.scope_cache_hit_count() >= 1);
        assert!(Arc::ptr_eq(&s1, &s2), "必须复用同一份作用域");
        // 映射变化(新登记)→ 必须重建
        t.tokenize("user-4cwvHrmW@realmail.net", ScrubLevel::Balanced)
            .unwrap();
        let s3 = t.placeholder_scope();
        assert!(t.scope_build_count() > builds, "映射更新后必须重建作用域");
        assert!(!Arc::ptr_eq(&s1, &s3));
        // 重建后的作用域覆盖新登记的令牌(既有占位符被保护)。
        let (token, _) = t
            .tokenize("user-4cwvHrmW@realmail.net", ScrubLevel::Balanced)
            .unwrap();
        let (out, hits) = t.tokenize(&token, ScrubLevel::Balanced).unwrap();
        assert_eq!(out, token, "新登记的令牌必须被保护: {out}");
        assert!(hits.is_empty(), "{hits:?}");
    }

    /// Minor B:用户 token 的**原始值**与**归一值**口径必须一致 ——
    /// 冲突校验、候选匹配、还原快照三处都用归一后的形态;空 / 空白 token
    /// 既不匹配也不参与冲突判定。
    #[test]
    fn blank_user_token_is_normalized_and_never_matches() {
        let mut t = tokenizer();
        // 空白 token → 归一为空串:不参与候选匹配、不参与冲突判定。
        t.set_user_map(vec![("张伟".into(), "   ".into())]).unwrap();
        // 空 token 与 vault 里的同名字段不冲突(不参与判定)。
        assert!(t.validate_user_map(&[("张伟".into(), "  ".into())]).is_ok());
        // 带空白前缀的 token 与 vault 中的归一形态冲突 → 必须报冲突
        // (校验用原值会漏掉这条)。
        t.register_vault("tok-1".to_string(), "alpha".to_string())
            .unwrap();
        let err = t
            .validate_user_map(&[("beta".into(), " tok-1 ".into())])
            .unwrap_err();
        assert_eq!(err, TokenizeError::Conflict);
        // 入库后存的是归一值(下游一律读归一值)。
        t.set_user_map(vec![("beta".into(), " tok-2 ".into())])
            .unwrap();
        assert!(t
            .restore_entries()
            .unwrap()
            .iter()
            .any(|(tok, truth)| tok == "tok-2" && truth == "beta"));
        // 空白 token 不进候选(空模式会匹配全文每个位置)。
        let (out, hits) = t
            .tokenize("张伟 sk-yEKuO27EB5XXuCbI", ScrubLevel::Balanced)
            .unwrap();
        assert!(
            hits.iter().any(|h| h.category == "deepseek-key"),
            "空白用户 token 不得扩大匹配面: {hits:?}"
        );
        assert!(!out.contains("sk-yEKuO27EB5XXuCbI"), "{out}");
    }

    /// Minor C:用户真值 span 与既有占位符重叠时,用户显式映射优先;但输出
    /// 里的令牌下一轮不得被二次令牌化(幂等不变量)。
    #[test]
    fn user_truth_span_over_placeholder_keeps_idempotency() {
        let user_token = "user-KfLQXc2p@example.com";
        let mut t = Tokenizer::new([7u8; 32], vec![("example.com".into(), user_token.into())]);
        // 先制造一个既有占位符(vault 里的自动令牌)
        let (placeholder, _) = t
            .tokenize("user-4cwvHrmW@realmail.net", ScrubLevel::Balanced)
            .unwrap();
        // 文本里既有占位符,又出现用户真值("example.com" 恰好是占位符的一部分)
        let text = format!("mail {placeholder} and example.com end");
        let (out, _hits) = t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        // 用户显式映射优先:用户真值被替换成用户令牌。
        assert!(out.contains(user_token), "用户显式映射必须优先: {out}");
        // 幂等不变量:下一轮输出不得再被改写。
        let (out2, hits2) = t.tokenize(&out, ScrubLevel::Balanced).unwrap();
        assert_eq!(out2, out, "输出必须幂等: {out2}");
        assert!(hits2.is_empty(), "下一轮不得再产生命中: {hits2:?}");
    }

    /// Minor D:受保护 span 的重叠判定走二分 —— 密集场景下探测次数必须是
    /// O(命中数 × log span 数),不是 O(命中数 × span 数)。
    #[test]
    fn dense_placeholders_and_hits_stay_bounded() {
        let mut t = tokenizer();
        // 2000 个既有占位符(邮箱形态 —— 自动规则本会命中它们,故每次命中
        // 都要过一次受保护 span 的重叠判定)+ 2000 个新 secret 命中。
        // 直接登记 vault 是夹具(逐条 tokenize 会把作用域重建放大成 O(n²))。
        for i in 0..2000u32 {
            t.register_vault(
                format!("user-{:08x}@example.com", i),
                format!("truth-{i:08}"),
            )
            .unwrap();
        }
        let mut text = String::new();
        for i in 0..2000u32 {
            text.push_str(&format!("user-{:08x}@example.com ", i));
        }
        for i in 0..2000u32 {
            text.push_str(&format!("sk-{:016x} ", i));
        }
        let probes_before = t.overlap_probe_count();
        let (_out, hits) = t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        let probes = t.overlap_probe_count() - probes_before;
        let hits = hits.len();
        assert!(hits >= 2000, "命中数应至少 2000: {hits}");
        // 二分探测次数上界:每次判定 O(log span 数) ≈ 11 步 × 命中数。
        let upper = (hits as u64) * 32 + 1024;
        assert!(
            probes <= upper,
            "探测次数 {probes} 超过上界 {upper}(命中数 {hits})—— 疑似退化成线性扫描"
        );
    }

    /// Important-2 性能回归:4096 条 vault + 多 MB 输入 —— 作用域构建次数
    /// 有界(不随请求数线性增长),命中与受保护 span 数有界。
    ///
    /// 断言只用**语义硬顶**(构建次数 / 命中数 / span 数),不写墙钟阈值
    /// (AGENTS.md 时序测试禁令);实测耗时见 task-1-report.md。
    #[test]
    fn full_vault_and_multi_mb_input_stay_bounded() {
        let mut t = tokenizer();
        // 填满 vault(4096 条)—— 直接登记是夹具,不触发作用域重建。
        for i in 0..4096u32 {
            t.register_vault(format!("tok-{i:08}"), format!("truth-{i:08}"))
                .unwrap();
        }
        // 多 MB 输入:2 MiB 散文 + 若干既有占位符。
        let mut text = String::with_capacity(2 * 1024 * 1024 + 4096);
        while text.len() < 2 * 1024 * 1024 {
            text.push_str("ordinary prose without any secret pattern 0123456789 ");
        }
        text.push(' ');
        for i in 0..16u32 {
            text.push_str(&format!("tok-{i:08} "));
        }
        let builds_before = t.scope_build_count();
        let (out, hits) = t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        let builds = t.scope_build_count() - builds_before;
        assert_eq!(builds, 1, "一次令牌化最多构建一次作用域");
        // 16 个既有占位符被保护(原样保留),散文不变。
        assert!(out.contains("tok-00000000 "));
        assert!(out.contains("tok-00000015 "));
        assert_eq!(hits.len(), 0, "既有占位符被保护,不得再记命中:{hits:?}");
        // 第二次同样的输入:映射未变 → 作用域复用(不重建)。
        let builds_before = t.scope_build_count();
        t.tokenize(&text, ScrubLevel::Balanced).unwrap();
        assert_eq!(
            t.scope_build_count() - builds_before,
            0,
            "映射未变时不得重建作用域"
        );
    }
}
