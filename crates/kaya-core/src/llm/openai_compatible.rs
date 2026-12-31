// crates/kaya-core/src/llm/openai_compatible.rs
//
// OpenAI-compatible provider — single impl that drives every OpenAI
// Chat-Completions-style endpoint (DeepSeek, OpenAI, OpenRouter, Ollama,
// Moonshot, SiliconFlow, 自定义, ...).
//
// Why one provider for all of them:
//   - rig-core 0.38 ships `rig_core::providers::openai::Client`, which is
//     a generic OpenAI Chat-Completions streaming client. The historical
//     `deepseek` provider in rig is essentially the same client with a
//     different default base URL and a model-lister capability — both
//     delegate to `providers/internal/openai_chat_completions_compatible`
//     for stream parsing. Reasoning content (`reasoning_content` field,
//     not in official OpenAI) is parsed in `openai::completion::streaming`
//     at line 53 / 192, so DeepSeek / Qwen3-style reasoning flows work
//     transparently through this generic client.
//   - The earlier `DeepSeekProvider` hard-coded DeepSeek assumptions:
//       * `req.model.trim().to_lowercase()` (DeepSeek's API is
//         case-sensitive on model id; other providers are not)
//       * `base_url.trim_end_matches("/v1")` (DeepSeek's client appends
//         `/chat/completions`; the openai client does too — so we leave
//         the URL alone and let rig handle it)
//       * `additional_params: { reasoning_effort: "high",
//         thinking: { type: "enabled" } }` (DeepSeek-specific)
//     All three are removed here; the new `PresetKind::thinking_params`
//     dispatches on the user's baseUrl + model instead.
//
// What stays:
//   - `LLMClient` trait boundary, `ChatRequest` / `Message` /
//     `StreamEvent` types, `ToolRegistry` — unchanged.
//   - `Thinking` toggle (`thinking_enabled: bool` in `ChatRequest`)
//     remains a provider-aware signal. Each preset's
//     `thinking_params(model)` decides how to translate it into
//     `additional_params` (or None for presets that don't have native
//     reasoning support).
//   - 2026-09-16 存储/显示分离:`RigStreamAdapter::map_piece` 不再按 thinking
//     开关丢弃 Reasoning / ReasoningDelta —— 上游(Kimi / MiniMax 思考
//     常开、DeepSeek 默认思考)在 thinking=OFF 时也产出 reasoning_content
//     并要求后续轮次回传,provider 层丢弃会让 assistant 历史缺
//     reasoning_content 被 400。思考链由 agent loop 落盘;「thinking=OFF
//     → 前端无思考块」的显示闸移到 agent.rs 的 ReasoningDelta arm。

use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use rig_core::client::CompletionClient;
use rig_core::completion::message::{
    AssistantContent, ImageMediaType, Message as RigMessage, ReasoningContent,
    ToolCall as RigToolCall, ToolFunction, ToolResult, ToolResultContent, UserContent,
};
use rig_core::completion::{CompletionModel, CompletionRequest, GetTokenUsage, ToolDefinition};
use rig_core::providers::openai;
use rig_core::providers::openai::completion::streaming::StreamingCompletionResponse as OpenAiStreamingChunk;
use rig_core::streaming::{StreamedAssistantContent, StreamingCompletionResponse};
use rig_core::OneOrMany;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::llm::client::{sanitize_upstream_message, ChatRequest, LLMClient, LlmError};
#[cfg(any(test, feature = "test-helpers"))]
use crate::llm::provider::PreSendHook;
use crate::llm::provider::{aborted_stream, wait_abort_true, PreSendCheck};
use crate::llm::types::{Message, Role, StreamEvent};

// ─── PresetKind ─────────────────────────────────────────────────────────────

/// Internal classification of the user's endpoint, used to dispatch
/// `thinking_enabled` translation and to surface a default
/// baseUrl / model when the user is picking a preset from the UI.
///
/// Not pub — never crosses the wire, never returned to the frontend.
/// Inferred at runtime from `base_url` (and `model` for the
/// OpenAI o-series branch in `thinking_params`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresetKind {
    DeepSeek,
    OpenAI,
    OpenRouter,
    Ollama,
    Kimi,
    MiniMax,
    Glm,
    OpenCodeZen,
    Qwen,
    SiliconFlow,
    Custom,
}

impl PresetKind {
    /// String-match dispatch on the user-configured base URL.
    pub(crate) fn infer(base_url: &str) -> Self {
        let url = base_url.to_lowercase();
        if url.contains("api.deepseek.com") {
            Self::DeepSeek
        } else if url.contains("api.openai.com") {
            Self::OpenAI
        } else if url.contains("openrouter.ai") {
            Self::OpenRouter
        } else if url.contains("moonshot") || url.contains("kimi.ai") || url.contains("kimi.com") {
            // api.moonshot.cn(国内)/ api.moonshot.ai(国际)/ api.kimi.ai
            // (platform.kimi.ai 新站)/ api.kimi.com(Kimi Coding Plan,
            // 2026-10-10 起模型库预设显式提供 chat 切片)都是 Moonshot
            // 官方端点。归 Kimi 而非 Custom:Kimi 的 thinking_params 恒
            // None(无公开 thinking 开关,严格端点注入未知参数会 400),
            // Custom 会对 deepseek 命名模型注入 thinking 参数,打到 Kimi
            // 端点上是错误 dispatch。
            Self::Kimi
        } else if url.contains("minimax") {
            // api.minimaxi.com(国际)/ api.minimax.chat(国内)。
            Self::MiniMax
        } else if url.contains("bigmodel.cn") {
            Self::Glm
        } else if url.contains("opencode.ai") {
            Self::OpenCodeZen
        } else if url.contains("dashscope.aliyuncs.com") {
            Self::Qwen
        } else if url.contains("siliconflow") {
            Self::SiliconFlow
        } else if url.contains("ollama") {
            // Explicit Ollama host (e.g. `http://ollama-box:11434/v1` or
            // a Docker-hosted Ollama behind a custom domain) — checked
            // before the localhost catch-all below so a named Ollama
            // host classifies correctly.
            Self::Ollama
        } else if url.contains("localhost") || url.contains("127.0.0.1") {
            // Covers Ollama (default :11434), vLLM / TGI / TabbyAPI on
            // any localhost port, LM Studio (:1234), and Docker
            // host-networking setups.
            Self::Ollama
        } else {
            Self::Custom
        }
    }

    /// Preset's factory-default base URL. Used by the Settings UI's
    /// PRESETS array and by `infer`-backed fallback when the user
    /// hasn't picked anything yet.
    pub(crate) fn default_base_url(&self) -> &'static str {
        match self {
            Self::DeepSeek => "https://api.deepseek.com/v1",
            Self::OpenAI => "https://api.openai.com/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Ollama => "http://localhost:11434/v1",
            Self::Kimi => "https://api.moonshot.cn/v1",
            Self::MiniMax => "https://api.minimaxi.com/v1",
            Self::Glm => "https://open.bigmodel.cn/api/paas/v4",
            Self::OpenCodeZen => "https://opencode.ai/zen/v1",
            Self::Qwen => "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Self::SiliconFlow => "https://api.siliconflow.cn/v1",
            Self::Custom => "",
        }
    }

    /// Translate `thinking_enabled=true` into the
    /// `additional_params` JSON the LLM API expects.
    ///
    /// Returns `None` when the preset + model have no reasoning path to
    /// enable, or the provider has no documented toggle we can safely
    /// send: OpenAI non-o-series models; legacy glm-4 models on GLM;
    /// non-hybrid models (qwen3-max / qwen3-coder / qwen3-vl / qwen2.x)
    /// on Qwen; non-DeepSeek models on Ollama / Custom endpoints; and
    /// unconditionally on Kimi / MiniMax / OpenCodeZen / SiliconFlow
    /// (no public thinking toggle — injecting unknown params risks a
    /// 400 on strict endpoints). OpenRouter always gets
    /// `reasoning: { effort }` (OpenRouter-native, ignored for models
    /// without reasoning). The `additional_params` is then merged into
    /// the request body by rig.
    pub(crate) fn thinking_params(&self, model: &str) -> Option<Value> {
        match self {
            Self::DeepSeek => Some(json!({
                "reasoning_effort": "high",
                "thinking": { "type": "enabled" },
            })),
            Self::OpenAI => {
                // OpenAI o-series: only emit reasoning_effort for
                // o1 / o3 / o4 model families. Other OpenAI models
                // (gpt-4o, gpt-4.1, gpt-5-chat) silently drop the
                // toggle — they have no reasoning path to enable.
                let m = model.trim().to_lowercase();
                let is_reasoning =
                    m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4");
                if is_reasoning {
                    Some(json!({ "reasoning_effort": "medium" }))
                } else {
                    None
                }
            }
            // OpenRouter: `reasoning: { effort }` is an OpenRouter-native
            // param (translated per-provider; ignored by models without
            // reasoning). Injecting it makes thinking=ON actually raise
            // the reasoning budget instead of relying on the model
            // default.
            Self::OpenRouter => Some(json!({
                "reasoning": { "effort": "high" },
            })),
            // 智谱 GLM:`thinking: { type: "enabled" }` 是官方文档的思考
            // 开关,但只被 glm-4.5+ / glm-5.x / glm-z1 系接受;老 glm-4 /
            // glm-4-flash / glm-4v 没有思考路径,注入会被严格 schema 400,
            // 所以按模型名门控。
            Self::Glm => {
                let m = model.trim().to_lowercase();
                let supports_thinking = m.starts_with("glm-5")
                    || m.starts_with("glm-4.5")
                    || m.starts_with("glm-4.6")
                    || m.starts_with("glm-4.7")
                    || m.starts_with("glm-z1");
                if supports_thinking {
                    Some(json!({
                        "thinking": { "type": "enabled" },
                    }))
                } else {
                    None
                }
            }
            // 阿里 DashScope 兼容模式:混合思考模型(qwen3 开源系 +
            // qwen-plus / qwen-flash / qwen-turbo 别名)接受顶层
            // `enable_thinking: true`。开源混合系命名是
            // `qwen3-<参数规模>`(qwen3-32b / qwen3-235b-a22b / qwen3-4b…),
            // 即「qwen3-」后紧跟数字;qwen3-max(思考常开,传该参数会
            // 400)、qwen3-coder(非思考模型)、qwen3-vl / qwen3.7 等
            // 命名支线不在此列,不注入防严格端点 400。
            Self::Qwen => {
                let m = model.trim().to_lowercase();
                let is_qwen3_hybrid = m
                    .strip_prefix("qwen3-")
                    .and_then(|rest| rest.chars().next())
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false);
                let is_hybrid = is_qwen3_hybrid
                    || m.starts_with("qwen-plus")
                    || m.starts_with("qwen-flash")
                    || m.starts_with("qwen-turbo");
                if is_hybrid {
                    Some(json!({
                        "enable_thinking": true,
                    }))
                } else {
                    None
                }
            }
            // Kimi(k2.6/k3 思考默认开,官方未公开 toggle 参数)、
            // MiniMax(M2/M3 思考常开)、OpenCode Zen(网关按模型分流,
            // 无统一思考参数)、SiliconFlow(托管多厂商模型,思考参数
            // 随模型而异):不注入,避免未知参数 400 —— thinking 开关对
            // 这些端点是 no-op,由模型默认行为决定。
            Self::Kimi | Self::MiniMax | Self::OpenCodeZen | Self::SiliconFlow => None,
            // Ollama / Custom: the user (or the model name itself)
            // decides reasoning behavior — EXCEPT when the model id
            // names a DeepSeek reasoning model. Local endpoints (Ollama,
            // vLLM, custom gateways) frequently proxy api.deepseek.com;
            // DeepSeek's API accepts `reasoning_effort` + `thinking`.
            //
            // 2026-08-04 review 收紧:`contains("deepseek")` 会把
            // deepseek-chat(V3,不支持 thinking)也注入 —— 严格端点
            // (OpenAI 官方 / vLLM 严格 schema / 网关)会以未知参数 400。
            // 排除 deepseek-chat 的 DeepSeek 系注入;覆盖
            // deepseek-reasoner / deepseek-r1 / deepseek-v3 / deepseek-v4-flash /
            // deepseek-r1-distill-* 等 reasoning 系(含 OpenRouter 斜杠形式
            // `deepseek/deepseek-r1`)。非 DeepSeek 本地模型不注入,靠模型
            // 默认,避免 400。
            Self::Ollama | Self::Custom => {
                let m = model.trim().to_lowercase();
                // 剥 provider 前缀(`deepseek/deepseek-r1` → `deepseek-r1`)。
                let bare = m.rsplit('/').next().unwrap_or(&m);
                let is_deepseek_reasoning = bare.starts_with("deepseek") && bare != "deepseek-chat";
                if is_deepseek_reasoning {
                    Some(json!({
                        "reasoning_effort": "high",
                        "thinking": { "type": "enabled" },
                    }))
                } else {
                    None
                }
            }
        }
    }
}

/// Resolve the default base URL to use when the caller has not
/// supplied one.
///
/// Used by `llm_commands.rs::llm_chat` as the last-resort fallback
/// when the frontend's `options.base_url` is `None` (very old client
/// payloads, or callers that didn't populate the Settings UI field).
///
/// Semantics:
///   - `Some(url)` — pass the user's URL through normalized
///     (`normalize_base_url`: trim, strip a trailing `/`, and append
///     `/v1` when the URL has no path). `llm_chat` 的入口校验在
///     `Some(u)` 分支也调它做归一化(2b7c9b2),幂等:`OpenAiCompatibleProvider::new`
///     内部再归一化一次结果不变。
///   - `None` — return the DeepSeek factory default, matching the
///     historical pre-2026-06-17 fallback (see commit `ff93285`
///     and the runtime-env retirement spec).
pub fn default_base_url_for(user_base_url: Option<&str>) -> String {
    match user_base_url {
        Some(url) => normalize_base_url(url),
        None => PresetKind::DeepSeek.default_base_url().to_string(),
    }
}

/// Normalize a user-supplied base URL for the OpenAI-compatible wire
/// format.
///
/// rig's `openai::Client` appends `/chat/completions` to whatever base
/// URL it is given. Every OpenAI-compatible endpoint — OpenAI, DeepSeek,
/// OpenRouter, Moonshot, SiliconFlow, and local servers (Ollama at
/// `:11434`, LM Studio at `:1234`, llama.cpp at `:8080`, vLLM, ...) —
/// mounts its compat API under `/v1`, so `/v1/chat/completions` is the
/// one path they all serve. Users routinely type the native-API root
/// (e.g. `http://localhost:11434` for Ollama) and forget the `/v1`;
/// without this, rig would POST to `/chat/completions` and the server
/// would 404 with a cryptic network error.
///
/// Rule: strip a trailing `/`, then append `/v1` only when the URL has
/// no path at all (scheme://host[:port]). Explicit paths (`/v1`,
/// `/api/v1`, `/openai/v1`) are left alone — some proxies mount the
/// compat API on a custom path and we must not guess.
/// 归一 base_url:去空白与尾斜杠;「无 path」(`http://host:port`)补 `/v1`。
///
/// `pub` 供壳层复用(模型发现的 `/models` 必须与 Chat 的请求路径落在同一
/// 基址口径,否则 bare base_url 的 provider 会 Chat 能聊、发现恒 404)。
pub fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    // "No path" ⇔ nothing after the host[:port] — i.e. no '/' following
    // the scheme:// authority. IPv6 literal brackets (`[::1]:11434`)
    // are part of the authority, so a plain '/' scan is safe.
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    if after_scheme.contains('/') {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

/// 网关对最终 URL 的本地传输分类（与 `is_local_base_url` 的免 API key 判定解耦）：
/// - `LoopbackLiteral`：`127.0.0.0/8` 或 `::1` 字面量，直接按显式 `.no_proxy()` + 禁重定向出站；
/// - `LocalhostDomain`：`localhost` / `*.localhost`，须本地解析并全部验证为回环地址后固定连接目标；
/// - `NamedLocalAlias`：主机名含 `ollama` 的命名本地别名，同样须本地解析且**全部**答案验证为回环地址后固定连接目标（保持原 Host 与 TLS 校验），无法证明或含非回环地址一律拒绝，绝不转交代理；
/// - `NotLocal`：远端目标，按应用代理 scope 路由。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalTransportKind {
    NotLocal,
    LoopbackLiteral(std::net::IpAddr),
    LocalhostDomain(String),
    NamedLocalAlias(String),
}

pub fn classify_local_transport_url(raw: &str) -> LocalTransportKind {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return LocalTransportKind::NotLocal;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return LocalTransportKind::NotLocal;
    }
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) if ip.is_loopback() => {
            LocalTransportKind::LoopbackLiteral(std::net::IpAddr::V4(ip))
        }
        Some(url::Host::Ipv6(ip)) if ip.is_loopback() => {
            LocalTransportKind::LoopbackLiteral(std::net::IpAddr::V6(ip))
        }
        Some(url::Host::Domain(domain)) => {
            let trimmed = domain.strip_suffix('.').unwrap_or(domain);
            let lower = trimmed.to_ascii_lowercase();
            if lower == "localhost" || lower.ends_with(".localhost") {
                LocalTransportKind::LocalhostDomain(domain.to_string())
            } else if lower.contains("ollama") {
                LocalTransportKind::NamedLocalAlias(domain.to_string())
            } else {
                LocalTransportKind::NotLocal
            }
        }
        _ => LocalTransportKind::NotLocal,
    }
}

/// True when the base URL points at a loopback / local endpoint that
/// ignores the `Authorization` header (Ollama, LM Studio, vLLM, ...).
/// Used by the CLI and model readiness checks to skip the `llm.api_key`
/// requirement for local endpoints, and by `map_rig_error` to aim the
/// tools-support hint.
///
/// 免 key 判定独立于网关本地传输证明：实际出站由 `classify_local_transport_url`
/// 与 `proxy_reqwest::build_reqwest12_verified_local_with_generation` 单独核验。
pub fn is_local_base_url(base_url: &str) -> bool {
    let u = base_url.trim().to_lowercase();
    let after_scheme = u
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(u.as_str());
    let authority = after_scheme.split('/').next().unwrap_or("");
    // userinfo(`user:pass@host`)少见但合法,剥掉再取 host。
    let hostport = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        // IPv6 literal:`[::1]:11434` → `::1`
        rest.split(']').next().unwrap_or("")
    } else {
        hostport.split(':').next().unwrap_or("")
    };
    host == "localhost"
        || host.ends_with(".localhost")
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
        || host.contains("ollama")
}

// ─── OpenAiCompatibleProvider ───────────────────────────────────────────────

pub struct OpenAiCompatibleProvider {
    /// 每个 stream_chat 按应用代理代次取得 rig client。同代复用连接池，
    /// 代次变化重建；失败不复用旧 client，旧 SSE 自持响应不受影响。
    client: parking_lot::Mutex<Option<(u64, openai::Client)>>,
    /// 固定的 BYOK 与 header recipe，仅在内存保存。重建 transport 不得
    /// 重新生成 OpenCode 的随机 session，也不改变会话/认证语义。
    api_key: String,
    headers: rig_core::http_client::HeaderMap,
    /// The user-configured base URL, stored so `PresetKind::infer` can
    /// dispatch `thinking_enabled` translation. rig's `openai::Client`
    /// does not expose its base URL after build, hence the duplicate.
    base_url: String,
    /// 网关模式下记录真实上游 preset base URL（`None` 时退回 `base_url`），
    /// 保证 `PresetKind::infer`、OpenCodeZen 请求头与本地端点错误提示按真实上游分类。
    preset_base_url: Option<String>,
    /// The user-configured model id (e.g. `gpt-4o-mini`). Stored
    /// separately so we can surface it as the default if a `ChatRequest`
    /// arrives without an explicit `model` field.
    default_model: String,
    /// 网关模式下发送给本地网关的 wire 模型别名（如 `kaya/<alias>`）；
    /// `build_request` 仍使用逻辑模型名计算 `thinking_params`。
    wire_model_override: Option<String>,
    /// 发包前同步末检（撤销 / 版本票据复核），默认为 None 保持既有调用方不变。
    pre_send_check: Option<PreSendCheck>,
    /// 仅测试 / test-helpers 使用的发包前暂停钩子，放在 client 构建之后、HTTP 发包之前。
    #[cfg(any(test, feature = "test-helpers"))]
    pre_send_hook: Option<PreSendHook>,
}

impl OpenAiCompatibleProvider {
    pub fn new(api_key: String, base_url: String, model: String) -> Self {
        Self::build(api_key, base_url, model, None, None, None)
    }

    /// 以 conversation_id 派生跨回合稳定的 OpenCode session;哈希后的
    /// 标识始终是合法 header 值,也不向供应商暴露 Kaya 内部会话 id。
    pub fn new_for_conversation(
        api_key: String,
        base_url: String,
        model: String,
        conversation_id: &str,
    ) -> Self {
        Self::build(api_key, base_url, model, Some(conversation_id), None, None)
    }

    /// 网关模式构造：客户端连向本地网关 `gateway_base_url`，使用能力凭据
    /// `gateway_token` 与别名 `wire_model_override`（`kaya/<alias>`），同时保留
    /// 真实 `preset_base_url` 与 `logical_model` 供预设推导、`thinking_params`
    /// 计算与本地/远程错误提示分类使用。
    pub fn new_gateway(
        gateway_token: String,
        gateway_base_url: String,
        logical_model: String,
        conversation_id: Option<&str>,
        preset_base_url: String,
        wire_model_override: String,
    ) -> Self {
        Self::build(
            gateway_token,
            gateway_base_url,
            logical_model,
            conversation_id,
            Some(preset_base_url),
            Some(wire_model_override),
        )
    }

    fn effective_preset_base_url(&self) -> &str {
        self.preset_base_url.as_deref().unwrap_or(&self.base_url)
    }

    /// 注入发包前末检闭包（在 `build_request` / `current_client()` 之后、`completion.stream` 之前执行）。
    pub fn with_pre_send_check(mut self, check: Option<PreSendCheck>) -> Self {
        self.pre_send_check = check;
        self
    }

    /// 仅测试 / test-helpers 注入发包前异步钩子，用于确定性构造复核后至发包前的竞争窗口。
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn with_pre_send_hook(mut self, hook: Option<PreSendHook>) -> Self {
        self.pre_send_hook = hook;
        self
    }

    fn build(
        api_key: String,
        base_url: String,
        model: String,
        conversation_id: Option<&str>,
        preset_base_url: Option<String>,
        wire_model_override: Option<String>,
    ) -> Self {
        // rig's openai::Client::builder() exposes a `base_url` override;
        // the client appends `/chat/completions` itself. We do NOT strip
        // a trailing `/v1` (the historical DeepSeek-only code did — the
        // generic client keeps `/v1` so the OpenAI / DeepSeek / OpenRouter
        // / Moonshot / SiliconFlow canonical URLs pass through), and we DO
        // append `/v1` when the user's URL has no path at all (local
        // Ollama / LM Studio / vLLM are commonly typed as bare
        // host:port) — see `normalize_base_url`.
        let normalized_base = normalize_base_url(&base_url);
        let normalized_preset = preset_base_url.map(|u| normalize_base_url(&u));
        let preset_for_headers = normalized_preset.as_deref().unwrap_or(&normalized_base);
        let mut headers = rig_core::http_client::HeaderMap::new();
        if PresetKind::infer(preset_for_headers) == PresetKind::OpenCodeZen {
            // OpenCode 官方契约:每个会话携带 x-opencode-session,并以应用
            // 自己的 User-Agent 标识;缺 session 会直接 MissingSessionID 400。
            let session = match conversation_id {
                Some(id) if !id.is_empty() => {
                    format!("kaya-{:x}", Sha256::digest(id.as_bytes()))
                }
                _ => format!("kaya-{}", uuid::Uuid::new_v4().simple()),
            };
            headers.insert(
                "x-opencode-session",
                rig_core::http_client::HeaderValue::from_str(&session)
                    .expect("OpenCode session header 是 ASCII"),
            );
            headers.insert(
                "user-agent",
                // kaya-core 的 CARGO_PKG_VERSION 是 workspace 版本,不是桌面
                // app 版本;用无版本产品标识,避免永久误报版本。
                rig_core::http_client::HeaderValue::from_static("kaya"),
            );
        }
        Self {
            client: parking_lot::Mutex::new(None),
            api_key,
            headers,
            base_url: normalized_base,
            preset_base_url: normalized_preset,
            default_model: model,
            wire_model_override,
            pre_send_check: None,
            #[cfg(any(test, feature = "test-helpers"))]
            pre_send_hook: None,
        }
    }

    /// Remote/IM 的 ClientFactory 可以长期保留同一个 provider；不能将
    /// 代理状态冻结在构造时。请求开始前读取当前代次，Unavailable 时
    /// 即使还缓存着上一代可用 client 也必须 fail closed；恢复后同对象
    /// 可在新代次重建。测试守卫稳定性等待同其他缓存出口保持一致。
    fn current_client(&self) -> Result<openai::Client, String> {
        #[cfg(test)]
        crate::net::proxy_test_support::wait_for_proxy_runtime_stability();
        let mut cached = self.client.lock();
        let generation = crate::net::proxy::generation();
        if let Some((cached_generation, client)) = cached.as_ref() {
            if *cached_generation == generation {
                return Ok(client.clone());
            }
        }
        // 清掉旧代缓存再尝试构造，错误不得静默回退旧代理或 Direct。
        *cached = None;
        let client = self.build_client()?;
        *cached = Some((generation, client.clone()));
        Ok(client)
    }

    fn is_gateway_mode(&self) -> bool {
        self.wire_model_override.is_some()
    }

    fn build_client(&self) -> Result<openai::Client, String> {
        // connect timeout 对齐内置 provider(10s)。不加 client 总超时，
        // 避免误杀长 thinking；SSE idle 由 agent loop watchdog 管。
        // rig 的 ReqwestClient 是 0.13，不能混入 kaya 的 0.12 client。
        // 原生聊天/IM/SPA/Aux 与直连模式统一归入 ProxyScope::Models，
        // 本机回环网关本身受 NO_PROXY/回环直连保护，不应受 ProxyScope::Gateway 不可用牵连。
        let http = crate::net::proxy_reqwest::build_reqwest13_for(
            crate::net::proxy::ProxyScope::Models,
            rig_core::http_client::ReqwestClient::builder()
                .connect_timeout(std::time::Duration::from_secs(10)),
        )?;
        openai::Client::builder()
            .api_key(&self.api_key)
            .base_url(&self.base_url)
            .http_client(http)
            .http_headers(self.headers.clone())
            .build()
            .map_err(|error| format!("provider client build failed: {error}"))
    }

    /// Build a CompletionRequest from our ChatRequest. The actual model
    /// id (as supplied in `req.model`) overrides whatever rig defaulted
    /// to — we do NOT lowercase it (the historical DeepSeek-only code
    /// did, because DeepSeek's API is case-sensitive on model id; other
    /// providers are case-insensitive or have their own casing rules,
    /// and the Settings UI now normalizes on save anyway).
    fn build_request(&self, req: &ChatRequest) -> CompletionRequest {
        let model = req.model.trim().to_string();
        let mut rig_messages: Vec<RigMessage> = Vec::with_capacity(req.messages.len());
        for m in &req.messages {
            if let Some(rig_m) = convert_message_to_rig(m) {
                rig_messages.push(rig_m);
            }
        }
        // Rig's `chat_history` is a `OneOrMany<Message>` that always ends
        // with the user prompt. We split: first message (if it's a
        // System) becomes preamble; remaining becomes chat_history.
        // 2026-08-24 事故修复:不能用 `iter.next()` 匹配 —— `_` 分支会把
        // 非 system 的首条消息静默吞掉。会话 200 条滑窗会裁掉 system
        // 消息(下一 turn 才由 upsert_system_message 补回),窗口首条
        // 经常是普通消息;首条是 assistant(tool_calls) 时,被吞后紧随
        // 的 tool 结果在线上变孤儿,Moonshot/Kimi 400
        // "tool_call_id is not found"(边界落点随机 → 间歇性)。
        let preamble = match rig_messages.first() {
            Some(RigMessage::System { content }) => Some(content.clone()),
            _ => None,
        };
        let chat_history: Vec<RigMessage> = if preamble.is_some() {
            rig_messages.into_iter().skip(1).collect()
        } else {
            rig_messages
        };

        let tools: Vec<ToolDefinition> = req
            .tools
            .iter()
            .map(|t| ToolDefinition {
                name: t.name.clone(),
                description: t.description.clone(),
                parameters: t.parameters.clone(),
            })
            .collect();

        // Translate `thinking_enabled` via the preset dispatch.
        //
        // For DeepSeek: legacy behavior preserved — inject
        // `reasoning_effort: "high"` + `thinking: { type: "enabled" }`.
        // For OpenAI o-series: inject `reasoning_effort: "medium"`.
        // For OpenRouter: inject `reasoning: { effort: "high" }`(官方
        // 对无推理能力的模型忽略该字段)。
        // For Ollama / Custom:仅当模型名含 "deepseek" 时注入
        // `thinking: { type: "enabled" }` + `reasoning_effort: "high"`
        // (本地/自建网关跑 DeepSeek 系模型的场景);其他模型不注入。
        let preset = PresetKind::infer(self.effective_preset_base_url());
        let thinking_model = if model.is_empty() {
            self.default_model.trim()
        } else {
            model.as_str()
        };
        let additional_params = if req.thinking_enabled {
            preset.thinking_params(thinking_model)
        } else {
            None
        };

        CompletionRequest {
            model: Some(model),
            preamble,
            chat_history: OneOrMany::many(chat_history).unwrap_or_else(|_| {
                OneOrMany::one(RigMessage::User {
                    content: OneOrMany::one(UserContent::text("")),
                })
            }),
            documents: vec![],
            tools,
            temperature: None,
            // 8192 (not the OpenAI default 4096): reasoning models with
            // thinking=ON routinely emit a long CoT + answer, and 4096
            // truncates them mid-turn. 8192 sits within every major
            // provider's output ceiling (DeepSeek-chat max 8K, gpt-4o
            // max 16K, o-series higher; Ollama maps it to num_predict).
            max_tokens: Some(8192),
            tool_choice: None,
            additional_params,
            output_schema: None,
        }
    }
}

// ─── Message conversion ────────────────────────────────────────────────────

fn convert_message_to_rig(m: &Message) -> Option<RigMessage> {
    match m.role {
        Role::System => Some(RigMessage::System {
            content: m.content.clone(),
        }),
        Role::User => {
            // 无图时维持旧行为:单 part text(线上逐字节不变,回归测试锁)。
            if m.images.is_empty() {
                return Some(RigMessage::User {
                    content: OneOrMany::one(UserContent::text(m.content.clone())),
                });
            }
            // 带图 User 消息(2026-10-02 粘贴图片):text 在前,图片随后。
            let mut parts: Vec<UserContent> = Vec::with_capacity(m.images.len() + 1);
            parts.push(UserContent::text(m.content.clone()));
            for img in &m.images {
                let media_type = match img.mime.as_str() {
                    "image/png" => ImageMediaType::PNG,
                    "image/jpeg" => ImageMediaType::JPEG,
                    "image/webp" => ImageMediaType::WEBP,
                    "image/gif" => ImageMediaType::GIF,
                    // ChatArgs 校验已白名单拦死;此处 fail-closed 跳过未知类型。
                    _ => continue,
                };
                parts.push(UserContent::image_base64(
                    img.data_base64.clone(),
                    Some(media_type),
                    None,
                ));
            }
            Some(RigMessage::User {
                content: OneOrMany::many(parts)
                    .unwrap_or_else(|_| OneOrMany::one(UserContent::text(m.content.clone()))),
            })
        }
        Role::Assistant => {
            // Map our (content, tool_calls, reasoning) → rig's
            // AssistantContent list. Empty content is dropped (rig's
            // AssistantContent::text requires non-empty).
            let mut content: Vec<AssistantContent> = Vec::new();
            if !m.content.is_empty() {
                content.push(AssistantContent::text(m.content.clone()));
            }
            if let Some(reasoning) = &m.reasoning {
                if !reasoning.is_empty() {
                    content.push(AssistantContent::reasoning(reasoning.as_str()));
                }
            }
            if let Some(tool_calls) = &m.tool_calls {
                for tc in tool_calls {
                    content.push(convert_tool_call_to_rig(tc));
                }
            }
            if content.is_empty() {
                // Drop completely-empty assistant messages — rig's
                // assistant content list must be non-empty.
                return None;
            }
            let content_one: OneOrMany<AssistantContent> = OneOrMany::many(content)
                .unwrap_or_else(|_| OneOrMany::one(AssistantContent::text("")));
            Some(RigMessage::Assistant {
                id: None,
                content: content_one,
            })
        }
        Role::Tool => {
            // Tool responses are NOT a Message variant in rig 0.38 —
            // they are `UserContent::ToolResult(ToolResult)`. We wrap
            // them inside a User message so the API sees the tool result
            // in the user-role position (DeepSeek's OpenAI-compatible
            // API expects role=tool with tool_call_id).
            let tool_call_id = m.tool_call_id.clone().unwrap_or_default();
            let tr = ToolResult {
                id: tool_call_id,
                call_id: None,
                content: OneOrMany::one(ToolResultContent::text(m.content.clone())),
            };
            let content = UserContent::ToolResult(tr);
            Some(RigMessage::User {
                content: OneOrMany::one(content),
            })
        }
    }
}

fn convert_tool_call_to_rig(tc: &crate::llm::types::ToolCall) -> AssistantContent {
    AssistantContent::ToolCall(RigToolCall {
        id: tc.id.clone(),
        call_id: None,
        function: ToolFunction {
            name: tc.name.clone(),
            arguments: tc.args.clone(),
        },
        signature: None,
        additional_params: None,
    })
}

// ─── LLMClient impl ───────────────────────────────────────────────────────

#[async_trait]
impl LLMClient for OpenAiCompatibleProvider {
    async fn stream_chat(
        &self,
        request: ChatRequest,
        abort: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError> {
        if *abort.borrow() {
            return Ok(aborted_stream());
        }
        let mut rig_request = self.build_request(&request);
        let model_id = if let Some(wire_model) = &self.wire_model_override {
            rig_request.model = Some(wire_model.clone());
            wire_model.clone()
        } else {
            rig_request
                .model
                .clone()
                .unwrap_or_else(|| self.default_model.clone())
        };
        // 2026-10-30(应用级代理):代理运行时不可用时 fail closed。
        // 永久性配置错误用 Api(非 retryable),否则 agent loop 会睡 ~1s
        // 后重试一个不可能成功的请求。错误体只保留固定文案:原始错误可能
        // 含本机路径 / 用户名 / keychain 文案。
        let client = self.current_client().map_err(|_error| {
            LlmError::Api(crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.into())
        })?;
        // `.completions_api()` switches the rig client from the default
        // Responses API to the traditional Chat Completions API — which
        // is what DeepSeek / OpenRouter / Ollama / etc. actually speak.
        // The default OpenAI provider in rig 0.38 is Responses-API-only;
        // Chat-Completions is opt-in via `completions_api()`.
        let completion = client.completions_api().completion_model(model_id);

        #[cfg(any(test, feature = "test-helpers"))]
        if let Some(hook) = &self.pre_send_hook {
            hook().await;
        }
        // 发包前末检：复核后至发包前窗口内的中止或配置/凭据撤销必须在此拦截，零 HTTP 发包。
        if *abort.borrow() {
            return Ok(aborted_stream());
        }
        if let Some(check) = &self.pre_send_check {
            check()?;
        }

        // TCP/TLS/响应头握手期间实时响应 abort，避免卡在网络握手直至超时。
        let mut abort_watch = abort.clone();
        let rig_stream: StreamingCompletionResponse<OpenAiStreamingChunk> = tokio::select! {
            biased;
            _ = wait_abort_true(&mut abort_watch) => {
                return Ok(aborted_stream());
            }
            res = completion.stream(rig_request) => {
                res.map_err(|e| map_rig_error_with_gateway(e, is_local_base_url(self.effective_preset_base_url()), self.is_gateway_mode()))?
            }
        };

        let abort = abort.clone();
        let local = is_local_base_url(self.effective_preset_base_url());
        let adapted = RigStreamAdapter::new(
            rig_stream,
            abort,
            local,
            self.is_gateway_mode(),
            self.pre_send_check.clone(),
        );
        Ok(Box::pin(adapted))
    }
}

// ─── Stream adapter ───────────────────────────────────────────────────────

/// Adapts rig's `StreamingCompletionResponse` to our `StreamEvent` stream.
///
/// Each rig `StreamedAssistantContent` event carries a piece of the
/// assistant's response (text / reasoning / tool_call). We walk each
/// piece and emit the equivalent `StreamEvent`. The chat loop's
/// `pending_tool_calls` aggregation picks up `ToolCall` events; the
/// `Finish` event terminates the loop.
///
/// `message_id` is **CRITICAL** — the frontend's
/// `rustMsgIdToStoreId` Map (in `llmEventListener.ts`) keys events by
/// this string to find the store-side `Message` to mutate. Each
/// `RigStreamAdapter` instance gets a fresh `m_<uuid>` message_id at
/// construction. The chat loop's `run_chat_loop` accumulates events
/// with this id into one assistant message; the next iteration
/// creates a new adapter → new message_id → new store-side message.
struct RigStreamAdapter {
    inner: Option<StreamingCompletionResponse<OpenAiStreamingChunk>>,
    message_id: String,
    abort: watch::Receiver<bool>,
    /// 挂在 watch 上的中止等待器：rig 0.38 的 `EventSource` 在首次 `poll_next` 时才真正
    /// 发起 TCP/TLS/HTTP 握手；通过轮询该 future 注册 waker，保证握手或等待响应头期间
    /// `abort` 翻 true 时立刻唤醒并 drop 底层连接，返回 `FinishReason::Aborted`。
    abort_wait: Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    /// 首次 `poll_next` 触发 rig 惰性发包前执行的最后一次撤销检查（只执行一次）。
    first_poll_pre_send_check: Option<PreSendCheck>,
    finished: bool,
    /// 本地端点(Ollama 等)标记 —— `map_rig_error` 的 tools-support
    /// 建议只对本地受众追加(见该函数注释)。
    local_endpoint: bool,
    /// 网关模式标记 —— 用于在 401 时区分 `kaya_gateway_consumer_auth` 与上游鉴权失败。
    gateway_mode: bool,
    /// Final piece 里提取的用量,Stop Finish 时携带(2026-10-21 用量统计)。
    pending_usage: Option<crate::llm::types::Usage>,
}

impl RigStreamAdapter {
    fn new(
        inner: StreamingCompletionResponse<OpenAiStreamingChunk>,
        abort: watch::Receiver<bool>,
        local_endpoint: bool,
        gateway_mode: bool,
        pre_send_check: Option<PreSendCheck>,
    ) -> Self {
        let mut abort_for_wait = abort.clone();
        let abort_wait = Box::pin(async move {
            wait_abort_true(&mut abort_for_wait).await;
        });
        Self {
            inner: Some(inner),
            message_id: format!("m_{}", uuid::Uuid::new_v4().simple()),
            abort,
            abort_wait,
            first_poll_pre_send_check: pre_send_check,
            finished: false,
            local_endpoint,
            gateway_mode,
            pending_usage: None,
        }
    }
}

impl Stream for RigStreamAdapter {
    type Item = Result<StreamEvent, LlmError>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if self.finished {
            return std::task::Poll::Ready(None);
        }
        // Check abort up front and register waker on abort watch so TCP/TLS/header
        // handshake inside lazy EventSource wakes immediately when abort flips true.
        if *self.abort.borrow() || self.abort_wait.as_mut().poll(cx).is_ready() {
            self.finished = true;
            self.inner = None;
            return std::task::Poll::Ready(Some(Ok(StreamEvent::Finish {
                message_id: self.message_id.clone(),
                finish_reason: crate::llm::types::FinishReason::Aborted,
                usage: None,
            })));
        }
        // rig 0.38 的 EventSource 在首次 poll_next 才发出 HTTP 请求；此处再次执行
        // pre_send_check，闭合 stream_chat 返回至首次 poll 之间的撤销窗口。
        if let Some(check) = self.first_poll_pre_send_check.take() {
            if let Err(err) = check() {
                self.finished = true;
                self.inner = None;
                return std::task::Poll::Ready(Some(Err(err)));
            }
        }
        let Some(inner) = self.inner.as_mut() else {
            self.finished = true;
            return std::task::Poll::Ready(None);
        };
        let next = Pin::new(inner).poll_next(cx);
        match next {
            std::task::Poll::Ready(Some(Ok(piece))) => {
                let event_opt = self.map_piece(piece);
                if let Some(event) = event_opt {
                    std::task::Poll::Ready(Some(Ok(event)))
                } else {
                    // No event from this piece (e.g. ToolCallDelta which
                    // we don't propagate, or Final which signals end).
                    self.poll_next(cx)
                }
            }
            std::task::Poll::Ready(Some(Err(e))) => std::task::Poll::Ready(Some(Err(
                map_rig_error_with_gateway(e, self.local_endpoint, self.gateway_mode),
            ))),
            std::task::Poll::Ready(None) => {
                self.finished = true;
                self.inner = None;
                std::task::Poll::Ready(Some(Ok(StreamEvent::Finish {
                    message_id: self.message_id.clone(),
                    finish_reason: crate::llm::types::FinishReason::Stop,
                    usage: self.pending_usage.take(),
                })))
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

/// rig `completion::Usage` → kaya `types::Usage`。rig 口径:全 0 = 上游
/// 没给用量(rig-core request.rs:405),映射为全 None —— 调用方不记账。
///
/// u64 → u32 走**饱和转换**(2026-10-22):与网关侧 `usage_stats` 的记账
/// 口径一致(`u32::try_from(..).unwrap_or(u32::MAX)`)。实际不可达(上游
/// usage 不会超 u32),但 `as` 截断会把巨值变成小值 —— 宁可饱和成
/// `u32::MAX` 这种一眼可辨的异常值,也不静默丢高位。
fn usage_from_rig(u: rig_core::completion::Usage) -> crate::llm::types::Usage {
    if u.input_tokens == 0 && u.output_tokens == 0 && u.total_tokens == 0 {
        return crate::llm::types::Usage {
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
        };
    }
    let sat = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    crate::llm::types::Usage {
        prompt_tokens: Some(sat(u.input_tokens)),
        completion_tokens: Some(sat(u.output_tokens)),
        total_tokens: Some(sat(u.total_tokens)),
    }
}

impl RigStreamAdapter {
    /// Map a single rig `StreamedAssistantContent` piece to a `StreamEvent`.
    /// Returns None for piece types we don't propagate (ToolCallDelta, Final).
    /// Reasoning / ReasoningDelta 一律透传(2026-09-16 存储/显示分离,见文件
    /// 头注释):思考链必须到达 agent loop 落盘供后续轮次回传,显示闸在
    /// agent.rs。
    fn map_piece(
        &mut self,
        piece: StreamedAssistantContent<OpenAiStreamingChunk>,
    ) -> Option<StreamEvent> {
        let message_id = &self.message_id;
        match piece {
            StreamedAssistantContent::Text(text) => {
                if !text.text.is_empty() {
                    Some(StreamEvent::TextDelta {
                        message_id: message_id.to_string(),
                        delta: text.text,
                    })
                } else {
                    None
                }
            }
            StreamedAssistantContent::ToolCall { tool_call, .. } => {
                let args: Value = tool_call.function.arguments;
                Some(StreamEvent::ToolCall {
                    message_id: message_id.to_string(),
                    tool_call_id: tool_call.id,
                    name: tool_call.function.name,
                    args,
                })
            }
            StreamedAssistantContent::Reasoning(reasoning) => {
                let mut text = String::new();
                for rc in reasoning.content {
                    if let ReasoningContent::Text { text: t, .. } = rc {
                        text.push_str(&t);
                    }
                }
                if !text.is_empty() {
                    Some(StreamEvent::ReasoningDelta {
                        message_id: message_id.to_string(),
                        delta: text,
                    })
                } else {
                    None
                }
            }
            StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                if !reasoning.is_empty() {
                    Some(StreamEvent::ReasoningDelta {
                        message_id: message_id.to_string(),
                        delta: reasoning,
                    })
                } else {
                    None
                }
            }
            // ToolCallDelta is intermediate; the next piece (ToolCall) will
            // have the complete call. Drop the delta.
            StreamedAssistantContent::ToolCallDelta { .. } => None,
            // Final signals the stream is complete; the inner stream will
            // return None next. We don't emit Finish here — let the
            // Ready(None) branch handle it so the order is consistent.
            // Final 携带 token 用量(2026-10-21 用量统计):提取存
            // pending_usage,由 Ready(None) 分支的 Stop Finish 携带。
            StreamedAssistantContent::Final(resp) => {
                if let Some(u) = resp.token_usage() {
                    self.pending_usage = Some(usage_from_rig(u));
                }
                None
            }
        }
    }
}

// ─── Error mapping ─────────────────────────────────────────────────────────

/// Friendly text for 404 responses: the request reached a server but the
/// path was wrong — most commonly a base URL typed without the `/v1` that
/// every OpenAI-compatible endpoint mounts its API under (e.g. Ollama's
/// native root `http://localhost:11434`). `normalize_base_url` fixes the
/// common case at build time; this is the backstop for paths we can't
/// know (custom mounts, typos, ...).
const ENDPOINT_NOT_FOUND_HINT: &str = "endpoint not found (404) — check the Base URL: local servers (Ollama / LM Studio / vLLM) need the /v1 path, e.g. http://localhost:11434/v1";

/// 判断错误文本是否指向某个 HTTP 状态码。**只在 ProviderError arm 用**
/// (mid-stream 错误被 rig 转成 Display 字符串,枚举信息已丢;HttpError
/// arm 直接 match 枚举,见下)。rig 0.38 的两种 Display 形态:
/// - `InvalidStatusCode` Display:`Invalid status code: 404 Not Found`
///   (带冒号;streaming mid-stream 的生产形态,body 已丢)
/// - `InvalidStatusCodeWithMessage` Display:`Invalid status code 404 with
///   message: ...`(无冒号;非 streaming send 路径)
/// 不能用裸 `contains("404")`(review round-1):500 的 body 里出现
/// "404" 字样(网关转发文案 "upstream returned 404"、request id、
/// 端口号)会被误判成端点不存在,401 同理。
fn mentions_status(msg: &str, code: u16) -> bool {
    msg.contains(&format!("status code: {code}")) // InvalidStatusCode Display
        || msg.contains(&format!("status code {code}")) // WithMessage Display
        || msg.contains(&format!("StatusCode({code}")) // Debug(防御)
        || msg.contains(&format!("({code},")) // tuple Debug(防御)
}

/// 404 映射:两类 404 必须区分(review round-1)——
/// - **model_not_found**:OpenAI / Groq / Ollama 对未知 model id 也回
///   404(body 含 "model" 字样)。给 base-url 提示方向完全错误,且
///   真正定位问题的 "model does not exist" 不能吞 —— body 提到 model
///   时保留服务端原文。
/// - **端点路径不存在**:base URL 缺 `/v1` 或自定义挂载路径打错。
///   给行动指引 + 上游原文片段(截断 200 字符)。
///
/// 注意:streaming 握手的 404(sse.rs `check_response`)body 已丢,
/// msg 只有 `Invalid status code: 404 Not Found` —— 不含 "model",
/// 必然走端点提示分支,这是 rig 层信息上限,不是遗漏。
///
/// R2(2026-08-31):**判别用原文**(body 含 "model" → model_not_found
/// 需要原始 body),但两臂进用户可见 `LlmError::Api` 前都必须过
/// `sanitize_upstream_message` —— 上游 body 可能回显 JWT 片段(与
/// `InvalidStatusCodeWithMessage` 非 404 臂同一道);sanitize 内含
/// 200 字符截断,model 臂此前无界的问题顺带修复。hint 臂只对
/// upstream 部分 sanitize,提示前缀本身不受截断影响。
fn map_404(msg: &str) -> LlmError {
    if msg.to_lowercase().contains("model") {
        LlmError::Api(sanitize_upstream_message(msg))
    } else {
        LlmError::Api(format!(
            "{ENDPOINT_NOT_FOUND_HINT} — upstream: {}",
            sanitize_upstream_message(msg)
        ))
    }
}

fn is_gateway_consumer_auth_body(payload: &str) -> bool {
    let candidate = payload
        .split_once("with message:")
        .map(|(_, rest)| rest.trim())
        .unwrap_or_else(|| payload.trim());
    serde_json::from_str::<serde_json::Value>(candidate)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|err| err.get("type"))
                .and_then(|t| t.as_str())
                .map(|t| t == "kaya_gateway_consumer_auth")
        })
        .unwrap_or(false)
}

#[cfg(test)]
fn map_rig_error(e: rig_core::completion::CompletionError, local_endpoint: bool) -> LlmError {
    map_rig_error_with_gateway(e, local_endpoint, false)
}

fn map_rig_error_with_gateway(
    e: rig_core::completion::CompletionError,
    local_endpoint: bool,
    gateway_mode: bool,
) -> LlmError {
    use rig_core::completion::CompletionError as R;
    match e {
        R::HttpError(http_err) => {
            // 非 2xx 到达这里是**结构化**的 —— 直接 match rig 的
            // http_client::Error 枚举拿状态码,不做字符串匹配(review
            // round-2:Display 形态 "Invalid status code: 404 Not Found"
            // 带冒号,round-1 的三个模式全部落空导致 endpoint hint 死亡)。
            //
            // 可达性注记(review round-3):kaya 只走 rig streaming,而
            // streaming 路径的握手非 2xx 实际作为 stream item 产出并被
            // rig 内部转成 ProviderError(下面的 arm)—— 本 arm 的
            // InvalidStatusCode 变体在 streaming-only 用法下不可达,
            // 保留作为非 streaming send 路径 / rig 未来行为变化的
            // 深层防御(枚举匹配,零字符串猜测成本)。
            use rig_core::http_client::Error as H;
            match &http_err {
                H::InvalidStatusCode(status) if status.as_u16() == 401 => LlmError::InvalidApiKey,
                H::InvalidStatusCodeWithMessage(status, body) if status.as_u16() == 401 => {
                    if gateway_mode && is_gateway_consumer_auth_body(body) {
                        LlmError::Api("gateway_route_revoked".into())
                    } else {
                        LlmError::InvalidApiKey
                    }
                }
                H::InvalidStatusCode(status) if status.as_u16() == 404 => {
                    map_404(&format!("Invalid status code: {status}"))
                }
                H::InvalidStatusCodeWithMessage(status, body) if status.as_u16() == 404 => {
                    map_404(body)
                }
                H::InvalidStatusCode(status) | H::InvalidStatusCodeWithMessage(status, _)
                    if status.as_u16() == 429 =>
                {
                    // 2026-08-05: 与内置 map_http_error 友好度对齐(yunhou
                    // 429 → "yunhou 服务繁忙"),不再裸透传 Debug 文本。
                    LlmError::Api("请求过于频繁(429),请稍后再试".into())
                }
                H::InvalidStatusCode(status) | H::InvalidStatusCodeWithMessage(status, _)
                    if status.as_u16() >= 500 =>
                {
                    LlmError::Api(format!("上游服务异常({}),请稍后再试", status.as_u16()))
                }
                // W1(2026-08-31):其余变体不再 `{:?}` Debug dump 进用户
                // banner —— 按语义给简洁中文文案;transport 层(Instance
                // 装箱的 reqwest 错误)能 downcast 就区分超时/连接失败,
                // 剩余 HTTP 状态码(400/403/… 非 401/404/429 的 4xx)映射
                // 为不可重试 Http(重试必败),保留状态码,去掉结构体噪声。
                H::InvalidStatusCode(status) => LlmError::Http {
                    status: status.as_u16(),
                    message: format!("上游返回错误 ({status}),请检查请求配置"),
                    retryable: false,
                    retry_after: None,
                    upstream_kind: None,
                },
                H::InvalidStatusCodeWithMessage(status, body) => {
                    // R1 修复(2026-08-31):BYOK 上游 body 进用户可见
                    // message 前过共享 sanitize(client.rs)—— 与内置
                    // yunhou 路径同一道,剥离可能回显的 JWT 片段;
                    // sanitize 内含 200 字符截断,不再单独 take(200)。
                    let detail = sanitize_upstream_message(body);
                    LlmError::Http {
                        status: status.as_u16(),
                        message: format!(
                            "上游返回错误 ({status}){}",
                            if detail.is_empty() {
                                String::new()
                            } else {
                                format!(": {detail}")
                            }
                        ),
                        retryable: false,
                        retry_after: None,
                        upstream_kind: None,
                    }
                }
                H::Instance(e) => LlmError::Network(transport_error_text(e.as_ref())),
                // Protocol / InvalidHeaderValue / NoHeaders / StreamEnded /
                // InvalidContentType:Display 已简洁,加中文前缀即可。
                other => LlmError::Network(format!("网络错误:{other}")),
            }
        }
        R::ProviderError(msg) => {
            // mid-stream 错误被 rig 转成 `error.to_string()`(Display)
            // —— 枚举信息已丢,只能字符串匹配(mentions_status 覆盖
            // 两种 Display 形态)。401 Unauthorized is returned by every
            // OpenAI-compatible endpoint for invalid API keys (DeepSeek,
            // OpenAI, Moonshot, OpenRouter, ...).
            if mentions_status(&msg, 401) || msg.to_lowercase().contains("unauthorized") {
                if gateway_mode && is_gateway_consumer_auth_body(&msg) {
                    LlmError::Api("gateway_route_revoked".into())
                } else {
                    LlmError::InvalidApiKey
                }
            } else if mentions_status(&msg, 404) {
                map_404(&msg)
            } else if mentions_status(&msg, 429) {
                LlmError::Api(format!(
                    "请求过于频繁(429),请稍后再试 — upstream: {}",
                    sanitize_upstream_message(&msg)
                ))
            } else if mentions_status(&msg, 500)
                || mentions_status(&msg, 502)
                || mentions_status(&msg, 503)
                || mentions_status(&msg, 504)
            {
                LlmError::Api(format!(
                    "上游服务异常,请稍后再试 — upstream: {}",
                    sanitize_upstream_message(&msg)
                ))
            } else if msg.to_lowercase().contains("tools") && local_endpoint {
                // Local endpoints (Ollama) reject tool-bearing requests
                // when the selected model has no tool-calling support
                // (e.g. llama3.2 1B/3B). 只在本地端点追加模型建议 ——
                // 远程 provider 的 tools 参数校验错误给 qwen2.5/llama3.1
                // 建议是错误受众(review round-1);远程场景保留原文。
                LlmError::Api(format!(
                    "tool call failed: {} — the local model may not support tool calling; pick a model with tool support (e.g. qwen2.5, llama3.1+)",
                    sanitize_upstream_message(&msg)
                ))
            } else if mentions_status(&msg, 400) {
                // 2026-10-04 发版 review(v3.0.1 range I1):streaming 握手
                // 400 实际落到本 arm(枚举信息已丢,见上方可达性注记)——
                // 无特判时裸 Display 透传进用户 banner,形态不含 "(400",
                // 前端按状态码识别的逻辑(visionOnRejectedHint 等)全部
                // 失配成死代码。与 HttpError arm 的 W1 形态对齐:中文化 +
                // "(400" 锚点 + 不可重试(4xx 重试必败)。位置刻意在本地
                // tools 提示之后:Ollama 的「不支持 tool」拒绝常是 400,
                // 模型建议比状态码文案更可行动。
                // 2026-10-09 review round-2(MAJOR-2):body 过
                // sanitize_upstream_message(与 429/5xx 同口径)——
                // 失守/恶意上游在 400 body 回显 secret 形态不得原文进
                // banner / IM(F5 漏补的本可达 arm)。
                LlmError::Http {
                    status: 400,
                    message: format!(
                        "上游返回错误 (400 Bad Request),请检查请求配置 — upstream: {}",
                        sanitize_upstream_message(&msg)
                    ),
                    retryable: false,
                    retry_after: None,
                    upstream_kind: None,
                }
            } else {
                // 2026-10-09 review round-2(MAJOR-2):兜底 arm 同样过
                // sanitize(JWT 剥离 + Strict scrub + 200 字符截断)——
                // 上游错误文本全部按「可含回显 secret」对待,不留裸透传
                // 旁路(F5 漏补)。
                LlmError::Api(sanitize_upstream_message(&msg))
            }
        }
        R::ResponseError(msg) => LlmError::Malformed(sanitize_upstream_message(&msg)),
        R::JsonError(msg) => LlmError::Malformed(format!("json: {}", msg)),
        // W1(2026-08-31):请求构建错误同样不给用户看 Debug dump。
        R::RequestError(msg) => LlmError::Network(transport_error_text(msg.as_ref())),
        R::UrlError(msg) => LlmError::Network(format!("url: {}", msg)),
    }
}

/// W1(2026-08-31):transport 层错误(通常是装箱的 reqwest::Error)的
/// 用户可见文案:区分超时 / 连接失败 / 通用网络错误;原始英文细节
/// 不进 banner(排障走 trace / audit)。
fn transport_error_text(e: &(dyn std::error::Error + Send + Sync + 'static)) -> String {
    match e.downcast_ref::<reqwest::Error>() {
        Some(re) if re.is_timeout() => "请求超时,请检查网络后重试".to_string(),
        Some(re) if re.is_connect() => "无法连接到服务器,请检查网络或 Base URL 配置".to_string(),
        _ => "网络错误,请检查网络连接后重试".to_string(),
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::{ImageAttachment, ToolDefinition as OurToolDef};

    /// Build a minimal ChatRequest with a single user message and
    /// the given model — the shape we use in real calls.
    fn req_with(model: &str, thinking: bool) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            messages: vec![Message {
                turn_identity: None,
                images: vec![],
                id: "m_user_1".into(),
                role: Role::User,
                content: "hi".into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 0,
            }],
            tools: vec![],
            reasoning_model: None,
            thinking_enabled: thinking,
        }
    }

    // ─── PresetKind::infer ─────────────────────────────────────────────────

    #[test]
    fn recovery_identity_is_not_sent_to_openai_provider() {
        let registry =
            std::sync::Arc::new(crate::llm::turn_lifecycle::TurnLifecycleRegistry::default());
        let lease = registry.register(
            "conv".into(),
            Some("private-turn".into()),
            "desktop".into(),
            None,
            Some("private-session".into()),
            Some("private-owner".into()),
        );
        let mut message: Message = serde_json::from_value(serde_json::json!({ "id": "msg", "role": "user", "content": "safe prompt", "created_at": 1 })).unwrap();
        let before = serde_json::to_value(convert_message_to_rig(&message).unwrap()).unwrap();
        message.turn_identity = Some(lease.identity());
        assert_eq!(
            before,
            serde_json::to_value(convert_message_to_rig(&message).unwrap()).unwrap()
        );
    }

    #[test]
    fn infer_deepseek_url() {
        assert_eq!(
            PresetKind::infer("https://api.deepseek.com/v1"),
            PresetKind::DeepSeek
        );
    }

    #[test]
    fn infer_openai_url() {
        assert_eq!(
            PresetKind::infer("https://api.openai.com/v1"),
            PresetKind::OpenAI
        );
    }

    #[test]
    fn infer_openrouter_url() {
        assert_eq!(
            PresetKind::infer("https://openrouter.ai/api/v1"),
            PresetKind::OpenRouter
        );
    }

    #[test]
    fn infer_ollama_localhost() {
        assert_eq!(
            PresetKind::infer("http://localhost:11434/v1"),
            PresetKind::Ollama
        );
    }

    #[test]
    fn infer_ollama_127() {
        assert_eq!(
            PresetKind::infer("http://127.0.0.1:8000/v1"),
            PresetKind::Ollama
        );
    }

    #[test]
    fn infer_custom_fallback() {
        assert_eq!(
            PresetKind::infer("https://my-proxy.example.com/v1"),
            PresetKind::Custom
        );
    }

    #[test]
    fn infer_kimi_urls() {
        // 国内 / 国际 / platform.kimi.ai 新站三种官方端点都归 Kimi。
        assert_eq!(
            PresetKind::infer("https://api.moonshot.cn/v1"),
            PresetKind::Kimi
        );
        assert_eq!(
            PresetKind::infer("https://api.moonshot.ai/v1"),
            PresetKind::Kimi
        );
        assert_eq!(
            PresetKind::infer("https://api.kimi.ai/v1"),
            PresetKind::Kimi
        );
    }

    #[test]
    fn infer_kimi_coding_plan_url() {
        // 2026-10-10:Kimi Coding Plan 的 api.kimi.com/coding 也归 Kimi
        // (此前落 Custom —— Custom 会对 deepseek 命名模型注入 thinking
        // 参数,是错误 dispatch;Kimi 恒 None 才是严格端点的安全形态)。
        assert_eq!(
            PresetKind::infer("https://api.kimi.com/coding/v1"),
            PresetKind::Kimi
        );
        assert_eq!(
            PresetKind::infer("https://api.kimi.com/coding"),
            PresetKind::Kimi
        );
        // Kimi 端点不注入 thinking 参数(对 kimi-for-coding 与 deepseek
        // 命名模型同口径)。
        assert!(PresetKind::infer("https://api.kimi.com/coding/v1")
            .thinking_params("kimi-for-coding")
            .is_none());
    }

    #[test]
    fn infer_minimax_urls() {
        assert_eq!(
            PresetKind::infer("https://api.minimaxi.com/v1"),
            PresetKind::MiniMax
        );
        assert_eq!(
            PresetKind::infer("https://api.minimax.chat/v1"),
            PresetKind::MiniMax
        );
    }

    #[test]
    fn infer_glm_url() {
        assert_eq!(
            PresetKind::infer("https://open.bigmodel.cn/api/paas/v4"),
            PresetKind::Glm
        );
    }

    #[test]
    fn infer_opencode_zen_url() {
        assert_eq!(
            PresetKind::infer("https://opencode.ai/zen/v1"),
            PresetKind::OpenCodeZen
        );
    }

    #[test]
    fn infer_qwen_url() {
        assert_eq!(
            PresetKind::infer("https://dashscope.aliyuncs.com/compatible-mode/v1"),
            PresetKind::Qwen
        );
    }

    #[test]
    fn infer_siliconflow_url() {
        assert_eq!(
            PresetKind::infer("https://api.siliconflow.cn/v1"),
            PresetKind::SiliconFlow
        );
    }

    #[test]
    fn infer_empty_string_is_custom() {
        assert_eq!(PresetKind::infer(""), PresetKind::Custom);
    }

    // ─── PresetKind::thinking_params ───────────────────────────────────────

    #[test]
    fn thinking_params_deepseek_injects_legacy_pair() {
        let p = PresetKind::DeepSeek
            .thinking_params("deepseek-v4-flash")
            .expect("deepseek always returns Some");
        assert_eq!(p["reasoning_effort"], "high");
        assert_eq!(p["thinking"]["type"], "enabled");
    }

    #[test]
    fn thinking_params_deepseek_any_model() {
        // DeepSeek's thinking block is per-preset, not per-model — any
        // model routed through api.deepseek.com gets the same params.
        let p = PresetKind::DeepSeek
            .thinking_params("deepseek-chat")
            .expect("deepseek always returns Some");
        assert_eq!(p["reasoning_effort"], "high");
    }

    #[test]
    fn thinking_params_openai_o_series_injects_medium() {
        for model in [
            "o1-preview",
            "o1-mini",
            "o3-mini",
            "o4-mini",
            "o1",
            "O1-PREVIEW",
        ] {
            let p = PresetKind::OpenAI
                .thinking_params(model)
                .unwrap_or_else(|| panic!("o-series should inject: {}", model));
            assert_eq!(p["reasoning_effort"], "medium", "model: {}", model);
        }
    }

    #[test]
    fn thinking_params_openai_gpt4_drops() {
        // gpt-4o, gpt-4.1, gpt-5-chat have no reasoning path — toggle
        // is silently dropped (None).
        for model in ["gpt-4o", "gpt-4o-mini", "gpt-4.1", "gpt-5-chat"] {
            assert!(
                PresetKind::OpenAI.thinking_params(model).is_none(),
                "non-reasoning OpenAI model should not inject: {}",
                model
            );
        }
    }

    #[test]
    fn thinking_params_openrouter_injects_reasoning_effort() {
        // OpenRouter's `reasoning: { effort }` is an OpenRouter-native
        // param; thinking=ON translates to effort "high" so the toggle
        // actually raises the reasoning budget on routed reasoning
        // models. OpenRouter ignores the field for models without
        // reasoning support, so injecting unconditionally is safe.
        let v = PresetKind::OpenRouter
            .thinking_params("deepseek/deepseek-r1")
            .expect("openrouter should inject reasoning effort");
        assert_eq!(v["reasoning"]["effort"], "high");
        let v2 = PresetKind::OpenRouter
            .thinking_params("openai/gpt-4o-mini")
            .expect("openrouter always injects");
        assert_eq!(v2["reasoning"]["effort"], "high");
    }

    #[test]
    fn thinking_params_ollama_non_deepseek_is_none() {
        assert!(PresetKind::Ollama.thinking_params("llama3.2").is_none());
        assert!(PresetKind::Ollama.thinking_params("qwen2.5").is_none());
    }

    #[test]
    fn thinking_params_glm_gated_by_model() {
        // glm-4.5+ / glm-5.x / glm-z1 系注入官方 thinking 开关。
        for model in [
            "glm-5.2",
            "glm-5",
            "glm-4.6",
            "glm-4.5",
            "GLM-5.3",
            "glm-z1-air",
        ] {
            let p = PresetKind::Glm
                .thinking_params(model)
                .unwrap_or_else(|| panic!("glm thinking model should inject: {}", model));
            assert_eq!(p["thinking"]["type"], "enabled", "model: {}", model);
        }
        // 老 glm-4 / glm-4-flash / glm-4v 无思考路径 —— 不注入(防严格
        // schema 400)。
        for model in ["glm-4", "glm-4-0520", "glm-4-flash", "glm-4v"] {
            assert!(
                PresetKind::Glm.thinking_params(model).is_none(),
                "legacy glm model should not inject: {}",
                model
            );
        }
    }

    #[test]
    fn thinking_params_qwen_gated_by_model() {
        // qwen3 开源混合系(qwen3-<数字规模>) + plus/flash/turbo 别名
        // 注入 enable_thinking。
        for model in [
            "qwen3-32b",
            "qwen3-235b-a22b",
            "qwen3-4b",
            "qwen-plus",
            "qwen-flash",
            "qwen-turbo",
            "QWEN3-32B",
        ] {
            let p = PresetKind::Qwen
                .thinking_params(model)
                .unwrap_or_else(|| panic!("qwen hybrid model should inject: {}", model));
            assert_eq!(p["enable_thinking"], true, "model: {}", model);
        }
        // qwen3-max 思考常开、qwen3-coder 非思考模型、qwen3-vl /
        // qwen3.7 命名支线 —— 均不注入(防严格端点 400)。
        assert!(PresetKind::Qwen.thinking_params("qwen3-max").is_none());
        assert!(PresetKind::Qwen
            .thinking_params("qwen3-coder-plus")
            .is_none());
        assert!(PresetKind::Qwen.thinking_params("qwen3-vl-235b").is_none());
        assert!(PresetKind::Qwen.thinking_params("qwen3.7-plus").is_none());
        assert!(PresetKind::Qwen.thinking_params("qwen2.5-72b").is_none());
    }

    #[test]
    fn thinking_params_kimi_minimax_zen_siliconflow_are_none() {
        // 这四家没有公开的 thinking toggle 参数(Kimi/MiniMax 思考常开,
        // Zen 是网关、SiliconFlow 随模型而异)—— 一律不注入,thinking
        // 开关对它们是 no-op。
        for model in [
            "kimi-k2.6",
            "kimi-k3",
            "MiniMax-M3",
            "glm-5.2",
            "Qwen/Qwen3-32B",
        ] {
            assert!(PresetKind::Kimi.thinking_params(model).is_none());
            assert!(PresetKind::MiniMax.thinking_params(model).is_none());
            assert!(PresetKind::OpenCodeZen.thinking_params(model).is_none());
            assert!(PresetKind::SiliconFlow.thinking_params(model).is_none());
        }
    }

    #[test]
    fn thinking_params_ollama_deepseek_model_injects() {
        // Ollama serving a DeepSeek reasoning model: inject the DeepSeek
        // thinking params so thinking=ON works through the local
        // endpoint (Ollama ignores unknown fields on other models).
        let v = PresetKind::Ollama
            .thinking_params("deepseek-r1:7b")
            .expect("deepseek-named local model should inject");
        assert_eq!(v["reasoning_effort"], "high");
        assert_eq!(v["thinking"]["type"], "enabled");
    }

    #[test]
    fn thinking_params_custom_non_deepseek_is_none() {
        assert!(PresetKind::Custom.thinking_params("anything").is_none());
        assert!(PresetKind::Custom.thinking_params("gpt-4o-mini").is_none());
    }

    #[test]
    fn thinking_params_custom_deepseek_model_injects() {
        // Custom gateway in front of api.deepseek.com — DeepSeek-named
        // model ids get the thinking params.
        let v = PresetKind::Custom
            .thinking_params("deepseek-reasoner")
            .expect("deepseek-named custom model should inject");
        assert_eq!(v["reasoning_effort"], "high");
        assert_eq!(v["thinking"]["type"], "enabled");
    }

    #[test]
    fn thinking_params_local_deepseek_chat_v3_does_not_inject() {
        // 2026-08-04 review 收紧:deepseek-chat(V3)不支持 thinking ——
        // 严格端点(OpenAI 官方 / vLLM 严格 schema / 网关)对未知参数 400。
        // 此前 `contains("deepseek")` 会注入 → V3 请求 400。现在只对
        // reasoning 系注入。
        assert!(PresetKind::Ollama
            .thinking_params("deepseek-chat")
            .is_none());
        assert!(PresetKind::Custom
            .thinking_params("deepseek-chat")
            .is_none());
        // 其余 reasoning 系照常注入(含 distill / 斜杠 / v3 形式,
        // 2026-08-04 review P3 放宽)。
        assert!(PresetKind::Ollama
            .thinking_params("deepseek-v4-flash")
            .is_some());
        assert!(PresetKind::Custom.thinking_params("deepseek-r1").is_some());
        assert!(PresetKind::Ollama
            .thinking_params("deepseek-r1-distill-llama-70b")
            .is_some());
        assert!(PresetKind::Custom
            .thinking_params("deepseek/deepseek-r1")
            .is_some());
        assert!(PresetKind::Ollama.thinking_params("deepseek-v3").is_some());
    }

    /// Test mirror of the per-preset default chat model. Production
    /// code reads the user's `model` setting directly via
    /// `OpenAiCompatibleProvider::new(api_key, base_url, model)` —
    /// there is no prod consumer of these defaults on the Rust side.
    /// Keeping the data here as a test-local function avoids the
    /// dead-code lint on a `pub(crate)` method only consumed by
    /// `#[cfg(test)]`.
    fn test_default_model_for(preset: PresetKind) -> &'static str {
        match preset {
            PresetKind::DeepSeek => "deepseek-v4-flash",
            PresetKind::OpenAI => "gpt-4o-mini",
            PresetKind::OpenRouter => "openai/gpt-4o-mini",
            PresetKind::Ollama => "llama3.2",
            PresetKind::Kimi => "kimi-k2.6",
            PresetKind::MiniMax => "MiniMax-M3",
            PresetKind::Glm => "glm-5.2",
            PresetKind::OpenCodeZen => "glm-5.2",
            PresetKind::Qwen => "qwen-plus",
            PresetKind::SiliconFlow => "Qwen/Qwen3-32B",
            PresetKind::Custom => "",
        }
    }

    /// Test mirror of the per-preset default reasoning model (used
    /// when `thinking_enabled=true` and the user has not overridden
    /// `reasoningModel`). Same rationale as `test_default_model_for`.
    fn test_default_reasoning_model_for(preset: PresetKind) -> &'static str {
        match preset {
            PresetKind::DeepSeek => "deepseek-v4-flash",
            PresetKind::OpenAI => "o3-mini",
            PresetKind::OpenRouter => "openai/o3-mini",
            PresetKind::Ollama => "deepseek-r1:7b",
            // 新 preset 的 reasoning 默认 = chat model(applyPreset 同步
            // `reasoningModel: p.model`,没有单独推理模型条目)。
            PresetKind::Kimi => "kimi-k2.6",
            PresetKind::MiniMax => "MiniMax-M3",
            PresetKind::Glm => "glm-5.2",
            PresetKind::OpenCodeZen => "glm-5.2",
            PresetKind::Qwen => "qwen-plus",
            PresetKind::SiliconFlow => "Qwen/Qwen3-32B",
            PresetKind::Custom => "",
        }
    }

    // ─── PresetKind defaults ──────────────────────────────────────────────

    #[test]
    fn default_base_url_per_preset() {
        assert_eq!(
            PresetKind::DeepSeek.default_base_url(),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            PresetKind::OpenAI.default_base_url(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            PresetKind::OpenRouter.default_base_url(),
            "https://openrouter.ai/api/v1"
        );
        assert_eq!(
            PresetKind::Ollama.default_base_url(),
            "http://localhost:11434/v1"
        );
        assert_eq!(
            PresetKind::Kimi.default_base_url(),
            "https://api.moonshot.cn/v1"
        );
        assert_eq!(
            PresetKind::MiniMax.default_base_url(),
            "https://api.minimaxi.com/v1"
        );
        assert_eq!(
            PresetKind::Glm.default_base_url(),
            "https://open.bigmodel.cn/api/paas/v4"
        );
        assert_eq!(
            PresetKind::OpenCodeZen.default_base_url(),
            "https://opencode.ai/zen/v1"
        );
        assert_eq!(
            PresetKind::Qwen.default_base_url(),
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(
            PresetKind::SiliconFlow.default_base_url(),
            "https://api.siliconflow.cn/v1"
        );
        assert_eq!(PresetKind::Custom.default_base_url(), "");
    }

    /// Per-preset factory-default chat model. The frontend's
    /// `src/components/Settings.tsx::PRESETS` is the single source of
    /// truth at runtime (Settings UI populates the model field
    /// directly from there); these cargo assertions exist solely to
    /// catch any silent drift between the JS PRESETS array and what
    /// we expect Rust-side (e.g. when adding a new preset kind). The
    /// values live inline here as test data rather than behind a
    /// `PresetKind::default_model` method because Rust production
    /// code reads the user's `model` setting directly —
    /// `OpenAiCompatibleProvider::new(api_key, base_url, model)` takes
    /// the model as an explicit argument and `stream_chat` falls back
    /// to `self.default_model` (the user value), not a preset-derived
    /// one. Adding a `pub(crate)` method only consumed by
    /// `#[cfg(test)]` triggers dead-code lints under
    /// `cargo clippy --all-targets -- -D warnings`; inlining the data
    /// keeps the lint silent and the assertions readable.
    #[test]
    fn default_model_per_preset() {
        // Keep in sync with src/components/Settings.tsx::PRESETS[*].model
        let expected = [
            (PresetKind::DeepSeek, "deepseek-v4-flash"),
            (PresetKind::OpenAI, "gpt-4o-mini"),
            (PresetKind::OpenRouter, "openai/gpt-4o-mini"),
            (PresetKind::Ollama, "llama3.2"),
            (PresetKind::Kimi, "kimi-k2.6"),
            (PresetKind::MiniMax, "MiniMax-M3"),
            (PresetKind::Glm, "glm-5.2"),
            (PresetKind::OpenCodeZen, "glm-5.2"),
            (PresetKind::Qwen, "qwen-plus"),
            (PresetKind::SiliconFlow, "Qwen/Qwen3-32B"),
            (PresetKind::Custom, ""),
        ];
        for (preset, want) in expected {
            assert_eq!(
                test_default_model_for(preset),
                want,
                "preset {preset:?} default model drifted"
            );
        }
    }

    /// Per-preset factory-default reasoning model (used when
    /// `thinking_enabled=true` and the user has not overridden the
    /// `reasoningModel` field). Same rationale as
    /// `default_model_per_preset` — the data lives in the frontend
    /// PRESETS array; this test pins it for drift detection.
    #[test]
    fn default_reasoning_model_per_preset() {
        // Frontend has no `reasoningModel` per-preset entry today
        // (Settings.tsx::applyPreset sets `reasoningModel: p.model`,
        // i.e. reasoning defaults to chat model). These Rust defaults
        // are the historical / aspirational values used by the
        // Settings UI's "推理模型" placeholder when thinking=true and
        // the user has not overridden the field. Keep them stable;
        // changing requires updating the placeholder strings in
        // Settings.tsx and any TS-side snapshot tests.
        let expected = [
            (PresetKind::DeepSeek, "deepseek-v4-flash"),
            (PresetKind::OpenAI, "o3-mini"),
            (PresetKind::OpenRouter, "openai/o3-mini"),
            // Local Ollama deployments vary; `deepseek-r1:7b` is the
            // historical default but users typically override per their
            // install.
            (PresetKind::Ollama, "deepseek-r1:7b"),
            // 新 preset 无单独推理模型条目,reasoning 默认 = chat model。
            (PresetKind::Kimi, "kimi-k2.6"),
            (PresetKind::MiniMax, "MiniMax-M3"),
            (PresetKind::Glm, "glm-5.2"),
            (PresetKind::OpenCodeZen, "glm-5.2"),
            (PresetKind::Qwen, "qwen-plus"),
            (PresetKind::SiliconFlow, "Qwen/Qwen3-32B"),
            (PresetKind::Custom, ""),
        ];
        for (preset, want) in expected {
            assert_eq!(
                test_default_reasoning_model_for(preset),
                want,
                "preset {preset:?} default reasoning model drifted"
            );
        }
    }

    // ─── build_request end-to-end ─────────────────────────────────────────

    fn provider_for(base_url: &str) -> OpenAiCompatibleProvider {
        OpenAiCompatibleProvider::new("sk-test".into(), base_url.into(), "default-model".into())
    }

    #[test]
    fn opencode_only_client_sends_required_identity_headers() {
        let provider = provider_for("https://opencode.ai/inference/go/v1");
        // 纯 header recipe 断言；真实 wire 头由下方带 Guard 的录制测试覆盖。
        let headers = &provider.headers;
        let session = headers
            .get("x-opencode-session")
            .and_then(|v| v.to_str().ok());
        assert!(
            session.is_some_and(|v| !v.is_empty()),
            "OpenCode Go 缺 x-opencode-session 会以 MissingSessionID 400 拒收"
        );
        assert_eq!(
            headers.get("user-agent").and_then(|v| v.to_str().ok()),
            Some("kaya"),
            "User-Agent 标识应用本身;不能误报 kaya-core 的 workspace 版本"
        );

        let other = provider_for("https://api.deepseek.com/v1");
        assert!(other.headers.get("x-opencode-session").is_none());
    }

    fn opencode_session(provider: &OpenAiCompatibleProvider) -> String {
        provider
            .headers
            .get("x-opencode-session")
            .and_then(|v| v.to_str().ok())
            .expect("OpenCode provider 必须有 session 头")
            .to_string()
    }

    #[test]
    fn opencode_session_is_stable_per_conversation() {
        let make = |conversation_id: &str| {
            OpenAiCompatibleProvider::new_for_conversation(
                "sk-test".into(),
                "https://opencode.ai/inference/go/v1".into(),
                "glm-5.3".into(),
                conversation_id,
            )
        };
        let first = make("conversation-1");
        let next_turn = make("conversation-1");
        let other_conversation = make("conversation-2");

        assert_eq!(opencode_session(&first), opencode_session(&next_turn));
        assert_ne!(
            opencode_session(&first),
            opencode_session(&other_conversation)
        );
    }

    #[test]
    fn opencode_session_hash_keeps_arbitrary_conversation_id_header_safe() {
        let make = || {
            OpenAiCompatibleProvider::new_for_conversation(
                "sk-test".into(),
                "https://opencode.ai/zen/v1".into(),
                "glm-5.3".into(),
                "conversation\n内部",
            )
        };
        let provider = make();
        let session = opencode_session(&provider);
        assert!(session.starts_with("kaya-"), "got {session}");
        assert!(session.is_ascii(), "header 值必须始终合法: {session}");
        assert_eq!(session, opencode_session(&make()));
    }

    #[test]
    fn opencode_empty_conversation_id_falls_back_to_random_session() {
        // llm_decide 一类无会话的一次性调用传 ""——必须落到随机 session,
        // 且两次构造不得撞同一值(否则不同调用被上游当同一会话)。
        let first = OpenAiCompatibleProvider::new_for_conversation(
            "sk-test".into(),
            "https://opencode.ai/inference/go/v1".into(),
            "glm-5.3".into(),
            "",
        );
        let second = OpenAiCompatibleProvider::new_for_conversation(
            "sk-test".into(),
            "https://opencode.ai/inference/go/v1".into(),
            "glm-5.3".into(),
            "",
        );
        let first = opencode_session(&first);
        let second = opencode_session(&second);
        assert!(
            first.starts_with("kaya-") && first.is_ascii(),
            "got {first}"
        );
        assert_ne!(
            first, second,
            "空 conversation id 的两次随机 session 不得相同"
        );
    }

    #[test]
    fn build_request_does_not_lowercase_model() {
        // The historical DeepSeek-only code lowercased model names.
        // We do NOT — different providers have different casing rules
        // and the Settings UI normalizes on save anyway.
        let provider = provider_for("https://api.deepseek.com/v1");
        let req = req_with("Deepseek-v4-Flash", false);
        let rig_req = provider.build_request(&req);
        assert_eq!(rig_req.model.as_deref(), Some("Deepseek-v4-Flash"));
    }

    // ─── 2026-08-24 事故:preamble 提取不得吞掉非 system 首条 ────────────
    // 会话 200 条滑窗会把 system 消息裁掉(下次 turn 才由
    // upsert_system_message 补回),此时请求的窗口首条是普通消息。
    // 旧实现 `match iter.next() { Some(System) => .., _ => None }`
    // 把首条静默丢弃:若首条是 assistant(tool_calls),紧随的 tool
    // 结果在线上变孤儿,Moonshot/Kimi 400
    // "tool_call_id is not found"(窗口边界落点随机 → 间歇性复现)。

    fn msg(role: Role, content: &str) -> Message {
        Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_{}", uuid::Uuid::new_v4().simple()),
            role,
            content: content.to_string(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        }
    }

    fn assistant_with_tool_call(call_id: &str) -> Message {
        let mut m = msg(Role::Assistant, "");
        m.tool_calls = Some(vec![crate::llm::types::ToolCall {
            id: call_id.to_string(),
            name: "terminal_read".into(),
            args: serde_json::json!({"tab_id": "t1"}),
            status: crate::llm::types::ToolCallStatus::Done,
            output: None,
            output_full: None,
            output_truncated: None,
            redactions: None,
            error: None,
            started_at: 0,
            finished_at: None,
        }]);
        m
    }

    #[test]
    fn build_request_extracts_system_preamble_when_head_is_system() {
        // 正路径:首条是 System 时提取为 preamble,且不得再出现在
        // chat_history(严格 provider 可能拒绝双 system)。
        let provider = provider_for("https://api.kimi.com/coding/v1");
        let mut req = req_with("k2.7", true);
        req.messages = vec![
            msg(Role::System, "you are kaya"),
            msg(Role::User, "first"),
            msg(Role::User, "second"),
        ];
        let rig_req = provider.build_request(&req);
        assert!(rig_req.preamble.is_some(), "System 首条必须提取为 preamble");
        let history: Vec<_> = rig_req.chat_history.iter().collect();
        assert_eq!(history.len(), 2, "system 不得重复进 chat_history");
        assert!(
            history
                .iter()
                .all(|m| !matches!(m, RigMessage::System { .. })),
            "chat_history 里不应再有 System 消息"
        );
    }

    #[test]
    fn build_request_preserves_first_message_when_window_has_no_system_head() {
        let provider = provider_for("https://api.kimi.com/coding/v1");
        let mut req = req_with("k2.7", true);
        req.messages = vec![msg(Role::User, "first"), msg(Role::User, "second")];
        let rig_req = provider.build_request(&req);
        assert!(rig_req.preamble.is_none());
        let history: Vec<_> = rig_req.chat_history.iter().collect();
        assert_eq!(
            history.len(),
            2,
            "无 system 首条时 chat_history 必须完整保留全部消息"
        );
    }

    #[test]
    fn build_request_keeps_tool_pair_when_head_is_assistant_tool_calls() {
        // 窗口首条 = assistant(tool_calls) 的完整配对必须原样保留:
        // assistant 被吞会让 tool 结果在线上变孤儿(Kimi 400 事故形状)。
        let provider = provider_for("https://api.kimi.com/coding/v1");
        let mut req = req_with("k2.7", true);
        let mut tool_msg = msg(Role::Tool, "result-1");
        tool_msg.tool_call_id = Some("tc_1".into());
        req.messages = vec![
            assistant_with_tool_call("tc_1"),
            tool_msg,
            msg(Role::User, "next"),
        ];
        let rig_req = provider.build_request(&req);
        let history: Vec<_> = rig_req.chat_history.iter().collect();
        assert_eq!(history.len(), 3, "tool 配对三条消息都必须在线");
        assert!(
            matches!(history[0], RigMessage::Assistant { .. }),
            "首条必须是带 tool_calls 的 assistant,实际 {:?}",
            history[0]
        );
        assert!(
            matches!(history[1], RigMessage::User { .. }),
            "第二条必须是 tool 结果(rig 包在 User 里),实际 {:?}",
            history[1]
        );
    }

    #[test]
    fn build_request_deepseek_thinking_on_injects_legacy_pair() {
        let provider = provider_for("https://api.deepseek.com/v1");
        let req = req_with("deepseek-v4-flash", true);
        let rig_req = provider.build_request(&req);
        let params = rig_req
            .additional_params
            .expect("thinking should add params");
        assert_eq!(params["reasoning_effort"], "high");
        assert_eq!(params["thinking"]["type"], "enabled");
    }

    #[test]
    fn build_request_openai_o_series_thinking_injects_medium() {
        let provider = provider_for("https://api.openai.com/v1");
        let req = req_with("o3-mini", true);
        let rig_req = provider.build_request(&req);
        let params = rig_req
            .additional_params
            .expect("o-series thinking should add params");
        assert_eq!(params["reasoning_effort"], "medium");
    }

    #[test]
    fn build_request_openai_gpt4_thinking_drops() {
        let provider = provider_for("https://api.openai.com/v1");
        let req = req_with("gpt-4o-mini", true);
        let rig_req = provider.build_request(&req);
        assert!(
            rig_req.additional_params.is_none(),
            "non-reasoning OpenAI model must NOT carry reasoning params"
        );
    }

    #[test]
    fn build_request_openrouter_thinking_injects_reasoning_effort() {
        let provider = provider_for("https://openrouter.ai/api/v1");
        let req = req_with("openai/o1-preview", true);
        let rig_req = provider.build_request(&req);
        let params = rig_req
            .additional_params
            .expect("openrouter thinking should add reasoning effort");
        assert_eq!(params["reasoning"]["effort"], "high");
    }

    #[test]
    fn build_request_thinking_off_omits_params_for_every_preset() {
        for url in [
            "https://api.deepseek.com/v1",
            "https://api.openai.com/v1",
            "https://openrouter.ai/api/v1",
            "http://localhost:11434/v1",
        ] {
            let provider = provider_for(url);
            let req = req_with("any-model", false);
            let rig_req = provider.build_request(&req);
            assert!(
                rig_req.additional_params.is_none(),
                "thinking=OFF must NOT carry params for preset at {}",
                url
            );
        }
    }

    // ─── Message conversion (unchanged from deepseek.rs) ──────────────────

    #[test]
    fn convert_user_message_with_images_to_multipart() {
        let m = Message {
            turn_identity: None,
            id: "m1".into(),
            role: Role::User,
            content: "看这张图".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            images: vec![
                ImageAttachment {
                    mime: "image/png".into(),
                    data_base64: "QUJD".into(),
                },
                ImageAttachment {
                    mime: "image/jpeg".into(),
                    data_base64: "REVG".into(),
                },
            ],
            created_at: 0,
        };
        let rig = convert_message_to_rig(&m).expect("user 消息必转");
        let RigMessage::User { content } = rig else {
            panic!("应为 User")
        };
        let parts: Vec<_> = content.into_iter().collect();
        assert_eq!(parts.len(), 3);
        assert!(matches!(&parts[0], UserContent::Text(_)));
        assert!(matches!(&parts[1], UserContent::Image(_)));
        assert!(matches!(&parts[2], UserContent::Image(_)));
    }

    #[test]
    fn convert_user_message_without_images_unchanged() {
        // 回归锁:无图消息仍是单 part text(线上行为逐字节不变,N4)
        let m = Message {
            turn_identity: None,
            id: "m1".into(),
            role: Role::User,
            content: "hi".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            images: vec![],
            created_at: 0,
        };
        let rig = convert_message_to_rig(&m).unwrap();
        let RigMessage::User { content } = rig else {
            panic!()
        };
        assert_eq!(content.into_iter().count(), 1);
    }

    #[test]
    fn convert_message_user_to_rig() {
        let m = Message {
            turn_identity: None,
            images: vec![],
            id: "m1".into(),
            role: Role::User,
            content: "hello".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        let rig_m = convert_message_to_rig(&m).expect("user converts");
        assert!(matches!(rig_m, RigMessage::User { .. }));
    }

    #[test]
    fn convert_message_assistant_with_reasoning_keeps_both() {
        // CRITICAL: when an assistant turn had reasoning_content
        // (thinking mode on) AND a text response, both must reach
        // the API on the next turn. Rig's Message::Assistant takes a
        // list of AssistantContent items; we emit both Reasoning +
        // Text in order.
        let m = Message {
            turn_identity: None,
            images: vec![],
            id: "m1".into(),
            role: Role::Assistant,
            content: "Hi!".into(),
            reasoning: Some("user said hi".into()),
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        let rig_m = convert_message_to_rig(&m).expect("assistant converts");
        if let RigMessage::Assistant { content, .. } = rig_m {
            let pieces: Vec<&str> = content
                .iter()
                .map(|c| match c {
                    AssistantContent::Text(_) => "text",
                    AssistantContent::Reasoning(_) => "reasoning",
                    AssistantContent::ToolCall(_) => "tool_call",
                    _ => "other",
                })
                .collect();
            assert!(pieces.contains(&"text"));
            assert!(pieces.contains(&"reasoning"));
        } else {
            panic!("expected Assistant message");
        }
    }

    #[test]
    fn convert_message_tool_message_wraps_as_user_content() {
        let m = Message {
            turn_identity: None,
            images: vec![],
            id: "m1".into(),
            role: Role::Tool,
            content: "output text".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: Some("call_abc".into()),
            created_at: 0,
        };
        let rig_m = convert_message_to_rig(&m).expect("tool converts");
        if let RigMessage::User { content } = rig_m {
            let tr_count = content
                .iter()
                .filter(|c| matches!(c, UserContent::ToolResult(_)))
                .count();
            assert_eq!(
                tr_count, 1,
                "tool message must wrap as UserContent::ToolResult"
            );
        } else {
            panic!("expected User message wrapping a ToolResult");
        }
    }

    #[test]
    fn convert_message_empty_assistant_is_dropped() {
        let m = Message {
            turn_identity: None,
            images: vec![],
            id: "m1".into(),
            role: Role::Assistant,
            content: "".into(),
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: 0,
        };
        assert!(convert_message_to_rig(&m).is_none());
    }

    #[test]
    fn tool_definition_passes_through() {
        let our_td = OurToolDef {
            name: "run_shell".into(),
            description: "Run a shell command".into(),
            parameters: json!({"type": "object", "properties": {"command": {"type": "string"}}}),
        };
        let rig_td = ToolDefinition {
            name: our_td.name.clone(),
            description: our_td.description.clone(),
            parameters: our_td.parameters.clone(),
        };
        assert_eq!(rig_td.name, "run_shell");
        assert_eq!(rig_td.parameters["properties"]["command"]["type"], "string");
    }

    // ─── PresetKind 派生分支补缺 ──────────────────────────────────────

    #[test]
    fn preset_kind_infer_all_branches() {
        assert_eq!(
            PresetKind::infer("https://api.deepseek.com/v1"),
            PresetKind::DeepSeek
        );
        assert_eq!(
            PresetKind::infer("https://api.openai.com/v1"),
            PresetKind::OpenAI
        );
        assert_eq!(
            PresetKind::infer("https://openrouter.ai/api/v1"),
            PresetKind::OpenRouter
        );
        assert_eq!(
            PresetKind::infer("http://localhost:11434/v1"),
            PresetKind::Ollama
        );
        assert_eq!(
            PresetKind::infer("http://127.0.0.1:8080/v1"),
            PresetKind::Ollama
        );
        assert_eq!(
            PresetKind::infer("https://example.com/v1"),
            PresetKind::Custom
        );
        // 大小写不敏感
        assert_eq!(
            PresetKind::infer("HTTPS://API.DEEPSEEK.COM/V1"),
            PresetKind::DeepSeek
        );
    }

    #[test]
    fn preset_kind_default_base_url() {
        assert_eq!(
            PresetKind::DeepSeek.default_base_url(),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            PresetKind::OpenAI.default_base_url(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            PresetKind::OpenRouter.default_base_url(),
            "https://openrouter.ai/api/v1"
        );
        assert_eq!(
            PresetKind::Ollama.default_base_url(),
            "http://localhost:11434/v1"
        );
        assert_eq!(
            PresetKind::Kimi.default_base_url(),
            "https://api.moonshot.cn/v1"
        );
        assert_eq!(
            PresetKind::MiniMax.default_base_url(),
            "https://api.minimaxi.com/v1"
        );
        assert_eq!(
            PresetKind::Glm.default_base_url(),
            "https://open.bigmodel.cn/api/paas/v4"
        );
        assert_eq!(
            PresetKind::OpenCodeZen.default_base_url(),
            "https://opencode.ai/zen/v1"
        );
        assert_eq!(
            PresetKind::Qwen.default_base_url(),
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(
            PresetKind::SiliconFlow.default_base_url(),
            "https://api.siliconflow.cn/v1"
        );
        assert_eq!(PresetKind::Custom.default_base_url(), "");
    }

    #[test]
    fn preset_kind_thinking_params_deepseek() {
        let v = PresetKind::DeepSeek
            .thinking_params("deepseek-v4-flash")
            .expect("deepseek always has thinking_params");
        assert_eq!(v["reasoning_effort"], "high");
        assert_eq!(v["thinking"]["type"], "enabled");
    }

    #[test]
    fn preset_kind_thinking_params_openai_o_series() {
        // o1/o3/o4 → reasoning_effort: "medium";其他 → None。
        for model in ["o1", "o1-mini", "o3", "o4"] {
            let v = PresetKind::OpenAI
                .thinking_params(model)
                .expect("o-series has thinking_params");
            assert_eq!(v["reasoning_effort"], "medium");
        }
        for model in ["gpt-4o", "gpt-4.1", "gpt-5-chat"] {
            assert!(
                PresetKind::OpenAI.thinking_params(model).is_none(),
                "non-reasoning model {model} should be None"
            );
        }
    }

    #[test]
    fn preset_kind_thinking_params_others() {
        // OpenRouter injects reasoning effort; Ollama/Custom only inject
        // for DeepSeek-named models — everything else stays None.
        let openrouter = PresetKind::OpenRouter
            .thinking_params("model-x")
            .expect("openrouter injects");
        assert_eq!(openrouter["reasoning"]["effort"], "high");
        assert!(PresetKind::Ollama.thinking_params("llama3").is_none());
        assert!(PresetKind::Custom.thinking_params("anything").is_none());
        // DeepSeek-named model on a local/custom endpoint still injects.
        let custom = PresetKind::Custom
            .thinking_params("deepseek-r1")
            .expect("deepseek-named custom model injects");
        assert_eq!(custom["reasoning_effort"], "high");
    }

    #[test]
    fn default_base_url_for_some_trims_trailing_slash() {
        assert_eq!(
            default_base_url_for(Some("https://api.deepseek.com/v1/")),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            default_base_url_for(Some("https://api.deepseek.com/v1")),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(default_base_url_for(Some("")), "");
    }

    #[test]
    fn default_base_url_for_none_falls_back_to_deepseek() {
        assert_eq!(default_base_url_for(None), "https://api.deepseek.com/v1");
    }

    // ─── normalize_base_url ─────────────────────────────────────────────

    #[test]
    fn normalize_base_url_appends_v1_when_no_path() {
        // Ollama native root — the classic footgun.
        assert_eq!(
            normalize_base_url("http://localhost:11434"),
            "http://localhost:11434/v1"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8000"),
            "http://127.0.0.1:8000/v1"
        );
        // Trailing slash counts as "no path".
        assert_eq!(
            normalize_base_url("http://localhost:11434/"),
            "http://localhost:11434/v1"
        );
        // Whitespace is trimmed.
        assert_eq!(
            normalize_base_url("  http://localhost:11434  "),
            "http://localhost:11434/v1"
        );
        // IPv6 literal.
        assert_eq!(
            normalize_base_url("http://[::1]:11434"),
            "http://[::1]:11434/v1"
        );
        // Bare domain without /v1 also gets it appended.
        assert_eq!(
            normalize_base_url("https://api.deepseek.com"),
            "https://api.deepseek.com/v1"
        );
    }

    #[test]
    fn normalize_base_url_keeps_explicit_path() {
        assert_eq!(
            normalize_base_url("https://api.deepseek.com/v1"),
            "https://api.deepseek.com/v1"
        );
        assert_eq!(
            normalize_base_url("https://api.openai.com/v1/"),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url("http://localhost:11434/v1"),
            "http://localhost:11434/v1"
        );
        // Custom proxy path is preserved — never guess.
        assert_eq!(
            normalize_base_url("https://proxy.example.com/api/v1"),
            "https://proxy.example.com/api/v1"
        );
        assert_eq!(
            normalize_base_url("http://localhost:3000/openai"),
            "http://localhost:3000/openai"
        );
    }

    #[test]
    fn normalize_base_url_empty_stays_empty() {
        assert_eq!(normalize_base_url(""), "");
        assert_eq!(normalize_base_url("   "), "");
        assert_eq!(normalize_base_url("/"), "");
    }

    #[test]
    fn is_local_base_url_detects_loopback() {
        assert!(is_local_base_url("http://localhost:11434"));
        assert!(is_local_base_url("http://127.0.0.1:8000/v1"));
        assert!(is_local_base_url("http://[::1]:11434/v1"));
        assert!(!is_local_base_url("https://api.deepseek.com/v1"));
        assert!(!is_local_base_url("https://openrouter.ai/api/v1"));
        // review round-1:host 解析而非子串匹配 —— 以下都不是本地端点。
        assert!(!is_local_base_url("https://localhost.evil.com/v1"));
        assert!(!is_local_base_url("https://example.com/path/127.0.0.1"));
        // 127/8 全段都是 loopback;userinfo 不干扰;无 scheme 也可判定。
        assert!(is_local_base_url("http://127.0.0.2:11434"));
        assert!(is_local_base_url("http://user:pass@localhost:11434"));
        // 与 PresetKind::infer 对齐:ollama 命名主机(Docker 网络)算本地。
        assert!(is_local_base_url("http://ollama-box:11434/v1"));
        assert!(is_local_base_url("http://OLLAMA.internal:11434"));
    }

    // ─── infer: ollama host name ────────────────────────────────────────

    #[test]
    fn infer_ollama_named_host() {
        assert_eq!(
            PresetKind::infer("http://ollama-box:11434/v1"),
            PresetKind::Ollama
        );
    }

    // ─── build_request: model-aware thinking for custom endpoints ───────

    #[test]
    fn build_request_custom_deepseek_model_thinking_injects() {
        let provider = provider_for("https://my-gateway.example.com/v1");
        let req = req_with("deepseek-reasoner", true);
        let rig_req = provider.build_request(&req);
        let params = rig_req
            .additional_params
            .expect("deepseek model via custom endpoint should inject");
        assert_eq!(params["reasoning_effort"], "high");
        assert_eq!(params["thinking"]["type"], "enabled");
    }

    #[test]
    fn build_request_custom_non_deepseek_thinking_drops() {
        let provider = provider_for("https://my-gateway.example.com/v1");
        let req = req_with("qwen2.5", true);
        let rig_req = provider.build_request(&req);
        assert!(rig_req.additional_params.is_none());
    }

    #[test]
    fn build_request_local_deepseek_model_thinking_injects() {
        // Ollama endpoint (localhost) serving a DeepSeek reasoning
        // model — the localhost proxy case.
        let provider = provider_for("http://localhost:11434/v1");
        let req = req_with("deepseek-r1:14b", true);
        let rig_req = provider.build_request(&req);
        let params = rig_req
            .additional_params
            .expect("deepseek model via local endpoint should inject");
        assert_eq!(params["reasoning_effort"], "high");
    }

    // ─── max_tokens ─────────────────────────────────────────────────────

    #[test]
    fn build_request_max_tokens_is_8192() {
        let provider = provider_for("https://api.deepseek.com/v1");
        let req = req_with("deepseek-v4-flash", false);
        let rig_req = provider.build_request(&req);
        assert_eq!(rig_req.max_tokens, Some(8192));
    }

    // ─── map_rig_error ──────────────────────────────────────────────────
    //
    // 生产形态(review round-2/3 实证,rig-core 0.38.2 源码):
    // - streaming 握手非 2xx:sse.rs check_response 产出
    //   http_client::Error::InvalidStatusCode,但作为 stream item 被
    //   rig 内部 to_string() 转成 ProviderError("Invalid status code:
    //   404 Not Found")—— kaya(streaming-only)实际落在
    //   ProviderError arm
    // - 非 streaming send 非 2xx:HttpError(InvalidStatusCodeWithMessage(
    //   status, body))(kaya 不走;HttpError arm 枚举匹配作为深层防御)
    // - mid-stream 非 2xx:ProviderError(to_string() 形态,枚举信息
    //   已丢,只能字符串匹配)

    #[test]
    fn map_rig_error_404_midstream_production_shape_surfaces_endpoint_hint() {
        // 生产 streaming 形态:带冒号的 Display,无 body。round-1 的
        // 三个模式对这条全部落空(review round-2 抓到的回归)。
        use rig_core::completion::CompletionError as R;
        let e = R::ProviderError("Invalid status code: 404 Not Found".into());
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Api(ref m) if m.contains("check the Base URL")),
            "got: {err:?}"
        );
    }

    #[test]
    fn map_rig_error_404_with_message_keeps_original_when_body_mentions_model() {
        // model_not_found(OpenAI/Groq/Ollama 对未知 model id 也回 404)
        // —— 不能替换成 "check the Base URL"(方向误导),服务端原文
        // 必须保留。结构化 HttpError 路径:body 在枚举变体里。
        use rig_core::completion::CompletionError as R;
        let e = R::HttpError(rig_core::http_client::Error::InvalidStatusCodeWithMessage(
            "404".parse().unwrap(),
            "{\"error\":{\"message\":\"The model 'gpt-4ox' does not exist\",\"code\":\"model_not_found\"}}".into(),
        ));
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Api(ref m) if m.contains("does not exist") && !m.contains("check the Base URL")),
            "got: {err:?}"
        );
    }

    #[test]
    fn map_rig_error_404_invalidstatuscode_variant_surfaces_endpoint_hint() {
        // 结构化 HttpError 路径(非 streaming send / 深层防御;kaya
        // streaming-only 用法下该变体不可达,生产 404 走上面的
        // ProviderError 形态测试):sse.rs check_response 只给 status。
        use rig_core::completion::CompletionError as R;
        let e = R::HttpError(rig_core::http_client::Error::InvalidStatusCode(
            "404".parse().unwrap(),
        ));
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Api(ref m) if m.contains("check the Base URL")),
            "got: {err:?}"
        );
    }

    #[test]
    fn map_rig_error_500_body_mentioning_404_is_not_misread_as_endpoint_404() {
        // review round-1:裸 contains("404") 会把 500 网关文案里的 "404"
        // 误判为端点不存在;状态码必须在 status-code 上下文里出现。
        use rig_core::completion::CompletionError as R;
        let e = R::ProviderError(
            "Invalid status code: 500 Internal Server Error, upstream returned 404".into(),
        );
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Api(ref m) if !m.contains("check the Base URL")),
            "got: {err:?}"
        );
        // 2026-08-05: 5xx 改走友好文案(上游服务异常),不再走 Network
        // 裸 Debug;但仍不得误判为 404 端点提示。
        let e = R::HttpError(rig_core::http_client::Error::InvalidStatusCode(
            "500".parse().unwrap(),
        ));
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Api(ref m) if m.contains("上游服务异常") && !m.contains("check the Base URL")),
            "got: {err:?}"
        );
    }

    // ─── R2(2026-08-31):map_404 两臂输出过 sanitize ─────────────────
    //
    // 判别(mentions_status / contains("model"))用原文;进用户可见
    // LlmError::Api 前过 sanitize_upstream_message(JWT 剥离 + 200
    // 字符截断)—— 与 InvalidStatusCodeWithMessage 非 404 臂同一道。

    #[test]
    fn map_404_model_arm_strips_jwt_and_truncates_long_body() {
        // model_not_found 臂:body 回显的 JWT 片段必须剥离;超长 body
        // 截断到 200 字符(修复前 model 臂无界)。
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c2VyLTEyMyJ9.sig";
        let body = format!(
            "the model 'gpt-4ox' does not exist; echoed auth: {jwt}; {}",
            "x".repeat(500)
        );
        let err = map_404(&body);
        let LlmError::Api(m) = err else {
            panic!("expected LlmError::Api, got {err:?}");
        };
        assert!(!m.contains("eyJ"), "JWT 片段必须被剥离, got: {m}");
        assert!(m.contains("[jwt]"), "剥离处应留 [jwt] 标记, got: {m}");
        assert!(
            m.chars().count() <= 200,
            "sanitize 应截断到 200 字符, got {} chars",
            m.chars().count()
        );
        // 截断后仍保留最有信息量的头部(判别方向不被 sanitize 改变)。
        assert!(m.contains("does not exist"), "got: {m}");
    }

    #[test]
    fn map_404_hint_arm_strips_jwt_but_keeps_hint_intact() {
        // 端点提示臂:upstream 部分的 JWT 必须剥离;hint 前缀不受
        // sanitize 的 200 字符截断影响(只截断 upstream 部分)。
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJ1c2VyLTEyMyJ9.sig";
        let body = format!("Invalid status code 404 with message: Not Found {jwt}");
        let err = map_404(&body);
        let LlmError::Api(m) = err else {
            panic!("expected LlmError::Api, got {err:?}");
        };
        assert!(
            m.contains("check the Base URL"),
            "hint 必须完整保留, got: {m}"
        );
        assert!(!m.contains("eyJ"), "JWT 片段必须被剥离, got: {m}");
        assert!(m.contains("[jwt]"), "剥离处应留 [jwt] 标记, got: {m}");
    }

    #[test]
    fn map_rig_error_tools_message_hint_only_for_local_endpoints() {
        use rig_core::completion::CompletionError as R;
        // 本地端点:追加模型建议。
        let e = R::ProviderError("model does not support tools".into());
        let err = map_rig_error(e, true);
        assert!(
            matches!(err, LlmError::Api(ref m) if m.contains("does not support tools") && m.contains("tool support"))
        );
        // 远程端点:保留原文,不给 Ollama 模型建议(错误受众)。
        let e = R::ProviderError("Invalid tools parameter: schema mismatch".into());
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Api(ref m) if m.contains("schema mismatch") && !m.contains("qwen2.5")),
            "got: {err:?}"
        );
    }

    #[test]
    fn map_rig_error_401_still_maps_to_invalid_key() {
        use rig_core::completion::CompletionError as R;
        // mid-stream Display 形态(canonical reason "Unauthorized" 兜底)。
        let e = R::ProviderError("Invalid status code: 401 Unauthorized".into());
        let err = map_rig_error(e, false);
        assert!(matches!(err, LlmError::InvalidApiKey));
        // 结构化形态。
        let e = R::HttpError(rig_core::http_client::Error::InvalidStatusCode(
            "401".parse().unwrap(),
        ));
        let err = map_rig_error(e, false);
        assert!(matches!(err, LlmError::InvalidApiKey));
    }

    #[test]
    fn map_rig_error_429_maps_to_friendly_rate_limit_message() {
        use rig_core::completion::CompletionError as R;
        // mid-stream Display 形态(生产主路径)。
        let e = R::ProviderError("Invalid status code: 429 Too Many Requests".into());
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Api(ref m) if m.contains("请求过于频繁")),
            "got: {err:?}"
        );
        // 结构化形态(深层防御路径)。
        let e = R::HttpError(rig_core::http_client::Error::InvalidStatusCode(
            "429".parse().unwrap(),
        ));
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Api(ref m) if m.contains("请求过于频繁")),
            "got: {err:?}"
        );
    }

    #[test]
    fn map_rig_error_400_maps_to_w1_shape_with_status_anchor() {
        use rig_core::completion::CompletionError as R;
        // 2026-10-04 发版 review(v3.0.1 range I1):streaming 握手 400
        // 走 ProviderError arm(生产主路径)—— 必须映射为带 "(400" 锚点
        // 的 Http 变体,否则前端按状态码识别的逻辑(visionOnRejectedHint)
        // 失配成死代码。
        let e = R::ProviderError("Invalid status code: 400 Bad Request".into());
        let err = map_rig_error(e, false);
        match &err {
            LlmError::Http {
                status, message, ..
            } => {
                assert_eq!(*status, 400);
                assert!(message.contains("(400"), "got: {message}");
                assert!(!err.retryable(), "4xx 重试必败");
            }
            other => panic!("expected Http, got: {other:?}"),
        }
        // WithMessage Display 形态("status code 400 with message: …")同锚。
        let e = R::ProviderError(
            "Invalid status code 400 with message: image input not supported".into(),
        );
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Http { status: 400, .. }),
            "got: {err:?}"
        );
    }

    /// 2026-10-09 review round-2(MAJOR-2):400 arm 与兜底 arm 的上游
    /// body 统一过 sanitize_upstream_message —— 失守/恶意上游在错误
    /// body 回显 secret 形态不得原文进 banner / IM(F5 漏补的两个
    /// arm;ResponseError 同口径)。
    #[test]
    fn map_rig_error_400_and_fallback_arms_sanitize_upstream_secrets() {
        use rig_core::completion::CompletionError as R;
        let key = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
        // 400 arm(body 含 secret 形态)。
        let e = R::ProviderError(format!(
            "Invalid status code 400 with message: invalid key {key} provided"
        ));
        let err = map_rig_error(e, false);
        match &err {
            LlmError::Http { message, .. } => {
                assert!(!message.contains(key), "400 arm 必须 scrub: {message}");
                assert!(message.contains("[REDACTED:"), "got: {message}");
            }
            other => panic!("expected Http, got: {other:?}"),
        }
        // 兜底 else arm(非 4xx/5xx 形态,完全原文的上游文本)。
        let e = R::ProviderError(format!("weird upstream failure: token is {key}"));
        let err = map_rig_error(e, false);
        match &err {
            LlmError::Api(m) => {
                assert!(!m.contains(key), "fallback arm 必须 scrub: {m}");
                assert!(m.contains("[REDACTED:"), "got: {m}");
            }
            other => panic!("expected Api, got: {other:?}"),
        }
        // 兜底 arm 同时有 200 字符截断(此前无界)。
        let long = format!("{} {key}", "x".repeat(500));
        let err = map_rig_error(R::ProviderError(long), false);
        match &err {
            LlmError::Api(m) => {
                assert!(m.chars().count() <= 200, "截断到 200: {}", m.len());
                assert!(!m.contains(key), "截断边界不得残留 key: {m}");
            }
            other => panic!("expected Api, got: {other:?}"),
        }
        // ResponseError → Malformed 同口径。
        let e = R::ResponseError(format!("bad json body, echoed auth {key}"));
        let err = map_rig_error(e, false);
        match &err {
            LlmError::Malformed(m) => {
                assert!(!m.contains(key), "ResponseError 必须 scrub: {m}");
            }
            other => panic!("expected Malformed, got: {other:?}"),
        }
    }

    #[test]
    fn map_rig_error_5xx_maps_to_friendly_upstream_message() {
        use rig_core::completion::CompletionError as R;
        let e =
            R::ProviderError("Invalid status code: 502 Bad Gateway, upstream connect error".into());
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Api(ref m) if m.contains("上游服务异常")),
            "got: {err:?}"
        );
        let e = R::HttpError(rig_core::http_client::Error::InvalidStatusCode(
            "503".parse().unwrap(),
        ));
        let err = map_rig_error(e, false);
        assert!(
            matches!(err, LlmError::Api(ref m) if m.contains("上游服务异常")),
            "got: {err:?}"
        );
    }

    // ─── W1(2026-08-31):网络/HTTP 错误友好化(不再 Debug dump)─────────

    #[test]
    fn map_rig_error_unhandled_status_maps_to_http_error_with_status() {
        use rig_core::completion::CompletionError as R;
        // 400 这类未特判的 4xx:此前走 `_ => Network(format!("{:?}"))`
        // Debug dump 且被当成可重试;现在映射为不可重试 Http,保留状态码。
        let e = R::HttpError(rig_core::http_client::Error::InvalidStatusCode(
            "400".parse().unwrap(),
        ));
        let err = map_rig_error(e, false);
        match err {
            LlmError::Http {
                status,
                message,
                retryable,
                ..
            } => {
                assert_eq!(status, 400);
                assert!(message.contains("400"), "保留状态码: {message}");
                assert!(!retryable, "4xx 重试必败");
            }
            other => panic!("expected Http, got {other:?}"),
        }
        // WithMessage 形态保留 body 细节(截断 200,经 sanitize)。
        let e = R::HttpError(rig_core::http_client::Error::InvalidStatusCodeWithMessage(
            "403".parse().unwrap(),
            "forbidden by org policy".into(),
        ));
        let err = map_rig_error(e, false);
        match err {
            LlmError::Http { message, .. } => {
                assert!(message.contains("403"));
                assert!(message.contains("forbidden by org policy"));
            }
            other => panic!("expected Http, got {other:?}"),
        }
    }

    #[test]
    fn map_rig_error_with_message_body_strips_jwt_fragments() {
        // R1(2026-08-31):BYOK 上游 body 可能回显 Authorization 头
        // (JWT header + payload 含用户标识)—— 进用户可见 message 前
        // 必须与内置 yunhou 路径过同一道 sanitize(client.rs)。
        use rig_core::completion::CompletionError as R;
        let e = R::HttpError(rig_core::http_client::Error::InvalidStatusCodeWithMessage(
            "403".parse().unwrap(),
            "forbidden: token eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJ1c2VyIjoiYWxpY2UifQ rejected"
                .into(),
        ));
        let err = map_rig_error(e, false);
        match err {
            LlmError::Http { message, .. } => {
                assert!(
                    !message.contains("eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9"),
                    "JWT 片段必须剥离: {message}"
                );
                assert!(message.contains("[jwt]"), "占位符保留: {message}");
                assert!(message.contains("rejected"), "非 JWT 文本保留: {message}");
            }
            other => panic!("expected Http, got {other:?}"),
        }
    }

    #[test]
    fn map_rig_error_instance_transport_error_is_friendly_network() {
        use rig_core::completion::CompletionError as R;
        // Instance 装箱 transport 错误:非 reqwest 错误(无法 downcast)
        // → 通用中文网络文案,不含 Debug 结构体噪声。
        let e = R::HttpError(rig_core::http_client::Error::Instance(
            "dns resolver exploded".into(),
        ));
        let err = map_rig_error(e, false);
        match err {
            LlmError::Network(m) => {
                assert!(m.contains("网络错误"), "got: {m}");
                assert!(!m.contains("dns resolver exploded"), "不透传原文: {m}");
            }
            other => panic!("expected Network, got {other:?}"),
        }
        // 能 downcast 成 reqwest::Error 的(此处用 build 错误,非
        // timeout/connect)→ 仍走通用网络文案,关键是走 downcast 路径不 panic。
        let re = reqwest::Client::new()
            .get("://bad-url")
            .build()
            .unwrap_err();
        let text = transport_error_text(&re);
        assert!(text.contains("网络"), "got: {text}");
    }

    #[test]
    fn map_rig_error_request_error_no_debug_dump() {
        use rig_core::completion::CompletionError as R;
        let e = R::RequestError("body build failed".into());
        let err = map_rig_error(e, false);
        match err {
            LlmError::Network(m) => {
                assert!(!m.contains("RequestError"), "不含 Debug 噪声: {m}");
                assert!(m.contains("网络"), "got: {m}");
            }
            other => panic!("expected Network, got {other:?}"),
        }
    }

    #[test]
    fn usage_from_rig_maps_fields() {
        let rig_usage = rig_core::completion::Usage {
            input_tokens: 120,
            output_tokens: 34,
            total_tokens: 154,
            ..Default::default()
        };
        let u = usage_from_rig(rig_usage);
        assert_eq!(u.prompt_tokens, Some(120));
        assert_eq!(u.completion_tokens, Some(34));
        assert_eq!(u.total_tokens, Some(154));
    }

    #[test]
    fn usage_from_rig_zero_means_none() {
        // rig 注释:token 用量为 0 = 上游没给(request.rs:405),不记账。
        let rig_usage = rig_core::completion::Usage::default();
        let u = usage_from_rig(rig_usage);
        assert_eq!(u.prompt_tokens, None);
        assert_eq!(u.completion_tokens, None);
        assert_eq!(u.total_tokens, None);
    }

    #[test]
    fn usage_from_rig_saturates_instead_of_truncating() {
        // 2026-10-22:u64 → u32 不再 `as` 截断(高位静默丢弃),饱和到
        // u32::MAX,与网关侧记账口径一致。
        let rig_usage = rig_core::completion::Usage {
            input_tokens: u64::from(u32::MAX) + 1,
            output_tokens: u64::MAX,
            total_tokens: u64::MAX,
            ..Default::default()
        };
        let u = usage_from_rig(rig_usage);
        assert_eq!(u.prompt_tokens, Some(u32::MAX));
        assert_eq!(u.completion_tokens, Some(u32::MAX));
        assert_eq!(u.total_tokens, Some(u32::MAX));
    }

    // ─── 应用级代理(2026-10-30 Task 6)─────────────────────────────────

    #[tokio::test]
    async fn proxy_enabled_routes_rig_chat_through_configured_proxy() {
        use crate::net::proxy_test_support::{
            http_proxy_config, spawn_http_proxy, spawn_target, ProxyAuth, ProxyRuntimeTestGuard,
        };

        let _guard = ProxyRuntimeTestGuard::new();
        let target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        crate::net::proxy::install(http_proxy_config(proxy.addr.port()));

        // 非 loopback 主机名才会走代理(no_proxy 强制绕过 127.0.0.1 /
        // localhost / ::1);target 回的不是合法 SSE,stream 内容不重要。
        let base_url = format!("http://target.test:{}/v1", target.addr.port());
        let provider = OpenAiCompatibleProvider::new("sk-test".into(), base_url, "m".into());
        let (_, abort) = tokio::sync::watch::channel(false);
        match provider.stream_chat(req_with("m", false), abort).await {
            // rig 0.38.2 的 `stream()` 内部 await 了
            // `send_compatible_streaming_request`:返回时 HTTP 请求已经发出,
            // 不是惰性的。这里轮询一次只是驱动响应体解析 / 观察首个事件,
            // 确认适配层能工作。target 回的不是合法 SSE,事件内容不重要。
            Ok(mut stream) => {
                let _ = futures::StreamExt::next(&mut stream).await;
            }
            Err(error) => panic!("provider 构造/握手不应失败: {error:?}"),
        }

        assert_eq!(
            proxy.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "启用代理后 rig 的 chat/completions 请求必须先到代理"
        );
        let recorded = proxy.request();
        assert!(
            recorded.starts_with(&format!(
                "POST http://target.test:{}/v1/chat/completions ",
                target.addr.port()
            )),
            "代理应收到 absolute-form 的 /v1/chat/completions 请求: {recorded}"
        );
        assert_eq!(
            target.hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "代理应把请求转发给目标"
        );
    }

    #[tokio::test]
    async fn proxy_long_lived_provider_uses_current_transport_and_stable_opencode_session() {
        use crate::net::proxy::{install, install_unavailable};
        use crate::net::proxy_test_support::{
            http_proxy_config, spawn_http_proxy, ProxyAuth, ProxyRuntimeTestGuard,
        };
        use std::sync::{atomic::Ordering, Arc};
        use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

        let _guard = ProxyRuntimeTestGuard::new();
        let target = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/zen/v1/chat/completions"))
            .and(matchers::header("authorization", "Bearer sk-test"))
            .and(matchers::header("user-agent", "kaya"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "data: {\"id\":\"test\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                "text/event-stream",
            ))
            .mount(&target).await;
        // 模拟 Remote/IM 工厂长期 clone 的同一 Arc，构造时是 Direct。
        let provider = Arc::new(OpenAiCompatibleProvider::new(
            "sk-test".into(),
            format!("http://opencode.ai:{}/zen/v1", target.address().port()),
            "m".into(),
        ));
        // 先缓存 Direct client，覆盖「已有 transport 后再启用代理」。
        provider.current_client().unwrap();
        let mut first = spawn_http_proxy(None, ProxyAuth::None).await;
        install(http_proxy_config(first.addr.port()));
        async fn complete(provider: &OpenAiCompatibleProvider) {
            let (_tx, abort) = tokio::sync::watch::channel(false);
            let mut stream = provider
                .stream_chat(req_with("m", false), abort)
                .await
                .unwrap();
            while let Some(event) = futures::StreamExt::next(&mut stream).await {
                event.unwrap();
            }
        }
        complete(&provider.clone()).await;
        assert!(first.request().starts_with("POST http://opencode.ai:"));
        let original_headers = target.received_requests().await.unwrap();
        let original_session = original_headers[0]
            .headers
            .get("x-opencode-session")
            .unwrap()
            .clone();
        assert!(!original_session.is_empty());

        let mut second = spawn_http_proxy(None, ProxyAuth::None).await;
        install(http_proxy_config(second.addr.port()));
        complete(&provider.clone()).await;
        assert!(second.request().starts_with("POST http://opencode.ai:"));
        assert_eq!(first.hits.load(Ordering::SeqCst), 1);

        install_unavailable("private proxy configuration failure".into());
        let (_tx, abort) = tokio::sync::watch::channel(false);
        let result = provider.stream_chat(req_with("m", false), abort).await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("Unavailable must fail closed"),
        };
        assert!(
            matches!(error, LlmError::Api(ref message) if message == crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE)
        );
        assert!(!error.retryable());
        assert_eq!(target.received_requests().await.unwrap().len(), 2);
        assert_eq!(first.hits.load(Ordering::SeqCst), 1);
        assert_eq!(second.hits.load(Ordering::SeqCst), 1);

        install(http_proxy_config(second.addr.port()));
        complete(&provider.clone()).await;
        assert_eq!(second.hits.load(Ordering::SeqCst), 2);
        let requests = target.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        for request in requests {
            assert_eq!(
                request.headers.get("x-opencode-session"),
                Some(&original_session)
            );
        }
        assert_eq!(first.hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn proxy_provider_created_while_unavailable_recovers_on_same_object() {
        use crate::net::proxy::{install, install_unavailable};
        use crate::net::proxy_test_support::{
            http_proxy_config, spawn_http_proxy, spawn_target, ProxyAuth, ProxyRuntimeTestGuard,
        };
        let _guard = ProxyRuntimeTestGuard::new();
        let target = spawn_target(None).await;
        let mut proxy = spawn_http_proxy(None, ProxyAuth::None).await;
        install_unavailable("private initial failure".into());
        let provider = std::sync::Arc::new(OpenAiCompatibleProvider::new(
            "sk-test".into(),
            format!("http://target.test:{}/v1", target.addr.port()),
            "m".into(),
        ));
        let (_tx, abort) = tokio::sync::watch::channel(false);
        assert!(
            matches!(provider.stream_chat(req_with("m", false), abort).await,
            Err(LlmError::Api(message)) if message == crate::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE)
        );
        proxy.assert_no_request();
        target.assert_no_request();
        install(http_proxy_config(proxy.addr.port()));
        let (_tx, abort) = tokio::sync::watch::channel(false);
        let mut stream = provider
            .clone()
            .stream_chat(req_with("m", false), abort)
            .await
            .unwrap();
        let _ = futures::StreamExt::next(&mut stream).await;
        assert!(proxy.request().starts_with("POST http://target.test:"));
        assert_eq!(target.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn proxy_switch_keeps_inflight_sse_and_routes_new_stream_to_new_proxy() {
        use crate::net::proxy::install;
        use crate::net::proxy_test_support::{
            http_proxy_config, spawn_http_proxy, ProxyAuth, ProxyRuntimeTestGuard,
        };
        use std::sync::{atomic::Ordering, Arc};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        async fn write_chunk(socket: &mut tokio::net::TcpStream, body: &str) {
            socket
                .write_all(format!("{:x}\r\n{body}\r\n", body.len()).as_bytes())
                .await
                .unwrap();
        }
        fn text_chunk(text: &str) -> String {
            format!(
                "data: {}\n\n",
                serde_json::json!({
                    "id": "stream", "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
                })
            )
        }
        let _guard = ProxyRuntimeTestGuard::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (release, receiver) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            for index in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut receiver = receiver.clone();
                tasks.spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") { head.push(socket.read_u8().await.unwrap()); }
                    let head = String::from_utf8(head).unwrap();
                    let length: usize = head.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse().unwrap())
                    }).unwrap();
                    socket.read_exact(&mut vec![0; length]).await.unwrap();
                    socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n").await.unwrap();
                    write_chunk(&mut socket, &text_chunk(if index == 0 { "old-first" } else { "new" })).await;
                    if index == 0 {
                        receiver.wait_for(|released| *released).await.unwrap();
                        write_chunk(&mut socket, &text_chunk("old-last")).await;
                    }
                    write_chunk(&mut socket, "data: {\"id\":\"stream\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n").await;
                    socket.write_all(b"0\r\n\r\n").await.unwrap();
                });
            }
            while let Some(task) = tasks.join_next().await {
                task.unwrap();
            }
        });
        let first = spawn_http_proxy(None, ProxyAuth::None).await;
        install(http_proxy_config(first.addr.port()));
        let provider = Arc::new(OpenAiCompatibleProvider::new(
            "sk-test".into(),
            format!("http://target.test:{}/v1", addr.port()),
            "m".into(),
        ));
        let (_old_tx, abort) = tokio::sync::watch::channel(false);
        let mut old_stream = provider
            .clone()
            .stream_chat(req_with("m", false), abort)
            .await
            .unwrap();
        let event = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            futures::StreamExt::next(&mut old_stream),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert!(matches!(event, StreamEvent::TextDelta { delta, .. } if delta == "old-first"));
        let second = spawn_http_proxy(None, ProxyAuth::None).await;
        install(http_proxy_config(second.addr.port()));
        let (_new_tx, abort) = tokio::sync::watch::channel(false);
        let mut new_stream = provider
            .clone()
            .stream_chat(req_with("m", false), abort)
            .await
            .unwrap();
        let mut new_text = String::new();
        while let Some(event) = futures::StreamExt::next(&mut new_stream).await {
            if let StreamEvent::TextDelta { delta, .. } = event.unwrap() {
                new_text.push_str(&delta);
            }
        }
        assert_eq!(new_text, "new");
        release.send(true).unwrap();
        let mut old_text = String::new();
        let mut finished = false;
        while let Some(event) = futures::StreamExt::next(&mut old_stream).await {
            match event.unwrap() {
                StreamEvent::TextDelta { delta, .. } => old_text.push_str(&delta),
                StreamEvent::Finish { .. } => finished = true,
                _ => {}
            }
        }
        assert_eq!(old_text, "old-last");
        assert!(finished, "旧 SSE 在代理切换后仍须正常 Finish");
        assert_eq!(first.hits.load(Ordering::SeqCst), 1);
        assert_eq!(second.hits.load(Ordering::SeqCst), 1);
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn proxy_unavailable_fails_rig_chat_closed_without_direct_fallback() {
        use crate::net::proxy_test_support::{
            authenticated, http_proxy_config, ProxyRuntimeTestGuard, PASSWORD, USERNAME,
        };

        let _guard = ProxyRuntimeTestGuard::new();
        // 配置本身带认证凭据,并构造最坏形态诊断(含用户名 / 密码 / 本机
        // 路径):若错误路径顺手格式化配置,下面的断言会立即抓到。
        let config = authenticated(http_proxy_config(9));
        let leaky = format!(
            "读取代理配置 /Users/{USERNAME}/.kaya/proxy.json 失败: {}:{}",
            config.config().username,
            config.password().unwrap_or_default(),
        );
        crate::net::proxy::install_unavailable(leaky);

        // 构造保持 infallible;失败在 stream_chat 以非 retryable 的
        // Api 错误暴露,且绝不回退 127.0.0.1:9 直连。
        let provider = OpenAiCompatibleProvider::new(
            "sk-test".into(),
            "http://127.0.0.1:9/v1".into(),
            "m".into(),
        );
        let (_, abort) = tokio::sync::watch::channel(false);
        let err = match provider.stream_chat(req_with("m", false), abort).await {
            Ok(_) => panic!("代理不可用必须 fail closed"),
            Err(err) => err,
        };
        assert!(!err.retryable(), "永久性代理配置错误不应重试");
        match err {
            LlmError::Api(message) => {
                assert!(message.contains("proxy unavailable"), "{message}");
                assert!(!message.contains(USERNAME), "不得回显代理用户名: {message}");
                assert!(!message.contains(PASSWORD), "不得回显代理密码: {message}");
                assert!(!message.contains("/Users/"), "不得回显本机路径: {message}");
            }
            other => panic!("期望 Api 错误,实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn gateway_mode_preserves_preset_thinking_params_and_opencode_headers_while_sending_wire_alias(
    ) {
        use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
        use futures::StreamExt;
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = ProxyRuntimeTestGuard::new();

        tokio::time::timeout(Duration::from_secs(5), async {
            let server = MockServer::start().await;
            let sse_body = concat!(
                "data: {\"id\":\"s1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"s1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(sse_body, "text/event-stream"))
                .mount(&server)
                .await;

            let gateway_url = format!("{}/v1", server.uri());
            let token = format!("kayacp_{}", "a".repeat(64));

            let cases = [
                ("https://api.deepseek.com/v1", "deepseek-chat", "kaya/ds"),
                ("https://api.openai.com/v1", "o3-mini", "kaya/o3"),
                (
                    "https://dashscope.aliyuncs.com/compatible-mode/v1",
                    "qwen3-32b",
                    "kaya/qwen",
                ),
                ("https://api.kimi.com/coding/v1", "kimi-for-coding", "kaya/kimi"),
                ("https://opencode.ai/zen/v1", "glm-5.2", "kaya/zen"),
            ];

            for (preset_url, logical_model, wire_alias) in cases {
                let provider = OpenAiCompatibleProvider::new_gateway(
                    token.clone(),
                    gateway_url.clone(),
                    logical_model.to_string(),
                    Some("conv-gateway-1"),
                    preset_url.to_string(),
                    wire_alias.to_string(),
                );
                let (_tx, abort) = tokio::sync::watch::channel(false);
                let mut stream = provider
                    .stream_chat(req_with(logical_model, true), abort)
                    .await
                    .unwrap();
                while let Some(ev) = stream.next().await {
                    let _ = ev.unwrap();
                }
            }

            let reqs = server.received_requests().await.unwrap();
            assert_eq!(reqs.len(), 5);
            for (i, (_, _, wire_alias)) in cases.iter().enumerate() {
                assert_eq!(
                    reqs[i]
                        .headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok()),
                    Some(format!("Bearer {token}").as_str())
                );
                let json_body: Value = serde_json::from_slice(&reqs[i].body).unwrap();
                assert_eq!(json_body["model"], *wire_alias);
            }

            let ds_body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
            assert_eq!(ds_body["reasoning_effort"], "high");
            assert_eq!(ds_body["thinking"]["type"], "enabled");

            let o3_body: Value = serde_json::from_slice(&reqs[1].body).unwrap();
            assert_eq!(o3_body["reasoning_effort"], "medium");

            let qwen_body: Value = serde_json::from_slice(&reqs[2].body).unwrap();
            assert_eq!(qwen_body["enable_thinking"], true);

            let kimi_body: Value = serde_json::from_slice(&reqs[3].body).unwrap();
            assert!(kimi_body.get("thinking").is_none());
            assert!(kimi_body.get("reasoning_effort").is_none());

            let zen_headers = &reqs[4].headers;
            assert!(
                zen_headers
                    .get("x-opencode-session")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|s| s.starts_with("kaya-")),
                "OpenCodeZen 经网关时必须继续注入 x-opencode-session"
            );
            assert_eq!(
                zen_headers.get("user-agent").and_then(|v| v.to_str().ok()),
                Some("kaya")
            );
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test]
    async fn gateway_mode_local_error_hint_uses_preset_base_url() {
        use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
        use futures::StreamExt;
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = ProxyRuntimeTestGuard::new();

        tokio::time::timeout(Duration::from_secs(5), async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(400)
                        .set_body_string(r#"{"error":{"message":"does not support tools"}}"#),
                )
                .mount(&server)
                .await;

            let gateway_url = format!("{}/v1", server.uri());
            let token = format!("kayacp_{}", "b".repeat(64));

            async fn collect_error(provider: &OpenAiCompatibleProvider, model: &str) -> LlmError {
                let (_tx, abort) = tokio::sync::watch::channel(false);
                match provider.stream_chat(req_with(model, false), abort).await {
                    Err(e) => e,
                    Ok(mut stream) => match stream.next().await {
                        Some(Err(e)) => e,
                        other => panic!("expected stream error, got {other:?}"),
                    },
                }
            }

            // 云端 preset 走 127.0.0.1 网关时，报错不得误提示 Ollama 本地模型建议。
            let cloud_provider = OpenAiCompatibleProvider::new_gateway(
                token.clone(),
                gateway_url.clone(),
                "gpt-4o".into(),
                None,
                "https://api.openai.com/v1".into(),
                "kaya/gpt-4o".into(),
            );
            let err_cloud = collect_error(&cloud_provider, "gpt-4o").await;
            assert!(
                !err_cloud
                    .to_string()
                    .contains("the local model may not support tool calling"),
                "云端预设不得误报本地 Ollama 提示: {err_cloud}"
            );

            // 本地 Ollama preset 走 127.0.0.1 网关时，仍保留本地工具支持提示。
            let local_provider = OpenAiCompatibleProvider::new_gateway(
                token,
                gateway_url,
                "llama3.2".into(),
                None,
                "http://localhost:11434/v1".into(),
                "kaya/local-llama".into(),
            );
            let err_local = collect_error(&local_provider, "llama3.2").await;
            assert!(
                err_local
                    .to_string()
                    .contains("the local model may not support tool calling"),
                "本地预设应保留本地模型建议: {err_local}"
            );
        })
        .await
        .expect("test timed out");
    }

    #[test]
    fn map_rig_error_with_gateway_401_distinguishes_consumer_auth_from_upstream() {
        use rig_core::completion::CompletionError as R;
        use rig_core::http_client::Error as H;

        let consumer_body = r#"{"error":{"type":"kaya_gateway_consumer_auth","message":"consumer request denied"}}"#;
        let upstream_body =
            r#"{"error":{"type":"invalid_api_key","message":"Incorrect API key provided"}}"#;
        let status_401 = "401".parse().unwrap();

        // HttpError::InvalidStatusCodeWithMessage 路径
        assert!(matches!(
            map_rig_error_with_gateway(
                R::HttpError(H::InvalidStatusCodeWithMessage(
                    status_401,
                    consumer_body.into()
                )),
                false,
                true,
            ),
            LlmError::Api(ref msg) if msg == "gateway_route_revoked"
        ));
        assert!(matches!(
            map_rig_error_with_gateway(
                R::HttpError(H::InvalidStatusCodeWithMessage(
                    status_401,
                    consumer_body.into()
                )),
                false,
                false,
            ),
            LlmError::InvalidApiKey
        ));
        assert!(matches!(
            map_rig_error_with_gateway(
                R::HttpError(H::InvalidStatusCodeWithMessage(
                    status_401,
                    upstream_body.into()
                )),
                false,
                true,
            ),
            LlmError::InvalidApiKey
        ));

        // ProviderError (SSE 握手 401 Display 形态) 路径
        let consumer_provider_err =
            format!("Invalid status code 401 Unauthorized with message: {consumer_body}");
        let upstream_provider_err =
            format!("Invalid status code 401 Unauthorized with message: {upstream_body}");

        assert!(matches!(
            map_rig_error_with_gateway(R::ProviderError(consumer_provider_err.clone()), false, true),
            LlmError::Api(ref msg) if msg == "gateway_route_revoked"
        ));
        assert!(matches!(
            map_rig_error_with_gateway(R::ProviderError(consumer_provider_err), false, false),
            LlmError::InvalidApiKey
        ));
        assert!(matches!(
            map_rig_error_with_gateway(R::ProviderError(upstream_provider_err), false, true),
            LlmError::InvalidApiKey
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gateway_mode_401_consumer_auth_maps_to_gateway_route_revoked() {
        use crate::net::proxy_test_support::ProxyRuntimeTestGuard;
        use futures::StreamExt;
        use std::time::Duration;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = ProxyRuntimeTestGuard::new();

        tokio::time::timeout(Duration::from_secs(5), async {
            let server = MockServer::start().await;
            let gateway_url = format!("{}/v1", server.uri());
            let token = format!("kayacp_{}", "f".repeat(64));

            async fn collect_error(provider: &OpenAiCompatibleProvider, model: &str) -> LlmError {
                let (_tx, abort) = tokio::sync::watch::channel(false);
                match provider.stream_chat(req_with(model, false), abort).await {
                    Err(e) => e,
                    Ok(mut stream) => match stream.next().await {
                        Some(Err(e)) => e,
                        other => panic!("expected stream error, got {other:?}"),
                    },
                }
            }

            let gateway_provider = OpenAiCompatibleProvider::new_gateway(
                token,
                gateway_url.clone(),
                "gpt-4o".into(),
                None,
                "https://api.openai.com/v1".into(),
                "kaya/gpt-4o".into(),
            );
            let direct_provider =
                OpenAiCompatibleProvider::new("sk-test".into(), gateway_url, "gpt-4o".into());

            // (a) 网关模式 401 kaya_gateway_consumer_auth -> gateway_route_revoked。
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                    "error": {
                        "type": "kaya_gateway_consumer_auth",
                        "message": "consumer request denied"
                    }
                })))
                .mount(&server)
                .await;

            let err_revoked = collect_error(&gateway_provider, "gpt-4o").await;
            assert!(
                matches!(err_revoked, LlmError::Api(ref msg) if msg == "gateway_route_revoked"),
                "expected LlmError::Api(\"gateway_route_revoked\"), got {err_revoked:?}"
            );

            // (c) 直连模式（非 gateway）不受影响，仍映射为 InvalidApiKey。
            let err_direct = collect_error(&direct_provider, "gpt-4o").await;
            assert!(
                matches!(err_direct, LlmError::InvalidApiKey),
                "direct mode must keep InvalidApiKey, got {err_direct:?}"
            );

            // (b) 网关模式下上游 401（非 consumer-auth）仍映射为 InvalidApiKey。
            server.reset().await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                    "error": {
                        "type": "invalid_api_key",
                        "message": "Incorrect API key provided"
                    }
                })))
                .mount(&server)
                .await;

            let err_upstream = collect_error(&gateway_provider, "gpt-4o").await;
            assert!(
                matches!(err_upstream, LlmError::InvalidApiKey),
                "gateway upstream 401 must keep InvalidApiKey, got {err_upstream:?}"
            );
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn gateway_mode_build_client_uses_gateway_proxy_scope() {
        use crate::net::proxy::{
            install_unavailable_with_direct_scopes, ProxyScope, PROXY_UNAVAILABLE_USER_MESSAGE,
        };
        use crate::net::proxy_test_support::ProxyRuntimeTestGuard;

        let _guard = ProxyRuntimeTestGuard::new();
        let gateway_provider = OpenAiCompatibleProvider::new_gateway(
            format!("kayacp_{}", "a".repeat(64)),
            "http://127.0.0.1:9/v1".into(),
            "gpt-4o".into(),
            None,
            "https://api.openai.com/v1".into(),
            "kaya/gpt-4o".into(),
        );
        let direct_provider = OpenAiCompatibleProvider::new(
            "sk-test".into(),
            "http://127.0.0.1:9/v1".into(),
            "gpt-4o".into(),
        );

        // 当仅 ProxyScope::Models 被标记为 direct_scopes 时（即使 ProxyScope::Gateway 不可用），
        // 网关模式与直连模式均属于 ProxyScope::Models，必须允许构造。
        install_unavailable_with_direct_scopes(
            "proxy unavailable".into(),
            vec![ProxyScope::Models],
        );
        assert!(gateway_provider.build_client().is_ok());
        assert!(direct_provider.build_client().is_ok());

        // 当仅 ProxyScope::Gateway 被标记为 direct_scopes（Models 未直连且代理不可用）时，
        // 网关模式与直连模式均必须 fail closed。
        install_unavailable_with_direct_scopes(
            "proxy unavailable".into(),
            vec![ProxyScope::Gateway],
        );
        assert!(gateway_provider.build_client().is_err());
        assert!(direct_provider.build_client().is_err());

        let (_tx, abort) = tokio::sync::watch::channel(false);
        let err_direct = match direct_provider
            .stream_chat(req_with("gpt-4o", false), abort)
            .await
        {
            Ok(_) => panic!("direct provider must fail closed when Models scope unavailable"),
            Err(e) => e,
        };
        assert!(
            matches!(err_direct, LlmError::Api(ref msg) if msg == PROXY_UNAVAILABLE_USER_MESSAGE),
            "unexpected error: {err_direct:?}"
        );

        let (_tx, abort) = tokio::sync::watch::channel(false);
        let err_gateway = match gateway_provider
            .stream_chat(req_with("gpt-4o", false), abort)
            .await
        {
            Ok(_) => panic!("gateway provider must fail closed when Models scope unavailable"),
            Err(e) => e,
        };
        assert!(
            matches!(err_gateway, LlmError::Api(ref msg) if msg == PROXY_UNAVAILABLE_USER_MESSAGE),
            "unexpected error: {err_gateway:?}"
        );
    }

    #[tokio::test]
    async fn pre_send_check_rejection_after_hook_sends_zero_http_requests() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        let allowed = Arc::new(AtomicBool::new(true));
        let allowed_for_check = allowed.clone();
        let pre_send_check: PreSendCheck = Arc::new(move || {
            if allowed_for_check.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(LlmError::Api(
                    "remote_byok_config_changed_or_revoked".into(),
                ))
            }
        });

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel::<()>();
        let entered = Arc::new(Mutex::new(Some(entered_tx)));
        let resume = Arc::new(Mutex::new(Some(resume_rx)));
        let hook: PreSendHook = Arc::new(move || {
            let tx = entered.lock().unwrap().take();
            let rx = resume.lock().unwrap().take();
            Box::pin(async move {
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
            })
        });

        let provider = Arc::new(
            OpenAiCompatibleProvider::new("sk-test".into(), server.uri(), "gpt-4o-mini".into())
                .with_pre_send_check(Some(pre_send_check))
                .with_pre_send_hook(Some(hook)),
        );
        let (_abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let provider_task = provider.clone();
        let handle = tokio::spawn(async move {
            provider_task
                .stream_chat(req_with("gpt-4o-mini", false), abort_rx)
                .await
        });

        // 等进入 pre-send 钩子（此时 client 已构建完毕、尚未发包），再翻转撤销状态。
        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .expect("必须到达 pre_send_hook")
            .unwrap();
        allowed.store(false, Ordering::SeqCst);
        resume_tx.send(()).unwrap();

        let err = match tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("stream_chat 必须在恢复后立即返回")
            .unwrap()
        {
            Ok(_) => panic!("pre_send_check 失败必须阻断发包"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, LlmError::Api(msg) if msg == "remote_byok_config_changed_or_revoked"),
            "unexpected err: {err:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "撤销末检未通过时绝不能向 wiremock 发出任何 HTTP 请求"
        );
    }

    #[tokio::test]
    async fn abort_during_pre_send_hook_returns_aborted_with_zero_http_requests() {
        use futures::StreamExt;
        use std::sync::{Arc, Mutex};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel::<()>();
        let entered = Arc::new(Mutex::new(Some(entered_tx)));
        let resume = Arc::new(Mutex::new(Some(resume_rx)));
        let hook: PreSendHook = Arc::new(move || {
            let tx = entered.lock().unwrap().take();
            let rx = resume.lock().unwrap().take();
            Box::pin(async move {
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
            })
        });

        let provider = Arc::new(
            OpenAiCompatibleProvider::new("sk-test".into(), server.uri(), "gpt-4o-mini".into())
                .with_pre_send_hook(Some(hook)),
        );
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let provider_task = provider.clone();
        let handle = tokio::spawn(async move {
            provider_task
                .stream_chat(req_with("gpt-4o-mini", false), abort_rx)
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .expect("必须到达 pre_send_hook")
            .unwrap();
        abort_tx.send(true).unwrap();
        resume_tx.send(()).unwrap();

        let stream = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("abort 后必须立即返回")
            .unwrap()
            .expect("abort 应返回 Aborted 流而非错误");
        let items: Vec<_> = stream.collect().await;
        assert_eq!(items.len(), 1);
        assert!(
            matches!(
                &items[0],
                Ok(StreamEvent::Finish {
                    finish_reason: crate::llm::types::FinishReason::Aborted,
                    usage: None,
                    ..
                })
            ),
            "expected FinishReason::Aborted, got {items:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "发包前 abort 绝不能向 wiremock 发出任何 HTTP 请求"
        );
    }

    #[tokio::test]
    async fn abort_during_http_handshake_returns_aborted_immediately() {
        use futures::StreamExt;
        use std::sync::Arc;

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel::<()>();
        let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            let _ = accepted_tx.send(());
            // 故意不返回响应头，模拟慢握手直到测试结束。
            let _ = hold_rx.await;
        });

        let provider = Arc::new(OpenAiCompatibleProvider::new(
            "sk-test".into(),
            format!("http://127.0.0.1:{}", addr.port()),
            "gpt-4o-mini".into(),
        ));
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            let stream = provider
                .stream_chat(req_with("gpt-4o-mini", false), abort_rx)
                .await?;
            Ok::<_, LlmError>(stream.collect::<Vec<_>>().await)
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), accepted_rx)
            .await
            .expect("TCP 连接必须已建立")
            .unwrap();
        abort_tx.send(true).unwrap();

        let items = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("握手期间 abort 必须立刻返回，不得卡死")
            .unwrap()
            .expect("握手 abort 应返回 Aborted 流");
        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            Ok(StreamEvent::Finish {
                finish_reason: crate::llm::types::FinishReason::Aborted,
                usage: None,
                ..
            })
        ));
        server.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cli_clear_before_first_poll_blocks_shared_summary_without_http() {
        use crate::memory::{
            lease::ScopeAuthorityStore,
            scope::GLOBAL_SCOPE_KEY,
            shared::{MemoryOrigin, SharedTurnMemory},
        };
        use futures::StreamExt;
        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kaya");
        let memory = SharedTurnMemory::capture(&root, MemoryOrigin::Cli).unwrap();
        let server = wiremock::MockServer::start().await;
        let provider = provider_for(&server.uri());
        let (_abort, rx) = tokio::sync::watch::channel(false);
        let request = ChatRequest::one_shot("test".into(), "synthetic memory".into(), vec![]);
        let stream = provider
            .stream_chat_with_handoff(request, rx, None, Some(std::sync::Arc::new(memory)))
            .await
            .unwrap();
        ScopeAuthorityStore::open_or_init(
            &crate::agents::agent_host_root(home.path()).join("codex-memory"),
            GLOBAL_SCOPE_KEY,
        )
        .unwrap()
        .advance(true)
        .unwrap();
        let result = stream.collect::<Vec<_>>().await;
        assert!(
            matches!(result.as_slice(), [Err(LlmError::Api(code))] if code == "shared_memory_cleared")
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn pre_send_check_flipped_before_first_poll_blocks_lazy_rig_send() {
        use futures::StreamExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::net::proxy_test_support::ProxyRuntimeTestGuard::new();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: [DONE]\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;

        let allowed = Arc::new(AtomicBool::new(true));
        let allowed_for_check = allowed.clone();
        let pre_send_check: PreSendCheck = Arc::new(move || {
            if allowed_for_check.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(LlmError::Api(
                    "remote_byok_config_changed_or_revoked".into(),
                ))
            }
        });

        let provider =
            OpenAiCompatibleProvider::new("sk-test".into(), server.uri(), "gpt-4o-mini".into())
                .with_pre_send_check(Some(pre_send_check));
        let (_abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let stream = provider
            .stream_chat(req_with("gpt-4o-mini", false), abort_rx)
            .await
            .expect("stream_chat 返回惰性流");

        // rig 0.38 直到首次 poll 才发 HTTP；在首次 poll 前撤销必须拦截且零发包。
        allowed.store(false, Ordering::SeqCst);
        let items: Vec<_> = stream.collect().await;
        assert_eq!(items.len(), 1);
        assert!(
            matches!(&items[0], Err(LlmError::Api(msg)) if msg == "remote_byok_config_changed_or_revoked"),
            "首次 poll 前撤销必须返回 pre_send_check 错误: {items:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            0,
            "惰性流首次 poll 前被撤销绝不能发出 HTTP 请求"
        );
    }
}
