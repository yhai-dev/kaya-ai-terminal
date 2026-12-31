//! 显式在线模型发现：短锁读同一 provider / 认证、无锁 HTTP、短锁复核后只返回候选。
//! 不改模型库、备份、绑定或路由；候选需由用户明确加入草稿并保存。

use crate::model_library::{self, KeyStore, ModelProvider, ModelProviderEditorSnapshot};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

const MAX_MODELS_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_DISCOVERED_MODELS: usize = 500;
/// 生产单次抓取上限(spec §5:10 秒)。
const MODEL_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// static-only provider(2026-10-27,OpenAI ChatGPT 订阅):该上游没有可依赖的
/// `/models` 目录契约 —— **绝不猜路径**,在线发现与连通性自检一律零网络拒绝,
/// 模型清单来自编译期静态目录。**单一来源**:模型发现预检、连通性自检、
/// 前端 reason 映射(`staticCatalogOnly`)共读同一串。
pub(crate) const STATIC_CATALOG_ONLY_SENTINEL: &str = "model_fetch_static_catalog_only";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredModel {
    pub id: String,
}

fn credential_digest(provider: &ModelProvider, key: Option<&str>) -> Option<[u8; 32]> {
    key.map(|key| {
        if model_library::provider_auth_kind(provider) == "oauth" {
            key.trim()
        } else {
            key
        }
    })
    .filter(|key| !key.is_empty())
    .map(|key| Sha256::digest(key.as_bytes()).into())
}

fn valid_protocol(protocol: &str) -> bool {
    matches!(protocol, "chat" | "openai" | "anthropic")
}

/// 按实际探测协议拼模型清单 URL;不接受凭据、query 或 fragment 输入。
pub(crate) fn models_url(base_url: &str, protocol: &str) -> Result<url::Url, String> {
    if !valid_protocol(protocol) {
        return Err("model_fetch_unsupported_protocol".to_string());
    }
    let base_url = base_url.trim();
    // 空 userinfo(`https://@host`)会被 Url 归一化抹掉,必须在解析前检查。
    let authority_has_userinfo = base_url.split_once("://").is_some_and(|(_, rest)| {
        rest.split(['/', '?', '#'])
            .next()
            .is_some_and(|authority| authority.contains('@'))
    });
    let mut url = url::Url::parse(&kaya_core::llm::openai_compatible::normalize_base_url(
        base_url,
    ))
    .map_err(|_| "model_fetch_invalid_base_url".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
        || authority_has_userinfo
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("model_fetch_invalid_base_url".to_string());
    }

    let base_path = url.path().trim_end_matches('/');
    let path = match protocol {
        "anthropic" if base_path.ends_with("/v1") => format!("{base_path}/models"),
        "anthropic" => format!("{base_path}/v1/models"),
        _ => format!("{base_path}/models"),
    };
    url.set_path(&path);
    Ok(url)
}

#[derive(Deserialize)]
struct ModelsResponse {
    data: Vec<ModelsResponseItem>,
    #[serde(default)]
    has_more: bool,
}

#[derive(Deserialize)]
struct ModelsResponseItem {
    id: String,
}

/// 常见 API key / token 的**前缀形态**(窄集合,2026-10-22 补;
/// 2026-10-22 review R4-2 补齐到与旧 Strict scrub 的厂商族对齐)。
///
/// 为什么不复用高熵启发式:`claude-sonnet-4-20250514` 这类「≥20 字符 +
/// 连字符 + 数字」的正常模型 id 会被误伤(那正是 2026-10-22 去掉 Strict
/// scrub 的原因)。这里只拦**前缀命中**的确定形态 —— 误伤面接近零。
///
/// 只拦前缀的理由:真实 key 的**前缀**是厂商规定的固定串(OpenAI 的
/// `sk-`、GitHub 的 `ghp_`、AWS 的 `AKIA`…),而模型 id 不会以这些串开头。
///
/// **覆盖面纪律**(review R4-2 / 2026-10-22 review B1):本表是「去掉
/// Strict scrub」后补偿隐私面的那道闸 —— 它必须是旧 scrub 覆盖的**厂商
/// 凭据族**的超集或等价,否则相对 master 出现隐私面回退(旧 scrub 高熵
/// 兜底拦得住的形态,这里拦不住 → 凭据原样落进
/// `~/.kaya/model-library.json`,再经 `agent_model_sync` 投影进 kimi /
/// codex / opencode 的 agent 配置文件)。前缀覆盖不了的形态(裸 `Bearer`
/// 头 / Slack webhook URL / Telegram bot token)由 `looks_like_secret_id`
/// 里的定向规则补齐;代表性样例由单测 `parse_rejects_vendor_secret_shaped_model_ids`
/// 逐厂商锁死,新增 scrub 厂商族时必须同步补这里。
const SECRET_LIKE_ID_PREFIXES: &[&str] = &[
    // OpenAI / Anthropic / 各类兼容网关的 key(`sk-` 覆盖 sk-proj- /
    // sk-or-v1- / sk-ant- 等变体)。
    "sk-",
    // Stripe(secret / restricted key)—— 与 OpenAI 的 `sk-` 分隔符不同。
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    // GitHub PAT / OAuth / server token。
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    // GitLab PAT(各类作用域)。
    "glpat-",
    "glptt-",
    "glrt-",
    "glsoat-",
    "glcbt-",
    "gldt-",
    "glft-",
    // Slack bot / user / app / **workspace** token + 签名密钥。
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "xapp-",
    "xoxe.",
    "whsec_",
    // Supabase / Linear / Notion。
    "sbp_",
    "lin_api_",
    "ntn_",
    "secret_",
    // PyPI 上传令牌 / Square。
    "pypi-",
    "sq0atp-",
    "sq0csp-",
    // AWS access key id(长期 / 临时)/ 阿里云 access key id(后者典型
    // 20-24 字符,短于不透明 token 闸的 32 阈值 —— 2026-10-22 review B1)。
    "AKIA",
    "ASIA",
    "LTAI",
    // Google API key / OAuth token。
    "AIza",
    "ya29.",
    // JWT(base64 头 `{"` → `eyJ`)。
    "eyJ",
    // HuggingFace / npm / Shopify / DigitalOcean / SendGrid。
    "hf_",
    "npm_",
    "shpat_",
    "dop_v1_",
    "SG.",
    // Tavily(2026-10-22 review B1:`tvly-` 含连字符,不透明 token 闸的
    // 字符类不含 `-`,旧 scrub 的 TVLY_KEY_RE 拦得住,这里必须补齐)。
    "tvly-",
    // Docker PAT / age 私钥(2026-10-22 review B1:同为旧 scrub 厂商族)。
    "dckr_pat_",
    "AGE-SECRET-KEY-1",
    // PEM 私钥块。
    "-----BEGIN",
];

/// 大小写不敏感的前缀(2026-10-22 review B1)。`AccountKey=`(Azure
/// 存储账户密钥)在旧 scrub 里是 `(?i)` 正则,大小写变体都要拦;其余
/// 厂商前缀的固定大小写本身就是形态的一部分,留在上面的大小写敏感表。
const SECRET_LIKE_ID_PREFIXES_CASELESS: &[&str] = &["accountkey="];

/// 不透明长 token 的最小长度(2026-10-22 review R4-2)。
///
/// 低于此长度的「字母数字长串」在真实模型 id 里并不罕见
/// (`gpt-4o-mini` / `ernie-4.0-8k`…),高于此长度且**不含任何分隔符**
/// 的字母数字串在真实模型 id 里几乎不存在 —— 那是凭据的形态。
const OPAQUE_TOKEN_MIN_LEN: usize = 32;

/// id 是否命中 secret 形态(前缀判定 + 定向精确形态 + 不透明 token 形态;
/// **不用高熵启发式** —— 高熵会误伤带日期戳的正常模型 id)。
fn looks_like_secret_id(id: &str) -> bool {
    // 复用同源隐私规则,只豁免会误伤日期/版本的高熵兜底。上下文锚定
    // 的 key=value、URL 凭据与 query token 不能因去掉整包 scrub
    // 而穿透到模型库/agent 配置。这里只拒绝,绝不把脱敏占位符当 id。
    // 不启用 PII,且通用 URL 凭据匹配须有 scheme:有效模型 id 可带区域
    // 后缀 `nova-v1:0@us`,会被无 scheme 的宽泛 user:pass@ 启发式误判。
    // 对外展示/发送仍由各自完整输出 scrub 保护。
    let scrubbed =
        kaya_core::llm::scrub::scrub_text(id, kaya_core::llm::scrub::ScrubLevel::Balanced);
    if scrubbed
        .redactions
        .iter()
        .any(|r| match r.category.as_str() {
            "entropy-string" => false,
            "url-credentials" => id.contains("://"),
            _ => true,
        })
    {
        return true;
    }
    if SECRET_LIKE_ID_PREFIXES
        .iter()
        .any(|prefix| id.starts_with(prefix))
    {
        return true;
    }
    if SECRET_LIKE_ID_PREFIXES_CASELESS
        .iter()
        .any(|prefix| starts_with_caseless(id, prefix))
    {
        return true;
    }
    if looks_like_twilio_secret(id)
        || looks_like_slack_webhook_id(id)
        || looks_like_bearer_id(id)
        || looks_like_telegram_bot_id(id)
    {
        return true;
    }
    looks_like_opaque_token(id)
}

/// 大小写不敏感前缀比较(字节级,不分配;ASCII 前缀与 ASCII-不敏感
/// 输入之外的行为由 `eq_ignore_ascii_case` 决定 —— 非 ASCII 字节原样
/// 比较,不会误命中)。
fn starts_with_caseless(id: &str, prefix: &str) -> bool {
    strip_prefix_caseless(id, prefix).is_some()
}

/// 同 [`starts_with_caseless`],返回去掉前缀后的剩余部分。
fn strip_prefix_caseless<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// Twilio secret key = `SK` + 32 位十六进制(2026-10-22 review R4-2)。
///
/// 不放进前缀表:`SK` 只有两个字符,单前缀会误伤任何以 `SK` 开头的
/// 正常 id —— 用「前缀 + 定长十六进制」的精确形态,误伤面为零。
fn looks_like_twilio_secret(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("SK") else {
        return false;
    };
    rest.len() == 32 && rest.chars().all(|c| c.is_ascii_hexdigit())
}

/// 裸 `Bearer <token>` 形态(2026-10-22 review B1)。
///
/// 旧 Strict scrub 的 `BEARER_TOKEN_RE` 对 `Bearer` + ≥8 字符 token 一律
/// 脱敏;这类 id 不以厂商前缀开头(`Bearer sk-…` 的 `sk-` 不在开头),
/// 前缀表与不透明闸(字符类不含空格)都拦不住。判定与旧正则同口径:
/// 大小写不敏感的 `Bearer` + 至少一个空白 + ≥8 个 header-safe 字符
/// (`[A-Za-z0-9_./+=?-]`);可带可选 `Authorization:` 头名前缀(与旧正则
/// 同口径)。要求 `Bearer` 后必须是空白,避免误伤 `Bearers-of-model`
/// 这类以该词开头的正常 id。
fn looks_like_bearer_id(id: &str) -> bool {
    let mut trimmed = id.trim_start();
    if let Some(rest) = strip_prefix_caseless(trimmed, "authorization:") {
        trimmed = rest.trim_start();
    }
    let Some(head) = trimmed.get(..6) else {
        return false;
    };
    if !head.eq_ignore_ascii_case("Bearer") {
        return false;
    }
    let after = &trimmed[6..];
    if !after.starts_with(char::is_whitespace) {
        return false;
    }
    let token = after.trim_start();
    token.len() >= 8
        && token.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '+' | '=' | '?' | '-')
        })
}

/// Slack incoming webhook URL(2026-10-22 review B1)。
///
/// 旧 scrub 的 `SLACK_WEBHOOK_URL_RE` 形态:`hooks.slack.com/services`
/// (或 `workflows`)+ `/` + 43-46 位 base64 形态路径。webhook URL 含
/// `/` / `.` / `:` —— 前缀表与不透明闸都拦不住。这里放宽尾段长度到
/// ≥43(base64 路径段可能比旧正则上限长,整串仍是活凭据),字符类与
/// 旧正则一致(`[A-Za-z0-9+/]`)。
fn looks_like_slack_webhook_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    for marker in ["hooks.slack.com/services/", "hooks.slack.com/workflows/"] {
        let Some(pos) = lower.find(marker) else {
            continue;
        };
        let rest = &id[pos + marker.len()..];
        if rest.len() >= 43
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/'))
        {
            return true;
        }
    }
    false
}

/// Telegram bot token 形态(2026-10-22 review B1):8-10 位数字 + `:` +
/// 35+ 位 `[A-Za-z0-9_-]`。含 `:` 与 `-`,前缀表与不透明闸都拦不住;
/// 真实模型 id 不会是这个形状。
fn looks_like_telegram_bot_id(id: &str) -> bool {
    let Some((digits, rest)) = id.split_once(':') else {
        return false;
    };
    (8..=10).contains(&digits.len())
        && digits.chars().all(|c| c.is_ascii_digit())
        && rest.len() >= 35
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// 不透明 token 形态(2026-10-22 review R4-2):**没有固定前缀**的凭据
/// (随机 base64 / hex 串)—— 前缀表拦不住,旧 Strict scrub 的高熵兜底
/// 拦得住,去掉 scrub 后必须补一道等价但更保守的闸。
///
/// 判定口径(与高熵的关键差别):
/// - 长度 ≥ [`OPAQUE_TOKEN_MIN_LEN`];
/// - 字符集只含 base64 / hex 字符(大小写字母、数字、base64 的 `+` 与
///   填充 `=`)—— **不含模型 id 常用的分隔符**(`- _ : . /`);
/// - 至少含一个数字(base64 / hex 串几乎必有数字;纯字母长串更可能是
///   模型 id)。
///
/// 为什么「不含分隔符」是关键闸:真实模型 id 几乎必带分隔符
/// (`claude-sonnet-4-20250514` / `gpt-4o-mini-2024-07-18` /
/// `qwen3-coder-480b-a35b-instruct` / `meta-llama/Llama-3.3-70B`)——
/// 天然不命中。
fn looks_like_opaque_token(id: &str) -> bool {
    id.len() >= OPAQUE_TOKEN_MIN_LEN
        && id.chars().any(|c| c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '='))
}

/// 解析结果(2026-10-22 review S1-6)。
///
/// `skipped_secret_ids` = 因 key 形态被跳过的条目数 —— **不回显 id 原文**
/// (它就是我们要拦的东西),只留计数供告警。
#[derive(Debug)]
pub(crate) struct ParsedModels {
    pub models: Vec<DiscoveredModel>,
    pub skipped_secret_ids: usize,
}

impl std::ops::Deref for ParsedModels {
    type Target = [DiscoveredModel];

    /// 解析结果当模型清单用(取 id / 计数 / 迭代)—— 省得每个调用点都写
    /// `.models`。
    fn deref(&self) -> &Self::Target {
        &self.models
    }
}

/// 成功体只做 2 MiB 硬上限,再接受唯一的 `{data:[...]}` 形状。
///
/// 2026-10-22 起**不再在解析前过 Strict scrub**:scrub 的高熵兜底会把
/// `claude-sonnet-4-20250514` 这类「≥20 字符 + 连字符 + 数字」的正常模型 id
/// 涂改成 `[REDACTED:entropy-string]` 并原样落库。解析层只抽取 `data[].id`
/// 字符串(随后过 trim + 非空 / ≤200 字符 / 无控制符校验),body 其余内容
/// 不进库、不进日志、不进 LLM 上下文,隐私边界由「只取 id」维持,不靠 scrub。
///
/// 2026-10-22 补:去 scrub 之后 id 只靠形状校验,「key 形态」的 id 会原样
/// 落库 —— 故加一道 secret 形态拒绝(`looks_like_secret_id`):**厂商前缀
/// 集合**(`SECRET_LIKE_ID_PREFIXES` / `_CASELESS`,与旧 Strict scrub 的
/// 厂商凭据族对齐)+ **定向精确形态**(Twilio / Slack webhook URL / 裸
/// `Bearer` / Telegram bot token)+ **不透明长 token 形态**(无固定前缀的
/// 随机串;替代旧 scrub 的高熵兜底,口径更保守 —— 真实模型 id 必含
/// 分隔符)。拒绝时**不回显 id 原文**(它就是我们要拦的东西)。
///
/// 2026-10-22 review S1-6:key 形态 id **不再整单失败**,而是「跳过该条 +
/// 计数 + 告警」—— 与同函数里「重复 id」的处置口径一致(一条畸形不能把
/// 同一响应里的其余正常模型全灭:整单失败会触发目录快照回填,把在线发现
/// 的其他模型一并删掉)。隐私侧仍 fail-closed —— 该 id 不落库、不进日志、
/// 不进 LLM 上下文;响应里**一个可用模型都没有**时仍按失败处理,但用独立
/// 哨兵 `model_fetch_secret_like_ids_only`(与「id 非法」区分开)。
pub(crate) fn parse_models_body(body: &str) -> Result<ParsedModels, String> {
    if body.len() > MAX_MODELS_BODY_BYTES {
        return Err("model_fetch_response_too_large".to_string());
    }
    let response: ModelsResponse =
        serde_json::from_str(body).map_err(|_| "model_fetch_invalid_response".to_string())?;
    if response.has_more {
        return Err("model_fetch_paginated".to_string());
    }
    if response.data.len() > MAX_DISCOVERED_MODELS {
        return Err("model_fetch_too_many_models".to_string());
    }
    if response.data.is_empty() {
        return Err("model_fetch_empty".to_string());
    }

    let mut seen = HashSet::new();
    let mut models = Vec::with_capacity(response.data.len());
    let mut skipped_secret_ids = 0usize;
    for item in response.data {
        // id 先 trim 再校验 / 去重 / 存储(2026-10-17 Phase 2 终审 Minor 5):
        // 环绕空白的 id 若原样保留,`"x"` 与 `" x"` 能过本地去重、却在提交层
        // normalize 时撞 `model_provider_duplicate_model` —— 那是非 fetch
        // sentinel,会以命令 Err 形式漏给前端。
        let id = item.id.trim().to_string();
        if id.is_empty() || id.chars().count() > 200 || id.chars().any(char::is_control) {
            return Err("model_fetch_invalid_model_id".to_string());
        }
        // key 形态的 id 一律拒(不回显原文):落库即扩散,后续会进 agent
        // 配置、审计与模型选择器。处置 = **跳过该条 + 计数**(不整单失败,
        // 见函数头注释),隐私边界不变。
        // 判定放在去重**之后**(台账 2026-10-22 #127):同一个 key 形态 id
        // 重复出现时,先过 `seen` 才不会被重复计数(每条最多计一次)。
        if !seen.insert(id.clone()) {
            // 重复 id 不是致命错误(review Minor):整单失败会触发目录快照
            // 回填,把在线发现的其他模型一并删掉。保留首条、跳过重复。
            continue;
        }
        if looks_like_secret_id(&id) {
            skipped_secret_ids += 1;
            continue;
        }
        models.push(DiscoveredModel { id });
    }
    // 整份响应里一个可用模型都没有(全是 key 形态)→ 按失败处理:不拿空
    // 清单去覆盖库里的模型行(那会把在线发现的模型全删掉)。用**独立**哨兵
    // (2026-10-22 #127):「全都是凭据形态」是用户可行动的信号(检查端点 /
    // 代理是否回错了东西),不能与「id 真的非法」混成同一个码。
    if models.is_empty() && skipped_secret_ids > 0 {
        return Err("model_fetch_secret_like_ids_only".to_string());
    }
    Ok(ParsedModels {
        models,
        skipped_secret_ids,
    })
}

#[cfg(test)]
thread_local! {
    static CATALOG_PROVIDER_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// 真正**扫了目录**的次数(记忆未命中时才扫)—— 与上面的「调用次数」
    /// 分开:调用次数锁「每个 provider 只反查一次」,扫描次数锁「记忆化
    /// 真的生效」(2026-10-22 review R4-6)。
    static CATALOG_PROVIDER_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 目录反查调用次数(仅测试构建;见 `CATALOG_PROVIDER_LOOKUPS`)。
#[cfg(test)]
pub(crate) fn catalog_provider_lookup_count() -> usize {
    CATALOG_PROVIDER_LOOKUPS.with(|c| c.get())
}

/// 归零目录反查计数(仅测试构建)。
#[cfg(test)]
pub(crate) fn reset_catalog_provider_lookup_count() {
    CATALOG_PROVIDER_LOOKUPS.with(|c| c.set(0));
}

/// 目录扫描次数(仅测试构建;记忆未命中才 +1)。
#[cfg(test)]
pub(crate) fn catalog_provider_scan_count() -> usize {
    CATALOG_PROVIDER_SCANS.with(|c| c.get())
}

/// 归零目录扫描计数(仅测试构建)。
#[cfg(test)]
pub(crate) fn reset_catalog_provider_scan_count() {
    CATALOG_PROVIDER_SCANS.with(|c| c.set(0));
}

/// 目录反查的记忆化(2026-10-22 review R4-6)。
///
/// 目录是**编译期静态**的(内嵌蒸馏快照 + overlay 合并视图,OnceLock),
/// 反查结果不会随时间变化 —— 同一个 provider 的判定可以永久缓存。
///
/// 键 = provider id + preset_id + 三个端点的 base_url(trim 后):判定
/// **只**由这几项决定(用户改了端点 → 键变 → 重新反查,不会拿到过期
/// 结果);带 provider id 是为了让不同 provider 各自成条(要省的是
/// **同一个** provider 在四个调用点上的重复反查)。
///
/// 上限:条目数 = 库里 provider 数 + 用户改端点的次数,量级极小;仍设
/// 上限兜底(超限即清空重来),防长期使用下的无界增长。
const CATALOG_PROVIDER_MEMO_MAX: usize = 512;

static CATALOG_PROVIDER_MEMO: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, Option<&'static kaya_core::catalog::CatalogProvider>>>,
> = std::sync::OnceLock::new();

/// 记忆键(provider 身份 + 判定输入)。
fn catalog_provider_memo_key(provider: &ModelProvider) -> String {
    let endpoint = |value: Option<&str>| value.unwrap_or_default().trim().to_string();
    format!(
        "{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}",
        provider.id,
        provider.preset_id.as_deref().unwrap_or_default().trim(),
        endpoint(provider.chat.as_ref().map(|c| c.base_url.as_str())),
        endpoint(provider.openai.as_ref().map(|o| o.base_url.as_str())),
        endpoint(provider.anthropic.as_ref().map(|a| a.base_url.as_str())),
    )
}

/// 目录条目反查(2026-10-21 上下文窗口修复):preset_id 优先(用户从目录
/// 选中的那家 —— 目录条目带 overlay 的人工核实值),无 preset 则按端点
/// base_url 反查(「按端点人工核实」层 —— 同一模型在不同部署的窗口差
/// 很多,自定义端点也要能命中目录条目)。
///
/// 反查走 `catalog::match_by_base_url`(归一化后与目录条目的 api / 三
/// 协议端点精确比较,空串永不命中)—— 它此前是「预留无消费方」的函数,
/// 本处是它的第一个生产调用方。
///
/// **调用方纪律**(2026-10-22 review S1-2):这是 provider 级的重活 ——
/// 走 base_url 反查时要对整份目录逐条归一化(内含 `Url::parse`,单次
/// 约 200-400 次 URL 解析)。调用方**每个 provider 只反查一次**,把结果
/// 传下去给逐模型的消费点(思考能力推导 / 窗口回填 / 输出上限回填)。
///
/// **记忆化**(2026-10-22 review R4-6):目录是编译期静态的,同一个
/// provider 的判定不会变 —— 记忆命中即免掉整轮目录扫描(四个调用点
/// 各查一次 → 只扫一次)。记忆键覆盖全部判定输入,命中结果与直接
/// 调用逐字一致。
pub(crate) fn catalog_provider_for(
    provider: &ModelProvider,
) -> Option<&'static kaya_core::catalog::CatalogProvider> {
    #[cfg(test)]
    CATALOG_PROVIDER_LOOKUPS.with(|c| c.set(c.get() + 1));
    let key = catalog_provider_memo_key(provider);
    if let Some(cached) = catalog_provider_memo_get(&key) {
        return cached;
    }
    let found = catalog_provider_scan(provider);
    catalog_provider_memo_put(key, found);
    found
}

/// 记忆查(命中返回 Some(cached) —— 缓存的 None 也是有效结果)。
fn catalog_provider_memo_get(
    key: &str,
) -> Option<Option<&'static kaya_core::catalog::CatalogProvider>> {
    let memo = CATALOG_PROVIDER_MEMO.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let guard = match memo.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.get(key).copied()
}

/// 记忆写(超上限即清空重来 —— 条目量级极小,清空代价可忽略)。
fn catalog_provider_memo_put(
    key: String,
    value: Option<&'static kaya_core::catalog::CatalogProvider>,
) {
    let memo = CATALOG_PROVIDER_MEMO.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = match memo.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.len() >= CATALOG_PROVIDER_MEMO_MAX {
        guard.clear();
    }
    guard.insert(key, value);
}

/// 真正扫目录的路径(记忆未命中时走这里)。
fn catalog_provider_scan(
    provider: &ModelProvider,
) -> Option<&'static kaya_core::catalog::CatalogProvider> {
    #[cfg(test)]
    CATALOG_PROVIDER_SCANS.with(|c| c.set(c.get() + 1));
    if let Some(preset) = provider.preset_id.as_deref() {
        let preset = preset.trim();
        if !preset.is_empty() {
            if let Some(found) = kaya_core::catalog::find(preset) {
                return Some(found);
            }
        }
    }
    for base_url in [
        provider.chat.as_ref().map(|c| c.base_url.as_str()),
        provider.openai.as_ref().map(|o| o.base_url.as_str()),
        provider.anthropic.as_ref().map(|a| a.base_url.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        if base_url.trim().is_empty() {
            continue;
        }
        if let Some(found) = kaya_core::catalog::match_by_base_url(base_url) {
            return Some(found);
        }
    }
    None
}

/// 探测协议优先级:chat → openai → anthropic(取启用且 base_url trim 非空
/// 的首个切片;与 usage_probe 的端点优先级同口径 —— chat 优先保住 Chat
/// 投影的 provider 级 extras 归属)。停用切片视同缺席。
///
/// `pub(crate)`:2026-10-20 批次一 Task 7 的连通性自检
/// (`model_test_connection`)复用同一套端点选择口径,避免两处漂移。
pub(crate) fn select_probe_endpoint(provider: &ModelProvider) -> Option<(&'static str, &str)> {
    let chat = provider
        .chat
        .as_ref()
        .filter(|c| c.enabled)
        .map(|c| ("chat", c.base_url.as_str()));
    let openai = provider
        .openai
        .as_ref()
        .filter(|e| e.enabled)
        .map(|e| ("openai", e.base_url.as_str()));
    let anthropic = provider
        .anthropic
        .as_ref()
        .filter(|e| e.enabled)
        .map(|e| ("anthropic", e.base_url.as_str()));
    [chat, openai, anthropic]
        .into_iter()
        .flatten()
        .map(|(protocol, base_url)| (protocol, base_url.trim()))
        .find(|(_, base_url)| !base_url.is_empty())
}

/// 请求鉴权形态(key 只存内存,不序列化、不落盘、不进日志)。
enum FetchAuth {
    /// openai/chat 无 key(本地 Ollama 类端点):不带 Authorization。
    None,
    /// openai/chat api_key,以及所有协议的 OAuth:`Authorization: Bearer`。
    Bearer(String),
    /// api_key + anthropic:`x-api-key` + `anthropic-version`(必须有 key)。
    Anthropic(String),
}

/// OAuth 解析失败只交付界面可本地化的固定码。
fn fetch_error_for_oauth_sentinel(sentinel: &str) -> String {
    match sentinel {
        "oauth_not_logged_in" => "model_fetch_oauth_not_logged_in",
        "oauth_expired" => "model_fetch_oauth_expired",
        // 目前不可达:`resolve_bearer_with` 已把两个永久失效哨兵折叠成
        // `oauth_expired`。保留为理论兜底(将来若有旁路直接透传),测试
        // 仍锁死映射形状,但不要据此认为该路径被运行时覆盖。
        "oauth_refresh_invalid_grant" | "oauth_refresh_rejected" => {
            "model_fetch_oauth_reauth_required"
        }
        "oauth_refresh_failed" => "model_fetch_oauth_refresh_failed",
        "oauth_endpoint_not_allowlisted" => "model_fetch_oauth_endpoint_not_allowlisted",
        _ => "model_fetch_oauth_unavailable",
    }
    .to_string()
}

/// 目录专用供应商与 OAuth 解析结果无关。
fn oauth_failure_preflight_error(provider: &ModelProvider, sentinel: &str) -> String {
    if crate::model_library::provider_is_chatgpt_flavor(provider) {
        STATIC_CATALOG_ONLY_SENTINEL.to_string()
    } else {
        fetch_error_for_oauth_sentinel(sentinel)
    }
}

/// 一次抓取的 blocking 准备产物:revision 内存快照、目标 URL、鉴权形态与
/// 预检错误。预检失败(不支持 auth_kind / 无端点 / URL 非法 / anthropic 或
/// 远程 chat/openai 缺 key)零网络,`fetch_prepared_models_with_timeout` 恒返回该错误码。
struct PreparedModelFetch {
    credential_digest: Option<[u8; 32]>,
    probed_protocol: Option<&'static str>,
    url: Option<url::Url>,
    auth: FetchAuth,
    preflight_error: Option<String>,
}

/// 准备一次抓取(blocking 段,调用方已在 spawn_blocking 内完成库读与
/// keychain 读)。
///
/// api_key 路径的 revision 与 HTTP 都使用 `revision_key`。OAuth 路径优先
/// 给实际用于 HTTP 的 `bearer` 采集 SHA-256;若 bearer 解析预检失败,调用方
/// 经 `revision_key` 传入 prepare 时本地当前 token,使失败提交不会恒 stale。
/// 返回前重读同一凭据域复核；token 原文只用于本次内存摘要与鉴权头。
fn prepare_model_fetch(
    provider: &ModelProvider,
    revision_key: Option<&str>,
    bearer: Option<&str>,
) -> PreparedModelFetch {
    let auth_kind = crate::model_library::provider_auth_kind(provider);
    let revision_credential = if auth_kind == "oauth" {
        bearer
            .filter(|token| !token.trim().is_empty())
            .or(revision_key)
    } else {
        revision_key
    };
    let mut prepared = PreparedModelFetch {
        credential_digest: credential_digest(provider, revision_credential),
        probed_protocol: None,
        url: None,
        auth: FetchAuth::None,
        preflight_error: None,
    };
    // Phase 3 Task 5:oauth provider 不再一律拒绝 —— 调用方先经
    // `provider_auth::resolve_bearer` 把 access token 解析出来,作为
    // `bearer` 传进来(与 api_key 同一条 Bearer 注入路径;401 不重试,
    // 失败照旧走 fetch 失败展示)。其余 auth_kind 语义不变。
    if auth_kind != "api_key" && auth_kind != "oauth" {
        prepared.preflight_error = Some("model_fetch_auth_unsupported".to_string());
        return prepared;
    }
    // 2026-10-27(OpenAI ChatGPT 订阅):ChatGPT backend **没有**本设计可
    // 依赖的 `/models` 目录契约 —— **绝不猜路径**(猜错就是对 chatgpt.com
    // 发一次注定 404 的探测)。该 preset 的模型清单走**编译期静态目录**
    // (preset 实例化时已预填进库);在线发现一律零网络拒绝。
    if crate::model_library::provider_upstream_flavor(provider)
        == Some(kaya_core::catalog::UpstreamFlavor::ChatgptResponses)
    {
        prepared.preflight_error = Some(STATIC_CATALOG_ONLY_SENTINEL.to_string());
        return prepared;
    }
    let Some((protocol, base_url)) = select_probe_endpoint(provider) else {
        prepared.preflight_error = Some("model_fetch_no_endpoint".to_string());
        return prepared;
    };
    match models_url(base_url, protocol) {
        Ok(url) => prepared.url = Some(url),
        Err(error) => {
            prepared.preflight_error = Some(error);
            return prepared;
        }
    }
    let key = bearer.filter(|k| !k.trim().is_empty());
    let keyless_local_probe = matches!(protocol, "chat" | "openai")
        && kaya_core::llm::openai_compatible::is_local_base_url(base_url);
    if key.is_none() && !keyless_local_probe {
        // anthropic 与远程 chat/openai 缺 key 均在本地报固定错误,零网络。
        prepared.preflight_error = Some("model_fetch_missing_key".to_string());
        return prepared;
    }
    prepared.probed_protocol = Some(protocol);
    // 鉴权 scheme 由 auth_kind 与协议共同决定:OAuth 在所有协议下统一
    // Bearer;只有 api_key + anthropic 使用 x-api-key + anthropic-version。
    prepared.auth = match (protocol, key) {
        ("anthropic", Some(key)) if auth_kind == "api_key" => FetchAuth::Anthropic(key.to_string()),
        (_, Some(key)) => FetchAuth::Bearer(key.to_string()),
        (_, None) => FetchAuth::None,
    };
    prepared
}

/// 同 provider 单飞许可(命令层持有;drop 即释放)。注册表纯内存、进程级,
/// 与 `STORE_LOCK` 无关,不参与库写。
static MODEL_FETCH_IN_FLIGHT: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> =
    std::sync::OnceLock::new();

struct ModelFetchPermit {
    provider_id: String,
}

impl ModelFetchPermit {
    fn acquire(provider_id: &str) -> Result<Self, String> {
        let registry = MODEL_FETCH_IN_FLIGHT.get_or_init(|| std::sync::Mutex::new(HashSet::new()));
        let mut in_flight = registry.lock().unwrap_or_else(|poison| poison.into_inner());
        if !in_flight.insert(provider_id.to_string()) {
            return Err("model_fetch_busy".to_string());
        }
        Ok(Self {
            provider_id: provider_id.to_string(),
        })
    }
}

impl Drop for ModelFetchPermit {
    fn drop(&mut self) {
        let Some(registry) = MODEL_FETCH_IN_FLIGHT.get() else {
            return;
        };
        let mut in_flight = registry.lock().unwrap_or_else(|poison| poison.into_inner());
        in_flight.remove(&self.provider_id);
    }
}

/// HTTP client:每次抓取按当前代理运行态构造 + 禁 redirect(3xx 一律当
/// 非 2xx 处理,key 不会被带到 Location 指向的第三方 host);未启用代理
/// 时显式 Direct,运行态不可用 → Err(fail closed)。低频调用,不保留
/// 进程级 client 缓存。
fn models_client() -> Result<reqwest::Client, String> {
    kaya_core::net::proxy_reqwest::build_reqwest12_for(
        kaya_core::net::proxy::ProxyScope::Models,
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()),
    )
}

fn map_transport_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "model_fetch_timeout".to_string()
    } else {
        "model_fetch_network".to_string()
    }
}

/// 有界读取:边到边累计,超过 2 MiB 立刻返回(不等完整 body —— 超大 /
/// 不结束的响应不能把内存与等待时间拖垮)。
async fn read_bounded_body(mut response: reqwest::Response) -> Result<String, String> {
    let mut buffer: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| map_transport_error(&e))?
    {
        if buffer.len() + chunk.len() > MAX_MODELS_BODY_BYTES {
            return Err("model_fetch_response_too_large".to_string());
        }
        buffer.extend_from_slice(&chunk);
    }
    String::from_utf8(buffer).map_err(|_| "model_fetch_invalid_response".to_string())
}

/// 无锁 HTTP 段(调用方不得持 `STORE_LOCK`):预检错误直返;整体套
/// `tokio::time::timeout`(生产 10 秒)。非 2xx 不读 body:401/403 →
/// `model_fetch_auth`,其余(含 3xx,禁 redirect)→ `model_fetch_http_status`。
async fn fetch_prepared_models_with_timeout(
    prepared: &PreparedModelFetch,
    timeout: std::time::Duration,
) -> Result<ParsedModels, String> {
    if let Some(error) = &prepared.preflight_error {
        return Err(error.clone());
    }
    let Some(url) = prepared.url.clone() else {
        return Err("model_fetch_invalid_base_url".to_string());
    };
    // 代理运行态不可用 → 既有 network 固定错误码;不回显本地配置 /
    // 代理凭据细节,也不静默退回直连。
    let client = models_client().map_err(|_| "model_fetch_network".to_string())?;
    let mut request = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json");
    match &prepared.auth {
        FetchAuth::None => {}
        FetchAuth::Bearer(key) => {
            request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"));
        }
        FetchAuth::Anthropic(key) => {
            request = request
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01");
        }
    }
    let outcome = tokio::time::timeout(timeout, async {
        let response = request.send().await.map_err(|e| map_transport_error(&e))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err("model_fetch_auth".to_string());
        }
        if !status.is_success() {
            return Err("model_fetch_http_status".to_string());
        }
        let body = read_bounded_body(response).await?;
        parse_models_body(&body)
    })
    .await;
    match outcome {
        Err(_elapsed) => Err("model_fetch_timeout".to_string()),
        Ok(result) => result,
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DiscoveryStatus {
    Online,
    Failed,
    StaticOnly,
}

#[derive(Debug, Serialize)]
pub struct ModelLibraryDiscoveryResult {
    provider_id: String,
    revision: String,
    status: DiscoveryStatus,
    model_ids: Vec<String>,
    fetched_at: Option<String>,
    error: Option<String>,
    skipped_secret_ids: usize,
}

fn discovery_snapshot_error(code: String) -> String {
    match code.as_str() {
        "model_provider_edit_conflict" => "model_fetch_stale".into(),
        "model_library_migration_pending"
        | "model_fetch_keychain_failed"
        | "model_provider_edit_metadata_invalid"
        | "model_provider_exclusions_limit" => code,
        _ => "model_fetch_library_read_failed".into(),
    }
}

fn finish_discovery(
    store: &std::path::Path,
    snapshot: ModelProviderEditorSnapshot,
    prepared: &PreparedModelFetch,
    fetched: Result<ParsedModels, String>,
    keys: &dyn KeyStore,
) -> Result<ModelLibraryDiscoveryResult, String> {
    let (current, credential) =
        model_library::read_discovery_snapshot(store, &snapshot.provider.id, keys)
            .map_err(discovery_snapshot_error)?;
    if current.revision != snapshot.revision
        || current.provider != snapshot.provider
        || prepared.credential_digest != credential_digest(&current.provider, credential.as_deref())
    {
        return Err("model_fetch_stale".into());
    }
    if fetched.is_ok()
        && model_library::provider_auth_kind(&snapshot.provider) == "oauth"
        && crate::provider_auth::auth_runtime().is_expired(&snapshot.provider.id)
    {
        return Err("model_fetch_stale".into());
    }
    let (status, model_ids, error, skipped_secret_ids) = match fetched {
        Ok(parsed) => (
            DiscoveryStatus::Online,
            parsed.models.into_iter().map(|model| model.id).collect(),
            None,
            parsed.skipped_secret_ids,
        ),
        Err(code) if code == STATIC_CATALOG_ONLY_SENTINEL => {
            (DiscoveryStatus::StaticOnly, vec![], None, 0)
        }
        Err(code) => (DiscoveryStatus::Failed, vec![], Some(code), 0),
    };
    Ok(ModelLibraryDiscoveryResult {
        provider_id: snapshot.provider.id,
        revision: snapshot.revision,
        fetched_at: (status == DiscoveryStatus::Online)
            .then(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        status,
        model_ids,
        error,
        skipped_secret_ids,
    })
}

/// 仅记录被拒条目数，不回显 ID。
pub(crate) fn secret_like_id_skipped_note(
    provider_id: &str,
    skipped: usize,
) -> crate::model_library::LogNote {
    crate::model_library::LogNote::warn(serde_json::json!({
        "event": "model_fetch_secret_like_id_skipped",
        "provider_id": crate::model_library::clamp_sentinel_payload(provider_id),
        "skipped": skipped,
    }))
}

fn discovery_outcome_note(out: &ModelLibraryDiscoveryResult) -> crate::model_library::LogNote {
    let status = match &out.status {
        DiscoveryStatus::Online => "online",
        DiscoveryStatus::Failed => "failed",
        DiscoveryStatus::StaticOnly => "static_only",
    };
    let payload = serde_json::json!({
        "event": "model_fetch_finished",
        "provider_id": crate::model_library::clamp_sentinel_payload(&out.provider_id),
        "status": status,
        "reason": out.error.as_deref(),
        "model_count": out.model_ids.len(),
        "skipped_secret_ids": out.skipped_secret_ids,
    });
    if out.status == DiscoveryStatus::Failed {
        crate::model_library::LogNote::warn(payload)
    } else {
        crate::model_library::LogNote::info(payload)
    }
}

/// 短锁内获取库与凭据快照（调用方在 blocking 任务中读取）。
fn prepare_provider_and_credentials(
    store: &std::path::Path,
    provider_id: &str,
    keys: &dyn KeyStore,
) -> Result<(ModelProviderEditorSnapshot, Option<String>), String> {
    model_library::read_discovery_snapshot(store, provider_id, keys)
        .map_err(discovery_snapshot_error)
}

#[tauri::command]
pub async fn model_library_fetch_models(
    state: tauri::State<'_, crate::auth_tauri::AuthState>,
    provider_id: String,
) -> Result<ModelLibraryDiscoveryResult, String> {
    let staging = state.staging.load(std::sync::atomic::Ordering::Relaxed);
    let region = state.region();
    let _permit = ModelFetchPermit::acquire(&provider_id)?;
    let store = model_library::store_path()?;
    let (snapshot, credential) = {
        let store = store.clone();
        let provider_id = provider_id.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let keys = model_library::keychain_store(region, staging);
            prepare_provider_and_credentials(&store, &provider_id, keys.as_ref())
        })
        .await
        .map_err(|_| "model_fetch_library_read_failed".to_string())??
    };
    let provider = &snapshot.provider;
    let prepared = if model_library::provider_is_chatgpt_flavor(provider) {
        // 静态目录不读凭据，也不通过 OAuth resolver 发 refresh。
        prepare_model_fetch(provider, None, None)
    } else if model_library::provider_auth_kind(provider) == "oauth" {
        match crate::provider_auth::resolve_bearer_with_seams(
            region,
            staging,
            std::slice::from_ref(provider),
            &provider.id,
            kaya_core::net::proxy::ProxyScope::Models,
            crate::provider_auth::ResolveMode::Automatic,
        )
        .await
        {
            Ok(bearer) => prepare_model_fetch(provider, credential.as_deref(), Some(&bearer.token)),
            Err(code) => {
                let mut prepared = prepare_model_fetch(provider, credential.as_deref(), None);
                prepared.preflight_error = Some(oauth_failure_preflight_error(provider, &code));
                prepared
            }
        }
    } else {
        prepare_model_fetch(provider, credential.as_deref(), credential.as_deref())
    };
    let fetched = fetch_prepared_models_with_timeout(&prepared, MODEL_FETCH_TIMEOUT).await;
    let out = tauri::async_runtime::spawn_blocking(move || {
        let keys = model_library::keychain_store(region, staging);
        finish_discovery(&store, snapshot, &prepared, fetched, keys.as_ref())
    })
    .await
    .map_err(|_| "model_fetch_library_read_failed".to_string())??;
    let mut notes = vec![discovery_outcome_note(&out)];
    if out.skipped_secret_ids != 0 {
        notes.push(secret_like_id_skipped_note(
            &out.provider_id,
            out.skipped_secret_ids,
        ));
    }
    model_library::log_notes(notes).await;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_model_sync::GatewaySyncMode;
    use crate::model_library::{
        ChatEndpointV2, KeyStore, LibraryOp, ModelProvider, ProviderEndpointV2, ProviderModel,
    };
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn model(id: &str, source: &str) -> ProviderModel {
        ProviderModel {
            id: id.to_string(),
            vision: None,
            enabled: true,
            responses_via_chat: false,
            source: source.to_string(),
            protocols: Vec::new(),
            slug: None,
            context_window: None,
            max_output_tokens: None,
            display_name: None,
            capabilities: Vec::new(),
            thinking: None,
            effective_thinking: None,
            thinking_efforts: Vec::new(),
            thinking_default: None,
            effective_thinking_efforts: Vec::new(),
        }
    }

    fn endpoint(base_url: &str) -> ProviderEndpointV2 {
        ProviderEndpointV2 {
            base_url: base_url.to_string(),
            wire: "chat".to_string(),
            enabled: true,
        }
    }

    fn chat_endpoint(base_url: &str) -> ChatEndpointV2 {
        ChatEndpointV2 {
            base_url: base_url.to_string(),
            reasoning_model: None,
            thinking: "auto".to_string(),
            max_context_messages: None,
            enabled: true,
        }
    }

    /// oauth provider 的端点必须落在目录白名单(review C-1):测试里把
    /// 三个切片换成 Kimi 目录声明的 host。
    fn kimi_oauth_endpoints(p: &mut ModelProvider) {
        p.chat = Some(chat_endpoint("https://api.kimi.com/coding/v1"));
        p.anthropic = Some(endpoint("https://api.kimi.com/coding"));
        p.openai = Some(endpoint("https://api.kimi.com/coding/v1"));
    }

    /// api_key 路径的便捷构造(revision 指纹与 bearer 同值 = 生产 api_key
    /// 路径的取值方式);OAuth 预检失败等分离形态直接调 `prepare_model_fetch`。
    fn prepare_api_key_fetch(provider: &ModelProvider, key: Option<&str>) -> PreparedModelFetch {
        prepare_model_fetch(provider, key, key)
    }

    fn provider() -> ModelProvider {
        let mut existing_auto = model("Auto/Existing", "auto");
        existing_auto.enabled = false;
        existing_auto.vision = Some("off".to_string());
        // 2026-10-28:既有 auto 行**不带 protocols** —— 自动发现不再往
        // auto 行写「探测协议白名单」(那会把「本次抓取走哪条路」误当成
        // 「模型只支持该协议」)。历史库里那种行由一次性迁移清理(见
        // `model_library::migrate_auto_protocols_locked`);fixture 若沿用旧
        // 形态,每次 fetch 提交都会先触发迁移 → 库内容变化 → revision
        // 失配被判 stale。
        ModelProvider {
            id: "p_0123abcd".to_string(),
            name: "Discovery Provider".to_string(),
            preset_id: None,
            chat: Some(chat_endpoint("https://chat.example.com/v1")),
            anthropic: Some(endpoint("https://anthropic.example.com")),
            openai: Some(endpoint("https://openai.example.com/v1")),
            auth_kind: None,
            legacy_entry_id: None,
            models: vec![model("Manual/Keep", "manual"), existing_auto],
            models_fetched_at: None,
            models_fetch_error: None,
            extra_headers: std::collections::BTreeMap::new(),
        }
    }

    #[derive(Default)]
    struct FakeKeys {
        values: HashMap<String, String>,
        oauth_values: HashMap<String, String>,
        fail_get: bool,
    }

    impl KeyStore for FakeKeys {
        fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
            self.values.insert(key.to_string(), value.to_string());
            Ok(())
        }

        fn delete(&mut self, key: &str) -> Result<(), String> {
            self.values.remove(key);
            Ok(())
        }

        fn get(&self, key: &str) -> Result<Option<String>, String> {
            if self.fail_get {
                return Err("synthetic keychain failure".into());
            }
            Ok(self.values.get(key).cloned())
        }

        fn oauth_access_token(&self, provider_id: &str) -> Result<Option<String>, String> {
            Ok(self.oauth_values.get(provider_id).cloned())
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        store: PathBuf,
        legacy: PathBuf,
        home: PathBuf,
        keys: FakeKeys,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                home: dir.path().join("home"),
                store: dir.path().join("model-library.json"),
                legacy: dir.path().join("agent-providers.json"),
                keys: FakeKeys::default(),
                _dir: dir,
            }
        }

        fn run(&mut self, op: LibraryOp) -> Result<Vec<ModelProvider>, String> {
            self.run_full(op).1
        }

        fn run_full(
            &mut self,
            op: LibraryOp,
        ) -> (
            Vec<crate::model_library::LogNote>,
            Result<Vec<ModelProvider>, String>,
        ) {
            assert!(
                std::env::var_os("KIMI_CODE_HOME").is_none()
                    && std::env::var_os("CODEX_HOME").is_none()
                    && std::env::var_os("CLAUDE_CONFIG_DIR").is_none(),
                "测试必须写入临时 home,不能受 agent 配置目录环境变量影响"
            );
            let store = self.store.clone();
            let legacy = self.legacy.clone();
            let home = self.home.clone();
            let (notes, result, _) = crate::model_library::mutate_library(
                &store,
                &legacy,
                &home,
                op,
                &mut self.keys,
                &GatewaySyncMode::Disabled,
            );
            (notes, result)
        }

        fn current_provider(&self) -> ModelProvider {
            crate::model_library::read_providers(&self.store)
                .unwrap()
                .into_iter()
                .find(|p| p.id == "p_0123abcd")
                .unwrap()
        }
    }

    fn seeded_fixture() -> (Fixture, ModelProvider) {
        let mut fixture = Fixture::new();
        let providers = fixture
            .run(LibraryOp::Upsert {
                provider: Box::new(provider()),
                api_key: Some("initial-secret-key".to_string()),
                clear_api_key: false,
                edit: model_library::ModelProviderEdit::Create,
            })
            .unwrap();
        let seeded = providers
            .into_iter()
            .find(|p| p.id == "p_0123abcd")
            .unwrap();
        (fixture, seeded)
    }

    #[test]
    fn parse_preserves_id_case_slash_and_response_order() {
        let parsed =
            parse_models_body(r#"{"data":[{"id":"MiXeD/Model"},{"id":"Second/Model"}]}"#).unwrap();
        let ids: Vec<&str> = parsed.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["MiXeD/Model", "Second/Model"]);
    }

    #[test]
    fn parse_rejects_invalid_ids() {
        let too_long = "x".repeat(201);
        let bodies = vec![
            r#"{"data":[{"id":""}]}"#.to_string(),
            r#"{"data":[{"id":"   "}]}"#.to_string(),
            r#"{"data":[{"id":"line\nbreak"}]}"#.to_string(),
            r#"{"data":[{"id":"null\u0000char"}]}"#.to_string(),
            format!(r#"{{"data":[{{"id":"{too_long}"}}]}}"#),
        ];
        for body in bodies {
            assert_eq!(
                parse_models_body(&body).unwrap_err(),
                "model_fetch_invalid_model_id"
            );
        }
        let exactly_200 = "x".repeat(200);
        let body = format!(r#"{{"data":[{{"id":"{exactly_200}"}}]}}"#);
        assert_eq!(parse_models_body(&body).unwrap()[0].id, exactly_200);
    }

    /// 2026-10-22 回归:解析前不再过 Strict scrub —— 「≥20 字符 + 连字符 +
    /// 数字」的带日期戳模型 id 必须原样保留(此前被高熵兜底涂改成
    /// `[REDACTED:entropy-string]` 落库)。
    #[test]
    fn parse_preserves_dated_model_ids() {
        let parsed = parse_models_body(
            r#"{"data":[
                {"id":"claude-sonnet-4-20250514"},
                {"id":"claude-opus-4-1-20250805"},
                {"id":"gpt-4o-mini-2024-07-18"},
                {"id":"qwen3-coder-480b-a35b-instruct"},
                {"id":"Meta-Llama-3-1-405B-Instruct"}
            ]}"#,
        )
        .unwrap();
        let ids: Vec<&str> = parsed.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "claude-sonnet-4-20250514",
                "claude-opus-4-1-20250805",
                "gpt-4o-mini-2024-07-18",
                "qwen3-coder-480b-a35b-instruct",
                "Meta-Llama-3-1-405B-Instruct",
            ]
        );
    }

    #[test]
    fn discovery_accepts_all_embedded_catalog_ids() {
        for provider in kaya_core::catalog::catalog() {
            for model in &provider.models {
                assert!(
                    !looks_like_secret_id(&model.id),
                    "catalog id rejected: {} ({:?})",
                    model.id,
                    kaya_core::llm::scrub::scrub_text(
                        &model.id,
                        kaya_core::llm::scrub::ScrubLevel::Balanced
                    )
                    .redactions
                );
            }
        }
    }

    #[test]
    fn parse_rejects_contextual_secrets_without_echoing_them() {
        for id in [
            "api_key=abcdefghijklmnop",
            "AWS_SECRET_ACCESS_KEY=abcdefghijklmnopqrstuvwxyz0123456789",
            "postgres://user:private-password@example.com/db",
            "https://example.com/models?access_token=abcdefghijklmnopqrstuvwxyz0123456789",
        ] {
            let body = serde_json::json!({"data": [{"id": id}]}).to_string();
            let error =
                parse_models_body(&body).expect_err("secret must not be persisted as a model id");
            assert!(!error.contains(id));
        }
    }

    /// 2026-10-22 补:去 scrub 之后,「key 形态」的模型 id 必须被**定向
    /// 拒绝**(窄集合前缀判定,不用高熵启发式 —— 否则会再次误伤带日期戳
    /// 的正常 id)。错误信息**不得回显被拒的 id 原文**。
    #[test]
    fn parse_rejects_secret_shaped_model_ids() {
        let secret_ids = [
            concat!("sk-", "abcdefghijklmnopqrstuvwxyz0123456789"),
            concat!("sk-ant-api03-", "abcdefghijklmnop"),
            concat!("sk-proj-", "abcdefghijklmnop"),
            concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789"),
            concat!("gho_", "abcdefghijklmnopqrstuvwxyz0123456789"),
            concat!("github_pat_", "11ABCDEFG0abcdefghijklmnop"),
            concat!("glpat-", "abcdefghijklmnopqrst"),
            concat!(
                "xoxb-",
                "123456789012-123456789012-",
                "abcdefghijklmnopqrstuvwx"
            ),
            "AKIAIOSFODNN7EXAMPLE",
            concat!("AIza", "SyA1234567890abcdefghijklmnopqrstuv"),
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc",
            concat!("hf_", "abcdefghijklmnopqrstuvwxyz"),
            "-----BEGIN PRIVATE KEY-----",
        ];
        for secret in secret_ids {
            let body = format!(r#"{{"data":[{{"id":"{secret}"}}]}}"#);
            // 整份响应只有一个 key 形态 id → 没有可用模型 → 按失败处理
            // (fail-closed:不拿空清单去覆盖库里的模型行),独立哨兵与
            // 「id 真的非法」区分开(2026-10-22 #127)。
            let err = parse_models_body(&body).expect_err("key 形态的 id 必须被拒");
            assert_eq!(err, "model_fetch_secret_like_ids_only");
            assert!(
                !err.contains(secret),
                "错误信息不得回显被拒的 id 原文: {err}"
            );
        }
        // 正常 id 一律不受影响(前缀窄集合,误伤面接近零)。
        let ok_ids = [
            "claude-sonnet-4-20250514",
            "gpt-4o-mini-2024-07-18",
            "kimi-k3",
            "qwen3-coder-480b-a35b-instruct",
            "deepseek-chat",
            "ernie-4.0-8k",
        ];
        for ok in ok_ids {
            let body = format!(r#"{{"data":[{{"id":"{ok}"}}]}}"#);
            let parsed =
                parse_models_body(&body).unwrap_or_else(|e| panic!("{ok} 必须被接受: {e}"));
            assert_eq!(parsed[0].id, ok);
            assert_eq!(parsed.skipped_secret_ids, 0);
        }
    }

    /// 2026-10-22 review S1-6:key 形态 id **不再整单失败** —— 一条畸形
    /// 不能把同一响应里的正常模型全灭(整单失败会触发目录快照回填,
    /// 把在线发现的其他模型一并删掉)。混合列表:正常 id 全部保留,
    /// key 形态 id 被跳过且计数正确。
    #[test]
    fn parse_skips_secret_shaped_ids_and_keeps_the_rest() {
        let parsed = parse_models_body(concat!(
            "{\"data\":[\n",
            "                {\"id\":\"deepseek-chat\"},\n",
            "                {\"id\":\"sk-",
            "abcdefghijklmnopqrstuvwxyz0123456789\"},\n",
            "                {\"id\":\"kimi-k3\"},\n",
            "                {\"id\":\"ghp_",
            "abcdefghijklmnopqrstuvwxyz0123456789\"}\n",
            "            ]}",
        ))
        .expect("混合列表必须解析成功(正常 id 仍在)");
        assert_eq!(
            parsed
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["deepseek-chat", "kimi-k3"],
            "正常 id 必须全部保留,key 形态 id 不得落库"
        );
        assert_eq!(parsed.skipped_secret_ids, 2, "跳过的 key 形态 id 计数要对");
    }

    /// 2026-10-22 #127:key 形态判定在**去重之后** —— 同一个 key 形态 id
    /// 在响应里重复出现时,跳过计数不得虚高(否则可见提示会报出比实际
    /// 更多的「像凭据的条目」)。
    #[test]
    fn parse_counts_duplicate_secret_shaped_ids_once() {
        let parsed = parse_models_body(concat!(
            "{\"data\":[\n",
            "                {\"id\":\"deepseek-chat\"},\n",
            "                {\"id\":\"sk-",
            "KoFo8KhSTDGWlbWzVQ64HNg5quISRz8YKoFo\"},\n",
            "                {\"id\":\"sk-",
            "KoFo8KhSTDGWlbWzVQ64HNg5quISRz8YKoFo\"}\n",
            "            ]}",
        ))
        .expect("正常 id 仍在时必须解析成功");
        assert_eq!(parsed.models.len(), 1);
        assert_eq!(parsed.models[0].id, "deepseek-chat");
        assert_eq!(
            parsed.skipped_secret_ids, 1,
            "同一 key 形态 id 重复出现只计一次"
        );
    }

    /// 2026-10-22 review R4-2 / B1:secret 形态 id 的定向拒绝必须**覆盖旧
    /// Strict scrub 的厂商凭据族** —— 前缀表相对旧 scrub 是真子集时,那些
    /// 形态会相对 master 原样落进模型库,再经 `agent_model_sync` 投影进
    /// 用户可编辑的第三方 agent 配置文件(凭据扩散)。
    ///
    /// 各厂商样例串必须被拒(每个 scrub.rs 厂商 token 族至少一条);带日期
    /// 戳的正常模型 id 仍被接受。新增 scrub 厂商族时**必须**同步补这里,
    /// 否则「相对 master 隐私面不回退」的断言重新变成空话(review B1 的
    /// 原缺口:`tvly-` / `LTAI` / Slack webhook / 裸 `Bearer`)。
    #[test]
    fn parse_rejects_vendor_secret_shaped_model_ids() {
        let secret_ids = [
            // OpenAI / Anthropic / 兼容网关(`sk-` 变体)。
            concat!("sk-", "abcdefghijklmnopqrstuvwxyz012345"),
            concat!("sk-proj-", "abcdefghijklmnopqrstuvwxyz"),
            concat!("sk-ant-", "abcdefghijklmnopqrstuvwxyz012345"),
            // Stripe(secret / restricted key)。
            concat!("sk_live_", "abcdefghijklmnopqrstuvwx"),
            concat!("sk_test_", "abcdefghijklmnopqrstuvwx"),
            concat!("rk_live_", "abcdefghijklmnopqrstuvwx"),
            concat!("rk_test_", "abcdefghijklmnopqrstuvwx"),
            // GitHub PAT / OAuth / app token / fine-grained PAT。
            concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789"),
            concat!("gho_", "abcdefghijklmnopqrstuvwxyz0123456789"),
            concat!("ghu_", "abcdefghijklmnopqrstuvwxyz0123456789"),
            concat!("ghs_", "abcdefghijklmnopqrstuvwxyz0123456789"),
            concat!("ghr_", "abcdefghijklmnopqrstuvwxyz0123456789"),
            concat!(
                "github_pat_",
                "11ABCDEFG0123456789_",
                "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWX"
            ),
            // GitLab PAT(各类作用域)。
            concat!("glpat-", "abcdefghijklmnopqrst"),
            concat!("glptt-", "abcdefghijklmnopqrst"),
            concat!("glrt-", "abcdefghijklmnopqrst"),
            concat!("glsoat-", "abcdefghijklmnopqrst"),
            concat!("glcbt-", "abcdefghijklmnopqrst"),
            concat!("gldt-", "abcdefghijklmnopqrst"),
            concat!("glft-", "abcdefghijklmnopqrst"),
            // Slack token 族 + 签名密钥。
            concat!("xoxb-", "123456789012-123456789012-", "abcdefghijklmnopqrstuvwx"),
            concat!("xoxp-", "123456789012-123456789012-", "abcdefghijklmnopqrstuvwx"),
            concat!("xoxa-", "123456789012-123456789012-", "abcdefghijklmnopqrstuvwx"),
            concat!("xoxr-", "123456789012-123456789012-", "abcdefghijklmnopqrstuvwx"),
            concat!("xoxs-", "123456789012-123456789012-", "abcdefghijklmnopqrstuvwx"),
            concat!(
                "xapp-1-",
                "A0123456789-1234567890123-",
                "abcdef0123456789abcdef0123456789abcdef0123456789abcdef01234567"
            ),
            concat!("xoxe.xoxp-", "1-abcdefghijklmnop"),
            concat!("whsec_", "abcdefghijklmnopqrstuvwxyz012345"),
            // Supabase / Linear / Notion。
            concat!("sbp_", "abcdefghijklmnopqrstuvwxyz012345"),
            concat!("lin_api_", "abcdefghijklmnopqrstuvwxyz012345"),
            concat!("ntn_", "abcdefghijklmnopqrstuvwxyz012345"),
            concat!("secret_", "abcdefghijklmnopqrstuvwxyz012345"),
            // PyPI 上传令牌 / Square。
            concat!("pypi-AgEI", "cHlwaS5vcmcCJDNFOgIuTzWtL0KcQ9pQfD2abc"),
            concat!("sq0atp-", "abcdefghijklmnopqrst"),
            concat!("sq0csp-", "abcdefghijklmnopqrst"),
            // AWS / 阿里云 access key id。
            "AKIAIOSFODNN7EXAMPLE",
            "ASIAIOSFODNN7EXAMPLE",
            concat!("LTAI", "5tAbCdEfGhIjKlMnOp"),
            // Google API key / OAuth token。
            concat!("AIza", "SyA1234567890abcdefghijklmnopqrstu"),
            concat!("ya29.", "a0AfH6SMBexampleToken"),
            // JWT(裸 eyJ 头)。
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature",
            // HuggingFace / npm / Shopify / DigitalOcean / SendGrid。
            concat!("hf_", "abcdefghijklmnopqrstuvwxyz012345"),
            concat!("npm_", "abcdefghijklmnopqrstuvwxyz0123456789"),
            concat!("shpat_", "0123456789abcdef0123456789abcdef"),
            concat!(
                "dop_v1_",
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            ),
            concat!(
                "SG.",
                "abcdefghijklmnopqrstuv.",
                "abcdefghijklmnopqrstuvwxyz0123456789ABC"
            ),
            // Tavily / Docker PAT / age 私钥(2026-10-22 review B1 补齐)。
            concat!("tvly-", "abcdefghijklmnopqrstuvwx"),
            concat!("dckr_pat_", "abcdefghijklmnopqrstuvwxyz0"),
            concat!(
                "AGE-SECRET-KEY-1",
                "QQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQQ"
            ),
            // Azure 存储账户密钥(大小写不敏感前缀;正文 86-88 位 base64)。
            concat!(
                "AccountKey=",
                "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz0123456789"
            ),
            concat!(
                "accountkey=",
                "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz0123456789"
            ),
            // Twilio secret key(SK + 32 位十六进制)。
            concat!("SK", "0123456789abcdef0123456789abcdef"),
            // 裸 Bearer 头(大小写两种 + 带 Authorization 头名;前缀表 /
            // 不透明闸都拦不住)。
            concat!("Bearer sk-", "abcdefghijklmnopqrstuvwxyz012345"),
            "bearer abcdefghijklmnopqrstuvwxyz012345",
            concat!("Authorization: Bearer sk-", "abcdefghijklmnopqrstuvwxyz012345"),
            // Slack incoming webhook URL(含 `/` / `:` / `.`)。
            concat!(
                "https://hooks.slack.com/services/",
                "T00000000/B00000000/",
                "XXXXXXXXXXXXXXXXXXXXXXXX"
            ),
            // Telegram bot token(数字 + `:` + 35 位)。
            concat!("123456789:", "AAHabcdefghijklmnopqrstuvwxyz012345"),
            // PEM 私钥块。
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
        ];
        for secret in secret_ids {
            assert!(looks_like_secret_id(secret), "厂商形态必须被拒:{secret}");
            let body = format!(r#"{{"data":[{{"id":"{secret}"}}]}}"#);
            let err = parse_models_body(&body).expect_err("key 形态的 id 必须被拒");
            assert_eq!(err, "model_fetch_secret_like_ids_only");
            assert!(
                !err.contains(secret),
                "错误信息不得回显被拒的 id 原文: {err}"
            );
        }

        // 带日期戳的正常模型 id 仍被接受(高熵误伤的正是这一类);新增的
        // 定向规则也不得误伤词头正常 id(`Bearers-…` / `SK-…`)。
        for ok in [
            "claude-sonnet-4-20250514",
            "gpt-4o-mini-2024-07-18",
            "qwen3-coder-480b-a35b-instruct",
            "meta-llama/Llama-3.3-70B-Instruct",
            "Bearers-of-model",
            "SK-model",
        ] {
            assert!(!looks_like_secret_id(ok), "正常模型 id 不得被误伤:{ok}");
        }
    }

    /// 2026-10-22 review R4-2:旧 Strict scrub 的高熵兜底拦得住「无固定
    /// 前缀的不透明长 token」—— 去掉 scrub 后必须补一道**更保守**的等价
    /// 闸(不用高熵,否则带日期戳的正常 id 又被误伤)。
    ///
    /// 口径:长度 ≥ 32 + 字符集只含 base64/hex 字符 + **不含任何分隔符**
    /// (`- _ : . /`)。真实模型 id 必含分隔符,天然不命中。
    #[test]
    fn parse_rejects_opaque_token_shaped_model_ids() {
        // 无固定前缀的随机 token(base64 / hex 形态)。
        let opaque = [
            "aGVsbG8gd29ybGQgdGhpc2lzYXRva2Vu",
            "0123456789abcdef0123456789abcdef01234567",
            "AbCdEf0123456789AbCdEf0123456789AbCdEf01",
        ];
        for token in opaque {
            assert!(looks_like_secret_id(token), "不透明 token 必须被拒:{token}");
            let body = format!(r#"{{"data":[{{"id":"{token}"}}]}}"#);
            let err = parse_models_body(&body).expect_err("不透明 token 必须被拒");
            assert_eq!(err, "model_fetch_secret_like_ids_only");
            assert!(
                !err.contains(token),
                "错误信息不得回显被拒的 id 原文: {err}"
            );
        }

        // 正常长 id(含分隔符)不得被误伤。
        for ok in [
            "meta-llama/Llama-3.1-405B-Instruct-Turbo",
            "microsoft/phi-4-reasoning-plus",
            "Qwen2.5-Coder-32B-Instruct-AWQ",
            "deepseek-ai/DeepSeek-V3-0324",
            "claude-sonnet-4-20250514-thinking-extended",
        ] {
            assert!(
                !looks_like_secret_id(ok),
                "正常长 id(含分隔符)不得被误伤:{ok}"
            );
            let body = format!(r#"{{"data":[{{"id":"{ok}"}}]}}"#);
            let parsed =
                parse_models_body(&body).unwrap_or_else(|e| panic!("{ok} 必须被接受: {e}"));
            assert_eq!(parsed[0].id, ok);
            assert_eq!(parsed.skipped_secret_ids, 0);
        }
    }

    /// 2026-10-22 review R4-7:跳过的 key 形态条目必须**用户可见** ——
    /// 命令返回带 `skipped_secret_ids`(前端据此提示),并推一条具名事件
    /// (与其他固定阶段 / 原因计数同款做法)。
    ///
    /// 事件名与字段在此锁死:**只带 provider id 与计数,绝不回显 id 原文**
    /// —— 那正是我们要拦的东西,回显等于没拦。
    #[test]
    fn secret_like_id_skip_is_visible_with_count_and_no_raw_id() {
        let note = secret_like_id_skipped_note("p_abcdef01", 3);
        assert!(
            note.event_is("model_fetch_secret_like_id_skipped"),
            "事件名必须锁死"
        );
        assert_eq!(
            note.level(),
            "warn",
            "凭据形态条目出现在模型清单里是可疑信号,级别必须是 warn"
        );
        let payload = note.payload();
        assert_eq!(payload["provider_id"], serde_json::json!("p_abcdef01"));
        assert_eq!(payload["skipped"], serde_json::json!(3));
        // 不得夹带任何 id 原文字段。
        assert!(payload.get("id").is_none(), "不得回显 id 原文");
        assert!(payload.get("ids").is_none(), "不得回显 id 原文");
        assert!(payload.get("models").is_none(), "不得回显 id 原文");

        // 命令返回体带计数(wire snake_case)—— 用户可见的那一半。
        let outcome = ModelLibraryDiscoveryResult {
            provider_id: "p_abcdef01".into(),
            revision: "legacy-v2".into(),
            status: DiscoveryStatus::Online,
            model_ids: vec!["keep".into()],
            fetched_at: Some("2026-11-22T00:00:00Z".into()),
            error: None,
            skipped_secret_ids: 2,
        };
        let json = serde_json::to_value(&outcome).expect("outcome 必须可序列化");
        assert_eq!(json["skipped_secret_ids"], serde_json::json!(2));
        assert_eq!(json["status"], "online");
        assert_eq!(json["model_ids"], serde_json::json!(["keep"]));
        assert!(json.get("providers").is_none());
        let note = discovery_outcome_note(&outcome);
        assert!(note.event_is("model_fetch_finished"));
        assert_eq!(note.level(), "info");
        assert_eq!(note.payload()["status"], "online");
        assert_eq!(note.payload()["model_count"], 1);
        assert_eq!(note.payload()["skipped_secret_ids"], 2);
        assert!(note.payload().get("models").is_none());

        let failed = ModelLibraryDiscoveryResult {
            status: DiscoveryStatus::Failed,
            model_ids: vec![],
            error: Some("model_fetch_auth".into()),
            ..outcome
        };
        let note = discovery_outcome_note(&failed);
        assert_eq!(note.level(), "warn");
        assert_eq!(note.payload()["reason"], "model_fetch_auth");
        assert!(note.payload().get("models").is_none());
    }

    /// review Important:落库的 models_fetch_error 必须是可本地化的
    /// `model_fetch_*` 码 —— oauth 凭据哨兵不得原样写进库。
    #[test]
    fn oauth_preflight_sentinels_normalize_to_fetch_codes() {
        for (sentinel, expected) in [
            ("oauth_not_logged_in", "model_fetch_oauth_not_logged_in"),
            ("oauth_expired", "model_fetch_oauth_expired"),
            (
                "oauth_refresh_invalid_grant",
                "model_fetch_oauth_reauth_required",
            ),
            (
                "oauth_refresh_rejected",
                "model_fetch_oauth_reauth_required",
            ),
            ("oauth_refresh_failed", "model_fetch_oauth_refresh_failed"),
            (
                "oauth_endpoint_not_allowlisted",
                "model_fetch_oauth_endpoint_not_allowlisted",
            ),
        ] {
            assert_eq!(fetch_error_for_oauth_sentinel(sentinel), expected);
        }
        assert_eq!(
            fetch_error_for_oauth_sentinel("oauth_not_startable"),
            "model_fetch_oauth_unavailable"
        );
        assert!(fetch_error_for_oauth_sentinel("anything-else").starts_with("model_fetch_"));
    }

    #[test]
    fn parse_skips_duplicates_and_rejects_non_data_shapes() {
        assert_eq!(
            parse_models_body(r#"{"data":[]}"#).unwrap_err(),
            "model_fetch_empty"
        );
        // review Minor:重复 id 保留首条并跳过,不再整单失败(整单失败会
        // 触发目录快照回填,把在线发现的其他模型删掉)。
        let models =
            parse_models_body(r#"{"data":[{"id":"same"},{"id":"same"},{"id":"other"}]}"#).unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["same", "other"]
        );
        // 去重在 trim 之后 —— `"x"` 与 `" x"` 是同一个模型,同样跳过。
        let models = parse_models_body(r#"{"data":[{"id":"x"},{"id":" x"}]}"#).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "x");
        for body in [
            "not json",
            "[]",
            "{}",
            r#"{"data":{}}"#,
            r#"{"data":[{}]}"#,
            r#"{"data":[{"id":7}]}"#,
        ] {
            assert_eq!(
                parse_models_body(body).unwrap_err(),
                "model_fetch_invalid_response",
                "body: {body}"
            );
        }
    }

    #[test]
    fn parse_trims_surrounding_whitespace_on_ids() {
        // Minor 5:环绕空白逐字节剥掉后再校验 / 存储(空白-only 仍拒,见
        // parse_rejects_invalid_ids);大小写 / 斜杠不受影响。
        let parsed =
            parse_models_body(r#"{"data":[{"id":"  padded  "},{"id":"\tMixed/Model\n"}]}"#)
                .unwrap();
        let ids: Vec<&str> = parsed.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["padded", "Mixed/Model"]);
        // 长度闸按 trim 后的值算:201 字符 + 环绕空白 = trim 后 201 → 拒;
        // 恰好 200 字符 + 环绕空白 = trim 后 200 → 收。
        let too_long = "x".repeat(201);
        assert_eq!(
            parse_models_body(&format!(r#"{{"data":[{{"id":"  {too_long}  "}}]}}"#)).unwrap_err(),
            "model_fetch_invalid_model_id"
        );
        let exactly_200 = "x".repeat(200);
        assert_eq!(
            parse_models_body(&format!(r#"{{"data":[{{"id":"  {exactly_200}  "}}]}}"#)).unwrap()[0]
                .id,
            exactly_200
        );
    }

    #[test]
    fn parse_enforces_500_model_limit() {
        let ids: Vec<String> = (0..500).map(|n| format!("model-{n}")).collect();
        let body = serde_json::json!({
            "data": ids.iter().map(|id| serde_json::json!({"id": id})).collect::<Vec<_>>()
        })
        .to_string();
        assert_eq!(parse_models_body(&body).unwrap().len(), 500);

        let mut too_many = ids;
        too_many.push("model-500".to_string());
        let body = serde_json::json!({
            "data": too_many.iter().map(|id| serde_json::json!({"id": id})).collect::<Vec<_>>()
        })
        .to_string();
        assert_eq!(
            parse_models_body(&body).unwrap_err(),
            "model_fetch_too_many_models"
        );
    }

    #[test]
    fn parse_rejects_pagination_and_bodies_over_2_mib() {
        assert_eq!(
            parse_models_body(r#"{"data":[{"id":"m"}],"has_more":true}"#).unwrap_err(),
            "model_fetch_paginated"
        );
        assert_eq!(
            parse_models_body(r#"{"data":[{"id":"m"}],"has_more":false}"#).unwrap()[0].id,
            "m"
        );

        let padding = "x".repeat(2 * 1024 * 1024);
        let body = format!(r#"{{"data":[{{"id":"m"}}],"padding":"{padding}"}}"#);
        assert!(body.len() > 2 * 1024 * 1024);
        assert_eq!(
            parse_models_body(&body).unwrap_err(),
            "model_fetch_response_too_large"
        );
    }

    #[test]
    fn models_url_uses_protocol_paths_without_duplicate_v1() {
        // review Minor:bare base_url 与 Chat 客户端同口径补 `/v1` ——
        // vLLM / LM Studio 只服务 `/v1/models`,旧行为会 404。
        for protocol in ["chat", "openai"] {
            assert_eq!(
                models_url("https://example.com", protocol)
                    .unwrap()
                    .as_str(),
                "https://example.com/v1/models"
            );
            assert_eq!(
                models_url("https://example.com/v1/", protocol)
                    .unwrap()
                    .as_str(),
                "https://example.com/v1/models"
            );
            assert_eq!(
                models_url("http://localhost:8000", protocol)
                    .unwrap()
                    .as_str(),
                "http://localhost:8000/v1/models"
            );
        }
        assert_eq!(
            models_url("https://example.com", "anthropic")
                .unwrap()
                .as_str(),
            "https://example.com/v1/models"
        );
        for base in ["https://example.com/v1", "https://example.com/v1/"] {
            assert_eq!(
                models_url(base, "anthropic").unwrap().as_str(),
                "https://example.com/v1/models"
            );
        }
        assert_eq!(
            models_url("https://example.com/proxy", "anthropic")
                .unwrap()
                .as_str(),
            "https://example.com/proxy/v1/models"
        );
    }

    #[test]
    fn models_url_rejects_userinfo_query_fragment_and_invalid_urls() {
        for base in [
            "https://user:pass@example.com",
            "https://@example.com",
            "https://example.com?key=value",
            "https://example.com#fragment",
            "ftp://example.com",
            "not a url",
        ] {
            assert_eq!(
                models_url(base, "openai").unwrap_err(),
                "model_fetch_invalid_base_url",
                "base: {base}"
            );
        }
        assert_eq!(
            models_url("https://example.com", "responses").unwrap_err(),
            "model_fetch_unsupported_protocol"
        );
    }

    #[test]
    fn catalog_provider_lookup_prefers_preset_then_base_url() {
        let mut provider = ModelProvider {
            id: "p_test".to_string(),
            name: "Test".to_string(),
            chat: Some(chat_endpoint("https://api.deepseek.com/v1")),
            anthropic: None,
            openai: None,
            preset_id: Some("deepseek".to_string()),
            models: Vec::new(),
            models_fetched_at: None,
            models_fetch_error: None,
            auth_kind: None,
            legacy_entry_id: None,
            extra_headers: Default::default(),
        };
        assert_eq!(
            catalog_provider_for(&provider).map(|p| p.id.as_str()),
            Some("deepseek"),
            "preset 命中"
        );
        // 无 preset → 按端点反查(自定义 base_url 的供应商也能命中目录条目)。
        provider.preset_id = None;
        assert_eq!(
            catalog_provider_for(&provider).map(|p| p.id.as_str()),
            Some("deepseek"),
            "base_url 反查命中"
        );
        // 端点也不在目录里 → None(查不到留 None,不猜)。
        provider.chat = Some(chat_endpoint("https://not-in-catalog.example/v1"));
        assert!(catalog_provider_for(&provider).is_none());
    }

    /// 2026-10-22 review R4-6:目录反查走 base_url 时要对整份目录逐条
    /// 归一化(内含 `Url::parse`,单次约 200-400 次 URL 解析),而调用点有
    /// 四处(库操作读路径 / 网关状态 / agent 投影 / 在线提交)—— 目录是
    /// **编译期静态**的,同一个 provider 的判定不会变,记忆化后只扫一次。
    ///
    /// 本测试的 provider 用**专属 id 与专属端点**(记忆键含 provider id),
    /// 不会被并行测试的其它 provider 命中 → 扫描计数是确定的。
    #[test]
    fn catalog_provider_lookup_is_memoized_per_provider() {
        let deepseek = kaya_core::catalog::find("deepseek").expect("deepseek 必须在目录里");
        let deepseek_api = deepseek
            .api
            .as_deref()
            .expect("deepseek 必须带 api 端点")
            .to_string();
        let mut provider = ModelProvider {
            id: "p_memoprobe0001".to_string(),
            name: "Memo Probe".to_string(),
            chat: Some(chat_endpoint(&deepseek_api)),
            anthropic: None,
            openai: None,
            preset_id: None,
            models: Vec::new(),
            models_fetched_at: None,
            models_fetch_error: None,
            auth_kind: None,
            legacy_entry_id: None,
            extra_headers: Default::default(),
        };

        reset_catalog_provider_scan_count();
        let first = catalog_provider_for(&provider);
        assert_eq!(catalog_provider_scan_count(), 1, "首次反查必须扫一次目录");
        assert_eq!(first.map(|p| p.id.as_str()), Some("deepseek"));

        // 第二次:同一 provider 的同一判定 —— 记忆命中,**不再扫目录**。
        let second = catalog_provider_for(&provider);
        assert_eq!(
            catalog_provider_scan_count(),
            1,
            "同一 provider 的重复反查不得再扫目录"
        );
        assert_eq!(
            first.map(|p| p.id.as_str()),
            second.map(|p| p.id.as_str()),
            "记忆命中结果必须与直接调用一致"
        );

        // 判定输入变了(用户改了端点)→ 键变 → 重新反查(不得拿过期结果)。
        provider.chat = Some(chat_endpoint("https://not-in-catalog.example/v1"));
        let third = catalog_provider_for(&provider);
        assert_eq!(catalog_provider_scan_count(), 2, "判定输入变了必须重新反查");
        assert!(third.is_none(), "端点不在目录里 → None");
    }

    /// 目录快照兜底(失败提交路径):新增行带目录窗口值与输出上限;既有行
    /// 的 `None` 也顺带回填(**已有值不动**;与在线合并同一口径 —— 元数据
    /// 是否落库不得随一次抓取成败翻转,review I5)。
    fn openai_provider(base_url: &str) -> ModelProvider {
        let mut provider = provider();
        provider.chat = None;
        provider.anthropic = None;
        provider.openai = Some(endpoint(base_url));
        provider
    }

    fn anthropic_provider(base_url: &str) -> ModelProvider {
        let mut provider = provider();
        provider.chat = None;
        provider.openai = None;
        provider.anthropic = Some(endpoint(base_url));
        provider
    }

    async fn fetch_for_test(prepared: &PreparedModelFetch) -> Result<ParsedModels, String> {
        let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        fetch_prepared_models_with_timeout(prepared, std::time::Duration::from_secs(1)).await
    }

    #[tokio::test]
    async fn discovery_returns_online_candidates_without_rewriting_library() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"data":[{"id":"old"},{"id":"new"}]}"#),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut fixture = Fixture::new();
        let mut saved = openai_provider(&format!("{}/v1", server.uri()));
        saved.models = vec![model("keep", "auto")];
        let provider = fixture
            .run(LibraryOp::Upsert {
                provider: Box::new(saved),
                api_key: None,
                clear_api_key: false,
                edit: model_library::ModelProviderEdit::Create,
            })
            .unwrap()
            .remove(0);
        let before = std::fs::read(&fixture.store).unwrap();
        let backup = fixture.store.with_extension("json.bak");
        let backup_before = std::fs::read(&backup).ok();
        let snapshot = model_library::read_editor_snapshot(&fixture.store, &provider.id).unwrap();
        let prepared = prepare_api_key_fetch(&provider, None);
        let result = finish_discovery(
            &fixture.store,
            snapshot,
            &prepared,
            fetch_for_test(&prepared).await,
            &fixture.keys,
        )
        .unwrap();
        assert_eq!(result.model_ids, ["old", "new"]);
        assert_eq!(result.status, DiscoveryStatus::Online);
        assert_eq!(
            fixture
                .current_provider()
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["keep"]
        );
        assert_eq!(std::fs::read(&fixture.store).unwrap(), before);
        assert_eq!(std::fs::read(&backup).ok(), backup_before);
    }

    #[test]
    fn finish_discovery_preserves_snapshot_read_failure_category() {
        let mut fixture = Fixture::new();
        let provider = fixture
            .run(LibraryOp::Upsert {
                provider: Box::new(provider()),
                api_key: None,
                clear_api_key: false,
                edit: model_library::ModelProviderEdit::Create,
            })
            .unwrap()
            .remove(0);
        let snapshot = model_library::read_editor_snapshot(&fixture.store, &provider.id).unwrap();
        let prepared = prepare_api_key_fetch(&provider, None);
        fixture.keys.fail_get = true;
        assert_eq!(
            finish_discovery(
                &fixture.store,
                snapshot,
                &prepared,
                Err("model_fetch_auth".into()),
                &fixture.keys,
            )
            .unwrap_err(),
            "model_fetch_keychain_failed"
        );
    }

    #[tokio::test]
    async fn http_openai_uses_bearer_auth_and_preserves_response_order() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer sk-openai-test"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"data":[{"id":"MiXeD/Model"},{"id":"Second/Model"}]}"#),
            )
            .expect(1)
            .mount(&server)
            .await;
        let prepared = prepare_api_key_fetch(
            &openai_provider(&format!("{}/v1", server.uri())),
            Some("sk-openai-test"),
        );

        let models = fetch_for_test(&prepared).await.unwrap();
        assert_eq!(
            models
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["MiXeD/Model", "Second/Model"]
        );
        server.verify().await;
    }

    #[tokio::test]
    async fn http_openai_without_key_omits_authorization_for_ollama() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"data":[{"id":"llama-local"}]}"#),
            )
            .expect(1)
            .mount(&server)
            .await;
        let prepared =
            prepare_api_key_fetch(&openai_provider(&format!("{}/v1", server.uri())), None);

        assert_eq!(
            fetch_for_test(&prepared).await.unwrap().models[0].id,
            "llama-local"
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].headers.get("authorization").is_none());
        server.verify().await;
    }

    #[tokio::test]
    async fn http_anthropic_uses_required_headers_and_v1_path() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("x-api-key", "sk-anthropic-test"))
            .and(header("anthropic-version", "2023-06-01"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"data":[{"id":"claude-test"}]}"#),
            )
            .expect(1)
            .mount(&server)
            .await;
        let prepared = prepare_api_key_fetch(
            &anthropic_provider(&server.uri()),
            Some("sk-anthropic-test"),
        );

        assert_eq!(
            fetch_for_test(&prepared).await.unwrap().models[0].id,
            "claude-test"
        );
        // anthropic 形态不得额外带 Authorization(placeholder 无 header_absent
        // matcher,请求后直接断言)。
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].headers.get("authorization").is_none());
        server.verify().await;
    }

    /// OAuth 的统一契约是所有协议都用 Authorization Bearer;
    /// anthropic-only 配置不得把 access token 错装进 x-api-key。
    #[tokio::test]
    async fn http_anthropic_oauth_uses_bearer_not_x_api_key() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .and(header("authorization", "Bearer oauth-access-token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"data":[{"id":"kimi-test"}]}"#),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut oauth = anthropic_provider(&server.uri());
        oauth.auth_kind = Some("oauth".to_string());
        let prepared = prepare_model_fetch(&oauth, None, Some("oauth-access-token"));

        assert_eq!(
            fetch_for_test(&prepared).await.unwrap().models[0].id,
            "kimi-test"
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].headers.get("x-api-key").is_none());
        server.verify().await;
    }

    #[tokio::test]
    async fn anthropic_without_key_fails_without_network() {
        let server = wiremock::MockServer::start().await;
        let without_key = prepare_api_key_fetch(&anthropic_provider(&server.uri()), None);
        assert_eq!(
            fetch_for_test(&without_key).await.unwrap_err(),
            "model_fetch_missing_key"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    async fn assert_remote_without_key_fails_before_network(provider: ModelProvider) {
        let prepared = prepare_api_key_fetch(&provider, None);
        assert_eq!(
            prepared.preflight_error.as_deref(),
            Some("model_fetch_missing_key")
        );
        assert_eq!(
            fetch_for_test(&prepared).await.unwrap_err(),
            "model_fetch_missing_key"
        );
    }

    #[tokio::test]
    async fn remote_chat_without_key_fails_preflight_before_network() {
        let mut chat = provider();
        chat.chat = Some(chat_endpoint("https://remote.example.com/v1"));
        chat.openai = None;
        chat.anthropic = None;
        assert_remote_without_key_fails_before_network(chat).await;
    }

    #[tokio::test]
    async fn remote_openai_without_key_fails_preflight_before_network() {
        assert_remote_without_key_fails_before_network(openai_provider(
            "https://remote.example.com/v1",
        ))
        .await;
    }

    /// Phase 3 Task 5:oauth provider 不再一律拒绝 —— 调用方解析出的
    /// access token 走与 api_key 同一条 Bearer 注入路径(此处用 openai
    /// 协议切片;anthropic + oauth 组合不在当前目录里)。非 api_key /
    /// 非 oauth 的 auth_kind 仍 fail-closed。
    #[tokio::test]
    async fn oauth_provider_fetches_with_bearer_and_unknown_auth_kind_rejected() {
        let server = wiremock::MockServer::start().await;
        let mut oauth = openai_provider(&format!("{}/v1", server.uri()));
        oauth.auth_kind = Some("oauth".to_string());
        let prepared = prepare_api_key_fetch(&oauth, Some("oauth-access-token"));
        assert!(
            prepared.preflight_error.is_none(),
            "oauth 预检不得再拒绝: {:?}",
            prepared.preflight_error
        );
        assert_eq!(prepared.probed_protocol, Some("openai"));

        // 未 mock 的请求返回 404 → 固定错误码(证明请求确实发出,且 token
        // 不在错误文本里)。
        let error = fetch_for_test(&prepared).await.unwrap_err();
        assert_eq!(error, "model_fetch_http_status");
        assert!(!error.contains("oauth-access-token"));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "预检通过后必须真发请求");
        assert_eq!(
            requests[0]
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer oauth-access-token")
        );

        // 未知 auth_kind(未来新增枚举值)仍 fail-closed。
        let mut unknown = openai_provider(&format!("{}/v1", server.uri()));
        unknown.auth_kind = Some("mutual_tls".to_string());
        let prepared = prepare_api_key_fetch(&unknown, Some("irrelevant"));
        assert_eq!(
            prepared.preflight_error.as_deref(),
            Some("model_fetch_auth_unsupported")
        );
    }

    #[tokio::test]
    async fn http_auth_timeout_invalid_oversized_and_paginated_map_to_fixed_errors() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for status in [401, 403] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(
                    ResponseTemplate::new(status).set_body_string("response-body-must-not-leak"),
                )
                .mount(&server)
                .await;
            let prepared = prepare_api_key_fetch(
                &openai_provider(&format!("{}/v1", server.uri())),
                Some("sk-auth-test"),
            );
            let error = fetch_for_test(&prepared).await.unwrap_err();
            assert_eq!(error, "model_fetch_auth", "HTTP {status}");
            assert!(!error.contains("response-body-must-not-leak"));
        }

        let timeout_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"data":[{"id":"late"}]}"#)
                    .set_delay(std::time::Duration::from_millis(500)),
            )
            .mount(&timeout_server)
            .await;
        let timeout_request = prepare_api_key_fetch(
            &openai_provider(&format!("{}/v1", timeout_server.uri())),
            None,
        );
        assert_eq!(
            {
                let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
                fetch_prepared_models_with_timeout(
                    &timeout_request,
                    std::time::Duration::from_millis(50),
                )
                .await
            }
            .unwrap_err(),
            "model_fetch_timeout"
        );

        for (body, expected) in [
            ("not json", "model_fetch_invalid_response"),
            (
                r#"{"data":[{"id":"m"}],"has_more":true}"#,
                "model_fetch_paginated",
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let prepared =
                prepare_api_key_fetch(&openai_provider(&format!("{}/v1", server.uri())), None);
            assert_eq!(fetch_for_test(&prepared).await.unwrap_err(), expected);
        }

        let oversized_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("x".repeat(2 * 1024 * 1024 + 1)),
            )
            .mount(&oversized_server)
            .await;
        let oversized = prepare_api_key_fetch(
            &openai_provider(&format!("{}/v1", oversized_server.uri())),
            None,
        );
        assert_eq!(
            fetch_for_test(&oversized).await.unwrap_err(),
            "model_fetch_response_too_large"
        );
    }

    #[tokio::test]
    async fn http_streaming_limit_does_not_wait_for_full_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\n\r\n",
                )
                .await;
            let payload = vec![b'x'; 64 * 1024];
            for _ in 0..48 {
                let _ = socket
                    .write_all(format!("{:x}\r\n", payload.len()).as_bytes())
                    .await;
                let _ = socket.write_all(&payload).await;
                let _ = socket.write_all(b"\r\n").await;
            }
            // 不写 chunked 终止符:有界读取必须在 2 MiB 处返回,而不是等完整 body。
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        });
        let prepared =
            prepare_api_key_fetch(&openai_provider(&format!("http://{address}/v1")), None);

        let error = fetch_for_test(&prepared).await.unwrap_err();
        assert_eq!(error, "model_fetch_response_too_large");
        server.abort();
    }

    #[tokio::test]
    async fn singleflight_rejects_same_provider_and_releases_after_failure() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        let provider_id = "p_singleflight";
        let prepared =
            prepare_api_key_fetch(&openai_provider(&format!("{}/v1", server.uri())), None);
        let error = {
            let _permit = ModelFetchPermit::acquire(provider_id).unwrap();
            assert_eq!(
                ModelFetchPermit::acquire(provider_id).err().as_deref(),
                Some("model_fetch_busy")
            );
            let other = ModelFetchPermit::acquire("p_other_provider").unwrap();
            drop(other);
            fetch_for_test(&prepared).await.unwrap_err()
        };
        assert_eq!(error, "model_fetch_invalid_response");
        assert!(ModelFetchPermit::acquire(provider_id).is_ok());
    }

    #[test]
    fn prepare_selects_chat_then_openai_then_anthropic_skipping_disabled() {
        // 探测协议优先级 chat → openai → anthropic(启用切片;停用视同缺席),
        // 与 usage_probe 的端点优先级同口径。
        let mut provider = provider();
        let prepared = prepare_api_key_fetch(&provider, Some("sk-any"));
        assert_eq!(prepared.probed_protocol, Some("chat"));
        assert_eq!(
            prepared.url.as_ref().unwrap().as_str(),
            "https://chat.example.com/v1/models"
        );

        provider.chat.as_mut().unwrap().enabled = false;
        let prepared = prepare_api_key_fetch(&provider, Some("sk-any"));
        assert_eq!(prepared.probed_protocol, Some("openai"));

        provider.openai.as_mut().unwrap().enabled = false;
        let prepared = prepare_api_key_fetch(&provider, Some("sk-any"));
        assert_eq!(prepared.probed_protocol, Some("anthropic"));
        assert_eq!(
            prepared.url.as_ref().unwrap().as_str(),
            "https://anthropic.example.com/v1/models"
        );

        provider.anthropic = None;
        let prepared = prepare_api_key_fetch(&provider, Some("sk-any"));
        assert_eq!(
            prepared.preflight_error.as_deref(),
            Some("model_fetch_no_endpoint")
        );
    }

    #[tokio::test]
    async fn http_redirect_is_not_followed() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/elsewhere"))
            .expect(1)
            .mount(&server)
            .await;
        let prepared = prepare_api_key_fetch(
            &openai_provider(&format!("{}/v1", server.uri())),
            Some("sk-redirect-test"),
        );

        assert_eq!(
            fetch_for_test(&prepared).await.unwrap_err(),
            "model_fetch_http_status"
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1, "禁 redirect:不得跟随 Location 再发请求");
        server.verify().await;
    }

    #[test]
    fn discovery_rejects_changed_revision_and_deleted_provider() {
        let (mut fixture, provider) = seeded_fixture();
        let initial = model_library::read_editor_snapshot(&fixture.store, &provider.id).unwrap();
        let revision = initial.revision.clone();
        let prepared = prepare_api_key_fetch(&provider, Some("initial-secret-key"));
        let mut changed = provider.clone();
        changed.name = "Renamed".into();
        fixture
            .run(LibraryOp::Upsert {
                provider: Box::new(changed),
                api_key: None,
                clear_api_key: false,
                edit: model_library::ModelProviderEdit::Update {
                    expected_revision: revision,
                    restore_model_ids: vec![],
                },
            })
            .unwrap();
        assert_eq!(
            finish_discovery(
                &fixture.store,
                initial,
                &prepared,
                Err("model_fetch_auth".into()),
                &fixture.keys
            )
            .unwrap_err(),
            "model_fetch_stale"
        );
        let current = model_library::read_editor_snapshot(&fixture.store, &provider.id).unwrap();
        fixture
            .run(LibraryOp::Delete {
                id: provider.id,
                expected_revision: current.revision.clone(),
            })
            .unwrap();
        assert_eq!(
            finish_discovery(
                &fixture.store,
                current,
                &prepared,
                Err("model_fetch_auth".into()),
                &fixture.keys
            )
            .unwrap_err(),
            "model_fetch_stale"
        );
    }

    #[test]
    fn discovery_requires_actual_refreshed_oauth_bearer_and_rejects_logout() {
        let mut fixture = Fixture::new();
        let mut oauth = provider();
        kimi_oauth_endpoints(&mut oauth);
        oauth.preset_id = Some("kimi-code-plan-cn".into());
        oauth.auth_kind = Some("oauth".into());
        let id = oauth.id.clone();
        fixture
            .run(LibraryOp::Upsert {
                provider: Box::new(oauth),
                api_key: None,
                clear_api_key: false,
                edit: model_library::ModelProviderEdit::Create,
            })
            .unwrap();
        fixture
            .keys
            .oauth_values
            .insert(id.clone(), "before-refresh".into());
        let read = || model_library::read_editor_snapshot(&fixture.store, &id).unwrap();
        let prepared = prepare_model_fetch(
            &read().provider,
            Some("before-refresh"),
            Some("actually-used"),
        );
        assert_eq!(
            finish_discovery(
                &fixture.store,
                read(),
                &prepared,
                Ok(parse_models_body(r#"{"data":[{"id":"new"}]}"#).unwrap()),
                &fixture.keys
            )
            .unwrap_err(),
            "model_fetch_stale"
        );
        fixture
            .keys
            .oauth_values
            .insert(id.clone(), "actually-used".into());
        let before = std::fs::read(&fixture.store).unwrap();
        let read = || model_library::read_editor_snapshot(&fixture.store, &id).unwrap();
        assert_eq!(
            finish_discovery(
                &fixture.store,
                read(),
                &prepared,
                Err("model_fetch_auth".into()),
                &fixture.keys
            )
            .unwrap()
            .status,
            DiscoveryStatus::Failed
        );
        fixture.keys.oauth_values.remove(&id);
        assert_eq!(
            finish_discovery(
                &fixture.store,
                read(),
                &prepared,
                Err("model_fetch_auth".into()),
                &fixture.keys
            )
            .unwrap_err(),
            "model_fetch_stale"
        );
        assert_eq!(std::fs::read(&fixture.store).unwrap(), before);
    }

    #[tokio::test]
    async fn chatgpt_discovery_is_static_only_and_preserves_library() {
        let mut fixture = Fixture::new();
        let mut p = provider();
        p.preset_id = Some("openai-chatgpt".into());
        p.auth_kind = Some("oauth".into());
        let id = p.id.clone();
        fixture
            .run(LibraryOp::Upsert {
                provider: Box::new(p),
                api_key: None,
                clear_api_key: false,
                edit: model_library::ModelProviderEdit::Create,
            })
            .unwrap();
        let before = std::fs::read(&fixture.store).unwrap();
        let (snapshot, credential) =
            prepare_provider_and_credentials(&fixture.store, &id, &fixture.keys).unwrap();
        assert!(credential.is_none());
        let prepared = prepare_model_fetch(&snapshot.provider, None, None);
        let fetched = fetch_for_test(&prepared).await;
        assert_eq!(fetched.unwrap_err(), STATIC_CATALOG_ONLY_SENTINEL);
        let result = finish_discovery(
            &fixture.store,
            snapshot,
            &prepared,
            Err(STATIC_CATALOG_ONLY_SENTINEL.into()),
            &fixture.keys,
        )
        .unwrap();
        assert_eq!(result.status, DiscoveryStatus::StaticOnly);
        assert!(result.model_ids.is_empty());
        assert_eq!(std::fs::read(&fixture.store).unwrap(), before);
    }
}
