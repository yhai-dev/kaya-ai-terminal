// crates/kaya-core/src/llm/decide.rs
//
//! 快速决策层(2026-09-22,spec docs/superpowers/specs/2026-09-22-fast-decision-layer-design.md)
//! —— Jev 式「封闭判断从生成模型剥离」:入口路由 / coding 事件过滤等
//! 高频小判断不走完整 agent 回合,而是一次轻量请求拿到类型化答案 +
//! 置信度。实现复用用户已配置的 provider(LLMClient):schema 由单个
//! `report_decision` 工具的 parameters 钉死,代码侧做枚举/区间校验,
//! 非法重试一次后降级。置信度是模型自报数,阈值经离线评测标定,
//! 不信字面含义。降级方向永远朝现状:任何 Err = 调用方走完整路径。

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use serde_json::{json, Value};
use tokio::sync::watch;

use super::client::{ChatRequest, LLMClient};
use super::types::{Message, Role, StreamEvent, ToolDefinition};

/// 单次决策调用的总预算(含一次重试)。超过即降级为现状路径。
pub const DECIDE_TIMEOUT: Duration = Duration::from_secs(3);

/// 入口路由(2026-09-22,Phase 1-b)的瘦身阈值 —— 离线评测标定旋钮,
/// 初值为保守估计:宁可多走完整回合,不可把需要工具的问题瘦身掉
/// (瘦身回合没有工具,答不了本地/联网问题,模型只能说「需要工具
/// 协助」,是用户可感知的质量退化)。
pub const ENTRY_SLIM_MAX_NEED: f64 = 0.2;
/// 入口路由的置信度下限(来源同上)。
pub const ENTRY_MIN_CONFIDENCE: f64 = 0.8;

#[derive(Debug, Clone)]
pub enum DecisionQuestion {
    Choice {
        id: String,
        instruction: String,
        options: Vec<String>,
    },
    Noul {
        id: String,
        instruction: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecisionAnswer {
    pub id: String,
    pub choice: Option<String>,
    pub noul: Option<f64>,
    pub confidence: f64,
}

#[derive(Debug)]
pub enum DecideError {
    Request(String),
    Invalid(String),
    Timeout,
}

impl std::fmt::Display for DecideError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecideError::Request(e) => write!(f, "decide request failed: {e}"),
            DecideError::Invalid(e) => write!(f, "decide answer invalid: {e}"),
            DecideError::Timeout => write!(f, "decide timed out"),
        }
    }
}
impl std::error::Error for DecideError {}

/// `report_decision` 工具的 parameters schema:每个问题两个键 ——
/// `<id>`(Choice → string+enum;Noul → number 0..1)与
/// `<id>__confidence`(number 0..1),全部 required。
fn build_decision_tool(questions: &[DecisionQuestion]) -> ToolDefinition {
    let mut props = serde_json::Map::new();
    let mut required = Vec::new();
    let mut instructions = String::new();
    for q in questions {
        let id = q_id(q);
        match q {
            DecisionQuestion::Choice {
                instruction,
                options,
                ..
            } => {
                props.insert(id.clone(), json!({"type": "string", "enum": options}));
                instructions.push_str(&format!("- {id}: {instruction}(从给定枚举选一个)\n"));
            }
            DecisionQuestion::Noul { instruction, .. } => {
                props.insert(
                    id.clone(),
                    json!({"type": "number", "minimum": 0.0, "maximum": 1.0}),
                );
                instructions.push_str(&format!("- {id}: {instruction}(回答「是」的概率 0-1)\n"));
            }
        }
        props.insert(
            format!("{id}__confidence"),
            json!({"type": "number", "minimum": 0.0, "maximum": 1.0}),
        );
        required.push(Value::String(id.clone()));
        required.push(Value::String(format!("{id}__confidence")));
    }
    ToolDefinition {
        name: "report_decision".to_string(),
        description: format!(
            "回答以下判断问题。每个答案附带 confidence(0-1,你有多确定)。\n{instructions}"
        ),
        parameters: json!({"type": "object", "properties": props, "required": required}),
    }
}

fn q_id(q: &DecisionQuestion) -> String {
    match q {
        DecisionQuestion::Choice { id, .. } | DecisionQuestion::Noul { id, .. } => id.clone(),
    }
}

fn validate_answers(
    args: &Value,
    questions: &[DecisionQuestion],
) -> Result<Vec<DecisionAnswer>, DecideError> {
    let mut out = Vec::with_capacity(questions.len());
    for q in questions {
        let id = q_id(q);
        let confidence = args
            .get(format!("{id}__confidence"))
            .and_then(Value::as_f64)
            .filter(|c| (0.0..=1.0).contains(c))
            .ok_or_else(|| DecideError::Invalid(format!("{id}: missing/invalid confidence")))?;
        match q {
            DecisionQuestion::Choice { options, .. } => {
                let v = args
                    .get(&id)
                    .and_then(Value::as_str)
                    .ok_or_else(|| DecideError::Invalid(format!("{id}: missing choice")))?;
                if !options.iter().any(|o| o == v) {
                    return Err(DecideError::Invalid(format!("{id}: {v:?} not in options")));
                }
                out.push(DecisionAnswer {
                    id,
                    choice: Some(v.to_string()),
                    noul: None,
                    confidence,
                });
            }
            DecisionQuestion::Noul { .. } => {
                let v = args
                    .get(&id)
                    .and_then(Value::as_f64)
                    .filter(|n| (0.0..=1.0).contains(n))
                    .ok_or_else(|| DecideError::Invalid(format!("{id}: missing/invalid noul")))?;
                out.push(DecisionAnswer {
                    id,
                    choice: None,
                    noul: Some(v),
                    confidence,
                });
            }
        }
    }
    Ok(out)
}

async fn decide_once(
    client: &Arc<dyn LLMClient>,
    model: &str,
    state_text: &str,
    questions: &[DecisionQuestion],
) -> Result<Vec<DecisionAnswer>, DecideError> {
    let req = ChatRequest {
        model: model.to_string(),
        messages: vec![
            Message {
                turn_identity: None,
                images: vec![],
                id: "m_sys_decide".into(),
                role: Role::System,
                content:
                    "你是决策分类器。调用 report_decision 工具回答所有问题,不输出任何自然语言。"
                        .into(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 0,
            },
            Message {
                turn_identity: None,
                images: vec![],
                id: "m_user_decide".into(),
                role: Role::User,
                content: state_text.to_string(),
                reasoning: None,
                tool_calls: None,
                tool_call_id: None,
                created_at: 0,
            },
        ],
        tools: vec![build_decision_tool(questions)],
        reasoning_model: None,
        thinking_enabled: false,
    };
    let (_tx, rx) = watch::channel(false);
    let mut stream = client
        .stream_chat(req, rx)
        .await
        .map_err(|e| DecideError::Request(e.to_string()))?;
    let mut tool_args: Option<Value> = None;
    while let Some(ev) = stream.next().await {
        match ev {
            Ok(StreamEvent::ToolCall { name, args, .. }) if name == "report_decision" => {
                tool_args = Some(args);
            }
            Ok(StreamEvent::Finish { .. }) => break,
            Err(e) => return Err(DecideError::Request(e.to_string())),
            _ => {}
        }
    }
    let args = tool_args
        .ok_or_else(|| DecideError::Invalid("model did not call report_decision".into()))?;
    validate_answers(&args, questions)
}

pub async fn decide_with_timeout(
    client: &Arc<dyn LLMClient>,
    model: &str,
    state_text: &str,
    questions: &[DecisionQuestion],
    timeout: Duration,
) -> Result<Vec<DecisionAnswer>, DecideError> {
    tokio::time::timeout(timeout, async move {
        // 非法答案重试一次(第二次仍非法即放弃)
        match decide_once(client, model, state_text, questions).await {
            Err(DecideError::Invalid(_)) => decide_once(client, model, state_text, questions).await,
            other => other,
        }
    })
    .await
    .map_err(|_| DecideError::Timeout)?
}

pub async fn decide(
    client: &Arc<dyn LLMClient>,
    model: &str,
    state_text: &str,
    questions: &[DecisionQuestion],
) -> Result<Vec<DecisionAnswer>, DecideError> {
    decide_with_timeout(client, model, state_text, questions, DECIDE_TIMEOUT).await
}

/// 入口路由(2026-09-22,Phase 1-b):true = 本回合走瘦身路径(空工具表 +
/// 轻量 prompt)。阈值是离线评测标定旋钮,初值保守 —— 宁可多走完整
/// 回合,不可把需要工具的问题瘦身掉(瘦身回合没有工具,答不了本地/联网
/// 问题,模型只能说「需要工具协助」,是用户可感知的质量退化)。
pub async fn route_entry(
    client: &Arc<dyn LLMClient>,
    model: &str,
    user_text: &str,
) -> Result<bool, DecideError> {
    let questions = [DecisionQuestion::Noul {
        id: "needs_tools".to_string(),
        instruction: "回答这条消息是否需要借助工具(查本机状态、读终端、查任务清单、联网搜索等)。问 kaya 自身功能或 claude-code/kimi-code/opencode/codex 用法的问题也算需要工具(要查本地文档)。纯闲聊、通识问答、概念解释、稳定 how-to 算不需要。".to_string(),
    }];
    let answers = decide(client, model, user_text, &questions).await?;
    let a = &answers[0];
    Ok(a.noul.unwrap_or(1.0) <= ENTRY_SLIM_MAX_NEED && a.confidence >= ENTRY_MIN_CONFIDENCE)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use futures::Stream;
    use serde_json::{json, Value};
    use tokio::sync::watch;

    use super::super::client::{ChatRequest, LLMClient, LlmError};
    use super::super::types::{FinishReason, StreamEvent};
    use super::{
        decide, decide_with_timeout, route_entry, validate_answers, DecideError, DecisionAnswer,
        DecisionQuestion,
    };

    /// 最小脚本化 LLMClient(参照 agent_loop_tests.rs 的 ScriptedLlmClient,
    /// 只保留本模块需要的三种脚本形态:正常事件流 / 流中途 Err / 永远悬挂的流)。
    enum FakeResponse {
        Events(Vec<StreamEvent>),
        /// 流中途出 Err 事件 —— Request 类失败路径(不应触发非法重试)。
        StreamError(LlmError),
        /// 流握手成功但永不出事件 —— 触发 decide_with_timeout 的超时分支。
        Hang,
    }

    struct FakeDecideClient {
        responses: Mutex<VecDeque<FakeResponse>>,
        calls: AtomicUsize,
        /// 逐次记录请求里的 user 消息正文(route_entry 透传契约的锚点)。
        seen_user_texts: Mutex<Vec<String>>,
    }

    impl FakeDecideClient {
        fn new(responses: Vec<FakeResponse>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses.into()),
                calls: AtomicUsize::new(0),
                seen_user_texts: Mutex::new(Vec::new()),
            })
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn seen_user_texts(&self) -> Vec<String> {
            self.seen_user_texts.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LLMClient for FakeDecideClient {
        async fn stream_chat(
            &self,
            request: ChatRequest,
            _abort: watch::Receiver<bool>,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>, LlmError>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(user_msg) = request
                .messages
                .iter()
                .find(|m| matches!(m.role, super::super::types::Role::User))
            {
                self.seen_user_texts
                    .lock()
                    .unwrap()
                    .push(user_msg.content.clone());
            }
            let response = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("FakeDecideClient ran out of scripted responses");
            match response {
                FakeResponse::Events(events) => {
                    Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
                }
                FakeResponse::StreamError(e) => Ok(Box::pin(futures::stream::iter(vec![Err(e)]))),
                FakeResponse::Hang => Ok(Box::pin(futures::stream::pending())),
            }
        }
    }

    fn tool_call_event(args: Value) -> StreamEvent {
        StreamEvent::ToolCall {
            message_id: "m1".into(),
            tool_call_id: "tc1".into(),
            name: "report_decision".into(),
            args,
        }
    }

    fn finish_event() -> StreamEvent {
        StreamEvent::Finish {
            message_id: "m1".into(),
            finish_reason: FinishReason::ToolCalls,
            usage: None,
        }
    }

    fn questions() -> Vec<DecisionQuestion> {
        vec![
            DecisionQuestion::Choice {
                id: "intent".into(),
                instruction: "用户想闲聊还是派任务".into(),
                options: vec!["chat".into(), "task".into()],
            },
            DecisionQuestion::Noul {
                id: "needs_tools".into(),
                instruction: "完成它需要调用工具吗".into(),
            },
        ]
    }

    #[tokio::test]
    async fn decide_parses_valid_answers() {
        let args = json!({
            "intent": "chat",
            "intent__confidence": 0.93,
            "needs_tools": 0.05,
            "needs_tools__confidence": 0.9,
        });
        let fake = FakeDecideClient::new(vec![FakeResponse::Events(vec![
            tool_call_event(args),
            finish_event(),
        ])]);
        let client: Arc<dyn LLMClient> = fake.clone();

        let answers = decide(&client, "test-model", "用户:你好呀", &questions())
            .await
            .unwrap();

        assert_eq!(answers.len(), 2);
        assert_eq!(
            answers[0],
            DecisionAnswer {
                id: "intent".into(),
                choice: Some("chat".into()),
                noul: None,
                confidence: 0.93,
            }
        );
        assert_eq!(
            answers[1],
            DecisionAnswer {
                id: "needs_tools".into(),
                choice: None,
                noul: Some(0.05),
                confidence: 0.9,
            }
        );
        assert_eq!(fake.call_count(), 1);
    }

    #[tokio::test]
    async fn decide_retries_once_on_enum_out_of_range_then_succeeds() {
        let bad = json!({
            "intent": "不在选项里的值",
            "intent__confidence": 0.9,
            "needs_tools": 0.1,
            "needs_tools__confidence": 0.9,
        });
        let good = json!({
            "intent": "task",
            "intent__confidence": 0.8,
            "needs_tools": 0.7,
            "needs_tools__confidence": 0.95,
        });
        let fake = FakeDecideClient::new(vec![
            FakeResponse::Events(vec![tool_call_event(bad), finish_event()]),
            FakeResponse::Events(vec![tool_call_event(good), finish_event()]),
        ]);
        let client: Arc<dyn LLMClient> = fake.clone();

        let answers = decide(&client, "test-model", "帮我重构这个函数", &questions())
            .await
            .unwrap();

        assert_eq!(answers[0].choice.as_deref(), Some("task"));
        assert_eq!(answers[1].noul, Some(0.7));
        // 第一次非法 → 恰好重试一次,共两次调用。
        assert_eq!(fake.call_count(), 2);
    }

    #[tokio::test]
    async fn decide_fails_after_two_invalid_attempts() {
        let bad = json!({
            "intent": "不在选项里的值",
            "intent__confidence": 0.9,
            "needs_tools": 0.1,
            "needs_tools__confidence": 0.9,
        });
        let fake = FakeDecideClient::new(vec![
            FakeResponse::Events(vec![tool_call_event(bad.clone()), finish_event()]),
            FakeResponse::Events(vec![tool_call_event(bad), finish_event()]),
        ]);
        let client: Arc<dyn LLMClient> = fake.clone();

        let err = decide(&client, "test-model", "state", &questions())
            .await
            .unwrap_err();

        assert!(matches!(err, DecideError::Invalid(_)), "got {err}");
        assert_eq!(fake.call_count(), 2);
    }

    #[tokio::test]
    async fn decide_times_out_on_silent_stream() {
        let fake = FakeDecideClient::new(vec![FakeResponse::Hang]);
        let client: Arc<dyn LLMClient> = fake;

        let err = decide_with_timeout(
            &client,
            "test-model",
            "state",
            &questions(),
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, DecideError::Timeout), "got {err}");
    }

    /// 流内 Err 事件 = Request 类失败 —— 不触发非法重试(重试只针对
    /// Invalid 答案),恰好一次调用即降级(Task 6 评审补漏)。
    #[tokio::test]
    async fn decide_stream_error_does_not_retry() {
        let fake = FakeDecideClient::new(vec![FakeResponse::StreamError(LlmError::Network(
            "boom".into(),
        ))]);
        let client: Arc<dyn LLMClient> = fake.clone();

        let err = decide(&client, "test-model", "state", &questions())
            .await
            .unwrap_err();

        assert!(matches!(err, DecideError::Request(_)), "got {err}");
        assert_eq!(fake.call_count(), 1, "Request 类失败不得重试");
    }

    /// confidence 区间边界:0.0 / 1.0 接受(闭区间),1.01 / -0.1 拒绝
    /// (Task 6 评审补漏,锁 validate_answers 的 (0.0..=1.0) 判定)。
    #[test]
    fn validate_answers_confidence_bounds() {
        for c in [0.0, 1.0] {
            let args = json!({
                "intent": "chat",
                "intent__confidence": c,
                "needs_tools": 0.5,
                "needs_tools__confidence": c,
            });
            let answers = validate_answers(&args, &questions())
                .unwrap_or_else(|e| panic!("confidence {c} must be accepted: {e}"));
            assert_eq!(answers[0].confidence, c);
            assert_eq!(answers[1].confidence, c);
        }
        for c in [1.01, -0.1] {
            let args = json!({
                "intent": "chat",
                "intent__confidence": c,
                "needs_tools": 0.5,
                "needs_tools__confidence": 0.9,
            });
            let err = validate_answers(&args, &questions()).unwrap_err();
            assert!(
                matches!(err, DecideError::Invalid(_)),
                "confidence {c} must be rejected, got {err}"
            );
        }
    }

    #[tokio::test]
    async fn decide_errors_when_model_never_calls_tool() {
        let text_only = || {
            FakeResponse::Events(vec![
                StreamEvent::TextDelta {
                    message_id: "m1".into(),
                    delta: "我觉得是闲聊".into(),
                },
                StreamEvent::Finish {
                    message_id: "m1".into(),
                    finish_reason: FinishReason::Stop,
                    usage: None,
                },
            ])
        };
        let fake = FakeDecideClient::new(vec![text_only(), text_only()]);
        let client: Arc<dyn LLMClient> = fake.clone();

        let err = decide(&client, "test-model", "state", &questions())
            .await
            .unwrap_err();

        assert!(matches!(err, DecideError::Invalid(_)), "got {err}");
        // 没调工具 = Invalid → 重试一次后仍 Invalid。
        assert_eq!(fake.call_count(), 2);
    }

    /// route_entry 把传入文本逐字节放进决策请求的 user 消息,不做二次
    /// 加工(2026-09-22 终审 M1 锚点):llm_chat 传的是 user_input_guard
    /// 后的 safe_user_text,本测试锁 kaya-core 侧「原样透传」契约 ——
    /// 两端合起来保证路由请求看到的是 guard 后文本。顺带锁答案语义:
    /// 低 needs_tools + 高置信 → true(瘦身),反之 → false(完整回合)。
    #[tokio::test]
    async fn route_entry_forwards_user_text_verbatim() {
        let slim_answer = json!({
            "needs_tools": 0.05,
            "needs_tools__confidence": 0.95,
        });
        let fake = FakeDecideClient::new(vec![
            FakeResponse::Events(vec![tool_call_event(slim_answer), finish_event()]),
            FakeResponse::Events(vec![
                tool_call_event(json!({
                    "needs_tools": 0.9,
                    "needs_tools__confidence": 0.95,
                })),
                finish_event(),
            ]),
        ]);
        let client: Arc<dyn LLMClient> = fake.clone();

        let text = "你好,1+1 等于几?🙂"; // 含 emoji,锁逐字节透传(不吃字符边界)
        let slim = route_entry(&client, "test-model", text).await.unwrap();
        assert!(slim, "低 needs_tools + 高置信 → 瘦身回合");
        let full = route_entry(&client, "test-model", "帮我读一下终端输出")
            .await
            .unwrap();
        assert!(!full, "高 needs_tools → 完整回合");

        assert_eq!(
            fake.seen_user_texts(),
            vec![text.to_string(), "帮我读一下终端输出".to_string()],
            "route_entry 必须把传入文本逐字节放进 user 消息"
        );
    }
}
