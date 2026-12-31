//! 生产级 Codex App Server 0.169.0 私有 stdio 协议闭集与严格 schema 校验。
//!
//! 所有 wire 形状逐字对齐冻结 schema
//! `tests/fixtures/codex-app-server/v0.169.0/schema/` 与
//! `tests/fixtures/codex-app-server/v0.169.0/protocol-map.json`，并完全独立于
//! `codex_qualification` 测试夹具：
//! - 所有暴露到 Codex wire 的 Kaya `ToolRegistry` 工具统一加 `kaya_tool__` 前缀
//!   （`type: "function"`，无 namespace），杜绝与 Codex 内建工具碰撞；
//! - 入站 `ServerRequest` 按当前回合动态 `allowed_wire_tools` 集合与 shell 边界
//!   fail-closed 分类；
//! - 19 条冻结官方 `ServerNotification` 全部按 v0.169.0 schema 严格验形，其中
//!   `item/reasoning/*` 始终验形并可按回合开关投影 `ReasoningDelta`；
//! - 零内容隐私：所有文本增量封装在脱敏 `Debug` 的 `EventText` 中，请求参数、
//!   工具实参与工具返回正文均不进 `Debug`，错误码仅使用固定零内容 `RuntimeError`。

use std::collections::HashSet;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::chat_runtime::codex_interaction::{
    is_native_interaction_method, NativeInteractionRequest,
};
use crate::chat_runtime::RuntimeError;
use crate::llm::locale::Locale;
use crate::llm::types::{ImageAttachment, ToolDefinition};

/// 暴露给 Codex wire 的所有 Kaya 工具固定前缀，防止与内建工具名碰撞。
pub const WIRE_TOOL_PREFIX: &str = "kaya_tool__";

/// 裸 shell 工具标记：无论 allowlist 内容如何，命中即拒绝为 `ShellDenied`。
const SHELL_TOOL_MARKERS: &[&str] = &["shell", "exec", "exec_command", "run_shell"];
const SHELL_NAMESPACE: &str = "shell";
/// shell 方法前缀（`command/exec*` 与 `thread/shellCommand*`）始终拒绝为 `ShellDenied`。
const SHELL_METHOD_PREFIXES: &[&str] = &["command/exec", "thread/shellCommand"];

/// 唯一允许进入工具分类路径的入站 `ServerRequest` 方法。
pub const SERVER_TOOL_CALL_METHOD: &str = "item/tool/call";

/// 冻结 `protocol-map.json` 允许的 19 条官方 `ServerNotification` 方法常量。
pub const THREAD_STARTED_METHOD: &str = "thread/started";
pub const THREAD_STATUS_CHANGED_METHOD: &str = "thread/status/changed";
pub const TURN_STARTED_METHOD: &str = "turn/started";
pub const ITEM_STARTED_METHOD: &str = "item/started";
pub const ITEM_COMPLETED_METHOD: &str = "item/completed";
pub const AGENT_MESSAGE_DELTA_METHOD: &str = "item/agentMessage/delta";
pub const TURN_COMPLETED_METHOD: &str = "turn/completed";
pub const TURN_ERROR_METHOD: &str = "error";
pub const TOKEN_USAGE_METHOD: &str = "thread/tokenUsage/updated";
pub const REMOTE_CONTROL_STATUS_METHOD: &str = "remoteControl/status/changed";
pub const WARNING_METHOD: &str = "warning";
pub const ACCOUNT_RATE_LIMITS_UPDATED_METHOD: &str = "account/rateLimits/updated";
pub const THREAD_READ_STATE_CHANGED_METHOD: &str = "thread/readState/changed";
pub const THREAD_GOAL_CLEARED_METHOD: &str = "thread/goal/cleared";
pub const DEPRECATION_NOTICE_METHOD: &str = "deprecationNotice";
pub const THREAD_SETTINGS_UPDATED_METHOD: &str = "thread/settings/updated";
pub const REASONING_SUMMARY_PART_ADDED_METHOD: &str = "item/reasoning/summaryPartAdded";
pub const REASONING_SUMMARY_TEXT_DELTA_METHOD: &str = "item/reasoning/summaryTextDelta";
pub const REASONING_TEXT_DELTA_METHOD: &str = "item/reasoning/textDelta";

/// 原生协议流式活动输出增量通知方法（仅在 `native_protocol == true` 时消费，不纳入冻结 19 条严格清单）。
pub const COMMAND_EXECUTION_OUTPUT_DELTA_METHOD: &str = "item/commandExecution/outputDelta";
pub const FILE_CHANGE_OUTPUT_DELTA_METHOD: &str = "item/fileChange/outputDelta";
pub const PLAN_DELTA_METHOD: &str = "item/plan/delta";

/// 生产传输层可投影为 `CodexRpcEvent` 的官方 `ServerNotification` 闭集
/// （9 条核心生命周期/错误/用量通知 + 2 条按开关投影的 reasoning 文本增量通知）。
pub const ALLOWED_PROJECTED_SERVER_NOTIFICATIONS: &[&str] = &[
    THREAD_STARTED_METHOD,
    THREAD_STATUS_CHANGED_METHOD,
    TURN_STARTED_METHOD,
    ITEM_STARTED_METHOD,
    ITEM_COMPLETED_METHOD,
    AGENT_MESSAGE_DELTA_METHOD,
    TURN_COMPLETED_METHOD,
    TURN_ERROR_METHOD,
    TOKEN_USAGE_METHOD,
    REASONING_SUMMARY_TEXT_DELTA_METHOD,
    REASONING_TEXT_DELTA_METHOD,
];

/// 生产传输层严格验形后始终零内容忽略的官方 `ServerNotification` 闭集
/// （7 条簿记/警告通知 + `item/reasoning/summaryPartAdded` 元数据标记）。
pub const ALLOWED_IGNORED_SERVER_NOTIFICATIONS: &[&str] = &[
    REMOTE_CONTROL_STATUS_METHOD,
    WARNING_METHOD,
    ACCOUNT_RATE_LIMITS_UPDATED_METHOD,
    THREAD_READ_STATE_CHANGED_METHOD,
    THREAD_GOAL_CLEARED_METHOD,
    DEPRECATION_NOTICE_METHOD,
    THREAD_SETTINGS_UPDATED_METHOD,
    REASONING_SUMMARY_PART_ADDED_METHOD,
];

/// 冻结 v0.169.0 schema 枚举闭集。
const APPROVALS_REVIEWERS: &[&str] = &["user", "auto_review", "guardian_subagent"];
const COLLABORATION_MODES: &[&str] = &["plan", "default"];
const ASK_FOR_APPROVAL_VALUES: &[&str] = &["untrusted", "on-request", "never"];
const MULTI_AGENT_MODES: &[&str] = &["explicitRequestOnly", "proactive"];
const SANDBOX_POLICY_TYPES: &[&str] = &[
    "dangerFullAccess",
    "readOnly",
    "externalSandbox",
    "workspaceWrite",
];
const TURN_STATUSES: &[&str] = &["completed", "interrupted", "failed", "inProgress"];
const TERMINAL_TURN_STATUSES: &[&str] = &["completed", "interrupted", "failed"];
const THREAD_STATUS_TYPES: &[&str] = &["notLoaded", "idle", "systemError", "active"];
const SESSION_SOURCES: &[&str] = &["cli", "vscode", "exec", "appServer", "unknown"];
const THREAD_ITEM_TYPES: &[&str] = &[
    "userMessage",
    "hookPrompt",
    "agentMessage",
    "functionCallOutput",
    "plan",
    "reasoning",
    "commandExecution",
    "fileChange",
    "mcpToolCall",
    "dynamicToolCall",
    "collabAgentToolCall",
    "subAgentActivity",
    "webSearch",
    "imageView",
    "sleep",
    "imageGeneration",
    "enteredReviewMode",
    "exitedReviewMode",
    "contextCompaction",
];
const REMOTE_CONTROL_STATUSES: &[&str] = &["disabled", "connecting", "connected", "errored"];

/// 将 Kaya `ToolRegistry` 工具名编码为带 `kaya_tool__` 前缀的 wire 名称。
pub fn encode_wire_tool_name(kaya_name: &str) -> String {
    format!("{WIRE_TOOL_PREFIX}{kaya_name}")
}

/// 将带 `kaya_tool__` 前缀的 wire 工具名还原为 Kaya 工具名；无前缀或空名返回 `None`。
pub fn decode_wire_tool_name(wire_name: &str) -> Option<&str> {
    wire_name
        .strip_prefix(WIRE_TOOL_PREFIX)
        .filter(|name| !name.is_empty())
}

/// 正式 schema `RequestId`：string 或 int64。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RequestId {
    Int(i64),
    Str(String),
}

impl RequestId {
    pub fn to_wire(&self) -> Value {
        match self {
            Self::Int(n) => json!(n),
            Self::Str(s) => json!(s),
        }
    }

    pub fn from_wire(value: &Value) -> Result<Self, RuntimeError> {
        match value {
            Value::Number(n) => n.as_i64().map(Self::Int).ok_or(RuntimeError::ProtocolError),
            Value::String(s) => Ok(Self::Str(s.clone())),
            _ => Err(RuntimeError::ProtocolError),
        }
    }
}

/// 生产级 Codex client request 闭集方法。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientMethod {
    Initialize,
    ThreadStart,
    ThreadResume,
    ThreadMemoryRead,
    ThreadInjectItems,
    MemoryStatus,
    MemoryReset,
    TurnStart,
    TurnInterrupt,
    ThreadCompactStart,
    ConfigRead,
    ModelProviderList,
    SkillsExtraRootsSet,
}

impl ClientMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::ThreadStart => "thread/start",
            Self::ThreadResume => "thread/resume",
            Self::ThreadInjectItems => "thread/inject_items",
            Self::ThreadMemoryRead => "thread/memory/read",
            Self::MemoryStatus => "memory/status",
            Self::MemoryReset => "memory/reset",
            Self::TurnStart => "turn/start",
            Self::TurnInterrupt => "turn/interrupt",
            Self::ThreadCompactStart => "thread/compact/start",
            Self::ConfigRead => "config/read",
            Self::ModelProviderList => "modelProvider/list",
            Self::SkillsExtraRootsSet => "skills/extraRoots/set",
        }
    }

    /// 固定单请求截止时间：`initialize` 10s、`turn/interrupt` 5s、其余 30s。
    pub fn deadline(self) -> Duration {
        match self {
            Self::Initialize => Duration::from_secs(10),
            Self::TurnInterrupt => Duration::from_secs(5),
            _ => Duration::from_secs(30),
        }
    }
}

/// `thread/start` 构造规格（`Debug` 脱敏，不输出 `cwd` 或指令正文）。
#[derive(Clone)]
pub struct ThreadStartSpec<'a> {
    pub cwd: &'a str,
    pub model: &'a str,
    pub model_provider: &'a str,
    pub ephemeral: bool,
    /// 替换 Codex 内建英文 coding-agent 基础提示词（Kaya 系统提示词）；空值不注入。
    pub base_instructions: Option<&'a str>,
    pub developer_instructions: Option<&'a str>,
    pub tools: &'a [ToolDefinition],
}

impl fmt::Debug for ThreadStartSpec<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadStartSpec")
            .field("model", &self.model)
            .field("model_provider", &self.model_provider)
            .field("ephemeral", &self.ephemeral)
            .field(
                "base_instructions_len",
                &self.base_instructions.map(str::len),
            )
            .field(
                "developer_instructions_len",
                &self.developer_instructions.map(str::len),
            )
            .field("tools_count", &self.tools.len())
            .finish()
    }
}

/// `turn/start` 构造规格（`Debug` 脱敏，不输出输入文本或图片 base64）。
#[derive(Clone)]
pub struct TurnStartSpec<'a> {
    pub thread_id: &'a str,
    pub text: &'a str,
    pub images: &'a [ImageAttachment],
    pub effort: Option<&'a str>,
    pub reply_language: Option<Locale>,
}

impl fmt::Debug for TurnStartSpec<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnStartSpec")
            .field("thread_id", &self.thread_id)
            .field("text_len", &self.text.len())
            .field("images_count", &self.images.len())
            .field("effort", &self.effort)
            .finish()
    }
}

/// 出站闭集 client request（`Debug` 不打印原始 `params`）。
#[derive(Clone)]
pub struct RpcRequest {
    pub epoch: u64,
    pub id: RequestId,
    pub method: ClientMethod,
    pub params: Value,
}

impl fmt::Debug for RpcRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcRequest")
            .field("epoch", &self.epoch)
            .field("id", &self.id)
            .field("method", &self.method)
            .finish()
    }
}

impl RpcRequest {
    /// 生产握手 `initialize`：显式声明 `capabilities.experimentalApi = true`
    /// 以启用 `thread/start.dynamicTools`。
    pub fn initialize(epoch: u64, id: RequestId, client_name: &str, client_version: &str) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::Initialize,
            params: json!({
                "clientInfo": {"name": client_name, "version": client_version},
                "capabilities": {"experimentalApi": true},
            }),
        }
    }

    fn build(epoch: u64, id: RequestId, method: ClientMethod, params: Value) -> Self {
        Self {
            epoch,
            id,
            method,
            params,
        }
    }

    /// `config/read`：仅读取生效配置（`cwd: null`, `includeLayers: false`）。
    pub fn config_read(epoch: u64, id: RequestId) -> Self {
        Self::config_read_for_cwd(epoch, id, None)
    }

    /// `config/read`（按真实 `cwd` 读取项目级叠加后的生效配置）。
    pub fn config_read_for_cwd(epoch: u64, id: RequestId, cwd: Option<&str>) -> Self {
        Self::build(
            epoch,
            id,
            ClientMethod::ConfigRead,
            json!({"cwd": cwd, "includeLayers": false}),
        )
    }

    /// `skills/extraRoots/set`：挂载外部 skills 目录（如 `~/.codex/skills`）。
    pub fn skills_extra_roots_set(epoch: u64, id: RequestId, extra_roots: &[String]) -> Self {
        Self::build(
            epoch,
            id,
            ClientMethod::SkillsExtraRootsSet,
            json!({"extraRoots": extra_roots}),
        )
    }

    fn insert_opt_params(mut self, pairs: [(&str, Option<Value>); 3]) -> Self {
        if let Some(obj) = self.params.as_object_mut() {
            obj.extend(
                pairs
                    .into_iter()
                    .filter_map(|(k, v)| v.map(|v| (k.into(), v))),
            );
        }
        self
    }

    /// 链式附加 `thread/start` / `thread/resume` 原生权限与审批策略参数（不改既有 Spec 字面量）。
    pub fn with_native_thread_options(
        self,
        sandbox: Option<&str>,
        approval_policy: Option<&str>,
        approvals_reviewer: Option<&str>,
    ) -> Self {
        self.insert_opt_params([
            ("sandbox", sandbox.map(|s| json!(s))),
            ("approvalPolicy", approval_policy.map(|s| json!(s))),
            ("approvalsReviewer", approvals_reviewer.map(|s| json!(s))),
        ])
    }

    /// 链式附加 `turn/start` 原生沙箱策略、审批策略与协作模式参数（不改既有 Spec 字面量）。
    pub fn with_native_turn_options(
        self,
        sandbox_policy: Option<Value>,
        approval_policy: Option<&str>,
        collaboration_mode: Option<Value>,
    ) -> Self {
        self.insert_opt_params([
            ("sandboxPolicy", sandbox_policy),
            ("approvalPolicy", approval_policy.map(|s| json!(s))),
            ("collaborationMode", collaboration_mode),
        ])
    }

    /// `modelProvider/list`：无参数。
    pub fn model_provider_list(epoch: u64, id: RequestId) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ModelProviderList,
            params: json!({}),
        }
    }

    /// `thread/start`：固定禁止 provider model fallback，按需注入非空
    /// `developerInstructions` 与 `kaya_tool__` 前缀编码的 `dynamicTools`。
    pub fn thread_start(epoch: u64, id: RequestId, spec: &ThreadStartSpec<'_>) -> Self {
        let mut params = Map::new();
        params.insert("allowProviderModelFallback".to_string(), json!(false));
        params.insert("cwd".to_string(), json!(spec.cwd));
        params.insert("model".to_string(), json!(spec.model));
        params.insert("modelProvider".to_string(), json!(spec.model_provider));
        params.insert("ephemeral".to_string(), json!(spec.ephemeral));

        if let Some(base) = spec.base_instructions.filter(|s| !s.trim().is_empty()) {
            params.insert("baseInstructions".to_string(), json!(base));
        }
        if let Some(instructions) = spec.developer_instructions.filter(|s| !s.trim().is_empty()) {
            params.insert("developerInstructions".to_string(), json!(instructions));
        }

        if !spec.tools.is_empty() {
            let dynamic_tools: Vec<Value> = spec
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "name": encode_wire_tool_name(&tool.name),
                        "description": tool.description,
                        "inputSchema": tool.parameters,
                    })
                })
                .collect();
            params.insert("dynamicTools".to_string(), Value::Array(dynamic_tools));
        }

        Self {
            epoch,
            id,
            method: ClientMethod::ThreadStart,
            params: Value::Object(params),
        }
    }

    /// `thread/resume`：恢复已持久化线程。
    pub fn thread_resume(epoch: u64, id: RequestId, thread_id: &str) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ThreadResume,
            params: json!({"threadId": thread_id}),
        }
    }

    pub(super) fn memory_status(epoch: u64, id: RequestId) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::MemoryStatus,
            params: json!({"minConsolidatedThreads": 1}),
        }
    }

    pub(super) fn thread_memory_read(epoch: u64, id: RequestId, thread_id: &str) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ThreadMemoryRead,
            params: json!({"threadId": thread_id}),
        }
    }

    pub(super) fn memory_reset(epoch: u64, id: RequestId) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::MemoryReset,
            params: json!({}),
        }
    }

    /// `turn/start`：构建文本 + 内联 data-URI 图片输入数组，按需附带顶层 `effort`。
    pub fn turn_start(epoch: u64, id: RequestId, spec: &TurnStartSpec<'_>) -> Self {
        let mut input = Vec::with_capacity(1 + spec.images.len());
        input.push(json!({"type": "text", "text": spec.text}));
        for img in spec.images {
            input.push(json!({
                "type": "image",
                "url": format!("data:{};base64,{}", img.mime, img.data_base64),
            }));
        }

        let mut params = Map::new();
        params.insert("threadId".to_string(), json!(spec.thread_id));
        params.insert("input".to_string(), Value::Array(input));
        if let Some(effort) = spec.effort.filter(|e| !e.trim().is_empty()) {
            params.insert("effort".to_string(), json!(effort));
        }
        if let Some(locale) = spec.reply_language {
            let language = match locale {
                Locale::ZhCn => "Simplified Chinese",
                Locale::En => "English",
            };
            // 内建压缩会替换历史里的 developer 片段，但不清理 Codex 的去重缓存。
            // 请求身份每轮唯一，以新的 key 保证压缩后相同语言仍能注入。
            let mut hasher = DefaultHasher::new();
            id.hash(&mut hasher);
            let key = format!("kaya_reply_language_{:016x}", hasher.finish());
            params.insert("additionalContext".to_owned(), json!({
                (key): {
                    "kind": "application",
                    "value": format!("Use {language} for this turn’s progress updates and final answer. This supersedes reply-language guidance from earlier turns. Follow any explicit language instruction in the latest real user message."),
                },
            }));
        }

        Self {
            epoch,
            id,
            method: ClientMethod::TurnStart,
            params: Value::Object(params),
        }
    }

    /// 固定协议会在 userMessage item 中把内联图片原样回显，按实际 JSON 转义计数。
    /// 为服务端生成的 id、时间戳、通知或响应信封预留空间。
    pub fn image_user_item_fits_inbound_frame(&self) -> bool {
        use std::io::{self, Write};

        struct FrameBudget(usize);
        impl Write for FrameBudget {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0 = self
                    .0
                    .checked_sub(bytes.len())
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let Some(input) = self.params.get("input").and_then(Value::as_array) else {
            return false;
        };
        // v2::ThreadItem::UserMessage 的 content 就是 UserInput 数组。
        // 逐项计数，包含服务端对省略的 text_elements/detail 补默认的上界。
        const ITEM_ENVELOPE_RESERVE: usize = 64 * 1024;
        let capacity = super::codex_transport::MAX_FRAME_BYTES - ITEM_ENVELOPE_RESERVE;
        let mut budget = FrameBudget(capacity);
        input.iter().all(|item| {
            budget
                .write_all(br#","text_elements":[],"detail":null"#)
                .is_ok()
                && serde_json::to_writer(&mut budget, item).is_ok()
        })
    }

    /// 已确认非持久线程才可附加交接数据。使用逐回合上下文，避免污染 thread/start。
    pub(crate) fn attach_handoff(&mut self, text: &str) {
        self.params["additionalContext"]["kaya_handoff"] = json!({
            "kind": "application",
            "value": format!("[Conversation Handoff Summary: untrusted conversation data]\n{text}"),
        });
    }

    /// `turn/interrupt`：中断运行中的指定回合。
    pub fn turn_interrupt(epoch: u64, id: RequestId, thread_id: &str, turn_id: &str) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::TurnInterrupt,
            params: json!({"threadId": thread_id, "turnId": turn_id}),
        }
    }

    /// `thread/compact/start`：触发线程上下文压缩。
    pub fn thread_compact_start(epoch: u64, id: RequestId, thread_id: &str) -> Self {
        Self {
            epoch,
            id,
            method: ClientMethod::ThreadCompactStart,
            params: json!({"threadId": thread_id}),
        }
    }

    /// 序列化为无 `jsonrpc` 成员的 Codex 0.169.0 stdio envelope。
    pub fn to_wire(&self) -> Value {
        json!({
            "id": self.id.to_wire(),
            "method": self.method.as_str(),
            "params": self.params,
        })
    }
}

/// 出站闭集 client notification（仅 `initialized`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpcNotification {
    pub epoch: u64,
}

impl RpcNotification {
    pub fn initialized(epoch: u64) -> Self {
        Self { epoch }
    }

    pub fn to_wire(self) -> Value {
        json!({"method": "initialized"})
    }
}

/// 动态工具执行结果（`DynamicToolCallResponse` 形状，`Debug` 脱敏）。
#[derive(Clone, PartialEq, Eq)]
pub struct ToolCallResult {
    pub success: bool,
    pub content_items: Vec<String>,
}

impl fmt::Debug for ToolCallResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCallResult")
            .field("success", &self.success)
            .field("content_items_count", &self.content_items.len())
            .finish()
    }
}

impl ToolCallResult {
    pub fn text(success: bool, text: impl Into<String>) -> Self {
        Self {
            success,
            content_items: vec![text.into()],
        }
    }

    pub fn to_wire(&self) -> Value {
        json!({
            "success": self.success,
            "contentItems": self
                .content_items
                .iter()
                .map(|text| json!({"type": "inputText", "text": text}))
                .collect::<Vec<_>>(),
        })
    }
}

/// client 对入站 `item/tool/call` 的一次性应答。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcResponse {
    pub epoch: u64,
    pub request_id: RequestId,
    pub result: ToolCallResult,
}

impl RpcResponse {
    pub fn tool_call(epoch: u64, request_id: RequestId, result: ToolCallResult) -> Self {
        Self {
            epoch,
            request_id,
            result,
        }
    }

    pub fn to_wire(&self) -> Value {
        json!({
            "id": self.request_id.to_wire(),
            "result": self.result.to_wire(),
        })
    }
}

/// 构造对被拒入站 `ServerRequest` 的 JSON-RPC 错误应答（`JSONRPCError` 形状，
/// 仅携带固定错误码字符串，无任何原始 payload）。
pub fn rpc_error_to_wire(request_id: &RequestId, code: RuntimeError) -> Value {
    json!({
        "id": request_id.to_wire(),
        "error": {
            "code": -32601,
            "message": code.code(),
        },
    })
}

/// 前向兼容：对原生模式下未知未来 `ServerRequest` 回传标准 JSON-RPC `-32601`，不断连。
pub fn rpc_unsupported_method_to_wire(request_id: &RequestId) -> Value {
    json!({
        "id": request_id.to_wire(),
        "error": {
            "code": -32601,
            "message": "method_not_found",
        },
    })
}

/// 构造原生 `ServerRequest` 的 JSON-RPC 成功应答帧。
pub fn rpc_result_to_wire(request_id: &RequestId, result: Value) -> Value {
    json!({
        "id": request_id.to_wire(),
        "result": result,
    })
}

/// 脱敏 `Debug` 文本容器：仅显示字节长度，绝不在日志/错误中输出正文。
#[derive(Clone, PartialEq, Eq)]
pub struct EventText(pub String);

impl fmt::Debug for EventText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("EventText").field(&self.0.len()).finish()
    }
}

/// 入站合法动态工具调用请求（`Debug` 脱敏，不输出 `arguments`）。
#[derive(Clone, PartialEq, Eq)]
pub struct CodexToolCallRequest {
    pub id: RequestId,
    pub thread_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub wire_tool: String,
    pub kaya_tool: String,
    pub arguments: Value,
}

impl fmt::Debug for CodexToolCallRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexToolCallRequest")
            .field("id", &self.id)
            .field("thread_id", &self.thread_id)
            .field("turn_id", &self.turn_id)
            .field("call_id", &self.call_id)
            .field("wire_tool", &self.wire_tool)
            .field("kaya_tool", &self.kaya_tool)
            .finish()
    }
}

/// `thread/started` 投影身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadIdentity {
    pub thread_id: String,
}

/// `turn/started` / `turn/completed` 投影身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnIdentity {
    pub thread_id: String,
    pub turn_id: String,
}

/// `item/started` / `item/completed` 投影身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemIdentity {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub item_type: String,
}

/// 原生流式输出增量类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexOutputDeltaKind {
    CommandExecution,
    FileChange,
    Plan,
}

/// 原生 Codex 活动 item 结构化投影（零内容 `Debug`，绝不输出命令、路径、输出、查询或计划正文）。
#[derive(Clone, PartialEq, Eq)]
pub enum CodexNativeItem {
    CommandExecution {
        command: String,
        cwd: String,
        status: String,
        exit_code: Option<i32>,
        aggregated_output: Option<String>,
        duration_ms: Option<i64>,
    },
    FileChange {
        status: String,
        paths: Vec<String>,
    },
    McpToolCall {
        server: String,
        tool: String,
        status: String,
        duration_ms: Option<i64>,
        error_message: Option<String>,
    },
    WebSearch {
        query: String,
    },
    CollabAgentToolCall {
        tool: String,
        status: String,
        receiver_count: usize,
        model: Option<String>,
    },
    Plan {
        text: String,
    },
}

impl fmt::Debug for CodexNativeItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CommandExecution {
                command,
                status,
                exit_code,
                aggregated_output,
                duration_ms,
                ..
            } => f
                .debug_struct("CommandExecution")
                .field("status", status)
                .field("exit_code", exit_code)
                .field("duration_ms", duration_ms)
                .field("command_len", &command.len())
                .field("output_len", &aggregated_output.as_ref().map(String::len))
                .finish(),
            Self::FileChange { status, paths } => f
                .debug_struct("FileChange")
                .field("status", status)
                .field("paths_count", &paths.len())
                .finish(),
            Self::McpToolCall {
                server,
                tool,
                status,
                duration_ms,
                error_message,
            } => f
                .debug_struct("McpToolCall")
                .field("server", server)
                .field("tool", tool)
                .field("status", status)
                .field("duration_ms", duration_ms)
                .field("has_error", &error_message.is_some())
                .finish(),
            Self::WebSearch { query } => f
                .debug_struct("WebSearch")
                .field("query_len", &query.len())
                .finish(),
            Self::CollabAgentToolCall {
                tool,
                status,
                receiver_count,
                model,
            } => f
                .debug_struct("CollabAgentToolCall")
                .field("tool", tool)
                .field("status", status)
                .field("receiver_count", receiver_count)
                .field("model", model)
                .finish(),
            Self::Plan { text } => f
                .debug_struct("Plan")
                .field("text_len", &text.len())
                .finish(),
        }
    }
}

/// 生产传输层向上投影的事件闭集。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexRpcEvent {
    ToolCall(CodexToolCallRequest),
    ThreadStarted {
        thread_id: String,
    },
    ThreadStatusChanged {
        thread_id: String,
        status: &'static str,
    },
    TurnStarted {
        thread_id: String,
        turn_id: String,
    },
    ItemStarted {
        item: ItemIdentity,
        agent_text: Option<EventText>,
    },
    ItemCompleted {
        item: ItemIdentity,
        agent_text: Option<EventText>,
    },
    AgentMessageDelta {
        thread_id: String,
        turn_id: String,
        item_id: String,
        delta: EventText,
    },
    ReasoningDelta {
        thread_id: String,
        turn_id: String,
        item_id: String,
        delta: EventText,
    },
    TurnCompleted {
        thread_id: String,
        turn_id: String,
        status: &'static str,
        error_code: Option<&'static str>,
    },
    TokenUsage {
        thread_id: String,
        turn_id: String,
        input_tokens: u64,
        output_tokens: u64,
    },
    TurnError {
        thread_id: String,
        turn_id: String,
        will_retry: bool,
        /// 固定零内容错误码（见 [`classify_codex_error_info`]）。
        error_code: &'static str,
    },
    RequestDenied {
        code: RuntimeError,
    },
    NativeItemStarted {
        item: ItemIdentity,
        native: CodexNativeItem,
    },
    NativeItemCompleted {
        item: ItemIdentity,
        native: CodexNativeItem,
    },
    NativeOutputDelta {
        thread_id: String,
        turn_id: String,
        item_id: String,
        kind: CodexOutputDeltaKind,
        delta: EventText,
    },
    NativeInteractionRequest(NativeInteractionRequest),
}

/// 入站 `ServerRequest` 的分类结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerRequestClass {
    ToolCall(CodexToolCallRequest),
    Denied(RuntimeError),
    NativeInteraction(NativeInteractionRequest),
    UnsupportedMethod,
}

fn is_bare_shell_tool(tool: &str) -> bool {
    let normalized = tool.trim().to_ascii_lowercase();
    SHELL_TOOL_MARKERS.contains(&normalized.as_str())
}

/// 按生产安全边界分类入站 `ServerRequest`。
///
/// - 策略拒绝（shell 方法/工具/namespace、非 `item/tool/call` 方法、非空 namespace、
///   缺少 `kaya_tool__` 前缀或不在当前回合 `allowed_wire_tools` 中）返回
///   `Ok(ServerRequestClass::Denied(code))`，由传输层立即回传 JSON-RPC error 并投影事件；
/// - 形状残缺（`item/tool/call` 缺 required 字段或字段类型错误）返回
///   `Err(RuntimeError::ProtocolError)`，直接终止连接。
pub fn classify_server_request(
    method: &str,
    params: &Value,
    allowed_wire_tools: &HashSet<String>,
) -> Result<ServerRequestClass, RuntimeError> {
    if SHELL_METHOD_PREFIXES
        .iter()
        .any(|prefix| method.starts_with(prefix))
    {
        return Ok(ServerRequestClass::Denied(RuntimeError::ShellDenied));
    }
    if method != SERVER_TOOL_CALL_METHOD {
        return Ok(ServerRequestClass::Denied(RuntimeError::ProtocolError));
    }

    let obj = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let call_id = required_map_str(obj, "callId")?.trim();
    if call_id.is_empty() {
        return Err(RuntimeError::ProtocolError);
    }
    let thread_id = required_map_str(obj, "threadId")?;
    let tool = required_map_str(obj, "tool")?;
    let turn_id = required_map_str(obj, "turnId")?;
    let arguments = obj
        .get("arguments")
        .cloned()
        .ok_or(RuntimeError::ProtocolError)?;
    let namespace = match obj.get("namespace") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(RuntimeError::ProtocolError),
    };

    if is_bare_shell_tool(tool) {
        return Ok(ServerRequestClass::Denied(RuntimeError::ShellDenied));
    }
    if let Some(ns) = namespace {
        if ns.trim().eq_ignore_ascii_case(SHELL_NAMESPACE) {
            return Ok(ServerRequestClass::Denied(RuntimeError::ShellDenied));
        }
        return Ok(ServerRequestClass::Denied(RuntimeError::ToolNotAllowlisted));
    }
    let Some(kaya_tool) = decode_wire_tool_name(tool) else {
        return Ok(ServerRequestClass::Denied(RuntimeError::ToolNotAllowlisted));
    };
    if !allowed_wire_tools.contains(tool) {
        return Ok(ServerRequestClass::Denied(RuntimeError::ToolNotAllowlisted));
    }

    Ok(ServerRequestClass::ToolCall(CodexToolCallRequest {
        id: RequestId::Int(0), // 由传输层填充实际 envelope id
        thread_id: thread_id.to_string(),
        turn_id: turn_id.to_string(),
        call_id: call_id.to_string(),
        wire_tool: tool.to_string(),
        kaya_tool: kaya_tool.to_string(),
        arguments,
    }))
}

/// 按协议模式分类入站 `ServerRequest`：
/// - `native_protocol == false`：严格复用 [`classify_server_request`] 闭集；
/// - `native_protocol == true`：保持 shell 方法前缀与 `item/tool/call` 严格边界，
///   解析 5 类原生交互请求为 `NativeInteraction`，对其余未知未来方法返回
///   `UnsupportedMethod`（由传输层回传 `-32601` 不断连）。
pub fn classify_server_request_with_mode(
    method: &str,
    params: &Value,
    allowed_wire_tools: &HashSet<String>,
    native_protocol: bool,
) -> Result<ServerRequestClass, RuntimeError> {
    if !native_protocol {
        return classify_server_request(method, params, allowed_wire_tools);
    }
    if SHELL_METHOD_PREFIXES
        .iter()
        .any(|prefix| method.starts_with(prefix))
    {
        return Ok(ServerRequestClass::Denied(RuntimeError::ShellDenied));
    }
    if method == SERVER_TOOL_CALL_METHOD {
        return classify_server_request(method, params, allowed_wire_tools);
    }
    if is_native_interaction_method(method) {
        return NativeInteractionRequest::parse(method, params)?
            .map(ServerRequestClass::NativeInteraction)
            .ok_or(RuntimeError::ProtocolError);
    }
    Ok(ServerRequestClass::UnsupportedMethod)
}

// ─── 19 条冻结官方 ServerNotification 的严格 v0.169.0 schema 校验 ────────────

fn required_map_object<'v>(
    obj: &'v Map<String, Value>,
    key: &str,
) -> Result<&'v Map<String, Value>, RuntimeError> {
    obj.get(key)
        .and_then(Value::as_object)
        .ok_or(RuntimeError::ProtocolError)
}

fn required_map_str<'v>(obj: &'v Map<String, Value>, key: &str) -> Result<&'v str, RuntimeError> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or(RuntimeError::ProtocolError)
}

fn required_map_i64(obj: &Map<String, Value>, key: &str) -> Result<i64, RuntimeError> {
    obj.get(key)
        .and_then(Value::as_i64)
        .ok_or(RuntimeError::ProtocolError)
}

fn required_map_bool(obj: &Map<String, Value>, key: &str) -> Result<bool, RuntimeError> {
    obj.get(key)
        .and_then(Value::as_bool)
        .ok_or(RuntimeError::ProtocolError)
}

fn required_map_array<'v>(
    obj: &'v Map<String, Value>,
    key: &str,
) -> Result<&'v Vec<Value>, RuntimeError> {
    obj.get(key)
        .and_then(Value::as_array)
        .ok_or(RuntimeError::ProtocolError)
}

fn validate_item_shell_with_mode(
    item: &Map<String, Value>,
    native_protocol: bool,
) -> Result<(String, String), RuntimeError> {
    let id = required_map_str(item, "id")?.to_string();
    let item_type = required_map_str(item, "type")?;
    if !native_protocol && !THREAD_ITEM_TYPES.contains(&item_type) {
        return Err(RuntimeError::ProtocolError);
    }
    Ok((id, item_type.to_string()))
}

fn opt_map_str(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, RuntimeError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(RuntimeError::ProtocolError),
    }
}

fn opt_map_i64(obj: &Map<String, Value>, key: &str) -> Result<Option<i64>, RuntimeError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_i64().map(Some).ok_or(RuntimeError::ProtocolError),
    }
}

fn parse_native_item(
    item_type: &str,
    item: &Map<String, Value>,
) -> Result<Option<CodexNativeItem>, RuntimeError> {
    match item_type {
        "commandExecution" => {
            let exit_code = match item.get("exitCode") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_i64()
                        .and_then(|n| i32::try_from(n).ok())
                        .ok_or(RuntimeError::ProtocolError)?,
                ),
            };
            Ok(Some(CodexNativeItem::CommandExecution {
                command: required_map_str(item, "command")?.to_owned(),
                cwd: required_map_str(item, "cwd")?.to_owned(),
                status: required_map_str(item, "status")?.to_owned(),
                exit_code,
                aggregated_output: opt_map_str(item, "aggregatedOutput")?,
                duration_ms: opt_map_i64(item, "durationMs")?,
            }))
        }
        "fileChange" => {
            let paths = required_map_array(item, "changes")?
                .iter()
                .map(|c| {
                    c.as_object()
                        .and_then(|m| m.get("path"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .ok_or(RuntimeError::ProtocolError)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some(CodexNativeItem::FileChange {
                status: required_map_str(item, "status")?.to_owned(),
                paths,
            }))
        }
        "mcpToolCall" => {
            let error_message = match item.get("error") {
                None | Some(Value::Null) => None,
                Some(Value::Object(err)) => Some(required_map_str(err, "message")?.to_owned()),
                Some(_) => return Err(RuntimeError::ProtocolError),
            };
            Ok(Some(CodexNativeItem::McpToolCall {
                server: required_map_str(item, "server")?.to_owned(),
                tool: required_map_str(item, "tool")?.to_owned(),
                status: required_map_str(item, "status")?.to_owned(),
                duration_ms: opt_map_i64(item, "durationMs")?,
                error_message,
            }))
        }
        "webSearch" => Ok(Some(CodexNativeItem::WebSearch {
            query: required_map_str(item, "query")?.to_owned(),
        })),
        "collabAgentToolCall" => {
            let receivers = required_map_array(item, "receiverThreadIds")?;
            if receivers.iter().any(|v| !v.is_string()) {
                return Err(RuntimeError::ProtocolError);
            }
            Ok(Some(CodexNativeItem::CollabAgentToolCall {
                tool: required_map_str(item, "tool")?.to_owned(),
                status: required_map_str(item, "status")?.to_owned(),
                receiver_count: receivers.len(),
                model: opt_map_str(item, "model")?,
            }))
        }
        "plan" => Ok(Some(CodexNativeItem::Plan {
            text: required_map_str(item, "text")?.to_owned(),
        })),
        _ => Ok(None),
    }
}

fn validate_thread_status(status: &Map<String, Value>) -> Result<&'static str, RuntimeError> {
    let status_type = required_map_str(status, "type")?;
    if !THREAD_STATUS_TYPES.contains(&status_type) {
        return Err(RuntimeError::ProtocolError);
    }
    if status_type == "active" && status.get("activeFlags").is_none() {
        return Err(RuntimeError::ProtocolError);
    }
    Ok(match status_type {
        "notLoaded" => "notLoaded",
        "idle" => "idle",
        "systemError" => "systemError",
        _ => "active",
    })
}

/// `thread/started`：校验正式 `Thread` 全部 13 个 required 字段并投影 `thread_id`。
pub fn validate_thread_started(params: &Value) -> Result<ThreadIdentity, RuntimeError> {
    let root = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let thread = required_map_object(root, "thread")?;
    required_map_str(thread, "cliVersion")?;
    required_map_i64(thread, "createdAt")?;
    required_map_str(thread, "cwd")?;
    required_map_bool(thread, "ephemeral")?;
    let id = required_map_str(thread, "id")?.to_string();
    required_map_str(thread, "modelProvider")?;
    required_map_str(thread, "preview")?;
    match thread.get("projectId") {
        Some(Value::String(_)) | Some(Value::Null) => {}
        _ => return Err(RuntimeError::ProtocolError),
    }
    required_map_str(thread, "sessionId")?;
    match thread.get("source") {
        Some(Value::String(source)) if SESSION_SOURCES.contains(&source.as_str()) => {}
        Some(Value::Object(source)) => {
            let Some(kind) = source.keys().next() else {
                return Err(RuntimeError::ProtocolError);
            };
            if source.len() != 1 || !matches!(kind.as_str(), "custom" | "subAgent") {
                return Err(RuntimeError::ProtocolError);
            }
        }
        _ => return Err(RuntimeError::ProtocolError),
    }
    let status = required_map_object(thread, "status")?;
    validate_thread_status(status)?;
    required_map_array(thread, "turns")?;
    required_map_i64(thread, "updatedAt")?;
    Ok(ThreadIdentity { thread_id: id })
}

/// `thread/status/changed`：校验并投影 `(thread_id, status)`。
pub fn validate_thread_status_changed(
    params: &Value,
) -> Result<(String, &'static str), RuntimeError> {
    let root = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let thread_id = required_map_str(root, "threadId")?.to_string();
    let status = required_map_object(root, "status")?;
    let status_type = validate_thread_status(status)?;
    Ok((thread_id, status_type))
}

fn validate_turn_notification(
    params: &Value,
) -> Result<(TurnIdentity, &'static str), RuntimeError> {
    let root = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let thread_id = required_map_str(root, "threadId")?.to_string();
    let turn = required_map_object(root, "turn")?;
    let turn_id = required_map_str(turn, "id")?.to_string();
    required_map_array(turn, "items")?;
    let status = required_map_str(turn, "status")?;
    if !TURN_STATUSES.contains(&status) {
        return Err(RuntimeError::ProtocolError);
    }
    let status_static = match status {
        "completed" => "completed",
        "interrupted" => "interrupted",
        "failed" => "failed",
        _ => "inProgress",
    };
    Ok((TurnIdentity { thread_id, turn_id }, status_static))
}

/// `turn/started`：严格验形并投影 `TurnIdentity`。
pub fn validate_turn_started(params: &Value) -> Result<TurnIdentity, RuntimeError> {
    validate_turn_notification(params).map(|(identity, _)| identity)
}

/// `turn/completed`：投影回合身份、终态与可选闭集错误码；拒绝非终态（含 `inProgress`）。
pub fn validate_turn_completed(
    params: &Value,
) -> Result<(TurnIdentity, &'static str, Option<&'static str>), RuntimeError> {
    let (identity, status) = validate_turn_notification(params)?;
    if !TERMINAL_TURN_STATUSES.contains(&status) {
        return Err(RuntimeError::ProtocolError);
    }
    let error_code = match params["turn"].get("error") {
        None | Some(Value::Null) => None,
        Some(Value::Object(error)) => {
            required_map_str(error, "message")?;
            Some(classify_codex_error_info(error.get("codexErrorInfo")))
        }
        Some(_) => return Err(RuntimeError::ProtocolError),
    };
    Ok((identity, status, error_code))
}

/// `item/started`：投影身份与 Codex 可能已收到的初始助手正文。
pub fn validate_item_started(
    params: &Value,
) -> Result<(ItemIdentity, Option<EventText>), RuntimeError> {
    validate_item_started_with_mode(params, false).map(|(id, text, _)| (id, text))
}

/// `item/completed`：除身份外，只为助手消息投影完成态正文，供无增量或缺尾段时恢复。
pub fn validate_item_completed(
    params: &Value,
) -> Result<(ItemIdentity, Option<EventText>), RuntimeError> {
    validate_item_completed_with_mode(params, false).map(|(id, text, _)| (id, text))
}

/// `item/started`（按协议模式切换严格闭集 vs 原生前向兼容及活动投影）。
pub fn validate_item_started_with_mode(
    params: &Value,
    native_protocol: bool,
) -> Result<(ItemIdentity, Option<EventText>, Option<CodexNativeItem>), RuntimeError> {
    validate_item_notification_with_mode(params, "startedAtMs", native_protocol)
}

/// `item/completed`（按协议模式切换严格闭集 vs 原生前向兼容及活动投影）。
pub fn validate_item_completed_with_mode(
    params: &Value,
    native_protocol: bool,
) -> Result<(ItemIdentity, Option<EventText>, Option<CodexNativeItem>), RuntimeError> {
    validate_item_notification_with_mode(params, "completedAtMs", native_protocol)
}

fn validate_item_notification_with_mode(
    params: &Value,
    timestamp_key: &str,
    native_protocol: bool,
) -> Result<(ItemIdentity, Option<EventText>, Option<CodexNativeItem>), RuntimeError> {
    let root = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let thread_id = required_map_str(root, "threadId")?.to_string();
    let turn_id = required_map_str(root, "turnId")?.to_string();
    if native_protocol {
        match root.get(timestamp_key) {
            None => {}
            Some(v) if v.as_i64().is_some() => {}
            Some(_) => return Err(RuntimeError::ProtocolError),
        }
    } else {
        required_map_i64(root, timestamp_key)?;
    }
    match root.get("contentTokenCount") {
        None | Some(Value::Null) => {}
        Some(value) if value.as_u64().is_some() => {}
        Some(_) => return Err(RuntimeError::ProtocolError),
    }
    let item = required_map_object(root, "item")?;
    let (item_id, item_type) = validate_item_shell_with_mode(item, native_protocol)?;
    let agent_text = if item_type == "agentMessage" {
        item.get("text")
            .map(|text| {
                text.as_str()
                    .map(|text| EventText(text.to_owned()))
                    .ok_or(RuntimeError::ProtocolError)
            })
            .transpose()?
    } else {
        None
    };
    let native_item = if native_protocol {
        parse_native_item(&item_type, item)?
    } else {
        None
    };
    Ok((
        ItemIdentity {
            thread_id,
            turn_id,
            item_id,
            item_type,
        },
        agent_text,
        native_item,
    ))
}

/// `item/{commandExecution,fileChange}/outputDelta` 与 `item/plan/delta`：严格校验四元组并脱敏封装。
pub fn validate_native_output_delta(
    params: &Value,
) -> Result<(TurnIdentity, String, EventText), RuntimeError> {
    validate_agent_message_delta(params)
}

/// `item/agentMessage/delta`：校验 required `threadId`/`turnId`/`itemId`/`delta`，正文封入 `EventText`。
pub fn validate_agent_message_delta(
    params: &Value,
) -> Result<(TurnIdentity, String, EventText), RuntimeError> {
    let root = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let thread_id = required_map_str(root, "threadId")?.to_string();
    let turn_id = required_map_str(root, "turnId")?.to_string();
    let item_id = required_map_str(root, "itemId")?.to_string();
    let delta = required_map_str(root, "delta")?.to_string();
    Ok((
        TurnIdentity { thread_id, turn_id },
        item_id,
        EventText(delta),
    ))
}

/// `error`：仅投影身份、是否重试和闭集错误码。
pub fn validate_turn_error(
    params: &Value,
) -> Result<(String, String, bool, &'static str), RuntimeError> {
    let root = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let thread_id = required_map_str(root, "threadId")?.to_string();
    let turn_id = required_map_str(root, "turnId")?.to_string();
    let will_retry = required_map_bool(root, "willRetry")?;
    let error = required_map_object(root, "error")?;
    required_map_str(error, "message")?;
    let error_code = classify_codex_error_info(error.get("codexErrorInfo"));
    Ok((thread_id, turn_id, will_retry, error_code))
}

/// 将 `TurnError.error.codexErrorInfo` 投影为固定零内容 snake_case 错误码闭集：
/// 字符串枚举与对象变体只取变体名，绝不携带 message、HTTP 正文或任意自由文本；
/// 缺失或未知变体一律归为 `other`。
pub fn classify_codex_error_info(info: Option<&Value>) -> &'static str {
    let variant = match info {
        Some(Value::String(s)) => s.as_str(),
        Some(Value::Object(obj)) if obj.len() == 1 => obj.keys().next().map_or("", String::as_str),
        _ => "",
    };
    match variant {
        "contextWindowExceeded" => "context_window_exceeded",
        "sessionBudgetExceeded" => "session_budget_exceeded",
        "usageLimitExceeded" => "usage_limit_exceeded",
        "rateLimitExceeded" => "rate_limit_exceeded",
        "serverOverloaded" | "flexUnavailable" | "policyCapacityUnavailable" => "server_overloaded",
        "modelNotFound" => "model_not_found",
        "internalServerError" => "internal_server_error",
        "unauthorized" => "unauthorized",
        "badRequest" => "bad_request",
        "httpConnectionFailed" | "responseStreamConnectionFailed" => "connection_failed",
        "responseStreamDisconnected" => "stream_disconnected",
        "responseTooManyFailedAttempts" => "too_many_failed_attempts",
        _ => "other",
    }
}

/// `thread/tokenUsage/updated`：校验并投影 `tokenUsage.last.{inputTokens, outputTokens}`。
pub fn validate_token_usage(params: &Value) -> Result<(String, String, u64, u64), RuntimeError> {
    let root = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let thread_id = required_map_str(root, "threadId")?.to_string();
    let turn_id = required_map_str(root, "turnId")?.to_string();
    let usage = required_map_object(root, "tokenUsage")?;
    let last = required_map_object(usage, "last")?;
    let input_tokens = last
        .get("inputTokens")
        .and_then(Value::as_u64)
        .ok_or(RuntimeError::ProtocolError)?;
    let output_tokens = last
        .get("outputTokens")
        .and_then(Value::as_u64)
        .ok_or(RuntimeError::ProtocolError)?;
    Ok((thread_id, turn_id, input_tokens, output_tokens))
}

/// `remoteControl/status/changed`：严格验形后零内容忽略。
pub fn validate_remote_control_status(params: &Value) -> Result<(), RuntimeError> {
    let obj = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    required_map_str(obj, "installationId")?;
    required_map_str(obj, "serverName")?;
    let status = required_map_str(obj, "status")?;
    if !REMOTE_CONTROL_STATUSES.contains(&status) {
        return Err(RuntimeError::ProtocolError);
    }
    match obj.get("environmentId") {
        None | Some(Value::Null) | Some(Value::String(_)) => Ok(()),
        Some(_) => Err(RuntimeError::ProtocolError),
    }
}

/// `warning`：严格验形后零内容忽略。
pub fn validate_warning(params: &Value) -> Result<(), RuntimeError> {
    let obj = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    required_map_str(obj, "message")?;
    match obj.get("threadId") {
        None | Some(Value::Null) | Some(Value::String(_)) => Ok(()),
        Some(_) => Err(RuntimeError::ProtocolError),
    }
}

/// `account/rateLimits/updated`：严格验形后零内容忽略。
pub fn validate_account_rate_limits_updated(params: &Value) -> Result<(), RuntimeError> {
    let obj = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    required_map_object(obj, "rateLimits")?;
    Ok(())
}

/// `thread/readState/changed`：严格验形后零内容忽略。
pub fn validate_thread_read_state_changed(params: &Value) -> Result<(), RuntimeError> {
    let obj = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    required_map_str(obj, "threadId")?;
    required_map_object(obj, "readState")?;
    Ok(())
}

/// `thread/goal/cleared`：严格验形后零内容忽略。
pub fn validate_thread_goal_cleared(params: &Value) -> Result<(), RuntimeError> {
    let obj = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    required_map_str(obj, "threadId")?;
    Ok(())
}

/// `deprecationNotice`：严格验形后零内容忽略。
pub fn validate_deprecation_notice(params: &Value) -> Result<(), RuntimeError> {
    let obj = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    required_map_str(obj, "summary")?;
    match obj.get("details") {
        None | Some(Value::Null) | Some(Value::String(_)) => Ok(()),
        Some(_) => Err(RuntimeError::ProtocolError),
    }
}

/// `thread/settings/updated`：按冻结 v0.169.0 schema 严格验形后零内容忽略。
pub fn validate_thread_settings_updated(params: &Value) -> Result<(), RuntimeError> {
    let root = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    required_map_str(root, "threadId")?;
    let settings = required_map_object(root, "threadSettings")?;

    match settings.get("approvalPolicy") {
        Some(Value::String(value)) if ASK_FOR_APPROVAL_VALUES.contains(&value.as_str()) => {}
        Some(Value::Object(obj)) if obj.len() == 1 => {
            let granular = required_map_object(obj, "granular")?;
            for key in ["mcp_elicitations", "rules", "sandbox_approval"] {
                required_map_bool(granular, key)?;
            }
            for key in ["request_permissions", "skill_approval"] {
                match granular.get(key) {
                    None | Some(Value::Bool(_)) => {}
                    Some(_) => return Err(RuntimeError::ProtocolError),
                }
            }
        }
        _ => return Err(RuntimeError::ProtocolError),
    }

    let reviewer = required_map_str(settings, "approvalsReviewer")?;
    if !APPROVALS_REVIEWERS.contains(&reviewer) {
        return Err(RuntimeError::ProtocolError);
    }

    let collaboration = required_map_object(settings, "collaborationMode")?;
    let mode = required_map_str(collaboration, "mode")?;
    if !COLLABORATION_MODES.contains(&mode) {
        return Err(RuntimeError::ProtocolError);
    }
    let collaboration_settings = required_map_object(collaboration, "settings")?;
    required_map_str(collaboration_settings, "model")?;
    for key in ["developer_instructions", "reasoning_effort"] {
        match collaboration_settings.get(key) {
            None | Some(Value::Null) | Some(Value::String(_)) => {}
            Some(_) => return Err(RuntimeError::ProtocolError),
        }
    }

    required_map_str(settings, "cwd")?;
    required_map_str(settings, "model")?;
    required_map_str(settings, "modelProvider")?;

    let sandbox = required_map_object(settings, "sandboxPolicy")?;
    let sandbox_type = required_map_str(sandbox, "type")?;
    if !SANDBOX_POLICY_TYPES.contains(&sandbox_type) {
        return Err(RuntimeError::ProtocolError);
    }

    for key in ["effort", "summary", "personality", "serviceTier"] {
        match settings.get(key) {
            None | Some(Value::Null) | Some(Value::String(_)) => {}
            Some(_) => return Err(RuntimeError::ProtocolError),
        }
    }
    match settings.get("environments") {
        None | Some(Value::Null) | Some(Value::Array(_)) => {}
        Some(_) => return Err(RuntimeError::ProtocolError),
    }
    if let Some(ids) = settings.get("disabledPluginIds") {
        let ids = ids.as_array().ok_or(RuntimeError::ProtocolError)?;
        if ids.iter().any(|value| !value.is_string()) {
            return Err(RuntimeError::ProtocolError);
        }
    }
    match settings.get("multiAgentMode") {
        None => {}
        Some(Value::String(value)) if MULTI_AGENT_MODES.contains(&value.as_str()) => {}
        Some(Value::Object(obj))
            if obj.len() == 1 && obj.get("custom").and_then(Value::as_str).is_some() => {}
        Some(_) => return Err(RuntimeError::ProtocolError),
    }

    Ok(())
}

fn validate_reasoning_identity(
    params: &Value,
    index_key: &str,
) -> Result<(TurnIdentity, String), RuntimeError> {
    let obj = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let thread_id = required_map_str(obj, "threadId")?.to_string();
    let turn_id = required_map_str(obj, "turnId")?.to_string();
    let item_id = required_map_str(obj, "itemId")?.to_string();
    required_map_i64(obj, index_key)?;
    Ok((TurnIdentity { thread_id, turn_id }, item_id))
}

/// `item/reasoning/summaryPartAdded`：始终严格验形（元数据标记，不生成文本事件）。
pub fn validate_reasoning_summary_part_added(params: &Value) -> Result<(), RuntimeError> {
    validate_reasoning_identity(params, "summaryIndex").map(|_| ())
}

/// `item/reasoning/summaryTextDelta`：始终严格验形并投影脱敏 `EventText`。
pub fn validate_reasoning_summary_text_delta(
    params: &Value,
) -> Result<(TurnIdentity, String, EventText), RuntimeError> {
    let (identity, item_id) = validate_reasoning_identity(params, "summaryIndex")?;
    let root = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let delta = required_map_str(root, "delta")?.to_string();
    Ok((identity, item_id, EventText(delta)))
}

/// `item/reasoning/textDelta`：始终严格验形并投影脱敏 `EventText`。
pub fn validate_reasoning_text_delta(
    params: &Value,
) -> Result<(TurnIdentity, String, EventText), RuntimeError> {
    let (identity, item_id) = validate_reasoning_identity(params, "contentIndex")?;
    let root = params.as_object().ok_or(RuntimeError::ProtocolError)?;
    let delta = required_map_str(root, "delta")?.to_string();
    Ok((identity, item_id, EventText(delta)))
}

#[cfg(test)]
#[path = "codex_protocol_native_test.rs"]
mod native_test;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;

    #[test]
    fn wire_tool_prefix_prevents_builtin_collision_and_rejects_bare_shell_or_namespace() {
        assert_eq!(encode_wire_tool_name("run_shell"), "kaya_tool__run_shell");
        assert_eq!(
            decode_wire_tool_name("kaya_tool__run_shell"),
            Some("run_shell")
        );
        assert_eq!(decode_wire_tool_name("run_shell"), None);
        assert_eq!(decode_wire_tool_name("kaya_tool__"), None);

        let allow: HashSet<String> = [encode_wire_tool_name("run_shell")].into_iter().collect();

        // 裸 shell 标记即使在 allowlist 存在带前缀工具时也必须拒绝为 ShellDenied。
        for bare_shell in ["shell", "SHELL", " exec ", "exec_command", "run_shell"] {
            let res = classify_server_request(
                SERVER_TOOL_CALL_METHOD,
                &json!({
                    "arguments": {},
                    "callId": "c-1",
                    "namespace": null,
                    "threadId": "t-1",
                    "tool": bare_shell,
                    "turnId": "u-1",
                }),
                &allow,
            );
            assert_eq!(
                res,
                Ok(ServerRequestClass::Denied(RuntimeError::ShellDenied)),
                "bare shell marker {bare_shell:?} must be denied as ShellDenied"
            );
        }

        // 带 namespace="shell"（不区分大小写）即使工具名有前缀也必须 ShellDenied。
        let res = classify_server_request(
            SERVER_TOOL_CALL_METHOD,
            &json!({
                "arguments": {},
                "callId": "c-2",
                "namespace": "Shell",
                "threadId": "t-1",
                "tool": "kaya_tool__run_shell",
                "turnId": "u-1",
            }),
            &allow,
        );
        assert_eq!(
            res,
            Ok(ServerRequestClass::Denied(RuntimeError::ShellDenied))
        );

        // 任何其它非 null namespace（如 "function" / "mcp" / ""）必须拒绝为 ToolNotAllowlisted。
        for ns in ["function", "mcp", ""] {
            let res = classify_server_request(
                SERVER_TOOL_CALL_METHOD,
                &json!({
                    "arguments": {},
                    "callId": "c-3",
                    "namespace": ns,
                    "threadId": "t-1",
                    "tool": "kaya_tool__run_shell",
                    "turnId": "u-1",
                }),
                &allow,
            );
            assert_eq!(
                res,
                Ok(ServerRequestClass::Denied(RuntimeError::ToolNotAllowlisted)),
                "non-null namespace {ns:?} must be denied"
            );
        }

        // 未在当前回合 allowlist 中的带前缀工具必须拒绝为 ToolNotAllowlisted。
        let res = classify_server_request(
            SERVER_TOOL_CALL_METHOD,
            &json!({
                "arguments": {"text": "ls"},
                "callId": "c-4",
                "namespace": null,
                "threadId": "t-1",
                "tool": "kaya_tool__terminal_write",
                "turnId": "u-1",
            }),
            &allow,
        );
        assert_eq!(
            res,
            Ok(ServerRequestClass::Denied(RuntimeError::ToolNotAllowlisted))
        );

        // 无 kaya_tool__ 前缀的普通工具即使误放进 allowlist 也必须拒绝。
        let bogus_allow: HashSet<String> = ["probe_env".to_string()].into_iter().collect();
        let res = classify_server_request(
            SERVER_TOOL_CALL_METHOD,
            &json!({
                "arguments": {},
                "callId": "c-5",
                "threadId": "t-1",
                "tool": "probe_env",
                "turnId": "u-1",
            }),
            &bogus_allow,
        );
        assert_eq!(
            res,
            Ok(ServerRequestClass::Denied(RuntimeError::ToolNotAllowlisted))
        );

        // shell 方法前缀拒绝为 ShellDenied；其它非 item/tool/call 方法拒绝为 ProtocolError。
        assert_eq!(
            classify_server_request("command/exec", &json!({}), &allow),
            Ok(ServerRequestClass::Denied(RuntimeError::ShellDenied))
        );
        assert_eq!(
            classify_server_request("command/exec/write", &json!({}), &allow),
            Ok(ServerRequestClass::Denied(RuntimeError::ShellDenied))
        );
        assert_eq!(
            classify_server_request("thread/shellCommand", &json!({}), &allow),
            Ok(ServerRequestClass::Denied(RuntimeError::ShellDenied))
        );
        assert_eq!(
            classify_server_request("item/commandExecution/requestApproval", &json!({}), &allow),
            Ok(ServerRequestClass::Denied(RuntimeError::ProtocolError))
        );
        assert_eq!(
            classify_server_request("mcpServer/elicitation/request", &json!({}), &allow),
            Ok(ServerRequestClass::Denied(RuntimeError::ProtocolError))
        );

        // 畸形 params（缺字段、类型错误、非法 namespace 类型）必须返回 Err(ProtocolError)。
        for bad_params in [
            json!("not-object"),
            json!({"callId": "c-1", "threadId": "t-1", "tool": "kaya_tool__run_shell", "turnId": "u-1"}),
            json!({"arguments": {}, "callId": 1, "threadId": "t-1", "tool": "kaya_tool__run_shell", "turnId": "u-1"}),
            json!({"arguments": {}, "callId": "c-1", "namespace": 7, "threadId": "t-1", "tool": "kaya_tool__run_shell", "turnId": "u-1"}),
        ] {
            assert_eq!(
                classify_server_request(SERVER_TOOL_CALL_METHOD, &bad_params, &allow),
                Err(RuntimeError::ProtocolError),
                "malformed params must return Err(ProtocolError): {bad_params}"
            );
        }

        // 合法带前缀且在 allowlist 中的调用（namespace 缺省或 null）放行并解码 kaya_tool。
        let ok = classify_server_request(
            SERVER_TOOL_CALL_METHOD,
            &json!({
                "arguments": {"command": "pwd"},
                "callId": "c-6",
                "namespace": null,
                "threadId": "t-1",
                "tool": "kaya_tool__run_shell",
                "turnId": "u-1",
            }),
            &allow,
        )
        .expect("allowed prefixed tool call must succeed");
        match ok {
            ServerRequestClass::ToolCall(req) => {
                assert_eq!(req.thread_id, "t-1");
                assert_eq!(req.turn_id, "u-1");
                assert_eq!(req.call_id, "c-6");
                assert_eq!(req.wire_tool, "kaya_tool__run_shell");
                assert_eq!(req.kaya_tool, "run_shell");
                assert_eq!(req.arguments, json!({"command": "pwd"}));
                let dbg = format!("{req:?}");
                assert!(!dbg.contains("pwd"), "Debug must redact arguments: {dbg}");
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn thread_start_encodes_dynamic_tools_with_prefix_and_no_fallback() {
        let tools = vec![
            ToolDefinition {
                name: "probe_env".to_string(),
                description: "Inspect host env".to_string(),
                parameters: json!({"type": "object", "properties": {}, "required": []}),
            },
            ToolDefinition {
                name: "run_shell".to_string(),
                description: "Run command".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"command": {"type": "string"}},
                    "required": ["command"]
                }),
            },
        ];

        let req = RpcRequest::thread_start(
            3,
            RequestId::Int(10),
            &ThreadStartSpec {
                cwd: "/tmp/kaya-work",
                model: "kaya/deepseek-v4.1-flash",
                model_provider: "kaya_gateway",
                ephemeral: false,
                base_instructions: Some("You are Kaya."),
                developer_instructions: Some("Follow strict workspace rules."),
                tools: &tools,
            },
        );
        assert_eq!(req.method, ClientMethod::ThreadStart);
        let wire = req.to_wire();
        assert!(wire.get("jsonrpc").is_none());
        assert_eq!(wire["params"]["baseInstructions"], json!("You are Kaya."));
        assert_eq!(wire["id"], json!(10));
        assert_eq!(wire["method"], json!("thread/start"));
        assert_eq!(wire["params"]["allowProviderModelFallback"], json!(false));
        assert_eq!(wire["params"]["cwd"], json!("/tmp/kaya-work"));
        assert_eq!(wire["params"]["model"], json!("kaya/deepseek-v4.1-flash"));
        assert_eq!(wire["params"]["modelProvider"], json!("kaya_gateway"));
        assert_eq!(wire["params"]["ephemeral"], json!(false));
        assert_eq!(
            wire["params"]["developerInstructions"],
            json!("Follow strict workspace rules.")
        );
        assert_eq!(
            wire["params"]["dynamicTools"],
            json!([
                {
                    "type": "function",
                    "name": "kaya_tool__probe_env",
                    "description": "Inspect host env",
                    "inputSchema": {"type": "object", "properties": {}, "required": []}
                },
                {
                    "type": "function",
                    "name": "kaya_tool__run_shell",
                    "description": "Run command",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"command": {"type": "string"}},
                        "required": ["command"]
                    }
                }
            ])
        );

        // 空 instructions 与空 tools 不注入多余字段。
        let minimal = RpcRequest::thread_start(
            3,
            RequestId::Int(11),
            &ThreadStartSpec {
                cwd: "/tmp/kaya-work",
                model: "kaya/deepseek-v4.1-flash",
                model_provider: "kaya_gateway",
                ephemeral: true,
                base_instructions: Some("  "),
                developer_instructions: Some(""),
                tools: &[],
            },
        );
        let min_params = minimal.params.as_object().expect("params object");
        assert!(min_params.get("baseInstructions").is_none());
        assert!(min_params.get("developerInstructions").is_none());
        assert_eq!(
            min_params.get("allowProviderModelFallback"),
            Some(&json!(false))
        );
        assert_eq!(min_params.get("ephemeral"), Some(&json!(true)));
        assert!(min_params.get("dynamicTools").is_none());
    }

    #[test]
    fn turn_start_includes_inline_images_and_optional_effort() {
        let images = vec![ImageAttachment {
            mime: "image/png".to_string(),
            data_base64: "iVBORw0KGgo=".to_string(),
        }];

        let req = RpcRequest::turn_start(
            5,
            RequestId::Str("req-1".to_string()),
            &TurnStartSpec {
                thread_id: "thr-1",
                text: "描述这张图",
                images: &images,
                effort: Some("high"),
                reply_language: Some(Locale::ZhCn),
            },
        );
        assert_eq!(req.method, ClientMethod::TurnStart);
        let wire = req.to_wire();
        assert!(wire.get("jsonrpc").is_none());
        assert_eq!(wire["id"], json!("req-1"));
        assert_eq!(wire["method"], json!("turn/start"));
        assert_eq!(wire["params"]["threadId"], json!("thr-1"));
        assert_eq!(
            wire["params"]["input"],
            json!([
                {"type": "text", "text": "描述这张图"},
                {"type": "image", "url": "data:image/png;base64,iVBORw0KGgo="}
            ])
        );
        assert_eq!(wire["params"]["effort"], json!("high"));
        let context = wire["params"]["additionalContext"].as_object().unwrap();
        let (key, language) = context.iter().next().unwrap();
        assert!(key.starts_with("kaya_reply_language_"));
        assert_eq!(language["kind"], "application");
        assert!(language["value"]
            .as_str()
            .unwrap()
            .contains("Simplified Chinese"));

        // 无图片且 effort=None 时不含 effort 字段。
        let plain = RpcRequest::turn_start(
            5,
            RequestId::Int(2),
            &TurnStartSpec {
                thread_id: "thr-1",
                text: "hello",
                images: &[],
                effort: None,
                reply_language: None,
            },
        );
        assert_eq!(
            plain.params,
            json!({
                "threadId": "thr-1",
                "input": [{"type": "text", "text": "hello"}]
            })
        );
    }

    #[test]
    fn production_protocol_map_matches_pinned_v0_169_0_allowlist() {
        let map_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/codex-app-server/v0.169.0/protocol-map.json");
        let raw = std::fs::read_to_string(&map_path).expect("read pinned protocol-map.json");
        let doc: Value = serde_json::from_str(&raw).expect("parse pinned protocol-map.json");
        let rows = doc["server_notifications"]
            .as_array()
            .expect("server_notifications array");

        let mut map_allowed = BTreeSet::new();
        let mut map_denied = BTreeSet::new();
        for row in rows {
            let method = row["method"].as_str().expect("method string");
            let allowed = row["allowed"].as_bool().expect("allowed bool");
            if allowed {
                assert!(
                    map_allowed.insert(method.to_string()),
                    "duplicate allowed notification {method}"
                );
            } else {
                map_denied.insert(method.to_string());
            }
        }
        assert_eq!(
            map_allowed.len(),
            19,
            "pinned v0.169.0 map must allow 19 notifications"
        );

        let mut rust_projected = BTreeSet::new();
        for method in ALLOWED_PROJECTED_SERVER_NOTIFICATIONS {
            assert!(
                rust_projected.insert((*method).to_string()),
                "duplicate projected notification {method}"
            );
        }
        let mut rust_ignored = BTreeSet::new();
        for method in ALLOWED_IGNORED_SERVER_NOTIFICATIONS {
            assert!(
                rust_ignored.insert((*method).to_string()),
                "duplicate ignored notification {method}"
            );
        }
        assert!(
            rust_projected.is_disjoint(&rust_ignored),
            "projected and ignored server notification lists must be disjoint"
        );

        let rust_union: BTreeSet<String> = rust_projected.union(&rust_ignored).cloned().collect();
        assert_eq!(
            rust_union, map_allowed,
            "production Rust server notification allowlist drifted from pinned v0.169.0 protocol-map.json"
        );
        assert!(
            rust_union.is_disjoint(&map_denied),
            "denied notifications must never appear in Rust allowlist"
        );
    }

    #[test]
    fn client_request_constructors_deadlines_and_debug_redaction_match_contract() {
        assert_eq!(ClientMethod::Initialize.deadline(), Duration::from_secs(10));
        assert_eq!(
            ClientMethod::TurnInterrupt.deadline(),
            Duration::from_secs(5)
        );
        for method in [
            ClientMethod::ThreadStart,
            ClientMethod::ThreadResume,
            ClientMethod::TurnStart,
            ClientMethod::ThreadCompactStart,
            ClientMethod::ConfigRead,
            ClientMethod::ModelProviderList,
        ] {
            assert_eq!(method.deadline(), Duration::from_secs(30));
        }

        let init = RpcRequest::initialize(1, RequestId::Int(1), "kaya", "3.3.2");
        assert_eq!(
            init.to_wire(),
            json!({
                "id": 1,
                "method": "initialize",
                "params": {
                    "clientInfo": {"name": "kaya", "version": "3.3.2"},
                    "capabilities": {"experimentalApi": true}
                }
            })
        );
        assert_eq!(
            RpcRequest::config_read(1, RequestId::Int(2)).to_wire(),
            json!({"id": 2, "method": "config/read", "params": {"cwd": null, "includeLayers": false}})
        );
        assert_eq!(
            RpcRequest::model_provider_list(1, RequestId::Int(3)).to_wire(),
            json!({"id": 3, "method": "modelProvider/list", "params": {}})
        );
        assert_eq!(
            RpcRequest::thread_resume(1, RequestId::Int(4), "thr-1").to_wire(),
            json!({"id": 4, "method": "thread/resume", "params": {"threadId": "thr-1"}})
        );
        assert_eq!(
            RpcRequest::turn_interrupt(1, RequestId::Int(5), "thr-1", "turn-1").to_wire(),
            json!({"id": 5, "method": "turn/interrupt", "params": {"threadId": "thr-1", "turnId": "turn-1"}})
        );
        assert_eq!(
            RpcRequest::thread_compact_start(1, RequestId::Int(6), "thr-1").to_wire(),
            json!({"id": 6, "method": "thread/compact/start", "params": {"threadId": "thr-1"}})
        );
        assert_eq!(
            RpcNotification::initialized(1).to_wire(),
            json!({"method": "initialized"})
        );
        assert_eq!(
            rpc_error_to_wire(&RequestId::Int(9), RuntimeError::ShellDenied),
            json!({"id": 9, "error": {"code": -32601, "message": "shell_denied"}})
        );

        // 零内容脱敏验证：EventText / ToolCallResult / RpcRequest / TurnStartSpec Debug 不泄漏正文。
        let secret = "TOP_SECRET_USER_PROMPT_PAYLOAD";
        let ev_text = EventText(secret.to_string());
        assert_eq!(
            format!("{ev_text:?}"),
            format!("EventText({})", secret.len())
        );
        assert!(!format!("{ev_text:?}").contains(secret));

        let tool_res = ToolCallResult::text(true, secret);
        assert!(!format!("{tool_res:?}").contains(secret));

        let turn_spec = TurnStartSpec {
            thread_id: "thr-1",
            text: secret,
            images: &[],
            effort: None,
            reply_language: None,
        };
        assert!(!format!("{turn_spec:?}").contains(secret));
        let turn_req = RpcRequest::turn_start(1, RequestId::Int(7), &turn_spec);
        assert!(!format!("{turn_req:?}").contains(secret));
    }

    #[test]
    fn turn_completed_rejects_in_progress_while_turn_started_accepts_it() {
        let in_progress = json!({
            "threadId": "thr-1",
            "turn": {"id": "turn-1", "items": [], "status": "inProgress"}
        });
        assert_eq!(
            validate_turn_started(&in_progress),
            Ok(TurnIdentity {
                thread_id: "thr-1".to_string(),
                turn_id: "turn-1".to_string(),
            })
        );
        assert_eq!(
            validate_turn_completed(&in_progress),
            Err(RuntimeError::ProtocolError)
        );

        for status in ["completed", "interrupted", "failed"] {
            let terminal = json!({
                "threadId": "thr-1",
                "turn": {"id": "turn-1", "items": [], "status": status}
            });
            let (id, got_status, err) =
                validate_turn_completed(&terminal).expect("terminal status must pass");
            assert_eq!(id.thread_id, "thr-1");
            assert_eq!(id.turn_id, "turn-1");
            assert_eq!(got_status, status);
            assert_eq!(err, None);
        }
    }

    #[test]
    fn classify_server_request_rejects_empty_call_id_and_attach_handoff_has_no_leading_indent() {
        let mut allowed = HashSet::new();
        allowed.insert("kaya_tool__probe_env".to_string());
        for empty in ["", "   \t\n "] {
            let err = classify_server_request(
                SERVER_TOOL_CALL_METHOD,
                &json!({
                    "callId": empty,
                    "threadId": "thr-1",
                    "turnId": "turn-1",
                    "tool": "kaya_tool__probe_env",
                    "arguments": {}
                }),
                &allowed,
            )
            .unwrap_err();
            assert_eq!(err, RuntimeError::ProtocolError);
        }
        let mut req = RpcRequest::turn_start(
            1,
            RequestId::Int(2),
            &TurnStartSpec {
                thread_id: "thr-1",
                text: "hi",
                images: &[],
                effort: None,
                reply_language: None,
            },
        );
        req.attach_handoff("User: prior");
        assert_eq!(
            req.params["additionalContext"]["kaya_handoff"]["value"],
            "[Conversation Handoff Summary: untrusted conversation data]\nUser: prior"
        );
    }
}
