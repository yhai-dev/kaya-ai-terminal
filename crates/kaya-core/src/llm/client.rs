// crates/kaya-core/src/llm/client.rs
//
// LLMClient trait — the central abstraction for LLM providers.
// All provider implementations (DeepSeek, OpenAI, etc.) implement this trait.

use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;

use crate::llm::types::{StreamEvent, ToolDefinition};

use super::types::Message;

// ─── ChatRequest ────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    /// Per-turn reasoning model override. The current
    /// `OpenAiCompatibleProvider` reads `model` + `thinking_enabled`
    /// only — the agent loop's model switching happens at the frontend
    /// (`llm.ts::runAgent`), and the per-call Rust value is plumbed
    /// through for forward-compat with a future "per-turn reasoning
    /// model" feature (the design doc keeps it on the wire). See
    /// docs/superpowers/specs/2026-06-17-openai-compatible-llm-design.md
    /// §3.1 — the v1 ChatRequest shape is locked at the design doc.
    #[allow(dead_code)]
    pub reasoning_model: Option<String>,
    pub thinking_enabled: bool,
}

impl ChatRequest {
    /// Build a fresh, single-message `ChatRequest` for "one-shot" CLI
    /// invocations like `kaya run "<prompt>"`. The caller is
    /// responsible for filling in `tools` (from a `ToolRegistry`) and
    /// setting `thinking_enabled` / `reasoning_model` from their
    /// resolved config.
    ///
    /// The user message is given a stable id (`m_user_<uuid>`) so it
    /// lines up with the convention used in `llm_commands.rs::llm_chat`
    /// (`m_<uuid>` for streamed assistant / system, `m_user_<uuid>` for
    /// the user turn entry in conversation history).
    pub fn one_shot(model: String, user_text: String, tools: Vec<ToolDefinition>) -> Self {
        use crate::llm::types::{Message, Role};
        let user_message = Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_user_{}", uuid::Uuid::new_v4().simple()),
            role: Role::User,
            content: user_text,
            reasoning: None,
            tool_calls: None,
            tool_call_id: None,
            created_at: chrono::Utc::now().timestamp_millis(),
        };
        Self {
            model,
            messages: vec![user_message],
            tools,
            reasoning_model: None,
            thinking_enabled: false,
        }
    }
}

// ─── LlmError ─────────────────────────────────────────────────────────────

/// 上游拒绝分类(2026-09-14,server-first 契约)。
///
/// yunhou 代理把上游(DeepSeek)4xx 非 429 统一映射为 502 rejected;
/// 新服务端在响应体里附带 `upstream_status` / `upstream_code` 字段
/// (按服务端错误信封契约),客户端据此分类
/// 给出差异化的行动指引与恢复策略。老服务端缺省 → `None`,行为不变。
///
/// 分类驱动 agent.rs 的「自动压缩重试」决策:上下文超长类压缩后重试
/// 可能成功;内容审核 / 额度不足类重试必败,不值得多打一次上游。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamRejectKind {
    /// 会话超出模型上下文长度 —— 自动压缩早期消息后重试可能成功。
    ContextLengthExceeded,
    /// 上游内容审核拦截 —— 重试必败,引导用户调整提问内容。
    ContentFilter,
    /// 内置模型额度 / 上游账户余额不足 —— 重试必败,引导续费。
    InsufficientBalance,
    /// 服务端给了 upstream_code 但不在已知枚举内 —— 按 Unknown 处理
    /// (压缩重试仍值得试一次:可能是上下文类的新命名)。
    Unknown,
}

impl UpstreamRejectKind {
    /// 服务端 `upstream_code` 字符串 → 分类。未识别的一律 `Unknown`。
    pub fn from_code(code: &str) -> Self {
        match code {
            "context_length_exceeded" => Self::ContextLengthExceeded,
            "content_filter" => Self::ContentFilter,
            "insufficient_balance" => Self::InsufficientBalance,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("API key invalid")]
    InvalidApiKey,

    #[error("network error: {0}")]
    Network(String),

    #[error("malformed response: {0}")]
    Malformed(String),

    #[error("API error: {0}")]
    Api(String),

    /// 带 HTTP status 的 provider 错误(W5,2026-08-25):status 进用户
    /// 可见文案(audit 事后可定位是代理侧还是上游侧),retryable 由
    /// 构造处按语义填写 —— Display 与 Api 同为 "API error: {message}",
    /// 前端 banner / sentinel 契约零变化。
    ///
    /// `retry_after`(W1,2026-08-31):响应 `Retry-After` 头解析出的服务
    /// 端建议退避(秒级;HTTP-date 形态不解析)。内部类型字段,不上 wire
    /// —— 只有握手重试通道(agent.rs)读取,用于覆盖固定 1s 退避。
    ///
    /// `upstream_kind`(2026-09-14):502 rejected 时服务端附带的结构化
    /// 上游拒绝分类(见 `UpstreamRejectKind`);老服务端 / BYOK 路径 /
    /// 非拒绝类错误恒为 `None`。
    #[error("API error: {message}")]
    Http {
        status: u16,
        message: String,
        retryable: bool,
        retry_after: Option<std::time::Duration>,
        upstream_kind: Option<UpstreamRejectKind>,
    },
}

impl LlmError {
    /// 握手阶段是否值得自动重试一次(W5):网络错误与 429/5xx(非
    /// rejected)可重试;上游明确拒绝(4xx 映射的 502 rejected)、
    /// 鉴权、malformed 重试必败。流中途错误不在此列(调用方只
    /// 在握手失败时 consult)。
    pub fn retryable(&self) -> bool {
        match self {
            LlmError::Network(_) => true,
            LlmError::Http { retryable, .. } => *retryable,
            LlmError::InvalidApiKey | LlmError::Malformed(_) | LlmError::Api(_) => false,
        }
    }

    /// 服务端建议的退避时长(W1,2026-08-31):仅 `Http` 变体可能携带
    /// (来自 `Retry-After` 响应头);其余变体恒 None。调用方应自行设上限
    /// —— 服务端可宣称任意大的秒数,不能直接当 sleep 时长用。
    pub fn retry_after(&self) -> Option<std::time::Duration> {
        match self {
            LlmError::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// 是否为「上游拒绝」类错误(2026-09-14):yunhou 代理把上游 4xx
    /// 非 429 统一映射为 502 rejected —— `map_http_error` 的唯一
    /// `status == 502 && !retryable` 构造臂,该二元组即识别条件
    /// (普通 502 bad gateway 是 retryable;401/403 是 Api 变体)。
    pub fn is_upstream_rejection(&self) -> bool {
        matches!(
            self,
            LlmError::Http {
                status: 502,
                retryable: false,
                ..
            }
        )
    }

    /// 上游拒绝是否值得做「自动压缩会话后重试一次」(2026-09-14):
    /// 上下文超长类(及老服务端无分类的 Unknown / None)压缩后重试
    /// 可能成功;内容审核 / 额度不足类重试必败,不值得多打一次上游。
    pub fn worth_compaction_retry(&self) -> bool {
        match self {
            LlmError::Http { upstream_kind, .. } if self.is_upstream_rejection() => !matches!(
                upstream_kind,
                Some(UpstreamRejectKind::ContentFilter)
                    | Some(UpstreamRejectKind::InsufficientBalance)
            ),
            _ => false,
        }
    }
}

// ─── 上游错误文本净化(内置 / BYOK 共用)──────────────────────────────

/// JWT 片段(eyJ + 三段 base64url)匹配。上游错误文本可能回显
/// Authorization 头(JWT header + payload,含用户标识)—— 必须剥离
/// 后才能进入 LlmError(经 Tauri invoke 落前端 toast / console.error)。
static JWT_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
    // 完整三段 JWT,以及**截断的**片段(错误文本常把 JWT 截断成
    // `eyJhbGciOiJSUzI1NiIs...` 缺段):`eyJ` 开头 + ≥8 个 base64url 字符
    // 即命中 —— 残缺 payload 段(含用户标识)不残留进用户可见错误。
    // 误伤面:正常文本中 "eyJ" + 8+ 个 [A-Za-z0-9_-] 的连续串几乎只可能
    // 是 JWT(随机串概率可忽略)。
    regex::Regex::new(r"eyJ[A-Za-z0-9_-]{8,}(\.[A-Za-z0-9_-]+)*").unwrap()
});

/// 净化上游错误文本:JWT 片段替换为 `[jwt]` → Strict scrub( secret
/// 形态 redact)→ 超长截断到 200 字符。先 redact 后截断 —— 若先截断,
/// JWT / key 恰落在截断边界会被切开,半截形态正则匹配不到而残留。
///
/// R1(2026-08-31):从 yunhou_chat.rs 提升为 llm 模块内共享 —— BYOK
/// 路径(openai_compatible.rs 的 `InvalidStatusCodeWithMessage`)的上游
/// body 同样可能回显凭证片段,进用户可见 banner 前过同一道。
///
/// 2026-10-08(F5):补 Strict scrub。此前只剥 JWT,恶意 / 失守上游可在
/// 4xx/5xx body 里回显其它 secret 形态(API key / bearer token / PEM
/// 片段),原文会经 `Error(err)` 直发 IM 与前端 banner。scrub 只遮
/// secret/PII 形态,不改写排障语义;截断保持 200 字符不变。
pub(crate) fn sanitize_upstream_message(msg: &str) -> String {
    const MAX_MSG: usize = 200;
    let redacted = JWT_RE.replace_all(msg, "[jwt]");
    let scrubbed = crate::llm::scrub::scrub_text(&redacted, crate::llm::scrub::ScrubLevel::Strict);
    scrubbed.text.chars().take(MAX_MSG).collect()
}

// ─── LLMClient trait ─────────────────────────────────────────────────────

/// The core trait for LLM providers.
///
/// Implementors must:
/// - Return a `Stream<Item = Result<StreamEvent, LlmError>>` that emits
///   `StreamEvent::TextDelta`, `StreamEvent::ReasoningDelta`, `StreamEvent::ToolCall`,
///   and finally `StreamEvent::Finish` as the last event.
/// - Check the `abort` watch receiver before each chunk; if it flips to `true`,
///   emit `Finish { finish_reason: Aborted }` and return.
/// - Map provider-specific errors to `LlmError` variants.
#[async_trait]
pub trait LLMClient: Send + Sync {
    /// 已解析且由客户端在发送时复核的模型路由，不含凭据。
    fn model_history_key(&self) -> Option<&str> {
        None
    }

    /// Stream a chat completion.
    ///
    /// The returned stream MUST emit `Finish` as the last event.
    /// The stream MAY emit `ToolCall` events; the caller (`llm_commands`) is
    /// responsible for executing tools and continuing the loop.
    async fn stream_chat(
        &self,
        request: ChatRequest,
        abort: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>;

    /// 携带项目交接的请求在首次提交给传输时复核原授权代际。
    /// 共享摘要独立绑定到本次尝试，IM 网关须将同一凭证带到真正的上游发送点。
    async fn stream_chat_with_handoff(
        &self,
        request: ChatRequest,
        abort: tokio::sync::watch::Receiver<bool>,
        permit: Option<crate::memory::scope::ProjectHandoffPermit>,
        memory: Option<std::sync::Arc<crate::memory::shared::SharedTurnMemory>>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError> {
        if permit.is_none() && memory.is_none() {
            return self.stream_chat(request, abort).await;
        }
        let mut send = self.stream_chat(request, abort);
        let mut submitted = false;
        let revoked = || LlmError::Api("shared_memory_cleared".into());
        let mut stream = std::future::poll_fn(|cx| {
            let mut poll = || {
                if let Some(permit) = permit.as_ref().filter(|_| !submitted) {
                    permit
                        .with_current(|| send.as_mut().poll(cx))
                        .unwrap_or_else(|| {
                            std::task::Poll::Ready(Err(LlmError::Api(
                                "handoff_project_revoked".into(),
                            )))
                        })
                } else {
                    send.as_mut().poll(cx)
                }
            };
            let polled = match &memory {
                Some(memory) => memory
                    .with_current_submission(poll)
                    .unwrap_or_else(|| std::task::Poll::Ready(Err(revoked()))),
                None => poll(),
            };
            submitted = true;
            polled
        })
        .await?;
        let Some(memory) = memory else {
            return Ok(stream);
        };
        // CLI 使用的 rig EventSource 到首次轮询才可能提交。构造流成功不能代替发包时复核。
        let mut started = false;
        let mut denied = false;
        Ok(Box::pin(futures::stream::poll_fn(move |cx| {
            if denied {
                return std::task::Poll::Ready(None);
            }
            if started {
                return stream.as_mut().poll_next(cx);
            }
            match memory.with_current_submission(|| stream.as_mut().poll_next(cx)) {
                Some(polled) => {
                    started = polled.is_ready();
                    polled
                }
                None => {
                    denied = true;
                    std::task::Poll::Ready(Some(Err(revoked())))
                }
            }
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shot_builds_single_user_message_with_stable_shape() {
        let req = ChatRequest::one_shot(
            "deepseek-v3".into(),
            "你好".into(),
            vec![ToolDefinition {
                name: "probe_env".into(),
                description: "env".into(),
                parameters: serde_json::json!({"type": "object"}),
            }],
        );
        assert_eq!(req.model, "deepseek-v3");
        assert_eq!(req.messages.len(), 1);
        let m = &req.messages[0];
        assert!(m.id.starts_with("m_user_"));
        assert_eq!(m.content, "你好");
        assert_eq!(m.role, crate::llm::types::Role::User);
        assert!(m.tool_calls.is_none() && m.tool_call_id.is_none());
        assert_eq!(req.tools.len(), 1);
        assert_eq!(req.tools[0].name, "probe_env");
        assert!(req.reasoning_model.is_none());
        assert!(!req.thinking_enabled);
    }

    #[test]
    fn one_shot_message_ids_are_unique() {
        let a = ChatRequest::one_shot("m".into(), "x".into(), vec![]);
        let b = ChatRequest::one_shot("m".into(), "x".into(), vec![]);
        assert_ne!(a.messages[0].id, b.messages[0].id);
    }

    #[test]
    fn retry_after_only_on_http_variant() {
        let with = LlmError::Http {
            status: 429,
            message: "busy".into(),
            retryable: true,
            retry_after: Some(std::time::Duration::from_secs(7)),
            upstream_kind: None,
        };
        assert_eq!(with.retry_after(), Some(std::time::Duration::from_secs(7)));
        let without = LlmError::Http {
            status: 500,
            message: "boom".into(),
            retryable: true,
            retry_after: None,
            upstream_kind: None,
        };
        assert_eq!(without.retry_after(), None);
        assert_eq!(LlmError::Network("x".into()).retry_after(), None);
        assert_eq!(LlmError::Api("x".into()).retry_after(), None);
    }

    #[test]
    fn upstream_rejection_detection_and_compaction_policy() {
        let rejected = |upstream_kind| LlmError::Http {
            status: 502,
            message: "rejected".into(),
            retryable: false,
            retry_after: None,
            upstream_kind,
        };
        // 502 + 不可重试 = 上游拒绝(map_http_error 唯一构造臂)。
        assert!(rejected(None).is_upstream_rejection());
        assert!(rejected(Some(UpstreamRejectKind::ContextLengthExceeded)).is_upstream_rejection());
        // 普通 502(可重试)/ 404 / Api 变体都不算。
        let plain_502 = LlmError::Http {
            status: 502,
            message: "bad gateway".into(),
            retryable: true,
            retry_after: None,
            upstream_kind: None,
        };
        assert!(!plain_502.is_upstream_rejection());
        assert!(!LlmError::Api("x".into()).is_upstream_rejection());
        // 压缩重试策略:上下文超长 / 未知 / 老服务端(None)值得试;
        // 内容审核 / 额度不足重试必败。
        assert!(rejected(None).worth_compaction_retry());
        assert!(rejected(Some(UpstreamRejectKind::Unknown)).worth_compaction_retry());
        assert!(rejected(Some(UpstreamRejectKind::ContextLengthExceeded)).worth_compaction_retry());
        assert!(!rejected(Some(UpstreamRejectKind::ContentFilter)).worth_compaction_retry());
        assert!(!rejected(Some(UpstreamRejectKind::InsufficientBalance)).worth_compaction_retry());
        assert!(!plain_502.worth_compaction_retry());
    }

    #[test]
    fn upstream_reject_kind_from_code() {
        assert_eq!(
            UpstreamRejectKind::from_code("context_length_exceeded"),
            UpstreamRejectKind::ContextLengthExceeded
        );
        assert_eq!(
            UpstreamRejectKind::from_code("content_filter"),
            UpstreamRejectKind::ContentFilter
        );
        assert_eq!(
            UpstreamRejectKind::from_code("insufficient_balance"),
            UpstreamRejectKind::InsufficientBalance
        );
        assert_eq!(
            UpstreamRejectKind::from_code("some_new_code"),
            UpstreamRejectKind::Unknown
        );
        assert_eq!(
            UpstreamRejectKind::from_code(""),
            UpstreamRejectKind::Unknown
        );
    }

    #[test]
    fn llm_error_display_rounds_out_all_variants() {
        let cases = [
            (LlmError::InvalidApiKey, "API key invalid"),
            (
                LlmError::Network("timeout".into()),
                "network error: timeout",
            ),
            (
                LlmError::Malformed("bad json".into()),
                "malformed response: bad json",
            ),
            (LlmError::Api("429".into()), "API error: 429"),
        ];
        for (err, expected) in cases {
            assert_eq!(err.to_string(), expected);
        }
    }

    #[test]
    fn sanitize_strips_truncated_jwt_fragments() {
        // 截断的 JWT(`eyJ...` 缺段)必须被剥离,payload 段(含用户标识)
        // 不残留进用户可见错误。
        let msg = "auth failed: token eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJ1c2VyIjoiYWxpY2UifQ expired";
        let out = sanitize_upstream_message(msg);
        assert!(
            !out.contains("eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9"),
            "got: {out}"
        );
        assert!(out.contains("[jwt]"), "got: {out}");
        assert!(out.contains("expired"), "非 JWT 文本保留: {out}");

        // 只截断到 header 段(payload 也缺)同样剥离。
        let out2 = sanitize_upstream_message("token eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9 cut off");
        assert!(
            !out2.contains("eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9"),
            "got: {out2}"
        );
        assert!(out2.contains("[jwt]"), "got: {out2}");
    }

    #[test]
    fn sanitize_scrubs_secret_shapes_beyond_jwt() {
        // 2026-10-08(F5):上游 4xx/5xx body 回显的非 JWT secret 形态
        // (API key 等)必须经 Strict scrub redact,不得原文进 LlmError
        // (该文案会经 Error 事件直发 IM 与前端 banner)。
        let key = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
        let out = sanitize_upstream_message(&format!("upstream 400: invalid key {key} provided"));
        assert!(!out.contains(key), "secret 形态必须被 redact: {out}");
        assert!(out.contains("[REDACTED:"), "应落 placeholder: {out}");
        // 非 secret 文本保留(排障语义不变)。
        assert!(out.contains("invalid key"), "got: {out}");
    }

    #[test]
    fn sanitize_truncates_after_scrub() {
        // 顺序锁:先 JWT 剥离 + Strict scrub,后 200 字符截断 ——
        // 截断边界的半截 secret 不残留。
        let long = format!(
            "{} sk-abcdefghijklmnopqrstuvwxyz0123456789",
            "x".repeat(300)
        );
        let out = sanitize_upstream_message(&long);
        assert!(out.chars().count() <= 200, "截断到 200: {}", out.len());
        assert!(
            !out.contains("abcdefghijklmnopqrstuvwxyz0123456789"),
            "截断边界不得残留半截 key: {out}"
        );
    }
}
