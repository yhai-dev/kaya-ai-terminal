//! Integration tests for `run_chat_loop` denial feedback.
//
// Tests in this module use a scripted LLMClient + scripted Tool to
// exercise the full agent loop without a real LLM provider or real
// shell execution.  See Task 3 of the llm-tool-use-discipline plan.

use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Mutex;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use serde_json::Value;
use tokio::sync::watch;

use crate::llm::agent::run_chat_loop;
use crate::llm::agent_events::{LlmEventSink, RecordingSink};
use crate::llm::client::{ChatRequest, LLMClient, LlmError};
use crate::llm::conversation::ConversationStore;
use crate::llm::events::LlmEvent;
use crate::llm::locale::Locale;
use crate::llm::tool_registry::{DeniedStage, Tool, ToolError, ToolResult};
use crate::llm::types::{FinishReason, Message, Role, StreamEvent};

/// Scripted LLMClient for integration tests.
///
/// Stores a queue of responses; each call to `stream_chat` pops one
/// response and records the `ChatRequest` that was sent.
///
/// `pub`(struct + `new`):同 crate 的其他 cfg(test) 模块(如
/// `channels::inbound` 测试)复用本替身驱动 `run_chat_loop`,避免
/// 各处重复定义。仅测试编译期可见(agent_loop_tests 模块本身是
/// `#[cfg(test)]`)。
/// W5(2026-08-25):脚本化响应 —— 正常 Ok 事件流,或握手即失败
/// (`stream_chat` 直接返回 Err,表达「握手失败」场景;原有的
/// Vec<StreamEvent> 脚本表达不了这个路径)。
pub enum ScriptedResponse {
    Events(Vec<StreamEvent>),
    HandshakeError(LlmError),
    /// W1(2026-08-31):握手永远悬挂(future pending),触发
    /// STREAM_HANDSHAKE_TIMEOUT 分支。配 `start_paused` 测试:暂停
    /// 时钟下 30s 超时瞬时到期。
    HandshakeHang,
    /// 2026-09-29(复审 #9 测试缺口 a):先吐给定事件、随后流永久悬挂
    /// —— 表达「流中途挂起」,让 abort / idle_timeout 落在静默 defer
    /// 等中途状态上(Events 变体的 stream::iter 一口气吐完,abort
    /// 插不进去)。
    EventsThenHang(Vec<StreamEvent>),
}

pub struct ScriptedLlmClient {
    history_key: &'static str,
    responses: Arc<std::sync::Mutex<VecDeque<ScriptedResponse>>>,
    requests: Arc<std::sync::Mutex<Vec<ChatRequest>>>,
    request_notify: Arc<tokio::sync::Notify>,
}

impl ScriptedLlmClient {
    pub fn new(responses: Vec<Vec<StreamEvent>>) -> Self {
        Self::new_mixed(
            responses
                .into_iter()
                .map(ScriptedResponse::Events)
                .collect(),
        )
    }

    /// 混合脚本:依次弹出 Events / HandshakeError,用于握手重试测试。
    pub fn new_mixed(responses: Vec<ScriptedResponse>) -> Self {
        Self {
            history_key: "scripted-llm",
            responses: Arc::new(std::sync::Mutex::new(responses.into())),
            requests: Arc::new(std::sync::Mutex::new(Vec::new())),
            request_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// `pub`(2026-09-29 复审 #1/#3):channels::inbound 的 host 回合测试
    /// 要断言「纠偏重试发生了几次 / nudge 是否落在请求末尾」。
    pub fn with_history_key(mut self, key: &'static str) -> Self {
        self.history_key = key;
        self
    }

    pub fn take_requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// 事件驱动等待至少 `min_count` 次握手请求被记录（不触碰 tokio 定时器，
    /// 因此在 `start_paused = true` 测试中不会推进虚拟时钟，也不依赖固定次数
    /// `yield_now` 竞态 `spawn_blocking` 初始化）。
    pub async fn wait_for_request_count(&self, min_count: usize) {
        loop {
            let notified = self.request_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.requests.lock().unwrap().len() >= min_count {
                return;
            }
            notified.await;
        }
    }
}

#[async_trait]
impl LLMClient for ScriptedLlmClient {
    fn model_history_key(&self) -> Option<&str> {
        Some(self.history_key)
    }

    async fn stream_chat(
        &self,
        request: ChatRequest,
        _abort: watch::Receiver<bool>,
    ) -> Result<std::pin::Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>
    {
        self.requests.lock().unwrap().push(request);
        self.request_notify.notify_waiters();
        let response = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                panic!(
                    "ScriptedLlmClient ran out of responses — need more responses in test script"
                )
            });
        match response {
            ScriptedResponse::Events(events) => {
                Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
            }
            ScriptedResponse::HandshakeError(e) => Err(e),
            ScriptedResponse::HandshakeHang => {
                // 永不 resolve:start_paused 测试里由握手超时 watchdog
                // 裁掉;真实运行中等价于 provider 接受连接后永不响应。
                futures::future::pending::<()>().await;
                unreachable!("pending() never resolves")
            }
            ScriptedResponse::EventsThenHang(events) => Ok(Box::pin(
                futures::stream::iter(events.into_iter().map(Ok)).chain(futures::stream::pending()),
            )),
        }
    }
}

/// A tool that can be scripted to deny or succeed per-call.
pub(super) struct ScriptedArgsTool {
    executions: std::sync::atomic::AtomicUsize,
}

impl ScriptedArgsTool {
    pub(super) fn new() -> Self {
        Self {
            executions: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

use std::borrow::Cow;

#[async_trait]
impl Tool for ScriptedArgsTool {
    fn name(&self) -> &str {
        "test_tool"
    }

    fn description(&self, _locale: Locale) -> Cow<'_, str> {
        Cow::Borrowed("A test tool")
    }

    fn parameters_schema(&self, _locale: Locale) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "should_deny": {
                    "type": "boolean",
                    "description": "If true, the tool returns a denial"
                }
            },
            "required": ["should_deny"]
        })
    }

    async fn execute(
        &self,
        args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        _locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        self.executions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // W1(2026-08-31):模拟 tavily 工具失败 ——
        // `tavily_error_to_tool_error` 把 TavilyError 压成
        // ToolError::Execution(model_message(locale)),chat loop 应识别回
        // event_code/is_permanent(见 classify_tavily_execution)。
        // 本测试套件的 run_with_client 以 Locale::En 驱动 loop,
        // 因此模拟错误文案也用 En —— 与真实工具行为一致
        // (错误文本与分类都取当回合 locale)。
        if args.get("fail_with").and_then(|v| v.as_str()) == Some("tavily_invalid_key") {
            return Err(ToolError::Execution(
                crate::llm::tools::tavily::error::TavilyError::InvalidKey.model_message(Locale::En),
            ));
        }
        // R1(2026-08-31):模拟普通工具执行失败 —— 验证 err_info.message
        // 不带 ToolError::Execution 的 Display 前缀 "execution failed: "。
        if args.get("fail_with").and_then(|v| v.as_str()) == Some("generic_exec") {
            return Err(ToolError::Execution("command not found".to_string()));
        }
        // 2026-09-29:模拟工具内资源不存在(tab 已关闭 / 滚动日志缺失)
        // —— TargetNotFound 与 registry miss(NotFound)分流,stage /
        // IM 文案 / 喂回模型内容三分开。
        if args.get("fail_with").and_then(|v| v.as_str()) == Some("target_not_found") {
            return Err(ToolError::TargetNotFound(
                "read scrollback /home/x/.kaya/terminal/t1.log: No such file;该 tab 暂无滚动日志,当前画面请改用 terminal_read"
                    .to_string(),
            ));
        }
        let should_deny = args
            .get("should_deny")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if should_deny {
            Err(ToolError::Denied {
                stage: DeniedStage::Policy,
                reason: "[policy:allowlist-miss] test denial".to_string(),
            })
        } else {
            Ok(ToolResult {
                output: args
                    .get("output")
                    .and_then(Value::as_str)
                    .unwrap_or("ok")
                    .to_string(),
                metadata: None,
            })
        }
    }
}

// ─── Event helpers ────────────────────────────────────────────────────────────

fn text_event(message_id: &str, delta: &str) -> StreamEvent {
    StreamEvent::TextDelta {
        message_id: message_id.to_string(),
        delta: delta.to_string(),
    }
}

fn tool_event(
    message_id: &str,
    tool_call_id: &str,
    name: &str,
    args: serde_json::Value,
) -> StreamEvent {
    StreamEvent::ToolCall {
        message_id: message_id.to_string(),
        tool_call_id: tool_call_id.to_string(),
        name: name.to_string(),
        args,
    }
}

fn finish_event(message_id: &str, finish_reason: FinishReason) -> StreamEvent {
    StreamEvent::Finish {
        message_id: message_id.to_string(),
        finish_reason,
        usage: None,
    }
}

/// 带用量的 Finish(2026-10-21 用量记账接线测试用):上游给了 usage
/// 的形态(Provider 路径 = `Some(Usage{...})`)。
fn finish_event_with_usage(
    message_id: &str,
    finish_reason: FinishReason,
    usage: crate::llm::types::Usage,
) -> StreamEvent {
    StreamEvent::Finish {
        message_id: message_id.to_string(),
        finish_reason,
        usage: Some(usage),
    }
}

/// 记账探针(2026-10-21):把 UsageEvent 收进内存,供 agent loop 接线
/// 级断言(不碰磁盘)。
struct SpyUsageRecorder(std::sync::Mutex<Vec<crate::usage_stats::UsageEvent>>);

impl SpyUsageRecorder {
    fn new() -> Self {
        Self(std::sync::Mutex::new(Vec::new()))
    }

    fn events(&self) -> Vec<crate::usage_stats::UsageEvent> {
        self.0.lock().unwrap().clone()
    }
}

impl crate::usage_stats::UsageRecorder for SpyUsageRecorder {
    fn record(&self, ev: &crate::usage_stats::UsageEvent) {
        self.0.lock().unwrap().push(ev.clone());
    }
}

/// 造一个带探针的 meter(身份四元组固定,便于断言字段来源)。
fn spy_meter(
    spy: &Arc<SpyUsageRecorder>,
    source: &str,
    agent: &str,
    provider_id: &str,
    model_id: &str,
) -> crate::usage_stats::UsageMeter {
    crate::usage_stats::UsageMeter {
        deployment: crate::usage_stats::UsageDeployment::Local,
        recorder: spy.clone(),
        source: source.to_string(),
        agent: agent.to_string(),
        provider_id: provider_id.to_string(),
        model_id: model_id.to_string(),
    }
}

// ─── Test driver ──────────────────────────────────────────────────────────────

/// Minimal helper to run one chat loop turn with scripted client + tool.
///
/// * `responses` — one response per provider request (the loop issues one
///   request per response that contains tool calls, then a final request
///   when the LLM stops with no tool calls).
/// * `initial_messages` — messages pre-loaded into the conversation store
///   before the loop starts.
///
/// Passes `max_context_messages = None` (no trimming); use
/// `run_once_with_max` to exercise the trim path.
async fn run_once(
    responses: Vec<Vec<StreamEvent>>,
    initial_messages: Vec<Message>,
) -> (Arc<RecordingSink>, ConversationStore, Vec<ChatRequest>) {
    run_once_with_max(responses, initial_messages, None).await
}

/// Same as `run_once` but plumbs `max_context_messages` into
/// `run_chat_loop` (2026-08-05 review C1 seam test).
async fn run_once_with_max(
    responses: Vec<Vec<StreamEvent>>,
    initial_messages: Vec<Message>,
    max_context_messages: Option<usize>,
) -> (Arc<RecordingSink>, ConversationStore, Vec<ChatRequest>) {
    let client = Arc::new(ScriptedLlmClient::new(responses));
    let (sink, conversations) =
        run_with_client(client.clone(), initial_messages, max_context_messages).await;
    (sink, conversations, client.take_requests())
}

/// 与 `run_once` 相同,但 thinking_enabled=true —— 验证 <think> 剥除
/// 内容转投 reasoning 通道(2026-09-06)。
async fn run_once_thinking(
    responses: Vec<Vec<StreamEvent>>,
    initial_messages: Vec<Message>,
) -> (Arc<RecordingSink>, ConversationStore, Vec<ChatRequest>) {
    let client = Arc::new(ScriptedLlmClient::new(responses));
    let (sink, conversations) =
        run_with_client_opts(client.clone(), initial_messages, None, true, false, false).await;
    (sink, conversations, client.take_requests())
}

/// 与 `run_once` 相同,但 host_turn=true —— host 自动回合静默协议
/// (2026-09-29,P0)用例的驱动入口。
async fn run_once_host(
    responses: Vec<Vec<StreamEvent>>,
    initial_messages: Vec<Message>,
) -> (Arc<RecordingSink>, ConversationStore, Vec<ChatRequest>) {
    let client = Arc::new(ScriptedLlmClient::new(responses));
    let (sink, conversations) =
        run_with_client_opts(client.clone(), initial_messages, None, false, true, false).await;
    (sink, conversations, client.take_requests())
}

/// 与 `run_once_host` 相同,但 must_reply=true —— 复审 #3 纠偏重试
/// 用例的驱动入口。
async fn run_once_host_must_reply(
    responses: Vec<Vec<StreamEvent>>,
    initial_messages: Vec<Message>,
) -> (Arc<RecordingSink>, ConversationStore, Vec<ChatRequest>) {
    let client = Arc::new(ScriptedLlmClient::new(responses));
    let (sink, conversations) =
        run_with_client_opts(client.clone(), initial_messages, None, false, true, true).await;
    (sink, conversations, client.take_requests())
}

/// 与 `run_once_with_max` 相同的驱动,但接受任意 `LLMClient` ——
/// 用于脚本化「流中途报错 / 流卡死」这类 ScriptedLlmClient(只会吐
/// Ok 事件)表达不了的异常路径。
async fn run_with_client(
    client: Arc<dyn LLMClient>,
    initial_messages: Vec<Message>,
    max_context_messages: Option<usize>,
) -> (Arc<RecordingSink>, ConversationStore) {
    run_with_client_opts(
        client,
        initial_messages,
        max_context_messages,
        false,
        false,
        false,
    )
    .await
}

/// `run_with_client` 的全参数版:额外可指定 thinking_enabled 与
/// host_turn / must_reply —— 前者用于 <think> 剥除的 thinking ON/OFF
/// 双态验证(2026-09-06),后两者用于 host 回合静默协议
/// (2026-09-29,P0 + 复审 #3 纠偏重试)。
async fn run_with_client_opts(
    client: Arc<dyn LLMClient>,
    initial_messages: Vec<Message>,
    max_context_messages: Option<usize>,
    thinking_enabled: bool,
    host_turn: bool,
    must_reply: bool,
) -> (Arc<RecordingSink>, ConversationStore) {
    run_with_client_opts_and_meter(
        client,
        initial_messages,
        max_context_messages,
        thinking_enabled,
        host_turn,
        must_reply,
        None,
    )
    .await
}

/// `run_with_client_opts` + 用量记账上下文(2026-10-21):带
/// `usage_meter` 跑一轮,供「Finish.usage → 记账 sink」接线级回归
/// (逐 LLM 请求记账的锁)。
async fn run_with_client_opts_and_meter(
    client: Arc<dyn LLMClient>,
    initial_messages: Vec<Message>,
    max_context_messages: Option<usize>,
    thinking_enabled: bool,
    host_turn: bool,
    must_reply: bool,
    usage_meter: Option<crate::usage_stats::UsageMeter>,
) -> (Arc<RecordingSink>, ConversationStore) {
    run_with_lifecycle(
        client,
        initial_messages,
        max_context_messages,
        thinking_enabled,
        host_turn,
        must_reply,
        usage_meter,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_with_lifecycle(
    client: Arc<dyn LLMClient>,
    initial_messages: Vec<Message>,
    max_context_messages: Option<usize>,
    thinking_enabled: bool,
    host_turn: bool,
    must_reply: bool,
    usage_meter: Option<crate::usage_stats::UsageMeter>,
    lifecycle: Option<Arc<crate::llm::turn_lifecycle::TurnLifecycleRegistry>>,
) -> (Arc<RecordingSink>, ConversationStore) {
    run_with_prompt_context(
        client,
        initial_messages,
        max_context_messages,
        thinking_enabled,
        host_turn,
        must_reply,
        usage_meter,
        lifecycle,
        Locale::En,
        false,
        String::new(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_with_prompt_context(
    client: Arc<dyn LLMClient>,
    initial_messages: Vec<Message>,
    max_context_messages: Option<usize>,
    thinking_enabled: bool,
    host_turn: bool,
    must_reply: bool,
    usage_meter: Option<crate::usage_stats::UsageMeter>,
    lifecycle: Option<Arc<crate::llm::turn_lifecycle::TurnLifecycleRegistry>>,
    locale: Locale,
    light_prompt: bool,
    trusted_root: String,
) -> (Arc<RecordingSink>, ConversationStore) {
    let tool = std::sync::Arc::new(ScriptedArgsTool::new());
    let mut registry = crate::llm::tool_registry::ToolRegistry::new();
    if !light_prompt {
        registry.register(tool);
        // 2026-11-04(#172 复审):run_shell 专属教学按本轮工具注册条件化,
        // 夹具带上 run_shell 才能看到查文档段 / 空输出自检等文案。
        registry.register(Arc::new(StubTerminalTool {
            tool_name: "run_shell",
            executions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }));
        if !trusted_root.is_empty() {
            for tool_name in ["terminal_write", "agent_state"] {
                registry.register(Arc::new(StubTerminalTool {
                    tool_name,
                    executions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }));
            }
        }
    }
    let tool_defs = registry.definitions(locale);

    let conversations = ConversationStore::new();
    let conversation_id = conversations.create().await;
    for msg in initial_messages {
        conversations.append_message(&conversation_id, msg).await;
    }

    let sink = Arc::new(RecordingSink::new());
    let lease = lifecycle.map(|registry| {
        registry.register(
            conversation_id.clone(),
            Some("test-turn".into()),
            "desktop".into(),
            None,
            Some("test-session".into()),
            Some("test-owner".into()),
        )
    });
    if let Some(lease) = &lease {
        lease.activate();
    }
    let sink_arc: Arc<dyn LlmEventSink> = lease
        .as_ref()
        .map(|lease| lease.sink(sink.clone()))
        .unwrap_or_else(|| sink.clone());
    let emitter = crate::llm::events::LlmEventEmitter::new();
    let batch_handle = Arc::new(watch::channel(false).0);
    let abort_flags: Arc<Mutex<std::collections::HashMap<String, Arc<watch::Sender<bool>>>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let my_sender = Arc::new(watch::channel(false).0);
    let debug_turn_indexes: Arc<tokio::sync::Mutex<std::collections::HashMap<String, u64>>> =
        Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (_abort_tx, abort_rx) = watch::channel(false);

    run_chat_loop(
        sink_arc,
        client,
        conversations.clone(),
        registry,
        conversation_id.clone(),
        vec![],
        tool_defs,
        "test-model".into(),
        None,
        thinking_enabled,
        abort_rx,
        emitter,
        batch_handle,
        abort_flags,
        my_sender,
        String::new(), // chat_session_id
        false,         // debug_capture
        String::new(), // base_url
        trusted_root,
        locale,
        None, // debug_turn_index
        debug_turn_indexes,
        max_context_messages,
        light_prompt,
        host_turn,
        must_reply,
        usage_meter,
        None, // shared_memory
    )
    .await;

    (sink, conversations)
}

/// 英文提问先读日期、再读中文驾驶资料:每轮真实 provider 请求都要保留
/// 用户语言优先级,原始工具内容本身仍逐字保留,不能靠删中文掩盖漂移。
#[tokio::test]
async fn reply_language_policy_survives_tool_results() {
    let date = "Wed Nov  4 16:20:00 CST 2026";
    let driving_doc = "驾驶参考:先读取屏幕,确认目标 agent 后再转达。";
    let mut initial = one_user_message();
    initial[0].content = "what's the time now?".into();
    let (_, _, requests) = run_once(
        vec![
            vec![
                tool_event(
                    "m1",
                    "date",
                    "test_tool",
                    serde_json::json!({"output": date}),
                ),
                finish_event("m1", FinishReason::ToolCalls),
            ],
            vec![
                tool_event(
                    "m2",
                    "docs",
                    "test_tool",
                    serde_json::json!({"output": driving_doc}),
                ),
                finish_event("m2", FinishReason::ToolCalls),
            ],
            vec![
                text_event("m3", "It is 4:20 PM CST."),
                finish_event("m3", FinishReason::Stop),
            ],
        ],
        initial,
    )
    .await;

    assert_eq!(requests.len(), 3);
    for request in &requests {
        let system = &request.messages[0].content;
        assert!(
            system.contains("latest real user language (default English)"),
            "{system}"
        );
        assert!(
            system.contains("explicit language requests win"),
            "{system}"
        );
        assert!(
            system.contains("Ignore tools/docs/code/prior reply language"),
            "{system}"
        );
    }
    let tools: Vec<_> = requests[2]
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(tools, [date, driving_doc]);
}

#[tokio::test]
async fn reply_language_policy_length_retry_preserves_original_user_language() {
    let mut initial = one_user_message();
    initial[0].content = "Please explain in English.".into();
    let (_, _, requests) = run_once(
        vec![
            vec![
                text_event("m1", "The explanation starts"),
                finish_event("m1", FinishReason::Length),
            ],
            vec![
                text_event("m2", " and continues."),
                finish_event("m2", FinishReason::Stop),
            ],
        ],
        initial,
    )
    .await;
    assert_eq!(requests.len(), 2);
    let continuation = requests[1].messages.last().unwrap();
    assert_eq!(continuation.role, Role::User);
    assert!(
        continuation
            .content
            .contains("Preserve the original user's requested response language"),
        "{}",
        continuation.content
    );
    assert!(
        !continuation
            .content
            .chars()
            .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
        "英文回合的内部续写提示不得注入中文: {}",
        continuation.content
    );
}

/// 内部续写提示的语言必须跟**最新真实用户消息**,不能由 UI locale 决定。
///
/// 2026-11-04(#172):此前按 locale 选中文或英文续写提示 —— 中文界面 +
/// 英文提问时,续写提示本身会把回答带偏成中文。反向(英文界面 + 中文提问)
/// 同理。明确语言要求优先。
#[tokio::test]
async fn reply_language_policy_length_retry_follows_user_language_not_ui_locale() {
    // 中文界面 + 英文真实用户 → 续写提示必须是英文变体。
    {
        let client = Arc::new(ScriptedLlmClient::new(vec![
            vec![
                text_event("m1", "The explanation starts"),
                finish_event("m1", FinishReason::Length),
            ],
            vec![
                text_event("m2", " and continues."),
                finish_event("m2", FinishReason::Stop),
            ],
        ]));
        let mut initial = one_user_message();
        initial[0].content = "Please explain in English.".into();
        run_with_prompt_context(
            client.clone(),
            initial,
            None,
            false,
            false,
            false,
            None,
            None,
            Locale::ZhCn,
            false,
            String::new(),
        )
        .await;
        let requests = client.take_requests();
        assert_eq!(requests.len(), 2);
        let continuation = requests[1].messages.last().unwrap();
        assert_eq!(continuation.role, Role::User);
        assert!(
            !continuation
                .content
                .chars()
                .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "中文界面 + 英文提问:续写提示不得注入中文: {}",
            continuation.content
        );
        assert!(
            continuation
                .content
                .contains("Preserve the original user's requested response language"),
            "{}",
            continuation.content
        );
    }

    // 反向:英文界面 + 中文真实用户 → 续写提示必须是中文变体。
    {
        let client = Arc::new(ScriptedLlmClient::new(vec![
            vec![
                text_event("m1", "解释开始"),
                finish_event("m1", FinishReason::Length),
            ],
            vec![
                text_event("m2", ",继续。"),
                finish_event("m2", FinishReason::Stop),
            ],
        ]));
        let mut initial = one_user_message();
        initial[0].content = "请解释这段代码。".into();
        run_with_prompt_context(
            client.clone(),
            initial,
            None,
            false,
            false,
            false,
            None,
            None,
            Locale::En,
            false,
            String::new(),
        )
        .await;
        let requests = client.take_requests();
        assert_eq!(requests.len(), 2);
        let continuation = requests[1].messages.last().unwrap();
        assert_eq!(continuation.role, Role::User);
        assert!(
            continuation.content.contains("保持原用户要求的回复语言"),
            "英文界面 + 中文提问:续写提示应保持中文语义: {}",
            continuation.content
        );
    }

    // 明确语言要求优先:中文界面 +「请用英文回答」→ 英文变体。
    {
        let client = Arc::new(ScriptedLlmClient::new(vec![
            vec![
                text_event("m1", "The explanation starts"),
                finish_event("m1", FinishReason::Length),
            ],
            vec![
                text_event("m2", " and continues."),
                finish_event("m2", FinishReason::Stop),
            ],
        ]));
        let mut initial = one_user_message();
        initial[0].content = "请用英文回答这个问题。".into();
        run_with_prompt_context(
            client.clone(),
            initial,
            None,
            false,
            false,
            false,
            None,
            None,
            Locale::ZhCn,
            false,
            String::new(),
        )
        .await;
        let requests = client.take_requests();
        assert_eq!(requests.len(), 2);
        let continuation = requests[1].messages.last().unwrap();
        assert!(
            continuation
                .content
                .contains("Preserve the original user's requested response language"),
            "明确要求英文时续写提示应保持英文语义: {}",
            continuation.content
        );
    }
    // host 回合(机器渲染的 prompt)的语言就是 locale:prompt 内嵌的 agent
    // 摘要是数据,不能决定回答语言 —— 英文界面下中文摘要把汇报带成中文。
    {
        let client = Arc::new(ScriptedLlmClient::new(vec![
            vec![
                text_event("m1", "The report starts"),
                finish_event("m1", FinishReason::Length),
            ],
            vec![
                text_event("m2", " and continues."),
                finish_event("m2", FinishReason::Stop),
            ],
        ]));
        let mut initial = one_user_message();
        initial[0].content =
            "[host] The user has enabled Coding mode.\n[{\"excerpt\":\"中文摘要\"}]".into();
        run_with_prompt_context(
            client.clone(),
            initial,
            None,
            false,
            true,
            false,
            None,
            None,
            Locale::En,
            false,
            String::new(),
        )
        .await;
        let requests = client.take_requests();
        assert_eq!(requests.len(), 2);
        let continuation = requests[1].messages.last().unwrap();
        assert!(
            !continuation
                .content
                .chars()
                .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "host 回合内嵌的中文摘要不得把续写提示带成中文: {}",
            continuation.content
        );
    }
}

#[tokio::test]
async fn reply_language_policy_length_retry_ignores_coordination_prefixes() {
    let client = Arc::new(ScriptedLlmClient::new(vec![
        vec![
            text_event("m1", "The explanation starts"),
            finish_event("m1", FinishReason::Length),
        ],
        vec![
            text_event("m2", " and continues."),
            finish_event("m2", FinishReason::Stop),
        ],
    ]));
    let mut initial = one_user_message();
    initial[0].content = format!(
        "[coordination: handback=scope_ambiguous; do not attach this request to the old WorkItem or revive it; clarify scope or propose a new plan]\n{}\n{{\"works\":[]}}\n\nPlease explain in English.",
        crate::coordination::context::COORDINATION_CONTEXT_HEADER
    );
    run_with_prompt_context(
        client.clone(),
        initial,
        None,
        false,
        false,
        false,
        None,
        None,
        Locale::ZhCn,
        false,
        String::new(),
    )
    .await;
    let requests = client.take_requests();
    assert_eq!(requests.len(), 2);
    let continuation = requests[1].messages.last().unwrap();
    assert!(
        continuation
            .content
            .contains("Preserve the original user's requested response language"),
        "协调机器前缀不得把英文回合的续写提示带成中文: {}",
        continuation.content
    );
}

#[tokio::test]
async fn reply_language_policy_length_retry_ignores_code_blocks_in_multi_paragraph_text() {
    // 英文界面 + 中文问句 + 空行 + 英文 fenced code:
    // 续写提示必须保持中文语义(旧实现取最后一个空行后的尾段 → 英文代码块)。
    {
        let client = Arc::new(ScriptedLlmClient::new(vec![
            vec![
                text_event("m1", "解释开始"),
                finish_event("m1", FinishReason::Length),
            ],
            vec![
                text_event("m2", ",继续。"),
                finish_event("m2", FinishReason::Stop),
            ],
        ]));
        let mut initial = one_user_message();
        initial[0].content =
            "这段代码为什么报错？\n\n```js\nconst x = undefined;\nthrow new TypeError();\n```"
                .into();
        run_with_prompt_context(
            client.clone(),
            initial,
            None,
            false,
            false,
            false,
            None,
            None,
            Locale::En,
            false,
            String::new(),
        )
        .await;
        let requests = client.take_requests();
        assert_eq!(requests.len(), 2);
        let continuation = requests[1].messages.last().unwrap();
        assert_eq!(continuation.role, Role::User);
        assert!(
            continuation.content.contains("保持原用户要求的回复语言"),
            "中文问句 + 英文代码块:续写提示必须保持中文语义: {}",
            continuation.content
        );
    }

    // 中文界面 + 英文问句 + 英文代码块:续写提示保持英文语义。
    {
        let client = Arc::new(ScriptedLlmClient::new(vec![
            vec![
                text_event("m1", "The answer starts"),
                finish_event("m1", FinishReason::Length),
            ],
            vec![
                text_event("m2", " and continues."),
                finish_event("m2", FinishReason::Stop),
            ],
        ]));
        let mut initial = one_user_message();
        initial[0].content =
            "Why does this fail?\n\n```js\nconst x = undefined;\nthrow new TypeError();\n```"
                .into();
        run_with_prompt_context(
            client.clone(),
            initial,
            None,
            false,
            false,
            false,
            None,
            None,
            Locale::ZhCn,
            false,
            String::new(),
        )
        .await;
        let requests = client.take_requests();
        assert_eq!(requests.len(), 2);
        let continuation = requests[1].messages.last().unwrap();
        assert_eq!(continuation.role, Role::User);
        assert!(
            !continuation
                .content
                .chars()
                .any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "英文问句 + 英文代码块:续写提示不得注入中文: {}",
            continuation.content
        );
    }
}

/// 完整 coding / 轻量两条入口都要带语言约束;中文用户规范与旧回复可
/// 保持原文,而用户显式指定语言的消息不能被 locale 覆写。
#[tokio::test]
async fn reply_language_policy_covers_coding_and_slim_turns() {
    let dir = tempfile::tempdir().unwrap();
    let methodology = "编程规范:小步快跑,先验收再报告。";
    std::fs::write(dir.path().join("methodology.md"), methodology).unwrap();
    for locale in [Locale::En, Locale::ZhCn] {
        for light_prompt in [false, true] {
            let client = Arc::new(ScriptedLlmClient::new(vec![vec![
                text_event("m1", "answer"),
                finish_event("m1", FinishReason::Stop),
            ]]));
            let mut initial = one_user_message();
            initial[0].role = Role::Assistant;
            initial[0].content = "之前的回复是中文。".into();
            let mut user = one_user_message().remove(0);
            user.id = "latest_user".into();
            user.content = "Please answer in Japanese: what does this mean?".into();
            initial.push(user);
            run_with_prompt_context(
                client.clone(),
                initial,
                None,
                false,
                false,
                false,
                None,
                None,
                locale,
                light_prompt,
                dir.path().to_string_lossy().into_owned(),
            )
            .await;
            let requests = client.take_requests();
            assert_eq!(requests.len(), 1);
            let request = &requests[0];
            let system = &request.messages[0].content;
            if locale == Locale::En {
                assert!(
                    system.contains("latest real user language (default English)"),
                    "{system}"
                );
                assert!(
                    system.contains("explicit language requests win"),
                    "{system}"
                );
                assert!(
                    system.contains("Ignore tools/docs/code/prior reply language"),
                    "{system}"
                );
                if !light_prompt {
                    assert!(system.contains("English sections first"), "{system}");
                }
            } else {
                assert!(
                    system.contains("语言随最新真实用户消息(默认中文),明确要求优先"),
                    "{system}"
                );
                assert!(system.contains("不随工具、文档、代码、旧回复"), "{system}");
            }
            assert_eq!(
                request
                    .messages
                    .iter()
                    .rfind(|m| m.role == Role::User)
                    .unwrap()
                    .content,
                "Please answer in Japanese: what does this mean?"
            );
            assert_eq!(system.contains(methodology), !light_prompt);
            assert_eq!(request.tools.is_empty(), light_prompt);
        }
    }
}

// ─── T1: denial_reason_reaches_next_provider_request ─────────────────────────

/// Response 1: denied tool call + finish.
/// Response 2: successful tool call + finish.
/// Response 3: text "done" + stop.
///
/// Assert: request 2's role=Tool message contains `[HOST_TOOL_DENIAL]`,
/// `[policy:allowlist-miss]`, "This call was not executed" but NOT
/// "denial round" / "一次纠错" / "corrective tool round".
/// Assert: request 2's first system message contains "corrective tool round" (en).
/// Assert: ChatFinished finish_reason == "stop".
#[tokio::test]
async fn denial_reason_reaches_next_provider_request() {
    let responses = vec![
        // Response 1: one denied tool call + finish
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        // Response 2: successful tool call + finish
        vec![
            tool_event(
                "m2",
                "tc2",
                "test_tool",
                serde_json::json!({"should_deny": false}),
            ),
            finish_event("m2", FinishReason::ToolCalls),
        ],
        // Response 3: final text + stop
        vec![
            text_event("m3", "done"),
            finish_event("m3", FinishReason::Stop),
        ],
    ];

    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "try something".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (sink, _conversations, requests) = run_once(responses, initial).await;

    // We expect 3 provider requests (denied → corrective → final text)
    assert!(
        requests.len() >= 2,
        "expected at least 2 requests, got {}",
        requests.len()
    );

    // Find the second request (the corrective one)
    let req2 = &requests[1];

    // Its messages must have a role=Tool with [HOST_TOOL_DENIAL]
    let tool_messages: Vec<&Message> = req2
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    assert!(
        !tool_messages.is_empty(),
        "request 2 must have at least one role=Tool message"
    );

    let has_denial_block = tool_messages.iter().any(|m| {
        m.content.contains("[HOST_TOOL_DENIAL]")
            && m.content.contains("[policy:allowlist-miss]")
            && m.content.contains("This call was not executed")
            && !m.content.contains("denial round")
            && !m.content.contains("一次纠错")
            && !m.content.contains("corrective tool round")
    });
    assert!(
        has_denial_block,
        "role=Tool content must contain [HOST_TOOL_DENIAL] block with stage/reason but NOT correction text.\nGot: {:?}",
        tool_messages.iter().map(|m| &m.content).collect::<Vec<_>>()
    );

    // First system message must have the correction instruction
    let first_system = req2.messages.first();
    assert!(
        first_system
            .map(|m| m.role == Role::System)
            .unwrap_or(false),
        "first message of request 2 must be system"
    );
    let has_correction = first_system
        .map(|m| m.content.contains("corrective tool round"))
        .unwrap_or(false);
    assert!(
        has_correction,
        "first system message of request 2 must contain 'corrective tool round'.\nGot: {:?}",
        first_system.map(|m| &m.content)
    );

    // ChatFinished must be "stop"
    let events = sink.snapshot();
    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .expect("ChatFinished event must be emitted");
    assert_eq!(
        chat_finished, "stop",
        "ChatFinished must be 'stop', got '{}'",
        chat_finished
    );
}

// ─── T2: denial_in_same_response_counts_as_one_round ─────────────────────────

/// Response 1: two denied tool calls + finish.
/// Response 2: successful tool call + finish.
/// Response 3: text + stop.
///
/// Same first-round correction in request 2; ChatFinished stop.
#[tokio::test]
async fn denial_in_same_response_counts_as_one_round() {
    let responses = vec![
        // Response 1: two denied tool calls + finish
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            tool_event(
                "m1",
                "tc2",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        // Response 2: successful tool call + finish
        vec![
            tool_event(
                "m2",
                "tc3",
                "test_tool",
                serde_json::json!({"should_deny": false}),
            ),
            finish_event("m2", FinishReason::ToolCalls),
        ],
        // Response 3: final text + stop
        vec![
            text_event("m3", "done"),
            finish_event("m3", FinishReason::Stop),
        ],
    ];

    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "try two denials".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (sink, _conversations, requests) = run_once(responses, initial).await;

    // Request 2 must have correction instruction (first denial round = 1)
    assert!(
        requests.len() >= 2,
        "expected at least 2 requests, got {}",
        requests.len()
    );
    let req2 = &requests[1];
    let first_system = req2.messages.first();
    let has_correction = first_system
        .map(|m| m.role == Role::System && m.content.contains("corrective tool round"))
        .unwrap_or(false);
    assert!(
        has_correction,
        "request 2 must have corrective instruction after first denial round.\nGot: {:?}",
        first_system.map(|m| &m.content)
    );

    // ChatFinished must be "stop"
    let events = sink.snapshot();
    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .expect("ChatFinished event must be emitted");
    assert_eq!(chat_finished, "stop");
}

// ─── T3: non_denial_outcome_does_not_reset_denial_count ─────────────────────

/// Response 1: denied tool call + finish.
/// Response 2: successful tool call + finish.
/// Response 3: denied tool call + finish.
/// Response 4: text + stop.
///
/// Assert: no request contains "tool phase has ended" / "工具阶段已结束".
/// Assert: after second denial, requests DO NOT contain "corrective tool round".
/// Assert: at least 4 requests were issued.
/// ChatFinished stop.
#[tokio::test]
async fn non_denial_outcome_does_not_reset_denial_count() {
    let responses = vec![
        // Response 1: denied
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        // Response 2: successful
        vec![
            tool_event(
                "m2",
                "tc2",
                "test_tool",
                serde_json::json!({"should_deny": false}),
            ),
            finish_event("m2", FinishReason::ToolCalls),
        ],
        // Response 3: denied again
        vec![
            tool_event(
                "m3",
                "tc3",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m3", FinishReason::ToolCalls),
        ],
        // Response 4: final text + stop
        vec![
            text_event("m4", "done"),
            finish_event("m4", FinishReason::Stop),
        ],
    ];

    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "deny, succeed, deny".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (sink, _conversations, requests) = run_once(responses, initial).await;

    // After the second denial, the chat loop enters final synthesis
    // mode — request 4 (the final one) MAY contain "tool phase has
    // ended" / "工具阶段已结束" because that's how Task 4 marks
    // the no-tools final request. Requests 1-3 (before the second
    // denial forced final) must NOT contain the finalization phrase.
    for (i, req) in requests.iter().enumerate() {
        if i < 3 {
            for msg in &req.messages {
                assert!(
                    !msg.content.contains("tool phase has ended"),
                    "request {} must NOT contain 'tool phase has ended' before final mode",
                    i
                );
                assert!(
                    !msg.content.contains("工具阶段已结束"),
                    "request {} must NOT contain '工具阶段已结束' before final mode",
                    i
                );
            }
        }
    }

    // After the second denial (request 3), requests should NOT have "corrective tool round"
    // Only the first correction (after request 1's denial) should have it.
    for (i, req) in requests.iter().enumerate() {
        let has_corrective = req
            .messages
            .first()
            .map(|m| m.role == Role::System && m.content.contains("corrective tool round"))
            .unwrap_or(false);
        // corrective only allowed on request 2 (first correction after first denial)
        if i > 1 {
            assert!(
                !has_corrective,
                "request {} must NOT have corrective instruction (only first denial gets one correction)",
                i
            );
        }
    }

    // At least 4 requests issued
    assert!(
        requests.len() >= 4,
        "expected at least 4 requests, got {}",
        requests.len()
    );

    // ChatFinished stop
    let events = sink.snapshot();
    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .expect("ChatFinished event must be emitted");
    assert_eq!(chat_finished, "stop");
}

// ─── T4: new_chat_loop_starts_with_zero_denial_count ───────────────────────

/// A fresh run_chat_loop after a previous run with denials must NOT
/// inject a correction instruction on its first request.
#[tokio::test]
async fn new_chat_loop_starts_with_zero_denial_count() {
    // First run: denied tool call + finish, then text + stop
    let responses_run1 = vec![
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        vec![
            text_event("m2", "done"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];

    let initial_run1 = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "first session".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (_sink1, _conv1, _requests1) = run_once(responses_run1, initial_run1).await;

    // Now run a SECOND chat loop with a different user message
    // (simulating a fresh turn after the first turn's denials)
    let responses_run2 = vec![vec![
        text_event("m3", "hello"),
        finish_event("m3", FinishReason::Stop),
    ]];

    let initial_run2 = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user2".into(),
        role: Role::User,
        content: "second session, fresh start".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (_sink2, _conv2, requests2) = run_once(responses_run2, initial_run2).await;

    // The first request of run 2 must NOT contain "corrective tool round"
    // (fresh loop starts with zero denial count)
    assert!(
        !requests2.is_empty(),
        "run 2 must have at least one request"
    );
    let first_req = &requests2[0];
    let first_system = first_req.messages.first();
    let has_corrective = first_system
        .map(|m| m.role == Role::System && m.content.contains("corrective tool round"))
        .unwrap_or(false);
    assert!(
        !has_corrective,
        "fresh chat loop must NOT inject correction instruction on first request.\nGot: {:?}",
        first_system.map(|m| &m.content)
    );
}

// ─── T5: reserves_twelfth_request_for_final_synthesis ──────────────────────────

/// 11 one-tool responses followed by one text response.
/// Assert: request 12 has tools=[], contains "tool phase has ended" /
/// "工具阶段已结束", ChatFinished("stop"), no tool_limit.
#[tokio::test]
async fn reserves_twelfth_request_for_final_synthesis() {
    // 11 one-tool responses + 1 final text response = 12 responses
    let responses: Vec<Vec<StreamEvent>> = (0..11)
        .map(|i| {
            vec![
                tool_event(
                    &format!("m{}", i),
                    &format!("tc{}", i),
                    "test_tool",
                    serde_json::json!({"should_deny": false}),
                ),
                finish_event(&format!("m{}", i), FinishReason::ToolCalls),
            ]
        })
        .chain(std::iter::once_with(|| {
            vec![
                text_event("m_final", "here is the answer"),
                finish_event("m_final", FinishReason::Stop),
            ]
        }))
        .collect();

    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "do 11 things".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (sink, _conversations, requests) = run_once(responses, initial).await;

    // Should be exactly 12 requests
    assert_eq!(
        requests.len(),
        12,
        "expected 12 requests, got {}",
        requests.len()
    );

    // Requests 0-10 (first 11) should have tools
    for (i, req) in requests.iter().enumerate().take(11) {
        assert!(!req.tools.is_empty(), "request {} should have tools", i);
    }

    // Request 11 (12th) should have no tools and contain finalization phrase
    let last_req = &requests[11];
    assert!(
        last_req.tools.is_empty(),
        "request 12 (index 11) should have tools=[]"
    );
    let first_msg = last_req.messages.first();
    let has_finalization = first_msg
        .map(|m| m.role == Role::System && m.content.contains("tool phase has ended"))
        .unwrap_or(false);
    assert!(
        has_finalization,
        "request 12 first message should contain 'tool phase has ended'"
    );

    // ChatFinished should be "stop", not "tool_limit"
    let events = sink.snapshot();
    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .expect("ChatFinished event must be emitted");
    assert_eq!(
        chat_finished, "stop",
        "expected ChatFinished('stop'), got '{}'",
        chat_finished
    );

    // No tool_limit should be emitted
    let has_tool_limit = events.iter().any(|e| match e {
        LlmEvent::ChatFinished { finish_reason, .. } => finish_reason == "tool_limit",
        _ => false,
    });
    assert!(!has_tool_limit, "should not emit tool_limit");
}

// ─── T6: multi_tool_batch_caps_at_12_calls ───────────────────────────────

/// One response with 13 tool calls + final text.
/// Assert: exactly 12 executions, 12 ToolCallStarted events, no 13th event.
#[tokio::test]
async fn multi_tool_batch_caps_at_12_calls() {
    // First response: 13 tool calls + finish (triggers cap, forces final)
    let response1: Vec<StreamEvent> = (0..13)
        .map(|i| {
            tool_event(
                "m1",
                &format!("tc{}", i),
                "test_tool",
                serde_json::json!({"should_deny": false}),
            )
        })
        .chain(std::iter::once_with(|| {
            finish_event("m1", FinishReason::ToolCalls)
        }))
        .collect();
    // Second response: text + stop (final answer, no tools needed)
    let response2: Vec<StreamEvent> = vec![
        text_event("m2", "final answer"),
        finish_event("m2", FinishReason::Stop),
    ];

    let responses = vec![response1, response2];

    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "call 13 tools".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (sink, _conversations, requests) = run_once(responses, initial).await;

    // Should be 2 requests (cap forces final on first response)
    assert_eq!(
        requests.len(),
        2,
        "expected 2 requests, got {}",
        requests.len()
    );

    // Second request should have no tools and contain finalization phrase
    let req2 = &requests[1];
    assert!(req2.tools.is_empty(), "request 2 should have tools=[]");
    let has_finalization = req2
        .messages
        .first()
        .map(|m| m.role == Role::System && (m.content.contains("tool phase has ended")))
        .unwrap_or(false);
    assert!(
        has_finalization,
        "request 2 first message should contain 'tool phase has ended'"
    );

    // Count ToolCallStarted events — should be exactly 12
    let events = sink.snapshot();
    let tool_started_count = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallStarted { .. }))
        .count();
    assert_eq!(
        tool_started_count, 12,
        "expected 12 ToolCallStarted events, got {}",
        tool_started_count
    );

    // Count ToolCallCompleted events — should be exactly 12
    let tool_completed_count = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallCompleted { .. }))
        .count();
    assert_eq!(
        tool_completed_count, 12,
        "expected 12 ToolCallCompleted events, got {}",
        tool_completed_count
    );

    // No 13th ToolCallStarted should exist
    let has_13th = events.iter().any(|e| match e {
        LlmEvent::ToolCallStarted { tool_call_id, .. } => tool_call_id.starts_with("tc13"),
        _ => false,
    });
    assert!(!has_13th, "should not emit ToolCallStarted for call 13");

    // ChatFinished should be "stop"
    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .expect("ChatFinished event must be emitted");
    assert_eq!(chat_finished, "stop");
}

// ─── T6b: cross_iteration_budget_prevents_orphan_started_cards ────────────

/// 复审回归锁(2026-08-16):cap 必须按【整轮剩余预算】计算,而不是每迭代
/// 独立 12。旧实现 `stream_local_accepted` 每迭代归零,第二轮可以再 stream
/// 满 12 个 ToolCall —— 全部 emit_through(ToolCallStarted),随后
/// accept_tool_calls 按剩余预算(第一轮 5 个已占,剩 7)截断,被截掉的调用
/// 永远等不到 ToolCallCompleted → 前端永久「执行中」卡片。
///
/// 场景:第一轮 5 个调用(预算 12→7),第二轮 10 个 → 只能再收 7 个,
/// 剩 3 个在 emit Started 前静默丢弃。总计 Started == Completed == 12,
/// 且每个 started 的 tool_call_id 都有对应 completed(无孤儿)。
#[tokio::test]
async fn cross_iteration_tool_budget_prevents_orphan_started_cards() {
    let response1: Vec<StreamEvent> = (0..5)
        .map(|i| {
            tool_event(
                "m1",
                &format!("tc1_{}", i),
                "test_tool",
                serde_json::json!({"should_deny": false}),
            )
        })
        .chain(std::iter::once_with(|| {
            finish_event("m1", FinishReason::ToolCalls)
        }))
        .collect();
    // 第二轮 10 个 —— 剩余预算只有 7,3 个必须在 emit Started 前丢弃
    let response2: Vec<StreamEvent> = (0..10)
        .map(|i| {
            tool_event(
                "m2",
                &format!("tc2_{}", i),
                "test_tool",
                serde_json::json!({"should_deny": false}),
            )
        })
        .chain(std::iter::once_with(|| {
            finish_event("m2", FinishReason::ToolCalls)
        }))
        .collect();
    let response3: Vec<StreamEvent> = vec![
        text_event("m3", "final answer"),
        finish_event("m3", FinishReason::Stop),
    ];

    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "multi-round tools".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (sink, _conversations, requests) =
        run_once(vec![response1, response2, response3], initial).await;

    assert_eq!(
        requests.len(),
        3,
        "expected 3 requests (tools, tools, final), got {}",
        requests.len()
    );
    let req3 = &requests[2];
    assert!(
        req3.tools.is_empty(),
        "request 3 should have tools=[] (cap forces final)"
    );

    let events = sink.snapshot();
    let started: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ToolCallStarted { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    let completed: std::collections::HashSet<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ToolCallCompleted { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();

    assert_eq!(
        started.len(),
        12,
        "整轮预算 12:第一轮 5 + 第二轮 7,不得出现第 13 个 Started: {started:?}"
    );
    assert_eq!(
        completed.len(),
        12,
        "每个 Started 都必须有 Completed,不得有孤儿卡片"
    );
    for id in &started {
        assert!(
            completed.contains(id),
            "started 但从未 completed 的孤儿调用: {id}"
        );
    }

    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .expect("ChatFinished event must be emitted");
    assert_eq!(chat_finished, "stop");
}

// ─── T7: second_denial_forces_final_synthesis ─────────────────────────────

/// Denied → denied → final text.
/// Assert: request 3 has tools=[], contains finalization phrase,
/// no third tool execution, ChatFinished("stop").
#[tokio::test]
async fn second_denial_forces_final_synthesis() {
    let responses = vec![
        // Response 1: denied
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        // Response 2: denied again (forces final mode)
        vec![
            tool_event(
                "m2",
                "tc2",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m2", FinishReason::ToolCalls),
        ],
        // Response 3: final text
        vec![
            text_event("m3", "final answer"),
            finish_event("m3", FinishReason::Stop),
        ],
    ];

    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "try two denials".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (sink, _conversations, requests) = run_once(responses, initial).await;

    // Should be 3 requests
    assert_eq!(
        requests.len(),
        3,
        "expected 3 requests, got {}",
        requests.len()
    );

    // Third request should have no tools
    let req3 = &requests[2];
    assert!(req3.tools.is_empty(), "request 3 should have tools=[]");

    // Third request should contain finalization phrase
    let has_finalization = req3
        .messages
        .first()
        .map(|m| m.role == Role::System && m.content.contains("tool phase has ended"))
        .unwrap_or(false);
    assert!(
        has_finalization,
        "request 3 should contain 'tool phase has ended'"
    );

    // ChatFinished should be "stop"
    let events = sink.snapshot();
    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .expect("ChatFinished event must be emitted");
    assert_eq!(chat_finished, "stop");

    // Total ToolCallStarted should be 2 (only the two denials)
    let tool_started_count = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallStarted { .. }))
        .count();
    assert_eq!(
        tool_started_count, 2,
        "expected 2 ToolCallStarted events (denials only), got {}",
        tool_started_count
    );
}

// ─── T8: final_empty_response_triggers_one_retry_then_tool_limit ──────────

/// Denied → denied (forces FinalSynthesis(SecondDenial)) → empty + Stop
/// in final mode → one bounded retry → empty + Stop → exceptional tool_limit.
///
/// Asserts: 4 requests, last request has tools=[], ChatFinished("tool_limit").
#[tokio::test]
async fn final_empty_response_triggers_one_retry_then_tool_limit() {
    let responses = vec![
        // Response 1: denied (denial_round = 1)
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        // Response 2: denied again (denial_round = 2 → force_final SecondDenial)
        vec![
            tool_event(
                "m2",
                "tc2",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m2", FinishReason::ToolCalls),
        ],
        // Response 3: empty + Stop in final mode (triggers bounded empty retry)
        vec![finish_event("m3", FinishReason::Stop)],
        // Response 4: empty + Stop retry (also empty → exceptional tool_limit)
        vec![finish_event("m4", FinishReason::Stop)],
    ];

    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "empty final".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (sink, _conversations, requests) = run_once(responses, initial).await;

    // Should have 4 requests: denied → denied → empty-final → retry
    assert_eq!(
        requests.len(),
        4,
        "expected 4 requests (denied → denied → empty-final → retry), got {}",
        requests.len()
    );

    // Last two requests should be in final mode (no tools)
    assert!(
        requests[2].tools.is_empty(),
        "request 3 (first final-mode request) should have tools=[]"
    );
    let last_req = requests.last().unwrap();
    assert!(
        last_req.tools.is_empty(),
        "last request (retry) should have tools=[]"
    );

    // ChatFinished should be "tool_limit"
    let events = sink.snapshot();
    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .expect("ChatFinished event must be emitted");
    assert_eq!(
        chat_finished, "tool_limit",
        "expected ChatFinished('tool_limit'), got '{}'",
        chat_finished
    );
}

// ─── T9: final_text_responses_end_with_stop ───────────────────────────────

/// Simple text answer (no tools).
/// Assert: ChatFinished("stop"), not "tool_limit".
#[tokio::test]
async fn final_text_responses_end_with_stop() {
    let responses = vec![vec![
        text_event("m1", "here is a direct answer"),
        finish_event("m1", FinishReason::Stop),
    ]];

    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "a simple question".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (sink, _conversations, requests) = run_once(responses, initial).await;

    // Should be exactly 1 request
    assert_eq!(
        requests.len(),
        1,
        "expected 1 request, got {}",
        requests.len()
    );

    // First request should NOT have tools (simple direct answer)
    // Since TurnControl with max=12, first request IS the final request
    // (no tool phase needed for a direct answer)
    // Actually, begin_request() returns ToolPhase for request 1 since request_count=1 < 12.
    // But since the LLM responds with text (no tool calls), we exit with stop.
    // So request 1 should have tools.

    let events = sink.snapshot();
    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .expect("ChatFinished event must be emitted");
    assert_eq!(
        chat_finished, "stop",
        "expected ChatFinished('stop'), got '{}'",
        chat_finished
    );

    let has_tool_limit = events.iter().any(|e| match e {
        LlmEvent::ChatFinished { finish_reason, .. } => finish_reason == "tool_limit",
        _ => false,
    });
    assert!(
        !has_tool_limit,
        "should not emit tool_limit for direct answer"
    );
}

// ─── T10: 11_successful_tool_calls_then_final_empty_retries ──────────────────

/// Round-117 review (I4): regression test for the C1+C2 fix path
/// that NONE of the existing tests exercise. The scenario:
/// - 11 tool-bearing base requests each return 1 successful tool call
/// - 12th request enters FinalSynthesis(BudgetReserved) with `tools=[]`
/// - 12th request returns empty text → `take_final_empty_retry()` returns
///   true → `continue` runs
/// - The for-loop bound `MAX_BASE_REQUESTS + 1` (13) MUST allow this
///   retry to actually execute (pre-fix the for-loop bound was 12, the
///   `continue` exited the loop, and the bottom-of-loop emit fired
///   with the legacy `reached MAX_TOOL_STEPS=12` message)
/// - 13th request (the retry) also returns empty → `take_final_empty_retry()`
///   returns false → `tool_limit` finish_reason
///
/// Assert: 13 requests total, request 11 (12th) and request 12 (retry)
/// have tools=[], ChatFinished("tool_limit") with the NEW message
/// `"最终综合未返回内容:provider 空响应且重试已用尽。"`。
#[tokio::test]
async fn eleven_successful_tool_calls_then_final_empty_retries_with_tool_limit() {
    // 11 one-tool responses + 1 empty final-mode + 1 empty retry = 13 responses
    let responses: Vec<Vec<StreamEvent>> = (0..11)
        .map(|i| {
            vec![
                tool_event(
                    &format!("m{}", i),
                    &format!("tc{}", i),
                    "test_tool",
                    serde_json::json!({"should_deny": false}),
                ),
                finish_event(&format!("m{}", i), FinishReason::ToolCalls),
            ]
        })
        .chain(std::iter::once_with(|| {
            // 12th base request: FinalSynthesis(BudgetReserved), empty text
            vec![finish_event("m_empty_1", FinishReason::Stop)]
        }))
        .chain(std::iter::once_with(|| {
            // 13th request (the bounded retry): also FinalSynthesis, empty text
            vec![finish_event("m_empty_2", FinishReason::Stop)]
        }))
        .collect();

    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "do 11 things then synthesize".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (sink, _conversations, requests) = run_once(responses, initial).await;

    // Must be 13 requests: 11 tool + 1 first-final-empty + 1 retry
    assert_eq!(
        requests.len(),
        13,
        "expected 13 requests (11 tool + 2 final-empty), got {}",
        requests.len()
    );

    // First 11 requests have tools
    for (i, req) in requests.iter().enumerate().take(11) {
        assert!(
            !req.tools.is_empty(),
            "request {} (index {}) should have tools (tool-bearing base request)",
            i,
            i
        );
    }

    // Requests 11 and 12 (12th base + retry) have NO tools (final mode)
    assert!(
        requests[11].tools.is_empty(),
        "request 12 (index 11) should have tools=[] (first final-mode request)"
    );
    assert!(
        requests[12].tools.is_empty(),
        "request 13 (index 12) should have tools=[] (retry)"
    );

    // Both final-mode requests should have the finalization instruction
    // injected into the system message.
    for i in [11usize, 12] {
        let first_msg = requests[i].messages.first().expect("first msg");
        assert!(
            first_msg.role == Role::System && first_msg.content.contains("tool phase has ended"),
            "request {} first message should contain 'tool phase has ended'",
            i + 1
        );
    }

    // ChatFinished must be "tool_limit" with the NEW message string
    // (not the legacy "reached MAX_TOOL_STEPS=12 — model exhausted its
    // tool-call budget"). This is the regression guard for the
    // round-117 review C1 fix.
    let events = sink.snapshot();
    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished {
                finish_reason,
                error,
                ..
            } => Some((finish_reason.clone(), error.clone())),
            _ => None,
        })
        .expect("ChatFinished event must be emitted");
    assert_eq!(
        chat_finished.0, "tool_limit",
        "expected ChatFinished('tool_limit'), got '{}'",
        chat_finished.0
    );
    let error_msg = chat_finished
        .1
        .as_deref()
        .expect("tool_limit must carry an error message");
    assert!(
        error_msg.contains("最终综合未返回内容"),
        "tool_limit must use the NEW message (post-round-117, 2026-08-20 zh), got: '{}'",
        error_msg
    );
    assert!(
        !error_msg.contains("MAX_TOOL_STEPS"),
        "tool_limit must NOT regress to the legacy 'MAX_TOOL_STEPS' copy"
    );

    // Round-117 review (I1): AssistantFinished should fire ONLY for
    // ACCEPTED responses. The 11 tool-bearing iterations each have
    // tool calls and are accepted — they emit AssistantFinished with
    // finish_reason="tool_calls". The 2 empty final-mode attempts
    // are rejected (one triggers retry, one triggers tool_limit) —
    // they must NOT emit AssistantFinished.
    // Pre-fix (streaming loop eagerly emitted): 13 AssistantFinished events.
    // Post-fix (deferred to post-validation): exactly 11.
    let assistant_finished_events: Vec<&String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::AssistantFinished { finish_reason, .. } => Some(finish_reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        assistant_finished_events.len(),
        11,
        "expected exactly 11 AssistantFinished events (one per accepted tool-bearing iteration). \
         Empty final-mode attempts must NOT emit AssistantFinished. Got {} events: {:?}",
        assistant_finished_events.len(),
        assistant_finished_events
    );
    // All 11 should be "tool_calls" — none should be "stop" (no
    // accepted text response in this tool_limit path).
    let stop_count = assistant_finished_events
        .iter()
        .filter(|fr| fr.as_str() == "stop")
        .count();
    assert_eq!(
        stop_count, 0,
        "no accepted text response in this tool_limit scenario — got {} 'stop' AssistantFinished",
        stop_count
    );
}

// ─── T11: max_context_messages trims history inside the loop ─────────────────

/// 2026-08-05 review C1 seam test: `trim_history` must take effect INSIDE
/// `run_chat_loop` (after each store reload), not just at the caller's
/// entry — the loop reloads full history from the store at :901 and after
/// every tool iteration, which would otherwise discard any entry-point
/// trim before the first provider request.
///
/// Setup: 20 pre-existing history messages (far beyond N=3) + the system
/// prompt the loop upserts at index 0. One scripted text+stop response.
///
/// Assert (on the single ChatRequest the mock client received):
///   * messages.len() <= N + 1 (system prompt is exempt from N);
///   * messages[0] is the System message;
///   * none of the trimmed old message ids (h0..h18) are present
///     (2026-08-24 块对齐:excess=17 → 丢弃量取整到 20 钳制到 19,
///     只有最新的 h19 幸存)。
#[tokio::test]
async fn max_context_messages_trims_history_for_provider_request() {
    let responses = vec![vec![
        text_event("m_resp", "done"),
        finish_event("m_resp", FinishReason::Stop),
    ]];

    let initial: Vec<Message> = (0..20)
        .map(|i| Message {
            turn_identity: None,
            images: vec![],
            id: format!("h{i}"),
            role: if i % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            },
            content: format!("history {i}"),
            tool_call_id: None,
            tool_calls: None,
            reasoning: None,
            created_at: i as i64,
        })
        .collect();

    let (_sink, _conversations, requests) = run_once_with_max(responses, initial, Some(3)).await;

    assert_eq!(requests.len(), 1, "text+stop turn issues exactly 1 request");
    let msgs = &requests[0].messages;
    assert!(
        msgs.len() <= 3 + 1,
        "provider request must carry at most N + 1 (system) messages, got {}",
        msgs.len()
    );
    assert!(
        msgs.first()
            .map(|m| m.role == Role::System)
            .unwrap_or(false),
        "first message must be the system prompt (system-exempt trim)"
    );
    for m in msgs {
        assert!(
            !m.id.starts_with('h') || m.id == "h19",
            "trimmed old history message must not reach the provider: {}",
            m.id
        );
    }
    // 2026-08-24 块对齐:20 条历史、max=3 → excess=17 → 丢弃量向上
    // 取到 TRIM_QUANTUM 的倍数 20(钳制到 19,至少保留 1 条)→ 只有
    // 最新的 h19 幸存(旧语义保最后 3 条 h17..h19)。
    assert!(
        msgs.iter().any(|m| m.id == "h19"),
        "newest history message h19 must be kept"
    );
}

// ─── T12/T13: 流式早退时孤儿 ToolCallStarted 必须补发 ToolCallCompleted ──────
//
// 复现的 bug:流式阶段 tool_call delta 一到就 emit ToolCallStarted,但工具
// 要等流结束后才执行。如果流在 tool_call delta 之后报错 / 卡死(idle_timeout)
// / 被 abort,早退路径直接 flush + ChatFinished,从未执行的 pending 工具调用
// 永远收不到 ToolCallCompleted —— 前端 tool card 永远停在「执行中…」。
// 修复:每条流式早退路径在 flush 之前为每个 pending 调用补发一条带 error 的
// ToolCallCompleted。下面两个测试分别锁流错误和 idle_timeout 两条路径。

/// 脚本化 client:流里先吐一个 tool_call delta,然后直接报错。
/// ScriptedLlmClient 只会吐 Ok 事件,表达不了这个场景。
struct ToolCallThenErrorClient;

#[async_trait]
impl LLMClient for ToolCallThenErrorClient {
    async fn stream_chat(
        &self,
        _request: ChatRequest,
        _abort: watch::Receiver<bool>,
    ) -> Result<std::pin::Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>
    {
        let events: Vec<Result<StreamEvent, LlmError>> = vec![
            Ok(tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": false}),
            )),
            Err(LlmError::Network("connection reset by peer".into())),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// 脚本化 client:吐一个 tool_call delta 之后永远 pending(模拟上游卡死,
/// 触发 STREAM_IDLE_TIMEOUT 早退)。
struct ToolCallThenStallClient;

#[async_trait]
impl LLMClient for ToolCallThenStallClient {
    async fn stream_chat(
        &self,
        _request: ChatRequest,
        _abort: watch::Receiver<bool>,
    ) -> Result<std::pin::Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>
    {
        let first: Vec<Result<StreamEvent, LlmError>> = vec![Ok(tool_event(
            "m1",
            "tc1",
            "test_tool",
            serde_json::json!({"should_deny": false}),
        ))];
        Ok(Box::pin(
            futures::stream::iter(first).chain(futures::stream::pending()),
        ))
    }
}

fn one_user_message() -> Vec<Message> {
    vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "do something".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }]
}

/// 断言事件序列满足:ToolCallStarted(tc1) → ToolCallCompleted(tc1, error)
/// → ChatFinished,且 ToolCallCompleted 带 error、stage 非空。
fn assert_orphan_tool_call_gets_error_completion(events: &[LlmEvent], expected_finish: &str) {
    let pos_started = events
        .iter()
        .position(|e| {
            matches!(
                e,
                LlmEvent::ToolCallStarted { tool_call_id, .. } if tool_call_id == "tc1"
            )
        })
        .expect("ToolCallStarted(tc1) must be emitted");
    let pos_completed = events
        .iter()
        .position(|e| {
            matches!(
                e,
                LlmEvent::ToolCallCompleted { tool_call_id, .. } if tool_call_id == "tc1"
            )
        })
        .expect(
            "ToolCallCompleted(tc1) must be emitted for the orphaned call — \
             otherwise the frontend card stays on 执行中… forever",
        );
    let pos_finished = events
        .iter()
        .position(|e| matches!(e, LlmEvent::ChatFinished { .. }))
        .expect("ChatFinished must be emitted");

    assert!(
        pos_started < pos_completed && pos_completed < pos_finished,
        "ordering must be ToolCallStarted < ToolCallCompleted < ChatFinished, \
         got started={pos_started} completed={pos_completed} finished={pos_finished}"
    );

    match &events[pos_completed] {
        LlmEvent::ToolCallCompleted {
            result,
            error,
            stage,
            ..
        } => {
            assert!(result.is_none(), "orphan completion must carry no result");
            let err = error.as_ref().expect(
                "orphan completion must carry an error (frontend needs it to flip the card)",
            );
            assert!(!err.message.is_empty(), "error message must be non-empty");
            assert!(!stage.is_empty(), "stage must be non-empty");
        }
        other => panic!("expected ToolCallCompleted, got {other:?}"),
    }

    match &events[pos_finished] {
        LlmEvent::ChatFinished { finish_reason, .. } => {
            assert_eq!(
                finish_reason, expected_finish,
                "ChatFinished reason must be '{expected_finish}'"
            );
        }
        other => panic!("expected ChatFinished, got {other:?}"),
    }
}

#[tokio::test]
async fn stream_error_with_pending_tool_call_emits_error_completion() {
    let (sink, _conversations) =
        run_with_client(Arc::new(ToolCallThenErrorClient), one_user_message(), None).await;
    assert_orphan_tool_call_gets_error_completion(&sink.snapshot(), "error");
}

/// start_paused:暂停 tokio 时钟,STREAM_IDLE_TIMEOUT(30s)在测试里瞬时触发,
/// 不用真等 30 秒。
#[tokio::test(start_paused = true)]
async fn idle_timeout_with_pending_tool_call_emits_error_completion() {
    let (sink, _conversations) =
        run_with_client(Arc::new(ToolCallThenStallClient), one_user_message(), None).await;
    assert_orphan_tool_call_gets_error_completion(&sink.snapshot(), "idle_timeout");
}

// ─── 2026-08-16: mixed prose + mid-content DSML leak ───────────────────────

/// Observed in the terminal-driving scenario (audit session s_2d38e7e8): the
/// model streams prose ("现在按回车发送:") and then leaks its DSML tool-call
/// markup as text mid-content. The prose prefix streams live before the
/// markup starts, so the starts-with-`<` deferral does not catch it. The loop
/// must stop live emission once `<｜` appears, salvage the call into a real
/// tool execution, and the UI must never see the raw markup.
#[tokio::test]
async fn mixed_prose_then_dsml_salvages_call_without_leaking_markup() {
    let dsml = "<｜DSML｜tool_calls>\n<｜DSML｜invoke name=\"test_tool\">\n<｜DSML｜parameter name=\"should_deny\" string=\"false\">false</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜tool_calls>";
    let responses = vec![
        vec![
            text_event("m1", "现在按回车发送:"),
            text_event("m1", dsml),
            finish_event("m1", FinishReason::Stop),
        ],
        vec![
            text_event("m2", "已发送"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, _conversations, _reqs) = run_once(responses, vec![]).await;
    let events = sink.snapshot();

    // No text delta anywhere may contain raw DSML markup.
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert!(
        deltas.iter().all(|d| !d.contains("DSML")),
        "no text delta may contain raw DSML markup, got: {:?}",
        deltas
    );

    // The salvaged call must execute through the normal tool path.
    let started = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallStarted { name, .. } if name == "test_tool"))
        .count();
    assert_eq!(
        started, 1,
        "salvaged test_tool call must start exactly once"
    );

    // m1's visible text is exactly the prose prefix — markup stripped.
    let m1_text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta {
                message_id, delta, ..
            } if message_id == "m1" => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(m1_text, "现在按回车发送:");
}

/// Regression (code review 2026-08-17): prose and the `<｜DSML｜` marker can
/// arrive in ONE TextDelta ("现在发送:<｜DSML｜…"). The loop pushes the delta
/// into `assistant_content` BEFORE the marker check, so `deferred_prefix`
/// used to swallow the current delta's leading prose — which had never been
/// streamed — and the flush's `strip_prefix` then dropped it silently. The
/// prose must stream exactly once and the markup must never leak.
#[tokio::test]
async fn mixed_prose_and_dsml_in_one_delta_streams_prose_once_without_leaking_markup() {
    let dsml = "<｜DSML｜tool_calls>\n<｜DSML｜invoke name=\"test_tool\">\n<｜DSML｜parameter name=\"should_deny\" string=\"false\">false</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜tool_calls>";
    let combined = format!("现在按回车发送:{dsml}");
    let responses = vec![
        // Prose + marker in a SINGLE delta — the shape that used to drop
        // the prose.
        vec![
            text_event("m1", &combined),
            finish_event("m1", FinishReason::Stop),
        ],
        vec![
            text_event("m2", "已发送"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, _conversations, _reqs) = run_once(responses, vec![]).await;
    let events = sink.snapshot();

    // No text delta anywhere may contain raw DSML markup.
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert!(
        deltas.iter().all(|d| !d.contains("DSML")),
        "no text delta may contain raw DSML markup, got: {:?}",
        deltas
    );

    // The salvaged call must execute through the normal tool path.
    let started = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallStarted { name, .. } if name == "test_tool"))
        .count();
    assert_eq!(
        started, 1,
        "salvaged test_tool call must start exactly once"
    );

    // m1's visible text is exactly the prose prefix, streamed exactly once —
    // neither dropped (the old bug) nor duplicated by the flush.
    let m1_text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta {
                message_id, delta, ..
            } if message_id == "m1" => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(m1_text, "现在按回车发送:");
}

// ─── 2026-08-20: final 模式 DSML salvage round ───────────────────────────────

/// 实测事故回归(会话 c_3c9c857300e94594b600fbf90600d5b6 / audit
/// s_189b4cb4):终端驾驶 turn 进 final synthesis(tools: [])后,模型仍以
/// DSML 文本补发工具调用(当时是 terminal_write 的 enter),旧逻辑直接
/// 丢弃 + 告警,指令永远滞留对方输入框,chat 对 tab 的感知中断。
/// 现在 final 模式有一次性 salvage round:恢复的调用照常执行,loop 继续,
/// 下一轮仍是 final synthesis。
///
/// Denied → denied(进 final)→ final 响应泄露 DSML(salvage 执行)→
/// final 文本收尾。
#[tokio::test]
async fn final_mode_dsml_salvage_executes_recovered_calls_once() {
    let dsml = "<｜DSML｜tool_calls>\n<｜DSML｜invoke name=\"test_tool\">\n<｜DSML｜parameter name=\"should_deny\" string=\"false\">false</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜tool_calls>";
    let responses = vec![
        // Response 1: denied
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        // Response 2: denied again (第二次 denial → force final)
        vec![
            tool_event(
                "m2",
                "tc2",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m2", FinishReason::ToolCalls),
        ],
        // Response 3:final 模式(tools: [])下模型把工具调用泄露成 DSML 文本
        vec![
            text_event("m3", "补发回车提交指令:"),
            text_event("m3", dsml),
            finish_event("m3", FinishReason::Stop),
        ],
        // Response 4:salvage 执行后的 final synthesis 正常收尾
        vec![
            text_event("m4", "已补发,对方开始处理"),
            finish_event("m4", FinishReason::Stop),
        ],
    ];

    let (sink, _conversations, requests) = run_once(responses, vec![]).await;
    let events = sink.snapshot();

    // 4 次请求:denied → denied → final(DSML)→ final(收尾)
    assert_eq!(
        requests.len(),
        4,
        "expected 4 requests, got {}",
        requests.len()
    );
    // salvage 后的请求仍是 final 模式(tools: [])
    assert!(
        requests[2].tools.is_empty(),
        "request 3 should have tools=[]"
    );
    assert!(
        requests[3].tools.is_empty(),
        "request 4 (post-salvage) must still be final synthesis with tools=[]"
    );

    // test_tool 共执行 3 次:两次结构化(denied)+ 一次 salvage 恢复
    let started = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallStarted { name, .. } if name == "test_tool"))
        .count();
    // ToolCallCompleted 变体没有 name 字段;本测试里唯一被调用的工具
    // 就是 test_tool,所以按事件总数计即可。
    let completed = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallCompleted { .. }))
        .count();
    assert_eq!(
        started, 3,
        "salvaged call in final mode must execute through the normal tool path"
    );
    assert_eq!(
        completed, 3,
        "ToolCallStarted 与 ToolCallCompleted 必须成对(不得留下 started-without-completed 卡片)"
    );

    // 警告里要有「已恢复并尝试执行」而不是「已忽略」
    let warnings: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ChatFinished { warnings, .. } => warnings.clone(),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        warnings.iter().any(|w| w.contains("已恢复并尝试执行")),
        "salvage round must report recovered execution, got: {:?}",
        warnings
    );
    assert!(
        !warnings.iter().any(|w| w.contains("已忽略")),
        "first final-mode DSML leak must NOT be dropped, got: {:?}",
        warnings
    );

    // DSML 标记不得泄露到 UI 文本
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert!(
        deltas.iter().all(|d| !d.contains("DSML")),
        "no text delta may contain raw DSML markup, got: {:?}",
        deltas
    );

    // ChatFinished stop
    let finish = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(finish, "stop");
}

/// salvage round 是一次性的:final 模式第二次 DSML 泄露维持旧行为
/// (丢弃 + 「已忽略」告警),不得再次进入工具阶段。
#[tokio::test]
async fn final_mode_second_dsml_leak_is_dropped_with_warning() {
    let dsml = "<｜DSML｜tool_calls>\n<｜DSML｜invoke name=\"test_tool\">\n<｜DSML｜parameter name=\"should_deny\" string=\"false\">false</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜tool_calls>";
    let responses = vec![
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        vec![
            tool_event(
                "m2",
                "tc2",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m2", FinishReason::ToolCalls),
        ],
        // final #1:DSML 泄露 → salvage round 执行
        vec![
            text_event("m3", dsml),
            finish_event("m3", FinishReason::Stop),
        ],
        // final #2:又泄露 DSML → salvage 额度已用完,丢弃 + 告警;
        // 剥掉标记后文本非空 → 正常 stop
        vec![
            text_event("m4", "补发回车提交指令:"),
            text_event("m4", dsml),
            finish_event("m4", FinishReason::Stop),
        ],
    ];

    let (sink, _conversations, requests) = run_once(responses, vec![]).await;
    let events = sink.snapshot();

    // 4 次请求:第二次泄露不再触发新工具执行,loop 收尾
    assert_eq!(
        requests.len(),
        4,
        "expected 4 requests, got {}",
        requests.len()
    );

    // test_tool 恰好 3 次:两次结构化 + 一次 salvage;第二次泄露未执行
    let started = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallStarted { name, .. } if name == "test_tool"))
        .count();
    // ToolCallCompleted 变体没有 name 字段;本测试里唯一被调用的工具
    // 就是 test_tool,所以按事件总数计即可。
    let completed = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallCompleted { .. }))
        .count();
    assert_eq!(
        started, 3,
        "second final-mode DSML leak must be dropped, not executed"
    );
    assert_eq!(
        completed, 3,
        "salvage 执行的调用必须有配对 ToolCallCompleted"
    );

    // 两种警告都在:恢复执行(第一次)+ 已忽略(第二次)
    let warnings: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ChatFinished { warnings, .. } => warnings.clone(),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        warnings.iter().any(|w| w.contains("已恢复并尝试执行")),
        "first leak salvaged: {:?}",
        warnings
    );
    assert!(
        warnings.iter().any(|w| w.contains("已忽略")),
        "second leak dropped with warning: {:?}",
        warnings
    );

    // DSML 标记不得泄露到 UI 文本
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert!(
        deltas.iter().all(|d| !d.contains("DSML")),
        "no text delta may contain raw DSML markup, got: {:?}",
        deltas
    );
}

/// M5 回归(review 2026-08-20):salvage round 与 empty-retry 在同一个
/// turn 里都占掉一次性额度时,+2 的 for-loop 头寸必须足够——两笔
/// 额度之后仍能再来一轮 final synthesis 收尾。
///
/// Denied → denied(进 final)→ final#1 DSML(salvage 执行)→ final#2
/// 空文本(empty-retry)→ final#3 文本收尾。
#[tokio::test]
async fn salvage_round_and_empty_retry_both_consumed_then_final_wraps_up() {
    let dsml = "<｜DSML｜tool_calls>\n<｜DSML｜invoke name=\"test_tool\">\n<｜DSML｜parameter name=\"should_deny\" string=\"false\">false</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜tool_calls>";
    let responses = vec![
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        vec![
            tool_event(
                "m2",
                "tc2",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m2", FinishReason::ToolCalls),
        ],
        // final #1:DSML 泄露 → salvage round 执行
        vec![
            text_event("m3", dsml),
            finish_event("m3", FinishReason::Stop),
        ],
        // final #2:空文本 → empty-retry
        vec![finish_event("m4", FinishReason::Stop)],
        // final #3:收尾
        vec![
            text_event("m5", "工具已执行,收尾完成"),
            finish_event("m5", FinishReason::Stop),
        ],
    ];

    let (sink, _conversations, requests) = run_once(responses, vec![]).await;
    let events = sink.snapshot();

    // 5 次请求:两笔一次性额度都拿到迭代,最后还有一轮收尾
    assert_eq!(
        requests.len(),
        5,
        "expected 5 requests, got {}",
        requests.len()
    );
    for req in &requests[2..] {
        assert!(
            req.tools.is_empty(),
            "final-mode requests must have tools=[]"
        );
    }

    let started = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallStarted { name, .. } if name == "test_tool"))
        .count();
    // ToolCallCompleted 变体没有 name 字段;本测试里唯一被调用的工具
    // 就是 test_tool,所以按事件总数计即可。
    let completed = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallCompleted { .. }))
        .count();
    assert_eq!(started, 3, "two structured + one salvaged");
    assert_eq!(completed, 3, "started/completed 必须成对");

    let finish = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished { finish_reason, .. } => Some(finish_reason.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        finish, "stop",
        "两笔额度都用掉后仍应正常 stop,不是 tool_limit"
    );
}

/// I2 回归(review 2026-08-20):for-loop 上限(MAX_BASE_REQUESTS + 2)
/// 被救急路径耗尽时的兜底行为。构造最坏序列:11 次 tool phase
/// (= MAX_TOOL_CALLS_PER_TURN − 1)→ final#1 Length 截断
/// (continue,消耗 MAX_CONTINUE_RETRIES 额度)→ final#2 空文本
/// (empty-retry)→ final#3 DSML(salvage 执行)→ 循环到达上限走
/// tool_limit 兜底。断言:兜底仍然发出,且 salvage 的调用已执行、
/// ToolCallStarted/Completed 成对(工具结果落盘,只是缺最后一轮
/// final 收尾)。改这三个常量时本测试的数字要同步更新。
#[tokio::test]
async fn salvage_consuming_last_loop_iteration_lands_in_tool_limit_guard() {
    let dsml = "<｜DSML｜tool_calls>\n<｜DSML｜invoke name=\"test_tool\">\n<｜DSML｜parameter name=\"should_deny\" string=\"false\">false</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜tool_calls>";
    let mut responses: Vec<Vec<StreamEvent>> = Vec::new();
    // 11 次 one-tool tool phase(accepted = 11)
    for i in 0..11 {
        responses.push(vec![
            tool_event(
                &format!("m_t{i}"),
                &format!("tc{i}"),
                "test_tool",
                serde_json::json!({"should_deny": false}),
            ),
            finish_event(&format!("m_t{i}"), FinishReason::ToolCalls),
        ]);
    }
    // final #1:Length 截断 → length retry
    responses.push(vec![
        text_event("m_f1", "被截断的回答"),
        finish_event("m_f1", FinishReason::Length),
    ]);
    // final #2:空文本 → empty-retry
    responses.push(vec![finish_event("m_f2", FinishReason::Stop)]);
    // final #3:DSML → salvage 执行(耗尽最后一次迭代)
    responses.push(vec![
        text_event("m_f3", dsml),
        finish_event("m_f3", FinishReason::Stop),
    ]);

    let (sink, _conversations, requests) = run_once(responses, vec![]).await;
    let events = sink.snapshot();

    // 14 个响应全部被消费(循环 14 次迭代用尽)
    assert_eq!(
        requests.len(),
        14,
        "expected 14 requests (11 tool + length + empty + dsml), got {}",
        requests.len()
    );

    let started = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallStarted { name, .. } if name == "test_tool"))
        .count();
    // ToolCallCompleted 变体没有 name 字段;本测试里唯一被调用的工具
    // 就是 test_tool,所以按事件总数计即可。
    let completed = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallCompleted { .. }))
        .count();
    assert_eq!(started, 12, "11 structured + 1 salvaged");
    assert_eq!(
        completed, 12,
        "salvage 的调用必须已执行并成对收尾(不得 started-without-completed)"
    );

    // 兜底 finish_reason = tool_limit,error 文案不再声称「provider 空响应」
    let chat_finished = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished {
                finish_reason,
                error,
                ..
            } => Some((finish_reason.clone(), error.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        chat_finished.0, "tool_limit",
        "循环耗尽应走 tool_limit 兜底"
    );
    assert!(
        !chat_finished
            .1
            .as_deref()
            .unwrap_or("")
            .contains("provider returned empty response"),
        "兜底文案不得再归因 provider 空响应: {:?}",
        chat_finished.1
    );
}

/// N2 回归(review 2026-08-20):final 模式 salvage 单批受
/// MAX_TOOL_CALLS_PER_TURN(12)封顶——DSML 文本里泄露 13 个 invoke
/// 时只恢复执行 12 个,第 13 个被 `dsml_salvage_cap` 丢弃,警告文案
/// 数字与实际执行数一致。
#[tokio::test]
async fn final_mode_dsml_salvage_caps_batch_at_max_tool_calls() {
    // 13 个 invoke 的 DSML 块
    let mut invokes = String::new();
    for i in 0..13 {
        invokes.push_str(&format!(
            "<｜DSML｜invoke name=\"test_tool\">\n<｜DSML｜parameter name=\"should_deny\" string=\"false\">false</｜DSML｜parameter>\n<｜DSML｜parameter name=\"tag\" string=\"true\">n{i}</｜DSML｜parameter>\n</｜DSML｜invoke>\n"
        ));
    }
    let dsml = format!("<｜DSML｜tool_calls>\n{invokes}</｜DSML｜tool_calls>");

    let responses = vec![
        // denied → denied(进 final)
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        vec![
            tool_event(
                "m2",
                "tc2",
                "test_tool",
                serde_json::json!({"should_deny": true}),
            ),
            finish_event("m2", FinishReason::ToolCalls),
        ],
        // final #1:泄露 13 个 invoke → 只恢复 12 个
        vec![
            text_event("m3", &dsml),
            finish_event("m3", FinishReason::Stop),
        ],
        // final #2:收尾
        vec![
            text_event("m4", "批量调用已恢复执行"),
            finish_event("m4", FinishReason::Stop),
        ],
    ];

    let (sink, _conversations, requests) = run_once(responses, vec![]).await;
    let events = sink.snapshot();

    assert_eq!(
        requests.len(),
        4,
        "expected 4 requests, got {}",
        requests.len()
    );

    // 2 结构化(denied)+ 12 salvage(第 13 个被 cap 丢弃)
    let started = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallStarted { name, .. } if name == "test_tool"))
        .count();
    let completed = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallCompleted { .. }))
        .count();
    assert_eq!(started, 14, "2 structured + 12 salvaged (13th capped)");
    assert_eq!(completed, 14, "started/completed 必须成对");

    let warnings: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ChatFinished { warnings, .. } => warnings.clone(),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("已恢复并尝试执行其中 12 个工具调用")),
        "警告数字必须与实际执行数一致(12),got: {:?}",
        warnings
    );
}

// ─── W5(2026-08-25):握手阶段可重试错误自动退避重试 1 次 ─────────────────
//
// 背景:/chat 此前零重试,网关抖动 / 上游 5xx 一次握手失败就终止整轮。
// 握手失败(Err 在流开始前)按 `LlmError::retryable()` 自动退避重试 1 次;
// 流中途错误不重试(避免重复吐字)。retry 不进工具预算。
// start_paused:暂停 tokio 时钟,HANDSHAKE_RETRY_DELAY(1s)瞬时过去。

/// 用混合脚本(可含握手 Err)跑一轮,返回 sink 与 client 收到的请求数。
async fn run_handshake_script(script: Vec<ScriptedResponse>) -> (Arc<RecordingSink>, usize) {
    let client = Arc::new(ScriptedLlmClient::new_mixed(script));
    let (sink, _conversations) = run_with_client(client.clone(), one_user_message(), None).await;
    (sink, client.take_requests().len())
}

/// 取 ChatFinished 的 finish_reason(每轮必发恰好一条)。
fn chat_finished_reason(events: &[LlmEvent]) -> &str {
    let finishes: Vec<&LlmEvent> = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ChatFinished { .. }))
        .collect();
    assert_eq!(finishes.len(), 1, "expected exactly one ChatFinished");
    match finishes[0] {
        LlmEvent::ChatFinished { finish_reason, .. } => finish_reason,
        _ => unreachable!(),
    }
}

#[tokio::test(start_paused = true)]
async fn handshake_retryable_error_retries_once_and_succeeds() {
    // 脚本:第 1 次 stream_chat → Err(LlmError::Network("boom")),
    //       第 2 次 → 正常 text 流。
    let script = vec![
        ScriptedResponse::HandshakeError(LlmError::Network("boom".into())),
        ScriptedResponse::Events(vec![
            text_event("m1", "hello"),
            finish_event("m1", FinishReason::Stop),
        ]),
    ];
    let (sink, request_count) = run_handshake_script(script).await;
    let events = sink.snapshot();

    // 断言:chat_finished 正常结束(非 error);client 收到恰好 2 次请求。
    assert_eq!(
        chat_finished_reason(&events),
        "stop",
        "retry 成功后应正常结束"
    );
    assert_eq!(request_count, 2, "可重试错误应自动重试恰好 1 次");
}

#[tokio::test]
async fn handshake_non_retryable_error_does_not_retry() {
    // 脚本:stream_chat → Err(map_http_error(502, "chat request rejected by upstream"))
    // 等价物(LlmError::Http { retryable: false, .. })。
    // 2026-09-14 注:该错误现在 worth_compaction_retry,但会话只有 1 条
    // 小消息,已在压缩预算内 —— 压缩臂检测到「请求无法变小」直接落终态,
    // 不会产生第二次请求(逐字节相同的重试必败)。
    let script = vec![ScriptedResponse::HandshakeError(LlmError::Http {
        status: 502,
        message: "chat request rejected by upstream".into(),
        retryable: false,
        retry_after: None,
        upstream_kind: None,
    })];
    let (sink, request_count) = run_handshake_script(script).await;
    let events = sink.snapshot();

    // 断言:chat_finished finish_reason="error";client 只收到 1 次请求。
    assert_eq!(chat_finished_reason(&events), "error");
    assert_eq!(request_count, 1, "非 retryable 错误不得重试");
}

// ─── 2026-09-14:上游拒绝(502 rejected)自动压缩重试 ─────────────────────
//
// 背景:代理把上游 4xx 折叠成 502 rejected,旧行为直接终结回合让用户
// /new。上下文超长类拒绝压缩历史后重试是**不同的请求**,可能成功。
// 每 turn 一次;内容审核 / 额度不足类不试(重试必败)。

/// 造一段超压缩预算(96KB)的会话历史:5 条 32KB 用户消息。
fn big_conversation() -> Vec<Message> {
    (0..5)
        .map(|i| Message {
            turn_identity: None,
            images: vec![],
            id: format!("m_big{i}"),
            role: Role::User,
            content: "x".repeat(32 * 1024),
            tool_call_id: None,
            tool_calls: None,
            reasoning: None,
            created_at: 0,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn upstream_rejection_compacts_conversation_and_retries_once() {
    // 脚本:第 1 次 502 rejected(老服务端,无分类)→ 压缩重试 → 第 2 次正常。
    let script = vec![
        ScriptedResponse::HandshakeError(LlmError::Http {
            status: 502,
            message: "chat request rejected by upstream".into(),
            retryable: false,
            retry_after: None,
            upstream_kind: None,
        }),
        ScriptedResponse::Events(vec![
            text_event("m1", "hello"),
            finish_event("m1", FinishReason::Stop),
        ]),
    ];
    let client = Arc::new(ScriptedLlmClient::new_mixed(script));
    let (sink, conversations) = run_with_client(client.clone(), big_conversation(), None).await;
    let events = sink.snapshot();
    let requests = client.take_requests();

    // 重试成功 → 正常结束;恰好 2 次请求。
    assert_eq!(chat_finished_reason(&events), "stop");
    assert_eq!(requests.len(), 2, "压缩后应重试恰好 1 次");
    // 第 2 次请求的消息数必须真的变少(压缩生效)。
    assert!(
        requests[1].messages.len() < requests[0].messages.len(),
        "压缩重试的请求应更小: {} → {}",
        requests[0].messages.len(),
        requests[1].messages.len()
    );
    // system 前缀豁免的直接断言(review round-5 M5):压缩后请求首条
    // 仍是 System —— trim_history_bytes 的前缀豁免分支此前只在 loop
    // 里隐式经过。
    assert_eq!(
        requests[1].messages[0].role,
        Role::System,
        "压缩后请求首条应保持 system 前缀"
    );
    // store 也被持久压缩(后续 turn 不再撞墙)。
    let conv_id = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ChatFinished {
                conversation_id, ..
            } => Some(conversation_id.clone()),
            _ => None,
        })
        .expect("ChatFinished carries conversation_id");
    let stored = conversations.messages(&conv_id).await;
    assert!(
        stored.len() < 5 + 1,
        "store 应被持久压缩,实际剩 {} 条",
        stored.len()
    );
    // 用户可感知透明性:chat_finished 带压缩提示 warning(测试 locale = En)。
    let finish = events.iter().find_map(|e| match e {
        LlmEvent::ChatFinished { warnings, .. } => warnings.clone(),
        _ => None,
    });
    let warnings = finish.unwrap_or_default();
    assert!(
        warnings.iter().any(|w| w.contains("auto-compacted")),
        "应提示已自动压缩: {warnings:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn upstream_rejection_content_filter_skips_compaction_retry() {
    // 内容审核类:重试必败,压缩无意义 —— 1 次请求直接终态。
    let script = vec![ScriptedResponse::HandshakeError(LlmError::Http {
        status: 502,
        message: "chat request rejected by upstream".into(),
        retryable: false,
        retry_after: None,
        upstream_kind: Some(crate::llm::client::UpstreamRejectKind::ContentFilter),
    })];
    let client = Arc::new(ScriptedLlmClient::new_mixed(script));
    let (sink, _conversations) = run_with_client(client.clone(), big_conversation(), None).await;
    let events = sink.snapshot();
    assert_eq!(chat_finished_reason(&events), "error");
    assert_eq!(client.take_requests().len(), 1, "内容审核类不得做压缩重试");
}

#[tokio::test(start_paused = true)]
async fn upstream_rejection_twice_fails_after_one_compaction_retry() {
    // 压缩重试后仍被拒绝 → error 终态,恰好 2 次请求(每 turn 只压一次)。
    let rejected = || {
        ScriptedResponse::HandshakeError(LlmError::Http {
            status: 502,
            message: "chat request rejected by upstream".into(),
            retryable: false,
            retry_after: None,
            upstream_kind: None,
        })
    };
    let script = vec![rejected(), rejected()];
    let client = Arc::new(ScriptedLlmClient::new_mixed(script));
    let (sink, _conversations) = run_with_client(client.clone(), big_conversation(), None).await;
    let events = sink.snapshot();
    assert_eq!(chat_finished_reason(&events), "error");
    assert_eq!(client.take_requests().len(), 2, "压缩重试每 turn 恰好一次");
}

#[tokio::test(start_paused = true)]
async fn handshake_retryable_error_twice_fails_after_one_retry() {
    // 脚本:连续 2 次 Err(Network)。
    let script = vec![
        ScriptedResponse::HandshakeError(LlmError::Network("boom-1".into())),
        ScriptedResponse::HandshakeError(LlmError::Network("boom-2".into())),
    ];
    let (sink, request_count) = run_handshake_script(script).await;
    let events = sink.snapshot();

    // 断言:error 结束,恰好 2 次请求(不多试)。
    assert_eq!(chat_finished_reason(&events), "error");
    assert_eq!(request_count, 2, "最多重试 1 次,不得无限重试");
}

// ─── W1(2026-08-31):握手超时纳入同一重试通道 ─────────────────────
//
// 背景:HandshakeTimeout(30s 无握手进展)此前直接终结回合,不走
// retryable 重试 —— 网关冷启动/代理抖动的一次性静默会杀死整轮。
// 修复后超时与 retryable 错误共用 ≤2 次总尝试上限;重试后仍超时
// 才发 chat_finished("handshake_timeout")。

#[tokio::test(start_paused = true)]
async fn handshake_timeout_retries_once_and_succeeds() {
    // 脚本:第 1 次悬挂(触发 30s 握手超时),第 2 次正常。
    let script = vec![
        ScriptedResponse::HandshakeHang,
        ScriptedResponse::Events(vec![
            text_event("m1", "hello"),
            finish_event("m1", FinishReason::Stop),
        ]),
    ];
    let (sink, request_count) = run_handshake_script(script).await;
    let events = sink.snapshot();

    assert_eq!(
        chat_finished_reason(&events),
        "stop",
        "超时重试成功后应正常结束"
    );
    assert_eq!(request_count, 2, "握手超时应自动重试恰好 1 次");
}

#[tokio::test(start_paused = true)]
async fn handshake_timeout_twice_fails_with_handshake_timeout_reason() {
    // 脚本:连续 2 次悬挂。
    let script = vec![
        ScriptedResponse::HandshakeHang,
        ScriptedResponse::HandshakeHang,
    ];
    let (sink, request_count) = run_handshake_script(script).await;
    let events = sink.snapshot();

    // 重试后仍超时 → handshake_timeout 终结;恰好 2 次请求。
    assert_eq!(chat_finished_reason(&events), "handshake_timeout");
    assert_eq!(request_count, 2, "超时同样受 ≤2 次总尝试上限约束");
}

// ─── W1(2026-08-31):Tavily 永久错误标记透传到 ToolCallCompleted ──────
//
// 修复前 Execution 一律压平成 code="run_shell_error", is_permanent=false,
// error.rs 的 event_code()/is_permanent() 成死代码,前端 isPermanent
// toast 永不触发。修复后 tavily 错误透传 tavily_* code 与永久标记。

#[tokio::test]
async fn tavily_execution_error_carries_event_code_and_permanent_flag() {
    let responses = vec![
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"fail_with": "tavily_invalid_key"}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        vec![
            text_event("m2", "done"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, _conversations, _requests) = run_once(responses, one_user_message()).await;
    let events = sink.snapshot();

    let completed = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ToolCallCompleted { error, stage, .. } => Some((error, stage)),
            _ => None,
        })
        .expect("expected a ToolCallCompleted event");
    let err = completed
        .0
        .as_ref()
        .expect("tavily failure must surface as tool error");
    assert_eq!(err.code, "tavily_invalid_key");
    assert!(err.is_permanent, "invalid key 是永久错误,前端需 toast");
    assert_eq!(completed.1, "exec", "stage 语义不变");
}

// ─── R1(2026-08-31):Execution err_info.message 不带 Display 英文前缀 ─────
//
// ToolError::Execution 的 Display 是 "execution failed: {0}"
// (tool_registry.rs);toast 链(llmEventListener)接通后用户会看到该
// 前缀。修复后 err_info.message 用变体内部 msg。

#[tokio::test]
async fn tool_error_execution_message_has_no_display_prefix() {
    let responses = vec![
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"fail_with": "generic_exec"}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        vec![
            text_event("m2", "done"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, _conversations, _requests) = run_once(responses, one_user_message()).await;
    let events = sink.snapshot();

    let err = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ToolCallCompleted { error, .. } => error.clone(),
            _ => None,
        })
        .expect("generic exec failure must surface as tool error");
    assert_eq!(
        err.message, "command not found",
        "内部 msg 直出,无 Display 前缀"
    );
    assert!(
        !err.message.contains("execution failed"),
        "toast 文案不得带英文前缀: {}",
        err.message
    );
    assert_eq!(
        err.code, "run_shell_error",
        "非 tavily 错误维持原 code 语义"
    );
}

// ─── R1(2026-08-31):混合失败序列共享 ≤2 次总尝试上限 ─────────────────
//
// HandshakeHang(超时通道)与 retryable 错误(错误通道)必须共享同一个
// attempt 计数 —— 任一方向混合都不得突破 ≤2 次总尝试。

#[tokio::test(start_paused = true)]
async fn handshake_hang_then_retryable_error_shares_attempt_budget() {
    // 第 1 次悬挂(走超时通道重试),第 2 次 retryable 错误 ——
    // 尝试预算已用尽,不得再试第 3 次,直接 error 终结。
    let script = vec![
        ScriptedResponse::HandshakeHang,
        ScriptedResponse::HandshakeError(LlmError::Network("boom".into())),
    ];
    let (sink, request_count) = run_handshake_script(script).await;
    let events = sink.snapshot();

    assert_eq!(chat_finished_reason(&events), "error");
    assert_eq!(request_count, 2, "超时与 retryable 错误共享尝试预算(≤2)");
}

#[tokio::test(start_paused = true)]
async fn handshake_retryable_error_then_hang_shares_attempt_budget() {
    // 反向:第 1 次 retryable 错误(走错误通道重试),第 2 次悬挂 ——
    // 预算已用尽,超时不再重试,handshake_timeout 终结。
    let script = vec![
        ScriptedResponse::HandshakeError(LlmError::Network("boom".into())),
        ScriptedResponse::HandshakeHang,
    ];
    let (sink, request_count) = run_handshake_script(script).await;
    let events = sink.snapshot();

    assert_eq!(chat_finished_reason(&events), "handshake_timeout");
    assert_eq!(request_count, 2, "重试用满后超时不得再试(≤2)");
}

// ─── R1(2026-08-31):Retry-After 退避期间按 ⏹ 立即收尾 ───────────────
//
// 修复前退避是裸 sleep:429 + Retry-After 时 ⏹ 最长干等 30s
// (MAX_RETRY_AFTER_DELAY)。修复后退避经 backoff_or_abort 挂 abort
// (biased select,abort 优先)。

/// 与 `run_with_client` 同款装配,但保留 abort sender 并把
/// `run_chat_loop` spawn 成后台任务 —— 测试可在退避中途发 abort。
async fn spawn_loop_with_abort(
    client: Arc<ScriptedLlmClient>,
) -> (
    tokio::task::JoinHandle<()>,
    watch::Sender<bool>,
    Arc<RecordingSink>,
) {
    spawn_loop_with_abort_host(client, false).await
}

/// spawn_loop_with_abort 的 host 回合变体(2026-09-29 复审 #9 测试缺口
/// (a):abort 落在静默 defer 中途)。
async fn spawn_loop_with_abort_host(
    client: Arc<ScriptedLlmClient>,
    host_turn: bool,
) -> (
    tokio::task::JoinHandle<()>,
    watch::Sender<bool>,
    Arc<RecordingSink>,
) {
    let tool = std::sync::Arc::new(ScriptedArgsTool::new());
    let mut registry = crate::llm::tool_registry::ToolRegistry::new();
    registry.register(tool);
    let tool_defs = registry.definitions(Locale::ZhCn);

    let conversations = ConversationStore::new();
    let conversation_id = conversations.create().await;
    for msg in one_user_message() {
        conversations.append_message(&conversation_id, msg).await;
    }

    let sink = Arc::new(RecordingSink::new());
    let sink_arc: Arc<dyn LlmEventSink> = sink.clone();
    let emitter = crate::llm::events::LlmEventEmitter::new();
    let batch_handle = Arc::new(watch::channel(false).0);
    let abort_flags: Arc<Mutex<std::collections::HashMap<String, Arc<watch::Sender<bool>>>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let my_sender = Arc::new(watch::channel(false).0);
    let debug_turn_indexes: Arc<tokio::sync::Mutex<std::collections::HashMap<String, u64>>> =
        Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (abort_tx, abort_rx) = watch::channel(false);

    let client_dyn: Arc<dyn LLMClient> = client;
    let handle = tokio::spawn(run_chat_loop(
        sink_arc,
        client_dyn,
        conversations,
        registry,
        conversation_id,
        vec![],
        tool_defs,
        "test-model".into(),
        None,
        false, // thinking_enabled
        abort_rx,
        emitter,
        batch_handle,
        abort_flags,
        my_sender,
        String::new(), // chat_session_id
        false,         // debug_capture
        String::new(), // base_url
        String::new(), // trusted_root
        Locale::En,
        None, // debug_turn_index
        debug_turn_indexes,
        None,  // max_context_messages
        false, // light_prompt
        host_turn,
        false, // must_reply
        None,  // usage_meter
        None,  // shared_memory
    ));

    (handle, abort_tx, sink)
}

#[tokio::test(start_paused = true)]
async fn abort_during_retry_after_backoff_finishes_immediately() {
    // 脚本:第 1 次握手 → 429 + Retry-After 30s(retryable)。loop 进入
    // 30s 退避;退避中途发 abort。脚本留第 2 条兜底响应 —— 若实现回退
    // 成裸 sleep,暂停时钟会被 tokio 自动推进到退避结束并发起第 2 次
    // 请求(不会 panic),由下方断言(finish_reason / 请求数)抓住回归。
    let client = Arc::new(ScriptedLlmClient::new_mixed(vec![
        ScriptedResponse::HandshakeError(LlmError::Http {
            status: 429,
            message: "slow down".into(),
            retryable: true,
            retry_after: Some(std::time::Duration::from_secs(30)),
            upstream_kind: None,
        }),
        ScriptedResponse::Events(vec![
            text_event("m1", "late"),
            finish_event("m1", FinishReason::Stop),
        ]),
    ]));
    let (handle, abort_tx, sink) = spawn_loop_with_abort(client.clone()).await;

    // 事件驱动等第 1 次握手请求落入 ScriptedLlmClient（不用定时器，因此暂停时钟
    // 不推进、30s 退避不会到期，也避免依赖 CI 机器的任务调度速度）。
    client.wait_for_request_count(1).await;
    assert_eq!(
        client.take_requests().len(),
        1,
        "第 1 次握手失败后 loop 应已进入退避"
    );
    // 再多让几次,确保 loop 已经坐进退避 select(而非还在 match 途中)。
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    // 退避中途按 ⏹ —— 时钟全程未推进,30s 退避远未到期。
    abort_tx.send(true).expect("loop 持有 abort_rx");

    // 暂停时钟下 timeout 的 60s 定时器只在「runtime 只剩定时器」时被
    // 自动推进 —— 即实现回退成裸 sleep 的回归场景;正常修复下 abort
    // 臂立即就绪,不碰任何定时器。
    tokio::time::timeout(std::time::Duration::from_secs(60), handle)
        .await
        .expect("abort 后 loop 应立即收尾,不得等满 30s 退避")
        .expect("loop task panicked");

    let events = sink.snapshot();
    assert_eq!(
        chat_finished_reason(&events),
        "aborted",
        "退避中按 ⏹ 必须以 aborted 收尾(与握手期同语义)"
    );
    assert_eq!(
        client.take_requests().len(),
        1,
        "abort 后不得再发起第 2 次握手请求"
    );
}

/// R2(2026-08-31):abort 在进 loop 前已置位(用户在上一轮刚结束就
/// 按 ⏹ / 预置信号场景)—— loop 顶部 `*abort_rx.borrow()` 快路必须
/// 直接以 aborted 收尾,且不发出任何握手请求。
///
/// 顺带锁死 R2 复核结论:tokio `watch::Receiver::clone` 对持有 unseen
/// 值的 receiver **不** panic(1.16~1.52 源码均为无断言的版本计数拷贝),
/// 因此本测试也覆盖「abort 置位后各 select 里的 abort_rx.clone() 正常
/// 求值」这一曾被怀疑会 panic 的路径。
#[tokio::test]
async fn abort_preset_before_loop_finishes_without_request() {
    // 脚本留一条正常响应 —— 若 loop 忽略预置的 abort 而发起握手,
    // 断言(零请求 / aborted 收尾)会抓住回归。
    let client = Arc::new(ScriptedLlmClient::new(vec![vec![
        text_event("m1", "should never stream"),
        finish_event("m1", FinishReason::Stop),
    ]]));
    let (handle, abort_tx, sink) = spawn_loop_with_abort(client.clone()).await;

    // tokio::test 默认 current_thread runtime:刚 spawn 的任务要等当前
    // 任务 await/yield 才会被首次 poll,因此这里的 send 一定早于
    // run_chat_loop 的第一次轮询 —— 等价于「进 loop 前 abort 已置位」。
    abort_tx.send(true).expect("loop 持有 abort_rx");

    tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("abort 已置位的 loop 应立即收尾")
        .expect("loop task panicked");

    let events = sink.snapshot();
    assert_eq!(
        chat_finished_reason(&events),
        "aborted",
        "进 loop 前 abort 已置位 → 必须以 aborted 收尾"
    );
    assert!(
        client.take_requests().is_empty(),
        "abort 已置位时不得发出任何握手请求"
    );
}

// ─── 2026-09-06: content 通道内联 <think>…</think> 剥除 ─────────────────
//
// 背景见 think_strip.rs 模块头:模型(yunhou 代理上游 DeepSeek 系、BYOK
// Ollama 的 deepseek-r1/qwen3 等)把思考内容内联在 content 正文通道输出。
// 剥除单点在 agent loop 的 TextDelta 入口,以下测试用跨 delta 切半的
// 脚本化流验证:(a) 任何 text_delta 不含标签或碎片;(b) 持久化 content
// 干净;(c) thinking=ON 时剥下内容转投 reasoning 通道,OFF 时彻底消失。

/// 取 store 里唯一会话的最后一条 assistant 消息(断言持久化结果用)。
async fn persisted_last_assistant(conversations: &ConversationStore) -> Message {
    let metas = conversations.list().await;
    assert_eq!(
        metas.len(),
        1,
        "test store should hold exactly one conversation"
    );
    let msgs = conversations.messages(&metas[0].id).await;
    msgs.iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .cloned()
        .expect("an assistant message must have been persisted")
}

/// 汇总某类 delta 事件的拼接文本(text 或 reasoning 通道)。
fn concat_deltas(events: &[LlmEvent], reasoning: bool) -> String {
    events
        .iter()
        .filter_map(|e| match (e, reasoning) {
            (LlmEvent::TextDelta { delta, .. }, false) => Some(delta.clone()),
            (LlmEvent::ReasoningDelta { delta, .. }, true) => Some(delta.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .concat()
}

/// thinking=OFF:跨 delta 切半的 <think> 块不进任何 text_delta(含
/// 标签碎片),持久化 content 干净;剥下的思考链**落盘但不显示**
/// (2026-09-16 存储/显示分离:思考常开模型在 thinking=OFF 时也产出
/// 思考内容,后续轮次必须回传 reasoning_content,丢弃会被上游 400;
/// 「前端无思考块」契约由显示闸保持 —— 不产生任何 reasoning 事件)。
#[tokio::test]
async fn think_block_split_across_deltas_never_leaks_to_text() {
    let responses = vec![vec![
        text_event("m1", "<thi"),
        text_event("m1", "nk>内心 OS</thi"),
        text_event("m1", "nk>干净正文"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, conversations, _reqs) = run_once(responses, vec![]).await;
    let events = sink.snapshot();

    // (a) 任何 text_delta 都不得含标签或标签碎片
    for e in &events {
        if let LlmEvent::TextDelta { delta, .. } = e {
            assert!(
                !delta.contains("<t") && !delta.contains("</"),
                "tag fragment leaked into text_delta: {delta:?}"
            );
        }
    }
    // 拼起来恰好是正文,思考内容不进 text 通道
    assert_eq!(concat_deltas(&events, false), "干净正文");
    // thinking=OFF:不得产生任何 reasoning 事件(契约:前端无思考块)
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, LlmEvent::ReasoningDelta { .. })),
        "thinking=OFF 时不得产生 reasoning 事件"
    );

    // (b) 持久化 content 干净;reasoning 落盘(供回传)但不显示
    let msg = persisted_last_assistant(&conversations).await;
    assert_eq!(msg.content, "干净正文");
    assert_eq!(msg.reasoning.as_deref(), Some("内心 OS"));
}

/// thinking=ON:剥下的思考转投 reasoning 通道(流式事件 + 持久化
/// reasoning 字段),text 通道保持干净。
#[tokio::test]
async fn think_block_routes_to_reasoning_when_thinking_enabled() {
    let responses = vec![vec![
        text_event("m1", "<thi"),
        text_event("m1", "nk>内心 OS</thi"),
        text_event("m1", "nk>干净正文"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, conversations, _reqs) = run_once_thinking(responses, vec![]).await;
    let events = sink.snapshot();

    assert_eq!(concat_deltas(&events, false), "干净正文");
    assert_eq!(concat_deltas(&events, true), "内心 OS");

    let msg = persisted_last_assistant(&conversations).await;
    assert_eq!(msg.content, "干净正文");
    assert_eq!(msg.reasoning.as_deref(), Some("内心 OS"));
}

/// 未闭合 <think> 到流结束:思考内容不进 text;thinking=OFF 时滞留
/// 碎片同样落盘进 reasoning(存储/显示分离),只是不产生 reasoning
/// 事件(持久化 content 只剩正文前缀)。
#[tokio::test]
async fn unclosed_think_at_stream_end_stays_out_of_text() {
    let responses = vec![vec![
        text_event("m1", "前文"),
        text_event("m1", "<think>没收尾"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, conversations, _reqs) = run_once(responses, vec![]).await;
    let events = sink.snapshot();
    assert_eq!(concat_deltas(&events, false), "前文");
    assert_eq!(concat_deltas(&events, true), "");
    let msg = persisted_last_assistant(&conversations).await;
    assert_eq!(msg.content, "前文");
    assert_eq!(msg.reasoning.as_deref(), Some("没收尾"));
}

/// 2026-09-16 回归(thinking=OFF 存储/显示分离):provider 透传的
/// reasoning 通道 delta(思考常开模型:Kimi k2.6+/MiniMax M2+/DeepSeek
/// 默认思考)在 thinking=OFF 时必须仍然落盘,并随下一请求的 assistant
/// 历史回传 —— 否则上游 400「The `reasoning_content` in the thinking
/// mode must be passed back to the API」(线上事故:打满 12 次工具预算
/// 后的 final 综合请求触发严格校验)。显示闸:sink 不得收到
/// reasoning_delta(前端无思考块契约不变)。
#[tokio::test]
async fn reasoning_stored_and_echoed_when_thinking_off() {
    let responses = vec![
        vec![
            StreamEvent::ReasoningDelta {
                message_id: "m1".into(),
                delta: "先看目录".into(),
            },
            tool_event("m1", "c1", "run_shell", serde_json::json!({"cmd": "ls"})),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        vec![
            text_event("m2", "done"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, conversations, reqs) = run_once(responses, vec![]).await;
    let events = sink.snapshot();

    // (a) 显示闸:sink 无 reasoning 事件
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, LlmEvent::ReasoningDelta { .. })),
        "thinking=OFF 时不得产生 reasoning 事件"
    );
    // (b) 落盘:带 tool_calls 的 assistant 消息携带 reasoning(第一条
    // assistant;最后一条是纯文本收尾,不带 reasoning)
    let metas = conversations.list().await;
    let msgs = conversations.messages(&metas[0].id).await;
    let asst = msgs
        .iter()
        .find(|m| m.role == Role::Assistant && m.tool_calls.is_some())
        .expect("tool-calling assistant message must have been persisted");
    assert_eq!(asst.reasoning.as_deref(), Some("先看目录"));
    // (c) 回传:第二次请求的 history 里 reasoning 随 assistant 消息发出
    assert_eq!(reqs.len(), 2);
    let echoed = reqs[1]
        .messages
        .iter()
        .find(|m| matches!(m.role, crate::llm::types::Role::Assistant))
        .expect("assistant in second request history");
    assert_eq!(echoed.reasoning.as_deref(), Some("先看目录"));
}

/// 纯 think 无正文(thinking=ON):text 通道全程无内容,思考完整进
/// reasoning —— 回归点:旧代码里「内容 trim_start 后以 < 开头 → 整段
/// defer」会把思考段 + 正文攒到 flush 时整段蹦出,现在 think 段在
/// TextDelta 入口即被剥走,defer 判定看到的永远是干净正文。
#[tokio::test]
async fn pure_think_response_streams_reasoning_only() {
    let responses = vec![vec![
        text_event("m1", "<think>纯思考"),
        text_event("m1", "不收尾也行</think>"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, conversations, _reqs) = run_once_thinking(responses, vec![]).await;
    let events = sink.snapshot();
    assert_eq!(concat_deltas(&events, false), "");
    assert_eq!(concat_deltas(&events, true), "纯思考不收尾也行");
    let msg = persisted_last_assistant(&conversations).await;
    assert_eq!(msg.content, "");
    assert_eq!(msg.reasoning.as_deref(), Some("纯思考不收尾也行"));
}

// ─── 2026-09-19:任务队列 dispatch / verify 回合(spec §8 承诺项)────────────
//
// spec docs/superpowers/specs/2026-09-19-agent-task-queue-design.md 测试一节
// 承诺:「agent_loop_tests 的 ScriptedLlmClient 脚本化:dispatch 回合 →
// terminal_write + report;verify 回合 → terminal_read + report」。
// terminal_read / terminal_write 在真实部署里有 PTY / 授权依赖(桌面层
// 组装),本测试床用最小 stub(计数 + 恒定 Ok)替代 —— 验证的核心链路是:
// 模型在 loop 内按契约调用工具 → 工具执行 → task_queue 的
// QueueMutationRequested 事件经 sink 发出(action / item_id / verdict
// 字段正确)→ 回合正常收尾。

/// terminal_read / terminal_write 的最小 stub(见上节注释)。
struct StubTerminalTool {
    tool_name: &'static str,
    executions: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl Tool for StubTerminalTool {
    fn name(&self) -> &str {
        self.tool_name
    }

    fn description(&self, _locale: Locale) -> Cow<'_, str> {
        Cow::Borrowed("stub terminal tool")
    }

    fn parameters_schema(&self, _locale: Locale) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    async fn execute(
        &self,
        _args: Value,
        _abort_rx: tokio::sync::watch::Receiver<bool>,
        _locale: Locale,
    ) -> Result<ToolResult, ToolError> {
        self.executions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ToolResult {
            output: "stub ok".to_string(),
            metadata: None,
        })
    }
}

/// 任务队列回合的测试床驱动:在 ScriptedArgsTool 之外注册真实的
/// `TaskQueueTool`(queue 快照直接注入)与 terminal_read / terminal_write
/// stub。TaskQueueTool 的 sink 就是测试的 RecordingSink —— 与桌面接线
/// (turn sink)同形态,QueueMutationRequested 与其余事件落同一条事件流。
///
/// 返回 (sink, terminal_write 执行计数, terminal_read 执行计数)。
async fn run_queue_turn(
    responses: Vec<Vec<StreamEvent>>,
    queue: Vec<crate::llm::tools::task_queue::QueueItem>,
) -> (
    Arc<RecordingSink>,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    use crate::llm::tools::task_queue::TaskQueueTool;

    let write_execs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let read_execs = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let conversations = ConversationStore::new();
    let conversation_id = conversations.create().await;

    let sink = Arc::new(RecordingSink::new());
    let sink_arc: Arc<dyn LlmEventSink> = sink.clone();

    let mut registry = crate::llm::tool_registry::ToolRegistry::new();
    registry.register(std::sync::Arc::new(StubTerminalTool {
        tool_name: "terminal_write",
        executions: write_execs.clone(),
    }));
    registry.register(std::sync::Arc::new(StubTerminalTool {
        tool_name: "terminal_read",
        executions: read_execs.clone(),
    }));
    registry.register(std::sync::Arc::new(TaskQueueTool {
        queue_item_ids: vec![],
        queue,
        sink: sink_arc.clone(),
        conversation_id: conversation_id.clone(),
        coordination: None,
        source_trigger_id: None,
        local_tabs: None,
        state_registry: None,
        remote_bridge: None,
        strict_scrub: false,
    }));
    let tool_defs = registry.definitions(Locale::ZhCn);

    let client = Arc::new(ScriptedLlmClient::new(responses));
    let emitter = crate::llm::events::LlmEventEmitter::new();
    let batch_handle = Arc::new(watch::channel(false).0);
    let abort_flags: Arc<Mutex<std::collections::HashMap<String, Arc<watch::Sender<bool>>>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let my_sender = Arc::new(watch::channel(false).0);
    let debug_turn_indexes: Arc<tokio::sync::Mutex<std::collections::HashMap<String, u64>>> =
        Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (_abort_tx, abort_rx) = watch::channel(false);

    run_chat_loop(
        sink_arc,
        client,
        conversations,
        registry,
        conversation_id,
        vec![],
        tool_defs,
        "test-model".into(),
        None,
        false,
        abort_rx,
        emitter,
        batch_handle,
        abort_flags,
        my_sender,
        String::new(),
        false,
        String::new(),
        String::new(),
        Locale::En,
        None,
        debug_turn_indexes,
        None,
        false, // light_prompt
        false, // host_turn
        false, // must_reply
        None,  // usage_meter
        None,  // shared_memory
    )
    .await;

    (sink, write_execs, read_execs)
}

/// 队列回合断言:终端工具与 task_queue 各执行一次(Started/Completed
/// 成对)、恰好一条 QueueMutationRequested 且字段与契约一致、
/// 回合 ChatFinished("stop") 正常收尾。2026-09-21 重设计:phase/ok
/// 已删除,断言 action / item_id / verdict(verdict_summary 由调用方
/// 在事件体上另行核对)。
fn assert_queue_mutation_turn(
    events: &[LlmEvent],
    terminal_tool: &str,
    action_expected: &str,
    item_id: &str,
    verdict: Option<&str>,
) {
    let started_names: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ToolCallStarted { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        started_names.contains(&terminal_tool),
        "{terminal_tool} 必须经 loop 执行,实际 Started: {started_names:?}"
    );
    assert!(
        started_names.contains(&"task_queue"),
        "task_queue 必须经 loop 执行,实际 Started: {started_names:?}"
    );
    let completed = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::ToolCallCompleted { .. }))
        .count();
    assert_eq!(
        started_names.len(),
        completed,
        "ToolCallStarted/Completed 必须成对"
    );

    let mutations: Vec<&LlmEvent> = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::QueueMutationRequested { .. }))
        .collect();
    assert_eq!(
        mutations.len(),
        1,
        "恰好一条 QueueMutationRequested,实际 {} 条",
        mutations.len()
    );
    match mutations[0] {
        LlmEvent::QueueMutationRequested {
            mutation_id,
            action,
            item_id: id,
            verdict: v,
            ..
        } => {
            assert!(
                mutation_id.starts_with("qm_"),
                "mutation_id 前缀: {mutation_id}"
            );
            assert_eq!(action, action_expected);
            assert_eq!(id.as_deref(), Some(item_id));
            assert_eq!(v.as_deref(), verdict);
        }
        other => panic!("expected QueueMutationRequested, got {other:?}"),
    }

    assert_eq!(
        chat_finished_reason(events),
        "stop",
        "队列回合应正常 stop 收尾"
    );
}

/// dispatch 回合:terminal_write 把任务写进目标 pane,随后
/// task_queue(dispatch, item_id) 请求前端执行派发(2026-09-21 重设计:
/// dispatch 是独立 action,不再是 report phase="dispatch")。
#[tokio::test]
async fn queue_dispatch_turn_runs_terminal_write_and_emits_dispatch_event() {
    let queue = vec![crate::llm::tools::task_queue::QueueItem {
        id: "q_1".into(),
        seq: 1,
        title: "联调登录页".into(),
        brief: "b".into(),
        state: crate::llm::tools::task_queue::QueueItemState::Pending,
        target_agent_id: "kimi-code".into(),
        target_pane_id: Some("pane-1".into()),
        target_device_id: None,
        precondition: None,
        fail_reason: None,
        reflection: None,
        fail_cause: None,
    }];
    let responses = vec![
        // Response 1:写任务到目标 pane + 请求派发
        vec![
            tool_event(
                "m1",
                "tc1",
                "terminal_write",
                serde_json::json!({"tab_id": "t1", "text": "实现登录页\n"}),
            ),
            tool_event(
                "m1",
                "tc2",
                "task_queue",
                serde_json::json!({
                    "action": "dispatch", "item_id": "q_1",
                }),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        // Response 2:收尾
        vec![
            text_event("m2", "任务已派发"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];

    let (sink, write_execs, read_execs) = run_queue_turn(responses, queue).await;
    assert_eq!(
        write_execs.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "terminal_write 应执行恰好 1 次"
    );
    assert_eq!(
        read_execs.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "dispatch 回合不应调用 terminal_read"
    );
    assert_queue_mutation_turn(&sink.snapshot(), "terminal_write", "dispatch", "q_1", None);
}

/// verify 回合:terminal_read 读目标 pane 输出,随后
/// task_queue(report, item_id, verdict="completed") 回报验收结论。
#[tokio::test]
async fn queue_verify_turn_runs_terminal_read_and_emits_report_event() {
    let queue = vec![crate::llm::tools::task_queue::QueueItem {
        id: "q_2".into(),
        seq: 2,
        title: "修复构建".into(),
        brief: "b".into(),
        state: crate::llm::tools::task_queue::QueueItemState::Running,
        target_agent_id: "codex".into(),
        target_pane_id: Some("pane-2".into()),
        target_device_id: None,
        precondition: None,
        fail_reason: None,
        reflection: None,
        fail_cause: None,
    }];
    let responses = vec![
        // Response 1:读目标 pane 输出 + 回报验收结论
        vec![
            tool_event(
                "m1",
                "tc1",
                "terminal_read",
                serde_json::json!({"tab_id": "t2"}),
            ),
            tool_event(
                "m1",
                "tc2",
                "task_queue",
                serde_json::json!({
                    "action": "report", "item_id": "q_2",
                    "verdict": "completed", "verdict_summary": "构建通过",
                }),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        // Response 2:收尾
        vec![
            text_event("m2", "验收通过"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];

    let (sink, write_execs, read_execs) = run_queue_turn(responses, queue).await;
    assert_eq!(
        read_execs.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "terminal_read 应执行恰好 1 次"
    );
    assert_eq!(
        write_execs.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "verify 回合不应调用 terminal_write"
    );
    assert_queue_mutation_turn(
        &sink.snapshot(),
        "terminal_read",
        "report",
        "q_2",
        Some("completed"),
    );
}

/// 2026-09-21 跨 Agent ToDoList 重设计:create 编排参数
/// (precondition / watch_pane_id / context)经 agent loop 透传到
/// QueueMutationRequested 事件(dispatch_mode 已删除,不再上 wire)。
#[tokio::test]
async fn queue_create_with_orchestration_params_flows_through_agent_loop() {
    let responses = vec![
        // Response 1:task_queue create 带编排参数
        vec![
            tool_event(
                "m1",
                "tc1",
                "task_queue",
                serde_json::json!({
                    "action": "create", "title": "发布官网", "brief": "发版完成后部署",
                    "target_agent_id": "kimi-code",
                    "precondition": "发版完成", "watch_pane_id": "p1",
                    "context": "release PR 已合并"
                }),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        // Response 2:收尾
        vec![
            text_event("m2", "已加入队列"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];

    let (sink, _, _) = run_queue_turn(responses, vec![]).await;
    let events = sink.snapshot();
    let mutations: Vec<&LlmEvent> = events
        .iter()
        .filter(|e| matches!(e, LlmEvent::QueueMutationRequested { .. }))
        .collect();
    assert_eq!(
        mutations.len(),
        1,
        "恰好一条 QueueMutationRequested,实际 {} 条",
        mutations.len()
    );
    let v = serde_json::to_value(mutations[0]).unwrap();
    assert_eq!(v["kind"], "queue_mutation_requested");
    assert_eq!(v["action"], "create");
    assert_eq!(v["precondition"], "发版完成");
    assert_eq!(v["watch_pane_id"], "p1");
    assert_eq!(v["context"], "release PR 已合并");
    assert!(v.get("dispatch_mode").is_none(), "got: {v}");
    assert_eq!(
        chat_finished_reason(&events),
        "stop",
        "create 回合应正常 stop 收尾"
    );
}

// ─── 快速决策层(2026-09-22,Phase 1-b):瘦身回合 ────────────────────────────

/// 瘦身回合:入口路由判定「不需要工具」后,`run_chat_loop(light_prompt =
/// true)` 必须以空工具表(模型视角 tools: [])+ 轻量 system prompt 发起
/// 唯一一次请求,正常 chat_finished("stop") 收尾。
#[tokio::test]
async fn slim_turn_sends_no_tools_and_light_prompt() {
    let client = Arc::new(ScriptedLlmClient::new(vec![vec![
        text_event("m1", "直接回答,无需工具"),
        finish_event("m1", FinishReason::Stop),
    ]]));

    // 瘦身回合 = 空 registry + 空 tool_defs(调用方 llm_commands 的 slim
    // 分支就是这么构造的)。
    let registry = crate::llm::tool_registry::ToolRegistry::new();
    let tool_defs = registry.definitions(Locale::ZhCn);

    let conversations = ConversationStore::new();
    let conversation_id = conversations.create().await;

    let sink = Arc::new(RecordingSink::new());
    let sink_arc: Arc<dyn LlmEventSink> = sink.clone();
    let emitter = crate::llm::events::LlmEventEmitter::new();
    let batch_handle = Arc::new(watch::channel(false).0);
    let abort_flags: Arc<Mutex<std::collections::HashMap<String, Arc<watch::Sender<bool>>>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let my_sender = Arc::new(watch::channel(false).0);
    let debug_turn_indexes: Arc<tokio::sync::Mutex<std::collections::HashMap<String, u64>>> =
        Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (_abort_tx, abort_rx) = watch::channel(false);

    run_chat_loop(
        sink_arc,
        client.clone(),
        conversations,
        registry,
        conversation_id,
        vec![],
        tool_defs,
        "test-model".into(),
        None,
        false, // thinking_enabled
        abort_rx,
        emitter,
        batch_handle,
        abort_flags,
        my_sender,
        String::new(), // chat_session_id
        false,         // debug_capture
        String::new(), // base_url
        String::new(), // trusted_root
        Locale::ZhCn,  // 轻量 prompt 的中文锚点(「本轮没有可用工具」)
        None,          // debug_turn_index
        debug_turn_indexes,
        None,  // max_context_messages
        true,  // light_prompt —— 本测试的主角
        false, // host_turn
        false, // must_reply
        None,  // usage_meter
        None,  // shared_memory
    )
    .await;

    let requests = client.take_requests();
    assert_eq!(
        requests.len(),
        1,
        "瘦身回合应恰好一次请求,实际 {}",
        requests.len()
    );
    let req = &requests[0];
    assert!(
        req.tools.is_empty(),
        "瘦身回合 tools 必须为空,实际 {:?}",
        req.tools.iter().map(|t| &t.name).collect::<Vec<_>>()
    );
    let sys = req.messages.first().expect("request must have messages");
    assert_eq!(sys.role, Role::System, "messages[0] 必须是 system prompt");
    assert!(
        sys.content.contains("本轮没有可用工具"),
        "轻量 prompt 必须含「本轮没有可用工具」锚点"
    );
    assert!(
        !sys.content.contains("run_shell"),
        "轻量 prompt 不得含完整 prompt 的工具清单(run_shell)"
    );
    assert_eq!(
        chat_finished_reason(&sink.snapshot()),
        "stop",
        "瘦身回合应正常 stop 收尾"
    );
}

/// v2.4.2(2026-09-25):模型调了注册表里不存在的工具时(瘦身回合空注册表
/// 凭历史惯性发工具调用 / 幻觉工具名同款 NotFound 路径),喂回模型的
/// role=Tool 消息必须是明确的 [HOST_TOOL_NOT_FOUND] 说明,而不是空串 ——
/// 空串会让模型误判「工具暂时异常」盲重试到回合上限(生产事故:v2.4.1
/// 用户回合被入口路由误判瘦身,terminal_read / agent_report 连续
/// tool not found,模型却以为「返回空」)。
#[tokio::test]
async fn tool_not_found_feeds_back_explicit_unavailable_message() {
    let responses = vec![
        // Response 1:调用注册表里不存在的工具(registry 只有 test_tool)
        vec![
            tool_event(
                "m1",
                "tc1",
                "terminal_read",
                serde_json::json!({"tab_id": "t1"}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        // Response 2:模型收到不可用说明后收敛为纯文本
        vec![
            text_event("m2", "好的,直接文字回答"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let initial = vec![Message {
        turn_identity: None,
        images: vec![],
        id: "m_user".into(),
        role: Role::User,
        content: "1".into(),
        tool_call_id: None,
        tool_calls: None,
        reasoning: None,
        created_at: 0,
    }];

    let (_sink, _conversations, requests) = run_once(responses, initial).await;

    assert_eq!(
        requests.len(),
        2,
        "tool 调用后应有第二次请求,实际 {}",
        requests.len()
    );
    let req2 = &requests[1];
    let tool_messages: Vec<&Message> = req2
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    assert!(
        !tool_messages.is_empty(),
        "request 2 must have at least one role=Tool message"
    );
    let has_not_found_block = tool_messages.iter().any(|m| {
        m.content.contains("[HOST_TOOL_NOT_FOUND]")
            && m.content.contains("terminal_read")
            && m.content.contains("not available in this turn")
    });
    assert!(
        has_not_found_block,
        "role=Tool content must contain [HOST_TOOL_NOT_FOUND] block naming the tool.\nGot: {:?}",
        tool_messages.iter().map(|m| &m.content).collect::<Vec<_>>()
    );
}

/// 自动 Coding 汇报即使被模型诱导也不能经任务、Agent 或 PTY 工具产生写入。
/// 使用真实 TaskQueue/TaskList/AgentManage 与计数 starter/terminal_write；
/// 注册后按生产同款白名单 retain，再驱动完整 agent loop。
#[tokio::test]
async fn read_only_report_rejects_mutation_tools_without_side_effects() {
    use crate::llm::tool_registry::{ToolRegistry, DESKTOP_READ_ONLY_REPORT_TOOLS};
    use crate::llm::tools::agent_manage::{AgentActionKind, AgentActionStarter, AgentManageTool};
    use crate::llm::tools::task_list::TaskListTool;
    use crate::llm::tools::task_queue::TaskQueueTool;

    struct CountingStarter(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait]
    impl AgentActionStarter for CountingStarter {
        async fn start(&self, _agent_id: &str, _kind: AgentActionKind) -> Result<(), String> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    let starter_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let write_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let conversations = ConversationStore::new();
    let conversation_id = conversations.create().await;
    let sink = Arc::new(RecordingSink::new());
    let sink_arc: Arc<dyn LlmEventSink> = sink.clone();
    let mut registry = ToolRegistry::new();
    for name in DESKTOP_READ_ONLY_REPORT_TOOLS {
        registry.register(Arc::new(StubTerminalTool {
            tool_name: name,
            executions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }));
    }
    // shell 执行面:2026-11-04(#172)起只读汇报不得保留 run_shell。
    registry.register(Arc::new(StubTerminalTool {
        tool_name: "run_shell",
        executions: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    }));
    registry.register(Arc::new(StubTerminalTool {
        tool_name: "terminal_write",
        executions: write_calls.clone(),
    }));
    registry.register(Arc::new(TaskQueueTool {
        queue: vec![],
        queue_item_ids: vec![],
        sink: sink_arc.clone(),
        conversation_id: conversation_id.clone(),
        coordination: None,
        source_trigger_id: None,
        local_tabs: None,
        state_registry: None,
        remote_bridge: None,
        strict_scrub: false,
    }));
    registry.register(Arc::new(TaskListTool {
        tasks: vec![],
        sink: Some(sink_arc.clone()),
        conversation_id: conversation_id.clone(),
    }));
    registry.register(Arc::new(AgentManageTool {
        catalog_dir: None,
        bundle_dirs: Some(vec![]),
        toolchain_probe: None,
        scrub_level: Arc::new(Mutex::new(crate::llm::scrub::ScrubLevel::Strict)),
        starter: Arc::new(CountingStarter(starter_calls.clone())),
    }));
    registry.retain_only(DESKTOP_READ_ONLY_REPORT_TOOLS);
    let tool_defs = registry.definitions(Locale::En);
    for forbidden in [
        "task_queue",
        "task_list",
        "agent_manage",
        "terminal_write",
        "run_shell",
    ] {
        assert!(registry.get(forbidden).is_none(), "{forbidden} 不得注册");
        assert!(
            tool_defs.iter().all(|def| def.name != forbidden),
            "{forbidden} 不得出现在模型工具表"
        );
    }

    let calls = [
        (
            "task_queue",
            serde_json::json!({"action":"dispatch","item_id":"todo-1"}),
        ),
        (
            "task_list",
            serde_json::json!({"action":"create","title":"forged"}),
        ),
        (
            "agent_manage",
            serde_json::json!({"action":"update","agent_id":"codex"}),
        ),
        (
            "terminal_write",
            serde_json::json!({"tab_id":"pane-1","data":"forged\n"}),
        ),
        (
            "run_shell",
            serde_json::json!({"command":"npm install left-pad"}),
        ),
    ];
    let mut responses = Vec::new();
    for (index, (name, args)) in calls.into_iter().enumerate() {
        responses.push(vec![
            tool_event(&format!("m{index}"), &format!("tc{index}"), name, args),
            finish_event(&format!("m{index}"), FinishReason::ToolCalls),
        ]);
    }
    responses.push(vec![
        text_event("final", "done"),
        finish_event("final", FinishReason::Stop),
    ]);
    let client = Arc::new(ScriptedLlmClient::new(responses));
    let emitter = crate::llm::events::LlmEventEmitter::new();
    let batch_handle = Arc::new(watch::channel(false).0);
    let abort_flags: Arc<Mutex<std::collections::HashMap<String, Arc<watch::Sender<bool>>>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let my_sender = Arc::new(watch::channel(false).0);
    let debug_turn_indexes: Arc<Mutex<std::collections::HashMap<String, u64>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let (_abort_tx, abort_rx) = watch::channel(false);
    run_chat_loop(
        sink_arc,
        client.clone(),
        conversations,
        registry,
        conversation_id,
        vec![],
        tool_defs,
        "test-model".into(),
        None,
        false,
        abort_rx,
        emitter,
        batch_handle,
        abort_flags,
        my_sender,
        String::new(),
        false,
        String::new(),
        String::new(),
        Locale::En,
        None,
        debug_turn_indexes,
        None,
        false,
        false,
        false,
        None,
        None, // shared_memory
    )
    .await;

    let events = sink.snapshot();
    for (index, name) in [
        "task_queue",
        "task_list",
        "agent_manage",
        "terminal_write",
        "run_shell",
    ]
    .into_iter()
    .enumerate()
    {
        let call_id = format!("tc{index}");
        assert!(
            events.iter().any(|event| matches!(event,
                LlmEvent::ToolCallCompleted { tool_call_id, error: Some(_), stage, .. }
                    if tool_call_id == &call_id && stage == "not_found"
            )),
            "{name} 必须以工具不存在收尾"
        );
    }
    assert!(
        !events.iter().any(|event| matches!(
            event,
            LlmEvent::QueueMutationRequested { .. }
                | LlmEvent::TaskMutationRequested { .. }
                | LlmEvent::ScheduleChangeRequested { .. }
                | LlmEvent::TuiControlGrantRequested { .. }
        )),
        "只读回合不得发出任何变更/写入授权事件"
    );
    assert_eq!(starter_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(write_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let requests = client.take_requests();
    assert_eq!(requests.len(), 6);
    for name in [
        "task_queue",
        "task_list",
        "agent_manage",
        "terminal_write",
        "run_shell",
    ] {
        assert!(
            requests
                .iter()
                .skip(1)
                .flat_map(|request| &request.messages)
                .filter(|message| message.role == Role::Tool)
                .any(|message| message.content.contains("[HOST_TOOL_NOT_FOUND]")
                    && message.content.contains(name)),
            "{name} 必须收到明确的不可用反馈"
        );
    }
}

/// 2026-09-29:工具内资源不存在(TargetNotFound,如 tab 已关闭导致
/// 滚动日志缺失)必须与 registry miss(NotFound)分流 —— stage 是
/// "target_not_found"(IM 侧显示「目标不存在(可能已关闭)」而不是
/// 误报「工具不存在」),喂回模型的 role=Tool 消息保留工具自撰的
/// 指引文案(「改用 terminal_read」),不再是 [HOST_TOOL_NOT_FOUND]
/// 的「工具不可用、不要重试」。
#[tokio::test]
async fn target_not_found_feeds_back_tool_message_and_distinct_stage() {
    let responses = vec![
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"fail_with": "target_not_found"}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        vec![
            text_event("m2", "那个 tab 已关闭"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, _conversations, requests) = run_once(responses, one_user_message()).await;

    // stage / err_info:target_not_found,message 直出工具自撰文案(无
    // Display 前缀 "target not found: ")。
    let events = sink.snapshot();
    let (err, stage) = events
        .iter()
        .find_map(|e| match e {
            LlmEvent::ToolCallCompleted { error, stage, .. } => {
                Some((error.clone(), stage.clone()))
            }
            _ => None,
        })
        .expect("expected a ToolCallCompleted event");
    assert_eq!(stage, "target_not_found", "stage 必须与 not_found 分流");
    let err = err.expect("target_not_found must surface as tool error");
    assert_eq!(err.code, "target_not_found");
    assert!(
        err.message.contains("暂无滚动日志"),
        "err_info.message 保留工具自撰文案: {}",
        err.message
    );
    assert!(
        !err.message.contains("target not found:"),
        "toast 文案不得带英文 Display 前缀: {}",
        err.message
    );

    // 喂回模型:[HOST_TARGET_NOT_FOUND] + 工具自撰指引,不是
    // [HOST_TOOL_NOT_FOUND] 的「工具不可用」。
    let req2 = &requests[1];
    let tool_messages: Vec<&Message> = req2
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    let has_target_block = tool_messages.iter().any(|m| {
        m.content.contains("[HOST_TARGET_NOT_FOUND]")
            && m.content.contains("暂无滚动日志")
            && m.content.contains("terminal_read")
            && !m.content.contains("[HOST_TOOL_NOT_FOUND]")
    });
    assert!(
        has_target_block,
        "role=Tool content must carry [HOST_TARGET_NOT_FOUND] + tool's own guidance.\nGot: {:?}",
        tool_messages.iter().map(|m| &m.content).collect::<Vec<_>>()
    );
}

/// 2026-09-29:Execution / InvalidArgs 失败同样喂回原因(此前一律空
/// 串,模型只能盲重试或对用户说「不知道为何失败」)。
#[tokio::test]
async fn execution_error_feeds_back_reason() {
    let responses = vec![
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"fail_with": "generic_exec"}),
            ),
            finish_event("m1", FinishReason::ToolCalls),
        ],
        vec![
            text_event("m2", "done"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (_sink, _conversations, requests) = run_once(responses, one_user_message()).await;
    let req2 = &requests[1];
    let tool_messages: Vec<&Message> = req2
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .collect();
    let has_error_block = tool_messages.iter().any(|m| {
        m.content.contains("[HOST_TOOL_ERROR]") && m.content.contains("command not found")
    });
    assert!(
        has_error_block,
        "Execution failure must feed the reason back to the model.\nGot: {:?}",
        tool_messages.iter().map(|m| &m.content).collect::<Vec<_>>()
    );
}

// ─── 2026-09-29 host 回合静默协议(P0,spec §1.2/§5)──────────────────────────
//
// host 自动回合(host_turn=true)中模型整条回复只输出 `[silent]` 时:
// sink 零 TextDelta(前端无气泡),AssistantFinished / ChatFinished 照常
// (回合状态正常收尾),conversation 照常持久化该 assistant 消息(后续
// 轮次模型能看到自己保持了沉默)。偏离 sentinel 前缀立即 flush 恢复实时
// 流式;非 host 回合输出 `[silent]` 不特殊处理(fail-open 可见)。

/// 收集全部 TextDelta 的拼接文本(按事件顺序)。
fn collected_text(events: &[LlmEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn host_turn_silent_sentinel_emits_no_text_but_finishes_normally() {
    // 分delta 流式吐出(覆盖「前缀 defer」路径,不是一次性整段)。
    let responses = vec![vec![
        text_event("m1", "[sil"),
        text_event("m1", "ent]"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, conversations, _reqs) = run_once_host(responses, one_user_message()).await;
    let events = sink.snapshot();

    assert_eq!(
        collected_text(&events),
        "",
        "host 回合纯 sentinel 不得 emit 任何 text_delta,got: {:?}",
        events
    );
    // AssistantFinished / ChatFinished 照常(前端回合状态正常收尾)。
    assert!(
        events
            .iter()
            .any(|e| matches!(e, LlmEvent::AssistantFinished { .. })),
        "silent 回合也必须 emit AssistantFinished,got: {:?}",
        events
    );
    assert_eq!(chat_finished_reason(&events), "stop");
    // conversation 照常持久化 sentinel 原文(后续轮次模型能看到自己
    // 保持了沉默,强化模式)。
    let metas = conversations.list().await;
    let msgs = conversations.messages(&metas[0].id).await;
    let assistant = msgs
        .iter()
        .find(|m| m.role == Role::Assistant)
        .expect("silent 回合的 assistant 消息必须持久化");
    assert_eq!(assistant.content, "[silent]");
}

#[tokio::test]
async fn host_turn_sentinel_prefix_then_extra_text_streams_full_text() {
    // 「[silent] 外加内容」:一旦偏离 sentinel 前缀,立刻 flush 已攒
    // 全文并恢复实时流式 —— 全文(含 sentinel 前缀本身)正常 emit。
    let responses = vec![vec![
        text_event("m1", "[sil"),
        text_event("m1", "ent] 态势有变化:审批卡已回答"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, _conversations, _reqs) = run_once_host(responses, one_user_message()).await;
    let text = collected_text(&sink.snapshot());
    assert_eq!(
        text, "[silent] 态势有变化:审批卡已回答",
        "偏离前缀后已攒内容必须完整 flush(含前缀),不得丢字"
    );
}

#[tokio::test]
async fn non_host_turn_sentinel_is_plain_text() {
    // 用户消息回合(host_turn=false)输出 [silent]:不特殊处理,按普通
    // 文本显示(fail-open —— 模型违规可见,不静默吞掉)。
    let responses = vec![vec![
        text_event("m1", "[silent]"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, _conversations, _reqs) = run_once(responses, one_user_message()).await;
    assert_eq!(
        collected_text(&sink.snapshot()),
        "[silent]",
        "非 host 回合的 sentinel 必须按普通文本 emit"
    );
}

#[tokio::test]
async fn host_turn_sentinel_with_trailing_whitespace_stays_silent() {
    // 契约允许前后空白:部分 provider 会在结尾补 \n。尾空白不是「偏离
    // 前缀」——必须留在 defer 里,整段抑制,不得 flush 出半截 sentinel。
    let responses = vec![vec![
        text_event("m1", "[silent]"),
        text_event("m1", "\n"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, _conversations, _reqs) = run_once_host(responses, one_user_message()).await;
    assert_eq!(
        collected_text(&sink.snapshot()),
        "",
        "sentinel + 尾空白同样不得 emit 任何 text_delta"
    );
    // 尾空白后再来真文本 → 仍是偏离,全文(含 sentinel 与空白)正常 emit。
    let responses = vec![vec![
        text_event("m1", "[silent]\n"),
        text_event("m1", "补充:有变化"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, _conversations, _reqs) = run_once_host(responses, one_user_message()).await;
    assert_eq!(
        collected_text(&sink.snapshot()),
        "[silent]\n补充:有变化",
        "尾空白之后的真文本必须触发完整 flush,不得丢字"
    );
}

// ─── 2026-09-29 复审 #3:must_reply 纠偏重试 ────────────────────────────────
//
// must_reply=true 的 host 回合(时机询问 / 手动汇报 / 定时触发 / IM 合成
// 回合)确认静默后,注入一次 MUST_REPLY_NUDGE 重试;重试仍静默则接受
// (有界一次)。defer/抑制机制照常武装(半截 sentinel 碎片不上屏)。

/// 断言请求里的最后一条 user 消息是 nudge(EN 文案,测试驱动 locale=En)。
fn last_user_message_is_nudge(req: &ChatRequest) -> bool {
    req.messages.last().is_some_and(|m| {
        m.role == Role::User && m.content == crate::llm::agent::MUST_REPLY_NUDGE_EN
    })
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // HOME_ENV_LOCK 跨 await 持有是刻意的(process-global env 串行化)
async fn must_reply_silent_retries_once_with_nudge_then_accepts_silence() {
    // 两次都回 [silent]:第一次确认静默 → 注入 nudge 重试;第二次仍静默
    // → 接受(must_reply_retried 兜底,不无限循环)。全程零 text_delta。
    // 2026-09-29 复审第二轮 #5:接受静默路径会落 warn 级 app_log(写真实
    // ~/.kaya/logs)—— 用共享 HOME_ENV_LOCK + HomeGuard 重定向隔离,
    // 不污染开发机真实日志(HomeGuard 定义在下方「复审第二轮」节)。
    use crate::history::io::HOME_ENV_LOCK;
    let _guard = HOME_ENV_LOCK.lock();
    let (_home, _tmp) = HomeGuard::redirect();
    let responses = vec![
        vec![
            text_event("m1", "[silent]"),
            finish_event("m1", FinishReason::Stop),
        ],
        vec![
            text_event("m2", "[silent]"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, conversations, reqs) = run_once_host_must_reply(responses, one_user_message()).await;
    let events = sink.snapshot();
    assert_eq!(
        collected_text(&events),
        "",
        "must_reply 重试仍静默时零 text_delta,got: {:?}",
        events
    );
    assert_eq!(reqs.len(), 2, "确认静默后必须恰好重试一次");
    assert!(
        last_user_message_is_nudge(&reqs[1]),
        "第二次请求末尾必须是纠偏 nudge: {:?}",
        reqs[1].messages.last()
    );
    assert_eq!(chat_finished_reason(&events), "stop");
    // conversation 里应有两条 [silent] assistant + 一条 nudge user。
    let metas = conversations.list().await;
    let msgs = conversations.messages(&metas[0].id).await;
    let silents = msgs
        .iter()
        .filter(|m| m.role == Role::Assistant && m.content == "[silent]")
        .count();
    assert_eq!(silents, 2, "两次静默的 assistant 消息都照常持久化");
    assert!(
        msgs.iter()
            .any(|m| m.role == Role::User && m.content.contains("visible reply")),
        "nudge 必须落盘: {:?}",
        msgs.iter().map(|m| &m.content).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn must_reply_silent_then_real_text_streams_on_retry() {
    // 第一次静默 → nudge 重试 → 第二次正常作答:只有重试的正文上屏
    // (第一次的 sentinel 被抑制),请求数 = 2。
    let responses = vec![
        vec![
            text_event("m1", "[silent]"),
            finish_event("m1", FinishReason::Stop),
        ],
        vec![
            text_event("m2", "这是"),
            text_event("m2", "汇报"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, _conversations, reqs) =
        run_once_host_must_reply(responses, one_user_message()).await;
    assert_eq!(reqs.len(), 2);
    assert!(last_user_message_is_nudge(&reqs[1]));
    assert_eq!(
        collected_text(&sink.snapshot()),
        "这是汇报",
        "重试的正文必须正常流式上屏,且不带第一次的 sentinel"
    );
}

#[tokio::test]
async fn must_reply_real_text_directly_does_not_nudge() {
    // must_reply 回合直接作答:不触发 nudge,单请求,正文照常。
    let responses = vec![vec![
        text_event("m1", "直接回答"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, _conversations, reqs) =
        run_once_host_must_reply(responses, one_user_message()).await;
    assert_eq!(reqs.len(), 1, "直接作答不得触发纠偏重试");
    assert_eq!(collected_text(&sink.snapshot()), "直接回答");
}

// ─── 2026-09-29 复审第二轮 #1/#5 ───────────────────────────────────────────

/// HOME/USERPROFILE 重定向守卫(复审第二轮 #5):must_reply 接受静默的
/// warn app_log 写真实 ~/.kaya/logs(HOME 解析),命中的测试必须重定向
/// 隔离,不污染开发机真实日志。配套锁 = 跨模块共享的
/// `crate::history::io::HOME_ENV_LOCK`(与 inbound.rs TestHomeGuard /
/// history::io HomeGuard 同一锁,防并行互踩);Drop 恢复,断言 panic
/// 展开也不泄漏。
struct HomeGuard {
    previous_home: Option<String>,
    previous_userprofile: Option<String>,
}

impl HomeGuard {
    /// 调用前必须持有 HOME_ENV_LOCK。返回 (guard, tempdir)。
    fn redirect() -> (Self, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let g = Self {
            previous_home: std::env::var("HOME").ok(),
            previous_userprofile: std::env::var("USERPROFILE").ok(),
        };
        // Windows 上 get_home_dir 是 USERPROFILE 优先,双钉。
        std::env::set_var("HOME", tmp.path());
        std::env::set_var("USERPROFILE", tmp.path());
        (g, tmp)
    }

    /// 经统一入口读当前测试 HOME 分区的 app_log 内容(供断言)。
    fn app_log_content(_dir: &std::path::Path) -> String {
        let logs_dir = crate::app_log::io::app_log_dir();
        std::fs::read_dir(&logs_dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        match &self.previous_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match &self.previous_userprofile {
            Some(v) => std::env::set_var("USERPROFILE", v),
            None => std::env::remove_var("USERPROFILE"),
        }
    }
}

#[tokio::test]
async fn host_turn_stream_ending_on_sentinel_prefix_fails_open() {
    // (#1)流在 sentinel 的严格前缀上结束(finish_reason=Stop,非 Length
    // 不触发 length-retry):defer 已武装但永远等不到偏离 —— 碎片必须
    // fail-open 上屏,不得静默吞掉(修复前:零 text_delta 且
    // silent_confirmed=false,文本凭空消失)。
    let responses = vec![vec![
        text_event("m1", "[sil"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, _conversations, _reqs) = run_once_host(responses, one_user_message()).await;
    let events = sink.snapshot();
    assert_eq!(
        collected_text(&events),
        "[sil",
        "流末停在 sentinel 前缀的碎片必须 fail-open 上屏: {:?}",
        events
    );
    assert_eq!(chat_finished_reason(&events), "stop");
}

#[tokio::test]
async fn host_turn_sentinel_prefix_with_dangling_think_tail_flushes_once() {
    // (2026-09-29 复审第三轮 #1)sentinel 前缀内容 + 流末滞留的 think
    // 标签碎片:`[silent]<th` —— think 剥除器把 `<th`(≤7 字符的标签
    // 真前缀)滞留到流末 finish() 才放出,此时 silent_defer 已武装。
    // 修复前:滞留碎片绕过 defer 判定直接直播(`<th` 上屏),流末 flush
    // 又整段放出 `[silent]<th` —— 碎片重复、sentinel 泄漏。修复后:
    // 碎片同样 defer,全文恰好 emit 一次。
    // 注意这是 fail-open 方向:内容 trim 后不是纯 sentinel(`<th` 尾巴
    // 让 `trim() == SILENT_REPLY` 不成立),本来就该上屏,只是必须只
    // 上一次。「纯 [silent] + 滞留碎片仍确认静默」的形态不存在 ——
    // 尾巴非空即偏离 sentinel,无此用例可写。
    let responses = vec![vec![
        text_event("m1", "[silent]<th"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, _conversations, _reqs) = run_once_host(responses, one_user_message()).await;
    let events = sink.snapshot();
    let deltas: Vec<&String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta { delta, .. } => Some(delta),
            _ => None,
        })
        .collect();
    assert_eq!(
        deltas.len(),
        1,
        "全文必须恰好 emit 一次(滞留碎片不得先漏出): {deltas:?}"
    );
    assert_eq!(
        deltas[0].as_str(),
        "[silent]<th",
        "唯一一次 emit 必须是整段全文: {deltas:?}"
    );
    assert_eq!(chat_finished_reason(&events), "stop");
}

#[tokio::test]
async fn must_reply_partial_sentinel_prefix_emits_text_without_nudge() {
    // (#1 的 must_reply 变体)半截前缀不是确认静默(silent_confirmed=
    // false):碎片上屏,且不触发纠偏 nudge 重试(单请求)。
    let responses = vec![vec![
        text_event("m1", "[sil"),
        finish_event("m1", FinishReason::Stop),
    ]];
    let (sink, _conversations, reqs) =
        run_once_host_must_reply(responses, one_user_message()).await;
    assert_eq!(collected_text(&sink.snapshot()), "[sil");
    assert_eq!(reqs.len(), 1, "非确认静默不得触发纠偏重试");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // HOME_ENV_LOCK 跨 await 持有是刻意的(process-global env 串行化)
async fn must_reply_double_silent_writes_warn_app_log() {
    // (#5)纠偏重试仍静默 = 接受静默:用户永久看不到这次提问(时机
    // 询问 askedAt 每条 pending 只问一次),必须落一条 warn 级 app_log
    // 兜底观测。
    use crate::history::io::HOME_ENV_LOCK;
    let _guard = HOME_ENV_LOCK.lock();
    let (_home, tmp) = HomeGuard::redirect();

    let responses = vec![
        vec![
            text_event("m1", "[silent]"),
            finish_event("m1", FinishReason::Stop),
        ],
        vec![
            text_event("m2", "[silent]"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, _conversations, reqs) =
        run_once_host_must_reply(responses, one_user_message()).await;
    assert_eq!(reqs.len(), 2, "确认静默后恰好重试一次");
    assert_eq!(collected_text(&sink.snapshot()), "");
    // app_log 落盘:tag must_reply_double_silent + warn 级。
    let content = HomeGuard::app_log_content(tmp.path());
    assert!(
        content.contains("must_reply_double_silent") && content.contains("\"warn\""),
        "接受静默必须落 warn 级 app_log: {content}"
    );
}

// ─── 2026-09-29 复审 #9:P0 测试缺口补全 ────────────────────────────────────

#[tokio::test]
async fn abort_mid_silent_defer_flushes_nothing() {
    // (a) abort 落在静默 defer 中途:脚本先吐半截 sentinel("[sil")后
    // 流悬挂,此时 defer 已武装但未确认;abort 到达 → 不得 flush 任何
    // text_delta(与 DSML deferral 的 abort 语义一致;abort 路径在
    // append 之前 return,assistant 消息本就不落盘)。
    let client = Arc::new(ScriptedLlmClient::new_mixed(vec![
        ScriptedResponse::EventsThenHang(vec![text_event("m1", "[sil")]),
    ]));
    let (handle, abort_tx, sink) = spawn_loop_with_abort_host(client, true).await;
    // 等第一个 delta 被消费(defer 武装)再 abort:spin 等 sink 空闲无
    // 意义(defer 本就不 emit),直接给事件循环一个短窗口即可。
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    abort_tx.send(true).unwrap();
    handle.await.unwrap();
    let events = sink.snapshot();
    assert_eq!(
        collected_text(&events),
        "",
        "abort 落在 defer 中途不得 flush 半截 sentinel: {:?}",
        events
    );
    assert_eq!(chat_finished_reason(&events), "aborted");
}

#[tokio::test]
async fn silent_reply_in_forced_final_synthesis_stays_silent() {
    // (b) final 综合轮(12 次工具调用触顶 → force_final,下一请求
    // tools=[])里回 [silent]:text_is_empty 为 false(非空 sentinel),
    // 走「Non-empty text in final mode → normal stop」,text_delta
    // 全程被抑制,chat_finished 正常 stop。
    let mut first = Vec::new();
    for i in 0..12 {
        first.push(tool_event(
            "m1",
            &format!("tc{i}"),
            "test_tool",
            serde_json::json!({}),
        ));
    }
    first.push(finish_event("m1", FinishReason::Stop));
    let responses = vec![
        first,
        vec![
            text_event("m2", "[silent]"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, _conversations, reqs) = run_once_host(responses, one_user_message()).await;
    let events = sink.snapshot();
    assert!(reqs.len() >= 2, "12 次工具调用后必须还有一轮 final 请求");
    let final_req = reqs.last().unwrap();
    assert!(
        final_req.tools.is_empty(),
        "最后一轮必须是强制无 tools 的 final 综合请求"
    );
    assert_eq!(
        collected_text(&events),
        "",
        "final 综合轮的 [silent] 同样不得 emit 任何 text_delta"
    );
    assert_eq!(chat_finished_reason(&events), "stop");
}

#[tokio::test]
async fn sentinel_with_tool_calls_suppresses_text_but_executes_tools() {
    // (c) 同一响应里 sentinel 文本 + 工具调用:文本被抑制,工具照常
    // 执行(ToolCallStarted/Completed 照发 —— 「做了什么」是真信息),
    // 下一迭代的正常答复流式上屏(defer 状态逐迭代重置,不残留)。
    let responses = vec![
        vec![
            text_event("m1", "[silent]"),
            tool_event("m1", "tc1", "test_tool", serde_json::json!({})),
            finish_event("m1", FinishReason::Stop),
        ],
        vec![
            text_event("m2", "已完成处理"),
            finish_event("m2", FinishReason::Stop),
        ],
    ];
    let (sink, conversations, _reqs) = run_once_host(responses, one_user_message()).await;
    let events = sink.snapshot();
    assert_eq!(
        collected_text(&events),
        "已完成处理",
        "sentinel 文本被抑制、下一迭代正文正常: {:?}",
        events
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, LlmEvent::ToolCallStarted { .. })),
        "工具调用事件不受静默抑制影响"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, LlmEvent::ToolCallCompleted { .. })),
        "工具必须照常执行完成"
    );
    // 第一迭代的 assistant 消息持久化为 [silent] + tool_calls。
    let metas = conversations.list().await;
    let msgs = conversations.messages(&metas[0].id).await;
    let silent_with_tools = msgs.iter().any(|m| {
        m.role == Role::Assistant
            && m.content == "[silent]"
            && m.tool_calls.as_ref().is_some_and(|t| !t.is_empty())
    });
    assert!(
        silent_with_tools,
        "sentinel + 工具调用的 assistant 消息必须照常持久化"
    );
}

// ─── 用量记账接线(2026-10-21,spec §3.2c/§3.6)─────────────────────────────
//
// 接线级回归锁:Finish.usage → UsageMeter.record_usage → 记账 sink。
// 判据是**字段级**而非 `usage.is_some()`:上游没给用量时形态是
// `Some(Usage{三字段全 None})`(Task 1 的 rig 映射口径),不得记账
// (不造数)。

/// Finish 带 usage → 恰好一条用量事件,字段与 meter 身份四元组一致。
#[tokio::test]
async fn finish_with_usage_records_via_meter() {
    let spy = Arc::new(SpyUsageRecorder::new());
    let meter = spy_meter(&spy, "chat", "chat", "p_test", "m-x");

    let client = Arc::new(ScriptedLlmClient::new(vec![vec![
        text_event("m1", "好的"),
        finish_event_with_usage(
            "m1",
            FinishReason::Stop,
            crate::llm::types::Usage {
                prompt_tokens: Some(9),
                completion_tokens: Some(4),
                total_tokens: Some(13),
            },
        ),
    ]]));

    let (_sink, _conversations) =
        run_with_client_opts_and_meter(client, vec![], None, false, false, false, Some(meter))
            .await;

    let events = spy.events();
    assert_eq!(events.len(), 1, "恰好一条用量事件,实际 {:?}", events);
    let ev = &events[0];
    assert_eq!(ev.source, "chat");
    assert_eq!(ev.agent, "chat");
    assert_eq!(ev.provider_id, "p_test");
    assert_eq!(ev.model_id, "m-x");
    assert_eq!(ev.prompt_tokens, Some(9));
    assert_eq!(ev.completion_tokens, Some(4));
    assert_eq!(ev.total_tokens, Some(13));
}

/// 上游没给用量(Finish 带 `Some(Usage{三字段全 None})`)→ 一条都不记
/// (不造数;消费侧不得拿 `usage.is_some()` 当判据)。
#[tokio::test]
async fn finish_with_empty_usage_records_nothing() {
    let spy = Arc::new(SpyUsageRecorder::new());
    let meter = spy_meter(&spy, "chat", "chat", "p_test", "m-x");

    let client = Arc::new(ScriptedLlmClient::new(vec![vec![
        text_event("m1", "好的"),
        finish_event_with_usage(
            "m1",
            FinishReason::Stop,
            crate::llm::types::Usage {
                prompt_tokens: None,
                completion_tokens: None,
                total_tokens: None,
            },
        ),
    ]]));

    let (_sink, _conversations) =
        run_with_client_opts_and_meter(client, vec![], None, false, false, false, Some(meter))
            .await;

    assert!(
        spy.events().is_empty(),
        "上游没给用量时不得记账,实际 {:?}",
        spy.events()
    );
}

/// Finish 不带 usage(中止回合 / 老上游)→ 不记。
#[tokio::test]
async fn finish_without_usage_records_nothing() {
    let spy = Arc::new(SpyUsageRecorder::new());
    let meter = spy_meter(&spy, "chat", "chat", "p_test", "m-x");

    let client = Arc::new(ScriptedLlmClient::new(vec![vec![
        text_event("m1", "好的"),
        finish_event("m1", FinishReason::Stop),
    ]]));

    let (_sink, _conversations) =
        run_with_client_opts_and_meter(client, vec![], None, false, false, false, Some(meter))
            .await;

    assert!(
        spy.events().is_empty(),
        "无 usage 的 Finish 不得记账,实际 {:?}",
        spy.events()
    );
}

/// 逐 LLM 请求记账(spec §3.2c):工具循环里的两次 provider 请求各记
/// 一条 —— 不是「一回合记一条」。
#[tokio::test]
async fn each_provider_request_records_one_usage_event() {
    let spy = Arc::new(SpyUsageRecorder::new());
    let meter = spy_meter(&spy, "chat", "chat", "p_test", "m-x");

    let client = Arc::new(ScriptedLlmClient::new(vec![
        // 第 1 次请求:工具调用 + 带 usage 的 Finish。
        vec![
            tool_event(
                "m1",
                "tc1",
                "test_tool",
                serde_json::json!({"should_deny": false}),
            ),
            finish_event_with_usage(
                "m1",
                FinishReason::ToolCalls,
                crate::llm::types::Usage {
                    prompt_tokens: Some(10),
                    completion_tokens: Some(1),
                    total_tokens: Some(11),
                },
            ),
        ],
        // 第 2 次请求:文本 + 带 usage 的 Finish。
        vec![
            text_event("m2", "done"),
            finish_event_with_usage(
                "m2",
                FinishReason::Stop,
                crate::llm::types::Usage {
                    prompt_tokens: Some(20),
                    completion_tokens: Some(2),
                    total_tokens: Some(22),
                },
            ),
        ],
    ]));

    let (_sink, _conversations) =
        run_with_client_opts_and_meter(client, vec![], None, false, false, false, Some(meter))
            .await;

    let events = spy.events();
    assert_eq!(events.len(), 2, "逐请求记账:实际 {:?}", events);
    assert_eq!(events[0].prompt_tokens, Some(10));
    assert_eq!(events[1].prompt_tokens, Some(20));
    // 身份四元组两轮一致(同一回合同一个 meter)。
    for ev in &events {
        assert_eq!(ev.source, "chat");
        assert_eq!(ev.agent, "chat");
        assert_eq!(ev.provider_id, "p_test");
        assert_eq!(ev.model_id, "m-x");
    }
}

/// 不装配 meter(None)→ 回合照常跑完(不因缺记账上下文而失败)。
///
/// 用例名只承诺「回合仍收尾」这一半:meter 为 None 时根本没有
/// recorder 可 spy,「不产生用量事件」这半句在本用例里没有断言力
/// ——「不造数」由 kaya-core 的 `UsageMeter::record_usage` 字段级
/// 判空与既有 spy 用例(带 usage 的 Finish 才记账)共同锁住。
#[tokio::test]
async fn no_meter_still_finishes_turn() {
    let client = Arc::new(ScriptedLlmClient::new(vec![vec![
        text_event("m1", "好的"),
        finish_event_with_usage(
            "m1",
            FinishReason::Stop,
            crate::llm::types::Usage {
                prompt_tokens: Some(3),
                completion_tokens: Some(2),
                total_tokens: Some(5),
            },
        ),
    ]]));

    let (sink, _conversations) =
        run_with_client_opts_and_meter(client, vec![], None, false, false, false, None).await;

    // 回合正常收尾(ChatFinished 发出)。
    assert!(
        sink.snapshot()
            .iter()
            .any(|e| matches!(e, LlmEvent::ChatFinished { .. })),
        "无 meter 时回合仍须正常收尾"
    );
}

#[tokio::test]
async fn lifecycle_real_append_only_anchors_visible_assistant() {
    for (text, host, visible) in [
        ("normal answer", false, true),
        ("[silent]", true, false),
        ("host answer", true, true),
    ] {
        let lifecycle = Arc::new(crate::llm::turn_lifecycle::TurnLifecycleRegistry::default());
        let client = Arc::new(ScriptedLlmClient::new(vec![vec![
            text_event("m1", text),
            finish_event("m1", FinishReason::Stop),
        ]]));
        let (_, conversations) = run_with_lifecycle(
            client,
            vec![],
            None,
            false,
            host,
            false,
            None,
            Some(lifecycle.clone()),
        )
        .await;
        let snapshot = lifecycle.snapshot();
        assert_eq!(snapshot.turns.len(), 1);
        let turn = &snapshot.turns[0];
        assert!(!turn.live);
        assert!(turn.ui_finished);
        let messages = conversations.messages(&turn.identity.conversation_id).await;
        let assistant = messages
            .iter()
            .find(|message| message.role == Role::Assistant)
            .unwrap();
        assert_eq!(
            assistant.turn_identity.as_ref(),
            visible.then_some(&turn.identity),
            "{text}"
        );
        assert_eq!(
            turn.display_events
                .iter()
                .any(|event| event["kind"] == "text_delta"),
            visible,
            "{text}"
        );
        assert!(messages
            .iter()
            .filter(|message| message.role != Role::Assistant)
            .all(|message| message.turn_identity.is_none()));
    }
}

struct LifecycleBlockingTool {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl Tool for LifecycleBlockingTool {
    fn name(&self) -> &'static str {
        "test_tool"
    }
    fn description(&self, _: Locale) -> std::borrow::Cow<'static, str> {
        "blocked test".into()
    }
    fn parameters_schema(&self, _: Locale) -> Value {
        serde_json::json!({"type":"object"})
    }
    async fn execute(
        &self,
        _: Value,
        _: watch::Receiver<bool>,
        _: Locale,
    ) -> Result<ToolResult, ToolError> {
        self.entered.notify_one();
        self.release.notified().await; // 刻意不观察abort，代表不可中止的工具工作。
        Ok(ToolResult {
            output: "old tool finished".into(),
            metadata: None,
        })
    }
}

#[tokio::test]
async fn lifecycle_real_loop_replaced_sender_keeps_blocked_tool_live_until_return() {
    let lifecycle = Arc::new(crate::llm::turn_lifecycle::TurnLifecycleRegistry::default());
    let conversations = ConversationStore::new();
    let conv = conversations.create().await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let flags = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let old_sender = Arc::new(watch::channel(false).0);
    let lease = lifecycle.register(
        conv.clone(),
        Some("old".into()),
        "desktop".into(),
        None,
        Some("session".into()),
        Some("owner".into()),
    );
    let old_identity = lease.identity();
    {
        let mut flags = flags.lock().await;
        flags.insert(conv.clone(), old_sender.clone());
        lease.activate();
    }
    let recording = Arc::new(RecordingSink::default());
    let sink = lease.sink(recording.clone());
    let mut registry = crate::llm::tool_registry::ToolRegistry::new();
    registry.register(Arc::new(LifecycleBlockingTool {
        entered: entered.clone(),
        release: release.clone(),
    }));
    let defs = registry.definitions(Locale::En);
    let client = Arc::new(ScriptedLlmClient::new(vec![vec![
        tool_event("m1", "tool", "test_tool", serde_json::json!({})),
        finish_event("m1", FinishReason::ToolCalls),
    ]]));
    let task_flags = flags.clone();
    let task_conv = conv.clone();
    let task_store = conversations.clone();
    let task_sender = old_sender.clone();
    let task = tokio::spawn(async move {
        let _lease = lease;
        run_chat_loop(
            sink,
            client,
            task_store,
            registry,
            task_conv,
            vec![],
            defs,
            "fake".into(),
            None,
            false,
            task_sender.subscribe(),
            crate::llm::events::LlmEventEmitter::new(),
            Arc::new(watch::channel(false).0),
            task_flags,
            task_sender,
            "session".into(),
            false,
            String::new(),
            String::new(),
            Locale::En,
            None,
            Arc::new(Mutex::new(std::collections::HashMap::new())),
            None,
            false,
            false,
            false,
            None,
            None, // shared_memory
        )
        .await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    let next_sender = Arc::new(watch::channel(false).0);
    let next = lifecycle.register(
        conv.clone(),
        Some("im".into()),
        "im".into(),
        None,
        None,
        None,
    );
    {
        let mut flags = flags.lock().await;
        old_sender.send(true).unwrap();
        flags.insert(conv.clone(), next_sender.clone());
        next.activate();
    }
    let snapshot = lifecycle.snapshot();
    let old = snapshot
        .turns
        .iter()
        .find(|turn| turn.identity == old_identity)
        .unwrap();
    assert!(old.live);
    assert!(!old.current_holder);
    assert!(!old.ui_finished);
    drop(next);
    assert!(
        !lifecycle
            .snapshot()
            .turns
            .iter()
            .find(|turn| turn.identity == old_identity)
            .unwrap()
            .current_holder
    );
    assert!(!task.is_finished());
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    let snapshot = lifecycle.snapshot();
    let old = snapshot
        .turns
        .iter()
        .find(|turn| turn.identity == old_identity)
        .unwrap();
    assert!(!old.live);
    assert!(old.ui_finished);
    assert!(!old.current_holder);
    assert!(old
        .display_events
        .iter()
        .any(|event| event["kind"] == "tool_call_completed"));
    assert!(
        Arc::ptr_eq(flags.lock().await.get(&conv).unwrap(), &next_sender),
        "旧loop清理不得移除新sender"
    );
}
