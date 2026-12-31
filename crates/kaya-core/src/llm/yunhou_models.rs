// crates/kaya-core/src/llm/yunhou_models.rs
//
// GET /chat/models —— 内置模型目录拉取(model picker,2026-09-28;
// 内置模型目录接口契约)。
//
// 契约(§2.1):
//   - 认证与 POST /chat 相同(Authorization: Bearer <登录 JWT>);
//   - 普通 JSON 端点(非 SSE),envelope { code, data: { models: [...] } };
//   - 200:目录 ∩ 当前用户套餐 plans.chat_models(不同套餐列表不同,
//     套餐变更后会变 —— 不能当静态常量缓存);
//   - 401 未登录/token 失效;403 无有效订阅(legacy 口径);
//   - 404 服务端 chat 未启用 → 功能不可用,前端隐藏选择器。
//
// 限流(E4):/chat/models 与 /chat 共用同一个限流桶(10/s burst 20,
// 超限 429)—— 本模块只提供一次性拉取,**缓存与退避是调用方职责**
// (前端 chatModels.ts:登录态内 TTL 缓存 + 失败指数退避,禁止轮询)。
//
// 契约预警(E6 / R7 gateway facade):当前线上无计费账号走 legacy 路径
// 返回 403;若 inference-gateway 接管 /chat,同一会变成「200 + 空数组」。
// 本模块如实上报两种形态(Forbidden / 空 Vec),「隐藏选择器」的判定在
// 前端收敛成一个 predicate(chatModels.ts::pickerHidden),gateway 切换
// 时只需改那一处口径。

use std::collections::HashSet;
use std::time::Duration;

use serde::Deserialize;

use crate::llm::scrub::{scrub_text, ScrubLevel};
use crate::net::proxy::SendGate;
use crate::net::proxy_reqwest::{send_with_authority, GuardedSendError};

pub const MAX_BUILTIN_MODEL_ID_LEN: usize = 128;
const MAX_BUILTIN_DISPLAY_NAME_LEN: usize = 128;
const MAX_BUILTIN_PROVIDER_LEN: usize = 64;
const OPAQUE_TOKEN_MIN_LEN: usize = 32;

const SECRET_LIKE_PREFIXES: &[&str] = &[
    "sk-",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "pk_live_",
    "kayacp_",
    "kayagw_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "AKIA",
    "ASIA",
    "AIza",
    "LTAI",
    "ya29.",
    "eyJ",
    "hf_",
    "r8_",
    "npm_",
    "pypi-",
    "SG.",
    "sq0atp-",
    "sq0csp-",
    "dckr_pat_",
    "tvly-",
    "AGE-SECRET-KEY-1",
    "-----BEGIN",
];

const SECRET_LIKE_PREFIXES_CASELESS: &[&str] = &[
    "accountkey=",
    "authorization:",
    "bearer ",
    "basic ",
    "token_",
    "token-",
    "secret_",
    "secret-",
    "api_key=",
    "api-key=",
    "apikey=",
    "access_token=",
    "refresh_token=",
];

fn starts_with_caseless(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn looks_like_jwt_three_segments(s: &str) -> bool {
    let mut parts = s.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let b64url = |seg: &str| {
        seg.len() >= 4
            && seg
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    };
    a.starts_with("eyJ") && b64url(a) && b64url(b) && !c.is_empty() && b64url(c)
}

fn looks_like_twilio_or_telegram_secret(s: &str) -> bool {
    if let Some(rest) = s.strip_prefix("SK") {
        if rest.len() == 32 && rest.chars().all(|c| c.is_ascii_hexdigit()) {
            return true;
        }
    }
    if let Some((digits, token)) = s.split_once(':') {
        if digits.len() >= 6
            && digits.chars().all(|c| c.is_ascii_digit())
            && token.len() >= 30
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return true;
        }
    }
    false
}

fn has_mid_subpart_case_or_digit_flip(part: &str) -> bool {
    let bytes = part.as_bytes();
    for idx in 1..bytes.len() {
        if bytes[idx - 1].is_ascii_lowercase() && bytes[idx].is_ascii_uppercase() {
            return true;
        }
    }
    for idx in 2..bytes.len() {
        if bytes[idx - 2].is_ascii_digit()
            && bytes[idx - 1].is_ascii_alphabetic()
            && bytes[idx].is_ascii_digit()
        {
            return true;
        }
    }
    false
}

fn looks_like_opaque_token_segment(seg: &str) -> bool {
    if seg.len() >= 24 && seg.chars().all(|c| c.is_ascii_alphanumeric()) {
        return true;
    }
    let parts: Vec<&str> = seg.split(['-', '_']).collect();
    if parts
        .iter()
        .any(|p| p.len() >= 24 && p.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        return true;
    }
    if seg.len() >= OPAQUE_TOKEN_MIN_LEN
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        let mut random_case_parts = 0usize;
        let mut mixed_alnum_long_parts = 0usize;
        for p in &parts {
            if has_mid_subpart_case_or_digit_flip(p) {
                random_case_parts += 1;
            }
            if p.len() >= 8
                && p.chars().any(|c| c.is_ascii_alphabetic())
                && p.chars().any(|c| c.is_ascii_digit())
            {
                mixed_alnum_long_parts += 1;
            }
        }
        if random_case_parts >= 2
            || (random_case_parts >= 1 && seg.contains('_'))
            || mixed_alnum_long_parts >= 2
            || (seg.contains('_') && parts.iter().any(|p| p.len() >= 16))
        {
            return true;
        }
    }
    false
}

fn has_embedded_secret_prefix_at_delimiter(value: &str) -> bool {
    let bytes = value.as_bytes();
    for (idx, _) in value.char_indices() {
        if idx > 0
            && !matches!(
                bytes[idx - 1],
                b':' | b'/' | b'@' | b'.' | b'-' | b'_' | b' '
            )
        {
            continue;
        }
        let sub = &value[idx..];
        if SECRET_LIKE_PREFIXES.iter().any(|p| sub.starts_with(p))
            || SECRET_LIKE_PREFIXES_CASELESS
                .iter()
                .any(|p| starts_with_caseless(sub, p))
            || looks_like_jwt_three_segments(sub)
            || looks_like_twilio_or_telegram_secret(sub)
        {
            return true;
        }
    }
    false
}

fn segment_looks_like_secret(seg: &str) -> bool {
    if seg.is_empty() {
        return false;
    }
    if SECRET_LIKE_PREFIXES.iter().any(|p| seg.starts_with(p))
        || SECRET_LIKE_PREFIXES_CASELESS
            .iter()
            .any(|p| starts_with_caseless(seg, p))
        || looks_like_jwt_three_segments(seg)
        || looks_like_twilio_or_telegram_secret(seg)
    {
        return true;
    }
    looks_like_opaque_token_segment(seg)
}

fn text_contains_secret_pattern(value: &str) -> bool {
    let scrubbed = scrub_text(value, ScrubLevel::Balanced);
    if scrubbed
        .redactions
        .iter()
        .any(|r| match r.category.as_str() {
            "entropy-string" => false,
            "url-credentials" => value.contains("://"),
            _ => true,
        })
    {
        return true;
    }
    if segment_looks_like_secret(value) || has_embedded_secret_prefix_at_delimiter(value) {
        return true;
    }
    value
        .split([':', '/', '@', ' '])
        .any(segment_looks_like_secret)
        || value
            .split([':', '/', '@', '.', ' '])
            .any(segment_looks_like_secret)
}

/// 校验非空内置逻辑模型 ID：必须为无首尾空白的受限 ASCII 标识（1..=128，首字符为 ASCII 字母数字，
/// 仅允许 `[A-Za-z0-9._:/@-]`，不含空白、控制字符、`..`、`//`、URL scheme 或查询参数），
/// 且自身、各分隔段及嵌入式子串均不命中凭据/JWT/含 `_-` 的 URL-safe 不透明长 token 形态（与前端 `isValidBuiltinModelId` 同构）。
pub fn is_valid_builtin_model_id(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > MAX_BUILTIN_MODEL_ID_LEN
        || raw != raw.trim()
        || raw.contains("://")
        || raw.contains("..")
        || raw.contains("//")
        || !raw.as_bytes()[0].is_ascii_alphanumeric()
    {
        return false;
    }
    if !raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/' | '@'))
    {
        return false;
    }
    !text_contains_secret_pattern(raw)
}

fn sanitize_builtin_display_name(raw: &str, fallback_id: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_BUILTIN_DISPLAY_NAME_LEN
        || trimmed.chars().any(char::is_control)
        || text_contains_secret_pattern(trimmed)
    {
        fallback_id.to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_builtin_provider_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_BUILTIN_PROVIDER_LEN
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        || text_contains_secret_pattern(trimmed)
    {
        String::new()
    } else {
        trimmed.to_string()
    }
}

/// 目录条目(§2.1 字段表)。`display_name` 服务端兜底为空时等于 id,
/// 客户端可直接使用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatModelInfo {
    /// 逻辑模型 id(≤64 字符)—— POST /chat 的 `model` 字段就传它;
    /// 本地持久化用户选择也存它(不是 display_name)。
    pub id: String,
    pub display_name: String,
    pub provider: String,
    /// 全列表至多一个 true(服务端默认模型)。
    pub is_default: bool,
    /// 服务端声明的多模态图片支持（缺省 None 表示旧服务端未下发，由前端回退本地目录/LiteLLM）。
    pub supports_vision: Option<bool>,
    /// 服务端声明的深度思考支持（缺省 None 时按默认支持处理）。
    pub supports_reasoning: Option<bool>,
    /// 服务端声明的上下文窗口 token 上限（>0 时有效）。
    pub context_window: Option<u32>,
    /// 服务端声明的单次输出 token 上限（>0 时有效）。
    pub max_output_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatModelsError {
    /// 401:未登录 / token 失效(调用方已按惯例 force-refresh 重放一次
    /// 后仍 401)。走现有登录态处理。
    Unauthorized,
    /// 403:无有效订阅 / 订阅过期 / 套餐不含本 app(legacy 口径,E6)。
    Forbidden,
    /// 404:服务端 chat 未启用(目录为空配置)→ 功能不可用,隐藏选择器。
    NotEnabled,
    /// 429:与 /chat 共用限流桶超限。带 Retry-After 秒数(若有)。
    RateLimited(Option<Duration>),
    /// 传输层失败 / 5xx / 响应体解析失败。调用方按指数退避重试。
    Network(String),
    /// 首次提交传输前的授权复核拒绝(账号 / 登录 / 环境 / 付费代际已经变化)。
    AuthorizationRevoked,
}

impl std::fmt::Display for ChatModelsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChatModelsError::Unauthorized => write!(f, "unauthorized"),
            ChatModelsError::Forbidden => write!(f, "forbidden"),
            ChatModelsError::NotEnabled => write!(f, "not enabled"),
            ChatModelsError::RateLimited(_) => write!(f, "rate limited"),
            ChatModelsError::Network(m) => write!(f, "network: {m}"),
            ChatModelsError::AuthorizationRevoked => write!(f, "authorization revoked"),
        }
    }
}

impl std::error::Error for ChatModelsError {}

// ─── wire types ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ModelsEnvelope {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    data: Option<ModelsData>,
}

#[derive(Deserialize)]
struct ModelsData {
    #[serde(default)]
    models: Vec<ModelEntryWire>,
}

#[derive(Deserialize, Default)]
struct ModelCapabilitiesWire {
    #[serde(default)]
    supports_vision: Option<bool>,
    #[serde(default)]
    vision: Option<bool>,
    #[serde(default)]
    supports_images: Option<bool>,
    #[serde(default)]
    images: Option<bool>,
    #[serde(default)]
    input_modalities: Option<Vec<String>>,
    #[serde(default)]
    supports_reasoning: Option<bool>,
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default)]
    supports_thinking: Option<bool>,
    #[serde(default)]
    thinking: Option<bool>,
    #[serde(default)]
    context_window: Option<u32>,
    #[serde(default)]
    context_tokens: Option<u32>,
    #[serde(default)]
    max_output_tokens: Option<u32>,
}

#[derive(Deserialize, Default)]
struct ModelModalitiesWire {
    #[serde(default)]
    input: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ModelEntryWire {
    id: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    default: bool,
    #[serde(default)]
    supports_vision: Option<bool>,
    #[serde(default)]
    vision: Option<bool>,
    #[serde(default)]
    supports_images: Option<bool>,
    #[serde(default)]
    input_modalities: Option<Vec<String>>,
    #[serde(default)]
    supports_reasoning: Option<bool>,
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default)]
    supports_thinking: Option<bool>,
    #[serde(default)]
    thinking: Option<bool>,
    #[serde(default)]
    context_window: Option<u32>,
    #[serde(default)]
    context_tokens: Option<u32>,
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    capabilities: Option<ModelCapabilitiesWire>,
    #[serde(default)]
    modalities: Option<ModelModalitiesWire>,
}

fn pick_non_empty_modalities<'a>(
    candidates: [Option<&'a Vec<String>>; 3],
) -> Option<&'a Vec<String>> {
    candidates
        .into_iter()
        .flatten()
        .find(|mods| !mods.is_empty())
}

impl ModelEntryWire {
    fn resolved_supports_vision(&self) -> Option<bool> {
        if let Some(v) = self
            .supports_vision
            .or(self.supports_images)
            .or(self.vision)
            .or_else(|| {
                self.capabilities.as_ref().and_then(|c| {
                    c.supports_vision
                        .or(c.vision)
                        .or(c.supports_images)
                        .or(c.images)
                })
            })
        {
            return Some(v);
        }
        pick_non_empty_modalities([
            self.input_modalities.as_ref(),
            self.capabilities
                .as_ref()
                .and_then(|c| c.input_modalities.as_ref()),
            self.modalities.as_ref().and_then(|m| m.input.as_ref()),
        ])
        .map(|mods| mods.iter().any(|m| m.eq_ignore_ascii_case("image")))
    }

    fn resolved_supports_reasoning(&self) -> Option<bool> {
        self.supports_reasoning
            .or(self.supports_thinking)
            .or(self.reasoning)
            .or(self.thinking)
            .or_else(|| {
                self.capabilities.as_ref().and_then(|c| {
                    c.supports_reasoning
                        .or(c.reasoning)
                        .or(c.supports_thinking)
                        .or(c.thinking)
                })
            })
    }

    fn resolved_context_window(&self) -> Option<u32> {
        self.context_window
            .filter(|&v| v > 0)
            .or_else(|| self.context_tokens.filter(|&v| v > 0))
            .or_else(|| {
                self.capabilities.as_ref().and_then(|c| {
                    c.context_window
                        .filter(|&v| v > 0)
                        .or_else(|| c.context_tokens.filter(|&v| v > 0))
                })
            })
    }

    fn resolved_max_output_tokens(&self) -> Option<u32> {
        self.max_output_tokens.filter(|&v| v > 0).or_else(|| {
            self.capabilities
                .as_ref()
                .and_then(|c| c.max_output_tokens.filter(|&v| v > 0))
        })
    }
}

fn chat_models_request(
    client: &reqwest::Client,
    base_url: &str,
    access_token: &str,
) -> reqwest::RequestBuilder {
    client
        .get(format!("{}/chat/models", base_url.trim_end_matches('/')))
        .bearer_auth(access_token)
        .timeout(Duration::from_secs(20))
}

async fn parse_chat_models_response(
    resp: reqwest::Response,
) -> Result<Vec<ChatModelInfo>, ChatModelsError> {
    let status = resp.status().as_u16();
    match status {
        401 => return Err(ChatModelsError::Unauthorized),
        403 => return Err(ChatModelsError::Forbidden),
        404 => return Err(ChatModelsError::NotEnabled),
        429 => {
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            return Err(ChatModelsError::RateLimited(retry_after));
        }
        s if !(200..300).contains(&s) => {
            return Err(ChatModelsError::Network(format!("chat/models HTTP {s}")));
        }
        _ => {}
    }

    let envelope = resp
        .json::<ModelsEnvelope>()
        .await
        .map_err(|e| ChatModelsError::Network(format!("chat/models malformed body: {e}")))?;
    if envelope.code != 0 {
        return Err(ChatModelsError::Network(format!(
            "chat/models envelope code={}",
            envelope.code
        )));
    }
    let mut seen = HashSet::new();
    let models = envelope
        .data
        .map(|d| d.models)
        .unwrap_or_default()
        .into_iter()
        // 服务端兜底 display_name 为空时等于 id(§2.1);防御:空 id、控制符、
        // 超长或疑似凭据/JWT/不透明 token 形态条目一律在目录解析边界丢弃，
        // 不回显原值、不进入 WebView / localStorage / 网关路由与用量日志。
        .filter_map(|m| {
            let id = m.id.trim().to_string();
            if !is_valid_builtin_model_id(&id) || !seen.insert(id.clone()) {
                return None;
            }
            let supports_vision = m.resolved_supports_vision();
            let supports_reasoning = m.resolved_supports_reasoning();
            let context_window = m.resolved_context_window();
            let max_output_tokens = m.resolved_max_output_tokens();
            let display_name = sanitize_builtin_display_name(&m.display_name, &id);
            let provider = sanitize_builtin_provider_label(&m.provider);
            Some(ChatModelInfo {
                display_name,
                id,
                provider,
                is_default: m.default,
                supports_vision,
                supports_reasoning,
                context_window,
                max_output_tokens,
            })
        })
        .collect();
    Ok(models)
}

/// 仅保留给离线解析测试的裸客户端入口。生产 `chat_models_list` 必须使用
/// [`fetch_chat_models_with_authority`](fetch_chat_models_with_authority),
/// 它在首次提交传输时复核授权与代理代次,不能回退到本函数。
#[cfg(test)]
pub async fn fetch_chat_models(
    client: &reqwest::Client,
    base_url: &str,
    access_token: &str,
) -> Result<Vec<ChatModelInfo>, ChatModelsError> {
    let resp = chat_models_request(client, base_url, access_token)
        .send()
        .await
        .map_err(|e| ChatModelsError::Network(format!("chat/models request failed: {e}")))?;
    parse_chat_models_response(resp).await
}

/// 与 [`fetch_chat_models`] 相同,但在首次提交传输时一并复核调用方授权与
/// 代理运行代际。授权拒绝或代际变化时请求不会交给 reqwest 的首个 poll。
///
/// `proxy_generation` 必须取自构造 `client` 的
/// [`crate::net::proxy_reqwest::build_reqwest12_with_generation`]。
pub async fn fetch_chat_models_with_authority(
    client: &reqwest::Client,
    base_url: &str,
    access_token: &str,
    proxy_generation: u64,
    authority: &SendGate,
) -> Result<Vec<ChatModelInfo>, ChatModelsError> {
    let request = chat_models_request(client, base_url, access_token);
    let resp = send_with_authority(request, proxy_generation, Some(authority))
        .await
        .map_err(|err| match err {
            GuardedSendError::Authorization => ChatModelsError::AuthorizationRevoked,
            GuardedSendError::ProxyChanged => {
                ChatModelsError::Network("chat/models request failed: proxy changed".into())
            }
            GuardedSendError::Transport(e) => {
                ChatModelsError::Network(format!("chat/models request failed: {e}"))
            }
        })?;
    parse_chat_models_response(resp).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("static client build")
    }

    #[tokio::test]
    async fn parses_models_envelope() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/chat/models"))
            .and(header("authorization", "Bearer tok_test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "models": [
                        { "id": "deepseek-v4-flash", "display_name": "DeepSeek V4 Flash", "provider": "deepseek", "default": true },
                        { "id": "kimi-k2", "display_name": "Kimi K2", "provider": "moonshot", "default": false }
                    ]
                }
            })))
            .mount(&server)
            .await;
        let models = fetch_chat_models(&client(), &server.uri(), "tok_test")
            .await
            .expect("must parse");
        assert_eq!(
            models,
            vec![
                ChatModelInfo {
                    id: "deepseek-v4-flash".into(),
                    display_name: "DeepSeek V4 Flash".into(),
                    provider: "deepseek".into(),
                    is_default: true,
                    supports_vision: None,
                    supports_reasoning: None,
                    context_window: None,
                    max_output_tokens: None,
                },
                ChatModelInfo {
                    id: "kimi-k2".into(),
                    display_name: "Kimi K2".into(),
                    provider: "moonshot".into(),
                    is_default: false,
                    supports_vision: None,
                    supports_reasoning: None,
                    context_window: None,
                    max_output_tokens: None,
                },
            ]
        );
    }

    #[tokio::test]
    async fn parses_capability_metadata_from_legacy_and_gateway_shapes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/chat/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "models": [
                        {
                            "id": "vision-model",
                            "display_name": "Vision Model",
                            "provider": "openai",
                            "default": true,
                            "input_modalities": ["text", "image"],
                            "supports_vision": true,
                            "supports_reasoning": false,
                            "context_window": 128000,
                            "max_output_tokens": 16384
                        },
                        {
                            "id": "gateway-compat",
                            "display_name": "Gateway Compat",
                            "provider": "deepseek",
                            "default": false,
                            "input_modalities": ["text"],
                            "supports_thinking": true,
                            "context_tokens": 64000,
                            "max_output_tokens": 0
                        }
                    ]
                }
            })))
            .mount(&server)
            .await;
        let models = fetch_chat_models(&client(), &server.uri(), "tok")
            .await
            .expect("must parse capability metadata");
        assert_eq!(
            models,
            vec![
                ChatModelInfo {
                    id: "vision-model".into(),
                    display_name: "Vision Model".into(),
                    provider: "openai".into(),
                    is_default: true,
                    supports_vision: Some(true),
                    supports_reasoning: Some(false),
                    context_window: Some(128000),
                    max_output_tokens: Some(16384),
                },
                ChatModelInfo {
                    id: "gateway-compat".into(),
                    display_name: "Gateway Compat".into(),
                    provider: "deepseek".into(),
                    is_default: false,
                    supports_vision: Some(false),
                    supports_reasoning: Some(true),
                    context_window: Some(64000),
                    max_output_tokens: None,
                },
            ]
        );
    }

    #[tokio::test]
    async fn parses_nested_capabilities_and_modalities_shapes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/chat/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "models": [
                        {
                            "id": "top-vision",
                            "display_name": "Top Vision",
                            "provider": "openai",
                            "default": true,
                            "vision": true
                        },
                        {
                            "id": "nested-caps",
                            "display_name": "Nested Caps",
                            "provider": "moonshot",
                            "default": false,
                            "capabilities": {
                                "vision": true,
                                "reasoning": false,
                                "context_window": 131072,
                                "max_output_tokens": 16384
                            }
                        },
                        {
                            "id": "modalities-img",
                            "display_name": "Modalities Img",
                            "provider": "qwen",
                            "default": false,
                            "modalities": { "input": ["text", "image"] }
                        },
                        {
                            "id": "modalities-txt",
                            "display_name": "Modalities Txt",
                            "provider": "deepseek",
                            "default": false,
                            "modalities": { "input": ["text"] }
                        }
                    ]
                }
            })))
            .mount(&server)
            .await;
        let models = fetch_chat_models(&client(), &server.uri(), "tok")
            .await
            .expect("must parse nested capability shapes");
        assert_eq!(
            models,
            vec![
                ChatModelInfo {
                    id: "top-vision".into(),
                    display_name: "Top Vision".into(),
                    provider: "openai".into(),
                    is_default: true,
                    supports_vision: Some(true),
                    supports_reasoning: None,
                    context_window: None,
                    max_output_tokens: None,
                },
                ChatModelInfo {
                    id: "nested-caps".into(),
                    display_name: "Nested Caps".into(),
                    provider: "moonshot".into(),
                    is_default: false,
                    supports_vision: Some(true),
                    supports_reasoning: Some(false),
                    context_window: Some(131072),
                    max_output_tokens: Some(16384),
                },
                ChatModelInfo {
                    id: "modalities-img".into(),
                    display_name: "Modalities Img".into(),
                    provider: "qwen".into(),
                    is_default: false,
                    supports_vision: Some(true),
                    supports_reasoning: None,
                    context_window: None,
                    max_output_tokens: None,
                },
                ChatModelInfo {
                    id: "modalities-txt".into(),
                    display_name: "Modalities Txt".into(),
                    provider: "deepseek".into(),
                    is_default: false,
                    supports_vision: Some(false),
                    supports_reasoning: None,
                    context_window: None,
                    max_output_tokens: None,
                },
            ]
        );
    }

    #[tokio::test]
    async fn display_name_falls_back_to_id_and_empty_id_dropped() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/chat/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": { "models": [
                    { "id": "m1", "display_name": "", "provider": "p", "default": false },
                    { "id": "", "display_name": "ghost", "provider": "p", "default": false }
                ] }
            })))
            .mount(&server)
            .await;
        let models = fetch_chat_models(&client(), &server.uri(), "t")
            .await
            .expect("must parse");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].display_name, "m1");
    }

    #[tokio::test]
    async fn empty_array_is_ok_not_error() {
        // E6 预警的 gateway 形态:无计费账号未来会返回 200 + 空数组,
        // 必须如实上报空 Vec(前端按「隐藏选择器」处理),不能合成错误。
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/chat/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0, "data": { "models": [] }
            })))
            .mount(&server)
            .await;
        let models = fetch_chat_models(&client(), &server.uri(), "t")
            .await
            .expect("empty array is a valid response");
        assert!(models.is_empty());
    }

    #[tokio::test]
    async fn maps_status_codes() {
        for (status, want) in [
            (401, ChatModelsError::Unauthorized),
            (403, ChatModelsError::Forbidden),
            (404, ChatModelsError::NotEnabled),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/chat/models"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let err = fetch_chat_models(&client(), &server.uri(), "t")
                .await
                .expect_err("must fail");
            assert_eq!(err, want, "status {status}");
        }
    }

    #[tokio::test]
    async fn maps_429_with_retry_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/chat/models"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "7"))
            .mount(&server)
            .await;
        let err = fetch_chat_models(&client(), &server.uri(), "t")
            .await
            .expect_err("must fail");
        assert_eq!(
            err,
            ChatModelsError::RateLimited(Some(Duration::from_secs(7)))
        );
    }

    #[tokio::test]
    async fn envelope_nonzero_code_is_network_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/chat/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 500, "message": "boom"
            })))
            .mount(&server)
            .await;
        let err = fetch_chat_models(&client(), &server.uri(), "t")
            .await
            .expect_err("must fail");
        assert!(matches!(err, ChatModelsError::Network(m) if m.contains("code=500")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn authorized_fetch_does_not_poll_when_gate_denies() {
        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let (client, generation) = crate::net::proxy_reqwest::build_reqwest12_with_generation(
            crate::net::proxy::ProxyScope::Models,
            reqwest::Client::builder(),
        )
        .expect("client");
        let gate: SendGate = Arc::new(|_send| false);
        let err =
            fetch_chat_models_with_authority(&client, &server.uri(), "tok", generation, &gate)
                .await
                .expect_err("gate denies");
        assert_eq!(err, ChatModelsError::AuthorizationRevoked);
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn authorized_fetch_rejects_proxy_generation_change_before_first_poll() {
        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let (client, generation) = crate::net::proxy_reqwest::build_reqwest12_with_generation(
            crate::net::proxy::ProxyScope::Models,
            reqwest::Client::builder(),
        )
        .expect("client");
        crate::net::proxy::install_direct_for_cli();
        let gate: SendGate = Arc::new(|send| {
            send();
            true
        });
        let err =
            fetch_chat_models_with_authority(&client, &server.uri(), "tok", generation, &gate)
                .await
                .expect_err("proxy generation changed");
        assert!(matches!(err, ChatModelsError::Network(m) if m.contains("proxy changed")));
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn authorized_fetch_sends_when_gate_allows() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/chat/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0, "data": { "models": [] }
            })))
            .mount(&server)
            .await;
        let (client, generation) = crate::net::proxy_reqwest::build_reqwest12_with_generation(
            crate::net::proxy::ProxyScope::Models,
            reqwest::Client::builder(),
        )
        .expect("client");
        let called = Arc::new(AtomicBool::new(false));
        let called_for_gate = called.clone();
        let gate: SendGate = Arc::new(move |send| {
            called_for_gate.store(true, Ordering::SeqCst);
            send();
            true
        });
        let models =
            fetch_chat_models_with_authority(&client, &server.uri(), "tok", generation, &gate)
                .await
                .expect("gate allows");
        assert!(models.is_empty());
        assert!(called.load(Ordering::SeqCst));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn filters_credential_shaped_malformed_and_duplicate_model_ids() {
        assert!(is_valid_builtin_model_id("deepseek-v4-flash"));
        assert!(is_valid_builtin_model_id("claude-sonnet-4-20250514"));
        assert!(is_valid_builtin_model_id(
            "accounts/fireworks/models/deepseek-v3"
        ));
        assert!(is_valid_builtin_model_id("nova-v1:0@us"));
        assert!(is_valid_builtin_model_id(
            "deepseek-r1-distill-qwen-32b-instruct"
        ));
        for bad in [
            "",
            "  kimi-k2 ",
            "_leading-underscore",
            "vendor/../traversal",
            "vendor//double-slash",
            "sk-live-1234567890abcdef123456",
            "vendor:sk-live-1234567890abcdef123456",
            "vendor.ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "vendor_ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "vendor-sk-live-1234567890abcdef123456",
            "ghp_1234567890abcdef1234567890abcdef1234",
            "token_EXAMPLE_PLACEHOLDER",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.sig",
            "org@eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.sig",
            "Bearer abcdefgh123456",
            "https://user:pass@example.com/v1",
            "model?api_key=secret12345",
            "aB3dE5fG7hI9_jK1lM3nO5pQ7-rS9tU1vW3xY5",
            "a1b2c3d4e5_f6a7b8c9d0-12345678abcd",
            &"a".repeat(129),
            &"A1b2C3d4".repeat(4),
            "bad\nmodel",
        ] {
            assert!(
                !is_valid_builtin_model_id(bad),
                "invalid builtin model id must be rejected: {bad}"
            );
        }

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/chat/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "code": 0,
                "data": {
                    "models": [
                        { "id": "vendor:sk-live-1234567890abcdef", "display_name": "Leaked", "provider": "openai", "default": true },
                        { "id": "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1MSJ9.sig", "display_name": "JWT", "provider": "auth", "default": false },
                        { "id": " kimi-k2 ", "display_name": "Bearer secret_token_12345", "provider": "ghp_1234567890abcdef1234567890abcdef1234", "default": true },
                        { "id": "kimi-k2", "display_name": "Duplicate Kimi", "provider": "moonshot", "default": false }
                    ]
                }
            })))
            .mount(&server)
            .await;

        let models = fetch_chat_models(&client(), &server.uri(), "tok")
            .await
            .expect("must parse and filter invalid catalog entries");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "kimi-k2");
        assert_eq!(
            models[0].display_name, "kimi-k2",
            "credential-shaped display_name must fall back to sanitized model id"
        );
        assert_eq!(
            models[0].provider, "",
            "credential-shaped provider label must be stripped"
        );
    }
}
